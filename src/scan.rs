//! 全盘盘点工具链。
//!
//! 先只看目录名和文件名找出候选，再逐个识别。来路不明的程序只做静态识别、绝不执行，
//! 只有系统目录、版本管理器目录和用户自己放进 PATH 的才会真正运行一次来验证。

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    ffi::OsStr,
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
    sync::Mutex,
    time::{Duration, Instant},
};

use crate::{
    model::{Health, Install, OwnerKind, Runtime},
    owner::{self, Place},
    project,
    state::{self, Ctx, Inventory},
    sys::{self, Captured},
    table,
    version::Version,
    walk::{self, Kind, Stats},
};

pub struct Scan {
    pub installs: Vec<Install>,
    /// 含 `pyvenv.cfg` 的目录。
    pub venvs: Vec<PathBuf>,
    /// 当前用户的项目目录，里面有可能声明了版本的文件。
    pub projects: Vec<PathBuf>,
    /// 从别处指向某份安装的链接：有人正经由它们使用那一份。
    pub links: Vec<PathBuf>,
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
    /// 只找这一种运行时。
    pub only: Option<Runtime>,
}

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
const SKIP_HOME: &[&str] = &[
    ".cargo/registry",
    ".rustup/toolchains",
    ".m2/repository",
    ".gradle/caches",
    ".local/share/containers",
    ".local/share/pnpm/store",
    ".cache/pip",
];
/// jenv 不安装 JDK，这里都是指向各个 JDK 的链接。
const JENV: &str = ".jenv/versions";
/// 快速模式的起点：(相对用户目录的路径, 深度)。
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
    (JENV, 0),
    (".jdks", 2),
    (".gradle/jdks", 3),
    ("miniconda3", 3),
    ("anaconda3", 3),
    ("miniforge3", 3),
    ("sdk", 2),
    (".gvm/gos", 2),
    (".goenv/versions", 2),
    ("go/pkg/mod/golang.org", 2),
];
const KNOWN_SYSTEM: &[(&str, u16)] = &[
    ("/usr/bin", 0),
    ("/usr/lib/jvm", 3),
    ("/usr/local", 4),
    ("/usr/local/n/versions/node", 2),
    ("/opt", 4),
    ("/home/linuxbrew/.linuxbrew/Cellar", 3),
];

