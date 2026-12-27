//! 体检：收集事实，给出诊断。全程只读。

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use serde::{Deserialize, Serialize};

use crate::{
    clean,
    journal::{Journal, Record},
    model::{Health, Install, OwnerKind, Runtime},
    needs, owner, pkgs,
    probe::{self, Probe, Probes, Scene},
    project::{self, Pin},
    rc::{self, Analysis, Evidence, Flaw, Rc},
    rescue,
    scan::{self, Scan},
    shim,
    state::{Ctx, Matching},
    sys,
    table::{self, Lister, Table},
    venv::{self, Damage, Venv},
    version::Version,
};

/// 某个场景里，一个运行时的主命令实际落到哪里。
#[derive(Clone, Debug)]
pub struct Hit {
    pub path: PathBuf,
    /// 最终的可执行文件；经过别的管理器的垫片时已经追到底。
    pub exe: Option<PathBuf>,
    pub version: Option<Version>,
    /// PATH 里常驻的虚拟环境。
    pub venv: Option<PathBuf>,
}

pub struct Orphan {
    pub file: PathBuf,
    pub interpreter: PathBuf,
}

pub struct Facts {
    pub scan: Scan,
    pub probes: Probes,
    /// 与 `probes.ok` 一一对应。
    pub tables: Vec<Table>,
    pub hits: Vec<BTreeMap<Runtime, Hit>>,
    pub rcs: Vec<(Rc, Analysis)>,
    /// 只包含有损伤的虚拟环境。
    pub venvs: Vec<Venv>,
    /// 用户命令目录里的断链及其原目标。
    pub dangling: Vec<(PathBuf, PathBuf)>,
    /// 解释器已经不在的脚本命令。
    pub orphans: Vec<Orphan>,
    /// 用户自己放命令的目录。
    pub bins: Vec<PathBuf>,
    pub attached: bool,
    /// 全盘扫描的结果没能记下来的原因。
    pub unsaved: Option<String>,
}

impl Facts {
    /// 用户最常面对的场景：能取到环境的第一个入口。
    pub fn main(&self) -> &Probe {
        &self.probes.ok[0]
    }
}

#[derive(Default)]
pub struct Gather {
    /// 遍历整块磁盘，否则只看常见位置和上次的结果。
    pub full: bool,
    pub sizes: bool,
    /// 只扫描这些目录。
    pub roots: Vec<PathBuf>,
    pub retire: Vec<String>,
}

pub fn gather(ctx: &Ctx, how: &Gather) -> Facts {
    let probes = probe::collect(ctx);
    let mut path_dirs: Vec<PathBuf> = probes.ok.iter().flat_map(|p| p.path.iter().cloned()).collect();
    path_dirs.sort();
    path_dirs.dedup();
    // `./bin` 这样的在哪个目录里就指哪里，不能让碰巧所在的那个仓库说了算。
    path_dirs.retain(|d| d.is_absolute() && !ctx.layout.owns(d));
    // JAVA_HOME 指着的 JDK 用户天天在用，和放进 PATH 的一样要看、一样可信。它可能在网络盘上，全盘扫描不会进去。
    let java = probes.ok.iter().filter_map(|p| p.env.get("JAVA_HOME")).map(|home| Path::new(home).join("bin"));
    let java = java.filter(|bin| bin.is_absolute() && !ctx.layout.owns(bin));
    let written = probe::written(ctx, &probes.ok[0].env);
    let vars = probes.ok.iter().map(|p| &p.env).chain([&written]);
    let options = scan::Options {
        roots: how.roots.clone(),
        quick: !how.full,
        sizes: how.sizes,
        path_dirs: path_dirs.iter().cloned().chain(java).collect(),
        grounds: vars.flat_map(|vars| owner::designated(&|name| vars.get(name).map(PathBuf::from))).collect(),
        only: None,
    };
    let mut scan = scan::run(ctx, &options);

    let mut lister = Lister::default();
    shim::drop_stale(ctx, &mut lister);
    let tables: Vec<Table> = probes.ok.iter().map(|p| lister.table(&p.path)).collect();
    let hits: Vec<BTreeMap<Runtime, Hit>> = probes
        .ok
        .iter()
        .zip(&tables)
        .map(|(p, t)| {
            Runtime::ALL.into_iter().filter_map(|rt| Some((rt, resolve_hit(p, t, rt, &scan.installs)?))).collect()
        })
        .collect();

    // 经由别家垫片正在运行的，用户也天天在用，一样可信。
    let doubted = |exe: &&PathBuf| scan.installs.iter().any(|i| i.exe == **exe && i.health == Health::Unverified);
    let behind = hits.iter().flat_map(BTreeMap::values).filter_map(|h| h.exe.as_ref()).filter(doubted);
    let behind: Vec<PathBuf> = behind.cloned().collect();
    for sure in behind.iter().flat_map(|exe| scan::identify_path(ctx, exe)) {
        scan.installs.iter_mut().filter(|i| i.exe == sure.exe).for_each(|i| *i = sure.clone());
    }
    // 结果只是缓存，写不进去也不影响诊断。
    let save = how.full && how.roots.is_empty();
    let unsaved = if save { scan::save(ctx, &scan).err().map(|e| format!("{e:#}")) } else { None };

    let mut errors: Vec<String> = probes.ok.iter().flat_map(|p| p.errors.iter().cloned()).collect();
    errors.sort();
    errors.dedup();
    let main = &probes.ok[0];
    let evidence = Evidence { vars: main.env.clone(), known: tables[0].clone(), errors };
    let rcs: Vec<(Rc, Analysis)> = probe::shells(ctx)
        .into_iter()
        .flat_map(|(kind, _)| rc::files(kind, &ctx.home, &main.env))
        .map(|file| {
            let analysis = rc::analyze(&file, &evidence, &how.retire);
            (file, analysis)
        })
        .collect();
    let attached = rcs.iter().any(|(r, _)| r.text.as_deref().is_some_and(rc::attached));

    // 临时目录里的本来就是一次性的；别人的不归我们管。
    let own = |v: &&PathBuf| !owner::is_temp(v) && sys::uid_of(v) == Some(sys::euid());
    let venvs = scan.venvs.iter().filter(own).filter_map(|v| venv::inspect(v)).filter(|v| v.damage.is_some());
    let venvs = venvs.filter(|v| pkgs::mendable(&ctx.home, &v.root)).collect();
    let bins = own_bins(&path_dirs, &ctx.home);
    let dangling = bins.iter().flat_map(|d| dangling_links(d)).collect();
    let orphans = bins.iter().flat_map(|d| orphans_in(d)).collect();
    Facts { scan, probes, tables, hits, rcs, venvs, dangling, orphans, bins, attached, unsaved }
}

