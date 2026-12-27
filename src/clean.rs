//! 回收磁盘：找出重复的运行时和可以重新下载的缓存。
//!
//! 只对没有主人的副本动手，而且不直接删：先移入隔离区，原位留一个链接指向保留的那份，
//! 引用旧路径的脚本照常工作。确认没问题后再彻底清除。

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::{
    doctor::{self, Facts},
    journal::{Journal, Record, Status, Step},
    model::{Install, OwnerKind, Runtime},
    owner, pkgs,
    probe::Vars,
    project,
    refs::{self, Refs},
    resolve,
    state::Ctx,
    sys, venv, walk,
};

#[cfg_attr(windows, allow(dead_code))]
pub enum Action {
    /// 可以由我们合并。
    Merge,
    /// 交给它的主人卸载：(命令, 会一并删掉、而保留的那份里没有的包)。
    Owner(String, Vec<String>),
    /// 不能动，附原因。
    Keep(String),
}

pub struct Duplicate {
    pub install: Install,
    pub keep: Install,
    pub action: Action,
}

/// 正在使用的安装，和谁在用它。
#[derive(Default)]
pub struct Used {
    by: BTreeMap<PathBuf, Vec<String>>,
    /// 接管之前各个入口用的，见 `State::before`。
    before: BTreeSet<PathBuf>,
    /// 拿不到环境的入口。看不到那里用的是哪个版本，就不能说哪个没人用。
    pub blind: Vec<String>,
}

impl Used {
    /// 默认版本、各个入口实际运行到的、旧管理器设为默认的、虚拟环境依赖的（不含全盘文本引用，供只读快速查缓存占用）。
    pub fn quick(ctx: &Ctx, facts: &Facts) -> Self {
        let mut by: BTreeMap<PathBuf, Vec<String>> = BTreeMap::new();
        let mut note = |exe: PathBuf, who: String| {
            let list = by.entry(exe).or_default();
            if !list.contains(&who) {
                list.push(who);
            }
        };
        doctor::defaults(ctx).into_values().for_each(|exe| note(exe, "默认版本".into()));
        for (probe, hits) in facts.probes.ok.iter().zip(&facts.hits) {
            hits.values().filter_map(|h| h.exe.clone()).for_each(|exe| note(exe, probe.label()));
        }
        let usable: Vec<&Install> = facts.scan.installs.iter().filter(|i| i.eligible()).collect();
        let env = |name: &str| facts.main().env.get(name).filter(|v| !v.is_empty()).map(PathBuf::from);
        let homes: BTreeSet<PathBuf> =
            usable.iter().filter_map(|i| owner::territory(&i.root, &ctx.layout.root)).collect();
        for rt in Runtime::ALL {
            let mut found = resolve::presets(&env, &ctx.home, rt, &usable);
            found.extend(homes.iter().flat_map(|dir| resolve::presets_in(dir, &ctx.home, rt, &usable)));
            found.into_iter().for_each(|preset| note(preset.install.exe, preset.why));
        }
        for v in &facts.scan.venvs {
            venv::base(v).into_iter().for_each(|exe| note(exe, format!("虚拟环境 {}", ctx.show(v))));
        }
        Self { by, before: ctx.state.before.clone(), blind: facts.probes.blind.clone() }
    }

    /// 默认版本、各个入口实际运行到的、旧管理器设为默认的、虚拟环境依赖的，以及被别处写死了路径的。
    pub fn gather(ctx: &Ctx, facts: &Facts) -> Self {
        let mut base = Self::quick(ctx, facts);
        let mut note = |exe: PathBuf, who: String| {
            let list = base.by.entry(exe).or_default();
            if !list.contains(&who) {
                list.push(who);
            }
        };
        let refs = Refs::gather(ctx, &facts.scan.links, &facts.scan.projects, &facts.bins);
        for i in &facts.scan.installs {
            // 链接也可能指向配置仓库里的一个文件，路径写在那里面。
            let linked = |who: &Path| fs::canonicalize(who).is_ok_and(|real| refs::part_of(i, &real));
            let kind = |who: &Path| if linked(who) { "指向它的链接" } else { "里面写着它的路径" };
            refs.to(ctx, i)
                .into_iter()
                .for_each(|who| note(i.exe.clone(), format!("{}（{}）", ctx.show(who), kind(who))));
        }
        base
    }

    /// 都有谁在用。
    pub fn all(&self, i: &Install) -> &[String] {
        self.by.get(&i.exe).map_or(&[], Vec::as_slice)
    }

    /// 现在虽然没人用，撤销接管之后又要靠它。
    pub fn was(&self, i: &Install) -> bool {
        self.before.contains(&i.exe)
    }

    fn who(&self, i: &Install) -> Option<&str> {
        let now = self.all(i).first().map(String::as_str);
        now.or_else(|| self.was(i).then_some("撤销接管之后又要靠它"))
    }
}

/// 同一运行时、版本、架构和发行方的多份安装，保留最稳定的一份。
///
/// `deep` 时逐个文件比内容，动手合并之前必须这样；只是列出来给人看时不必，机械硬盘上要读几分钟。
pub fn duplicates(ctx: &Ctx, installs: &[Install], used: &Used, deep: bool) -> Vec<Duplicate> {
    let mut groups: BTreeMap<String, Vec<&Install>> = BTreeMap::new();
    for i in installs.iter().filter(|i| i.exclusive() && i.version.nums != [0]) {
        let flavor = i.flavor.as_deref().unwrap_or_default();
        // conda 环境各有各的包，版本相同也不算重复。
        if flavor != "conda" {
            let arch = i.arch.as_deref().unwrap_or_default();
            groups.entry(format!("{}|{arch}|{flavor}", i.spec())).or_default().push(i);
        }
    }
    let defaults = doctor::defaults(ctx);
    let rank = |i: &Install| {
        let default = defaults.get(&i.runtime) == Some(&i.exe);
        let order = [
            OwnerKind::System,
            OwnerKind::Manager,
            OwnerKind::Managed,
            OwnerKind::Standalone,
            OwnerKind::Project,
            OwnerKind::Temp,
            OwnerKind::Bundled,
            OwnerKind::Other,
            OwnerKind::Stub,
        ];
        // 临时位置的副本用得再多也不可靠，不能因为它在用就留它。
        let busy = i.owner.adoptable() && used.who(i).is_some();
        // 没有运行过的，说不准能不能用。
        (!i.health.usable(), !default, !busy, order.iter().position(|k| *k == i.owner.kind))
    };
    let mut out = Vec::new();
    for mut group in groups.into_values().filter(|g| g.len() > 1) {
        group.sort_by_key(|i| rank(i));
        let keep = group[0];
        for i in &group[1..] {
            let action = judge(ctx, i, keep, installs, used, deep);
            out.push(Duplicate { install: (*i).clone(), keep: keep.clone(), action });
        }
    }
    out
}

