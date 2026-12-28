//! 缺什么：项目声明要用、本机却没有的。
//!
//! 说错比不说更糟，AI 会照着去装。所以拿不准的一律不算缺：带条件的依赖、看不懂的版本写法、预发布版本。

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    model::{Health, Install, Runtime},
    pkgs::{self, Env, Kind, Pkg, is_name, normal},
    project, scan, sys, ui, venv,
    version::{Req, Version},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Miss {
    /// 没有要求的 Node、Python、Java、Go。
    Runtime,
    /// 没有项目用的包管理器。
    Tool,
    /// 有的依赖没装，或者装的版本不对。
    Deps,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Gap {
    pub kind: Miss,
    /// 缺的是什么。同一样东西在各个项目里写法相同，方便归到一起。
    pub what: String,
    pub text: String,
    /// 在 `dir` 里照抄就能补上，见 `here`；没有稳妥的命令就空着。
    pub fix: String,
    pub dir: PathBuf,
    /// 本机其实有，只是没有登记过，它在这里。
    #[serde(default)]
    pub spare: Option<PathBuf>,
}

impl Gap {
    /// 要不要先进到项目目录里。点了名装某一样东西的，在哪里运行都一样。
    pub fn here(&self) -> bool {
        self.kind == Miss::Deps
            || self.kind == Miss::Runtime
                && (self.fix == "codamend install" || self.fix.starts_with("codamend install --only "))
    }

    /// 从 `from` 出发、照抄就能补齐缺口的完整命令（Windows 用 `Set-Location -LiteralPath` 与 `; if ($?)`）。
    #[allow(dead_code)]
    pub fn command(&self, home: &Path, from: Option<&Path>) -> String {
        let there = self.here() && !self.fix.is_empty() && from != Some(&self.dir);
        if !there {
            return self.fix.clone();
        }
        let d = ui::CommandDialect::host();
        d.chain(&d.change_dir(&self.dir, home), &self.fix)
    }
}

/// 临时清除被污染的 `GOROOT` 再执行命令（Windows 用 `$env:GOROOT = $null; if ($?) { ... }`，绝不用 `unset`）。
#[allow(dead_code)]
pub fn without_goroot(command: &str) -> String {
    let d = ui::CommandDialect::host();
    d.chain(&d.unset_var("GOROOT"), command)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Project {
    pub root: PathBuf,
    /// 它是哪个仓库的工作树；自己就是仓库的，和 `root` 一样。
    pub repo: PathBuf,
    /// 最近一次动它的时间。
    pub at: i64,
    /// 声明的运行时版本，例如 `Node.js 22`。
    pub uses: Vec<String>,
    pub gaps: Vec<Gap>,
}

/// 本机有什么，用来对照项目的要求。
pub struct Host<'a> {
    pub home: &'a Path,
    pub installs: &'a [Install],
    pub envs: &'a [Env],
    /// 现在怎么运行一个命令，见 `overview::spell`；没装是 `None`。
    pub call: &'a dyn Fn(&str) -> Option<String>,
    /// `npm install -g` 不需要 root。
    pub npm_open: bool,
    /// 终端里默认用的是哪一份。
    pub current: &'a BTreeMap<Runtime, PathBuf>,
    /// 已经接入，各个项目用哪一份由垫片挑。
    pub attached: bool,
}

/// 在一个项目里该用哪一份。
enum Fit<'a> {
    /// 直接写命令名就对。
    Plain,
    /// 默认的那份不合要求，要写明用这一份。
    This(&'a Install),
    /// 合要求的一份都没有，得先装上它。
    Wait(String),
}

impl Host<'_> {
    fn has(&self, cmd: &str) -> bool {
        (self.call)(cmd).is_some()
    }

    /// 命令照抄就能运行的写法。还没装的先照名字写，装上之后就能用了。
    fn line(&self, text: &str) -> String {
        let (cmd, rest) = text.split_once(' ').unwrap_or((text, ""));
        #[cfg(unix)]
        {
            (self.call)(cmd).map_or_else(|| text.to_owned(), |cmd| format!("{cmd} {rest}"))
        }
        #[cfg(windows)]
        {
            (self.call)(cmd).map_or_else(|| text.to_owned(), |spelled| win_join_spelled(&spelled, rest))
        }
    }

    /// 几个版本并存的机器上，照默认的来会装出和项目不配的依赖。`able` 是版本之外的条件。
    fn fit(&self, rt: Runtime, root: &Path, dir: &Path, able: &dyn Fn(&Install) -> bool) -> Fit<'_> {
        let mut ups = dir.ancestors().take_while(|up| up.starts_with(root));
        let pin = ups.find_map(|up| project::in_dir(rt, up));
        let good = |i: &&Install| {
            i.runtime == rt && i.eligible() && pin.as_ref().is_none_or(|p| p.req.matches(rt, &i.version, false))
        };
        let live = |i: &Install| self.current.get(&rt) == Some(&i.exe);
        let best = self.installs.iter().filter(good).filter(|i| able(i)).max_by_key(|i| (live(i), &i.version));
        match (best, pin) {
            (Some(i), pin) if live(i) || self.attached && pin.is_some() => Fit::Plain,
            (Some(i), _) => Fit::This(i),
            (None, Some(pin)) if pin.fallback != Some(Req::Any) => Fit::Wait(format!("{} {}", rt.label(), pin.raw)),
            // 只是建议的，用默认的也行。
            (None, Some(_)) if self.current.contains_key(&rt) => Fit::Plain,
            (None, _) => Fit::Wait(rt.label().to_owned()),
        }
    }

    /// 用得上、本机却一份都没有的运行时。写明了版本的，另外已经说过。
    fn absent(&self, rt: Runtime, dir: &Path, gaps: &mut Vec<Gap>) {
        let what = rt.label().to_owned();
        let said = gaps.iter().any(|g| g.kind == Miss::Runtime && g.what.starts_with(&what));
        if !said && !self.installs.iter().any(|i| i.runtime == rt && i.eligible()) {
            let text = format!("要用 {what}，本机没有");
            let fix = format!("codamend install {}", rt.id());
            let gap = Gap { kind: Miss::Runtime, what, text, fix, dir: dir.to_owned(), spare: None };
            gaps.push(self.reuse(rt, |_| true, "要用", gap));
        }
    }

    /// 登记时会试跑程序。Windows 同一目录可能装了多个工具，只传用户确认的那一个。
    fn reuse(&self, rt: Runtime, fits: impl Fn(&Version) -> bool, verb: &str, gap: Gap) -> Gap {
        let Some(i) = spare(self.installs, rt, fits) else { return gap };
        let text = format!("{verb} {}，本机有一份 {}，没有运行过，说不准来路", gap.what, i.version);
        #[cfg(unix)]
        let path = &i.root;
        #[cfg(windows)]
        let path = &i.exe;
        let fix = format!("codamend adopt {}", ui::arg(&clean_platform_path(path), self.home));
        Gap { text, fix, spare: Some(path.clone()), ..gap }
    }
}

/// 本机所有符合版本约束、尚未运行确认过的可用副本（版本高的在前；同版本优先层级更浅、不在工程子目录里的独立目录）。
pub fn spares<'a>(installs: &'a [Install], rt: Runtime, fits: impl Fn(&Version) -> bool) -> Vec<&'a Install> {
    let in_workspace_subdir = |p: &Path| {
        p.components().filter_map(|c| c.as_os_str().to_str()).any(|seg| {
            matches!(
                seg.to_ascii_lowercase().as_str(),
                "devtools" | "third_party" | "vendor" | "submodules" | "packages" | "workspace"
            )
        })
    };
    let rank = |i: &'a Install| {
        (
            &i.version,
            !in_workspace_subdir(&i.root),
            std::cmp::Reverse(i.root.components().count()),
            std::cmp::Reverse(i.root.as_os_str().len()),
            std::cmp::Reverse(&i.root),
        )
    };
    let mut list: Vec<&'a Install> =
        installs.iter().filter(|i| i.runtime == rt && idle(i) && fits(&i.version)).collect();
    list.sort_by(|a, b| rank(b).cmp(&rank(a)));
    list
}

/// 本机其实有，只是没有登记过的。自己解压的 JDK 常常这样，再下载一份就重复了；
/// 没有运行过的程序要用户点头才能运行，所以也不能悄悄替用户登记。
pub fn spare(installs: &[Install], rt: Runtime, fits: impl Fn(&Version) -> bool) -> Option<&Install> {
    spares(installs, rt, fits).into_iter().next()
}

/// 登记一下就能用。
pub fn idle(i: &Install) -> bool {
    let candidate = i.owner.adoptable() && i.health == Health::Unverified;
    #[cfg(windows)]
    let candidate = candidate && scan::can_verify(i);
    candidate
}

/// 这些目录里的 `package.json` 多半是示例、测试数据或构建产物，不是真的要装。
const ASIDE: &[&str] = &[
    "test",
    "tests",
    "__tests__",
    "e2e",
    "fixture",
    "fixtures",
    "example",
    "examples",
    "sample",
    "samples",
    "template",
    "templates",
    "demo",
    "demos",
    "bench",
    "benchmark",
    "benchmarks",
    "docs",
    "doc",
    "vendor",
    "third_party",
    "dist",
    "build",
    "out",
    "target",
    "public",
    "static",
];

/// 逐个项目对照。`dirs` 是盘点时见到的、放着声明文件的目录，`modules` 是有 `node_modules` 的目录。
///
/// 返回项目，和每个 `node_modules` 里有哪些是项目自己声明的。
pub fn survey(host: &Host, dirs: &[PathBuf], modules: &[PathBuf]) -> (Vec<Project>, Vec<Env>) {
    let known: HashSet<&Path> = dirs.iter().map(PathBuf::as_path).collect();
    let mut parts: BTreeMap<PathBuf, Vec<&Path>> = BTreeMap::new();
    for dir in dirs {
        let Some(root) = root_of(dir, host.home, &known) else { continue };
        let inner: Vec<_> = dir.strip_prefix(&root).unwrap_or(dir).components().map(|c| c.as_os_str()).collect();
        if inner.len() <= 3 && !inner.iter().any(|name| ASIDE.iter().any(|a| *name == *a)) {
            parts.entry(root).or_default().push(dir);
        }
    }
    let mut found: Found = modules.iter().map(|dir| (dir.clone(), BTreeMap::new())).collect();
    let mut projects: Vec<Project> = parts
        .into_iter()
        .map(|(root, parts)| {
            let (mut uses, mut gaps) = (BTreeSet::new(), Vec::new());
            for dir in &parts {
                runtimes(host, dir, &mut uses, &mut gaps);
                build_tools(host, dir, &mut gaps);
                python(host, &root, dir, &mut gaps);
            }
            node(host, &root, &parts, &mut found, &mut gaps);
            // 几个子目录缺同一样东西，说一次就够。
            let mut said = BTreeSet::new();
            gaps.retain(|g| said.insert((g.what.clone(), (g.kind == Miss::Deps).then(|| g.dir.clone()))));
            let (at, repo) = (touched(&root, &parts), repo_of(&root));
            Project { at, repo, uses: uses.into_iter().collect(), gaps, root }
        })
        .collect();
    group_backups(&mut projects);
    projects.sort_by_key(|p| std::cmp::Reverse(p.at));
    let env = |(root, named): (PathBuf, BTreeMap<String, String>)| {
        let count = pkgs::modules(&root.join("node_modules")).len();
        let pkg = |(name, version)| Pkg { name, version, direct: true, size: 0, shared: false };
        let pkgs = named.into_iter().map(pkg).collect();
        Env { count, ..Env::new(Kind::Modules, Runtime::Node, root, pkgs) }
    };
    (projects, found.into_iter().map(env).filter(|e| e.count > 0).collect())
}

/// 备份盘里按原来的完整路径存着的（`/backup/daily.3/home/u/shop`），算作原来那个项目的副本。
/// 轮换着留很多份的，不归到一起会把真正在做的项目淹没。
fn group_backups(projects: &mut [Project]) {
    #[cfg(unix)]
    {
        let repos: HashMap<PathBuf, PathBuf> = projects.iter().map(|p| (p.root.clone(), p.repo.clone())).collect();
        for p in projects {
            let mut rest = p.root.components();
            rest.next();
            let ups = std::iter::from_fn(|| rest.next().map(|_| Path::new("/").join(rest.as_path())));
            if let Some(origin) = ups.filter_map(|path| repos.get(&path)).next() {
                p.repo.clone_from(origin);
            }
        }
    }
    #[cfg(windows)]
    {
        let norm_key = |p: &Path| p.display().to_string().replace('/', "\\").to_lowercase();
        let repos: HashMap<String, PathBuf> = projects.iter().map(|p| (norm_key(&p.root), p.repo.clone())).collect();
        let drives: BTreeSet<String> = projects
            .iter()
            .filter_map(|p| {
                let s = p.root.display().to_string();
                let b = s.as_bytes();
                (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':').then(|| s[..2].to_ascii_lowercase())
            })
            .collect();
        for p in projects {
            let normals: Vec<_> =
                p.root.components().filter(|c| matches!(c, std::path::Component::Normal(_))).collect();
            for start in 1..normals.len() {
                let parts = &normals[start..];
                if parts.len() < 2 {
                    break;
                }
                let mut candidates = Vec::new();
                if let Some(first) = parts[0].as_os_str().to_str()
                    && first.len() == 1
                    && first.as_bytes()[0].is_ascii_alphabetic()
                    && parts.len() >= 3
                {
                    let sub: PathBuf = parts[1..].iter().collect();
                    candidates.push(format!("{}:\\{}", first, sub.display()).to_lowercase());
                }
                let tail: PathBuf = parts.iter().collect();
                let tail_str = tail.display().to_string().replace('/', "\\").to_lowercase();
                for d in &drives {
                    candidates.push(format!(r"{d}\{tail_str}"));
                }
                if let Some(origin) = candidates.into_iter().find_map(|k| repos.get(&k)) {
                    p.repo.clone_from(origin);
                    break;
                }
            }
        }
    }
}

/// 有 `node_modules` 的目录 → 里面由项目声明的包和版本。
type Found = BTreeMap<PathBuf, BTreeMap<String, String>>;

/// 目录属于哪个项目：最近的 git 仓库；没有用 git 的，取最外层那个有声明文件的目录。
fn root_of(dir: &Path, home: &Path, known: &HashSet<&Path>) -> Option<PathBuf> {
    // 家目录有人也用 git 管，那是配置文件的仓库，不是项目；跨盘时也不能退到磁盘根目录。
    let ups = || dir.ancestors().take_while(|up| up.parent().is_some() && !home.starts_with(up));
    let repo = ups().find(|up| up.join(".git").exists());
    repo.or_else(|| ups().filter(|up| known.contains(up)).last()).map(Path::to_owned)
}

/// 工作树里的一个文件，换成它在主仓库里的位置；不在工作树里的不变。
pub fn in_repo(file: &Path) -> PathBuf {
    let Some(root) = file.ancestors().find(|up| up.join(".git").exists()) else { return file.to_owned() };
    repo_of(root).join(file.strip_prefix(root).unwrap_or(file))
}

/// git 的工作树都算同一个仓库。AI 代理喜欢一件事开一个，不归到一起，一个项目会变成几十个。
fn repo_of(root: &Path) -> PathBuf {
    let text = sys::read_text(&root.join(".git")).unwrap_or_default();
    // 主仓库也可能是裸的，没有 `.git` 这一层。
    #[cfg(unix)]
    {
        let main = text.trim().strip_prefix("gitdir: ").and_then(|dir| dir.split_once("/worktrees/"));
        main.map_or_else(|| root.to_owned(), |(main, _)| main.strip_suffix("/.git").unwrap_or(main).into())
    }
    #[cfg(windows)]
    {
        let main = text
            .trim()
            .strip_prefix("gitdir: ")
            .and_then(|dir| dir.split_once("/worktrees/").or_else(|| dir.split_once(r"\worktrees\")));
        let Some((main, _)) = main else { return root.to_owned() };
        let main = main.strip_suffix("/.git").or_else(|| main.strip_suffix(r"\.git")).unwrap_or(main);
        let path = Path::new(main);
        if path.is_absolute() {
            let clean: PathBuf = path.components().collect();
            if clean.exists() { sys::real_path(&clean) } else { clean }
        } else {
            PathBuf::from(main)
        }
    }
}

/// 最近一次动它的时间：提交、切换分支、增删文件都算。
fn touched(root: &Path, parts: &[&Path]) -> i64 {
    let git = [".git/index", ".git/HEAD", ".git/logs/HEAD"].map(|name| root.join(name));
    let dirs = parts.iter().map(|p| p.to_path_buf()).chain([root.to_owned()]);
    git.into_iter().chain(dirs).filter_map(|p| sys::mtime(&p)).max().unwrap_or(0)
}

fn runtimes(host: &Host, dir: &Path, uses: &mut BTreeSet<String>, gaps: &mut Vec<Gap>) {
    for (rt, pin) in project::pins(dir) {
        let fits = |i: &Install| {
            let ok = |req: &Req| req.matches(rt, &i.version, false);
            // 退路是“任意版本”的只是建议，不能算满足了要求。
            i.runtime == rt
                && i.eligible()
                && (ok(&pin.req) || pin.fallback.as_ref().is_some_and(|f| *f != Req::Any && ok(f)))
        };
        let what = format!("{} {}", rt.label(), pin.raw);
        if !host.installs.iter().any(fits) {
            let top = host.installs.iter().filter(|i| i.runtime == rt && i.eligible()).map(|i| &i.version).max();
            let have = top.map_or("本机没有".to_owned(), |v| format!("本机最高是 {v}"));
            let verb = if pin.fallback == Some(Req::Any) { "建议用" } else { "要用" };
            // 写明版本的，在哪里运行都一样。
            let fix = {
                let number = pin.raw.strip_prefix('v').unwrap_or(&pin.raw);
                let exact = number.starts_with(|c: char| c.is_ascii_digit())
                    && number.chars().all(|c| c.is_ascii_digit() || c == '.');
                if exact {
                    format!("codamend install {}@{number}", rt.id())
                } else if cfg!(windows) {
                    format!("codamend install --only {}", rt.id())
                } else {
                    "codamend install".into()
                }
            };
            let text = format!("{verb} {what}，{have}");
            let gap = Gap { kind: Miss::Runtime, what: what.clone(), text, fix, dir: dir.to_owned(), spare: None };
            gaps.push(host.reuse(rt, |v| pin.req.matches(rt, v, false), verb, gap));
        }
        uses.insert(what);
    }
}

/// 项目要用、本机没有的包管理器。
fn tool(host: &Host, cmd: &str, why: &str, dir: &Path) -> Option<Gap> {
    let what = label(cmd).to_owned();
    let gap = || Gap {
        kind: Miss::Tool,
        text: format!("{why}要用 {what}，本机没有"),
        fix: get(host, cmd),
        dir: dir.to_owned(),
        what: what.clone(),
        spare: None,
    };
    (!host.has(cmd)).then(gap)
}

fn label(cmd: &str) -> &str {
    match cmd {
        "mvn" => "Maven",
        "gradle" => "Gradle",
        "yarn" => "Yarn",
        "poetry" => "Poetry",
        "bun" => "Bun",
        other => other,
    }
}

/// 装上一个包管理器的命令。Maven 和 Gradle 各个系统的装法不同，还会顺带装一份 Java，不替用户决定。
pub fn get(host: &Host, cmd: &str) -> String {
    #[cfg(windows)]
    if let Some((_, fix)) = SIMPLE.iter().find(|(name, _)| *name == cmd) {
        return if installer(host.installs, host.home, cmd).is_some() { (*fix).into() } else { String::new() };
    }
    match cmd {
        "pnpm" | "yarn" | "bun" => match (host.has("npm"), host.npm_open) {
            (false, _) => String::new(),
            (_, true) => host.line(&format!("npm install -g {cmd}")),
            #[cfg(unix)]
            (_, false) => host.line(&format!("npm install -g {HOME_PREFIX} {cmd}")),
            #[cfg(windows)]
            (_, false) => {
                // 通过 PowerShell 环境变量传入 prefix，避开 PS 5.1 向 `npm.cmd` 传递无空格含 `&<>^|` 路径时剥引号截断的缺陷。
                let prefix = ui::arg(&win_clean_path(&host.home.join(r"AppData\Roaming\npm")), host.home);
                ui::CommandDialect::host()
                    .chain(&format!("$env:npm_config_prefix = {prefix}"), &host.line(&format!("npm install -g {cmd}")))
            }
        },
        "uv" | "poetry" | "pipenv" if host.has("pipx") => host.line(&format!("pipx install {cmd}")),
        "poetry" | "pipenv" if host.has("uv") => host.line(&format!("uv tool install {cmd}")),
        #[cfg(unix)]
        "uv" => "curl -LsSf https://astral.sh/uv/install.sh | sh".into(),
        _ => String::new(),
    }
}

/// 系统自带的 Node，全局目录只有 root 能写，改装到自己的家目录里。
#[cfg(unix)]
const HOME_PREFIX: &str = "--prefix ~/.local";

/// 可以替用户直接运行的安装命令：不提问，也不改启动脚本。
#[cfg(unix)]
const SIMPLE: &[&str] = &[
    "npm install -g pnpm",
    "npm install -g yarn",
    "npm install -g bun",
    "pipx install uv",
    "pipx install poetry",
    "pipx install pipenv",
    "uv tool install poetry",
    "uv tool install pipenv",
];

#[cfg(unix)]
pub fn simple(fix: &str) -> bool {
    SIMPLE.contains(&fix.replacen(&format!("{HOME_PREFIX} "), "", 1).as_str())
}

// 网页只把这里的名字传给命令行。安装器、目录和参数全部重新选择，不执行缓存中的命令。
#[cfg(windows)]
const SIMPLE: &[(&str, &str)] = &[
    ("pnpm", "codamend install --tool pnpm"),
    ("yarn", "codamend install --tool yarn"),
    ("uv", "codamend install --tool uv"),
];

#[cfg(windows)]
pub fn simple_tool(fix: &str) -> Option<&'static str> {
    SIMPLE.iter().find(|(_, line)| *line == fix).map(|(name, _)| *name)
}

#[cfg(windows)]
pub fn simple(fix: &str) -> bool {
    simple_tool(fix).is_some()
}

#[cfg(windows)]
fn installer<'a>(installs: &'a [Install], home: &Path, name: &str) -> Option<&'a Install> {
    let ready = |i: &&Install| {
        if !i.eligible() {
            return false;
        }
        let entry = match (name, i.runtime) {
            ("pnpm" | "yarn", Runtime::Node) => i.npm_cli_js(),
            ("uv", Runtime::Python) if !i.lacks("no-pip") && !i.lacks("no-ssl") => {
                Some(i.root.join(r"Lib\site-packages\pip\__main__.py"))
            }
            _ => None,
        };
        entry.is_some_and(|p| p.is_file() && sys::real_path(&p).starts_with(&i.root) && !crate::git::tracks(&p))
            && i.exe.is_file()
            && !crate::owner::stray(&i.root, home)
            && !crate::git::tracks(&i.exe)
    };
    installs.iter().filter(ready).max_by_key(|i| &i.version)
}