/// 接入了没有：垫片已经在 PATH 里，或启动脚本里写着接入语句。不启动 shell，比 `gather` 快得多。
pub fn attached(ctx: &Ctx) -> bool {
    ctx.on_path() || wired(ctx)
}

/// 启动脚本里有没有接入语句，也就是新开的终端会不会用垫片。
pub fn wired(ctx: &Ctx) -> bool {
    !wired_files(ctx).is_empty()
}

pub fn wired_files(ctx: &Ctx) -> Vec<PathBuf> {
    let env = std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect();
    let files = probe::shells(ctx).into_iter().flat_map(|(kind, _)| rc::files(kind, &ctx.home, &env));
    files.filter(|f| f.text.as_deref().is_some_and(rc::attached)).map(|f| f.path).collect()
}

/// 算数的默认版本：已经生效的，或用户亲自选定、等着救援的。其余只是 `install` 占的位置。
pub fn defaults(ctx: &Ctx) -> BTreeMap<Runtime, PathBuf> {
    let live = attached(ctx);
    let counts = |rt: &Runtime| live || ctx.state.chosen.contains(rt);
    ctx.state.defaults.iter().filter(|(rt, _)| counts(rt)).map(|(rt, exe)| (*rt, exe.clone())).collect()
}

/// 用户自己放命令的目录：家目录之下，或 root 用户的 /usr/local。
pub fn own_bins(path_dirs: &[PathBuf], home: &Path) -> Vec<PathBuf> {
    let mut dirs: BTreeSet<PathBuf> = [".local/bin", "bin"].iter().map(|d| home.join(d)).collect();
    dirs.extend(path_dirs.iter().filter(|d| d.starts_with(home) || **d == Path::new("/usr/local/bin")).cloned());
    dirs.into_iter().filter(|d| sys::uid_of(d) == Some(sys::euid())).collect()
}

fn dangling_links(dir: &Path) -> Vec<(PathBuf, PathBuf)> {
    let links = fs::read_dir(dir).into_iter().flatten().flatten().filter(|e| e.path().is_symlink());
    links
        .filter_map(|e| {
            let target = fs::read_link(e.path()).ok()?;
            let full = if target.is_absolute() { target.clone() } else { dir.join(&target) };
            // 名字不是 UTF-8 的没法记账，也就没法撤销，不碰。
            let named = e.path().to_str().is_some() && target.to_str().is_some();
            (named && !e.path().exists() && rc::gone(&full.display().to_string())).then(|| (e.path(), target))
        })
        .collect()
}

fn orphans_in(dir: &Path) -> Vec<Orphan> {
    let files = fs::read_dir(dir).into_iter().flatten().flatten().filter(|e| sys::is_executable(&e.path()));
    files
        .filter_map(|e| {
            let (interpreter, _) = table::shebang(&e.path())?;
            rc::gone(&interpreter.display().to_string()).then(|| Orphan { file: e.path(), interpreter })
        })
        .collect()
}

fn resolve_hit(probe: &Probe, table: &Table, rt: Runtime, installs: &[Install]) -> Option<Hit> {
    let path = table.get(rt.command()).or_else(|| (rt == Runtime::Python).then(|| table.get("python"))?)?.clone();
    let venv = path.parent().and_then(Path::parent).filter(|r| r.join("pyvenv.cfg").is_file()).map(Path::to_owned);
    let real = fs::canonicalize(&path).ok()?;
    if let Some(i) = installs.iter().find(|i| i.exe == real) {
        // 坏掉的那份运行不了，不能把静态识别出的版本当成正在用的。
        let version = (!matches!(i.health, Health::Broken { .. })).then(|| i.version.clone());
        return Some(Hit { path, exe: Some(real), version, venv });
    }
    let (version, exe) = ask(rt, &path, &probe.env).unwrap_or((None, None));
    Some(Hit { path, exe, version, venv })
}

