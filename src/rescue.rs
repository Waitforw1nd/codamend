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
};

use anyhow::{Context, Result, anyhow, bail};

use crate::{
    doctor::{self, Facts, Gather, Hit},
    journal::{Journal, Outcome, Record, Status, Step},
    model::{Health, Install, Runtime},
    probe::{Scene, ShellKind},
    project,
    rc::{self, Issue},
    scan, shim,
    state::Ctx,
    sys,
    table::{self, Table},
    venv::Venv,
    version::{Req, Version},
};

#[derive(Default)]
pub struct Options {
    pub defaults: Vec<(Runtime, Req)>,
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
    pub why: &'static str,
}

pub struct Plan {
    pub adopt: Vec<Install>,
    pub defaults: Vec<Chosen>,
    pub edits: Vec<Edit>,
    pub venvs: Vec<(Venv, Install)>,
    pub links: Vec<Step>,
    /// 用户自己解压、但没放进 PATH 的安装。没运行过，要由用户确认来源。
    pub unknown: Vec<Install>,
    /// 首次接管后，会按自己的声明换用非默认版本的项目：(声明文件, 将用的安装)。
    pub follows: Vec<(PathBuf, Install)>,
    /// 与 `python3` 不是同一个版本的 `python`：(路径, 版本)。没有项目声明时照旧用它。
    pub python: Option<(PathBuf, Version)>,
}

impl Plan {
    /// 除登记外是否还有要改的东西。
    pub fn is_noop(&self) -> bool {
        self.edits.is_empty() && self.venvs.is_empty() && self.links.is_empty()
    }
}

