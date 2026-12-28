//! 命令行入口与输出。

use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
    sync::OnceLock,
};

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, Parser, Subcommand};

use crate::{
    agents, clean,
    doctor::{self, Facts, Finding, Fix, Gather, Level},
    install,
    journal::{Journal, Status, Step},
    model::{Health, Install, OwnerKind, Runtime},
    needs::{self, Gap, Miss},
    overview::{self, Overview},
    pkgs::{Env, Kind},
    probe, project,
    rc::Flaw,
    rescue::{self, Change, Done, Plan, Wish},
    resolve, scan, shim,
    state::{Ctx, Matching},
    sys,
    ui::{self, bold, cyan, dim, green, human, red, table, yellow},
    version::{Req, Version},
    web,
};

#[derive(Parser)]
#[command(
    name = "codamend",
    version,
    about = "看清本机有什么、缺什么，修好乱掉的开发环境（Node.js / Python / Java / Go）",
    help_template = "{about}\n\n用法：codamend [命令]\n\n{subcommands}\n\n不带命令时显示全貌。每个命令都可以加 --help 查看详情。\n",
    disable_help_subcommand = true
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// 打开网页版：有什么、缺什么、占了多少地方，一键复制给 AI
    Open {
        /// 放进应用菜单，以后点图标就能打开
        #[arg(long)]
        pin: bool,
        /// 只打印网址，不弹出浏览器
        #[arg(long)]
        no_browser: bool,
    },
    /// 查一个包或命令，看本机哪里已经有
    Have {
        #[arg(required = true, value_name = "名字")]
        names: Vec<String>,
    },
    /// 给 AI 编程代理的清单：本机有什么、去哪里用
    Agents {
        /// 供会话启动时读取，只输出当前工作目录的上下文
        #[arg(long, conflicts_with_all = ["project", "global", "write", "remove", "codex_hook"])]
        session: bool,
        /// 打印 Codex SessionStart 的 hooks.json 配置，不写文件
        #[arg(long, conflicts_with_all = ["project", "global", "write", "remove"])]
        codex_hook: bool,
        /// 按项目声明列出合适的环境，可重复指定目录。默认识别当前项目
        #[arg(long, value_name = "目录", conflicts_with_all = ["global", "write", "remove"])]
        project: Vec<PathBuf>,
        /// 显示全局清单，沿用原来的列举上限
        #[arg(long, conflicts_with_all = ["write", "remove"])]
        global: bool,
        /// 写进全局规则文件并保持更新；不写文件名就写给本机用过的所有 AI 工具
        #[arg(long, value_name = "文件", num_args = 0..=1)]
        write: Option<Option<PathBuf>>,
        /// 从规则文件里拿掉
        #[arg(long, value_name = "文件", num_args = 0..=1, conflicts_with = "write")]
        remove: Option<Option<PathBuf>>,
    },
    /// 全盘盘点工具链
    Scan {
        /// 只扫描这些目录
        paths: Vec<PathBuf>,
        /// 只看常见安装位置
        #[arg(long)]
        quick: bool,
        #[arg(long)]
        json: bool,
    },
    /// 诊断环境问题，只读
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// 修复混乱的环境；不加 --apply 只展示方案
    Rescue {
        /// 执行方案；校验不通过会自动还原
        #[arg(long)]
        apply: bool,
        /// 停用旧版本管理器的启动脚本，可写 nvm,pyenv 或 all
        #[arg(long, value_name = "名称", value_delimiter = ',')]
        retire: Vec<String>,
        /// 指定默认版本，例如 --default node@20，也可以写目录
        #[arg(long = "default", value_name = "版本")]
        defaults: Vec<String>,
        /// 只输出方案，给程序读
        #[arg(long, conflicts_with = "apply")]
        json: bool,
    },
    /// 撤销上一次改动
    Undo {
        /// 记录编号，缺省为最近一次
        id: Option<String>,
        /// 全部撤销，回到第一次使用之前
        #[arg(long)]
        all: bool,
    },
    /// 查看改动记录
    History,
    /// 列出已登记的版本
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// 切换默认版本，例如 codamend use node@20；同一个版本有好几份时，可以写它的目录
    Use {
        spec: String,
        /// 只对当前项目生效，写入 .nvmrc 等标准文件
        #[arg(long, short)]
        project: bool,
    },
    /// 说明一条命令会用哪个版本、为什么
    Which { command: String },
    /// 下载版本；在项目目录里不带参数会按项目声明补齐
    Install {
        specs: Vec<String>,
        /// 使用已验证的运行时补装包管理器，不改 PATH
        #[cfg(windows)]
        #[arg(long, conflicts_with_all = ["specs", "fresh"], value_parser = ["pnpm", "yarn", "uv"])]
        tool: Option<String>,
        /// 网页只补用户点名的这一项，不能顺带给同一项目装别的运行时。
        #[cfg(windows)]
        #[arg(long, hide = true, conflicts_with_all = ["specs", "tool"], value_parser = ["node", "python", "java", "go"])]
        only: Option<String>,
        /// 本机有一份合适的、只是没有运行过，也另外下载
        #[arg(long)]
        fresh: bool,
    },
    /// 卸载由 codamend 下载的版本
    Uninstall { spec: String },
    /// 登记已有的安装
    Adopt {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// 找出重复、闲置的运行时和大块缓存
    Clean {
        /// 只清理报告里列出的这一块安全缓存
        #[cfg(windows)]
        #[arg(long, conflicts_with_all = ["orphan", "all", "purge", "paths"])]
        cache: Option<PathBuf>,
        /// 将原项目已删除的独立虚拟环境移入隔离区
        #[cfg(windows)]
        #[arg(long, conflicts_with_all = ["all", "purge", "paths"])]
        orphan: Option<PathBuf>,
        /// 要合并的副本
        paths: Vec<PathBuf>,
        /// 合并全部可合并的副本
        #[arg(long)]
        all: bool,
        /// 彻底删除隔离区
        #[arg(long)]
        purge: bool,
        /// 确认删除
        #[arg(long)]
        yes: bool,
    },
    /// 用指定版本运行一条命令，并按项目设好 JAVA_HOME
    Exec {
        #[arg(long, value_name = "版本")]
        with: Vec<String>,
        #[arg(last = true, required = true)]
        command: Vec<OsString>,
    },
    /// 输出让当前终端立即生效的脚本
    Env {
        #[arg(long)]
        fish: bool,
    },
    /// 切换下载源：cn 或 official
    Mirror { source: Option<String> },
    #[command(name = "__env", hide = true)]
    DumpEnv {
        file: PathBuf,
        /// 写完就结束启动它的 shell
        #[arg(long)]
        last: bool,
    },
}

pub fn run() -> ExitCode {
    let console = ui::init_console();
    let cmd = Cli::command().subcommand_help_heading("命令");
    let cli = match cmd.try_get_matches().and_then(|m| <Cli as clap::FromArgMatches>::from_arg_matches(&m)) {
        Ok(cli) => cli,
        Err(e) => {
            let _ = e.print();
            return ExitCode::from(e.exit_code().clamp(0, 255) as u8);
        }
    };
    #[cfg(windows)]
    let cmd = match cli.cmd {
        None if sys::is_double_clicked() => {
            drop(console);
            sys::hide_console_window();
            Some(Cmd::Open { pin: false, no_browser: false })
        }
        other => other,
    };
    #[cfg(not(windows))]
    let (cmd, _) = (cli.cmd, console);
    match dispatch(cmd) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{} {}", red("失败："), hint(&format!("{e:#}")));
            ExitCode::FAILURE
        }
    }
}

/// 在 `PATH` 中查找不带路径调用 `codamend` 时会命中的可执行文件。
fn find_self_in_path(path: &OsStr) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        sys::path_dirs(path).map(|d| d.join("codamend")).find(|p| sys::is_executable(p))
    }
    #[cfg(windows)]
    {
        const EXTS: &[&str] = &[".com", ".exe", ".bat", ".cmd"];
        for dir in sys::path_dirs(path) {
            for ext in EXTS {
                let candidate = dir.join(format!("codamend{ext}"));
                if sys::is_executable(&candidate) {
                    return Some(candidate);
                }
            }
            // 兼容开启了大小写敏感属性（如 WSL 共享目录）下名为 `CODAMEND.EXE` 的情况。
            if let Ok(entries) = fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let matched = name
                        .to_str()
                        .is_some_and(|s| EXTS.iter().any(|ext| s.eq_ignore_ascii_case(&format!("codamend{ext}"))));
                    let p = entry.path();
                    if matched && sys::is_executable(&p) {
                        return Some(p);
                    }
                }
            }
        }
        None
    }
}

/// 提示里的命令要能直接照抄。接入之前 `codamend` 还不在 PATH 里，换成这次运行用的路径。
///
/// 升级时也一样：正在运行的是刚下载的文件，PATH 里那个还是旧版，照抄 `codamend …` 跑的就是旧程序。
fn hint(text: &str) -> String {
    static HOW: OnceLock<(Option<String>, Vec<String>)> = OnceLock::new();
    let (name, commands) = HOW.get_or_init(|| {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let found = find_self_in_path(&path);
        let same = |a: &Path, b: &Path| {
            sys::file_id(a).is_some_and(|id| sys::file_id(b) == Some(id))
                || fs::read(a).ok().is_some_and(|bytes| fs::read(b).ok().as_ref() == Some(&bytes))
        };
        let me = std::env::current_exe().ok().filter(|me| !found.is_some_and(|other| same(me, &other)));
        let name = me.map(|p| ui::cmd_path(&p, &sys::real_path(&sys::home_dir().unwrap_or_default())));
        (name, Cli::command().get_subcommands().map(|c| c.get_name().to_owned()).collect())
    });
    match name {
        Some(name) => rename(text, name, commands),
        None => text.to_owned(),
    }
}

/// 把提示里的 `codamend` 换成 `name`，网页上的命令用。
pub fn spell(text: &str, name: &str) -> String {
    static COMMANDS: OnceLock<Vec<String>> = OnceLock::new();
    let commands = || Cli::command().get_subcommands().map(|c| c.get_name().to_owned()).collect();
    rename(text, name, COMMANDS.get_or_init(commands))
}

/// 只替换后面跟着子命令的 `codamend`。“由 codamend 管理”这类叙述，以及已经写了路径或引号包裹的，都不动。
fn rename(text: &str, name: &str, commands: &[String]) -> String {
    let mut parts = text.split("codamend ");
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let word = part.split(|c: char| !c.is_ascii_alphabetic()).next().unwrap_or_default();
        let bare = !out.ends_with(['/', '\\', '\'', '"']) && commands.iter().any(|c| c == word);
        out += if bare { name } else { "codamend" };
        out += " ";
        out += part;
    }
    out
}

macro_rules! say {
    () => { println!() };
    ($($arg:tt)*) => { println!("{}", hint(&format!($($arg)*))) };
}

#[cfg(windows)]
fn ensure_windows_supported(cmd: Option<&Cmd>) -> Result<()> {
    match cmd {
        Some(Cmd::Rescue { apply: true, .. }) => {
            bail!(
                "Windows 版的环境接管与自动修复（rescue --apply）将在后续步骤开放；目前可运行 codamend doctor 查看诊断，或运行 codamend rescue 预览方案"
            )
        }
        Some(Cmd::Uninstall { .. }) => {
            bail!("Windows 版的运行时卸载（uninstall）将在后续步骤开放")
        }
        Some(Cmd::Use { .. }) => {
            bail!("Windows 版的版本切换（use）依赖垫片接管，将在后续步骤开放")
        }
        Some(Cmd::Exec { .. }) => {
            bail!("Windows 版的指定版本执行（exec）将在后续步骤开放")
        }
        Some(Cmd::Clean { paths, all, .. }) if *all || !paths.is_empty() => {
            bail!("Windows 暂不合并重复运行时。运行 codamend clean 查看缓存与可移入隔离区的虚拟环境")
        }
        Some(Cmd::Env { .. }) => {
            bail!("Windows 版无需加载 env.sh / env.fish；环境接管将在后续步骤开放")
        }
        _ => Ok(()),
    }
}

