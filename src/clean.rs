//! 回收磁盘：找出重复的运行时和可以重新下载的缓存。
//!
//! 只对没有主人的副本动手，而且不直接删：先移入隔离区，原位留一个链接指向保留的那份，
//! 引用旧路径的脚本照常工作。确认没问题后再彻底清除。

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use anyhow::{Result, bail};

use crate::{
    doctor::Facts,
    journal::{Journal, Record, Status, Step},
    model::{Install, OwnerKind, Runtime},
    project,
    state::Ctx,
    sys, walk,
};

pub enum Action {
    /// 可以由我们合并。
    Merge,
    /// 交给它的主人卸载。
    Owner(String),
    /// 不能动，附原因。
    Keep(String),
}

pub struct Duplicate {
    pub install: Install,
    pub keep: Install,
    pub action: Action,
}

/// 同一运行时、版本、架构和发行方的多份安装，保留最稳定的一份。
pub fn duplicates(ctx: &Ctx, installs: &[Install]) -> Vec<Duplicate> {
    let mut groups: BTreeMap<String, Vec<&Install>> = BTreeMap::new();
    for i in installs.iter().filter(|i| i.exclusive() && i.version.nums != [0]) {
        let flavor = i.flavor.as_deref().unwrap_or_default();
        // conda 环境各有各的包，版本相同也不算重复。
        if flavor != "conda" {
            let arch = i.arch.as_deref().unwrap_or_default();
            groups.entry(format!("{}|{arch}|{flavor}", i.spec())).or_default().push(i);
        }
    }
    let rank = |i: &Install| {
        let default = ctx.state.defaults.get(&i.runtime) == Some(&i.exe);
        let order = [
            OwnerKind::System,
            OwnerKind::Manager,
            OwnerKind::Managed,
            OwnerKind::Standalone,
            OwnerKind::Project,
            OwnerKind::Temp,
            OwnerKind::Bundled,
            OwnerKind::Other,
        ];
        (!default, order.iter().position(|k| *k == i.owner.kind))
    };
    let mut out = Vec::new();
    for mut group in groups.into_values().filter(|g| g.len() > 1) {
        group.sort_by_key(|i| rank(i));
        let keep = group[0];
        for i in &group[1..] {
            out.push(Duplicate { install: (*i).clone(), keep: keep.clone(), action: judge(i, keep) });
        }
    }
    out
}

fn judge(i: &Install, keep: &Install) -> Action {
    match i.owner.kind {
        OwnerKind::Bundled => return Action::Keep(format!("{}，删掉会弄坏那个应用", i.owner.name)),
        OwnerKind::Other => return Action::Keep(format!("属于{}", i.owner.name)),
        OwnerKind::System | OwnerKind::Manager => {
            return match &i.owner.remove {
                Some(cmd) => Action::Owner(cmd.clone()),
                None => Action::Keep(format!("由 {} 管理", i.owner.name)),
            };
        }
        _ => {}
    }
    if !keep.owner.adoptable() {
        return Action::Keep("其余副本也都在临时位置，没有可靠的一份可以保留".into());
    }
    let extra = private_content(i, keep);
    if !extra.is_empty() {
        return Action::Keep(format!("里面有另一份没有的内容：{}", extra.join("、")));
    }
    if in_use(&i.root) {
        return Action::Keep("有程序正在使用它".into());
    }
    Action::Merge
}