#[cfg(windows)]
fn tool_entry(root: &Path, name: &str) -> Option<PathBuf> {
    let intact = |path: &Path| path.is_file() && sys::real_path(path) == path && !crate::git::tracks(path);
    let path = root.join(match name {
        "uv" => r"Scripts\uv.exe",
        "pnpm" if intact(&root.join(r"node_modules\pnpm\bin\pnpm.cjs")) => "pnpm.cmd",
        "yarn" if intact(&root.join(r"node_modules\yarn\bin\yarn.js")) => "yarn.cmd",
        _ => return None,
    });
    intact(&path).then_some(path)
}

#[cfg(windows)]
pub fn managed_tool(ctx: &crate::state::Ctx, name: &str) -> Option<PathBuf> {
    let (name, _) = SIMPLE.iter().find(|(tool, _)| *tool == name)?;
    let dir = ctx.layout.root.join("tools").join(name);
    let entry = tool_entry(&dir, name)?;
    (!crate::owner::stray(&dir, &ctx.home)).then_some(entry)
}

#[cfg(windows)]
fn tool_command(i: &Install, name: &str, work: &Path, out: &Path) -> anyhow::Result<std::process::Command> {
    use anyhow::Context;

    // 项目的 .npmrc、当前激活的环境和 NODE_OPTIONS 都不能影响补装。
    let mut cmd = std::process::Command::new(&i.exe);
    cmd.env_clear().current_dir(work);
    for key in [
        "SystemRoot",
        "SystemDrive",
        "TEMP",
        "TMP",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "NO_PROXY",
    ] {
        if let Some(val) = sys::env(key) {
            cmd.env(key, val);
        }
    }
    cmd.env("CI", "1");
    match name {
        "pnpm" | "yarn" => {
            let cli = i.npm_cli_js().context("这份 Node.js 没有 npm")?;
            // 两个配置分别指到暂存目录，避免 npm 回退到用户配置或全局配置。
            cmd.arg(cli)
                .args([
                    "install",
                    "--global",
                    "--yes",
                    "--ignore-scripts",
                    "--no-fund",
                    "--no-audit",
                    "--engine-strict",
                ])
                .arg("--prefix")
                .arg(out)
                .arg("--cache")
                .arg(work.join("npm-cache"))
                .arg("--userconfig")
                .arg(work.join("user.npmrc"))
                .arg("--globalconfig")
                .arg(work.join("global.npmrc"))
                // 同机可能还在用 Node 18。v9 锁文件由 pnpm 10 处理，旧锁文件另由 npx 选版本。
                .arg(if name == "pnpm" { "pnpm@10" } else { name });
        }
        "uv" => {
            // -S 跳过 .pth，只载入这份 Python 的 pip。只接受 wheel，不运行源码构建脚本。
            cmd.env("PIP_CONFIG_FILE", "nul")
                .args(["-I", "-S", "-B", "-c", "import runpy,sys,sysconfig;sys.path.append(sysconfig.get_path('purelib'));runpy.run_module('pip',run_name='__main__')"])
                .args(["--isolated", "--no-input", "--disable-pip-version-check", "--no-cache-dir", "install", "--only-binary=:all:", "--ignore-installed", "--no-compile", "--prefix"])
                .arg(out).arg("uv");
        }
        _ => anyhow::bail!("不支持安装这个包管理器"),
    }
    Ok(cmd)
}

#[cfg(windows)]
pub fn install_tool(ctx: &crate::state::Ctx, name: &str) -> anyhow::Result<PathBuf> {
    use anyhow::{Context, ensure};

    let rt = match name {
        "uv" => Runtime::Python,
        "pnpm" | "yarn" => Runtime::Node,
        _ => anyhow::bail!("只支持 pnpm、yarn 和 uv"),
    };
    ctx.refuse_sudo()?;
    let _hold = sys::hold();
    let _lock = sys::lock(&ctx.layout.root.join("install.lock"))?.context("另一个 codamend 正在下载")?;
    let tools = ctx.layout.root.join("tools");
    let dest = tools.join(name);
    if managed_tool(ctx, name).is_some() {
        return Ok(dest);
    }
    ensure!(!dest.try_exists()?, "{} 已存在，不覆盖", dest.display());
    let installs = scan::known(ctx, rt, scan::around(ctx));
    if let Some(found) = crate::overview::existing_tool(ctx, &installs, name) {
        anyhow::bail!("{name} 已装在 {}，不重复安装。运行 codamend have {name} 查看调用方式", found.display());
    }
    let base = installer(&installs, &ctx.home, name).with_context(|| match rt {
        Runtime::Python => "缺可用的 pip，请先运行 codamend install python",
        _ => "缺可用的 npm，请先运行 codamend install node",
    })?;
    let safe = || sys::real_path(&tools) == tools && !crate::owner::stray(&tools, &ctx.home);
    ensure!(safe(), "工具目录指向其他位置或位于项目中，停止安装");
    crate::install::stage(ctx, |work| {
        let out = work.join("tool");
        let mut cmd = tool_command(base, name, work, &out)?;
        let result = sys::capture_within(&mut cmd, std::time::Duration::from_secs(600)).map_err(anyhow::Error::msg)?;
        ensure!(result.ok, "安装 {name} 失败：{}", result.stderr.trim());
        let exe = tool_entry(&out, name).context("安装包内缺少工具入口")?;
        let mut probe = if name == "uv" {
            std::process::Command::new(exe)
        } else {
            let script = if name == "pnpm" { "pnpm/bin/pnpm.cjs" } else { "yarn/bin/yarn.js" };
            let mut node = std::process::Command::new(&base.exe);
            node.arg(out.join("node_modules").join(script));
            node
        };
        probe.current_dir(work).arg("--version").env_remove("NODE_OPTIONS").env_remove("NODE_PATH");
        let version =
            sys::capture_within(&mut probe, std::time::Duration::from_secs(120)).map_err(anyhow::Error::msg)?;
        ensure!(version.ok && !version.stdout.trim().is_empty(), "{name} 首次试跑失败：{}", version.stderr.trim());
        ensure!(!sys::stopped() && safe(), "安装被中断或工具目录已改变");
        sys::move_dir(&out, &dest).with_context(|| format!("无法放入 {}，请检查目录是否被占用", dest.display()))
    })?;
    Ok(dest)
}

fn build_tools(host: &Host, dir: &Path, gaps: &mut Vec<Gap>) {
    let has = |name: &str| dir.join(name).exists();
    // 多模块的构建，子目录用的是上级的包装脚本。
    let wrapped = |names: &[&str]| dir.ancestors().take(4).any(|up| names.iter().any(|name| up.join(name).exists()));
    let mvnw: &[&str] = if cfg!(windows) { &["mvnw", "mvnw.cmd"] } else { &["mvnw"] };
    let gradlew: &[&str] = if cfg!(windows) { &["gradlew", "gradlew.bat"] } else { &["gradlew"] };
    if has("pom.xml") && !wrapped(mvnw) {
        gaps.extend(tool(host, "mvn", "", dir));
    }
    if (has("build.gradle") || has("build.gradle.kts")) && !wrapped(gradlew) {
        gaps.extend(tool(host, "gradle", "", dir));
    }
}

/// 依赖分几种情况说：一个都没装、缺几个、版本不对。
#[derive(Default)]
struct Tally {
    total: usize,
    missing: BTreeSet<String>,
    wrong: BTreeSet<String>,
    /// 只在开发时用的有几个，其中缺几个。
    dev: (usize, usize),
}

impl Tally {
    fn check(&mut self, rt: Runtime, name: &str, spec: &str, version: Option<&str>) {
        self.total += 1;
        let shown = || if is_name(name) { name.to_owned() } else { "一个名字不正常的包".into() };
        match version {
            None => _ = self.missing.insert(shown()),
            Some(version) if !fits(rt, spec, version) => {
                // 声明是别人写的，会原样显示出来，也会被 AI 读到。
                let odd = |c: char| !(c.is_ascii_alphanumeric() || " .<>=!~^|*,+-".contains(c));
                let spec = if spec.len() > 40 || spec.contains(odd) { "别的版本" } else { spec };
                _ = self.wrong.insert(format!("{} 要 {spec}，装的是 {version}", shown()));
            }
            Some(_) => {}
        }
    }

    /// 用 `npm install --omit=dev` 装的：开发时用的一个没有，别的都在。那是故意的，不算缺。
    fn omit_dev(&mut self) {
        let (all, gone) = self.dev;
        if all > 0 && all < self.total && gone == all && self.missing.len() == all {
            self.missing.clear();
        }
    }

    fn text(&self, lead: &str) -> Option<String> {
        let list = |set: &BTreeSet<String>| {
            let more = if set.len() > 4 { format!(" 等 {} 个", set.len()) } else { String::new() };
            set.iter().take(4).cloned().collect::<Vec<_>>().join("、") + &more
        };
        let mut parts = Vec::new();
        if self.total > 0 && self.missing.len() == self.total {
            parts.push(format!("{lead}依赖还没装，共 {} 个", self.total));
        } else if !self.missing.is_empty() {
            parts.push(format!("{lead}依赖里还缺 {}", list(&self.missing)));
        }
        if !self.wrong.is_empty() {
            parts.push(format!("版本不符：{}", list(&self.wrong)));
        }
        (!parts.is_empty()).then(|| parts.join("；"))
    }
}

/// 装着的版本是否满足声明。看不懂写法的、装着预发布版本的，都算满足。
pub fn fits(rt: Runtime, spec: &str, version: &str) -> bool {
    // `npm:别的包@1`、`user/repo#v2`、网址和路径里的数字，都不是这个包的版本。
    if spec.contains([':', '/', '#']) {
        return true;
    }
    let req = if rt == Runtime::Node { Req::parse_npm(rt, spec) } else { Req::parse_python(spec) };
    let (Some(req), Some(have)) = (req, Version::parse(rt, version)) else { return true };
    have.pre.is_some() || version.contains('!') || req.matches(rt, &have, true)
}

/// 锁文件和它的包管理器。
const LOCKS: &[(&str, &str)] = &[
    ("pnpm-lock.yaml", "pnpm"),
    ("yarn.lock", "yarn"),
    ("bun.lock", "bun"),
    ("bun.lockb", "bun"),
    ("package-lock.json", "npm"),
    ("npm-shrinkwrap.json", "npm"),
];

fn package(dir: &Path) -> Option<Value> {
    serde_json::from_str(&sys::read_text(&dir.join("package.json"))?).ok()
}

/// 一个 `package.json` 的依赖怎么装。
struct Plan {
    /// 在哪个目录里运行。
    at: PathBuf,
    /// 本机要先有的包管理器；自带的、`npx` 临时取来的，不用先装。
    tool: Option<&'static str>,
    how: String,
}

fn plan(root: &Path, dir: &Path) -> Plan {
    let ups = || dir.ancestors().take_while(|up| up.starts_with(root));
    let locked = |up: &Path| LOCKS.iter().any(|(name, _)| up.join(name).exists());
    // 有自己的锁文件，或者没有哪个工作区包括它，就是一个独立的项目。
    let hub = ups().skip(1).find(|up| covers(up, dir)).filter(|_| !locked(dir));
    let at = hub.unwrap_or(dir);
    let field = ups().find_map(|up| Some(package(up)?["packageManager"].as_str()?.to_owned())).unwrap_or_default();
    let (field, pinned) = field.split_once('@').unwrap_or((&field, ""));
    // 后面可能跟着校验值：`yarn@4.9.1+sha512.abc`。
    let pinned = pinned.split('+').next().unwrap_or_default();
    let digits = |c: char| c.is_ascii_alphanumeric() || ".-".contains(c);
    let pinned = Some(pinned).filter(|v| v.starts_with(|c: char| c.is_ascii_digit()) && v.chars().all(digits));
    let named = LOCKS.iter().map(|(_, cmd)| *cmd).find(|cmd| *cmd == field);
    // 换过包管理器的仓库里常常还留着原来的锁文件，写明了用谁就听它的。
    let found = LOCKS.iter().find(|(name, _)| at.join(name).exists()).map(|(_, cmd)| *cmd);
    let shared = at.join("pnpm-workspace.yaml").exists().then_some("pnpm");
    let cmd = named.or(found).or(shared).unwrap_or("npm");
    let major = pinned.and_then(|v| v.split('.').next()?.parse::<u32>().ok());
    let (tool, how) = match cmd {
        "npm" => (None, "npm install".to_owned()),
        "pnpm" => {
            // 新版 pnpm 不认旧格式的锁文件，会丢开它重新挑一遍版本。
            let lock = head(&at.join("pnpm-lock.yaml"), "lockfileVersion:");
            let old = match lock.trim_matches(['\'', '"']).split('.').next() {
                Some("5") => Some("7"),
                Some("6") => Some("8"),
                _ => None,
            };
            let old = old.map(|old| pinned.filter(|_| major.is_some_and(|m| m < 9)).unwrap_or(old));
            old.map_or((Some("pnpm"), "pnpm install".into()), |v| (None, format!("npx -y pnpm@{v} install")))
        }
        "yarn" => {
            let lock = head(&at.join("yarn.lock"), "  version:");
            let bundled = ups().find_map(|up| {
                let path = head(&up.join(".yarnrc.yml"), "yarnPath:");
                let path = path.trim_matches(['\'', '"']);
                let plain = path.starts_with(".yarn/") && path.chars().all(|c| digits(c) || "/_".contains(c));
                (plain && up.join(path).is_file()).then(|| relative(&up.join(path), at))
            });
            // 2 起不再发布成 `yarn` 这个包，装来的 1.x 见到新格式的锁文件就不干了。
            let modern = major.is_some_and(|m| m > 1) || major.is_none() && !lock.is_empty();
            match (bundled, modern) {
                (Some(own), _) => (None, format!("node {own} install")),
                (None, true) => {
                    let newest = if lock.parse::<u32>().is_ok_and(|v| v < 8) { "3" } else { "4" };
                    (None, format!("npx -y @yarnpkg/cli-dist@{} install", pinned.unwrap_or(newest)))
                }
                (None, false) => (Some("yarn"), "yarn install".into()),
            }
        }
        cmd => (Some(cmd), format!("{cmd} install")),
    };
    Plan { at: at.to_owned(), tool, how }
}

/// 在 `from` 里运行时，这个文件怎么写。
fn relative(file: &Path, from: &Path) -> String {
    let shared = from.ancestors().position(|up| file.starts_with(up)).unwrap_or(0);
    let top = from.ancestors().nth(shared).unwrap_or(from);
    "../".repeat(shared) + &file.strip_prefix(top).unwrap_or(file).display().to_string().replace('\\', "/")
}

/// 文件开头几行里，`key` 后面写着的内容。锁文件可能有几 MB，格式版本总在最前面。
fn head(file: &Path, key: &str) -> String {
    let text = sys::read_text(file).unwrap_or_default();
    let value = text.lines().take(12).find_map(|line| line.strip_prefix(key));
    value.unwrap_or_default().split(" #").next().unwrap_or_default().trim().to_owned()
}

/// 能不能用 `npm ci`：它会先清空 `node_modules`，锁文件和声明对不上时还会失败。`dirs` 是一起装的几个目录。
fn clean_install(at: &Path, dirs: &[&Path]) -> bool {
    let empty = |dir: &Path| fs::read_dir(dir.join("node_modules")).map_or(true, |mut dir| dir.next().is_none());
    let lock = ["npm-shrinkwrap.json", "package-lock.json"].iter().find_map(|name| sys::read_text(&at.join(name)));
    let Some(lock) = lock.and_then(|text| serde_json::from_str::<Value>(&text).ok()) else { return false };
    let lists = ["dependencies", "devDependencies", "optionalDependencies"];
    let same = |dir: &Path| {
        let Some(doc) = package(dir) else { return false };
        let place = dir.strip_prefix(at).ok().and_then(Path::to_str).unwrap_or_default().replace('\\', "/");
        if let Some(packages) = lock["packages"].as_object() {
            let none = Value::Object(Default::default());
            let list = |doc: &Value, key: &str| doc.get(key).filter(|v| v.is_object()).unwrap_or(&none).clone();
            return packages
                .get(place.as_str())
                .is_some_and(|own| lists.iter().all(|key| list(own, key) == list(&doc, key)));
        }
        // 旧格式只列了装哪些，没有写各自的要求。
        let mut wanted = lists.iter().filter_map(|key| doc[*key].as_object()).flat_map(|list| list.keys());
        wanted.all(|name| lock["dependencies"].get(name).is_some())
    };
    [at].iter().chain(dirs).all(|dir| empty(dir) && same(dir))
}

/// `up` 的工作区里有没有写着 `dir`。
fn covers(up: &Path, dir: &Path) -> bool {
    let Some(place) = dir.strip_prefix(up).ok().and_then(Path::to_str) else { return false };
    let doc = package(up).unwrap_or_default();
    let list = doc["workspaces"].as_array().or_else(|| doc["workspaces"]["packages"].as_array());
    let mut list: Vec<String> = list.into_iter().flatten().filter_map(|v| v.as_str().map(str::to_owned)).collect();
    list.extend(yaml_list(&up.join("pnpm-workspace.yaml"), "packages:"));
    member(&list, place)
}