/// 命令是垫片时（包括我们自己的），让它在那个入口的环境里报出真身。
///
/// 和终端一样从家目录开始：pyenv、asdf 也看那里的版本文件。
pub fn ask(rt: Runtime, path: &Path, env: &probe::Vars) -> Option<(Option<Version>, Option<PathBuf>)> {
    let args: &[&str] = match rt {
        Runtime::Node => &["-p", "process.version+'\\n'+process.execPath"],
        Runtime::Python => {
            &["-B", "-c", "import sys,os;print(sys.version.split()[0]);print(os.path.realpath(sys.executable))"]
        }
        Runtime::Java => &["-XshowSettings:properties", "-version"],
        Runtime::Go => &["env", "GOVERSION", "GOROOT"],
    };
    let mut cmd = Command::new(path);
    cmd.args(args).env_clear().envs(env).env("GOTOOLCHAIN", "local").current_dir(sys::start_dir(env));
    let out = sys::capture(&mut cmd).ok().filter(|o| o.ok)?;
    let (version, exe) = if rt == Runtime::Java {
        let field = |k: &str| {
            let line = out.stderr.lines().find(|l| l.trim_start().starts_with(k))?;
            Some(line.split_once('=')?.1.trim().to_owned())
        };
        (field("java.version ")?, PathBuf::from(field("java.home ")?).join("bin/java"))
    } else {
        let mut lines = out.stdout.lines().map(str::trim);
        let version = lines.next()?.to_owned();
        let place = PathBuf::from(lines.next()?);
        (version, if rt == Runtime::Go { place.join("bin/go") } else { place })
    };
    Some((Version::parse(rt, &version), fs::canonicalize(exe).ok()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Critical,
    Warning,
    Info,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "how", rename_all = "lowercase")]
pub enum Fix {
    /// `codamend rescue --apply` 会处理。
    Rescue,
    /// 可以放心执行的命令。写给 AI 代理的规则允许它们直接运行，所以不能丢东西、不能悄悄换版本，
    /// 也不能带 `rescue --apply`：执行救援要先让用户看方案。
    Command(String),
    /// 要由用户决定的办法。
    Advice(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Finding {
    /// 稳定的代号，供脚本和 AI 代理判断。
    pub code: String,
    pub level: Level,
    pub title: String,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub detail: Vec<String>,
    pub fix: Fix,
}

struct Report(Vec<Finding>);

impl Report {
    fn add(&mut self, code: &'static str, level: Level, title: String, detail: Vec<String>, fix: Fix) {
        self.0.push(Finding { code: code.into(), level, title, detail, fix });
    }
}

pub fn diagnose(ctx: &Ctx, facts: &Facts) -> Vec<Finding> {
    let mut r = Report(Vec::new());
    if let Some(stuck) = unfinished(ctx) {
        let title = format!("上次的“{}”没有做完就停了", stuck.title);
        let detail = vec!["可能是断电，或者被强制结束。现在停在半路，没有验收过".into()];
        r.add("INTERRUPTED", Level::Critical, title, detail, Fix::Command(format!("codamend undo {}", stuck.id)));
    }
    scenes(ctx, facts, &mut r);
    startup(ctx, facts, &mut r);
    variables(ctx, facts, &mut r);
    managers(facts, &mut r);
    projects(ctx, facts, &mut r);
    leftovers(ctx, facts, &mut r);
    system(ctx, &mut r);
    installs(ctx, facts, &mut r);
    r.0.sort_by_key(|f| f.level);
    r.0
}

/// 上次改到一半就停了的那一笔。
pub fn unfinished(ctx: &Ctx) -> Option<Record> {
    let dir = ctx.layout.journal();
    let stuck = || Journal::open(dir.clone()).stuck().ok()?;
    if !dir.is_dir() {
        return None;
    }
    stuck()?;
    // 也可能是另一个 codamend 正在改。等它放开锁，再看一遍。
    let _lock = sys::lock(&ctx.layout.root.join("lock")).ok()??;
    stuck()
}

/// 同一条命令在不同入口下应当一致。
fn scenes(ctx: &Ctx, facts: &Facts, r: &mut Report) {
    for rt in Runtime::ALL {
        // 一打开就激活了环境的入口，python 本来就归那个环境，不该和别处一样。
        let apart = |p: &Probe| rt == Runtime::Python && p.activated().is_some();
        let entries = facts.probes.ok.iter().zip(&facts.hits).filter(|(p, _)| !apart(p));
        let seen: Vec<(String, Scene, Option<&Hit>)> = entries.map(|(p, h)| (p.label(), p.scene, h.get(&rt))).collect();
        let text = |h: Option<&Hit>| match h {
            None => "没有".to_owned(),
            Some(h) => {
                format!("{}  {}", h.version.as_ref().map_or("无法运行".into(), Version::to_string), ctx.show(&h.path))
            }
        };
        let key = |h: Option<&Hit>| h.map(|h| h.version.as_ref().map(Version::to_string));
        let (bare, live): (Vec<_>, Vec<_>) = seen.iter().partition(|(_, s, _)| *s == Scene::Bare);
        // 只有 `ssh 主机 '命令'` 不一样的，多数人不会碰到，不当成严重问题。
        let kinds = |all: bool| -> usize {
            let seen = live.iter().filter(|(_, s, _)| all || *s != Scene::Remote);
            seen.map(|(_, _, h)| key(*h)).collect::<BTreeSet<_>>().len()
        };
        let lines = |list: &[&(String, Scene, Option<&Hit>)]| -> Vec<String> {
            list.iter().map(|(l, _, h)| format!("{l}：{}", text(*h))).collect()
        };
        let left = rescue::left_alone(ctx, facts, rt);
        let fix = || left.as_ref().map_or(Fix::Rescue, |left| Fix::Advice(left.how.clone()));
        if kinds(false) > 1 {
            let title = format!("{} 在不同入口下不是同一个版本", rt.command());
            r.add("SCENE_SPLIT", Level::Critical, title, lines(&live), fix());
        } else if kinds(true) > 1 {
            let title = format!("用 ssh 主机 '命令' 直接运行时，{} 与终端里不同", rt.command());
            // 挪到文件最末尾的话，又会排到垫片前面去，所以要说清楚位置。
            let how = "先看方案：codamend rescue。没有要改的，就把启动脚本里 return 之前设置 PATH 的几行，挪到 return 和末尾的 codamend 接入块之间";
            let fix = if facts.attached && left.is_none() { Fix::Advice(how.into()) } else { fix() };
            r.add("SCENE_SSH", Level::Info, title, lines(&live), fix);
        }
        if let Some(lost) = ctx.missing_default(rt).filter(|_| facts.attached) {
            let have: Vec<String> = ctx.installs_of(rt).map(|i| i.version.to_string()).collect();
            let title = format!("默认的 {} 已经不在了，先用本机最高的版本顶着", rt.label());
            let detail = vec![format!("原在 {}，多半是用原来的管理器卸掉的", ctx.show(lost))];
            let advice = format!("选一个当默认：codamend use {}@<版本>，已有 {}", rt.id(), have.join("、"));
            r.add("DEFAULT_GONE", Level::Warning, title, detail, Fix::Advice(advice));
        }
        if let (Some(b), Some(l)) = (bare.first(), live.first())
            && b.2.is_some()
            && key(b.2) != key(l.2)
        {
            let title = format!("定时任务和系统服务用的 {} 与终端里不同", rt.command());
            // systemd 不认 `~`，这里要给出真正的绝对路径。
            let shim = ctx.layout.shims().join(rt.command());
            let advice = format!("cron 和 systemd 不读任何 shell 配置，请在任务里写绝对路径，例如 {}", shim.display());
            r.add("SCENE_CRON", Level::Info, title, lines(&[l, b]), Fix::Advice(advice));
        }
        // 救援不会动它，必须让用户知道，不能悄悄漏掉。
        if let Some(left) = left {
            let new = left.code == "UNRECOGNIZED";
            let title = if new {
                format!("认不出正在用的 {}：{}", rt.command(), ctx.show(&left.path))
            } else {
                format!("救援不会接管 {}，会照旧用现在的 {}", rt.command(), left.version)
            };
            let detail = vec![left.why, "它会照常使用，但不会按项目切换版本".into()];
            let rescan = if new { "先用 codamend scan 重新盘点；还是认不出，" } else { "" };
            r.add(left.code, Level::Warning, title, detail, Fix::Advice(format!("{rescan}{}", left.how)));
        }
        if let Some((label, _, Some(Hit { venv: Some(venv), .. }))) =
            live.iter().find(|(.., hit)| hit.is_some_and(|h| h.venv.is_some()))
        {
            let title = format!("PATH 里常驻了虚拟环境 {}", ctx.show(venv));
            let detail = vec![format!("{label}：不管在哪个目录，python3 都会落进它里面")];
            r.add("VENV_ON_PATH", Level::Warning, title, detail, Fix::Rescue);
        }
    }
    let mut inside: BTreeMap<&Path, Vec<String>> = BTreeMap::new();
    for p in &facts.probes.ok {
        p.activated().into_iter().for_each(|env| inside.entry(env).or_default().push(p.label()));
    }
    for (env, labels) in inside {
        let title = format!("一打开就激活了 Python 环境 {}", ctx.show(env));
        let detail = vec![format!("{}：不管在哪个目录，python3 都是它里面的那份，和别的入口不同", labels.join("、"))];
        let advice = "不想这样的话，在启动脚本里去掉激活它的那一行，用到时再激活";
        r.add("VENV_ON_PATH", Level::Warning, title, detail, Fix::Advice(advice.into()));
    }
    // Windows 的目录里没有名为 node 的文件，但有名为 npm 的脚本，它会去调用 Windows 的 node.exe。
    let windows: Vec<String> = ["node", "npm", "npx", "yarn", "pnpm", "python3", "pip", "java", "mvn", "gradle", "go"]
        .iter()
        .filter_map(|c| facts.tables[0].get(*c))
        .filter(|p| table::on_windows(p))
        .map(|p| p.display().to_string())
        .collect();
    if !windows.is_empty() {
        let title = "WSL 里实际用的是 Windows 那边的程序".into();
        let how = "在 WSL 里装一份 Linux 版的，再看方案：codamend install node && codamend rescue";
        r.add("WSL_WINDOWS_TOOL", Level::Warning, title, windows, Fix::Advice(how.into()));
    }
    let mut shadows: BTreeSet<String> = BTreeSet::new();
    for p in &facts.probes.ok {
        shadows
            .extend(p.shadows.iter().map(|(c, t)| format!("{c} 是一个{}", if t == "alias" { "别名" } else { "函数" })));
    }
    if !shadows.is_empty() {
        r.add(
            "SHELL_SHADOW",
            Level::Warning,
            "有命令被 shell 函数或别名遮住，改 PATH 对它们无效".into(),
            shadows.into_iter().collect(),
            Fix::Advice("在启动脚本里删掉对应的函数或别名".into()),
        );
    }
}

fn startup(ctx: &Ctx, facts: &Facts, r: &mut Report) {
    let login = sys::login_shell();
    if probe::ShellKind::of(&login).is_none() {
        let title = format!("还不会处理登录 shell {}", login.display());
        let advice = format!("手动把 {} 加到它的 PATH 最前面", ctx.show(&ctx.layout.path_entry()));
        r.add("SHELL_UNSUPPORTED", Level::Warning, title, Vec::new(), Fix::Advice(advice));
    }
    for name in &facts.probes.blind {
        if name == probe::DIRECT {
            let why = "它直接用镜像给的 PATH，不经过登录脚本；而你是从 bash -lc 或 tmux 里运行的，那份 PATH 已经被改掉";
            let how = "在那样的终端里再运行一次，不要经过登录 shell 和 tmux，例如 docker exec -it <容器> bash";
            let title = format!("看不到{name}用的是哪个版本");
            r.add("ENV_UNSEEN", Level::Warning, title, vec![why.into()], Fix::Advice(how.into()));
            continue;
        }
        r.add(
            "SHELL_UNREACHABLE",
            Level::Warning,
            format!("{name} 启动后拿不到环境"),
            vec!["启动脚本可能在等待输入，或者换成了别的程序".into()],
            Fix::Advice("让这些语句只在有终端时执行，例如 [ -t 0 ] && [ -t 1 ] && …".into()),
        );
    }
    let mut dead = Vec::new();
    for (file, analysis) in &facts.rcs {
        let name = ctx.show(&file.path);
        if file.broken {
            r.add(
                "RC_SYNTAX",
                Level::Critical,
                format!("{name} 有语法错误，出错位置之后的内容全都没有执行"),
                Vec::new(),
                Fix::Command(format!("{} -n {}", file.shell.name(), ctx.arg(&file.path))),
            );
        }
        if file.text.as_deref().is_some_and(|t| t.contains("\r\n")) {
            // `sed -i` 会把符号链接换成普通文件，用配置仓库管理的脚本就断开了，所以给真实路径。
            let real = fs::canonicalize(&file.path).unwrap_or_else(|_| file.path.clone());
            r.add(
                "RC_CRLF",
                Level::Warning,
                format!("{name} 用了 Windows 换行符，每条命令末尾都会多出一个 \\r"),
                Vec::new(),
                Fix::Command(format!("sed -i 's/\\r$//' {}", ctx.arg(&real))),
            );
        }
        for i in &analysis.issues {
            let line = format!("{name}:{}  {}  —— {}", i.line + 1, i.text, i.detail);
            match i.flaw {
                Flaw::Clobber => {
                    let title = "有一行把整个 PATH 覆盖掉了".into();
                    r.add("PATH_CLOBBERED", Level::Critical, title, vec![line], Fix::Rescue);
                }
                Flaw::Loader => {}
                _ => dead.push(line),
            }
        }
    }
    if !dead.is_empty() {
        r.add(
            "RC_DEAD_LINES",
            Level::Warning,
            format!("启动脚本里有 {} 行已失效或重复", dead.len()),
            dead,
            Fix::Rescue,
        );
    }
    let errors: BTreeSet<&String> = facts.probes.ok.iter().flat_map(|p| &p.errors).collect();
    if !errors.is_empty() {
        let shown = errors.iter().take(6).map(|e| e.chars().take(160).collect()).collect();
        r.add(
            "STARTUP_ERRORS",
            Level::Warning,
            format!("每次打开终端都会报 {} 条错", errors.len()),
            shown,
            if facts.rcs.iter().any(|(_, a)| !a.issues.is_empty()) {
                Fix::Rescue
            } else {
                Fix::Advice("按上面的提示检查对应的启动脚本".into())
            },
        );
    }
    // bash 登录时只读找到的第一个文件，另一个多半是某个安装程序新建的。
    if let Some(name) = [".bash_profile", ".bash_login"].into_iter().find(|n| ctx.home.join(n).is_file()) {
        let body = |name: &str| rc::strip(&fs::read_to_string(ctx.home.join(name)).unwrap_or_default());
        let loads = |by: &str, file: &str| {
            body(by).lines().any(|l| !l.trim_start().starts_with('#') && l.contains(file.trim_start_matches('.')))
        };
        let others = [".profile", ".bashrc"];
        let skipped = others.into_iter().find(|f| !body(f).trim().is_empty());
        // 有人让 .bashrc 反过来加载它。这时再加一行就会互相加载、没完没了，连登录都进不去。
        let linked = others.into_iter().any(|f| loads(name, f) || loads(f, name));
        if let Some(other) = skipped.filter(|_| !linked) {
            let line = format!("[ -f ~/{other} ] && . ~/{other}");
            r.add(
                "PROFILE_SHADOWED",
                Level::Warning,
                format!("~/{name} 让 ~/.profile 和 ~/.bashrc 在登录时失效"),
                vec!["bash 登录时只读找到的第一个文件，多半是某个安装程序新建了它".into()],
                // 会多读进来一批设置，可能改变版本，所以由用户决定。开头的换行防止接在没写完的最后一行后面。
                Fix::Advice(format!(
                    "先看看 ~/{other} 里写了什么，登录时也要用到的话：printf '\\n%s\\n' '{line}' >> ~/{name}"
                )),
            );
        }
    }
    let slow = facts.probes.ok.iter().map(|p| p.elapsed).max().unwrap_or_default();
    let loaders = loaders(facts);
    if slow > Duration::from_millis(700) && !loaders.is_empty() {
        r.add(
            "SLOW_SHELL",
            Level::Info,
            format!("打开一个终端大约要等 {:.1} 秒", slow.as_secs_f32()),
            vec![format!("启动时在加载：{}", loaders.join("、"))],
            Fix::Advice("收编后它们不再必要：codamend rescue --retire all".into()),
        );
    }
}

pub fn loaders(facts: &Facts) -> Vec<&'static str> {
    let mut out: Vec<_> =
        facts.rcs.iter().flat_map(|(f, _)| rc::loaders(f.text.as_deref().unwrap_or_default())).collect();
    out.sort();
    out.dedup();
    out
}

fn variables(ctx: &Ctx, facts: &Facts, r: &mut Report) {
    let env = &facts.main().env;
    let get = |k: &str| env.get(k).filter(|v| !v.is_empty());
    if let Some(home) = get("JAVA_HOME") {
        let fix = || rescue::left_alone(ctx, facts, Runtime::Java).map_or(Fix::Rescue, |left| Fix::Advice(left.how));
        let java = Path::new(home).join("bin/java");
        let used = facts.hits[0].get(&Runtime::Java).and_then(|h| h.version.as_ref());
        let theirs = fs::canonicalize(&java).ok();
        let theirs = theirs.and_then(|exe| facts.scan.installs.iter().find(|i| i.exe == exe)).map(|i| &i.version);
        if !java.exists() {
            let detail = vec!["Maven、Gradle、Android 工具链优先看这个变量，会直接失败".into()];
            r.add("JAVA_HOME_DEAD", Level::Critical, format!("JAVA_HOME 指向不存在的 {home}"), detail, fix());
        } else if let (Some(a), Some(b)) = (used, theirs)
            && a != b
        {
            let detail = vec!["java -version 看着正常，Maven 和 Gradle 用的却是另一个版本".into()];
            let title = format!("java 是 {a}，JAVA_HOME 却指向 {b}");
            r.add("JAVA_HOME_SPLIT", Level::Warning, title, detail, fix());
        }
    }
    if let (Some(root), Some(hit)) = (get("GOROOT"), facts.hits[0].get(&Runtime::Go))
        && !ctx.layout.owns(&hit.path)
        && let Some(used) = hit.exe.as_ref().and_then(|e| e.ancestors().nth(2))
        && fs::canonicalize(root).ok().as_deref() != Some(used)
    {
        let (what, then) = if Path::new(root).is_dir() {
            ("另一份 Go：", "编译时会报 compile: version does not match go tool version")
        } else {
            ("不存在的 ", "go 的大多数命令会直接失败")
        };
        let detail = vec![
            format!("实际运行的 go 在 {}", ctx.show(used)),
            format!("{then}；go 自己知道标准库在哪，不需要这个变量"),
        ];
        r.add("GOROOT_SPLIT", Level::Warning, format!("GOROOT 指向{what}{root}"), detail, Fix::Rescue);
    }
    if let Some(v) = get("PYTHONHOME") {
        // 写在启动脚本里的由救援停用；来自别处的只能指出来。
        let ours = facts.rcs.iter().any(|(_, a)| a.issues.iter().any(|i| i.flaw == Flaw::Poison));
        let fix = if ours {
            Fix::Rescue
        } else {
            Fix::Advice("找到设置它的地方删掉，多半在 /etc/environment 或 /etc/profile.d".into())
        };
        let detail = vec!["除了它指向的那一份，其他 Python 都会找不到标准库".into()];
        r.add("PYTHONHOME", Level::Critical, format!("全局设置了 PYTHONHOME={v}"), detail, fix);
    }
    if let Some(v) = get("LD_LIBRARY_PATH").filter(|v| v.contains("conda") || v.contains("miniforge")) {
        r.add(
            "LD_LIBRARY_PATH",
            Level::Warning,
            "LD_LIBRARY_PATH 里有 conda 的库目录".into(),
            vec![v.clone(), "git、ssh、curl 会加载到不匹配的 OpenSSL".into()],
            Fix::Advice("从启动脚本里去掉，conda activate 不需要它".into()),
        );
    }
    if let Some(v) = get("NODE_OPTIONS").filter(|v| v.contains("openssl-legacy-provider")) {
        r.add(
            "NODE_OPTIONS",
            Level::Info,
            format!("全局设置了 NODE_OPTIONS={v}"),
            vec!["Node 16 及以下会因此无法启动，新版本则降低了加密强度".into()],
            Fix::Advice("只在需要它的旧项目脚本里设置".into()),
        );
    }
    let npmrc = fs::read_to_string(ctx.home.join(".npmrc")).unwrap_or_default();
    if npmrc.lines().any(|l| l.trim_start().starts_with("prefix")) && loaders(facts).contains(&"nvm") {
        r.add(
            "NPM_PREFIX",
            Level::Warning,
            "~/.npmrc 里的 prefix 与 nvm 冲突，每次打开终端、切换版本都会报错".into(),
            Vec::new(),
            Fix::Command("npm config delete prefix".into()),
        );
    }
}

/// 项目明确要求、本机却没有的版本。
fn projects(ctx: &Ctx, facts: &Facts, r: &mut Report) {
    let strict = ctx.config.matching == Matching::Exact;
    let have = |rt: Runtime, pin: &Pin| {
        let mut usable = facts.scan.installs.iter().filter(|i| i.runtime == rt && i.eligible());
        usable.any(|i| pin.req.matches(rt, &i.version, strict))
    };
    // 同一个仓库的几个工作树，声明的是同一件事。
    let mut said = BTreeSet::new();
    let lines: Vec<String> = facts
        .scan
        .projects
        .iter()
        .flat_map(|dir| project::pins(dir))
        .filter(|(rt, pin)| pin.fallback.is_none() && !have(*rt, pin))
        .filter(|(rt, pin)| said.insert((needs::in_repo(&pin.file), *rt, pin.raw.clone())))
        .map(|(rt, pin)| format!("{}  要求 {} {}", ctx.show(&pin.file), rt.label(), pin.raw))
        .collect();
    if !lines.is_empty() {
        let title = format!("{} 个项目要求的版本本机没有", lines.len());
        let advice = "在项目目录里运行 codamend install 会按声明补齐；没补齐时用默认版本运行，并提醒一次".into();
        r.add("PROJECT_UNMET", Level::Info, title, shorten(lines, 8), Fix::Advice(advice));
    }
}

fn shorten(mut lines: Vec<String>, max: usize) -> Vec<String> {
    if lines.len() > max {
        let more = lines.len() - max;
        lines.truncate(max);
        lines.push(format!("……还有 {more} 个"));
    }
    lines
}

fn managers(facts: &Facts, r: &mut Report) {
    for rt in Runtime::ALL {
        let names: BTreeSet<&str> = facts
            .scan
            .installs
            .iter()
            .filter(|i| i.runtime == rt && i.owner.kind == OwnerKind::Manager)
            .map(|i| i.owner.name.as_str())
            .filter(|n| !matches!(*n, "Go 自动下载" | "golang.org/dl" | "Gradle" | "IntelliJ IDEA"))
            .collect();
        if names.len() > 1 && !facts.attached {
            let list = names.iter().copied().collect::<Vec<_>>().join("、");
            let detail = vec!["谁在启动脚本里排得靠后谁说了算，换个入口结果就变".into()];
            r.add(
                "MANAGER_CONFLICT",
                Level::Warning,
                format!("{} 同时由 {list} 管理", rt.label()),
                detail,
                Fix::Rescue,
            );
        }
    }
}

fn leftovers(ctx: &Ctx, facts: &Facts, r: &mut Report) {
    for v in &facts.venvs {
        let minor = v.minor_text();
        let why = match &v.damage {
            Some(Damage::Drift { now }) => format!("里面的包是给 {minor} 装的，基础解释器却变成了 {now}"),
            _ => format!("它依赖的 Python {minor} 已被卸载或搬走"),
        };
        let mut detail = vec![why];
        let fix = match v.successor(&facts.scan.installs) {
            Some(_) => Fix::Rescue,
            None if venv::carries(&v.root) => {
                detail.push("它自带一份解释器（建的时候用了 --copies），接不到别的 Python 上".into());
                Fix::Advice("重建它：在用它的项目目录里运行 codamend，会给出要照着运行的命令".into())
            }
            None => {
                detail.push(format!("需要一份 Python {minor} 才能接回；如果已经下载不到，只能重建这个环境"));
                Fix::Command(format!("codamend install python@{minor} && codamend rescue"))
            }
        };
        r.add("VENV_BROKEN", Level::Warning, format!("虚拟环境失效：{}", ctx.show(&v.root)), detail, fix);
    }
    let saved: Vec<&Venv> = facts.venvs.iter().filter(|v| v.successor(&facts.scan.installs).is_some()).collect();
    let (soon, lost): (Vec<&Orphan>, Vec<&Orphan>) =
        facts.orphans.iter().partition(|o| saved.iter().any(|v| resolved_in(&o.interpreter, &v.root)));
    let line = |o: &&Orphan| format!("{}  解释器 {} 已不存在", ctx.show(&o.file), ctx.show(&o.interpreter));
    if !soon.is_empty() {
        let title = format!("{} 个命令因虚拟环境失效而无法运行", soon.len());
        r.add("COMMAND_BROKEN", Level::Warning, title, soon.iter().map(line).collect(), Fix::Rescue);
    }
    if !lost.is_empty() {
        let title = format!("{} 个命令的解释器已不存在", lost.len());
        let advice = Fix::Advice("用原来的方式重装这些工具（pipx、uv tool、npm -g）".into());
        r.add("COMMAND_BROKEN", Level::Warning, title, lost.iter().map(line).collect(), advice);
    }
    if !facts.dangling.is_empty() {
        let lines = facts.dangling.iter().map(|(l, t)| format!("{} → {}", ctx.show(l), t.display())).collect();
        let title = format!("{} 个命令是断掉的链接", facts.dangling.len());
        r.add("DANGLING_LINK", Level::Info, title, lines, Fix::Rescue);
    }
}

fn resolved_in(interpreter: &Path, venv: &Path) -> bool {
    interpreter.starts_with(venv)
        || interpreter
            .parent()
            .and_then(|p| fs::canonicalize(p).ok())
            .is_some_and(|p| fs::canonicalize(venv).is_ok_and(|v| p.starts_with(v)))
}

/// Debian 系记录着系统 Python 应有的版本；被人改指后 apt 等系统工具会直接坏掉。
/// 返回 (现在指向, 应该指向)。
pub fn relinked_system_python() -> Option<(PathBuf, PathBuf)> {
    let text = fs::read_to_string("/usr/share/python3/debian_defaults").ok()?;
    let want =
        PathBuf::from(text.lines().find_map(|l| l.trim().strip_prefix("default-version"))?.split('=').nth(1)?.trim());
    let now = fs::read_link("/usr/bin/python3").ok()?;
    let same = fs::canonicalize("/usr/bin/python3").ok() == fs::canonicalize(Path::new("/usr/bin").join(&want)).ok();
    (!same && Path::new("/usr/bin").join(&want).exists()).then_some((now, want))
}

fn system(ctx: &Ctx, r: &mut Report) {
    if let Some((now, want)) = relinked_system_python() {
        let want = want.display();
        // 改指的人多半就是想用那个版本。救援会把它登记成默认，之后再改回，终端里就不受影响。
        let order = "还没救援的话先救援，终端里的 python3 才会保持现在的版本";
        let fix = match sys::euid() {
            0 => Fix::Rescue,
            _ => Fix::Advice(format!("改回发行版自带的：sudo ln -sfn {want} /usr/bin/python3。{order}")),
        };
        let detail = vec![
            "apt、add-apt-repository 等系统工具依赖发行版自带的那一份，换掉就会报 No module named 'apt_pkg'".into(),
        ];
        let title = format!("系统的 /usr/bin/python3 被改指到 {}，本应是 {want}", now.display());
        r.add("SYSTEM_PYTHON", Level::Critical, title, detail, fix);
    }
    let broken: Vec<String> = fs::read_dir("/etc/alternatives")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            matches!(name.as_str(), "java" | "javac" | "python" | "python3" | "node" | "nodejs" | "npm" | "go")
                && !e.path().exists()
        })
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    for name in broken {
        let fix = Fix::Command(format!("{}update-alternatives --auto {name}", sys::sudo()));
        r.add("ALTERNATIVES", Level::Warning, format!("系统的 {name} 候选项指向已删除的程序"), Vec::new(), fix);
    }
    let shadowed = shadowed_packages();
    if !shadowed.is_empty() {
        let names = shadowed.join(" ");
        // 较新的发行版才有这道限制；旧版 pip 不认识这个参数，加上反而报错。
        let marks = fs::read_dir("/usr/lib").into_iter().flatten().flatten();
        let guarded = marks.into_iter().any(|e| e.path().join("EXTERNALLY-MANAGED").exists());
        let flag = if guarded { " --break-system-packages" } else { "" };
        r.add(
            "SYSTEM_PACKAGES",
            Level::Warning,
            format!("用 pip 装进系统 Python 的 {} 个包盖住了发行版自带的同名包", shadowed.len()),
            vec![names.clone(), "依赖这些包的系统工具可能因版本不符而出错".into()],
            Fix::Advice(format!(
                "确认自己的脚本不靠这些版本，再卸载：{}/usr/bin/python3 -m pip uninstall{flag} {names}",
                sys::sudo()
            )),
        );
    }
    if sys::euid() != 0 {
        let owned: Vec<String> =
            [".npm", ".cache", ".local", ".config", ".nvm", ".cache/pip", ".cache/uv", ".npm/_cacache"]
                .iter()
                .filter(|d| sys::uid_of(&ctx.home.join(d)) == Some(0))
                .map(|d| format!("~/{d}"))
                .collect();
        if !owned.is_empty() {
            // 只改属于 root 的：里面可能有容器的存储，那些文件属于别的用户号，一起改掉容器就坏了。
            let change = "-user root -exec chown -h \"$(id -u):$(id -g)\" {} +";
            let fix = Fix::Command(format!("sudo find {} {change}", owned.join(" ")));
            let detail = vec!["以前用 sudo 跑过 npm 或 pip，之后普通用户安装会报 EACCES".into()];
            r.add("ROOT_OWNED", Level::Warning, format!("{} 属于 root", owned.join("、")), detail, fix);
        }
    }
}

