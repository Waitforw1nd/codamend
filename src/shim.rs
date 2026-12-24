//! 垫片：以 node、python 等名字启动时，选好版本再把自己替换成真正的程序。
//!
//! 两条原则：
//! 1. 不改子进程的 PATH。AI 编程工具本身就是 Node 程序，一旦把它所用的版本塞进 PATH，
//!    它打开的每个 shell 都会继承，项目里再敲 node 就永远是工具自己的版本了。
//! 2. 不与用户的明确操作作对。激活的虚拟环境、`nvm use`、改过的 JAVA_HOME 都优先于自动选择。

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};

use anyhow::{Context, Result, anyhow};

use crate::{
    model::{Install, Runtime},
    project::Pin,
    resolve::{self, Miss, Why},
    scan,
    state::Ctx,
    sys, table,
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

fn role(cmd: &str) -> Role {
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
            return Err(sys::replace_process(Command::new(&next).args(&args)))
                .with_context(|| format!("无法启动 {}", next.display()));
        }
    };
    let cwd = std::env::current_dir().unwrap_or_else(|_| "/".into());
    let route = route(&mut ctx, cmd, &cwd, &args)?;
    let mut child = Command::new(&route.program);
    child.args(&route.lead).args(&args);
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

/// 选中的版本够不上项目要求时，返回那条声明。
fn unmet<'a>(install: &Install, why: &'a Why) -> Option<&'a Pin> {
    let Why::Project(pin) = why else { return None };
    pin.short(install.runtime, &install.version).then_some(pin)
}

/// 本机没有项目要求的版本时提醒一次。`npm run` 会层层启动子进程，记在环境变量里，免得每一层都说一遍。
fn remind(ctx: &Ctx, route: &Route, child: &mut Command) {
    const TOLD: &str = "_CODAMEND_TOLD";
    let Some(install) = &route.install else { return };
    let Some(pin) = unmet(install, &route.why) else { return };
    if std::env::var_os(TOLD).is_some_and(|told| told == pin.file) {
        return;
    }
    let (file, id) = (ctx.show(&pin.file), install.runtime.id());
    eprintln!(
        "codamend: {file} 要求 {id} {}，本机没有，先用 {} 运行。补齐：codamend install",
        pin.raw, install.version
    );
    child.env(TOLD, &pin.file);
}

/// PATH 里排在垫片之后的同名命令；`ours` 排除我们自己的目录。
fn next_in_path(cmd: &str, ours: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let me = sys::file_id(&std::env::current_exe().ok()?);
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(cmd))
        .find(|p| p.is_absolute() && !ours(p) && sys::is_executable(p) && sys::file_id(p) != me)
}

fn adds_commands(cmd: &str, args: &[OsString]) -> bool {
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
}