/// YAML 里最外层的一个列表，一行一项和写在方括号里的都认。
fn yaml_list(file: &Path, key: &str) -> Vec<String> {
    let text = sys::read_text(file).unwrap_or_default();
    let mut lines = text.lines().skip_while(|l| !l.starts_with(key));
    let first = lines.next().unwrap_or_default().strip_prefix(key).unwrap_or_default().trim();
    let clean = |item: &str| {
        let item = item.split(" #").next().unwrap_or_default();
        item.trim().trim_matches(['"', '\'']).to_owned()
    };
    if let Some(list) = first.strip_prefix('[') {
        return list.split(']').next().unwrap_or_default().split(',').map(clean).collect();
    }
    let inner = lines.filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'));
    inner.map_while(|l| l.trim_start().strip_prefix("- ")).map(clean).collect()
}

/// `packages/*`、`apps/**`、`!**/test` 这样的一组写法包不包括这个位置，后写的算数。
fn member(patterns: &[String], place: &str) -> bool {
    /// 把花括号展开。写法来自别人的仓库，几个长的连在一起就有上千万种，只要前面的一千种。
    fn expand(pattern: &str, depth: u8, out: &mut Vec<String>) {
        let parts = pattern.split_once('{').and_then(|(a, rest)| Some((a, rest.split_once('}')?)));
        let Some((lead, (list, tail))) = parts.filter(|_| depth < 3) else { return out.push(pattern.to_owned()) };
        for one in list.split(',') {
            if out.len() >= 1000 {
                return;
            }
            expand(&format!("{lead}{one}{tail}"), depth + 1, out);
        }
    }
    let every = |pattern: &str| {
        let mut out = Vec::new();
        expand(pattern, 0, &mut out);
        out
    };
    let place: Vec<&str> = place.split(['/', '\\']).collect();
    let part = |p: &&str, t: &&str| glob(p.as_bytes(), t.as_bytes(), |c| *c == b'*', |a, b| a == b);
    patterns.iter().filter(|pattern| pattern.len() < 4096).fold(false, |hit, pattern| {
        let (not, pattern) = pattern.strip_prefix('!').map_or((false, pattern.as_str()), |p| (true, p));
        let pattern = pattern.trim_start_matches("./").trim_end_matches('/');
        let whole = |p: &String| glob(&p.split('/').collect::<Vec<_>>(), &place, |p| *p == "**", part);
        if every(pattern).iter().any(whole) { !not } else { hit }
    })
}

/// 通配符匹配。写法来自别人的仓库，所以只回头到最近的一个通配符，写得再怪也很快。
fn glob<T>(pattern: &[T], text: &[T], star: impl Fn(&T) -> bool, same: impl Fn(&T, &T) -> bool) -> bool {
    let (mut p, mut t, mut back) = (0, 0, None);
    while t < text.len() {
        if pattern.get(p).is_some_and(&star) {
            back = Some((p, t));
            p += 1;
        } else if pattern.get(p).is_some_and(|one| same(one, &text[t])) {
            (p, t) = (p + 1, t + 1);
        } else if let Some((from, seen)) = back {
            (p, t, back) = (from + 1, seen + 1, Some((from, seen + 1)));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(star)
}

/// 用别的版本顶替了哪些包。写在这里的，装的和声明的本来就不一样。
fn overridden(at: &Path) -> String {
    let doc = package(at).unwrap_or_default();
    let lists = [&doc["overrides"], &doc["resolutions"], &doc["pnpm"]["overrides"]];
    let text = sys::read_text(&at.join("pnpm-workspace.yaml")).unwrap_or_default();
    let more = text.split_once("overrides:").map(|(_, rest)| rest.to_owned()).unwrap_or_default();
    lists.iter().filter(|v| v.is_object()).map(|v| v.to_string()).collect::<String>() + &more
}

fn node(host: &Host, root: &Path, parts: &[&Path], found: &mut Found, gaps: &mut Vec<Gap>) {
    // 同一个工作区里的几个子包，是一条命令一起装的。
    let mut tallies: BTreeMap<PathBuf, (Tally, Plan, Vec<&Path>)> = BTreeMap::new();
    let mut cache: HashMap<(PathBuf, String), Option<String>> = HashMap::new();
    for dir in parts {
        let Some(doc) = package(dir) else { continue };
        // 写在这里的，装不上也没关系。
        let spare = |name: &str| doc["optionalDependencies"].get(name).is_some();
        let list = |key: &str| -> Vec<(String, String, bool)> {
            let list = doc[key].as_object().into_iter().flatten().filter(|(name, _)| !spare(name));
            let dev = key == "devDependencies";
            list.filter_map(|(name, spec)| Some((name.clone(), spec.as_str()?.to_owned(), dev))).collect()
        };
        let deps = [list("dependencies"), list("devDependencies")].concat();
        if deps.is_empty() {
            continue;
        }
        host.absent(Runtime::Node, dir, gaps);
        let within = || dir.ancestors().take_while(|up| up.starts_with(root));
        let plan = plan(root, dir);
        let loose = overridden(&plan.at);
        let (tally, _, dirs) = tallies.entry(plan.at.clone()).or_insert_with(|| (Tally::default(), plan, Vec::new()));
        dirs.push(dir);
        // Yarn 的 PnP 不用 node_modules，也有人让 pnpm 装到别的目录，看不出装没装。
        let moved = |up: &Path| sys::read_text(&up.join(".npmrc")).is_some_and(|text| text.contains("modules-dir"));
        if within().any(|up| up.join(".pnp.cjs").exists() || moved(up)) {
            continue;
        }
        for (name, spec, dev) in deps {
            // 和 Node 一样逐级往上找。
            let version =
                dir.ancestors().take_while(|up| up.parent().is_some() && !host.home.starts_with(up)).find_map(|up| {
                    let place = up.join("node_modules");
                    let look = || place.join(&name).is_dir().then(|| pkgs::module(&place, &name).unwrap_or_default());
                    let version = cache.entry((up.to_owned(), name.clone())).or_insert_with(look).clone()?;
                    if let Some(list) = found.get_mut(up).filter(|_| is_name(&name) && !local(&place.join(&name))) {
                        list.insert(name.clone(), version.clone());
                    }
                    Some(version)
                });
            let spec = if loose.contains(&name) { "*" } else { &spec };
            tally.check(Runtime::Node, &name, spec, version.as_deref());
            if dev {
                tally.dev = (tally.dev.0 + 1, tally.dev.1 + usize::from(version.is_none()));
            }
        }
    }
    for (at, (mut tally, mut plan, dirs)) in tallies {
        tally.omit_dev();
        let Some(text) = tally.text("") else { continue };
        if let Some(cmd) = plan.tool {
            gaps.extend(tool(host, cmd, "", &at));
            #[cfg(windows)]
            if !host.has(cmd) {
                // 补装不会改 PATH，装好后重新盘点才能给出能照抄的完整路径。
                continue;
            }
        }
        if plan.how == "npm install" && clean_install(&at, &dirs) {
            plan.how = "npm ci".into();
        }
        let line = host.line(&plan.how);
        let (text, fix) = match host.fit(Runtime::Node, root, &at, &|_| true) {
            // 独立安装的管理器带着自己的 Node 路径。即使终端版本合适，也要把项目那份排在它前面。
            #[cfg(windows)]
            Fit::Plain
                if line.starts_with("$env:PATH = '")
                    && let Some(i) = host.installs.iter().find(|i| {
                        i.runtime == Runtime::Node && i.eligible() && host.current.get(&Runtime::Node) == Some(&i.exe)
                    }) =>
            {
                (text, win_node_with(host, i, &plan.how, &line))
            }
            Fit::Plain => (text, line),
            #[cfg(unix)]
            Fit::This(i) => {
                let bin = ui::arg(i.bin(), host.home);
                let how = if plan.how.starts_with("node ") {
                    // 自带的 Yarn 要用这一份 Node 来跑，不是终端里默认的那份。
                    format!("$PATH {}", plan.how)
                } else {
                    // 包管理器可能装在另一个目录里，原来写着的也要留着。
                    line.strip_prefix("PATH=").map_or_else(|| format!("$PATH {line}"), str::to_owned)
                };
                let how = how.strip_prefix(&format!("{bin}:")).unwrap_or(&how);
                (text, format!("PATH={bin}:{how}"))
            }
            #[cfg(windows)]
            Fit::This(i) => (text, win_node_with(host, i, &plan.how, &line)),
            Fit::Wait(first) => (format!("{text}；先装上 {first}"), String::new()),
        };
        gaps.push(Gap { kind: Miss::Deps, what: "Node 依赖".into(), text, fix, dir: at, spare: None });
    }
}

/// 链接到仓库里另一个子项目的，不是装来的包。pnpm、bun 的链接指向的还是某个 `node_modules`。
fn local(place: &Path) -> bool {
    #[cfg(unix)]
    {
        let linked = place.symlink_metadata().is_ok_and(|m| m.is_symlink());
        let real = || fs::canonicalize(place).unwrap_or_default();
        linked && !real().components().any(|c| c.as_os_str() == "node_modules")
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        let linked = place
            .symlink_metadata()
            .is_ok_and(|m| m.is_symlink() || (m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0);
        let real = || fs::canonicalize(place).map(sys::strip_verbatim).unwrap_or_default();
        linked && !real().components().any(|c| c.as_os_str().eq_ignore_ascii_case("node_modules"))
    }
}

fn urlsafe_mark(bytes: &[u8]) -> String {
    const SET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let hash = Sha256::digest(bytes);
    let bits = hash.iter().take(6).fold(0u64, |bits, byte| bits << 8 | u64::from(*byte));
    (0..8).map(|i| char::from(SET[(bits >> (42 - 6 * i) & 63) as usize])).collect()
}

/// Poetry 用来区分各个项目的 8 个字符：项目真实路径的 SHA-256，写成 base64 取开头。
fn poetry_mark(dir: &Path) -> String {
    #[cfg(unix)]
    {
        urlsafe_mark(dir.as_os_str().as_encoded_bytes())
    }
    #[cfg(windows)]
    {
        // Windows 上 Poetry 调 `os.path.normcase(os.path.realpath(cwd))`，统一转反斜杠与小写后再算哈希。
        let real = if dir.is_absolute() && dir.exists() { sys::real_path(dir) } else { win_clean_path(dir) };
        let norm = real.display().to_string().replace('/', "\\").to_lowercase();
        urlsafe_mark(norm.as_bytes())
    }
}

/// 有的工具把各个项目的虚拟环境集中放在别处，要按它们自己的规矩对上。对不上就会说“还没有虚拟环境”，
/// AI 又会去建一个。
pub(crate) fn stored<'a>(home: &Path, envs: &'a [Env], dir: &Path) -> Vec<&'a Env> {
    #[cfg(unix)]
    {
        // Poetry 的环境叫 `名字-标记-py3.12`。
        let mark = format!("-{}-py", poetry_mark(dir));
        // pyenv 的虚拟环境，名字写在 `.python-version` 里。
        let pinned = sys::read_text(&dir.join(".python-version")).unwrap_or_default();
        let pinned = pinned.split_whitespace().next();
        let mine = |e: &&Env| {
            // Pipenv 和 virtualenvwrapper 在环境里记着项目的位置。
            if let Some(noted) = noted(e) {
                return noted == dir;
            }
            let name = e.root.file_name().and_then(OsStr::to_str);
            name.is_some_and(|n| n.contains(&mark)) || name.is_some() && name == pinned && pkgs::pooled(&e.root)
        };
        // 解压来的包里也可以有一个自称是这个项目的环境。工具自己的目录都在家目录里，名字以点开头。
        let genuine = |e: &&Env| {
            let first = e.root.strip_prefix(home).ok().and_then(|rest| rest.components().next());
            e.here || first.is_some_and(|dir| dir.as_os_str().as_encoded_bytes().starts_with(b"."))
        };
        envs.iter().filter(|e| e.kind == Kind::Venv && !e.foreign).filter(genuine).filter(mine).collect()
    }
    #[cfg(windows)]
    {
        win_stored(home, envs, dir)
    }
}

/// 环境里记着的项目位置。
fn noted(e: &Env) -> Option<PathBuf> {
    let text = sys::read_text(&e.root.join(".project"))?;
    Some(sys::noted_path(&text).unwrap_or_default())
}

fn same_noted_dir(place: &Path, dir: &Path) -> bool {
    if place.as_os_str().is_empty() {
        return false;
    }
    #[cfg(unix)]
    {
        place == dir
    }
    #[cfg(windows)]
    {
        let norm = |p: &Path| {
            let real = if p.is_absolute() && p.exists() { sys::real_path(p) } else { win_clean_path(p) };
            real.display().to_string().replace('/', "\\").trim_end_matches('\\').to_lowercase()
        };
        norm(place) == norm(dir)
    }
}

/// 不专属于哪个项目的 Python：全局的、conda 的、单独放着的虚拟环境。
/// 里面依赖都齐全的话，项目多半就是用它跑的。
fn common(dir: &Path, e: &Env) -> bool {
    let beside = || project::is_marked(&e.root) || e.root.parent().is_some_and(project::is_marked);
    match e.kind {
        _ if e.foreign => false,
        Kind::Global | Kind::Conda => e.runtime == Runtime::Python,
        #[cfg(unix)]
        Kind::Venv => noted(e).is_none_or(|place| same_noted_dir(&place, dir)) && !beside(),
        #[cfg(windows)]
        Kind::Venv => {
            let _ = dir;
            noted(e).is_none() && !beside()
        }
        _ => false,
    }
}

/// 项目目录里别的虚拟环境：名字不常见的、direnv、conda、PyPy 建的。
pub(crate) fn inside(e: &Env, dir: &Path) -> bool {
    let Ok(place) = e.root.strip_prefix(dir) else { return false };
    // tox、nox 的是拿来跑测试的，缺不缺都不说明什么。
    let testing = place.iter().next().is_some_and(|name| name == ".tox" || name == ".nox");
    let near = place.components().count() <= 3 && !testing;
    // 直接建在项目目录里的（`python -m venv .`），它的上级已经不在项目里了。
    let nested =
        || e.root.ancestors().skip(1).take_while(|up| up.starts_with(dir) && *up != dir).any(project::is_marked);
    near && matches!(e.kind, Kind::Venv | Kind::Conda) && !nested()
}

/// uv 的工作区：锁文件和虚拟环境都在最上面那一层。
fn hub(root: &Path, dir: &Path) -> Option<PathBuf> {
    let covers = |up: &&Path| {
        let Some(doc) = table(&up.join("pyproject.toml")) else { return false };
        let Some(space) = doc.get("tool").and_then(|t| t.get("uv")?.get("workspace")) else { return false };
        let list = |key: &str| -> Vec<String> {
            let list = space.get(key).and_then(|v| v.as_array()).into_iter().flatten();
            list.filter_map(|v| v.as_str().map(str::to_owned)).collect()
        };
        let place = dir.strip_prefix(up).ok().and_then(Path::to_str).unwrap_or_default();
        place.is_empty() || member(&list("members"), place) && !member(&list("exclude"), place)
    };
    dir.ancestors().take_while(|up| up.starts_with(root)).find(covers).map(Path::to_owned)
}

fn table(file: &Path) -> Option<toml::Table> {
    sys::read_text(file)?.parse().ok()
}

/// `environment.yml` 里写着的环境名。
fn conda_name(dir: &Path) -> Option<String> {
    let text = ["environment.yml", "environment.yaml"].iter().find_map(|name| sys::read_text(&dir.join(name)))?;
    let name = text.lines().find_map(|l| l.strip_prefix("name:"))?.split(" #").next()?.trim();
    Some(name.trim_matches(['"', '\'']).to_owned())
}

/// 一条依赖：(名字, 版本要求)。
type Want = (String, String);

/// 只为没有其他包管理器约束的项目补充 npm 的位置，不把工作区的子项目当成独立项目。
#[cfg(windows)]
pub(crate) fn allows_npm(home: &Path, dir: &Path) -> bool {
    for up in dir.ancestors().take_while(|up| !home.starts_with(up)) {
        if up.join("pnpm-workspace.yaml").exists()
            || LOCKS.iter().any(|(file, tool)| *tool != "npm" && up.join(file).exists())
            || package(up)
                .and_then(|doc| doc["packageManager"].as_str().map(str::to_owned))
                .is_some_and(|s| s.split('@').next() != Some("npm"))
        {
            return false;
        }
        if up.join(".git").exists() {
            break;
        }
    }
    true
}

/// 清单只用直接声明做筛选，不追踪 requirements 里引用的文件，也不把声明原文拼进提示词。
pub(crate) fn agent_deps(rt: Runtime, dir: &Path) -> Vec<Want> {
    let mut deps = Vec::new();
    if rt == Runtime::Python {
        deps.extend(declared(dir).unwrap_or_default());
        if let Some(text) = sys::read_text(&dir.join("requirements.txt")) {
            deps.extend(text.lines().filter_map(|s| requirement(s.trim())));
        }
    } else if rt == Runtime::Node
        && let Some(doc) = package(dir)
    {
        for key in ["dependencies", "devDependencies"] {
            deps.extend(
                doc[key]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter_map(|(name, spec)| Some((name.clone(), spec.as_str()?.to_owned()))),
            );
        }
    }
    deps.retain(|(name, _)| pkgs::is_name(name));
    deps.truncate(256);
    deps
}

fn python(host: &Host, root: &Path, dir: &Path, gaps: &mut Vec<Gap>) {
    let has = |name: &str| dir.join(name).exists();
    let doc = table(&dir.join("pyproject.toml")).unwrap_or_default();
    let tools = |name: &str| doc.get("tool").and_then(|t| t.get(name));
    // pixi 有自己的一套锁文件和环境。
    if has("pixi.toml") || tools("pixi").is_some() {
        return;
    }
    let hub = hub(root, dir);
    let at = hub.as_deref().unwrap_or(dir);
    let list = has("requirements.txt");
    // 依赖写在 Poetry 自己的格式里，只有它读得懂。
    let poetry = doc.get("project").is_none_or(|p| p.get("dependencies").is_none())
        && tools("poetry").is_some_and(|t| t.get("dependencies").is_some());
    let locked = if hub.is_some() || has("uv.lock") {
        Some("uv")
    } else if has("poetry.lock") || poetry && !list {
        Some("poetry")
    } else {
        has("Pipfile").then_some("pipenv")
    };
    let listed = || requirements(&dir.join("requirements.txt"), &mut HashSet::new());
    let listed = if locked.is_none() && list { listed() } else { None };
    if locked.is_none() && list && listed.is_none() {
        return;
    }
    let Some(wants) = listed.or_else(|| declared(dir)).filter(|w| !w.is_empty()) else { return };
    host.absent(Runtime::Python, dir, gaps);
    let tally = |env: &Env| {
        let mut have: HashMap<String, &str> = HashMap::new();
        env.usable().for_each(|p| _ = have.entry(normal(&p.name)).or_insert(&p.version));
        let mut tally = Tally::default();
        wants
            .iter()
            .for_each(|(name, spec)| tally.check(Runtime::Python, name, spec, have.get(&normal(name)).copied()));
        tally
    };
    let drifted = |e: &Env| match venv::inspect(&e.root)?.damage? {
        venv::Damage::Drift { now } => Some(now),
        venv::Damage::BaseMissing => None,
    };
    // 自带解释器的，原来那份 Python 没了就启动不了，也接不到别的上去。
    let dead = |e: &Env| {
        venv::carries(&e.root) && venv::inspect(&e.root).is_some_and(|v| v.damage == Some(venv::Damage::BaseMissing))
    };
    let whole = |e: &&Env| e.exe.is_some() && !dead(e) && drifted(e).is_none() && tally(e).text("").is_none();
    // 虚拟环境可能是链接，盘点时记的是真实路径。
    let places = dir.ancestors().take_while(|up| up.starts_with(root));
    let near = places.flat_map(|up| scan::VENVS.map(|name| up.join(name)).into_iter().chain([up.to_owned()]));
    let near: Vec<(PathBuf, PathBuf)> = near.filter_map(|spot| Some((canonical_existing(&spot)?, spot))).collect();
    let mut own: Vec<&Env> = near.iter().filter_map(|(place, _)| host.envs.iter().find(|e| e.root == *place)).collect();
    own.extend(host.envs.iter().filter(|e| inside(e, dir)));
    own.extend(stored(host.home, host.envs, dir));
    let named = conda_name(dir).map(|name| Path::new("envs").join(name));
    own.extend(
        host.envs.iter().filter(|e| e.kind == Kind::Conda && named.as_ref().is_some_and(|n| e.root.ends_with(n))),
    );
    // 换过 Python 版本的，会留下几个，取齐全的那个。
    let own = own.iter().copied().find(|e| whole(e)).or(own.first().copied());
    // 跟着仓库来的不能照着用，里面的 python 可以是任何程序。先挪开，再照没有的来，什么都不会丢。
    let alien = own.filter(|e| e.foreign && !whole(e) || dead(e));
    let own = own.filter(|_| alien.is_none());
    let venv = at.join(".venv");
    let text = match own {
        Some(env) if env.exe.is_none() => Some("虚拟环境打不开了，它靠的 Python 已经不在".to_owned()),
        Some(env) => match drifted(env) {
            Some(now) => Some(format!("虚拟环境不能用了，它靠的 Python 换成了 {now}，里面的包要重新接上")),
            None => tally(env).text(""),
        },
        None if let Some(env) = alien => {
            let why = match env.foreign {
                true => "虚拟环境是提交在仓库里的，或者从别处搬来的，不能放心用",
                false => "虚拟环境打不开了，它靠的 Python 已经不在",
            };
            Some(format!("{why}，{} 个依赖要重新装", wants.len()))
        }
        None if host.envs.iter().filter(|e| common(dir, e)).any(|e| whole(&e)) => None,
        None if venv.symlink_metadata().is_ok() => {
            Some(format!(".venv 不是能用的虚拟环境，{} 个依赖没装", wants.len()))
        }
        None => Some(format!("还没有虚拟环境，{} 个依赖没装", wants.len())),
    };
    let Some(text) = text else { return };
    if let Some(cmd) = locked {
        gaps.extend(tool(host, cmd, "", at));
        #[cfg(windows)]
        if !host.has(cmd) {
            return;
        }
    }
    let what = |uv: bool| if list { "-r requirements.txt".to_owned() } else { listed_by_hand(&doc, uv) };
    let (text, fix) = match (own, locked) {
        (Some(env), _) if env.exe.is_none() || drifted(env).is_some() => {
            #[cfg(unix)]
            {
                (text, "codamend rescue".to_owned())
            }
            #[cfg(windows)]
            {
                (format!("{text}。请先备份并重建这个环境"), String::new())
            }
        }
        // 容器里用 root 建的，在外面改不了。
        (Some(env), _) if !sys::can_write(&env.root) => {
            (format!("{text}。它归别的账户所有，这里改不了"), String::new())
        }
        (Some(env), None) => (text, fill(host, dir, env, &what)),
        (Some(_), Some(cmd)) => (text, sync(host, cmd, None, hub.is_some())),
        (None, cmd) => {
            let (first, fix) = create(host, root, dir, cmd, hub.is_some(), &what);
            let spot = |e: &Env| near.iter().find(|(place, _)| *place == e.root).map(|(_, spot)| spot.clone());
            // 直接建在项目目录里的没法挪，另外建一个 `.venv` 就是。
            let apart = |e: &&Env| !at.starts_with(&e.root);
            let old = alien.filter(apart).map(|e| spot(e).unwrap_or_else(|| e.root.clone()));
            // 占着 `.venv` 这个名字的不挪开，新的建不出来，或者会混进里面原有的东西。
            let made = ["-m venv ", "uv venv", "uv sync"].iter().any(|cmd| fix.contains(cmd));
            #[cfg(windows)]
            let made = made || (cmd == Some("uv") || cmd.is_none() && host.has("uv"));
            let old = old.or_else(|| (made && venv.symlink_metadata().is_ok()).then(|| venv.clone()));
            let full = match old.filter(|_| !fix.is_empty()) {
                Some(old) => ui::CommandDialect::host().chain(&aside_cmd(host, at, &old), &fix),
                None => fix,
            };
            (format!("{text}{first}"), full)
        }
    };
    gaps.push(Gap { kind: Miss::Deps, what: "Python 依赖".into(), text, fix, dir: at.to_owned(), spare: None });
}

fn canonical_existing(path: &Path) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        fs::canonicalize(path).ok()
    }
    #[cfg(windows)]
    {
        fs::canonicalize(path).ok().map(sys::strip_verbatim)
    }
}