pub fn plan(ctx: &Ctx, facts: &Facts, opts: &Options) -> Result<Plan> {
    let adopt: Vec<Install> = facts.scan.installs.iter().filter(|i| i.eligible()).cloned().collect();
    let mut defaults = Vec::new();
    for rt in Runtime::ALL {
        if let Some((install, why)) = choose_default(ctx, facts, rt, opts)? {
            defaults.push(Chosen { runtime: rt, install, why });
        }
    }
    if defaults.is_empty() {
        bail!("本机没有找到能用的 Node.js、Python、Java 或 Go。先装一个：codamend install node");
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
        let fish = file.shell == ShellKind::Fish;
        let env_file = if fish { ctx.layout.env_fish() } else { ctx.layout.env_sh() };
        let shown = match env_file.strip_prefix(&ctx.home) {
            Ok(rest) => format!("$HOME/{}", rest.display()),
            Err(_) => env_file.display().to_string(),
        };
        let block = rc::block(&shown, fish);
        let mut issues = analysis.issues.clone();
        let mut after = rc::edit(file, &issues, &block);
        // 兜底：万一逐行判断没看出的语法被改坏，退回只加接入块。
        if !file.broken && !rc::syntax_ok(file.shell, &after) {
            issues.clear();
            after = rc::edit(file, &issues, &block);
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
                    after,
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
    let follows = if facts.attached { Vec::new() } else { follows(facts, &adopt, &defaults) };
    let python = split_python(ctx, facts, &defaults);
    Ok(Plan { adopt, defaults, edits, venvs, links, unknown, follows, python })
}

/// 老系统的 `python` 是 Python 2，很多脚本靠它运行，不能跟着 `python3` 一起换掉。
fn split_python(ctx: &Ctx, facts: &Facts, defaults: &[Chosen]) -> Option<(PathBuf, Version)> {
    let foreign = |t: &Table| t.get("python").filter(|p| !ctx.layout.owns(p)).cloned();
    let (probe, table, path) =
        facts.probes.ok.iter().zip(&facts.tables).find_map(|(p, t)| Some((p, t, foreign(t)?)))?;
    let version = |p: &Path| scan::version_of(Runtime::Python, p, Some(&probe.env));
    let python = version(&path)?;
    // 与同一个入口里的 python3 比：用户另外指定默认版本时，原本一致的两条命令要一起换。
    let peer = match table.get("python3") {
        Some(p) => version(p),
        None => defaults.iter().find(|d| d.runtime == Runtime::Python).map(|d| d.install.version.clone()),
    };
    (peer.is_some_and(|v| v != python)).then_some((path, python))
}

/// 版本跟着项目走也是行为变化，要在方案里提前说明，不能等用户自己发现。
fn follows(facts: &Facts, adopt: &[Install], defaults: &[Chosen]) -> Vec<(PathBuf, Install)> {
    let default = |rt| defaults.iter().find(|d| d.runtime == rt).map(|d| &d.install);
    let pick = |rt: Runtime, req: &Req| {
        let fits = |i: &&Install| i.runtime == rt && req.matches(rt, &i.version, false);
        default(rt).filter(fits).or_else(|| adopt.iter().filter(fits).max_by(|a, b| a.version.cmp(&b.version)))
    };
    let pins = facts.scan.projects.iter().flat_map(|dir| project::pins(dir));
    pins.filter_map(|(rt, pin)| {
        let hit = pick(rt, &pin.req).or_else(|| pick(rt, pin.fallback.as_ref()?))?;
        (Some(&hit.exe) != default(rt).map(|d| &d.exe)).then(|| (pin.file, hit.clone()))
    })
    .collect()
}

/// 救援不等于升级：只要现在的版本能用，就保持不变。
fn choose_default(ctx: &Ctx, facts: &Facts, rt: Runtime, opts: &Options) -> Result<Option<(Install, &'static str)>> {
    let usable: Vec<&Install> = facts.scan.installs.iter().filter(|i| i.runtime == rt && i.eligible()).collect();
    let newest = |list: &[&Install]| list.iter().max_by(|a, b| a.version.cmp(&b.version)).map(|i| (*i).clone());
    if let Some((_, req)) = opts.defaults.iter().find(|(r, _)| *r == rt) {
        let fit: Vec<_> = usable.iter().filter(|i| req.matches(rt, &i.version, true)).copied().collect();
        let install = newest(&fit).ok_or_else(|| anyhow!("本机没有符合要求的 {}", rt.label()))?;
        return Ok(Some((install, "由你指定")));
    }
    let by_exe = |exe: &Path| usable.iter().find(|i| i.exe == exe).map(|i| (*i).clone());
    if let Some(i) = ctx.state.defaults.get(&rt).and_then(|exe| by_exe(exe)) {
        return Ok(Some((i, "沿用已设的默认版本")));
    }
    // 登录终端优先，其次是其他入口。
    let hits: Vec<_> = facts.hits.iter().filter_map(|h| h.get(&rt)).collect();
    if let Some(i) = hits.iter().find_map(|h| by_exe(h.exe.as_deref()?)) {
        return Ok(Some((i, "就是你现在用的，版本不变")));
    }
    if let Some(found) = settings(ctx, facts, rt, &usable) {
        return Ok(Some(found));
    }
    // 正在用的那份坏了时，它自己没有版本，看盘点时识别出的。
    let seen = |h: &&Hit| {
        let found = || facts.scan.installs.iter().find(|i| Some(&i.exe) == h.exe.as_ref());
        h.version.as_ref().or_else(|| found().map(|i| &i.version)).map(|v| v.line(rt))
    };
    if let Some(line) = hits.iter().find_map(seen) {
        let same: Vec<_> = usable.iter().filter(|i| i.version.line(rt) == line).copied().collect();
        if let Some(i) = newest(&same) {
            return Ok(Some((i, "与你现在用的同属一个大版本")));
        }
    }
    let rank = |i: &&&Install| {
        let jdk = !i.flavor.as_deref().is_some_and(|f| f.contains("JRE"));
        (jdk, !i.lacks("no-ssl"), i.version.is_lts(rt), i.version.clone())
    };
    let best = usable.iter().max_by(|a, b| rank(a).partial_cmp(&rank(b)).unwrap_or(std::cmp::Ordering::Equal));
    Ok(best.map(|i| ((*i).clone(), "终端里现在没有可用的，取本机最合适的一份")))
}

/// 命令没有出现在 PATH 里，但旧工具的设置写明了用户选的是哪个。
///
/// PATH 被后面的语句冲掉、nvm 写成懒加载函数时都会这样。
fn settings(ctx: &Ctx, facts: &Facts, rt: Runtime, usable: &[&Install]) -> Option<(Install, &'static str)> {
    let env = &facts.main().env;
    let var =
        |name: &str, or: &str| env.get(name).filter(|v| !v.is_empty()).map_or_else(|| ctx.home.join(or), PathBuf::from);
    let nvm = var("NVM_DIR", ".nvm");
    let places: Vec<(PathBuf, &'static str)> = match rt {
        Runtime::Node => vec![
            (var("NVM_BIN", ".nvm/current/bin").join("node"), "nvm 当前选的版本"),
            (var("FNM_DIR", ".local/share/fnm").join("aliases/default/bin/node"), "fnm 的默认版本"),
        ],
        Runtime::Java => vec![
            (var("JAVA_HOME", ".sdkman/candidates/java/current").join("bin/java"), "取自 JAVA_HOME"),
            (ctx.home.join(".sdkman/candidates/java/current/bin/java"), "SDKMAN 的默认版本"),
        ],
        Runtime::Python => {
            let root = var("PYENV_ROOT", ".pyenv");
            let global = fs::read_to_string(root.join("version")).unwrap_or_default();
            let name = global.lines().next().unwrap_or("system").trim().to_owned();
            vec![(root.join("versions").join(name).join("bin/python3"), "pyenv 的全局版本")]
        }
        Runtime::Go => Vec::new(),
    };
    let exact = places.into_iter().find_map(|(path, why)| {
        let exe = fs::canonicalize(path).ok()?;
        Some(((*usable.iter().find(|i| i.exe == exe)?).clone(), why))
    });
    // nvm 的默认别名可能写成 20 或 lts/*，在它自己装的版本里挑。
    exact.or_else(|| {
        let alias = fs::read_to_string(nvm.join("alias/default")).ok().filter(|_| rt == Runtime::Node)?;
        let req = Req::parse(rt, alias.trim())?;
        let dir = fs::canonicalize(nvm.join("versions/node")).ok()?;
        let mine = usable.iter().filter(|i| i.root.starts_with(&dir) && req.matches(rt, &i.version, false));
        Some(((*mine.max_by(|a, b| a.version.cmp(&b.version))?).clone(), "nvm 的默认版本"))
    })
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
    let _lock = ctx.begin()?;
    let old = ctx.state.clone();
    let ready = prepare(ctx, facts, &plan).context("救援中止，环境没有被改动");
    ready.and_then(|()| carry_out(ctx, facts, plan)).map_err(|e| {
        // 登记表和垫片也要退回去，否则换过的默认版本会留下来。
        ctx.state = old;
        match ctx.save().and_then(|()| shim::refresh(ctx)) {
            Ok(()) => e,
            Err(more) => e.context(format!("登记表和垫片没能还原（{more:#}）")),
        }
    })
}

/// 先在自己的目录里把一切备好并试跑，这一步不影响现有环境。
fn prepare(ctx: &mut Ctx, facts: &Facts, plan: &Plan) -> Result<()> {
    ctx.adopt(plan.adopt.iter().cloned());
    // 再次救援时 `python` 已经是垫片，看不出原来的样子，沿用上次的结论。
    if !facts.tables.iter().filter_map(|t| t.get("python")).all(|p| ctx.layout.owns(p)) {
        ctx.state.split_python = plan.python.is_some();
    }
    ctx.state.defaults = plan.defaults.iter().map(|d| (d.runtime, d.install.exe.clone())).collect();
    ctx.save()?;
    shim::refresh(ctx)?;
    for d in &plan.defaults {
        let shim = ctx.layout.shims().join(d.runtime.command());
        let got = scan::version_of(d.runtime, &shim, Some(&facts.main().env));
        if got.as_ref() != Some(&d.install.version) {
            bail!("垫片试跑失败：{} 应为 {}，实际 {}", d.runtime.command(), d.install.version, shown(got));
        }
    }
    Ok(())
}

fn carry_out(ctx: &Ctx, facts: &Facts, plan: Plan) -> Result<Done> {
    let mut steps: Vec<Step> = plan.edits.into_iter().map(|e| e.step).collect();
    for (venv, base) in &plan.venvs {
        steps.extend(venv.repair(base).unwrap_or_default());
    }
    steps.extend(plan.links);
    let journal = Journal::open(ctx.layout.journal())?;
    let record = if steps.is_empty() { None } else { Some(journal.apply("环境救援", steps)) };
    let mut record = record.transpose().context("救援中止")?;
    let venvs = plan.venvs.into_iter().map(|(v, _)| v).collect();
    accept(ctx, facts, &journal, record.as_mut(), venvs).map_err(|e| match record.map(|r| journal.discard(r)) {
        None | Some(Ok(())) => e.context("救援中止，改动已全部还原"),
        Some(Err(more)) => e.context(format!("救援中止，{more:#}")),
    })
}

/// 改动之后的验收：虚拟环境逐个试跑，再重新启动每个入口比对。
fn accept(
    ctx: &Ctx,
    before: &Facts,
    journal: &Journal,
    mut record: Option<&mut Record>,
    venvs: Vec<Venv>,
) -> Result<Done> {
    // 虚拟环境各自独立，个别接不回去不影响其余部分。
    let (revived, withdrawn): (Vec<_>, Vec<_>) = venvs.into_iter().partition(Venv::works);
    if let Some(record) = record.as_mut() {
        for v in &withdrawn {
            journal.withdraw(record, |s| s.path().starts_with(&v.root))?;
        }
    }
    let after = doctor::gather(ctx, &Gather::default());
    let (gained, checked) =
        verify(ctx, before, &after).map_err(|why| anyhow!("改动后的校验没有通过：\n  {}", why.join("\n  ")))?;
    Ok(Done {
        checked,
        record: record.map(|r| r.id.clone()),
        after,
        gained,
        revived: revived.into_iter().map(|v| v.root).collect(),
        withdrawn: withdrawn.into_iter().map(|v| v.root).collect(),
    })
}

fn shown(version: Option<Version>) -> String {
    version.map_or("无法运行".into(), |v| v.to_string())
}

/// 旧管理器自己的命令，停用后消失是预期之内的。
const MANAGER_COMMANDS: &[&str] =
    &["nvm", "fnm", "nodenv", "pyenv", "jenv", "goenv", "volta", "volta-shim", "volta-migrate", "asdf", "mise"];

/// 重新启动每个入口的 shell，与救援前逐条比对。成功时返回新增的可用命令和核对过的条数。
fn verify(ctx: &Ctx, before: &Facts, after: &Facts) -> Result<(Vec<String>, usize), Vec<String>> {
    let front = shim::front(ctx);
    let mut wrong = Vec::new();
    let mut gained = BTreeSet::new();
    let mut checked = 0;
    for (old, old_table) in before.probes.ok.iter().zip(&before.tables).filter(|(p, _)| p.scene != Scene::Bare) {
        let label = old.label();
        let found = after.probes.ok.iter().position(|p| p.scene == old.scene && p.shell == old.shell);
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
        let activated =
            new.env.contains_key("VIRTUAL_ENV") || new.env.get("CONDA_DEFAULT_ENV").is_some_and(|e| e != "base");
        // 语法错误的文件只能在开头接入，后面的语句仍可能抢先。诊断会一直提醒，修好之前不强求。
        let broken = before.rcs.iter().any(|(r, _)| r.broken && r.shell == old.shell);
        for (cmd, rt) in front.iter().filter(|(_, rt)| !broken && !(activated && **rt == Runtime::Python)) {
            match new_table.get(cmd) {
                Some(p) if p.starts_with(ctx.layout.shims()) => {
                    if cmd == rt.command() || cmd == "python" {
                        let was = old_table.get(cmd).filter(|_| cmd == "python" && ctx.state.split_python);
                        let want = match was {
                            Some(p) => scan::version_of(*rt, p, Some(&old.env)),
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
    let list = Journal::open(ctx.layout.journal())?.list()?;
    Ok(list.into_iter().rev().filter(|r| r.status != Status::Undone).map(|r| r.id).collect())
}

pub fn undo(ctx: &mut Ctx, id: &str) -> Result<Undone> {
    let _lock = ctx.begin()?;
    let journal = Journal::open(ctx.layout.journal())?;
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
    let mut notes = Vec::new();
    for (path, outcome) in journal.undo(record)? {
        match outcome {
            Outcome::Restored | Outcome::Untouched => {}
            Outcome::Merged => notes.push(format!("{} 之后被改过，只摘除了 codamend 加的部分", ctx.show(&path))),
            Outcome::Conflict(why) => notes.push(why),
        }
    }
    let complete = record.status == Status::Undone;
    let state = if complete { "已撤销" } else { "只撤销了一部分" };
    Ok(Undone { title: format!("{state}：{}（{}）", record.title, record.id), notes, complete })
}