fn dispatch(cmd: Option<Cmd>) -> Result<ExitCode> {
    if let Some(Cmd::DumpEnv { file, last }) = &cmd {
        probe::dump_env(file, *last)?;
        return Ok(ExitCode::SUCCESS);
    }
    #[cfg(windows)]
    ensure_windows_supported(cmd.as_ref())?;
    // 新对话不依赖全盘扫描、临时文件和全局规则刷新。盘点损坏也不能挡住会话。
    match &cmd {
        Some(Cmd::Agents { codex_hook: true, .. }) => {
            print_json(&agents::codex_hook(&std::env::current_exe()?)?)?;
            return Ok(ExitCode::SUCCESS);
        }
        Some(Cmd::Agents { session: true, .. }) => {
            use std::io::Write;
            if let Ok(ctx) = Ctx::load()
                && ctx.refuse_sudo().is_ok()
                && let Ok(text) = agents::session(&ctx)
            {
                let _ = std::io::stdout().write_all(text.as_bytes());
            }
            return Ok(ExitCode::SUCCESS);
        }
        _ => {}
    }
    // 试跑程序、启动 shell 都要写临时文件。写不了时每个程序看上去都是坏的，不如直接说清楚。
    let light =
        matches!(cmd, Some(Cmd::Undo { .. } | Cmd::History | Cmd::Ls { .. } | Cmd::Env { .. } | Cmd::Have { .. }));
    let mut ctx = Ctx::load()?;
    // 只看不改的也会启动终端、运行 PATH 里的程序，它们会往家目录里写东西。
    if matches!(
        cmd,
        None | Some(
            Cmd::Open { .. }
                | Cmd::Agents { .. }
                | Cmd::Scan { .. }
                | Cmd::Doctor { .. }
                | Cmd::Clean { .. }
                | Cmd::Uninstall { .. }
        )
    ) {
        ctx.refuse_sudo()?;
    }
    if let Some(Cmd::Agents { project, global: false, write: None, remove: None, .. }) = &cmd
        && let Some(text) = agents::project_prompt(&ctx, project)?
    {
        print!("{text}");
        return Ok(ExitCode::SUCCESS);
    }
    if !light {
        if sys::scratch().is_none() {
            #[cfg(unix)]
            bail!("没有地方写临时文件：/tmp 和 /dev/shm 都写满了或不可写。先腾出一点空间再运行");
            #[cfg(windows)]
            bail!("没有地方写临时文件：%TEMP% 临时目录写满了或不可写。先腾出一点空间再运行");
        }
        sys::sweep();
        install::sweep(&ctx);
    }
    if cfg!(unix) && matches!(cmd, Some(Cmd::Ls { .. } | Cmd::Exec { .. } | Cmd::Uninstall { .. })) {
        // 跟不上（比如数据目录写不了）也不妨碍使用，按原来登记的来。
        let _ = shim::catch_up(&mut ctx);
    }
    let changes = matches!(
        cmd,
        Some(
            Cmd::Rescue { apply: true, .. }
                | Cmd::Undo { .. }
                | Cmd::Use { .. }
                | Cmd::Install { .. }
                | Cmd::Uninstall { .. }
                | Cmd::Adopt { .. }
        )
    );
    match cmd {
        None => home(&mut ctx)?,
        Some(Cmd::Open { pin, no_browser }) => web::open(&mut ctx, pin, no_browser)?,
        Some(Cmd::Have { names }) => return have(&ctx, &names),
        Some(Cmd::Agents { global, write, remove, .. }) => agents_cmd(&mut ctx, global, write, remove)?,
        Some(Cmd::Scan { paths, quick, json }) => scan_cmd(&ctx, paths, quick, json)?,
        Some(Cmd::Doctor { json }) => return doctor_cmd(&mut ctx, json),
        Some(Cmd::Rescue { apply, retire, defaults, json }) => rescue_cmd(&mut ctx, apply, json, retire, &defaults)?,
        Some(Cmd::Undo { id, all }) => undo_cmd(&mut ctx, id, all)?,
        Some(Cmd::History) => history(&ctx)?,
        Some(Cmd::Ls { json }) => ls(&ctx, json)?,
        Some(Cmd::Use { spec, project }) => use_cmd(&mut ctx, &spec, project)?,
        Some(Cmd::Which { command }) => which(&mut ctx, &command)?,
        #[cfg(windows)]
        Some(Cmd::Install { tool: Some(name), .. }) => {
            let dir = needs::install_tool(&ctx, &name)?;
            say!("{name} 已就绪，位置 {}。未改 PATH，调用方式见 codamend have {name}", ctx.show(&dir));
        }
        #[cfg(windows)]
        Some(Cmd::Install { only: Some(name), fresh, .. }) => {
            let rt = Runtime::parse(&name).context("运行时名称无效")?;
            install_cmd(&mut ctx, &[], fresh, Some(rt))?;
        }
        Some(Cmd::Install { specs, fresh, .. }) => install_cmd(&mut ctx, &specs, fresh, None)?,
        Some(Cmd::Uninstall { spec }) => {
            let (rt, req) = parse_spec(&spec)?;
            let req = req.context("请写明版本，例如 node@20.11.0")?;
            let unseen: Vec<String> = sys::remote_mounts().iter().map(|p| p.display().to_string()).collect();
            let except = if unseen.is_empty() { String::new() } else { format!("（不含 {}）", unseen.join("、")) };
            eprintln!("{}", dim(&format!("正在全盘查找还有谁在用它{except}……")));
            let (gone, inside) = install::uninstall(&mut ctx, rt, &req)?;
            say!("已卸载 {}", gone.spec());
            if !inside.is_empty() {
                say!("  你装在里面的包也一起没了：{}", inside.into_iter().collect::<Vec<_>>().join("、"));
            }
        }
        Some(Cmd::Adopt { paths }) => adopt(&mut ctx, &paths)?,
        #[cfg(windows)]
        Some(Cmd::Clean { cache: Some(dir), .. }) => {
            let facts = doctor::gather(&ctx, &Gather { full: true, ..Default::default() });
            let _lock = ctx.begin()?;
            let used = clean::Used::gather(&ctx, &facts);
            clean::clear_cache(&ctx, &facts, &used, &dir)?;
            say!("已清理 {}", ctx.show(&dir));
        }
        #[cfg(windows)]
        Some(Cmd::Clean { orphan: Some(dir), .. }) => {
            let facts = doctor::gather(&ctx, &Gather { full: true, ..Default::default() });
            let _lock = ctx.begin()?;
            let used = clean::Used::gather(&ctx, &facts);
            let id = crate::win::orphans::isolate(&ctx, &facts, &used, &dir)?;
            say!("已移入隔离区。还原：codamend undo {id}。确认不再需要后运行 codamend clean --purge");
        }
        Some(Cmd::Clean { paths, all, purge, yes, .. }) => clean_cmd(&mut ctx, paths, all, purge, yes)?,
        Some(Cmd::Exec { with, command }) => return exec(&ctx, &with, &command),
        Some(Cmd::Env { fish }) => {
            let file = if fish { ctx.layout.env_fish() } else { ctx.layout.env_sh() };
            print!("{}", fs::read_to_string(file).context("还没有接管环境，先运行 codamend rescue")?);
        }
        Some(Cmd::Mirror { source }) => mirror(&mut ctx, source.as_deref())?,
        Some(Cmd::DumpEnv { .. }) => unreachable!(),
    }
    if changes {
        update_told(&mut ctx);
    }
    Ok(ExitCode::SUCCESS)
}

/// `node@20` → (运行时, 约束)。
fn parse_spec(text: &str) -> Result<(Runtime, Option<Req>)> {
    // 版本文件里的这几个词表示“随便哪个”，命令行里写它们则是想点名某一份，猜错了就换错版本。
    let vague = |v: &str| ["system", "default", "current"].contains(&v);
    let (name, raw) = text.split_once('@').map_or((text, None), |(n, v)| (n, Some(v)));
    let rt = Runtime::parse(name).with_context(|| format!("不认识 {name}，可选：node、python、java、go"))?;
    let req = raw
        .map(|v| {
            let range = v.starts_with(['>', '<', '^', '~']);
            let req = if range { Req::parse_npm(rt, v) } else { Req::parse(rt, v) };
            req.filter(|_| !vague(v))
                .with_context(|| format!("看不懂版本 {v}，写法示例：{name}@20、python@3.12、java@17"))
        })
        .transpose()?;
    Ok((rt, req))
}

/// 写的是不是目录或文件的位置，而不是 `node@20` 这样的版本。
fn is_place(text: &str) -> bool {
    #[cfg(unix)]
    let sep = text.contains('/');
    #[cfg(windows)]
    let sep = text.contains(['/', '\\']);
    sep && !text.contains('@') || Path::new(text).is_absolute()
}

/// 识别用户给出的位置里的安装，并确认可以长期使用。
fn identify(ctx: &Ctx, path: &Path) -> Result<Vec<Install>> {
    #[cfg(windows)]
    let real = scan::adopt_target(ctx, path)?;
    #[cfg(unix)]
    let real = fs::canonicalize(path).with_context(|| format!("无法访问 {}", path.display()))?;
    let found: Vec<Install> = scan::identify_path(ctx, &real).into_iter().filter(|i| i.health.usable()).collect();
    if found.is_empty() {
        bail!("{} 里没有找到能运行的 Node.js、Python、Java 或 Go", real.display());
    }
    if let Some(i) = found.iter().find(|i| !i.eligible()) {
        let why = if i.owner.adoptable() {
            "太旧了".into()
        } else {
            format!("属于{}，随时可能消失", i.owner.name)
        };
        bail!("{} {why}，不适合登记为长期来源", ctx.show(&i.root));
    }
    Ok(found)
}

fn cwd() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| {
        #[cfg(unix)]
        {
            "/".into()
        }
        #[cfg(windows)]
        {
            r"C:\".into()
        }
    })
}

fn gather(ctx: &Ctx, retire: Vec<String>) -> Facts {
    let last = ctx.inventory();
    let full = last.at.is_empty();
    if full {
        eprintln!("{}", dim("第一次使用，正在全盘扫描……"));
    }
    let facts = doctor::gather(ctx, &Gather { full, retire, ..Default::default() });
    if !full {
        eprintln!("{}", hint(&dim(&format!("沿用 {} 的全盘扫描结果，需要更新时运行 codamend scan", when(&last.at)))));
    }
    facts
}

/// `20261224-163012` → `12-24 16:30`
fn when(stamp: &str) -> String {
    match (stamp.get(4..6), stamp.get(6..8), stamp.get(9..11), stamp.get(11..13)) {
        (Some(m), Some(d), Some(h), Some(min)) => format!("{m}-{d} {h}:{min}"),
        _ => stamp.to_owned(),
    }
}

fn label(i: &Install) -> String {
    let version = if i.version.nums == [0] { "未知".into() } else { i.version.to_string() };
    i.flavor.as_ref().map_or(version.clone(), |f| format!("{version} ({f})"))
}

