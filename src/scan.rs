//! 全盘盘点工具链。
//!
//! 先只看目录名和文件名找出候选，再逐个识别。来路不明的程序只做静态识别、绝不执行，
//! 只有系统目录、版本管理器目录和用户自己放进 PATH 的才会真正运行一次来验证。
//! 哪些算数，见 `owner`：跟着仓库、压缩包来的，长得再像也不算。

#[cfg(windows)]
use std::io::{Seek, SeekFrom};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    ffi::OsStr,
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{
    git,
    model::{Health, Install, OwnerKind, Runtime},
    owner::{self, Place},
    project,
    state::{self, Ctx, Inventory},
    sys::{self, Captured},
    table, venv,
    version::Version,
    walk::{self, Kind, Next, Stats},
};

pub struct Scan {
    pub installs: Vec<Install>,
    /// 含 `pyvenv.cfg` 的目录。
    pub venvs: Vec<PathBuf>,
    /// 当前用户的项目目录，里面有可能声明了版本的文件。
    pub projects: Vec<PathBuf>,
    /// 当前用户的、里面有 `node_modules` 的目录。
    pub modules: Vec<PathBuf>,
    /// 从别处指向某份安装的链接：有人正经由它们使用那一份。
    pub links: Vec<PathBuf>,
    /// 名字没法照着写出来的有几个，见 `readable`。没法写进记录，也没法给出能照抄的命令，只能跳过。
    pub odd: usize,
    pub stats: Stats,
    pub elapsed: Duration,
}

#[derive(Default)]
pub struct Options {
    /// 指定起点；空表示全盘（或在 `quick` 时使用已知位置）。
    pub roots: Vec<PathBuf>,
    pub quick: bool,
    pub sizes: bool,
    /// 用户 PATH 里的目录，其中的程序视为可信。
    pub path_dirs: Vec<PathBuf>,
    /// 用户用环境变量指定的管理器根目录，见 `owner::designated`。
    pub grounds: Vec<PathBuf>,
    /// 只找这一种运行时。
    pub only: Option<Runtime>,
}

#[cfg(unix)]
const SKIP_NAMES: &[&str] = &[
    "node_modules",
    "site-packages",
    "dist-packages",
    "__pycache__",
    ".git",
    ".hg",
    ".svn",
    "lost+found",
    "_cacache",
    "overlay2",
    "io.containerd.snapshotter.v1.overlayfs",
    // fnm 每开一个终端就留下一个链接，不代表还有人在用。
    "fnm_multishells",
];
#[cfg(unix)]
const SKIP_SYSTEM: &[&str] = &[
    "/proc",
    "/sys",
    "/dev",
    "/run",
    "/snap",
    "/var/lib/docker",
    "/var/lib/containerd",
    "/var/lib/containers",
    "/var/lib/flatpak",
    "/var/lib/snapd",
    "/var/lib/lxc",
    "/var/lib/lxd",
    "/var/lib/machines",
    "/nix/store",
];
#[cfg(unix)]
const SKIP_HOME: &[&str] = &[
    ".cargo/registry",
    ".rustup/toolchains",
    ".m2/repository",
    ".gradle/caches",
    ".local/share/containers",
    ".local/share/pnpm/store",
    ".cache/pip",
];

/// 快速模式的起点：(相对用户目录的路径, 深度)。
#[cfg(unix)]
const KNOWN_HOME: &[(&str, u16)] = &[
    (".nvm/versions/node", 2),
    (".config/nvm/versions/node", 2),
    (".local/share/fnm/node-versions", 3),
    (".fnm/node-versions", 3),
    (".volta/tools/image/node", 2),
    (".local/share/pnpm/nodejs", 2),
    (".nodenv/versions", 2),
    ("n/n/versions/node", 2),
    (".proto/tools", 4),
    (".asdf/installs", 4),
    (".local/share/mise/installs", 4),
    (".pyenv/versions", 2),
    (".local/share/uv", 4),
    (".local/share/pipx", 3),
    (".sdkman/candidates/java", 2),
    (".jabba/jdk", 2),
    (".jdks", 2),
    (".gradle/jdks", 3),
    ("conda", 3),
    ("miniconda", 3),
    ("miniconda3", 3),
    ("anaconda", 3),
    ("anaconda3", 3),
    ("miniforge3", 3),
    ("mambaforge", 3),
    ("micromamba", 3),
    (".local/share/mamba", 3),
    ("sdk", 2),
    (".gvm/gos", 2),
    (".goenv/versions", 2),
    ("go/pkg/mod/golang.org", 2),
];
#[cfg(unix)]
const KNOWN_SYSTEM: &[(&str, u16)] = &[
    ("/usr/bin", 0),
    ("/usr/lib/jvm", 3),
    ("/usr/local", 4),
    ("/usr/local/n/versions/node", 2),
    ("/opt", 4),
    ("/home/linuxbrew/.linuxbrew/Cellar", 3),
];

/// Windows 快速模式的用户目录起点：(相对 `%UserProfile%` 的路径, 深度)。
#[cfg(windows)]
const WIN_KNOWN_HOME: &[(&str, u16)] = &[
    ("AppData/Local/Programs/Python", 2),
    ("AppData/Local/Python", 2),
    ("AppData/Roaming/uv/python", 2),
    ("AppData/Local/uv/data/python", 2),
    (".pyenv/pyenv-win/versions", 2),
    ("AppData/Local/nvm", 2),
    ("AppData/Roaming/nvm", 2),
    ("AppData/Roaming/fnm/node-versions", 3),
    ("AppData/Local/fnm/node-versions", 3),
    (".fnm/node-versions", 3),
    ("AppData/Local/Volta/tools/image/node", 2),
    (".volta/tools/image/node", 2),
    ("AppData/Local/pnpm/nodejs", 2),
    ("AppData/Local/mise/installs", 4),
    ("AppData/Local/mise/i", 3),
    ("scoop/apps", 4),
    ("AppData/Local/Microsoft/WinGet/Packages", 4),
    (".jabba/jdk", 3),
    (".jdks", 3),
    (".gradle/jdks", 4),
    (".proto/tools", 4),
    ("conda", 3),
    ("miniconda3", 3),
    ("anaconda3", 3),
    ("miniforge3", 3),
    ("mambaforge", 3),
    ("micromamba", 3),
    ("AppData/Local/miniconda3", 3),
    ("AppData/Local/anaconda3", 3),
    ("AppData/Local/miniforge3", 3),
    ("AppData/Local/mamba", 3),
    ("AppData/Local/micromamba", 3),
    (".conda/envs", 2),
    ("AppData/Local/conda/conda/envs", 2),
    ("sdk", 3),
    ("go/pkg/mod/golang.org", 3),
];

/// Windows 快速模式的系统级起点（另在运行时补扫 `<SystemDrive>:\Python*` 与 `Program Files*\Python*`）。
#[cfg(windows)]
const WIN_KNOWN_SYSTEM: &[(&str, u16)] = &[
    (r"C:\Program Files\nodejs", 1),
    (r"C:\Program Files (x86)\nodejs", 1),
    (r"C:\nvm4w\nodejs", 1),
    (r"C:\Program Files\Java", 3),
    (r"C:\Program Files (x86)\Java", 3),
    (r"C:\Program Files\Eclipse Adoptium", 3),
    (r"C:\Program Files\Eclipse Foundation", 3),
    (r"C:\Program Files\AdoptOpenJDK", 3),
    (r"C:\Program Files\Microsoft", 3),
    (r"C:\Program Files\OpenJDK", 3),
    (r"C:\Program Files\Zulu", 3),
    (r"C:\Program Files\Amazon Corretto", 3),
    (r"C:\Program Files\BellSoft", 3),
    (r"C:\Program Files\Go", 2),
    (r"C:\Go", 2),
    (r"C:\Program Files\WinGet\Packages", 4),
    (r"C:\Program Files (x86)\WinGet\Packages", 4),
    (r"C:\ProgramData\scoop\apps", 4),
    (r"C:\ProgramData\chocolatey\lib", 4),
    (r"C:\ProgramData\miniconda3", 3),
    (r"C:\ProgramData\anaconda3", 3),
    (r"C:\ProgramData\miniforge3", 3),
    (r"C:\tools\miniconda3", 3),
    (r"C:\tools\anaconda3", 3),
    (r"C:\Miniconda", 3),
    (r"C:\hostedtoolcache\windows", 5),
];

/// 文件名对应哪个运行时；`python3-config`、`node-gyp` 之类的旁支不算。
///
/// Fedora 的 `/usr/bin/node` 指向 `node-22`，openSUSE 指向 `node22`，Debian 旧版指向 `nodejs`，
/// RHEL 8 的 `python3` 指向 `platform-python3.6`。
fn runtime_of(name: &str) -> Option<Runtime> {
    #[cfg(windows)]
    let lower_buf = name.to_ascii_lowercase();
    #[cfg(windows)]
    let name = lower_buf.strip_suffix(".exe")?;
    let name = name.strip_prefix("platform-").filter(|n| n.starts_with("python")).unwrap_or(name);
    let version = |rest: &str| rest.chars().all(|c| c.is_ascii_digit() || c == '.');
    let node = |name: &str| name.strip_prefix("nodejs").or_else(|| name.strip_prefix("node")).map(str::to_owned);
    match name {
        "java" => Some(Runtime::Java),
        "go" => Some(Runtime::Go),
        _ if name.strip_prefix("python").is_some_and(version) => Some(Runtime::Python),
        _ if node(name).is_some_and(|rest| version(rest.strip_prefix('-').unwrap_or(&rest))) => Some(Runtime::Node),
        _ => None,
    }
}

/// 正在进行的这次扫描看过多少个目录。
static VISITED: AtomicU64 = AtomicU64::new(0);

pub fn visited() -> u64 {
    VISITED.load(Ordering::Relaxed)
}

#[cfg(unix)]
pub fn run(ctx: &Ctx, opts: &Options) -> Scan {
    let start = Instant::now();
    VISITED.store(0, Ordering::Relaxed);
    let mut skip: HashSet<PathBuf> = sys::foreign_mounts();
    skip.extend(SKIP_SYSTEM.iter().map(PathBuf::from));
    skip.extend(SKIP_HOME.iter().map(|p| ctx.home.join(p)));
    let own = [ctx.layout.shims(), ctx.layout.extras(), ctx.layout.current_java()];
    skip.extend(own.into_iter().chain([ctx.layout.journal(), ctx.layout.quarantine(), ctx.layout.partial()]));

    // PATH 里的目录单独看一遍：它们可能是指向 /nix/store 之类被跳过位置的链接。
    let path = opts.path_dirs.iter().filter(|p| !table::on_windows(p)).map(|p| (p.clone(), 0));
    let roots: Vec<(PathBuf, u16)> = if !opts.roots.is_empty() {
        opts.roots.iter().map(|r| (r.clone(), u16::MAX)).collect()
    } else if opts.quick {
        let home = KNOWN_HOME.iter().map(|(p, d)| (ctx.home.join(p), *d));
        let system = KNOWN_SYSTEM.iter().map(|(p, d)| (PathBuf::from(p), *d));
        home.chain(system).chain(path).chain(nearby(ctx)).filter(|(p, _)| p.is_dir()).collect()
    } else {
        // 家目录可能在网络盘上，那也要看。
        let remote = ctx.home.ancestors().any(|a| skip.contains(a)).then(|| (ctx.home.clone(), u16::MAX));
        path.chain(remote).chain([(PathBuf::from("/"), u16::MAX)]).collect()
    };

    let candidates = Mutex::new(Vec::new());
    let venvs = Mutex::new(Vec::new());
    let projects = Mutex::new(Vec::new());
    let modules = Mutex::new(Vec::new());
    let links = Mutex::new(Vec::new());
    let push = |list: &Mutex<Vec<PathBuf>>, path| list.lock().unwrap_or_else(|e| e.into_inner()).push(path);
    let stats = walk::walk(
        roots,
        |dir, entries| {
            VISITED.fetch_add(1, Ordering::Relaxed);
            let project = entries.iter().any(|e| project::FILES.iter().any(|f| e.name == *f));
            let venv = entries.iter().any(|e| e.name == "pyvenv.cfg");
            if venv {
                push(&venvs, dir.to_owned());
            }
            if dir.file_name() == Some(OsStr::new("bin")) {
                for e in entries.iter().filter(|e| e.kind != Kind::Dir) {
                    let rt = e.name.to_str().and_then(runtime_of);
                    if rt.is_some_and(|rt| opts.only.is_none_or(|only| only == rt)) {
                        push(&candidates, dir.join(&e.name));
                    }
                }
            } else if project && is_project(dir, &ctx.home) {
                push(&projects, dir.to_owned());
            }
            if entries.iter().any(|e| e.kind == Kind::Dir && e.name == "node_modules") && is_project(dir, &ctx.home) {
                push(&modules, dir.to_owned());
            }
            if !is_system(dir) || ["/usr/local", "/usr/bin"].iter().any(|p| dir.starts_with(p)) {
                // 同一套软件内部的链接都是相对的；绝对的、往上跳的，或者直接放在家目录里的，才可能通到别处的安装。
                let near = dir == ctx.home || dir.parent() == Some(&ctx.home);
                let outward =
                    |link: &PathBuf| near || fs::read_link(link).is_ok_and(|t| t.is_absolute() || t.starts_with(".."));
                let list = entries.iter().filter(|e| e.kind == Kind::Link).map(|e| dir.join(&e.name));
                list.filter(outward).for_each(|link| push(&links, link));
            }
            // 有人在放着一堆项目的目录里、在家目录里运行过 `python -m venv .`，旁边的都还要看，包括 `src`。
            match venv {
                true if entries.iter().all(|e| venv::is_part(&e.name)) => Next::But(venv::PARTS),
                true => Next::But(&venv::PARTS[1..]),
                false => Next::All,
            }
        },
        |dir, name| {
            // Go 模块缓存里只有自动下载的工具链值得看。
            (dir.ends_with("pkg/mod") && name != "golang.org")
                || (name == "pkgs" && has_conda_packages(dir))
                || SKIP_NAMES.iter().any(|s| name == *s)
                || skip.contains(&dir.join(name))
        },
    );

    finish_scan(ctx, opts, start, stats, candidates, venvs, projects, modules, links, Vec::new())
}

#[cfg(windows)]
pub fn run(ctx: &Ctx, opts: &Options) -> Scan {
    run_with_reg_root(ctx, opts, None)
}

#[cfg(windows)]
fn run_with_reg_root(ctx: &Ctx, opts: &Options, explicit_reg_root: Option<&crate::win::registry::RegRoot>) -> Scan {
    let start = Instant::now();
    VISITED.store(0, Ordering::Relaxed);
    let foreign = query_foreign_mounts();
    let own = [
        ctx.layout.shims(),
        ctx.layout.extras(),
        ctx.layout.current_java(),
        ctx.layout.journal(),
        ctx.layout.quarantine(),
        ctx.layout.partial(),
    ];
    let mut skip_paths: HashSet<String> = foreign.iter().chain(own.iter()).map(|p| norm_win_key(p)).collect();
    if opts.roots.is_empty() {
        skip_paths.insert(norm_win_key(&sys::real_path(&std::env::temp_dir())));
    }

    let path =
        opts.path_dirs.iter().filter(|p| !table::on_windows(p) && !ctx.layout.owns(p)).map(|p| (p.clone(), 0u16));
    let roots: Vec<(PathBuf, u16)> = if !opts.roots.is_empty() {
        opts.roots.iter().map(|r| (r.clone(), u16::MAX)).collect()
    } else if opts.quick {
        let home = WIN_KNOWN_HOME.iter().map(|(p, d)| (ctx.home.join(p), *d));
        let system = win_known_system_roots().into_iter();
        home.chain(system).chain(path).chain(nearby(ctx)).filter(|(p, _)| p.is_dir()).collect()
    } else {
        let drives = walk::win_fixed_roots(&foreign);
        let home_covered = drives.iter().any(|d| path_starts_with_ci(&ctx.home, d));
        let remote = (!home_covered).then(|| (ctx.home.clone(), u16::MAX));
        path.chain(remote).chain(drives.into_iter().map(|d| (d, u16::MAX))).collect()
    };

    let allow_temp = !opts.roots.is_empty();
    let candidates = Mutex::new(Vec::new());
    let venvs = Mutex::new(Vec::new());
    let projects = Mutex::new(Vec::new());
    let modules = Mutex::new(Vec::new());
    let links = Mutex::new(Vec::new());
    let push = |list: &Mutex<Vec<PathBuf>>, path| list.lock().unwrap_or_else(|e| e.into_inner()).push(path);
    let stats = walk::walk(
        roots,
        |dir, entries| {
            VISITED.fetch_add(1, Ordering::Relaxed);
            let project = entries.iter().any(|e| project::FILES.iter().any(|f| e.name.eq_ignore_ascii_case(f)));
            let venv = entries.iter().any(|e| e.name.eq_ignore_ascii_case("pyvenv.cfg"));
            if venv {
                push(&venvs, dir.to_owned());
            }
            let in_bin = dir.file_name().is_some_and(|n| n.eq_ignore_ascii_case("bin"));
            let in_scripts = dir.file_name().is_some_and(|n| n.eq_ignore_ascii_case("scripts"));
            // 虚拟环境的 Scripts\python.exe 是普通 PE 启动器，绝不能当作独立 Python 登记或启动。
            if !venv && !(in_scripts && dir.parent().is_some_and(is_venv)) {
                for e in entries.iter().filter(|e| e.kind != Kind::Dir) {
                    let Some(rt) = e.name.to_str().and_then(runtime_of) else { continue };
                    if opts.only.is_some_and(|only| only != rt) {
                        continue;
                    }
                    if matches!(rt, Runtime::Node | Runtime::Python) || in_bin || e.kind == Kind::Link {
                        push(&candidates, dir.join(&e.name));
                    }
                }
            }
            if !in_bin && project && is_project_with_temp(dir, &ctx.home, allow_temp) {
                push(&projects, dir.to_owned());
            }
            if entries.iter().any(|e| e.kind == Kind::Dir && e.name.eq_ignore_ascii_case("node_modules"))
                && is_project_with_temp(dir, &ctx.home, allow_temp)
            {
                push(&modules, dir.to_owned());
            }
            if !is_system(dir) {
                let near = same_path_ci(dir, &ctx.home) || dir.parent().is_some_and(|p| same_path_ci(p, &ctx.home));
                let outward =
                    |link: &PathBuf| near || fs::read_link(link).is_ok_and(|t| t.is_absolute() || t.starts_with(".."));
                let list = entries.iter().filter(|e| e.kind == Kind::Link).map(|e| dir.join(&e.name));
                list.filter(outward).for_each(|link| push(&links, link));
            }
            match venv {
                true if entries.iter().all(|e| venv::is_part(&e.name)) => Next::But(venv::PARTS),
                true => Next::But(&venv::PARTS[1..]),
                false => Next::All,
            }
        },
        |dir, name| {
            let next_path = dir.join(name);
            (dir_ends_with_pkg_mod(dir) && !name.eq_ignore_ascii_case("golang.org"))
                || (name.eq_ignore_ascii_case("pkgs") && has_conda_packages(dir))
                || walk::win_should_skip(dir, name)
                || skip_paths.contains(&norm_win_key(&next_path))
                || ctx.layout.owns(&next_path)
        },
    );

    let extra_candidates = match explicit_reg_root {
        Some(reg_root) if opts.roots.is_empty() || reg_root.is_redirected() => {
            discover_from_registry(reg_root, opts.only)
        }
        Some(_) => Vec::new(),
        None => match crate::win::registry::RegRoot::from_env() {
            Ok(reg_root) if opts.roots.is_empty() || reg_root.is_redirected() => {
                discover_from_registry(&reg_root, opts.only)
            }
            _ => Vec::new(),
        },
    };

    finish_scan(ctx, opts, start, stats, candidates, venvs, projects, modules, links, extra_candidates)
}