/// 文件名对应哪个运行时；`python3-config`、`node-gyp` 之类的旁支不算。
///
/// Fedora 的 `/usr/bin/node` 指向 `node-22`，openSUSE 指向 `node22`，Debian 旧版指向 `nodejs`，
/// RHEL 8 的 `python3` 指向 `platform-python3.6`。
fn runtime_of(name: &str) -> Option<Runtime> {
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

pub fn run(ctx: &Ctx, opts: &Options) -> Scan {
    let start = Instant::now();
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
    let links = Mutex::new(Vec::new());
    let push = |list: &Mutex<Vec<PathBuf>>, path| list.lock().unwrap_or_else(|e| e.into_inner()).push(path);
    let stats = walk::walk(
        roots,
        |dir, entries| {
            if entries.iter().any(|e| e.name == "pyvenv.cfg") {
                push(&venvs, dir.to_owned());
                return false;
            }
            if dir.file_name() == Some(OsStr::new("bin")) {
                for e in entries.iter().filter(|e| e.kind != Kind::Dir) {
                    let rt = e.name.to_str().and_then(runtime_of);
                    if rt.is_some_and(|rt| opts.only.is_none_or(|only| only == rt)) {
                        push(&candidates, dir.join(&e.name));
                    }
                }
            } else if entries.iter().any(|e| project::FILES.iter().any(|f| e.name == *f)) && is_project(dir) {
                push(&projects, dir.to_owned());
            }
            if !is_system(dir) || ["/usr/local", "/usr/bin"].iter().any(|p| dir.starts_with(p)) {
                // 同一套软件内部的链接都是相对的；绝对的、往上跳的，或者直接放在家目录里的，才可能通到别处的安装。
                let near = dir == ctx.home || dir.parent() == Some(&ctx.home);
                let outward =
                    |link: &PathBuf| near || fs::read_link(link).is_ok_and(|t| t.is_absolute() || t.starts_with(".."));
                let list = entries.iter().filter(|e| e.kind == Kind::Link).map(|e| dir.join(&e.name));
                list.filter(outward).for_each(|link| push(&links, link));
            }
            true
        },
        |dir, name| {
            // Go 模块缓存里只有自动下载的工具链值得看。
            (dir.ends_with("pkg/mod") && name != "golang.org")
                || SKIP_NAMES.iter().any(|s| name == *s)
                || skip.contains(&dir.join(name))
        },
    );

    let take = |list: Mutex<Vec<PathBuf>>| list.into_inner().unwrap_or_else(|e| e.into_inner());
    let (mut candidates, mut venvs, mut projects) = (take(candidates), take(venvs), take(projects));
    let mut links = take(links);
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
        venvs.extend(last.venvs.into_iter().filter(|v| v.is_dir()));
        projects.extend(last.projects.into_iter().filter(|p| p.is_dir()));
        links.extend(last.links);
    }
    // 用户亲手登记到 jenv 里的 JDK，和放进 PATH 的一样可信。
    let listed = fs::read_dir(ctx.home.join(JENV)).into_iter().flatten().flatten().map(|e| e.path().join("bin"));
    let trusted: Vec<PathBuf> = opts.path_dirs.iter().cloned().chain(listed).collect();
    if opts.only.is_none_or(|rt| rt == Runtime::Java) {
        candidates.extend(trusted[opts.path_dirs.len()..].iter().map(|bin| bin.join("java")));
    }
    let mut installs = identify_all(ctx, candidates, &trusted);
    if opts.sizes {
        for i in installs.iter_mut().filter(|i| i.exclusive()) {
            i.size = Some(walk::size(&i.root));
        }
    }
    let roots: Vec<&Path> = installs.iter().filter(|i| i.exclusive()).map(|i| i.root.as_path()).collect();
    links.retain(|link| {
        let real = fs::canonicalize(link).unwrap_or_default();
        roots.iter().any(|root| real.starts_with(root) && !link.starts_with(root))
    });
    for list in [&mut venvs, &mut projects, &mut links] {
        list.sort();
        list.dedup();
    }
    Scan { installs, venvs, projects, links, stats, elapsed: start.elapsed() }
}

fn is_system(dir: &Path) -> bool {
    ["/usr", "/etc", "/lib", "/var/lib", "/var/cache"].iter().any(|p| dir.starts_with(p))
}

/// 系统目录、缓存和应用内部也有大量 package.json，那些不是用户的项目。
fn is_project(dir: &Path) -> bool {
    !is_system(dir) && !owner::is_hidden(dir) && !owner::is_temp(dir) && sys::uid_of(dir) == Some(sys::euid())
}

/// 只看常见位置，找出某个运行时可以登记的安装。
pub fn known(ctx: &Ctx, rt: Runtime) -> Vec<Install> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path_dirs = std::env::split_paths(&path).filter(|d| d.is_absolute() && !ctx.layout.owns(d)).collect();
    let opts = Options { quick: true, only: Some(rt), path_dirs, ..Default::default() };
    run(ctx, &opts).installs.into_iter().filter(Install::eligible).collect()
}

/// 自己下载的，和登记过的安装所在的位置，包括已经不在了的默认版本：(目录, 深度)。
///
/// 管理器不一定在常见的地方，比如开发容器把 nvm 放在 /usr/local/share/nvm。用它换了版本，新的就在旧的旁边。
fn nearby(ctx: &Ctx) -> BTreeSet<(PathBuf, u16)> {
    let lost = ctx.state.defaults.values().filter_map(|exe| exe.ancestors().nth(2));
    let roots = ctx.state.installs.iter().map(|i| i.root.as_path()).chain(lost);
    let shelves = roots.map(|root| owner::shelf(root).map_or_else(|| (root.to_owned(), 1), |dir| (dir, 3)));
    shelves.chain([(ctx.layout.installs(), 3)]).collect()
}

