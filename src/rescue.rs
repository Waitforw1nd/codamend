//! 救援：把诊断变成一份可审阅的方案，执行后逐条校验，不对就整笔还原。
//!
//! 三条不变量，任何一条不成立都不算成功：
//! 1. 不丢命令：之前能找到的命令，之后都还能找到。
//! 2. 不越界：除了声明接管的命令，其余命令仍指向原来的程序。
//! 3. 说到做到：接管的命令在每个入口都落到垫片，且版本与方案一致。

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, anyhow, bail};

use crate::{
    doctor::{self, Facts, Gather, Hit},
    journal::{Journal, Outcome, Record, Status, Step, Swaps},
    model::{Health, Install, Runtime},
    probe::{Probe, Scene, ShellKind},
    project,
    rc::{self, Issue},
    resolve, scan, shim,
    state::{Ctx, Kept},
    sys, table,
    venv::Venv,
    version::{Req, Version},
};

#[derive(Default)]
pub struct Options {
    pub defaults: Vec<(Runtime, Wish)>,
}

/// 用户点名要的那一份。
pub enum Wish {
    Version(Req),
    /// 同一个版本有好几份时，直接给出位置。
    Exe(PathBuf),
}

impl Wish {
    fn fits(&self, i: &Install) -> bool {
        match self {
            Wish::Version(req) => req.matches(i.runtime, &i.version, true),
            Wish::Exe(exe) => i.exe == *exe,
        }
    }
}

pub struct Edit {
    pub path: PathBuf,
    pub created: bool,
    pub issues: Vec<Issue>,
    /// 结构看不懂，只加了接入块。
    pub opaque: bool,
    step: Step,
}

pub struct Chosen {
    pub runtime: Runtime,
    pub install: Install,
    pub why: String,
    /// 选中的这份原来没有哪个入口在用，而版本完全相同的还有一份，用户要的可能是它。
    pub twin: Option<PathBuf>,
}

/// 执行方案后版本会变的一条命令。
pub struct Change {
    pub what: &'static str,
    pub from: Version,
    pub to: Version,
    /// 有变化的入口，所有入口都一样时是空的。
    pub scenes: Vec<String>,
}

/// 正在用的这一份好好的，但不能登记，所以整个运行时都不接管。
pub struct LeftAlone {
    /// 诊断里用的代号。
    pub code: &'static str,
    pub runtime: Runtime,
    pub path: PathBuf,
    pub version: Version,
    pub why: String,
    /// 想接管的话怎么办。
    pub how: String,
}

/// 与 `python3` 不是同一个版本、要照旧保留的 `python`。
pub struct Python {
    /// 在 PATH 里的位置。
    pub path: PathBuf,
    /// 真正要运行的程序，见 `state::Kept`。
    run: PathBuf,
    pub version: Version,
}

pub struct Plan {
    pub adopt: Vec<Install>,
    pub defaults: Vec<Chosen>,
    pub left: Vec<LeftAlone>,
    /// 哪个入口的哪条命令会换版本。用户靠它决定要不要执行，一处都不能漏。
    pub changes: Vec<Change>,
    pub edits: Vec<Edit>,
    pub venvs: Vec<(Venv, Install)>,
    pub links: Vec<Step>,
    /// 以前登记过、照现在的规则不该登记，但本机只剩它能用的。
    pub kept: Vec<Install>,
    /// 以前登记过、照现在的规则不该登记的，见 `Ctx::doubts`。
    pub dropped: Vec<Install>,
    /// 用户自己解压、但没放进 PATH 的安装。没运行过，要由用户确认来源。
    pub unknown: Vec<Install>,
    /// 首次接管后，会按自己的声明换用非默认版本的项目：(声明文件, 将用的安装)。
    pub follows: Vec<(PathBuf, Install)>,
    /// 照旧保留的 `python`。
    pub python: Vec<Python>,
    /// 一打开就激活了 Python 环境的入口：(入口, 环境)。那里的 python 照旧归它。
    pub inside: Vec<(String, PathBuf)>,
    /// 拿不到环境的入口，不知道那里现在用的是哪个版本。
    pub blind: Vec<String>,
}

impl Plan {
    /// 除登记外是否还有要改的东西。
    pub fn is_noop(&self) -> bool {
        self.edits.is_empty() && self.venvs.is_empty() && self.links.is_empty()
    }
}

