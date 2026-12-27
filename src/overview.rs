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
#[cfg(windows)]
use crate::{git, ui};

/// 盘点的结果，存在 `overview.json`，下次打开先看到它。
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Overview {
    /// 旧版没有清理边界和可复制标记，整批缓存建议都要重算。
    #[cfg(windows)]
    pub supplement: bool,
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
    /// 只允许对本次确认没有项目的环境提出清理建议，不能从磁盘缓存沿用。
    #[cfg(windows)]
    #[serde(skip)]
    pub orphans: Vec<(PathBuf, PathBuf)>,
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
#[cfg(unix)]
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

/// Windows 上常放程序却不一定在 PATH 里的位置（相对用户目录 `%UserProfile%`，`*` 展开一层子目录）。
#[cfg(windows)]
const BINS: &[&str] = &[
    ".local/bin",
    ".bun/bin",
    ".cargo/bin",
    "go/bin",
    ".deno/bin",
    "AppData/Roaming/npm",
    "AppData/Roaming/Python/Scripts",
    "AppData/Roaming/Python/Python3*/Scripts",
    "AppData/Roaming/pypoetry/venv/Scripts",
    "AppData/Roaming/fnm/node-versions/*/installation",
    "AppData/Roaming/nvm/v*",
    "AppData/Roaming/uv/python/*",
    "AppData/Roaming/uv/python/*/Scripts",
    "AppData/Local/pnpm",
    "AppData/Local/Yarn/bin",
    "AppData/Local/Volta/bin",
    "AppData/Local/Volta/tools/image/node/*",
    "AppData/Local/Programs/Python/Python3*",
    "AppData/Local/Programs/Python/Python3*/Scripts",
    "AppData/Local/Programs/Git/cmd",
    "AppData/Local/Python/bin",
    "AppData/Local/Python/pythoncore-*",
    "AppData/Local/Python/pythoncore-*/Scripts",
    "AppData/Local/nvm/v*",
    "AppData/Local/fnm/node-versions/*/installation",
    "AppData/Local/uv/python/*",
    "AppData/Local/uv/python/*/Scripts",
    "AppData/Local/mise/shims",
    "AppData/Local/mise/bin",
    "AppData/Local/mise/installs/*/*",
    "AppData/Local/mise/installs/*/*/bin",
    "AppData/Local/mise/installs/*/*/Scripts",
    "AppData/Local/Microsoft/WinGet/Links",
    "scoop/shims",
    "scoop/apps/*/current",
    "scoop/apps/*/current/bin",
    ".pyenv/pyenv-win/bin",
    ".pyenv/pyenv-win/shims",
    ".pyenv/pyenv-win/versions/*",
    ".pyenv/pyenv-win/versions/*/Scripts",
    ".jabba/bin",
    ".jabba/jdk/*/bin",
    "miniconda3",
    "miniconda3/Scripts",
    "miniconda3/condabin",
    "miniconda3/Library/bin",
    "miniforge3",
    "miniforge3/Scripts",
    "miniforge3/condabin",
    "miniforge3/Library/bin",
    "anaconda3",
    "anaconda3/Scripts",
    "anaconda3/condabin",
    "anaconda3/Library/bin",
];

/// Windows 各本地固定磁盘根下常放程序却不一定写进 PATH 的位置。
#[cfg(windows)]
const WIN_DRIVE_BINS: &[&str] = &[
    "Program Files/nodejs",
    "Program Files/Go/bin",
    "Go/bin",
    "Program Files/Java/*/bin",
    "Program Files/Eclipse Adoptium/*/bin",
    "Program Files/Microsoft/jdk-*/bin",
    "Program Files/Git/cmd",
    "Program Files/Git/bin",
    "Program Files/GitHub CLI",
    "Program Files/Docker/Docker/resources/bin",
    "Program Files/Volta",
    "Python3*",
    "Python3*/Scripts",
    "ProgramData/miniconda3",
    "ProgramData/miniconda3/Scripts",
    "ProgramData/miniconda3/condabin",
    "ProgramData/miniconda3/Library/bin",
    "ProgramData/miniforge3",
    "ProgramData/miniforge3/Scripts",
    "ProgramData/miniforge3/condabin",
    "ProgramData/anaconda3",
    "ProgramData/anaconda3/Scripts",
    "ProgramData/chocolatey/bin",
    "ProgramData/scoop/shims",
    "ProgramData/scoop/apps/*/current",
    "ProgramData/scoop/apps/*/current/bin",
    "Miniconda",
    "Miniconda/Scripts",
    "Miniconda/condabin",
    "Miniconda/Library/bin",
    "hostedtoolcache/windows/*/*/*",
    "hostedtoolcache/windows/*/*/*/bin",
    "hostedtoolcache/windows/*/*/*/Scripts",
];

/// 超过这么久没动过的项目，缺什么都不急着说。
const RECENT: i64 = 90 * 24 * 3600;

impl Overview {
    pub fn cached(ctx: &Ctx) -> Self {
        let saved: Self = state::read_json(&ctx.layout.overview(), "").ok().flatten().unwrap_or_default();
        #[cfg(windows)]
        let saved = {
            // 首屏直接使用快照，不能在新扫描完成前短暂展示旧版的手写删除命令。
            let mut data = saved;
            if !data.supplement {
                data.caches.clear();
            }
            data.caches
                .retain(|c| (!c.safe && !c.copyable) || c.fix == format!("codamend clean --cache {}", ctx.arg(&c.dir)));
            data
        };
        saved
    }

    /// 从盘点到的事实整理出来。大小要另外量，先沿用上次的。
    pub fn new(ctx: &Ctx, facts: &Facts) -> Self {
        let scan = &facts.scan;
        let table = working(facts);
        let var = |name: &str| env_get(&facts.main().env, name).map(str::to_owned);
        let found = |cmd: &str| aliases(cmd).iter().find(|name| table.contains_key(**name)).map(|n| (*n).to_owned());
        let have: Vec<String> = COMMANDS.iter().filter_map(|cmd| found(cmd)).collect();
        let lack: Vec<String> = COMMANDS.iter().filter(|cmd| found(cmd).is_none()).map(|c| (*c).to_owned()).collect();
        let elsewhere = |cmd: String| Some((beside(ctx, &scan.installs, &cmd)?, cmd));
        let aside: BTreeMap<String, PathBuf> =
            lack.iter().cloned().filter_map(elsewhere).map(|(p, c)| (c, p)).collect();
        let lack = lack.into_iter().filter(|cmd| !aside.contains_key(cmd)).collect();
        let uneven = uneven(facts, &table, &have);
        let node = beside(ctx, &scan.installs, "node");
        let call = |cmd: &str| {
            let elsewhere = aside.get(cmd).cloned().or_else(|| beside(ctx, &scan.installs, cmd));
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
            #[cfg(windows)]
            supplement: true,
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
            #[cfg(windows)]
            orphans: Vec::new(),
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
        if cmd == "go" && env_get(env, "GOROOT").is_some_and(|root| !Path::new(root).is_dir()) {
            return None;
        }
        let path = env_get(env, "PATH").unwrap_or_default();
        let live = |name: &str| sys::path_dirs(path).any(|dir| exe_in_dir(&dir, name).is_some());
        let place = |cmd: &str| beside(ctx, &self.installs, cmd);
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
        #[cfg(windows)]
        let node = if matches!(cmd, "pnpm" | "yarn") && needs::managed_tool(ctx, cmd).is_some() {
            beside(ctx, &self.installs, "node")
        } else {
            node
        };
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

/// 同一个命令的几种叫法。Debian 等系统上只有 `pip3`；Windows 官方 Python 统一叫 `python`（无 `python3.exe`）。
fn aliases(cmd: &str) -> Vec<&str> {
    if cmd == "pip" {
        vec!["pip", "pip3"]
    } else {
        #[cfg(windows)]
        if cmd == "python" || cmd == "python3" {
            return vec!["python"];
        }
        vec![cmd]
    }
}

/// 版本管理器放垫片的目录。不管那个命令装没装，垫片都可能摆在那里。
fn is_shim(path: &Path) -> bool {
    #[cfg(unix)]
    {
        path.parent().is_some_and(|dir| dir.ends_with("shims") || dir.join("volta-shim").exists())
    }
    #[cfg(windows)]
    {
        let companion = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| path.with_file_name(format!("{n}.__target__")).exists());
        companion
            || path.parent().is_some_and(|dir| {
                dir.file_name().is_some_and(|n| n.eq_ignore_ascii_case("shims"))
                    || dir.join("volta-shim.exe").exists()
                    || dir.join("volta-shim").exists()
            })
    }
}

/// 真的运行一次，看它能不能用。
fn answers(path: &Path, env: &Vars) -> bool {
    let mut cmd = Command::new(path);
    cmd.arg("--version").env_clear().envs(env).current_dir(sys::start_dir(env));
    sys::capture(&mut cmd).is_ok_and(|out| out.ok)
}

/// 用户终端里真正能用的命令：垫片后面什么都没有的不算，Windows 未安装的应用商店占位程序也不算。
fn working(facts: &Facts) -> Table {
    let mut table = facts.tables[0].clone();
    #[cfg(windows)]
    table.retain(|_, path| !owner::is_store_stub(path));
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
    #[cfg(unix)]
    let real = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    #[cfg(windows)]
    let real = |path: &Path| sys::real_path(path);
    let others = facts.probes.ok.iter().zip(&facts.tables).skip(1);
    #[cfg(unix)]
    let watched: &[Scene] = &[Scene::Login, Scene::Terminal, Scene::Agent];
    #[cfg(windows)]
    let watched: &[Scene] = &[Scene::Login, Scene::Terminal, Scene::Agent, Scene::Bare];
    let others: Vec<&Table> = others.filter(|(p, _)| watched.contains(&p.scene)).map(|(_, t)| t).collect();
    let more = Runtime::ALL.map(Runtime::command).into_iter().chain(["codamend"]).map(str::to_owned);
    let odd = have.iter().cloned().chain(more).filter_map(|cmd| {
        let path = table.get(&cmd)?;
        let here = real(path);
        if others.iter().all(|t| t.get(&cmd).is_some_and(|p| !is_bad_target(p) && same_exec_path(&real(p), &here))) {
            return None;
        }
        // fnm 给每个终端建一个临时目录，终端一关就没了；Windows 上须保留 `.exe`/`.cmd` 扩展名并剥除 `\\?\`。
        #[cfg(unix)]
        let brief = path.iter().any(|part| part == "fnm_multishells");
        #[cfg(windows)]
        let brief = path.iter().any(|part| part.eq_ignore_ascii_case("fnm_multishells"));
        let file_name = path.file_name()?;
        let path = if brief { real(path.parent()?).join(file_name) } else { path.clone() };
        Some((cmd, path))
    });
    odd.collect()
}

/// 它是个 Node 的脚本，光写全路径还不够，得让它找得到 node。npm 装的开头写着 `env node`，
/// pnpm 装的外面还包着一层 sh；Windows 全局 `.cmd`/`.ps1` 包装脚本在目录内无 `node.exe` 时也会调用 PATH 里的 `node`。
fn runs_node(program: &Path) -> bool {
    let text = pkgs::head(program).unwrap_or_default();
    if text.starts_with("#!")
        && (text.lines().next().unwrap_or_default().contains("node") || text.contains("exec node "))
    {
        return true;
    }
    #[cfg(windows)]
    {
        let ext = program.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
        if matches!(ext.as_str(), "cmd" | "bat" | "ps1") {
            let lower = text.to_ascii_lowercase();
            return lower.contains("\"_prog=node\"")
                || lower.contains("\\node.exe\"")
                || lower.contains("/node.exe\"")
                || lower.contains("& \"node")
                || lower.contains("& 'node");
        }
    }
    false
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
    #[cfg(unix)]
    {
        if live("node") || !runs_node(&program) {
            return Some(ctx.arg(&program));
        }
        let node = node.and_then(Path::parent).filter(|node| *node != dir && !sys::is_executable(&dir.join("node")));
        let node = node.map(|node| format!(":{}", ctx.arg(node))).unwrap_or_default();
        Some(format!("PATH={}{node}:$PATH {cmd}", ctx.arg(dir)))
    }
    #[cfg(windows)]
    {
        let dialect = ui::CommandDialect::PowerShell;
        let call = dialect.call_program(&program, &ctx.home);
        if matches!(cmd, "pnpm" | "yarn") && program.starts_with(ctx.layout.root.join("tools").join(cmd)) {
            let node_dir = node?.parent()?;
            return Some(dialect.with_path_prefix(&[node_dir], &call, &ctx.home));
        }
        // Node 目录下的 `npm.cmd` 自带 `%~dp0\node.exe` 查找，直接调用即可；
        // 仅 `%AppData%\npm\*.cmd` 等目录内无 `node.exe` 且 `node` 不在 PATH 时，才前置 `$env:PATH = '...;' + $env:PATH;`。
        if live("node") || !runs_node(&program) || exe_in_dir(dir, "node").is_some() {
            return Some(call);
        }
        if let Some(node_dir) = node.and_then(Path::parent).filter(|nd| !same_exec_path(nd, dir)) {
            return Some(dialect.with_path_prefix(&[node_dir], &call, &ctx.home));
        }
        Some(call)
    }
}

/// `npm install -g` 不用管理员权限就能成。
/// Linux 系统自带的 Node 不行（除非换过 prefix）；Windows 官方 `.msi` 内置 `npmrc` 指向用户可写的 `%AppData%\npm`。
fn npm_open(ctx: &Ctx, facts: &Facts) -> bool {
    let env = &facts.main().env;
    let named = ["npm_config_prefix", "NPM_CONFIG_PREFIX"].iter().any(|name| env_get(env, name).is_some());
    let npmrc = fs::read_to_string(ctx.home.join(".npmrc")).unwrap_or_default();
    let has_user_prefix = npmrc
        .lines()
        .map(str::trim_start)
        .filter(|l| !l.starts_with(['#', ';']))
        .any(|line| line.to_ascii_lowercase().starts_with("prefix"));
    if named || has_user_prefix {
        return true;
    }
    let node = facts.hits[0].get(&Runtime::Node).and_then(|hit| hit.exe.as_ref());
    let node = node.and_then(|exe| facts.scan.installs.iter().find(|i| same_exec_path(&i.exe, exe)));
    #[cfg(unix)]
    {
        node.is_none_or(|i| sys::can_write(&i.root.join("lib")))
    }
    #[cfg(windows)]
    {
        node.is_none_or(|i| win_node_prefix_writable(&ctx.home, env, i))
    }
}

/// 不在 PATH 里，但常见的地方有。
fn beside(ctx: &Ctx, installs: &[Install], cmd: &str) -> Option<PathBuf> {
    let home = &ctx.home;
    #[cfg(unix)]
    {
        let known = BINS.iter().map(|dir| home.join(dir));
        let mut dirs = known.chain(installs.iter().filter(|i| i.eligible()).map(|i| i.bin().to_owned()));
        dirs.find_map(|dir| exe_in_dir(&dir, cmd))
    }
    #[cfg(windows)]
    {
        needs::managed_tool(ctx, cmd).or_else(|| win_beside(home, installs, cmd))
    }
}

/// 网页显示缺少工具后，用户可能已经在另一个窗口装好。动手之前再核一次。
#[cfg(windows)]
pub fn existing_tool(ctx: &Ctx, installs: &[Install], name: &str) -> Option<PathBuf> {
    let path = sys::env("PATH").unwrap_or_default();
    sys::path_dirs(&path).find_map(|dir| exe_in_dir(&dir, name)).or_else(|| beside(ctx, installs, name))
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
        let path = env_get(env, "PATH").unwrap_or_default();
        let live = |name: &str| {
            let mut places = sys::path_dirs(path).filter_map(|dir| exe_in_dir(&dir, name));
            places.find(|p| !is_shim(p) || answers(p, env))
        };
        let place = |p: &Path, note: &str| format!("命令 {}{note}", show(p));
        if let Some(program) = live(name) {
            let (place, how) = (place(&program, ""), format!("直接运行 {name}"));
            out.push(Place { place, how, ..Place::default() });
        } else if let Some(program) = beside(ctx, installs, name) {
            let place = place(&program, "，不在 PATH 里");
            let node = beside(ctx, installs, "node");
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
        let wanted =
            |v: &Version| spec.is_empty() || Req::parse(rt, spec).is_none_or(|req| req.matches(rt, v, cfg!(windows)));
        out.extend(list.into_iter().map(|i| {
            let copy = call_program_text(ctx, &i.exe);
            Place {
                version: i.version.to_string(),
                unfit: if wanted(&i.version) { String::new() } else { format!("不是要的 {spec}") },
                place: format!("{} {}，{}", rt.label(), i.owner.name, show(&i.root)),
                how: format!("用 {copy} 运行"),
                copy,
            }
        }));
        if out.iter().all(|p| !p.unfit.is_empty()) {
            for i in needs::spares(installs, rt, wanted) {
                let (version, place) = (i.version.to_string(), format!("{}，没有运行过，说不准来路", show(&i.root)));
                #[cfg(unix)]
                let (how, copy) = {
                    let copy = format!("codamend adopt {}", ctx.arg(&i.root));
                    (format!("确认可信后登记：{copy}"), copy)
                };
                #[cfg(windows)]
                let (how, copy) = {
                    let copy = format!("codamend adopt {}", ctx.arg(&i.exe));
                    (format!("未经用户同意不得运行，确认可信后登记：{copy}"), copy)
                };
                out.push(Place { version, place, how, copy, ..Place::default() });
            }
        }
        out.sort_by_key(|p| !p.unfit.is_empty());
        return out;
    }
    let near = scan::nearby_projects(&last);
    let modules = scan::known_modules(&last, &near);
    let mut envs = pkgs::envs(&ctx.home, &scan::known_venvs(ctx, &last, &near), installs);
    envs.extend(pkgs::globals(&ctx.home, installs, &|name| env_get(env, name).map(PathBuf::from)));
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
        let copy = exe.map(|exe| call_program_text(ctx, exe)).unwrap_or_default();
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
    !name.is_empty() && !name.contains(['/', '\\'])
}

fn env_get<'a>(env: &'a Vars, key: &str) -> Option<&'a str> {
    if let Some(v) = env.get(key) {
        return Some(v.as_str());
    }
    #[cfg(windows)]
    {
        env.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str())
    }
    #[cfg(unix)]
    {
        None
    }
}