/// 登记表保存之后，常见安装位置有没有变动。只看两层目录的修改时间，不到一毫秒。
pub fn changed(ctx: &Ctx) -> bool {
    let saved = sys::mtime(&ctx.layout.state()).unwrap_or_default();
    let newer = |dir: &Path| sys::mtime(dir).is_some_and(|t| t >= saved);
    let home = KNOWN_HOME.iter().map(|(p, _)| ctx.home.join(p));
    let system = KNOWN_SYSTEM.iter().map(|(p, _)| PathBuf::from(p));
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
        installs: scan.installs.clone(),
        venvs: scan.venvs.clone(),
        projects: scan.projects.clone(),
        links: scan.links.clone(),
    };
    state::write_json(&ctx.layout.inventory(), &inventory)
}

/// 识别单个目录或可执行文件，供 `codamend adopt <路径>` 使用。
pub fn identify_path(ctx: &Ctx, path: &Path) -> Vec<Install> {
    let bin = if path.is_file() { path.parent().unwrap_or(path).to_owned() } else { path.join("bin") };
    let names = fs::read_dir(&bin).map(|d| d.flatten().map(|e| e.path()).collect::<Vec<_>>()).unwrap_or_default();
    let found = names.into_iter().filter(|p| p.file_name().and_then(OsStr::to_str).and_then(runtime_of).is_some());
    identify_all(ctx, found.collect(), std::slice::from_ref(&bin))
}