pub fn plan(ctx: &Ctx, facts: &Facts, opts: &Options) -> Result<Plan> {
    let mut adopt: Vec<Install> = facts.scan.installs.iter().filter(|i| i.eligible()).cloned().collect();
    let mut dropped: Vec<Install> = ctx.doubts(&facts.scan.installs).into_iter().cloned().collect();
    let mut kept = Vec::new();
    let mut defaults = Vec::new();
    let mut left = Vec::new();
    for rt in Runtime::ALL {
        let named = opts.defaults.iter().any(|(r, _)| *r == rt);
        if let Some(alone) = left_alone(ctx, facts, rt).filter(|_| !named) {
            left.push(alone);
        } else if let Some((install, why)) = choose_default(ctx, facts, rt, opts)? {
            let busy =
                faced(facts).any(|(_, i)| facts.hits[i].get(&rt).is_some_and(|h| h.exe.as_ref() == Some(&install.exe)));
            let twin = adopt.iter().find(|i| !busy && i.exe != install.exe && i.spec() == install.spec());
            defaults.push(Chosen { runtime: rt, twin: twin.map(|i| i.root.clone()), install, why });
        } else if let Some(at) =
            dropped.iter().position(|i| facts.attached && ctx.default_of(rt).is_some_and(|d| d.exe == i.exe))
        {
            // 只剩它了。不接着用，命令就没了；方案里写明，执行就算点过头。
            let install = dropped.remove(at);
            adopt.push(install.clone());
            kept.push(install.clone());
            let why = "在一个项目里，但本机没有别的能用，先照旧".into();
            defaults.push(Chosen { runtime: rt, install, why, twin: None });
        }
    }
    if defaults.is_empty() {
        let first = left.first().map(|l| format!("\n  {}：{}", l.runtime.label(), l.why)).unwrap_or_default();
        bail!("本机没有找到可以接管的 Node.js、Python、Java 或 Go。先装一个：codamend install node{first}");
    }
    let unverified = |i: &&Install| i.health == Health::Unverified && i.owner.adoptable();
    let unknown = facts.scan.installs.iter().filter(unverified).cloned().collect();

    let mut edits = Vec::new();
    let mut seen = BTreeSet::new();
    for (file, analysis) in &facts.rcs {
        // 多个启动脚本可能是同一个文件的链接，只改一次。
        if !seen.insert(fs::canonicalize(&file.path).unwrap_or_else(|_| file.path.clone())) {
            continue;
        }
        let env_file = if file.shell == ShellKind::Fish { ctx.layout.env_fish() } else { ctx.layout.env_sh() };
        let shown = match env_file.strip_prefix(&ctx.home) {
            Ok(rest) => format!("$HOME/{}", rest.display()),
            Err(_) => env_file.display().to_string(),
        };
        let mut issues = analysis.issues.clone();
        let mut after = rc::edit(file, &issues, &shown);
        // 兜底：万一逐行判断没看出的语法被改坏，退回只加接入块。
        if !file.broken && !rc::syntax_ok(file.shell, &after) {
            issues.clear();
            after = rc::edit(file, &issues, &shown);
        }
        if file.text.as_ref() != Some(&after) {
            edits.push(Edit {
                path: file.path.clone(),
                created: file.text.is_none(),
                issues,
                opaque: analysis.opaque,
                step: Step::Write {
                    path: file.path.clone(),
                    before: file.text.clone(),
                    after: Some(after),
                    why: "接入垫片并停用失效的行".into(),
                },
            });
        }
    }

    let venvs =
        facts.venvs.iter().filter_map(|v| Some((v.clone(), v.successor(&facts.scan.installs)?.clone()))).collect();
    let mut links: Vec<Step> = facts
        .dangling
        .iter()
        .map(|(path, target)| Step::Link {
            path: path.clone(),
            before: Some(target.clone()),
            after: None,
            why: "清掉断掉的命令链接".into(),
        })
        .collect();
    if sys::euid() == 0
        && let Some((now, want)) = doctor::relinked_system_python()
    {
        links.push(Step::Link {
            path: "/usr/bin/python3".into(),
            before: Some(now),
            after: Some(want),
            why: "系统 Python 改回发行版自带的版本".into(),
        });
    }
    let picks = defaults.iter().map(|d| (d.runtime, d.install.exe.clone())).collect();
    let after = ctx.suppose(adopt.clone(), picks);
    let follows = if facts.attached { Vec::new() } else { follows(&after, facts) };
    let python = after.default_of(Runtime::Python).map(|i| split_python(ctx, facts, &i.version)).unwrap_or_default();
    let changes = defaults.iter().flat_map(|d| changes(&after, facts, &d.install, &python)).collect();
    let inside = faced(facts).filter_map(|(p, _)| Some((p.label(), p.activated()?.to_owned()))).collect();
    let blind = facts.probes.blind.clone();
    Ok(Plan {
        adopt,
        kept,
        dropped,
        defaults,
        left,
        changes,
        edits,
        venvs,
        links,
        unknown,
        follows,
        python,
        inside,
        blind,
    })
}

/// 用户面对的各个入口。cron 和系统服务不读启动脚本，改动影响不到它们。
fn faced(facts: &Facts) -> impl Iterator<Item = (&Probe, usize)> {
    facts.probes.ok.iter().zip(0..).filter(|(p, _)| p.scene != Scene::Bare)
}

/// 换成 `install` 之后，哪些入口里的哪些命令会换版本。`after` 是接管之后的样子。
fn changes(after: &Ctx, facts: &Facts, install: &Install, kept: &[Python]) -> Vec<Change> {
    let (rt, to) = (install.runtime, &install.version);
    let now = |(p, i): (&Probe, usize)| {
        let inside = rt == Runtime::Python && p.activated().is_some();
        if inside { None } else { facts.hits[i].get(&rt)?.version.clone() }
    };
    let mut out = group(facts, rt.command(), |at| Some((now(at)?, to.clone())));
    match rt {
        Runtime::Node => {
            for cmd in COMPANIONS {
                out.extend(group(facts, cmd, |(p, i)| {
                    let same = now((p, i)).as_ref() == Some(to);
                    same.then(|| swapped(after, install, cmd, p, &facts.tables[i], &p.path))?
                }));
            }
        }
        Runtime::Python => {
            // 与同一个入口的 python3 一样变的，上面已经说过了。
            let python = |(p, i): (&Probe, usize)| {
                let path = facts.tables[i].get("python").filter(|p| !after.layout.owns(p))?;
                let now = now((p, i))?;
                let kept = kept.iter().any(|k| sys::real_path(&k.path) == sys::real_path(path));
                let own = if kept { None } else { scan::version_of(rt, path, Some(&p.env)) };
                own.filter(|own| *own != now).map(|own| (own, to.clone()))
            };
            let pip = |(p, i): (&Probe, usize)| {
                let table = &facts.tables[i];
                // 选中的 Python 不带 pip 时，用的还是原来那个。
                let path = table.get("pip").or(table.get("pip3")).filter(|_| shim::offers(install, "pip"))?;
                if after.layout.owns(path) {
                    return None;
                }
                let (now, own) = (now((p, i))?.minor(), pip_python(path, p).filter(|_| kept.is_empty())?);
                (own != now).then(|| (own, to.minor()))
            };
            out.extend(group(facts, "python", python));
            out.extend(group(facts, "pip 所属的 Python", pip));
        }
        // Maven、Gradle 只看 JAVA_HOME，不看 PATH。
        Runtime::Java => out.extend(group(facts, "JAVA_HOME", |(p, _)| Some((java_home(facts, p)?, to.clone())))),
        Runtime::Go => {}
    }
    out
}

