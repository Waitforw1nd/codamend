//! 体检：收集事实，给出诊断。全程只读。

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use serde::{Deserialize, Serialize};

#[cfg(windows)]
use crate::win::{
    registry::{CMD_AUTORUN_SUBKEY, RegHive, RegRoot, RegType, RegValue},
    vars::{
        self, AutoRunInput, CMD_PATH_LIMIT, DEFAULT_PATHEXT, DirInfo, ESSENTIAL_SYSTEM_DIRS, EntryStatus, EnvInput,
        LEGACY_PATH_LIMIT, LOADER_PATH_LIMIT, MAX_ENV_VAR_LIMIT, REQUIRED_PATHEXT, SETX_LIMIT, Scope, VarCode,
        VarsReport,
    },
};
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

/// 解开已存在路径的链接；Windows 下剥除 `\\?\` 前缀以与 `Install.exe` 保持一致。
fn canon_existing(path: &Path) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        fs::canonicalize(path).ok()
    }
    #[cfg(windows)]
    {
        fs::canonicalize(path).ok().map(sys::strip_verbatim)
    }
}

#[cfg(windows)]
fn get_env_ci<'a>(env: &'a probe::Vars, key: &str) -> Option<&'a str> {
    env.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str()).filter(|v| !v.is_empty())
}

#[cfg(windows)]
fn trim_quotes(s: &str) -> &str {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') { &t[1..t.len() - 1] } else { t }
}

pub fn gather(ctx: &Ctx, how: &Gather) -> Facts {
    let probes = probe::collect(ctx);
    let mut path_dirs: Vec<PathBuf> = probes.ok.iter().flat_map(|p| p.path.iter().cloned()).collect();
    path_dirs.sort();
    path_dirs.dedup();
    // `./bin` 这样的在哪个目录里就指哪里，不能让碰巧所在的那个仓库说了算；Windows 上同时过滤 UNC 网络共享防超时卡死。
    #[cfg(unix)]
    path_dirs.retain(|d| d.is_absolute() && !ctx.layout.owns(d));
    #[cfg(windows)]
    path_dirs.retain(|d| sys::is_local_drive_path(d) && !ctx.layout.owns(d));
    // JAVA_HOME 指着的 JDK 用户天天在用，和放进 PATH 的一样要看、一样可信。它可能在网络盘上，全盘扫描不会进去。
    #[cfg(unix)]
    let java = probes
        .ok
        .iter()
        .filter_map(|p| p.env.get("JAVA_HOME"))
        .map(|home| Path::new(home).join("bin"))
        .filter(|bin| bin.is_absolute() && !ctx.layout.owns(bin));
    #[cfg(windows)]
    let java = probes
        .ok
        .iter()
        .filter_map(|p| get_env_ci(&p.env, "JAVA_HOME"))
        .map(|raw| trim_quotes(raw).trim())
        .filter(|h| !h.is_empty())
        .flat_map(|home| {
            let p = Path::new(home);
            [p.join("bin"), p.to_owned()]
        })
        .filter(|bin| sys::is_local_drive_path(bin) && !ctx.layout.owns(bin));
    let empty_env = BTreeMap::new();
    let main_env = probes.ok.first().map_or(&empty_env, |p| &p.env);
    let written = probe::written(ctx, main_env);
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
    let first_table = tables.first().cloned().unwrap_or_default();
    let evidence = Evidence { vars: main_env.clone(), known: first_table, errors };
    #[cfg(unix)]
    let rcs: Vec<(Rc, Analysis)> = probe::shells(ctx)
        .into_iter()
        .flat_map(|(kind, _)| rc::files(kind, &ctx.home, main_env))
        .map(|file| {
            let analysis = rc::analyze(&file, &evidence, &how.retire);
            (file, analysis)
        })
        .collect();
    // PowerShell 配置文件不是 POSIX 脚本，且 powershell.exe 不支持 `-n` 语法检查参数，只对 Git Bash 跑 POSIX 分析。
    #[cfg(windows)]
    let rcs: Vec<(Rc, Analysis)> = probe::shells(ctx)
        .into_iter()
        .filter(|(kind, _)| {
            matches!(
                kind,
                probe::ShellKind::GitBash
                    | probe::ShellKind::Bash
                    | probe::ShellKind::Zsh
                    | probe::ShellKind::Fish
                    | probe::ShellKind::Sh
            )
        })
        .flat_map(|(kind, _)| rc::files(kind, &ctx.home, main_env))
        .map(|file| {
            let analysis = rc::analyze(&file, &evidence, &how.retire);
            (file, analysis)
        })
        .collect();
    #[cfg(unix)]
    let attached = rcs.iter().any(|(r, _)| r.text.as_deref().is_some_and(rc::attached));
    #[cfg(windows)]
    let attached = ctx.on_path() || rcs.iter().any(|(r, _)| r.text.as_deref().is_some_and(rc::attached)) || wired(ctx);

    // 临时目录里的本来就是一次性的；别人的不归我们管。
    let venvs = scan
        .venvs
        .iter()
        .filter(|v| !owner::is_temp(v) && is_user_owned(v, &ctx.home))
        .filter_map(|v| venv::inspect(v))
        .filter(|v| v.damage.is_some())
        .filter(|v| pkgs::mendable(&ctx.home, &v.root))
        .collect();
    let bins = own_bins(&path_dirs, &ctx.home);
    let dangling = bins.iter().flat_map(|d| dangling_links(d)).collect();
    let orphans = bins.iter().flat_map(|d| orphans_in(d)).collect();
    Facts { scan, probes, tables, hits, rcs, venvs, dangling, orphans, bins, attached, unsaved }
}

fn is_user_owned(path: &Path, _home: &Path) -> bool {
    #[cfg(unix)]
    {
        sys::uid_of(path) == Some(sys::euid())
    }
    #[cfg(windows)]
    {
        // Windows 提权进程（如 Administrator 或 CI runneradmin）新建目录的默认 Owner 常为 BUILTIN\Administrators (0)。
        if is_win_system_or_apps_dir(path) || sys::other_user(path, false).is_some() {
            return false;
        }
        match sys::uid_of(path) {
            Some(uid) if uid == sys::euid() => true,
            Some(0) => sys::is_elevated() || path.starts_with(_home),
            _ => false,
        }
    }
}

#[cfg(windows)]
fn is_win_system_or_apps_dir(path: &Path) -> bool {
    let norm = vars::normalize_win_path(&path.display().to_string());
    if norm.ends_with(r"\microsoft\windowsapps") {
        return true;
    }
    let bytes = norm.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\' {
        let rest = &norm[3..];
        return ["windows", "program files", "program files (x86)", "programdata"]
            .iter()
            .any(|sys_dir| rest == *sys_dir || rest.starts_with(&format!(r"{sys_dir}\")));
    }
    false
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
    #[cfg(unix)]
    {
        let env =
            std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect();
        let files = probe::shells(ctx).into_iter().flat_map(|(kind, _)| rc::files(kind, &ctx.home, &env));
        files.filter(|f| f.text.as_deref().is_some_and(rc::attached)).map(|f| f.path).collect()
    }
    #[cfg(windows)]
    {
        let env: BTreeMap<String, String> =
            std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect();
        win_profile_candidates(&ctx.home, None)
            .into_iter()
            .chain(rc::paths(probe::ShellKind::GitBash, &ctx.home, &env))
            .filter(|p| sys::read_text(p).is_some_and(|t| rc::attached(&t)))
            .collect()
    }
}

/// 算数的默认版本：已经生效的，或用户亲自选定、等着救援的。其余只是 `install` 占的位置。
pub fn defaults(ctx: &Ctx) -> BTreeMap<Runtime, PathBuf> {
    let live = attached(ctx);
    let counts = |rt: &Runtime| live || ctx.state.chosen.contains(rt);
    ctx.state.defaults.iter().filter(|(rt, _)| counts(rt)).map(|(rt, exe)| (*rt, exe.clone())).collect()
}

/// 用户自己放命令的目录：家目录之下，或 root 用户的 /usr/local。
pub fn own_bins(path_dirs: &[PathBuf], home: &Path) -> Vec<PathBuf> {
    #[cfg(unix)]
    {
        let mut dirs: BTreeSet<PathBuf> = [".local/bin", "bin"].iter().map(|d| home.join(d)).collect();
        dirs.extend(path_dirs.iter().filter(|d| d.starts_with(home) || **d == Path::new("/usr/local/bin")).cloned());
        dirs.into_iter().filter(|d| sys::uid_of(d) == Some(sys::euid())).collect()
    }
    #[cfg(windows)]
    {
        let mut dirs: BTreeSet<PathBuf> = [".local/bin", "bin"].iter().map(|d| home.join(d)).collect();
        dirs.extend(path_dirs.iter().filter(|d| d.starts_with(home) && !is_win_system_or_apps_dir(d)).cloned());
        dirs.into_iter().filter(|d| d.is_dir() && is_user_owned(d, home)).collect()
    }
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

#[cfg(windows)]
fn same_exe_path(a: &Path, b: &Path) -> bool {
    a == b || vars::normalize_win_path(&a.display().to_string()) == vars::normalize_win_path(&b.display().to_string())
}

#[cfg(windows)]
fn is_windows_apps_dir_str(path: &str) -> bool {
    let norm = vars::normalize_win_path(path);
    norm.ends_with(r"\microsoft\windowsapps")
}

#[cfg(windows)]
fn is_oracle_javapath_dir_str(path: &str) -> bool {
    let norm = vars::normalize_win_path(path);
    norm.contains(r"\common files\oracle\java\javapath") || norm.contains(r"\common files\oracle\java\java8path")
}

fn resolve_hit(probe: &Probe, table: &Table, rt: Runtime, installs: &[Install]) -> Option<Hit> {
    let path = table.get(rt.command()).or_else(|| (rt == Runtime::Python).then(|| table.get("python"))?)?.clone();
    let venv = path.parent().and_then(Path::parent).filter(|r| r.join("pyvenv.cfg").is_file()).map(Path::to_owned);
    #[cfg(windows)]
    if owner::is_store_stub(&path) || path.parent().is_some_and(|d| is_windows_apps_dir_str(&d.display().to_string())) {
        // WindowsApps 下的应用商店未装占位程序运行会弹出商店，绝不启动；若已装真商店版则直接从盘点结果关联。
        let store = installs.iter().find(|i| i.runtime == rt && i.owner.name == "Microsoft Store")?;
        let version = (!matches!(store.health, Health::Broken { .. })).then(|| store.version.clone());
        return Some(Hit { path, exe: Some(store.exe.clone()), version, venv });
    }
    let real = canon_existing(&path)?;
    #[cfg(unix)]
    let matched = installs.iter().find(|i| i.exe == real);
    #[cfg(windows)]
    let matched = installs.iter().find(|i| same_exe_path(&i.exe, &real));
    if let Some(i) = matched {
        // 坏掉的那份运行不了，不能把静态识别出的版本当成正在用的。
        let version = (!matches!(i.health, Health::Broken { .. })).then(|| i.version.clone());
        return Some(Hit { path, exe: Some(i.exe.clone()), version, venv });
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
        (field("java.version ")?, PathBuf::from(field("java.home ")?).join("bin").join(Runtime::Java.exe_name()))
    } else {
        let mut lines = out.stdout.lines().map(str::trim);
        let version = lines.next()?.to_owned();
        let place = PathBuf::from(lines.next()?);
        (version, if rt == Runtime::Go { place.join("bin").join(Runtime::Go.exe_name()) } else { place })
    };
    Some((Version::parse(rt, &version), canon_existing(&exe)))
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

/// Windows 下用于纯逻辑与单测注入的额外环境快照（注册表环境变量、AutoRun 与 PowerShell 执行策略）。
#[cfg(windows)]
#[derive(Clone, Debug, Default)]
pub struct WinDiagInput {
    pub env: EnvInput,
    /// `WindowsApps` 目录里是否存在未安装的应用商店 `python.exe` / `python3.exe` 占位程序：`(has_python, has_python3)`。
    pub store_python_stubs: (bool, bool),
    /// PowerShell 5.1 的实际生效执行策略（如 `"Restricted"`、`"AllSigned"`、`"RemoteSigned"`）及来源作用域。
    pub ps_policy: Option<(String, &'static str)>,
    /// 磁盘上真实存在且有实际内容的 PowerShell `$PROFILE` 文件列表。
    pub ps_profiles: Vec<PathBuf>,
    /// 实际生效 `PATH` 中会被 PowerShell 优先命中的 `.ps1` 包装脚本（同一或更前目录无同名 `.exe`）：`(命令名, 脚本路径)`。
    pub ps1_wrappers: Vec<(String, PathBuf)>,
    /// 本机固定磁盘的盘符。只读这些盘上的路径，网络盘、可移动盘一律不碰。
    pub fixed_drives: Vec<char>,
}

/// 本机固定磁盘的盘符（大写）。
#[cfg(windows)]
fn local_fixed_letters() -> Vec<char> {
    let drives = sys::local_fixed_drives();
    let letters = drives.iter().filter_map(|d| d.to_str()?.chars().next());
    letters.filter(char::is_ascii_alphabetic).map(|c| c.to_ascii_uppercase()).collect()
}

/// 只读本机固定磁盘上的路径：断开的网络盘、UNC 共享，一次查询就可能卡到 SMB 超时，几十秒。
#[cfg(windows)]
fn is_local_fixed(path: &str, fixed: &[char]) -> bool {
    let b = path.as_bytes();
    b.len() >= 2
        && b[1] == b':'
        && b[0].is_ascii_alphabetic()
        && fixed.iter().any(|d| d.eq_ignore_ascii_case(&char::from(b[0])))
}

pub fn diagnose(ctx: &Ctx, facts: &Facts) -> Vec<Finding> {
    #[cfg(unix)]
    {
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
    #[cfg(windows)]
    {
        let win = collect_win_diag_input(ctx, facts);
        diagnose_with_win(ctx, facts, win.as_ref())
    }
}

#[cfg(windows)]
pub(crate) fn diagnose_with_win(ctx: &Ctx, facts: &Facts, win: Option<&WinDiagInput>) -> Vec<Finding> {
    let mut r = Report(Vec::new());
    if let Some(stuck) = unfinished(ctx) {
        let title = format!("上次的“{}”没有做完就停了", stuck.title);
        let detail = vec!["可能是断电，或者被强制结束。现在停在半路，没有验收过".into()];
        r.add("INTERRUPTED", Level::Critical, title, detail, Fix::Command(format!("codamend undo {}", stuck.id)));
    }
    scenes(ctx, facts, &mut r);
    startup(ctx, facts, &mut r);
    if let Some(win) = win {
        win_diagnostics(ctx, facts, win, &mut r);
    } else {
        win_fallback_variables(ctx, facts, &mut r);
    }
    managers(facts, &mut r);
    projects(ctx, facts, &mut r);
    leftovers(ctx, facts, &mut r);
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
        #[cfg(unix)]
        let (bare, live): (Vec<_>, Vec<_>) = seen.iter().partition(|(_, s, _)| *s == Scene::Bare);
        // Windows 上注册表基准（`powershell -NoProfile` / AI 代理）有时也标为 `Scene::Bare`，应与加载 `$PROFILE` 的终端直接对比。
        #[cfg(windows)]
        let (bare, live): (Vec<_>, Vec<_>) = {
            let non_bare_count = seen.iter().filter(|(_, s, _)| *s != Scene::Bare).count();
            if non_bare_count <= 1 {
                (Vec::new(), seen.iter().collect())
            } else {
                seen.iter().partition(|(label, s, _)| *s == Scene::Bare && label.contains("服务"))
            }
        };
        // 只有 `ssh 主机 '命令'` 不一样的，多数人不会碰到，不当成严重问题。
        let kinds = |all: bool| -> usize {
            let seen = live.iter().filter(|(_, s, _)| all || *s != Scene::Remote);
            seen.map(|(_, _, h)| key(*h)).collect::<BTreeSet<_>>().len()
        };
        let lines = |list: &[&(String, Scene, Option<&Hit>)]| -> Vec<String> {
            list.iter().map(|(l, _, h)| format!("{l}：{}", text(*h))).collect()
        };
        let left = rescue::left_alone(ctx, facts, rt);
        #[cfg(unix)]
        let fix = || left.as_ref().map_or(Fix::Rescue, |left| Fix::Advice(left.how.clone()));
        #[cfg(windows)]
        let fix = || {
            left.as_ref().map_or_else(
                || {
                    Fix::Advice(
                        "PowerShell 的 $PROFILE、cmd AutoRun 或 Git Bash 配置各自改了 PATH，而带 -NoProfile 的 AI 代理只读注册表环境变量；\
                         请把常用运行时目录放进用户环境变量 Path（切勿用 setx），或运行 codamend agents 让 AI 按全路径调用"
                            .into(),
                    )
                },
                |left| Fix::Advice(left.how.clone()),
            )
        };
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
            #[cfg(unix)]
            let (title, advice) = {
                let shim = ctx.layout.shims().join(rt.command());
                (
                    format!("定时任务和系统服务用的 {} 与终端里不同", rt.command()),
                    format!("cron 和 systemd 不读任何 shell 配置，请在任务里写绝对路径，例如 {}", shim.display()),
                )
            };
            #[cfg(windows)]
            let (title, advice) = (
                format!("计划任务和系统服务用的 {} 与终端里不同", rt.command()),
                "计划任务和 Windows 服务不读 PowerShell $PROFILE，请在任务里写可执行文件的绝对路径".to_owned(),
            );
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
            let detail = vec![format!("{label}：不管在哪个目录，{} 都会落进它里面", Runtime::Python.command())];
            #[cfg(unix)]
            let venv_fix = Fix::Rescue;
            #[cfg(windows)]
            let venv_fix = Fix::Advice("从环境变量 Path 中移除该虚拟环境目录，需要时再在项目里单独调用它".into());
            r.add("VENV_ON_PATH", Level::Warning, title, detail, venv_fix);
        }
    }
    let mut inside: BTreeMap<&Path, Vec<String>> = BTreeMap::new();
    for p in &facts.probes.ok {
        p.activated().into_iter().for_each(|env| inside.entry(env).or_default().push(p.label()));
    }
    for (env, labels) in inside {
        let title = format!("一打开就激活了 Python 环境 {}", ctx.show(env));
        let detail = vec![format!(
            "{}：不管在哪个目录，{} 都是它里面的那份，和别的入口不同",
            labels.join("、"),
            Runtime::Python.command()
        )];
        let advice = "不想这样的话，在启动脚本里去掉激活它的那一行，用到时再激活";
        r.add("VENV_ON_PATH", Level::Warning, title, detail, Fix::Advice(advice.into()));
    }
    // Windows 的目录里没有名为 node 的文件，但有名为 npm 的脚本，它会去调用 Windows 的 node.exe。
    let windows: Vec<String> = if let Some(first_table) = facts.tables.first() {
        ["node", "npm", "npx", "yarn", "pnpm", "python3", "pip", "java", "mvn", "gradle", "go"]
            .iter()
            .filter_map(|c| first_table.get(*c))
            .filter(|p| table::on_windows(p))
            .map(|p| p.display().to_string())
            .collect()
    } else {
        Vec::new()
    };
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
    #[cfg(unix)]
    {
        let login = sys::login_shell();
        if probe::ShellKind::of(&login).is_none() {
            let title = format!("还不会处理登录 shell {}", login.display());
            let advice = format!("手动把 {} 加到它的 PATH 最前面", ctx.show(&ctx.layout.path_entry()));
            r.add("SHELL_UNSUPPORTED", Level::Warning, title, Vec::new(), Fix::Advice(advice));
        }
    }
    for name in &facts.probes.blind {
        if name == probe::DIRECT {
            let why = "它直接用镜像给的 PATH，不经过登录脚本；而你是从 bash -lc 或 tmux 里运行的，那份 PATH 已经被改掉";
            let how = "在那样的终端里再运行一次，不要经过登录 shell 和 tmux，例如 docker exec -it <容器> bash";
            let title = format!("看不到{name}用的是哪个版本");
            r.add("ENV_UNSEEN", Level::Warning, title, vec![why.into()], Fix::Advice(how.into()));
            continue;
        }
        #[cfg(unix)]
        let how = "让这些语句只在有终端时执行，例如 [ -t 0 ] && [ -t 1 ] && …";
        #[cfg(windows)]
        let how = "检查对应的配置文件（如 PowerShell $PROFILE、cmd AutoRun 或 Git Bash ~/.bashrc）是否在等待输入或卡死";
        r.add(
            "SHELL_UNREACHABLE",
            Level::Warning,
            format!("{name} 启动后拿不到环境"),
            vec!["启动脚本可能在等待输入，或者换成了别的程序".into()],
            Fix::Advice(how.into()),
        );
    }
    let mut dead = Vec::new();
    for (file, analysis) in &facts.rcs {
        let name = ctx.show(&file.path);
        if file.broken {
            #[cfg(unix)]
            let syntax_fix = Fix::Command(format!("{} -n {}", file.shell.name(), ctx.arg(&file.path)));
            #[cfg(windows)]
            let syntax_fix = Fix::Advice(format!("打开 {name} 检查并修复语法错误"));
            r.add(
                "RC_SYNTAX",
                Level::Critical,
                format!("{name} 有语法错误，出错位置之后的内容全都没有执行"),
                Vec::new(),
                syntax_fix,
            );
        }
        #[cfg(unix)]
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
                    #[cfg(unix)]
                    let clobber_fix = Fix::Rescue;
                    #[cfg(windows)]
                    let clobber_fix = Fix::Advice(format!("编辑 {name}，在赋值时保留原有的 $PATH"));
                    r.add("PATH_CLOBBERED", Level::Critical, title, vec![line], clobber_fix);
                }
                Flaw::Loader => {}
                _ => dead.push(line),
            }
        }
    }
    if !dead.is_empty() {
        #[cfg(unix)]
        let dead_fix = Fix::Rescue;
        #[cfg(windows)]
        let dead_fix = Fix::Advice("清理对应启动脚本中指向已删除目录或重复的行".into());
        r.add("RC_DEAD_LINES", Level::Warning, format!("启动脚本里有 {} 行已失效或重复", dead.len()), dead, dead_fix);
    }
    let errors: BTreeSet<&String> =
        facts.probes.ok.iter().flat_map(|p| &p.errors).filter(|e| !is_ps_execution_policy_err(e)).collect();
    if !errors.is_empty() {
        let shown = errors.iter().take(6).map(|e| e.chars().take(160).collect()).collect();
        #[cfg(unix)]
        let err_fix = if facts.rcs.iter().any(|(_, a)| !a.issues.is_empty()) {
            Fix::Rescue
        } else {
            Fix::Advice("按上面的提示检查对应的启动脚本".into())
        };
        #[cfg(windows)]
        let err_fix = Fix::Advice("按上面的报错信息检查对应的配置文件（如 PowerShell $PROFILE 或 cmd AutoRun）".into());
        r.add("STARTUP_ERRORS", Level::Warning, format!("每次打开终端都会报 {} 条错", errors.len()), shown, err_fix);
    }
    // bash 登录时只读找到的第一个文件，另一个多半是某个安装程序新建的。
    #[cfg(unix)]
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
        #[cfg(unix)]
        let advice = "收编后它们不再必要：codamend rescue --retire all";
        #[cfg(windows)]
        let advice = "如果不需要每次打开终端都运行这些初始化脚本，可从配置文件中移出改为按需激活";
        r.add(
            "SLOW_SHELL",
            Level::Info,
            format!("打开一个终端大约要等 {:.1} 秒", slow.as_secs_f32()),
            vec![format!("启动时在加载：{}", loaders.join("、"))],
            Fix::Advice(advice.into()),
        );
    }
}

