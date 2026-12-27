//! 垫片：以 node、python 等名字启动时，选好版本再把自己替换成真正的程序。
//!
//! 两条原则：
//! 1. 不改子进程的 PATH。AI 编程工具本身就是 Node 程序，一旦把它所用的版本塞进 PATH，
//!    它打开的每个 shell 都会继承，项目里再敲 node 就永远是工具自己的版本了。
//! 2. 不与用户的明确操作作对。激活的虚拟环境、`nvm use`、改过的 JAVA_HOME 都优先于自动选择。

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow};

use crate::{
    model::{Install, Runtime},
    owner::{self, Env},
    project::{self, Pin},
    resolve::{self, Miss, Why},
    scan,
    state::{self, Ctx},
    sys,
    table::{self, Lister},
    version::Req,
};

const NODE_TOOLS: &[&str] = &["node", "npm", "npx", "corepack"];
const GO_TOOLS: &[&str] = &["go", "gofmt"];
const JAVA_TOOLS: &[&str] = &[
    "java",
    "javac",
    "jar",
    "jarsigner",
    "javadoc",
    "javap",
    "jcmd",
    "jconsole",
    "jdb",
    "jdeprscan",
    "jdeps",
    "jfr",
    "jhsdb",
    "jimage",
    "jinfo",
    "jlink",
    "jmap",
    "jmod",
    "jnativescan",
    "jpackage",
    "jps",
    "jrunscript",
    "jshell",
    "jstack",
    "jstat",
    "jstatd",
    "jwebserver",
    "keytool",
    "rmiregistry",
    "serialver",
    "javah",
    "jhat",
    "native2ascii",
    "rmic",
    "schemagen",
    "wsgen",
    "wsimport",
    "xjc",
];

#[derive(PartialEq)]
enum Role {
    Tool(Runtime),
    /// `python3.12` 这类带小版本的名字，直接指定版本。
    Python(Option<Req>),
    /// 一律经由 `python -m pip`，pip 与 python 永远成对。
    Pip(Option<Req>),
    /// `npm i -g`、`pip install` 装出来的命令。
    Extra,
}

impl Role {
    fn runtime(&self) -> Option<Runtime> {
        match self {
            Role::Tool(rt) => Some(*rt),
            Role::Python(_) | Role::Pip(_) => Some(Runtime::Python),
            Role::Extra => None,
        }
    }
}

#[cfg(windows)]
fn clean_cmd(cmd: &str) -> String {
    let lower = cmd.to_ascii_lowercase();
    for ext in [".exe", ".cmd", ".bat", ".com"] {
        if let Some(stem) = lower.strip_suffix(ext).filter(|s| !s.is_empty()) {
            return stem.to_owned();
        }
    }
    lower
}

fn role(cmd: &str) -> Role {
    #[cfg(windows)]
    let cleaned = clean_cmd(cmd);
    #[cfg(windows)]
    let cmd = cleaned.as_str();
    let versioned = |rest: &str| match rest {
        "" | "3" => Some(None),
        // 只认纯版本号：python3.12-config 是另一个程序。
        r => {
            let minor = r.strip_prefix("3.")?;
            let digits = !minor.is_empty() && minor.bytes().all(|b| b.is_ascii_digit());
            digits.then(|| Req::parse(Runtime::Python, r))?.map(Some)
        }
    };
    if let Some(req) = cmd.strip_prefix("python").and_then(versioned) {
        Role::Python(req)
    } else if let Some(req) = cmd.strip_prefix("pip").and_then(versioned) {
        Role::Pip(req)
    } else if NODE_TOOLS.contains(&cmd) {
        Role::Tool(Runtime::Node)
    } else if JAVA_TOOLS.contains(&cmd) {
        Role::Tool(Runtime::Java)
    } else if GO_TOOLS.contains(&cmd) {
        Role::Tool(Runtime::Go)
    } else {
        Role::Extra
    }
}

/// 是不是运行时自己的命令，如 node、pip3.12、javac。
pub fn is_tool(cmd: &str) -> bool {
    role(cmd) != Role::Extra
}

/// 垫片入口。成功时进程已被替换，不会返回。
pub fn run(cmd: &str) -> ExitCode {
    match launch(cmd) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("codamend: {e:#}");
            ExitCode::from(127)
        }
    }
}

fn launch(cmd: &str) -> Result<u8> {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let mut ctx = match Ctx::load() {
        Ok(ctx) => ctx,
        Err(e) => {
            // 登记表或配置坏了不能连累用户的命令，退回 PATH 里原来的那个。
            let Some(next) = next_in_path(cmd, |_| false) else { return Err(e) };
            eprintln!("codamend: {e:#}\n  这次改用 {}", next.display());
            let mut child = Command::new(&next);
            detour(cmd, child.args(&args))?;
            return Err(sys::replace_process(&mut child)).with_context(|| format!("无法启动 {}", next.display()));
        }
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| "/".into());
    let route = route(&mut ctx, cmd, &cwd, &args)?;
    // 上面各条路都已经排除了自己，这里是最后一道保险：报错总好过一直占满一个核。
    anyhow::ensure!(!is_self(&route.program), "{cmd} 绕回了 codamend 自己。重新登记：codamend rescue --apply");
    let mut child = Command::new(&route.program);
    child.args(&route.lead).args(&args);
    if let Some(dir) = beside_corepack(cmd, &args, &route) {
        child.arg("--install-directory").arg(dir);
    }
    if route.outside {
        detour(cmd, &mut child)?;
    }
    if GO_TOOLS.contains(&cmd) {
        // 旧教程常把 GOROOT 写死在启动脚本里，换了版本就编译失败；go 自己知道该用哪个。
        child.env_remove("GOROOT");
    }
    if std::env::var_os("CODAMEND_DEBUG").is_some() {
        eprintln!("codamend: {cmd} → {child:?}");
    }
    remind(&ctx, &route, &mut child);
    if adds_commands(cmd, &args) {
        // 装完可能多出新命令，要等它结束再补垫片，所以不能替换进程。
        let code = sys::run_foreground(&mut child)?;
        if let Err(e) = refresh_extras(&ctx) {
            eprintln!("codamend: 刷新命令失败：{e:#}");
        }
        return Ok(code);
    }
    Err(sys::replace_process(&mut child)).with_context(|| format!("无法启动 {}", route.program.display()))
}

/// `corepack enable` 把 yarn、pnpm 装在 PATH 里的 corepack 旁边，那是垫片目录，一刷新就清掉了。
/// 替它指明真正的 corepack 所在的目录，和没有垫片时一样。
fn beside_corepack(cmd: &str, args: &[OsString], route: &Route) -> Option<PathBuf> {
    let switch = args.first().is_some_and(|a| a == "enable" || a == "disable");
    let named = args.iter().any(|a| a.as_encoded_bytes().starts_with(b"--install-directory"));
    let real = route.lead.last().map_or(route.program.as_path(), Path::new);
    (cmd == "corepack" && switch && !named).then(|| real.parent().map(Path::to_owned))?
}

/// 选中的版本够不上项目要求时，返回那条声明。
fn unmet<'a>(install: &Install, why: &'a Why) -> Option<&'a Pin> {
    let Why::Project(pin) = why else { return None };
    pin.short(install.runtime, &install.version).then_some(pin)
}

/// 用的不是用户要的那个版本时提醒一次。`npm run` 会层层启动子进程，记在环境变量里，免得每一层都说一遍。
fn remind(ctx: &Ctx, route: &Route, child: &mut Command) {
    const TOLD: &str = "_CODAMEND_TOLD";
    let Some(install) = &route.install else { return };
    let (id, version) = (install.runtime.id(), &install.version);
    let lost = ctx.missing_default(install.runtime).filter(|_| matches!(route.why, Why::Highest));
    let (about, text) = if let Some(pin) = unmet(install, &route.why) {
        let (file, raw) = (ctx.show(&pin.file), &pin.raw);
        (pin.file.as_path(), format!("{file} 要求 {id} {raw}，本机没有，先用 {version} 运行。补齐：codamend install"))
    } else if let Some(lost) = lost {
        let (name, place) = (install.runtime.label(), ctx.show(lost));
        let how = format!("选一个当默认：codamend use {id}@{version}");
        (lost, format!("默认的 {name} 已经不在了（原在 {place}），先用 {version} 运行。{how}"))
    } else {
        return;
    };
    if std::env::var_os(TOLD).is_some_and(|told| told == about) {
        return;
    }
    eprintln!("codamend: {text}");
    child.env(TOLD, about);
}

/// 交给 PATH 里的下一个程序之前记一笔。
///
/// 它可能是另一个管理器的垫片，又回到 PATH 里来找，找到的还是我们。这样绕下去永远不会结束。
/// 正常的嵌套，比如 `npm run` 套着 `npm run`，一分钟之内到不了这么多层。
fn detour(cmd: &str, child: &mut Command) -> Result<()> {
    const TRAIL: &str = "_CODAMEND_DETOUR";
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let trail = std::env::var(TRAIL).unwrap_or_default();
    let (count, since) = trail
        .split_once(' ')
        .and_then(|(count, since)| Some((count.parse::<u32>().ok()?, since.parse::<u64>().ok()?)))
        .filter(|(_, since)| now.saturating_sub(*since) < 60)
        .unwrap_or((0, now));
    let program = child.get_program().display();
    anyhow::ensure!(count < 40, "{cmd} 交给 {program} 之后又绕了回来，已经停下。检查：codamend doctor");
    child.env(TRAIL, format!("{} {since}", count + 1));
    Ok(())
}