fn scan_cmd(ctx: &Ctx, paths: Vec<PathBuf>, quick: bool, json: bool) -> Result<()> {
    let roots: Vec<PathBuf> = paths
        .iter()
        .map(|p| fs::canonicalize(p).with_context(|| format!("无法访问 {}", p.display())))
        .collect::<Result<_>>()?;
    let whole = !quick && roots.is_empty();
    let facts = doctor::gather(ctx, &Gather { full: !quick, sizes: true, roots, ..Default::default() });
    if whole {
        let o = Overview::new(ctx, &facts);
        keep(ctx, &facts, &o);
        held(ctx, &o);
    }
    let scan = &facts.scan;
    if json {
        let (installs, venvs, projects) = (&scan.installs, &scan.venvs, &scan.projects);
        return print_json(&serde_json::json!({ "installs": installs, "venvs": venvs, "projects": projects }));
    }
    let secs = scan.elapsed.as_secs_f32();
    say!("扫描了 {} 个目录，用时 {secs:.1} 秒", scan.stats.dirs);
    if scan.stats.denied > 0 {
        say!("{}", dim(&format!("有 {} 个目录没有权限进入，已跳过", scan.stats.denied)));
    }
    if scan.odd > 0 {
        let why = "名字没法原样写出来（不是 UTF-8 编码，或者带着换行之类的字符）";
        say!("{}", dim(&format!("有 {} 处的{why}，已跳过", scan.odd)));
    }
    for rt in Runtime::ALL {
        let list: Vec<&Install> = scan.installs.iter().filter(|i| i.runtime == rt).collect();
        if list.is_empty() {
            continue;
        }
        let total: u64 = list.iter().filter_map(|i| i.size).sum();
        // 系统自带的和别的程序在同一个目录里，算不出它占多少。
        let total = if total > 0 { format!("，共 {}", human(total)) } else { String::new() };
        say!("\n{}  {} 份{total}", bold(rt.label()), list.len());
        let used = facts.hits[0].get(&rt).and_then(|h| h.exe.as_ref());
        let rows: Vec<Vec<String>> = list
            .iter()
            .map(|i| {
                let note = match &i.health {
                    Health::Ok { notes } => {
                        dim(&notes.iter().map(|n| scan::note_text(n)).collect::<Vec<_>>().join("；"))
                    }
                    Health::Unverified => dim("没有运行过"),
                    Health::Broken { reason } => red(&format!("装坏了：{reason}")),
                };
                vec![
                    if used == Some(&i.exe) { green("●") } else { " ".into() },
                    label(i),
                    i.arch.clone().unwrap_or_default(),
                    i.owner.name.clone(),
                    i.size.map(human).unwrap_or_default(),
                    format!("{}  {note}", ctx.show(&i.root)),
                ]
            })
            .collect();
        table(2, &rows);
    }
    let dup = clean::duplicates(ctx, &scan.installs, &clean::Used::default(), false);
    let bytes: u64 = dup.iter().filter_map(|d| d.install.size).sum();
    say!();
    if !dup.is_empty() {
        say!("重复 {} 份，占 {}：codamend clean", dup.len(), human(bytes));
    }
    say!("{} 正在使用。诊断问题：codamend doctor", green("●"));
    Ok(())
}

fn print_json(value: &impl serde::Serialize) -> Result<()> {
    println!("{}", ui::json_ascii(&serde_json::to_string_pretty(value)?));
    Ok(())
}

/// 场景 × 运行时的版本对照表。
fn matrix(facts: &Facts) {
    let present: Vec<Runtime> =
        Runtime::ALL.into_iter().filter(|rt| facts.hits.iter().any(|h| h.contains_key(rt))).collect();
    let mut rows =
        vec![std::iter::once("入口".to_owned()).chain(present.iter().map(|r| r.command().to_owned())).collect()];
    let cell = |h: Option<&doctor::Hit>| {
        h.map_or("—".to_owned(), |h| h.version.as_ref().map_or("无法运行".into(), |v| v.to_string()))
    };
    for (p, hits) in facts.probes.ok.iter().zip(&facts.hits) {
        let mut row = vec![p.label()];
        for rt in &present {
            let text = cell(hits.get(rt));
            let same = text == cell(facts.hits[0].get(rt));
            row.push(if same { text } else { yellow(&text) });
        }
        rows.push(row);
    }
    table(2, &rows);
}

fn show_finding(f: &Finding) {
    let mark = match f.level {
        Level::Critical => red("严重"),
        Level::Warning => yellow("警告"),
        Level::Info => cyan("提示"),
    };
    say!("\n{mark}  {}  {}", bold(&f.title), dim(&f.code));
    for line in &f.detail {
        say!("      {line}");
    }
    match &f.fix {
        Fix::Rescue => say!("      {}", green("可自动修复")),
        Fix::Command(c) => say!("      处理：{}", cyan(c)),
        Fix::Advice(a) => say!("      处理：{a}"),
    }
}

fn doctor_cmd(ctx: &mut Ctx, json: bool) -> Result<ExitCode> {
    let facts = gather(ctx, Vec::new());
    ctx.sync()?;
    let mut findings = doctor::diagnose(ctx, &facts);
    // 有严重问题时返回非零，方便脚本判断。
    let critical = findings.iter().any(|f| f.level == Level::Critical);
    let code = if critical { ExitCode::from(2) } else { ExitCode::SUCCESS };
    if json {
        let scenes: Vec<_> = facts
            .probes
            .ok
            .iter()
            .zip(&facts.hits)
            .map(|(p, hits)| {
                let tools: BTreeMap<_, _> = hits
                    .iter()
                    .map(|(rt, h)| (rt.id(), serde_json::json!({ "path": h.path, "exe": h.exe, "version": h.version })))
                    .collect();
                serde_json::json!({ "scene": p.label(), "startup_ms": p.elapsed.as_millis() as u64, "tools": tools })
            })
            .collect();
        for f in &mut findings {
            if let Fix::Command(c) | Fix::Advice(c) = &mut f.fix {
                *c = hint(c);
            }
        }
        print_json(&serde_json::json!({ "attached": facts.attached, "scenes": scenes, "findings": findings }))?;
        return Ok(code);
    }
    if facts.hits.iter().all(BTreeMap::is_empty) {
        let cmds = Runtime::ALL.map(Runtime::command).join("、");
        say!("各个入口都没有 {cmds}。需要哪个就装哪个，例如：codamend install node");
    } else {
        say!("同一条命令在不同入口下的版本");
        matrix(&facts);
    }
    findings.iter().for_each(show_finding);
    say!();
    if findings.is_empty() {
        say!("{}", green("没有发现问题。"));
    } else {
        let fixable = findings.iter().filter(|f| f.fix == Fix::Rescue).count();
        say!("{}", summary(&findings));
        if fixable > 0 {
            say!("其中 {fixable} 项可以自动修复，查看方案：codamend rescue");
        }
    }
    Ok(code)
}

fn summary(findings: &[Finding]) -> String {
    let count = rescue::tally(findings);
    let n = |l| count.get(&l).copied().unwrap_or(0);
    format!("严重 {}，警告 {}，提示 {}", n(Level::Critical), n(Level::Warning), n(Level::Info))
}

fn rescue_cmd(ctx: &mut Ctx, apply: bool, json: bool, retire: Vec<String>, defaults: &[String]) -> Result<()> {
    let (mut picks, mut named) = (Vec::new(), Vec::new());
    for text in defaults {
        if is_place(text) {
            named.extend(identify(ctx, Path::new(text))?);
            continue;
        }
        let (rt, req) = parse_spec(text)?;
        picks.push((rt, Wish::Version(req.with_context(|| format!("请写明版本，例如 {}@20", rt.id()))?)));
    }
    ctx.refuse_sudo()?;
    if let Some(stuck) = doctor::unfinished(ctx) {
        bail!(stuck.unfinished());
    }
    let mut facts = gather(ctx, retire.clone());
    ctx.sync()?;
    // 点了名的就是用户确认过的，不管盘点时有没有看到它。
    facts.scan.installs.retain(|i| !named.iter().any(|n| n.exe == i.exe));
    picks.extend(named.iter().map(|i| (i.runtime, Wish::Exe(i.exe.clone()))));
    facts.scan.installs.extend(named);
    let before = doctor::diagnose(ctx, &facts);
    let plan = rescue::plan(ctx, &facts, &rescue::Options { defaults: picks })?;
    if json {
        let mut parts = outline(ctx, &plan);
        for part in &mut parts {
            part.title = hint(&part.title);
            part.rows.iter_mut().flatten().for_each(|cell| *cell = hint(cell));
            part.notes.iter_mut().for_each(|note| *note = hint(note));
        }
        // 占一行，和标准错误里的提示混在一起也认得出来。
        let line = serde_json::to_string(&serde_json::json!({ "attached": facts.attached, "parts": parts }))?;
        println!("{}", ui::json_ascii(&line));
        return Ok(());
    }
    show_plan(ctx, &plan, apply);
    if !apply {
        // 给过的选项都要带上，否则照抄执行的就不是眼前这份方案。
        let mut run = "codamend rescue --apply".to_owned();
        defaults.iter().for_each(|d| run += &format!(" --default {}", ctx.arg(Path::new(d))));
        if !retire.is_empty() {
            run += &format!(" --retire {}", ctx.arg(Path::new(&retire.join(","))));
        }
        say!("\n执行：{}    随时可退：{}", bold(&run), bold("codamend undo"));
        if facts.probes.ok.iter().any(|p| p.elapsed.as_millis() > 300) && retire.is_empty() {
            let loaders = doctor::loaders(&facts);
            if !loaders.is_empty() {
                say!("{}", dim(&format!("可选：同时停用 {}，让终端打开得更快：--retire all", loaders.join("、"))));
            }
        }
        return Ok(());
    }
    let done = rescue::apply(ctx, &facts, plan)?;
    show_done(ctx, &facts, &before, &done);
    Ok(())
}

/// 方案里的一节，命令行和网页都照它显示。
#[derive(serde::Serialize)]
struct Part {
    title: String,
    /// `warn`、`good`，或者空着。
    tone: &'static str,
    rows: Vec<Vec<String>>,
    notes: Vec<String>,
}

fn part(title: impl Into<String>, rows: Vec<Vec<String>>) -> Part {
    Part { title: title.into(), tone: "", rows, notes: Vec::new() }
}

fn show_plan(ctx: &Ctx, plan: &Plan, applying: bool) {
    say!("{}", bold(if applying { "执行救援方案" } else { "救援方案（还没有改动任何东西）" }));
    let colored = |cell: String| match cell.as_str() {
        "停用" | "删除" => yellow(&cell),
        "改为" | "接入" | "改回" => green(&cell),
        _ => cell,
    };
    for part in outline(ctx, plan) {
        say!(
            "\n  {}",
            match part.tone {
                "warn" => yellow(&part.title),
                "good" => green(&part.title),
                _ => part.title,
            }
        );
        table(4, &part.rows.into_iter().map(|row| row.into_iter().map(colored).collect()).collect::<Vec<_>>());
        part.notes.iter().for_each(|note| say!("      {}", dim(&hint(note))));
    }
}