/// pip 装到 /usr/local 的包与发行版自带的重名。
fn shadowed_packages() -> Vec<String> {
    let names = |dir: &Path| -> BTreeSet<String> {
        fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let stem = name.strip_suffix(".dist-info").or_else(|| name.strip_suffix(".egg-info"))?;
                Some(stem.split('-').next()?.to_ascii_lowercase().replace('_', "-"))
            })
            .collect()
    };
    let system = names(Path::new("/usr/lib/python3/dist-packages"));
    fs::read_dir("/usr/local/lib")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("python3"))
        .flat_map(|e| names(&e.path().join("dist-packages")))
        .filter(|n| system.contains(n))
        .collect()
}

/// 坏掉的安装怎么处置。只有没有主人、又独占一个目录的，才能让用户删目录：
/// 系统自带的 Node 坏了时，它的“目录”是 `/usr`。
///
/// 卸载会连同里面的包一起删掉，要由用户决定，所以都是建议，不是可以直接执行的修复命令。
fn disposal(i: &Install, all: &[Install]) -> Fix {
    let (id, name) = (i.runtime.id(), &i.owner.name);
    Fix::Advice(match (i.uninstaller(all), i.owner.kind) {
        (Some(command), _) => format!("还要用就重新安装；确认不要了再卸载：{command}"),
        (_, OwnerKind::System) => {
            format!("它是系统软件包，用包管理器重装或升级，不要自己删文件。也可以另装一份：codamend install {id}")
        }
        (_, OwnerKind::Manager | OwnerKind::Managed) => format!("它来自 {name}，用原来的方式重装或卸载"),
        (_, OwnerKind::Bundled) => "它是某个应用自带的，重装那个应用".into(),
        (_, OwnerKind::Other) => format!("它属于{name}，请对方处理"),
        _ if i.exclusive() => "确认无用后删除该目录".into(),
        _ => "确认无用后只删这一个文件，所在的目录里还有别的东西".into(),
    })
}