/// PATH 里排在垫片之后的同名命令；`skip` 排除不要的，比如我们自己的目录。
fn next_in_path(cmd: &str, skip: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    next_in(&path_dirs(), cmd, skip)
}

fn path_dirs() -> Vec<PathBuf> {
    std::env::var_os("PATH").map(|path| std::env::split_paths(&path).collect()).unwrap_or_default()
}

fn next_in(path: &[PathBuf], cmd: &str, skip: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let mut places = path.iter().map(|dir| dir.join(cmd));
    places.find(|p| p.is_absolute() && !skip(p) && sys::is_executable(p) && !is_self(p))
}

/// PATH 里写成相对路径的目录（`./node_modules/.bin`、`./.venv/bin`）跟着当前目录走，里面是项目自己的。
/// 没有垫片时最先找到的是它，就照旧用它。返回那个目录和里面的程序。
fn nearby(ctx: &Ctx, path: &[PathBuf], cmd: &str, cwd: &Path) -> Option<(PathBuf, PathBuf)> {
    // 多数人的 PATH 里没有这样的目录，不用逐个去看。
    path.iter().find(|dir| dir.is_relative())?;
    let has = |dir: &PathBuf| {
        let program: PathBuf = cwd.join(dir).join(cmd).components().collect();
        let usable = !ctx.layout.owns(&program) && sys::is_executable(&program) && !is_self(&program);
        usable.then(|| (dir.clone(), program))
    };
    path.iter().find_map(has).filter(|(dir, _)| dir.is_relative())
}

/// 不经过任何版本管理器时会用到的那一份。
fn system(ctx: &Ctx, cmd: &str) -> Option<PathBuf> {
    // 管理器的垫片要么放在 shims 里，要么是一个链接，指向管理器自己。
    let relay = |p: &Path| {
        let real = fs::canonicalize(p).unwrap_or_default();
        let name = real.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        p.parent().is_some_and(|dir| dir.ends_with("shims")) || ["volta-shim", "mise", "rtx", "asdf"].contains(&name)
    };
    next_in_path(cmd, |p| ctx.layout.owns(p) || relay(p))
}

/// 是不是垫片自己。选中它，命令就会不停地启动自己，永远不会结束。
fn is_self(program: &Path) -> bool {
    let me = std::env::current_exe().ok().and_then(|me| sys::file_id(&me));
    let real = fs::canonicalize(program).unwrap_or_default();
    (me.is_some() && sys::file_id(program) == me) || real.ancestors().nth(2).is_some_and(state::stand_in)
}

fn adds_commands(cmd: &str, args: &[OsString]) -> bool {
    #[cfg(windows)]
    let cleaned = clean_cmd(cmd);
    #[cfg(windows)]
    let cmd = cleaned.as_str();
    let has = |names: &[&str]| args.iter().any(|a| names.iter().any(|n| a == n));
    match role(cmd) {
        Role::Tool(_) if cmd == "npm" => has(&["-g", "--global", "--location=global"]),
        Role::Tool(_) if cmd == "corepack" => has(&["enable", "disable"]),
        Role::Python(_) => has(&["-m"]) && has(&["pip"]) && has(&["install", "uninstall"]),
        Role::Pip(_) => has(&["install", "uninstall"]),
        _ => false,
    }
}

/// 一条命令的去向。
pub struct Route {
    /// 一律是绝对路径：Python 靠 `argv[0]` 定位标准库，传裸名字会让它找到垫片头上。
    pub program: PathBuf,
    /// 放在用户参数之前的参数。
    lead: Vec<OsString>,
    /// 临时切换到的版本可能没有登记过。
    pub install: Option<Install>,
    pub why: Why,
    /// 是在 PATH 里往后找到的，不知道它究竟是什么。
    outside: bool,
}

pub fn route(ctx: &mut Ctx, cmd: &str, cwd: &Path, args: &[OsString]) -> Result<Route> {
    let role = role(cmd);
    let direct = |program, why, outside| Ok(Route { program, lead: Vec::new(), install: None, why, outside });
    let forced = |rt| std::env::var_os(resolve::override_var(rt)).is_some_and(|v| !v.is_empty());
    let mut cwd = cwd;
    if !role.runtime().is_some_and(forced) {
        let interpreter = cmd == "node" || role == Role::Python(None);
        if let Some(script) = global_script(cmd, args).filter(|_| interpreter) {
            let beside = script.with_file_name(cmd);
            if !ctx.layout.owns(&beside) && sys::is_executable(&beside) {
                return direct(beside, Why::Global, false);
            }
            // 装在自定义前缀里的全局工具，旁边没有解释器：用默认版本，不受当前项目影响。
            cwd = Path::new("/");
        }
        if let Some((dir, program)) = nearby(ctx, &path_dirs(), cmd, cwd) {
            return direct(program, Why::Nearby(dir), true);
        }
        if let Some((to, how)) = role.runtime().and_then(|rt| session(ctx, rt, cmd, cwd)).or_else(|| activated(cmd)) {
            // pip 必须与 python3 成对，否则装好的包 python3 看不到。
            let python = match &role {
                Role::Pip(None) => Some("python3".to_owned()),
                Role::Pip(Some(_)) => Some(cmd.replacen("pip", "python", 1)),
                _ => None,
            };
            let (found, lead, outside) = match (to, python) {
                (To::Dir(program), _) => (Some(program), Vec::new(), false),
                (To::System, None) => (system(ctx, cmd), Vec::new(), true),
                (To::System, Some(python)) => (system(ctx, &python), vec!["-m".into(), "pip".into()], true),
            };
            if let Some(program) = found {
                return Ok(Route { program, lead, install: None, why: Why::Session(how), outside });
            }
        }
    }
    let (install, why) = match &role {
        Role::Python(Some(req)) | Role::Pip(Some(req)) => settle(ctx, &[Runtime::Python], |ctx| {
            let found = resolve::best(ctx, Runtime::Python, req).cloned();
            Ok((found.with_context(|| format!("{cmd} 对应的 Python 已不在本机"))?, Why::Named))
        })?,
        Role::Extra => settle(ctx, &[Runtime::Node, Runtime::Python], |ctx| {
            let found = provider(ctx, cmd, cwd).cloned();
            Ok((found.with_context(|| format!("没有哪个已登记的版本提供 {cmd}"))?, Why::Package))
        })?,
        Role::Tool(_) | Role::Python(None) | Role::Pip(None) => {
            let rt = role.runtime().unwrap_or(Runtime::Python);
            settle(ctx, &[rt], |ctx| {
                resolve::choose(ctx, rt, cwd)
                    .map(|c| (c.install.clone(), c.why))
                    .map_err(|miss| anyhow!(explain(&miss)))
            })?
        }
    };
    let outside = |cmd: &str| next_in_path(cmd, |p| ctx.layout.owns(p));
    // 老系统的 `python` 是 Python 2，没有明确要求换版本时照旧用它。
    if matches!(cmd, "python" | "pip")
        && matches!(why, Why::Default | Why::Highest)
        && let Some(python) = outside("python").and_then(|next| ctx.state.split_python.program(&next))
        && let Some(program) = if cmd == "python" { Some(python) } else { outside(cmd) }
    {
        return direct(program, why, true);
    }
    if role == Role::Tool(Runtime::Node)
        && let Some(script) = upgraded(ctx, cmd, &install, &path_dirs())
    {
        let program = install.exe.clone();
        return Ok(Route { program, lead: vec![script.into()], install: Some(install), why, outside: false });
    }
    // Debian 的 nodejs 不带 npm：先找同一个大版本里带它的，再看用户原来有没有别的来源。
    // pip 不能这样找：它必须与 python3 成对，否则装好的包 python3 看不到。
    let line = |i: &Install| i.version.line(i.runtime);
    let install = if offers(&install, cmd) || !matches!(role, Role::Tool(_)) {
        install
    } else {
        let twins = ctx.installs_of(install.runtime).filter(|i| offers(i, cmd) && line(i) == line(&install));
        twins.max_by(|a, b| a.version.cmp(&b.version)).cloned().unwrap_or(install)
    };
    if !offers(&install, cmd)
        && let Some(program) = outside(cmd)
    {
        return direct(program, why, true);
    }
    if !offers(&install, cmd) {
        let rt = install.runtime;
        let has: Vec<String> =
            ctx.installs_of(rt).filter(|i| offers(i, cmd)).map(|i| format!("{}@{}", rt.id(), i.version)).collect();
        let how = match has.first() {
            Some(other) => format!("换成带它的版本：codamend use {other}"),
            None => format!("装一份完整的：codamend install {}", rt.id()),
        };
        anyhow::bail!("{} {} 不带 {cmd}。{how}", rt.label(), install.version);
    }
    let (program, lead) = match role {
        Role::Python(_) => (install.exe.clone(), Vec::new()),
        Role::Pip(_) => (install.exe.clone(), vec!["-m".into(), "pip".into()]),
        Role::Tool(_) | Role::Extra => {
            let tool = install.tool(cmd);
            match table::env_command(&tool) {
                // 直接用选定的 node 去跑，不再绕回垫片重新解析。
                Some(words) if words[0] == "node" && install.runtime == Runtime::Node => {
                    let flags = words.into_iter().skip(1).map(OsString::from);
                    (install.exe.clone(), flags.chain([tool.into()]).collect())
                }
                _ => (tool, Vec::new()),
            }
        }
    };
    Ok(Route { program, lead, install: Some(install), why, outside: false })
}