fn judge(ctx: &Ctx, i: &Install, keep: &Install, installs: &[Install], used: &Used, deep: bool) -> Action {
    let name = &i.owner.name;
    match i.owner.kind {
        OwnerKind::Bundled => return Action::Keep(format!("{name}，删掉会弄坏那个应用")),
        OwnerKind::Other => return Action::Keep(format!("属于{name}")),
        OwnerKind::Stub => return Action::Keep("它是系统应用商店的占位入口".into()),
        _ => {}
    }
    if !keep.owner.adoptable() {
        return Action::Keep("其余副本也都在临时位置，没有可靠的一份可以保留".into());
    }
    #[cfg(windows)]
    {
        let _ = (ctx, installs, used, deep);
        // TODO(step2): 接入 Windows 进程占用、计划任务、服务与快捷方式引用检查后再开放合并与卸载建议。
        Action::Keep("Windows 进程占用、服务与计划任务检查尚未接入，暂不建议合并或卸载".into())
    }
    #[cfg(unix)]
    {
        if matches!(i.owner.kind, OwnerKind::System | OwnerKind::Manager) {
            // 合并会在原位留链接，卸载不会：还有谁在用就不能建议卸载。
            return match i.uninstaller(installs) {
                None if i.has_twin(installs) => {
                    Action::Keep(format!("由 {name} 管理，但同一个版本不止一份，用它的命令卸载可能删错"))
                }
                None => Action::Keep(format!("由 {name} 管理")),
                _ if let Some(who) = used.who(i) => Action::Keep(format!("由 {name} 管理，还在使用（{who}）")),
                _ if in_use(&i.root) => Action::Keep(format!("由 {name} 管理，正在运行")),
                _ if let [first, ..] = used.blind.as_slice() => {
                    Action::Keep(format!("由 {name} 管理。看不到 {first} 用的是哪个版本，不能确定它没人用"))
                }
                Some(command) => Action::Owner(command, packages(i).difference(&packages(keep)).cloned().collect()),
            };
        }
        if sys::uid_of(&i.root) != Some(sys::euid()) {
            return Action::Keep("它属于别的账户".into());
        }
        if hides(&ctx.home, i, keep) {
            let place = ctx.show(&keep.root);
            return Action::Keep(format!("别的账户和系统服务也可能在用它，而它们进不去保留的那份（{place}）"));
        }
        if let Some(why) = difference(i, keep, deep) {
            return Action::Keep(why);
        }
        if in_use(&i.root) {
            return Action::Keep("有程序正在使用它".into());
        }
        Action::Merge
    }
}

/// 换成链接之后，会不会有原来能运行它的账户再也运行不了。
#[cfg_attr(windows, allow(dead_code))]
fn hides(home: &Path, i: &Install, keep: &Install) -> bool {
    let open = |exe: &Path| exe.ancestors().all(sys::open_to_all);
    // 家目录即使权限放开，systemd 的 ProtectHome 也会把它整个藏起来。
    let inward = keep.root.starts_with(home) && !i.root.starts_with(home);
    inward || (open(&i.exe) && !open(&keep.exe))
}

/// 找不到使用者的版本：没有任何入口、项目、虚拟环境、链接、脚本或服务用到，也没有进程在跑。
/// 一并给出卸载它的命令。
///
/// 建议合并的副本要靠保留的那份，不能同时又建议卸载它：两条都照做，用副本的项目就坏了。
pub fn idle<'a>(ctx: &Ctx, facts: &'a Facts, used: &Used, copies: &[Duplicate]) -> Vec<(&'a Install, String)> {
    #[cfg(windows)]
    {
        let _ = (ctx, facts, used, copies);
        // TODO(step2): 接入 Windows 进程占用、计划任务、服务与快捷方式引用检查后再给出闲置卸载建议。
        Vec::new()
    }
    #[cfg(unix)]
    {
        let installs = &facts.scan.installs;
        let defaults = doctor::defaults(ctx);
        let now = ctx.suppose(installs.clone(), defaults.clone());
        let mut wanted: BTreeSet<PathBuf> = BTreeSet::new();
        for (rt, pin) in facts.scan.projects.iter().flat_map(|dir| project::pins(dir)) {
            // 能满足要求的都算在用，宁可少报。
            let fits = |i: &&Install| i.runtime == rt && pin.req.matches(rt, &i.version, false);
            if !installs.iter().filter(fits).any(|i| defaults.get(&rt) == Some(&i.exe)) {
                wanted.extend(installs.iter().filter(fits).map(|i| i.exe.clone()));
            }
            // 要求的本机没有时，用的是另外一份；`lts/*` 用的是最新的 LTS，不一定是默认的那份。
            wanted.extend(resolve::fit(&now, rt, &pin).map(|i| i.exe.clone()));
        }
        let kept = |i: &Install| copies.iter().any(|d| matches!(d.action, Action::Merge) && d.keep.exe == i.exe);
        let mut out: Vec<(&Install, String)> = installs
            .iter()
            .filter(|i| matches!(i.owner.kind, OwnerKind::Managed | OwnerKind::Manager) && !kept(i))
            .filter(|i| used.who(i).is_none() && !wanted.contains(&i.exe) && !in_use(&i.root))
            .filter_map(|i| Some((i, i.uninstaller(installs)?)))
            .collect();
        out.sort_by_key(|(i, _)| std::cmp::Reverse(i.size));
        out
    }
}