fn installs(ctx: &Ctx, facts: &Facts, r: &mut Report) {
    let doubts = if facts.attached { ctx.doubts(&facts.scan.installs) } else { Vec::new() };
    if !doubts.is_empty() {
        let title = format!("登记过的 {} 份运行时在别的项目里，多半是跟着仓库来的", doubts.len());
        let row = |i: &&Install| format!("{} {}  {}", i.runtime.label(), i.version, ctx.show(&i.root));
        let why = "旧版只看路径像不像，把它们当成了版本管理器装的。它们是什么程序由那个仓库说了算，不该拿来到处用";
        let detail = doubts.iter().map(row).chain([why.to_owned()]).collect();
        r.add("REGISTERED_IN_PROJECT", Level::Warning, title, detail, Fix::Rescue);
    }
    for i in &facts.scan.installs {
        if let Health::Broken { reason } = &i.health {
            let version = if i.version.nums == [0] { String::new() } else { format!(" {}", i.version) };
            let place = if i.exclusive() { &i.root } else { &i.exe };
            let title = format!("{}{version} 装坏了：{}", i.runtime.label(), ctx.show(place));
            let mut detail = vec![reason.clone()];
            let inside = if i.exclusive() { clean::packages(i) } else { BTreeSet::new() };
            if !inside.is_empty() {
                let shown = shorten(inside.into_iter().collect(), 8).join("、");
                detail.push(format!("里面有你装的包，卸载或删除会一起丢掉：{shown}"));
            }
            r.add("INSTALL_BROKEN", Level::Warning, title, detail, disposal(i, &facts.scan.installs));
        }
    }
    let main = facts.hits[0].get(&Runtime::Python).and_then(|h| h.exe.as_ref());
    if let Some(i) = main.and_then(|exe| facts.scan.installs.iter().find(|i| i.exe == *exe))
        && let Health::Ok { notes } = &i.health
        && !notes.is_empty()
    {
        let missing: Vec<&str> = notes.iter().map(|n| scan::note_text(n)).collect();
        let fix = if i.owner.kind == OwnerKind::System && i.owner.name == "apt" {
            // 代理执行时没有终端，不带 -y 会停在确认那一步，什么也没装就退出。
            Fix::Command(format!("{}apt-get install -y python3-pip python3-venv", sys::sudo()))
        } else {
            let how = "可以另装一份完整的：codamend install python && codamend use python";
            Fix::Advice(format!("{how}。默认版本会变成最新的；不想变就用系统的包管理器补上缺的部分"))
        };
        let title = format!("正在用的 Python {} 不完整", i.version);
        r.add("PYTHON_INCOMPLETE", Level::Info, title, vec![missing.join("；")], fix);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Owner;

    #[test]
    fn never_tells_users_to_delete_a_shared_directory() {
        let dir = sys::temp_dir("disposal");
        fs::create_dir_all(dir.join("include/node")).unwrap();
        let broken = |kind: OwnerKind, root: &Path, remove: Option<&str>| Install {
            runtime: Runtime::Node,
            version: Version { nums: vec![0], pre: None },
            exe: root.join("bin/node"),
            root: root.to_owned(),
            arch: None,
            flavor: None,
            owner: Owner { kind, name: "某工具".into(), remove: remove.map(str::to_owned) },
            health: Health::Broken { reason: String::new() },
            size: None,
            mtime: 0,
        };
        let text = |i: &Install, all: &[Install]| match disposal(i, all) {
            Fix::Advice(text) => text,
            other => panic!("会丢东西的处理办法不能是可以直接执行的命令：{other:?}"),
        };
        let advice = |kind: OwnerKind, root: &Path| text(&broken(kind, root, None), &[]);
        assert!(advice(OwnerKind::Standalone, &dir).contains("删除该目录"));
        for root in ["/usr", "/usr/local", "/opt"] {
            for kind in [OwnerKind::System, OwnerKind::Standalone, OwnerKind::Temp, OwnerKind::Project] {
                assert!(!advice(kind, Path::new(root)).contains("该目录"), "{root}");
            }
        }
        for kind in [OwnerKind::System, OwnerKind::Manager, OwnerKind::Bundled, OwnerKind::Other] {
            assert!(!advice(kind, &dir).contains("该目录"), "别人的东西不由用户自己删");
        }
        let nvm = |at: &str| {
            let root = dir.join(at).join(".nvm");
            fs::create_dir_all(&root).unwrap();
            fs::write(root.join("nvm.sh"), "").unwrap();
            broken(OwnerKind::Manager, &root.join("versions/node/v20.1.0"), Some("nvm uninstall 20.1.0"))
        };
        let (mine, backup) = (nvm("home"), nvm("backup"));
        assert!(text(&mine, std::slice::from_ref(&mine)).contains("nvm uninstall 20.1.0"));
        assert!(!text(&backup, &[mine, backup.clone()]).contains("nvm uninstall"), "删掉的会是另一份");
        fs::remove_dir_all(dir).unwrap();
    }
}