/// 用户自己升级过的 npm、corepack。`sudo npm i -g npm` 会装到 /usr/local，设过 `prefix` 的装到那里，
/// 都不属于哪一份 Node，却排在它自带的那个前面，用户敲的一直是它。换回自带的，就是悄悄降级。
fn upgraded(ctx: &Ctx, cmd: &str, install: &Install, path: &[PathBuf]) -> Option<PathBuf> {
    if cmd == "node" {
        return None;
    }
    let next = |cmd: &str| next_in(path, cmd, |p| ctx.layout.owns(p));
    let script = next(cmd)?;
    let real = fs::canonicalize(&script).ok()?;
    let by_node = table::env_command(&real).is_some_and(|words| words[0] == "node");
    let bundled = |i: &Install| {
        fs::canonicalize(i.tool(cmd)).is_ok_and(|own| own == real) || i.exclusive() && real.starts_with(&i.root)
    };
    // 旁边就有 node 的，是那一份 node 自带的。
    let beside = sys::is_executable(&script.with_file_name("node"));
    if !by_node || beside || ctx.installs_of(Runtime::Node).any(bundled) {
        return None;
    }
    // 它原来是和 PATH 里的 node 搭着用的。选中的还是那一份就照旧，哪怕它声明不支持；是另一份时，用那一份自带的。
    if let Some(node) = next("node") {
        return (fs::canonicalize(node).ok().as_ref() == Some(&install.exe)).then_some(script);
    }
    let text = real.ancestors().find_map(|dir| sys::read_text(&dir.join("package.json")))?;
    let doc: serde_json::Value = serde_json::from_str(&text).ok()?;
    let runs = match doc["engines"]["node"].as_str() {
        Some(range) => Req::parse_npm(Runtime::Node, range)?.matches(Runtime::Node, &install.version, true),
        None => true,
    };
    runs.then_some(script)
}

/// 接管之后，PATH 是 `path` 的入口里 npm 或 corepack 用的是哪一份脚本。
pub fn companion(ctx: &Ctx, cmd: &str, install: &Install, path: &[PathBuf]) -> Option<PathBuf> {
    let own = || offers(install, cmd).then(|| install.tool(cmd));
    upgraded(ctx, cmd, install, path).or_else(own)
}

/// `#!/usr/bin/env node` 的全局工具会以“node 脚本绝对路径”的形式来到这里。
///
/// claude、codex 这类工具常在版本很旧的项目里使用，跟着项目声明走会直接崩溃，
/// 所以要与项目自己的脚本（`node_modules/.bin` 或相对路径）区分开。
fn global_script(cmd: &str, args: &[OsString]) -> Option<PathBuf> {
    let script = Path::new(args.iter().find(|a| !a.as_encoded_bytes().starts_with(b"-"))?);
    let dir = script.parent().filter(|d| d.is_absolute() && !d.ends_with("node_modules/.bin"))?;
    (listed(dir) || sys::is_executable(&dir.join(cmd))).then(|| script.to_owned())
}

/// 目录是否在当前 PATH 里。
fn listed(dir: &Path) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d == dir))
}

/// 环境变量，空的等于没设。
fn var(name: &str) -> Option<PathBuf> {
    sys::env(name).map(PathBuf::from)
}

/// 终端刚打开时某个变量的值，由 env.sh 记下，没有设过的是空的。
/// 外层是 None 说明这个会话没有经过 env.sh，或者启动脚本中途就 return 了，没有记全，无从比较。
fn opened(name: &str) -> Option<String> {
    let record = std::env::var("_CODAMEND_BASE").ok().filter(|r| r.starts_with("full;"))?;
    let found = record.split(';').find_map(|part| part.split_once('=').filter(|(k, _)| *k == name));
    Some(found.map(|(_, v)| v.to_owned()).unwrap_or_default())
}

/// 用户在当前终端里切换到了哪里。
enum To {
    Dir(PathBuf),
    /// 切回了系统自带的，即 PATH 里排在各个管理器之后的那一份。
    System,
}

/// 激活了的虚拟环境和 conda 环境。它们里面装的命令不管叫什么都优先。
fn activated(cmd: &str) -> Option<(To, &'static str)> {
    let bin = |name: &str| var(name).map(|root| root.join("bin")).filter(|dir| listed(dir));
    let base = std::env::var("CONDA_DEFAULT_ENV").is_ok_and(|env| env.is_empty() || env == "base");
    // 启动时就自动激活的 base 和装在别处的 Python 没有区别；自己动手激活的是要换到那里。
    // `conda run -n base` 里各个变量都和外面一样，只多一个 CONDA_ROOT。
    let changed = |name: &str| opened(name).is_some_and(|was| var(name).unwrap_or_default() != Path::new(&was));
    let by_hand = || changed("CONDA_PREFIX") || changed("CONDA_ROOT");
    let venv = bin("VIRTUAL_ENV").map(|dir| (dir, "已激活的虚拟环境"));
    let conda = bin("CONDA_PREFIX").filter(|_| !base || by_hand()).map(|dir| (dir, "已激活的 conda 环境"));
    let found = venv.into_iter().chain(conda).map(|(dir, how)| (dir.join(cmd), how));
    found.into_iter().find(|(p, _)| sys::is_executable(p) && !is_self(p)).map(|(p, how)| (To::Dir(p), how))
}