/// 方案的全部内容。
fn outline(ctx: &Ctx, plan: &Plan) -> Vec<Part> {
    let versions = |rt: Runtime| -> Vec<String> {
        plan.adopt.iter().filter(|i| i.runtime == rt).map(|i| i.version.to_string()).collect()
    };
    let adopted = Runtime::ALL.into_iter().map(|rt| (rt, versions(rt))).filter(|(_, list)| !list.is_empty());
    let adopted = adopted.map(|(rt, list)| vec![rt.label().into(), list.join(" · ")]).collect();
    let mut out = vec![part(format!("登记 {} 份现有安装，不下载、不搬动", plan.adopt.len()), adopted)];
    if !plan.dropped.is_empty() {
        let rows = plan.dropped.iter().map(|i| vec![i.spec(), ctx.show(&i.root)]).collect();
        #[cfg(unix)]
        let note = "以前登记过，但它在一个项目里，多半是跟着仓库来的。确实要用：codamend adopt <目录>";
        #[cfg(windows)]
        let note = "以前登记过，但它在一个项目里，多半是跟着仓库来的，不再当作全局工具登记";
        out.push(Part { notes: vec![note.into()], ..part("不再登记", rows) });
    }

    let row = |d: &rescue::Chosen| {
        vec![d.runtime.command().into(), label(&d.install), ctx.show(&d.install.root), d.why.clone()]
    };
    let kept = |k: &rescue::Python| {
        vec!["python".into(), k.version.to_string(), ctx.show(&k.path), "与 python3 不同，保持不动".into()]
    };
    let mut defaults = part("默认版本", plan.defaults.iter().map(row).chain(plan.python.iter().map(kept)).collect());
    for (d, twin) in plan.defaults.iter().filter_map(|d| Some((d, d.twin.as_ref()?))) {
        let how = format!("codamend rescue --default {}", ctx.arg(twin));
        defaults.notes.push(format!("{} 不止一份，要用 {} 那份：{how}", d.install.spec(), ctx.show(twin)));
    }
    out.push(defaults);
    out.push(changed(plan));
    for l in &plan.left {
        let title = format!("{} 不接管，照旧用 {}  {}", l.runtime.command(), l.version, ctx.show(&l.path));
        out.push(Part { notes: vec![format!("{}。{}", l.why, l.how)], ..part(title, Vec::new()) });
    }
    for (label, env) in &plan.inside {
        let title = format!("{label} 一打开就激活了 {}，里面的 python 照旧归它", ctx.show(env));
        out.push(part(title, Vec::new()));
    }
    if !plan.blind.is_empty() {
        let text = format!("看不到 {} 用的是哪个版本，原因见 codamend doctor。", plan.blind.join("、"));
        out.push(Part { tone: "warn", ..part(text + "执行后那里也会变成上面的版本", Vec::new()) });
    }
    for e in &plan.edits {
        let mut rows: Vec<Vec<String>> = Vec::new();
        for i in &e.issues {
            rows.push(vec!["停用".into(), format!("第 {} 行  {}", i.line + 1, i.text)]);
            rows.push(vec![String::new(), i.detail.clone()]);
            if let (Flaw::Clobber, Some(new)) = (i.flaw, &i.replace) {
                rows.push(vec!["改为".into(), new.clone()]);
            }
        }
        rows.push(vec!["接入".into(), format!("加载 {}", ctx.show(&ctx.layout.env_sh()))]);
        if e.opaque {
            rows.push(vec![String::new(), "这个文件的结构无法可靠识别，其余内容一行不动".into()]);
        }
        let state = if e.created { "（新建）" } else { "" };
        out.push(part(format!("启动脚本  {}{state}", ctx.show(&e.path)), rows));
    }
    if !plan.venvs.is_empty() {
        let row = |(v, i): &(crate::venv::Venv, Install)| vec![ctx.show(&v.root), format!("接回 Python {}", i.version)];
        let title = "失效的虚拟环境（已装的包都还在，只是重新接上解释器）";
        out.push(part(title, plan.venvs.iter().map(row).collect()));
    }
    let links: Vec<Vec<String>> = plan
        .links
        .iter()
        .filter_map(|step| {
            let Step::Link { path, before, after, .. } = step else { return None };
            let old = before.as_deref().map(|p| p.display().to_string()).unwrap_or_default();
            Some(match after {
                None => vec!["删除".into(), ctx.show(path), format!("→ {old}（已不存在）")],
                Some(new) => vec!["改回".into(), path.display().to_string(), format!("{old} → {}", new.display())],
            })
        })
        .collect();
    if !links.is_empty() {
        out.push(part("命令链接", links));
    }
    if !plan.follows.is_empty() {
        let row = |(file, i): &(PathBuf, Install)| vec![ctx.show(file), i.runtime.command().into(), label(i)];
        let rows = plan.follows.iter().take(8).map(row).collect();
        let mut follows = part("以后进入这些项目会自动换版本，按它们自己的声明", rows);
        if plan.follows.len() > 8 {
            follows.notes.push(format!("还有 {} 个", plan.follows.len() - 8));
        }
        out.push(follows);
    }
    if !plan.unknown.is_empty() {
        #[cfg(unix)]
        let title = "没有登记（不在 PATH 里，来源不明，没有运行过）。确认可信后：codamend adopt <目录>";
        #[cfg(windows)]
        let title = "没有登记（不在 PATH 里，来源不明，没有运行过）";
        out.push(part(title, plan.unknown.iter().map(|i| vec![i.spec(), ctx.show(&i.root)]).collect()));
    }
    if plan.is_noop() {
        out.push(Part {
            tone: "good", ..part("启动脚本、虚拟环境和命令链接都不需要改动", Vec::new())
        });
    }
    out
}

fn changed(plan: &Plan) -> Part {
    if plan.changes.is_empty() {
        return part("各个入口现有的版本都不变", Vec::new());
    }
    let place = |c: &Change| if c.scenes.is_empty() { "所有入口".into() } else { c.scenes.join("、") };
    let row = |c: &Change| vec![c.what.to_owned(), format!("{} → {}", c.from, c.to), place(c)];
    let mut out = part("会变的版本", plan.changes.iter().map(row).collect());
    let mut olds: Vec<&Version> = plan.changes.iter().filter(|c| c.what == "JAVA_HOME").map(|c| &c.from).collect();
    olds.sort();
    olds.dedup();
    for old in olds {
        // 只有登记得了的才能指定成默认，否则照着做只会报错。
        let same = |i: &&Install| i.runtime == Runtime::Java && i.version == *old;
        let how = match plan.adopt.iter().find(same) {
            Some(i) => format!("想都用 {old}：codamend rescue --default {}", i.spec()),
            #[cfg(unix)]
            None => format!("{old} 那份不在固定的位置，没法登记。想都用它，先挪好再运行 codamend adopt <目录>"),
            #[cfg(windows)]
            None => format!("{old} 那份不在固定的位置，没法登记"),
        };
        out.notes.push(format!("Maven、Gradle 跟着 JAVA_HOME 走。{how}"));
    }
    out
}

fn show_done(ctx: &Ctx, before: &Facts, old: &[Finding], done: &Done) {
    let after = &done.after;
    let new = doctor::diagnose(ctx, after);
    say!("\n{}", green(&bold("救援完成，已重新启动每个入口逐条校验")));
    say!();
    matrix(after);
    say!("\n  诊断    {}  →  {}", summary(old), summary(&new));
    let errors = |f: &Facts| f.probes.ok.iter().map(|p| p.errors.len()).max().unwrap_or(0);
    if errors(before) > 0 {
        say!("  启动报错  {} 条  →  {} 条", errors(before), errors(after));
    }
    let time = |f: &Facts| f.probes.ok.iter().map(|p| p.elapsed.as_millis()).max().unwrap_or(0);
    // 几个 shell 同时启动时量的，前后能差出一半；明显变快了才值得说。
    let (was, now) = (time(before), time(after));
    if now * 2 < was {
        say!("  打开终端  {was} 毫秒  →  {now} 毫秒");
    }
    say!("  核对命令  {} 条，没有丢失，没有误改", done.checked);
    if !done.gained.is_empty() {
        let shown: Vec<&str> = done.gained.iter().take(8).map(String::as_str).collect();
        let more = if done.gained.len() > 8 { " 等" } else { "" };
        say!("  新增可用  {} 条：{}{more}", done.gained.len(), shown.join("、"));
    }
    for root in &done.revived {
        say!("  已复活    {}", ctx.show(root));
    }
    for root in &done.withdrawn {
        say!("  {}    {}，已退回原样，建议重建", yellow("没救活"), ctx.show(root));
    }
    let left: Vec<&Finding> = new.iter().filter(|f| f.level != Level::Info).collect();
    if !left.is_empty() {
        say!("\n{}", bold("还需要你处理"));
        left.into_iter().for_each(show_finding);
    }
    let fish = probe::ShellKind::of(&sys::login_shell()) == Some(probe::ShellKind::Fish);
    let load = match fish {
        true => format!("source {}", ctx.arg(&ctx.layout.env_fish())),
        false => format!(". {}", ctx.arg(&ctx.layout.env_sh())),
    };
    say!("\n已经打开的终端、编辑器和 AI 代理要重开才会生效；当前终端也可以直接执行：{}", bold(&load));
    if let Some(id) = &done.record {
        say!("改动记录 {id}，撤销：{}", bold("codamend undo"));
    }
}

#[cfg(windows)]
fn undo_one_windows(ctx: &mut Ctx, id: &str) -> Result<rescue::Undone> {
    use std::collections::BTreeSet;

    use crate::journal::Outcome;

    let _lock = ctx.begin()?;
    let _hold = sys::hold();
    let journal = Journal::open(ctx.layout.journal());
    let mut list = journal.list()?;
    let at = list.iter().position(|r| r.id == id).with_context(|| format!("没有编号为 {id} 的记录"))?;
    let unsupported =
        list[at].steps.iter().any(|s| matches!(s, Step::Registry { .. } | Step::Link { after: Some(_), .. }));
    if unsupported {
        bail!("记录 {id} 涉及注册表或垫片链接，Windows 版环境接管与回滚将在后续步骤开放");
    }
    let paths: BTreeSet<&Path> = list[at].steps.iter().map(Step::path).collect();
    let clash =
        |r: &&crate::journal::Record| r.status != Status::Undone && r.steps.iter().any(|s| paths.contains(s.path()));
    let later: Vec<_> = list[at + 1..].iter().filter(clash).map(|r| r.id.clone()).collect();
    if !later.is_empty() {
        bail!("之后又改过同样的文件（{}），请先撤销那些，或用 codamend undo --all", later.join("、"));
    }
    let record = &mut list[at];
    anyhow::ensure!(record.status != Status::Undone, "{} 已经撤销过了", record.id);
    let half = journal.reopen(record);
    let mut notes = Vec::new();
    for (path, outcome) in journal.undo(record, half)? {
        match outcome {
            Outcome::Restored | Outcome::Untouched => {}
            Outcome::Merged => notes.push(format!("{} 之后又被改过，后来加的内容都留着", ctx.show(&path))),
            Outcome::Conflict(why) => notes.push(why),
        }
    }
    let complete = record.status == Status::Undone;
    let state = if complete { "已撤销" } else { "只撤销了一部分" };
    Ok(rescue::Undone { title: format!("{state}：{}（{}）", record.title, record.id), notes, complete })
}