fn is_ps_execution_policy_err(err: &str) -> bool {
    #[cfg(unix)]
    {
        let _ = err;
        false
    }
    #[cfg(windows)]
    {
        let lower = err.to_ascii_lowercase();
        lower.contains("pssecurityexception")
            || lower.contains("running scripts is disabled")
            || lower.contains("authorizationmanager check failed")
            || err.contains("禁止运行脚本")
            || err.contains("未对文件进行数字签名")
    }
}

pub fn loaders(facts: &Facts) -> Vec<&'static str> {
    let mut out: Vec<_> =
        facts.rcs.iter().flat_map(|(f, _)| rc::loaders(f.text.as_deref().unwrap_or_default())).collect();
    out.sort();
    out.dedup();
    out
}

#[cfg(unix)]
fn variables(ctx: &Ctx, facts: &Facts, r: &mut Report) {
    let Some(main_probe) = facts.probes.ok.first() else { return };
    let env = &main_probe.env;
    let get = |k: &str| env.get(k).filter(|v| !v.is_empty());
    if let Some(home) = get("JAVA_HOME") {
        let fix = || rescue::left_alone(ctx, facts, Runtime::Java).map_or(Fix::Rescue, |left| Fix::Advice(left.how));
        let java = Path::new(home).join("bin/java");
        let used = facts.hits.first().and_then(|h| h.get(&Runtime::Java)).and_then(|h| h.version.as_ref());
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
    if let (Some(root), Some(hit)) = (get("GOROOT"), facts.hits.first().and_then(|h| h.get(&Runtime::Go)))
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

#[cfg(windows)]
const WIN_WATCHED_CMDS: &[&str] = &[
    "node", "npm", "npx", "pnpm", "yarn", "corepack", "python", "python3", "pip", "pip3", "java", "javac", "mvn",
    "gradle", "go",
];

#[cfg(windows)]
fn collect_win_diag_input(ctx: &Ctx, facts: &Facts) -> Option<WinDiagInput> {
    let root = RegRoot::from_env().ok()?;
    let (system, user) = crate::win::registry::read_env_raw(&root).ok()?;
    let redirected = root.is_redirected();

    let mut builtin: BTreeMap<String, String> = BTreeMap::new();
    let sys_root = if redirected {
        r"C:\Windows".to_owned()
    } else {
        std::env::var("SystemRoot").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| r"C:\Windows".to_owned())
    };
    let sys_drive = if redirected {
        "C:".to_owned()
    } else {
        std::env::var("SystemDrive").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "C:".to_owned())
    };
    builtin.insert("SystemRoot".into(), sys_root.clone());
    builtin.insert("windir".into(), sys_root);
    builtin.insert("SystemDrive".into(), sys_drive);
    builtin.insert("ProgramFiles".into(), r"C:\Program Files".into());
    builtin.insert("ProgramFiles(x86)".into(), r"C:\Program Files (x86)".into());
    builtin.insert("ProgramW6432".into(), r"C:\Program Files".into());
    builtin.insert("CommonProgramFiles".into(), r"C:\Program Files\Common Files".into());
    builtin.insert("CommonProgramFiles(x86)".into(), r"C:\Program Files (x86)\Common Files".into());
    builtin.insert("ProgramData".into(), r"C:\ProgramData".into());
    builtin.insert("ALLUSERSPROFILE".into(), r"C:\ProgramData".into());
    let home_str = ctx.home.display().to_string();
    builtin.insert("USERPROFILE".into(), home_str);
    let appdata = if redirected {
        ctx.home.join(r"AppData\Roaming").display().to_string()
    } else {
        std::env::var("APPDATA")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| ctx.home.join(r"AppData\Roaming").display().to_string())
    };
    let local_appdata = if redirected {
        ctx.home.join(r"AppData\Local").display().to_string()
    } else {
        std::env::var("LOCALAPPDATA")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| ctx.home.join(r"AppData\Local").display().to_string())
    };
    builtin.insert("APPDATA".into(), appdata);
    builtin.insert("LOCALAPPDATA".into(), local_appdata);

    // 构建用于预展开目录与 AutoRun 检查的查找表。
    let mut merged_vars = builtin.clone();
    for map in [&system, &user] {
        for (k, v) in map {
            if k.eq_ignore_ascii_case("Path") {
                continue;
            }
            let val = if v.kind.expands_vars() {
                vars::expand_percent(&v.text, &|name| {
                    merged_vars.iter().find(|(mk, _)| mk.eq_ignore_ascii_case(name)).map(|(_, mv)| mv.clone())
                })
                .0
            } else {
                v.text.clone()
            };
            if let Some(old) = merged_vars.keys().find(|mk| mk.eq_ignore_ascii_case(k)).cloned() {
                merged_vars.remove(&old);
            }
            merged_vars.insert(k.clone(), val);
        }
    }

    let store_python_installed =
        facts.scan.installs.iter().any(|i| i.runtime == Runtime::Python && i.owner.name == "Microsoft Store");

    let mut candidate_dirs: BTreeSet<String> = BTreeSet::new();
    for &ess in ESSENTIAL_SYSTEM_DIRS {
        let exp = vars::expand_percent(ess, &|name| {
            merged_vars.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone())
        })
        .0;
        candidate_dirs.insert(exp);
    }
    for map in [&system, &user] {
        for (k, v) in map {
            if k.eq_ignore_ascii_case("Path") {
                for part in v.text.split(';') {
                    let unq = trim_quotes(part).trim();
                    if unq.is_empty() {
                        continue;
                    }
                    candidate_dirs.insert(unq.to_owned());
                    let exp = vars::expand_percent(unq, &|name| {
                        merged_vars.iter().find(|(mk, _)| mk.eq_ignore_ascii_case(name)).map(|(_, mv)| mv.clone())
                    })
                    .0;
                    candidate_dirs.insert(exp);
                }
            } else if k.eq_ignore_ascii_case("JAVA_HOME") || k.eq_ignore_ascii_case("GOROOT") {
                let unq = trim_quotes(&v.text).trim();
                if !unq.is_empty() {
                    candidate_dirs.insert(unq.to_owned());
                    let exp = vars::expand_percent(unq, &|name| {
                        merged_vars.iter().find(|(mk, _)| mk.eq_ignore_ascii_case(name)).map(|(_, mv)| mv.clone())
                    })
                    .0;
                    candidate_dirs.insert(trim_quotes(&exp).trim().to_owned());
                }
            }
        }
    }

    let fixed_drives = local_fixed_letters();
    let mut dirs = BTreeMap::new();
    let mut store_stubs = (false, false);
    for dir_str in candidate_dirs {
        if !looks_like_win_abs(&dir_str) || vars::contains_percent_var(&dir_str) {
            continue;
        }
        // 不在本机固定磁盘上的不去读，标为不可达：修复时保留，也不报成已删除。
        let info = if is_local_fixed(&dir_str, &fixed_drives) {
            let (info, stubs) = inspect_win_dir(Path::new(&dir_str), &dir_str, store_python_installed);
            store_stubs.0 |= stubs.0;
            store_stubs.1 |= stubs.1;
            info
        } else {
            DirInfo { exists: false, unreachable_drive: true, ..DirInfo::default() }
        };
        dirs.insert(dir_str, info);
    }

    let mut autoruns = Vec::new();
    for (scope, hive) in [(Scope::System, RegHive::Hklm), (Scope::User, RegHive::Hkcu)] {
        if let Ok(Some(raw)) = crate::win::registry::read_value(&root, hive, CMD_AUTORUN_SUBKEY, "AutoRun")
            && !raw.text.trim().is_empty()
        {
            let target_exists = check_autorun_target_exists(&raw.text, &merged_vars, &fixed_drives);
            autoruns.push(AutoRunInput { scope, raw, target_exists });
        }
    }

    let env_input = EnvInput { system, user, builtin, dirs, autoruns };
    let preview = vars::analyze(&env_input);
    let ps_policy = read_ps_execution_policy(&root);
    let docs_override = read_personal_documents_dir(&root, &merged_vars);
    let ps_profiles = existing_ps5_profiles(&ctx.home, docs_override.as_deref());
    let ps1_wrappers = find_ps1_wrappers_on_path(&preview.effective_dirs);

    Some(WinDiagInput {
        env: env_input,
        store_python_stubs: store_stubs,
        ps_policy,
        ps_profiles,
        ps1_wrappers,
        fixed_drives,
    })
}

#[cfg(windows)]
fn looks_like_win_abs(path: &str) -> bool {
    let b = path.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'))
        || path.starts_with(r"\\")
        || path.starts_with("//")
}

#[cfg(windows)]
fn inspect_win_dir(path: &Path, raw: &str, store_python_installed: bool) -> (DirInfo, (bool, bool)) {
    if !path.is_dir() {
        return (DirInfo { exists: false, unreachable_drive: false, ..DirInfo::default() }, (false, false));
    }

    let norm = vars::normalize_win_path(raw);
    let is_windows_apps = is_windows_apps_dir_str(raw);
    let is_system32 = norm.ends_with(r"\windows\system32") || norm.ends_with(r"\windows\syswow64");
    let mut is_oracle_javapath = is_oracle_javapath_dir_str(raw);
    let mut cmds = BTreeSet::new();
    let mut store_stubs = (false, false);

    if let Ok(entries) = fs::read_dir(path) {
        for e in entries.flatten() {
            let Ok(name) = e.file_name().into_string() else { continue };
            let lower = name.to_ascii_lowercase();
            let Some((stem, ext)) = lower.rsplit_once('.') else { continue };
            if !matches!(ext, "com" | "exe" | "bat" | "cmd") {
                continue;
            }
            if is_windows_apps && matches!(stem, "python" | "python3") {
                if !store_python_installed {
                    if stem == "python" {
                        store_stubs.0 = true;
                    } else {
                        store_stubs.1 = true;
                    }
                    cmds.insert(stem.to_owned());
                }
                continue;
            }
            if WIN_WATCHED_CMDS.contains(&stem) {
                if is_system32 && stem == "java" {
                    // 旧版 Oracle JRE 会把转发 java.exe 放进 System32，排在用户 PATH 之前。
                    is_oracle_javapath = true;
                }
                cmds.insert(stem.to_owned());
            }
        }
    }

    (
        DirInfo {
            exists: true,
            unreachable_drive: false,
            commands: cmds.into_iter().collect(),
            is_windows_apps,
            is_oracle_javapath,
        },
        store_stubs,
    )
}

/// 解析 `cmd.exe` `AutoRun` 中引用的脚本或程序是否存在；含未知语法无法判断时返回 `None`。
#[cfg(windows)]
pub(crate) fn check_autorun_target_exists(
    raw: &str,
    vars_table: &BTreeMap<String, String>,
    fixed: &[char],
) -> Option<bool> {
    let expanded = vars::expand_percent(raw, &|name| {
        vars_table.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone())
    })
    .0;
    let mut paths = Vec::new();
    let mut rest = expanded.as_str();
    while let Some(start) = rest.find('"') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('"') else { break };
        let inside = after[..end].trim();
        if looks_like_win_abs(inside) && !vars::contains_percent_var(inside) {
            paths.push(inside.to_owned());
        }
        rest = &after[end + 1..];
    }
    if paths.is_empty() {
        let trimmed = expanded.trim();
        let token = trimmed.split_whitespace().next().unwrap_or_default();
        if looks_like_win_abs(trimmed)
            && !vars::contains_percent_var(trimmed)
            && is_local_fixed(trimmed, fixed)
            && Path::new(trimmed).exists()
        {
            return Some(true);
        }
        if looks_like_win_abs(token) && !vars::contains_percent_var(token) {
            paths.push(token.to_owned());
        }
    }
    if paths.is_empty() {
        return None;
    }
    // 网络盘上的看不准，不下结论。
    let mut checked = false;
    for p in paths {
        if !is_local_fixed(&p, fixed) {
            continue;
        }
        checked = true;
        if !Path::new(&p).exists() {
            return Some(false);
        }
    }
    checked.then_some(true)
}

#[cfg(windows)]
fn read_ps_execution_policy(root: &RegRoot) -> Option<(String, &'static str)> {
    const POLICIES_SUBKEY: &str = r"SOFTWARE\Policies\Microsoft\Windows\PowerShell";
    const SHELL_SUBKEY: &str = r"SOFTWARE\Microsoft\PowerShell\1\ShellIds\Microsoft.PowerShell";
    for (hive, scope_name) in [(RegHive::Hklm, "MachinePolicy"), (RegHive::Hkcu, "UserPolicy")] {
        if let Ok(Some(enable)) = crate::win::registry::read_value(root, hive, POLICIES_SUBKEY, "EnableScripts") {
            if enable.text.trim() == "0" {
                return Some(("Restricted".into(), scope_name));
            }
            if let Ok(Some(pol)) = crate::win::registry::read_value(root, hive, POLICIES_SUBKEY, "ExecutionPolicy") {
                let t = pol.text.trim();
                if !t.is_empty() && !t.eq_ignore_ascii_case("Undefined") {
                    return Some((t.to_owned(), scope_name));
                }
            }
        }
    }
    if let Ok(val) = std::env::var("PSExecutionPolicyPreference") {
        let t = val.trim();
        if !t.is_empty() && !t.eq_ignore_ascii_case("Undefined") && !root.is_redirected() {
            return Some((t.to_owned(), "Process"));
        }
    }
    for (hive, scope_name) in [(RegHive::Hkcu, "CurrentUser"), (RegHive::Hklm, "LocalMachine")] {
        if let Ok(Some(pol)) = crate::win::registry::read_value(root, hive, SHELL_SUBKEY, "ExecutionPolicy") {
            let t = pol.text.trim();
            if !t.is_empty() && !t.eq_ignore_ascii_case("Undefined") {
                return Some((t.to_owned(), scope_name));
            }
        }
    }
    if let Ok(Some(prod)) = crate::win::registry::read_value(
        root,
        RegHive::Hklm,
        r"SYSTEM\CurrentControlSet\Control\ProductOptions",
        "ProductType",
    ) {
        let t = prod.text.trim();
        if t.eq_ignore_ascii_case("ServerNT") || t.eq_ignore_ascii_case("LanmanNT") {
            return Some(("RemoteSigned".into(), "系统默认"));
        }
    }
    // Windows 10/11 桌面版未显式配置时，Windows PowerShell 5.1 默认执行策略为 Restricted。
    (!root.is_redirected()).then(|| ("Restricted".into(), "系统默认"))
}