/// 当前终端里已经明确切换过的版本。
///
/// nvm、conda、SDKMAN 切换版本时在 PATH 里原位替换自己的目录，结果仍排在垫片后面；nodenv、pyenv 等只设一个变量，
/// 等它们的垫片来读。不照顾它们的话，用户看到的是“切换成功”，实际版本却没变。
fn session(ctx: &Ctx, rt: Runtime, cmd: &str, cwd: &Path) -> Option<(To, &'static str)> {
    if let Some(found) = activated(cmd) {
        return Some(found);
    }
    let mut found: Vec<(To, &'static str)> = Vec::new();
    let mut go = |dir: PathBuf, how| found.push((To::Dir(dir.join(cmd)), how));
    let env: Env = &var;
    for shelf in resolve::SHELVES.iter().filter(|s| s.runtime == rt) {
        let Ok(now) = std::env::var(shelf.switch) else { continue };
        // 写在启动脚本里的不算切换：救援时已经按各个入口实际用到的定好了默认版本。
        if now.is_empty() || opened(shelf.switch).as_ref() == Some(&now) {
            continue;
        }
        // pyenv 可以同时写几个版本，用冒号隔开，排在最前的说了算。
        let name = now.split(':').next().unwrap_or_default().trim();
        if name == "system" {
            return Some((To::System, shelf.switch));
        }
        for dir in shelf.bins(&owner::home_of(shelf.manager, env, &ctx.home), name) {
            go(dir, shelf.switch);
        }
    }
    let was = |name: &str| opened(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    match rt {
        Runtime::Node => {
            match var("NVM_BIN") {
                Some(now)
                    if opened("NVM_BIN").is_some_and(|was| now != Path::new(&was)) || reselected(cwd, &ctx.home) =>
                {
                    go(now, "nvm use")
                }
                None if was("NVM_BIN").is_some() => return Some((To::System, "nvm deactivate")),
                _ => {}
            }
            // fnm 给每个终端建一个链接，初始指向 default 别名。切换之后直接指向那个版本的目录，
            // 哪怕选的就是 default 那个版本，所以看链接里写的，不看它最终是谁。
            if let Some(now) = var("FNM_MULTISHELL_PATH") {
                let to = fs::read_link(&now).unwrap_or_default();
                if to.starts_with("/dev/null") {
                    return Some((To::System, "fnm use system"));
                }
                if let Ok(real) = fs::canonicalize(now)
                    && !to.ends_with("aliases/default")
                {
                    go(real.join("bin"), "fnm use");
                }
            }
        }
        Runtime::Python => {
            let versions = owner::home_of("pyenv", env, &ctx.home).join("versions");
            if let Some(dir) = named_env(&versions, cwd, &ctx.home) {
                go(dir, "pyenv 虚拟环境");
            }
            // 默认版本是别处的一份时，退出 base 不影响它。
            let base = was("CONDA_PREFIX").filter(|_| var("CONDA_PREFIX").is_none());
            if base.is_some_and(|base| ctx.default_of(rt).is_some_and(|i| i.root == sys::real_path(&base))) {
                return Some((To::System, "conda deactivate"));
            }
        }
        Runtime::Java => {
            if let Some(home) = var("JAVA_HOME").filter(|_| opened("JAVA_HOME").is_some()) {
                go(home.join("bin"), "JAVA_HOME");
            }
        }
        Runtime::Go => {}
    }
    let usable = |to: &To| matches!(to, To::Dir(p) if sys::is_executable(p) && !is_self(p));
    found.into_iter().find(|(to, _)| usable(to))
}

/// 敲了 `nvm use`，选的恰好是终端刚打开时的那个版本，NVM_BIN 前后一样，看不出来。
///
/// env.sh 在 NVM_INC 末尾添了一个斜杠，nvm 每次切换都会重写它，斜杠就没了。
/// 脚本和 git 钩子自己加载一遍 nvm.sh 时也会重写它，那不是谁选的，所以只认终端里敲的。
fn reselected(cwd: &Path, home: &Path) -> bool {
    let was = opened("NVM_INC").filter(|v| !v.is_empty());
    let again = was.is_some_and(|was| std::env::var("NVM_INC").is_ok_and(|now| now != was));
    // `nvm exec` 和 `nvm run` 把选定的版本写在这里，在脚本里用也算数。
    let named = || var("NODE_VERSION").is_some_and(|v| var("NVM_BIN").is_some_and(|bin| bin.ends_with(v.join("bin"))));
    // 有人让 cd 自动运行 `nvm use`，一离开项目就切回 nvm 的默认版本，那不是他选的。
    // 写了 .nvmrc 的项目里，这样的设置早就按它切好了，还和它不一样，就是他自己切的。
    let auto = || opened("NVM_CD").is_some_and(|v| !v.is_empty());
    let pinned = || project::find(Runtime::Node, cwd, home).is_some_and(|pin| pin.file.ends_with(".nvmrc"));
    again && (named() || sys::typed("NVM_INC") && (!auto() || pinned()))
}

/// pyenv-virtualenv 用户的 `.python-version` 里写的是环境名而不是版本号。
fn named_env(versions: &Path, cwd: &Path, home: &Path) -> Option<PathBuf> {
    let dirs = cwd.ancestors().take_while(|dir| !home.starts_with(dir));
    let text = dirs.into_iter().find_map(|d| sys::read_text(&d.join(".python-version")))?;
    let name = text.lines().next()?.trim();
    let plain = Req::parse(Runtime::Python, name).is_some() || name.is_empty() || name.contains('/');
    (!plain).then(|| versions.join(name).join("bin"))
}

/// 按登记表选一份。对不上时可能是刚用 nvm、uv 之类装过、升级过或卸载过，补扫一次再选；平时没有额外开销。
fn settle(ctx: &mut Ctx, rts: &[Runtime], choose: impl Fn(&Ctx) -> Result<(Install, Why)>) -> Result<(Install, Why)> {
    let settled = |ctx: &Ctx| {
        let found = choose(ctx).ok().filter(|(install, _)| install.fresh())?;
        let lost: Vec<_> = rts.iter().filter_map(|rt| Some((*rt, ctx.missing_default(*rt)?))).collect();
        // 先卸掉旧的、过后才用 `nvm alias default` 指定新的，这时安装目录没有变动，要另外看。
        let named = || lost.iter().any(|(rt, lost)| resolve::heir(ctx, *rt, lost, ctx.state.lost.get(rt)).is_some());
        let sure = lost.is_empty() && unmet(&found.0, &found.1).is_none();
        (sure || !scan::changed(ctx) && !named()).then_some(found)
    };
    if let Some(found) = settled(ctx) {
        return Ok(found);
    }
    // 并行编译会同时启动许多个，排在后面的等到锁时，前面的多半已经补扫过了。
    let lock = ctx.begin();
    if let Some(found) = settled(ctx) {
        return Ok(found);
    }
    // 临时文件写不了时，每个程序看上去都是坏的，扫了也白扫。
    if sys::scratch().is_some() {
        rescan(ctx, rts);
        // 登记表写不进去（磁盘满了、目录只读）不耽误这一次，下次再扫就是。
        if lock.is_ok() {
            let _ = keep(ctx);
        }
    }
    choose(ctx)
}

/// 重新盘点：常见位置扫一遍，已经登记的逐个复核。只改内存里的登记表。
fn rescan(ctx: &mut Ctx, rts: &[Runtime]) {
    // 垫片可能是某个项目的脚本调用的，那时的 PATH 由脚本说了算，不是用户放的。
    let path: Vec<PathBuf> = scan::around(ctx).into_iter().filter(|dir| !owner::stray(dir, &ctx.home)).collect();
    for rt in rts {
        let found = scan::known(ctx, *rt, path.clone());
        ctx.adopt(found);
        // 用户亲自登记的位置不在常见目录里，逐个复核。
        // 变了的重新识别一遍，要运行它。跟着仓库来的随时可能换成别的程序，不能因为登记过就运行。
        let stale = ctx.installs_of(*rt).filter(|i| !i.fresh() && ctx.vouched(i));
        let stale: Vec<PathBuf> = stale.map(|i| i.exe.clone()).collect();
        let found: Vec<_> = stale.iter().flat_map(|exe| scan::identify_path(ctx, exe)).collect();
        ctx.adopt(found.into_iter().filter(Install::eligible));
    }
    // 复核不出结果的记下新时间，免得以后每次都重扫。
    for i in ctx.state.installs.iter_mut().filter(|i| rts.contains(&i.runtime) && !i.fresh()) {
        i.mtime = Install::stamp(&i.exe).unwrap_or_default();
    }
}

fn keep(ctx: &Ctx) -> Result<()> {
    ctx.save()?;
    refresh(ctx)
}

/// 让登记表跟上别的工具刚装上、刚卸掉的版本。垫片用到时自己会跟上，直接读登记表的命令要先做这一步。
pub fn catch_up(ctx: &mut Ctx) -> Result<()> {
    let moved = |ctx: &Ctx| ctx.state.installs.iter().any(|i| !i.fresh()) || scan::changed(ctx);
    // 临时文件写不了时，每个程序看上去都是坏的，不能拿来更新登记。
    if ctx.state.installs.is_empty() || !moved(ctx) || sys::scratch().is_none() {
        return Ok(());
    }
    let _lock = ctx.begin()?;
    rescan(ctx, &Runtime::ALL);
    keep(ctx)
}

pub fn explain(miss: &Miss) -> String {
    let id = miss.runtime.id();
    let var = resolve::override_var(miss.runtime);
    let mut text = format!("{id} 需要 {}（来自 {}），本机没有符合的版本", miss.wanted, miss.source);
    if !miss.have.is_empty() {
        text += &format!("\n  已有：{}", miss.have.join("、"));
    }
    text += &match miss.source.as_str() {
        s if s == var => format!("\n  安装：codamend install {id}@{}", miss.wanted),
        resolve::BY_DEFAULT => format!("\n  安装：codamend install {id}"),
        _ => "\n  安装：在项目目录运行 codamend install".into(),
    };
    if let Some(have) = miss.have.first() {
        text += &format!("\n  只想这一次用已有版本：{var}={have}");
    }
    text
}

/// 能安全枚举附加命令的安装：独占目录，且不是 conda 那种混装了整套系统工具的。
fn has_extras(i: &Install) -> bool {
    matches!(i.runtime, Runtime::Node | Runtime::Python)
        && i.eligible()
        && i.exclusive()
        && i.flavor.as_deref() != Some("conda")
}

/// 附加命令由谁提供：先看当前目录该用的版本，它没有再找其他版本，免得切换版本后命令消失。
pub fn provider<'a>(ctx: &'a Ctx, cmd: &str, cwd: &Path) -> Option<&'a Install> {
    let offers = |i: &&Install| has_extras(i) && sys::is_executable(&i.tool(cmd));
    [Runtime::Node, Runtime::Python].into_iter().find_map(|rt| {
        let preferred = resolve::choose(ctx, rt, cwd).ok().map(|c| c.install).filter(offers);
        preferred.or_else(|| ctx.installs_of(rt).filter(offers).max_by(|a, b| a.version.cmp(&b.version)))
    })
}

/// 放在 PATH 最前面的命令，只包含本机确实有的。
///
/// 默认的那份被卸掉之后也要留着：撤掉垫片，命令会在它还有别的版本可用时整个消失。
pub fn front(ctx: &Ctx) -> BTreeMap<String, Runtime> {
    let mut out = BTreeMap::new();
    let managed = |rt| resolve::standing(ctx, rt).is_some();
    let mut put = |name: &str, rt| out.insert(name.to_owned(), rt);
    // 默认版本不带的命令也要有：Debian 的 nodejs 没有 npm，而项目用的那个版本可能有。
    for (rt, tools) in [(Runtime::Node, NODE_TOOLS), (Runtime::Java, JAVA_TOOLS), (Runtime::Go, GO_TOOLS)] {
        let managed = managed(rt);
        tools.iter().filter(|t| managed && ctx.installs_of(rt).any(|i| offers(i, t))).for_each(|t| {
            put(t, rt);
        });
    }
    if managed(Runtime::Python) {
        for cmd in ["python", "python3", "pip", "pip3"] {
            if ctx.installs_of(Runtime::Python).any(|i| offers(i, cmd)) {
                put(cmd, Runtime::Python);
            }
        }
        for other in ctx.installs_of(Runtime::Python).filter(|i| offers(i, "python")) {
            let minor = other.version.line_text(Runtime::Python);
            put(&format!("python{minor}"), Runtime::Python);
            if !other.lacks("no-pip") {
                put(&format!("pip{minor}"), Runtime::Python);
            }
        }
    }
    out
}

/// 这份安装带不带某条命令。它可能刚被别的工具卸掉，还没从登记表里清理。
pub fn offers(i: &Install, cmd: &str) -> bool {
    i.eligible()
        && match role(cmd) {
            Role::Python(_) => i.exe.exists(),
            Role::Pip(_) => i.exe.exists() && !i.lacks("no-pip"),
            Role::Tool(_) | Role::Extra => sys::is_executable(&i.tool(cmd)),
        }
}