fn call_program_text(ctx: &Ctx, exe: &Path) -> String {
    #[cfg(unix)]
    {
        ctx.arg(exe)
    }
    #[cfg(windows)]
    {
        ui::CommandDialect::PowerShell.call_program(exe, &ctx.home)
    }
}

fn is_bad_target(path: &Path) -> bool {
    #[cfg(unix)]
    {
        let _ = path;
        false
    }
    #[cfg(windows)]
    {
        owner::is_store_stub(path)
    }
}

fn same_exec_path(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        a == b
    }
    #[cfg(windows)]
    {
        let norm = |p: &Path| p.display().to_string().replace('\\', "/").trim_end_matches('/').to_ascii_lowercase();
        norm(a) == norm(b)
    }
}

/// 在目录中查找可执行命令（Windows 按 `PATHEXT` 匹配 `.com`/`.exe`/`.bat`/`.cmd` 等，并过滤商店占位程序）。
fn exe_in_dir(dir: &Path, cmd: &str) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        Some(dir.join(cmd)).filter(|p| sys::is_executable(p))
    }
    #[cfg(windows)]
    {
        let direct = dir.join(cmd);
        if direct.extension().is_some() && sys::is_executable(&direct) && !owner::is_store_stub(&direct) {
            return Some(direct);
        }
        for ext in win_pathext() {
            let candidate = dir.join(format!("{cmd}{ext}"));
            if sys::is_executable(&candidate) && !owner::is_store_stub(&candidate) {
                return Some(candidate);
            }
        }
        None
    }
}