pub fn route(ctx: &mut Ctx, cmd: &str, cwd: &Path, args: &[OsString]) -> Result<Route> {
    let role = role(cmd);
    let direct = |program, why| Ok(Route { program, lead: Vec::new(), install: None, why });
    let forced = |rt| std::env::var_os(resolve::override_var(rt)).is_some_and(|v| !v.is_empty());
    let mut cwd = cwd;
    if !role.runtime().is_some_and(forced) {
        let interpreter = cmd == "node" || role == Role::Python(None);
        if let Some(script) = global_script(cmd, args).filter(|_| interpreter) {
            let beside = script.with_file_name(cmd);
            if !ctx.layout.owns(&beside) && sys::is_executable(&beside) {
                return direct(beside, Why::Global);
            }
            // 装在自定义前缀里的全局工具，旁边没有解释器：用默认版本，不受当前项目影响。
            cwd = Path::new("/");
        }
        if let Some((program, how)) = session(ctx, role.runtime(), cmd, cwd) {
            return direct(program, Why::Session(how));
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
    // 老系统的 `python` 是 Python 2，没有明确要求换版本时照旧用它。
    let apart = ctx.state.split_python && matches!(cmd, "python" | "pip") && matches!(why, Why::Default | Why::Highest);
    // Debian 的 nodejs 不带 npm：先找同一个大版本里带它的，再看用户原来有没有别的来源。
    // pip 不能这样找：它必须与 python3 成对，否则装好的包 python3 看不到。
    let line = |i: &Install| i.version.line(i.runtime);
    let install = if offers(&install, cmd) || !matches!(role, Role::Tool(_)) {
        install
    } else {
        let twins = ctx.installs_of(install.runtime).filter(|i| offers(i, cmd) && line(i) == line(&install));
        twins.max_by(|a, b| a.version.cmp(&b.version)).cloned().unwrap_or(install)
    };
    if (apart || !offers(&install, cmd))
        && let Some(program) = next_in_path(cmd, |p| ctx.layout.owns(p))
    {
        return direct(program, why);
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
    Ok(Route { program, lead, install: Some(install), why })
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

/// 靠环境变量在当前终端切换版本的管理器：(运行时, 切换变量, 根目录变量, 默认根目录, 版本目录, 切换命令)。
///
/// 它们的垫片排在我们后面，不认这些变量的话，切换就不起作用了。
const SWITCHES: &[(Runtime, &str, &str, &str, &str, &str)] = &[
    (Runtime::Node, "NODENV_VERSION", "NODENV_ROOT", ".nodenv", "versions", "nodenv shell"),
    (Runtime::Node, "ASDF_NODEJS_VERSION", "ASDF_DATA_DIR", ".asdf", "installs/nodejs", "asdf shell"),
    (Runtime::Python, "PYENV_VERSION", "PYENV_ROOT", ".pyenv", "versions", "pyenv shell"),
    (Runtime::Python, "ASDF_PYTHON_VERSION", "ASDF_DATA_DIR", ".asdf", "installs/python", "asdf shell"),
    (Runtime::Java, "JENV_VERSION", "JENV_ROOT", ".jenv", "versions", "jenv shell"),
    (Runtime::Java, "ASDF_JAVA_VERSION", "ASDF_DATA_DIR", ".asdf", "installs/java", "asdf shell"),
    (Runtime::Go, "GOENV_VERSION", "GOENV_ROOT", ".goenv", "versions", "goenv shell"),
    (Runtime::Go, "ASDF_GOLANG_VERSION", "ASDF_DATA_DIR", ".asdf", "installs/golang", "asdf shell"),
];

/// 当前终端里已经明确切换过的版本。
///
/// nvm、conda、SDKMAN 切换版本时在 PATH 里原位替换自己的目录，结果仍排在垫片后面。
/// 不照顾它们的话，用户看到的是“切换成功”，实际版本却没变。
fn session(ctx: &Ctx, rt: Option<Runtime>, cmd: &str, cwd: &Path) -> Option<(PathBuf, &'static str)> {
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let mut dirs: Vec<(PathBuf, &'static str)> = Vec::new();
    if let Some(dir) = var("VIRTUAL_ENV").map(|v| v.join("bin")).filter(|d| listed(d)) {
        dirs.push((dir, "已激活的虚拟环境"));
    }
    if std::env::var("CONDA_DEFAULT_ENV").is_ok_and(|e| !e.is_empty() && e != "base")
        && let Some(dir) = var("CONDA_PREFIX").map(|v| v.join("bin")).filter(|d| listed(d))
    {
        dirs.push((dir, "已激活的 conda 环境"));
    }
    // 启动脚本末尾记下的初始状态；没有它就说明这个会话没有经过 env.sh，无从比较。
    let start = std::env::var_os("_CODAMEND_NVM_BIN").map(PathBuf::from);
    for (_, switch, root, default, versions, how) in SWITCHES.iter().filter(|s| Some(s.0) == rt) {
        // pyenv 可以同时写几个版本，用冒号隔开，排在最前的说了算。
        let Some(name) = std::env::var(switch).ok().and_then(|v| Some(v.split(':').next()?.trim().to_owned())) else {
            continue;
        };
        if !name.is_empty() {
            let dir = var(root).unwrap_or_else(|| ctx.home.join(default)).join(versions).join(name);
            // asdf 把整个 Go 放在下一层的 go 目录里。
            dirs.extend([(dir.join("bin"), *how), (dir.join("go/bin"), *how)]);
        }
    }
    match rt {
        Some(Runtime::Node) => {
            if let (Some(now), Some(start)) = (var("NVM_BIN"), &start)
                && now != *start
            {
                dirs.push((now, "nvm use"));
            }
            // fnm 给每个终端建一个链接，初始指向 default 别名。
            if let (Some(now), Some(root)) = (var("FNM_MULTISHELL_PATH"), var("FNM_DIR"))
                && let Ok(real) = fs::canonicalize(now)
                && fs::canonicalize(root.join("aliases/default")).ok().as_ref() != Some(&real)
            {
                dirs.push((real.join("bin"), "fnm use"));
            }
        }
        Some(Runtime::Python) => {
            let versions = var("PYENV_ROOT").unwrap_or_else(|| ctx.home.join(".pyenv")).join("versions");
            if let Some(dir) = named_env(&versions, cwd) {
                dirs.push((dir, "pyenv 虚拟环境"));
            }
        }
        Some(Runtime::Java) => {
            if let Some(home) = var("JAVA_HOME").filter(|h| start.is_some() && *h != ctx.layout.current_java()) {
                dirs.push((home.join("bin"), "JAVA_HOME"));
            }
        }
        _ => {}
    }
    dirs.into_iter().map(|(d, how)| (d.join(cmd), how)).find(|(p, _)| sys::is_executable(p))
}

/// pyenv-virtualenv 用户的 `.python-version` 里写的是环境名而不是版本号。
fn named_env(versions: &Path, cwd: &Path) -> Option<PathBuf> {
    let text = cwd.ancestors().find_map(|d| fs::read_to_string(d.join(".python-version")).ok())?;
    let name = text.lines().next()?.trim();
    let plain = Req::parse(Runtime::Python, name).is_some() || name.is_empty() || name.contains('/');
    (!plain).then(|| versions.join(name).join("bin"))
}

/// 按登记表选一份。对不上时可能是刚用 nvm、uv 之类装过或升级过，补扫一次再选；平时没有额外开销。
fn settle(ctx: &mut Ctx, rts: &[Runtime], choose: impl Fn(&Ctx) -> Result<(Install, Why)>) -> Result<(Install, Why)> {
    let moved = |rt: &Runtime| ctx.state.defaults.get(rt).is_some_and(|exe| !exe.exists());
    if !rts.iter().any(moved)
        && let Ok(found) = choose(ctx)
        && found.0.fresh()
        && (unmet(&found.0, &found.1).is_none() || !scan::changed(ctx))
    {
        return Ok(found);
    }
    if let Ok(_lock) = ctx.begin() {
        for rt in rts {
            let found = scan::known(ctx, *rt);
            ctx.adopt(found);
            // 用户亲自登记的位置不在常见目录里，逐个复核。
            let stale: Vec<PathBuf> = ctx.installs_of(*rt).filter(|i| !i.fresh()).map(|i| i.exe.clone()).collect();
            let found: Vec<_> = stale.iter().flat_map(|exe| scan::identify_path(ctx, exe)).collect();
            ctx.adopt(found.into_iter().filter(Install::eligible));
        }
        // 复核不出结果的记下新时间，免得以后每次都重扫。
        for i in ctx.state.installs.iter_mut().filter(|i| rts.contains(&i.runtime) && !i.fresh()) {
            i.mtime = sys::mtime(&i.exe).unwrap_or_default();
        }
        ctx.save()?;
        refresh(ctx)?;
    }
    choose(ctx)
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

/// 放在 PATH 最前面的命令，只包含默认版本确实具备的。
pub fn front(ctx: &Ctx) -> BTreeMap<String, Runtime> {
    let mut out = BTreeMap::new();
    let mut put = |name: &str, rt| out.insert(name.to_owned(), rt);
    // 默认版本不带的命令也要有：Debian 的 nodejs 没有 npm，而项目用的那个版本可能有。
    for (rt, tools) in [(Runtime::Node, NODE_TOOLS), (Runtime::Java, JAVA_TOOLS), (Runtime::Go, GO_TOOLS)] {
        let default = ctx.default_of(rt).is_some();
        tools.iter().filter(|t| default && ctx.installs_of(rt).any(|i| offers(i, t))).for_each(|t| {
            put(t, rt);
        });
    }
    if ctx.default_of(Runtime::Python).is_some() {
        for cmd in ["python", "python3", "pip", "pip3"] {
            if ctx.installs_of(Runtime::Python).any(|i| offers(i, cmd)) {
                put(cmd, Runtime::Python);
            }
        }
        for other in ctx.installs_of(Runtime::Python).filter(|i| i.eligible()) {
            let minor = other.version.line_text(Runtime::Python);
            put(&format!("python{minor}"), Runtime::Python);
            if !other.lacks("no-pip") {
                put(&format!("pip{minor}"), Runtime::Python);
            }
        }
    }
    out
}

/// 这份安装带不带某条命令。
pub fn offers(i: &Install, cmd: &str) -> bool {
    i.eligible()
        && match role(cmd) {
            Role::Python(_) => true,
            Role::Pip(_) => !i.lacks("no-pip"),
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
    shims.insert("codamend".into(), PROGRAM.into());
    sync(&ctx.layout.shims(), &shims)?;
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
    let Some(jdk) = ctx.default_of(Runtime::Java) else {
        if home.exists() {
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
fn install_self(ctx: &Ctx) -> Result<()> {
    let me = std::env::current_exe().context("无法定位程序自身")?;
    let home = ctx.layout.program();
    if fs::canonicalize(&home).ok() == fs::canonicalize(&me).ok() {
        return Ok(());
    }
    let new = fs::read(&me)?;
    if fs::read(&home).is_ok_and(|old| old == new) {
        return Ok(());
    }
    fs::create_dir_all(home.parent().unwrap_or(&ctx.layout.root))?;
    // 正在运行的程序不能原地覆盖，写到旁边再改名。
    let tmp = home.with_extension(format!("new-{}", std::process::id()));
    fs::write(&tmp, new)?;
    sys::make_executable(&tmp)?;
    fs::rename(&tmp, &home).context("无法更新 codamend 本体")
}

/// 只用 POSIX 语法：`~/.profile` 可能由 dash 执行。
fn env_sh(root: &Path) -> String {
    let root = root.display().to_string().replace('\'', r"'\''");
    format!(
        r#"# 由 codamend 生成，改动会被覆盖。
# 垫片放到 PATH 最前，附加命令放到最后；已激活的虚拟环境仍然优先于垫片。
_cm_root='{root}'
_cm_path=":$PATH:"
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
for _cm_dir in "$_cm_root/shims" "$_cm_root/extras" "$_cm_venv"; do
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
PATH="${{_cm_venv:+$_cm_venv:}}$_cm_root/shims:$_cm_path:$_cm_root/extras"
export PATH
if [ -x "$_cm_root/current/java/bin/java" ]; then
  JAVA_HOME="$_cm_root/current/java"
  export JAVA_HOME
fi
# goenv 发现 PATH 里先有别的 go，就会在每个终端里告警；这是它自己给出的解法。
if [ -d "${{GOENV_ROOT:-${{HOME:-}}/.goenv}}" ]; then
  GOENV_PATH_ORDER="${{GOENV_PATH_ORDER:-front}}"
  export GOENV_PATH_ORDER
fi
# 记下终端刚打开时 nvm 选的版本，之后不同就说明用过 nvm use。脚本里的 shell 沿用外层的记录。
case "$-:${{_CODAMEND_NVM_BIN+set}}" in
  *i*:* | *:) _CODAMEND_NVM_BIN="${{NVM_BIN:-}}"; export _CODAMEND_NVM_BIN ;;
esac
unset _cm_root _cm_path _cm_venv _cm_dir
"#
    )
}

fn env_fish(root: &Path) -> String {
    let root = root.display().to_string().replace('\\', r"\\").replace('\'', r"\'");
    format!(
        r#"# 由 codamend 生成，改动会被覆盖。
set -l cm '{root}'
set -l venv
if set -q VIRTUAL_ENV; and contains -- "$VIRTUAL_ENV/bin" $PATH
    set venv "$VIRTUAL_ENV/bin"
end
set -l rest
for dir in $PATH
    contains -- $dir "$cm/shims" "$cm/extras" $venv; or set -a rest $dir
end
set -gx PATH $venv "$cm/shims" $rest "$cm/extras"
if test -x "$cm/current/java/bin/java"
    set -gx JAVA_HOME "$cm/current/java"
end
set -l goenv "$GOENV_ROOT"
test -n "$goenv"; or set goenv "$HOME/.goenv"
if test -d "$goenv"; and not set -q GOENV_PATH_ORDER
    set -gx GOENV_PATH_ORDER front
end
set -gx _CODAMEND_NVM_BIN "$NVM_BIN"
"#
    )
}

/// 给 `which` 用：说清楚一条命令最终会跑什么、为什么。
pub fn describe(ctx: &mut Ctx, cmd: &str, cwd: &Path) -> Result<(Route, String)> {
    let route = route(ctx, cmd, cwd, &[])?;
    let version = route.install.as_ref().map(|i| &i.version);
    let why = match &route.why {
        Why::Override(var) => format!("环境变量 {var} 指定"),
        Why::Session(how) => format!("当前终端切换过：{how}"),
        Why::Global => "全局工具，用装它的那个版本".into(),
        Why::Named => "命令名里指定了版本".into(),
        Why::Package => "由这个版本的全局包提供".into(),
        Why::Project(pin) => {
            let met = version.is_some_and(|v| role(cmd).runtime().is_some_and(|rt| pin.req.matches(rt, v, false)));
            let tail = if met { "" } else { "，本机没有，用现有版本代替" };
            format!("{} 要求 {}{tail}", ctx.show(&pin.file), pin.raw)
        }
        Why::Default => "全局默认".into(),
        Why::Highest => "没有设默认，取最高版本".into(),
    };
    Ok((route, why))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 在各种 shell 里真正执行 env.sh，确认顺序、去重与虚拟环境优先。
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
        let run = |shell: &str, path: &str, vars: &[(&str, &str)]| {
            let mut c = Command::new(shell);
            c.args(["-euc", ". \"$1\"; printf '%s\\n%s\\n%s' \"$PATH\" \"$JAVA_HOME\" \"$_CODAMEND_NVM_BIN\"", "x"]);
            let out = c.arg(&file).env_clear().env("PATH", path).envs(vars.iter().copied()).output().unwrap();
            assert!(out.status.success(), "{shell}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap()
        };
        let mut tested = 0;
        for shell in ["/bin/sh", "/bin/bash", "/bin/zsh", "/bin/dash"].into_iter().filter(|s| Path::new(s).exists()) {
            tested += 1;
            let java = format!("{r}/current/java");
            assert_eq!(run(shell, "/a:/b", &[]), format!("{r}/shims:/a:/b:{r}/extras\n{java}\n"));
            // 重复加载、夹在中间、首尾都有，结果都一样。
            let again = format!("/x:{r}/shims:/a:{r}/extras:{r}/shims:/b:{r}/extras");
            assert_eq!(run(shell, &again, &[]), format!("{r}/shims:/x:/a:/b:{r}/extras\n{java}\n"));
            assert_eq!(
                run(shell, "/a:/v/bin:/b", &[("VIRTUAL_ENV", "/v")]),
                format!("/v/bin:{r}/shims:/a:/b:{r}/extras\n{java}\n"),
                "已激活的虚拟环境要保持优先"
            );
            assert_eq!(run(shell, "/a", &[("VIRTUAL_ENV", "/v")]), format!("{r}/shims:/a:{r}/extras\n{java}\n"));
            // 首次加载记下 nvm 的初始版本；非交互的子 shell 不能覆盖外层的记录。
            let (v18, v20) = ("/root/.nvm/versions/node/v18/bin", "/root/.nvm/versions/node/v20/bin");
            assert!(run(shell, "/a", &[("NVM_BIN", v20)]).ends_with(v20));
            assert!(run(shell, "/a", &[("NVM_BIN", v18), ("_CODAMEND_NVM_BIN", v20)]).ends_with(v20), "{shell}");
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
}