/// 把变化相同的入口归到一起。`seen` 给出一个入口里的版本：(现在, 之后)。
fn group(
    facts: &Facts,
    what: &'static str,
    seen: impl Fn((&Probe, usize)) -> Option<(Version, Version)>,
) -> Vec<Change> {
    let mut out: Vec<Change> = Vec::new();
    for (p, i) in faced(facts) {
        let Some((from, to)) = seen((p, i)).filter(|(from, to)| from != to) else { continue };
        match out.iter_mut().find(|c| c.from == from && c.to == to) {
            Some(same) => same.scenes.push(p.label()),
            None => out.push(Change { what, from, to, scenes: vec![p.label()] }),
        }
    }
    if let [only] = out.as_mut_slice()
        && only.scenes.len() == faced(facts).count()
    {
        only.scenes.clear();
    }
    out
}

/// 随 Node 一起装、又常常单独升级的命令。
const COMPANIONS: [&str; 2] = ["npm", "corepack"];

/// 某个入口里 `cmd` 的版本：(原来, PATH 变成 `path` 之后)。
///
/// 同一个版本的 Node 可能有好几份，各自带的 npm 升级过没有不一定一样。绝大多数时候前后是同一个文件，不用启动它。
fn swapped(
    after: &Ctx,
    node: &Install,
    cmd: &str,
    probe: &Probe,
    table: &table::Table,
    path: &[PathBuf],
) -> Option<(Version, Version)> {
    let old = table.get(cmd).filter(|p| !after.layout.owns(p))?;
    let new = shim::companion(after, cmd, node, path)?;
    if sys::real_path(old) == sys::real_path(&new) {
        return None;
    }
    let ask = |cmd: &mut Command| {
        let cmd = cmd.arg("--version").env_clear().envs(&probe.env).current_dir(sys::start_dir(&probe.env));
        let out = sys::capture(cmd).ok().filter(|out| out.ok)?;
        Version::parse(Runtime::Node, out.stdout.lines().next()?)
    };
    Some((ask(&mut Command::new(old))?, ask(Command::new(&node.exe).arg(new))?))
}

/// pip 会把包装进哪个 Python，只有前两位版本号。
fn pip_python(pip: &Path, probe: &Probe) -> Option<Version> {
    let mut cmd = Command::new(pip);
    let cmd = cmd.arg("--version").env_clear().envs(&probe.env).current_dir(sys::start_dir(&probe.env));
    let out = sys::capture(cmd).ok().filter(|out| out.ok)?;
    let (_, version) = out.stdout.rsplit_once("(python ")?;
    Version::parse(Runtime::Python, version.trim_end().trim_end_matches(')'))
}

/// 一个入口的 JAVA_HOME 指向哪个版本。
fn java_home(facts: &Facts, probe: &Probe) -> Option<Version> {
    let home = probe.env.get("JAVA_HOME").filter(|v| !v.is_empty())?;
    let exe = Runtime::Java
        .exe_candidates(Path::new(home))
        .into_iter()
        .find_map(|p| p.is_file().then(|| sys::real_path(&p)))?;
    Some(facts.scan.installs.iter().find(|i| i.exe == exe)?.version.clone())
}

fn is_runtime_command_path(path: &Path, rt: Runtime) -> bool {
    #[cfg(unix)]
    {
        path.ends_with(rt.command())
    }
    #[cfg(windows)]
    {
        path.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(rt.exe_name()) || n.eq_ignore_ascii_case(rt.command()))
    }
}

/// 用户正在用的这一份好好的，但认不出来历，或在临时目录、某个项目里，不能登记；
/// 或者是他自己写的脚本，里面设了别的东西再去启动真正的程序。
///
/// 这时宁可不接管：换成本机的另一份，等于替用户改了版本。各个入口用的不一样时，看他最常面对的那个。
pub fn left_alone(ctx: &Ctx, facts: &Facts, rt: Runtime) -> Option<LeftAlone> {
    if ctx.default_of(rt).is_some() && facts.attached {
        return None;
    }
    let hits = faced(facts).filter_map(|(p, i)| Some((p, facts.hits[i].get(&rt)?)));
    // 激活的虚拟环境排在最前是正常的，里外各用各的；只有 `python` 而没有 `python3` 的是 Python 2。
    let own = |(probe, hit): &(&Probe, &Hit)| {
        let inside = hit.venv.is_some() || probe.activated().is_some_and(|env| hit.path.starts_with(env));
        let elsewhere = ctx.layout.owns(&hit.path) || table::on_windows(&hit.path);
        hit.version.is_some() && !inside && !elsewhere && is_runtime_command_path(&hit.path, rt)
    };
    let (_, hit) = hits.into_iter().find(own)?;
    let (version, id) = (hit.version.clone()?, rt.id());
    let found = facts.scan.installs.iter().find(|i| Some(&i.exe) == hit.exe.as_ref());
    let shim = hit.path.parent().is_some_and(|dir| dir.ends_with("shims"));
    let (code, why, how) = if !shim && table::shebang(&hit.path).is_some() && !from_system(&hit.path) {
        (
            "CUSTOM_WRAPPER",
            format!("你的 {} 是一个脚本（{}），里面可能有专门的设置", rt.command(), ctx.show(&hit.path)),
            format!("接管会绕过它。想接管就把里面的设置挪到启动脚本，再运行 codamend rescue --default {id}@{version}"),
        )
    } else if let Some(i) = found {
        if i.eligible() {
            return None;
        }
        (
            "UNSTABLE_LOCATION",
            format!("正在用的 {version} 在 {}，属于{}，随时可能消失", ctx.show(&i.root), i.owner.name),
            format!("把它挪到固定的位置、改好 PATH 再救援。{}", regular(rt)),
        )
    } else {
        ("UNRECOGNIZED", format!("认不出正在用的 {version} 是怎么装的（{}）", ctx.show(&hit.path)), regular(rt))
    };
    Some(LeftAlone { code, runtime: rt, path: hit.path.clone(), version, why, how })
}