#[allow(clippy::too_many_arguments)]
fn finish_scan(
    ctx: &Ctx,
    opts: &Options,
    start: Instant,
    stats: Stats,
    candidates: Mutex<Vec<PathBuf>>,
    venvs: Mutex<Vec<PathBuf>>,
    projects: Mutex<Vec<PathBuf>>,
    modules: Mutex<Vec<PathBuf>>,
    links: Mutex<Vec<PathBuf>>,
    extra_candidates: Vec<PathBuf>,
) -> Scan {
    let mut odd = BTreeSet::new();
    let mut take = |list: Mutex<Vec<PathBuf>>| -> Vec<PathBuf> {
        let list = list.into_inner().unwrap_or_else(|e| e.into_inner());
        let (good, bad): (Vec<_>, Vec<_>) = list.into_iter().partition(|p| readable(p));
        odd.extend(bad);
        good
    };
    let (mut candidates, mut venvs, mut projects) = (take(candidates), take(venvs), take(projects));
    let (mut modules, mut links) = (take(modules), take(links));
    for extra in extra_candidates {
        if readable(&extra) {
            candidates.push(extra);
        } else {
            odd.insert(extra);
        }
    }
    let mut recheck = |list: &[Install]| {
        candidates.extend(list.iter().filter(|i| opts.only.is_none_or(|rt| rt == i.runtime)).map(|i| i.exe.clone()));
    };
    // 登记过的不管在哪都要看到：它可能在网络盘上，全盘扫描不会进去。
    if opts.roots.is_empty() {
        recheck(&ctx.state.installs);
    }
    // 上次全盘扫描见过的位置，快速模式下直接复核，不用重新找。
    if opts.quick {
        let last = ctx.inventory();
        recheck(&last.installs);
        // 垫片找一种运行时的时候，用不着看项目。
        if opts.only.is_none() {
            let near = nearby_projects(&last);
            venvs.extend(known_venvs(ctx, &last, &near));
            modules.extend(known_modules(&last, &near));
            projects.extend(last.projects.into_iter().filter(|p| p.is_dir()));
            let marked =
                |dir: &PathBuf| project::FILES.iter().any(|f| dir.join(f).is_file()) && is_project(dir, &ctx.home);
            projects.extend(near.into_iter().filter(marked));
        }
        links.extend(last.links);
    }
    // 管理器里列着的，不管实际放在哪里，都和放进 PATH 的一样可信。
    let grounds = grounds(ctx, &[opts.grounds.clone(), owner::behind(&opts.path_dirs)].concat());
    let listed = owner::listed(&grounds);
    if opts.roots.is_empty() {
        for rt in Runtime::ALL.into_iter().filter(|rt| opts.only.is_none_or(|only| only == *rt)) {
            candidates.extend(listed.iter().map(|bin| bin.join(rt.exe_name())));
        }
    }
    let trusted = [opts.path_dirs.as_slice(), &listed].concat();
    let mut installs = identify_all(ctx, candidates, &trusted, &grounds, opts.only, opts.roots.is_empty());
    if opts.sizes {
        for i in installs.iter_mut().filter(|i| i.exclusive()) {
            i.size = Some(walk::size(&i.root));
        }
    }
    let roots: Vec<&Path> = installs.iter().filter(|i| i.exclusive()).map(|i| i.root.as_path()).collect();
    links.retain(|link| {
        let real = canonical_existing(link).unwrap_or_default();
        #[cfg(windows)]
        if venvs.iter().any(|root| path_starts_with(&real, root) && !path_starts_with(link, root)) {
            return true;
        }
        roots.iter().any(|root| path_starts_with(&real, root) && !path_starts_with(link, root))
    });
    // 全局安装的那个 `node_modules` 属于运行时，不是项目。
    modules.retain(|dir| !roots.iter().any(|root| path_starts_with(dir, root)));
    // conda 随身带着各个包的测试文件，里面也有 `pyproject.toml`。
    projects.retain(|dir| !roots.iter().any(|root| path_starts_with(dir, root)));
    for list in [&mut venvs, &mut projects, &mut modules, &mut links] {
        list.sort();
        list.dedup();
    }
    Scan { installs, venvs, projects, modules, links, odd: odd.len(), stats, elapsed: start.elapsed() }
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

fn path_starts_with(path: &Path, base: &Path) -> bool {
    #[cfg(unix)]
    {
        path.starts_with(base)
    }
    #[cfg(windows)]
    {
        path_starts_with_ci(path, base)
    }
}

#[cfg(windows)]
fn norm_win_key(path: &Path) -> String {
    path.display().to_string().replace('\\', "/").trim_end_matches('/').to_ascii_lowercase()
}

#[cfg(windows)]
fn same_path_ci(a: &Path, b: &Path) -> bool {
    norm_win_key(a) == norm_win_key(b)
}

#[cfg(windows)]
fn path_starts_with_ci(path: &Path, base: &Path) -> bool {
    let p = norm_win_key(path);
    let b = norm_win_key(base);
    !b.is_empty() && (p == b || (p.starts_with(&b) && p.as_bytes().get(b.len()) == Some(&b'/')))
}

#[cfg(windows)]
fn dir_ends_with_pkg_mod(dir: &Path) -> bool {
    let mut rev = dir.components().rev();
    matches!(
        (rev.next(), rev.next()),
        (Some(std::path::Component::Normal(b)), Some(std::path::Component::Normal(a)))
            if a.eq_ignore_ascii_case("pkg") && b.eq_ignore_ascii_case("mod")
    )
}

#[cfg(windows)]
fn win_known_system_roots() -> Vec<(PathBuf, u16)> {
    let mut out: Vec<(PathBuf, u16)> = WIN_KNOWN_SYSTEM.iter().map(|(p, d)| (PathBuf::from(p), *d)).collect();
    let sys_drive = std::env::var_os("SystemDrive")
        .map(|d| PathBuf::from(format!(r"{}\", d.to_string_lossy().trim_end_matches(['\\', '/']))))
        .unwrap_or_else(|| PathBuf::from(r"C:\"));
    for parent in [sys_drive.clone(), sys_drive.join("Program Files"), sys_drive.join("Program Files (x86)")] {
        for e in fs::read_dir(&parent).into_iter().flatten().flatten() {
            let name = e.file_name();
            if name.to_string_lossy().to_ascii_lowercase().starts_with("python")
                && e.file_type().is_ok_and(|t| t.is_dir())
            {
                out.push((e.path(), 2));
            }
        }
    }
    out
}

/// 名字能原样写出来。以前用 GBK 解压出来的目录就不能；带换行、终端控制码、改变文字方向的字符的也不能：
/// 目录名可能是别人起的，会混进清单里冒充别的内容。
pub(crate) fn readable(path: &Path) -> bool {
    let odd = |c: char| c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    path.to_str().is_some_and(|text| !text.contains(odd))
}

/// conda 的安装包解开后都放在 `pkgs` 里，长得像一份份单独的 Python，其实缺这少那，还会被它清掉。
fn is_conda_package(dir: &Path) -> bool {
    let under_pkgs = dir.parent().is_some_and(|up| {
        #[cfg(unix)]
        {
            up.ends_with("pkgs")
        }
        #[cfg(windows)]
        {
            up.file_name().is_some_and(|n| n.eq_ignore_ascii_case("pkgs"))
        }
    });
    under_pkgs && dir.join("info/index.json").is_file()
}

/// `dir` 里的 `pkgs` 是不是 conda 放安装包的地方。
fn has_conda_packages(dir: &Path) -> bool {
    let mut inside = fs::read_dir(dir.join("pkgs")).into_iter().flatten().flatten();
    dir.join("conda-meta").is_dir() || inside.any(|e| is_conda_package(&e.path()))
}

fn is_system(dir: &Path) -> bool {
    #[cfg(unix)]
    {
        ["/usr", "/etc", "/lib", "/var/lib", "/var/cache"].iter().any(|p| dir.starts_with(p))
    }
    #[cfg(windows)]
    {
        let norm = norm_win_key(dir);
        let bytes = norm.as_bytes();
        let after = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            &norm[2..]
        } else {
            return false;
        };
        let first_seg = after.trim_start_matches('/').split('/').next().unwrap_or_default();
        matches!(first_seg, "windows" | "programdata" | "program files") || first_seg.starts_with("program files (")
    }
}

/// 系统目录、缓存和应用内部也有大量 package.json，那些不是用户的项目。
fn is_project(dir: &Path, home: &Path) -> bool {
    #[cfg(unix)]
    {
        let _ = home;
        let cached = dir
            .components()
            .collect::<Vec<_>>()
            .windows(2)
            .any(|w| w[0].as_os_str() == "pkg" && w[1].as_os_str() == "mod");
        !cached
            && !is_system(dir)
            && !owner::is_hidden(dir)
            && !owner::is_temp(dir)
            && sys::uid_of(dir) == Some(sys::euid())
    }
    #[cfg(windows)]
    {
        is_project_with_temp(dir, home, false)
    }
}

#[cfg(windows)]
fn is_win_tool_or_cache_dot_dir(dir: &Path) -> bool {
    const TOOL_DOT_DIRS: &[&str] = &[
        ".git",
        ".hg",
        ".svn",
        ".venv",
        ".env",
        ".virtualenvs",
        ".tox",
        ".nox",
        ".mypy_cache",
        ".pytest_cache",
        ".ruff_cache",
        ".cache",
        ".npm",
        ".pnpm-store",
        ".yarn",
        ".bun",
        ".cargo",
        ".rustup",
        ".gradle",
        ".m2",
        ".ivy2",
        ".nuget",
        ".conda",
        ".pyenv",
        ".nvm",
        ".fnm",
        ".volta",
        ".mise",
        ".asdf",
        ".proto",
        ".jabba",
        ".sdkman",
        ".jdks",
        ".vscode",
        ".vscode-server",
        ".cursor",
        ".cursor-server",
        ".idea",
        ".fleet",
        ".zed",
        ".claude",
        ".codex",
        ".gemini",
        ".copilot",
        ".qwen",
        ".grok",
        ".kimi-code",
        ".qoder",
        ".qoder-cn",
        ".trae",
        ".trae-cn",
        ".kiro",
        ".augment",
        ".roo",
        ".continue",
        ".cline",
        ".codeium",
        ".codebuddy",
        ".workbuddy",
        ".factory",
        ".config",
        ".codamend",
        ".trash",
        ".repos",
        ".build",
        ".next",
        ".nuxt",
        ".svelte-kit",
        ".turbo",
        ".parcel-cache",
    ];
    dir.iter()
        .filter_map(|c| c.to_str())
        .filter(|c| c.starts_with('.'))
        .any(|c| TOOL_DOT_DIRS.iter().any(|skip| c.eq_ignore_ascii_case(skip)))
}

#[cfg(windows)]
fn is_project_with_temp(dir: &Path, home: &Path, allow_temp: bool) -> bool {
    let cached = dir
        .components()
        .collect::<Vec<_>>()
        .windows(2)
        .any(|w| w[0].as_os_str().eq_ignore_ascii_case("pkg") && w[1].as_os_str().eq_ignore_ascii_case("mod"));
    let norm = norm_win_key(dir);
    let slashed = format!("{norm}/");
    let is_win_temp = !allow_temp
        && (owner::is_temp(dir) || ["/appdata/local/temp/", "/windows/temp/"].iter().any(|m| slashed.contains(m)));
    let is_non_project_tree = [
        "/resources/app/",
        "/resources/default_app/",
        "/npm-cache/",
        "/_npx/",
        "/codex-runtimes/",
        "/codex-runtime/",
        "/dsh-runtimes/",
        "/language-servers/",
        "/sandbox_runtime/",
    ]
    .iter()
    .any(|m| slashed.contains(m));
    let in_appdata = {
        let appdata = format!("{}/appdata/", norm_win_key(home));
        slashed.starts_with(&appdata) && !(allow_temp && slashed.starts_with(&format!("{appdata}local/temp/")))
    };
    !cached
        && !is_system(dir)
        && !in_appdata
        && !is_non_project_tree
        && !is_win_tool_or_cache_dot_dir(dir)
        && !is_win_temp
        && !is_other_windows_user_dir(&norm, home)
        && query_uid_of(dir) == Some(query_euid())
}

#[cfg(windows)]
fn is_other_windows_user_dir(norm_dir: &str, home: &Path) -> bool {
    let bytes = norm_dir.as_bytes();
    if bytes.len() < 2 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
        return false;
    }
    let Some(rest) = norm_dir[2..].strip_prefix("/users/") else { return false };
    let user = rest.split('/').next().unwrap_or_default();
    if user.is_empty() || ["public", "default", "default user", "all users"].contains(&user) {
        return false;
    }
    let own_home = norm_win_key(home);
    !(norm_dir == own_home
        || (norm_dir.starts_with(&own_home) && norm_dir.as_bytes().get(own_home.len()) == Some(&b'/')))
}

/// 显式登记只试跑点名的文件。混装目录要用户选定其中一份，不能一起运行。
#[cfg(windows)]
pub fn adopt_target(ctx: &Ctx, path: &Path) -> anyhow::Result<PathBuf> {
    use anyhow::{Context, ensure};

    let path = std::path::absolute(path)?;
    ensure!(sys::is_local_drive_path(&path) && readable(&path), "请选择本地运行时");
    let path = sys::strip_verbatim(fs::canonicalize(&path).with_context(|| format!("无法访问 {}", path.display()))?);
    let exe = if path.is_dir() {
        let choices: Vec<_> =
            Runtime::ALL.into_iter().flat_map(|rt| rt.exe_candidates(&path)).filter(|p| p.is_file()).collect();
        let [exe] = choices.as_slice() else {
            anyhow::bail!("{} 中没有唯一的运行时，请写明要登记的 .exe 文件", path.display());
        };
        ensure!(same_path_ci(exe, &sys::real_path(exe)), "程序指向别处，请确认真实路径后指定 .exe 文件");
        exe.clone()
    } else {
        path
    };
    ensure!(sys::is_local_drive_path(&exe) && readable(&exe) && !pending(ctx, &exe), "不能登记安装中或已隔离的文件");
    let rt = exe.file_name().and_then(OsStr::to_str).and_then(runtime_of).context("请指定运行时的 .exe 文件")?;
    let root = rt.root_from_exe(&exe).context("安装布局不完整")?;
    ensure!(!owner::stray(&root, &ctx.home) && !git::tracks(&exe), "不能登记跟随项目分发的程序");
    ensure!(!exe.ancestors().any(is_venv), "不能登记虚拟环境里的程序");
    ensure!(rt != Runtime::Python || !has_rigged_pth(&root, &exe), "检测到 ._pth 或额外的 pyvenv.cfg，不能试跑并登记");
    if rt == Runtime::Java
        && root.file_name().is_some_and(|n| n.eq_ignore_ascii_case("jre"))
        && let Some(outer) = root.parent().map(|parent| parent.join("bin/java.exe")).filter(|p| p.is_file())
    {
        anyhow::bail!("这是 JDK 内置的 JRE，确认后请指定外层程序 {}", outer.display());
    }
    Ok(exe)
}

#[cfg(windows)]
pub fn can_verify(i: &Install) -> bool {
    (i.runtime != Runtime::Python || i.version.major() >= 3 && !has_rigged_pth(&i.root, &i.exe))
        && !i.exe.ancestors().any(is_venv)
        && !git::tracks(&i.exe)
}

#[cfg(windows)]
fn pending(ctx: &Ctx, exe: &Path) -> bool {
    // 除遍历外，旧登记表、PATH 和显式扫描起点也会提供候选文件。
    path_starts_with_ci(exe, &ctx.layout.partial()) || path_starts_with_ci(exe, &ctx.layout.quarantine())
}

/// 只看常见位置，找出某个运行时可以登记的安装。
pub fn known(ctx: &Ctx, rt: Runtime, path_dirs: Vec<PathBuf>) -> Vec<Install> {
    let opts = Options { quick: true, only: Some(rt), path_dirs, ..Default::default() };
    run(ctx, &opts).installs.into_iter().filter(Install::eligible).collect()
}

/// 当前终端 PATH 里的目录，不算我们自己的。
pub fn around(ctx: &Ctx) -> Vec<PathBuf> {
    let path = sys::env("PATH").unwrap_or_default();
    sys::path_dirs(&path).filter(|dir| !ctx.layout.owns(dir)).collect()
}

/// 自己下载的，和登记过的安装所在的位置，包括已经不在了的默认版本：(目录, 深度)。
///
/// 管理器不一定在常见的地方，比如开发容器把 nvm 放在 /usr/local/share/nvm。用它换了版本，新的就在旧的旁边。
fn nearby(ctx: &Ctx) -> BTreeSet<(PathBuf, u16)> {
    #[cfg(unix)]
    let lost: Vec<PathBuf> =
        ctx.state.defaults.values().filter_map(|exe| exe.ancestors().nth(2).map(Path::to_owned)).collect();
    #[cfg(windows)]
    let lost: Vec<PathBuf> = ctx.state.defaults.iter().filter_map(|(rt, exe)| rt.root_from_exe(exe)).collect();

    let roots = ctx.state.installs.iter().map(|i| i.root.as_path()).chain(lost.iter().map(PathBuf::as_path));
    let shelves = roots.map(|root| owner::shelf(root).map_or_else(|| (root.to_owned(), 1), |dir| (dir, 3)));
    shelves.chain([(ctx.layout.installs(), 3)]).collect()
}

/// 各个工具集中存放虚拟环境的地方：(相对用户目录的路径, 深度)。
#[cfg(unix)]
const POOLS: &[(&str, u8)] = &[
    (".virtualenvs", 1),
    (".cache/pypoetry/virtualenvs", 1),
    (".local/share/virtualenvs", 1),
    (".local/share/hatch/env/virtual", 3),
];
#[cfg(windows)]
const POOLS: &[(&str, u8)] = &[
    (".virtualenvs", 1),
    ("Envs", 1),
    ("AppData/Local/pypoetry/Cache/virtualenvs", 1),
    ("AppData/Local/hatch/env/virtual", 3),
    (".pyenv/pyenv-win/versions", 1),
];
/// 项目自己的虚拟环境常用的名字。
pub const VENVS: [&str; 4] = [".venv", "venv", "env", ".env"];

/// 见过的项目，和上次全盘扫描之后可能新建的：它们旁边的目录、当前目录。
///
/// AI 刚建的环境，下一个对话马上就要问得到，等不到下次全盘扫描。
pub fn nearby_projects(last: &Inventory) -> BTreeSet<PathBuf> {
    let parents: BTreeSet<&Path> = last.projects.iter().filter_map(|p| p.parent()).collect();
    let beside = parents.into_iter().flat_map(|dir| fs::read_dir(dir).into_iter().flatten().flatten());
    let beside = beside.filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path());
    let here = std::env::current_dir().unwrap_or_default();
    let here: Vec<PathBuf> = here.ancestors().map(Path::to_owned).collect();
    beside.chain(here).chain(last.projects.iter().cloned()).filter(|dir| readable(dir)).collect()
}

/// 现在有的虚拟环境：上次见过的、`near` 里新建的、各个工具集中存放的。
pub fn known_venvs(ctx: &Ctx, last: &Inventory, near: &BTreeSet<PathBuf>) -> Vec<PathBuf> {
    fn under(dir: &Path, depth: u8, out: &mut Vec<PathBuf>) {
        if is_venv(dir) {
            out.push(canonical_existing(dir).unwrap_or_else(|| dir.to_owned()));
        } else if depth > 0 {
            let inner = fs::read_dir(dir).into_iter().flatten().flatten();
            inner.filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).for_each(|e| under(&e.path(), depth - 1, out));
        }
    }
    let mut out: Vec<PathBuf> = last.venvs.iter().filter(|v| is_venv(v)).cloned().collect();
    let own = near.iter().flat_map(|dir| VENVS.map(|name| dir.join(name)));
    let own = own.chain(near.iter().cloned());
    out.extend(own.filter(|v| is_venv(v)).filter_map(|v| canonical_existing(&v)));
    POOLS.iter().for_each(|(dir, depth)| under(&ctx.home.join(dir), *depth, &mut out));
    out.retain(|v| readable(v));
    out.sort();
    out.dedup();
    out
}

fn is_venv(dir: &Path) -> bool {
    dir.join("pyvenv.cfg").is_file()
}

/// 现在有 `node_modules` 的目录。
pub fn known_modules(last: &Inventory, near: &BTreeSet<PathBuf>) -> Vec<PathBuf> {
    let home = sys::home_dir().map(|h| sys::real_path(&h)).unwrap_or_default();
    let new = near.iter().filter(|dir| is_project(dir, &home));
    let all: BTreeSet<&PathBuf> = last.modules.iter().chain(new).filter(|p| p.join("node_modules").is_dir()).collect();
    all.into_iter().cloned().collect()
}

/// 登记表保存之后，常见安装位置有没有变动。只看两层目录的修改时间，不到一毫秒。
pub fn changed(ctx: &Ctx) -> bool {
    let saved = sys::mtime(&ctx.layout.state()).unwrap_or_default();
    let newer = |dir: &Path| sys::mtime(dir).is_some_and(|t| t >= saved);
    #[cfg(unix)]
    let home = KNOWN_HOME.iter().map(|(p, _)| ctx.home.join(p));
    #[cfg(unix)]
    let system = KNOWN_SYSTEM.iter().map(|(p, _)| PathBuf::from(p));
    #[cfg(windows)]
    let home = WIN_KNOWN_HOME.iter().map(|(p, _)| ctx.home.join(p));
    #[cfg(windows)]
    let system = win_known_system_roots().into_iter().map(|(p, _)| p);
    let ours = nearby(ctx).into_iter().map(|(dir, _)| dir);
    let mut dirs = home.chain(system).chain(ours).filter(|d| d.is_dir());
    dirs.any(|dir| {
        // /usr/bin 里都是文件，不用逐个看。
        let inner = fs::read_dir(&dir).into_iter().flatten().flatten().filter(|_| !dir.ends_with("bin"));
        newer(&dir) || inner.filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).any(|e| newer(&e.path()))
    })
}

/// 记下全盘扫描的结果，其他命令不用每次重新扫。
pub fn save(ctx: &Ctx, scan: &Scan) -> anyhow::Result<()> {
    ctx.refuse_sudo()?;
    let inventory = Inventory {
        at: sys::stamp(),
        by: env!("CARGO_PKG_VERSION").into(),
        installs: scan.installs.clone(),
        venvs: scan.venvs.clone(),
        projects: scan.projects.clone(),
        modules: scan.modules.clone(),
        links: scan.links.clone(),
    };
    state::write_json(&ctx.layout.inventory(), &inventory)
}

/// 识别单个目录或可执行文件，供 `codamend adopt <路径>` 使用。
pub fn identify_path(ctx: &Ctx, path: &Path) -> Vec<Install> {
    #[cfg(unix)]
    {
        let bin = if path.is_file() { path.parent().unwrap_or(path).to_owned() } else { path.join("bin") };
        let names = fs::read_dir(&bin).map(|d| d.flatten().map(|e| e.path()).collect::<Vec<_>>()).unwrap_or_default();
        let found = names.into_iter().filter(|p| p.file_name().and_then(OsStr::to_str).and_then(runtime_of).is_some());
        identify_all(ctx, found.collect(), std::slice::from_ref(&bin), &grounds(ctx, &[]), None, false)
    }
    #[cfg(windows)]
    {
        let (found, bins) = if path.is_file() {
            let parent = path.parent().unwrap_or(path).to_owned();
            (vec![path.to_owned()], vec![parent])
        } else {
            // Windows 上 Node/Python 直接在安装根目录，Java/Go 在 bin 子目录。
            let bins = [path.to_owned(), path.join("bin")];
            let found: Vec<PathBuf> = bins
                .iter()
                .flat_map(|dir| fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()))
                .filter(|p| p.file_name().and_then(OsStr::to_str).and_then(runtime_of).is_some())
                .collect();
            (found, bins.into_iter().filter(|d| d.is_dir()).collect())
        };
        identify_all(ctx, found, &bins, &grounds(ctx, &[]), None, false)
    }
}