/// 卸掉这一份之后会换成别的版本的项目。
pub fn projects(ctx: &Ctx, facts: &Facts, gone: &Install) -> Vec<String> {
    let rt = gone.runtime;
    let all = &facts.scan.installs;
    let rest = all.iter().filter(|i| i.exe != gone.exe).cloned().collect();
    let defaults = doctor::defaults(ctx);
    let (now, then) = (ctx.suppose(all.clone(), defaults.clone()), ctx.suppose(rest, defaults));
    let pins = facts.scan.projects.iter().flat_map(|dir| project::pins(dir)).filter(|(r, _)| *r == rt);
    let hurt = pins.filter(|(_, pin)| {
        resolve::fit(&now, rt, pin).is_some_and(|i| i.exe == gone.exe)
            && resolve::fit(&then, rt, pin).is_none_or(|i| i.version != gone.version)
    });
    hurt.map(|(_, pin)| format!("{}（要求 {}）", ctx.show(&pin.file), pin.raw)).collect()
}

/// 用户装进这份运行时里的包，形如 `cowsay@1.6.0`，不含自带的。
pub fn packages(i: &Install) -> BTreeSet<String> {
    pkgs::global(i).into_iter().map(|p| format!("{}@{}", p.name, p.version)).collect()
}

/// 目录里的全部文件：相对路径和属性。有一处读不了就报错，看不全就不能断定两份相同。
#[cfg_attr(windows, allow(dead_code))]
fn files(root: &Path) -> io::Result<BTreeMap<PathBuf, fs::Metadata>> {
    let (mut out, mut todo) = (BTreeMap::new(), vec![root.to_owned()]);
    while let Some(dir) = todo.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let (path, meta) = (entry.path(), entry.metadata()?);
            if entry.file_name() == "__pycache__" {
                continue;
            }
            if meta.is_dir() {
                todo.push(path);
            } else if let Ok(rel) = path.strip_prefix(root) {
                out.insert(rel.to_owned(), meta);
            }
        }
    }
    Ok(out)
}

/// 合并之后会丢掉的东西：副本里有、而保留的那份没有或不一样的。
///
/// 除了装进去的包，还可能有内网证书、改过的配置，甚至是解压到同一个目录的其他程序。
#[cfg_attr(windows, allow(dead_code))]
fn difference(i: &Install, keep: &Install, deep: bool) -> Option<String> {
    let extra: Vec<String> = packages(i).difference(&packages(keep)).cloned().collect();
    if !extra.is_empty() {
        return Some(format!("里面有另一份没有的内容：{}", extra.join("、")));
    }
    let (Ok(ours), Ok(theirs)) = (files(&i.root), files(&keep.root)) else {
        return Some("里面有读不了的文件，无法确认两份相同".into());
    };
    let list = |paths: Vec<&PathBuf>| paths.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("、");
    let extra: Vec<_> = ours.keys().filter(|p| !theirs.contains_key(*p)).take(3).collect();
    if !extra.is_empty() {
        return Some(format!("里面有另一份没有的内容：{}", list(extra)));
    }
    let same = |p: &Path, meta| same_file(&i.root.join(p), meta, &keep.root.join(p), &theirs[p], deep);
    let changed: Vec<_> = ours.iter().filter(|(p, meta)| !same(p, meta)).map(|(p, _)| p).take(3).collect();
    (!changed.is_empty()).then(|| format!("有些文件和另一份不一样，可能是改过的配置：{}", list(changed)))
}

/// 两个文件是否相同。
///
/// 大小和修改时间都一样的，多半是解压同一个压缩包得到的，但不能就此认定：有的压缩包把所有文件的时间写成同一天，
/// 改过一个字的配置也看不出来。`deep` 时一律读内容。
#[cfg_attr(windows, allow(dead_code))]
fn same_file(a: &Path, a_meta: &fs::Metadata, b: &Path, b_meta: &fs::Metadata, deep: bool) -> bool {
    if a_meta.is_symlink() || b_meta.is_symlink() {
        return fs::read_link(a).ok() == fs::read_link(b).ok();
    }
    let brief = |path: &Path, m: &fs::Metadata| (m.is_file(), sys::is_executable(path), m.len());
    let one = || sys::file_id(a).is_some_and(|id| sys::file_id(b) == Some(id));
    let same_time = a_meta.modified().is_ok_and(|t| b_meta.modified().is_ok_and(|other| other == t));
    a_meta.is_file()
        && brief(a, a_meta) == brief(b, b_meta)
        && (one() || same_time && !deep || same_bytes(a, b).unwrap_or(false))
}

#[cfg_attr(windows, allow(dead_code))]
fn same_bytes(a: &Path, b: &Path) -> io::Result<bool> {
    use io::{BufRead, BufReader};
    let mut files =
        [BufReader::with_capacity(1 << 16, fs::File::open(a)?), BufReader::with_capacity(1 << 16, fs::File::open(b)?)];
    loop {
        let [a, b] = &mut files;
        let (x, y) = (a.fill_buf()?, b.fill_buf()?);
        let n = x.len().min(y.len());
        if x[..n] != y[..n] || (n == 0 && x.len() != y.len()) {
            return Ok(false);
        }
        if n == 0 {
            return Ok(true);
        }
        a.consume(n);
        b.consume(n);
    }
}