fn identify_all(ctx: &Ctx, candidates: Vec<PathBuf>, path_dirs: &[PathBuf]) -> Vec<Install> {
    // 多个名字可能指向同一个文件，按真实路径归并；任意一个入口可信就算可信。
    let mut unique: BTreeMap<PathBuf, (Runtime, bool)> = BTreeMap::new();
    for path in candidates {
        let Ok(mut real) = fs::canonicalize(&path) else { continue };
        if real.ancestors().nth(2).is_some_and(state::stand_in) {
            continue;
        }
        let Some(rt) = real.file_name().and_then(OsStr::to_str).and_then(runtime_of) else { continue };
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
    // 登记过的是用户点过头的，和放进 PATH 的一样可信。
    for (_, (_, sure)) in unique.iter_mut().filter(|(exe, _)| ctx.state.installs.iter().any(|i| i.exe == **exe)) {
        *sure = true;
    }
    let jobs: Vec<_> = unique.into_iter().collect();
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(2, 8);
    let mut installs: Vec<Install> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|t| {
                let jobs = &jobs;
                scope.spawn(move || {
                    jobs.iter()
                        .skip(t)
                        .step_by(threads)
                        .filter_map(|(exe, (rt, sure))| identify(ctx, *rt, exe, *sure))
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

fn identify(ctx: &Ctx, rt: Runtime, exe: &Path, on_path: bool) -> Option<Install> {
    let arch = sys::binary_arch(exe)?;
    let root = exe.parent()?.parent()?.to_owned();
    let guess = static_version(rt, &root, exe);
    let unknown = Version { nums: vec![0], pre: None };
    let shown = guess.clone().unwrap_or_else(|| unknown.clone());
    let managed = ctx.layout.installs();
    let place = Place { managed: &managed, home: &ctx.home, on_path };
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
    let trusted = on_path
        || match install.owner.kind {
            OwnerKind::Managed | OwnerKind::System | OwnerKind::Manager => true,
            OwnerKind::Standalone => ["/opt", "/usr/local"].iter().any(|p| install.root.starts_with(p)),
            _ => false,
        };
    if trusted {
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

/// 不执行程序，仅凭目录里的文件判断版本。
fn static_version(rt: Runtime, root: &Path, exe: &Path) -> Option<Version> {
    let read = |p: &str| fs::read_to_string(root.join(p)).ok();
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
            from_header().or_else(|| node_version_in_binary(exe))
        }
        Runtime::Java => {
            let text = read("release")?;
            let raw = text.lines().find_map(|l| l.strip_prefix("JAVA_VERSION="))?;
            Version::parse(rt, raw.trim_matches('"'))
        }
        Runtime::Go => Version::parse(rt, read("VERSION")?.lines().next()?),
        Runtime::Python => {
            let name = exe.file_name()?.to_str()?;
            let name = name.strip_prefix("platform-").unwrap_or(name);
            let minor = name.strip_prefix("python").filter(|s| s.contains('.'));
            let header = minor.and_then(|m| {
                let text = read(&format!("include/python{m}/patchlevel.h"))?;
                let line = text.lines().find(|l| l.starts_with("#define PY_VERSION "))?.to_owned();
                Version::parse(rt, line.split('"').nth(1)?)
            });
            header.or_else(|| Version::parse(rt, minor?))
        }
    }
}

/// Node 官方二进制内嵌自己的下载地址，里面有完整版本号。
fn node_version_in_binary(exe: &Path) -> Option<Version> {
    const MARK: &[u8] = b"nodejs.org/download/release/v";
    let mut file = fs::File::open(exe).ok()?;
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

fn java_flavor(root: &Path) -> Option<String> {
    let text = fs::read_to_string(root.join("release")).unwrap_or_default();
    let vendor = text.lines().find_map(|l| l.strip_prefix("IMPLEMENTOR=")).map(|v| v.trim_matches('"').to_owned());
    let vendor = vendor.map(|v| match v.as_str() {
        "Eclipse Adoptium" => "Temurin".to_owned(),
        "Azul Systems, Inc." => "Zulu".to_owned(),
        "Amazon.com Inc." => "Corretto".to_owned(),
        "Oracle Corporation" => "Oracle".to_owned(),
        _ => v,
    });
    let jre = (!root.join("bin/javac").exists()).then(|| "JRE".to_owned());
    let parts: Vec<String> = vendor.into_iter().chain(jre).collect();
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// 在干净环境里运行，避免 NODE_OPTIONS、PYTHONHOME 之类的污染影响判断。
fn clean(exe: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(exe);
    cmd.args(args).env_clear().env("PATH", "/usr/bin:/bin").env("HOME", "/nonexistent").env("GOTOOLCHAIN", "local");
    cmd.current_dir("/");
    cmd
}

/// 刚下载好的程序第一次启动。
///
/// 内容已经核对过，慢不代表坏：Python 要先编译标准库，忙碌的虚拟机上可能要几十秒。编译的结果会留下，之后就快了。
pub fn first_run(rt: Runtime, exe: &Path) -> Result<Captured, String> {
    let args = if rt == Runtime::Python { PYTHON_ARGS } else { version_args(rt) };
    sys::capture_within(&mut clean(exe, args), Duration::from_secs(120))
}

/// 让它报出版本的参数。
fn version_args(rt: Runtime) -> &'static [&'static str] {
    match rt {
        Runtime::Node | Runtime::Python => &["--version"],
        Runtime::Java => &["-version"],
        Runtime::Go => &["version"],
    }
}

/// 运行一次并读出它自报的版本；`env` 为空时用干净环境。
///
/// 在家目录里运行：终端一打开就在那里，pyenv、asdf 也会看那里的版本文件。
pub fn version_of(rt: Runtime, exe: &Path, env: Option<&BTreeMap<String, String>>) -> Option<Version> {
    let args = version_args(rt);
    let out = match env {
        None => sys::capture(&mut clean(exe, args)),
        Some(env) => {
            let mut cmd = Command::new(exe);
            sys::capture(cmd.args(args).env_clear().envs(env).current_dir(sys::start_dir(env)))
        }
    }
    .ok()?;
    out.ok.then(|| self_report(rt, &out)).flatten()
}

fn self_report(rt: Runtime, out: &Captured) -> Option<Version> {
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
const PYTHON_ARGS: &[&str] = &[
    "-I",
    "-c",
    "import sys,importlib.util as u;\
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
    let old_python = rt == Runtime::Python && install.version.major() == 2;
    let args = if rt == Runtime::Python && !old_python { PYTHON_ARGS } else { version_args(rt) };
    let out = match sys::capture(&mut clean(&install.exe, args)) {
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
