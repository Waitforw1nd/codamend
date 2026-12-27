//! 全貌：本机有什么、缺什么、占了多少地方。
//!
//! 终端、网页和给 AI 的清单都出自这里，三处说的才会一致。

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::{
    agents::{self, Target},
    clean::{self, Action, Cache, Used},
    doctor::{self, Facts, Finding},
    model::{Install, Runtime},
    needs::{self, Gap, Host, Miss, Project},
    owner,
    pkgs::{self, Env, Kind, normal},
    probe::{Scene, Vars},
    scan,
    state::{self, Ctx},
    sys,
    table::Table,
    venv,
    version::{Req, Version},
};

/// 盘点的结果，存在 `overview.json`，下次打开先看到它。
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Overview {
    /// 上次全盘扫描的时间。
    pub at: String,
    /// 上次量大小的时间；没量过是空的。
    pub weighed: String,
    pub attached: bool,
    pub installs: Vec<Install>,
    /// 终端里实际用的那一份。
    pub current: BTreeMap<Runtime, PathBuf>,
    /// 包管理器和常用命令里，本机有的和没有的。
    pub have: Vec<String>,
    pub lack: Vec<String>,
    /// 装了，但终端的 PATH 里没有。最容易被当成没装，又装一遍。
    pub aside: BTreeMap<String, PathBuf>,
    /// 终端里能用，换个入口就没有、或者是另一份的。AI 常用的 `bash -lc` 不读终端的启动脚本，只写名字会找不到。
    pub uneven: BTreeMap<String, PathBuf>,
    pub envs: Vec<Env>,
    pub projects: Vec<Project>,
    /// 有多少个目录的名字不是 UTF-8，没法列出来。
    pub odd: usize,
    pub caches: Vec<Cache>,
    pub spares: Vec<Spare>,
    /// 合并时换下来、还放在隔离区里的副本有多大。
    pub quarantine: u64,
    pub findings: Vec<Finding>,
    /// 用过的 AI 工具。
    pub tools: Vec<Target>,
}

/// 可以腾出来的运行时：和别的重复，或者没有发现谁在用。
#[derive(Clone, Serialize, Deserialize)]
pub struct Spare {
    pub spec: String,
    pub root: PathBuf,
    pub size: Option<u64>,
    pub why: String,
    /// 处理它的命令；不该动的就空着。
    pub fix: String,
    /// 我们自己就能合并，而且可以撤销。
    pub merge: bool,
}

/// 量大小分成几步，快的在前。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Part {
    Caches,
    /// 运行时、可以腾出来的副本、隔离区。
    Runtimes,
    /// 各处装的包，是最慢的一步。
    Envs,
}

impl Part {
    pub const ALL: [Self; 3] = [Self::Caches, Self::Runtimes, Self::Envs];
}

/// 缺的一样东西，和要用它的项目。
pub struct Lack {
    pub gap: Gap,
    pub projects: Vec<PathBuf>,
}

/// 装过一次的地方。
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Place {
    pub version: String,
    /// 版本和问的对不上，写明差在哪；对得上、没问版本的是空的。
    pub unfit: String,
    /// 它在哪，写给人看的。
    pub place: String,
    /// 怎么用上它；不该直接用的就空着。
    pub how: String,
    /// 可以照抄的路径，没有就空着。
    pub copy: String,
}

/// 开发时常要找的命令。包管理器在前。
const COMMANDS: &[&str] = &[
    "npm", "pnpm", "yarn", "bun", "uv", "pip", "pipx", "poetry", "pipenv", "conda", "mvn", "gradle", "git", "gh",
    "docker", "make", "gcc", "cargo", "ffmpeg", "jq", "rg",
];

/// 程序常放在这些地方，却不一定写进了 PATH。相对家目录。
const BINS: &[&str] = &[
    ".local/bin",
    ".bun/bin",
    ".cargo/bin",
    "go/bin",
    ".deno/bin",
    ".poetry/bin",
    ".local/share/pnpm",
    ".local/share/pnpm/bin",
    ".yarn/bin",
    ".npm-global/bin",
];

/// 超过这么久没动过的项目，缺什么都不急着说。
const RECENT: i64 = 90 * 24 * 3600;

impl Overview {
    pub fn cached(ctx: &Ctx) -> Self {
        state::read_json(&ctx.layout.overview(), "").ok().flatten().unwrap_or_default()
    }