/// 是否有进程正从这个目录运行。
pub fn in_use(root: &Path) -> bool {
    #[cfg(unix)]
    {
        let running = fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| fs::read_link(e.path().join("exe")).ok());
        running.into_iter().any(|exe| exe.starts_with(root))
    }
    #[cfg(windows)]
    {
        let _ = root;
        // TODO(step2): CreateToolhelp32Snapshot + QueryFullProcessImageNameW 检查运行中的进程路径。
        false
    }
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
            Some(Duplicate { action: Action::Owner(command, _), .. }) => {
                bail!("{} 归别的工具管，不能合并。不需要就运行：{command}", path.display())
            }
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
        // 跨文件系统改名会失败，那就隔离在原地旁边。
        let device = |p: &Path| sys::file_id(p).map(|(device, _)| device);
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
    Journal::open(ctx.layout.journal()).apply("合并重复的运行时", steps)
}

/// 仍在隔离区里的目录及大小。
pub fn quarantined(ctx: &Ctx) -> Result<Vec<(PathBuf, u64)>> {
    let journal = Journal::open(ctx.layout.journal());
    let steps = journal.list()?.into_iter().filter(|r| r.status == Status::Done).flat_map(|r| r.steps);
    let dirs = steps.filter_map(|s| if let Step::Move { to, .. } = s { Some(to) } else { None });
    Ok(dirs.filter(|d| d.is_dir()).map(|d| (d.clone(), walk::size(&d))).collect())
}

/// 一块缓存怎么清。
enum Purge {
    /// 都能重新下载或编译出来，直接删掉就行。工具自己的清理命令清的是它现在的设置指着的地方，
    /// 有时还要看在哪个目录里运行，不一定是列出来的这一块。
    Remove,
    /// 里面的文件设成了只读，要先放开。
    Unlock,
    /// 要由那个工具来判断哪些还有用。后面是把缓存换到别处的变量：换走之后，留在这里的就没人用了。
    Tool(&'static str, &'static str),
    /// 环境里的文件可能是链接到这里的，那个工具不在了，也不能直接删。
    Linked(&'static str),
    /// 说不准，由人来判断。
    Ask(&'static str),
}

/// (相对家目录的路径, 用途, 怎么清)。
#[cfg(unix)]
const CACHES: &[(&str, &str, Purge)] = &[
    (".npm/_cacache", "npm 下载缓存", Purge::Remove),
    (".cache/pip", "pip 下载缓存", Purge::Remove),
    (".cache/uv", "uv 缓存", Purge::Tool("uv cache prune", "UV_CACHE_DIR")),
    (".cache/yarn", "Yarn 缓存", Purge::Remove),
    (".bun/install/cache", "Bun 下载缓存", Purge::Remove),
    (".local/share/pnpm/store", "pnpm 仓库", Purge::Linked("pnpm store prune")),
    (".cache/go-build", "Go 编译缓存", Purge::Remove),
    ("go/pkg/mod", "Go 模块缓存", Purge::Unlock),
    (".gradle/caches", "Gradle 缓存", Purge::Remove),
    (
        ".m2/repository",
        "Maven 本地仓库",
        // 里面混着 mvn install 装进去的本地包，那些下载不回来。
        Purge::Ask("其中自己 mvn install 的包无法重新下载，只删确定不要的"),
    ),
    (".nvm/.cache", "nvm 下载缓存", Purge::Remove),
    (".cache/node-gyp", "node-gyp 头文件", Purge::Remove),
    ("miniforge3/pkgs", "conda 包缓存", Purge::Linked("conda clean --all --yes")),
    ("miniconda3/pkgs", "conda 包缓存", Purge::Linked("conda clean --all --yes")),
    ("anaconda3/pkgs", "conda 包缓存", Purge::Linked("conda clean --all --yes")),
];

/// 清理一块缓存的命令，照抄就能用；不能放心照抄的，返回该怎么办。
///
/// `call` 告诉我们一个工具现在怎么运行，`link` 是这个目录本身是个链接：删掉链接腾不出地方。
#[cfg(unix)]
fn purge(
    dir: &str,
    how: &Purge,
    link: bool,
    env: &Vars,
    call: &dyn Fn(&str) -> Option<String>,
) -> Result<String, String> {
    let (inner, all) = if link { ("/.", "/*") } else { ("", "") };
    let remove = format!("rm -rf ~/{dir}{all}");
    let by = |cmd: &str| {
        let (tool, rest) = cmd.split_once(' ')?;
        Some(format!("{} {rest}", call(tool)?))
    };
    match how {
        Purge::Remove => Ok(remove),
        Purge::Unlock => Ok(format!("chmod -R u+w ~/{dir}{inner} && {remove}")),
        Purge::Tool(cmd, moved) => Ok(by(cmd).filter(|_| !env.contains_key(*moved)).unwrap_or(remove)),
        Purge::Linked(cmd) => by(cmd).ok_or_else(|| {
            let tool = cmd.split(' ').next().unwrap_or_default();
            format!("找不到 {tool} 了。已经装好的包可能还链接着这里的文件，先确认没有人在用")
        }),
        Purge::Ask(why) => Err((*why).to_owned()),
    }
}

/// 一块可以清掉的缓存。
#[derive(Clone, Serialize, Deserialize)]
pub struct Cache {
    pub dir: PathBuf,
    pub name: String,
    pub fix: String,
    /// 可以由网页/命令行一键执行清理（Windows 第一步只读版恒为 `false`）。
    pub safe: bool,
    /// `fix` 是可以原样复制执行的清理命令（而非“先别清空”或 `Purge::Ask` 这类文字提示）。
    #[serde(default)]
    pub copyable: bool,
    pub size: u64,
}

/// 清理这个目录的命令。
#[cfg(unix)]
pub fn command(ctx: &Ctx, dir: &Path, env: &Vars, call: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let (place, _, how) = CACHES.iter().find(|(place, ..)| ctx.home.join(place) == dir)?;
    purge(place, how, dir.is_symlink(), env, call).ok()
}

/// Windows 第一步严格只读，不开放网页/命令行一键删除缓存。
#[cfg(windows)]
pub fn command(_ctx: &Ctx, _dir: &Path, _env: &Vars, _call: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    None
}

/// 家目录里的大块缓存。`env` 是用户终端里的环境变量。
#[cfg(unix)]
pub fn caches(ctx: &Ctx, used: &Used, env: &Vars, call: &dyn Fn(&str) -> Option<String>) -> Vec<Cache> {
    let cache = |(place, name, how): &(&str, &str, Purge)| {
        let dir = ctx.home.join(place);
        // 家目录里的一段常常是链接，链到更大的盘上。
        let real = fs::canonicalize(&dir).ok().filter(|real| real.is_dir())?;
        // Go 会把自动下载的工具链放进模块缓存，它可能正是用户在用的那份。
        let user = used.by.iter().find(|(exe, _)| exe.starts_with(&dir) || exe.starts_with(&real));
        let (fix, safe) = match (user, purge(place, how, dir.is_symlink(), env, call)) {
            (Some((_, who)), _) => (format!("先别清空：{} 正在用里面的程序", who.join("、")), false),
            (None, Ok(cmd)) => (cmd, true),
            (None, Err(why)) => (why, false),
        };
        // 项目里还链接着的文件，清掉缓存也腾不出地方。
        Some(Cache { name: (*name).into(), fix, safe, copyable: safe, size: pkgs::weigh(&real).own, dir })
    };
    let mut out: Vec<Cache> = CACHES.iter().filter_map(cache).filter(|c| c.size > 50 << 20).collect();
    out.sort_by_key(|c| std::cmp::Reverse(c.size));
    out
}

#[cfg(windows)]
fn win_env_ci<'a>(env: &'a Vars, want: &str) -> Option<&'a str> {
    env.iter().find(|(k, v)| k.eq_ignore_ascii_case(want) && !v.trim().is_empty()).map(|(_, v)| v.trim())
}