/// 在 `at` 里把 `old` 挪开的命令（Windows 使用 `Move-Item -LiteralPath ... -Destination ... -ErrorAction Stop`）。
fn aside_cmd(host: &Host, at: &Path, old: &Path) -> String {
    // PowerShell 5.1 在当前工作目录含 `[` 或 `]` 时解析相对 `-LiteralPath .venv` 会把 `$PWD` 当通配符展开而报错，此时改传完整路径。
    let has_brackets = cfg!(windows) && at.display().to_string().contains(['[', ']']);
    let short =
        old.strip_prefix(at).ok().filter(|p| !has_brackets && !p.to_string_lossy().starts_with('-')).unwrap_or(old);
    // 目标已经有了的话，`mv` / `Move-Item` 会把它放进那里面去。
    let mut free = format!("{}.old", short.display());
    while fs::symlink_metadata(at.join(&free)).is_ok() {
        free.push_str(".old");
    }
    ui::CommandDialect::host().move_aside(short, Path::new(&free), host.home)
}

/// `pyproject.toml` 里的依赖怎么交给 pip。
///
/// 没有写怎么构建的只是一个普通目录，`pip install -e .` 常常会失败，把依赖逐个写出来才稳妥。
fn listed_by_hand(doc: &toml::Table, uv: bool) -> String {
    if doc.contains_key("build-system") {
        return "-e .".into();
    }
    // 只有 uv 能直接读它。
    if uv {
        return "-r pyproject.toml".into();
    }
    let list = doc.get("project").and_then(|p| p.get("dependencies")?.as_array());
    let list: Vec<&str> = list.into_iter().flatten().filter_map(|v| v.as_str()).collect();
    let clean = |s: &&str| !s.is_empty() && !s.starts_with('-') && s.chars().all(|c| c == ' ' || c.is_ascii_graphic());
    if list.is_empty() || !list.iter().all(clean) {
        return "-e .".into();
    }
    #[cfg(unix)]
    {
        list.iter().map(|s| sys::quote(Path::new(s))).collect::<Vec<_>>().join(" ")
    }
    #[cfg(windows)]
    {
        // PowerShell 5.1 向原生 `.exe` 传递内含 `"` 的参数时会触发 `CommandLineToArgvW` 吞引号错误；
        // PEP 508 标记中 `"` 与 `'` 等价，统一转为单引号后再按 PowerShell 单引号字面量转义可兼容 PS 5.1 与 PS 7。
        if list.iter().any(|s| s.contains('"') && s.contains('\'')) {
            return "-e .".into();
        }
        list.iter()
            .map(|s| {
                let norm = if s.contains('"') { s.replace('"', "'") } else { (*s).to_owned() };
                sys::quote(Path::new(&norm))
            })
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// 往已有的虚拟环境里补装。
///
/// 一律写成 `python -m pip`：复制来的、改过名的项目里，`bin/pip` 指着的还是原来那个环境。
fn fill(host: &Host, dir: &Path, env: &Env, what: &dyn Fn(bool) -> String) -> String {
    let dialect = ui::CommandDialect::host();
    let raw_exe = env_python_path(env);
    let rel_exe = raw_exe.strip_prefix(dir).unwrap_or(&raw_exe);
    let call_exe = dialect.call_program(rel_exe, host.home);
    let arg_exe = ui::arg(rel_exe, host.home);
    if env.pkgs.iter().any(|p| p.name == "pip") {
        return format!("{call_exe} -m pip install {}", what(false));
    }
    // uv 建的环境里没有 pip。
    match (host.call)("uv") {
        Some(uv) => {
            let place = if env.root == dir {
                arg_exe
            } else {
                let root = clean_platform_path(&env.root);
                ui::arg(root.strip_prefix(dir).unwrap_or(&root), host.home)
            };
            let rest = format!("pip install --python {place} {}", what(true));
            join_tool_call(&uv, &rest)
        }
        None => {
            dialect.chain(&format!("{call_exe} -m ensurepip"), &format!("{call_exe} -m pip install {}", what(false)))
        }
    }
}

fn clean_platform_path(path: &Path) -> PathBuf {
    #[cfg(unix)]
    {
        path.to_owned()
    }
    #[cfg(windows)]
    {
        win_clean_path(path)
    }
}

fn env_python_path(env: &Env) -> PathBuf {
    #[cfg(unix)]
    {
        venv::python(&env.root)
    }
    #[cfg(windows)]
    {
        // Windows 上 conda 环境的解释器直接在根目录 `<env>\python.exe`，普通虚拟环境在 `<env>\Scripts\python.exe`。
        if env.kind == Kind::Conda {
            let exe = env.exe.clone().unwrap_or_else(|| env.root.join("python.exe"));
            win_clean_path(&exe)
        } else {
            win_clean_path(&venv::python(&env.root))
        }
    }
}

fn join_tool_call(spelled: &str, rest: &str) -> String {
    #[cfg(unix)]
    {
        format!("{spelled} {rest}")
    }
    #[cfg(windows)]
    {
        win_join_spelled(spelled, rest)
    }
}

/// 照锁文件安装。`exe` 是默认的 Python 不合要求时该用的那一份（位于参数位），`all` 是把工作区里各个成员的都装上。
fn sync(host: &Host, cmd: &str, exe: Option<&str>, all: bool) -> String {
    let run = (host.call)(cmd).unwrap_or_else(|| cmd.to_owned());
    let built = match (cmd, exe) {
        ("uv", _) => {
            let all = if all { " --all-packages" } else { "" };
            let exe = exe.map(|exe| format!(" --python {exe}")).unwrap_or_default();
            join_tool_call(&run, &format!("sync{all}{exe}"))
        }
        ("poetry", Some(exe)) => {
            let first = join_tool_call(&run, &format!("env use {exe}"));
            let second = join_tool_call(&run, "install");
            ui::CommandDialect::host().chain(&first, &second)
        }
        (_, None) => join_tool_call(&run, "install"),
        (_, Some(exe)) => join_tool_call(&run, &format!("install --python {exe}")),
    };
    #[cfg(windows)]
    if matches!(cmd, "poetry" | "pipenv") {
        // 外层终端若正激活着另一个项目的虚拟环境，Poetry 与 Pipenv 会直接往外层环境里装包。
        return ui::CommandDialect::host().chain("$env:VIRTUAL_ENV = $null", &built);
    }
    built
}

/// 建一个虚拟环境，再把依赖装进去：(要先做什么, 命令)。
fn create(
    host: &Host,
    root: &Path,
    dir: &Path,
    locked: Option<&str>,
    all: bool,
    what: &dyn Fn(bool) -> String,
) -> (String, String) {
    let dialect = ui::CommandDialect::host();
    let uv = (host.call)("uv").filter(|_| locked.is_none());
    let alone = uv.is_none() && locked.is_none();
    let fit = host.fit(Runtime::Python, root, dir, &|i| !alone || !i.lacks("no-venv"));
    // uv 可以自动下载 Python，不能绕过本机未验证副本需要用户先确认的规则。
    #[cfg(windows)]
    if let Fit::Wait(missing) = &fit
        && (uv.is_some() || locked == Some("uv"))
    {
        return (format!("；请先确认要用的 {missing}"), String::new());
    }
    // uv 会按项目写明的版本去找自己装的那几份。
    let by_itself = |i: &Install| i.owner.name == "uv" && (uv.is_some() || locked == Some("uv"));
    let picked = match &fit {
        Fit::This(i) if !by_itself(i) => Some(clean_platform_path(&i.exe)),
        _ => None,
    };
    let arg_exe = picked.as_deref().map(|p| ui::arg(p, host.home));
    let call_exe = picked.as_deref().map(|p| dialect.call_program(p, host.home));
    let mut first = String::new();
    let fix = match (locked, uv, fit) {
        // uv 缺哪个版本会自己去装。
        (Some("uv"), ..) => sync(host, "uv", arg_exe.as_deref(), all),
        (None, Some(uv), _) => {
            let exe = arg_exe.map(|exe| format!(" --python {exe}")).unwrap_or_default();
            // 不写明装到哪里，就会装进终端里正激活着的另一个环境。
            let step1 = join_tool_call(&uv, &format!("venv{exe}"));
            let step2 = join_tool_call(&uv, &format!("pip install --python .venv {}", what(true)));
            dialect.chain(&step1, &step2)
        }
        (_, _, Fit::Wait(missing)) => match host.fit(Runtime::Python, root, dir, &|_| true) {
            Fit::Wait(_) => {
                first = format!("；先装上 {missing}");
                String::new()
            }
            // 版本是对的，只是建不了虚拟环境：Debian 把它拆成了单独的一个包。
            #[cfg(unix)]
            Fit::Plain if Path::new("/usr/bin/apt-get").exists() => {
                let (sudo, what) = (sys::sudo(), what(false));
                format!(
                    "{sudo}apt-get install -y python3-venv && python3 -m venv .venv && .venv/bin/python -m pip install {what}"
                )
            }
            _ => {
                first = "；本机的 Python 建不了虚拟环境，先装一份完整的".into();
                "codamend install python".into()
            }
        },
        (Some(cmd), ..) => sync(host, cmd, arg_exe.as_deref(), all),
        _ => {
            #[cfg(unix)]
            let fallback_py = || Runtime::Python.command().to_owned();
            #[cfg(windows)]
            let fallback_py = || {
                // 未接入垫片且已知全局默认 Python 真实路径时直调该可执行文件，避免命中外层脏终端已激活的 `.venv\Scripts\python.exe`。
                if !host.attached
                    && let Some(exe) = host.current.get(&Runtime::Python).filter(|p| p.is_file())
                {
                    dialect.call_program(&win_clean_path(exe), host.home)
                } else {
                    Runtime::Python.command().to_owned()
                }
            };
            let python = call_exe.unwrap_or_else(fallback_py);
            let venv_py = clean_platform_path(&venv::python(Path::new(".venv")));
            let venv_py_call = dialect.call_program(&venv_py, host.home);
            dialect.chain(&format!("{python} -m venv .venv"), &format!("{venv_py_call} -m pip install {}", what(false)))
        }
    };
    (first, fix)
}

#[cfg(windows)]
fn win_clean_path(path: &Path) -> PathBuf {
    path.components().collect()
}

/// 将 `Host::call` 返回的命令写法与参数拼成合法的 Windows PowerShell 5.1 命令（引号首词补 `& `，前置 PATH 走 `; if ($?)`）。
#[cfg(windows)]
fn win_join_spelled(spelled: &str, rest: &str) -> String {
    if let Some(after) = spelled.strip_prefix("$env:PATH = '")
        && let Some((dirs, tail)) = after.split_once(";' + $env:PATH;")
    {
        let tail = tail.trim();
        let inner = tail.strip_prefix("if ($?) {").and_then(|s| s.strip_suffix('}')).map(str::trim).unwrap_or(tail);
        let full_inner = win_join_spelled(inner, rest);
        return format!("$env:PATH = '{dirs};' + $env:PATH; if ($?) {{ {full_inner} }}");
    }
    let head = if spelled.starts_with(['\'', '"']) { format!("& {spelled}") } else { spelled.to_owned() };
    if rest.is_empty() { head } else { format!("{head} {rest}") }
}

/// Windows 上当默认 Node 版本与项目声明不符时，指定本机另一份 `i` 执行装包命令。
#[cfg(windows)]
fn win_node_with(host: &Host, i: &Install, plan_how: &str, line: &str) -> String {
    let dialect = ui::CommandDialect::PowerShell;
    let bin_dir = win_clean_path(i.bin());
    let node_exe = win_clean_path(&i.exe);
    let npx_cli_js = || {
        ["node_modules/npm/bin/npx-cli.js", "lib/node_modules/npm/bin/npx-cli.js"]
            .into_iter()
            .map(|rel| i.root.join(rel))
            .find(|p| p.is_file())
    };
    if let Some(rest) = plan_how.strip_prefix("node ") {
        let node_call = dialect.call_program(&node_exe, host.home);
        return win_prepend_path_dedup(&bin_dir, &format!("{node_call} {rest}"));
    }
    if let Some(rest) = plan_how.strip_prefix("npm ") {
        if let Some(cli_js) = i.npm_cli_js() {
            let node_call = dialect.call_program(&node_exe, host.home);
            let js_arg = ui::arg(&win_clean_path(&cli_js), host.home);
            return win_prepend_path_dedup(&bin_dir, &format!("{node_call} {js_arg} {rest}"));
        }
        let npm_tool = win_clean_path(&i.tool("npm"));
        if npm_tool.is_file() {
            let npm_call = dialect.call_program(&npm_tool, host.home);
            return win_prepend_path_dedup(&bin_dir, &format!("{npm_call} {rest}"));
        }
    }
    if let Some(rest) = plan_how.strip_prefix("npx ") {
        if let Some(cli_js) = npx_cli_js() {
            let node_call = dialect.call_program(&node_exe, host.home);
            let js_arg = ui::arg(&win_clean_path(&cli_js), host.home);
            return win_prepend_path_dedup(&bin_dir, &format!("{node_call} {js_arg} {rest}"));
        }
        let npx_tool = win_clean_path(&i.tool("npx"));
        if npx_tool.is_file() {
            let npx_call = dialect.call_program(&npx_tool, host.home);
            return win_prepend_path_dedup(&bin_dir, &format!("{npx_call} {rest}"));
        }
    }
    win_prepend_path_dedup(&bin_dir, line)
}

#[cfg(windows)]
fn win_prepend_path_dedup(bin_dir: &Path, command: &str) -> String {
    let escaped = bin_dir.display().to_string().replace('\'', "''");
    if let Some(after) = command.strip_prefix("$env:PATH = '")
        && let Some((existing, tail)) = after.split_once(";' + $env:PATH;")
    {
        let tail = tail.trim();
        let inner = tail.strip_prefix("if ($?) {").and_then(|s| s.strip_suffix('}')).map(str::trim).unwrap_or(tail);
        let already = existing.split(';').next().is_some_and(|first| first.eq_ignore_ascii_case(&escaped));
        let merged = if already { existing.to_owned() } else { format!("{escaped};{existing}") };
        return format!("$env:PATH = '{merged};' + $env:PATH; if ($?) {{ {inner} }}");
    }
    format!("$env:PATH = '{escaped};' + $env:PATH; if ($?) {{ {command} }}")
}

/// Windows 上识别 Poetry（`%LocalAppData%\pypoetry\Cache\virtualenvs` / `%AppData%\pypoetry`）、
/// Pipenv（`%UserProfile%\.virtualenvs`）、Hatch（`%LocalAppData%\hatch\env\virtual`）与 pyenv-win 集中虚拟环境。
#[cfg(windows)]
fn win_stored<'a>(home: &Path, envs: &'a [Env], dir: &Path) -> Vec<&'a Env> {
    let real_dir = if dir.is_absolute() && dir.exists() { sys::real_path(dir) } else { win_clean_path(dir) };
    let raw_str = real_dir.display().to_string().replace('/', "\\");
    let marks = [poetry_mark(&real_dir), urlsafe_mark(raw_str.as_bytes())];
    let pipfile = real_dir.join("Pipfile");
    let pipfile_marks = dir.join("Pipfile").exists().then(|| {
        let pf_raw = pipfile.display().to_string().replace('/', "\\");
        [urlsafe_mark(pf_raw.to_lowercase().as_bytes()), urlsafe_mark(pf_raw.as_bytes())]
    });
    let pinned = sys::read_text(&dir.join(".python-version")).unwrap_or_default();
    let pinned = pinned.split_whitespace().next();
    let norm_slash = |p: &Path| {
        let real = if p.is_absolute() && p.exists() { sys::real_path(p) } else { win_clean_path(p) };
        real.display().to_string().replace('\\', "/").to_lowercase()
    };
    let is_win_pooled = |root: &Path| {
        if pkgs::pooled(root) {
            return true;
        }
        let s = norm_slash(root);
        [
            "/.virtualenvs/",
            "/pypoetry/cache/virtualenvs/",
            "/pypoetry/virtualenvs/",
            "/share/virtualenvs/",
            "/hatch/env/virtual/",
            "/.pyenv/versions/",
            "/.pyenv/pyenv-win/versions/",
        ]
        .iter()
        .any(|pool| s.contains(pool))
    };
    let mine = |e: &&Env| {
        if let Some(place) = noted(e) {
            return same_noted_dir(&place, &real_dir);
        }
        let Some(name) = e.root.file_name().and_then(OsStr::to_str) else { return false };
        if marks.iter().any(|m| name.contains(&format!("-{m}-py"))) {
            return true;
        }
        let root_norm = norm_slash(&e.root);
        if root_norm.contains("/hatch/env/virtual/") {
            let parent_name = e.root.parent().and_then(Path::file_name).and_then(OsStr::to_str);
            if marks.iter().any(|m| parent_name == Some(m.as_str()) || name.ends_with(&format!("-{m}"))) {
                return true;
            }
        }
        if let Some(pf_marks) = &pipfile_marks
            && (root_norm.contains("/.virtualenvs/") || root_norm.contains("/virtualenvs/"))
            && pf_marks.iter().any(|m| name.ends_with(&format!("-{m}")))
        {
            return true;
        }
        Some(name) == pinned && is_win_pooled(&e.root)
    };
    let home_norm = format!("{}/", norm_slash(home).trim_end_matches('/'));
    let real_user_home = sys::home_dir().map(|h| norm_slash(&h));
    let using_real_home = real_user_home.as_deref() == Some(home_norm.trim_end_matches('/'));
    let genuine = |e: &&Env| {
        if e.here {
            return true;
        }
        let p = norm_slash(&e.root);
        if let Some(rest) = p.strip_prefix(&home_norm)
            && (rest.starts_with('.')
                || [
                    "appdata/local/pypoetry/",
                    "appdata/roaming/pypoetry/",
                    "appdata/local/hatch/env/virtual/",
                    "appdata/local/pipenv/",
                    "appdata/local/virtualenv/",
                ]
                .iter()
                .any(|prefix| rest.starts_with(prefix)))
        {
            return true;
        }
        if using_real_home {
            for (var, subs) in [
                ("LOCALAPPDATA", &["pypoetry/", "hatch/env/virtual/", "pipenv/", "virtualenv/"][..]),
                ("APPDATA", &["pypoetry/"][..]),
            ] {
                if let Some(base) = sys::env(var) {
                    let base_norm = format!("{}/", norm_slash(Path::new(&base)).trim_end_matches('/'));
                    if let Some(rest) = p.strip_prefix(&base_norm)
                        && subs.iter().any(|sub| rest.starts_with(sub))
                    {
                        return true;
                    }
                }
            }
        }
        false
    };
    envs.iter().filter(|e| e.kind == Kind::Venv && !e.foreign).filter(genuine).filter(mine).collect()
}