/// 系统包自带的 `java` 脚本（Void）只去启动 `$JAVA_HOME` 里的那份，没有用户的设置，接管不会丢东西。
fn from_system(script: &Path) -> bool {
    let dirs = ["/usr/bin", "/usr/sbin", "/bin", "/sbin"].map(Path::new);
    script.parent().is_some_and(|dir| dirs.contains(&dir)) && fs::read_to_string(script).is_ok_and(|text| relays(&text))
}

/// 脚本是不是原样转给 `$JAVA_HOME/bin/java`，不加参数，也不设变量。
fn relays(script: &str) -> bool {
    let mut lines = script.lines().map(|line| line.replace('"', ""));
    !script.contains("export ") && lines.any(|line| line.trim() == "exec $JAVA_HOME/bin/java $@")
}

/// 正在用的那份不能登记时，怎样换成能统一管理的。
pub fn regular(rt: Runtime) -> String {
    let id = rt.id();
    format!("想统一管理就换一份常规安装：codamend install {id}，再看方案：codamend rescue --default {id}@<版本>")
}

/// 不接管的话，这个入口会用到的那一份。
fn beyond(ctx: &Ctx, probe: &Probe, cmd: &str) -> Option<PathBuf> {
    let mut places = probe.path.iter().map(|dir| dir.join(cmd));
    places.find(|p| p.is_absolute() && !ctx.layout.owns(p) && sys::is_executable(p))
}

/// 老系统的 `python` 是 Python 2，很多脚本靠它运行，不能跟着 `python3` 一起换掉。
///
/// 逐个入口看不接管时的样子，再次救援时也看得出来。
fn split_python(ctx: &Ctx, facts: &Facts, target: &Version) -> Vec<Python> {
    let mut out: Vec<Python> = Vec::new();
    for (probe, _) in faced(facts).filter(|(p, _)| p.activated().is_none()) {
        let Some(path) = beyond(ctx, probe, "python") else { continue };
        let real = sys::real_path(&path);
        if out.iter().any(|k| sys::real_path(&k.path) == real) {
            continue;
        }
        let mut env = probe.env.clone();
        let rest = std::env::join_paths(probe.path.iter().filter(|dir| !ctx.layout.owns(&dir.join("python"))));
        env.insert("PATH".into(), rest.unwrap_or_default().to_string_lossy().into_owned());
        let version = |p: &Path| scan::version_of(Runtime::Python, p, Some(&env));
        // 与同一个入口里的 python3 比：用户另外指定默认版本时，原本一致的两条命令要一起换。
        let peer = beyond(ctx, probe, "python3").map_or_else(|| Some(target.clone()), |p| version(&p));
        if let (Some(version), Some(peer)) = (version(&path), peer)
            && version != peer
        {
            let behind = doctor::ask(Runtime::Python, &path, &env).and_then(|(_, exe)| exe);
            let run = behind.filter(|exe| *exe != real).unwrap_or_else(|| path.clone());
            out.push(Python { path, run, version });
        }
    }
    out
}

/// 版本跟着项目走也是行为变化，要在方案里提前说明，不能等用户自己发现。
fn follows(after: &Ctx, facts: &Facts) -> Vec<(PathBuf, Install)> {
    // 家目录里的声明不管用，见 `project::find`。
    let dirs = facts.scan.projects.iter().filter(|dir| !after.home.starts_with(dir));
    let pins = dirs.flat_map(|dir| project::pins(dir));
    pins.filter_map(|(rt, pin)| {
        let default = after.default_of(rt)?;
        let hit = resolve::fit(after, rt, &pin).filter(|hit| hit.exe != default.exe)?.clone();
        Some((pin.file, hit))
    })
    .collect()
}

/// 已经接入、却还没有默认版本的运行时，刚装好 `fresh` 之后该由哪一份接管命令。
///
/// 规则与救援相同：现在用哪个就是哪个，本来没有才用刚装的。正在用的那份不能登记时返回 None，换不换由用户决定。
#[cfg(unix)]
pub fn first_default(ctx: &Ctx, rt: Runtime, fresh: &Install) -> Option<Install> {
    let facts = doctor::gather(ctx, &Gather::default());
    if left_alone(ctx, &facts, rt).is_some() {
        return None;
    }
    let chosen = choose_default(ctx, &facts, rt, &Options::default()).ok().flatten();
    Some(chosen.map_or_else(|| fresh.clone(), |(install, _)| install))
}

