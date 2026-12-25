//! 命令行入口与输出。

use std::{
    collections::BTreeMap,
    ffi::OsString,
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
    probe, project,
    rc::Flaw,
    rescue::{self, Change, Done, Plan, Wish},
    resolve, scan, shim,
    state::{Ctx, Matching},
    sys,
    ui::{self, bold, cyan, dim, green, human, red, table, tilde, yellow},
    version::{Req, Version},
};

#[derive(Parser)]
#[command(
    name = "codamend",
    version,
    about = "盘点、收编并修复本机开发工具链（Node.js / Python / Java / Go）",
    help_template = "{about}\n\n用法：codamend [命令]\n\n{subcommands}\n\n不带命令时显示当前状态。每个命令都可以加 --help 查看详情。\n",
    disable_help_subcommand = true
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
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
    Install { specs: Vec<String> },
    /// 卸载由 codamend 下载的版本
    Uninstall { spec: String },
    /// 登记已有的安装
    Adopt {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// 找出重复、闲置的运行时和大块缓存
    Clean {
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
    /// 输出给 AI 编程代理的规则
    Agents {
        /// 写入规则文件，例如 ~/.claude/CLAUDE.md
        #[arg(long, value_name = "文件")]
        write: Option<PathBuf>,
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
    let cmd = Cli::command().subcommand_help_heading("命令");
    let cli = match cmd.try_get_matches().and_then(|m| <Cli as clap::FromArgMatches>::from_arg_matches(&m)) {
        Ok(cli) => cli,
        Err(e) => e.exit(),
    };
    match dispatch(cli.cmd) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{} {}", red("失败："), hint(&format!("{e:#}")));
            ExitCode::FAILURE
        }
    }
}

/// 提示里的命令要能直接照抄。接入之前 `codamend` 还不在 PATH 里，换成这次运行用的路径。
///
/// 升级时也一样：正在运行的是刚下载的文件，PATH 里那个还是旧版，照抄 `codamend …` 跑的就是旧程序。
fn hint(text: &str) -> String {
    static HOW: OnceLock<(Option<String>, Vec<String>)> = OnceLock::new();
    let (name, commands) = HOW.get_or_init(|| {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let found = std::env::split_paths(&path).map(|d| d.join("codamend")).find(|p| sys::is_executable(p));
        let same = |a: &Path, b: &Path| sys::file_id(a) == sys::file_id(b) || fs::read(a).ok() == fs::read(b).ok();
        let me = std::env::current_exe().ok().filter(|me| !found.is_some_and(|other| same(me, &other)));
        let name = me.map(|p| ui::arg(&p, &sys::real_path(&sys::home_dir().unwrap_or_default())));
        (name, Cli::command().get_subcommands().map(|c| c.get_name().to_owned()).collect())
    });
    match name {
        Some(name) => rename(text, name, commands),
        None => text.to_owned(),
    }
}

/// 只替换后面跟着子命令的 `codamend`。“由 codamend 管理”这类叙述，以及已经写了路径的，都不动。
fn rename(text: &str, name: &str, commands: &[String]) -> String {
    let mut parts = text.split("codamend ");
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let word = part.split(|c: char| !c.is_ascii_alphabetic()).next().unwrap_or_default();
        let bare = !out.ends_with('/') && commands.iter().any(|c| c == word);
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

fn dispatch(cmd: Option<Cmd>) -> Result<ExitCode> {
    if let Some(Cmd::DumpEnv { file, last }) = &cmd {
        probe::dump_env(file, *last)?;
        return Ok(ExitCode::SUCCESS);
    }
    // 试跑程序、启动 shell 都要写临时文件。写不了时每个程序看上去都是坏的，不如直接说清楚。
    let light =
        matches!(cmd, Some(Cmd::Undo { .. } | Cmd::History | Cmd::Ls { .. } | Cmd::Env { .. } | Cmd::Agents { .. }));
    if !light && sys::scratch().is_none() {
        bail!("没有地方写临时文件：/tmp 和 /dev/shm 都写满了或不可写。先腾出一点空间再运行");
    }
    let mut ctx = Ctx::load()?;
    // 只看不改的也会启动终端、运行 PATH 里的程序，它们会往家目录里写东西。
    if matches!(cmd, Some(Cmd::Scan { .. } | Cmd::Doctor { .. } | Cmd::Clean { .. } | Cmd::Uninstall { .. })) {
        ctx.refuse_sudo()?;
    }
    if !light {
        sys::sweep();
        install::sweep(&ctx);
    }
    if matches!(cmd, Some(Cmd::Ls { .. } | Cmd::Exec { .. } | Cmd::Uninstall { .. })) {
        // 跟不上（比如数据目录写不了）也不妨碍使用，按原来登记的来。
        let _ = shim::catch_up(&mut ctx);
    }
    match cmd {
        None => status(&mut ctx)?,
        Some(Cmd::Scan { paths, quick, json }) => scan_cmd(&ctx, paths, quick, json)?,
        Some(Cmd::Doctor { json }) => return doctor_cmd(&mut ctx, json),
        Some(Cmd::Rescue { apply, retire, defaults }) => rescue_cmd(&mut ctx, apply, retire, &defaults)?,
        Some(Cmd::Undo { id, all }) => undo_cmd(&mut ctx, id, all)?,
        Some(Cmd::History) => history(&ctx)?,
        Some(Cmd::Ls { json }) => ls(&ctx, json)?,
        Some(Cmd::Use { spec, project }) => use_cmd(&mut ctx, &spec, project)?,
        Some(Cmd::Which { command }) => which(&mut ctx, &command)?,
        Some(Cmd::Install { specs }) => install_cmd(&mut ctx, &specs)?,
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
        Some(Cmd::Clean { paths, all, purge, yes }) => clean_cmd(&mut ctx, paths, all, purge, yes)?,
        Some(Cmd::Exec { with, command }) => return exec(&ctx, &with, &command),
        Some(Cmd::Env { fish }) => {
            let file = if fish { ctx.layout.env_fish() } else { ctx.layout.env_sh() };
            print!("{}", fs::read_to_string(file).context("还没有接管环境，先运行 codamend rescue")?);
        }
        Some(Cmd::Agents { write }) => agents_cmd(&mut ctx, write)?,
        Some(Cmd::Mirror { source }) => mirror(&mut ctx, source.as_deref())?,
        Some(Cmd::DumpEnv { .. }) => unreachable!(),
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
    text.contains('/') && !text.contains('@') || Path::new(text).is_absolute()
}

/// 识别用户给出的位置里的安装，并确认可以长期使用。
fn identify(ctx: &Ctx, path: &Path) -> Result<Vec<Install>> {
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
    std::env::current_dir().unwrap_or_else(|_| "/".into())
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
    let facts = doctor::gather(ctx, &Gather { full: !quick, sizes: true, roots, ..Default::default() });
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
    for rt in Runtime::ALL {
        let list: Vec<&Install> = scan.installs.iter().filter(|i| i.runtime == rt).collect();
        if list.is_empty() {
            continue;
        }
        let total: u64 = list.iter().filter_map(|i| i.size).sum();
        say!("\n{}  {} 份，共 {}", bold(rt.label()), list.len(), human(total));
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
    let dup = clean::duplicates(ctx, &scan.installs, &clean::Used::default());
    let bytes: u64 = dup.iter().filter_map(|d| d.install.size).sum();
    say!();
    if !dup.is_empty() {
        say!("重复 {} 份，占 {}：codamend clean", dup.len(), human(bytes));
    }
    say!("{} 正在使用。诊断问题：codamend doctor", green("●"));
    Ok(())
}

fn print_json(value: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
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
    say!("\n{mark}  {}  {}", bold(&f.title), dim(f.code));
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
        say!("各个入口都没有 node、python3、java、go。需要哪个就装哪个，例如：codamend install node");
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

fn rescue_cmd(ctx: &mut Ctx, apply: bool, retire: Vec<String>, defaults: &[String]) -> Result<()> {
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

fn show_plan(ctx: &Ctx, plan: &Plan, applying: bool) {
    say!("{}", bold(if applying { "执行救援方案" } else { "救援方案（还没有改动任何东西）" }));
    say!("\n  登记 {} 份现有安装，不下载、不搬动", plan.adopt.len());
    for rt in Runtime::ALL {
        let list: Vec<String> = plan.adopt.iter().filter(|i| i.runtime == rt).map(|i| i.version.to_string()).collect();
        if !list.is_empty() {
            say!("    {:<9}{}", rt.label(), list.join(" · "));
        }
    }
    say!("\n  默认版本");
    let row = |d: &rescue::Chosen| {
        vec![d.runtime.command().into(), label(&d.install), ctx.show(&d.install.root), dim(&d.why)]
    };
    let kept = |k: &rescue::Python| {
        vec!["python".into(), k.version.to_string(), ctx.show(&k.path), dim("与 python3 不同，保持不动")]
    };
    table(4, &plan.defaults.iter().map(row).chain(plan.python.iter().map(kept)).collect::<Vec<_>>());
    for (d, twin) in plan.defaults.iter().filter_map(|d| Some((d, d.twin.as_ref()?))) {
        let how = format!("codamend rescue --default {}", ctx.arg(twin));
        say!("      {}", dim(&hint(&format!("{} 不止一份，要用 {} 那份：{how}", d.install.spec(), ctx.show(twin)))));
    }
    show_changes(plan);
    for l in &plan.left {
        say!("\n  {} 不接管，照旧用 {}  {}", l.runtime.command(), l.version, dim(&ctx.show(&l.path)));
        say!("    {}。{}", l.why, l.how);
    }
    for (label, env) in &plan.inside {
        say!("\n  {label} 一打开就激活了 {}，里面的 python 照旧归它", ctx.show(env));
    }
    if !plan.blind.is_empty() {
        let text = format!("看不到 {} 用的是哪个版本，原因见 codamend doctor。", plan.blind.join("、"));
        say!("\n  {}执行后那里也会变成上面的版本", yellow(&text));
    }
    if !plan.edits.is_empty() {
        say!("\n  启动脚本");
    }
    for e in &plan.edits {
        let state = if e.created { "（新建）" } else { "" };
        say!("    {}{state}", bold(&ctx.show(&e.path)));
        for i in &e.issues {
            say!("      {} 第 {} 行  {}", yellow("停用"), i.line + 1, i.text);
            say!("             {}", dim(&i.detail));
            if let (Flaw::Clobber, Some(new)) = (i.flaw, &i.replace) {
                say!("      {}         {new}", green("改为"));
            }
        }
        say!("      {} 加载 {}", green("接入"), ctx.show(&ctx.layout.env_sh()));
        if e.opaque {
            say!("             {}", dim("这个文件的结构无法可靠识别，其余内容一行不动"));
        }
    }
    if !plan.venvs.is_empty() {
        say!("\n  失效的虚拟环境（已装的包都还在，只是重新接上解释器）");
        let rows: Vec<_> =
            plan.venvs.iter().map(|(v, i)| vec![ctx.show(&v.root), format!("接回 Python {}", i.version)]).collect();
        table(4, &rows);
    }
    if !plan.links.is_empty() {
        say!("\n  命令链接");
        for step in &plan.links {
            if let Step::Link { path, before, after, .. } = step {
                let old = before.as_deref().map(|p| p.display().to_string()).unwrap_or_default();
                match after {
                    None => {
                        say!("    {} {}  {}", yellow("删除"), ctx.show(path), dim(&format!("→ {old}（已不存在）")))
                    }
                    Some(new) => say!("    {} {}  {old} → {}", green("改回"), path.display(), new.display()),
                }
            }
        }
    }
    if !plan.follows.is_empty() {
        say!("\n  以后进入这些项目会自动换版本，按它们自己的声明");
        let row = |(file, i): &(PathBuf, Install)| vec![ctx.show(file), i.runtime.command().into(), label(i)];
        table(4, &plan.follows.iter().take(8).map(row).collect::<Vec<_>>());
        if plan.follows.len() > 8 {
            say!("    ……还有 {} 个", plan.follows.len() - 8);
        }
    }
    if !plan.unknown.is_empty() {
        say!("\n  没有登记（不在 PATH 里，来源不明，没有运行过）。确认可信后：codamend adopt <目录>");
        let rows: Vec<_> = plan.unknown.iter().map(|i| vec![i.spec(), ctx.show(&i.root)]).collect();
        table(4, &rows);
    }
    if plan.is_noop() {
        say!("\n  {}", green("启动脚本、虚拟环境和命令链接都不需要改动"));
    }
}

fn show_changes(plan: &Plan) {
    if plan.changes.is_empty() {
        say!("\n  各个入口现有的版本都不变");
        return;
    }
    say!("\n  会变的版本");
    let place = |c: &Change| if c.scenes.is_empty() { "所有入口".into() } else { c.scenes.join("、") };
    let row = |c: &Change| vec![c.what.to_owned(), yellow(&format!("{} → {}", c.from, c.to)), place(c)];
    table(4, &plan.changes.iter().map(row).collect::<Vec<_>>());
    let mut olds: Vec<&Version> = plan.changes.iter().filter(|c| c.what == "JAVA_HOME").map(|c| &c.from).collect();
    olds.sort();
    olds.dedup();
    for old in olds {
        // 只有登记得了的才能指定成默认，否则照着做只会报错。
        let same = |i: &&Install| i.runtime == Runtime::Java && i.version == *old;
        let how = match plan.adopt.iter().find(same) {
            Some(i) => format!("想都用 {old}：codamend rescue --default {}", i.spec()),
            None => format!("{old} 那份不在固定的位置，没法登记。想都用它，先挪好再运行 codamend adopt <目录>"),
        };
        say!("      {}", dim(&hint(&format!("Maven、Gradle 跟着 JAVA_HOME 走。{how}"))));
    }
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
    let again = format!("重新接管：{} rescue", ctx.arg(&ctx.layout.program()));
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
            let why = match s {
                Step::Write { why, .. } | Step::Link { why, .. } | Step::Move { why, .. } => why,
            };
            say!("  {}  {}", ctx.show(s.path()), dim(why));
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
    if json {
        let list: Vec<_> = ctx
            .state
            .installs
            .iter()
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
    let rows: Vec<Vec<String>> = ctx
        .state
        .installs
        .iter()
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
    say!("\n{} 默认版本。切换：codamend use node@<版本>", green("●"));
    Ok(())
}

fn use_cmd(ctx: &mut Ctx, spec: &str, in_project: bool) -> Result<()> {
    if is_place(spec) {
        anyhow::ensure!(!in_project, "声明文件里只能写版本，例如 codamend use node@20 --project");
        let _lock = ctx.begin()?;
        let found = identify(ctx, Path::new(spec))?;
        ctx.adopt(found.iter().cloned());
        return found.iter().try_for_each(|install| choose(ctx, install));
    }
    let (rt, req) = parse_spec(spec)?;
    anyhow::ensure!(req.is_some() || !in_project, "请写明版本，例如 {}@20", rt.id());
    let _lock = ctx.begin()?;
    // 刚用 nvm、uv 等装好的可能还没登记。
    ctx.adopt(scan::known(ctx, rt));
    // 明确点名时不沿用默认版本，取符合要求的最高版本；没写版本就取功能完整的最高版本。
    let hit = match &req {
        Some(req) => resolve::highest(ctx, rt, req, true),
        None => install::present(ctx, rt, &Req::Any, true),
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
        Some(old) if old.version != install.version => say!("{name} 默认版本：{} → {new}", old.version),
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

fn install_cmd(ctx: &mut Ctx, specs: &[String]) -> Result<()> {
    let mut wanted = Vec::new();
    for s in specs {
        let (rt, req) = parse_spec(s)?;
        wanted.push((rt, req.unwrap_or_else(|| install::default_req(rt)), true));
    }
    if specs.is_empty() {
        let dir = cwd();
        let mut any = false;
        let strict = ctx.config.matching == Matching::Exact;
        for rt in Runtime::ALL {
            let Some(pin) = project::find(rt, &dir, &ctx.home) else { continue };
            any = true;
            match resolve::best(ctx, rt, &pin.req) {
                Some(i) => say!("{} 需要 {}，已有 {}", rt.id(), pin.raw, i.version),
                None => wanted.push((rt, pin.req, strict)),
            }
        }
        if !any {
            bail!("当前目录没有声明版本。直接指定：codamend install node@20");
        }
    }
    for (rt, req, strict) in wanted {
        let (i, new) = install::ensure(ctx, rt, &req, strict)?;
        let how = if new { "已就绪" } else { "本机已有，不重复下载" };
        say!("{} {} {how}  {}", rt.label(), bold(&label(&i)), ctx.show(&i.root));
        if !ctx.state.defaults.contains_key(&rt) {
            say!("  {} 现在用的是别处的一份，没有换。要换成它：codamend use {}", rt.command(), i.spec());
        }
    }
    remind(ctx);
    Ok(())
}

fn adopt(ctx: &mut Ctx, paths: &[PathBuf]) -> Result<()> {
    let _lock = ctx.begin()?;
    let mut good = Vec::new();
    for path in paths {
        good.extend(identify(ctx, path)?);
    }
    for i in &good {
        say!("已登记 {}  {}", bold(&i.spec()), ctx.show(&i.root));
    }
    ctx.adopt(good);
    ctx.save()?;
    shim::refresh(ctx)
}

fn clean_cmd(ctx: &mut Ctx, paths: Vec<PathBuf>, all: bool, purge: bool, yes: bool) -> Result<()> {
    if purge {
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
        let _lock = ctx.begin()?;
        let journal = Journal::open(ctx.layout.journal());
        for (p, _) in &list {
            // 先从记录里去掉：删到一半被打断，以后撤销也不会把残缺的副本搬回原位。
            journal.forget(p)?;
            install::remove(ctx, p)?;
        }
        say!("已释放 {total}");
        return Ok(());
    }
    // 说“没人用”不能凭以前的结果：上次扫描之后新建的虚拟环境、新写的脚本都不在里面。
    eprintln!("{}", dim("正在全盘扫描……"));
    let facts = doctor::gather(ctx, &Gather { full: true, sizes: true, ..Default::default() });
    ctx.sync()?;
    let used = clean::Used::gather(ctx, &facts);
    let list = clean::duplicates(ctx, &facts.scan.installs, &used);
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
    let caches = clean::caches(ctx, &used);
    if !caches.is_empty() {
        say!("\n{}", bold("大块缓存"));
        let rows: Vec<Vec<String>> = caches
            .into_iter()
            .map(|(d, name, cmd, size)| vec![human(size), name.into(), ctx.show(&d), cyan(&cmd)])
            .collect();
        table(2, &rows);
    }
    Ok(())
}

fn exec(ctx: &Ctx, with: &[String], command: &[OsString]) -> Result<ExitCode> {
    let mut cmd = Command::new(&command[0]);
    cmd.args(&command[1..]);
    let mut java = None;
    for text in with {
        let (rt, req) = parse_spec(text)?;
        let raw = text.split_once('@').map(|(_, v)| v).filter(|_| req.is_some());
        let raw = raw.with_context(|| format!("请写明版本，例如 {}@20", rt.id()))?;
        // 先确认本机有，别等到子进程里才报错。
        let found = req.and_then(|r| resolve::pick(ctx, rt, &r, true).cloned());
        let found = found.with_context(|| format!("本机没有 {text}，先安装：codamend install {text}"))?;
        cmd.env(resolve::override_var(rt), raw);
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
    cmd.env("PATH", std::env::join_paths(std::iter::once(front).chain(rest))?);
    Err(sys::replace_process(&mut cmd)).with_context(|| format!("无法运行 {}", command[0].display()))
}

fn agents_cmd(ctx: &mut Ctx, write: Option<PathBuf>) -> Result<()> {
    let Some(file) = write else {
        print!("{}", agents::rules());
        return Ok(());
    };
    let path = if file.is_absolute() { file } else { cwd().join(file) };
    let before = match fs::read_to_string(&path) {
        Ok(t) => Some(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("无法读取 {}", path.display())),
    };
    let after = agents::merge(before.as_deref().unwrap_or_default());
    if before.as_ref() == Some(&after) {
        say!("{} 已是最新", ctx.show(&path));
        return Ok(());
    }
    let _lock = ctx.begin()?;
    let step = Step::Write { path: path.clone(), before, after, why: "写入 AI 代理规则".into() };
    Journal::open(ctx.layout.journal()).apply("AI 代理规则", vec![step])?;
    say!("已写入 {}，撤销：codamend undo", ctx.show(&path));
    Ok(())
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

fn status(ctx: &mut Ctx) -> Result<()> {
    if !doctor::attached(ctx) {
        say!("codamend {}：还没有接管环境\n", env!("CARGO_PKG_VERSION"));
        say!("  codamend scan      盘点本机所有工具链");
        say!("  codamend doctor    诊断环境问题");
        say!("  codamend rescue    查看修复方案");
        return Ok(());
    }
    let dir = cwd();
    say!("{}  {}", bold("当前目录"), tilde(&dir, &ctx.home));
    let mut rows = Vec::new();
    for rt in Runtime::ALL {
        if ctx.installs_of(rt).next().is_none() && project::find(rt, &dir, &ctx.home).is_none() {
            continue;
        }
        rows.push(match shim::describe(ctx, rt.command(), &dir) {
            Ok((route, why)) => {
                let what = route.install.as_ref().map_or_else(|| ctx.show(&route.program), label);
                vec![rt.command().into(), what, dim(&why)]
            }
            Err(e) => {
                let first = e.to_string().lines().next().unwrap_or_default().to_owned();
                vec![rt.command().into(), red("缺失"), first]
            }
        });
    }
    table(2, &rows);
    remind(ctx);
    Ok(())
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
    fn hints_can_be_copied_before_the_program_is_on_path() {
        let commands = ["rescue", "undo"].map(str::to_owned);
        let text = "由 codamend 管理。撤销：codamend undo，重来：~/.codamend/bin/codamend rescue";
        let want = "由 codamend 管理。撤销：~/x/cm-linux undo，重来：~/.codamend/bin/codamend rescue";
        assert_eq!(rename(text, "~/x/cm-linux", &commands), want);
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