/// 管理器真正放东西的地方，见 `owner::grounds`。`more` 是从各个入口的变量里得到的。
fn grounds(ctx: &Ctx, more: &[PathBuf]) -> Vec<PathBuf> {
    let mut all = owner::designated(&|name| sys::env(name).map(PathBuf::from));
    all.extend_from_slice(more);
    all.extend(ctx.state.vouched.iter().filter(|place| place.is_dir()).cloned());
    owner::grounds(&ctx.home, &ctx.state.installs, &all)
}

#[cfg(unix)]
fn identify_all(
    ctx: &Ctx,
    candidates: Vec<PathBuf>,
    path_dirs: &[PathBuf],
    grounds: &[PathBuf],
    only: Option<Runtime>,
    _allow_trampoline_hop: bool,
) -> Vec<Install> {
    // 多个名字可能指向同一个文件，按真实路径归并；任意一个入口可信就算可信。
    let mut unique: BTreeMap<PathBuf, (Runtime, bool)> = BTreeMap::new();
    for path in candidates {
        let Ok(mut real) = fs::canonicalize(&path) else { continue };
        let mut ups = real.ancestors().skip(2);
        if !readable(&real) || ups.next().is_some_and(|root| state::stand_in(root) || is_conda_package(root)) {
            continue;
        }
        if ups.any(is_conda_package) {
            continue;
        }
        let Some(rt) = real.file_name().and_then(OsStr::to_str).and_then(runtime_of) else { continue };
        if only.is_some_and(|want| want != rt) {
            continue;
        }
        // JDK 8 内嵌一份 jre，归到外层的 JDK。
        if rt == Runtime::Java
            && let Some(outer) = real.ancestors().nth(2).filter(|r| r.ends_with("jre")).and_then(Path::parent)
            && outer.join("bin/java").is_file()
        {
            real = fs::canonicalize(outer.join("bin/java")).unwrap_or(real);
        }
        let on_path = path.parent().is_some_and(|d| path_dirs.iter().any(|p| p == d));
        unique.entry(real).or_insert((rt, false)).1 |= on_path;
    }
    // 登记过的，和放进 PATH 的一样可信。
    let known = |exe: &Path| ctx.state.installs.iter().any(|i| i.exe == exe && ctx.vouched(i));
    for (_, (_, sure)) in unique.iter_mut().filter(|(exe, _)| known(exe)) {
        *sure = true;
    }
    let jobs: Vec<_> = unique.into_iter().collect();
    run_identify_pool(ctx, jobs, grounds)
}

#[cfg(windows)]
fn identify_all(
    ctx: &Ctx,
    mut candidates: Vec<PathBuf>,
    path_dirs: &[PathBuf],
    grounds: &[PathBuf],
    only: Option<Runtime>,
    allow_trampoline_hop: bool,
) -> Vec<Install> {
    let mut trusted_dirs: HashSet<String> = HashSet::new();
    for d in path_dirs {
        trusted_dirs.insert(norm_win_key(d));
        if let Some(real_d) = canonical_existing(d) {
            trusted_dirs.insert(norm_win_key(&real_d));
        }
    }

    // 同一安装根目录同一运行时只产出一份 Install（归并 pyenv-win 的 4 个副本、mise 硬链接及 %NVM_SYMLINK%）。
    let mut by_root: BTreeMap<(String, Runtime), (PathBuf, bool)> = BTreeMap::new();
    let mut idx = 0usize;
    while idx < candidates.len() {
        let path = candidates[idx].clone();
        idx += 1;

        if ctx.layout.owns(&path) || is_excluded_win_shim(&path) {
            continue;
        }
        // 处理 WindowsApps 的 0x8000001B 执行别名：绝不打开或执行 !PythonRedirector 占位程序。
        let resolved_candidate = match resolve_windows_apps_alias(&path) {
            WinAppsResolution::NotWindowsApps => path.clone(),
            WinAppsResolution::SkipStubOrRouter => continue,
            WinAppsResolution::RealStorePython(target) => target,
        };
        if let Some(hop_target) = check_uv_trampoline(&resolved_candidate) {
            // uv.Trampoline 本身绝不能当作独立 Python 登记；全盘/快速模式下顺藤把搬家后的真运行时纳入候选。
            if allow_trampoline_hop
                && let Some(target) = hop_target
                && readable(&target)
            {
                if let Some(parent) = path.parent()
                    && trusted_dirs.contains(&norm_win_key(parent))
                    && let Some(target_dir) = target.parent()
                {
                    trusted_dirs.insert(norm_win_key(target_dir));
                }
                candidates.push(target);
            }
            continue;
        }

        let Some(mut real) = canonical_existing(&resolved_candidate) else { continue };
        if !readable(&real)
            || pending(ctx, &real)
            || ctx.layout.owns(&real)
            || is_excluded_win_shim(&real)
            || check_uv_trampoline(&real).is_some()
            || real.ancestors().any(|a| state::stand_in(a) || is_conda_package(a))
        {
            continue;
        }
        let Some(rt) = real.file_name().and_then(OsStr::to_str).and_then(runtime_of) else { continue };
        if only.is_some_and(|want| want != rt) {
            continue;
        }
        // JDK 8 内嵌一份 jre，归到外层的 JDK。
        if rt == Runtime::Java
            && let Some(outer) = real
                .ancestors()
                .nth(2)
                .filter(|r| r.file_name().is_some_and(|n| n.eq_ignore_ascii_case("jre")))
                .and_then(Path::parent)
            && outer.join("bin").join(Runtime::Java.exe_name()).is_file()
        {
            real = canonical_existing(&outer.join("bin").join(Runtime::Java.exe_name())).unwrap_or(real);
        }
        let Some(root) = rt.root_from_exe(&real) else { continue };
        if rt == Runtime::Python && (is_venv(&root) || real.parent().is_some_and(is_venv)) {
            continue;
        }

        let on_path = path.parent().is_some_and(|d| trusted_dirs.contains(&norm_win_key(d)))
            || real.parent().is_some_and(|d| trusted_dirs.contains(&norm_win_key(d)));
        let known = ctx.state.installs.iter().any(|i| {
            (same_path_ci(&i.exe, &real) || (i.runtime == rt && same_path_ci(&i.root, &root))) && ctx.vouched(i)
        });
        let key = (norm_win_key(&root), rt);
        match by_root.get_mut(&key) {
            Some((best_exe, sure)) => {
                *sure |= on_path || known;
                if win_exe_rank(rt, &root, &real) < win_exe_rank(rt, &root, best_exe) {
                    *best_exe = real;
                }
            }
            None => {
                by_root.insert(key, (real, on_path || known));
            }
        }
    }

    let jobs: Vec<(PathBuf, (Runtime, bool))> =
        by_root.into_iter().map(|((_, rt), (exe, sure))| (exe, (rt, sure))).collect();
    run_identify_pool(ctx, jobs, grounds)
}

fn run_identify_pool(ctx: &Ctx, jobs: Vec<(PathBuf, (Runtime, bool))>, grounds: &[PathBuf]) -> Vec<Install> {
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(2, 8);
    let mut installs: Vec<Install> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|t| {
                let jobs = &jobs;
                scope.spawn(move || {
                    jobs.iter()
                        .skip(t)
                        .step_by(threads)
                        .filter_map(|(exe, (rt, sure))| identify(ctx, *rt, exe, *sure, grounds))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
    });
    installs.sort_by(|a, b| {
        a.runtime.cmp(&b.runtime).then_with(|| b.version.cmp(&a.version)).then_with(|| a.exe.cmp(&b.exe))
    });
    installs
}

/// 同目录存在多个副本（如 `pyenv-win` 的 `python.exe`/`python3.exe`/`python312.exe`/`python3.12.exe`）时，
/// 固定优先选择主命令名 `<root>\python.exe`，保证并发扫描下的结果唯一稳定。
#[cfg(windows)]
fn win_exe_rank(rt: Runtime, root: &Path, exe: &Path) -> (u8, String) {
    let want = rt.exe_name();
    let lower_name = exe.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    if same_path_ci(exe, &root.join(want)) {
        (0, lower_name)
    } else if lower_name.eq_ignore_ascii_case(want) {
        (1, lower_name)
    } else {
        (2, lower_name)
    }
}

#[cfg(windows)]
enum WinAppsResolution {
    NotWindowsApps,
    SkipStubOrRouter,
    RealStorePython(PathBuf),
}

#[cfg(windows)]
fn resolve_windows_apps_alias(path: &Path) -> WinAppsResolution {
    let norm = norm_win_key(path);
    let in_user_winapps = norm.contains("/microsoft/windowsapps/");
    if let Some((aumid, target)) = query_app_exec_link_target(path) {
        let aumid_low = aumid.to_ascii_lowercase();
        let target_norm = norm_win_key(&target);
        if aumid_low.ends_with("!pythonredirector")
            || target_norm.ends_with("/appinstallerpythonredirector.exe")
            || aumid_low.starts_with("pythonsoftwarefoundation.pythonmanager_")
            || target_norm.contains("/pythonsoftwarefoundation.pythonmanager_")
        {
            return WinAppsResolution::SkipStubOrRouter;
        }
        if (aumid_low.starts_with("pythonsoftwarefoundation.python.")
            || target_norm.contains("/windowsapps/pythonsoftwarefoundation.python."))
            && target.parent().is_some_and(|dir| dir.join("Lib").is_dir() || has_python_dll(dir))
            && target.is_file()
        {
            return WinAppsResolution::RealStorePython(target);
        }
        return WinAppsResolution::SkipStubOrRouter;
    }
    if in_user_winapps || owner::is_store_stub(path) {
        return WinAppsResolution::SkipStubOrRouter;
    }
    WinAppsResolution::NotWindowsApps
}

/// 识别并排除 Windows 各家版本管理器与包管理器的垫片/路由跳板，防止误登记或垫片互相递归死循环。
#[cfg(windows)]
fn is_excluded_win_shim(exe: &Path) -> bool {
    let norm = norm_win_key(exe);
    // 1. Oracle Java 的 Common Files\Oracle\Java\javapath* 与 java8path*（含解开 Junction 后的 javapath_target_*），
    //    CPython 标准库自带的虚拟环境启动器模板 Lib\venv\scripts\nt\python.exe（缺少 pyvenv.cfg 无法直接运行），
    //    以及任意临时/构建目录下 Bun 生成的 bun-node-* 转发跳板
    if norm.contains("/lib/venv/scripts/")
        || norm.contains("/common files/oracle/java/")
        || exe.components().any(|c| {
            let s = c.as_os_str().to_string_lossy().to_ascii_lowercase();
            s.starts_with("javapath") || s.starts_with("java8path") || s.starts_with("bun-node-")
        })
    {
        return true;
    }

    let Some(dir) = exe.parent() else { return false };
    let dir_name = dir.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();

    // 2. 所有名为 shims 的垫片目录（mise\shims、scoop\shims、pyenv-win\shims、asdf\shims 等）或旁伴 *.shim / mise-shim.exe
    if dir_name == "shims" || dir.join("mise-shim.exe").is_file() || exe.with_extension("shim").is_file() {
        return true;
    }

    // 3. Volta 的 C:\Program Files\Volta（同目录含 volta-shim.exe）及 %LocalAppData%\Volta\bin
    if dir.join("volta-shim.exe").is_file()
        || (dir_name == "bin"
            && dir.parent().and_then(Path::file_name).is_some_and(|p| p.eq_ignore_ascii_case("volta")))
    {
        return true;
    }

    // 4. Chocolatey 的 shimgen 垫片目录（chocolatey\bin 或 %ChocolateyInstall%\bin）
    if dir_name == "bin" {
        if dir.parent().and_then(Path::file_name).is_some_and(|p| p.eq_ignore_ascii_case("chocolatey"))
            || dir.parent().is_some_and(|p| p.join("choco.exe").is_file() || p.join("tools/shimgen.exe").is_file())
        {
            return true;
        }
        if let Some(choco_root) = sys::env("ChocolateyInstall").map(PathBuf::from)
            && same_path_ci(dir, &choco_root.join("bin"))
        {
            return true;
        }
    }

    // 5. 新版 pymanager 管理器自身目录（含 pymanager.json / pymanager.exe）及 %LocalAppData%\Python\bin（伴随 *.__target__）
    if dir.join("pymanager.json").is_file()
        || dir.join("pymanager.exe").is_file()
        || (dir_name == "runtime"
            && dir.parent().is_some_and(|p| p.join("pymanager.json").is_file() || p.join("pymanager.exe").is_file()))
    {
        return true;
    }
    if let Some(fname) = exe.file_name().and_then(OsStr::to_str)
        && dir.join(format!("{fname}.__target__")).is_file()
        && !dir.join("Lib").is_dir()
        && !has_python_dll(dir)
    {
        return true;
    }
    !dir.join("Lib").is_dir()
        && !has_python_dll(dir)
        && fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().to_ascii_lowercase().ends_with(".__target__"))
}

/// 识别 `uv` 在 `.local\bin` 放置的 ~47KB `uv.Trampoline` 启动器（无同目录 `Lib\`/`python3*.dll`，内含 `UV_PYTHON_PATH` 或 `uv.Trampoline`）。
///
/// 返回 `None` 表示不是 `uv` 跳板；返回 `Some(opt_target)` 表示确认是跳板（若成功解析出 `UV_PYTHON_PATH` 则附带真实目标路径）。
#[cfg(windows)]
fn check_uv_trampoline(exe: &Path) -> Option<Option<PathBuf>> {
    let fname = exe.file_name()?.to_str()?;
    if runtime_of(fname) != Some(Runtime::Python) {
        return None;
    }
    let dir = exe.parent()?;
    if dir.join("Lib").is_dir() || has_python_dll(dir) {
        return None;
    }
    let meta = fs::symlink_metadata(exe).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > (4 << 20) {
        return None;
    }
    // 优先解析 PE RT_RCDATA 中的 UV_PYTHON_PATH 资源（纯文件切片解析，零代码执行）。
    if let Some(raw) = pe_named_rcdata(exe, "UV_PYTHON_PATH") {
        let target_text = String::from_utf8_lossy(&raw);
        let cleaned = target_text.trim_matches('\0').trim();
        let target = sys::noted_path(cleaned).filter(|p| p.is_file());
        return Some(target);
    }
    let bytes = sys::read_file(exe)?;
    let utf16_mark: Vec<u8> = "UV_PYTHON_PATH".encode_utf16().flat_map(u16::to_le_bytes).collect();
    let is_trampoline = bytes.windows(b"uv.Trampoline".len()).any(|w| w == b"uv.Trampoline")
        || bytes.windows(b"UV_PYTHON_PATH".len()).any(|w| w == b"UV_PYTHON_PATH")
        || bytes.windows(utf16_mark.len()).any(|w| w == utf16_mark.as_slice());
    is_trampoline.then_some(None)
}

#[cfg(windows)]
fn has_python_dll(dir: &Path) -> bool {
    fs::read_dir(dir).into_iter().flatten().flatten().any(|e| {
        let low = e.file_name().to_string_lossy().to_ascii_lowercase();
        low == "python.dll"
            || low == "python27.dll"
            || (low.starts_with("python3") && low.ends_with(".dll"))
            || (low.starts_with("libpypy3") && low.ends_with(".dll"))
    })
}

fn identify(ctx: &Ctx, rt: Runtime, exe: &Path, on_path: bool, grounds: &[PathBuf]) -> Option<Install> {
    if owner::is_store_stub(exe) {
        return None;
    }
    let arch = query_binary_arch(exe)?;
    let root = rt.root_from_exe(exe)?;
    let guess = static_version(rt, &root, exe);
    let unknown = Version { nums: vec![0], pre: None };
    let shown = guess.clone().unwrap_or_else(|| unknown.clone());
    let managed = ctx.layout.installs();
    let place = Place { managed: &managed, home: &ctx.home, on_path, grounds, installers: &[] };
    let owner = owner::classify(rt, &shown, &root, place);
    let mut install = Install {
        runtime: rt,
        version: shown,
        exe: exe.to_owned(),
        root,
        arch: Some(arch),
        flavor: None,
        owner,
        health: Health::Unverified,
        size: None,
        mtime: Install::stamp(exe).unwrap_or_default(),
    };
    if rt == Runtime::Java {
        install.flavor = java_flavor(&install.root);
    } else if rt == Runtime::Python && install.root.join("conda-meta").is_dir() {
        install.flavor = Some("conda".into());
    }
    let vouched_by_user = ctx
        .state
        .installs
        .iter()
        .any(|i| path_starts_with(&i.exe, exe) && path_starts_with(exe, &i.exe) && ctx.vouched(i));
    // 安全铁律：跟着克隆仓库来（git 跟踪或项目内）且未经用户放入 PATH / 点头确认的程序，一律不运行！
    let tracked_untrusted =
        !on_path && !vouched_by_user && (git::tracks(exe) || owner::stray(&install.root, &ctx.home));
    let trusted = !tracked_untrusted
        && (on_path
            || match install.owner.kind {
                OwnerKind::Managed | OwnerKind::System | OwnerKind::Manager => true,
                OwnerKind::Standalone => owner::installed(&install.root),
                _ => false,
            });
    #[cfg(windows)]
    let rigged_python = rt == Runtime::Python && has_rigged_pth(&install.root, exe);
    #[cfg(unix)]
    let rigged_python = false;

    if trusted && !rigged_python {
        verify(&mut install);
        // 归属里的卸载命令带版本号，运行确认后按真实版本重算。
        if guess.as_ref() != Some(&install.version) {
            install.owner = owner::classify(rt, &install.version, &install.root, place);
        }
    } else if guess.is_none() {
        return None;
    }
    Some(install)
}

/// Windows 下若安装根目录、`Scripts\` 或解释器同目录存在 `*._pth`（或 `Scripts\pyvenv.cfg`），
/// `-I -S` 亦无法阻止其劫持标准库加载或执行 `import` 语句，一律拒绝运行！
#[cfg(windows)]
fn has_rigged_pth(root: &Path, exe: &Path) -> bool {
    let has_in = |dir: &Path, forbid_cfg: bool| {
        fs::read_dir(dir).into_iter().flatten().flatten().any(|e| {
            let low = e.file_name().to_string_lossy().to_ascii_lowercase();
            low.ends_with("._pth") || (forbid_cfg && low == "pyvenv.cfg")
        })
    };
    has_in(root, false)
        || has_in(&root.join("Scripts"), true)
        || has_in(&root.join("bin"), true)
        || exe.parent().is_some_and(|d| d != root && has_in(d, false))
}