#[cfg(windows)]
fn read_personal_documents_dir(root: &RegRoot, vars_table: &BTreeMap<String, String>) -> Option<PathBuf> {
    let val = crate::win::registry::read_value(
        root,
        RegHive::Hkcu,
        r"Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders",
        "Personal",
    )
    .ok()??;
    let exp = vars::expand_percent(val.text.trim(), &|name| {
        vars_table.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone())
    })
    .0;
    (!exp.is_empty() && !vars::contains_percent_var(&exp)).then(|| PathBuf::from(exp))
}

#[cfg(windows)]
fn win_profile_candidates(home: &Path, docs_override: Option<&Path>) -> Vec<PathBuf> {
    let mut docs_dirs = Vec::new();
    if let Some(d) = docs_override {
        docs_dirs.push(d.to_owned());
    }
    let default_docs = home.join("Documents");
    if !docs_dirs.iter().any(|d| same_exe_path(d, &default_docs)) {
        docs_dirs.push(default_docs);
    }
    let mut out = Vec::new();
    for docs in docs_dirs {
        for sub in ["WindowsPowerShell", "PowerShell"] {
            out.push(docs.join(sub).join("Microsoft.PowerShell_profile.ps1"));
            out.push(docs.join(sub).join("profile.ps1"));
        }
    }
    out
}