#[cfg(windows)]
fn win_pathext() -> Vec<String> {
    const CORE: [&str; 4] = [".com", ".exe", ".bat", ".cmd"];
    let mut out = Vec::new();
    if let Ok(raw) = std::env::var("PATHEXT") {
        for item in raw.split(';') {
            let t = item.trim().to_ascii_lowercase();
            if t.starts_with('.') && t.len() > 1 && !out.contains(&t) {
                out.push(t);
            }
        }
    }
    for core in CORE {
        if !out.iter().any(|e| e == core) {
            out.push((*core).to_owned());
        }
    }
    out
}

#[cfg(windows)]
fn win_beside(home: &Path, installs: &[Install], cmd: &str) -> Option<PathBuf> {
    let drives = if sys::is_real_profile_home(home) { win_fixed_drives() } else { Vec::new() };
    win_beside_with_drives(home, installs, &drives, cmd)
}

#[cfg(windows)]
fn win_beside_with_drives(home: &Path, installs: &[Install], drives: &[PathBuf], cmd: &str) -> Option<PathBuf> {
    for i in installs.iter().filter(|i| i.eligible()) {
        for dir in i.bin_dirs() {
            if let Some(found) = exe_in_dir(&dir, cmd) {
                return Some(found);
            }
        }
        if i.flavor.as_deref() == Some("conda") {
            for sub in ["condabin", "Library/bin"] {
                if let Some(found) = exe_in_dir(&i.root.join(sub), cmd) {
                    return Some(found);
                }
            }
        }
    }
    for pattern in BINS {
        for dir in win_expand_pattern(home, pattern) {
            if let Some(found) = exe_in_dir(&dir, cmd)
                && win_beside_trusted(&found, &dir, home, false)
            {
                return Some(found);
            }
        }
    }
    for drive in drives {
        for pattern in WIN_DRIVE_BINS {
            let under_program_files =
                pattern.starts_with("Program Files/") || pattern.starts_with("Program Files (x86)/");
            for dir in win_expand_pattern(drive, pattern) {
                if let Some(found) = exe_in_dir(&dir, cmd)
                    && win_beside_trusted(&found, &dir, home, under_program_files)
                {
                    return Some(found);
                }
            }
        }
    }
    None
}