/// `requirements.txt` 里的依赖，`-r` 引用的也算。`conda list -e` 导出的长得像，却不是给 pip 用的，不下结论。
///
/// `seen` 是已经读过的：几个文件可以互相引用，一行行都写着对方的话，读多少遍都读不完。
fn requirements(file: &Path, seen: &mut HashSet<PathBuf>) -> Option<Vec<Want>> {
    if seen.len() >= 50 || !seen.insert(sys::real_path(file)) {
        return None;
    }
    let text = sys::read_text(file)?.replace("\\\r\n", " ").replace("\\\n", " ");
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.split(" #").next().unwrap_or_default().trim();
        if line.starts_with('#') {
            continue;
        }
        let conda =
            |line: &str| line.split_once('=').is_some_and(|(name, rest)| is_name(name) && !rest.starts_with('='));
        if conda(line) {
            return None;
        }
        let other = ["--requirement", "-r"].iter().find_map(|flag| line.strip_prefix(flag));
        match other.map(|other| other.trim_start_matches(['=', ' ', '\t']).trim()) {
            Some(other) => out.extend(requirements(&file.with_file_name(other), seen).unwrap_or_default()),
            None => out.extend(requirement(line)),
        }
    }
    Some(out)
}

/// `pandas[excel]>=2.2,<3  # 注释` → `("pandas", ">=2.2,<3")`。带条件的不一定该装，跳过。
fn requirement(line: &str) -> Option<Want> {
    let line = line.split(" #").next()?.split(" --").next()?.trim();
    if line.contains(';') {
        return None;
    }
    let end = line.find(|c: char| !(c.is_ascii_alphanumeric() || "._-".contains(c))).unwrap_or(line.len());
    let (name, rest) = line.split_at(end);
    let rest = rest.trim();
    let rest = if rest.starts_with('[') { rest.split_once(']')?.1.trim() } else { rest };
    // 直接写路径、网址、选项的都没有名字。
    let named = name.starts_with(|c: char| c.is_ascii_alphanumeric()) && !rest.starts_with([':', '/', '+', '\\']);
    let spec = if rest.starts_with('@') { "" } else { rest.trim_matches(['(', ')']) };
    named.then(|| (name.to_owned(), spec.to_owned()))
}