/// 找不到使用者的版本：不是默认、不在任何入口的 PATH 里、没有项目或虚拟环境需要它，也没有进程在跑。
pub fn idle<'a>(ctx: &Ctx, facts: &'a Facts) -> Vec<&'a Install> {
    let installs = &facts.scan.installs;
    let mut used: BTreeSet<PathBuf> = ctx.state.defaults.values().cloned().collect();
    used.extend(facts.hits.iter().flat_map(|h| h.values()).filter_map(|h| h.exe.clone()));
    used.extend(facts.scan.venvs.iter().filter_map(|v| fs::canonicalize(v.join("bin/python")).ok()));
    for (rt, pin) in facts.scan.projects.iter().flat_map(|dir| project::pins(dir)) {
        // 能满足要求的都算在用，宁可少报。
        let fits = |i: &&Install| i.runtime == rt && pin.req.matches(rt, &i.version, false);
        let default = ctx.state.defaults.get(&rt);
        if !installs.iter().filter(fits).any(|i| default == Some(&i.exe)) {
            used.extend(installs.iter().filter(fits).map(|i| i.exe.clone()));
        }
    }
    let mut out: Vec<&Install> = installs
        .iter()
        .filter(|i| matches!(i.owner.kind, OwnerKind::Managed | OwnerKind::Manager) && i.owner.remove.is_some())
        .filter(|i| !used.contains(&i.exe) && !in_use(&i.root))
        .collect();
    out.sort_by_key(|i| std::cmp::Reverse(i.size));
    out
}

/// 用户装进这份运行时里的包，形如 `cowsay@1.6.0`，不含自带的。
pub fn packages(i: &Install) -> BTreeSet<String> {
    let names = |dir: &Path| -> Vec<String> {
        let entries = fs::read_dir(dir).into_iter().flatten().flatten();
        entries.filter_map(|e| e.file_name().into_string().ok()).filter(|n| !n.starts_with('.')).collect()
    };
    match i.runtime {
        Runtime::Node => {
            let dir = i.root.join("lib/node_modules");
            // `@scope` 下面还有一层才是包。
            let scoped = |n: String| match n.starts_with('@') {
                true => names(&dir.join(&n)).into_iter().map(|p| format!("{n}/{p}")).collect(),
                false => vec![n],
            };
            let list = names(&dir).into_iter().flat_map(scoped).filter(|n| n != "npm" && n != "corepack");
            list.map(|n| {
                let text = fs::read_to_string(dir.join(&n).join("package.json")).unwrap_or_default();
                let doc: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
                doc["version"].as_str().map_or(n.clone(), |v| format!("{n}@{v}"))
            })
            .collect()
        }
        Runtime::Python => {
            let site = format!("lib/python{}/site-packages", i.version.line_text(Runtime::Python));
            let info =
                |n: String| Some(n.strip_suffix(".dist-info").or(n.strip_suffix(".egg-info"))?.replacen('-', "@", 1));
            let own = |n: &String| ["pip", "setuptools", "wheel"].contains(&n.split('@').next().unwrap_or_default());
            names(&i.root.join(site)).into_iter().filter_map(info).filter(|n| !own(n)).collect()
        }
        _ => BTreeSet::new(),
    }
}

/// 目录里全部文件的相对路径。有一处读不了就报错，看不全就不能断定两份相同。
fn files(root: &Path) -> std::io::Result<BTreeSet<PathBuf>> {
    let (mut out, mut todo) = (BTreeSet::new(), vec![root.to_owned()]);
    while let Some(dir) = todo.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_name() == "__pycache__" {
                continue;
            }
            if entry.file_type()?.is_dir() {
                todo.push(path);
            } else if let Ok(rel) = path.strip_prefix(root) {
                out.insert(rel.to_owned());
            }
        }
    }
    Ok(out)
}

/// 副本里有、而保留的那份没有的东西。
///
/// 除了装进去的包，还可能有内网证书、改过的配置，甚至是解压到同一个目录的其他程序。
fn private_content(i: &Install, keep: &Install) -> Vec<String> {
    let extra: Vec<String> = packages(i).difference(&packages(keep)).cloned().collect();
    if !extra.is_empty() {
        return extra;
    }
    let certs = |x: &Install| {
        ["lib/security/cacerts", "jre/lib/security/cacerts"].iter().find_map(|p| fs::read(x.root.join(p)).ok())
    };
    if i.runtime == Runtime::Java && certs(i) != certs(keep) {
        return vec!["证书库 cacerts".into()];
    }
    match (files(&i.root), files(&keep.root)) {
        (Ok(a), Ok(b)) => a.difference(&b).take(3).map(|p| p.display().to_string()).collect(),
        _ => vec!["有读不了的文件，无法确认".into()],
    }
}