/// `C:\` 与非系统盘 `D:\Program Files` 普通用户都可能可写，必须同时校验可读/无注入字符、DACL 保护与非项目仓库。
#[cfg(windows)]
fn win_beside_trusted(found: &Path, bin_dir: &Path, home: &Path, under_program_files: bool) -> bool {
    if !scan::readable(found) || !agents::clean(found) || git::tracks(found) {
        return false;
    }
    let root = win_install_root_of(bin_dir);
    if under_program_files && !owner::installed(bin_dir) {
        return false;
    }
    !owner::stray(root, home) && !owner::stray(bin_dir, home)
}

#[cfg(windows)]
fn win_install_root_of(bin_dir: &Path) -> &Path {
    let Some(last) = bin_dir.file_name().and_then(|n| n.to_str()) else { return bin_dir };
    if last.eq_ignore_ascii_case("bin")
        && let Some(parent) = bin_dir.parent()
    {
        if parent.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("library")) {
            return parent.parent().unwrap_or(parent);
        }
        return parent;
    }
    if ["scripts", "condabin", "cmd", "shims"].iter().any(|s| last.eq_ignore_ascii_case(s)) {
        return bin_dir.parent().unwrap_or(bin_dir);
    }
    bin_dir
}

/// 展开带单段 `*` 通配符（如 `Python3*`、`jdk-*/bin`）的目录模式，仅遍历实际存在的目录。
#[cfg(windows)]
fn win_expand_pattern(base: &Path, pattern: &str) -> Vec<PathBuf> {
    let mut current = vec![base.to_owned()];
    for seg in pattern.split('/').filter(|s| !s.is_empty()) {
        if let Some((prefix, suffix)) = seg.split_once('*') {
            let p_low = prefix.to_ascii_lowercase();
            let s_low = suffix.to_ascii_lowercase();
            let mut next = Vec::new();
            for dir in current {
                for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
                    if !entry.file_type().is_ok_and(|t| t.is_dir() || t.is_symlink()) {
                        continue;
                    }
                    let Ok(name) = entry.file_name().into_string() else { continue };
                    let low = name.to_ascii_lowercase();
                    if low.len() >= p_low.len() + s_low.len() && low.starts_with(&p_low) && low.ends_with(&s_low) {
                        next.push(dir.join(name));
                    }
                }
            }
            current = next;
        } else {
            current = current.into_iter().map(|d| d.join(seg)).filter(|d| d.is_dir()).collect();
        }
        if current.is_empty() {
            break;
        }
    }
    current
}