    /// 从盘点到的事实整理出来。大小要另外量，先沿用上次的。
    pub fn new(ctx: &Ctx, facts: &Facts) -> Self {
        let scan = &facts.scan;
        let table = working(facts);
        let var = |name: &str| facts.main().env.get(name).cloned();
        let found = |cmd: &str| aliases(cmd).iter().find(|name| table.contains_key(**name)).map(|n| (*n).to_owned());
        let have: Vec<String> = COMMANDS.iter().filter_map(|cmd| found(cmd)).collect();
        let lack: Vec<String> = COMMANDS.iter().filter(|cmd| found(cmd).is_none()).map(|c| (*c).to_owned()).collect();
        let elsewhere = |cmd: String| Some((beside(&ctx.home, &scan.installs, &cmd)?, cmd));
        let aside: BTreeMap<String, PathBuf> =
            lack.iter().cloned().filter_map(elsewhere).map(|(p, c)| (c, p)).collect();
        let lack = lack.into_iter().filter(|cmd| !aside.contains_key(cmd)).collect();
        let uneven = uneven(facts, &table, &have);
        let node = beside(&ctx.home, &scan.installs, "node");
        let call = |cmd: &str| {
            let elsewhere = aside.get(cmd).cloned().or_else(|| beside(&ctx.home, &scan.installs, cmd));
            spell(ctx, &|name| table.contains_key(name), elsewhere, node.as_deref(), cmd)
        };

        let apps = owner::app_dirs(&ctx.home);
        let mut envs = pkgs::envs(&ctx.home, &scan.venvs, &scan.installs);
        envs.extend(pkgs::globals(&ctx.home, &scan.installs, &|name| var(name).map(PathBuf::from)));
        let npm_open = npm_open(ctx, facts);
        let current: BTreeMap<_, _> =
            facts.hits[0].iter().filter_map(|(rt, hit)| Some((*rt, hit.exe.clone()?))).collect();
        let (home, installs, attached) = (&ctx.home, &scan.installs, facts.attached);
        let host = Host { home, installs, envs: &envs, call: &call, npm_open, current: &current, attached };
        let own = |list: &[PathBuf]| -> Vec<PathBuf> {
            list.iter().filter(|dir| !owner::in_app_data(dir, &apps)).cloned().collect()
        };
        let modules: Vec<PathBuf> = own(&scan.modules).into_iter().filter(|dir| !pkgs::is_prefix(dir)).collect();
        let (projects, modules) = needs::survey(&host, &own(&scan.projects), &modules);
        envs.extend(modules);
        let last = Self::cached(ctx);
        for env in &mut envs {
            if let Some(old) = last.envs.iter().find(|e| e.root == env.root && e.kind == env.kind) {
                (env.size, env.linked, env.waste) = (old.size, old.linked, old.waste);
            }
        }
        let mut installs = scan.installs.clone();
        for i in installs.iter_mut().filter(|i| i.size.is_none()) {
            i.size = last.installs.iter().find(|old| old.exe == i.exe).and_then(|old| old.size);
        }
        let caches = last.caches.into_iter().filter(|c| c.dir.is_dir()).collect();
        let spares = last.spares.into_iter().filter(|s| installs.iter().any(|i| i.root == s.root)).collect();
        let (at, attached) = (ctx.inventory().at, facts.attached);
        let (weighed, quarantine, findings) = (last.weighed, last.quarantine, last.findings);
        let tools = agents::targets(&ctx.home, &var);
        Self {
            at,
            weighed,
            attached,
            installs,
            current,
            have,
            lack,
            aside,
            uneven,
            envs,
            projects,
            odd: scan.odd,
            caches,
            spares,
            quarantine,
            findings,
            tools,
        }
    }

    pub fn save(&self, ctx: &Ctx) -> anyhow::Result<()> {
        ctx.refuse_sudo()?;
        state::write_json(&ctx.layout.overview(), self)
    }

    /// 量其中一类的大小。`tell` 收到正在量的是什么，它说不必了就停下，返回假。
    pub fn weigh(&mut self, ctx: &Ctx, facts: &Facts, used: &Used, part: Part, tell: &dyn Fn(&str) -> bool) -> bool {
        match part {
            Part::Caches => {
                let env = &facts.main().env;
                let call = |cmd: &str| self.call(ctx, env, cmd);
                if !tell("下载缓存") {
                    return false;
                }
                self.caches = clean::caches(ctx, used, env, &call);
            }
            Part::Runtimes => {
                for i in self.installs.iter_mut().filter(|i| i.exclusive()) {
                    if !tell(&i.spec()) {
                        return false;
                    }
                    i.size = Some(crate::walk::size(&i.root));
                }
                self.spares = spares(ctx, facts, used, &self.installs);
                self.quarantine = clean::quarantined(ctx).unwrap_or_default().iter().map(|(_, size)| size).sum();
            }
            Part::Envs => {
                let total = self.envs.len();
                if !pkgs::measure(&mut self.envs, |n| tell(&format!("装过包的地方 {} / {total}", n + 1))) {
                    return false;
                }
                self.weighed = sys::stamp();
            }
        }
        true
    }

    /// 全部量一遍。
    pub fn weigh_all(&mut self, ctx: &Ctx, facts: &Facts, used: &Used, tell: &dyn Fn(&str)) {
        let go = |what: &str| {
            tell(what);
            true
        };
        Part::ALL.into_iter().for_each(|part| _ = self.weigh(ctx, facts, used, part, &go));
    }