#[cfg(windows)]
fn existing_ps5_profiles(home: &Path, docs_override: Option<&Path>) -> Vec<PathBuf> {
    let mut docs_dirs = Vec::new();
    if let Some(d) = docs_override {
        docs_dirs.push(d.to_owned());
    }
    let default_docs = home.join("Documents");
    if !docs_dirs.iter().any(|d| same_exe_path(d, &default_docs)) {
        docs_dirs.push(default_docs);
    }
    let mut out = Vec::new();
    for docs in docs_dirs {
        for file in ["Microsoft.PowerShell_profile.ps1", "profile.ps1"] {
            let p = docs.join("WindowsPowerShell").join(file);
            let has_code = sys::read_text(&p)
                .is_some_and(|t| t.lines().any(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#')));
            if has_code {
                out.push(p);
            }
        }
    }
    out
}

/// 在实际生效的 `PATH` 目录顺序中，找出在 PowerShell 里会优先落到 `.ps1` 包装脚本的命令。
///
/// 同一目录下同时有 `npm.cmd` 和 `npm.ps1`（而无 `npm.exe`）时，PowerShell 5.1 会优先选择 `npm.ps1`。
#[cfg(windows)]
pub(crate) fn find_ps1_wrappers_on_path(effective_dirs: &[String]) -> Vec<(String, PathBuf)> {
    const PS1_CMDS: &[&str] = &["npm", "npx", "pnpm", "yarn", "corepack"];
    let mut out = Vec::new();
    for &cmd in PS1_CMDS {
        for dir_str in effective_dirs {
            let dir = Path::new(dir_str);
            if dir.join(format!("{cmd}.com")).is_file() || dir.join(format!("{cmd}.exe")).is_file() {
                // `.com` / `.exe` 优先级高于同目录或后续目录的 `.ps1`，不会被 `.ps1` 拦住。
                break;
            }
            let ps1 = dir.join(format!("{cmd}.ps1"));
            if ps1.is_file() {
                out.push((cmd.to_owned(), ps1));
                break;
            }
            if dir.join(format!("{cmd}.bat")).is_file() || dir.join(format!("{cmd}.cmd")).is_file() {
                break;
            }
        }
    }
    out
}

#[cfg(windows)]
fn get_reg_ci<'a>(map: &'a BTreeMap<String, RegValue>, key: &str) -> Option<(&'a String, &'a RegValue)> {
    map.iter().find(|(k, _)| k.eq_ignore_ascii_case(key))
}

#[cfg(windows)]
fn read_jdk_release_version(java_home: &Path) -> Option<Version> {
    let text = sys::read_text(&java_home.join("release"))?;
    let line = text.lines().find(|l| l.trim_start().starts_with("JAVA_VERSION="))?;
    let raw = line.split_once('=')?.1.trim().trim_matches('"');
    Version::parse(Runtime::Java, raw)
}

#[cfg(windows)]
fn win_diagnostics(ctx: &Ctx, facts: &Facts, win: &WinDiagInput, r: &mut Report) {
    let report = vars::analyze(&win.env);
    let sys_path = get_reg_ci(&win.env.system, "Path").map(|(_, v)| v);
    let usr_path = get_reg_ci(&win.env.user, "Path").map(|(_, v)| v);

    // 1. WIN_PATH_NO_SYSTEM32：系统 Path 缺少 System32 等基本目录。
    if !report.missing_system_dirs.is_empty() {
        let blocked_by_reg_sz = sys_path.is_some_and(|v| !v.kind.expands_vars() && vars::contains_percent_var(&v.text));
        let title = if blocked_by_reg_sz {
            "ping、where、cmd 等基础命令找不到：系统 Path 类型被改成了 REG_SZ，里面的 %SystemRoot% 没有展开".into()
        } else {
            "ping、where、cmd 等基础命令找不到：系统 Path 缺少 System32 等基本目录".into()
        };
        let mut detail = vec![format!("缺少基本目录：{}", report.missing_system_dirs.join("；"))];
        if blocked_by_reg_sz {
            detail.push("注册表值类型为 REG_SZ 时 Windows 不会展开 %SystemRoot%，导致系统目录整批失效".into());
        }
        let advice = "在系统环境变量中把 %SystemRoot%\\system32;%SystemRoot%;%SystemRoot%\\System32\\Wbem;%SYSTEMROOT%\\System32\\WindowsPowerShell\\v1.0\\ 补回系统 Path 最前面（若系统 Path 类型为 REG_SZ，需先导出备份再重建为 REG_EXPAND_SZ），切勿使用 setx";
        r.add(VarCode::PathMissingSystem32.as_str(), Level::Critical, title, detail, Fix::Advice(advice.into()));
    }

    // 2. WIN_PATH_REG_SZ：Path 类型误写成 REG_SZ（含 % 升级告警，不含 % 作为隐患提示）以及 HKLM Path 误写延迟/用户变量。
    for (scope, reg_val) in [(Scope::System, sys_path), (Scope::User, usr_path)] {
        if let Some(v) = reg_val
            && v.kind == RegType::Sz
        {
            if vars::contains_percent_var(&v.text) {
                let unexpanded: Vec<String> = report
                    .entries
                    .iter()
                    .filter(|e| {
                        e.scope == scope && matches!(e.status, EntryStatus::Unexpanded { wrong_reg_type: true, .. })
                    })
                    .map(|e| e.raw.clone())
                    .collect();
                let level = if scope == Scope::System && !report.missing_system_dirs.is_empty() {
                    Level::Critical
                } else {
                    Level::Warning
                };
                let title =
                    format!("{} Path 里的 %变量% 无法展开、对应命令找不到：注册表类型被写成了 REG_SZ", scope.label());
                let mut detail = shorten(unexpanded, 6);
                detail.push(
                    "过往工具调用 .NET SetEnvironmentVariable、setx 或 pyenv-win 时会把 Path 覆写成定长字符串 REG_SZ，系统只对 REG_EXPAND_SZ 展开 %变量%"
                        .into(),
                );
                let advice = format!(
                    "先导出该注册表项 .reg 备份，再将{}环境变量中的 Path 重建为 REG_EXPAND_SZ 类型并写入原文本（切勿使用 setx 或 .NET SetEnvironmentVariable），重开终端后生效",
                    scope.label()
                );
                r.add(VarCode::PathRegSz.as_str(), level, title, detail, Fix::Advice(advice));
            } else {
                let title = format!(
                    "{} Path 的注册表类型是 REG_SZ 而非 REG_EXPAND_SZ，日后写入 %变量% 将不会展开",
                    scope.label()
                );
                let detail = vec![
                    "目前里面都是绝对路径所以暂时能用；多半曾被 setx、.NET SetEnvironmentVariable 或 pyenv-win 改过类型，以后一旦加入 %JAVA_HOME%\\bin 等变量引用就会原样失效"
                        .into(),
                ];
                let advice = format!(
                    "若后续要在{} Path 中引用 %变量%，需先备份注册表并将该 Path 重建为 REG_EXPAND_SZ 类型（切勿使用 setx）",
                    scope.label()
                );
                r.add(VarCode::PathRegSz.as_str(), Level::Info, title, detail, Fix::Advice(advice));
            }
        }
    }
    let hklm_late_entries: Vec<(&str, Vec<String>)> = report
        .entries
        .iter()
        .filter_map(|e| match &e.status {
            EntryStatus::Unexpanded { vars, wrong_reg_type: false } if e.scope == Scope::System => {
                Some((e.raw.as_str(), vars.clone()))
            }
            _ => None,
        })
        .collect();
    if !hklm_late_entries.is_empty() {
        let mut late_vars = BTreeSet::new();
        let mut detail: Vec<String> = hklm_late_entries
            .iter()
            .map(|(raw, vs)| {
                vs.iter().for_each(|v| {
                    late_vars.insert(format!("%{v}%"));
                });
                (*raw).to_owned()
            })
            .collect();
        detail = shorten(detail, 6);
        detail.push(
            "Windows CreateEnvironmentBlock 先展开 HKLM 系统变量，此时只有 %SystemRoot% 和 %SystemDrive% 就绪，%ProgramFiles% 与 %USERPROFILE% 等变量尚未注入，会原样保留字面量"
                .into(),
        );
        let names = late_vars.into_iter().collect::<Vec<_>>().join("、");
        let title = format!("系统 Path 里引用的 {names} 在创建环境块时不会展开，对应目录在终端里无效");
        let advice = "在系统 Path（HKLM）中请将 %ProgramFiles% 等公共位置改写为字面绝对路径（如 C:\\Program Files\\...），将引用 %USERPROFILE%、%LOCALAPPDATA% 等个人目录的条目移到用户 Path（HKCU\\Environment）";
        r.add(VarCode::PathRegSz.as_str(), Level::Warning, title, detail, Fix::Advice(advice.into()));
    }

    // 3. WIN_PATH_SETX_TRUNCATED 与 WIN_PATH_TOO_LONG：1024 截断与 1024 / 2047 / 8192 / 32600 断崖。
    let mut setx_scopes = BTreeSet::new();
    for (scope, len) in [(Scope::System, report.system_path_len), (Scope::User, report.user_path_len)] {
        if (SETX_LIMIT - 1..=SETX_LIMIT).contains(&len) {
            setx_scopes.insert(scope);
            let last_entry = report.entries.iter().rev().find(|e| e.scope == scope);
            let tail_broken = last_entry.is_some_and(|e| matches!(e.status, EntryStatus::Missing));
            let level = if len == SETX_LIMIT || tail_broken { Level::Critical } else { Level::Warning };
            let title = format!(
                "{} Path 长度恰好停在 {len} 字符处，许多已装命令会突然找不到：疑似被 setx 在 1024 字符上限硬截断",
                scope.label()
            );
            let mut detail = vec!["setx.exe 最多只写入 1024 个字符，超出部分会被直接砍掉，并把类型改成 REG_SZ".into()];
            if let Some(last) = last_entry.filter(|_| tail_broken) {
                detail.push(format!("末尾疑似被截断成半截的失效路径：{}", last.raw));
            }
            let advice = "绝不要再用 setx 修改 Path。可从尚未关闭的旧终端或资源管理器进程的 $env:PATH、codamend 扫描出的安装目录及常见默认目录找回丢失条目，在系统“环境变量”面板或以 REG_EXPAND_SZ 补回";
            r.add(VarCode::PathTruncatedSetx.as_str(), level, title, detail, Fix::Advice(advice.into()));
        }
    }

    let max_single = report.system_path_len.max(report.user_path_len);
    if report.effective_path_len > LOADER_PATH_LIMIT || max_single > MAX_ENV_VAR_LIMIT {
        let shown = report.effective_path_len.max(max_single);
        let title = format!(
            "新启动的子进程会触发 ntdll.dll 0xC0000017 直接崩溃：PATH 已达 {shown} 字符，超出 Win32 加载器上限"
        );
        let detail = vec![
            "ntdll.dll 启动进程时把程序目录、System32 与 PATH 拼进上限 32767 字符的 UNICODE_STRING，超过约 32600 字符后，任何新子进程在进入 main 前都会以 STATUS_NO_MEMORY (0xC0000017) 猝死"
                .into(),
        ];
        let advice = "紧急清理系统和用户 Path 中的重复项与已删除目录，把合并后的 PATH 长度压回安全范围（建议低于 2047 字符），切勿使用 setx";
        r.add(VarCode::PathTooLong.as_str(), Level::Critical, title, detail, Fix::Advice(advice.into()));
    } else if report.effective_path_len > CMD_PATH_LIMIT || max_single > CMD_PATH_LIMIT {
        let shown = report.effective_path_len.max(max_single);
        let title = format!(
            "cmd.exe 与 .bat/.cmd 脚本里所有命令都会失效：合并后的 PATH 达 {shown} 字符（>= 8192），触发 cmd 整条 PATH 置空归零"
        );
        let detail = vec![
            "PATH 一旦达到 8192 字符，cmd.exe 会直接将内部 PATH 清空（连排第一位的 System32 命令也找不到），npm.cmd、mvn.cmd、gradlew.bat 等批处理脚本也会全部失败"
                .into(),
        ];
        let advice = "清理系统和用户 Path 中的重复项与已删除目录，将合并展开后的总长度降到 8191 字符以下（建议低于 2047 字符），切勿使用 setx";
        r.add(VarCode::PathTooLong.as_str(), Level::Critical, title, detail, Fix::Advice(advice.into()));
    } else if report.system_path_len > LEGACY_PATH_LIMIT
        || report.user_path_len > LEGACY_PATH_LIMIT
        || report.effective_path_len > LEGACY_PATH_LIMIT
    {
        let (where_label, len) = if report.system_path_len > LEGACY_PATH_LIMIT {
            ("系统 Path", report.system_path_len)
        } else if report.user_path_len > LEGACY_PATH_LIMIT {
            ("用户 Path", report.user_path_len)
        } else {
            ("合并后的 PATH", report.effective_path_len)
        };
        let title = format!("系统“环境变量”窗口无法保存修改：{where_label}长度已达 {len} 字符，超过 2047 传统上限");
        let detail = vec![
            "超过 2047 字符时 sysdm.cpl 会报“此环境变量太大”拒绝保存，老旧 NSIS 安装器更新 Path 时也有覆写风险；切勿运行 setx（会在 1024 字符处硬截断）"
                .into(),
        ];
        let advice = "清理 Path 中的已删除目录与重复条目，把长度压回 2047 字符以内；切勿使用 setx";
        r.add(VarCode::PathTooLong.as_str(), Level::Warning, title, detail, Fix::Advice(advice.into()));
    } else {
        for (scope, len) in [(Scope::System, report.system_path_len), (Scope::User, report.user_path_len)] {
            if len > SETX_LIMIT && !setx_scopes.contains(&scope) {
                let title = format!("{} Path 长度为 {len} 字符，已超过 setx 的 1024 字符上限", scope.label());
                let detail = vec![
                    "当前终端使用正常，但一旦有脚本或你运行 setx PATH ...，超出 1024 字符的部分会被直接砍掉并改写为 REG_SZ"
                        .into(),
                ];
                let advice = "平时无需改动，但切勿对 Path 运行 setx；清理失效和重复目录可进一步缩短长度";
                r.add(VarCode::PathTooLong.as_str(), Level::Info, title, detail, Fix::Advice(advice.into()));
            }
        }
    }

    // 4. WIN_PATH_MESSY：已删除目录、重复项、外层双引号、相对路径、空条目。
    check_win_path_messy(&report, r);

    // 5. WIN_STORE_STUB：WindowsApps 下的 python.exe / python3.exe 应用商店占位程序。
    check_win_store_stub(ctx, facts, win, &report, r);

    // 6. WIN_ORACLE_JAVAPATH 与 JAVA_HOME_SPLIT / JAVA_HOME_DEAD。
    check_win_java(ctx, facts, win, &report, r);

    // 7. WIN_PATHEXT_BROKEN：PATHEXT 缺失核心扩展名或被用户变量覆盖抹掉。
    check_win_pathext(win, &report, r);

    // 8. GOROOT_SPLIT、PYTHONHOME、NODE_OPTIONS，代号沿用第 0 步 VarCode 与 Linux 版。
    check_win_runtime_vars(ctx, facts, win, r);

    // 9. WIN_CMD_AUTORUN_DEAD / WIN_CMD_AUTORUN：AutoRun 指向已删除的脚本，或每次都自动进环境。
    check_win_cmd_autorun(win, r);

    // 10. WIN_PS_EXECUTION_POLICY 与 WIN_NPM_PS1_BLOCKED：PowerShell 执行策略拦截 $PROFILE 或 npm.ps1。
    check_win_powershell_policy(ctx, facts, win, r);
}

#[cfg(windows)]
fn check_win_path_messy(report: &VarsReport, r: &mut Report) {
    let mut messy = Vec::new();
    let (mut has_missing, mut has_dup, mut has_quoted, mut has_rel, mut empty_count) =
        (false, false, false, false, 0usize);
    for e in &report.entries {
        match &e.status {
            EntryStatus::Missing => {
                has_missing = true;
                messy.push(format!("[{}] {}（目录已不存在）", e.scope.label(), e.raw));
            }
            EntryStatus::Duplicate { first_scope, first_index } => {
                has_dup = true;
                messy.push(format!(
                    "[{}] {}（与{}第 {} 项重复）",
                    e.scope.label(),
                    e.raw,
                    first_scope.label(),
                    first_index + 1
                ));
            }
            EntryStatus::Relative => {
                has_rel = true;
                messy.push(format!("[{}] {}（相对路径，随当前目录漂移）", e.scope.label(), e.raw));
            }
            EntryStatus::Empty => {
                empty_count += 1;
            }
            _ if e.quoted => {
                has_quoted = true;
                messy.push(format!("[{}] {}（带有多余包裹双引号）", e.scope.label(), e.raw));
            }
            _ => {}
        }
    }
    if messy.is_empty() {
        return;
    }
    let level = if has_rel || has_quoted || has_missing || has_dup { Level::Warning } else { Level::Info };
    let mut parts = Vec::new();
    if has_missing {
        parts.push("已删除目录");
    }
    if has_dup {
        parts.push("重复项");
    }
    if has_quoted {
        parts.push("包裹双引号");
    }
    if has_rel {
        parts.push("随当前目录漂移的相对路径");
    }
    let total = messy.len();
    let mut detail = shorten(messy, 8);
    if empty_count > 1 {
        detail.push(format!("另有 {empty_count} 处连续分号产生的空项"));
    }
    if has_rel {
        detail.push("相对路径会随终端所在目录变化，进入克隆来的仓库时可能误执行仓库内的同名程序".into());
    }
    if has_quoted {
        detail.push("Windows Path 用分号分隔本身就支持空格，外层加双引号反而会让部分工具拼接路径失败".into());
    }
    let title = format!("Path 中有 {total} 处{}，拖慢查找或引发误命中", parts.join("、"));
    let advice = "在环境变量编辑器中移除确认已卸载的本地目录、重复项、外层双引号和相对路径（未连接的网络盘与看不懂的变量保留不动），切勿用 setx 保存";
    r.add(VarCode::PathMessyEntries.as_str(), level, title, detail, Fix::Advice(advice.into()));
}

#[cfg(windows)]
fn check_win_store_stub(ctx: &Ctx, facts: &Facts, win: &WinDiagInput, report: &VarsReport, r: &mut Report) {
    const STORE_ADVICE: &str = "切勿从 Path 中删掉 %LocalAppData%\\Microsoft\\WindowsApps 目录（winget、wt 等工具也在里面）！\
         请把真 Python 的安装目录（及其 Scripts 目录）排到 WindowsApps 前面，或在“设置 → 应用 → 高级应用设置 → 应用执行别名”里关掉 python.exe 与 python3.exe；Windows 下请统一用 python 而非 python3";

    let apps_shadows: Vec<String> = report
        .entries
        .iter()
        .flat_map(|e| {
            e.shadowed
                .iter()
                .filter(|s| s.by_windows_apps && matches!(s.command.as_str(), "python" | "python3"))
                .map(move |s| format!("{}（位于 {}）被 WindowsApps 商店占位程序抢先", s.command, e.expanded))
        })
        .collect();

    let first_of = |cmd: &str| -> Option<(&vars::PathEntry, bool)> {
        let norm_dirs: BTreeMap<String, &DirInfo> =
            win.env.dirs.iter().map(|(k, d)| (vars::normalize_win_path(k), d)).collect();
        for e in &report.entries {
            if !matches!(e.status, EntryStatus::Ok) {
                continue;
            }
            let norm = vars::normalize_win_path(&e.expanded);
            if let Some(info) = norm_dirs.get(&norm)
                && info.commands.iter().any(|c| c.eq_ignore_ascii_case(cmd))
            {
                return Some((e, info.is_windows_apps));
            }
        }
        None
    };

    let py_first_is_apps = first_of("python").is_some_and(|(_, is_apps)| is_apps);
    let py3_first_is_apps = first_of("python3").is_some_and(|(_, is_apps)| is_apps);

    let py_shadows: Vec<String> = apps_shadows.iter().filter(|s| s.starts_with("python（")).cloned().collect();
    if !py_shadows.is_empty() {
        let mut detail = shorten(py_shadows, 6);
        detail.push("WindowsApps 下的 python.exe 是未装商店版时的重定向占位程序（!PythonRedirector）".into());
        r.add(
            VarCode::WindowsAppsStub.as_str(),
            Level::Warning,
            "输入 python 会弹出应用商店或报错：WindowsApps 占位程序排在了真 Python 前面".into(),
            detail,
            Fix::Advice(STORE_ADVICE.into()),
        );
    } else if py_first_is_apps {
        let mut detail = vec![
            "%LocalAppData%\\Microsoft\\WindowsApps 下的 python.exe / python3.exe 是应用商店占位程序，并非真实解释器"
                .into(),
        ];
        let on_disk: Vec<String> = facts
            .scan
            .installs
            .iter()
            .filter(|i| i.runtime == Runtime::Python && i.eligible())
            .take(4)
            .map(|i| format!("Python {}（{}）", i.version, ctx.show(&i.root)))
            .collect();
        if !on_disk.is_empty() {
            detail.push(format!("本机其实已装有 {}，只是还没有加入 Path", on_disk.join("、")));
        }
        r.add(
            VarCode::WindowsAppsStub.as_str(),
            Level::Warning,
            "输入 python 会弹出应用商店或报错：当前 PATH 里命中的是 WindowsApps 占位程序".into(),
            detail,
            Fix::Advice(STORE_ADVICE.into()),
        );
    } else if py3_first_is_apps || (win.store_python_stubs.1 && first_of("python").is_some()) {
        // 真 Python 已排在 WindowsApps 前面（输入 python 正常），但官方 Windows Python 不带 python3.exe，输入 python3 仍落到 WindowsApps！
        let detail = vec![
            "Windows 官方 Python 只提供 python.exe 不带 python3.exe，敲 python3 会穿过真 Python 目录落到后面的 WindowsApps\\python3.exe 占位程序"
                .into(),
        ];
        r.add(
            VarCode::WindowsAppsStub.as_str(),
            Level::Warning,
            "输入 python3 会弹出应用商店或报错：官方 Python 无 python3.exe，落到了 WindowsApps 占位程序".into(),
            detail,
            Fix::Advice(STORE_ADVICE.into()),
        );
    }
}

#[cfg(windows)]
fn resolve_win_var(win: &WinDiagInput, name: &str) -> Option<(Scope, RegValue, String)> {
    let mut sys_table = BTreeMap::from([
        ("SystemRoot".to_owned(), r"C:\Windows".to_owned()),
        ("windir".to_owned(), r"C:\Windows".to_owned()),
        ("SystemDrive".to_owned(), "C:".to_owned()),
    ]);
    for (k, v) in &win.env.builtin {
        if ["SystemRoot", "windir", "SystemDrive"].iter().any(|e| k.eq_ignore_ascii_case(e)) {
            sys_table.insert(k.clone(), v.clone());
        }
    }
    for (k, v) in &win.env.system {
        if !k.eq_ignore_ascii_case("Path") {
            let val = if v.kind.expands_vars() {
                vars::expand_percent(&v.text, &|n| {
                    sys_table.iter().find(|(sk, _)| sk.eq_ignore_ascii_case(n)).map(|(_, sv)| sv.clone())
                })
                .0
            } else {
                v.text.clone()
            };
            sys_table.insert(k.clone(), val);
        }
    }
    let mut usr_table = sys_table.clone();
    for (k, v) in &win.env.builtin {
        if !usr_table.keys().any(|uk| uk.eq_ignore_ascii_case(k)) {
            usr_table.insert(k.clone(), v.clone());
        }
    }
    for (k, v) in &win.env.user {
        if !k.eq_ignore_ascii_case("Path") {
            let val = if v.kind.expands_vars() {
                vars::expand_percent(&v.text, &|n| {
                    usr_table.iter().find(|(uk, _)| uk.eq_ignore_ascii_case(n)).map(|(_, uv)| uv.clone())
                })
                .0
            } else {
                v.text.clone()
            };
            usr_table.insert(k.clone(), val);
        }
    }

    if let Some((_, raw)) = get_reg_ci(&win.env.user, name) {
        let exp = if raw.kind.expands_vars() {
            vars::expand_percent(&raw.text, &|n| {
                usr_table.iter().find(|(uk, _)| uk.eq_ignore_ascii_case(n)).map(|(_, uv)| uv.clone())
            })
            .0
        } else {
            raw.text.clone()
        };
        return Some((Scope::User, raw.clone(), exp));
    }
    if let Some((_, raw)) = get_reg_ci(&win.env.system, name) {
        let exp = if raw.kind.expands_vars() {
            vars::expand_percent(&raw.text, &|n| {
                sys_table.iter().find(|(sk, _)| sk.eq_ignore_ascii_case(n)).map(|(_, sv)| sv.clone())
            })
            .0
        } else {
            raw.text.clone()
        };
        return Some((Scope::System, raw.clone(), exp));
    }
    None
}

#[cfg(windows)]
fn dir_is_known_unreachable(win: &WinDiagInput, norm: &str) -> bool {
    win.env.dirs.iter().find(|(k, _)| vars::normalize_win_path(k) == norm).is_some_and(|(_, d)| d.unreachable_drive)
}

#[cfg(windows)]
fn dir_is_known_missing(win: &WinDiagInput, path_str: &str) -> bool {
    let norm = vars::normalize_win_path(path_str);
    if let Some((_, d)) = win.env.dirs.iter().find(|(k, _)| vars::normalize_win_path(k) == norm) {
        return !d.exists && !d.unreachable_drive;
    }
    is_local_fixed(path_str, &win.fixed_drives) && !Path::new(path_str).is_dir()
}

#[cfg(windows)]
fn check_win_java(ctx: &Ctx, facts: &Facts, win: &WinDiagInput, report: &VarsReport, r: &mut Report) {
    // 1. Oracle javapath（或 System32\java.exe）抢先接管 java。
    let norm_dirs: BTreeMap<String, &DirInfo> =
        win.env.dirs.iter().map(|(k, d)| (vars::normalize_win_path(k), d)).collect();
    let oracle_shadows: Vec<String> = report
        .entries
        .iter()
        .flat_map(|e| {
            e.shadowed
                .iter()
                .filter(|s| s.by_oracle_javapath)
                .map(move |s| format!("{}（位于 {}）被 {} 抢先", s.command, e.expanded, s.by_dir))
        })
        .collect();
    let first_java_oracle = report.entries.iter().filter(|e| matches!(e.status, EntryStatus::Ok)).find_map(|e| {
        let info = norm_dirs.get(&vars::normalize_win_path(&e.expanded))?;
        info.commands.iter().any(|c| c.eq_ignore_ascii_case("java")).then_some((e, info.is_oracle_javapath))
    });

    if !oracle_shadows.is_empty() || first_java_oracle.is_some_and(|(_, by_oracle)| by_oracle) {
        let where_dir = first_java_oracle
            .filter(|(_, by_oracle)| *by_oracle)
            .map(|(e, _)| e.expanded.as_str())
            .unwrap_or("Common Files\\Oracle\\Java\\javapath");
        let is_sys32 = vars::normalize_win_path(where_dir).ends_with(r"\windows\system32");
        let title = if is_sys32 {
            "System32 下残留的 java.exe 排在最前接管了 java，会导致与 JAVA_HOME 版本不一致".into()
        } else {
            "Oracle 安装程序的 javapath 排在前面接管了 java，容易导致 java -version 与 JAVA_HOME 不一致".into()
        };
        let mut detail = shorten(oracle_shadows, 6);
        detail.push(format!("抢先目录：{where_dir}"));
        detail.push("java.exe 不看 JAVA_HOME，而 Maven、Gradle 编译只看 JAVA_HOME，两边很容易用到不同版本".into());
        let advice = if is_sys32 {
            "切勿删除 System32 目录！请用“已安装的应用”卸载残留的旧版 JRE，或把目标 JDK 的 bin 目录排到系统 Path 最前面并与 JAVA_HOME 保持一致"
        } else {
            "在系统环境变量 Path 中把目标 JDK 的 bin 目录移到 Common Files\\Oracle\\Java\\javapath 前面（或移除 javapath 条目），并让 JAVA_HOME 指向同一份 JDK 根目录"
        };
        r.add(VarCode::OracleJavapath.as_str(), Level::Warning, title, detail, Fix::Advice(advice.into()));
    }

    // 2. JAVA_HOME 检查：JAVA_HOME_DEAD 与 JAVA_HOME_SPLIT，代号与 Linux 版相同。
    let reg_java = resolve_win_var(win, "JAVA_HOME");
    let probe_java = facts.probes.ok.first().and_then(|p| get_env_ci(&p.env, "JAVA_HOME")).map(str::to_owned);
    let Some((scope_label, raw_text, raw_kind, expanded)) = reg_java
        .map(|(s, raw, exp)| (s.label(), raw.text, Some(raw.kind), exp))
        .or_else(|| probe_java.map(|v| ("终端", v.clone(), None, v)))
    else {
        return;
    };
    let trimmed = expanded.trim();
    if trimmed.is_empty() {
        return;
    }

    let is_quoted = trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"');
    let unquoted = trim_quotes(trimmed).trim();
    let norm = vars::normalize_win_path(unquoted);
    let wrong_type = raw_kind == Some(RegType::Sz) && vars::contains_percent_var(&raw_text);
    // 类型不对、带引号的，不用读盘就能断定；其余只读本机固定磁盘上的。
    let checkable = !wrong_type && !is_quoted;
    let local = is_local_fixed(unquoted, &win.fixed_drives) && !dir_is_known_unreachable(win, &norm);
    if checkable && !local {
        return;
    }
    let java_exe = Path::new(unquoted).join("bin").join("java.exe");
    let points_to_bin = checkable
        && norm.ends_with(r"\bin")
        && !java_exe.is_file()
        && (Path::new(unquoted).join("java.exe").is_file() || !Path::new(unquoted).join("bin").is_dir());
    let dir_missing = checkable && !points_to_bin && dir_is_known_missing(win, unquoted);
    let missing_java_exe = checkable && !points_to_bin && !dir_missing && !java_exe.is_file();

    if wrong_type || is_quoted || points_to_bin || dir_missing || missing_java_exe {
        let title = if wrong_type {
            format!("mvn、gradlew 会直接失败：{scope_label} JAVA_HOME 类型是 REG_SZ，里面的 {raw_text} 未展开")
        } else if is_quoted {
            format!("mvn.cmd、gradlew.bat 会因引号破裂报错：{scope_label} JAVA_HOME 带了双引号 {trimmed}")
        } else if points_to_bin {
            format!("mvn、gradlew 会报找不到 java：{scope_label} JAVA_HOME 误指到了 bin 子目录（{unquoted}）")
        } else if dir_missing {
            format!("mvn、gradlew 会直接失败：{scope_label} JAVA_HOME 指向不存在的目录 {unquoted}")
        } else {
            format!("mvn、gradlew 会失败：{scope_label} JAVA_HOME（{unquoted}）下没有 bin\\java.exe")
        };
        let detail = vec![
            "java -version 完全不看 JAVA_HOME 仍会正常返回，但 Maven、Gradle、Android 工具链只按 %JAVA_HOME%\\bin\\java.exe 查找编译器"
                .into(),
        ];
        let advice = "在环境变量中把 JAVA_HOME 设为真实存在的 JDK 根目录（去掉外层双引号和末尾的 \\bin，切勿用 setx）；若暂时不用可在当前 PowerShell 先运行 $env:JAVA_HOME = $null";
        r.add(VarCode::JavaHomeDead.as_str(), Level::Critical, title, detail, Fix::Advice(advice.into()));
        return;
    }

    // JAVA_HOME 有效时，对比 PATH 实际命中的 java 版本与位置（精准检出如 java 是 21 而 JAVA_HOME 是 1.8）。
    let Some(hit) = facts.hits.first().and_then(|h| h.get(&Runtime::Java)) else { return };
    let home_exe = canon_existing(&java_exe).unwrap_or_else(|| java_exe.clone());
    let theirs_ver = facts
        .scan
        .installs
        .iter()
        .find(|i| same_exe_path(&i.exe, &home_exe) || same_exe_path(&i.root, Path::new(unquoted)))
        .map(|i| i.version.clone())
        .or_else(|| read_jdk_release_version(Path::new(unquoted)));

    let split_by_ver = match (hit.version.as_ref(), theirs_ver.as_ref()) {
        (Some(a), Some(b)) if a != b => Some((a.to_string(), b.to_string())),
        _ => None,
    };
    let split_by_exe = split_by_ver.is_none()
        && hit.version.is_none()
        && hit.exe.as_ref().is_some_and(|used_exe| !same_exe_path(used_exe, &home_exe));

    if let Some((a, b)) = split_by_ver {
        let title = format!("java -version 是 {a}，但 JAVA_HOME 指向 {b}（Maven/Gradle 编译用的是另一份）");
        let detail = vec![
            format!("PATH 命中的 java：{}", ctx.show(&hit.path)),
            format!("JAVA_HOME：{unquoted}"),
            "java.exe 不看 JAVA_HOME，而 Maven (mvn.cmd) 和 Gradle (gradlew.bat) 只看 JAVA_HOME，会导致终端版本看着正常、编译却报版本不符"
                .into(),
        ];
        let advice = "将环境变量 JAVA_HOME 改为你想使用的 JDK 根目录（不带 \\bin 与引号），并在 Path 中把 %JAVA_HOME%\\bin 排到其他 Java 目录（如 Microsoft\\bin、Oracle javapath）前面";
        r.add("JAVA_HOME_SPLIT", Level::Warning, title, detail, Fix::Advice(advice.into()));
    } else if split_by_exe {
        let title = "PATH 命中的 java 与 JAVA_HOME 指向的不是同一份 JDK".into();
        let detail = vec![format!("PATH 命中的 java：{}", ctx.show(&hit.path)), format!("JAVA_HOME：{unquoted}")];
        let advice = "将环境变量 JAVA_HOME 与 Path 中排在最前的 JDK\\bin 统一为同一份 JDK";
        r.add("JAVA_HOME_SPLIT", Level::Warning, title, detail, Fix::Advice(advice.into()));
    }
}

#[cfg(windows)]
fn check_win_pathext(win: &WinDiagInput, report: &VarsReport, r: &mut Report) {
    // 按展开后的实际生效值判断：用户在 HKCU 用 REG_EXPAND_SZ 写 `%PATHEXT%;.PY` 展开后包含完整系统后缀，是合法写法；
    // 若误写成 REG_SZ `%PATHEXT%;.PY` 或直接写 `.PY`，展开后缺少核心后缀，才报损坏。
    if let Some((scope, raw, expanded)) = resolve_win_var(win, "PATHEXT") {
        let exts: Vec<String> =
            expanded.split(';').map(|s| s.trim().to_ascii_uppercase()).filter(|s| !s.is_empty()).collect();
        let missing: Vec<&str> =
            REQUIRED_PATHEXT.iter().copied().filter(|req| !exts.iter().any(|e| e == req)).collect();
        if !missing.is_empty() {
            let wrong_reg_type = raw.kind == RegType::Sz && vars::contains_percent_var(&raw.text);
            let title = if wrong_reg_type {
                format!(
                    "不带扩展名的命令（如 node、npm）找不到：{} PATHEXT 类型是 REG_SZ，里面的 {} 未展开",
                    scope.label(),
                    raw.text
                )
            } else if scope == Scope::User {
                format!(
                    "不带扩展名的命令（如 node、npm）找不到：用户环境变量里的 PATHEXT 直接覆盖了系统默认值并丢失 {}",
                    missing.join("、")
                )
            } else {
                format!("不带扩展名的命令无法直接运行：系统 PATHEXT 缺少 {}", missing.join("、"))
            };
            let current = if expanded.trim().is_empty() { "（空字符串）" } else { expanded.as_str() };
            let mut detail = vec![format!("当前生效值：{current}")];
            if scope == Scope::User {
                detail.push(
                    "与 Path 不同，Windows 不会拼接系统和用户的 PATHEXT——只要用户环境变量里定义了 PATHEXT（如只写 .PY），系统的 .COM;.EXE;.BAT;.CMD 就会被整条覆盖"
                        .into(),
                );
            } else {
                detail.push(
                    "PATHEXT 为空或缺少核心后缀时，PowerShell 与 where.exe 无法按命令名定位 .exe/.cmd 程序".into(),
                );
            }
            let advice = if scope == Scope::User {
                format!(
                    "在用户环境变量（HKCU\\Environment）中删除自定义 PATHEXT 以恢复使用系统默认值，或改用 REG_EXPAND_SZ 写成 %PATHEXT%;<你的扩展名>（默认值：{DEFAULT_PATHEXT}）"
                )
            } else {
                format!("在系统环境变量中将 PATHEXT 恢复为默认值 {DEFAULT_PATHEXT}")
            };
            r.add(VarCode::PathextBroken.as_str(), Level::Critical, title, detail, Fix::Advice(advice));
        }
    } else if !win.env.system.is_empty() && report.issues.iter().any(|i| i.code == VarCode::PathextBroken) {
        r.add(
            VarCode::PathextBroken.as_str(),
            Level::Critical,
            "系统与用户环境变量均缺少 PATHEXT，不带后缀的命令在 PowerShell 中无法运行".into(),
            Vec::new(),
            Fix::Advice(format!("在系统环境变量中新建 PATHEXT，值设为 {DEFAULT_PATHEXT}")),
        );
    }
}

#[cfg(windows)]
fn check_win_runtime_vars(ctx: &Ctx, facts: &Facts, win: &WinDiagInput, r: &mut Report) {
    let probe_env = facts.probes.ok.first().map(|p| &p.env);

    // 1. GOROOT_SPLIT：不存在、带双引号、误指 \bin、REG_SZ 未展开，或与实际运行的 go 不是同一份。代号与 Linux 版相同。
    let reg_go = resolve_win_var(win, "GOROOT");
    let goroot_src = reg_go.map(|(s, raw, exp)| (s.label(), raw.text, Some(raw.kind), exp)).or_else(|| {
        probe_env.and_then(|e| get_env_ci(e, "GOROOT")).map(|v| ("终端", v.to_owned(), None, v.to_owned()))
    });
    if let Some((scope_label, raw_text, raw_kind, expanded)) = goroot_src {
        let trimmed = expanded.trim();
        if !trimmed.is_empty() {
            let is_quoted = trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"');
            let unquoted = trim_quotes(trimmed).trim();
            let norm = vars::normalize_win_path(unquoted);
            let wrong_type = raw_kind == Some(RegType::Sz) && vars::contains_percent_var(&raw_text);
            let checkable = !wrong_type && !is_quoted;
            let local = is_local_fixed(unquoted, &win.fixed_drives) && !dir_is_known_unreachable(win, &norm);
            if !checkable || local {
                let points_to_bin = checkable
                    && norm.ends_with(r"\bin")
                    && !Path::new(unquoted).join("bin").join("go.exe").is_file()
                    && (Path::new(unquoted).join("go.exe").is_file() || !Path::new(unquoted).join("src").is_dir());
                let dir_missing = checkable && !points_to_bin && dir_is_known_missing(win, unquoted);

                let go_advice = Fix::Advice(
                    "在系统或用户环境变量中直接删除 GOROOT（现代 Go 自带编译期路径，完全不需要设置此变量）；当前 PowerShell 窗口可先运行 $env:GOROOT = $null 立即恢复"
                        .into(),
                );
                if wrong_type || is_quoted || points_to_bin || dir_missing {
                    let (title, detail_line) = if points_to_bin {
                        (
                            format!(
                                "go build 会报 package fmt is not in std：{scope_label} GOROOT 误指到了 bin 子目录（{unquoted}）"
                            ),
                            "GOROOT 被指到 bin 子目录后找不到 src 标准库目录，导致编译以退出码 1 失败",
                        )
                    } else if is_quoted {
                        (
                            format!(
                                "go version、go env 直接以退出码 2 失败：{scope_label} GOROOT 带了双引号 {trimmed}"
                            ),
                            "GOROOT 含外层双引号时，所有 go 命令都会报 go: cannot find GOROOT directory",
                        )
                    } else if wrong_type {
                        (
                            format!(
                                "go version、go env 直接以退出码 2 失败：{scope_label} GOROOT 类型为 REG_SZ，{raw_text} 未展开"
                            ),
                            "未展开的字面路径不存在，所有 go 命令都会报 go: cannot find GOROOT directory",
                        )
                    } else {
                        (
                            format!(
                                "go version、go env 直接以退出码 2 失败：{scope_label} GOROOT 指向不存在的目录 {unquoted}"
                            ),
                            "GOROOT 指向无效目录时连 go env 都无法运行，统一报 go: cannot find GOROOT directory",
                        )
                    };
                    r.add(
                        VarCode::GorootDead.as_str(),
                        Level::Critical,
                        title,
                        vec![detail_line.into(), "现代 Go 已内嵌自身位置，无需设置 GOROOT".into()],
                        go_advice,
                    );
                } else if let Some(hit) = facts.hits.first().and_then(|h| h.get(&Runtime::Go))
                    && !ctx.layout.owns(&hit.path)
                    && let Some(used_root) = hit.exe.as_ref().and_then(|e| Runtime::Go.root_from_exe(e))
                    && !same_exe_path(&used_root, Path::new(unquoted))
                {
                    let title = format!("go 编译会报版本不匹配：{scope_label} GOROOT 指向另一份目录 {unquoted}");
                    let detail = vec![
                        format!("PATH 实际命中的 go 位于 {}", ctx.show(&used_root)),
                        "GOROOT 与运行的 go.exe 不一致时会报 compile: version does not match go tool version".into(),
                    ];
                    r.add(VarCode::GorootDead.as_str(), Level::Warning, title, detail, go_advice);
                }
            }
        }
    }

    // 2. PYTHONHOME：全局设置后其他 Python 运行代码就以退出码 1 报 `No module named 'encodings'`。
    let pyhome_src = resolve_win_var(win, "PYTHONHOME")
        .map(|(s, raw, _)| (s.label(), raw.text))
        .or_else(|| probe_env.and_then(|e| get_env_ci(e, "PYTHONHOME")).map(|v| ("终端", v.to_owned())));
    if let Some((scope_label, val)) = pyhome_src {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            let title = format!(
                "运行 Python 代码或 pip 会报 No module named 'encodings' 崩溃：{scope_label}环境变量设置了 PYTHONHOME={trimmed}"
            );
            let detail = vec![
                "python -V 不加载标准库所以仍返回退出码 0，但只要执行代码就会触发 init_fs_encoding 致命错误（退出码 1），弄坏本机所有其他版本的 Python 与虚拟环境"
                    .into(),
            ];
            let advice = "在系统或用户环境变量中删除 PYTHONHOME（Python 会自动按可执行文件位置定位标准库）；当前 PowerShell 窗口可先运行 $env:PYTHONHOME = $null";
            r.add(VarCode::PythonHomeSet.as_str(), Level::Critical, title, detail, Fix::Advice(advice.into()));
        }
    }

    // 3. NODE_OPTIONS：全局设置了非法、禁入或绑定版本的参数，node、npm、npx 以退出码 9 退出。
    let node_opts_src = resolve_win_var(win, "NODE_OPTIONS")
        .map(|(s, raw, _)| (s.label(), raw.text))
        .or_else(|| probe_env.and_then(|e| get_env_ci(e, "NODE_OPTIONS")).map(|v| ("终端", v.to_owned())));
    if let Some((scope_label, val)) = node_opts_src {
        let trimmed = val.trim();
        if !trimmed.is_empty()
            && let Some((level, why)) = classify_node_options(trimmed, facts, &win.fixed_drives)
        {
            let title = if level == Level::Critical {
                format!("node、npm、npx 一运行就以退出码 9 崩溃：{scope_label}全局设置了 NODE_OPTIONS={trimmed}")
            } else {
                format!("{scope_label}全局设置了 NODE_OPTIONS={trimmed}，换用其他 Node 版本时极易以退出码 9 崩溃")
            };
            let advice = "从系统或用户环境变量中删除全局 NODE_OPTIONS，只在确实需要它的单个项目脚本中局部设置；当前 PowerShell 窗口可先运行 $env:NODE_OPTIONS = $null";
            r.add(VarCode::NodeOptionsSet.as_str(), level, title, vec![why], Fix::Advice(advice.into()));
        }
    }
}