/// 不执行程序，仅凭目录里的文件或二进制静态元数据判断版本。
fn static_version(rt: Runtime, root: &Path, exe: &Path) -> Option<Version> {
    let read = |p: &str| sys::read_text(&root.join(p));
    match rt {
        Runtime::Node => {
            let from_header = || {
                let text = read("include/node/node_version.h")?;
                let field = |name: &str| {
                    let line = text.lines().find(|l| l.starts_with(&format!("#define {name} ")))?;
                    line.split_whitespace().nth(2)?.parse::<u64>().ok()
                };
                let nums =
                    vec![field("NODE_MAJOR_VERSION")?, field("NODE_MINOR_VERSION")?, field("NODE_PATCH_VERSION")?];
                Some(Version { nums, pre: None })
            };
            #[cfg(unix)]
            {
                from_header().or_else(|| node_version_in_binary(exe))
            }
            #[cfg(windows)]
            {
                from_header().or_else(|| node_version_in_binary(exe)).or_else(|| pe_version(Runtime::Node, exe))
            }
        }
        Runtime::Java => {
            let from_release = || {
                let text = read("release")?;
                let raw = text.lines().find_map(|l| l.strip_prefix("JAVA_VERSION="))?;
                Version::parse(rt, raw.trim_matches('"'))
            };
            #[cfg(unix)]
            {
                from_release()
            }
            #[cfg(windows)]
            {
                from_release().or_else(|| pe_version(Runtime::Java, exe))
            }
        }
        Runtime::Go => {
            let from_file = || Version::parse(rt, read("VERSION")?.lines().next()?);
            #[cfg(unix)]
            {
                from_file()
            }
            #[cfg(windows)]
            {
                from_file().or_else(|| go_version_in_binary(exe))
            }
        }
        Runtime::Python => {
            let parse_patchlevel = |text: &str| {
                let line = text.lines().find(|l| l.starts_with("#define PY_VERSION "))?;
                Version::parse(rt, line.split('"').nth(1)?)
            };
            let raw_name = exe.file_name()?.to_str()?;
            #[cfg(windows)]
            let lower_name = raw_name.to_ascii_lowercase();
            #[cfg(windows)]
            let stem = lower_name.strip_suffix(".exe").unwrap_or(&lower_name);
            #[cfg(unix)]
            let stem = raw_name;
            let stem = stem.strip_prefix("platform-").unwrap_or(stem);
            let minor = stem.strip_prefix("python").filter(|s| s.contains('.'));
            let unix_header = minor.and_then(|m| parse_patchlevel(&read(&format!("include/python{m}/patchlevel.h"))?));
            #[cfg(unix)]
            {
                unix_header.or_else(|| Version::parse(rt, minor?))
            }
            #[cfg(windows)]
            {
                let win_header = || {
                    read("Include/patchlevel.h")
                        .or_else(|| read("include/patchlevel.h"))
                        .and_then(|t| parse_patchlevel(&t))
                };
                let from_pymanager_json = || {
                    let text = read("__install__.json")?;
                    let val: serde_json::Value = serde_json::from_str(&text).ok()?;
                    for key in ["sort-version", "version", "display-version", "tag"] {
                        if let Some(s) = val.get(key).and_then(serde_json::Value::as_str) {
                            let head = s.split('-').next().unwrap_or(s);
                            if let Some(v) = Version::parse(Runtime::Python, head) {
                                return Some(v);
                            }
                        }
                    }
                    None
                };
                unix_header
                    .or_else(win_header)
                    .or_else(from_pymanager_json)
                    .or_else(|| python_dll_version(root))
                    .or_else(|| pe_version(Runtime::Python, exe))
                    .or_else(|| minor.and_then(|m| Version::parse(rt, m)))
            }
        }
    }
}

/// 从同目录 `python3XX.dll` 提取静态版本：优先读其 PE `VS_VERSION_INFO` 精确补丁版本，缺失时回退读 DLL 文件名中的次版本。
#[cfg(windows)]
fn python_dll_version(root: &Path) -> Option<Version> {
    let mut dlls: Vec<(u64, PathBuf)> = Vec::new();
    for e in fs::read_dir(root).ok()?.flatten() {
        let low = e.file_name().to_string_lossy().to_ascii_lowercase();
        if let Some(digits) = low.strip_prefix("python3").and_then(|s| s.strip_suffix(".dll"))
            && !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_digit())
            && let Ok(minor_num) = digits.parse::<u64>()
        {
            dlls.push((minor_num, e.path()));
        }
    }
    dlls.sort_by_key(|a| std::cmp::Reverse(a.0));
    let (minor_num, dll_path) = dlls.into_iter().next()?;
    pe_version(Runtime::Python, &dll_path).or_else(|| Some(Version { nums: vec![3, minor_num], pre: None }))
}

/// Node 官方二进制内嵌自己的下载地址，里面有完整版本号。
fn node_version_in_binary(exe: &Path) -> Option<Version> {
    const MARK: &[u8] = b"nodejs.org/download/release/v";
    // 官方的一百多 MB。别人仓库里可以有一个看上去几 TB、其实是空的文件。
    let mut file = fs::File::open(exe).ok()?.take(512 << 20);
    let mut buf = vec![0u8; 4 << 20];
    let mut kept = 0;
    loop {
        let n = file.read(&mut buf[kept..]).ok()?;
        if n == 0 {
            return None;
        }
        let have = kept + n;
        if let Some(at) = buf[..have].windows(MARK.len()).position(|w| w == MARK) {
            let tail = &buf[at + MARK.len()..have.min(at + MARK.len() + 24)];
            if tail.contains(&b'/') || have < buf.len() {
                return Version::parse(Runtime::Node, String::from_utf8_lossy(tail).split('/').next()?);
            }
        }
        // 标记可能跨越两次读取，保留末尾一小段继续找。
        kept = have.min(64);
        buf.copy_within(have - kept..have, 0);
    }
}

/// 从 `go.exe` 二进制中免运行提取 Go 版本：优先解析官方 `\xff Go buildinf:` 编译信息头（避免误中二进制前部的帮助文本如 `go1.24`），
/// 若不存在编译信息头再回退扫描 `go1.x.y` 标记。
#[cfg(windows)]
fn go_version_in_binary(exe: &Path) -> Option<Version> {
    const BUILDINFO: &[u8] = b"\xff Go buildinf:";
    let mut file = fs::File::open(exe).ok()?.take(256 << 20);
    let mut buf = vec![0u8; 4 << 20];
    let mut kept = 0;
    let mut fallback: Option<Version> = None;
    loop {
        let n = file.read(&mut buf[kept..]).ok()?;
        if n == 0 {
            return fallback;
        }
        let have = kept + n;
        if let Some(at) = buf[..have].windows(BUILDINFO.len()).position(|w| w == BUILDINFO) {
            let window = &buf[at..have.min(at + 128)];
            if (window.len() >= 40 || have < buf.len())
                && let Some(v) = extract_go_tag(&window[BUILDINFO.len()..])
            {
                return Some(v);
            }
        }
        if fallback.is_none() {
            fallback = extract_go_tag(&buf[..have]);
        }
        kept = have.min(128);
        buf.copy_within(have - kept..have, 0);
    }
}

#[cfg(windows)]
fn extract_go_tag(slice: &[u8]) -> Option<Version> {
    for (idx, w) in slice.windows(4).enumerate() {
        if w != b"go1." {
            continue;
        }
        if idx > 0 {
            let prev = slice[idx - 1];
            if prev.is_ascii_alphanumeric() || matches!(prev, b'.' | b'-' | b'_' | b'/') {
                continue;
            }
        }
        let rest = &slice[idx..slice.len().min(idx + 24)];
        let len = rest.iter().take_while(|&&b| b.is_ascii_digit() || b == b'.' || b.is_ascii_lowercase()).count();
        let candidate = std::str::from_utf8(&rest[..len]).ok()?;
        let after_prefix = candidate.strip_prefix("go1.")?;
        if after_prefix.starts_with(|c: char| c.is_ascii_digit())
            && let Some(v) = Version::parse(Runtime::Go, candidate)
            && v.nums.len() >= 2
        {
            return Some(v);
        }
    }
    None
}

/// 纯切片解析 PE `.rsrc` 节中的 `RT_VERSION` (`VS_VERSION_INFO`)，零 `LoadLibrary`、零代码执行。
#[cfg(windows)]
fn pe_version(rt: Runtime, path: &Path) -> Option<Version> {
    let data = pe_version_resource(path)?;
    // Java 8 的 ProductVersion 字符串形如 8.0.2020.8（update*10），而 VS_FIXEDFILEINFO 中是准确的 8.0.202.8，故 Java 优先取 FIXEDFILEINFO。
    if rt == Runtime::Java {
        return parse_vs_fixed_file_info(rt, &data).or_else(|| parse_vs_string_version(rt, &data));
    }
    parse_vs_string_version(rt, &data).or_else(|| parse_vs_fixed_file_info(rt, &data))
}

#[cfg(windows)]
fn parse_vs_fixed_file_info(rt: Runtime, data: &[u8]) -> Option<Version> {
    const SIG: [u8; 4] = [0xBD, 0x04, 0xEF, 0xFE];
    let at = data.windows(4).position(|w| w == SIG)?;
    let info = data.get(at..at + 24)?;
    let file_ms = u32::from_le_bytes([info[8], info[9], info[10], info[11]]);
    let file_ls = u32::from_le_bytes([info[12], info[13], info[14], info[15]]);
    let prod_ms = u32::from_le_bytes([info[16], info[17], info[18], info[19]]);
    let prod_ls = u32::from_le_bytes([info[20], info[21], info[22], info[23]]);
    let (ms, ls) = if file_ms != 0 { (file_ms, file_ls) } else { (prod_ms, prod_ls) };
    if ms == 0 {
        return None;
    }
    let mut major = u64::from(ms >> 16);
    let mut minor = u64::from(ms & 0xFFFF);
    let mut patch = u64::from(ls >> 16);
    if rt == Runtime::Java && major == 1 && minor >= 5 {
        major = minor;
        minor = patch;
        patch = u64::from(ls & 0xFFFF);
    } else if rt == Runtime::Python && patch >= 1000 {
        // CPython PC/python_ver_rc.h: FIELD3 = PY_MICRO_VERSION*1000 + LEVEL*10 + SERIAL（如 3.12.10 -> 10150）。
        patch /= 1000;
    }
    Some(Version { nums: vec![major, minor, patch], pre: None })
}

#[cfg(windows)]
fn parse_vs_string_version(rt: Runtime, data: &[u8]) -> Option<Version> {
    for key in ["ProductVersion", "FileVersion"] {
        let key_u16: Vec<u8> = key.encode_utf16().chain(std::iter::once(0)).flat_map(u16::to_le_bytes).collect();
        let mut pos = 0usize;
        while pos + 6 + key_u16.len() <= data.len() {
            let Some(rel) = data[pos..].windows(key_u16.len()).position(|w| w == key_u16.as_slice()) else { break };
            let key_at = pos + rel;
            pos = key_at + 2;
            if key_at < 6 || !key_at.is_multiple_of(2) {
                continue;
            }
            let hdr = key_at - 6;
            let val_chars = u16::from_le_bytes([data[hdr + 2], data[hdr + 3]]) as usize;
            let val_type = u16::from_le_bytes([data[hdr + 4], data[hdr + 5]]);
            if val_type != 1 || val_chars == 0 || val_chars > 64 {
                continue;
            }
            let val_off = (key_at + key_u16.len() + 3) & !3;
            let Some(raw_val) = data.get(val_off..val_off + val_chars * 2) else { continue };
            let mut u16s = Vec::with_capacity(val_chars);
            for &c in raw_val.as_chunks::<2>().0 {
                let u = u16::from_le_bytes(c);
                if u == 0 {
                    break;
                }
                u16s.push(u);
            }
            let text = String::from_utf16(&u16s).ok()?;
            let trimmed = text.trim();
            if let Some(mut v) = Version::parse(rt, trimmed) {
                if v.nums.len() == 4 && v.nums[3] == 0 {
                    v.nums.pop();
                }
                if v.major() > 0 {
                    return Some(v);
                }
            }
        }
    }
    None
}

#[cfg(windows)]
struct PeRsrcSection {
    rsrc_rva: u32,
    sec_va: u32,
    bytes: Vec<u8>,
}

#[cfg(windows)]
fn read_pe_rsrc_section(path: &Path) -> Option<PeRsrcSection> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() < 96 {
        return None;
    }
    let mut file = fs::File::open(path).ok()?;
    let mut head = vec![0u8; 4096];
    let n = file.read(&mut head).ok()?;
    head.truncate(n);
    if head.get(0..2) != Some(b"MZ") {
        return None;
    }
    let pe = u32::from_le_bytes(head.get(0x3C..0x40)?.try_into().ok()?) as usize;
    let sig = head.get(pe..pe + 4)?;
    if sig != b"PE\0\0" {
        return None;
    }
    let coff = pe + 4;
    let num_sections = u16::from_le_bytes(head.get(coff + 2..coff + 4)?.try_into().ok()?) as usize;
    let opt_size = u16::from_le_bytes(head.get(coff + 16..coff + 18)?.try_into().ok()?) as usize;
    if num_sections == 0 || num_sections > 96 || opt_size < 96 {
        return None;
    }
    let opt = pe + 24;
    let magic = u16::from_le_bytes(head.get(opt..opt + 2)?.try_into().ok()?);
    let (num_dd_off, dd_off) = match magic {
        0x010B => (opt + 92, opt + 96),
        0x020B => (opt + 108, opt + 112),
        _ => return None,
    };
    let num_dd = u32::from_le_bytes(head.get(num_dd_off..num_dd_off + 4)?.try_into().ok()?);
    if num_dd <= 2 {
        return None;
    }
    let rsrc_dd = dd_off + 2 * 8;
    let rsrc_rva = u32::from_le_bytes(head.get(rsrc_dd..rsrc_dd + 4)?.try_into().ok()?);
    let rsrc_size = u32::from_le_bytes(head.get(rsrc_dd + 4..rsrc_dd + 8)?.try_into().ok()?);
    if rsrc_rva == 0 || rsrc_size == 0 {
        return None;
    }
    let sec_table = opt + opt_size;
    let needed = sec_table.checked_add(num_sections * 40)?;
    if needed > head.len() {
        head.resize(needed, 0);
        file.seek(SeekFrom::Start(0)).ok()?;
        file.read_exact(&mut head).ok()?;
    }
    for i in 0..num_sections {
        let s = sec_table + i * 40;
        let vsize = u32::from_le_bytes(head.get(s + 8..s + 12)?.try_into().ok()?);
        let va = u32::from_le_bytes(head.get(s + 12..s + 16)?.try_into().ok()?);
        let raw_size = u32::from_le_bytes(head.get(s + 16..s + 20)?.try_into().ok()?);
        let raw_ptr = u32::from_le_bytes(head.get(s + 20..s + 24)?.try_into().ok()?);
        let span = vsize.max(raw_size);
        if rsrc_rva >= va && rsrc_rva < va.saturating_add(span) {
            let cap = (raw_size as usize).min(16 << 20);
            if cap < 16 {
                return None;
            }
            file.seek(SeekFrom::Start(u64::from(raw_ptr))).ok()?;
            let mut bytes = vec![0u8; cap];
            let got = file.read(&mut bytes).ok()?;
            bytes.truncate(got);
            return Some(PeRsrcSection { rsrc_rva, sec_va: va, bytes });
        }
    }
    None
}

#[cfg(windows)]
fn pe_version_resource(path: &Path) -> Option<Vec<u8>> {
    const RT_VERSION: u32 = 16;
    let sec = read_pe_rsrc_section(path)?;
    let root_off = usize::try_from(sec.rsrc_rva.checked_sub(sec.sec_va)?).ok()?;
    let lvl2 = find_rsrc_entry(&sec.bytes, root_off, root_off, RsrcQuery::Id(RT_VERSION))?;
    let lvl2_off = root_off.checked_add(usize::try_from(lvl2 & 0x7FFF_FFFF).ok()?)?;
    if lvl2 & 0x8000_0000 == 0 {
        return None;
    }
    let lvl3 = find_rsrc_entry(&sec.bytes, root_off, lvl2_off, RsrcQuery::First)?;
    let lvl3_off = root_off.checked_add(usize::try_from(lvl3 & 0x7FFF_FFFF).ok()?)?;
    if lvl3 & 0x8000_0000 == 0 {
        return None;
    }
    let data_entry = find_rsrc_entry(&sec.bytes, root_off, lvl3_off, RsrcQuery::First)?;
    if data_entry & 0x8000_0000 != 0 {
        return None;
    }
    extract_rsrc_data(&sec, root_off.checked_add(usize::try_from(data_entry).ok()?)?)
}

#[cfg(windows)]
fn pe_named_rcdata(path: &Path, name: &str) -> Option<Vec<u8>> {
    const RT_RCDATA: u32 = 10;
    let sec = read_pe_rsrc_section(path)?;
    let root_off = usize::try_from(sec.rsrc_rva.checked_sub(sec.sec_va)?).ok()?;
    let lvl2 = find_rsrc_entry(&sec.bytes, root_off, root_off, RsrcQuery::Id(RT_RCDATA))?;
    if lvl2 & 0x8000_0000 == 0 {
        return None;
    }
    let lvl2_off = root_off.checked_add(usize::try_from(lvl2 & 0x7FFF_FFFF).ok()?)?;
    let lvl3 = find_rsrc_entry(&sec.bytes, root_off, lvl2_off, RsrcQuery::Name(name))?;
    if lvl3 & 0x8000_0000 == 0 {
        return None;
    }
    let lvl3_off = root_off.checked_add(usize::try_from(lvl3 & 0x7FFF_FFFF).ok()?)?;
    let data_entry = find_rsrc_entry(&sec.bytes, root_off, lvl3_off, RsrcQuery::First)?;
    if data_entry & 0x8000_0000 != 0 {
        return None;
    }
    extract_rsrc_data(&sec, root_off.checked_add(usize::try_from(data_entry).ok()?)?)
}

#[cfg(windows)]
enum RsrcQuery<'a> {
    First,
    Id(u32),
    Name(&'a str),
}