fn undo_cmd(ctx: &mut Ctx, id: Option<String>, all: bool) -> Result<()> {
    let mut ids = id.map_or_else(|| rescue::undoable(ctx), |id| Ok(vec![id]))?;
    if ids.is_empty() {
        bail!("没有可撤销的操作");
    }
    if !all {
        ids.truncate(1);
    }
    let mut complete = true;
    for id in &ids {
        #[cfg(windows)]
        let done = if cfg!(windows) { undo_one_windows(ctx, id)? } else { rescue::undo(ctx, id)? };
        #[cfg(not(windows))]
        let done = rescue::undo(ctx, id)?;
        say!("{}", done.title);
        done.notes.iter().for_each(|n| say!("  {n}"));
        complete &= done.complete;
    }
    if !complete {
        bail!("有内容需要手动处理，见上");
    }
    say!("已经打开的终端请重开。");
    // 只有全部退回之后，数据目录才能删：垫片、改动记录和隔离的副本都在里面。
    let rest = rescue::undoable(ctx)?.len();
    if doctor::wired(ctx) {
        say!("codamend 仍在接管这台机器。全部退回：codamend undo --all");
        return Ok(());
    }
    let again = format!("重新接管：{} rescue", ui::cmd_path(&ctx.layout.program(), &ctx.home));
    if rest > 0 {
        say!("{again}    还有 {rest} 项改动没有撤销：codamend undo --all");
        return Ok(());
    }
    say!("{again}    彻底移除：删除 {}", ctx.arg(&ctx.layout.root));
    let own = ctx.state.installs.iter().filter(|i| i.owner.kind == OwnerKind::Managed && i.exe.exists());
    let own: Vec<String> = own.map(Install::spec).collect();
    if !own.is_empty() {
        let text = format!("它下载的 {} 也在里面，会一起删掉，指向它们的虚拟环境和链接就都失效了", own.join("、"));
        say!("{}", yellow(&text));
    }
    Ok(())
}

fn history(ctx: &Ctx) -> Result<()> {
    let list = Journal::open(ctx.layout.journal()).list()?;
    if list.is_empty() {
        say!("还没有改动过环境");
    }
    for r in list {
        let state = match r.status {
            Status::Done => green("生效中"),
            Status::Undone => dim("已撤销"),
            Status::Applying => red("没有做完，请撤销"),
        };
        say!("{}  {}  {state}", bold(&r.id), r.title);
        for s in &r.steps {
            say!("  {}  {}", ctx.show(s.path()), dim(s.why()));
        }
        for (rt, (before, after)) in &r.defaults {
            let place = |exe: &Option<PathBuf>| exe.as_ref().map_or("没有".into(), |exe| ctx.show(exe));
            say!("  {} 的默认版本  {}", rt.label(), dim(&format!("{} → {}", place(before), place(after))));
        }
    }
    Ok(())
}

fn ls(ctx: &Ctx, json: bool) -> Result<()> {
    let defaults = doctor::defaults(ctx);
    let is_default = |i: &Install| defaults.get(&i.runtime) == Some(&i.exe);
    // 不再用的那些只为撤销留着，见 `Ctx::disown`。
    let shown = || ctx.state.installs.iter().filter(|i| i.eligible() || is_default(i));
    if json {
        let list: Vec<_> = shown()
            .map(|i| {
                serde_json::json!({
                    "runtime": i.runtime, "version": i.version, "default": is_default(i),
                    "exe": i.exe, "root": i.root, "owner": i.owner.name,
                })
            })
            .collect();
        return print_json(&list);
    }
    if ctx.state.installs.is_empty() {
        say!("还没有登记任何版本，运行 codamend rescue 收编本机已有的");
        return Ok(());
    }
    let rows: Vec<Vec<String>> = shown()
        .map(|i| {
            vec![
                if is_default(i) { green("●") } else { " ".into() },
                i.runtime.id().into(),
                label(i),
                i.owner.name.clone(),
                ctx.show(&i.root),
            ]
        })
        .collect();
    table(0, &rows);
    #[cfg(unix)]
    say!("\n{} 默认版本。切换：codamend use node@<版本>", green("●"));
    #[cfg(windows)]
    say!("\n{} 当前终端命中的版本", green("●"));
    Ok(())
}

fn use_cmd(ctx: &mut Ctx, spec: &str, in_project: bool) -> Result<()> {
    if is_place(spec) {
        anyhow::ensure!(!in_project, "声明文件里只能写版本，例如 codamend use node@20 --project");
        let _lock = ctx.begin()?;
        let found = identify(ctx, Path::new(spec))?;
        ctx.pick(found.clone());
        return found.iter().try_for_each(|install| choose(ctx, install));
    }
    let (rt, req) = parse_spec(spec)?;
    anyhow::ensure!(req.is_some() || !in_project, "请写明版本，例如 {}@20", rt.id());
    let _lock = ctx.begin()?;
    // 刚用 nvm、uv 等装好的可能还没登记。
    ctx.adopt(scan::known(ctx, rt, scan::around(ctx)));
    // 明确点名时不沿用默认版本，取符合要求的最高版本；没写版本就取功能完整的最高版本。
    let sure = ctx.sure();
    let hit = match &req {
        Some(req) => resolve::highest(&sure, rt, req, true),
        None => install::present(&sure, rt, &Req::Any, true),
    };
    let hit = hit.cloned();
    let install = hit.with_context(|| format!("本机没有 {spec}，先安装：codamend install {spec}"))?;
    if in_project {
        return pin_project(ctx, spec, rt, req.as_ref(), &install);
    }
    choose(ctx, &install)?;
    let twin = ctx.installs_of(rt).find(|i| i.exe != install.exe && i.version == install.version && i.eligible());
    if let Some(twin) = twin {
        let (this, other) = (ctx.show(&install.root), ctx.arg(&twin.root));
        say!("用的是 {this}。同一个版本还有一份，要用它：codamend use {other}");
    }
    Ok(())
}

/// 设为默认版本。
fn choose(ctx: &mut Ctx, install: &Install) -> Result<()> {
    let rt = install.runtime;
    let old = ctx.default_of(rt).filter(|_| doctor::defaults(ctx).contains_key(&rt)).cloned();
    ctx.state.defaults.insert(rt, install.exe.clone());
    ctx.state.chosen.insert(rt);
    ctx.save()?;
    shim::refresh(ctx)?;
    let (name, new) = (rt.label(), bold(&install.version.to_string()));
    match old {
        Some(old) if old.exe == install.exe => say!("{name} 默认版本已经是 {new}"),
        // `undo` 撤的是上一次改动文件的操作，多半就是整次接入，换版本不能指望它。
        Some(old) if old.version != install.version => {
            say!("{name} 默认版本：{} → {new}    换回去：codamend use {}", old.version, old.spec());
        }
        // 同一个版本换成了另一份，只写版本号看不出换了什么。
        Some(_) => say!("{name} 默认版本：{new}  {}", ctx.show(&install.root)),
        None => say!("{name} 默认版本：{new}"),
    }
    remind(ctx);
    warn_overridden(ctx, install);
    Ok(())
}

/// 当前终端、当前目录里实际用的不是它时，说明为什么。
fn warn_overridden(ctx: &mut Ctx, install: &Install) {
    if ctx.on_path()
        && let Ok((route, why)) = shim::describe(ctx, install.runtime.command(), &cwd())
        && route.install.as_ref().map(|i| &i.exe) != Some(&install.exe)
        && fs::canonicalize(&route.program).ok().as_ref() != Some(&install.exe)
    {
        let what = route.install.as_ref().map_or_else(|| ctx.show(&route.program), label);
        say!("{}", yellow(&format!("不过在这里用的仍是 {what}（{why}）")));
    }
}

/// 把版本写进当前目录的声明文件。
fn pin_project(ctx: &mut Ctx, spec: &str, rt: Runtime, req: Option<&Req>, found: &Install) -> Result<()> {
    if matches!(req, Some(Req::Range(_))) {
        let line = found.version.line_text(rt);
        bail!(
            "声明文件里要写具体版本，nvm、pyenv 等工具读不懂范围。本机符合的是 {}，可以写：codamend use {}@{line} --project",
            found.version,
            rt.id()
        );
    }
    // 写在家目录里，对别的工具来说就是全局设置，而我们只认项目里的。
    if ctx.home.starts_with(cwd()) {
        bail!("这里是家目录，不是项目。要改全局用的版本：codamend use {}@{}", rt.id(), found.version);
    }
    let name = match rt {
        Runtime::Node => ".nvmrc",
        Runtime::Python => ".python-version",
        Runtime::Java => ".java-version",
        Runtime::Go => ".go-version",
    };
    // 写进去的别的工具也要读得懂：nvm 只认 `lts/*`，“最新”则每台机器都不一样。
    let raw = match req {
        Some(Req::Any) => found.version.to_string(),
        Some(Req::Lts(None)) if rt == Runtime::Node => "lts/*".into(),
        Some(Req::Lts(_)) if rt != Runtime::Node => found.version.line_text(rt),
        _ => spec.split_once('@').map_or("", |(_, v)| v).to_owned(),
    };
    let old = fs::read_to_string(name).ok();
    sys::write_file(Path::new(name), &format!("{raw}\n")).with_context(|| format!("无法写入 {name}"))?;
    let was = old.map(|o| format!("（原来是 {}）", o.trim())).unwrap_or_default();
    ctx.save()?;
    // 说的必须是真正会用的那份：同目录里可能还有别的声明，没接入时更是完全不起作用。
    let now = resolve::choose(ctx, rt, &cwd()).ok().filter(|_| doctor::attached(ctx)).map(|c| c.install.clone());
    let text = now.as_ref().map(|i| format!("，在这里会用 {}", i.version)).unwrap_or_default();
    say!("已写入 {name}：{raw}{was}{text}");
    remind(ctx);
    now.into_iter().for_each(|install| warn_overridden(ctx, &install));
    Ok(())
}

/// 装好、选好了，当前终端却还用不上时，说明为什么。
fn remind(ctx: &Ctx) {
    if !doctor::attached(ctx) {
        say!("{}", yellow("还没有接入 codamend，先看救援方案：codamend rescue"));
    } else if !ctx.on_path() {
        say!("{}", yellow("当前终端还没有生效，重开就好。重开后仍然这样，运行 codamend doctor"));
    }
}

fn which(ctx: &mut Ctx, cmd: &str) -> Result<()> {
    if !ctx.layout.shims().join(cmd).exists() && !ctx.layout.extras().join(cmd).exists() {
        bail!("codamend 没有接管 {cmd}");
    }
    let (route, why) = shim::describe(ctx, cmd, &cwd())?;
    match &route.install {
        Some(i) => {
            say!("{cmd} → {} {}", i.runtime.label(), bold(&label(i)));
            say!("  位置  {}", ctx.show(&i.root));
        }
        None => say!("{cmd} → {}", bold(&ctx.show(&route.program))),
    }
    say!("  原因  {why}");
    if !ctx.on_path() {
        say!("  {}", yellow("当前终端没有接入 codamend，实际执行的可能是别的程序"));
    }
    Ok(())
}

/// 合适的本机已经有了，只是没有登记过：说在哪，先不下载。`again` 是另外下载的命令。
fn at_hand(ctx: &Ctx, rt: Runtime, req: &Req, strict: bool, again: &str) -> Result<()> {
    let fits = |v: &Version| req.matches(rt, v, strict);
    let last = ctx.inventory().installs;
    #[cfg(unix)]
    let ready = ctx.installs_of(rt).any(|i| i.eligible() && i.exe.exists() && fits(&i.version));
    #[cfg(windows)]
    let ready = install::present(&ctx.sure(), rt, req, strict).is_some()
        || last.iter().any(|i| ctx.vouched(i) && install::complete(i, rt, req, strict));
    if ready {
        return Ok(());
    }
    let Some(i) = needs::spares(&last, rt, fits).into_iter().find(|i| {
        #[cfg(windows)]
        return i.fresh() && scan::adopt_target(ctx, &i.exe).is_ok_and(|target| target == i.exe);
        #[cfg(unix)]
        i.exe.is_file()
    }) else {
        return Ok(());
    };
    #[cfg(windows)]
    let place = &i.exe;
    #[cfg(unix)]
    let place = &i.root;
    bail!(
        "本机有一份 {} {}，没有运行过，说不准来路：{}\n  是你自己放在那里的，就直接用它：codamend adopt {}\n  \
         不是，或者想另外下载一份：{again}",
        rt.label(),
        i.version,
        ctx.show(place),
        ctx.arg(place)
    );
}