/// Windows 只读扫描常见包管理器与构建缓存体积（按 `sys::real_path` 去重，第一步保持 `safe: false` 不开放删除动作）。
#[cfg(windows)]
pub fn caches(ctx: &Ctx, used: &Used, env: &Vars, call: &dyn Fn(&str) -> Option<String>) -> Vec<Cache> {
    let env_ci = |want: &str| win_env_ci(env, want);
    let local_app = env_ci("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| ctx.home.join(r"AppData\Local"));
    let roaming_app = env_ci("APPDATA").map(PathBuf::from).unwrap_or_else(|| ctx.home.join(r"AppData\Roaming"));

    let mut spots: Vec<(PathBuf, &'static str, Purge)> = Vec::new();
    let local_items: &[(&str, &'static str, Purge)] = &[
        ("npm-cache", "npm 下载缓存", Purge::Remove),
        (r"pip\Cache", "pip 下载缓存", Purge::Remove),
        (r"uv\cache", "uv 缓存", Purge::Tool("uv cache prune", "UV_CACHE_DIR")),
        (r"Yarn\Cache", "Yarn 缓存", Purge::Remove),
        (r"Yarn\Berry\cache", "Yarn Berry 缓存", Purge::Remove),
        (r"node-gyp\Cache", "node-gyp 头文件", Purge::Remove),
        ("go-build", "Go 编译缓存", Purge::Remove),
        (r"pnpm\store", "pnpm 仓库", Purge::Linked("pnpm store prune")),
        (r"conda\conda\pkgs", "conda 包缓存", Purge::Linked("conda clean --all --yes")),
        (r"miniforge3\pkgs", "conda 包缓存", Purge::Linked("conda clean --all --yes")),
        (r"miniconda3\pkgs", "conda 包缓存", Purge::Linked("conda clean --all --yes")),
        (r"anaconda3\pkgs", "conda 包缓存", Purge::Linked("conda clean --all --yes")),
        (r"pypoetry\Cache\cache", "Poetry 下载缓存", Purge::Remove),
        (r"pypoetry\Cache\artifacts", "Poetry 构建缓存", Purge::Remove),
    ];
    for (rel, name, how) in local_items {
        spots.push((local_app.join(rel), name, how.clone_purge()));
    }

    for drive in sys::local_fixed_drives() {
        spots.push((drive.join(".pnpm-store"), "pnpm 仓库", Purge::Linked("pnpm store prune")));
    }

    let home_items: &[(&str, &'static str, Purge)] = &[
        (r".bun\install\cache", "Bun 下载缓存", Purge::Remove),
        (r"go\pkg\mod", "Go 模块缓存", Purge::Unlock),
        (r".gradle\caches", "Gradle 缓存", Purge::Remove),
        (r".m2\repository", "Maven 本地仓库", Purge::Ask("其中自己 mvn install 的包无法重新下载，只删确定不要的")),
        (r".conda\pkgs", "conda 包缓存", Purge::Linked("conda clean --all --yes")),
        (r"miniforge3\pkgs", "conda 包缓存", Purge::Linked("conda clean --all --yes")),
        (r"miniconda3\pkgs", "conda 包缓存", Purge::Linked("conda clean --all --yes")),
        (r"anaconda3\pkgs", "conda 包缓存", Purge::Linked("conda clean --all --yes")),
        (r"scoop\cache", "Scoop 下载缓存", Purge::Remove),
    ];
    for (rel, name, how) in home_items {
        spots.push((ctx.home.join(rel), name, how.clone_purge()));
    }

    // 环境变量与配置文件迁移过的缓存位置（如 `%GOPATH%\pkg\mod`、`%AppData%\go\env`、`.npmrc` 的 `cache=`）。
    if let Some(gomod) = env_ci("GOMODCACHE").and_then(sys::noted_path) {
        spots.push((gomod, "Go 模块缓存", Purge::Unlock));
    }
    if let Some(gopath) = env_ci("GOPATH") {
        for gp in sys::path_dirs(gopath) {
            spots.push((gp.join(r"pkg\mod"), "Go 模块缓存", Purge::Unlock));
        }
    }
    if let Some(go_env_text) = sys::read_text(&roaming_app.join(r"go\env")) {
        for line in go_env_text.lines() {
            let trimmed = line.trim();
            if let Some(val) = trimmed.strip_prefix("GOMODCACHE=").and_then(|v| sys::noted_path(v.trim_matches('"'))) {
                spots.push((val, "Go 模块缓存", Purge::Unlock));
            } else if let Some(val) = trimmed.strip_prefix("GOPATH=") {
                for gp in sys::path_dirs(val.trim_matches('"')) {
                    spots.push((gp.join(r"pkg\mod"), "Go 模块缓存", Purge::Unlock));
                }
            } else if let Some(val) =
                trimmed.strip_prefix("GOCACHE=").and_then(|v| sys::noted_path(v.trim_matches('"')))
            {
                spots.push((val, "Go 编译缓存", Purge::Remove));
            }
        }
    }
    if let Some(gocache) = env_ci("GOCACHE").and_then(sys::noted_path) {
        spots.push((gocache, "Go 编译缓存", Purge::Remove));
    }
    if let Some(uv_cache) = env_ci("UV_CACHE_DIR").and_then(sys::noted_path) {
        spots.push((uv_cache, "uv 缓存", Purge::Tool("uv cache prune", "UV_CACHE_DIR")));
    }
    if let Some(pip_cache) = env_ci("PIP_CACHE_DIR").and_then(sys::noted_path) {
        spots.push((pip_cache, "pip 下载缓存", Purge::Remove));
    }
    if let Some(npm_cache) = env_ci("npm_config_cache").and_then(sys::noted_path) {
        spots.push((npm_cache, "npm 下载缓存", Purge::Remove));
    }
    if let Some(npmrc) = sys::read_text(&ctx.home.join(".npmrc")) {
        for line in npmrc.lines() {
            if let Some(val) =
                line.trim().strip_prefix("cache=").and_then(|v| sys::noted_path(v.trim().trim_matches('"')))
            {
                spots.push((val, "npm 下载缓存", Purge::Remove));
            }
        }
    }

    let norm_key = |p: &Path| p.display().to_string().replace('/', r"\").trim_end_matches('\\').to_ascii_lowercase();
    let starts_with_ci = |child: &Path, base: &Path| {
        let ck = norm_key(child);
        let bk = norm_key(base);
        !bk.is_empty() && (ck == bk || (ck.starts_with(&bk) && ck.as_bytes().get(bk.len()) == Some(&b'\\')))
    };

    let mut seen_real = BTreeSet::new();
    let mut out = Vec::new();
    for (dir, name, how) in spots {
        if !dir.exists() {
            continue;
        }
        let real = sys::real_path(&dir);
        if !real.is_dir() || !seen_real.insert(norm_key(&real)) {
            continue;
        }
        let size = pkgs::weigh(&real).own;
        if size <= 50 << 20 {
            continue;
        }
        let user = used.by.iter().find(|(exe, _)| starts_with_ci(exe, &dir) || starts_with_ci(exe, &real));
        let is_link = sys::is_junction(&dir) || fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_symlink());
        let (fix, copyable) = match (user, win_purge_hint(&dir, &how, is_link, env, call)) {
            (Some((_, who)), _) => (format!("先别清空：{} 正在用里面的程序", who.join("、")), false),
            (None, Ok(cmd)) => (cmd, true),
            (None, Err(why)) => (why, false),
        };
        out.push(Cache { dir, name: name.into(), fix, safe: false, copyable, size });
    }
    out.sort_by_key(|c| std::cmp::Reverse(c.size));
    out
}

#[cfg(windows)]
impl Purge {
    fn clone_purge(&self) -> Self {
        match *self {
            Purge::Remove => Purge::Remove,
            Purge::Unlock => Purge::Unlock,
            Purge::Tool(a, b) => Purge::Tool(a, b),
            Purge::Linked(a) => Purge::Linked(a),
            Purge::Ask(a) => Purge::Ask(a),
        }
    }
}

#[cfg(windows)]
fn win_purge_hint(
    dir: &Path,
    how: &Purge,
    is_link: bool,
    env: &Vars,
    call: &dyn Fn(&str) -> Option<String>,
) -> std::result::Result<String, String> {
    let abs = dir.display().to_string().replace('/', r"\");
    let verbatim = if abs.starts_with(r"\\?\") { abs.clone() } else { format!(r"\\?\{abs}") };
    let esc = verbatim.replace('\'', "''");
    let remove = if is_link {
        format!(
            "if (Test-Path -LiteralPath '{esc}') {{ Get-ChildItem -LiteralPath '{esc}' -Force | Remove-Item -Recurse -Force }}"
        )
    } else {
        format!("if (Test-Path -LiteralPath '{esc}') {{ Remove-Item -LiteralPath '{esc}' -Recurse -Force }}")
    };
    let by = |cmd: &str| {
        let (tool, rest) = cmd.split_once(' ')?;
        Some(format!("{} {rest}", call(tool)?))
    };
    match how {
        Purge::Remove | Purge::Unlock => Ok(remove),
        Purge::Tool(cmd, moved) => Ok(by(cmd).filter(|_| win_env_ci(env, moved).is_none()).unwrap_or(remove)),
        Purge::Linked(cmd) => match by(cmd) {
            Some(spelled) if cmd.starts_with("pnpm ") && abs.as_bytes().get(1) == Some(&b':') => {
                let drive_root = &abs[..3];
                Ok(format!("Set-Location -LiteralPath '{drive_root}'; if ($?) {{ {spelled} }}"))
            }
            Some(spelled) => Ok(spelled),
            None => {
                let tool = cmd.split(' ').next().unwrap_or_default();
                Err(format!("找不到 {tool} 了。已经装好的包可能还链接着这里的文件，先确认没有人在用"))
            }
        },
        Purge::Ask(why) => Err((*why).to_owned()),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::model::Owner;

    fn node(root: PathBuf) -> Install {
        put(&root, "include/node/node.h", "");
        put(&root, "lib/node_modules/npm/package.json", "{}");
        let owner = Owner { kind: OwnerKind::Standalone, name: String::new(), remove: None };
        Install { owner, ..Install::sample(Runtime::Node, "20.1.0", &root) }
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
        assert_eq!(difference(&copy, &keep, true), None);
        let says =
            |part: &str| assert!(difference(&copy, &keep, true).is_some_and(|d| d.ends_with(part)), "应当提到 {part}");
        // 同一个 @scope 下的不同包、同一个包的不同版本，都算另有内容。
        put(&keep.root, "lib/node_modules/@a/x/package.json", r#"{"version":"1.0.0"}"#);
        put(&copy.root, "lib/node_modules/@a/x/package.json", r#"{"version":"1.0.0"}"#);
        assert_eq!(difference(&copy, &keep, true), None);
        put(&copy.root, "lib/node_modules/@a/y/package.json", r#"{"version":"2.0.0"}"#);
        says("@a/y@2.0.0");
        fs::remove_dir_all(copy.root.join("lib/node_modules/@a/y")).unwrap();
        put(&copy.root, "lib/node_modules/@a/x/package.json", r#"{"version":"1.1.0"}"#);
        says("@a/x@1.1.0");
        put(&copy.root, "lib/node_modules/@a/x/package.json", r#"{"version":"1.0.0"}"#);
        // 别的程序也解压在同一个目录里。
        put(&copy.root, "bin/terraform", "");
        says("bin/terraform");
        fs::remove_file(copy.root.join("bin/terraform")).unwrap();
        // 改过的配置，长度一样也要看出来。
        put(&copy.root, "etc/npmrc", "registry=a");
        put(&keep.root, "etc/npmrc", "registry=b");
        sys::set_mtime(&keep.root.join("etc/npmrc"), 1);
        says("etc/npmrc");
        put(&keep.root, "etc/npmrc", "registry=a");
        sys::set_mtime(&keep.root.join("etc/npmrc"), 1);
        assert_eq!(difference(&copy, &keep, true), None, "内容相同，只是时间不同");
        // 时间、长度都一样，内容不一样：压缩包里的时间常常统一写成同一天。
        put(&copy.root, "etc/npmrc", "registry=c");
        sys::set_mtime(&copy.root.join("etc/npmrc"), 1);
        assert_eq!(difference(&copy, &keep, false), None, "只是列出来看，不读内容");
        says("etc/npmrc");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cache_commands_clean_exactly_what_is_listed() {
        let here = |tool: &str| Some(if tool == "uv" { "~/.local/bin/uv".to_owned() } else { tool.to_owned() });
        let gone = |_: &str| None;
        let (plain, moved) = (Vars::new(), Vars::from([("UV_CACHE_DIR".to_owned(), "/data/uv".to_owned())]));
        for (dir, _, how) in CACHES {
            for (link, end) in [(false, ""), (true, "/*")] {
                for text in [purge(dir, how, link, &plain, &here), purge(dir, how, link, &moved, &gone)] {
                    let Ok(text) = text else { continue };
                    // 直接删的只能是这块缓存自己；它是个链接时，删的是里面的东西。
                    let whole = text.ends_with(&format!("rm -rf ~/{dir}{end}"));
                    assert!(text.is_ascii() && (!text.contains("rm -rf") || whole), "{text}");
                }
            }
        }
        let by = |dir: &str, env: &Vars, call: &dyn Fn(&str) -> Option<String>| {
            let (_, _, how) = CACHES.iter().find(|(place, ..)| *place == dir).unwrap();
            purge(dir, how, false, env, call)
        };
        assert_eq!(by(".cache/uv", &plain, &here).unwrap(), "~/.local/bin/uv cache prune");
        assert_eq!(by(".cache/uv", &moved, &here).unwrap(), "rm -rf ~/.cache/uv", "它现在清的是别处");
        assert!(by("go/pkg/mod", &plain, &here).unwrap().starts_with("chmod -R u+w ~/go/pkg/mod && "));
        for dir in ["miniconda3/pkgs", ".local/share/pnpm/store"] {
            assert!(by(dir, &plain, &here).is_ok() && by(dir, &plain, &gone).unwrap_err().contains("找不到"));
        }
        assert!(by(".m2/repository", &plain, &here).is_err());
    }

    #[test]
    fn a_toolchain_in_use_protects_the_cache_it_lives_in() {
        let home = fs::canonicalize(sys::temp_dir("cache")).unwrap();
        let ctx = Ctx::at(&home);
        fs::create_dir_all(home.join("disk/pkg/mod/toolchain")).unwrap();
        fs::write(home.join("disk/pkg/mod/big"), vec![0; 51 << 20]).unwrap();
        // ~/go 是个链接，记着的是真实路径。
        std::os::unix::fs::symlink(home.join("disk"), home.join("go")).unwrap();
        let look = |used: &Used| caches(&ctx, used, &Vars::new(), &|_| None).remove(0);
        assert!(look(&Used::default()).safe);
        let exe = home.join("disk/pkg/mod/toolchain/go");
        let used = Used { by: BTreeMap::from([(exe, vec!["终端".into()])]), ..Used::default() };
        assert!(look(&used).fix.contains("先别清空：终端"));
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn never_suggests_removing_a_copy_that_matters() {
        let dir = fs::canonicalize(sys::temp_dir("judge")).unwrap();
        let ctx = Ctx::at(&dir.join("home"));
        let nvm = |at: &str| {
            let owner =
                Owner { kind: OwnerKind::Manager, name: "nvm".into(), remove: Some("nvm uninstall 20.1.0".into()) };
            put(&dir.join(at), ".nvm/nvm.sh", "");
            Install { owner, ..node(dir.join(at).join(".nvm/versions/node/v20.1.0")) }
        };
        let (keep, mine, backup) = (node(dir.join("home/keep")), nvm("home"), nvm("backup"));
        put(&mine.root, "lib/node_modules/cowsay/package.json", r#"{"version":"1.6.0"}"#);
        let two = [keep.clone(), mine.clone()];
        let nobody = Used::default();
        let Action::Owner(command, lost) = judge(&ctx, &mine, &keep, &two, &nobody, true) else {
            panic!("应当能卸载")
        };
        assert!(command.ends_with("nvm uninstall 20.1.0'"), "{command}");
        assert_eq!(lost, ["cowsay@1.6.0"]);
        let kept = |i: &Install, all: &[Install], used: &Used| match judge(&ctx, i, &keep, all, used, true) {
            Action::Keep(why) => why,
            _ => panic!("应当保留"),
        };
        // 终端或虚拟环境正在用它；或者有入口看不到，说不准。
        let busy = Used { by: BTreeMap::from([(mine.exe.clone(), vec!["SSH 登录".into()])]), ..Used::default() };
        assert!(kept(&mine, &two, &busy).contains("SSH 登录"));
        let before = Used { before: BTreeSet::from([mine.exe.clone()]), ..Used::default() };
        assert!(kept(&mine, &two, &before).contains("撤销"));
        let blind = Used { blind: vec!["bash -ic".into()], ..Used::default() };
        assert!(kept(&mine, &two, &blind).contains("bash -ic"));
        // 备份里也有一份：nvm 只认版本号，删掉的会是家目录里那份。
        let three = [keep.clone(), mine.clone(), backup.clone()];
        for copy in [&mine, &backup] {
            kept(copy, &three, &nobody);
            assert_eq!(copy.uninstaller(&three), None);
        }
        // 家目录之外的副本，可能是别的账户或系统服务在用，换成通往家目录的链接它们就进不去了。
        let service = node(dir.join("srv/app/node"));
        assert!(kept(&service, &two, &nobody).contains("系统服务"));
        // JDK 8 里套着一份 jre，那是同一份安装。
        let inner = Install { root: mine.root.join("jre"), ..mine.clone() };
        assert!(mine.uninstaller(&[mine.clone(), inner]).is_some());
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

#[cfg(all(test, windows))]
mod win_tests {
    use super::*;

    #[test]
    fn windows_caches_scans_localappdata_home_and_gopath_readonly_with_real_path_dedup() {
        let sandbox = sys::real_path(&sys::temp_dir("win-caches"));
        let home = sandbox.join("Users/Alice");
        let local_app = home.join("AppData/Local");
        let ext_gopath = sandbox.join("D_gopath");

        let npm_cache = local_app.join("npm-cache");
        let uv_cache = local_app.join("uv/cache");
        let go_mod = ext_gopath.join("pkg/mod");
        for d in [&npm_cache, &uv_cache, &go_mod] {
            fs::create_dir_all(d).unwrap();
        }
        // 写入 >50 MiB 真实字节使体积超过 `caches` 的 50 MiB 展示阈值
        let blob = vec![0xABu8; 53 << 20];
        fs::write(npm_cache.join("pack.bin"), &blob).unwrap();
        fs::write(uv_cache.join("wheel.bin"), &blob).unwrap();
        fs::write(go_mod.join("cache.bin"), &blob).unwrap();

        // `%UserProfile%\go` 作为指向 `D_gopath` 的目录联接，验证 `real_path` 去重不会把同一块 Go 模块缓存算两遍
        sys::create_junction(&ext_gopath, &home.join("go")).unwrap();

        let active_toolchain = go_mod.join(r"golang.org\toolchain@v0.0.1-go1.27.3.windows-amd64\bin\go.exe");
        let mut used = Used::default();
        used.by.insert(active_toolchain, vec!["新开终端".into()]);

        let mut env = Vars::new();
        env.insert("LOCALAPPDATA".into(), local_app.display().to_string());
        env.insert("USERPROFILE".into(), home.display().to_string());
        env.insert("GOPATH".into(), ext_gopath.display().to_string());

        let ctx = Ctx::at(&home);
        let found = caches(&ctx, &used, &env, &|cmd| (cmd == "uv").then(|| "uv".into()));

        let names: Vec<&str> = found.iter().map(|c| c.name.as_str()).collect();
        assert!(names.contains(&"npm 下载缓存"), "应扫出 LocalAppData\\npm-cache: {names:?}");
        assert!(names.contains(&"uv 缓存"), "应扫出 LocalAppData\\uv\\cache: {names:?}");
        assert_eq!(
            found.iter().filter(|c| c.name == "Go 模块缓存").count(),
            1,
            "联接与 GOPATH 指向同一真实目录时必须按 real_path 去重: {names:?}"
        );
        // 第一步严格只读，`safe` 均为 false；纯命令 `copyable` 为 true，被占用的 Go 模块缓存提示“先别清空”且 `copyable` 为 false
        assert!(found.iter().all(|c| !c.safe), "Windows 第一步只读版本不应将缓存标为可一键删除");
        assert!(found.iter().find(|c| c.name == "npm 下载缓存").unwrap().copyable);
        let go_item = found.iter().find(|c| c.name == "Go 模块缓存").unwrap();
        assert!(!go_item.copyable, "被占用的缓存提示文字不应允许显示复制命令按钮");
        assert!(go_item.fix.contains("先别清空"), "活跃工具链所在的 Go 模块缓存必须受保护: {}", go_item.fix);

        let _ = fs::remove_dir(home.join("go"));
        fs::remove_dir_all(sandbox).unwrap();
    }
}