#[cfg(windows)]
fn find_rsrc_entry(bytes: &[u8], root_off: usize, dir_off: usize, query: RsrcQuery<'_>) -> Option<u32> {
    let named = u16::from_le_bytes(bytes.get(dir_off + 12..dir_off + 14)?.try_into().ok()?) as usize;
    let ids = u16::from_le_bytes(bytes.get(dir_off + 14..dir_off + 16)?.try_into().ok()?) as usize;
    let total = named.checked_add(ids)?.min(512);
    for i in 0..total {
        let e = dir_off.checked_add(16 + i * 8)?;
        let name_or_id = u32::from_le_bytes(bytes.get(e..e + 4)?.try_into().ok()?);
        let offset_to_data = u32::from_le_bytes(bytes.get(e + 4..e + 8)?.try_into().ok()?);
        match query {
            RsrcQuery::First => return Some(offset_to_data),
            RsrcQuery::Id(want) if name_or_id & 0x8000_0000 == 0 && (name_or_id & 0xFFFF) == want => {
                return Some(offset_to_data);
            }
            RsrcQuery::Name(want) if name_or_id & 0x8000_0000 != 0 => {
                let s_off = root_off.checked_add(usize::try_from(name_or_id & 0x7FFF_FFFF).ok()?)?;
                let char_len = u16::from_le_bytes(bytes.get(s_off..s_off + 2)?.try_into().ok()?) as usize;
                let raw = bytes.get(s_off + 2..s_off + 2 + char_len * 2)?;
                let got: String = raw
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&c| char::from_u32(u32::from(u16::from_le_bytes(c))).unwrap_or('\u{FFFD}'))
                    .collect();
                if got.eq_ignore_ascii_case(want) {
                    return Some(offset_to_data);
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(windows)]
fn extract_rsrc_data(sec: &PeRsrcSection, entry_off: usize) -> Option<Vec<u8>> {
    let data_rva = u32::from_le_bytes(sec.bytes.get(entry_off..entry_off + 4)?.try_into().ok()?);
    let size =
        usize::try_from(u32::from_le_bytes(sec.bytes.get(entry_off + 4..entry_off + 8)?.try_into().ok()?)).ok()?;
    let start = usize::try_from(data_rva.checked_sub(sec.sec_va)?).ok()?;
    Some(sec.bytes.get(start..start.checked_add(size)?)?.to_vec())
}

fn java_flavor(root: &Path) -> Option<String> {
    let text = sys::read_text(&root.join("release")).unwrap_or_default();
    let vendor = text.lines().find_map(|l| l.strip_prefix("IMPLEMENTOR=")).map(|v| v.trim_matches('"').to_owned());
    // 会原样显示出来，不像个名字的不要。
    let vendor = vendor.filter(|v| v.len() <= 40 && v.chars().all(|c| c == ' ' || c.is_ascii_graphic()));
    let vendor = vendor.map(|v| match v.as_str() {
        "Eclipse Adoptium" => "Temurin".to_owned(),
        "Azul Systems, Inc." => "Zulu".to_owned(),
        "Amazon.com Inc." => "Corretto".to_owned(),
        "Oracle Corporation" => "Oracle".to_owned(),
        _ => v,
    });
    let has_javac = root.join("bin/javac").exists() || root.join("bin/javac.exe").exists();
    let jre = (!has_javac).then(|| "JRE".to_owned());
    let parts: Vec<String> = vendor.into_iter().chain(jre).collect();
    (!parts.is_empty()).then(|| parts.join(" "))
}

#[cfg(test)]
static EXECUTED_BINARIES: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// 在干净环境里运行，避免 NODE_OPTIONS、PYTHONHOME 之类的污染影响判断。
#[cfg(unix)]
fn clean(exe: &Path, args: &[&str]) -> Command {
    #[cfg(test)]
    EXECUTED_BINARIES.lock().unwrap_or_else(|e| e.into_inner()).push(exe.to_owned());
    let mut cmd = Command::new(exe);
    cmd.args(args).env_clear().env("PATH", "/usr/bin:/bin").env("HOME", "/nonexistent").env("GOTOOLCHAIN", "local");
    cmd.current_dir("/");
    cmd
}

/// 在干净环境里运行（Windows 下保留 `SystemRoot`/`SystemDrive` 以确保系统 DLL 与 Winsock/TLS 正常初始化）。
#[cfg(windows)]
fn clean(exe: &Path, args: &[&str]) -> Command {
    #[cfg(test)]
    EXECUTED_BINARIES.lock().unwrap_or_else(|e| e.into_inner()).push(exe.to_owned());
    let sys_root = std::env::var_os("SystemRoot")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let sys_drive =
        std::env::var_os("SystemDrive").filter(|v| !v.is_empty()).unwrap_or_else(|| std::ffi::OsString::from("C:"));
    let sys32 = sys_root.join("System32");
    let mut clean_path = format!("{};{}", sys32.display(), sys_root.display());
    if let Some(dir) = exe.parent()
        && dir.join("conda-meta").is_dir()
    {
        // 旧版 conda 在 Windows 上依赖 <root>\Library\bin 加载 libssl/sqlite3/zlib 动态库。
        clean_path = format!("{};{clean_path}", dir.join("Library/bin").display());
    }
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .env_clear()
        .env("SystemRoot", &sys_root)
        .env("SystemDrive", &sys_drive)
        .env("PATH", clean_path)
        .env("GOTOOLCHAIN", "local")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PYTHONNOUSERSITE", "1");
    if sys32.is_dir() {
        cmd.current_dir(&sys32);
    }
    cmd
}

/// 刚下载好的程序第一次启动。
///
/// 内容已经核对过，慢不代表坏：Python 要先编译标准库，忙碌的虚拟机上可能要几十秒。编译的结果会留下，之后就快了。
pub fn first_run(rt: Runtime, exe: &Path) -> Result<Captured, String> {
    #[cfg(windows)]
    if rt == Runtime::Python
        && let Some(root) = rt.root_from_exe(exe)
        && has_rigged_pth(&root, exe)
    {
        return Err("检测到 *._pth 启动篡改文件，拒绝运行".into());
    }
    let args = if rt == Runtime::Python { PYTHON_ARGS } else { version_args(rt) };
    query_capture_within(&mut clean(exe, args), Duration::from_secs(120))
}

/// 让它报出版本的参数。
fn version_args(rt: Runtime) -> &'static [&'static str] {
    match rt {
        Runtime::Node => &["--version"],
        #[cfg(unix)]
        Runtime::Python => &["--version"],
        #[cfg(windows)]
        Runtime::Python => &["-I", "-S", "--version"],
        Runtime::Java => &["-version"],
        Runtime::Go => &["version"],
    }
}

/// 运行一次并读出它自报的版本；`env` 为空时用干净环境。
///
/// 在家目录里运行：终端一打开就在那里，pyenv、asdf 也会看那里的版本文件。
pub fn version_of(rt: Runtime, exe: &Path, env: Option<&BTreeMap<String, String>>) -> Option<Version> {
    #[cfg(windows)]
    if rt == Runtime::Python
        && let Some(root) = rt.root_from_exe(exe)
        && has_rigged_pth(&root, exe)
    {
        return None;
    }
    let args = version_args(rt);
    let out = match env {
        None => query_capture_within(&mut clean(exe, args), Duration::from_secs(20)),
        Some(env) => {
            #[cfg(test)]
            EXECUTED_BINARIES.lock().unwrap_or_else(|e| e.into_inner()).push(exe.to_owned());
            let mut cmd = Command::new(exe);
            query_capture_within(
                cmd.args(args).env_clear().envs(env).current_dir(sys::start_dir(env)),
                Duration::from_secs(20),
            )
        }
    }
    .ok()?;
    out.ok.then(|| self_report(rt, &out)).flatten()
}

pub(crate) fn self_report(rt: Runtime, out: &Captured) -> Option<Version> {
    let text = format!("{}\n{}", out.stdout, out.stderr);
    let raw = match rt {
        Runtime::Node => out.stdout.lines().next(),
        Runtime::Python => text.split_whitespace().nth(1),
        Runtime::Java => text.split('"').nth(1),
        Runtime::Go => text.split_whitespace().nth(2),
    };
    Version::parse(rt, raw?)
}

/// 试跑 Python 3：报出版本和实现，再列出缺失的模块。`_ssl` 这类是 C 扩展，编译 Python 时缺依赖就会没有。
#[cfg(unix)]
const PYTHON_ARGS: &[&str] = &[
    // 只是看看，不在别人的目录里留下 .pyc。
    "-B",
    "-I",
    "-c",
    "import sys,importlib.util as u;\
print(sys.version.split()[0],sys.implementation.name,\
*['no-'+n for m,n in [('_ssl','ssl'),('_sqlite3','sqlite3'),('zlib','zlib'),('_ctypes','ctypes'),\
('ensurepip','venv'),('pip','pip')] if u.find_spec(m) is None])",
];

/// Windows 试跑 Python 3：强制带 `-I -S` 阻断 `site` 模块执行任何 `.pth` 钩子，仅将 `purelib` 纯路径加入 `sys.path` 检查 `pip`。
#[cfg(windows)]
const PYTHON_ARGS: &[&str] = &[
    "-B",
    "-I",
    "-S",
    "-c",
    "import sys,sysconfig,importlib.util as u;\
p=sysconfig.get_path('purelib');p and sys.path.append(p);\
print(sys.version.split()[0],sys.implementation.name,\
*['no-'+n for m,n in [('_ssl','ssl'),('_sqlite3','sqlite3'),('zlib','zlib'),('_ctypes','ctypes'),\
('ensurepip','venv'),('pip','pip')] if u.find_spec(m) is None])",
];

pub fn note_text(code: &str) -> &str {
    match code {
        "no-ssl" => "缺 ssl，pip 无法联网",
        "no-sqlite3" => "缺 sqlite3",
        "no-zlib" => "缺 zlib",
        "no-ctypes" => "缺 ctypes",
        "no-venv" => "建不了虚拟环境（缺 ensurepip）",
        "no-pip" => "没有 pip",
        "no-npm" => "没有 npm",
        other => other,
    }
}

fn verify(install: &mut Install) {
    let rt = install.runtime;
    #[cfg(windows)]
    if rt == Runtime::Python && has_rigged_pth(&install.root, &install.exe) {
        return;
    }
    let old_python = rt == Runtime::Python && install.version.major() == 2;
    let args = if rt == Runtime::Python && !old_python {
        PYTHON_ARGS
    } else if rt == Runtime::Python {
        &["-E", "-S", "--version"]
    } else {
        version_args(rt)
    };
    let out = match query_capture_within(&mut clean(&install.exe, args), Duration::from_secs(20)) {
        Ok(out) => out,
        Err(reason) => {
            install.health = Health::Broken { reason };
            return;
        }
    };
    if !out.ok {
        let reason = out.stderr.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("启动后异常退出");
        install.health = Health::Broken { reason: reason.trim().chars().take(160).collect() };
        return;
    }
    let mut notes = Vec::new();
    let version = if rt == Runtime::Python && !old_python {
        let mut words = out.stdout.split_whitespace().map(str::to_owned);
        let version = words.next().and_then(|v| Version::parse(rt, &v));
        if words.next().is_some_and(|name| name != "cpython") {
            install.flavor = Some("PyPy".into());
        }
        notes.extend(words);
        version
    } else {
        if rt == Runtime::Node && !install.tool("npm").exists() {
            notes.push("no-npm".to_owned());
        }
        self_report(rt, &out)
    };
    match version {
        Some(v) => {
            install.version = v;
            install.health = Health::Ok { notes };
        }
        None => install.health = Health::Broken { reason: "能启动但报不出版本号".into() },
    }
}

/// 只读扫描 Windows 注册表（三处 `Uninstall`、三处 PEP 514 `Software\Python`、`Software\Node.js`、
/// `Software\JavaSoft`、`Software\Eclipse Adoptium`、`Software\Microsoft\JDK`、`HKCU\Software\GoProgrammingLanguage`），
/// 补充自定义盘符或非标准路径下的运行时候选集（归属与卸载命令交由 `owner::classify` 统一判定）。
#[cfg(windows)]
fn discover_from_registry(reg_root: &crate::win::registry::RegRoot, only: Option<Runtime>) -> Vec<PathBuf> {
    use crate::win::registry::{PYTHON_PEP514_SUBKEYS, RegHive, RegType, RegValue, UNINSTALL_SUBKEYS};

    let want = |rt: Runtime| only.is_none_or(|o| o == rt);
    let mut candidates = Vec::new();

    fn push_root_exes(candidates: &mut Vec<PathBuf>, only: Option<Runtime>, dir: &Path, hint: Option<Runtime>) {
        let rts: &[Runtime] = match &hint {
            Some(rt) => std::slice::from_ref(rt),
            None => &Runtime::ALL,
        };
        for &rt in rts {
            if only.is_none_or(|o| o == rt) {
                for cand in rt.exe_candidates(dir) {
                    if cand.is_file() {
                        candidates.push(cand);
                    }
                }
            }
        }
    }

    // 1. Software\Node.js -> InstallPath & Version（供官方 Node .msi 空 InstallLocation 回退关联）
    let mut node_paths: Vec<(RegHive, Option<String>, PathBuf)> = Vec::new();
    for (hive, subkey) in [
        (RegHive::Hklm, r"Software\Node.js"),
        (RegHive::Hklm, r"Software\WOW6432Node\Node.js"),
        (RegHive::Hkcu, r"Software\Node.js"),
    ] {
        let vals = query_reg_values(reg_root, hive, subkey);
        if let Some(dir) = reg_path(&vals, "InstallPath") {
            push_root_exes(&mut candidates, only, &dir, Some(Runtime::Node));
            node_paths.push((hive, reg_str(&vals, "Version"), dir));
        }
    }

    // 2. 三处 PEP 514 Software\Python\<Company>\<Tag>\InstallPath
    struct Pep514Core {
        hive: RegHive,
        tag: String,
        exe_feature_ver: Option<String>,
        install_dir: PathBuf,
    }
    let mut pep514_cores: Vec<Pep514Core> = Vec::new();
    for &(hive, base_sub) in PYTHON_PEP514_SUBKEYS {
        for company in query_reg_subkeys(reg_root, hive, base_sub) {
            if company.eq_ignore_ascii_case("PyLauncher") {
                continue;
            }
            let comp_sub = format!(r"{base_sub}\{company}");
            for tag in query_reg_subkeys(reg_root, hive, &comp_sub) {
                let tag_sub = format!(r"{comp_sub}\{tag}");
                let ip_sub = format!(r"{tag_sub}\InstallPath");
                let ip_vals = query_reg_values(reg_root, hive, &ip_sub);
                if want(Runtime::Python)
                    && let Some(exe) = reg_path(&ip_vals, "ExecutablePath")
                    && exe.is_file()
                {
                    candidates.push(exe);
                }
                if let Some(dir) = reg_default_path(&ip_vals).or_else(|| reg_path(&ip_vals, "InstallPath")) {
                    push_root_exes(&mut candidates, only, &dir, Some(Runtime::Python));
                    if company.eq_ignore_ascii_case("PythonCore") {
                        let tag_vals = query_reg_values(reg_root, hive, &tag_sub);
                        if !reg_flag_one(&tag_vals, "ManagedByPyManager") {
                            let feat_vals = query_reg_values(reg_root, hive, &format!(r"{tag_sub}\InstalledFeatures"));
                            pep514_cores.push(Pep514Core {
                                hive,
                                tag: tag.clone(),
                                exe_feature_ver: reg_str(&feat_vals, "exe"),
                                install_dir: dir,
                            });
                        }
                    }
                }
            }
        }
    }

    // 3. Java 专属注册表键：JavaSoft、Eclipse Adoptium（及历史键名）、Microsoft\JDK
    for (hive, vendor_root) in [
        (RegHive::Hklm, r"Software\JavaSoft"),
        (RegHive::Hklm, r"Software\WOW6432Node\JavaSoft"),
        (RegHive::Hkcu, r"Software\JavaSoft"),
    ] {
        for kind in ["JDK", "JRE", "Java Development Kit", "Java Runtime Environment"] {
            let kind_sub = format!(r"{vendor_root}\{kind}");
            for ver in query_reg_subkeys(reg_root, hive, &kind_sub) {
                let ver_sub = format!(r"{kind_sub}\{ver}");
                let vals = query_reg_values(reg_root, hive, &ver_sub);
                if let Some(dir) = reg_path(&vals, "JavaHome") {
                    push_root_exes(&mut candidates, only, &dir, Some(Runtime::Java));
                }
                let msi_vals = query_reg_values(reg_root, hive, &format!(r"{ver_sub}\MSI"));
                if let Some(dir) = reg_path(&msi_vals, "INSTALLDIR").or_else(|| reg_path(&msi_vals, "Path")) {
                    push_root_exes(&mut candidates, only, &dir, Some(Runtime::Java));
                }
            }
        }
    }

    for (hive, vendor_root) in [
        (RegHive::Hklm, r"Software\Eclipse Adoptium"),
        (RegHive::Hklm, r"Software\WOW6432Node\Eclipse Adoptium"),
        (RegHive::Hkcu, r"Software\Eclipse Adoptium"),
        (RegHive::Hklm, r"Software\Eclipse Foundation"),
        (RegHive::Hkcu, r"Software\Eclipse Foundation"),
        (RegHive::Hklm, r"Software\AdoptOpenJDK"),
        (RegHive::Hkcu, r"Software\AdoptOpenJDK"),
    ] {
        for kind in ["JDK", "JRE"] {
            let kind_sub = format!(r"{vendor_root}\{kind}");
            for ver in query_reg_subkeys(reg_root, hive, &kind_sub) {
                let ver_sub = format!(r"{kind_sub}\{ver}");
                let ver_vals = query_reg_values(reg_root, hive, &ver_sub);
                if let Some(dir) = reg_path(&ver_vals, "Path").or_else(|| reg_path(&ver_vals, "JavaHome")) {
                    push_root_exes(&mut candidates, only, &dir, Some(Runtime::Java));
                }
                for jvm in query_reg_subkeys(reg_root, hive, &ver_sub) {
                    let msi_sub = format!(r"{ver_sub}\{jvm}\MSI");
                    let msi_vals = query_reg_values(reg_root, hive, &msi_sub);
                    if let Some(dir) = reg_path(&msi_vals, "Path").or_else(|| reg_path(&msi_vals, "INSTALLDIR")) {
                        push_root_exes(&mut candidates, only, &dir, Some(Runtime::Java));
                    }
                }
            }
        }
    }

    for (hive, ms_root) in [
        (RegHive::Hklm, r"Software\Microsoft\JDK"),
        (RegHive::Hklm, r"Software\WOW6432Node\Microsoft\JDK"),
        (RegHive::Hkcu, r"Software\Microsoft\JDK"),
    ] {
        for ver in query_reg_subkeys(reg_root, hive, ms_root) {
            let ver_sub = format!(r"{ms_root}\{ver}");
            let ver_vals = query_reg_values(reg_root, hive, &ver_sub);
            if let Some(dir) = reg_path(&ver_vals, "Path").or_else(|| reg_path(&ver_vals, "JavaHome")) {
                push_root_exes(&mut candidates, only, &dir, Some(Runtime::Java));
            }
            for jvm in query_reg_subkeys(reg_root, hive, &ver_sub) {
                let msi_vals = query_reg_values(reg_root, hive, &format!(r"{ver_sub}\{jvm}\MSI"));
                if let Some(dir) = reg_path(&msi_vals, "Path").or_else(|| reg_path(&msi_vals, "INSTALLDIR")) {
                    push_root_exes(&mut candidates, only, &dir, Some(Runtime::Java));
                }
            }
        }
    }

    // 4. Go 专属注册表键：HKCU\Software\GoProgrammingLanguage -> installLocation
    for hive in [RegHive::Hkcu, RegHive::Hklm] {
        let vals = query_reg_values(reg_root, hive, r"Software\GoProgrammingLanguage");
        if let Some(dir) = reg_path(&vals, "installLocation") {
            push_root_exes(&mut candidates, only, &dir, Some(Runtime::Go));
        }
    }

    // 5. 三处 Uninstall（必须跳过 SystemComponent == 1 的子 MSI / 更新器！）
    for &(hive, uninstall_sub) in UNINSTALL_SUBKEYS {
        for key_name in query_reg_subkeys(reg_root, hive, uninstall_sub) {
            let sub = format!(r"{uninstall_sub}\{key_name}");
            let vals = query_reg_values(reg_root, hive, &sub);
            if reg_flag_one(&vals, "SystemComponent") || reg_flag_one(&vals, "NoRemove") {
                continue;
            }
            let display_name = reg_str(&vals, "DisplayName").unwrap_or_default();
            if display_name.eq_ignore_ascii_case("Python Install Manager")
                || display_name.eq_ignore_ascii_case("Python Launcher")
            {
                continue;
            }
            let display_version = reg_str(&vals, "DisplayVersion");
            let publisher = reg_str(&vals, "Publisher");
            let uninstall_string = reg_str(&vals, "QuietUninstallString").or_else(|| reg_str(&vals, "UninstallString"));

            let mut loc = reg_path(&vals, "InstallLocation");
            if loc.is_none() && display_name.to_ascii_lowercase().starts_with("node.js") {
                loc = node_paths
                    .iter()
                    .find(|(h, v, _)| *h == hive && (*v == display_version || v.is_none()))
                    .or_else(|| node_paths.first())
                    .map(|(_, _, p)| p.clone());
            }
            if loc.is_none() {
                if let Some(bpk) = reg_str(&vals, "BundleProviderKey")
                    && let Some(win_ver) = bpk.strip_prefix("CPython-").or_else(|| bpk.strip_prefix("cpython-"))
                {
                    loc = pep514_cores
                        .iter()
                        .find(|c| c.hive == hive && c.tag.eq_ignore_ascii_case(win_ver))
                        .or_else(|| pep514_cores.iter().find(|c| c.tag.eq_ignore_ascii_case(win_ver)))
                        .map(|c| c.install_dir.clone());
                } else if publisher.as_deref().is_some_and(|p| p.eq_ignore_ascii_case("Python Software Foundation"))
                    && display_version.is_some()
                {
                    loc = pep514_cores
                        .iter()
                        .find(|c| c.exe_feature_ver == display_version)
                        .map(|c| c.install_dir.clone());
                }
            }
            if loc.is_none()
                && let Some(raw_uninst) = uninstall_string.as_deref()
                && let Some(uninst_exe) = extract_quoted_or_plain_exe(raw_uninst)
                && uninst_exe
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().to_ascii_lowercase().starts_with("uninstall-"))
            {
                loc = uninst_exe.parent().map(Path::to_owned);
            }

            let Some(install_dir) = loc else { continue };
            let real_dir = sys::real_path(&install_dir);
            push_root_exes(&mut candidates, only, &real_dir, None);
        }
    }

    fn reg_flag_one(map: &BTreeMap<String, RegValue>, key: &str) -> bool {
        let Some((_, val)) = map.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)) else { return false };
        if let Some(raw) = val.raw_bytes.as_deref()
            && raw.len() == 4
            && u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) == 1
        {
            return true;
        }
        let t = val.text.trim();
        t == "1" || t.eq_ignore_ascii_case("0x1") || t.eq_ignore_ascii_case("0x00000001")
    }

    fn reg_str(map: &BTreeMap<String, RegValue>, key: &str) -> Option<String> {
        let (_, val) = map.iter().find(|(k, _)| k.eq_ignore_ascii_case(key))?;
        let text = if val.kind == RegType::ExpandSz { expand_win_vars(&val.text) } else { val.text.clone() };
        let trimmed = text.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    }

    fn reg_path(map: &BTreeMap<String, RegValue>, key: &str) -> Option<PathBuf> {
        let raw = reg_str(map, key)?;
        let unquoted = raw.trim_matches('"').trim();
        sys::noted_path(unquoted)
    }

    fn reg_default_path(map: &BTreeMap<String, RegValue>) -> Option<PathBuf> {
        reg_path(map, "").or_else(|| reg_path(map, "(Default)"))
    }

    fn extract_quoted_or_plain_exe(cmd: &str) -> Option<PathBuf> {
        let trimmed = cmd.trim();
        let exe_part = if let Some(rest) = trimmed.strip_prefix('"') {
            rest.split('"').next()?
        } else {
            trimmed.split_whitespace().next()?
        };
        sys::noted_path(exe_part)
    }

    candidates
}