#[cfg(windows)]
fn win_fixed_drives() -> Vec<PathBuf> {
    const DRIVE_FIXED: u32 = 3;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLogicalDrives() -> u32;
        fn GetDriveTypeW(root: *const u16) -> u32;
    }
    let mask = unsafe { GetLogicalDrives() };
    let mut drives = Vec::new();
    for bit in 0..26u32 {
        if mask & (1 << bit) != 0 {
            let letter = (b'A' + bit as u8) as char;
            let root = [letter as u16, b':' as u16, b'\\' as u16, 0];
            if unsafe { GetDriveTypeW(root.as_ptr()) } == DRIVE_FIXED {
                drives.push(PathBuf::from(format!(r"{letter}:\")));
            }
        }
    }
    drives
}

/// 判断 Windows 当前 Node 执行 `npm install -g` 的目标全局目录对当前进程是否可写（零落盘只读 DACL 检查）。
#[cfg(windows)]
fn win_node_prefix_writable(home: &Path, env: &Vars, node: &Install) -> bool {
    let roaming = env_get(env, "APPDATA").map_or_else(|| home.join("AppData/Roaming"), PathBuf::from);
    let local = env_get(env, "LOCALAPPDATA").map_or_else(|| home.join("AppData/Local"), PathBuf::from);
    let expand = |raw: &str| -> PathBuf {
        let mut s = raw.trim().trim_matches(['"', '\'']).to_owned();
        for (pat, val) in [
            ("${APPDATA}", roaming.as_path()),
            ("%APPDATA%", roaming.as_path()),
            ("${LOCALAPPDATA}", local.as_path()),
            ("%LOCALAPPDATA%", local.as_path()),
            ("${USERPROFILE}", home),
            ("%USERPROFILE%", home),
        ] {
            let lower = s.to_ascii_lowercase();
            let pat_low = pat.to_ascii_lowercase();
            if let Some(pos) = lower.find(&pat_low) {
                s = format!("{}{}{}", &s[..pos], val.display(), &s[pos + pat.len()..]);
            }
        }
        PathBuf::from(s)
    };
    let builtin_prefix = ["node_modules/npm/npmrc", "etc/npmrc"].into_iter().find_map(|rel| {
        let text = sys::read_text(&node.root.join(rel))?;
        let (_, val) = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.starts_with(['#', ';']))
            .filter_map(|l| l.split_once('='))
            .find(|(k, _)| k.trim().eq_ignore_ascii_case("prefix"))?;
        Some(expand(val))
    });
    let target = builtin_prefix.unwrap_or_else(|| node.root.clone());
    win_dir_writable(&target)
}

#[cfg(windows)]
fn win_dir_writable(dir: &Path) -> bool {
    use std::{
        ffi::c_void,
        os::windows::ffi::OsStrExt,
        ptr::{null, null_mut},
    };
    type Handle = *mut c_void;
    const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
    const FILE_ADD_FILE: u32 = 0x0002;
    const FILE_ADD_SUBDIRECTORY: u32 = 0x0004;
    const FILE_SHARE_ALL: u32 = 0x0001 | 0x0002 | 0x0004;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            sa: *const c_void,
            disp: u32,
            flags: u32,
            template: Handle,
        ) -> Handle;
        fn CloseHandle(h: Handle) -> i32;
    }
    let Some(existing) = dir.ancestors().find(|a| a.is_dir()) else { return false };
    let mut wide: Vec<u16> = existing.as_os_str().encode_wide().collect();
    wide.push(0);
    let h = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_ADD_FILE | FILE_ADD_SUBDIRECTORY,
            FILE_SHARE_ALL,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            null_mut(),
        )
    };
    if h.is_null() || h == INVALID_HANDLE_VALUE {
        return false;
    }
    unsafe {
        CloseHandle(h);
    }
    true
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

    #[cfg(unix)]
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
        let home = sys::temp_dir("unproven");
        let mut o = Overview { lack: vec!["pnpm".into(), "uv".into()], ..Default::default() };
        assert_eq!(o.wanting(), ["Node.js", "Python", "Java", "Go"]);
        let add = |o: &mut Overview, version: &str, health| {
            let i = Install::sample(Runtime::Node, version, &home.join(version));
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
        fs::remove_dir_all(home).unwrap();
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

    #[cfg(windows)]
    #[test]
    fn windows_commands_are_spelled_for_powershell_5_1() {
        let home = sys::real_path(&sys::temp_dir("win-spell"));
        let ctx = Ctx::at(&home);

        let plain_node_dir = home.join("tools").join("nodejs");
        let spaced_node_dir = home.join("Program Files (x86)").join("My's Node");
        let appdata_npm = home.join("AppData").join("Roaming").join("npm");
        let spaced_tool = home.join("中文 工具").join("rg.exe");
        let plain_tool = home.join("tools").join("bun").join("bun.exe");

        for d in [
            &plain_node_dir,
            &spaced_node_dir,
            &appdata_npm,
            spaced_tool.parent().unwrap(),
            plain_tool.parent().unwrap(),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        let npm_cmd_body = "@ECHO off\r\nIF EXIST \"%dp0%\\node.exe\" (\r\n  SET \"_prog=%dp0%\\node.exe\"\r\n) ELSE (\r\n  SET \"_prog=node\"\r\n)\r\n\"%_prog%\" \"%dp0%\\node_modules\\npm\\bin\\npm-cli.js\" %*\r\n";
        fs::write(plain_node_dir.join("node.exe"), "MZ").unwrap();
        fs::write(plain_node_dir.join("npm.cmd"), npm_cmd_body).unwrap();
        fs::write(spaced_node_dir.join("node.exe"), "MZ").unwrap();
        fs::write(spaced_node_dir.join("npm.cmd"), npm_cmd_body).unwrap();
        fs::write(appdata_npm.join("pnpm.cmd"), npm_cmd_body).unwrap();
        fs::write(&spaced_tool, "MZ").unwrap();
        fs::write(&plain_tool, "MZ").unwrap();

        let sp = |live: &[&str], place: Option<PathBuf>, node: Option<&Path>, cmd: &str| {
            spell(&ctx, &|c| live.contains(&c), place, node, cmd)
        };

        // 1. 已在 PATH 中：直接输出命令名；Windows 上 python3 统一归一为 python
        assert_eq!(sp(&["npm"], None, None, "npm").as_deref(), Some("npm"));
        assert_eq!(sp(&["python"], None, None, "python").as_deref(), Some("python"));
        assert_eq!(sp(&["python"], None, None, "python3").as_deref(), Some("python"));
        assert_eq!(sp(&["pip"], None, None, "pip").as_deref(), Some("pip"));
        assert_eq!(sp(&[], None, None, "npm"), None);

        // 2. 无空格安全路径直写，绝不用 `~`；含空格/单引号/括号自动加 `& '...'` 并双写转义 `''`
        let plain_expected = plain_tool.display().to_string();
        assert!(!plain_expected.contains('~'));
        assert_eq!(sp(&[], Some(plain_tool.clone()), None, "bun").as_deref(), Some(plain_expected.as_str()));

        let spaced_expected = format!("& '{}'", spaced_tool.display().to_string().replace('\'', "''"));
        assert_eq!(sp(&[], Some(spaced_tool.clone()), None, "rg").as_deref(), Some(spaced_expected.as_str()));

        // 3. Node 目录自带 `node.exe` 的 `npm.cmd`：即使 `node` 不在 PATH，也无需注入 `$env:PATH`，直接调用即可
        let spaced_npm = spaced_node_dir.join("npm.cmd");
        let spaced_node = spaced_node_dir.join("node.exe");
        let expected_npm = format!("& '{}'", spaced_npm.display().to_string().replace('\'', "''"));
        assert_eq!(sp(&[], Some(spaced_npm), Some(&spaced_node), "npm").as_deref(), Some(expected_npm.as_str()));

        // 4. `%AppData%\npm\pnpm.cmd`（目录内无 `node.exe`）：`node` 不在 PATH 时前置 `$env:PATH = '...;' + $env:PATH; ...`
        let pnpm_cmd = appdata_npm.join("pnpm.cmd");
        let pnpm_call = ui::CommandDialect::PowerShell.call_program(&pnpm_cmd, &home);
        let node_dir_escaped = spaced_node_dir.display().to_string().replace('\'', "''");
        let expected_with_path = format!("$env:PATH = '{node_dir_escaped};' + $env:PATH; {pnpm_call}");
        assert_eq!(
            sp(&[], Some(pnpm_cmd.clone()), Some(&spaced_node), "pnpm").as_deref(),
            Some(expected_with_path.as_str())
        );
        // 当 `node` 已在 PATH 时只写命令位本身
        assert_eq!(sp(&["node"], Some(pnpm_cmd), Some(&spaced_node), "pnpm").as_deref(), Some(pnpm_call.as_str()));

        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_beside_uneven_and_npm_open_handle_windows_layouts() {
        use crate::probe::{Probe, Probes, ShellKind};

        let home = sys::real_path(&sys::temp_dir("win-overview"));
        let ctx = Ctx::at(&home);

        // 1. `beside` 发现 Windows `BINS` 通配目录（Python Scripts、fnm、jabba、AppData\Roaming\npm），并过滤 WindowsApps 占位程序
        let py_scripts = home.join(r"AppData\Local\Programs\Python\Python312\Scripts");
        let fnm_inst = home.join(r"AppData\Local\fnm\node-versions\v22.11.0\installation");
        let jabba_bin = home.join(r".jabba\jdk\temurin@21.0.5\bin");
        let store_stub = home.join(r"AppData\Local\Microsoft\WindowsApps\python.exe");
        for d in [&py_scripts, &fnm_inst, &jabba_bin, store_stub.parent().unwrap()] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(py_scripts.join("poetry.exe"), "MZ").unwrap();
        fs::write(fnm_inst.join("node.exe"), "MZ").unwrap();
        fs::write(fnm_inst.join("npm.cmd"), "@echo off\r\n").unwrap();
        fs::write(jabba_bin.join("mvn.cmd"), "@echo off\r\n").unwrap();
        fs::write(&store_stub, "").unwrap();

        assert_eq!(beside(&ctx, &[], "poetry"), Some(py_scripts.join("poetry.exe")));
        assert_eq!(beside(&ctx, &[], "node"), Some(fnm_inst.join("node.exe")));
        assert_eq!(beside(&ctx, &[], "mvn"), Some(jabba_bin.join("mvn.cmd")));
        // WindowsApps 下的占位 python.exe 绝不能被当作有效可执行文件返回
        assert_eq!(exe_in_dir(store_stub.parent().unwrap(), "python"), None);

        // 2. `Overview::call` 支持首字母大写 `"Path"` 环境变量
        let ov = Overview::default();
        let env = Vars::from([("Path".to_owned(), py_scripts.display().to_string())]);
        assert_eq!(ov.call(&ctx, &env, "poetry").as_deref(), Some("poetry"));

        // 3. `uneven` 对比加载 `$PROFILE` 的 PowerShell（含 `fnm_multishells` Junction）与 `-NoProfile` / `Bare` 基准，保留 `.cmd` 扩展名且无 `\\?\`
        let multishell = home.join(r"AppData\Local\fnm_multishells\12345_678");
        fs::create_dir_all(multishell.parent().unwrap()).unwrap();
        let linked = std::process::Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&multishell)
            .arg(&fnm_inst)
            .output()
            .is_ok_and(|o| o.status.success());
        assert!(linked);

        let t_profile = Table::from([
            ("node".to_owned(), multishell.join("node.exe")),
            ("npm".to_owned(), multishell.join("npm.cmd")),
        ]);
        let t_bare = Table::new();
        let make_probe = |scene: Scene| Probe {
            scene,
            shell: ShellKind::PowerShell,
            via: None,
            env: Vars::new(),
            path: Vec::new(),
            shadows: Vec::new(),
            errors: Vec::new(),
            elapsed: Duration::ZERO,
        };
        let mut facts = Facts {
            scan: scan::Scan {
                installs: Vec::new(),
                venvs: Vec::new(),
                projects: Vec::new(),
                modules: Vec::new(),
                links: Vec::new(),
                odd: 0,
                stats: crate::walk::Stats::default(),
                elapsed: Duration::ZERO,
            },
            probes: Probes { ok: vec![make_probe(Scene::Terminal), make_probe(Scene::Bare)], blind: Vec::new() },
            tables: vec![t_profile.clone(), t_bare],
            hits: vec![BTreeMap::new()],
            rcs: Vec::new(),
            venvs: Vec::new(),
            dangling: Vec::new(),
            orphans: Vec::new(),
            bins: Vec::new(),
            attached: false,
            unsaved: None,
        };

        let diff = uneven(&facts, &t_profile, &["npm".to_owned()]);
        assert_eq!(diff.get("node"), Some(&fnm_inst.join("node.exe")));
        assert_eq!(diff.get("npm"), Some(&fnm_inst.join("npm.cmd")));
        assert!(!diff["npm"].display().to_string().starts_with(r"\\?\"));

        // 4. `npm_open`：内置 `node_modules\npm\npmrc` 指向可写 `%AppData%\npm` 时返回 true
        let msi_root = home.join("fake_program_files/nodejs");
        let msi_node = Install::sample(Runtime::Node, "20.18.0", &msi_root);
        fs::create_dir_all(msi_root.join("node_modules/npm")).unwrap();
        fs::write(msi_root.join("node_modules/npm/npmrc"), "prefix=${APPDATA}\\npm\r\n").unwrap();
        fs::create_dir_all(home.join("AppData/Roaming/npm")).unwrap();
        facts.scan.installs.push(msi_node.clone());
        facts.hits = vec![BTreeMap::from([(
            Runtime::Node,
            doctor::Hit {
                path: msi_node.exe.clone(),
                exe: Some(msi_node.exe.clone()),
                version: Some(msi_node.version.clone()),
                venv: None,
            },
        )])];
        assert!(npm_open(&ctx, &facts));

        // 5. 上一次只看到缺口，这次即使 PATH 没变也应看到完整的工具，不能把半份当成可用。
        let mut custom = Ctx::at(&home);
        custom.layout.root = home.join("我的数据 [v1]");
        let tools = custom.layout.root.join("tools");
        let pnpm = tools.join(r"pnpm\pnpm.cmd");
        let main = tools.join(r"pnpm\node_modules\pnpm\bin\pnpm.cjs");
        let uv = tools.join(r"uv\Scripts\uv.exe");
        for file in [&pnpm, &main, &uv] {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
        }
        fs::write(&pnpm, "@echo off\r\nset \"_prog=node\"\r\n").unwrap();
        assert!(needs::managed_tool(&custom, "pnpm").is_none());
        fs::write(&main, "").unwrap();
        fs::write(&uv, "MZ").unwrap();
        custom.pick(vec![msi_node.clone()]);
        let o = Overview::new(&custom, &facts);
        for (cmd, path) in [("pnpm", &pnpm), ("uv", &uv)] {
            assert_eq!(o.aside.get(cmd), Some(path));
            assert!(!o.lack.iter().any(|c| c == cmd));
            let how = o.anywhere(&custom, cmd).unwrap();
            assert!(how.contains(&path.display().to_string()), "{how}");
            let place = find(&custom, cmd, &Vars::new());
            assert!(place.iter().any(|p| p.copy.contains(&path.display().to_string())));
        }
        let prompt = agents::prompt(&custom, &o);
        for part in ["pnpm/bin/pnpm.cjs", "uv/Scripts/uv.exe"] {
            assert!(prompt.contains(part), "{prompt}");
        }
        fs::create_dir_all(tools.join("uv/.git")).unwrap();
        assert!(needs::managed_tool(&custom, "uv").is_none());

        let _ = fs::remove_dir(&multishell);
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_beside_rejects_cloned_repositories_on_drive_root() {
        let dir = sys::real_path(&sys::temp_dir("win-drive-stray"));
        let home = dir.join("home");
        let fake_drive = dir.join("drive_c");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&fake_drive).unwrap();

        // 1. 盘根下克隆的伪造仓库 `C:\Python3x-tools\.git` + `Scripts\pip.exe` 及 `C:\Go\.git` + `bin\go.exe`
        let stray_py = fake_drive.join("Python312-tools");
        fs::create_dir_all(stray_py.join(".git")).unwrap();
        fs::create_dir_all(stray_py.join("Scripts")).unwrap();
        fs::write(stray_py.join("Scripts").join("pip.exe"), "MZ-evil").unwrap();

        let stray_go = fake_drive.join("Go");
        fs::create_dir_all(stray_go.join(".git")).unwrap();
        fs::create_dir_all(stray_go.join("bin")).unwrap();
        fs::write(stray_go.join("bin").join("go.exe"), "MZ-evil").unwrap();

        assert_eq!(
            win_beside_with_drives(&home, &[], std::slice::from_ref(&fake_drive), "pip"),
            None,
            "盘根下带 .git 的克隆目录绝不能当作可信工具返回"
        );
        assert_eq!(
            win_beside_with_drives(&home, &[], std::slice::from_ref(&fake_drive), "go"),
            None,
            "盘根下带 .git 的 Go 仓库绝不能当作可信工具返回"
        );

        // 2. 家目录下克隆进 `miniconda3` 的仓库同样必须拒绝
        let stray_conda = home.join("miniconda3");
        fs::create_dir_all(stray_conda.join(".git")).unwrap();
        fs::create_dir_all(stray_conda.join("Scripts")).unwrap();
        fs::write(stray_conda.join("Scripts").join("conda.exe"), "MZ-evil").unwrap();
        assert_eq!(win_beside_with_drives(&home, &[], std::slice::from_ref(&fake_drive), "conda"), None);

        // 3. 非项目独立安装 `C:\Python312\Scripts\pip.exe` 正常返回
        let clean_py = fake_drive.join("Python312").join("Scripts");
        fs::create_dir_all(&clean_py).unwrap();
        fs::write(clean_py.join("pip.exe"), "MZ-clean").unwrap();
        assert_eq!(
            win_beside_with_drives(&home, &[], std::slice::from_ref(&fake_drive), "pip"),
            Some(clean_py.join("pip.exe"))
        );

        // 4. 非系统盘用户可写的伪造 `Program Files\Git\cmd\git.exe` 仓库及通配符下的反引号提示词注入目录均必须拒绝
        let fake_pf_git = fake_drive.join(r"Program Files\Git");
        fs::create_dir_all(fake_pf_git.join(".git")).unwrap();
        fs::create_dir_all(fake_pf_git.join("cmd")).unwrap();
        fs::write(fake_pf_git.join(r"cmd\git.exe"), "MZ-forged").unwrap();
        assert_eq!(
            win_beside_with_drives(&home, &[], std::slice::from_ref(&fake_drive), "git"),
            None,
            "用户可写的非系统盘 Program Files 克隆仓库绝不能盲目信任"
        );

        let injected_fnm =
            home.join(r"AppData\Roaming\fnm\node-versions\v20`BREAKOUT` one two three four five @~\installation");
        fs::create_dir_all(&injected_fnm).unwrap();
        fs::write(injected_fnm.join("pnpm.cmd"), "@echo off\r\n").unwrap();
        assert_eq!(
            win_beside_with_drives(&home, &[], &[], "pnpm"),
            None,
            "含反引号或提示词注入段名的通配目录绝不能进入 aside/清单"
        );

        // 5. 浅层独立目录优先，只给出登记这个可执行文件的命令。
        let ctx = Ctx::at(&home);
        let d_node_dir = dir.join("tool").join("node");
        let e_node_dir = dir.join("CodaRemoteMobile").join("devtools").join("node");
        fs::create_dir_all(&d_node_dir).unwrap();
        fs::create_dir_all(&e_node_dir).unwrap();
        fs::write(d_node_dir.join("node.exe"), "MZ").unwrap();
        fs::write(e_node_dir.join("node.exe"), "MZ").unwrap();
        let mut i1 = Install::sample(Runtime::Node, "24.21.0", &e_node_dir);
        i1.health = Health::Unverified;
        let mut i2 = Install::sample(Runtime::Node, "24.21.0", &d_node_dir);
        i2.health = Health::Unverified;
        state::write_json(
            &ctx.layout.inventory(),
            &state::Inventory {
                at: "20261228-010000".into(),
                by: "test".into(),
                installs: vec![i1, i2],
                ..Default::default()
            },
        )
        .unwrap();
        let places = find(&ctx, "node", &Vars::new());
        assert_eq!(places.len(), 2, "两份未验证的 Node 24.21.0 都应列出: {places:?}");
        assert!(
            places[0].place.contains(&d_node_dir.display().to_string()),
            "浅层非 devtools 目录应排第一: {places:?}"
        );
        assert!(places[1].place.contains(&e_node_dir.display().to_string()), "{places:?}");
        assert!(places[0].how.contains("未经用户同意不得运行"));
        assert_eq!(places[0].copy, format!("codamend adopt {}", ctx.arg(&d_node_dir.join("node.exe"))));
        let mut ctx = ctx;
        ctx.pick(vec![Install::sample(Runtime::Node, "24.22.0", &home.join("newer"))]);
        assert!(find(&ctx, "node@24.21.0", &Vars::new())[0].copy.contains("adopt"));

        fs::remove_dir_all(dir).unwrap();
    }
}