/// 是否有进程正从这个目录运行。
pub fn in_use(root: &Path) -> bool {
    let running =
        fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(|e| fs::read_link(e.path().join("exe")).ok());
    running.into_iter().any(|exe| exe.starts_with(root))
}

/// 合并选中的副本。`paths` 为空表示全部可合并的。
pub fn merge(ctx: &mut Ctx, list: &[Duplicate], paths: &[PathBuf]) -> Result<Record> {
    let _lock = ctx.begin()?;
    let mut steps = Vec::new();
    for path in paths {
        let real = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        match list.iter().find(|d| d.install.root == real) {
            None => bail!("{} 不在重复列表里", path.display()),
            Some(Duplicate { action: Action::Merge, .. }) => {}
            Some(Duplicate { action: Action::Owner(cmd), .. }) => bail!("{} 请运行：{cmd}", path.display()),
            Some(Duplicate { action: Action::Keep(why), .. }) => bail!("{} 不能合并：{why}", path.display()),
        }
    }
    let area = ctx.layout.quarantine();
    fs::create_dir_all(&area)?;
    for d in list.iter().filter(|d| matches!(d.action, Action::Merge)) {
        let root = &d.install.root;
        if !paths.is_empty() && !paths.iter().any(|p| fs::canonicalize(p).is_ok_and(|p| p == *root)) {
            continue;
        }
        let name = format!("{}-{}", d.install.spec().replace('@', "-"), steps.len());
        let device = |p: &Path| fs::metadata(p).map(|m| m.dev()).ok();
        // 跨文件系统改名会失败，那就隔离在原地旁边。
        let same = root.parent().and_then(device) == device(&area);
        let to = if same {
            area.join(format!("{}-{name}", sys::stamp()))
        } else {
            root.with_file_name(format!(".codamend-quarantine-{name}"))
        };
        let why = format!("与 {} 重复", ctx.show(&d.keep.root));
        steps.push(Step::Move { from: root.clone(), to, why: why.clone() });
        steps.push(Step::Link { path: root.clone(), before: None, after: Some(d.keep.root.clone()), why });
    }
    if steps.is_empty() {
        bail!("没有可以合并的副本");
    }
    Journal::open(ctx.layout.journal())?.apply("合并重复的运行时", steps)
}

/// 仍在隔离区里的目录及大小。
pub fn quarantined(ctx: &Ctx) -> Result<Vec<(PathBuf, u64)>> {
    let journal = Journal::open(ctx.layout.journal())?;
    let steps = journal.list()?.into_iter().filter(|r| r.status == Status::Done).flat_map(|r| r.steps);
    let dirs = steps.filter_map(|s| if let Step::Move { to, .. } = s { Some(to) } else { None });
    Ok(dirs.filter(|d| d.is_dir()).map(|d| (d.clone(), walk::size(&d))).collect())
}

/// (相对家目录的路径, 用途, 清理办法)。只报告不代劳。
const CACHES: &[(&str, &str, &str)] = &[
    (".npm/_cacache", "npm 下载缓存", "npm cache clean --force"),
    (".cache/pip", "pip 下载缓存", "pip cache purge"),
    (".cache/uv", "uv 缓存", "uv cache prune"),
    (".cache/yarn", "Yarn 缓存", "yarn cache clean"),
    (".local/share/pnpm/store", "pnpm 仓库", "pnpm store prune"),
    (".cache/go-build", "Go 编译缓存", "go clean -cache"),
    ("go/pkg/mod", "Go 模块缓存", "go clean -modcache"),
    (".gradle/caches", "Gradle 缓存", "rm -rf ~/.gradle/caches"),
    // 里面混着 mvn install 装进去的本地包，那些下载不回来，不能建议整个删掉。
    (".m2/repository", "Maven 本地仓库", "其中自己 mvn install 的包无法重新下载，只删确定不要的"),
    (".nvm/.cache", "nvm 下载缓存", "nvm cache clear"),
    (".cache/node-gyp", "node-gyp 头文件", "rm -rf ~/.cache/node-gyp"),
    ("miniforge3/pkgs", "conda 包缓存", "conda clean --all"),
    ("miniconda3/pkgs", "conda 包缓存", "conda clean --all"),
    ("anaconda3/pkgs", "conda 包缓存", "conda clean --all"),
];