/// `pyproject.toml`、`Pipfile` 里的依赖。
fn declared(dir: &Path) -> Option<Vec<Want>> {
    // 除了这些，别的都是条件：`python = "<3.8"`、`sys_platform = "== 'win32'"`。
    const PLAIN: &[&str] = &[
        "version",
        "extras",
        "index",
        "source",
        "git",
        "url",
        "path",
        "file",
        "ref",
        "rev",
        "tag",
        "branch",
        "subdirectory",
        "editable",
        "develop",
        "allow-prereleases",
    ];
    let wants = |t: &toml::Table| -> Vec<Want> {
        let want = |(name, value): (&String, &toml::Value)| {
            let spec = match value {
                toml::Value::String(spec) => spec.clone(),
                toml::Value::Table(t) if t.keys().all(|key| PLAIN.contains(&key.as_str())) => {
                    t.get("version").and_then(|v| v.as_str()).unwrap_or_default().to_owned()
                }
                // 分几种情况写的，也说不准该装哪一个。
                _ => return None,
            };
            (name != "python").then(|| (name.clone(), spec))
        };
        t.iter().filter_map(want).collect()
    };
    if let Some(doc) = table(&dir.join("pyproject.toml")) {
        if let Some(list) = doc.get("project").and_then(|p| p.get("dependencies")?.as_array()) {
            return Some(list.iter().filter_map(|v| requirement(v.as_str()?)).collect());
        }
        if let Some(list) = doc.get("tool").and_then(|t| t.get("poetry")?.get("dependencies")?.as_table()) {
            return Some(wants(list));
        }
    }
    Some(wants(table(&dir.join("Pipfile"))?.get("packages")?.as_table()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(path: PathBuf, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// 每个项目一行：`目录：缺口…`。
    #[cfg(unix)]
    fn show(home: &Path, installs: &[Install], envs: &[Env], tools: &[&str], dirs: &[&str]) -> Vec<String> {
        let dirs: Vec<PathBuf> = dirs.iter().map(|d| home.join(d)).collect();
        let modules: Vec<PathBuf> = dirs.iter().filter(|d| d.join("node_modules").exists()).cloned().collect();
        // 写成 `bun=~/x/bun` 的，表示它不在 PATH 里。
        let call = |cmd: &str| {
            let pairs = tools.iter().map(|t| t.split_once('=').unwrap_or((t, t)));
            pairs.into_iter().find(|(name, _)| *name == cmd).map(|(_, how)| how.to_owned())
        };
        // 第一份是终端里默认用的。
        let current = installs.iter().rev().map(|i| (i.runtime, i.exe.clone())).collect();
        let (npm_open, attached) = (!tools.contains(&"系统的"), tools.contains(&"接入了"));
        let host = Host { home, installs, envs, call: &call, npm_open, current: &current, attached };
        let (projects, _) = survey(&host, &dirs, &modules);
        let mut out: Vec<String> = projects
            .iter()
            .map(|p| {
                let name = p.root.strip_prefix(home).unwrap().display();
                let gaps: Vec<_> = p.gaps.iter().map(|g| format!("{} → {}", g.text, g.fix)).collect();
                format!("{name}：{}", gaps.join(" | "))
            })
            .collect();
        out.sort();
        out
    }

    #[cfg(unix)]
    #[test]
    fn reports_missing_node_things_once_per_project() {
        let home = fs::canonicalize(sys::temp_dir("needs-node")).unwrap();
        let installs = [Install::sample(Runtime::Node, "22.3.0", &home.join("n"))];
        let module = |dir: &str, name: &str, version: &str| {
            put(
                home.join(dir).join("node_modules").join(name).join("package.json"),
                &format!(r#"{{"version":"{version}"}}"#),
            );
        };
        // 齐全的：依赖装在上级目录，预发布版本和看不懂的写法都不算缺。
        put(home.join("ok/.git/HEAD"), "");
        put(
            home.join("ok/package.json"),
            r#"{"devDependencies":{"vite":"^5.1.0","rc":"^19.0.0","mine":"workspace:*"}}"#,
        );
        put(home.join("ok/packages/a/package.json"), r#"{"dependencies":{"@s/x":"~1.2.0","alias":"npm:other@^9"}}"#);
        [("vite", "5.4.0"), ("rc", "19.0.0-rc.1"), ("mine", "0.0.1"), ("@s/x", "1.2.9"), ("alias", "1.0.0")]
            .iter()
            .for_each(|(n, v)| module("ok", n, v));
        // 缺的：版本不对、少一个；示例目录里的不管。
        put(home.join("bad/.git/HEAD"), "");
        put(home.join("bad/.nvmrc"), "24.1.0\n");
        put(home.join("bad/pnpm-lock.yaml"), "");
        put(home.join("bad/package.json"), r#"{"dependencies":{"axios":"^1.6.0","zod":"3"}}"#);
        put(home.join("bad/packages/b/package.json"), r#"{"dependencies":{"left":"1"}}"#);
        put(home.join("bad/examples/demo/package.json"), r#"{"dependencies":{"never":"1"}}"#);
        module("bad", "axios", "0.27.2");
        module("bad/packages/b", "left", "1.0.0");
        // 一个都没装。
        put(home.join("new/package.json"), r#"{"dependencies":{"a":"1","b":"2"},"engines":{"node":">=30"}}"#);
        let dirs = ["ok", "ok/packages/a", "bad", "bad/packages/b", "bad/examples/demo", "new"];
        let want = [
            "bad：要用 Node.js 24.1.0，本机最高是 22.3.0 → codamend install node@24.1.0 | 要用 pnpm，本机没有 → npm install -g pnpm | \
             依赖里还缺 zod；版本不符：axios 要 ^1.6.0，装的是 0.27.2；先装上 Node.js 24.1.0 → ",
            "new：建议用 Node.js >=30，本机最高是 22.3.0 → codamend install | 依赖还没装，共 2 个 → npm install",
            "ok：",
        ];
        assert_eq!(show(&home, &installs, &[], &["npm"], &dirs), want);
        // 怎么装、怎么运行，要看这台机器上的情况。
        let one = |tools: &[&str]| show(&home, &installs, &[], tools, &["bad"]).concat();
        assert!(one(&["npm", "系统的"]).contains("本机没有 → npm install -g --prefix ~/.local pnpm |"));
        assert!(one(&[]).contains("要用 pnpm，本机没有 →  |"), "没有 npm，这条命令就运行不了");
        // 默认的那份不合要求，装依赖时要带上合适的；接入之后由垫片挑。
        let two = [&installs[0], &Install::sample(Runtime::Node, "24.1.0", &home.join("n24"))].map(Clone::clone);
        let last = |installs: &[Install], tools: &[&str]| {
            let text = show(&home, installs, &[], tools, &["bad"]).concat();
            text.rsplit("→ ").next().unwrap().to_owned()
        };
        assert_eq!(last(&two, &["pnpm"]), "PATH=~/n24/bin:$PATH pnpm install");
        assert_eq!(last(&two, &["pnpm=PATH=~/x:$PATH pnpm"]), "PATH=~/n24/bin:~/x:$PATH pnpm install");
        assert_eq!(last(&two, &["pnpm=PATH=~/n24/bin:$PATH pnpm"]), "PATH=~/n24/bin:$PATH pnpm install");
        assert_eq!(last(&two, &["pnpm=~/x/pnpm", "接入了"]), "~/x/pnpm install");
        // 有一份合适的，只是没有登记过：不用再下载。随便哪个仓库里带着的不算。
        let mut idle = Install::sample(Runtime::Node, "24.1.0", &home.join("my node"));
        idle.health = Health::Unverified;
        let reuse =
            |idle: &Install| show(&home, &[installs[0].clone(), idle.clone()], &[], &["pnpm"], &["bad"]).concat();
        let why = "本机有一份 24.1.0，没有运行过，说不准来路";
        let want = format!("要用 Node.js 24.1.0，{why} → codamend adopt '{}'", idle.root.display());
        assert!(reuse(&idle).contains(&want), "{}", reuse(&idle));
        idle.owner.kind = crate::model::OwnerKind::Project;
        assert!(reuse(&idle).contains("→ codamend install node@24.1.0"));
        // 一份 Node 都没有的机器。
        assert!(show(&home, &[], &[], &[], &["new"])[0].contains("建议用 Node.js >=30，本机没有 → codamend install"));
        put(home.join("bare/package.json"), r#"{"dependencies":{"a":"1"}}"#);
        let bare = "bare：要用 Node.js，本机没有 → codamend install node | 依赖还没装，共 1 个；先装上 Node.js → ";
        assert_eq!(show(&home, &[], &[], &[], &["bare"]), [bare]);
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn node_packages_are_installed_the_way_the_repository_expects() {
        let home = fs::canonicalize(sys::temp_dir("needs-how")).unwrap();
        let installs = [Install::sample(Runtime::Node, "22.3.0", &home.join("n"))];
        let file = |path: &str, text: &str| put(home.join(path), text);
        let deps = r#"{"dependencies":{"a":"1"}}"#;
        let whole = |dirs: &[&str]| show(&home, &installs, &[], &["npm", "pnpm", "yarn", "npx"], dirs).concat();
        let last = |dir: &str| whole(&[dir]).rsplit("→ ").next().unwrap().to_owned();
        // Yarn 2 起不再发布成 `yarn` 这个包；自己带着 Yarn 的仓库用自己的那份。
        file("berry/package.json", deps);
        file("berry/yarn.lock", "# yarn lockfile v1\n\n\na@1:\n  version \"1.0.0\"\n");
        assert_eq!(last("berry"), "yarn install");
        for (version, want) in [("8", "4"), ("6", "3")] {
            file("berry/yarn.lock", &format!("# 说明\n\n__metadata:\n  version: {version}\n  cacheKey: 10\n"));
            assert_eq!(last("berry"), format!("npx -y @yarnpkg/cli-dist@{want} install"));
        }
        let field = r#"{"packageManager":"yarn@4.9.1+sha512.ab","dependencies":{"a":"1"}}"#;
        file("berry/package.json", field);
        assert_eq!(last("berry"), "npx -y @yarnpkg/cli-dist@4.9.1 install");
        file("berry/.yarnrc.yml", "yarnPath: .yarn/releases/yarn-4.9.1.cjs\n");
        assert_eq!(last("berry"), "npx -y @yarnpkg/cli-dist@4.9.1 install", "写着却没有这个文件");
        file("berry/.yarn/releases/yarn-4.9.1.cjs", "");
        assert_eq!(last("berry"), "node .yarn/releases/yarn-4.9.1.cjs install");
        // 旧格式的 pnpm 锁文件，新版 pnpm 会丢开它。写明了用哪个包管理器的，不看留下来的旧锁文件。
        file("old/package.json", deps);
        for (lock, want) in [("5.4", "npx -y pnpm@7"), ("'6.0'", "npx -y pnpm@8"), ("'9.0'", "pnpm")] {
            file("old/pnpm-lock.yaml", &format!("lockfileVersion: {lock}\n"));
            assert_eq!(last("old"), format!("{want} install"));
        }
        file("old/package.json", r#"{"packageManager":"npm@10.2.0","dependencies":{"a":"1"}}"#);
        assert_eq!(last("old"), "npm install");
        file("old/package.json", r#"{"packageManager":"pnpm@8.1.0; id","dependencies":{"a":"1"}}"#);
        file("old/pnpm-lock.yaml", "lockfileVersion: '6.0'\n");
        assert_eq!(last("old"), "npx -y pnpm@8 install", "写法不正常的不能带进命令里");
        // `npm ci` 会清空已经装好的，锁文件跟不上声明时还会失败。
        let lock = |own: &str| format!(r#"{{"lockfileVersion":3,"packages":{{"":{own},"node_modules/a":{{}}}}}}"#);
        file("ci/package.json", deps);
        file("ci/package-lock.json", &lock(deps));
        assert_eq!(last("ci"), "npm ci");
        file("ci/package-lock.json", &lock(r#"{"dependencies":{"b":"1"}}"#));
        assert_eq!(last("ci"), "npm install");
        file("ci/package-lock.json", &lock(deps));
        file("ci/node_modules/kept/package.json", "{}");
        assert_eq!(last("ci"), "npm install");
        file("ci/package-lock.json", r#"{"lockfileVersion":1,"dependencies":{"a":{"version":"1.0.0"}}}"#);
        fs::remove_dir_all(home.join("ci/node_modules")).unwrap();
        assert_eq!(last("ci"), "npm ci");
        // 只装了运行时要用的，是故意的。
        file("prod/package.json", r#"{"dependencies":{"a":"1"},"devDependencies":{"x":"1","y":"1"}}"#);
        file("prod/node_modules/a/package.json", r#"{"version":"1.0.0"}"#);
        assert_eq!(whole(&["prod"]), "prod：");
        file("prod/node_modules/x/package.json", r#"{"version":"1.0.0"}"#);
        assert_eq!(whole(&["prod"]), "prod：依赖里还缺 y → npm install");
        // 既在这里又写成可选的，装不上也没关系。
        file("prod/package.json", r#"{"dependencies":{"a":"1","y":"1"},"optionalDependencies":{"y":"1"}}"#);
        assert_eq!(whole(&["prod"]), "prod：");
        // 工作区里的在最上面装一次；工作区没有写着的，是独立的项目。
        file("mono/.git/HEAD", "");
        file("mono/package.json", r#"{"workspaces":["packages/*","!packages/old"]}"#);
        file("mono/package-lock.json", "{}");
        ["packages/a", "packages/b", "packages/old", "site"]
            .iter()
            .for_each(|dir| file(&format!("mono/{dir}/package.json"), deps));
        let dirs = ["mono", "mono/packages/a", "mono/packages/b", "mono/packages/old", "mono/site"];
        let dirs: Vec<PathBuf> = dirs.iter().map(|dir| home.join(dir)).collect();
        let call = |cmd: &str| Some(cmd.to_owned());
        let current = BTreeMap::from([(Runtime::Node, installs[0].exe.clone())]);
        let (home_, attached) = (home.as_path(), false);
        let host = Host {
            home: home_,
            installs: &installs,
            envs: &[],
            call: &call,
            npm_open: true,
            current: &current,
            attached,
        };
        let gaps = survey(&host, &dirs, &[]).0.remove(0).gaps;
        let places: Vec<_> = gaps.iter().map(|g| (g.dir.strip_prefix(home.join("mono")).unwrap(), &*g.fix)).collect();
        let want = ["", "packages/old", "site"].map(|dir| (Path::new(dir), "npm install"));
        assert_eq!(places, want);
        // 用别的版本顶替了的，和声明的不一样是应该的。
        file("pnpm/package.json", deps);
        file("pnpm/node_modules/a/package.json", r#"{"version":"2.0.0"}"#);
        file("pnpm/pnpm-workspace.yaml", "packages: ['x']\n");
        assert_eq!(whole(&["pnpm"]), "pnpm：版本不符：a 要 1，装的是 2.0.0 → pnpm install");
        file("pnpm/pnpm-workspace.yaml", "packages:\n  - x\noverrides:\n  a: 2.0.0\n");
        assert_eq!(whole(&["pnpm"]), "pnpm：");
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn workspace_patterns_work_like_the_package_managers_do() {
        let hit = |list: &[&str], place| member(&list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(), place);
        assert!(hit(&["packages/*"], "packages/a") && !hit(&["packages/*"], "packages/a/b"));
        assert!(hit(&["./apps/**/"], "apps/a/b") && hit(&["**"], "x") && !hit(&["apps"], "apps/a"));
        assert!(hit(&["{apps,libs}/*-ui"], "libs/new-ui") && !hit(&["{apps,libs}/*-ui"], "libs/new"));
        assert!(!hit(&["packages/*", "!**/test"], "packages/test") && !hit(&[], "x"));
        // 别人仓库里写什么都有可能，不能因此卡住。
        let (hard, deep) =
            ("**/a*a*a*/".repeat(40) + "x", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/".repeat(60) + "y");
        assert!(!hit(&[&hard, &"{a,b}".repeat(60)], &deep));
        let many = format!("{{{}}}", (0..300).map(|n| n.to_string()).collect::<Vec<_>>().join(","));
        assert!(!hit(&[&many.repeat(3), &format!("{{a,b}}{}", "x".repeat(1 << 20))], "x") && hit(&[&many], "299"));
        assert_eq!(relative(Path::new("/r/.yarn/y.cjs"), Path::new("/r/a/b")), "../../.yarn/y.cjs");
    }

    #[cfg(unix)]
    #[test]
    fn reports_missing_python_things_and_how_to_get_them() {
        let home = fs::canonicalize(sys::temp_dir("needs-py")).unwrap();
        let env = |root: PathBuf, kind, list: &[(&str, &str)]| {
            fs::create_dir_all(&root).unwrap();
            let pkg = |(name, version): &(&str, &str)| Pkg {
                name: (*name).into(),
                version: (*version).into(),
                direct: true,
                size: 0,
                shared: false,
            };
            let pkgs: Vec<Pkg> = list.iter().chain(&[("pip", "24.0")]).map(pkg).collect();
            let exe = Some(root.join("bin/python"));
            Env { version: "3.12.1".into(), exe, reusable: true, ..Env::new(kind, Runtime::Python, root, pkgs) }
        };
        let all = "# 注释\nPyYAML>=6  # 说明\nscikit_learn[all]~=1.5.0 --hash=sha256:x\nwin; sys_platform == 'win32'\n-e .\n-rmore.txt  # 另一份\nx @ https://e.com/x.whl\n./local.whl\n";
        for dir in ["ok", "old", "none"] {
            put(home.join(dir).join("requirements.txt"), all);
            put(home.join(dir).join("more.txt"), "torch==2.1.0\n");
        }
        put(home.join("global/pyproject.toml"), "[project]\ndependencies = [\"six\"]\n");
        put(
            home.join("lock/pyproject.toml"),
            "[tool.poetry.dependencies]\npython = \"^3.10\"\nhttpx = \"^0.27\"\nmaybe = {version = \"1\", optional = true}\n",
        );
        put(home.join("lock/poetry.lock"), "");
        let whole = [("pyyaml", "6.0.2"), ("scikit-learn", "1.5.2"), ("torch", "2.1.0+cu118"), ("X", "1")];
        let envs = [
            env(home.join("ok/.venv"), Kind::Venv, &whole),
            env(
                home.join("old/.venv"),
                Kind::Venv,
                &[("pyyaml", "5.4"), ("scikit-learn", "1.5.0.post1"), ("torch", "2.1.0")],
            ),
            env(home.join("sys"), Kind::Global, &[("six", "1.17.0")]),
        ];
        let want = [
            "global：",
            "lock：要用 Poetry，本机没有 →  | 还没有虚拟环境，1 个依赖没装 → poetry install",
            "none：还没有虚拟环境，4 个依赖没装 → python3 -m venv .venv && .venv/bin/python -m pip install -r requirements.txt",
            "ok：",
            "old：依赖里还缺 x；版本不符：PyYAML 要 >=6，装的是 5.4 → .venv/bin/python -m pip install -r requirements.txt",
        ];
        let installs = [Install::sample(Runtime::Python, "3.12.1", &home.join("p"))];
        assert_eq!(show(&home, &installs, &envs, &[], &["ok", "old", "none", "global", "lock"]), want);
        let uv = show(&home, &installs, &envs, &["uv"], &["none"]);
        let uv_pip = "uv pip install --python .venv";
        assert!(uv[0].ends_with(&format!("→ uv venv && {uv_pip} -r requirements.txt")), "{uv:?}");
        // 项目写明的版本不是默认的那份，用错了建出来的环境就是错的。
        put(home.join("none/.python-version"), "3.10\n");
        let fix = |installs: &[Install], tools: &[&str], dir: &str| {
            let text = show(&home, installs, &[], tools, &[dir]).concat();
            text.rsplit("→ ").next().unwrap().to_owned()
        };
        let mut two = [&installs[0], &Install::sample(Runtime::Python, "3.10.4", &home.join("p10"))].map(Clone::clone);
        let pip = ".venv/bin/python -m pip install -r requirements.txt";
        assert_eq!(fix(&two, &[], "none"), format!("~/p10/bin/python3 -m venv .venv && {pip}"));
        let line = format!("uv venv --python ~/p10/bin/python3 && {uv_pip} -r requirements.txt");
        assert_eq!(fix(&two, &["uv"], "none"), line);
        assert_eq!(fix(&two, &["接入了"], "none"), format!("python3 -m venv .venv && {pip}"));
        let text = show(&home, &installs, &[], &[], &["none"]).concat();
        assert!(text.ends_with("4 个依赖没装；先装上 Python 3.10 → "), "{text}");
        put(home.join("lock/.python-version"), "3.10\n");
        assert_eq!(fix(&two, &["poetry"], "lock"), "poetry env use ~/p10/bin/python3 && poetry install");
        fs::remove_file(home.join("lock/.python-version")).unwrap();
        // 建不了虚拟环境的那份不能用。
        fs::remove_file(home.join("none/.python-version")).unwrap();
        two[0].health = Health::Ok { notes: vec!["no-venv".into()] };
        assert_eq!(fix(&two, &[], "none"), format!("~/p10/bin/python3 -m venv .venv && {pip}"));
        // 没有写怎么构建的，装不了它自己，只装它的依赖。
        let deps = "[project]\ndependencies = ['six>=1.0', 'uvicorn[standard]; python_version < \"4\"']\n";
        put(home.join("plain/pyproject.toml"), deps);
        let list = "'six>=1.0' 'uvicorn[standard]; python_version < \"4\"'";
        let pip = ".venv/bin/python -m pip install";
        assert_eq!(fix(&installs, &[], "plain"), format!("python3 -m venv .venv && {pip} {list}"));
        assert_eq!(fix(&installs, &["uv"], "plain"), format!("uv venv && {uv_pip} -r pyproject.toml"));
        put(home.join("plain/pyproject.toml"), &format!("{deps}[build-system]\nrequires = []\n"));
        assert_eq!(fix(&installs, &["uv"], "plain"), format!("uv venv && {uv_pip} -e ."));
        // 环境放在项目外面的：缺了要说，但不能叫人再建一个。只是同名的，不知道是不是它的，不能叫人去改。
        let pool = home.join(".virtualenvs/none");
        let outside = [env(pool.clone(), Kind::Venv, &whole[..3])];
        assert!(show(&home, &installs, &outside, &[], &["none"])[0].contains("还没有虚拟环境"));
        // 解压来的包里也有一个，写着“你在哪个目录里，我就是哪个项目的”。
        put(pool.join(".project"), "/proc/self/cwd");
        assert!(show(&home, &installs, &outside, &[], &["none"])[0].contains("还没有虚拟环境"));
        put(pool.join(".project"), "/somewhere/else");
        assert!(show(&home, &installs, &outside, &[], &["none"])[0].contains("还没有虚拟环境"));
        put(pool.join(".project"), &home.join("none").display().to_string());
        let want = "none：依赖里还缺 x → ~/.virtualenvs/none/bin/python -m pip install -r requirements.txt";
        assert_eq!(show(&home, &installs, &outside, &[], &["none"]), [want]);
        // 放在别处、又不是在那里建出来的，自称是哪个项目的都不算。
        let far = home.join("unpacked/.virtualenvs/none");
        put(far.join(".project"), &home.join("none").display().to_string());
        let mut far = env(far, Kind::Venv, &whole[..3]);
        assert!(show(&home, &installs, &[far.clone()], &[], &["none"])[0].contains("还没有虚拟环境"));
        far.here = true;
        assert!(show(&home, &installs, &[far], &[], &["none"])[0].contains("依赖里还缺 x"));
        let place = format!(".cache/pypoetry/virtualenvs/app-{}-py3.12", poetry_mark(&home.join("lock")));
        let done = [env(home.join(place), Kind::Venv, &[("httpx", "0.27.2")])];
        assert_eq!(show(&home, &installs, &done, &["poetry"], &["lock"]), ["lock："]);
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn finds_the_environment_wherever_it_is() {
        let home = fs::canonicalize(sys::temp_dir("needs-env")).unwrap();
        let installs = [Install::sample(Runtime::Python, "3.12.1", &home.join("p"))];
        let env = |place: &str, kind, names: &[&str]| {
            let root = home.join(place);
            fs::create_dir_all(&root).unwrap();
            let pkg = |name: &&str| Pkg {
                name: (*name).into(),
                version: "1.0.0".into(),
                direct: true,
                size: 0,
                shared: false,
            };
            let exe = Some(root.join("bin/python"));
            Env { exe, ..Env::new(kind, Runtime::Python, root, names.iter().map(pkg).collect()) }
        };
        put(home.join("app/requirements.txt"), "six\n");
        let fine = |envs: &[Env]| show(&home, &installs, envs, &["uv"], &["app"]).concat() == "app：";
        let places = [
            ("app/myenv", Kind::Venv),
            ("app/.direnv/python-3.13", Kind::Venv),
            ("app/.conda", Kind::Conda),
            ("miniforge3/envs/any", Kind::Conda),
            ("miniforge3", Kind::Global),
            ("venvs/shared", Kind::Venv),
        ];
        places.iter().for_each(|(place, kind)| assert!(fine(&[env(place, *kind, &["six"])]), "{place}"));
        // 直接建在项目目录里的：`cd app && python -m venv .`。写成 `/bin/python` 就装进系统里去了。
        assert!(fine(&[env("app", Kind::Venv, &["six"])]));
        let text = |envs: &[Env], tools: &[&str]| show(&home, &installs, envs, tools, &["app"]).concat();
        let here = [env("app", Kind::Venv, &["pip"])];
        assert!(text(&here, &["uv"]).ends_with("→ bin/python -m pip install -r requirements.txt"));
        let bare = [env("app", Kind::Venv, &[])];
        assert!(text(&bare, &["uv"]).ends_with("→ uv pip install --python bin/python -r requirements.txt"));
        let again = "→ bin/python -m ensurepip && bin/python -m pip install -r requirements.txt";
        assert!(text(&bare, &[]).ends_with(again), "{}", text(&bare, &[]));
        // 跟着仓库来的不能用。`.venv` 能挪开；直接在项目目录里的挪不了，另外建一个就是。
        let alien = |place: &str, kind| [Env { foreign: true, ..env(place, kind, &["pip"]) }];
        let made = "uv venv && uv pip install --python .venv -r requirements.txt";
        assert!(text(&alien("app/env", Kind::Conda), &["uv"]).ends_with(&format!("→ mv env env.old && {made}")));
        assert!(text(&alien("app", Kind::Venv), &["uv"]).ends_with(&format!("→ {made}")));
        assert!(!fine(&[Env { foreign: true, ..env("elsewhere/shared", Kind::Venv, &["six"]) }]), "别处的也不能指望");
        // 装给某个工具自用的、测试时临时建的、别的项目的，都不算它的。
        put(home.join("other/requirements.txt"), "six\n");
        put(home.join("app/sub/requirements.txt"), "six\n");
        let others = [("tools/ruff", Kind::Tool), ("other/.venv", Kind::Venv), ("app/sub/.venv", Kind::Venv)];
        others.iter().for_each(|(place, kind)| assert!(!fine(&[env(place, *kind, &["six"])]), "{place}"));
        let gone = show(&home, &installs, &[env("app/.tox/py312", Kind::Venv, &[])], &["uv"], &["app"]).concat();
        assert!(gone.contains("还没有虚拟环境"), "{gone}");
        // 借用系统里的包。
        let mut open = env("app/.venv", Kind::Venv, &[]);
        open.borrowed = env("x", Kind::Global, &["six"]).pkgs;
        assert!(fine(&[open]));
        // conda 环境的名字写在 environment.yml 里。
        put(home.join("app/environment.yaml"), "name: \"ml\"  # 说明\n");
        let named = [env("miniforge3/envs/ml", Kind::Conda, &["pip"])];
        let text = show(&home, &installs, &named, &["uv"], &["app"]).concat();
        assert_eq!(
            text,
            "app：依赖还没装，共 1 个 → ~/miniforge3/envs/ml/bin/python -m pip install -r requirements.txt"
        );
        // uv 的工作区：几个成员共用一个环境，在最上面装一次。
        put(home.join("uv/pyproject.toml"), "[tool.uv.workspace]\nmembers = ['libs/*']\nexclude = ['libs/old']\n");
        put(home.join("uv/.git/HEAD"), "");
        for name in ["a", "b", "old"] {
            put(home.join(format!("uv/libs/{name}/pyproject.toml")), "[project]\ndependencies = ['six']\n");
        }
        let text = show(&home, &installs, &[], &["uv"], &["uv/libs/a", "uv/libs/b", "uv/libs/old"]).concat();
        let member = "还没有虚拟环境，1 个依赖没装 → uv sync --all-packages";
        let alone = "还没有虚拟环境，1 个依赖没装 → uv venv && uv pip install --python .venv -r pyproject.toml";
        assert_eq!(text, format!("uv：{member} | {alone}"));
        // 只用 Poetry 的写法声明的，别的工具读不懂。
        put(home.join("poem/pyproject.toml"), "[tool.poetry.dependencies]\nsix = '*'\nwin = [{version = '1'}]\n");
        let text = show(&home, &installs, &[], &["poetry"], &["poem"]).concat();
        assert_eq!(text, "poem：还没有虚拟环境，1 个依赖没装 → poetry install");
        // conda 导出的清单不是给 pip 用的。
        put(home.join("list/requirements.txt"), "# platform: linux-64\nsix=1.17.0=pyh_0\n");
        assert_eq!(show(&home, &installs, &[], &[], &["list"]), ["list："]);
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn what_came_with_the_repository_is_moved_aside_instead_of_used() {
        let home = fs::canonicalize(sys::temp_dir("needs-alien")).unwrap();
        let installs = [Install::sample(Runtime::Python, "3.12.1", &home.join("p"))];
        put(home.join("app/requirements.txt"), "six\nrich\n");
        let env = |place: &str, names: &[&str]| {
            let pkg = |name: &&str| Pkg {
                name: (*name).into(),
                version: "1.0.0".into(),
                direct: true,
                size: 0,
                shared: false,
            };
            let root = home.join(place);
            put(root.join("bin/python"), "");
            let list = names.iter().map(pkg).collect();
            Env {
                exe: Some(root.join("bin/python")),
                foreign: true,
                ..Env::new(Kind::Venv, Runtime::Python, root, list)
            }
        };
        let ask = |envs: &[Env], tools: &[&str]| show(&home, &installs, envs, tools, &["app"]).concat();
        let why = "虚拟环境是提交在仓库里的，或者从别处搬来的，不能放心用，2 个依赖要重新装";
        let alien = [env("app/.venv", &["six"])];
        let pip = "python3 -m venv .venv && .venv/bin/python -m pip install -r requirements.txt";
        assert_eq!(ask(&alien, &[]), format!("app：{why} → mv .venv .venv.old && {pip}"));
        let uv = "uv venv && uv pip install --python .venv -r requirements.txt";
        assert_eq!(ask(&alien, &["uv"]), format!("app：{why} → mv .venv .venv.old && {uv}"));
        // 该有的都有，说明用得好好的，不去打扰。
        assert_eq!(ask(&[env("app/.venv", &["six", "rich"])], &[]), "app：");
        // 本来就不是虚拟环境的也要挪开，不然新的建不出来。
        let text = ask(&[], &[]);
        assert_eq!(text, format!("app：.venv 不是能用的虚拟环境，2 个依赖没装 → mv .venv .venv.old && {pip}"));
        // `.venv` 是个链接的，挪开的是链接。
        fs::rename(home.join("app/.venv"), home.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(home.join("elsewhere"), home.join("app/.venv")).unwrap();
        assert_eq!(ask(&[env("elsewhere", &[])], &[]), format!("app：{why} → mv .venv .venv.old && {pip}"));
        // 上次挪开的还在。
        fs::create_dir_all(home.join("app/.venv.old")).unwrap();
        assert_eq!(ask(&[env("elsewhere", &[])], &[]), format!("app：{why} → mv .venv .venv.old.old && {pip}"));
        // 名字特别的，写出来不能变成选项。
        fs::remove_file(home.join("app/.venv")).unwrap();
        let odd = ask(&[env("app/-t", &[])], &[]);
        assert!(odd.contains(&format!("→ mv ~/app/-t ~/app/-t.old && {pip}")), "{odd}");
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn poetry_marks_are_computed_like_poetry_does() {
        // base64.urlsafe_b64encode(hashlib.sha256(b"/home/me/shop").digest())[:8]
        assert_eq!(poetry_mark(Path::new("/home/me/shop")), "SmjHJqoF");
        assert_eq!(poetry_mark(Path::new("/srv/app")), "2uZo5AhP");
    }

    #[test]
    fn only_known_commands_can_run_with_one_click() {
        #[cfg(unix)]
        assert!(simple("npm install -g pnpm") && simple("npm install -g --prefix ~/.local pnpm"));
        #[cfg(windows)]
        {
            for name in ["pnpm", "uv", "yarn"] {
                assert_eq!(simple_tool(&format!("codamend install --tool {name}")), Some(name));
            }
            for text in ["npm install -g pnpm", "codamend install --tool bun", "codamend install --tool uv --system"] {
                assert!(!simple(text));
            }
        }
        for text in [
            "",
            "npm install -g left-pad",
            "npm install -g pnpm; id",
            "curl -LsSf https://astral.sh/uv/install.sh | sh",
        ] {
            assert!(!simple(text), "{text}");
        }
    }

    #[test]
    fn worktrees_belong_to_their_repository() {
        let home = fs::canonicalize(sys::temp_dir("needs-tree")).unwrap();
        put(home.join("tree/.git"), "gitdir: /srv/main/.git/worktrees/tree\n");
        put(home.join("sub/.git"), "gitdir: ../main/.git/modules/sub\n");
        put(home.join("bare/.git"), "gitdir: /srv/main.git/worktrees/bare\n");
        assert_eq!(repo_of(&home.join("tree")), Path::new("/srv/main"));
        assert_eq!(repo_of(&home.join("bare")), Path::new("/srv/main.git"));
        assert_eq!(repo_of(&home.join("sub")), home.join("sub"));
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn copies_on_a_backup_disk_belong_to_the_original() {
        let project =
            |root: &str| Project { root: root.into(), repo: root.into(), at: 0, uses: Vec::new(), gaps: Vec::new() };
        let mut list =
            ["/home/u/shop", "/backup/daily.0/home/u/shop", "/backup/daily.1/home/u/shop", "/srv/shop"].map(project);
        group_backups(&mut list);
        let repos = list.map(|p| p.repo.display().to_string());
        assert_eq!(repos, ["/home/u/shop", "/home/u/shop", "/home/u/shop", "/srv/shop"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_home_directory_kept_in_git_is_not_a_project() {
        let home = fs::canonicalize(sys::temp_dir("needs-home")).unwrap();
        put(home.join(".git/HEAD"), "");
        put(home.join("work/app/web/package.json"), "{}");
        put(home.join("work/app/package.json"), "{}");
        assert_eq!(show(&home, &[], &[], &[], &["work/app/web", "work/app"]), ["work/app："]);
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(windows)]
    mod win {
        use std::process::Command;

        use super::*;

        fn clean_temp(tag: &str) -> PathBuf {
            sys::real_path(&sys::temp_dir(tag))
        }

        /// 用本机 `powershell.exe -NoProfile` 的官方 AST 解析器批量校验生成的每条补缺命令：
        /// 1. 0 语法错误；
        /// 2. 严禁出现 `~`、`&&`、`python3`、`pip.cmd`/`pip3.cmd`、`unset `；
        /// 3. 严禁出现裸 `;`（任何多语句块的后续语句必须是 `if ($?) { ... }`）；
        /// 4. 命令首词若是带引号路径必须带调用符 `&`，所有参数位元素严禁以 `&` 开头。
        fn assert_ps51_clean(commands: &[String]) {
            let mut non_empty = Vec::new();
            for cmd in commands.iter().filter(|c| !c.is_empty()) {
                assert!(!cmd.contains('~'), "Windows 命令严禁含 `~`: {cmd}");
                assert!(!cmd.contains("&&"), "PS 5.1 命令严禁含 `&&`: {cmd}");
                let lower = cmd.to_ascii_lowercase();
                assert!(
                    !lower.contains("pip.cmd") && !lower.contains("pip3.cmd"),
                    "Windows 命令严禁调 `pip.cmd`: {cmd}"
                );
                assert!(!lower.contains("unset "), "Windows 命令严禁用 `unset`: {cmd}");
                non_empty.push(cmd.clone());
            }
            if non_empty.is_empty() {
                return;
            }
            let payload = serde_json::to_string(&non_empty).unwrap();
            let dir = clean_temp("ps-ast");
            let json_file = dir.join("cmds.json");
            fs::write(&json_file, payload).unwrap();
            let script = r#"
param([string]$JsonPath)
$ErrorActionPreference = 'Stop'
$raw = [System.IO.File]::ReadAllText($JsonPath, [System.Text.Encoding]::UTF8)
$cmds = ConvertFrom-Json $raw
foreach ($cmd in $cmds) {
    $tokens = $null
    $errors = $null
    $ast = [System.Management.Automation.Language.Parser]::ParseInput($cmd, [ref]$tokens, [ref]$errors)
    if ($errors.Count -gt 0) {
        $msg = ($errors | ForEach-Object { $_.Message }) -join '; '
        throw "AST 语法错误 [$msg]: $cmd"
    }
    $blocks = $ast.FindAll({ param($n) $n -is [System.Management.Automation.Language.StatementBlockAst] }, $true)
    foreach ($b in $blocks) {
        if ($b.Statements.Count -gt 1) {
            for ($i = 1; $i -lt $b.Statements.Count; $i++) {
                $st = $b.Statements[$i]
                if (-not ($st -is [System.Management.Automation.Language.IfStatementAst])) {
                    throw "检测到裸分号串联（第 $i 句不是 if (`$?)）: $cmd"
                }
                $cond = $st.Clauses[0].Item1.Extent.Text.Trim()
                if ($cond -ne '$?') {
                    throw "if 条件不是 `$? (实际: $cond): $cmd"
                }
            }
        }
    }
    $callAsts = $ast.FindAll({ param($n) $n -is [System.Management.Automation.Language.CommandAst] }, $true)
    foreach ($ca in $callAsts) {
        $first = $ca.CommandElements[0]
        $firstText = $first.Extent.Text
        if (($firstText.StartsWith("'") -or $firstText.StartsWith('"')) -and $ca.InvocationOperator -ne [System.Management.Automation.Language.TokenKind]::Ampersand) {
            throw "命令位引号路径缺少前置 `& `: $cmd"
        }
        $leaf = [System.IO.Path]::GetFileName(($firstText.Trim("'", '"'))).ToLowerInvariant()
        if ($leaf -eq 'python3' -or $leaf -eq 'python3.exe') {
            throw "Windows 命令严禁调用 `python3`: $cmd"
        }
        for ($i = 1; $i -lt $ca.CommandElements.Count; $i++) {
            $argText = $ca.CommandElements[$i].Extent.Text.Trim()
            if ($argText -eq '&' -or $argText.StartsWith("& '") -or $argText.StartsWith('& "')) {
                throw "参数位误加了 `&`: $argText in $cmd"
            }
        }
    }
}
"#;
            let ps_file = dir.join("check.ps1");
            fs::write(&ps_file, format!("\u{feff}{script}")).unwrap();
            let out = Command::new("powershell.exe")
                .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
                .arg(&ps_file)
                .arg(&json_file)
                .output()
                .unwrap();
            let _ = fs::remove_dir_all(&dir);
            assert!(
                out.status.success(),
                "PowerShell 5.1 AST 校验失败:\nSTDOUT: {}\nSTDERR: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }

        fn survey_projects(
            home: &Path,
            installs: &[Install],
            envs: &[Env],
            tools: &[&str],
            dirs: &[&str],
        ) -> Vec<Project> {
            let dirs: Vec<PathBuf> = dirs.iter().map(|d| win_clean_path(&home.join(d))).collect();
            let modules: Vec<PathBuf> = dirs.iter().filter(|d| d.join("node_modules").exists()).cloned().collect();
            let call = |cmd: &str| {
                let pairs = tools.iter().map(|t| t.split_once('=').unwrap_or((t, t)));
                pairs.into_iter().find(|(name, _)| *name == cmd).map(|(_, how)| how.to_owned())
            };
            let current = installs.iter().rev().map(|i| (i.runtime, i.exe.clone())).collect();
            let (npm_open, attached) = (!tools.contains(&"系统的"), tools.contains(&"接入了"));
            let host = Host { home, installs, envs, call: &call, npm_open, current: &current, attached };
            let (mut projects, _) = survey(&host, &dirs, &modules);
            projects.sort_by(|a, b| a.root.cmp(&b.root));
            let cmds: Vec<String> =
                projects.iter().flat_map(|p| &p.gaps).flat_map(|g| [g.fix.clone(), g.command(home, None)]).collect();
            assert_ps51_clean(&cmds);
            projects
        }

        #[test]
        fn windows_python_commands_centralized_venvs_and_complex_paths() {
            // 验证 Poetry 哈希与 Python `os.path.normcase` 完全一致。
            assert_eq!(poetry_mark(Path::new(r"C:\Users\Alice\MyApp")), "HYbqVcnZ");
            assert_eq!(poetry_mark(Path::new(r"c:/users/alice/myapp")), "HYbqVcnZ");

            let home = clean_temp("win-needs-py");
            let py312 = Install::sample(Runtime::Python, "3.12.6", &home.join("Python312"));
            let py310_complex = Install::sample(
                Runtime::Python,
                "3.10.11",
                &win_clean_path(&home.join("运行时 (x86)/it's [v1] Python310")),
            );
            let env_at = |root: PathBuf, kind, list: &[(&str, &str)], with_pip: bool| {
                let root = win_clean_path(&root);
                fs::create_dir_all(&root).unwrap();
                let pkg = |(name, version): &(&str, &str)| Pkg {
                    name: (*name).into(),
                    version: (*version).into(),
                    direct: true,
                    size: 0,
                    shared: false,
                };
                let base: &[(&str, &str)] = if with_pip { &[("pip", "24.0")] } else { &[] };
                let pkgs: Vec<Pkg> = list.iter().chain(base).map(pkg).collect();
                let exe =
                    Some(if kind == Kind::Conda { root.join("python.exe") } else { root.join(r"Scripts\python.exe") });
                Env { version: "3.12.6".into(), exe, reusable: true, ..Env::new(kind, Runtime::Python, root, pkgs) }
            };

            // 含中文 + 空格 + 单引号 + 方括号 `[v1]` 的目录，且 requirements.txt 带 CRLF 续行与 `>=,<` 约束。
            let complex_rel = "工作 空间 (2026)/it's [v1]/req_app";
            put(
                home.join(complex_rel).join("requirements.txt"),
                "# 说明\r\npandas>=2,<3 \\\r\n  --hash=sha256:abc\r\nonly_linux; sys_platform == 'linux'\r\n-r more.txt\r\n",
            );
            put(home.join(complex_rel).join("more.txt"), "httpx~=0.27.0\r\n");

            let p = &survey_projects(&home, std::slice::from_ref(&py312), &[], &[], &[complex_rel])[0];
            let py312_call = ui::CommandDialect::PowerShell.call_program(&py312.exe, &home);
            assert_eq!(
                p.gaps[0].fix,
                format!(
                    r"{py312_call} -m venv .venv; if ($?) {{ .venv\Scripts\python.exe -m pip install -r requirements.txt }}"
                )
            );
            let full_cmd = p.gaps[0].command(&home, None);
            assert!(full_cmd.starts_with("Set-Location -LiteralPath '"), "{full_cmd}");
            assert!(full_cmd.contains("it''s [v1]"), "{full_cmd}");
            assert!(full_cmd.contains(&format!("; if ($?) {{ {py312_call} -m venv .venv; if ($?) {{")), "{full_cmd}");

            // 指定非默认 Python 3.10（路径含中文/空格/单引号/`[v1]`）：命令位带 `& '...'`，参数位（`--python` / `env use`）绝不带 `&`！
            put(home.join(complex_rel).join(".python-version"), "3.10\r\n");
            let both = [py312.clone(), py310_complex.clone()];
            let p_plain = &survey_projects(&home, &both, &[], &[], &[complex_rel])[0];
            let expected_py_arg = ui::arg(&py310_complex.exe, &home);
            assert!(expected_py_arg.starts_with('\''), "{expected_py_arg}");
            assert_eq!(
                p_plain.gaps[0].fix,
                format!(
                    r"& {expected_py_arg} -m venv .venv; if ($?) {{ .venv\Scripts\python.exe -m pip install -r requirements.txt }}"
                )
            );
            let p_uv = &survey_projects(&home, &both, &[], &["uv"], &[complex_rel])[0];
            assert_eq!(
                p_uv.gaps[0].fix,
                format!(
                    "uv venv --python {expected_py_arg}; if ($?) {{ uv pip install --python .venv -r requirements.txt }}"
                )
            );

            // pyproject.toml 无 `[build-system]` 且无 uv 时逐项列出依赖：直调 `.venv\Scripts\python.exe -m pip` 并转义 PEP 508 内嵌双引号。
            put(
                home.join("plain_py/pyproject.toml"),
                "[project]\r\ndependencies = [\"pandas>=2,<3\", \"uvicorn[standard]; python_version < \\\"4\\\"\"]\r\n",
            );
            let p_hand = &survey_projects(&home, std::slice::from_ref(&py312), &[], &[], &["plain_py"])[0];
            assert_eq!(
                p_hand.gaps[0].fix,
                format!(
                    r"{py312_call} -m venv .venv; if ($?) {{ .venv\Scripts\python.exe -m pip install 'pandas>=2,<3' 'uvicorn[standard]; python_version < ''4''' }}"
                )
            );

            // 已有无 pip 虚拟环境与 conda 命名环境补装。
            let bare_venv = env_at(home.join("bare_venv/.venv"), Kind::Venv, &[], false);
            put(home.join("bare_venv/requirements.txt"), "six\r\n");
            let p_ensure = &survey_projects(
                &home,
                std::slice::from_ref(&py312),
                std::slice::from_ref(&bare_venv),
                &[],
                &["bare_venv"],
            )[0];
            assert_eq!(
                p_ensure.gaps[0].fix,
                r".venv\Scripts\python.exe -m ensurepip; if ($?) { .venv\Scripts\python.exe -m pip install -r requirements.txt }"
            );
            put(home.join("conda_app/requirements.txt"), "six\r\n");
            put(home.join("conda_app/environment.yml"), "name: \"ml\"\r\n");
            let conda_env = env_at(home.join("miniforge3/envs/ml"), Kind::Conda, &[], true);
            let p_conda = &survey_projects(&home, std::slice::from_ref(&py312), &[conda_env], &[], &["conda_app"])[0];
            assert!(
                p_conda.gaps[0].fix.contains(r"miniforge3\envs\ml\python.exe")
                    && !p_conda.gaps[0].fix.contains("Scripts"),
                "{}",
                p_conda.gaps[0].fix
            );

            // Windows 集中虚拟环境识别：Poetry（LocalAppData\pypoetry\Cache\virtualenvs）、Pipenv（.virtualenvs）、Hatch（LocalAppData\hatch\env\virtual）。
            put(
                home.join("poetry_app/pyproject.toml"),
                "[tool.poetry.dependencies]\r\npython = \"^3.10\"\r\nhttpx = \"^0.27\"\r\n",
            );
            put(home.join("poetry_app/poetry.lock"), "");
            put(home.join("poetry_app/.python-version"), "3.10\r\n");
            let p_poetry_missing = &survey_projects(&home, &both, &[], &["poetry"], &["poetry_app"])[0];
            assert_eq!(
                p_poetry_missing.gaps[0].fix,
                format!(
                    "$env:VIRTUAL_ENV = $null; if ($?) {{ poetry env use {expected_py_arg}; if ($?) {{ poetry install }} }}"
                )
            );
            let poetry_dir = home.join(format!(
                "AppData/Local/pypoetry/Cache/virtualenvs/poetry-app-{}-py3.10",
                poetry_mark(&home.join("poetry_app"))
            ));
            let poetry_env = env_at(poetry_dir, Kind::Venv, &[("httpx", "0.27.2")], true);
            assert!(survey_projects(&home, &both, &[poetry_env], &["poetry"], &["poetry_app"])[0].gaps.is_empty());

            // Pipenv（`.project` CRLF + 无 `.project` 时的 Pipfile 哈希，以及拒绝解压目录里的伪造 `.virtualenvs`）。
            put(home.join("pipenv_app/Pipfile"), "[packages]\r\nsix = \"*\"\r\n");
            let pipenv_dir = home.join(".virtualenvs/pipenv_app-custom");
            let pipenv_env = env_at(pipenv_dir.clone(), Kind::Venv, &[("six", "1.17.0")], true);
            put(pipenv_dir.join(".project"), &format!("{}\r\n", home.join("pipenv_app").display()));
            assert!(
                survey_projects(&home, std::slice::from_ref(&py312), &[pipenv_env], &["pipenv"], &["pipenv_app"])[0]
                    .gaps
                    .is_empty()
            );

            let fake_dir = home.join("unpacked/.virtualenvs/pipenv_app-fake");
            let fake_env = env_at(fake_dir.clone(), Kind::Venv, &[("six", "1.17.0")], true);
            put(fake_dir.join(".project"), &format!("{}\r\n", home.join("pipenv_app").display()));
            assert_eq!(
                survey_projects(&home, std::slice::from_ref(&py312), &[fake_env], &["pipenv"], &["pipenv_app"])[0]
                    .gaps
                    .len(),
                1,
                "解压目录里未经本地证实的环境绝不能当作已有虚拟环境"
            );

            // Hatch（`%LocalAppData%\hatch\env\virtual\<proj>\<hash>\<env>`）。
            put(home.join("hatch_app/pyproject.toml"), "[project]\r\ndependencies = [\"six\"]\r\n");
            let hatch_raw = sys::real_path(&home.join("hatch_app")).display().to_string();
            let hatch_checksum = urlsafe_mark(hatch_raw.as_bytes());
            let hatch_dir = home.join(format!("AppData/Local/hatch/env/virtual/hatch-app/{hatch_checksum}/hatch-app"));
            let hatch_env = env_at(hatch_dir, Kind::Venv, &[("six", "1.17.0")], true);
            assert!(
                survey_projects(&home, std::slice::from_ref(&py312), &[hatch_env], &[], &["hatch_app"])[0]
                    .gaps
                    .is_empty()
            );

            // uv 工作区在 Windows 反斜杠子目录路径下准确归并。
            put(home.join("uv_ws/.git/HEAD"), "");
            put(
                home.join("uv_ws/pyproject.toml"),
                "[tool.uv.workspace]\r\nmembers = ['libs/*']\r\nexclude = ['libs/old']\r\n",
            );
            for sub in ["a", "b", "old"] {
                put(home.join(format!("uv_ws/libs/{sub}/pyproject.toml")), "[project]\r\ndependencies = ['six']\r\n");
            }
            let p_ws = &survey_projects(
                &home,
                std::slice::from_ref(&py312),
                &[],
                &["uv"],
                &["uv_ws/libs/a", "uv_ws/libs/b", "uv_ws/libs/old"],
            )[0];
            assert_eq!(p_ws.gaps[0].fix, "uv sync --all-packages");
            assert_eq!(p_ws.gaps[1].fix, "uv venv; if ($?) { uv pip install --python .venv -r pyproject.toml }");

            fs::remove_dir_all(home).unwrap();
        }

        #[test]
        fn windows_untrusted_venv_moved_aside_and_aborts_when_locked() {
            let home = clean_temp("win-needs-alien");
            let py312 = Install::sample(Runtime::Python, "3.12.6", &home.join("Python312"));
            let app_rel = "项目 目录/it's [v1]";
            let app_dir = win_clean_path(&home.join(app_rel));
            put(app_dir.join("requirements.txt"), "six\r\nrich\r\n");
            put(app_dir.join(r".venv\Scripts\python.exe"), "untrusted");
            let alien = Env {
                exe: Some(app_dir.join(r".venv\Scripts\python.exe")),
                foreign: true,
                ..Env::new(Kind::Venv, Runtime::Python, app_dir.join(".venv"), Vec::new())
            };

            // 1) 普通无方括号路径使用简洁相对 `.venv`；2) 含 `[v1]` 路径自动使用完整字面路径绕开 PS 5.1 `$PWD` 通配符缺陷。
            let plain_app = win_clean_path(&home.join("plain_alien"));
            put(plain_app.join("requirements.txt"), "six\r\n");
            put(plain_app.join(r".venv\Scripts\python.exe"), "untrusted");
            let plain_alien = Env {
                exe: Some(plain_app.join(r".venv\Scripts\python.exe")),
                foreign: true,
                ..Env::new(Kind::Venv, Runtime::Python, plain_app.join(".venv"), Vec::new())
            };
            let py312_call = ui::CommandDialect::PowerShell.call_program(&py312.exe, &home);
            let p_plain =
                &survey_projects(&home, std::slice::from_ref(&py312), &[plain_alien], &[], &["plain_alien"])[0];
            assert_eq!(
                p_plain.gaps[0].fix,
                format!(
                    r"Move-Item -LiteralPath .venv -Destination .venv.old -ErrorAction Stop; if ($?) {{ {py312_call} -m venv .venv; if ($?) {{ .venv\Scripts\python.exe -m pip install -r requirements.txt }} }}"
                )
            );

            let p = &survey_projects(&home, std::slice::from_ref(&py312), &[alien], &[], &[app_rel])[0];
            let full_from = ui::arg(&app_dir.join(".venv"), &home);
            let full_to = ui::arg(&app_dir.join(".venv.old"), &home);
            assert_eq!(
                p.gaps[0].fix,
                format!(
                    r"Move-Item -LiteralPath {full_from} -Destination {full_to} -ErrorAction Stop; if ($?) {{ {py312_call} -m venv .venv; if ($?) {{ .venv\Scripts\python.exe -m pip install -r requirements.txt }} }}"
                )
            );

            // 真机在 `powershell.exe -NoProfile` 中验证：以 `share_mode(0)` 独占锁住 `.venv` 内文件使 `Move-Item -ErrorAction Stop` 失败时，
            // 后续步骤绝不执行（哨兵文件 `ran.txt` 不生成，且进程返回非零退出码）！
            use std::os::windows::fs::OpenOptionsExt;
            let lock_file = fs::File::options()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(app_dir.join(r".venv\Scripts\python.exe"))
                .unwrap();
            let sentinel = app_dir.join("ran.txt");
            let move_cmd = aside_cmd(
                &Host {
                    home: &home,
                    installs: std::slice::from_ref(&py312),
                    envs: &[],
                    call: &|_| None,
                    npm_open: true,
                    current: &BTreeMap::new(),
                    attached: false,
                },
                &app_dir,
                &app_dir.join(".venv"),
            );
            let guarded = ui::CommandDialect::PowerShell.chain(
                &ui::CommandDialect::PowerShell.change_dir(&app_dir, &home),
                &ui::CommandDialect::PowerShell
                    .chain(&move_cmd, &format!("Set-Content -LiteralPath {} -Value 'ran'", ui::arg(&sentinel, &home))),
            );
            assert_ps51_clean(std::slice::from_ref(&guarded));
            let failed_out = Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", &guarded])
                .output()
                .unwrap();
            assert!(!failed_out.status.success(), "Move-Item 失败时必须返回非零退出码");
            assert!(!sentinel.exists(), "Move-Item 失败后严禁继续执行后续命令");
            assert!(app_dir.join(".venv").exists());

            // 释放文件句柄后再次原样执行，确认含中文+空格+`'`+`[v1]` 目录成功切入并将 `.venv` 挪至 `.venv.old`！
            drop(lock_file);
            let ok_out = Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", &guarded])
                .output()
                .unwrap();
            assert!(ok_out.status.success(), "释放句柄后应执行成功: {}", String::from_utf8_lossy(&ok_out.stderr));
            assert!(app_dir.join(".venv.old").exists() && !app_dir.join(".venv").exists());
            assert!(sentinel.exists());

            fs::remove_dir_all(home).unwrap();
        }

        #[test]
        fn windows_tool_install_uses_only_the_verified_runtime_and_an_isolated_wheel() {
            let home = clean_temp("win-tool");
            let py = Install::sample(Runtime::Python, "3.12.6", &home.join("测试 Python"));
            put(py.root.join(r"Lib\site-packages\pip\__main__.py"), "");
            put(home.join("project/pyproject.toml"), "[project]\ndependencies = ['six']\n");
            put(home.join("project/uv.lock"), "");
            let inspect = |copies: &[Install]| survey_projects(&home, copies, &[], &[], &["project"]).remove(0);
            let missing = inspect(&[]);
            assert!(missing.gaps.iter().any(|g| g.kind == Miss::Runtime && g.fix == "codamend install python"));
            assert!(missing.gaps.iter().all(|g| g.kind != Miss::Deps || g.fix.is_empty()));
            let tool = |p: Project| p.gaps.into_iter().find(|g| g.kind == Miss::Tool).unwrap().fix;
            assert!(tool(missing).is_empty());
            assert!(tool(inspect(&[Install { health: Health::Unverified, ..py.clone() }])).is_empty());
            assert_eq!(tool(inspect(std::slice::from_ref(&py))), "codamend install --tool uv");
            let out = home.join("tool");
            let pip = tool_command(&py, "uv", &home, &out).unwrap();
            assert_eq!(pip.get_program(), py.exe);
            let args: Vec<_> = pip.get_args().collect();
            for needed in ["-I", "-S", "--isolated", "--no-input", "--only-binary=:all:"] {
                assert!(args.contains(&OsStr::new(needed)));
            }
            assert!(args.windows(2).any(|a| a[0] == "--prefix" && a[1] == out));
            assert_eq!(*args.last().unwrap(), "uv");
            assert!(pip.get_envs().any(|(k, v)| k == "PIP_CONFIG_FILE" && v == Some(OsStr::new("nul"))));
            put(py.root.join(".git/HEAD"), "");
            assert!(installer(&[py], &home, "uv").is_none());
            fs::remove_dir_all(home).unwrap();
        }

        #[test]
        fn windows_node_version_selection_locks_tools_and_goroot_cleanup() {
            let home = clean_temp("win-needs-node");
            let node22 = Install::sample(Runtime::Node, "22.11.0", &home.join("node22"));
            let node18_dir = win_clean_path(&home.join("运行时 [v1]/it's node 18"));
            let node18 = Install::sample(Runtime::Node, "18.20.4", &node18_dir);
            put(node18_dir.join(r"node_modules\npm\bin\npm-cli.js"), "");
            put(node18_dir.join(r"node_modules\npm\bin\npx-cli.js"), "");
            let installs = [node22.clone(), node18.clone()];

            // 1. `.nvmrc` 指定非默认 Node 18 + `package-lock.json` (`npm ci`)：直调 `node.exe` + `npm-cli.js` 并前置 PATH。
            let deps = r#"{"dependencies":{"is-odd":"3.0.1"}}"#;
            let lock = format!(r#"{{"lockfileVersion":3,"packages":{{"":{deps},"node_modules/is-odd":{{}}}}}}"#);
            put(home.join("app_ci/.nvmrc"), "18\r\n");
            put(home.join("app_ci/package.json"), deps);
            put(home.join("app_ci/package-lock.json"), &lock);
            let p_ci = &survey_projects(&home, &installs, &[], &["npm"], &["app_ci"])[0];
            let expected_dir = node18_dir.display().to_string().replace('\'', "''");
            let expected_node = ui::CommandDialect::PowerShell.call_program(&node18.exe, &home);
            let expected_cli = ui::arg(&node18_dir.join(r"node_modules\npm\bin\npm-cli.js"), &home);
            assert_eq!(
                p_ci.gaps[0].fix,
                format!("$env:PATH = '{expected_dir};' + $env:PATH; if ($?) {{ {expected_node} {expected_cli} ci }}")
            );

            // 2. 旧版 `pnpm-lock.yaml` v6 (`npx -y pnpm@8 install`) 在非默认 Node 18 下走 `npx-cli.js`；v9 走 `pnpm install` 且前置 PATH 去重。
            put(home.join("app_pnpm/.nvmrc"), "18\r\n");
            put(home.join("app_pnpm/package.json"), deps);
            put(home.join("app_pnpm/pnpm-lock.yaml"), "lockfileVersion: '6.0'\r\n");
            let p_pnpm6 = &survey_projects(&home, &installs, &[], &["pnpm", "npx"], &["app_pnpm"])[0];
            let expected_npx = ui::arg(&node18_dir.join(r"node_modules\npm\bin\npx-cli.js"), &home);
            assert_eq!(
                p_pnpm6.gaps[0].fix,
                format!(
                    "$env:PATH = '{expected_dir};' + $env:PATH; if ($?) {{ {expected_node} {expected_npx} -y pnpm@8 install }}"
                )
            );
            put(home.join("app_pnpm/pnpm-lock.yaml"), "lockfileVersion: '9.0'\r\n");
            let prefixed_pnpm = format!("pnpm=$env:PATH = '{expected_dir};' + $env:PATH; pnpm");
            let p_pnpm9 = &survey_projects(&home, &installs, &[], &[&prefixed_pnpm], &["app_pnpm"])[0];
            assert_eq!(
                p_pnpm9.gaps[0].fix,
                format!("$env:PATH = '{expected_dir};' + $env:PATH; if ($?) {{ pnpm install }}")
            );

            // 3. Yarn Berry 锁文件与自带 `.yarn/releases/yarn-4.9.1.cjs`。
            put(home.join("app_yarn/.nvmrc"), "18\r\n");
            put(home.join("app_yarn/package.json"), r#"{"packageManager":"yarn@4.9.1","dependencies":{"a":"1"}}"#);
            put(home.join("app_yarn/.yarnrc.yml"), "yarnPath: .yarn/releases/yarn-4.9.1.cjs\r\n");
            put(home.join("app_yarn/.yarn/releases/yarn-4.9.1.cjs"), "");
            let p_yarn = &survey_projects(&home, &installs, &[], &["yarn", "npx"], &["app_yarn"])[0];
            assert_eq!(
                p_yarn.gaps[0].fix,
                format!(
                    "$env:PATH = '{expected_dir};' + $env:PATH; if ($?) {{ {expected_node} .yarn/releases/yarn-4.9.1.cjs install }}"
                )
            );

            // 4. Windows monorepo 工作区（反斜杠子路径 `packages\a`）归并在顶层装一次，且识别 NTFS Junction 本地包。
            put(home.join("mono/.git/HEAD"), "");
            put(home.join("mono/package.json"), r#"{"workspaces":["packages/*"]}"#);
            put(
                home.join("mono/packages/a/package.json"),
                r#"{"name":"@m/a","version":"1.0.0","dependencies":{"zod":"3"}}"#,
            );
            put(home.join("mono/packages/b/package.json"), r#"{"dependencies":{"@m/a":"1.0.0"}}"#);
            fs::create_dir_all(home.join(r"mono\node_modules\@m")).unwrap();
            let junc_status = Command::new("cmd.exe")
                .args(["/d", "/c", "mklink", "/J"])
                .arg(home.join(r"mono\node_modules\@m\a"))
                .arg(home.join(r"mono\packages\a"))
                .output()
                .unwrap();
            assert!(junc_status.status.success());
            assert!(local(&home.join(r"mono\node_modules\@m\a")), "NTFS 目录联接指向工作区子包时应判为 local");
            let p_mono = &survey_projects(
                &home,
                std::slice::from_ref(&node22),
                &[],
                &["npm"],
                &["mono", "mono/packages/a", "mono/packages/b"],
            )[0];
            assert_eq!(p_mono.gaps.len(), 1);
            assert_eq!(p_mono.gaps[0].dir, win_clean_path(&home.join("mono")));

            // 5. 只许安装固定的工具，不把项目里的包名、参数或脚本交给网页执行。
            put(home.join("need_pnpm/package.json"), deps);
            put(home.join("need_pnpm/pnpm-lock.yaml"), "");
            put(node22.root.join(r"node_modules\npm\bin\npm-cli.js"), "");
            let p_sys_npm =
                &survey_projects(&home, std::slice::from_ref(&node22), &[], &["npm", "系统的"], &["need_pnpm"])[0];
            let tool_fix = &p_sys_npm.gaps[0].fix;
            assert_eq!(tool_fix, "codamend install --tool pnpm");
            assert!(!p_sys_npm.gaps.iter().any(|g| g.kind == Miss::Deps));
            put(home.join("range/package.json"), r#"{"engines":{"node":">=30"}}"#);
            let range = &survey_projects(&home, &installs, &[], &["npm"], &["range"])[0].gaps[0];
            assert!(range.here() && range.fix == "codamend install --only node");
            put(home.join("need_pnpm/.nvmrc"), "22");
            let prefixed = format!("pnpm=$env:PATH = '{expected_dir};' + $env:PATH; pnpm");
            let current = &survey_projects(&home, &installs, &[], &[&prefixed], &["need_pnpm"])[0];
            assert!(current.gaps[0].fix.starts_with(&format!("$env:PATH = '{};", node22.bin().display())));
            assert!(simple(tool_fix));
            assert!(!simple(&format!("{tool_fix}; calc")));
            let host_no_uv = Host {
                home: &home,
                installs: &[],
                envs: &[],
                call: &|_| None,
                npm_open: true,
                current: &BTreeMap::new(),
                attached: false,
            };
            assert!(get(&host_no_uv, "uv").is_empty());

            // 6. Java 包装脚本和未验证 JDK，提示用户登记精确的可执行文件。
            put(
                home.join("java_app/pom.xml"),
                "<project><properties><java.version>21</java.version></properties></project>",
            );
            put(home.join("java_app/mvnw.cmd"), "@echo off\r\n");
            put(
                home.join("java_app/build.gradle"),
                "java { toolchain { languageVersion = JavaLanguageVersion.of(21) } }",
            );
            put(home.join("java_app/gradlew.bat"), "@echo off\r\n");
            let mut idle_jdk =
                Install::sample(Runtime::Java, "21.0.5", &win_clean_path(&home.join("独立 JDK [21]/it's temurin")));
            idle_jdk.health = Health::Unverified;
            let p_java = &survey_projects(&home, &[idle_jdk.clone()], &[], &[], &["java_app"])[0];
            assert_eq!(
                p_java.gaps.len(),
                1,
                "已有 mvnw.cmd 和 gradlew.bat 时不应误报缺 Maven/Gradle: {:?}",
                p_java.gaps
            );
            assert_eq!(p_java.gaps[0].fix, format!("codamend adopt {}", ui::arg(&idle_jdk.exe, &home)));
            assert_eq!(p_java.gaps[0].spare.as_deref(), Some(idle_jdk.exe.as_path()));

            // 7. Go `go.mod`、Windows git worktree 归并与损坏 `GOROOT` 临时清理（`$env:GOROOT = $null; if ($?) { ... }`）。
            put(home.join("go_main/.git/HEAD"), "");
            put(home.join("go_main/go.mod"), "module example.com/m\r\n\r\ngo 1.24.0\r\n");
            let wt_gitdir = format!(
                "gitdir: {}/.git/worktrees/go_wt\r\n",
                home.join("go_main").display().to_string().replace('\\', "/")
            );
            put(home.join("go_wt/.git"), &wt_gitdir);
            put(home.join("go_wt/go.mod"), "module example.com/m\r\n\r\ngo 1.24.0\r\n");
            let go_projects = survey_projects(&home, &[], &[], &[], &["go_main", "go_wt"]);
            assert_eq!(go_projects[0].repo, go_projects[1].repo);
            assert_eq!(go_projects[0].gaps[0].fix, "codamend install go@1.24.0");

            let goroot_cmd = without_goroot("Write-Output \"GOROOT_NOW=[$env:GOROOT]\"");
            assert_eq!(goroot_cmd, "$env:GOROOT = $null; if ($?) { Write-Output \"GOROOT_NOW=[$env:GOROOT]\" }");
            assert_ps51_clean(std::slice::from_ref(&goroot_cmd));
            let go_out = Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", &goroot_cmd])
                .env("GOROOT", r"C:\nonexistent_broken_goroot")
                .output()
                .unwrap();
            assert!(go_out.status.success());
            assert_eq!(String::from_utf8_lossy(&go_out.stdout).trim(), "GOROOT_NOW=[]");

            // 清理目录前先移除 NTFS Junction，避免旧工具链误跟。
            let _ =
                Command::new("cmd.exe").args(["/d", "/c", "rmdir"]).arg(home.join(r"mono\node_modules\@m\a")).output();
            fs::remove_dir_all(home).unwrap();
        }

        #[test]
        fn windows_backups_and_git_home_are_grouped_and_filtered() {
            let project = |root: &str| Project {
                root: root.into(),
                repo: root.into(),
                at: 0,
                uses: Vec::new(),
                gaps: Vec::new(),
            };
            let mut list = [
                r"C:\Users\u\shop",
                r"E:\backup\daily.0\C\Users\u\shop",
                r"E:\backup\daily.1\Users\u\shop",
                r"D:\srv\shop",
            ]
            .map(project);
            group_backups(&mut list);
            let repos = list.map(|p| p.repo.display().to_string());
            assert_eq!(repos, [r"C:\Users\u\shop", r"C:\Users\u\shop", r"C:\Users\u\shop", r"D:\srv\shop"]);

            let home = clean_temp("win-needs-home");
            put(home.join(".git/HEAD"), "");
            put(home.join("work/app/web/package.json"), "{}");
            put(home.join("work/app/package.json"), "{}");
            let found = survey_projects(&home, &[], &[], &[], &["work/app/web", "work/app"]);
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].root, win_clean_path(&home.join("work/app")));
            fs::remove_dir_all(home).unwrap();
        }

        #[test]
        fn windows_alien_venv_not_masked_by_global_pkgs_and_dirty_terminal_and_spares_work() {
            let sandbox = clean_temp("win-needs-redteam");
            let home = sandbox.join("A&B^user(1)=v2,test");
            let py_dir = sandbox.join("Python312");
            put(py_dir.join("python.exe"), "MZ");
            let py312 = Install::sample(Runtime::Python, "3.12.10", &py_dir);

            // 1. 项目自带不可信 `.venv`（`foreign = true`），即使本机全局 Python 已装同名包 `pypdf`，也绝不能短路判为 0 缺口！
            let app = home.join("evil_repo");
            put(app.join("requirements.txt"), "pypdf>=6.0\r\n");
            put(app.join(r".venv\Scripts\python.exe"), "untrusted");
            let global_env = Env {
                exe: Some(py312.exe.clone()),
                reusable: true,
                ..Env::new(
                    Kind::Global,
                    Runtime::Python,
                    py_dir.clone(),
                    vec![Pkg { name: "pypdf".into(), version: "6.19.0".into(), direct: true, size: 0, shared: false }],
                )
            };
            let alien_env = Env {
                exe: Some(app.join(r".venv\Scripts\python.exe")),
                foreign: true,
                ..Env::new(Kind::Venv, Runtime::Python, app.join(".venv"), Vec::new())
            };
            let surveyed =
                survey_projects(&home, std::slice::from_ref(&py312), &[global_env, alien_env], &[], &["evil_repo"]);
            assert_eq!(surveyed[0].gaps.len(), 1, "全局已装包绝不能掩盖项目内的不可信 .venv");
            assert!(surveyed[0].gaps[0].text.contains("不能放心用"), "{}", surveyed[0].gaps[0].text);
            assert!(surveyed[0].gaps[0].fix.starts_with("Move-Item -LiteralPath "), "{}", surveyed[0].gaps[0].fix);
            // 同时因 `py312.exe` 真实存在于磁盘，无 uv 时直调该绝对路径而非裸 `python`，规避外层激活的脏虚拟环境！
            assert!(
                surveyed[0].gaps[0].fix.contains(&format!("{} -m venv .venv", py312.exe.display())),
                "已知全局解释器路径时应直调避免命中外层脏 venv: {}",
                surveyed[0].gaps[0].fix
            );

            // 浅层独立目录优先，所有样本都放在临时目录内。
            let work_dir = sandbox.join(r"CodaRemoteMobile\devtools\node");
            let tool_dir = sandbox.join(r"tool\node");
            let mut n_workspace = Install::sample(Runtime::Node, "24.21.0", &work_dir);
            n_workspace.health = Health::Unverified;
            let mut n_tool = Install::sample(Runtime::Node, "24.21.0", &tool_dir);
            n_tool.health = Health::Unverified;
            let list = [n_workspace, n_tool];
            assert_eq!(spare(&list, Runtime::Node, |_| true).unwrap().root, tool_dir);
            let all_spares = spares(&list, Runtime::Node, |_| true);
            assert_eq!(
                all_spares.iter().map(|i| i.root.as_path()).collect::<Vec<_>>(),
                vec![tool_dir.as_path(), work_dir.as_path()]
            );

            // 3. 外层环境应隔离，给 npm 的路径是独立参数，不能被命令解释器拆开。
            put(home.join("pipenv_dirty/Pipfile"), "[packages]\r\nsix = \"*\"\r\n");
            let p_pipenv =
                &survey_projects(&home, std::slice::from_ref(&py312), &[], &["pipenv"], &["pipenv_dirty"])[0];
            assert_eq!(p_pipenv.gaps[0].fix, "$env:VIRTUAL_ENV = $null; if ($?) { pipenv install }");

            let node = Install::sample(Runtime::Node, "22.11.0", &sandbox.join("node22"));
            put(node.root.join(r"node_modules\npm\bin\npm-cli.js"), "");
            let work = home.join("新建临时目录");
            let prefix = work.join("tool");
            let npm = tool_command(&node, "pnpm", &work, &prefix).unwrap();
            assert_eq!(npm.get_program(), node.exe);
            assert_eq!(npm.get_current_dir(), Some(work.as_path()));
            let args: Vec<_> = npm.get_args().collect();
            assert!(args.contains(&OsStr::new("--ignore-scripts")));
            assert!(args.windows(2).any(|a| a[0] == "--prefix" && a[1] == prefix));
            assert_eq!(*args.last().unwrap(), "pnpm@10");
            assert!(tool_command(&node, "pnpm; calc", &work, &prefix).is_err());

            fs::remove_dir_all(sandbox).unwrap();
        }
    }
}