fn install_cmd(ctx: &mut Ctx, specs: &[String], fresh: bool, only: Option<Runtime>) -> Result<()> {
    let mut wanted = Vec::new();
    for s in specs {
        let (rt, req) = parse_spec(s)?;
        wanted.push((rt, req.unwrap_or_else(|| install::default_req(rt)), true));
    }
    if specs.is_empty() {
        let dir = cwd();
        let mut any = false;
        let strict = ctx.config.matching == Matching::Exact;
        for rt in Runtime::ALL.into_iter().filter(|rt| only.is_none_or(|want| *rt == want)) {
            let Some(pin) = project::find(rt, &dir, &ctx.home) else { continue };
            any = true;
            #[cfg(windows)]
            wanted.push((rt, pin.req, strict));
            #[cfg(unix)]
            match resolve::best(&ctx.sure(), rt, &pin.req) {
                Some(i) => say!("{} 需要 {}，已有 {}", rt.id(), pin.raw, i.version),
                None => wanted.push((rt, pin.req, strict)),
            }
        }
        if !any && let Some(rt) = only {
            wanted.push((rt, install::default_req(rt), true));
        } else if !any {
            bail!("当前目录没有声明版本。直接指定：codamend install node@20");
        }
    }
    if !fresh {
        // 新机器上也先找本地副本，不能等用户先打开网页才防止重复下载。
        #[cfg(windows)]
        if !wanted.is_empty() && ctx.inventory().at.is_empty() {
            let facts = gather(ctx, Vec::new());
            if let Some(why) = facts.unsaved {
                bail!("无法保存本机盘点结果，未开始下载：{why}");
            }
        }
        let specs: String = specs.iter().map(|spec| format!(" {}", ctx.arg(Path::new(spec)))).collect();
        let specific = only.map_or_else(String::new, |rt| format!(" --only {}", rt.id()));
        let again = format!("codamend install{specs}{specific} --fresh");
        wanted.iter().try_for_each(|(rt, req, strict)| at_hand(ctx, *rt, req, *strict, &again))?;
    }
    for (rt, req, strict) in wanted {
        let (i, new) = install::ensure(ctx, rt, &req, strict)?;
        let how = if new { "已就绪" } else { "本机已有，不重复下载" };
        say!("{} {} {how}  {}", rt.label(), bold(&label(&i)), ctx.show(&i.root));
        #[cfg(windows)]
        say!("  未改 PATH。运行：{}", ui::cmd_path(&i.exe, &ctx.home));
        #[cfg(unix)]
        if !ctx.state.defaults.contains_key(&rt) {
            say!("  {} 现在用的是别处的一份，没有换。要换成它：codamend use {}", rt.command(), i.spec());
        }
    }
    #[cfg(unix)]
    remind(ctx);
    Ok(())
}

fn adopt(ctx: &mut Ctx, paths: &[PathBuf]) -> Result<()> {
    let _lock = ctx.begin()?;
    let _hold = sys::hold();
    let mut good = Vec::new();
    for path in paths {
        good.extend(identify(ctx, path)?);
    }
    anyhow::ensure!(!sys::stopped(), "已取消登记");
    ctx.pick(good.clone());
    ctx.save()?;
    for i in &good {
        say!("已登记 {}  {}", bold(&i.spec()), ctx.show(&i.root));
        #[cfg(windows)]
        say!("  未改 PATH。运行：{}", ui::cmd_path(&i.exe, &ctx.home));
    }
    if cfg!(unix) {
        shim::refresh(ctx)?;
    }
    Ok(())
}

fn clean_cmd(ctx: &mut Ctx, paths: Vec<PathBuf>, all: bool, purge: bool, yes: bool) -> Result<()> {
    if purge {
        #[cfg(windows)]
        let facts = doctor::gather(ctx, &Gather { full: true, ..Default::default() });
        #[cfg(windows)]
        let _lock = ctx.begin()?;
        #[cfg(windows)]
        let list = crate::win::orphans::quarantined(ctx, &clean::Used::gather(ctx, &facts))?;
        #[cfg(unix)]
        let list = clean::quarantined(ctx)?;
        if list.is_empty() {
            say!("隔离区是空的");
            return Ok(());
        }
        list.iter().for_each(|(p, size)| say!("  {}  {}", human(*size), ctx.show(p)));
        let total = human(list.iter().map(|(_, s)| s).sum());
        if !yes {
            say!("\n彻底删除后无法撤销。确认删除这 {total}：codamend clean --purge --yes");
            return Ok(());
        }
        #[cfg(unix)]
        let _lock = ctx.begin()?;
        let _hold = sys::hold();
        let journal = Journal::open(ctx.layout.journal());
        for (p, _) in &list {
            anyhow::ensure!(!sys::stopped(), "清理已停止，剩余目录仍在隔离区");
            // 先从记录里去掉：删到一半被打断，以后撤销也不会把残缺的副本搬回原位。
            #[cfg(unix)]
            journal.forget(p)?;
            #[cfg(unix)]
            install::remove(ctx, p)?;
            // Windows 只整目录改名后才开始删。若占用导致改名失败，撤销记录也要保留。
            #[cfg(windows)]
            {
                journal.purge_one(p, || install::remove(ctx, p))?;
            }
        }
        say!("已释放 {total}");
        return Ok(());
    }
    // 说“没人用”不能凭以前的结果：上次扫描之后新建的虚拟环境、新写的脚本都不在里面。
    eprintln!("{}", dim("正在全盘扫描……"));
    let facts = doctor::gather(ctx, &Gather { full: true, sizes: true, ..Default::default() });
    ctx.sync()?;
    let used = clean::Used::gather(ctx, &facts);
    let list = clean::duplicates(ctx, &facts.scan.installs, &used, true);
    if all || !paths.is_empty() {
        let record = clean::merge(ctx, &list, &paths)?;
        for s in &record.steps {
            if let Step::Link { path, after: Some(to), .. } = s {
                say!("已合并 {} → {}", ctx.show(path), ctx.show(to));
            }
        }
        say!("这些位置现在都用保留的那份，以后别单独卸载它");
        say!("副本在隔离区，确认没问题后释放空间：codamend clean --purge    反悔：codamend undo");
        return Ok(());
    }
    let lost = |list: &[String]| match list {
        [] => String::new(),
        _ => yellow(&format!("  会一并删掉：{}", list.join("、"))),
    };
    if list.is_empty() {
        say!("没有重复的运行时");
    } else {
        say!("{}", bold("重复的运行时"));
        for d in &list {
            let size = d.install.size.map(human).unwrap_or_default();
            say!("\n  {}  {}  {size}", d.install.spec(), ctx.show(&d.install.root));
            say!("    与 {} 版本相同", ctx.show(&d.keep.root));
            match &d.action {
                clean::Action::Merge => {
                    say!("    可合并，原位留链接：{}", cyan(&format!("codamend clean {}", ctx.arg(&d.install.root))));
                }
                clean::Action::Owner(cmd, inside) => {
                    say!("    由 {} 管理，不需要就运行：{}{}", d.install.owner.name, cyan(cmd), lost(inside));
                }
                clean::Action::Keep(why) => say!("    保留：{why}"),
            }
        }
    }
    let idle = clean::idle(ctx, &facts, &used, &list);
    if !used.blind.is_empty() {
        let names = used.blind.join("、");
        say!("\n看不到 {names} 用的是哪个版本，说不准哪些没人用，所以不列。先处理它：codamend doctor");
    } else if !idle.is_empty() {
        say!("\n{}", bold("没有发现谁在用的版本"));
        let row = |(i, command): &(&Install, String)| {
            let inside: Vec<String> = clean::packages(i).into_iter().collect();
            let size = i.size.map(human).unwrap_or_default();
            vec![size, i.spec(), ctx.show(&i.root), format!("{}{}", cyan(command), lost(&inside))]
        };
        table(2, &idle.iter().map(row).collect::<Vec<_>>());
        let seen =
            "看过了各个入口、项目声明、虚拟环境、链接、脚本、定时任务、系统服务，以及常见编辑器和 AI 代理的配置。";
        say!("  {}", dim(&format!("{seen}写在别处的路径看不到，卸载前再想一想")));
    }
    let mut o = Overview::new(ctx, &facts);
    eprintln!("{}", dim("正在量各个环境和缓存的大小……"));
    o.weigh_all(ctx, &facts, &used, &|_| {});
    keep(ctx, &facts, &o);
    held(ctx, &o);
    if !o.caches.is_empty() {
        say!("\n{}", bold("大块缓存"));
        let rows = o.caches.iter().map(|c| vec![human(c.size), c.name.clone(), ctx.show(&c.dir), cyan(&c.fix)]);
        table(2, &rows.collect::<Vec<_>>());
    }
    #[cfg(windows)]
    if used.missing_references() {
        say!("部分任务、服务或配置无法读取，暂不建议隔离虚拟环境");
    }
    #[cfg(windows)]
    for (root, project) in crate::win::orphans::candidates(ctx, &facts, &used) {
        say!(
            "原项目已不在 {}。确认不用这个虚拟环境后移入隔离区：codamend clean --orphan {}",
            ctx.show(&project),
            ctx.arg(&root)
        );
    }
    let sums = o.stores();
    if !sums.is_empty() {
        say!("\n{}", bold("各处装的包"));
        for (name, (count, own, waste)) in sums {
            let waste =
                if waste > 10 << 20 { format!("，其中 {} 是重复的", human(waste)) } else { String::new() };
            say!("  {name} {count} 处，{}{waste}", human(own));
        }
    }
    let big = |e: &&Env| e.size.is_some_and(|(own, _)| own > 100 << 20);
    let mut stores: Vec<&Env> = o.envs.iter().filter(|e| o.disposable(e)).filter(big).collect();
    stores.sort_by_key(|e| std::cmp::Reverse(e.size));
    if !stores.is_empty() {
        say!("\n{}", bold("项目里最占地方的"));
        let row = |e: &&Env| {
            let place = if e.kind == Kind::Modules { e.root.join("node_modules") } else { e.root.clone() };
            let waste = if e.waste > 10 << 20 { format!("{} 重复", human(e.waste)) } else { String::new() };
            vec![human(e.size.unwrap_or_default().0), ctx.show(&place), dim(&waste)]
        };
        table(4, &stores.iter().take(10).map(row).collect::<Vec<_>>());
        say!("  {}", dim("不再开发的项目可以删掉，要用时按锁文件重装。uv 和 pnpm 会让相同的包只存一份"));
    }
    Ok(())
}