    /// 现在怎么运行一个命令，`env` 是用户终端里的环境变量，见 `spell`。
    pub fn call(&self, ctx: &Ctx, env: &Vars, cmd: &str) -> Option<String> {
        // GOROOT 指向的目录没了，go 什么都做不了。
        if cmd == "go" && env.get("GOROOT").is_some_and(|root| !Path::new(root).is_dir()) {
            return None;
        }
        let path = env.get("PATH").map(String::as_str).unwrap_or_default();
        let live = |name: &str| sys::path_dirs(path).any(|dir| sys::is_executable(&dir.join(name)));
        let place = |cmd: &str| beside(&ctx.home, &self.installs, cmd);
        spell(ctx, &live, place(cmd), place("node").as_deref(), cmd)
    }

    /// 从哪个入口进来都能照抄的写法，给 AI 的清单里用。
    pub fn anywhere(&self, ctx: &Ctx, cmd: &str) -> Option<String> {
        let live = |name: &str| {
            let there = self.have.iter().any(|c| c == name) || self.current.keys().any(|rt| rt.command() == name);
            there && !self.uneven.contains_key(name)
        };
        let place = aliases(cmd).iter().find_map(|name| self.uneven.get(*name).or_else(|| self.aside.get(*name)));
        let node = self.current.get(&Runtime::Node).cloned();
        let node = node.or_else(|| self.usable(Runtime::Node).first().map(|i| i.exe.clone()));
        spell(ctx, &live, place.cloned(), node.as_deref(), cmd)
    }

    /// 能登记的安装，默认的在前，版本高的在前。
    pub fn usable(&self, rt: Runtime) -> Vec<&Install> {
        let mut list: Vec<&Install> = self.installs.iter().filter(|i| i.runtime == rt && i.eligible()).collect();
        list.sort_by_key(|i| self.current.get(&rt) != Some(&i.exe));
        list
    }

    /// 终端里实际用的版本。
    pub fn version(&self, rt: Runtime) -> Option<String> {
        let exe = self.current.get(&rt)?;
        self.installs.iter().find(|i| i.exe == *exe).map(|i| i.version.to_string())
    }

    /// 除了正在用的，还有哪些版本可以用。
    pub fn others(&self, rt: Runtime) -> Vec<String> {
        let live = self.version(rt);
        let mut seen = BTreeSet::new();
        let list = self.usable(rt).into_iter().map(|i| i.version.to_string());
        list.filter(|v| Some(v) != live.as_ref() && seen.insert(v.clone())).collect()
    }

    /// 装了但终端里用不到的：(名字, 位置)。
    pub fn hidden(&self) -> Vec<(String, &Path)> {
        let unseen = Runtime::ALL.into_iter().filter(|rt| !self.current.contains_key(rt));
        let runtimes = unseen.filter_map(|rt| {
            let i = *self.usable(rt).first()?;
            Some((format!("{} {}", rt.label(), i.version), i.exe.as_path()))
        });
        runtimes.chain(self.aside.iter().map(|(cmd, path)| (cmd.clone(), path.as_path()))).collect()
    }

    /// 没有的运行时和包管理器里，值得一说的：有对应的运行时才谈得上缺它的包管理器。
    pub fn wanting(&self) -> Vec<&str> {
        let absent: Vec<Runtime> = self.absent().collect();
        let owner = |cmd: &str| match cmd {
            "npm" | "pnpm" => Some(Runtime::Node),
            "uv" | "pip" => Some(Runtime::Python),
            _ => None,
        };
        let tools = self.lack.iter().filter(|cmd| owner(cmd).is_some_and(|rt| !absent.contains(&rt)));
        let none = absent.iter().filter(|rt| self.unproven(**rt).is_none());
        none.map(|rt| rt.label()).chain(tools.map(String::as_str)).collect()
    }

    /// 能用的一份都没有时，本机那份没有运行过的。只说“没有”，就又会去下载一份。
    pub fn unproven(&self, rt: Runtime) -> Option<&Install> {
        needs::spare(&self.installs, rt, |_| true).filter(|_| self.absent().any(|none| none == rt))
    }

    /// 项目里的虚拟环境和 `node_modules`：项目不要了就能删，要用时照声明重装。
    /// conda 的和单独放着的环境不是，可能有好几个项目在用，也没有哪里写着里面该有什么。
    ///
    /// 直接建在项目目录里的（`python -m venv .`）也不是：说“这里可以删”，会连项目一起删掉。
    pub fn disposable(&self, e: &Env) -> bool {
        let apart = e.kind == Kind::Modules || e.kind == Kind::Venv && venv::is_alone(&e.root);
        apart && self.projects.iter().any(|p| e.root.starts_with(&p.root))
    }

    /// 放包的几类地方：(名字, 见 `sum`)。
    pub fn stores(&self) -> Vec<(&'static str, (usize, u64, u64))> {
        let python = |e: &Env| matches!(e.kind, Kind::Venv | Kind::Conda | Kind::Tool);
        let list = [("Python 环境", self.sum(python)), ("node_modules", self.sum(|e| e.kind == Kind::Modules))];
        list.into_iter().filter(|(_, (count, ..))| *count > 0).collect()
    }

