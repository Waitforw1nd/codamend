//! 命令行入口与输出。

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    path::PathBuf,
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
    model::{Health, Install, Runtime},
    probe, project,
    rc::Flaw,
    rescue::{self, Done, Plan},
    resolve, scan, shim,
    state::{Ctx, Matching},
    sys,
    ui::{bold, cyan, dim, green, human, red, table, tilde, yellow},
    version::Req,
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
        /// 指定默认版本，例如 --default node@20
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
    /// 切换默认版本，例如 codamend use node@20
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
    DumpEnv { file: PathBuf },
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
fn hint(text: &str) -> String {
    static HOW: OnceLock<(Option<String>, Vec<String>)> = OnceLock::new();
    let (name, commands) = HOW.get_or_init(|| {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let found = std::env::split_paths(&path).any(|d| sys::is_executable(&d.join("codamend")));
        let me = std::env::current_exe().ok().filter(|_| !found);
        let name = me.map(|p| tilde(&p, &sys::home_dir().unwrap_or_default()));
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
    if let Some(Cmd::DumpEnv { file }) = &cmd {
        probe::dump_env(file)?;
        return Ok(ExitCode::SUCCESS);
    }
    let mut ctx = Ctx::load()?;
    match cmd {
        None => status(&mut ctx)?,
        Some(Cmd::Scan { paths, quick, json }) => scan_cmd(&ctx, paths, quick, json)?,
        Some(Cmd::Doctor { json }) => return doctor_cmd(&ctx, json),
        Some(Cmd::Rescue { apply, retire, defaults }) => rescue_cmd(&mut ctx, apply, retire, &defaults)?,
        Some(Cmd::Undo { id, all }) => undo_cmd(&mut ctx, id, all)?,
        Some(Cmd::History) => history(&ctx)?,
        Some(Cmd::Ls { json }) => ls(&ctx, json)?,
        Some(Cmd::Use { spec, project }) => use_cmd(&mut ctx, &spec, project)?,
        Some(Cmd::Which { command }) => which(&mut ctx, &command)?,
        Some(Cmd::Install { specs }) => install_cmd(&mut ctx, &specs)?,
        Some(Cmd::Uninstall { spec }) => {
            let (rt, req) = parse_spec(&spec)?;
            let gone = install::uninstall(&mut ctx, rt, &req.context("请写明版本，例如 node@20.11.0")?)?;
            say!("已卸载 {}", gone.spec());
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
    let (name, raw) = text.split_once('@').map_or((text, None), |(n, v)| (n, Some(v)));
    let rt = Runtime::parse(name).with_context(|| format!("不认识 {name}，可选：node、python、java、go"))?;
    let req = raw
        .map(|v| {
            let range = v.starts_with(['>', '<', '^', '~']);
            let req = if range { Req::parse_npm(rt, v) } else { Req::parse(rt, v) };
            req.with_context(|| format!("看不懂版本 {v}，写法示例：{name}@20、python@3.12、java@17"))
        })
        .transpose()?;
    Ok((rt, req))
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
    let dup = clean::duplicates(ctx, &scan.installs);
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

fn doctor_cmd(ctx: &Ctx, json: bool) -> Result<ExitCode> {
    let facts = gather(ctx, Vec::new());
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
            if let Fix::Command(c) = &mut f.fix {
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
    let mut picks = Vec::new();
    for text in defaults {
        let (rt, req) = parse_spec(text)?;
        picks.push((rt, req.with_context(|| format!("请写明版本，例如 {}@20", rt.id()))?));
    }
    ctx.refuse_sudo()?;
    let facts = gather(ctx, retire.clone());
    let before = doctor::diagnose(ctx, &facts);
    let plan = rescue::plan(ctx, &facts, &rescue::Options { defaults: picks })?;
    show_plan(ctx, &plan, apply);
    if !apply {
        say!("\n执行：{}    随时可退：{}", bold("codamend rescue --apply"), bold("codamend undo"));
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
    let rows: Vec<Vec<String>> = plan
        .defaults
        .iter()
        .map(|d| vec![d.runtime.command().into(), label(&d.install), ctx.show(&d.install.root), dim(d.why)])
        .chain(plan.python.iter().map(|(path, version)| {
            vec!["python".into(), version.to_string(), ctx.show(path), dim("与 python3 不同，保持不动")]
        }))
        .collect();
    table(4, &rows);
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
    say!("  打开终端  {} 毫秒  →  {} 毫秒", time(before), time(after));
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
        true => format!("source {}", ctx.show(&ctx.layout.env_fish())),
        false => format!(". {}", ctx.show(&ctx.layout.env_sh())),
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
    say!("重新接管：{} rescue    彻底移除：删除 {}", ctx.show(&ctx.layout.program()), ctx.show(&ctx.layout.root));
    Ok(())
}

fn history(ctx: &Ctx) -> Result<()> {
    let list = Journal::open(ctx.layout.journal())?.list()?;
    if list.is_empty() {
        say!("还没有改动过环境");
    }
    for r in list {
        let state = match r.status {
            Status::Done => green("生效中"),
            Status::Undone => dim("已撤销"),
            Status::Applying => red("中途退出，请撤销"),
        };
        say!("{}  {}  {state}", bold(&r.id), r.title);
        for s in &r.steps {
            let why = match s {
                Step::Write { why, .. } | Step::Link { why, .. } | Step::Move { why, .. } => why,
            };
            say!("  {}  {}", ctx.show(s.path()), dim(why));
        }
    }
    Ok(())
}

fn ls(ctx: &Ctx, json: bool) -> Result<()> {
    if json {
        let list: Vec<_> = ctx
            .state
            .installs
            .iter()
            .map(|i| {
                let default = ctx.state.defaults.get(&i.runtime) == Some(&i.exe);
                serde_json::json!({
                    "runtime": i.runtime, "version": i.version, "default": default,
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
            let default = ctx.state.defaults.get(&i.runtime) == Some(&i.exe);
            vec![
                if default { green("●") } else { " ".into() },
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
    let (rt, req) = parse_spec(spec)?;
    anyhow::ensure!(req.is_some() || !in_project, "请写明版本，例如 {}@20", rt.id());
    let _lock = ctx.begin()?;
    // 刚用 nvm、uv 等装好的可能还没登记。
    ctx.adopt(scan::known(ctx, rt));
    // 明确点名时不沿用默认版本，取符合要求的最高版本；没写版本就取功能完整的最高版本。
    let hit = match &req {
        Some(req) => ctx
            .installs_of(rt)
            .filter(|i| i.eligible() && req.matches(rt, &i.version, true))
            .max_by(|a, b| a.version.cmp(&b.version)),
        None => install::present(ctx, rt, &Req::Any, true),
    };
    let hit = hit.cloned();
    let install = hit.with_context(|| format!("本机没有 {spec}，先安装：codamend install {spec}"))?;
    if in_project {
        let name = match rt {
            Runtime::Node => ".nvmrc",
            Runtime::Python => ".python-version",
            Runtime::Java => ".java-version",
            Runtime::Go => ".go-version",
        };
        let raw = spec.split_once('@').map_or("", |(_, v)| v);
        let old = fs::read_to_string(name).ok();
        fs::write(name, format!("{raw}\n")).with_context(|| format!("无法写入 {name}"))?;
        let was = old.map(|o| format!("（原来是 {}）", o.trim())).unwrap_or_default();
        say!("已写入 {name}：{raw}{was}，当前会用 {}", install.version);
        return Ok(());
    }
    let old = ctx.default_of(rt).map(|i| i.version.to_string());
    ctx.state.defaults.insert(rt, install.exe.clone());
    ctx.save()?;
    shim::refresh(ctx)?;
    let from = old.map(|o| format!("{o} → ")).unwrap_or_default();
    say!("{} 默认版本：{from}{}", rt.label(), bold(&install.version.to_string()));
    if !on_path(ctx) {
        say!("{}", yellow("当前终端还没有接入 codamend，先运行 codamend rescue"));
    }
    Ok(())
}

fn on_path(ctx: &Ctx) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d == ctx.layout.shims()))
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
    if !on_path(ctx) {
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
            let Some(pin) = project::find(rt, &dir) else { continue };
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
    }
    if !on_path(ctx) {
        say!("{}", yellow("当前终端还没有接入，运行 codamend rescue --apply 之后重开终端"));
    }
    Ok(())
}

fn adopt(ctx: &mut Ctx, paths: &[PathBuf]) -> Result<()> {
    let _lock = ctx.begin()?;
    let mut good = Vec::new();
    for path in paths {
        let real = fs::canonicalize(path).with_context(|| format!("无法访问 {}", path.display()))?;
        let found: Vec<Install> = scan::identify_path(ctx, &real).into_iter().filter(|i| i.health.usable()).collect();
        if found.is_empty() {
            bail!("{} 里没有找到能运行的 Node.js、Python、Java 或 Go", real.display());
        }
        if let Some(i) = found.iter().find(|i| !i.owner.adoptable()) {
            bail!("{} 属于{}，随时可能消失，不适合登记为长期来源", ctx.show(&i.root), i.owner.name);
        }
        good.extend(found);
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
        let journal = Journal::open(ctx.layout.journal())?;
        for (p, _) in &list {
            fs::remove_dir_all(p).with_context(|| format!("无法删除 {}", p.display()))?;
            journal.forget(p)?;
        }
        say!("已释放 {total}");
        return Ok(());
    }
    let full = ctx.inventory().at.is_empty();
    let facts = doctor::gather(ctx, &Gather { full, sizes: true, ..Default::default() });
    let list = clean::duplicates(ctx, &facts.scan.installs);
    if all || !paths.is_empty() {
        let record = clean::merge(ctx, &list, &paths)?;
        for s in &record.steps {
            if let Step::Link { path, after: Some(to), .. } = s {
                say!("已合并 {} → {}", ctx.show(path), ctx.show(to));
            }
        }
        say!("副本在隔离区，确认没问题后释放空间：codamend clean --purge    反悔：codamend undo");
        return Ok(());
    }
    if list.is_empty() {
        say!("没有重复的运行时");
    } else {
        say!("{}", bold("重复的运行时"));
        for d in &list {
            let size = d.install.size.map(human).unwrap_or_default();
            say!("\n  {}  {}  {size}", d.install.spec(), ctx.show(&d.install.root));
            say!("    与 {} 相同", ctx.show(&d.keep.root));
            match &d.action {
                clean::Action::Merge => {
                    say!("    可合并，原位留链接：{}", cyan(&format!("codamend clean {}", ctx.show(&d.install.root))));
                }
                clean::Action::Owner(cmd) => say!("    由 {} 管理：{}", d.install.owner.name, cyan(cmd)),
                clean::Action::Keep(why) => say!("    保留：{why}"),
            }
        }
    }
    let idle = clean::idle(ctx, &facts);
    if !idle.is_empty() {
        say!("\n{}", bold("没有发现谁在用的版本"));
        let command = |i: &Install| cyan(i.owner.remove.as_deref().unwrap_or_default());
        let row = |i: &&Install| {
            let inside: Vec<String> = clean::packages(i).into_iter().collect();
            let note = if inside.is_empty() {
                String::new()
            } else {
                yellow(&format!("  会一并删掉：{}", inside.join("、")))
            };
            let size = i.size.map(human).unwrap_or_default();
            vec![size, i.spec(), ctx.show(&i.root), format!("{}{note}", command(i))]
        };
        table(2, &idle.iter().map(row).collect::<Vec<_>>());
    }
    let caches = clean::caches(ctx);
    if !caches.is_empty() {
        say!("\n{}", bold("大块缓存"));
        let rows: Vec<Vec<String>> = caches
            .into_iter()
            .map(|(d, name, cmd, size)| vec![human(size), name.into(), ctx.show(&d), cyan(cmd)])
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
    let dirs =
        std::iter::once(ctx.layout.shims()).chain(std::env::split_paths(&path).filter(|d| *d != ctx.layout.shims()));
    cmd.env("PATH", std::env::join_paths(dirs)?);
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
    Journal::open(ctx.layout.journal())?.apply("AI 代理规则", vec![step])?;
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
    if ctx.state.defaults.is_empty() {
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
        if ctx.installs_of(rt).next().is_none() && project::find(rt, &dir).is_none() {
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
    if !on_path(ctx) {
        say!("\n{}", yellow("当前终端没有接入：重开终端，或运行 codamend rescue 查看方案"));
    }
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