/// 救援不等于升级：只要现在的版本能用，就保持不变。
fn choose_default(ctx: &Ctx, facts: &Facts, rt: Runtime, opts: &Options) -> Result<Option<(Install, String)>> {
    let usable: Vec<&Install> = facts.scan.installs.iter().filter(|i| i.runtime == rt && i.eligible()).collect();
    let by_exe = |exe: &Path| usable.iter().find(|i| i.exe == exe).map(|i| (*i).clone());
    // 默认的那份没了，垫片只是临时找了一份顶上，不能当成用户在用的版本。
    let stopgap = |h: &Hit| ctx.missing_default(rt).is_some() && ctx.layout.owns(&h.path);
    // 登录终端优先，其次是其他入口。一打开就激活了环境的，那里的 python 照旧归环境，默认版本要看别的入口。
    let hits = facts.probes.ok.iter().zip(&facts.hits).filter_map(|(p, h)| Some((p, h.get(&rt)?)));
    let mut hits: Vec<(&Probe, &Hit)> = hits.filter(|(_, h)| !stopgap(h)).collect();
    hits.sort_by_key(|(p, _)| rt == Runtime::Python && p.activated().is_some());
    // 同一个版本有好几份时，优先正在用的那份。
    let newest = |list: &[&Install]| {
        let busy = |i: &Install| hits.iter().any(|(_, h)| h.exe.as_ref() == Some(&i.exe));
        list.iter().max_by(|a, b| a.version.cmp(&b.version).then(busy(a).cmp(&busy(b)))).map(|i| (*i).clone())
    };
    if let Some((_, wish)) = opts.defaults.iter().find(|(r, _)| *r == rt) {
        let fit: Vec<_> = usable.iter().filter(|i| wish.fits(i)).copied().collect();
        let install = newest(&fit).ok_or_else(|| {
            // 有是有，但不能登记的，要说清楚，不然用户会以为看漏了。
            let other = facts.scan.installs.iter().find(|i| i.runtime == rt && wish.fits(i));
            let why = other.map(|i| format!("。{} 属于{}，不适合长期使用", ctx.show(&i.root), i.owner.name));
            anyhow!("本机没有符合要求的 {}{}", rt.label(), why.unwrap_or_default())
        })?;
        return Ok(Some((install, "由你指定".into())));
    }
    // 没有接入时，登记的默认版本并没有生效，可能只是 `install` 占的位置，或撤销之前留下的。
    // 拿它当默认，就会把用户正在用的版本换掉，所以只认他亲自选过的。
    let recorded = ctx.state.defaults.get(&rt).filter(|_| facts.attached || ctx.state.chosen.contains(&rt));
    if let Some(i) = recorded.and_then(|exe| by_exe(exe)) {
        return Ok(Some((i, "沿用已设的默认版本".into())));
    }
    if let Some((probe, i)) = hits.iter().find_map(|(p, h)| Some((p, by_exe(h.exe.as_deref()?)?))) {
        let main = facts.probes.ok.first().is_some_and(|first| first.same(probe));
        let why = if main { "就是你现在用的".into() } else { format!("{} 用的就是它", probe.label()) };
        return Ok(Some((i, why)));
    }
    let env = &facts.main().env;
    let var = |name: &str| env.get(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(preset) = resolve::presets(&var, &ctx.home, rt, &usable).into_iter().next() {
        return Ok(Some((preset.install, preset.why)));
    }
    // 正在用的那份坏了时，它自己没有版本，看盘点时识别出的。
    let seen = |(_, h): &(&Probe, &Hit)| {
        let found = || facts.scan.installs.iter().find(|i| Some(&i.exe) == h.exe.as_ref());
        h.version.as_ref().or_else(|| found().map(|i| &i.version)).filter(|v| v.nums != [0]).map(|v| v.line(rt))
    };
    if let Some(line) = hits.iter().find_map(seen) {
        let same: Vec<_> = usable.iter().filter(|i| i.version.line(rt) == line).copied().collect();
        if let Some(i) = newest(&same) {
            return Ok(Some((i, "与你现在用的同属一个大版本".into())));
        }
    }
    let rank = |i: &&&Install| {
        let jdk = !i.flavor.as_deref().is_some_and(|f| f.contains("JRE"));
        (jdk, !i.lacks("no-ssl"), i.version.is_lts(rt), i.version.clone())
    };
    let best = usable.iter().max_by(|a, b| rank(a).partial_cmp(&rank(b)).unwrap_or(std::cmp::Ordering::Equal));
    let why = match ctx.missing_default(rt) {
        Some(_) => "原来的默认版本已经不在了，取本机最合适的一份",
        None => "终端里现在没有可用的，取本机最合适的一份",
    };
    Ok(best.map(|i| ((*i).clone(), why.into())))
}

pub struct Done {
    /// 没有需要改动的内容时为空。
    pub record: Option<String>,
    pub after: Facts,
    pub gained: Vec<String>,
    /// 逐条核对过、确认没变的命令数。
    pub checked: usize,
    pub revived: Vec<PathBuf>,
    /// 接回去仍然跑不起来、已单独退回的虚拟环境。
    pub withdrawn: Vec<PathBuf>,
}

pub fn apply(ctx: &mut Ctx, facts: &Facts, plan: Plan) -> Result<Done> {
    let seen = std::mem::take(&mut ctx.state.defaults);
    let _lock = ctx.begin()?;
    anyhow::ensure!(ctx.state.defaults == seen, "方案生成之后，默认版本又被改过，请重新运行");
    let _hold = sys::hold();
    let old = ctx.state.clone();
    let steps = steps(&plan);
    let swaps = swaps(&old.defaults, &defaults(&plan));
    // 已经接入时，登记表里的默认版本一换就生效了，所以记账要在那之前。
    let journal = Journal::open(ctx.layout.journal());
    let idle = steps.is_empty() && swaps.is_empty();
    let record = (!idle).then(|| journal.begin("环境救援", steps, swaps)).transpose();
    let mut record = record.context("救援中止")?;
    carry_out(ctx, facts, plan, &journal, record.as_mut()).map_err(|e| {
        // 登记表和垫片也要退回去，否则换过的默认版本会留下来。记录最后才删，断在这中间还能照着它撤销。
        journal.release();
        ctx.state = old;
        let state = ctx.save().and_then(|()| shim::refresh(ctx));
        let e = match record.map(|r| journal.discard(r)) {
            None | Some(Ok(())) => e.context("救援中止，改动已全部还原"),
            Some(Err(more)) => e.context(format!("救援中止，{more:#}")),
        };
        match state {
            Ok(()) => e,
            Err(more) => e.context(format!("登记表和垫片没能还原（{more:#}）")),
        }
    })
}

fn defaults(plan: &Plan) -> BTreeMap<Runtime, PathBuf> {
    plan.defaults.iter().map(|d| (d.runtime, d.install.exe.clone())).collect()
}

/// 方案里要改的文件、链接。
fn steps(plan: &Plan) -> Vec<Step> {
    let edits = plan.edits.iter().map(|e| e.step.clone());
    let venvs = plan.venvs.iter().flat_map(|(venv, base)| venv.repair(base).unwrap_or_default());
    edits.chain(venvs).chain(plan.links.iter().cloned()).collect()
}

/// 被打断时，试跑程序、启动入口都会半途而废，它们的报错没有意义。
fn unless_stopped<T>(done: Result<T>) -> Result<T> {
    if sys::stopped() { Err(anyhow!("中途被打断")) } else { done }
}

/// 两份默认版本之间的差别。
fn swaps(old: &BTreeMap<Runtime, PathBuf>, new: &BTreeMap<Runtime, PathBuf>) -> Swaps {
    let pair = |rt| (rt, (old.get(&rt).cloned(), new.get(&rt).cloned()));
    Runtime::ALL.into_iter().map(pair).filter(|(_, (a, b))| a != b).collect()
}

/// 先在自己的目录里把一切备好并试跑，这一步不影响现有环境。
///
/// 试跑用干净的环境：启动脚本末尾写着 `nvm use`、`JAVA_HOME` 时，照着终端的环境跑，选中的会是那一份。
/// 各个入口里实际是什么样，改动之后由 `verify` 逐个核对。
fn prepare(ctx: &mut Ctx, facts: &Facts, plan: &Plan) -> Result<()> {
    ctx.state.defaults = defaults(plan);
    ctx.state.chosen.clear();
    ctx.pick(plan.kept.clone());
    ctx.adopt(plan.adopt.iter().cloned());
    plan.dropped.iter().for_each(|i| ctx.disown(&i.exe));
    ctx.state.split_python =
        Kept::These(plan.python.iter().map(|k| (sys::real_path(&k.path), k.run.clone())).collect());
    if !facts.attached {
        ctx.state.before = facts.hits.iter().flat_map(BTreeMap::values).filter_map(|h| h.exe.clone()).collect();
    }
    ctx.save()?;
    shim::refresh(ctx)?;
    if let Err(e) = Command::new(ctx.layout.program()).arg("--version").output() {
        let place = ctx.show(&ctx.layout.root);
        bail!(
            "{place} 里的程序启动不了（{e}），那块磁盘可能不允许运行程序。换个目录：CODAMEND_HOME=<目录> codamend rescue --apply"
        );
    }
    for d in &plan.defaults {
        let shim = ctx.layout.shims().join(d.runtime.command());
        let got = scan::version_of(d.runtime, &shim, None);
        if got.as_ref() != Some(&d.install.version) {
            bail!("垫片试跑失败：{} 应为 {}，实际 {}", d.runtime.command(), d.install.version, shown(got));
        }
    }
    Ok(())
}

/// 备好、动手、验收，都过了才算完成。
fn carry_out(
    ctx: &mut Ctx,
    facts: &Facts,
    plan: Plan,
    journal: &Journal,
    mut record: Option<&mut Record>,
) -> Result<Done> {
    unless_stopped(prepare(ctx, facts, &plan))?;
    if let Some(record) = record.as_deref_mut() {
        journal.run(record)?;
    }
    let done = unless_stopped(accept(ctx, facts, &plan.changes, journal, record.as_deref_mut(), plan.venvs))?;
    if let Some(record) = record {
        journal.finish(record)?;
    }
    Ok(done)
}

/// 改动之后的验收：虚拟环境逐个试跑，再重新启动每个入口比对。
fn accept(
    ctx: &Ctx,
    before: &Facts,
    declared: &[Change],
    journal: &Journal,
    mut record: Option<&mut Record>,
    venvs: Vec<(Venv, Install)>,
) -> Result<Done> {
    // 虚拟环境各自独立，个别接不回去不影响其余部分。
    let (revived, withdrawn): (Vec<_>, Vec<_>) = venvs.into_iter().partition(|(venv, base)| venv.works(base));
    if let Some(record) = record.as_mut() {
        for (v, _) in &withdrawn {
            journal.withdraw(record, |s| s.path().starts_with(&v.root))?;
        }
    }
    let after = doctor::gather(ctx, &Gather::default());
    let (gained, checked) = verify(ctx, before, declared, &after)
        .map_err(|why| anyhow!("改动后的校验没有通过：\n  {}", why.join("\n  ")))?;
    Ok(Done {
        checked,
        record: record.map(|r| r.id.clone()),
        after,
        gained,
        revived: revived.into_iter().map(|(v, _)| v.root).collect(),
        withdrawn: withdrawn.into_iter().map(|(v, _)| v.root).collect(),
    })
}

fn shown(version: Option<Version>) -> String {
    version.map_or("无法运行".into(), |v| v.to_string())
}

/// 旧管理器自己的命令，停用后消失是预期之内的。
const MANAGER_COMMANDS: &[&str] =
    &["nvm", "fnm", "nodenv", "pyenv", "jenv", "goenv", "volta", "volta-shim", "volta-migrate", "asdf", "mise"];

/// 重新启动每个入口的 shell，与救援前逐条比对。成功时返回新增的可用命令和核对过的条数。
fn verify(ctx: &Ctx, before: &Facts, declared: &[Change], after: &Facts) -> Result<(Vec<String>, usize), Vec<String>> {
    let front = shim::front(ctx);
    let mut wrong = Vec::new();
    let mut gained = BTreeSet::new();
    let mut checked = 0;
    for (old, i) in faced(before) {
        let (label, old_table) = (old.label(), &before.tables[i]);
        let found = after.probes.ok.iter().position(|p| p.same(old));
        let Some(at) = found else {
            wrong.push(format!("{label}：启动后拿不到环境"));
            continue;
        };
        let (new, new_table) = (&after.probes.ok[at], &after.tables[at]);
        let d = table::diff(old_table, new_table, |p| actual(ctx, p));
        wrong.extend(
            d.lost
                .iter()
                .filter(|c| !MANAGER_COMMANDS.contains(&c.as_str()))
                .map(|c| format!("{label}：命令 {c} 丢失（原在 {}）", ctx.show(&old_table[c]))),
        );
        // 停用旧管理器后，它的垫片由附加命令接替，背后还是那些版本。
        let relayed = |a: &Path, b: &Path| a.iter().any(|c| c == "shims") && b.starts_with(ctx.layout.extras());
        wrong.extend(
            d.changed
                .iter()
                .filter(|(c, a, b)| !front.contains_key(c) && !relayed(a, b))
                .map(|(c, a, b)| format!("{label}：命令 {c} 从 {} 变成了 {}", ctx.show(a), ctx.show(b))),
        );
        // 改动会让行号变化，比较时忽略数字。
        let shape = |e: &String| e.chars().filter(|c| !c.is_ascii_digit()).collect::<String>();
        let known: Vec<String> = old.errors.iter().map(shape).collect();
        let fresh = new.errors.iter().filter(|e| !known.contains(&shape(e)));
        wrong.extend(fresh.map(|e| format!("{label}：新增报错 {e}")));
        // 启动脚本会自动激活某个虚拟环境时，python 本来就该归它。
        let activated = new.activated().is_some();
        let python = beyond(ctx, new, "python").and_then(|next| ctx.state.split_python.program(&next));
        // 语法错误的文件只能在开头接入，后面的语句仍可能抢先。诊断会一直提醒，修好之前不强求。
        let broken = before.rcs.iter().any(|(r, _)| r.broken && r.shell == old.shell);
        // `ssh 主机 '命令'` 往往只读得到启动脚本的开头，那里的写法认不出来时管不到它，和原来一样就行。诊断里会说明。
        // 比较最终运行的文件：fnm 给每个 shell 建一个链接，路径次次不同。
        let beyond_reach = |cmd: &str| {
            let [now, then] = [new_table, old_table].map(|table| table.get(cmd));
            old.scene == Scene::Remote
                && now.is_none_or(|p| !p.starts_with(ctx.layout.shims()))
                && now.map(|p| actual(ctx, p)) == then.map(|p| actual(ctx, p))
        };
        let expected =
            |(cmd, rt): &(&String, &Runtime)| !broken && !(activated && **rt == Runtime::Python) && !beyond_reach(cmd);
        for (cmd, rt) in front.iter().filter(expected) {
            match new_table.get(cmd) {
                Some(p) if p.starts_with(ctx.layout.shims()) => {
                    if cmd == rt.command() || cmd == "python" {
                        let want = match python.as_ref().filter(|_| cmd == "python") {
                            Some(kept) => scan::version_of(*rt, kept, Some(&old.env)),
                            None => ctx.default_of(*rt).map(|i| i.version.clone()),
                        };
                        let got = scan::version_of(*rt, p, Some(&new.env));
                        if got != want {
                            wrong.push(format!("{label}：{cmd} 应为 {}，实际 {}", shown(want), shown(got)));
                        }
                    }
                }
                Some(p) => wrong.push(format!("{label}：{cmd} 仍然落在 {}", ctx.show(p))),
                None => wrong.push(format!("{label}：找不到 {cmd}")),
            }
        }
        if let Some(node) = ctx.default_of(Runtime::Node)
            && before.hits[i].get(&Runtime::Node).and_then(|h| h.version.as_ref()) == Some(&node.version)
        {
            for cmd in COMPANIONS {
                let Some((from, to)) = swapped(ctx, node, cmd, old, old_table, &new.path) else { continue };
                let said =
                    |c: &Change| c.what == cmd && c.to == to && (c.scenes.is_empty() || c.scenes.contains(&label));
                if from != to && !declared.iter().any(said) {
                    wrong.push(format!("{label}：{cmd} 从 {from} 变成了 {to}"));
                }
            }
        }
        // 默认版本不带、只在某些项目里才用得上的命令，不算新增。
        let usable = |c: &String| front.get(c).is_none_or(|rt| ctx.default_of(*rt).is_some_and(|i| shim::offers(i, c)));
        gained.extend(d.gained.into_iter().filter(usable));
        checked = checked.max(d.same);
    }
    if wrong.is_empty() { Ok((gained.into_iter().collect(), checked)) } else { Err(wrong) }
}

/// 换算成最终运行的文件：附加命令的垫片等同于它背后的那个程序。
fn actual(ctx: &Ctx, path: &Path) -> PathBuf {
    let behind = || {
        let cmd = path.file_name()?.to_str()?;
        let install = shim::provider(ctx, cmd, Path::new("/"))?;
        Some(install.tool(cmd))
    };
    let target = if path.starts_with(ctx.layout.extras()) { behind() } else { None };
    let target = target.unwrap_or_else(|| path.to_owned());
    fs::canonicalize(&target).unwrap_or(target)
}

/// 各级诊断的数量，用来对比救援前后。
pub fn tally(findings: &[doctor::Finding]) -> BTreeMap<doctor::Level, usize> {
    let mut out = BTreeMap::new();
    findings.iter().for_each(|f| *out.entry(f.level).or_default() += 1);
    out
}

pub struct Undone {
    pub title: String,
    /// 需要告诉用户的话。
    pub notes: Vec<String>,
    pub complete: bool,
}

/// 还能撤销的记录编号，从新到旧。
pub fn undoable(ctx: &Ctx) -> Result<Vec<String>> {
    let list = Journal::open(ctx.layout.journal()).list()?;
    Ok(list.into_iter().rev().filter(|r| r.status != Status::Undone).map(|r| r.id).collect())
}

/// 把那次救援换掉的默认版本换回去，返回要告诉用户的话。
fn restore_default(ctx: &mut Ctx, rt: Runtime, (before, after): &(Option<PathBuf>, Option<PathBuf>)) -> Option<String> {
    // 之后又用 `use` 选过的，以后来的选择为准。
    if ctx.state.defaults.get(&rt) != after.as_ref() || ctx.state.chosen.contains(&rt) {
        return None;
    }
    let Some(exe) = before else {
        ctx.state.defaults.remove(&rt);
        return Some(format!("{} 不再由 codamend 接管", rt.label()));
    };
    let old = ctx.state.installs.iter().find(|i| i.exe == *exe && exe.exists());
    let Some(version) = old.map(|i| i.version.clone()) else {
        return Some(format!("{} 的默认版本没有换回去：原来的那份已经不在了（{}）", rt.label(), ctx.show(exe)));
    };
    ctx.state.defaults.insert(rt, exe.clone());
    Some(format!("{} 的默认版本换回了 {version}", rt.label()))
}

pub fn undo(ctx: &mut Ctx, id: &str) -> Result<Undone> {
    let _lock = ctx.begin()?;
    let _hold = sys::hold();
    let journal = Journal::open(ctx.layout.journal());
    let mut list = journal.list()?;
    let at = list.iter().position(|r| r.id == id).ok_or_else(|| anyhow!("没有编号为 {id} 的记录"))?;
    // 改过同一个文件的操作必须倒着退，互不相干的不用管先后。
    let paths: BTreeSet<&Path> = list[at].steps.iter().map(Step::path).collect();
    let clash = |r: &&Record| r.status != Status::Undone && r.steps.iter().any(|s| paths.contains(s.path()));
    let later: Vec<_> = list[at + 1..].iter().filter(clash).map(|r| r.id.clone()).collect();
    if !later.is_empty() {
        bail!("之后又改过同样的文件（{}），请先撤销那些，或用 codamend undo --all", later.join("、"));
    }
    let record = &mut list[at];
    anyhow::ensure!(record.status != Status::Undone, "{} 已经撤销过了", record.id);
    let half = journal.reopen(record);
    let mut notes = Vec::new();
    // 这次撤销会断开哪些文件的接入。再次救援也会改启动脚本，但那些在它之前就已经接入了。
    // 几个启动脚本可能是同一个文件的链接，按真实路径比。
    let real = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let joined = |s: &Step| match s {
        Step::Write { path, before, after, .. } => {
            let on = |text: &Option<String>| text.as_deref().is_some_and(rc::attached);
            (on(after) && !on(before)).then(|| real(path))
        }
        _ => None,
    };
    let leaves: BTreeSet<PathBuf> = record.steps.iter().filter_map(joined).collect();
    if !leaves.is_empty() && doctor::wired_files(ctx).iter().all(|file| leaves.contains(&real(file))) {
        // 撤掉接入之后默认版本不再生效，用户多半会用回原来的工具。下次救援要看那时实际在用的，不能沿用现在的。
        // 登记本身不动：已经打开的终端还在用垫片。
        ctx.state.chosen.clear();
    } else {
        notes.extend(record.defaults.iter().filter_map(|(rt, swap)| restore_default(ctx, *rt, swap)));
    }
    ctx.save()?;
    shim::refresh(ctx)?;
    for (path, outcome) in journal.undo(record, half)? {
        match outcome {
            Outcome::Restored | Outcome::Untouched => {}
            Outcome::Merged => notes.push(format!("{} 之后又被改过，后来加的内容都留着", ctx.show(&path))),
            Outcome::Conflict(why) => notes.push(why),
        }
    }
    let complete = record.status == Status::Undone;
    let state = if complete { "已撤销" } else { "只撤销了一部分" };
    Ok(Undone { title: format!("{state}：{}（{}）", record.title, record.id), notes, complete })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_bare_relay_counts_as_the_systems_own() {
        // Void 的 `/usr/bin/java`，略去注释和报错用的函数。
        let void =
            "#!/bin/sh\n. /etc/profile.d/jdk.sh\n[ -d \"$JAVA_HOME\" ] || die\nexec \"$JAVA_HOME\"/bin/java \"$@\"\n";
        assert!(relays(void));
        assert!(!relays(&void.replace("java \"$@\"", "java -Xmx512m \"$@\"")));
        assert!(!relays(&void.replace("#!/bin/sh", "#!/bin/sh\nexport JAVA_TOOL_OPTIONS=-Xmx512m")));
        assert!(!from_system(Path::new("/usr/local/bin/java")));
    }
}