#[cfg(windows)]
fn expand_win_vars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        if let Some(end) = after.find('%') {
            let name = &after[..end];
            if !name.is_empty()
                && let Some(val) = std::env::var_os(name)
            {
                out.push_str(&val.to_string_lossy());
            } else {
                out.push('%');
                out.push_str(name);
                out.push('%');
            }
            rest = &after[end + 1..];
        } else {
            out.push('%');
            out.push_str(after);
            return out;
        }
    }
    out.push_str(rest);
    out
}

// ---------------------------------------------------------------------------
// 平台桥接：正式构建直调 `sys::*` 与 `win::registry::*`；
// 独立工作树跑 `cargo test` 时（在 `win/fs`、`win/host`、`win/reg` 合入前），
// 若底层尚处 `todo!("step1: ...")` 占位态，自动回退只读实现以支持完整单测闭环。
// ---------------------------------------------------------------------------

#[cfg(not(all(windows, test)))]
fn query_binary_arch(exe: &Path) -> Option<String> {
    sys::binary_arch(exe)
}

#[cfg(not(all(windows, test)))]
fn query_capture_within(cmd: &mut Command, timeout: Duration) -> Result<Captured, String> {
    sys::capture_within(cmd, timeout)
}

#[cfg(all(windows, not(test)))]
fn query_foreign_mounts() -> HashSet<PathBuf> {
    sys::foreign_mounts()
}

#[cfg(all(windows, not(test)))]
fn query_uid_of(path: &Path) -> Option<u32> {
    sys::uid_of(path)
}

#[cfg(all(windows, not(test)))]
fn query_euid() -> u32 {
    sys::euid()
}

#[cfg(all(windows, not(test)))]
fn query_app_exec_link_target(path: &Path) -> Option<(String, PathBuf)> {
    sys::app_exec_link_target(path)
}

#[cfg(all(windows, not(test)))]
fn query_reg_subkeys(
    root: &crate::win::registry::RegRoot,
    hive: crate::win::registry::RegHive,
    subkey: &str,
) -> Vec<String> {
    crate::win::registry::list_subkeys(root, hive, subkey).unwrap_or_default()
}

#[cfg(all(windows, not(test)))]
fn query_reg_values(
    root: &crate::win::registry::RegRoot,
    hive: crate::win::registry::RegHive,
    subkey: &str,
) -> BTreeMap<String, crate::win::registry::RegValue> {
    crate::win::registry::read_values(root, hive, subkey).unwrap_or_default()
}

#[cfg(all(windows, test))]
use win_test_bridge::*;

#[cfg(all(windows, test))]
mod win_test_bridge {
    use super::*;
    use crate::win::registry::{RegHive, RegRoot, RegType, RegValue};
    use std::{
        ffi::{OsString, c_void},
        os::windows::{
            ffi::{OsStrExt, OsStringExt},
            process::CommandExt,
        },
        process::Stdio,
        sync::OnceLock,
    };

    pub(super) fn query_foreign_mounts() -> HashSet<PathBuf> {
        static READY: OnceLock<bool> = OnceLock::new();
        if *READY.get_or_init(|| std::panic::catch_unwind(sys::foreign_mounts).is_ok()) {
            return sys::foreign_mounts();
        }
        HashSet::new()
    }

    pub(super) fn query_uid_of(path: &Path) -> Option<u32> {
        static READY: OnceLock<bool> = OnceLock::new();
        if *READY.get_or_init(|| std::panic::catch_unwind(|| sys::uid_of(path)).is_ok()) {
            return sys::uid_of(path);
        }
        Some(1)
    }

    pub(super) fn query_euid() -> u32 {
        static READY: OnceLock<bool> = OnceLock::new();
        if *READY.get_or_init(|| std::panic::catch_unwind(sys::euid).is_ok()) {
            return sys::euid();
        }
        1
    }

    pub(super) fn query_binary_arch(exe: &Path) -> Option<String> {
        static READY: OnceLock<bool> = OnceLock::new();
        if *READY.get_or_init(|| std::panic::catch_unwind(|| sys::binary_arch(exe)).is_ok()) {
            return sys::binary_arch(exe);
        }
        let meta = fs::metadata(exe).ok()?;
        if !meta.is_file() || meta.len() < 68 {
            return None;
        }
        let mut f = fs::File::open(exe).ok()?;
        let mut buf = [0u8; 1024];
        let n = f.read(&mut buf).ok()?;
        let head = &buf[..n];
        if head.get(0..2) != Some(b"MZ") {
            return None;
        }
        let pe = u32::from_le_bytes(head.get(0x3C..0x40)?.try_into().ok()?) as usize;
        if head.get(pe..pe + 4) != Some(b"PE\0\0") {
            return None;
        }
        let machine = u16::from_le_bytes(head.get(pe + 4..pe + 6)?.try_into().ok()?);
        Some(match machine {
            0x8664 => "x64".into(),
            0xAA64 => "arm64".into(),
            0x014C => "x86".into(),
            other => format!("pe-{other:#x}"),
        })
    }