fn exec(ctx: &Ctx, with: &[String], command: &[OsString]) -> Result<ExitCode> {
    let mut cmd = Command::new(&command[0]);
    cmd.args(&command[1..]);
    let (mut java, mut bins) = (None, Vec::new());
    for text in with {
        let (rt, req) = parse_spec(text)?;
        let raw = text.split_once('@').map(|(_, v)| v).filter(|_| req.is_some());
        let raw = raw.with_context(|| format!("请写明版本，例如 {}@20", rt.id()))?;
        // 先确认本机有，别等到子进程里才报错。
        let found = req.and_then(|r| resolve::pick(ctx, rt, &r, true).cloned());
        let found = found.with_context(|| format!("本机没有 {text}，先安装：codamend install {text}"))?;
        cmd.env(resolve::override_var(rt), raw);
        // 还没有默认版本的，没有垫片来挑，直接把那一份放进 PATH。
        if !ctx.layout.shims().join(rt.command()).exists() {
            let place = ui::cmd_path(&found.exe, &ctx.home);
            anyhow::ensure!(found.exclusive(), "{} 还没有接管，没法只在这里换它。直接运行 {place}", rt.command());
            bins.push(found.bin().to_owned());
        }
        if rt == Runtime::Java {
            java = Some(found.root);
        }
    }
    let java = java.or_else(|| Some(resolve::choose(ctx, Runtime::Java, &cwd()).ok()?.install.root.clone()));
    if let Some(home) = java {
        cmd.env("JAVA_HOME", home);
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let front = ctx.layout.path_entry();
    let rest = std::env::split_paths(&path).filter(|dir| sys::real_path(dir) != ctx.layout.shims());
    cmd.env("PATH", std::env::join_paths(std::iter::once(front).chain(bins).chain(rest))?);
    Err(sys::replace_process(&mut cmd)).with_context(|| format!("无法运行 {}", command[0].display()))
}

/// 盘点一遍并记下来，写给 AI 的清单也跟着更新。
fn look(ctx: &mut Ctx) -> Result<(Facts, Overview)> {
    let full = overview::first_time(ctx);
    if full {
        eprintln!("{}", dim("第一次使用，正在全盘扫描……"));
    }
    let (facts, mut o) = overview::gather(ctx, full);
    ctx.sync()?;
    o.findings = doctor::diagnose(ctx, &facts);
    #[cfg(windows)]
    if o.caches.is_empty() {
        let used = clean::Used::quick(ctx, &facts);
        let _ = o.weigh(ctx, &facts, &used, overview::Part::Caches, &|_| true);
    }
    keep(ctx, &facts, &o);
    Ok((facts, o))
}

/// 结果只是缓存，写不进去也不影响这一次，但要说一声。
fn keep(ctx: &Ctx, facts: &Facts, o: &Overview) {
    let failed = facts.unsaved.clone().or_else(|| Some(format!("{:#}", o.save(ctx).err()?)));
    if let Some(why) = failed {
        eprintln!("{}", yellow(&format!("盘点的结果没能记下来，下次要重新扫描：{why}")));
    }
    for file in agents::refresh(ctx, o) {
        eprintln!("{}", dim(&format!("本机的环境有变化，已更新 {} 里给 AI 的清单", ctx.show(&file))));
    }
}

/// 有的规则文件不敢自动更新，说明是哪个、为什么。
fn held(ctx: &Ctx, o: &Overview) {
    for (file, why) in agents::held(ctx, o) {
        eprintln!("{}", yellow(&format!("没有更新 {}：{why}", ctx.show(&file))));
        if agents::is_on(&file) {
            eprintln!("  {}", hint(&format!("换成最新的：codamend agents --write {}", ctx.arg(&file))));
        }
    }
}

/// 换了版本之后，写给 AI 的清单要跟着变。没有写出去过就不用费这个时间。
fn update_told(ctx: &mut Ctx) {
    let last = Overview::cached(ctx);
    if !agents::told(ctx, &last).is_empty()
        && let Ok((_, o)) = look(ctx)
    {
        held(ctx, &o);
    }
}

fn agents_cmd(
    ctx: &mut Ctx,
    global: bool,
    write: Option<Option<PathBuf>>,
    remove: Option<Option<PathBuf>>,
) -> Result<()> {
    let (_, o) = look(ctx)?;
    if let Some(file) = remove {
        let files = match file {
            Some(file) => agents::files(&o, Some(file))?,
            None => agents::told(ctx, &o),
        };
        let out = agents::remove(ctx, &files)?;
        let steps = out.record.iter().flat_map(|r| &r.steps);
        steps.for_each(|s| say!("已从 {} 拿掉清单", ctx.show(s.path())));
        for file in &out.edited {
            say!("  {}", yellow(&format!("{} 的清单里有改过的内容，一起拿掉了。找回：codamend undo", ctx.show(file))));
        }
        untouched(ctx, &out)?;
        if out.record.is_none() {
            bail!("没有写过清单");
        }
        return Ok(());
    }
    let Some(file) = write else {
        held(ctx, &o);
        print!("{}", if global { agents::inventory(ctx, &o) } else { agents::prompt(ctx, &o) });
        // 有人在看的时候才提醒，输出可能正被复制走。
        if std::io::IsTerminal::is_terminal(&std::io::stdout())
            && agents::told(ctx, &o).is_empty()
            && !o.tools.is_empty()
        {
            let names: Vec<&str> = o.tools.iter().map(|t| t.name.as_str()).collect();
            say!(
                "\n{}",
                dim(&hint(&format!("直接写进 {}，以后的新对话都会先看它：codamend agents --write", names.join("、"))))
            );
        }
        return Ok(());
    };
    let files = agents::files(&o, file)?;
    let out = agents::write(ctx, &o, &files)?;
    let done: Vec<&Path> = out.record.iter().flat_map(|r| r.steps.iter().map(Step::path)).collect();
    for file in files.iter().filter(|f| !out.skipped.iter().any(|(path, _)| path == *f)) {
        let state = if done.contains(&file.as_path()) { "已写入" } else { "已是最新" };
        say!("{state}  {}", ctx.show(file));
        if file.ancestors().skip(1).any(|dir| dir.join(".git").exists() && !ctx.home.starts_with(dir)) {
            say!("  {}", yellow("它在一个 git 仓库里。清单只适合这台机器，不要提交给别人用"));
        }
        if out.edited.contains(file) {
            say!("  {}", yellow("清单里原来有改过的内容，已经换成最新的。找回：codamend undo"));
        }
    }
    if out.record.is_some() {
        say!("已经打开的对话要重开才会读到。撤销：codamend undo");
    }
    untouched(ctx, &out)
}

/// 说明哪些规则文件没有动、为什么。
fn untouched(ctx: &Ctx, out: &agents::Outcome) -> Result<()> {
    if out.skipped.is_empty() {
        return Ok(());
    }
    let list: Vec<String> = out.skipped.iter().map(|(file, why)| format!("没有动 {}：{why}", ctx.show(file))).collect();
    bail!(list.join("\n"))
}

fn have(ctx: &Ctx, names: &[String]) -> Result<ExitCode> {
    if overview::first_time(ctx) {
        eprintln!("{}", hint(&dim("还没有盘点过，只看得到常见位置。先运行一次 codamend scan")));
    }
    let env = overview::vars();
    let mut all = true;
    for name in names {
        let list = overview::find(ctx, name, &env);
        all &= list.iter().any(|p| p.unfit.is_empty());
        if list.is_empty() {
            let near = overview::near(ctx, name);
            let near =
                if near.is_empty() { String::new() } else { format!("  名字相近的有 {}", near.join("、")) };
            say!("{}  本机没有{}", bold(name), dim(&near));
            continue;
        }
        say!("{}", bold(name));
        let row = |p: &overview::Place| {
            let version =
                if p.unfit.is_empty() { p.version.clone() } else { format!("{} {}", p.version, yellow(&p.unfit)) };
            vec![version, p.place.clone(), cyan(&hint(&p.how))]
        };
        table(2, &list.iter().take(12).map(row).collect::<Vec<_>>());
        if list.len() > 12 {
            say!("  ……还有 {} 处", list.len() - 12);
        }
    }
    Ok(if all { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

fn mirror(ctx: &mut Ctx, source: Option<&str>) -> Result<()> {
    match source {
        Some("cn") => ctx.config.mirror = install::china_mirrors().collect(),
        Some("official") => ctx.config.mirror.clear(),
        Some(other) => {
            bail!("不认识 {other}，可选 cn 或 official；自定义地址请编辑 {}", ctx.show(&ctx.layout.config()))
        }
        None => {
            if ctx.config.mirror.is_empty() {
                say!("正在使用官方源。切换国内镜像：codamend mirror cn");
            }
            ctx.config.mirror.iter().for_each(|(rt, url)| say!("{:<7} {url}", rt.id()));
            return Ok(());
        }
    }
    let _lock = ctx.begin()?;
    sys::write_file(&ctx.layout.config(), &toml::to_string(&ctx.config)?)?;
    say!("已切换到{}", if source == Some("cn") { "国内镜像" } else { "官方源" });
    Ok(())
}

/// 不带命令时显示的全貌：有什么、缺什么、占了多少地方。
fn home(ctx: &mut Ctx) -> Result<()> {
    let (_, o) = look(ctx)?;
    held(ctx, &o);
    let mut rows: Vec<[String; 3]> = Vec::new();
    let mut add = |name: &str, text: String, how: &str| {
        let again = rows.iter().rev().find(|r| !r[0].is_empty()).is_some_and(|r| r[0] == name);
        rows.push([if again { String::new() } else { name.into() }, text, how.into()]);
    };
    let shown = |rt: Runtime| {
        let (live, others) = (o.version(rt)?, o.others(rt));
        let more = if others.len() > 3 { format!(" 等 {} 个", others.len()) } else { String::new() };
        let some = others.iter().take(3).cloned().collect::<Vec<_>>().join("、");
        let some = if some.is_empty() { some } else { format!("（还有 {some}{more}）") };
        Some(format!("{} {}{some}", rt.label(), bold(&live)))
    };
    let live: Vec<String> = Runtime::ALL.into_iter().filter_map(shown).collect();
    add("本机", if live.is_empty() { "终端里没有 Node.js、Python、Java、Go".into() } else { live.join(" · ") }, "");
    let hidden = o.hidden().into_iter().map(|(name, path)| format!("{name}（{}）", ctx.show(path)));
    let hidden: Vec<String> = hidden.collect();
    if !hidden.is_empty() {
        add("本机", format!("装了但不在 PATH 里：{}", hidden.join("、")), "");
    }
    for i in Runtime::ALL.into_iter().filter_map(|rt| o.unproven(rt)) {
        let text = format!("有一份 {} {} 没有运行过，要你确认：{}", i.runtime.label(), i.version, ctx.show(&i.root));
        #[cfg(unix)]
        let how = format!("codamend adopt {}", ctx.arg(&i.root));
        #[cfg(windows)]
        let how = format!("codamend adopt {}", ctx.arg(&i.exe));
        add("本机", text, &how);
    }
    let absent = o.wanting();
    if !absent.is_empty() {
        add("本机", format!("没有 {}", absent.join("、")), "");
    }
    for (name, (count, own, waste)) in o.stores() {
        let size = if o.weighed.is_empty() { String::new() } else { format!("，{}", human(own)) };
        let extra = if waste > 100 << 20 { format!("，其中 {} 重复", human(waste)) } else { String::new() };
        add("包", format!("{name} {count} 处{size}{extra}"), "");
    }
    let lacks = o.lacks();
    for lack in lacks.iter().take(4) {
        let text = format!("{}，{} 个项目要用", bold(&lack.gap.what), lack.projects.len());
        add("缺什么", text, &command(ctx, &lack.gap, None));
    }
    if lacks.len() > 4 {
        add("缺什么", format!("还有 {} 样", lacks.len() - 4), "");
    }
    if o.bare() > 0 {
        add("缺什么", format!("{} 个项目的依赖没装齐", o.bare()), "");
    }
    if let Some(top) = o.caches.first() {
        let all: u64 = o.caches.iter().map(|c| c.size).sum();
        let text = format!("{} 可以清，最大的是 {} {}", human(all), top.name, human(top.size));
        add("缓存", text, "codamend clean");
    }
    let serious: Vec<_> = o.findings.iter().filter(|f| f.level != Level::Info).collect();
    if !serious.is_empty() {
        let (text, how) = match serious.iter().filter(|f| f.fix == Fix::Rescue).count() {
            0 => (String::new(), "codamend doctor"),
            n if n == serious.len() => ("，都可以自动修复".into(), "codamend rescue"),
            n => (format!("，{n} 个可以自动修复"), "codamend rescue"),
        };
        add("环境", format!("{} 个问题{text}", serious.len()), how);
    }
    here(ctx, &o).into_iter().for_each(|(text, how)| add("本项目", text, &how));
    let told = agents::told(ctx, &o).len();
    let names: Vec<&str> = o.tools.iter().map(|t| t.name.as_str()).collect();
    match (told, names.is_empty()) {
        (0, true) => add("给 AI", "把本机有什么告诉它".into(), "codamend agents"),
        (0, false) => add("给 AI", format!("{} 还不知道本机有什么", names.join("、")), "codamend agents --write"),
        _ => add("给 AI", format!("清单已写进 {told} 个规则文件，会自动更新"), ""),
    }
    // 右边的命令对齐，但不为了一行特别长的把别的都推远。
    let wide =
        rows.iter().filter(|r| !r[2].is_empty()).map(|r| ui::width(&r[1])).filter(|w| *w <= 60).max().unwrap_or(0);
    for [name, text, how] in rows {
        let text = if how.is_empty() { text } else { format!("{}  {}", ui::pad(&text, wide), cyan(&how)) };
        say!("{}  {text}", dim(&ui::pad(&name, 6)));
    }
    say!("\n用网页看全部、一键处理：{}", cyan("codamend open"));
    if o.attached && !ctx.on_path() {
        remind(ctx);
    }
    Ok(())
}

/// 当前目录的项目：各个运行时会用哪个版本，还缺什么。
fn here(ctx: &mut Ctx, o: &Overview) -> Vec<(String, String)> {
    let dir = cwd();
    let mut out = Vec::new();
    for rt in Runtime::ALL.into_iter().filter(|_| o.attached) {
        if project::find(rt, &dir, &ctx.home).is_none() {
            continue;
        }
        out.push(match shim::describe(ctx, rt.command(), &dir) {
            Ok((route, why)) => {
                let what = route.install.as_ref().map_or_else(|| ctx.show(&route.program), label);
                (format!("{} {what}，{why}", rt.command()), String::new())
            }
            #[cfg(unix)]
            Err(e) => (red(e.to_string().lines().next().unwrap_or_default()), "codamend install".into()),
            #[cfg(windows)]
            Err(e) => (red(e.to_string().lines().next().unwrap_or_default()), String::new()),
        });
    }
    let project = o.projects.iter().filter(|p| dir.starts_with(&p.root)).max_by_key(|p| p.root.as_os_str().len());
    // 接入之后，缺运行时的话上面已经说过了。
    let gaps = project.iter().flat_map(|p| &p.gaps).filter(|g| g.kind != Miss::Runtime || !o.attached);
    out.extend(gaps.map(|gap| (gap.text.clone(), command(ctx, gap, Some(&dir)))));
    out
}

/// 照抄就能补上缺的东西，从 `from` 出发。
pub fn command(ctx: &Ctx, gap: &Gap, from: Option<&Path>) -> String {
    let there = gap.here() && !gap.fix.is_empty() && from != Some(&gap.dir);
    if !there {
        return gap.fix.clone();
    }
    #[cfg(unix)]
    {
        format!("cd {} && {}", ctx.arg(&gap.dir), gap.fix)
    }
    #[cfg(windows)]
    {
        let dialect = ui::CommandDialect::host();
        dialect.chain(&dialect.change_dir(&gap.dir, &ctx.home), &gap.fix)
    }
}

/// clap 的定义错误只在运行时暴露，测试里先查一遍。
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_definitions_are_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn project_queries_are_read_only_and_repeatable() {
        assert!(Cli::try_parse_from(["cm", "agents", "--project", "a", "--project", "b"]).is_ok());
        for mode in ["--write", "--remove", "--global"] {
            assert!(Cli::try_parse_from(["cm", "agents", "--project", ".", mode]).is_err());
        }
        for mode in ["--write", "--remove"] {
            assert!(Cli::try_parse_from(["cm", "agents", "--global", mode]).is_err());
        }
        for mode in ["--session", "--codex-hook"] {
            assert!(Cli::try_parse_from(["cm", "agents", mode]).is_ok());
            for other in ["--write", "--remove", "--global"] {
                assert!(Cli::try_parse_from(["cm", "agents", mode, other]).is_err());
            }
            assert!(Cli::try_parse_from(["cm", "agents", mode, "--project", "."]).is_err());
        }
        assert!(Cli::try_parse_from(["cm", "agents", "--codex-hook", "--session"]).is_err());
    }

    #[test]
    fn hints_can_be_copied_before_the_program_is_on_path() {
        let commands = ["rescue", "undo"].map(str::to_owned);
        let text = "由 codamend 管理。撤销：codamend undo，重来：~/.codamend/bin/codamend rescue";
        let want = "由 codamend 管理。撤销：~/x/cm-linux undo，重来：~/.codamend/bin/codamend rescue";
        assert_eq!(rename(text, "~/x/cm-linux", &commands), want);

        let win_name = r"& 'C:\Program Files\codamend\codamend.exe'";
        let win_text = r#"由 codamend 管理。撤销：codamend undo，重来：C:\bin\codamend rescue 或 'codamend rescue' 或 "codamend undo""#;
        let win_want = r#"由 codamend 管理。撤销：& 'C:\Program Files\codamend\codamend.exe' undo，重来：C:\bin\codamend rescue 或 'codamend rescue' 或 "codamend undo""#;
        assert_eq!(rename(win_text, win_name, &commands), win_want);
    }

    #[cfg(windows)]
    #[test]
    fn windows_path_lookup_and_step2_guards_and_gap_commands_work() {
        let dir = sys::temp_dir("run");
        let bin = dir.join("Bin With Spaces");
        fs::create_dir_all(&bin).unwrap();
        let exe = bin.join("CODAMEND.EXE");
        fs::write(&exe, b"stub").unwrap();
        let found = find_self_in_path(bin.as_os_str()).unwrap();
        assert!(found.file_name().unwrap().eq_ignore_ascii_case("codamend.exe"));
        assert_eq!(ui::cmd_path(&exe, Path::new(r"C:\Users\u")), format!("& '{}'", exe.display()));
        let _ = fs::remove_dir_all(&dir);

        // 补缺可以用，接管和合并仍须在分发前拦下。
        assert!(ensure_windows_supported(None).is_ok());
        assert!(ensure_windows_supported(Some(&Cmd::Open { pin: false, no_browser: true })).is_ok());
        assert!(ensure_windows_supported(Some(&Cmd::Open { pin: true, no_browser: false })).is_ok());
        assert!(ensure_windows_supported(Some(&Cmd::Scan { paths: Vec::new(), quick: true, json: true })).is_ok());
        assert!(ensure_windows_supported(Some(&Cmd::Doctor { json: true })).is_ok());
        assert!(
            ensure_windows_supported(Some(&Cmd::Rescue {
                apply: false,
                retire: Vec::new(),
                defaults: Vec::new(),
                json: true,
            }))
            .is_ok()
        );
        use clap::Parser;
        for args in [
            &["clean"][..],
            &["clean", "--cache", r"C:\a b"],
            &["clean", "--orphan", r"C:\app"],
            &["clean", "--purge"],
            &["install", "node@20"],
            &["install", "--tool", "uv"],
            &["adopt", "python.exe"],
        ] {
            let cli = Cli::try_parse_from(["codamend"].into_iter().chain(args.iter().copied())).unwrap();
            assert!(ensure_windows_supported(cli.cmd.as_ref()).is_ok());
        }
        assert!(Cli::try_parse_from(["codamend", "install", "--tool", "unknown"]).is_err());
        assert!(Cli::try_parse_from(["codamend", "install", "node", "--tool", "uv"]).is_err());
        assert!(Cli::try_parse_from(["codamend", "clean", "--purge", "--cache", "x"]).is_err());
        for blocked in [
            Cmd::Rescue { apply: true, retire: Vec::new(), defaults: Vec::new(), json: false },
            Cmd::Uninstall { spec: "node@20.0.0".into() },
            Cmd::Use { spec: "node@20".into(), project: false },
            Cmd::Exec { with: vec!["node@20".into()], command: vec![OsString::from("node")] },
            Cmd::Clean { paths: Vec::new(), all: true, purge: false, yes: false, cache: None, orphan: None },
            Cmd::Env { fish: false },
        ] {
            let err = ensure_windows_supported(Some(&blocked)).unwrap_err().to_string();
            assert!(err.contains("Windows"), "{err}");
        }

        // 跨模块补缺命令在 Windows PowerShell 5.1 下无 `&&` 且防 `[v1]` 通配符。
        let ctx = Ctx::at(Path::new(r"C:\Users\张 三"));
        let gap = Gap {
            kind: Miss::Deps,
            what: "npm".into(),
            text: "依赖没装齐".into(),
            fix: "npm install".into(),
            dir: PathBuf::from(r"D:\work\app [v1]"),
            spare: None,
        };
        assert_eq!(command(&ctx, &gap, None), r"Set-Location -LiteralPath 'D:\work\app [v1]'; if ($?) { npm install }");
    }

    #[test]
    #[cfg(windows)]
    fn unverified_copy_requires_consent_before_download() -> Result<()> {
        let home = sys::real_path(&sys::temp_dir("run"));
        let ctx = Ctx::at(&home);
        let mut local = Install::sample(Runtime::Node, "20.15.0", &home.join("中文 O'Brien"));
        local.health = Health::Unverified;
        let mut missing = Install::sample(Runtime::Node, "20.18.0", &home.join("gone"));
        missing.health = Health::Unverified;
        fs::remove_file(&missing.exe)?;
        let mut incomplete = Install::sample(Runtime::Node, "20.16.0", &home.join("incomplete"));
        incomplete.health = Health::Ok { notes: vec!["no-npm".into()] };
        let inventory = crate::state::Inventory {
            at: "20261227-000000".into(),
            by: "test".into(),
            installs: vec![missing, local.clone(), incomplete],
            ..Default::default()
        };
        crate::state::write_json(&ctx.layout.inventory(), &inventory)?;
        let why = at_hand(&ctx, Runtime::Node, &Req::Prefix(vec![20]), true, "codamend install node@20 --fresh")
            .unwrap_err()
            .to_string();
        assert!(why.contains(&format!("codamend adopt {}", ctx.arg(&local.exe))) && why.contains("--fresh"), "{why}");
        at_hand(&ctx, Runtime::Node, &Req::Prefix(vec![21]), true, "")?;
        assert!(!ctx.layout.installs().exists() && !ctx.layout.state().exists());
        fs::remove_dir_all(home)?;
        Ok(())
    }

    #[test]
    fn specs_and_stamps() {
        assert_eq!(parse_spec("python@3.12").unwrap(), (Runtime::Python, Some(Req::Prefix(vec![3, 12]))));
        assert_eq!(parse_spec("jdk").unwrap(), (Runtime::Java, None));
        assert!(parse_spec("node@>=18").unwrap().1.is_some());
        assert!(parse_spec("ruby@3").is_err() && parse_spec("node@foo").is_err());
        assert_eq!(when("20261224-163012"), "12-24 16:30");
    }
}