    /// 本机没有的运行时。
    pub fn absent(&self) -> impl Iterator<Item = Runtime> {
        let live = |rt: &Runtime| self.current.contains_key(rt) || !self.usable(*rt).is_empty();
        Runtime::ALL.into_iter().filter(move |rt| !live(rt))
    }

    /// 最近动过的项目，每个仓库只取最近的那个工作树。
    pub fn recent(&self) -> impl Iterator<Item = &Project> {
        // 时间写在将来的，多半是从别的机器搬来的，不能让它把别的项目都比成很久没动过。
        let clock = sys::now();
        let at = move |p: &Project| p.at.min(clock);
        let last = self.projects.iter().map(at).max().unwrap_or(0);
        let mut seen = HashSet::new();
        self.projects.iter().filter(move |p| last - at(p) < RECENT).filter(move |p| seen.insert(&p.repo))
    }

    /// 最近动过的项目缺的运行时和包管理器，要用的项目多的在前。
    pub fn lacks(&self) -> Vec<Lack> {
        let mut out: Vec<Lack> = Vec::new();
        for (p, gap) in self.recent().flat_map(|p| p.gaps.iter().map(move |g| (p, g))) {
            if gap.kind == Miss::Deps {
                continue;
            }
            match out.iter_mut().find(|l| l.gap.what == gap.what) {
                Some(lack) => lack.projects.push(p.repo.clone()),
                None => out.push(Lack { gap: gap.clone(), projects: vec![p.repo.clone()] }),
            }
        }
        out.sort_by_key(|l| std::cmp::Reverse(l.projects.len()));
        out
    }

    /// 最近动过、依赖没装齐的项目有几个。
    pub fn bare(&self) -> usize {
        self.recent().filter(|p| p.gaps.iter().any(|g| g.kind == Miss::Deps)).count()
    }

    /// 某一类环境的 (个数, 占的地方, 重复的大小)，没量过的不算大小。
    pub fn sum(&self, pick: impl Fn(&Env) -> bool) -> (usize, u64, u64) {
        let list = || self.envs.iter().filter(|e| pick(e));
        let own = list().filter_map(|e| Some(e.size?.0 + e.linked)).sum();
        (list().count(), own, list().map(|e| e.waste).sum())
    }
}

fn spares(ctx: &Ctx, facts: &Facts, used: &Used, installs: &[Install]) -> Vec<Spare> {
    let size = |i: &Install| installs.iter().find(|o| o.exe == i.exe).and_then(|o| o.size);
    let lost = |list: &[String]| {
        if list.is_empty() { String::new() } else { format!("，会一并删掉 {}", list.join("、")) }
    };
    let copies = clean::duplicates(ctx, &facts.scan.installs, used, false);
    let copy = |d: &clean::Duplicate| {
        let same = format!("和 {} 是同一个版本", ctx.show(&d.keep.root));
        let (why, fix, merge) = match &d.action {
            Action::Merge => (same, format!("codamend clean {}", ctx.arg(&d.install.root)), true),
            Action::Owner(cmd, inside) => {
                (format!("{same}，由 {} 管理{}", d.install.owner.name, lost(inside)), cmd.clone(), false)
            }
            Action::Keep(why) => (format!("{same}。{why}"), String::new(), false),
        };
        Spare { spec: d.install.spec(), root: d.install.root.clone(), size: size(&d.install), why, fix, merge }
    };
    let mut out: Vec<Spare> = copies.iter().map(copy).collect();
    // 有的入口看不到，就说不准哪些没人用。
    if used.blind.is_empty() {
        out.extend(clean::idle(ctx, facts, used, &copies).into_iter().map(|(i, fix)| {
            let inside: Vec<String> = clean::packages(i).into_iter().collect();
            let why = format!("没有发现谁在用{}", lost(&inside));
            Spare { spec: i.spec(), root: i.root.clone(), size: size(i), why, fix, merge: false }
        }));
    }
    out
}

/// 同一个命令的几种叫法。Debian 等系统上只有 `pip3`。
fn aliases(cmd: &str) -> Vec<&str> {
    if cmd == "pip" { vec!["pip", "pip3"] } else { vec![cmd] }
}

/// 版本管理器放垫片的目录。不管那个命令装没装，垫片都可能摆在那里。
fn is_shim(path: &Path) -> bool {
    path.parent().is_some_and(|dir| dir.ends_with("shims") || dir.join("volta-shim").exists())
}

/// 真的运行一次，看它能不能用。
fn answers(path: &Path, env: &Vars) -> bool {
    let mut cmd = Command::new(path);
    cmd.arg("--version").env_clear().envs(env).current_dir(sys::start_dir(env));
    sys::capture(&mut cmd).is_ok_and(|out| out.ok)
}