#[cfg(windows)]
fn classify_node_options(text: &str, facts: &Facts, fixed: &[char]) -> Option<(Level, String)> {
    // 奇数个未转义双引号：Node 解析 NODE_OPTIONS 直接退出码 9。
    let unescaped_quotes = text
        .as_bytes()
        .iter()
        .enumerate()
        .filter(|&(i, &b)| b == b'"' && (i == 0 || text.as_bytes()[i - 1] != b'\\'))
        .count();
    if unescaped_quotes % 2 == 1 {
        return Some((Level::Critical, "包含未闭合的双引号，任何 node、npm、npx 进程启动即以退出码 9 退出".into()));
    }
    const FORBIDDEN_IN_ENV: &[&str] = &[
        "--version",
        "-v",
        "--help",
        "-h",
        "--eval",
        "-e",
        "--print",
        "-p",
        "--check",
        "-c",
        "--interactive",
        "-i",
        "--v8-options",
    ];
    let tokens: Vec<&str> = text.split_whitespace().collect();
    for &tok in &tokens {
        let flag = tok.split('=').next().unwrap_or(tok);
        if FORBIDDEN_IN_ENV.contains(&flag) || tok == "--" {
            return Some((
                Level::Critical,
                format!("参数 {flag} 被 Node 明确禁止出现在 NODE_OPTIONS 中，所有 node/npm 进程启动即以退出码 9 失败"),
            ));
        }
    }
    // 检查首个参数根本不是 `-` 开头开关（非法位置参数同样触发退出码 9）。
    if let Some(&first) = tokens.first()
        && !first.starts_with('-')
        && !first.starts_with('"')
    {
        return Some((
            Level::Critical,
            format!("包含非法非开关项 {first}，所有 node、npm、npx 进程都会在启动阶段以退出码 9 退出"),
        ));
    }
    // 检查 `--require` / `-r` / `--import` 指向的本地绝对路径是否已不存在。
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i];
        let arg = if let Some(v) = tok.strip_prefix("--require=").or_else(|| tok.strip_prefix("--import=")) {
            Some(trim_quotes(v))
        } else if matches!(tok, "--require" | "-r" | "--import") {
            tokens.get(i + 1).map(|v| trim_quotes(v))
        } else {
            None
        };
        if let Some(target) = arg
            && looks_like_win_abs(target)
            && is_local_fixed(target, fixed)
            && !Path::new(target).exists()
        {
            return Some((
                Level::Critical,
                format!("预加载脚本 {target} 已不存在，会导致本机所有 node 与 npm 进程启动失败"),
            ));
        }
        i += 1;
    }
    if text.contains("openssl-legacy-provider") {
        let old_node = facts
            .hits
            .first()
            .and_then(|h| h.get(&Runtime::Node))
            .and_then(|h| h.version.as_ref())
            .is_some_and(|v| v.major() <= 16);
        let level = if old_node { Level::Critical } else { Level::Warning };
        return Some((
            level,
            "--openssl-legacy-provider 在 Node 16 及以下版本不认识该参数会以退出码 9 崩溃，在新版本则全局降低加密强度"
                .into(),
        ));
    }
    if text.contains("--inspect") || text.contains("--require") || text.contains("-r ") || text.contains("--import") {
        return Some((
            Level::Warning,
            "全局预加载脚本或调试端口会作用到本机每一个 node、npm 和基于 Node 的 AI 工具进程，极易造成端口冲突或崩溃"
                .into(),
        ));
    }
    // `--max-old-space-size` 这类无害开关不必打扰用户。
    None
}

#[cfg(windows)]
fn check_win_cmd_autorun(win: &WinDiagInput, r: &mut Report) {
    for ar in &win.env.autoruns {
        let text = ar.raw.text.trim();
        if text.is_empty() {
            continue;
        }
        let hive = match ar.scope {
            Scope::System => "HKLM",
            Scope::User => "HKCU",
        };
        if ar.target_exists == Some(false) {
            let title = format!(
                "一打开 cmd 或跑 npm 脚本就报“系统找不到指定的路径”：{} cmd AutoRun 指向的脚本已被删除",
                ar.scope.label()
            );
            let detail = vec![
                format!(r"注册表位置：{hive}\Software\Microsoft\Command Processor\AutoRun"),
                format!("残留内容：{text}"),
                "非交互的 cmd /c（许多构建脚本和工具底层都会调用它）每次启动也会执行这段失效命令".into(),
            ];
            let advice = format!(
                r"先导出 {hive}\Software\Microsoft\Command Processor 备份，再删除或修正其中失效的 AutoRun 键值（临时跳过可运行 cmd /d）"
            );
            r.add(VarCode::CmdAutorunBroken.as_str(), Level::Warning, title, detail, Fix::Advice(advice));
        } else {
            let activates_env = text.to_ascii_lowercase().contains("conda")
                || text.to_ascii_lowercase().contains("activate")
                || text.to_ascii_lowercase().contains("vsdevcmd")
                || text.to_ascii_lowercase().contains("vcvars");
            let level = if activates_env { Level::Warning } else { Level::Info };
            let title = format!(
                "每次打开 cmd（含后台 cmd /c）都会自动执行 {} AutoRun，可能强制进环境或改变命令版本",
                ar.scope.label()
            );
            let detail = vec![
                format!(r"注册表位置：{hive}\Software\Microsoft\Command Processor\AutoRun"),
                format!("当前内容：{text}"),
            ];
            let advice = format!(
                r"若不想每次启动 cmd 都自动运行该钩子，可先备份注册表后清理 {hive}\Software\Microsoft\Command Processor\AutoRun（单次跳过可用 cmd /d）"
            );
            // 没坏，只是每次都会运行：单独一个代号，失效的才是 WIN_CMD_AUTORUN_DEAD。
            r.add("WIN_CMD_AUTORUN", level, title, detail, Fix::Advice(advice));
        }
    }
}

#[cfg(windows)]
fn check_win_powershell_policy(ctx: &Ctx, facts: &Facts, win: &WinDiagInput, r: &mut Report) {
    let policy_errs: Vec<String> = facts
        .probes
        .ok
        .iter()
        .flat_map(|p| &p.errors)
        .filter(|e| is_ps_execution_policy_err(e))
        .map(|e| e.chars().take(160).collect())
        .collect();

    let (policy_name, scope_name) = win.ps_policy.as_ref().map_or(("", ""), |(p, s)| (p.as_str(), *s));
    let is_restricted = policy_name.eq_ignore_ascii_case("Restricted");
    let is_allsigned = policy_name.eq_ignore_ascii_case("AllSigned");
    let blocks_local_scripts = is_restricted || is_allsigned;
    let locked_by_gpo = matches!(scope_name, "MachinePolicy" | "UserPolicy");

    if !policy_errs.is_empty() || (blocks_local_scripts && !win.ps_profiles.is_empty()) {
        let shown_policy = if policy_name.is_empty() { "Restricted / AllSigned" } else { policy_name };
        let title =
            format!("打开 PowerShell 会红字报错、配置文件不生效：执行策略为 {shown_policy}，阻止运行 $PROFILE 脚本");
        let mut detail: Vec<String> = win.ps_profiles.iter().map(|p| format!("受阻配置：{}", ctx.show(p))).collect();
        detail.extend(policy_errs.into_iter().take(3));
        detail.push(
            "conda init、fnm、jabba 等写进 $PROFILE 的初始化代码会被整段拦下，导致交互式 PowerShell 找不到它们管理的版本"
                .into(),
        );
        let advice = if locked_by_gpo {
            "当前执行策略由组策略锁定，是管理员定的，不要设法绕过；把需要的工具目录加进用户环境变量 Path，就不必依赖 $PROFILE".into()
        } else {
            "若确认本机 $PROFILE 脚本安全，可在 PowerShell 中为当前用户放开本地脚本执行：Set-ExecutionPolicy -Scope CurrentUser RemoteSigned（无需管理员权限）".into()
        };
        r.add("WIN_PS_EXECUTION_POLICY", Level::Warning, title, detail, Fix::Advice(advice));
    }

    if blocks_local_scripts && !win.ps1_wrappers.is_empty() {
        let cmds: Vec<&str> = win.ps1_wrappers.iter().map(|(c, _)| c.as_str()).collect();
        let title = format!(
            "在 PowerShell 中运行 {} 会报“在此系统上禁止运行脚本”：执行策略 {policy_name} 拦截了 .ps1 包装脚本",
            cmds.join("、")
        );
        let mut detail: Vec<String> =
            win.ps1_wrappers.iter().take(5).map(|(c, p)| format!("{c} → {}", ctx.show(p))).collect();
        detail.push(
            "同一目录下同时有 npm.cmd 和 npm.ps1（无 npm.exe）时，cmd 与部分 AI 代理调的是 npm.cmd（正常），而 PowerShell 优先命中 npm.ps1 被执行策略拦下"
                .into(),
        );
        let advice = if locked_by_gpo {
            "组策略锁定执行策略时，在 PowerShell 中请显式带上 .cmd 后缀调用（如 npm.cmd install、npx.cmd ...）".into()
        } else {
            "在 PowerShell 中可显式调用 npm.cmd，或由你决定是否将当前用户执行策略设为允许本地脚本：Set-ExecutionPolicy -Scope CurrentUser RemoteSigned".into()
        };
        r.add("WIN_NPM_PS1_BLOCKED", Level::Warning, title, detail, Fix::Advice(advice));
    }
}