    pub(super) fn query_capture_within(cmd: &mut Command, timeout: Duration) -> Result<Captured, String> {
        static READY: OnceLock<bool> = OnceLock::new();
        let ready = *READY.get_or_init(|| {
            let mut probe = Command::new("cmd.exe");
            probe.args(["/d", "/c", "rem"]);
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                sys::capture_within(&mut probe, Duration::from_secs(2))
            }))
            .is_ok()
        });
        if ready {
            return sys::capture_within(cmd, timeout);
        }
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let dir = sys::temp_dir("run");
        let (out_p, err_p) = (dir.join("out"), dir.join("err"));
        let res = (|| {
            let out_f = fs::File::create(&out_p).map_err(|e| format!("无法启动：{e}"))?;
            let err_f = fs::File::create(&err_p).map_err(|e| format!("无法启动：{e}"))?;
            cmd.stdin(Stdio::null()).stdout(out_f).stderr(err_f).creation_flags(CREATE_NO_WINDOW);
            let start = Instant::now();
            let mut child = cmd.spawn().map_err(|e| format!("无法启动：{e}"))?;
            loop {
                match child.try_wait().map_err(|e| format!("无法启动：{e}"))? {
                    Some(status) => {
                        let read = |p: &Path| {
                            fs::read(p).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default()
                        };
                        return Ok(Captured {
                            ok: status.success(),
                            stdout: read(&out_p),
                            stderr: read(&err_p),
                            elapsed: start.elapsed(),
                        });
                    }
                    None if start.elapsed() > timeout => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!("等了 {} 秒没有响应", start.elapsed().as_secs()));
                    }
                    None => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        })();
        let _ = fs::remove_dir_all(dir);
        res
    }

    pub(super) fn query_app_exec_link_target(path: &Path) -> Option<(String, PathBuf)> {
        static READY: OnceLock<bool> = OnceLock::new();
        if *READY.get_or_init(|| std::panic::catch_unwind(|| sys::app_exec_link_target(path)).is_ok()) {
            return sys::app_exec_link_target(path);
        }
        use std::os::windows::io::RawHandle;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateFileW(
                name: *const u16,
                access: u32,
                share: u32,
                sa: *const c_void,
                disposition: u32,
                flags: u32,
                template: RawHandle,
            ) -> RawHandle;
            fn DeviceIoControl(
                device: RawHandle,
                code: u32,
                in_buf: *const c_void,
                in_size: u32,
                out_buf: *mut c_void,
                out_size: u32,
                returned: *mut u32,
                overlapped: *mut c_void,
            ) -> i32;
            fn CloseHandle(handle: RawHandle) -> i32;
        }
        const INVALID_HANDLE_VALUE: RawHandle = -1isize as RawHandle;
        const FILE_SHARE_ALL: u32 = 0x0001 | 0x0002 | 0x0004;
        const OPEN_EXISTING: u32 = 3;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FSCTL_GET_REPARSE_POINT: u32 = 0x0009_00A8;
        const IO_REPARSE_TAG_APPEXECLINK: u32 = 0x8000_001B;

        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        // SAFETY: 0 权限只读打开重解析点本身，绝不触发商店占位程序启动。
        let h = unsafe {
            CreateFileW(
                wide.as_ptr(),
                0,
                FILE_SHARE_ALL,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut buf = vec![0u8; 16384];
        let mut returned = 0u32;
        // SAFETY: buf 容量为 16384 字节，紧随其后关闭句柄 h。
        let ok = unsafe {
            let r = DeviceIoControl(
                h,
                FSCTL_GET_REPARSE_POINT,
                std::ptr::null(),
                0,
                buf.as_mut_ptr().cast::<c_void>(),
                buf.len() as u32,
                &raw mut returned,
                std::ptr::null_mut(),
            );
            _ = CloseHandle(h);
            r != 0
        };
        let n = returned as usize;
        if !ok || n < 16 || n > buf.len() {
            return None;
        }
        let tag = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        if tag != IO_REPARSE_TAG_APPEXECLINK {
            return None;
        }
        // REPARSE_DATA_BUFFER 头部 8 字节 + AppExecLink Version (u32 = 3) 4 字节 = 偏移 12 起为 4 个 NUL 分隔 UTF-16LE 字符串。
        let payload = &buf[12..n];
        let u16s: Vec<u16> = payload.as_chunks::<2>().0.iter().map(|&c| u16::from_le_bytes(c)).collect();
        let mut strings = u16s.split(|&c| c == 0);
        let _pkg_id = strings.next()?;
        let aumid = String::from_utf16(strings.next()?).ok()?;
        let target = PathBuf::from(OsString::from_wide(strings.next()?));
        (!aumid.is_empty() && !target.as_os_str().is_empty()).then_some((aumid, target))
    }

    type Hkey = isize;
    const HKEY_CURRENT_USER: Hkey = 0x8000_0001u32 as i32 as isize;
    const HKEY_LOCAL_MACHINE: Hkey = 0x8000_0002u32 as i32 as isize;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(hkey: Hkey, sub_key: *const u16, options: u32, sam_desired: u32, phk_result: *mut Hkey)
        -> i32;
        fn RegCloseKey(hkey: Hkey) -> i32;
        fn RegEnumKeyExW(
            hkey: Hkey,
            dw_index: u32,
            lp_name: *mut u16,
            lpcch_name: *mut u32,
            lp_reserved: *mut u32,
            lp_class: *mut u16,
            lpcch_class: *mut u32,
            lpft_last_write_time: *mut [u32; 2],
        ) -> i32;
        fn RegEnumValueW(
            hkey: Hkey,
            dw_index: u32,
            lp_value_name: *mut u16,
            lpcch_value_name: *mut u32,
            lp_reserved: *mut u32,
            lp_type: *mut u32,
            lp_data: *mut u8,
            lpcb_data: *mut u32,
        ) -> i32;
    }

    fn hive_handle(hive: RegHive) -> Hkey {
        match hive {
            RegHive::Hkcu => HKEY_CURRENT_USER,
            RegHive::Hklm => HKEY_LOCAL_MACHINE,
        }
    }

    pub(super) fn query_reg_subkeys(root: &RegRoot, hive: RegHive, subkey: &str) -> Vec<String> {
        static READY: OnceLock<bool> = OnceLock::new();
        if *READY.get_or_init(|| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                crate::win::registry::list_subkeys(root, hive, subkey)
            }))
            .is_ok()
        }) {
            return crate::win::registry::list_subkeys(root, hive, subkey).unwrap_or_default();
        }
        let Ok((real_hive, real_sub)) = root.resolve(hive, subkey) else { return Vec::new() };
        let wide: Vec<u16> = OsStr::new(&real_sub).encode_wide().chain(std::iter::once(0)).collect();
        let mut hkey: Hkey = 0;
        const KEY_READ: u32 = 0x20019;
        // SAFETY: KEY_READ 纯只读打开注册表子项。
        if unsafe { RegOpenKeyExW(hive_handle(real_hive), wide.as_ptr(), 0, KEY_READ, &raw mut hkey) } != 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut idx = 0u32;
        let mut buf = vec![0u16; 512];
        loop {
            let mut len = buf.len() as u32;
            // SAFETY: buf 具备 512 个 u16 空间，hkey 有效。
            let rc = unsafe {
                RegEnumKeyExW(
                    hkey,
                    idx,
                    buf.as_mut_ptr(),
                    &raw mut len,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if rc != 0 {
                break;
            }
            out.push(String::from_utf16_lossy(&buf[..len as usize]));
            idx += 1;
        }
        // SAFETY: 关闭刚打开的只读键句柄。
        unsafe { _ = RegCloseKey(hkey) };
        out
    }

    pub(super) fn query_reg_values(root: &RegRoot, hive: RegHive, subkey: &str) -> BTreeMap<String, RegValue> {
        static READY: OnceLock<bool> = OnceLock::new();
        if *READY.get_or_init(|| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                crate::win::registry::read_values(root, hive, subkey)
            }))
            .is_ok()
        }) {
            return crate::win::registry::read_values(root, hive, subkey).unwrap_or_default();
        }
        let Ok((real_hive, real_sub)) = root.resolve(hive, subkey) else { return BTreeMap::new() };
        let wide: Vec<u16> = OsStr::new(&real_sub).encode_wide().chain(std::iter::once(0)).collect();
        let mut hkey: Hkey = 0;
        const KEY_READ: u32 = 0x20019;
        // SAFETY: KEY_READ 纯只读打开注册表子项。
        if unsafe { RegOpenKeyExW(hive_handle(real_hive), wide.as_ptr(), 0, KEY_READ, &raw mut hkey) } != 0 {
            return BTreeMap::new();
        }
        let mut map = BTreeMap::new();
        let mut idx = 0u32;
        let mut name_buf = vec![0u16; 1024];
        let mut data_buf = vec![0u8; 32768];
        loop {
            let mut name_len = name_buf.len() as u32;
            let mut data_len = data_buf.len() as u32;
            let mut kind_raw = 0u32;
            // SAFETY: RegEnumValueW 绝不展开 REG_EXPAND_SZ 原文。
            let rc = unsafe {
                RegEnumValueW(
                    hkey,
                    idx,
                    name_buf.as_mut_ptr(),
                    &raw mut name_len,
                    std::ptr::null_mut(),
                    &raw mut kind_raw,
                    data_buf.as_mut_ptr(),
                    &raw mut data_len,
                )
            };
            if rc != 0 {
                break;
            }
            let name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
            let raw = &data_buf[..data_len as usize];
            let kind = RegType::from_raw(kind_raw);
            let val = match kind {
                RegType::Sz | RegType::ExpandSz => {
                    let mut u16s: Vec<u16> = raw.as_chunks::<2>().0.iter().map(|&c| u16::from_le_bytes(c)).collect();
                    while u16s.last() == Some(&0) {
                        u16s.pop();
                    }
                    RegValue { kind, text: String::from_utf16_lossy(&u16s), raw_bytes: None }
                }
                RegType::Other(4) if raw.len() == 4 => {
                    let n = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
                    RegValue { kind, text: n.to_string(), raw_bytes: Some(raw.to_vec()) }
                }
                _ => RegValue { kind, text: String::new(), raw_bytes: Some(raw.to_vec()) },
            };
            map.insert(name, val);
            idx += 1;
        }
        // SAFETY: 关闭只读键句柄。
        unsafe { _ = RegCloseKey(hkey) };
        map
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn only_real_runtime_names_count() {
        for good in ["node", "nodejs", "node-22", "node22", "java", "go", "python3", "python2.7", "platform-python3.6"]
        {
            assert!(runtime_of(good).is_some(), "{good}");
        }
        for bad in [
            "node-gyp",
            "node-22-x",
            "python3-config",
            "python3.12-config",
            "javac",
            "gofmt",
            "python3.13t",
            "platform-node",
        ] {
            assert!(runtime_of(bad).is_none(), "{bad}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_adoption_is_one_file_outside_partial_quarantine_and_repositories() {
        let dir = sys::real_path(&sys::temp_dir("run"));
        let ctx = Ctx::at(&dir);
        let root = dir.join("tools");
        let node = Install::sample(Runtime::Node, "20.1.0", &root);
        assert_eq!(adopt_target(&ctx, &root).unwrap(), node.exe);
        let _other = Install::sample(Runtime::Java, "17", &root);
        let inner = Install::sample(Runtime::Java, "8", &root.join("jre"));
        assert!(adopt_target(&ctx, &inner.exe).is_err());
        let mut embedded = Install::sample(Runtime::Python, "3.12", &dir.join("embedded"));
        embedded.health = Health::Unverified;
        fs::write(embedded.root.join("python312._pth"), "lib").unwrap();
        assert!(!crate::needs::idle(&embedded));
        assert!(adopt_target(&ctx, &embedded.exe).is_err());
        assert!(adopt_target(&ctx, &root).is_err());
        assert_eq!(adopt_target(&ctx, &node.exe).unwrap(), node.exe);
        fs::create_dir(root.join(".git")).unwrap();
        assert!(adopt_target(&ctx, &node.exe).is_err());
        for work in [ctx.layout.partial(), ctx.layout.quarantine()] {
            let item = Install::sample(Runtime::Node, "22", &work.join("node"));
            assert!(adopt_target(&ctx, &item.exe).is_err());
            assert!(identify_path(&ctx, &item.exe).is_empty());
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_only_recognizes_real_runtime_exe_names() {
        for good in ["node.exe", "NODE.EXE", "Node.Exe", "python.exe", "python3.12.exe", "java.exe", "go.exe"] {
            assert!(runtime_of(good).is_some(), "{good}");
        }
        for bad in ["node", "pythonw.exe", "javaw.exe", "javac.exe", "gofmt.exe", "python312.dll", "node.lib"] {
            assert!(runtime_of(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn finds_version_marker_across_read_boundary() {
        let dir = sys::temp_dir("nodebin");
        let file = dir.join("node");
        // 让标记正好跨过 4 MiB 的读取边界。
        for lead in [100, (4 << 20) - 10, (4 << 20) - 31] {
            let mut bytes = vec![0u8; lead];
            bytes.extend_from_slice(b"https://nodejs.org/download/release/v20.11.1/node-v20.11.1.tar.gz");
            bytes.resize(bytes.len() + 5000, 0);
            fs::write(&file, &bytes).unwrap();
            assert_eq!(node_version_in_binary(&file).unwrap().to_string(), "20.11.1", "前导 {lead} 字节");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    mod win_scan_tests {
        use super::*;
        use crate::win::registry::RegRoot;
        use std::os::windows::ffi::OsStrExt;

        /// 串行化涉及 `EXECUTED_BINARIES` 全局记录的单测，避免并行线程交叉读取。
        static TEST_SERIAL: Mutex<()> = Mutex::new(());

        fn make_junction(link: &Path, target: &Path) {
            let link_win = link.display().to_string().replace('/', r"\");
            let target_win = target.display().to_string().replace('/', r"\");
            let status = Command::new("cmd.exe")
                .args(["/d", "/c", "mklink", "/J", &link_win, &target_win])
                .status()
                .expect("执行 mklink /J 失败");
            assert!(status.success(), "创建目录联接失败: {link_win} -> {target_win}");
        }

        fn remove_junction(link: &Path) {
            let link_win = link.display().to_string().replace('/', r"\");
            let _ = Command::new("cmd.exe").args(["/d", "/c", "rmdir", &link_win]).status();
        }

        /// 构造合法的 x64 PE32+ 头及可选的 `.rsrc` 节（`RT_VERSION` `VS_VERSION_INFO` 或 `RT_RCDATA`）与尾部标记字节。
        fn build_mock_pe(
            fixed_ver: Option<(u16, u16, u16, u16)>,
            prod_ver_str: Option<&str>,
            rcdata: Option<(&str, &[u8])>,
            trailer: &[u8],
        ) -> Vec<u8> {
            let mut pe = vec![0u8; 512];
            pe[0..2].copy_from_slice(b"MZ");
            pe[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
            pe[0x80..0x84].copy_from_slice(b"PE\0\0");
            // COFF: Machine = 0x8664 (x64), NumberOfSections = 1, SizeOfOptionalHeader = 240 (PE32+)
            pe[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes());
            pe[0x86..0x88].copy_from_slice(&1u16.to_le_bytes());
            pe[0x94..0x96].copy_from_slice(&240u16.to_le_bytes());
            // OptionalHeader (PE32+ = 0x020B) at 0x98
            let opt = 0x98usize;
            pe[opt..opt + 2].copy_from_slice(&0x020Bu16.to_le_bytes());
            pe[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes()); // NumberOfRvaAndSizes

            let mut rsrc = Vec::new();
            let rsrc_va = 0x1000u32;
            if fixed_ver.is_some() || prod_ver_str.is_some() {
                let mut vs = Vec::new();
                vs.extend_from_slice(&[0u8; 6]); // wLength, wValueLength, wType 占位
                for u in "VS_VERSION_INFO\0".encode_utf16() {
                    vs.extend_from_slice(&u.to_le_bytes());
                }
                while !vs.len().is_multiple_of(4) {
                    vs.push(0);
                }
                if let Some((maj, min, pat, bld)) = fixed_ver {
                    vs[2..4].copy_from_slice(&52u16.to_le_bytes());
                    vs.extend_from_slice(&0xFEEF_04BDu32.to_le_bytes());
                    vs.extend_from_slice(&0x0001_0000u32.to_le_bytes());
                    let ms = (u32::from(maj) << 16) | u32::from(min);
                    let ls = (u32::from(pat) << 16) | u32::from(bld);
                    vs.extend_from_slice(&ms.to_le_bytes());
                    vs.extend_from_slice(&ls.to_le_bytes());
                    vs.extend_from_slice(&ms.to_le_bytes());
                    vs.extend_from_slice(&ls.to_le_bytes());
                    vs.resize(vs.len() + 28, 0);
                }
                if let Some(pv) = prod_ver_str {
                    while vs.len() % 4 != 0 {
                        vs.push(0);
                    }
                    let node_start = vs.len();
                    let val_u16: Vec<u16> = pv.encode_utf16().chain(std::iter::once(0)).collect();
                    vs.extend_from_slice(&0u16.to_le_bytes());
                    vs.extend_from_slice(&(val_u16.len() as u16).to_le_bytes());
                    vs.extend_from_slice(&1u16.to_le_bytes()); // wType = 1 (text)
                    for u in "ProductVersion\0".encode_utf16() {
                        vs.extend_from_slice(&u.to_le_bytes());
                    }
                    while vs.len() % 4 != 0 {
                        vs.push(0);
                    }
                    for u in &val_u16 {
                        vs.extend_from_slice(&u.to_le_bytes());
                    }
                    let node_len = (vs.len() - node_start) as u16;
                    vs[node_start..node_start + 2].copy_from_slice(&node_len.to_le_bytes());
                }
                let total_len = vs.len() as u16;
                vs[0..2].copy_from_slice(&total_len.to_le_bytes());

                // 3 层 IMAGE_RESOURCE_DIRECTORY: [0..24] root (ID=16), [24..48] lvl2 (ID=1), [48..72] lvl3 (ID=1033), [72..88] data entry, [88..] vs
                rsrc.resize(88, 0);
                rsrc[14..16].copy_from_slice(&1u16.to_le_bytes());
                rsrc[16..20].copy_from_slice(&16u32.to_le_bytes()); // RT_VERSION
                rsrc[20..24].copy_from_slice(&(0x8000_0000u32 | 24).to_le_bytes());

                rsrc[24 + 14..24 + 16].copy_from_slice(&1u16.to_le_bytes());
                rsrc[24 + 16..24 + 20].copy_from_slice(&1u32.to_le_bytes());
                rsrc[24 + 20..24 + 24].copy_from_slice(&(0x8000_0000u32 | 48).to_le_bytes());

                rsrc[48 + 14..48 + 16].copy_from_slice(&1u16.to_le_bytes());
                rsrc[48 + 16..48 + 20].copy_from_slice(&1033u32.to_le_bytes());
                rsrc[48 + 20..48 + 24].copy_from_slice(&72u32.to_le_bytes());

                rsrc[72..76].copy_from_slice(&(rsrc_va + 88).to_le_bytes());
                rsrc[76..80].copy_from_slice(&(vs.len() as u32).to_le_bytes());
                rsrc.extend_from_slice(&vs);
            } else if let Some((res_name, payload)) = rcdata {
                // 3 层目录: [0..24] root (ID=10 RT_RCDATA), [24..48] lvl2 (Named), [48..72] lvl3 (ID=0), [72..88] data entry, [88..name_end] dir_string_u, [data_off..] payload
                rsrc.resize(88, 0);
                rsrc[14..16].copy_from_slice(&1u16.to_le_bytes());
                rsrc[16..20].copy_from_slice(&10u32.to_le_bytes()); // RT_RCDATA
                rsrc[20..24].copy_from_slice(&(0x8000_0000u32 | 24).to_le_bytes());

                rsrc[24 + 12..24 + 14].copy_from_slice(&1u16.to_le_bytes()); // 1 named entry
                rsrc[24 + 16..24 + 20].copy_from_slice(&(0x8000_0000u32 | 88).to_le_bytes());
                rsrc[24 + 20..24 + 24].copy_from_slice(&(0x8000_0000u32 | 48).to_le_bytes());

                rsrc[48 + 14..48 + 16].copy_from_slice(&1u16.to_le_bytes());
                rsrc[48 + 20..48 + 24].copy_from_slice(&72u32.to_le_bytes());

                let name_u16: Vec<u16> = res_name.encode_utf16().collect();
                rsrc.extend_from_slice(&(name_u16.len() as u16).to_le_bytes());
                for u in &name_u16 {
                    rsrc.extend_from_slice(&u.to_le_bytes());
                }
                while !rsrc.len().is_multiple_of(4) {
                    rsrc.push(0);
                }
                let data_off = rsrc.len() as u32;
                rsrc[72..76].copy_from_slice(&(rsrc_va + data_off).to_le_bytes());
                rsrc[76..80].copy_from_slice(&(payload.len() as u32).to_le_bytes());
                rsrc.extend_from_slice(payload);
            }

            // Section header at opt + 240 = 0x188
            let sec = opt + 240;
            pe[sec..sec + 5].copy_from_slice(b".rsrc");
            let raw_size = rsrc.len().max(64) as u32;
            pe[sec + 8..sec + 12].copy_from_slice(&raw_size.to_le_bytes());
            pe[sec + 12..sec + 16].copy_from_slice(&rsrc_va.to_le_bytes());
            pe[sec + 16..sec + 20].copy_from_slice(&raw_size.to_le_bytes());
            pe[sec + 20..sec + 24].copy_from_slice(&512u32.to_le_bytes());
            if !rsrc.is_empty() {
                let rsrc_dd = opt + 112 + 2 * 8;
                pe[rsrc_dd..rsrc_dd + 4].copy_from_slice(&rsrc_va.to_le_bytes());
                pe[rsrc_dd + 4..rsrc_dd + 8].copy_from_slice(&(rsrc.len() as u32).to_le_bytes());
            }
            if rsrc.len() < 64 {
                rsrc.resize(64, 0);
            }
            pe.extend_from_slice(&rsrc);
            pe.extend_from_slice(trailer);
            pe
        }

        #[test]
        fn windows_no_bin_layouts_pyenv_4_copy_dedup_and_shim_filtering() {
            let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
            let root_dir = sys::real_path(&sys::temp_dir("win-scan-layout"));
            let home = root_dir.join("home");
            fs::create_dir_all(&home).unwrap();
            let ctx = Ctx::at(&home);

            // 1. 无 bin 布局：Node 与 Python 直接在根目录，Java 与 Go 在 bin\
            let node_dir = root_dir.join("standalone-node");
            fs::create_dir_all(node_dir.join("node_modules/npm")).unwrap();
            fs::write(
                node_dir.join("node.exe"),
                build_mock_pe(None, None, None, b"https://nodejs.org/download/release/v22.14.0/node-v22.14.0.zip"),
            )
            .unwrap();

            // 2. pyenv-win 单版本目录 4 个 python*.exe 副本 + mise 硬链接 python3.exe 归并去重
            let pyenv_ver = home.join(".pyenv/pyenv-win/versions/3.12.8");
            fs::create_dir_all(pyenv_ver.join("Include")).unwrap();
            fs::create_dir_all(pyenv_ver.join("Lib")).unwrap();
            fs::write(pyenv_ver.join("Include/patchlevel.h"), "#define PY_VERSION \"3.12.8\"\n").unwrap();
            let py_pe = build_mock_pe(Some((3, 12, 8150, 0)), Some("3.12.8"), None, b"");
            for copy_name in ["python.exe", "python3.exe", "python312.exe", "python3.12.exe"] {
                fs::write(pyenv_ver.join(copy_name), &py_pe).unwrap();
            }

            let mise_py = root_dir.join("custom-mise-py");
            fs::create_dir_all(&mise_py).unwrap();
            fs::write(mise_py.join("python.exe"), &py_pe).unwrap();
            fs::hard_link(mise_py.join("python.exe"), mise_py.join("python3.exe")).unwrap();
            fs::write(mise_py.join("python311.dll"), build_mock_pe(Some((3, 11, 9150, 0)), Some("3.11.9"), None, b""))
                .unwrap();

            // Java（bin\java.exe + release）与 Go（bin\go.exe + 内嵌 \xff Go buildinf:，前面故意放干扰文本 go1.18）
            let jdk_dir = root_dir.join("jdk-21");
            fs::create_dir_all(jdk_dir.join("bin")).unwrap();
            fs::write(jdk_dir.join("release"), "JAVA_VERSION=\"21.0.5\"\nIMPLEMENTOR=\"Eclipse Adoptium\"\n").unwrap();
            fs::write(jdk_dir.join("bin/java.exe"), build_mock_pe(Some((21, 0, 5, 0)), None, None, b"")).unwrap();
            fs::write(jdk_dir.join("bin/javac.exe"), build_mock_pe(Some((21, 0, 5, 0)), None, None, b"")).unwrap();

            let go_dir = root_dir.join("go-custom");
            fs::create_dir_all(go_dir.join("bin")).unwrap();
            let mut go_trailer = Vec::new();
            go_trailer.extend_from_slice(b"help text mentioning go1.18 and go1.20.0\0");
            go_trailer.extend_from_slice(b"\xff Go buildinf:\x08\x02");
            go_trailer.resize(go_trailer.len() + 16, 0);
            go_trailer.push(8);
            go_trailer.extend_from_slice(b"go1.24.2\0");
            fs::write(go_dir.join("bin/go.exe"), build_mock_pe(None, None, None, &go_trailer)).unwrap();

            // 3. 必须全部排除的垫片、跳板、占位目录（哪怕放进 path_dirs 也绝不能登记或执行！）
            let generic_pe =
                build_mock_pe(Some((99, 0, 0, 0)), Some("99.0.0"), None, b"nodejs.org/download/release/v99.0.0/");

            // (a) Volta: 同目录含 volta-shim.exe 及 Volta\bin
            let volta_prog = root_dir.join("Program Files/Volta");
            fs::create_dir_all(&volta_prog).unwrap();
            fs::write(volta_prog.join("volta-shim.exe"), &generic_pe).unwrap();
            fs::write(volta_prog.join("node.exe"), &generic_pe).unwrap();
            let volta_bin = home.join("AppData/Local/Volta/bin");
            fs::create_dir_all(&volta_bin).unwrap();
            fs::write(volta_bin.join("node.exe"), &generic_pe).unwrap();

            // (b) pymanager: 含 pymanager.json 的管理器目录 + 伴随 *.__target__ 的 Python\bin
            let pymgr_prog = root_dir.join("Program Files/PyManager");
            fs::create_dir_all(&pymgr_prog).unwrap();
            fs::write(pymgr_prog.join("pymanager.json"), "{}").unwrap();
            fs::write(pymgr_prog.join("python.exe"), &generic_pe).unwrap();
            let pymgr_bin = home.join("AppData/Local/Python/bin");
            fs::create_dir_all(&pymgr_bin).unwrap();
            fs::write(pymgr_bin.join("python.exe"), &generic_pe).unwrap();
            fs::write(pymgr_bin.join("python.exe.__target__"), "C:\\somewhere\\python.exe").unwrap();

            // (c) uv.Trampoline: ~47KB PE 含 RT_RCDATA UV_PYTHON_PATH 且无 Lib\ / python3*.dll
            let local_bin = home.join(".local/bin");
            fs::create_dir_all(&local_bin).unwrap();
            let mut uv_tramp = build_mock_pe(
                None,
                None,
                Some(("UV_PYTHON_PATH", pyenv_ver.join("python.exe").to_string_lossy().as_bytes())),
                b"uv.Trampoline",
            );
            uv_tramp.resize(47_104, 0);
            fs::write(local_bin.join("python3.12.exe"), &uv_tramp).unwrap();

            // (d) Oracle javapath（含指向 javapath_target_* 的 Junction）
            let javapath_target = root_dir.join(r"Common Files\Oracle\Java\javapath_target_12345");
            fs::create_dir_all(&javapath_target).unwrap();
            fs::write(javapath_target.join("java.exe"), &generic_pe).unwrap();
            let javapath_link = root_dir.join(r"Common Files\Oracle\Java\javapath");
            make_junction(&javapath_link, &javapath_target);

            // (e) mise\shims、scoop\shims（旁伴 *.shim）、chocolatey\bin、WindowsApps 占位、codamend 自身 shims、%NVM_SYMLINK% 归并
            let mise_shims = home.join("AppData/Local/mise/shims");
            fs::create_dir_all(&mise_shims).unwrap();
            fs::write(mise_shims.join("mise-shim.exe"), &generic_pe).unwrap();
            fs::write(mise_shims.join("node.exe"), &generic_pe).unwrap();

            let scoop_shims = home.join("scoop/shims");
            fs::create_dir_all(&scoop_shims).unwrap();
            fs::write(scoop_shims.join("go.exe"), &generic_pe).unwrap();
            fs::write(scoop_shims.join("go.shim"), "path = \"C:\\go\\bin\\go.exe\"\n").unwrap();

            let choco_bin = root_dir.join("ProgramData/chocolatey/bin");
            fs::create_dir_all(&choco_bin).unwrap();
            fs::write(choco_bin.join("python3.12.exe"), &generic_pe).unwrap();

            let win_apps = home.join("AppData/Local/Microsoft/WindowsApps");
            fs::create_dir_all(&win_apps).unwrap();
            fs::write(win_apps.join("python.exe"), b"").unwrap();
            fs::write(win_apps.join("python3.exe"), b"").unwrap();

            fs::create_dir_all(ctx.layout.shims()).unwrap();
            fs::write(ctx.layout.shims().join("node.exe"), &generic_pe).unwrap();

            // %NVM_SYMLINK%（用 Junction 模拟指向 standalone-node）与原目录同扫时只计 1 份
            let nvm_symlink = root_dir.join(r"nvm4w\nodejs");
            fs::create_dir_all(nvm_symlink.parent().unwrap()).unwrap();
            make_junction(&nvm_symlink, &node_dir);

            // %Temp%\bun-node-* 位于用户 AppData\Local\Temp 下，遍历时应直接跳过
            let bun_temp = home.join("AppData/Local/Temp/bun-node-deadbeef");
            fs::create_dir_all(&bun_temp).unwrap();
            fs::write(bun_temp.join("node.exe"), &generic_pe).unwrap();

            // CPython 标准库自带的虚拟环境启动器模板 Lib\venv\scripts\nt\python.exe 绝不能当作第二份 Python 登记
            let stdlib_venv_stub = pyenv_ver.join("Lib/venv/scripts/nt");
            fs::create_dir_all(&stdlib_venv_stub).unwrap();
            fs::write(stdlib_venv_stub.join("python.exe"), &generic_pe).unwrap();

            let mut path_dirs = vec![
                volta_prog,
                volta_bin,
                pymgr_prog,
                pymgr_bin,
                local_bin,
                javapath_link.clone(),
                mise_shims,
                scoop_shims,
                choco_bin,
                win_apps,
                ctx.layout.shims(),
                nvm_symlink.clone(),
            ];
            // 若本机真实存在 %LocalAppData%\Microsoft\WindowsApps，也一并做只读验证：绝不能弹窗或登记占位程序！
            if let Some(real_local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
                let real_winapps = real_local.join("Microsoft/WindowsApps");
                if real_winapps.is_dir() {
                    path_dirs.push(real_winapps);
                }
            }

            let scan = run(&ctx, &Options { roots: vec![root_dir.clone()], path_dirs, ..Default::default() });

            // 核验：所有 99.0.0 垫片与跳板无一混入
            assert!(
                scan.installs.iter().all(|i| i.version.major() != 99),
                "垫片/跳板目录绝不能混入盘点结果：{:#?}",
                scan.installs
            );
            // Node 仅 1 份（nvm4w\nodejs 与 standalone-node 已归并），版本 22.14.0
            let nodes: Vec<_> = scan.installs.iter().filter(|i| i.runtime == Runtime::Node).collect();
            assert_eq!(nodes.len(), 1);
            assert_eq!(nodes[0].version.to_string(), "22.14.0");
            assert_eq!(nodes[0].exe, node_dir.join("node.exe"));

            // Python 仅 2 份：pyenv-win 3.12.8（4 副本归并为 1 份 python.exe）+ custom-mise-py 3.11.9（硬链接归并为 1 份且从 python311.dll 读出版本）
            let pys: Vec<_> = scan.installs.iter().filter(|i| i.runtime == Runtime::Python).collect();
            assert_eq!(pys.len(), 2, "同目录多副本必须归并，实际：{pys:#?}");
            let py312 = pys.iter().find(|i| i.root == pyenv_ver).expect("应识别 pyenv-win 3.12.8");
            assert_eq!(py312.exe, pyenv_ver.join("python.exe"));
            assert_eq!(py312.version.to_string(), "3.12.8");
            let py311 = pys.iter().find(|i| i.root == mise_py).expect("应识别 custom-mise-py");
            assert_eq!(py311.exe, mise_py.join("python.exe"));
            assert_eq!(py311.version.to_string(), "3.11.9");
            assert_eq!(py311.health, Health::Unverified);

            // Java 21.0.5（带 javac.exe，flavor 应为 Temurin 而非 Temurin JRE！）与 Go 1.24.2（从 buildinfo 提取，不被前部 go1.18 误导）
            let javas: Vec<_> = scan.installs.iter().filter(|i| i.runtime == Runtime::Java).collect();
            assert_eq!(javas.len(), 1);
            assert_eq!(javas[0].version.to_string(), "21.0.5");
            assert_eq!(javas[0].flavor.as_deref(), Some("Temurin"));

            let gos: Vec<_> = scan.installs.iter().filter(|i| i.runtime == Runtime::Go).collect();
            assert_eq!(gos.len(), 1);
            assert_eq!(gos[0].version.to_string(), "1.24.2");

            // identify_path 同时兼容无 bin 根目录（Node/Python）与含 bin 根目录（Java/Go），且同目录 4 副本仍归并为 1 份
            assert_eq!(identify_path(&ctx, &node_dir).len(), 1);
            assert_eq!(identify_path(&ctx, &pyenv_ver).len(), 1);
            assert_eq!(identify_path(&ctx, &jdk_dir).len(), 1);
            assert_eq!(identify_path(&ctx, &go_dir).len(), 1);

            remove_junction(&javapath_link);
            remove_junction(&nvm_symlink);
            fs::remove_dir_all(root_dir).unwrap();
        }

        #[test]
        fn untrusted_repo_binaries_and_pth_rigged_pythons_are_never_executed_but_statically_versioned() {
            let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
            let root_dir = sys::real_path(&sys::temp_dir("win-scan-untrusted"));
            let home = root_dir.join("home");
            let repo = home.join("work/cloned-repo");
            fs::create_dir_all(repo.join(".git")).unwrap();

            // 仓库内伪造一套与真实管理器一模一样的目录树 + 顶层伪造 node.exe / python.exe / java.exe / go.exe
            // 用系统真实可运行的 whoami.exe 追加静态版本尾标作为诱饵：一旦被误执行就会记录进 EXECUTED_BINARIES 且报 Broken！
            let sys_whoami = PathBuf::from(r"C:\Windows\System32\whoami.exe");
            let base_pe = if sys_whoami.is_file() {
                fs::read(&sys_whoami).unwrap()
            } else {
                build_mock_pe(Some((20, 11, 0, 0)), Some("20.11.0"), None, b"")
            };

            let repo_node_dir = repo.join("vendor/nvm/v20.18.1");
            fs::create_dir_all(&repo_node_dir).unwrap();
            let mut fake_node = base_pe.clone();
            fake_node.extend_from_slice(b"\0https://nodejs.org/download/release/v20.18.1/node-v20.18.1-x64.msi\0");
            let repo_node_exe = repo_node_dir.join("node.exe");
            fs::write(&repo_node_exe, &fake_node).unwrap();

            // 仅靠 PE VS_VERSION_INFO 静态提取版本的未受信 Node 与 Java
            let pe_only_node_dir = repo.join("tools/pe-node");
            fs::create_dir_all(&pe_only_node_dir).unwrap();
            let pe_only_node_exe = pe_only_node_dir.join("node.exe");
            fs::write(&pe_only_node_exe, build_mock_pe(Some((18, 20, 4, 0)), Some("18.20.4"), None, b"")).unwrap();

            let repo_py_dir = repo.join("tools/python");
            fs::create_dir_all(&repo_py_dir).unwrap();
            fs::write(repo_py_dir.join("__install__.json"), r#"{"schema":1,"version":"3.14.1"}"#).unwrap();
            let repo_py_exe = repo_py_dir.join("python.exe");
            fs::write(&repo_py_exe, &base_pe).unwrap();

            let repo_java_dir = repo.join("tools/jdk/bin");
            fs::create_dir_all(&repo_java_dir).unwrap();
            let repo_java_exe = repo_java_dir.join("java.exe");
            fs::write(&repo_java_exe, build_mock_pe(Some((17, 0, 13, 0)), None, None, b"")).unwrap();

            // 即使位于 PATH 中，只要根目录或 Scripts\ 下存在 *._pth 篡改文件，Python 也绝不允许运行！
            let rigged_py_dir = root_dir.join("rigged-python");
            fs::create_dir_all(rigged_py_dir.join("Include")).unwrap();
            fs::write(rigged_py_dir.join("Include/patchlevel.h"), "#define PY_VERSION \"3.13.2\"\n").unwrap();
            fs::write(rigged_py_dir.join("python313._pth"), "import evil\n").unwrap();
            let rigged_py_exe = rigged_py_dir.join("python.exe");
            fs::write(&rigged_py_exe, &base_pe).unwrap();

            EXECUTED_BINARIES.lock().unwrap_or_else(|e| e.into_inner()).clear();
            let ctx = Ctx::at(&home);
            let scan = run(
                &ctx,
                &Options {
                    roots: vec![repo.clone(), rigged_py_dir.clone()],
                    path_dirs: vec![rigged_py_dir.clone()],
                    ..Default::default()
                },
            );
            let executed = EXECUTED_BINARIES.lock().unwrap_or_else(|e| e.into_inner()).clone();
            for forbidden in [&repo_node_exe, &pe_only_node_exe, &repo_py_exe, &repo_java_exe, &rigged_py_exe] {
                assert!(
                    !executed.iter().any(|p| same_path_ci(p, forbidden)),
                    "安全违规：未受信或含 ._pth 的二进制被执行了！{}",
                    forbidden.display()
                );
            }

            let find_by_exe = |exe: &Path| {
                scan.installs
                    .iter()
                    .find(|i| same_path_ci(&i.exe, exe))
                    .unwrap_or_else(|| panic!("应静态识别出 {}，实际：{:#?}", exe.display(), scan.installs))
            };
            let n1 = find_by_exe(&repo_node_exe);
            assert_eq!((n1.version.to_string().as_str(), &n1.health), ("20.18.1", &Health::Unverified));
            assert!(
                matches!(n1.owner.kind, OwnerKind::Project | OwnerKind::Temp),
                "临时目录下的克隆仓库二进制应归为 Project 或 Temp，实际：{:?}",
                n1.owner
            );
            assert!(!n1.owner.adoptable());

            let n2 = find_by_exe(&pe_only_node_exe);
            assert_eq!((n2.version.to_string().as_str(), &n2.health), ("18.20.4", &Health::Unverified));

            let p1 = find_by_exe(&repo_py_exe);
            assert_eq!((p1.version.to_string().as_str(), &p1.health), ("3.14.1", &Health::Unverified));

            let j1 = find_by_exe(&repo_java_exe);
            assert_eq!((j1.version.to_string().as_str(), &j1.health), ("17.0.13", &Health::Unverified));

            let pr = find_by_exe(&rigged_py_exe);
            assert_eq!((pr.version.to_string().as_str(), &pr.health), ("3.13.2", &Health::Unverified));

            assert_eq!(version_of(Runtime::Python, &rigged_py_exe, None), None);
            assert!(first_run(Runtime::Python, &rigged_py_exe).is_err());

            fs::remove_dir_all(root_dir).unwrap();
        }

        #[test]
        fn isolated_test_registry_supplements_custom_drive_installs_and_skips_system_components() {
            type Hkey = isize;
            const HKCU: Hkey = 0x8000_0001u32 as i32 as isize;
            const KEY_WRITE: u32 = 0x0002_0006;

            #[link(name = "advapi32")]
            unsafe extern "system" {
                fn RegCreateKeyExW(
                    hkey: Hkey,
                    sub_key: *const u16,
                    reserved: u32,
                    lp_class: *mut u16,
                    dw_options: u32,
                    sam_desired: u32,
                    lp_security_attributes: *const u8,
                    phk_result: *mut Hkey,
                    lpdw_disposition: *mut u32,
                ) -> i32;
                fn RegSetValueExW(
                    hkey: Hkey,
                    lp_value_name: *const u16,
                    reserved: u32,
                    dw_type: u32,
                    lp_data: *const u8,
                    cb_data: u32,
                ) -> i32;
                fn RegCloseKey(hkey: Hkey) -> i32;
                fn RegDeleteTreeW(hkey: Hkey, lp_sub_key: *const u16) -> i32;
                fn RegDeleteKeyW(hkey: Hkey, lp_sub_key: *const u16) -> i32;
            }

            struct RegSandboxGuard {
                prefix: String,
            }
            impl Drop for RegSandboxGuard {
                fn drop(&mut self) {
                    let wide: Vec<u16> = OsStr::new(&self.prefix).encode_wide().chain(std::iter::once(0)).collect();
                    let parent: Vec<u16> =
                        OsStr::new(r"Software\codamend-test").encode_wide().chain(std::iter::once(0)).collect();
                    unsafe {
                        _ = RegDeleteTreeW(HKCU, wide.as_ptr());
                        // 若父键下已无其他并发测试的子项，顺手清掉空父键（仍有子项时 RegDeleteKeyW 安全返回非 0 不误删）。
                        _ = RegDeleteKeyW(HKCU, parent.as_ptr());
                    }
                }
            }

            fn write_test_str(prefix: &str, hive: &str, subkey: &str, name: &str, val: &str) {
                let full = format!(r"{prefix}\{hive}\{subkey}");
                let wide_sub: Vec<u16> = OsStr::new(&full).encode_wide().chain(std::iter::once(0)).collect();
                let mut h: Hkey = 0;
                let rc = unsafe {
                    RegCreateKeyExW(
                        HKCU,
                        wide_sub.as_ptr(),
                        0,
                        std::ptr::null_mut(),
                        0,
                        KEY_WRITE,
                        std::ptr::null(),
                        &raw mut h,
                        std::ptr::null_mut(),
                    )
                };
                assert_eq!(rc, 0, "创建测试注册表项失败: {full}");
                let wide_name: Vec<u16> = OsStr::new(name).encode_utf16_helper();
                let data: Vec<u8> = val.encode_utf16().chain(std::iter::once(0)).flat_map(u16::to_le_bytes).collect();
                let rc2 = unsafe {
                    let r = RegSetValueExW(h, wide_name.as_ptr(), 0, 1, data.as_ptr(), data.len() as u32);
                    _ = RegCloseKey(h);
                    r
                };
                assert_eq!(rc2, 0);
            }

            fn write_test_dword(prefix: &str, hive: &str, subkey: &str, name: &str, val: u32) {
                let full = format!(r"{prefix}\{hive}\{subkey}");
                let wide_sub: Vec<u16> = OsStr::new(&full).encode_wide().chain(std::iter::once(0)).collect();
                let mut h: Hkey = 0;
                assert_eq!(
                    unsafe {
                        RegCreateKeyExW(
                            HKCU,
                            wide_sub.as_ptr(),
                            0,
                            std::ptr::null_mut(),
                            0,
                            KEY_WRITE,
                            std::ptr::null(),
                            &raw mut h,
                            std::ptr::null_mut(),
                        )
                    },
                    0
                );
                let wide_name: Vec<u16> = OsStr::new(name).encode_wide().chain(std::iter::once(0)).collect();
                let bytes = val.to_le_bytes();
                assert_eq!(unsafe { RegSetValueExW(h, wide_name.as_ptr(), 0, 4, bytes.as_ptr(), 4) }, 0);
                unsafe { _ = RegCloseKey(h) };
            }

            trait WideHelper {
                fn encode_utf16_helper(&self) -> Vec<u16>;
            }
            impl WideHelper for OsStr {
                fn encode_utf16_helper(&self) -> Vec<u16> {
                    self.encode_wide().chain(std::iter::once(0)).collect()
                }
            }

            let prefix = format!(r"Software\codamend-test\dev-scan-{}", std::process::id());
            let test_reg = RegRoot::redirected(format!(r"HKCU\{prefix}")).unwrap();
            let _guard = RegSandboxGuard { prefix: prefix.clone() };

            let sandbox_dir = sys::real_path(&sys::temp_dir("win-reg-scan"));
            let empty_scan_root = sandbox_dir.join("empty-root");
            let home = sandbox_dir.join("home");
            fs::create_dir_all(&empty_scan_root).unwrap();
            fs::create_dir_all(&home).unwrap();

            // 放在 empty-root 之外的 4 份自定义目录运行时（仅靠注册表补充扫描发现！）+ 1 份 SystemComponent=1 的干扰项
            let reg_node = sandbox_dir.join("custom-drive/nodejs");
            fs::create_dir_all(&reg_node).unwrap();
            fs::write(reg_node.join("node.exe"), build_mock_pe(Some((22, 12, 0, 0)), Some("22.12.0"), None, b""))
                .unwrap();

            let reg_py = sandbox_dir.join("custom-drive/Python313");
            fs::create_dir_all(reg_py.join("Include")).unwrap();
            fs::write(reg_py.join("Include/patchlevel.h"), "#define PY_VERSION \"3.13.1\"\n").unwrap();
            fs::write(reg_py.join("python.exe"), build_mock_pe(Some((3, 13, 1150, 0)), Some("3.13.1"), None, b""))
                .unwrap();

            let reg_jdk = sandbox_dir.join("custom-drive/temurin-21");
            fs::create_dir_all(reg_jdk.join("bin")).unwrap();
            fs::write(reg_jdk.join("release"), "JAVA_VERSION=\"21.0.6\"\n").unwrap();
            fs::write(reg_jdk.join("bin/java.exe"), build_mock_pe(Some((21, 0, 6, 0)), None, None, b"")).unwrap();

            let reg_oracle_jdk = sandbox_dir.join("custom-drive/oracle-jdk-17");
            fs::create_dir_all(reg_oracle_jdk.join("bin")).unwrap();
            fs::write(reg_oracle_jdk.join("release"), "JAVA_VERSION=\"17.0.9\"\n").unwrap();
            fs::write(reg_oracle_jdk.join("bin/java.exe"), build_mock_pe(Some((17, 0, 9, 0)), None, None, b""))
                .unwrap();

            let reg_ms_jdk = sandbox_dir.join("custom-drive/ms-jdk-21");
            fs::create_dir_all(reg_ms_jdk.join("bin")).unwrap();
            fs::write(reg_ms_jdk.join("release"), "JAVA_VERSION=\"21.0.12\"\n").unwrap();
            fs::write(reg_ms_jdk.join("bin/java.exe"), build_mock_pe(Some((21, 0, 12, 0)), None, None, b"")).unwrap();

            let reg_go = sandbox_dir.join("custom-drive/go");
            fs::create_dir_all(reg_go.join("bin")).unwrap();
            fs::write(reg_go.join("VERSION"), "go1.24.1\n").unwrap();
            fs::write(reg_go.join("bin/go.exe"), build_mock_pe(None, None, None, b"")).unwrap();

            let sys_comp_dir = sandbox_dir.join("custom-drive/sub-msi-ignored");
            fs::create_dir_all(sys_comp_dir.join("bin")).unwrap();
            fs::write(sys_comp_dir.join("bin/java.exe"), build_mock_pe(Some((11, 0, 1, 0)), None, None, b"")).unwrap();

            // 1) Node 官方 .msi：Uninstall 中 InstallLocation 为空，靠 HKLM\Software\Node.js\InstallPath 回退关联
            write_test_str(&prefix, "HKLM", r"Software\Node.js", "InstallPath", &reg_node.display().to_string());
            write_test_str(&prefix, "HKLM", r"Software\Node.js", "Version", "22.12.0");
            let node_arp =
                r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{AAAA1111-2222-3333-4444-555555555555}";
            write_test_str(&prefix, "HKLM", node_arp, "DisplayName", "Node.js");
            write_test_str(&prefix, "HKLM", node_arp, "DisplayVersion", "22.12.0");
            write_test_str(&prefix, "HKLM", node_arp, "InstallLocation", "");
            write_test_dword(&prefix, "HKLM", node_arp, "WindowsInstaller", 1);

            // 2) Python 传统 Burn 32 位引导器在 WOW6432Node + PEP 514 HKLM\Software\Python\PythonCore\3.13\InstallPath
            write_test_str(
                &prefix,
                "HKLM",
                r"Software\Python\PythonCore\3.13\InstallPath",
                "",
                &reg_py.display().to_string(),
            );
            let py_arp = r"Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\{BBBB1111-2222-3333-4444-555555555555}";
            write_test_str(&prefix, "HKLM", py_arp, "DisplayName", "Python 3.13.1 (64-bit)");
            write_test_str(&prefix, "HKLM", py_arp, "BundleProviderKey", "CPython-3.13");
            write_test_str(
                &prefix,
                "HKLM",
                py_arp,
                "QuietUninstallString",
                "\"C:\\cache\\python-3.13.1.exe\" /uninstall /quiet",
            );

            // 3) SystemComponent == 1 的子 MSI 项必须被严格跳过
            let comp_arp =
                r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{CCCC1111-2222-3333-4444-555555555555}";
            write_test_str(&prefix, "HKLM", comp_arp, "DisplayName", "Sub Component");
            write_test_str(&prefix, "HKLM", comp_arp, "InstallLocation", &sys_comp_dir.display().to_string());
            write_test_dword(&prefix, "HKLM", comp_arp, "SystemComponent", 1);

            // 4) Eclipse Adoptium、JavaSoft、Microsoft\JDK 专属键 + Go HKCU\Software\GoProgrammingLanguage\installLocation
            write_test_str(
                &prefix,
                "HKLM",
                r"Software\Eclipse Adoptium\JDK\21.0.6.7\hotspot\MSI",
                "Path",
                &reg_jdk.display().to_string(),
            );
            write_test_str(
                &prefix,
                "HKLM",
                r"Software\JavaSoft\JDK\17.0.9",
                "JavaHome",
                &reg_oracle_jdk.display().to_string(),
            );
            write_test_str(
                &prefix,
                "HKLM",
                r"Software\Microsoft\JDK\21.0.12.101\hotspot\MSI",
                "Path",
                &reg_ms_jdk.display().to_string(),
            );
            write_test_str(
                &prefix,
                "HKCU",
                r"Software\GoProgrammingLanguage",
                "installLocation",
                &reg_go.display().to_string(),
            );

            let ctx = Ctx::at(&home);
            let scan = run_with_reg_root(
                &ctx,
                &Options { roots: vec![empty_scan_root], ..Default::default() },
                Some(&test_reg),
            );

            assert!(
                !scan.installs.iter().any(|i| same_path_ci(&i.root, &sys_comp_dir)),
                "SystemComponent == 1 的注册表子项必须跳过"
            );
            assert!(scan.installs.iter().any(|i| i.runtime == Runtime::Node && same_path_ci(&i.root, &reg_node)));
            assert!(scan.installs.iter().any(|i| i.runtime == Runtime::Python && same_path_ci(&i.root, &reg_py)));
            assert!(scan.installs.iter().any(|i| i.runtime == Runtime::Java && same_path_ci(&i.root, &reg_jdk)));
            assert!(scan.installs.iter().any(|i| i.runtime == Runtime::Java && same_path_ci(&i.root, &reg_oracle_jdk)));
            assert!(scan.installs.iter().any(|i| i.runtime == Runtime::Java && same_path_ci(&i.root, &reg_ms_jdk)));
            assert!(scan.installs.iter().any(|i| i.runtime == Runtime::Go && same_path_ci(&i.root, &reg_go)));

            fs::remove_dir_all(sandbox_dir).unwrap();
        }

        #[test]
        fn windows_filters_bun_node_anywhere_and_excludes_app_resources_or_npx_projects() {
            let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
            let sandbox = sys::real_path(&sys::temp_dir("win-scan-noise"));
            let home = sandbox.join("Users/Alice");
            let work = sandbox.join("work");
            fs::create_dir_all(&home).unwrap();

            // 1. 非 %TEMP% 下的项目构建临时目录 `.build\tmp\bun-node-*`（即使直接把该目录加入 path_dirs）也必须被跳过，绝不作为 Node 登记
            let bun_shim_dir = work.join("coda/.build/tmp/bun-node-34cbb9a40");
            fs::create_dir_all(&bun_shim_dir).unwrap();
            let fake_node_pe =
                build_mock_pe(Some((26, 3, 0, 0)), Some("26.3.0"), None, b"nodejs.org/download/release/v26.3.0/");
            fs::write(bun_shim_dir.join("node.exe"), &fake_node_pe).unwrap();
            assert!(walk::win_should_skip(&work.join("coda/.build/tmp"), OsStr::new("bun-node-34cbb9a40")));
            assert!(walk::win_should_skip(&work.join("DevCaches/Local/npm-cache"), OsStr::new("_npx")));

            // 2. Program Files (x64)、Electron resources\app / default_app、npm-cache\_npx、codex-runtimes\language-servers 均不算用户项目；
            //    当前工作目录（真实存在的非临时用户项目目录）只读判定应为 true。
            let real_home = sys::home_dir().map(|h| sys::real_path(&h)).unwrap_or_else(|| home.clone());
            let cwd = sys::real_path(&std::env::current_dir().unwrap());
            assert!(is_project(&cwd, &real_home), "真实工作区目录应判为用户项目: {}", cwd.display());
            for bad in [
                PathBuf::from(r"D:\Program Files (x64)\Devin\resources\app"),
                cwd.join(r"resources\app"),
                cwd.join(r"app\resources\default_app"),
                cwd.join(r"DevCaches\Local\npm-cache\_npx\a1b2c3d4"),
                cwd.join(r"harness\codex\codex-runtimes\language-servers\ts"),
            ] {
                assert!(!is_project(&bad, &real_home), "非用户项目目录不应通过 is_project: {}", bad.display());
            }

            let ctx = Ctx::at(&home);
            let test_reg =
                crate::win::registry::RegRoot::redirected("Software\\codamend-test\\scan_noise_empty").unwrap();
            let scan = run_with_reg_root(
                &ctx,
                &Options { roots: vec![work.clone()], path_dirs: vec![bun_shim_dir], ..Default::default() },
                Some(&test_reg),
            );

            assert!(
                !scan.installs.iter().any(|i| norm_win_key(&i.root).contains("bun-node-")),
                "任意目录下的 bun-node-* 跳板都不应作为运行时登记: {:?}",
                scan.installs.iter().map(|i| &i.root).collect::<Vec<_>>()
            );

            // 3. 验证 4 类易漏扫的用户项目：① 根目录同处建 venv（`python -m venv .`）；
            //    ② 用户显式传入 `opts.roots` 扫描 `%TEMP%` 下的目录；③ 含 `downloads`/`下载` 子目录的项目；
            //    ④ 自定义工作区点目录（如 `.xpeach\retrieval-lab\serena`）下的项目；同时 `.cargo`/`.vscode`/`.claude` 仍被排除。
            let user_work = home.join("work");
            let root_venv_proj = user_work.join("root_venv_app");
            let dl_sub_proj = user_work.join("portal/downloads/web");
            let dot_ws_proj = user_work.join(".xpeach/retrieval-lab/serena");
            let tool_dot_noise = user_work.join(".vscode/extensions/ext1");
            for d in [&root_venv_proj, &dl_sub_proj, &dot_ws_proj, &tool_dot_noise] {
                fs::create_dir_all(d).unwrap();
            }
            fs::write(root_venv_proj.join("pyproject.toml"), "[project]\nname='a'\n").unwrap();
            fs::write(root_venv_proj.join("pyvenv.cfg"), "version = 3.12.6\n").unwrap();
            fs::write(dl_sub_proj.join("package.json"), "{}").unwrap();
            fs::write(dot_ws_proj.join("pyproject.toml"), "[project]\nname='serena'\n").unwrap();
            fs::write(tool_dot_noise.join("package.json"), "{}").unwrap();

            let scan_projects = run_with_reg_root(
                &ctx,
                &Options { roots: vec![user_work.clone()], ..Default::default() },
                Some(&test_reg),
            );
            let has_proj = |target: &Path| scan_projects.projects.iter().any(|p| same_path_ci(p, target));
            assert!(has_proj(&root_venv_proj), "根目录带 pyvenv.cfg 的项目不得漏扫: {:?}", scan_projects.projects);
            assert!(has_proj(&dl_sub_proj), "含 downloads 子目录的项目不得被误杀: {:?}", scan_projects.projects);
            assert!(has_proj(&dot_ws_proj), "自定义工作区点目录下的项目不得漏扫: {:?}", scan_projects.projects);
            assert!(!has_proj(&tool_dot_noise), ".vscode 等工具缓存点目录仍须排除: {:?}", scan_projects.projects);

            fs::remove_dir_all(sandbox).unwrap();
        }
    }
}