/// 用户终端里真正能用的命令：垫片后面什么都没有的不算。
fn working(facts: &Facts) -> Table {
    let mut table = facts.tables[0].clone();
    let names = COMMANDS.iter().flat_map(|cmd| aliases(cmd));
    let doubted: Vec<(&str, PathBuf)> =
        names.filter_map(|cmd| Some((cmd, table.get(cmd).filter(|p| is_shim(p))?.clone()))).collect();
    let env = &facts.main().env;
    let dead: Vec<&str> = thread::scope(|scope| {
        let ask = |(cmd, path): (&'static str, PathBuf)| scope.spawn(move || (!answers(&path, env)).then_some(cmd));
        let asked: Vec<_> = doubted.into_iter().map(ask).collect();
        asked.into_iter().filter_map(|t| t.join().ok()?).collect()
    });
    dead.into_iter().for_each(|cmd| _ = table.remove(cmd));
    table
}

/// 终端里能用，在 AI 常用的别的入口里却没有、或者是另一份的命令，和它的位置。
fn uneven(facts: &Facts, table: &Table, have: &[String]) -> BTreeMap<String, PathBuf> {
    let real = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let others = facts.probes.ok.iter().zip(&facts.tables).skip(1);
    let others: Vec<&Table> = others
        .filter(|(p, _)| [Scene::Login, Scene::Terminal, Scene::Agent].contains(&p.scene))
        .map(|(_, t)| t)
        .collect();
    let more = Runtime::ALL.map(Runtime::command).into_iter().chain(["codamend"]).map(str::to_owned);
    let odd = have.iter().cloned().chain(more).filter_map(|cmd| {
        let path = table.get(&cmd)?;
        let here = real(path);
        if others.iter().all(|t| t.get(&cmd).is_some_and(|p| real(p) == here)) {
            return None;
        }
        // fnm 给每个终端建一个临时目录，终端一关就没了。
        let brief = path.iter().any(|part| part == "fnm_multishells");
        let path = if brief { real(path.parent()?).join(&cmd) } else { path.clone() };
        Some((cmd, path))
    });
    odd.collect()
}

/// 它是个 Node 的脚本，光写全路径还不够，得让它找得到 node。npm 装的开头写着 `env node`，
/// pnpm 装的外面还包着一层 sh。
fn runs_node(program: &Path) -> bool {
    let text = pkgs::head(program).unwrap_or_default();
    text.starts_with("#!") && (text.lines().next().unwrap_or_default().contains("node") || text.contains("exec node "))
}

/// 现在怎么运行一个命令，照抄就能用：PATH 里有就写名字，只在别处有就写全路径，没装是 `None`。
///
/// `node` 是 PATH 里没有 node 时该用的那一份。
fn spell(
    ctx: &Ctx,
    live: &dyn Fn(&str) -> bool,
    elsewhere: Option<PathBuf>,
    node: Option<&Path>,
    cmd: &str,
) -> Option<String> {
    if let Some(name) = aliases(cmd).iter().find(|name| live(name)) {
        return Some((*name).to_owned());
    }
    let program = elsewhere?;
    let dir = program.parent()?;
    if live("node") || !runs_node(&program) {
        return Some(ctx.arg(&program));
    }
    let node = node.and_then(Path::parent).filter(|node| *node != dir && !sys::is_executable(&dir.join("node")));
    let node = node.map(|node| format!(":{}", ctx.arg(node))).unwrap_or_default();
    Some(format!("PATH={}{node}:$PATH {cmd}", ctx.arg(dir)))
}

/// `npm install -g` 不用 root 就能成。系统自带的 Node 不行，除非用户自己换过安装位置。
fn npm_open(ctx: &Ctx, facts: &Facts) -> bool {
    let env = &facts.main().env;
    let named = ["npm_config_prefix", "NPM_CONFIG_PREFIX"].iter().any(|name| env.contains_key(*name));
    let npmrc = fs::read_to_string(ctx.home.join(".npmrc")).unwrap_or_default();
    let node = facts.hits[0].get(&Runtime::Node).and_then(|hit| hit.exe.as_ref());
    let node = node.and_then(|exe| facts.scan.installs.iter().find(|i| i.exe == *exe));
    named
        || npmrc.lines().any(|line| line.trim_start().starts_with("prefix"))
        || node.is_none_or(|i| sys::can_write(&i.root.join("lib")))
}

/// 不在 PATH 里，但常见的地方有。
fn beside(home: &Path, installs: &[Install], cmd: &str) -> Option<PathBuf> {
    let known = BINS.iter().map(|dir| home.join(dir));
    let mut dirs = known.chain(installs.iter().filter(|i| i.eligible()).map(|i| i.bin().to_owned()));
    dirs.find_map(|dir| Some(dir.join(cmd)).filter(|p| sys::is_executable(p)))
}

/// 盘点一遍，不量大小。`full` 遍历整块磁盘，否则只看常见位置和上次见过的。
pub fn gather(ctx: &Ctx, full: bool) -> (Facts, Overview) {
    let facts = doctor::gather(ctx, &doctor::Gather { full, ..Default::default() });
    let overview = Overview::new(ctx, &facts);
    (facts, overview)
}

/// 查的是什么：名字，和要的版本。`six==1.17.0`、`uvicorn[standard]>=0.30`、`node@20`、`@types/node@20` 都认得。
fn query(text: &str) -> (&str, &str) {
    let text = text.trim();
    let end = text.find(['=', '<', '>', '!', '~', '[', ' ', ';']).unwrap_or(text.len());
    // 开头的 `@` 是组名。
    let end = text[..end].rfind('@').filter(|at| *at > 0).unwrap_or(end);
    let (name, rest) = text.split_at(end);
    let rest = if rest.starts_with('[') { rest.split_once(']').map_or("", |(_, rest)| rest) } else { rest };
    let rest = rest.split(';').next().unwrap_or_default().trim();
    (name, rest.strip_prefix('@').unwrap_or(rest).trim())
}

/// 本机哪里已经有这个包或命令。读的是现在的磁盘；去哪里找，看上次盘点见过的，加上它们旁边新出现的。
///
/// `env` 是用户终端里的环境变量。
pub fn find(ctx: &Ctx, text: &str, env: &Vars) -> Vec<Place> {
    let (name, spec) = query(text);
    let last = ctx.inventory();
    let show = |path: &Path| ctx.show(path);
    let mut out = Vec::new();
    // 登记表最新，但里面只有能当默认版本的；conda 的各个环境要看盘点结果。
    let mut installs: Vec<Install> = ctx.state.installs.iter().filter(|i| ctx.vouched(i)).cloned().collect();
    let known: BTreeSet<PathBuf> = installs.iter().map(|i| i.exe.clone()).collect();
    installs.extend(last.installs.iter().filter(|i| !known.contains(&i.exe) && i.exe.exists()).cloned());
    let installs = &installs;
    let unfit = |rt: Runtime, version: &str| {
        let fits = spec.is_empty() || version.is_empty() || needs::fits(rt, spec, version);
        if fits { String::new() } else { format!("不是要的 {spec}") }
    };
    if is_name(name) {
        let path = env.get("PATH").map(String::as_str).unwrap_or_default();
        let live = |name: &str| {
            let mut places = sys::path_dirs(path).map(|dir| dir.join(name));
            places.find(|p| sys::is_executable(p) && (!is_shim(p) || answers(p, env)))
        };
        let place = |p: &Path, note: &str| format!("命令 {}{note}", show(p));
        if let Some(program) = live(name) {
            let (place, how) = (place(&program, ""), format!("直接运行 {name}"));
            out.push(Place { place, how, ..Place::default() });
        } else if let Some(program) = beside(&ctx.home, installs, name) {
            let place = place(&program, "，不在 PATH 里");
            let node = beside(&ctx.home, installs, "node");
            let there = |name: &str| live(name).is_some();
            let copy = spell(ctx, &there, Some(program), node.as_deref(), name).unwrap_or_default();
            out.push(Place { place, how: format!("这样运行 {copy}"), copy, ..Place::default() });
        }
    }
    if let Some(rt) = Runtime::parse(name) {
        // 问的是运行时：有哪些版本都告诉他，只说“有这个命令”等于没说。
        out.clear();
        let mut list: Vec<&Install> = installs.iter().filter(|i| i.runtime == rt && i.eligible()).collect();
        list.sort_by(|a, b| b.version.cmp(&a.version));
        let wanted = |v: &Version| spec.is_empty() || Req::parse(rt, spec).is_none_or(|req| req.matches(rt, v, false));
        out.extend(list.into_iter().map(|i| {
            let copy = ctx.arg(&i.exe);
            Place {
                version: i.version.to_string(),
                unfit: if wanted(&i.version) { String::new() } else { format!("不是要的 {spec}") },
                place: format!("{} {}，{}", rt.label(), i.owner.name, show(&i.root)),
                how: format!("用 {copy} 运行"),
                copy,
            }
        }));
        if out.iter().all(|p| !p.unfit.is_empty())
            && let Some(i) = needs::spare(installs, rt, wanted)
        {
            let copy = format!("codamend adopt {}", ctx.arg(&i.root));
            let (version, place) = (i.version.to_string(), format!("{}，没有运行过，说不准来路", show(&i.root)));
            out.push(Place {
                version, place, how: format!("确认可信后登记：{copy}"), copy, ..Place::default()
            });
        }
        out.sort_by_key(|p| !p.unfit.is_empty());
        return out;
    }
    let near = scan::nearby_projects(&last);
    let modules = scan::known_modules(&last, &near);
    let mut envs = pkgs::envs(&ctx.home, &scan::known_venvs(ctx, &last, &near), installs);
    envs.extend(pkgs::globals(&ctx.home, installs, &|name| env.get(name).map(PathBuf::from)));
    envs.sort_by_key(|e| !e.reusable);
    for env in &envs {
        let same = |n: &str, name: &str| n == name || (env.runtime == Runtime::Python && normal(n) == normal(name));
        let direct = env.pkgs.iter().find(|p| same(&p.name, name));
        // AI 常拿导入时的名字来问。
        let module = || {
            let owner = env.sites.iter().find_map(|site| pkgs::provider(site, name))?;
            env.pkgs.iter().find(|p| same(&p.name, &owner))
        };
        let Some(pkg) = direct.or_else(module) else { continue };
        let (kind, root) = (env.runtime.label(), show(&env.root));
        let place = match env.kind {
            Kind::Global if env.version.is_empty() => format!("全局，{root}"),
            Kind::Global => format!("全局，{kind} {}", env.version),
            Kind::Tool => format!("{root}，那个工具自用的"),
            _ => format!("{root}，{kind} {}", env.version),
        };
        let place = if direct.is_some() { place } else { format!("{place}，由 {} 提供", pkg.name) };
        let exe = env.exe.as_deref().filter(|_| env.reusable && env.kind != Kind::Tool);
        let copy = exe.map(|exe| ctx.arg(exe)).unwrap_or_default();
        let how = if copy.is_empty() { String::new() } else { format!("用 {copy} 运行") };
        let dead = env.kind == Kind::Venv && venv::inspect(&env.root).is_none_or(|v| v.damage.is_some());
        let unfit = if dead { "环境已经失效".into() } else { unfit(env.runtime, &pkg.version) };
        out.push(Place { version: pkg.version.clone(), unfit, place, how, copy });
    }
    // 各个项目里的，同一个版本说在一起。
    if pkgs::is_name(name) {
        let mut versions: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for dir in modules.iter().filter(|dir| !pkgs::is_prefix(dir)) {
            if let Some(version) = pkgs::module(&dir.join("node_modules"), name) {
                versions.entry(version).or_default().push(show(dir));
            }
        }
        let mut versions: Vec<_> = versions.into_iter().collect();
        versions.sort_by_key(|(_, dirs)| std::cmp::Reverse(dirs.len()));
        out.extend(versions.into_iter().map(|(version, dirs)| {
            let first = dirs.iter().take(2).cloned().collect::<Vec<_>>().join("、");
            let more = if dirs.len() > 2 { format!(" 等 {} 个", dirs.len()) } else { String::new() };
            let unfit = unfit(Runtime::Node, &version);
            Place { version, unfit, place: format!("项目 {first}{more}"), ..Place::default() }
        }));
    }
    out.extend(shared(&ctx.home, name).into_iter().map(|p| {
        let same = spec.is_empty() || p.version.trim_start_matches('v') == spec.trim_start_matches('v');
        Place { unfit: if same { String::new() } else { format!("不是要的 {spec}") }, ..p }
    }));
    // 对得上的在前。
    out.sort_by_key(|p| !p.unfit.is_empty());
    out
}

/// 名字里带着它的包，没有找到时提示用。
pub fn near(ctx: &Ctx, name: &str) -> Vec<String> {
    let wanted = normal(query(name).0);
    if wanted.len() < 3 {
        return Vec::new();
    }
    let last = Overview::cached(ctx);
    let names: BTreeSet<&str> = last.envs.iter().flat_map(|e| &e.pkgs).map(|p| p.name.as_str()).collect();
    let mut names: Vec<String> = names.into_iter().filter(|n| normal(n).contains(&wanted)).map(str::to_owned).collect();
    names.sort_by_key(String::len);
    names.truncate(6);
    names
}

/// 这个进程自己的环境变量。
pub fn vars() -> Vars {
    std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect()
}

/// 能不能当成命令名：不带路径。
fn is_name(name: &str) -> bool {
    !name.is_empty() && !name.contains('/')
}

/// Go 和 Maven 的依赖全机共用一份，声明了就能用，不会重复下载。
fn shared(home: &Path, name: &str) -> Vec<Place> {
    let list = |dir: PathBuf| -> Vec<String> {
        let entries = fs::read_dir(dir).into_iter().flatten().flatten();
        entries.filter(|e| e.path().is_dir()).filter_map(|e| e.file_name().into_string().ok()).collect()
    };
    let place = |version: String, tool: &str| Place {
        version,
        place: format!("{tool} 的共用缓存"),
        how: "在项目里声明就能用，不会重复下载".into(),
        ..Place::default()
    };
    let plain = |c: char| c.is_ascii_alphanumeric() || "._-~/:".contains(c);
    if !name.chars().all(plain) || name.contains("..") {
        return Vec::new();
    }
    if let Some((group, artifact)) = name.split_once(':') {
        let dir = home.join(".m2/repository").join(group.replace('.', "/")).join(artifact);
        return list(dir).into_iter().map(|v| place(v, "Maven")).collect();
    }
    // 模块路径里的大写字母在磁盘上写成 `!` 加小写。
    let mut path = String::new();
    name.chars()
        .for_each(|c| if c.is_ascii_uppercase() { path.extend(['!', c.to_ascii_lowercase()]) } else { path.push(c) });
    let Some((parent, last)) =
        path.rsplit_once('/').filter(|_| name.split('/').next().is_some_and(|host| host.contains('.')))
    else {
        return Vec::new();
    };
    let versions: BTreeSet<String> = list(home.join("go/pkg/mod").join(parent))
        .into_iter()
        .filter_map(|dir| dir.strip_prefix(last)?.strip_prefix("@v").map(str::to_owned))
        .collect();
    versions.into_iter().map(|v| place(v, "Go")).collect()
}

/// 还没有全盘扫描过，或者上次扫描的是旧版本，有的没记。
pub fn first_time(ctx: &Ctx) -> bool {
    let last = ctx.inventory();
    last.at.is_empty() || last.by.is_empty() || !ctx.layout.overview().exists()
}

/// 全盘扫描到现在看过多少个目录，给等待的人看。
pub fn progress() -> u64 {
    scan::visited()
}

/// 这个程序运行了多久，从第一次问起算。
pub fn uptime() -> Duration {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Health;

    #[test]
    fn commands_are_spelled_so_they_run_as_written() {
        let home = sys::temp_dir("spell");
        let ctx = Ctx::at(&home);
        let bin = home.join("node/bin");
        fs::create_dir_all(&bin).unwrap();
        let apart = home.join(".npm-global/bin/pnpm");
        fs::create_dir_all(apart.parent().unwrap()).unwrap();
        for (path, text) in [
            (&bin.join("node"), ""),
            (&bin.join("npm"), "#!/usr/bin/env node\n"),
            (&apart, "#!/bin/sh\nbasedir=$(dirname \"$0\")\nexec node  \"$basedir/pnpm.cjs\" \"$@\"\n"),
        ] {
            fs::write(path, text).unwrap();
            sys::make_executable(path).unwrap();
        }
        let node = bin.join("node");
        let spell = |live: &[&str], place: Option<PathBuf>, cmd: &str| {
            spell(&ctx, &|c| live.contains(&c), place, Some(&node), cmd)
        };
        assert_eq!(spell(&["npm"], None, "npm").unwrap(), "npm");
        assert_eq!(spell(&["pip3"], None, "pip").unwrap(), "pip3");
        assert_eq!(spell(&[], None, "npm"), None);
        assert_eq!(spell(&[], Some(bin.join("npm")), "npm").unwrap(), "PATH=~/node/bin:$PATH npm");
        assert_eq!(spell(&["node"], Some(bin.join("npm")), "npm").unwrap(), "~/node/bin/npm");
        assert_eq!(spell(&[], Some(apart), "pnpm").unwrap(), "PATH=~/.npm-global/bin:~/node/bin:$PATH pnpm");
        assert_eq!(spell(&[], Some(home.join(".bun/bin/bun")), "bun").unwrap(), "~/.bun/bin/bun");
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn questions_may_carry_a_version_or_extras() {
        for (text, want) in [
            ("six==1.17.0", ("six", "==1.17.0")),
            ("uvicorn[standard]>=0.30", ("uvicorn", ">=0.30")),
            ("requests ; python_version > '3'", ("requests", "")),
            ("node@20", ("node", "20")),
            ("@types/node", ("@types/node", "")),
            ("@types/node@^20", ("@types/node", "^20")),
            ("pandas >= 2, < 3", ("pandas", ">= 2, < 3")),
            ("org.slf4j:slf4j-api", ("org.slf4j:slf4j-api", "")),
        ] {
            assert_eq!(query(text), want, "{text}");
        }
    }

    #[test]
    fn a_copy_that_was_never_run_is_neither_missing_nor_usable() {
        let mut o = Overview { lack: vec!["pnpm".into(), "uv".into()], ..Default::default() };
        assert_eq!(o.wanting(), ["Node.js", "Python", "Java", "Go"]);
        let add = |o: &mut Overview, version: &str, health| {
            let i = Install::sample(Runtime::Node, version, &Path::new("/home/u").join(version));
            o.installs.push(Install { health, ..i });
        };
        add(&mut o, "20.1.0", Health::Unverified);
        assert_eq!(o.unproven(Runtime::Node).unwrap().version.to_string(), "20.1.0");
        assert_eq!(o.wanting(), ["Python", "Java", "Go"], "说成没有，就又会去下载一份");
        assert!(o.usable(Runtime::Node).is_empty() && o.hidden().is_empty(), "没有确认过的不能直接用");
        // 已经有能用的，就用不着问。
        add(&mut o, "18.1.0", Health::Ok { notes: Vec::new() });
        assert!(o.unproven(Runtime::Node).is_none());
        assert_eq!(o.wanting(), ["Python", "Java", "Go", "pnpm"]);
    }

    #[test]
    fn one_project_from_the_future_does_not_hide_the_others() {
        let day = 24 * 3600;
        let project = |name: &str, at: i64| Project {
            root: name.into(),
            repo: name.into(),
            at,
            uses: Vec::new(),
            gaps: Vec::new(),
        };
        let now = sys::now();
        let projects =
            vec![project("later", now + 900 * day), project("new", now - day), project("old", now - 99 * day)];
        let o = Overview { projects, ..Overview::default() };
        assert_eq!(o.recent().map(|p| p.root.to_str().unwrap()).collect::<Vec<_>>(), ["later", "new"]);
    }
}