/// 当无法读取注册表时的兜底环境变量检查（仅依赖 `facts`）。
#[cfg(windows)]
fn win_fallback_variables(ctx: &Ctx, facts: &Facts, r: &mut Report) {
    let empty = WinDiagInput { fixed_drives: local_fixed_letters(), ..WinDiagInput::default() };
    check_win_java(ctx, facts, &empty, &vars::analyze(&empty.env), r);
    check_win_runtime_vars(ctx, facts, &empty, r);
    check_win_powershell_policy(ctx, facts, &empty, r);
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
        #[cfg(unix)]
        let advice = "在项目目录里运行 codamend install 会按声明补齐；没补齐时用默认版本运行，并提醒一次".into();
        #[cfg(windows)]
        let advice =
            "按上面声明的版本补装对应运行时，或在项目里改用本机已有的兼容版本（运行 codamend 查看本机已有版本）".into();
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
            .filter(|i| {
                i.runtime == rt
                    && (i.owner.kind == OwnerKind::Manager
                        || (cfg!(windows)
                            && i.owner.kind == OwnerKind::System
                            && matches!(i.owner.name.as_str(), "官方安装包" | "Microsoft Store")))
            })
            .map(|i| i.owner.name.as_str())
            .filter(|n| !matches!(*n, "Go 自动下载" | "golang.org/dl" | "Gradle" | "IntelliJ IDEA"))
            .collect();
        if names.len() > 1 && !facts.attached {
            let list = names.iter().copied().collect::<Vec<_>>().join("、");
            #[cfg(unix)]
            let (detail, fix) = (vec!["谁在启动脚本里排得靠后谁说了算，换个入口结果就变".into()], Fix::Rescue);
            #[cfg(windows)]
            let (detail, fix) = (
                vec![
                    "系统 Path 永远排在用户 Path 前面，而 PowerShell $PROFILE 又只对加载配置的终端生效，两边互不知情极易用错版本"
                        .into(),
                ],
                Fix::Advice(
                    "在环境变量 Path 与 $PROFILE 中明确把要默认用的那一家排在前面，并运行 codamend agents 把本机真实位置告诉 AI 避免重复安装"
                        .into(),
                ),
            );
            r.add("MANAGER_CONFLICT", Level::Warning, format!("{} 同时由 {list} 管理", rt.label()), detail, fix);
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
        #[cfg(unix)]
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
        #[cfg(windows)]
        let fix = match v.successor(&facts.scan.installs) {
            Some(succ) if !venv::carries(&v.root) && !venv::is_rigged(&v.root) => {
                detail.push(format!(
                    "本机已有同小版本的 Python {}（{}）可用来接回或重建",
                    succ.version,
                    ctx.show(&succ.root)
                ));
                Fix::Advice(format!(
                    "可在项目目录里运行 codamend 查看重建并补齐依赖的命令，或将 {}\\pyvenv.cfg 中的 home（及 Python 3.11+ 的 executable）改为 {}",
                    ctx.show(&v.root),
                    ctx.show(&succ.root)
                ))
            }
            _ => {
                if venv::carries(&v.root) {
                    detail.push("环境内自带独立解释器 DLL，无法直接改指向别的 Python".into());
                } else {
                    detail.push(format!("本机目前没有可用的 Python {minor} 来原地接回"));
                }
                Fix::Advice("在用它的项目目录里运行 codamend，按给出的命令将旧虚拟环境改名挪开后重建".into())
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
        #[cfg(unix)]
        let soon_fix = Fix::Rescue;
        #[cfg(windows)]
        let soon_fix = Fix::Advice("修复或重建上述失效的虚拟环境，或用原来的工具（pipx、uv tool）重装这些命令".into());
        r.add("COMMAND_BROKEN", Level::Warning, title, soon.iter().map(line).collect(), soon_fix);
    }
    if !lost.is_empty() {
        let title = format!("{} 个命令的解释器已不存在", lost.len());
        let advice = Fix::Advice("用原来的方式重装这些工具（pipx、uv tool、npm -g）".into());
        r.add("COMMAND_BROKEN", Level::Warning, title, lost.iter().map(line).collect(), advice);
    }
    if !facts.dangling.is_empty() {
        let lines = facts.dangling.iter().map(|(l, t)| format!("{} → {}", ctx.show(l), t.display())).collect();
        let title = format!("{} 个命令是断掉的链接", facts.dangling.len());
        #[cfg(unix)]
        let link_fix = Fix::Rescue;
        #[cfg(windows)]
        let link_fix = Fix::Advice("确认目标已卸载后，手动删除这些失效的链接文件".into());
        r.add("DANGLING_LINK", Level::Info, title, lines, link_fix);
    }
}

fn resolved_in(interpreter: &Path, venv: &Path) -> bool {
    interpreter.starts_with(venv)
        || interpreter
            .parent()
            .and_then(canon_existing)
            .is_some_and(|p| canon_existing(venv).is_some_and(|v| p.starts_with(v)))
}

/// Debian 系记录着系统 Python 应有的版本；被人改指后 apt 等系统工具会直接坏掉。
/// 返回 (现在指向, 应该指向)。
pub fn relinked_system_python() -> Option<(PathBuf, PathBuf)> {
    #[cfg(windows)]
    {
        None
    }
    #[cfg(unix)]
    {
        let text = fs::read_to_string("/usr/share/python3/debian_defaults").ok()?;
        let want = PathBuf::from(
            text.lines().find_map(|l| l.trim().strip_prefix("default-version"))?.split('=').nth(1)?.trim(),
        );
        let now = fs::read_link("/usr/bin/python3").ok()?;
        let same =
            fs::canonicalize("/usr/bin/python3").ok() == fs::canonicalize(Path::new("/usr/bin").join(&want)).ok();
        (!same && Path::new("/usr/bin").join(&want).exists()).then_some((now, want))
    }
}

#[cfg(unix)]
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
#[cfg(unix)]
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
            #[cfg(unix)]
            {
                format!("它是系统软件包，用包管理器重装或升级，不要自己删文件。也可以另装一份：codamend install {id}")
            }
            #[cfg(windows)]
            {
                let _ = id;
                format!("它由 {name} 安装，请在系统“已安装的应用”中修复或卸载，切勿直接手动删共享目录")
            }
        }
        (_, OwnerKind::Manager | OwnerKind::Managed) => format!("它来自 {name}，用原来的方式重装或卸载"),
        (_, OwnerKind::Bundled) => "它是某个应用自带的，重装那个应用".into(),
        (_, OwnerKind::Other) => format!("它属于{name}，请对方处理"),
        (_, OwnerKind::Stub) => "它是系统应用商店的占位别名，切勿删掉所在的 WindowsApps 目录（winget 也在里面）".into(),
        _ if i.exclusive() => "确认无用后删除该目录".into(),
        _ => "确认无用后只删这一个文件，所在的目录里还有别的东西".into(),
    })
}

/// Windows 下结合 `clean::Used`、Scoop 多版本安全约束与 `exclusive()` 给出不伤机器的处置建议。
#[cfg(windows)]
fn win_safe_disposal(i: &Install, all: &[Install], used: &clean::Used) -> Fix {
    if i.owner.kind == OwnerKind::Stub || is_windows_apps_dir_str(&i.root.display().to_string()) {
        return Fix::Advice("它是系统应用商店占位别名，切勿删掉所在的 WindowsApps 目录（winget 也在里面）".into());
    }
    let users = used.all(i);
    if !users.is_empty() || used.was(i) {
        let who = if users.is_empty() { "默认配置".to_owned() } else { shorten(users.to_vec(), 3).join("、") };
        return Fix::Advice(format!("它目前仍被 {who} 引用，请先原地重新安装修复或改用别的版本，暂不要直接卸载"));
    }
    if let Some(first_blind) = used.blind.first() {
        return Fix::Advice(format!(
            "看不到 {first_blind} 用的是哪个版本，无法排除它仍在使用；如需修复请用原来的方式覆盖重装"
        ));
    }
    // Scoop 同一 `apps\<pkg>` 下多版本并存时，`scoop uninstall <pkg>` 会连同其他正常版本一起删光。
    if i.owner.name == "Scoop" && has_scoop_sibling(i, all) {
        return Fix::Advice(
            "Scoop 同一应用目录下还有其他版本并存，运行 scoop uninstall 会把所有历史版本一并删掉，请保留正常版本"
                .into(),
        );
    }
    match i.uninstaller(all) {
        Some(cmd) => Fix::Advice(format!(
            "还要用就重新安装；确认没有计划任务、系统服务或快捷方式依赖它后，再用原工具卸载：{cmd}"
        )),
        None => disposal(i, all),
    }
}

#[cfg(windows)]
fn has_scoop_sibling(i: &Install, all: &[Install]) -> bool {
    let Some(app_dir) = i.root.parent() else { return false };
    let norm_parent = vars::normalize_win_path(&app_dir.display().to_string());
    if !norm_parent.contains(r"\scoop\apps\") {
        return false;
    }
    all.iter().any(|other| {
        !same_exe_path(&other.root, &i.root)
            && other.root.parent().is_some_and(|p| vars::normalize_win_path(&p.display().to_string()) == norm_parent)
    })
}

#[cfg(windows)]
fn normalize_arch(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "x86_64" | "x64" | "amd64" => Some("x86_64"),
        "aarch64" | "arm64" => Some("aarch64"),
        "x86" | "i386" | "i686" | "ia32" | "win32" => Some("x86"),
        _ => None,
    }
}