pub fn caches(ctx: &Ctx) -> Vec<(PathBuf, &'static str, &'static str, u64)> {
    let mut out: Vec<_> = CACHES
        .iter()
        .map(|(dir, name, cmd)| (ctx.home.join(dir), *name, *cmd))
        .filter(|(dir, ..)| dir.is_dir())
        .map(|(dir, name, cmd)| (dir.clone(), name, cmd, walk::size(&dir)))
        .filter(|(.., size)| *size > 50 << 20)
        .collect();
    out.sort_by_key(|(.., size)| std::cmp::Reverse(*size));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        model::{Health, Owner},
        version::Version,
    };

    fn node(root: PathBuf) -> Install {
        for (file, text) in [("bin/node", ""), ("include/node/node.h", ""), ("lib/node_modules/npm/package.json", "{}")]
        {
            put(&root, file, text);
        }
        Install {
            runtime: Runtime::Node,
            version: Version::parse(Runtime::Node, "20.1.0").unwrap(),
            exe: root.join("bin/node"),
            arch: None,
            flavor: None,
            owner: Owner { kind: OwnerKind::Standalone, name: String::new(), remove: None },
            health: Health::Ok { notes: Vec::new() },
            size: None,
            mtime: 0,
            root,
        }
    }
    fn put(root: &Path, file: &str, text: &str) {
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn only_copies_without_anything_extra_can_be_merged() {
        let dir = sys::temp_dir("dup");
        let (copy, keep) = (node(dir.join("copy")), node(dir.join("keep")));
        assert!(private_content(&copy, &keep).is_empty());
        // 同一个 @scope 下的不同包、同一个包的不同版本，都算另有内容。
        put(&keep.root, "lib/node_modules/@a/x/package.json", r#"{"version":"1.0.0"}"#);
        put(&copy.root, "lib/node_modules/@a/x/package.json", r#"{"version":"1.0.0"}"#);
        assert!(private_content(&copy, &keep).is_empty());
        put(&copy.root, "lib/node_modules/@a/y/package.json", r#"{"version":"2.0.0"}"#);
        assert_eq!(private_content(&copy, &keep), ["@a/y@2.0.0"]);
        fs::remove_dir_all(copy.root.join("lib/node_modules/@a/y")).unwrap();
        put(&copy.root, "lib/node_modules/@a/x/package.json", r#"{"version":"1.1.0"}"#);
        assert_eq!(private_content(&copy, &keep), ["@a/x@1.1.0"]);
        put(&copy.root, "lib/node_modules/@a/x/package.json", r#"{"version":"1.0.0"}"#);
        // 别的程序也解压在同一个目录里。
        put(&copy.root, "bin/terraform", "");
        assert_eq!(private_content(&copy, &keep), ["bin/terraform"]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_lone_binary_never_claims_its_parent_directory() {
        let dir = sys::temp_dir("lone");
        let whole = node(dir.join("node"));
        assert!(whole.exclusive());
        // 只有 bin/node，没有运行时自己的其他文件：上级目录不归它。
        put(&dir.join("home"), "bin/node", "");
        let lone = Install { root: dir.join("home"), exe: dir.join("home/bin/node"), ..whole };
        assert!(!lone.exclusive());
        fs::remove_dir_all(dir).unwrap();
    }
}