fn extras(ctx: &Ctx) -> impl Iterator<Item = String> {
    let installs = ctx.state.installs.iter().filter(|i| has_extras(i));
    let files = installs.filter_map(|i| fs::read_dir(i.bin()).ok()).flat_map(|dir| dir.flatten());
    files
        .filter(|e| sys::is_executable(&e.path()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| role(n) == Role::Extra)
}

/// 命令表只收我们目录里背后确实还有东西的命令。
///
/// 版本被它自己的管理器卸掉之后，链接要到下次刷新才清理。这期间它还看得到，运行起来却什么都没有，
/// 算作能用的话，救援一刷新就成了“命令丢失”。
pub fn drop_stale(ctx: &Ctx, lister: &mut Lister) {
    let live: BTreeSet<String> = front(ctx).into_keys().chain(extras(ctx)).chain(["codamend".to_owned()]).collect();
    for dir in [ctx.layout.path_entry(), ctx.layout.shims()] {
        lister.only(&dir, |cmd| live.contains(cmd));
    }
    lister.only(&ctx.layout.extras(), |cmd| live.contains(cmd));
    lister.only(&ctx.layout.current_java().join("bin"), |cmd| !is_tool(cmd) || live.contains(cmd));
}

/// 让目录里恰好只有指定的这些链接。
fn sync(dir: &Path, want: &BTreeMap<String, PathBuf>) -> Result<()> {
    fs::create_dir_all(dir)?;
    for entry in fs::read_dir(dir)?.flatten() {
        if !entry.file_name().to_str().is_some_and(|n| want.contains_key(n)) {
            fs::remove_file(entry.path())?;
        }
    }
    for (name, target) in want {
        let link = dir.join(name);
        if fs::read_link(&link).ok().as_ref() != Some(target) {
            sys::replace_link(target, &link).with_context(|| format!("无法建立垫片 {}", link.display()))?;
        }
    }
    Ok(())
}

/// 接管着，却一份都不剩了。
fn emptied(ctx: &Ctx, rt: Runtime) -> bool {
    ctx.missing_default(rt).is_some() && ctx.installs_of(rt).next().is_none()
}

/// 用相对路径，整个目录搬家后仍然有效。
const PROGRAM: &str = "../bin/codamend";

fn refresh_extras(ctx: &Ctx) -> Result<()> {
    sync(&ctx.layout.extras(), &extras(ctx).map(|n| (n, PROGRAM.into())).collect())
}

/// 按登记表重建垫片、环境脚本和 JAVA_HOME。全部发生在自己的目录里，不影响现有环境。
pub fn refresh(ctx: &Ctx) -> Result<()> {
    install_self(ctx)?;
    java_home(ctx)?;
    let mut shims: BTreeMap<String, PathBuf> = front(ctx)
        .into_iter()
        .map(|(name, rt)| {
            let target = if rt == Runtime::Java { format!("../current/java/bin/{name}") } else { PROGRAM.into() };
            (name, target.into())
        })
        .collect();
    shims.extend([("codamend".into(), PROGRAM.into()), ("bin".into(), ".".into())]);
    // 卸得一份不剩时，留着原来的那些：之后再用 nvm 装一份，代理入口只有靠垫片才找得到它。
    let shims_dir = ctx.layout.shims();
    for entry in fs::read_dir(&shims_dir).into_iter().flatten().flatten() {
        if let (Ok(name), Ok(target)) = (entry.file_name().into_string(), fs::read_link(entry.path()))
            && role(&name).runtime().is_some_and(|rt| emptied(ctx, rt))
        {
            shims.insert(name, target);
        }
    }
    sync(&shims_dir, &shims)?;
    refresh_extras(ctx)?;
    sys::write_file(&ctx.layout.env_sh(), &env_sh(&ctx.layout.root))?;
    sys::write_file(&ctx.layout.env_fish(), &env_fish(&ctx.layout.root))?;
    Ok(())
}

/// JAVA_HOME 指向的目录：内容都链接到默认 JDK，只有 `bin` 里换成垫片。
///
/// `./gradlew`、`./mvnw` 和大量脚本只认 `$JAVA_HOME/bin/java`，这样它们也能跟着项目切换版本。
/// 垫片用硬链接而不是符号链接：`readlink -f $(which java)` 要停在这里，推导出的 JAVA_HOME 才正确。
fn java_home(ctx: &Ctx) -> Result<()> {
    let home = ctx.layout.current_java();
    // 它只能是一个真实的目录。顺着链接写进去，改掉的会是别人的 JDK。
    if home.is_symlink() {
        fs::remove_file(&home)?;
    }
    let Some(jdk) = resolve::standing(ctx, Runtime::Java) else {
        if home.exists() && !emptied(ctx, Runtime::Java) {
            fs::remove_dir_all(&home)?;
        }
        return Ok(());
    };
    let list = |dir: &Path| -> Result<BTreeMap<String, PathBuf>> {
        let entries = fs::read_dir(dir).with_context(|| format!("无法读取 {}", dir.display()))?.flatten();
        Ok(entries.filter_map(|e| Some((e.file_name().into_string().ok()?, e.path()))).collect())
    };
    let mut top = list(&jdk.root)?;
    top.remove("bin");
    let others: BTreeMap<_, _> =
        list(jdk.bin())?.into_iter().filter(|(name, _)| !JAVA_TOOLS.contains(&name.as_str())).collect();
    let mut tools = front(ctx);
    tools.retain(|_, rt| *rt == Runtime::Java);
    let bin = home.join("bin");
    fs::create_dir_all(&bin)?;
    let kept = |dir: &Path, name: &str| match dir == bin {
        true => tools.contains_key(name) || others.contains_key(name),
        false => top.contains_key(name) || name == "bin",
    };
    for dir in [&home, &bin] {
        for entry in fs::read_dir(dir)?.flatten() {
            if !kept(dir, &entry.file_name().to_string_lossy()) {
                fs::remove_file(entry.path())?;
            }
        }
    }
    for (dir, links) in [(&home, &top), (&bin, &others)] {
        for (name, target) in links {
            sys::replace_link(target, &dir.join(name))?;
        }
    }
    for name in tools.keys() {
        sys::share_file(&ctx.layout.program(), &bin.join(name))?;
    }
    Ok(())
}

/// 把程序本体放进自己的目录：下载来的那份之后被移动或删除，垫片也照常工作。
pub fn install_self(ctx: &Ctx) -> Result<()> {
    let me = std::env::current_exe().context("无法定位程序自身")?;
    install_binary(&me, &ctx.layout.program())
}

fn same_real_path(a: &Path, b: &Path) -> bool {
    let (ra, rb) = (sys::real_path(a), sys::real_path(b));
    #[cfg(windows)]
    {
        ra == rb || ra.as_os_str().eq_ignore_ascii_case(rb.as_os_str())
    }
    #[cfg(not(windows))]
    {
        ra == rb
    }
}

fn next_stamp() -> u128 {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
    ms.saturating_mul(1000) + u128::from(SEQ.fetch_add(1, Ordering::Relaxed) % 1000)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut out = path.as_os_str().to_os_string();
    out.push(".");
    out.push(suffix);
    PathBuf::from(out)
}

#[cfg(windows)]
fn cleanup_old_binaries(home: &Path) {
    let (Some(dir), Some(name)) = (home.parent(), home.file_name().and_then(|n| n.to_str())) else {
        return;
    };
    let prefix = format!("{name}.old-");
    let p = prefix.as_bytes();
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let matches = file_name.to_str().is_some_and(|n| {
            let bytes = n.as_bytes();
            bytes.len() > p.len() && bytes[..p.len()].eq_ignore_ascii_case(p)
        });
        if matches {
            // 删不掉说明旧进程还在退出中，静默留到下次清理。
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn install_binary(me: &Path, home: &Path) -> Result<()> {
    #[cfg(windows)]
    cleanup_old_binaries(home);

    if home.exists() && same_real_path(home, me) {
        return Ok(());
    }
    let new = fs::read(me)?;
    if fs::read(home).is_ok_and(|old| old == new) {
        return Ok(());
    }
    if let Some(dir) = home.parent() {
        fs::create_dir_all(dir)?;
    }
    // 正在运行的程序不能原地覆盖，写到旁边再改名。
    let pid = std::process::id();
    let stamp = next_stamp();
    let tmp = with_suffix(home, &format!("new-{pid}-{stamp}"));
    fs::write(&tmp, new)?;
    if let Err(e) = sys::make_executable(&tmp) {
        let _ = fs::remove_file(&tmp);
        return Err(e).context("无法更新 codamend 本体");
    }
    match fs::rename(&tmp, home) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(_) if home.exists() => {
            // Windows 禁止直接覆盖正在运行的 .exe，但允许先把运行中的旧文件改名，再放入新文件。
            let old = with_suffix(home, &format!("old-{pid}-{stamp}"));
            if let Err(e) = fs::rename(home, &old) {
                let _ = fs::remove_file(&tmp);
                return Err(e).context("无法更新 codamend 本体");
            }
            if let Err(e) = fs::rename(&tmp, home) {
                let _ = fs::rename(&old, home);
                let _ = fs::remove_file(&tmp);
                return Err(e).context("无法更新 codamend 本体");
            }
            Ok(())
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e).context("无法更新 codamend 本体")
        }
    }
}

/// 各个切换变量当时的值，`read` 是那种 shell 里取变量的写法。
fn record(read: impl Fn(&str) -> String) -> String {
    let names = resolve::SHELVES.iter().map(|s| s.switch).chain(["CONDA_ROOT"]);
    names.map(|name| format!("{name}={}", read(name))).collect::<Vec<_>>().join(";")
}

/// 只用 POSIX 语法：`~/.profile` 可能由 dash 执行。
fn env_sh(root: &Path) -> String {
    let root = root.display().to_string().replace('\'', r"'\''");
    format!(
        r#"# 由 codamend 生成，改动会被覆盖。
_cm_root='{root}'
_cm_path=":$PATH:"

# 在外层终端里切换过的版本，里层要照旧；`source ~/.bashrc` 把启动脚本又跑一遍，等于在当前终端里再开一层。
# 旧管理器一加载就会重新选，所以先记下带进来的是什么：开头的接入块设了 _codamend_top，没有的在第一次加载时记。
# 这几个变量不导出，每个 shell 各记各的。
if [ -n "${{_codamend_top:-}}" ] || [ -z "${{_codamend_outer+x}}" ]; then
  # 启动到一半就 `exec zsh`、`exec tmux` 的，还没有记全，不算数。
  case "${{_CODAMEND_BASE:-}}" in "full;"*) _codamend_outer=$_CODAMEND_BASE ;; *) _codamend_outer= ;; esac
  _codamend_nvm=${{NVM_BIN:-}} _codamend_conda=${{CONDA_PREFIX:-}} _codamend_java=${{JAVA_HOME:-}}
  _codamend_inc=${{NVM_INC:-}}
  _codamend_rest="{record}"
  # PATH 里没有垫片，是登录时重置过，nvm 本来就会选回默认的。
  case "$_cm_path" in *":$_cm_root/shims"*) ;; *) _codamend_nvm= ;; esac