fn installs(ctx: &Ctx, facts: &Facts, r: &mut Report) {
    let doubts = if facts.attached { ctx.doubts(&facts.scan.installs) } else { Vec::new() };
    if !doubts.is_empty() {
        let title = format!("登记过的 {} 份运行时在别的项目里，多半是跟着仓库来的", doubts.len());
        let row = |i: &&Install| format!("{} {}  {}", i.runtime.label(), i.version, ctx.show(&i.root));
        let why = "旧版只看路径像不像，把它们当成了版本管理器装的。它们是什么程序由那个仓库说了算，不该拿来到处用";
        let detail = doubts.iter().map(row).chain([why.to_owned()]).collect();
        #[cfg(unix)]
        let doubt_fix = Fix::Rescue;
        #[cfg(windows)]
        let doubt_fix = Fix::Advice("不要把克隆仓库内的运行时当作全局工具使用，请改用正式安装的运行时".into());
        r.add("REGISTERED_IN_PROJECT", Level::Warning, title, detail, doubt_fix);
    }

    #[cfg(windows)]
    let host_arch = normalize_arch(std::env::consts::ARCH);
    #[cfg(windows)]
    let needs_used = facts.scan.installs.iter().any(|i| {
        matches!(i.health, Health::Broken { .. })
            || (i.owner.adoptable()
                && i.arch.as_deref().and_then(normalize_arch).zip(host_arch).is_some_and(|(a, h)| a != h))
    });
    #[cfg(windows)]
    let used = needs_used.then(|| clean::Used::gather(ctx, facts));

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
            #[cfg(unix)]
            let fix = disposal(i, &facts.scan.installs);
            #[cfg(windows)]
            let fix = match used.as_ref() {
                Some(u) => win_safe_disposal(i, &facts.scan.installs, u),
                None => disposal(i, &facts.scan.installs),
            };
            r.add("INSTALL_BROKEN", Level::Warning, title, detail, fix);
        }
    }

    // Windows 架构不匹配检测（如 64 位 x86_64 Windows 误装 32 位 x86 运行时，或 ARM64 机器跑转译架构）。
    #[cfg(windows)]
    if let (Some(host), Some(used_ref)) = (host_arch, used.as_ref()) {
        for i in facts.scan.installs.iter().filter(|i| i.owner.adoptable() && i.health.usable()) {
            let Some(inst_arch) = i.arch.as_deref().and_then(normalize_arch) else { continue };
            if inst_arch == host {
                continue;
            }
            let active = facts.hits.iter().any(|h| {
                h.get(&i.runtime).and_then(|hit| hit.exe.as_ref()).is_some_and(|exe| same_exe_path(exe, &i.exe))
            });
            let level = if active { Level::Warning } else { Level::Info };
            let place = if i.exclusive() { &i.root } else { &i.exe };
            let title = format!(
                "{} {} 是 {inst_arch} 架构，与本机 {host} 系统不匹配（{}）",
                i.runtime.label(),
                i.version,
                ctx.show(place)
            );
            let why = if inst_arch == "x86" {
                "32 位运行时单进程内存受限，且许多带原生扩展的包（如科学计算库）不再提供 32 位预编译包，装包时容易退回源码编译报错"
            } else {
                "转译架构运行时性能较低，且编译或加载原生二进制扩展模块时容易与本机架构冲突"
            };
            let mut detail = vec![why.into()];
            let inside = if i.exclusive() { clean::packages(i) } else { BTreeSet::new() };
            if !inside.is_empty() {
                let shown = shorten(inside.into_iter().collect(), 6).join("、");
                detail.push(format!("里面已装有包：{shown}"));
            }
            let advice = match win_safe_disposal(i, &facts.scan.installs, used_ref) {
                Fix::Advice(text) => Fix::Advice(format!("建议换装 {host} 原生架构版本。{text}")),
                other => other,
            };
            r.add("WIN_ARCH_MISMATCH", level, title, detail, advice);
        }
    }

    let main = facts.hits.first().and_then(|h| h.get(&Runtime::Python)).and_then(|h| h.exe.as_ref());
    if let Some(i) = main.and_then(|exe| {
        facts.scan.installs.iter().find(|i| {
            #[cfg(unix)]
            {
                i.exe == *exe
            }
            #[cfg(windows)]
            {
                same_exe_path(&i.exe, exe)
            }
        })
    }) && let Health::Ok { notes } = &i.health
        && !notes.is_empty()
    {
        let missing: Vec<&str> = notes.iter().map(|n| scan::note_text(n)).collect();
        #[cfg(unix)]
        let fix = if i.owner.kind == OwnerKind::System && i.owner.name == "apt" {
            // 代理执行时没有终端，不带 -y 会停在确认那一步，什么也没装就退出。
            Fix::Command(format!("{}apt-get install -y python3-pip python3-venv", sys::sudo()))
        } else {
            let how = "可以另装一份完整的：codamend install python && codamend use python";
            Fix::Advice(format!("{how}。默认版本会变成最新的；不想变就用系统的包管理器补上缺的部分"))
        };
        #[cfg(windows)]
        let fix = Fix::Advice(
            "如果是无 pip 的精简安装（如 uv 或嵌入式包），可运行 python -m ensurepip --upgrade 补齐 pip，或换装官方完整版 Python"
                .into(),
        );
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

#[cfg(all(test, windows))]
mod win_tests {
    use super::*;
    use crate::{model::Owner, probe::ShellKind, walk::Stats};

    fn builtin() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("SystemRoot".into(), r"C:\Windows".into()),
            ("windir".into(), r"C:\Windows".into()),
            ("SystemDrive".into(), "C:".into()),
            ("ProgramFiles".into(), r"C:\Program Files".into()),
            ("USERPROFILE".into(), r"C:\Users\张三".into()),
            ("APPDATA".into(), r"C:\Users\张三\AppData\Roaming".into()),
            ("LOCALAPPDATA".into(), r"C:\Users\张三\AppData\Local".into()),
        ])
    }

    fn ok_dir(cmds: &[&str]) -> DirInfo {
        DirInfo { exists: true, commands: cmds.iter().map(|s| (*s).to_owned()).collect(), ..DirInfo::default() }
    }

    fn base_dirs() -> BTreeMap<String, DirInfo> {
        BTreeMap::from([
            (r"C:\Windows\system32".into(), ok_dir(&["cmd", "ping", "where"])),
            (r"C:\Windows".into(), ok_dir(&["explorer"])),
            (r"C:\Windows\System32\Wbem".into(), ok_dir(&[])),
            (r"C:\Windows\System32\WindowsPowerShell\v1.0".into(), ok_dir(&["powershell"])),
        ])
    }

    /// 测试只读临时目录所在的盘和 C 盘。
    fn test_fixed() -> Vec<char> {
        let temp = std::env::temp_dir();
        let first = temp.to_str().and_then(|s| s.chars().next()).map(|c| c.to_ascii_uppercase());
        ['C'].into_iter().chain(first).collect()
    }

    const STD_SYS_PATH: &str =
        r"%SystemRoot%\system32;%SystemRoot%;%SystemRoot%\System32\Wbem;%SYSTEMROOT%\System32\WindowsPowerShell\v1.0\";

    fn empty_facts() -> Facts {
        let probe = Probe {
            scene: Scene::Agent,
            shell: ShellKind::PowerShell,
            via: None,
            env: BTreeMap::new(),
            path: Vec::new(),
            shadows: Vec::new(),
            errors: Vec::new(),
            elapsed: Duration::ZERO,
        };
        Facts {
            scan: Scan {
                installs: Vec::new(),
                venvs: Vec::new(),
                projects: Vec::new(),
                modules: Vec::new(),
                links: Vec::new(),
                odd: 0,
                stats: Stats::default(),
                elapsed: Duration::ZERO,
            },
            probes: Probes { ok: vec![probe], blind: Vec::new() },
            tables: vec![Table::new()],
            hits: vec![BTreeMap::new()],
            rcs: Vec::new(),
            venvs: Vec::new(),
            dangling: Vec::new(),
            orphans: Vec::new(),
            bins: Vec::new(),
            attached: false,
            unsaved: None,
        }
    }

    /// 校验第一步红线：所有 Windows 环境变量与注册表诊断均使用 `Fix::Advice`，绝不给出 `setx`、`rescue --apply` 或删 `WindowsApps`。
    fn assert_step1_fix_redlines(findings: &[Finding]) {
        for f in findings {
            match &f.fix {
                Fix::Rescue => panic!("Windows 第一步不应产出未开放的 Fix::Rescue：{f:?}"),
                Fix::Command(cmd) => {
                    let low = cmd.to_ascii_lowercase();
                    assert!(!low.contains("setx"), "严禁执行 setx：{cmd}");
                    assert!(!low.contains("rescue --apply"), "严禁直接执行 rescue --apply：{cmd}");
                    assert!(!low.contains("windowsapps"), "严禁动 WindowsApps：{cmd}");
                }
                Fix::Advice(text) => {
                    assert!(!text.contains("rescue --apply"), "建议里不写直接加 --apply：{text}");
                }
            }
        }
    }

    #[test]
    fn diagnoses_missing_system32_and_all_three_reg_sz_scenarios() {
        let home = sys::temp_dir("doc-regsz");
        let ctx = Ctx::at(&home);
        let facts = empty_facts();

        // 场景 A：用户 Path 为 REG_SZ 但暂未含 `%`（本机真实情况）→ 低级别 Info 隐患说明原因；
        // 系统 Path 为 REG_EXPAND_SZ，但误写了 `%ProgramFiles%` 与 `%USERPROFILE%` → Warning 未展开告警。
        let mut dirs = base_dirs();
        dirs.insert(r"C:\Tools\bin".into(), ok_dir(&["node"]));
        let win_a = WinDiagInput {
            env: EnvInput {
                system: BTreeMap::from([
                    (
                        "Path".into(),
                        RegValue::expand_sz(format!(r"{STD_SYS_PATH};%ProgramFiles%\nodejs;%USERPROFILE%\.cargo\bin")),
                    ),
                    ("PATHEXT".into(), RegValue::sz(DEFAULT_PATHEXT)),
                ]),
                user: BTreeMap::from([("Path".into(), RegValue::sz(r"C:\Tools\bin"))]),
                builtin: builtin(),
                dirs: dirs.clone(),
                autoruns: Vec::new(),
            },
            fixed_drives: test_fixed(),
            ..WinDiagInput::default()
        };
        let findings_a = diagnose_with_win(&ctx, &facts, Some(&win_a));
        assert_step1_fix_redlines(&findings_a);
        let reg_sz_a: Vec<&Finding> = findings_a.iter().filter(|f| f.code == "WIN_PATH_REG_SZ").collect();
        assert!(reg_sz_a.iter().any(|f| f.level == Level::Info && f.title.contains("用户 Path")), "{reg_sz_a:?}");
        assert!(
            reg_sz_a.iter().any(|f| {
                f.level == Level::Warning && f.title.contains("%ProgramFiles%") && f.title.contains("%USERPROFILE%")
            }),
            "应检出 HKLM 系统 Path 中不会展开的 %ProgramFiles% 与 %USERPROFILE%：{reg_sz_a:?}"
        );

        // 场景 B：系统 Path 被写成 REG_SZ 且含 `%SystemRoot%` → 同时触发 WIN_PATH_NO_SYSTEM32 与升级告警的 WIN_PATH_REG_SZ。
        let win_b = WinDiagInput {
            env: EnvInput {
                system: BTreeMap::from([("Path".into(), RegValue::sz(STD_SYS_PATH))]),
                user: BTreeMap::new(),
                builtin: builtin(),
                dirs,
                autoruns: Vec::new(),
            },
            fixed_drives: test_fixed(),
            ..WinDiagInput::default()
        };
        let findings_b = diagnose_with_win(&ctx, &facts, Some(&win_b));
        assert_step1_fix_redlines(&findings_b);
        assert!(findings_b.iter().any(|f| f.code == "WIN_PATH_NO_SYSTEM32" && f.level == Level::Critical));
        assert!(findings_b.iter().any(|f| f.code == "WIN_PATH_REG_SZ" && f.level == Level::Critical));
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn diagnoses_setx_truncation_and_all_four_path_length_cliffs() {
        let home = sys::temp_dir("doc-len");
        let ctx = Ctx::at(&home);
        let facts = empty_facts();

        // 1) 1024 字符截断且末尾目录残缺不存在 -> WIN_PATH_SETX_TRUNCATED Critical
        let prefix = r"C:\Tools\alpha;";
        let broken_tail = format!(r"C:\Truncated\{}", "x".repeat(SETX_LIMIT - prefix.len() - r"C:\Truncated\".len()));
        let path_1024 = format!("{prefix}{broken_tail}");
        assert_eq!(path_1024.chars().count(), SETX_LIMIT);
        let mut dirs = base_dirs();
        dirs.insert(r"C:\Tools\alpha".into(), ok_dir(&[]));
        dirs.insert(broken_tail.clone(), DirInfo { exists: false, ..DirInfo::default() });
        let win_1024 = WinDiagInput {
            env: EnvInput {
                system: BTreeMap::from([("Path".into(), RegValue::expand_sz(STD_SYS_PATH))]),
                user: BTreeMap::from([("Path".into(), RegValue::sz(path_1024))]),
                builtin: builtin(),
                dirs: dirs.clone(),
                autoruns: Vec::new(),
            },
            fixed_drives: test_fixed(),
            ..WinDiagInput::default()
        };
        let out_1024 = diagnose_with_win(&ctx, &facts, Some(&win_1024));
        assert_step1_fix_redlines(&out_1024);
        assert!(out_1024.iter().any(|f| f.code == "WIN_PATH_SETX_TRUNCATED" && f.level == Level::Critical));

        // 2) > 2047 字符 -> WIN_PATH_TOO_LONG Warning（环境变量对话框无法保存）
        let path_2200 = format!(r"C:\{}", "a".repeat(2200));
        let win_2200 = WinDiagInput {
            env: EnvInput {
                system: BTreeMap::from([("Path".into(), RegValue::expand_sz(STD_SYS_PATH))]),
                user: BTreeMap::from([("Path".into(), RegValue::expand_sz(path_2200))]),
                builtin: builtin(),
                dirs: dirs.clone(),
                autoruns: Vec::new(),
            },
            fixed_drives: test_fixed(),
            ..WinDiagInput::default()
        };
        let out_2200 = diagnose_with_win(&ctx, &facts, Some(&win_2200));
        assert_step1_fix_redlines(&out_2200);
        assert!(
            out_2200
                .iter()
                .any(|f| { f.code == "WIN_PATH_TOO_LONG" && f.level == Level::Warning && f.title.contains("2047") })
        );

        // 3) >= 8192 字符 -> WIN_PATH_TOO_LONG Critical（cmd.exe 整条 PATH 置空归零！）
        let segs_8200: String =
            (0..120).map(|i| format!(r"C:\LongDir{i:03}\{}", "d".repeat(60))).collect::<Vec<_>>().join(";");
        assert!(segs_8200.len() >= 8192 && segs_8200.len() < 32600);
        let win_8200 = WinDiagInput {
            env: EnvInput {
                system: BTreeMap::from([("Path".into(), RegValue::expand_sz(STD_SYS_PATH))]),
                user: BTreeMap::from([("Path".into(), RegValue::expand_sz(segs_8200))]),
                builtin: builtin(),
                dirs: dirs.clone(),
                autoruns: Vec::new(),
            },
            fixed_drives: test_fixed(),
            ..WinDiagInput::default()
        };
        let out_8200 = diagnose_with_win(&ctx, &facts, Some(&win_8200));
        assert_step1_fix_redlines(&out_8200);
        assert!(
            out_8200.iter().any(|f| {
                f.code == "WIN_PATH_TOO_LONG"
                    && f.level == Level::Critical
                    && f.title.contains("cmd")
                    && f.title.contains("8192")
            }),
            "{out_8200:?}"
        );

        // 4) > 32600 字符 -> WIN_PATH_TOO_LONG Critical（ntdll.dll 0xC0000017 子进程崩溃！）
        let segs_32700: String =
            (0..460).map(|i| format!(r"C:\CrashDir{i:03}\{}", "e".repeat(60))).collect::<Vec<_>>().join(";");
        assert!(segs_32700.len() > LOADER_PATH_LIMIT);
        let win_32700 = WinDiagInput {
            env: EnvInput {
                system: BTreeMap::from([("Path".into(), RegValue::expand_sz(STD_SYS_PATH))]),
                user: BTreeMap::from([("Path".into(), RegValue::expand_sz(segs_32700))]),
                builtin: builtin(),
                dirs,
                autoruns: Vec::new(),
            },
            fixed_drives: test_fixed(),
            ..WinDiagInput::default()
        };
        let out_32700 = diagnose_with_win(&ctx, &facts, Some(&win_32700));
        assert_step1_fix_redlines(&out_32700);
        assert!(
            out_32700.iter().any(|f| {
                f.code == "WIN_PATH_TOO_LONG" && f.level == Level::Critical && f.title.contains("0xC0000017")
            }),
            "{out_32700:?}"
        );
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn diagnoses_windows_apps_store_stub_and_protects_winget_dir() {
        let home = sys::temp_dir("doc-stub");
        let ctx = Ctx::at(&home);
        let apps = r"C:\Users\张三\AppData\Local\Microsoft\WindowsApps";
        let py312 = r"C:\Users\张三\AppData\Local\Programs\Python\Python312";

        // 场景 1：WindowsApps 排在真 Python 前面抢先拦截 python
        let mut dirs = base_dirs();
        dirs.insert(
            apps.into(),
            DirInfo {
                exists: true,
                commands: vec!["python".into(), "python3".into(), "winget".into()],
                is_windows_apps: true,
                ..DirInfo::default()
            },
        );
        dirs.insert(py312.into(), ok_dir(&["python"]));
        let win_shadow = WinDiagInput {
            env: EnvInput {
                system: BTreeMap::from([("Path".into(), RegValue::expand_sz(STD_SYS_PATH))]),
                user: BTreeMap::from([("Path".into(), RegValue::expand_sz(format!("{apps};{py312}")))]),
                builtin: builtin(),
                dirs: dirs.clone(),
                autoruns: Vec::new(),
            },
            store_python_stubs: (true, true),
            fixed_drives: test_fixed(),
            ..WinDiagInput::default()
        };
        let out_shadow = diagnose_with_win(&ctx, &empty_facts(), Some(&win_shadow));
        assert_step1_fix_redlines(&out_shadow);
        let stub = out_shadow.iter().find(|f| f.code == "WIN_STORE_STUB").expect("应检出 WIN_STORE_STUB");
        let Fix::Advice(advice) = &stub.fix else { panic!("必须是 Fix::Advice") };
        assert!(advice.contains("WindowsApps") && advice.contains("winget") && advice.contains("切勿"), "{advice}");

        // 场景 2：真 Python 排在前面（python 正常），但官方 Python 无 python3.exe，敲 python3 仍落到 WindowsApps（本机真实现象）
        let win_py3 = WinDiagInput {
            env: EnvInput {
                system: BTreeMap::from([("Path".into(), RegValue::expand_sz(STD_SYS_PATH))]),
                user: BTreeMap::from([("Path".into(), RegValue::expand_sz(format!("{py312};{apps}")))]),
                builtin: builtin(),
                dirs,
                autoruns: Vec::new(),
            },
            store_python_stubs: (true, true),
            fixed_drives: test_fixed(),
            ..WinDiagInput::default()
        };
        let out_py3 = diagnose_with_win(&ctx, &empty_facts(), Some(&win_py3));
        assert_step1_fix_redlines(&out_py3);
        assert!(
            out_py3.iter().any(|f| f.code == "WIN_STORE_STUB" && f.title.contains("python3")),
            "真 Python 排前面时敲 python3 落到商店占位也应检出：{out_py3:?}"
        );
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn diagnoses_oracle_javapath_and_java21_vs_java8_home_split() {
        let home = sys::temp_dir("doc-java");
        let ctx = Ctx::at(&home);

        // 在临时目录构造真实 JDK 21 与 JDK 1.8 目录（含 release 文件），模拟本机 java=21 而 JAVA_HOME=1.8！
        let jdk21 = home.join("Microsoft").join("jdk-21");
        let jdk8 = home.join("Java").join("jdk1.8.0_202");
        let javapath = r"C:\Program Files\Common Files\Oracle\Java\javapath";
        let inst21 = Install::sample(Runtime::Java, "21.0.5", &jdk21);
        let _inst8 = Install::sample(Runtime::Java, "1.8.0_202", &jdk8);
        fs::write(jdk8.join("release"), "JAVA_VERSION=\"1.8.0_202\"\r\n").unwrap();

        let mut facts = empty_facts();
        // 故意不把 inst8 放进 scan.installs，同时验证静态读取 `<JAVA_HOME>\release` 也能精准识出 1.8.0_202！
        facts.scan.installs.push(inst21.clone());
        facts.hits[0].insert(
            Runtime::Java,
            Hit {
                path: PathBuf::from(javapath).join("java.exe"),
                exe: Some(inst21.exe.clone()),
                version: Some(inst21.version.clone()),
                venv: None,
            },
        );

        let mut dirs = base_dirs();
        dirs.insert(
            javapath.into(),
            DirInfo { exists: true, commands: vec!["java".into()], is_oracle_javapath: true, ..DirInfo::default() },
        );
        dirs.insert(jdk8.join("bin").display().to_string(), ok_dir(&["java", "javac"]));
        dirs.insert(jdk8.display().to_string(), ok_dir(&[]));

        let win = WinDiagInput {
            env: EnvInput {
                system: BTreeMap::from([
                    (
                        "Path".into(),
                        RegValue::expand_sz(format!("{javapath};{STD_SYS_PATH};{}", jdk8.join("bin").display())),
                    ),
                    ("JAVA_HOME".into(), RegValue::sz(jdk8.display().to_string())),
                ]),
                user: BTreeMap::new(),
                builtin: builtin(),
                dirs,
                autoruns: Vec::new(),
            },
            fixed_drives: test_fixed(),
            ..WinDiagInput::default()
        };

        let findings = diagnose_with_win(&ctx, &facts, Some(&win));
        assert_step1_fix_redlines(&findings);
        assert!(findings.iter().any(|f| f.code == "WIN_ORACLE_JAVAPATH"), "{findings:?}");
        let split =
            findings.iter().find(|f| f.code == "JAVA_HOME_SPLIT").expect("应精准诊断出 java 21 与 JAVA_HOME 1.8 分裂");
        assert!(split.title.contains("21.0.5") && split.title.contains("8.0.202"), "{}", split.title);
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn diagnoses_broken_autorun_powershell_policy_npm_ps1_pathext_and_messy_path() {
        let home = sys::temp_dir("doc-shell");
        let ctx = Ctx::at(&home);

        // 验证 check_autorun_target_exists 对真实存在与已删除钩子脚本的判断
        let live_hook = home.join("hook.bat");
        fs::write(&live_hook, "@echo off\r\n").unwrap();
        let vars_map = BTreeMap::from([("TEST_HOME".to_owned(), home.display().to_string())]);
        assert_eq!(
            check_autorun_target_exists(
                r#"if exist "%TEST_HOME%\hook.bat" call "%TEST_HOME%\hook.bat""#,
                &vars_map,
                &test_fixed()
            ),
            Some(true)
        );
        assert_eq!(
            check_autorun_target_exists(
                r#"if exist "%TEST_HOME%\gone_conda_hook.bat" call "%TEST_HOME%\gone_conda_hook.bat""#,
                &vars_map,
                &test_fixed()
            ),
            Some(false)
        );

        // 真实构造含 npm.cmd + npm.ps1（无 npm.exe）的目录，验证 find_ps1_wrappers_on_path
        let node_dir = home.join("nodejs");
        fs::create_dir_all(&node_dir).unwrap();
        fs::write(node_dir.join("npm.cmd"), "@echo off\r\n").unwrap();
        fs::write(node_dir.join("npm.ps1"), "Write-Host npm\r\n").unwrap();
        let wrappers = find_ps1_wrappers_on_path(&[node_dir.display().to_string()]);
        assert_eq!(wrappers, vec![("npm".to_owned(), node_dir.join("npm.ps1"))]);

        let profile_path = home.join(r"Documents\WindowsPowerShell\Microsoft.PowerShell_profile.ps1");
        fs::create_dir_all(profile_path.parent().unwrap()).unwrap();
        fs::write(&profile_path, "fnm env | Out-String | Invoke-Expression\r\n").unwrap();

        let mut dirs = base_dirs();
        dirs.insert(node_dir.display().to_string(), ok_dir(&["node", "npm"]));
        dirs.insert(r"C:\Deleted\OldSdk".into(), DirInfo { exists: false, ..DirInfo::default() });
        dirs.insert(
            r"Z:\TeamShare\bin".into(),
            DirInfo { exists: false, unreachable_drive: true, ..DirInfo::default() },
        );

        let win = WinDiagInput {
            env: EnvInput {
                system: BTreeMap::from([
                    (
                        "Path".into(),
                        RegValue::expand_sz(format!(
                            r#"{STD_SYS_PATH};"{}";C:\Deleted\OldSdk;Z:\TeamShare\bin"#,
                            node_dir.display()
                        )),
                    ),
                    ("PATHEXT".into(), RegValue::sz(DEFAULT_PATHEXT)),
                ]),
                user: BTreeMap::from([
                    // 用户级重复目录 + 相对路径
                    ("Path".into(), RegValue::expand_sz(format!(r"{};.\vendor\bin", node_dir.display()))),
                    // 用户级 PATHEXT=.PY 直接覆盖而非拼接系统 PATHEXT！
                    ("PATHEXT".into(), RegValue::sz(".PY")),
                ]),
                builtin: builtin(),
                dirs,
                autoruns: vec![AutoRunInput {
                    scope: Scope::User,
                    raw: RegValue::sz(r#"call "C:\Miniconda3\condabin\conda_hook.bat""#),
                    target_exists: Some(false),
                }],
            },
            store_python_stubs: (false, false),
            ps_policy: Some(("Restricted".into(), "系统默认")),
            ps_profiles: existing_ps5_profiles(&home, None),
            ps1_wrappers: wrappers,
            fixed_drives: test_fixed(),
        };

        let findings = diagnose_with_win(&ctx, &empty_facts(), Some(&win));
        assert_step1_fix_redlines(&findings);
        let codes: BTreeSet<&str> = findings.iter().map(|f| f.code.as_str()).collect();
        assert!(codes.contains("WIN_CMD_AUTORUN_DEAD"), "{codes:?}");
        assert!(!codes.contains("WIN_CMD_AUTORUN"), "失效的 AutoRun 不应再报成正常钩子：{codes:?}");
        assert!(codes.contains("WIN_PS_EXECUTION_POLICY"), "{codes:?}");
        assert!(codes.contains("WIN_NPM_PS1_BLOCKED"), "{codes:?}");
        assert!(codes.contains("WIN_PATHEXT_BROKEN"), "{codes:?}");
        assert!(codes.contains("WIN_PATH_MESSY"), "{codes:?}");

        let messy = findings.iter().find(|f| f.code == "WIN_PATH_MESSY").unwrap();
        assert!(
            !messy.detail.iter().any(|d| d.contains("TeamShare")),
            "断开的网络盘绝不能当成已删除目录告警：{:?}",
            messy.detail
        );
        let pathext = findings.iter().find(|f| f.code == "WIN_PATHEXT_BROKEN").unwrap();
        assert_eq!(pathext.level, Level::Critical);
        assert!(pathext.title.contains("覆盖"));
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn diagnoses_dead_goroot_java_home_pythonhome_and_node_options() {
        let home = sys::temp_dir("doc-vars");
        let ctx = Ctx::at(&home);
        let mut dirs = base_dirs();
        dirs.insert(r"C:\Gone\Go".into(), DirInfo { exists: false, ..DirInfo::default() });

        // 1) GOROOT 指向不存在目录（退出码 2）、JAVA_HOME 带双引号（mvn.cmd 引号破裂）、PYTHONHOME 设置（No module named 'encodings'）、NODE_OPTIONS 含禁入 `--version`（退出码 9）
        let win = WinDiagInput {
            env: EnvInput {
                system: BTreeMap::from([
                    ("Path".into(), RegValue::expand_sz(STD_SYS_PATH)),
                    ("GOROOT".into(), RegValue::sz(r"C:\Gone\Go")),
                    ("JAVA_HOME".into(), RegValue::sz(r#""C:\Program Files\Java\jdk-21""#)),
                ]),
                user: BTreeMap::from([
                    ("PYTHONHOME".into(), RegValue::sz(r"C:\Python27")),
                    ("NODE_OPTIONS".into(), RegValue::sz("--version")),
                ]),
                builtin: builtin(),
                dirs: dirs.clone(),
                autoruns: Vec::new(),
            },
            fixed_drives: test_fixed(),
            ..WinDiagInput::default()
        };
        let findings = diagnose_with_win(&ctx, &empty_facts(), Some(&win));
        assert_step1_fix_redlines(&findings);
        let find = |code: &str| {
            findings.iter().find(|f| f.code == code).unwrap_or_else(|| panic!("缺少 {code}: {findings:?}"))
        };

        let goroot = find("GOROOT_SPLIT");
        assert_eq!(goroot.level, Level::Critical);
        assert!(goroot.title.contains("退出码 2"));

        let jhome = find("JAVA_HOME_DEAD");
        assert_eq!(jhome.level, Level::Critical);
        assert!(jhome.title.contains("双引号"));

        let pyhome = find("PYTHONHOME");
        assert_eq!(pyhome.level, Level::Critical);
        assert!(pyhome.title.contains("encodings"));

        let nopts = find("NODE_OPTIONS");
        assert_eq!(nopts.level, Level::Critical);
        assert!(nopts.title.contains("退出码 9"));

        // 2) JAVA_HOME 误指到 `\bin` 子目录
        let jdk_dir = home.join("jdk-21");
        let _inst = Install::sample(Runtime::Java, "21.0.5", &jdk_dir);
        let win_bin = WinDiagInput {
            env: EnvInput {
                system: BTreeMap::from([
                    ("Path".into(), RegValue::expand_sz(STD_SYS_PATH)),
                    ("JAVA_HOME".into(), RegValue::sz(jdk_dir.join("bin").display().to_string())),
                ]),
                user: BTreeMap::new(),
                builtin: builtin(),
                dirs,
                autoruns: Vec::new(),
            },
            fixed_drives: test_fixed(),
            ..WinDiagInput::default()
        };
        let out_bin = diagnose_with_win(&ctx, &empty_facts(), Some(&win_bin));
        assert_step1_fix_redlines(&out_bin);
        let jbin = out_bin.iter().find(|f| f.code == "JAVA_HOME_DEAD").expect("误指 bin 子目录应报 JAVA_HOME_DEAD");
        assert!(jbin.title.contains("bin 子目录"), "{}", jbin.title);
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn codes_follow_the_shared_interface_and_advice_never_bypasses_policy() {
        let home = sys::temp_dir("doc-codes");
        let ctx = Ctx::at(&home);
        let hook = home.join("vsdev.bat");
        fs::write(&hook, "@echo off\r\n").unwrap();
        let node_dir = home.join("nodejs");
        fs::create_dir_all(&node_dir).unwrap();
        fs::write(node_dir.join("npm.cmd"), "@echo off\r\n").unwrap();
        fs::write(node_dir.join("npm.ps1"), "Write-Host npm\r\n").unwrap();
        let win = WinDiagInput {
            env: EnvInput {
                system: BTreeMap::from([
                    ("Path".into(), RegValue::expand_sz(STD_SYS_PATH)),
                    ("PATHEXT".into(), RegValue::sz(DEFAULT_PATHEXT)),
                ]),
                // 无害的开关不报；合法的 REG_EXPAND_SZ `%PATHEXT%;.PY` 展开后包含完整系统后缀，也不误报。
                user: BTreeMap::from([
                    ("NODE_OPTIONS".into(), RegValue::sz("--max-old-space-size=4096")),
                    ("PATHEXT".into(), RegValue::expand_sz("%PATHEXT%;.PY")),
                ]),
                builtin: builtin(),
                dirs: base_dirs(),
                autoruns: vec![AutoRunInput {
                    scope: Scope::System,
                    raw: RegValue::sz(format!(r#"call "{}""#, hook.display())),
                    target_exists: check_autorun_target_exists(
                        &format!(r#"call "{}""#, hook.display()),
                        &BTreeMap::new(),
                        &test_fixed(),
                    ),
                }],
            },
            ps_policy: Some(("Restricted".into(), "MachinePolicy")),
            ps1_wrappers: find_ps1_wrappers_on_path(&[node_dir.display().to_string()]),
            fixed_drives: test_fixed(),
            ..WinDiagInput::default()
        };
        let findings = diagnose_with_win(&ctx, &empty_facts(), Some(&win));
        assert_step1_fix_redlines(&findings);
        let codes: BTreeSet<&str> = findings.iter().map(|f| f.code.as_str()).collect();
        assert!(codes.contains("WIN_CMD_AUTORUN") && !codes.contains("WIN_CMD_AUTORUN_DEAD"), "{codes:?}");
        assert!(!codes.contains("NODE_OPTIONS"), "无害的 NODE_OPTIONS 不应报：{codes:?}");
        assert!(
            !codes.contains("WIN_PATHEXT_BROKEN"),
            "合法的 REG_EXPAND_SZ %PATHEXT%;.PY 展开后齐全，不应误报：{codes:?}"
        );
        let blocked = findings.iter().find(|f| f.code == "WIN_NPM_PS1_BLOCKED").expect("应检出 npm.ps1 被拦");
        let Fix::Advice(advice) = &blocked.fix else { panic!("必须是 Fix::Advice") };
        assert!(!advice.to_ascii_lowercase().contains("bypass"), "组策略锁定时不能教人绕过：{advice}");
        assert!(findings.iter().all(|f| match &f.fix {
            Fix::Advice(a) | Fix::Command(a) => !a.to_ascii_lowercase().contains("executionpolicy bypass"),
            Fix::Rescue => true,
        }));

        // 修复建议里给出的代号与第 0 步接口一致，清单（agents.rs）才认得出来。
        for code in [
            VarCode::GorootDead,
            VarCode::JavaHomeDead,
            VarCode::PythonHomeSet,
            VarCode::NodeOptionsSet,
            VarCode::CmdAutorunBroken,
        ] {
            assert!(
                ["GOROOT_SPLIT", "JAVA_HOME_DEAD", "PYTHONHOME", "NODE_OPTIONS", "WIN_CMD_AUTORUN_DEAD"]
                    .contains(&code.as_str())
            );
        }

        // 网络盘、UNC、可移动盘上的路径不去读。
        let fixed = ['C'];
        assert!(is_local_fixed(r"C:\Tools", &fixed) && is_local_fixed(r"c:\tools", &fixed));
        assert!(!is_local_fixed(r"Z:\TeamShare\bin", &fixed));
        assert!(!is_local_fixed(r"\\server\share\bin", &fixed));
        assert_eq!(check_autorun_target_exists(r#"call "\\server\share\hook.bat""#, &BTreeMap::new(), &fixed), None);
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn cross_platform_scene_split_broken_venv_arch_mismatch_and_safe_uninstaller_work_on_windows() {
        let home = sys::temp_dir("doc-cross");
        let ctx = Ctx::at(&home);

        // 1) SCENE_SPLIT：AI 代理 (-NoProfile, Scene::Bare) 没 node，交互式 PowerShell ($PROFILE 激活 fnm) 是 22.11.0
        let fnm_node = Install::sample(
            Runtime::Node,
            "22.11.0",
            &home.join(r"AppData\Roaming\fnm\node-versions\v22.11.0\installation"),
        );
        let msi_node = Install::sample(Runtime::Node, "18.20.0", &home.join(r"ProgramFiles\nodejs"));
        let mut msi_node = msi_node;
        msi_node.owner = Owner { kind: OwnerKind::System, name: "官方安装包".into(), remove: None };

        // 2) WIN_ARCH_MISMATCH：64 位系统上的 32 位 x86 Python（闲置时给卸载命令，被引用时不给卸载命令！）
        let mut py_x86_idle = Install::sample(Runtime::Python, "3.11.9", &home.join(r"py-x86-idle"));
        fs::create_dir_all(py_x86_idle.root.join("Lib")).unwrap();
        py_x86_idle.arch = Some("x86".into());
        py_x86_idle.owner = Owner {
            kind: OwnerKind::Manager,
            name: "Python 安装管理器".into(),
            remove: Some("py uninstall --yes 3.11-32".into()),
        };

        let mut py_x86_busy = Install::sample(Runtime::Python, "3.10.11", &home.join(r"py-x86-busy"));
        fs::create_dir_all(py_x86_busy.root.join("Lib")).unwrap();
        py_x86_busy.arch = Some("x86".into());
        py_x86_busy.owner = Owner {
            kind: OwnerKind::Manager,
            name: "Python 安装管理器".into(),
            remove: Some("py uninstall --yes 3.10-32".into()),
        };

        // 3) Scoop 同应用多版本并存时，损坏的一份严禁建议 `scoop uninstall`（会把正常版本一并删光！）
        let scoop_good = Install::sample(Runtime::Go, "1.23.4", &home.join(r"scoop\apps\go\1.23.4"));
        let mut scoop_bad = Install::sample(Runtime::Go, "1.22.0", &home.join(r"scoop\apps\go\1.22.0"));
        fs::write(scoop_bad.root.join("VERSION"), "go1.22.0").unwrap();
        scoop_bad.owner =
            Owner { kind: OwnerKind::Manager, name: "Scoop".into(), remove: Some("scoop uninstall go".into()) };
        scoop_bad.health = Health::Broken { reason: "可执行文件损坏".into() };

        // 4) 损坏的 Windows 虚拟环境（`.venv\Scripts\python.exe` 依赖已删除的基础解释器）
        let venv_root = home.join(r"proj\.venv");
        fs::create_dir_all(venv_root.join(r"Scripts")).unwrap();
        fs::create_dir_all(venv_root.join(r"Lib\site-packages")).unwrap();
        fs::write(venv_root.join(r"Scripts\python.exe"), "").unwrap();
        fs::write(
            venv_root.join("pyvenv.cfg"),
            format!("home = {}\r\nversion = 3.12.6\r\n", home.join("deleted-py312").display()),
        )
        .unwrap();
        let inspected_venv = venv::inspect(&venv_root).expect("应识别出损坏的 Windows 虚拟环境");
        assert!(inspected_venv.damage.is_some());

        let probe_agent = Probe {
            scene: Scene::Bare,
            shell: ShellKind::PowerShell,
            via: None,
            env: BTreeMap::new(),
            path: Vec::new(),
            shadows: Vec::new(),
            errors: Vec::new(),
            elapsed: Duration::ZERO,
        };
        let probe_ps = Probe {
            scene: Scene::Terminal,
            shell: ShellKind::PowerShell,
            via: None,
            env: BTreeMap::new(),
            path: Vec::new(),
            shadows: Vec::new(),
            errors: Vec::new(),
            elapsed: Duration::ZERO,
        };

        let mut hits_agent = BTreeMap::new();
        hits_agent.insert(
            Runtime::Python,
            Hit {
                path: py_x86_busy.exe.clone(),
                exe: Some(py_x86_busy.exe.clone()),
                version: Some(py_x86_busy.version.clone()),
                venv: None,
            },
        );
        let mut hits_ps = hits_agent.clone();
        hits_ps.insert(
            Runtime::Node,
            Hit {
                path: fnm_node.exe.clone(),
                exe: Some(fnm_node.exe.clone()),
                version: Some(fnm_node.version.clone()),
                venv: None,
            },
        );

        let mut facts = empty_facts();
        facts.probes.ok = vec![probe_agent, probe_ps];
        facts.tables = vec![Table::new(), Table::new()];
        facts.hits = vec![hits_agent, hits_ps];
        facts.venvs = vec![inspected_venv];
        facts.scan.installs = vec![fnm_node, msi_node, py_x86_idle, py_x86_busy, scoop_good, scoop_bad];

        let mut win = WinDiagInput::default();
        win.env.system.insert("Path".into(), RegValue::expand_sz(STD_SYS_PATH));
        win.env.system.insert("PATHEXT".into(), RegValue::sz(DEFAULT_PATHEXT));
        win.env.builtin = builtin();
        win.env.dirs = base_dirs();

        let findings = diagnose_with_win(&ctx, &facts, Some(&win));
        assert_step1_fix_redlines(&findings);
        let codes: BTreeSet<&str> = findings.iter().map(|f| f.code.as_str()).collect();
        assert!(codes.contains("SCENE_SPLIT"), "应检出 $PROFILE 与 -NoProfile 的 SCENE_SPLIT：{codes:?}");
        assert!(codes.contains("MANAGER_CONFLICT"), "官方安装包与 fnm 共存应检出 MANAGER_CONFLICT：{codes:?}");
        assert!(codes.contains("VENV_BROKEN"), "应检出 Windows 损坏虚拟环境 VENV_BROKEN：{codes:?}");
        assert!(codes.contains("INSTALL_BROKEN"), "应检出损坏安装 INSTALL_BROKEN：{codes:?}");
        assert!(codes.contains("WIN_ARCH_MISMATCH"), "应检出 32 位运行时 WIN_ARCH_MISMATCH：{codes:?}");

        // 校验 VENV_BROKEN 修复建议不含 PS 5.1 语法错误的 `&&`
        let v_broken = findings.iter().find(|f| f.code == "VENV_BROKEN").unwrap();
        let Fix::Advice(v_advice) = &v_broken.fix else { panic!("应为 Fix::Advice") };
        assert!(!v_advice.contains("&&"), "{v_advice}");

        // 校验闲置的 32 位 Python 给出了 Install::uninstaller 卸载建议，而正在使用的那份绝不建议直接卸载！
        let arch_findings: Vec<&Finding> = findings.iter().filter(|f| f.code == "WIN_ARCH_MISMATCH").collect();
        assert_eq!(arch_findings.len(), 2);
        let idle_fix = match &arch_findings.iter().find(|f| f.title.contains("3.11.9")).unwrap().fix {
            Fix::Advice(s) => s,
            other => panic!("{other:?}"),
        };
        assert!(idle_fix.contains("py uninstall --yes 3.11-32"), "闲置版本应经 uninstaller 给出卸载命令：{idle_fix}");

        let busy_fix = match &arch_findings.iter().find(|f| f.title.contains("3.10.11")).unwrap().fix {
            Fix::Advice(s) => s,
            other => panic!("{other:?}"),
        };
        assert!(!busy_fix.contains("py uninstall"), "正在被入口使用的版本绝不能建议卸载：{busy_fix}");

        // 校验 Scoop 多版本并存时绝不建议 `scoop uninstall go`
        let scoop_broken = findings.iter().find(|f| f.code == "INSTALL_BROKEN").unwrap();
        let Fix::Advice(scoop_advice) = &scoop_broken.fix else { panic!("应为 Fix::Advice") };
        assert!(
            !scoop_advice.contains("scoop uninstall go"),
            "Scoop 多版本并存时禁建议 scoop uninstall：{scoop_advice}"
        );

        // 校验 Windows 共享目录（如 C:\Program Files\Microsoft、WindowsApps）损坏时绝不建议“删除该目录”
        for shared in [
            r"C:\Windows",
            r"C:\Program Files",
            r"C:\Program Files\Microsoft",
            r"C:\Users\张三\AppData\Local\Microsoft\WindowsApps",
        ] {
            let fake = Install {
                runtime: Runtime::Java,
                version: Version { nums: vec![0], pre: None },
                exe: PathBuf::from(shared).join(r"bin\java.exe"),
                root: PathBuf::from(shared),
                arch: None,
                flavor: None,
                owner: Owner { kind: OwnerKind::Standalone, name: "独立目录".into(), remove: None },
                health: Health::Broken { reason: "损坏".into() },
                size: None,
                mtime: 0,
            };
            let Fix::Advice(adv) = disposal(&fake, &[]) else { panic!("必须是 Fix::Advice") };
            assert!(!adv.contains("删除该目录"), "绝不能建议删除共享或系统目录 {shared}：{adv}");
        }

        let _ = fs::remove_dir_all(home);
    }

    #[cfg(windows)]
    #[test]
    fn windows_doctor_gather_with_unreachable_unc_path_completes_under_two_seconds() {
        const SUBPROC_UNC: &str = "CODAMEND_TEST_DOCTOR_UNC_SUBPROC";
        if std::env::var_os(SUBPROC_UNC).is_none() {
            let subkey = format!(r"Software\codamend-test\doc_unc_{}", std::process::id());
            let hklm_env = format!(r"HKCU\{subkey}\HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment");
            let hkcu_env = format!(r"HKCU\{subkey}\HKCU\Environment");
            for args in [
                vec![
                    "add",
                    &hklm_env,
                    "/v",
                    "Path",
                    "/t",
                    "REG_EXPAND_SZ",
                    "/d",
                    r"%SystemRoot%\system32;%SystemRoot%;%SystemRoot%\System32\WindowsPowerShell\v1.0\",
                    "/f",
                ],
                vec![
                    "add",
                    &hkcu_env,
                    "/v",
                    "Path",
                    "/t",
                    "REG_EXPAND_SZ",
                    "/d",
                    r"\\192.0.2.1\share\bin;//192.0.2.1/other/bin",
                    "/f",
                ],
            ] {
                let st = std::process::Command::new("reg.exe").args(args).output().unwrap();
                assert!(st.status.success());
            }
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "doctor::tests::windows_doctor_gather_with_unreachable_unc_path_completes_under_two_seconds",
                    "--nocapture",
                ])
                .env(SUBPROC_UNC, "1")
                .env(crate::win::registry::ENV_TEST_REG_ROOT, format!(r"HKCU\{subkey}"))
                .output()
                .unwrap();
            let _ = std::process::Command::new("reg.exe").args(["delete", &format!(r"HKCU\{subkey}"), "/f"]).output();
            // 仅在父键已无其他并行测试子项时清理空父键，严禁用 `reg delete /f` 误删并行单测沙盒。
            #[link(name = "advapi32")]
            unsafe extern "system" {
                fn RegDeleteKeyW(hkey: isize, sub_key: *const u16) -> i32;
            }
            let parent_wide: Vec<u16> = "Software\\codamend-test\0".encode_utf16().collect();
            unsafe {
                let _ = RegDeleteKeyW(0x8000_0001u32 as i32 as isize, parent_wide.as_ptr());
            }
            assert!(
                out.status.success(),
                "UNC 防卡死子进程测试失败:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }

        let sandbox = sys::temp_dir("doc-unc");
        let empty_scan = sandbox.join("empty");
        fs::create_dir_all(&empty_scan).unwrap();
        let ctx = Ctx::at(&sandbox);
        let start = std::time::Instant::now();
        let facts = gather(&ctx, &Gather { roots: vec![empty_scan], full: false, ..Default::default() });
        let findings = diagnose(&ctx, &facts);
        let elapsed = start.elapsed();
        let _ = fs::remove_dir_all(&sandbox);

        assert!(
            elapsed < Duration::from_secs(2),
            "含不可达 UNC 路径的 doctor::gather + diagnose 必须在 2 秒内完成，实际耗时: {elapsed:?}"
        );
        assert!(
            !facts.probes.ok.iter().flat_map(|p| &p.path).any(|p| p.display().to_string().contains("192.0.2.1")),
            "Probe.path 中必须已过滤不可达 UNC 路径"
        );
        assert_step1_fix_redlines(&findings);
    }
}