fi

# 垫片放到 PATH 最前，附加命令放到最后；已激活的虚拟环境仍然优先于垫片。
_cm_venv=
if [ -n "${{VIRTUAL_ENV:-}}" ]; then
  _cm_venv="$VIRTUAL_ENV/bin"
elif [ -n "${{CONDA_PREFIX:-}}" ] && [ "${{CONDA_DEFAULT_ENV:-base}}" != base ]; then
  _cm_venv="$CONDA_PREFIX/bin"
fi
case "$_cm_path" in
  *":$_cm_venv:"*) ;;
  *) _cm_venv= ;;
esac
for _cm_dir in "$_cm_root/shims/bin" "$_cm_root/shims" "$_cm_root/extras" "$_cm_venv"; do
  [ -n "$_cm_dir" ] || continue
  while :; do
    case "$_cm_path" in
      *":$_cm_dir:"*) _cm_path=${{_cm_path%%":$_cm_dir:"*}}:${{_cm_path#*":$_cm_dir:"}} ;;
      *) break ;;
    esac
  done
done
_cm_path=${{_cm_path#:}}
_cm_path=${{_cm_path%:}}
PATH="${{_cm_venv:+$_cm_venv:}}$_cm_root/shims/bin:$_cm_path:$_cm_root/extras"
export PATH

# goenv 发现 PATH 里先有别的 go，就会在每个终端里告警；这是它自己给出的解法。
if [ -d "${{GOENV_ROOT:-${{HOME:-}}/.goenv}}" ]; then
  GOENV_PATH_ORDER="${{GOENV_PATH_ORDER:-front}}"
  export GOENV_PATH_ORDER
fi

# 记下终端刚打开时各个管理器选的是什么，之后不同就说明切换过。
# 与带进来的相同，说明启动脚本没有动过它，外层记的照旧；不同就是启动脚本新选的。
_cm_nvm=${{NVM_BIN:-}} _cm_inc= _cm_cd= _cm_conda=${{CONDA_PREFIX:-}} _cm_rest="{record}"
_cm_java="$_cm_root/current/java"
[ -x "$_cm_java/bin/java" ] || _cm_java=${{JAVA_HOME:-}}
_cm_home=$_cm_java
if [ -n "$_codamend_outer" ]; then
  # 懒加载 nvm 的，启动脚本直接把默认版本的目录放到 PATH 前面，也是重新选过。
  case ":$PATH:" in *":${{_codamend_nvm%/*/*}}/"*":$_codamend_nvm:"*) _codamend_nvm= ;; esac
  _cm_was=${{_codamend_outer#*;NVM_BIN=}}
  case "$_cm_nvm" in
    "${{_cm_was%%;*}}" | "$_codamend_nvm")
      _cm_nvm=${{_cm_was%%;*}}
      # nvm 本来会沿用外层切换到的，可它认不出垫片背后是谁，又选回了默认的。
      if [ -n "$_codamend_nvm" ]; then
        NVM_BIN=$_codamend_nvm
        [ -z "${{_codamend_inc:-}}" ] || NVM_INC=$_codamend_inc
        _cm_inc=${{_cm_was#*;NVM_INC=}}
        _cm_inc=${{_cm_inc%%;*}}
      fi ;;
  esac
  _cm_was=${{_cm_was#*;CONDA_PREFIX=}}
  [ "$_cm_conda" != "$_codamend_conda" ] || _cm_conda=${{_cm_was%%;*}}
  _cm_was=${{_cm_was#*;JAVA_HOME=}}
  case "$_codamend_java" in
    '' | "${{_cm_was%%;*}}") ;;
    "${{JAVA_HOME:-}}") _cm_home=$_codamend_java _cm_java=${{_cm_was%%;*}} ;;
  esac
  [ "$_cm_rest" != "$_codamend_rest" ] || _cm_rest=${{_cm_was#*;}}
fi
if [ -n "$_cm_home" ]; then
  JAVA_HOME=$_cm_home
  export JAVA_HOME
fi
if [ -n "${{NVM_INC:-}}" ]; then
  # `nvm use` 选的恰好是刚打开时的那个版本，别的变量前后都一样。这一个只用来找头文件，末尾多一个斜杠不影响，
  # 而 nvm 每次切换都会重写它：斜杠没了，就是切换过。
  if [ -z "$_cm_inc" ]; then
    NVM_INC=${{NVM_INC%/}}/
    _cm_inc=$NVM_INC
  fi
  # 让 cd 自动运行 `nvm use` 的，斜杠没了不等于用户自己切换过。
  case "${{chpwd_functions:-}} ${{precmd_functions:-}} ${{PROMPT_COMMAND:-}} $(type cd 2>/dev/null)" in
    *nvm*) _cm_cd=1 ;;
  esac
fi
_CODAMEND_BASE="${{_codamend_top:+half}}"
_CODAMEND_BASE="${{_CODAMEND_BASE:-full}};NVM_BIN=$_cm_nvm;NVM_INC=$_cm_inc;NVM_CD=$_cm_cd"
_CODAMEND_BASE="$_CODAMEND_BASE;CONDA_PREFIX=$_cm_conda;JAVA_HOME=$_cm_java;$_cm_rest"
export _CODAMEND_BASE
unset _cm_root _cm_path _cm_venv _cm_dir _cm_nvm _cm_inc _cm_cd _cm_conda _cm_java _cm_home _cm_rest _cm_was _codamend_top
"#,
        record = record(|name| format!("${{{name}:-}}")),
    )
}

/// 与 `env_sh` 是同一套规则。
fn env_fish(root: &Path) -> String {
    let root = root.display().to_string().replace('\\', r"\\").replace('\'', r"\'");
    format!(
        r#"# 由 codamend 生成，改动会被覆盖。各部分的道理见同目录的 env.sh。
set -l cm '{root}'
if set -q _codamend_top; or not set -q _codamend_outer
    set -g _codamend_outer
    string match -q 'full;*' -- "$_CODAMEND_BASE"; and set _codamend_outer "$_CODAMEND_BASE"
    set -g _codamend_nvm "$NVM_BIN"
    set -g _codamend_inc "$NVM_INC"
    set -g _codamend_conda "$CONDA_PREFIX"
    set -g _codamend_java "$JAVA_HOME"
    set -g _codamend_rest "{record}"
    contains -- "$cm/shims/bin" $PATH; or contains -- "$cm/shims" $PATH; or set _codamend_nvm ''
end

set -l venv
if set -q VIRTUAL_ENV; and contains -- "$VIRTUAL_ENV/bin" $PATH
    set venv "$VIRTUAL_ENV/bin"
end
set -l dirs
for dir in $PATH
    contains -- $dir "$cm/shims/bin" "$cm/shims" "$cm/extras" $venv; or set -a dirs $dir
end
set -gx PATH $venv "$cm/shims/bin" $dirs "$cm/extras"

set -l goenv "$GOENV_ROOT"
test -n "$goenv"; or set goenv "$HOME/.goenv"
if test -d "$goenv"; and not set -q GOENV_PATH_ORDER
    set -gx GOENV_PATH_ORDER front
end

set -l nvm "$NVM_BIN"
set -l inc
set -l auto
set -l conda "$CONDA_PREFIX"
set -l rest "{record}"
set -l java "$cm/current/java"
test -x "$java/bin/java"; or set java "$JAVA_HOME"
set -l home "$java"
if test -n "$_codamend_outer"
    set -l shelf (string replace -r '[^/]*/[^/]*$' '' -- "$_codamend_nvm")
    for dir in $PATH
        test "$dir" != "$_codamend_nvm"; or break
        string match -q "$shelf*/bin" -- $dir; and set _codamend_nvm ''
    end
    set -l was (string match -r '^full;NVM_BIN=([^;]*);NVM_INC=([^;]*);NVM_CD=[^;]*;CONDA_PREFIX=([^;]*);JAVA_HOME=([^;]*);(.*)' -- "$_codamend_outer")
    if contains -- "$nvm" "$was[2]" "$_codamend_nvm"
        set nvm "$was[2]"
        if test -n "$_codamend_nvm"
            set -gx NVM_BIN "$_codamend_nvm"
            test -z "$_codamend_inc"; or set -gx NVM_INC "$_codamend_inc"
            set inc "$was[3]"
        end
    end
    test "$conda" != "$_codamend_conda"; or set conda "$was[4]"
    if test -n "$_codamend_java" -a "$_codamend_java" != "$was[5]" -a "$_codamend_java" = "$JAVA_HOME"
        set home "$_codamend_java"
        set java "$was[5]"
    end
    test "$rest" != "$_codamend_rest"; or set rest "$was[6]"
end
test -z "$home"; or set -gx JAVA_HOME "$home"
if test -n "$NVM_INC"
    if test -z "$inc"
        set -gx NVM_INC (string replace -r '/?$' / -- "$NVM_INC")
        set inc "$NVM_INC"
    end
    set -l hooks (functions --handlers-type variable 2>/dev/null) (functions cd 2>/dev/null)
    string match -q '*nvm*' -- "$hooks"; and set auto 1
end
set -l state full
if set -q _codamend_top
    set state half
    set -e _codamend_top
end
set -gx _CODAMEND_BASE "$state;NVM_BIN=$nvm;NVM_INC=$inc;NVM_CD=$auto;CONDA_PREFIX=$conda;JAVA_HOME=$java;$rest"
"#,
        record = record(|name| format!("${name}")),
    )
}

/// 给 `which` 用：说清楚一条命令最终会跑什么、为什么。
pub fn describe(ctx: &mut Ctx, cmd: &str, cwd: &Path) -> Result<(Route, String)> {
    let route = route(ctx, cmd, cwd, &[])?;
    let version = route.install.as_ref().map(|i| &i.version);
    let why = match &route.why {
        Why::Override(var) => format!("环境变量 {var} 指定"),
        Why::Session(how) => format!("当前终端切换过：{how}"),
        Why::Nearby(dir) if dir.as_os_str().is_empty() => "PATH 里有一项是空的，等于当前目录，排在前面".into(),
        Why::Nearby(dir) => format!("PATH 里的相对目录 {} 排在前面", dir.display()),
        Why::Global => "全局工具，用装它的那个版本".into(),
        Why::Named => "命令名里指定了版本".into(),
        Why::Package => "由这个版本的全局包提供".into(),
        Why::Project(pin) => {
            let met = version.is_some_and(|v| role(cmd).runtime().is_some_and(|rt| pin.req.matches(rt, v, false)));
            let tail = if met { "" } else { "，本机没有，用现有版本代替" };
            format!("{} 要求 {}{tail}", ctx.show(&pin.file), pin.raw)
        }
        Why::Default => "全局默认".into(),
        Why::Highest => match role(cmd).runtime().and_then(|rt| ctx.missing_default(rt)) {
            Some(lost) => format!("默认的那份已经不在了（原在 {}），取最高版本", ctx.show(lost)),
            None => "没有设默认，取最高版本".into(),
        },
    };
    Ok((route, why))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 在各种 shell 里真正执行 env.sh，确认顺序、去重与虚拟环境优先。
    #[cfg(unix)]
    #[test]
    fn env_script_orders_path_in_every_shell() {
        let dir = sys::temp_dir("env sh");
        let root = dir.join("it's here");
        fs::create_dir_all(root.join("current/java/bin")).unwrap();
        fs::write(root.join("current/java/bin/java"), "").unwrap();
        sys::make_executable(&root.join("current/java/bin/java")).unwrap();
        let file = dir.join("env.sh");
        fs::write(&file, env_sh(&root)).unwrap();
        let r = root.display();
        let sh = |shell: &str, how: &str, script: &str, path: &str, vars: &[(&str, &str)]| {
            let mut c = Command::new(shell);
            c.args([how, script, "x"]).arg(&file).env_clear().env("PATH", path).envs(vars.iter().copied());
            let out = c.output().unwrap();
            assert!(out.status.success(), "{shell}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap()
        };
        let run = |shell: &str, path: &str, vars: &[(&str, &str)]| {
            sh(shell, "-euc", ". \"$1\"; printf '%s\\n%s\\n' \"$PATH\" \"$JAVA_HOME\"", path, vars)
        };
        let mut tested = 0;
        for shell in ["/bin/sh", "/bin/bash", "/bin/zsh", "/bin/dash"].into_iter().filter(|s| Path::new(s).exists()) {
            tested += 1;
            let java = format!("{r}/current/java");
            assert_eq!(run(shell, "/a:/b", &[]), format!("{r}/shims/bin:/a:/b:{r}/extras\n{java}\n"));
            // 重复加载、夹在中间、首尾都有，结果都一样；v0.1.0 写的是 shims。
            let again = format!("/x:{r}/shims/bin:/a:{r}/extras:{r}/shims:/b:{r}/extras");
            assert_eq!(run(shell, &again, &[]), format!("{r}/shims/bin:/x:/a:/b:{r}/extras\n{java}\n"));
            assert_eq!(
                run(shell, "/a:/v/bin:/b", &[("VIRTUAL_ENV", "/v")]),
                format!("/v/bin:{r}/shims/bin:/a:/b:{r}/extras\n{java}\n"),
                "已激活的虚拟环境要保持优先"
            );
            assert_eq!(run(shell, "/a", &[("VIRTUAL_ENV", "/v")]), format!("{r}/shims/bin:/a:{r}/extras\n{java}\n"));
            // 终端里切换过的，再开一层之后还在不在：(进来时的变量, 启动脚本, 记下的, 最后的)，变量依次是
            // NVM_BIN、CONDA_PREFIX、JAVA_HOME、NODENV_VERSION。NVM=x 模仿 nvm.sh，总是重新选。
            let (top, end) = ("_codamend_top=1; . \"$1\";", ". \"$1\";");
            let full = |vars: &str| {
                let v: Vec<&str> = vars.split(' ').map(|v| v.trim_matches('-')).collect();
                let (nvm, conda, java, node) = (v[0], v[1], v[2], v[3]);
                format!(
                    "full;NVM_BIN={nvm};NVM_INC=;NVM_CD=;CONDA_PREFIX={conda};JAVA_HOME={java};NODENV_VERSION={node}"
                )
            };
            let outer = full("/v20 - /our -");
            let half = outer.replace("full", "half");
            let cases = [
                // 第一层终端：以启动脚本最后选的为准。
                (
                    "",
                    "- - - -",
                    format!("{top} NVM_BIN=/v20; NODENV_VERSION=18; {end}"),
                    "/v20 - /our 18",
                    "/v20 - /our 18",
                ),
                ("", "- - /jdk -", format!("{top} {end} NVM_BIN=/v16; {end}"), "/v16 - /our -", "/v16 - /our -"),
                // 外层没有切换过。
                (&outer, "/v20 - /our -", format!("{top} NVM_BIN=/v20; {end}"), "/v20 - /our -", "/v20 - /our -"),
                // 外层切换过，里层的 nvm 又选回了默认的：改回来，并且仍然看得出是切换过。
                (&outer, "/v18 /c /jdk 18", format!("{top} NVM_BIN=/v20; {end}"), "/v20 - /our -", "/v18 /c /jdk 18"),
                (
                    &outer,
                    "/v18 /c /jdk 18",
                    format!("{top} NVM_BIN=/v20; {end} {end}"),
                    "/v20 - /our -",
                    "/v18 /c /jdk 18",
                ),
                // 不加载 nvm 的 shell，以及只在末尾接入的。
                (&outer, "/v18 /c /jdk 18", end.to_owned(), "/v20 - /our -", "/v18 /c /jdk 18"),
                (&outer, "- - /our -", end.to_owned(), "/v20 - /our -", "- - /our -"),
                // 里层的启动脚本自己选了别的，以它为准。
                (
                    &outer,
                    "/v18 - /jdk 18",
                    format!("{top} NVM_BIN=/v16; CONDA_PREFIX=/c; JAVA_HOME=/x; NODENV_VERSION=16; {end}"),
                    "/v16 /c /our 16",
                    "/v16 /c /our 16",
                ),
                // 启动到一半就换了 shell 的，不算切换。
                (&half, "/v18 /c /jdk 18", format!("{top} NVM_BIN=/v20; {end}"), "/v20 /c /our 18", "/v20 /c /our 18"),
                // 切换之后重新加载启动脚本，切回默认的之后再加载一次。
                (
                    "",
                    "- - - -",
                    format!("{top} NVM_BIN=/v20; {end} NVM_BIN=/v18; NODENV_VERSION=18; {top} NVM_BIN=/v20; {end}"),
                    "/v20 - /our -",
                    "/v18 - /our 18",
                ),
                (
                    "",
                    "- - - -",
                    format!(
                        "{top} NVM_BIN=/v20; {end} NVM_BIN=/v18; {top} NVM_BIN=/v20; {end} NVM_BIN=/v20; {top} NVM_BIN=/v20; {end}"
                    ),
                    "/v20 - /our -",
                    "/v20 - /our -",
                ),
            ];
            let names = ["NVM_BIN", "CONDA_PREFIX", "JAVA_HOME", "NODENV_VERSION"];
            let ask = |path: &str, was: &str, before: &str, script: &str| {
                let was = was.replace("/our", &java);
                let mut vars: Vec<(&str, &str)> =
                    names.into_iter().zip(before.split(' ')).filter(|(_, v)| *v != "-").collect();
                vars.push(("_CODAMEND_BASE", &was));
                let print = names.map(|n| format!("${{{n}:--}}")).join(" ");
                let out =
                    sh(shell, "-euc", &format!("{script} echo \"$_CODAMEND_BASE\"; echo \"{print}\""), path, &vars);
                let out = out.replace(&java, "/our");
                let (record, now) = out.trim().split_once('\n').unwrap();
                let find =
                    |n: &str| record.split(';').find_map(|part| part.strip_prefix(n)?.strip_prefix('=')).unwrap();
                let base = names.map(|n| Some(find(n)).filter(|v| !v.is_empty()).unwrap_or("-")).join(" ");
                assert!(record.starts_with("full;"), "{shell}: {record}");
                (base, now.to_owned())
            };
            for (was, before, script, base, now) in &cases {
                let got = ask(&format!("{r}/shims/bin:/a"), was, before, script);
                assert_eq!(got, (base.to_string(), now.to_string()), "{shell}：{was}，{before}，{script}");
            }
            // `nvm use` 选的恰好是刚打开时的那个版本：只有 NVM_INC 末尾的斜杠看得出来。
            // (外层记下的, 进来时的 NVM_BIN 和 NVM_INC, 启动脚本, 记下的 NVM_INC, 最后的 NVM_BIN 和 NVM_INC, 是否自动切换)
            let load = "NVM_BIN=/v20; NVM_INC=/i20;";
            let opened = outer.replace("NVM_INC=;", "NVM_INC=/i20/;");
            let cases = [
                ("", "- -", format!("{top} {load} {end}"), "/i20/", "/v20 /i20/", ""),
                ("", "- -", format!("{top} {load} {end} {end}"), "/i20/", "/v20 /i20/", ""),
                // 切换之后重新加载启动脚本。
                ("", "- -", format!("{top} {load} {end} {load} {top} {load} {end}"), "/i20/", "/v20 /i20", ""),
                // 再开一层：外层没有切换过、切换到同一个、切换到别的。
                (&opened, "/v20 /i20/", format!("{top} {load} {end}"), "/i20/", "/v20 /i20/", ""),
                (&opened, "/v20 /i20", format!("{top} {load} {end}"), "/i20/", "/v20 /i20", ""),
                (&opened, "/v20 /i20", end.to_owned(), "/i20/", "/v20 /i20", ""),
                (&opened, "/v18 /i18", format!("{top} {load} {end}"), "/i20/", "/v18 /i18", ""),
                // 里层的启动脚本自己选了别的。
                (&opened, "/v20 /i20", format!("{top} NVM_BIN=/v16; NVM_INC=/i16; {end}"), "/i16/", "/v16 /i16/", ""),
                // 很老的 nvm 没有 NVM_INC。
                ("", "- -", format!("{top} NVM_BIN=/v20; {end}"), "", "/v20 -", ""),
                ("", "- -", format!("{top} {load} PROMPT_COMMAND=load-nvmrc; {end}"), "/i20/", "/v20 /i20/", "1"),
            ];
            for (was, before, script, inc, now, auto) in &cases {
                let mut vars: Vec<(&str, &str)> =
                    ["NVM_BIN", "NVM_INC"].into_iter().zip(before.split(' ')).filter(|(_, v)| *v != "-").collect();
                vars.push(("_CODAMEND_BASE", was));
                let script = format!("{script} echo \"$_CODAMEND_BASE\"; echo \"${{NVM_BIN:--}} ${{NVM_INC:--}}\"");
                let out = sh(shell, "-euc", &script, &format!("{r}/shims/bin:/a"), &vars);
                let (record, got) = out.trim().split_once('\n').unwrap();
                let want = format!(";NVM_INC={inc};NVM_CD={auto};");
                assert!(record.contains(&want) && got == *now, "{shell}：{was}，{before}，{script}：{out}");
            }
            // 懒加载 nvm 的写法：启动脚本直接把默认版本的目录放到 PATH 前面，也是重新选过。
            let path = |order: &str| format!("{r}/shims/bin:{order}:/a");
            let ask_lazy = |order: &str| ask(&path(order), &outer, "/n/v18/bin - - -", end).0;
            assert_eq!(ask_lazy("/n/v20/bin:/n/v18/bin"), "/n/v18/bin - /our -", "{shell}");
            assert_eq!(ask_lazy("/n/v18/bin:/n/v20/bin"), "/v20 - /our -", "{shell}");
            // 登录时重置过 PATH，nvm 本来就会选回默认的，不替它改。
            let got = ask("/a", &outer, "/v18 - - 18", &format!("{top} NVM_BIN=/v20; {end}"));
            assert_eq!(got, ("/v20 - /our -".to_owned(), "/v20 - /our 18".to_owned()), "{shell}");
        }
        assert!(tested > 0);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn command_names_map_to_roles() {
        assert!(matches!(role("python3.12"), Role::Python(Some(Req::Prefix(_)))));
        assert!(role("pip3") == Role::Pip(None) && role("npx") == Role::Tool(Runtime::Node));
        for extra in
            ["tsc", "pipx", "mvn", "python3-config", "python3.12-config", "pip3.12-x", "pip-compile", "python2"]
        {
            assert!(role(extra) == Role::Extra, "{extra}");
        }
    }

    #[test]
    fn package_installs_refresh_commands() {
        let hit = |cmd: &str, args: &[&str]| adds_commands(cmd, &args.iter().map(OsString::from).collect::<Vec<_>>());
        assert!(hit("npm", &["i", "-g", "x"]) && hit("pip3.12", &["install", "x"]) && hit("corepack", &["enable"]));
        assert!(hit("python3", &["-m", "pip", "install", "x"]));
        assert!(!hit("npm", &["install"]) && !hit("python3", &["x.py", "install"]) && !hit("node", &["-g"]));
    }

    #[cfg(windows)]
    #[test]
    fn windows_tool_names_accept_extensions_and_uppercase() {
        for tool in [
            "NODE.EXE",
            "node.exe",
            "npm.cmd",
            "NPX.BAT",
            "corepack.cmd",
            "go.com",
            "GOFMT.EXE",
            "PYTHON.EXE",
            "PYTHON3.12.EXE",
            "pip.exe",
            "PIP3.12.EXE",
            "JAVAC.EXE",
        ] {
            assert!(is_tool(tool), "{tool}");
        }
        for extra in ["tsc.cmd", "CODAMEND.EXE", "python3.12-config.exe", "pip-compile.exe", ".exe", ""] {
            assert!(!is_tool(extra), "{extra}");
        }
        let hit = |cmd: &str, args: &[&str]| adds_commands(cmd, &args.iter().map(OsString::from).collect::<Vec<_>>());
        assert!(hit("NPM.CMD", &["i", "-g", "x"]) && hit("PYTHON.EXE", &["-m", "pip", "install", "x"]));
    }

    #[cfg(windows)]
    #[test]
    fn install_self_replaces_running_locked_exe_and_cleans_old_copies() {
        use std::{
            os::windows::process::CommandExt,
            process::{Child, Stdio},
        };

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        struct Cleanup {
            child: Option<Child>,
            dir: PathBuf,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                if let Some(mut child) = self.child.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                let _ = fs::remove_dir_all(&self.dir);
            }
        }

        let dir = sys::temp_dir("run");
        let mut guard = Cleanup { child: None, dir: dir.clone() };
        let ctx = Ctx::at(&dir);
        let program = ctx.layout.program();
        let bin_dir = program.parent().unwrap().to_path_buf();
        fs::create_dir_all(&bin_dir).unwrap();

        // 复制一份不依赖 .mui 的系统小型可执行文件充当旧版 codamend.exe，并真实启动它以持有内核映像锁。
        let system_root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| r"C:\Windows".into());
        let seed_exe = system_root.join(r"System32\ping.exe");
        let old_bytes = fs::read(&seed_exe).unwrap();
        fs::write(&program, &old_bytes).unwrap();

        let mut child = Command::new(&program)
            .args(["-n", "30", "127.0.0.1"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        assert!(child.try_wait().unwrap().is_none(), "子进程应保持运行并持有 .exe 映像锁");
        guard.child = Some(child);

        // 确认 Windows 内核确实锁住了正在运行的 .exe，直接原地覆写和普通替换都会被拒绝。
        assert!(fs::write(&program, b"blocked").is_err(), "正在运行的 .exe 不应允许直接覆写");
        let probe_tmp = bin_dir.join("probe-replace.tmp");
        fs::write(&probe_tmp, b"blocked").unwrap();
        assert!(fs::rename(&probe_tmp, &program).is_err(), "正在运行的 .exe 不应允许直接 rename 覆盖");
        let _ = fs::remove_file(&probe_tmp);

        // 调用真实的 install_self(&ctx)：应先把运行中的旧程序改名为 codamend.exe.old-*，再放入当前程序本体。
        install_self(&ctx).unwrap();

        let me_bytes = fs::read(std::env::current_exe().unwrap()).unwrap();
        assert_eq!(fs::read(&program).unwrap(), me_bytes);
        assert_ne!(me_bytes, old_bytes);

        let list_olds = || -> Vec<String> {
            fs::read_dir(&bin_dir)
                .unwrap()
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.starts_with("codamend.exe.old-"))
                .collect()
        };
        let olds_while_running = list_olds();
        assert_eq!(olds_while_running.len(), 1, "运行中的旧版应被改名为 .old-*：{olds_while_running:?}");
        assert!(
            !fs::read_dir(&bin_dir).unwrap().flatten().any(|e| e.file_name().to_string_lossy().contains(".new-")),
            "不应残留 .new-* 临时文件"
        );

        // 大小写不同的同一真实路径比较应直接短路返回。
        let upper = bin_dir.join("CODAMEND.EXE");
        install_binary(&upper, &program).unwrap();

        // 结束旧子进程释放文件锁后，再次调用 install_self 应顺手清掉遗留的 codamend.exe.old-*。
        if let Some(mut running) = guard.child.take() {
            let _ = running.kill();
            let _ = running.wait();
        }
        install_self(&ctx).unwrap();
        assert!(list_olds().is_empty(), "旧进程退出后再次 install_self 应清理完 .old-*：{:?}", list_olds());
    }
}
