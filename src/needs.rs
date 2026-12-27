//! 缺什么：项目声明要用、本机却没有的。
//!
//! 说错比不说更糟，AI 会照着去装。所以拿不准的一律不算缺：带条件的依赖、看不懂的版本写法、预发布版本。

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    model::{Health, Install, Runtime},
    pkgs::{self, Env, Kind, Pkg, is_name, normal},
    project, scan, sys, ui, venv,
    version::{Req, Version},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Miss {
    /// 没有要求的 Node、Python、Java、Go。
    Runtime,
    /// 没有项目用的包管理器。
    Tool,
    /// 有的依赖没装，或者装的版本不对。
    Deps,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Gap {
    pub kind: Miss,
    /// 缺的是什么。同一样东西在各个项目里写法相同，方便归到一起。
    pub what: String,
    pub text: String,
    /// 在 `dir` 里照抄就能补上，见 `here`；没有稳妥的命令就空着。
    pub fix: String,
    pub dir: PathBuf,
    /// 本机其实有，只是没有登记过，它在这里。
    #[serde(default)]
    pub spare: Option<PathBuf>,
}

impl Gap {
    /// 要不要先进到项目目录里。点了名装某一样东西的，在哪里运行都一样。
    pub fn here(&self) -> bool {
        self.kind == Miss::Deps || self.kind == Miss::Runtime && self.fix == "codamend install"
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Project {
    pub root: PathBuf,
    /// 它是哪个仓库的工作树；自己就是仓库的，和 `root` 一样。
    pub repo: PathBuf,
    /// 最近一次动它的时间。
    pub at: i64,
    /// 声明的运行时版本，例如 `Node.js 22`。
    pub uses: Vec<String>,
    pub gaps: Vec<Gap>,
}

/// 本机有什么，用来对照项目的要求。
pub struct Host<'a> {
    pub home: &'a Path,
    pub installs: &'a [Install],
    pub envs: &'a [Env],
    /// 现在怎么运行一个命令，见 `overview::spell`；没装是 `None`。
    pub call: &'a dyn Fn(&str) -> Option<String>,
    /// `npm install -g` 不需要 root。
    pub npm_open: bool,
    /// 终端里默认用的是哪一份。
    pub current: &'a BTreeMap<Runtime, PathBuf>,
    /// 已经接入，各个项目用哪一份由垫片挑。
    pub attached: bool,
}

/// 在一个项目里该用哪一份。
enum Fit<'a> {
    /// 直接写命令名就对。
    Plain,
    /// 默认的那份不合要求，要写明用这一份。
    This(&'a Install),
    /// 合要求的一份都没有，得先装上它。
    Wait(String),
}

impl Host<'_> {
    fn has(&self, cmd: &str) -> bool {
        (self.call)(cmd).is_some()
    }

    /// 命令照抄就能运行的写法。还没装的先照名字写，装上之后就能用了。
    fn line(&self, text: &str) -> String {
        let (cmd, rest) = text.split_once(' ').unwrap_or((text, ""));
        (self.call)(cmd).map_or_else(|| text.to_owned(), |cmd| format!("{cmd} {rest}"))
    }

    /// 几个版本并存的机器上，照默认的来会装出和项目不配的依赖。`able` 是版本之外的条件。
    fn fit(&self, rt: Runtime, root: &Path, dir: &Path, able: &dyn Fn(&Install) -> bool) -> Fit<'_> {
        let mut ups = dir.ancestors().take_while(|up| up.starts_with(root));
        let pin = ups.find_map(|up| project::in_dir(rt, up));
        let good = |i: &&Install| {
            i.runtime == rt && i.eligible() && pin.as_ref().is_none_or(|p| p.req.matches(rt, &i.version, false))
        };
        let live = |i: &Install| self.current.get(&rt) == Some(&i.exe);
        let best = self.installs.iter().filter(good).filter(|i| able(i)).max_by_key(|i| (live(i), &i.version));
        match (best, pin) {
            (Some(i), pin) if live(i) || self.attached && pin.is_some() => Fit::Plain,
            (Some(i), _) => Fit::This(i),
            (None, Some(pin)) if pin.fallback != Some(Req::Any) => Fit::Wait(format!("{} {}", rt.label(), pin.raw)),
            // 只是建议的，用默认的也行。
            (None, Some(_)) if self.current.contains_key(&rt) => Fit::Plain,
            (None, _) => Fit::Wait(rt.label().to_owned()),
        }
    }

    /// 用得上、本机却一份都没有的运行时。写明了版本的，另外已经说过。
    fn absent(&self, rt: Runtime, dir: &Path, gaps: &mut Vec<Gap>) {
        let what = rt.label().to_owned();
        let said = gaps.iter().any(|g| g.kind == Miss::Runtime && g.what.starts_with(&what));
        if !said && !self.installs.iter().any(|i| i.runtime == rt && i.eligible()) {
            let text = format!("要用 {what}，本机没有");
            let fix = format!("codamend install {}", rt.id());
            let gap = Gap { kind: Miss::Runtime, what, text, fix, dir: dir.to_owned(), spare: None };
            gaps.push(self.reuse(rt, |_| true, "要用", gap));
        }
    }

    /// 缺的运行时本机其实有，见 `spare`：改成登记它。
    fn reuse(&self, rt: Runtime, fits: impl Fn(&Version) -> bool, verb: &str, gap: Gap) -> Gap {
        let Some(i) = spare(self.installs, rt, fits) else { return gap };
        let text = format!("{verb} {}，本机有一份 {}，没有运行过，说不准来路", gap.what, i.version);
        let fix = format!("codamend adopt {}", ui::arg(&i.root, self.home));
        Gap { text, fix, spare: Some(i.root.clone()), ..gap }
    }
}

/// 本机其实有，只是没有登记过的。自己解压的 JDK 常常这样，再下载一份就重复了；
/// 没有运行过的程序要用户点头才能运行，所以也不能悄悄替用户登记。
pub fn spare(installs: &[Install], rt: Runtime, fits: impl Fn(&Version) -> bool) -> Option<&Install> {
    installs.iter().filter(|i| i.runtime == rt && idle(i) && fits(&i.version)).max_by_key(|i| &i.version)
}

/// 登记一下就能用。
pub fn idle(i: &Install) -> bool {
    i.owner.adoptable() && i.health == Health::Unverified
}

/// 这些目录里的 `package.json` 多半是示例、测试数据或构建产物，不是真的要装。
const ASIDE: &[&str] = &[
    "test",
    "tests",
    "__tests__",
    "e2e",
    "fixture",
    "fixtures",
    "example",
    "examples",
    "sample",
    "samples",
    "template",
    "templates",
    "demo",
    "demos",
    "bench",
    "benchmark",
    "benchmarks",
    "docs",
    "doc",
    "vendor",
    "third_party",
    "dist",
    "build",
    "out",
    "target",
    "public",
    "static",
];

/// 逐个项目对照。`dirs` 是盘点时见到的、放着声明文件的目录，`modules` 是有 `node_modules` 的目录。
///
/// 返回项目，和每个 `node_modules` 里有哪些是项目自己声明的。
pub fn survey(host: &Host, dirs: &[PathBuf], modules: &[PathBuf]) -> (Vec<Project>, Vec<Env>) {
    let known: HashSet<&Path> = dirs.iter().map(PathBuf::as_path).collect();
    let mut parts: BTreeMap<PathBuf, Vec<&Path>> = BTreeMap::new();
    for dir in dirs {
        let Some(root) = root_of(dir, host.home, &known) else { continue };
        let inner: Vec<_> = dir.strip_prefix(&root).unwrap_or(dir).components().map(|c| c.as_os_str()).collect();
        if inner.len() <= 3 && !inner.iter().any(|name| ASIDE.iter().any(|a| *name == *a)) {
            parts.entry(root).or_default().push(dir);
        }
    }
    let mut found: Found = modules.iter().map(|dir| (dir.clone(), BTreeMap::new())).collect();
    let mut projects: Vec<Project> = parts
        .into_iter()
        .map(|(root, parts)| {
            let (mut uses, mut gaps) = (BTreeSet::new(), Vec::new());
            for dir in &parts {
                runtimes(host, dir, &mut uses, &mut gaps);
                build_tools(host, dir, &mut gaps);
                python(host, &root, dir, &mut gaps);
            }
            node(host, &root, &parts, &mut found, &mut gaps);
            // 几个子目录缺同一样东西，说一次就够。
            let mut said = BTreeSet::new();
            gaps.retain(|g| said.insert((g.what.clone(), (g.kind == Miss::Deps).then(|| g.dir.clone()))));
            let (at, repo) = (touched(&root, &parts), repo_of(&root));
            Project { at, repo, uses: uses.into_iter().collect(), gaps, root }
        })
        .collect();
    group_backups(&mut projects);
    projects.sort_by_key(|p| std::cmp::Reverse(p.at));
    let env = |(root, named): (PathBuf, BTreeMap<String, String>)| {
        let count = pkgs::modules(&root.join("node_modules")).len();
        let pkg = |(name, version)| Pkg { name, version, direct: true, size: 0, shared: false };
        let pkgs = named.into_iter().map(pkg).collect();
        Env { count, ..Env::new(Kind::Modules, Runtime::Node, root, pkgs) }
    };
    (projects, found.into_iter().map(env).filter(|e| e.count > 0).collect())
}

/// 备份盘里按原来的完整路径存着的（`/backup/daily.3/home/u/shop`），算作原来那个项目的副本。
/// 轮换着留很多份的，不归到一起会把真正在做的项目淹没。
fn group_backups(projects: &mut [Project]) {
    let repos: HashMap<PathBuf, PathBuf> = projects.iter().map(|p| (p.root.clone(), p.repo.clone())).collect();
    for p in projects {
        let mut rest = p.root.components();
        rest.next();
        let ups = std::iter::from_fn(|| rest.next().map(|_| Path::new("/").join(rest.as_path())));
        if let Some(origin) = ups.filter_map(|path| repos.get(&path)).next() {
            p.repo.clone_from(origin);
        }
    }
}

/// 有 `node_modules` 的目录 → 里面由项目声明的包和版本。
type Found = BTreeMap<PathBuf, BTreeMap<String, String>>;

/// 目录属于哪个项目：最近的 git 仓库；没有用 git 的，取最外层那个有声明文件的目录。
fn root_of(dir: &Path, home: &Path, known: &HashSet<&Path>) -> Option<PathBuf> {
    // 家目录有人也用 git 管，那是配置文件的仓库，不是项目。
    let ups = || dir.ancestors().take_while(|up| !home.starts_with(up));
    let repo = ups().find(|up| up.join(".git").exists());
    repo.or_else(|| ups().filter(|up| known.contains(up)).last()).map(Path::to_owned)
}

/// 工作树里的一个文件，换成它在主仓库里的位置；不在工作树里的不变。
pub fn in_repo(file: &Path) -> PathBuf {
    let Some(root) = file.ancestors().find(|up| up.join(".git").exists()) else { return file.to_owned() };
    repo_of(root).join(file.strip_prefix(root).unwrap_or(file))
}

/// git 的工作树都算同一个仓库。AI 代理喜欢一件事开一个，不归到一起，一个项目会变成几十个。
fn repo_of(root: &Path) -> PathBuf {
    let text = sys::read_text(&root.join(".git")).unwrap_or_default();
    // 主仓库也可能是裸的，没有 `.git` 这一层。
    let main = text.trim().strip_prefix("gitdir: ").and_then(|dir| dir.split_once("/worktrees/"));
    main.map_or_else(|| root.to_owned(), |(main, _)| main.strip_suffix("/.git").unwrap_or(main).into())
}

/// 最近一次动它的时间：提交、切换分支、增删文件都算。
fn touched(root: &Path, parts: &[&Path]) -> i64 {
    let git = [".git/index", ".git/HEAD", ".git/logs/HEAD"].map(|name| root.join(name));
    let dirs = parts.iter().map(|p| p.to_path_buf()).chain([root.to_owned()]);
    git.into_iter().chain(dirs).filter_map(|p| sys::mtime(&p)).max().unwrap_or(0)
}

fn runtimes(host: &Host, dir: &Path, uses: &mut BTreeSet<String>, gaps: &mut Vec<Gap>) {
    for (rt, pin) in project::pins(dir) {
        let fits = |i: &Install| {
            let ok = |req: &Req| req.matches(rt, &i.version, false);
            // 退路是“任意版本”的只是建议，不能算满足了要求。
            i.runtime == rt
                && i.eligible()
                && (ok(&pin.req) || pin.fallback.as_ref().is_some_and(|f| *f != Req::Any && ok(f)))
        };
        let what = format!("{} {}", rt.label(), pin.raw);
        if !host.installs.iter().any(fits) {
            let top = host.installs.iter().filter(|i| i.runtime == rt && i.eligible()).map(|i| &i.version).max();
            let have = top.map_or("本机没有".to_owned(), |v| format!("本机最高是 {v}"));
            let verb = if pin.fallback == Some(Req::Any) { "建议用" } else { "要用" };
            // 写明版本的，在哪里运行都一样。
            let number = pin.raw.strip_prefix('v').unwrap_or(&pin.raw);
            let exact = number.starts_with(|c: char| c.is_ascii_digit())
                && number.chars().all(|c| c.is_ascii_digit() || c == '.');
            let fix = if exact { format!("codamend install {}@{number}", rt.id()) } else { "codamend install".into() };
            let text = format!("{verb} {what}，{have}");
            let gap = Gap { kind: Miss::Runtime, what: what.clone(), text, fix, dir: dir.to_owned(), spare: None };
            gaps.push(host.reuse(rt, |v| pin.req.matches(rt, v, false), verb, gap));
        }
        uses.insert(what);
    }
}

/// 项目要用、本机没有的包管理器。
fn tool(host: &Host, cmd: &str, why: &str, dir: &Path) -> Option<Gap> {
    let what = label(cmd).to_owned();
    let gap = || Gap {
        kind: Miss::Tool,
        text: format!("{why}要用 {what}，本机没有"),
        fix: get(host, cmd),
        dir: dir.to_owned(),
        what: what.clone(),
        spare: None,
    };
    (!host.has(cmd)).then(gap)
}

fn label(cmd: &str) -> &str {
    match cmd {
        "mvn" => "Maven",
        "gradle" => "Gradle",
        "yarn" => "Yarn",
        "poetry" => "Poetry",
        "bun" => "Bun",
        other => other,
    }
}

/// 装上一个包管理器的命令。Maven 和 Gradle 各个系统的装法不同，还会顺带装一份 Java，不替用户决定。
pub fn get(host: &Host, cmd: &str) -> String {
    match cmd {
        "pnpm" | "yarn" | "bun" => match (host.has("npm"), host.npm_open) {
            (false, _) => String::new(),
            (_, true) => host.line(&format!("npm install -g {cmd}")),
            (_, false) => host.line(&format!("npm install -g {HOME_PREFIX} {cmd}")),
        },
        "uv" | "poetry" | "pipenv" if host.has("pipx") => host.line(&format!("pipx install {cmd}")),
        "poetry" | "pipenv" if host.has("uv") => host.line(&format!("uv tool install {cmd}")),
        "uv" => "curl -LsSf https://astral.sh/uv/install.sh | sh".into(),
        _ => String::new(),
    }
}

/// 系统自带的 Node，全局目录只有 root 能写，改装到自己的家目录里。
const HOME_PREFIX: &str = "--prefix ~/.local";

/// 可以替用户直接运行的安装命令：不提问，也不改启动脚本。
const SIMPLE: &[&str] = &[
    "npm install -g pnpm",
    "npm install -g yarn",
    "npm install -g bun",
    "pipx install uv",
    "pipx install poetry",
    "pipx install pipenv",
    "uv tool install poetry",
    "uv tool install pipenv",
];

pub fn simple(fix: &str) -> bool {
    SIMPLE.contains(&fix.replacen(&format!("{HOME_PREFIX} "), "", 1).as_str())
}

fn build_tools(host: &Host, dir: &Path, gaps: &mut Vec<Gap>) {
    let has = |name: &str| dir.join(name).exists();
    // 多模块的构建，子目录用的是上级的包装脚本。
    let wrapped = |name: &str| dir.ancestors().take(4).any(|up| up.join(name).exists());
    if has("pom.xml") && !wrapped("mvnw") {
        gaps.extend(tool(host, "mvn", "", dir));
    }
    if (has("build.gradle") || has("build.gradle.kts")) && !wrapped("gradlew") {
        gaps.extend(tool(host, "gradle", "", dir));
    }
}

/// 依赖分几种情况说：一个都没装、缺几个、版本不对。
#[derive(Default)]
struct Tally {
    total: usize,
    missing: BTreeSet<String>,
    wrong: BTreeSet<String>,
    /// 只在开发时用的有几个，其中缺几个。
    dev: (usize, usize),
}

impl Tally {
    fn check(&mut self, rt: Runtime, name: &str, spec: &str, version: Option<&str>) {
        self.total += 1;
        let shown = || if is_name(name) { name.to_owned() } else { "一个名字不正常的包".into() };
        match version {
            None => _ = self.missing.insert(shown()),
            Some(version) if !fits(rt, spec, version) => {
                // 声明是别人写的，会原样显示出来，也会被 AI 读到。
                let odd = |c: char| !(c.is_ascii_alphanumeric() || " .<>=!~^|*,+-".contains(c));
                let spec = if spec.len() > 40 || spec.contains(odd) { "别的版本" } else { spec };
                _ = self.wrong.insert(format!("{} 要 {spec}，装的是 {version}", shown()));
            }
            Some(_) => {}
        }
    }

    /// 用 `npm install --omit=dev` 装的：开发时用的一个没有，别的都在。那是故意的，不算缺。
    fn omit_dev(&mut self) {
        let (all, gone) = self.dev;
        if all > 0 && all < self.total && gone == all && self.missing.len() == all {
            self.missing.clear();
        }
    }

    fn text(&self, lead: &str) -> Option<String> {
        let list = |set: &BTreeSet<String>| {
            let more = if set.len() > 4 { format!(" 等 {} 个", set.len()) } else { String::new() };
            set.iter().take(4).cloned().collect::<Vec<_>>().join("、") + &more
        };
        let mut parts = Vec::new();
        if self.total > 0 && self.missing.len() == self.total {
            parts.push(format!("{lead}依赖还没装，共 {} 个", self.total));
        } else if !self.missing.is_empty() {
            parts.push(format!("{lead}依赖里还缺 {}", list(&self.missing)));
        }
        if !self.wrong.is_empty() {
            parts.push(format!("版本不符：{}", list(&self.wrong)));
        }
        (!parts.is_empty()).then(|| parts.join("；"))
    }
}

/// 装着的版本是否满足声明。看不懂写法的、装着预发布版本的，都算满足。
pub fn fits(rt: Runtime, spec: &str, version: &str) -> bool {
    // `npm:别的包@1`、`user/repo#v2`、网址和路径里的数字，都不是这个包的版本。
    if spec.contains([':', '/', '#']) {
        return true;
    }
    let req = if rt == Runtime::Node { Req::parse_npm(rt, spec) } else { Req::parse_python(spec) };
    let (Some(req), Some(have)) = (req, Version::parse(rt, version)) else { return true };
    have.pre.is_some() || version.contains('!') || req.matches(rt, &have, true)
}

/// 锁文件和它的包管理器。
const LOCKS: &[(&str, &str)] = &[
    ("pnpm-lock.yaml", "pnpm"),
    ("yarn.lock", "yarn"),
    ("bun.lock", "bun"),
    ("bun.lockb", "bun"),
    ("package-lock.json", "npm"),
    ("npm-shrinkwrap.json", "npm"),
];

fn package(dir: &Path) -> Option<Value> {
    serde_json::from_str(&sys::read_text(&dir.join("package.json"))?).ok()
}

/// 一个 `package.json` 的依赖怎么装。
struct Plan {
    /// 在哪个目录里运行。
    at: PathBuf,
    /// 本机要先有的包管理器；自带的、`npx` 临时取来的，不用先装。
    tool: Option<&'static str>,
    how: String,
}

fn plan(root: &Path, dir: &Path) -> Plan {
    let ups = || dir.ancestors().take_while(|up| up.starts_with(root));
    let locked = |up: &Path| LOCKS.iter().any(|(name, _)| up.join(name).exists());
    // 有自己的锁文件，或者没有哪个工作区包括它，就是一个独立的项目。
    let hub = ups().skip(1).find(|up| covers(up, dir)).filter(|_| !locked(dir));
    let at = hub.unwrap_or(dir);
    let field = ups().find_map(|up| Some(package(up)?["packageManager"].as_str()?.to_owned())).unwrap_or_default();
    let (field, pinned) = field.split_once('@').unwrap_or((&field, ""));
    // 后面可能跟着校验值：`yarn@4.9.1+sha512.abc`。
    let pinned = pinned.split('+').next().unwrap_or_default();
    let digits = |c: char| c.is_ascii_alphanumeric() || ".-".contains(c);
    let pinned = Some(pinned).filter(|v| v.starts_with(|c: char| c.is_ascii_digit()) && v.chars().all(digits));
    let named = LOCKS.iter().map(|(_, cmd)| *cmd).find(|cmd| *cmd == field);
    // 换过包管理器的仓库里常常还留着原来的锁文件，写明了用谁就听它的。
    let found = LOCKS.iter().find(|(name, _)| at.join(name).exists()).map(|(_, cmd)| *cmd);
    let shared = at.join("pnpm-workspace.yaml").exists().then_some("pnpm");
    let cmd = named.or(found).or(shared).unwrap_or("npm");
    let major = pinned.and_then(|v| v.split('.').next()?.parse::<u32>().ok());
    let (tool, how) = match cmd {
        "npm" => (None, "npm install".to_owned()),
        "pnpm" => {
            // 新版 pnpm 不认旧格式的锁文件，会丢开它重新挑一遍版本。
            let lock = head(&at.join("pnpm-lock.yaml"), "lockfileVersion:");
            let old = match lock.trim_matches(['\'', '"']).split('.').next() {
                Some("5") => Some("7"),
                Some("6") => Some("8"),
                _ => None,
            };
            let old = old.map(|old| pinned.filter(|_| major.is_some_and(|m| m < 9)).unwrap_or(old));
            old.map_or((Some("pnpm"), "pnpm install".into()), |v| (None, format!("npx -y pnpm@{v} install")))
        }
        "yarn" => {
            let lock = head(&at.join("yarn.lock"), "  version:");
            let bundled = ups().find_map(|up| {
                let path = head(&up.join(".yarnrc.yml"), "yarnPath:");
                let path = path.trim_matches(['\'', '"']);
                let plain = path.starts_with(".yarn/") && path.chars().all(|c| digits(c) || "/_".contains(c));
                (plain && up.join(path).is_file()).then(|| relative(&up.join(path), at))
            });
            // 2 起不再发布成 `yarn` 这个包，装来的 1.x 见到新格式的锁文件就不干了。
            let modern = major.is_some_and(|m| m > 1) || major.is_none() && !lock.is_empty();
            match (bundled, modern) {
                (Some(own), _) => (None, format!("node {own} install")),
                (None, true) => {
                    let newest = if lock.parse::<u32>().is_ok_and(|v| v < 8) { "3" } else { "4" };
                    (None, format!("npx -y @yarnpkg/cli-dist@{} install", pinned.unwrap_or(newest)))
                }
                (None, false) => (Some("yarn"), "yarn install".into()),
            }
        }
        cmd => (Some(cmd), format!("{cmd} install")),
    };
    Plan { at: at.to_owned(), tool, how }
}

/// 在 `from` 里运行时，这个文件怎么写。
fn relative(file: &Path, from: &Path) -> String {
    let shared = from.ancestors().position(|up| file.starts_with(up)).unwrap_or(0);
    let top = from.ancestors().nth(shared).unwrap_or(from);
    "../".repeat(shared) + &file.strip_prefix(top).unwrap_or(file).display().to_string()
}

/// 文件开头几行里，`key` 后面写着的内容。锁文件可能有几 MB，格式版本总在最前面。
fn head(file: &Path, key: &str) -> String {
    let text = sys::read_text(file).unwrap_or_default();
    let value = text.lines().take(12).find_map(|line| line.strip_prefix(key));
    value.unwrap_or_default().split(" #").next().unwrap_or_default().trim().to_owned()
}

/// 能不能用 `npm ci`：它会先清空 `node_modules`，锁文件和声明对不上时还会失败。`dirs` 是一起装的几个目录。
fn clean_install(at: &Path, dirs: &[&Path]) -> bool {
    let empty = |dir: &Path| fs::read_dir(dir.join("node_modules")).map_or(true, |mut dir| dir.next().is_none());
    let lock = ["npm-shrinkwrap.json", "package-lock.json"].iter().find_map(|name| sys::read_text(&at.join(name)));
    let Some(lock) = lock.and_then(|text| serde_json::from_str::<Value>(&text).ok()) else { return false };
    let lists = ["dependencies", "devDependencies", "optionalDependencies"];
    let same = |dir: &Path| {
        let Some(doc) = package(dir) else { return false };
        let place = dir.strip_prefix(at).ok().and_then(Path::to_str).unwrap_or_default();
        if let Some(packages) = lock["packages"].as_object() {
            let none = Value::Object(Default::default());
            let list = |doc: &Value, key: &str| doc.get(key).filter(|v| v.is_object()).unwrap_or(&none).clone();
            return packages.get(place).is_some_and(|own| lists.iter().all(|key| list(own, key) == list(&doc, key)));
        }
        // 旧格式只列了装哪些，没有写各自的要求。
        let mut wanted = lists.iter().filter_map(|key| doc[*key].as_object()).flat_map(|list| list.keys());
        wanted.all(|name| lock["dependencies"].get(name).is_some())
    };
    [at].iter().chain(dirs).all(|dir| empty(dir) && same(dir))
}

/// `up` 的工作区里有没有写着 `dir`。
fn covers(up: &Path, dir: &Path) -> bool {
    let Some(place) = dir.strip_prefix(up).ok().and_then(Path::to_str) else { return false };
    let doc = package(up).unwrap_or_default();
    let list = doc["workspaces"].as_array().or_else(|| doc["workspaces"]["packages"].as_array());
    let mut list: Vec<String> = list.into_iter().flatten().filter_map(|v| v.as_str().map(str::to_owned)).collect();
    list.extend(yaml_list(&up.join("pnpm-workspace.yaml"), "packages:"));
    member(&list, place)
}

/// YAML 里最外层的一个列表，一行一项和写在方括号里的都认。
fn yaml_list(file: &Path, key: &str) -> Vec<String> {
    let text = sys::read_text(file).unwrap_or_default();
    let mut lines = text.lines().skip_while(|l| !l.starts_with(key));
    let first = lines.next().unwrap_or_default().strip_prefix(key).unwrap_or_default().trim();
    let clean = |item: &str| {
        let item = item.split(" #").next().unwrap_or_default();
        item.trim().trim_matches(['"', '\'']).to_owned()
    };
    if let Some(list) = first.strip_prefix('[') {
        return list.split(']').next().unwrap_or_default().split(',').map(clean).collect();
    }
    let inner = lines.filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'));
    inner.map_while(|l| l.trim_start().strip_prefix("- ")).map(clean).collect()
}

/// `packages/*`、`apps/**`、`!**/test` 这样的一组写法包不包括这个位置，后写的算数。
fn member(patterns: &[String], place: &str) -> bool {
    /// 把花括号展开。写法来自别人的仓库，几个长的连在一起就有上千万种，只要前面的一千种。
    fn expand(pattern: &str, depth: u8, out: &mut Vec<String>) {
        let parts = pattern.split_once('{').and_then(|(a, rest)| Some((a, rest.split_once('}')?)));
        let Some((lead, (list, tail))) = parts.filter(|_| depth < 3) else { return out.push(pattern.to_owned()) };
        for one in list.split(',') {
            if out.len() >= 1000 {
                return;
            }
            expand(&format!("{lead}{one}{tail}"), depth + 1, out);
        }
    }
    let every = |pattern: &str| {
        let mut out = Vec::new();
        expand(pattern, 0, &mut out);
        out
    };
    let place: Vec<&str> = place.split('/').collect();
    let part = |p: &&str, t: &&str| glob(p.as_bytes(), t.as_bytes(), |c| *c == b'*', |a, b| a == b);
    patterns.iter().filter(|pattern| pattern.len() < 4096).fold(false, |hit, pattern| {
        let (not, pattern) = pattern.strip_prefix('!').map_or((false, pattern.as_str()), |p| (true, p));
        let pattern = pattern.trim_start_matches("./").trim_end_matches('/');
        let whole = |p: &String| glob(&p.split('/').collect::<Vec<_>>(), &place, |p| *p == "**", part);
        if every(pattern).iter().any(whole) { !not } else { hit }
    })
}

/// 通配符匹配。写法来自别人的仓库，所以只回头到最近的一个通配符，写得再怪也很快。
fn glob<T>(pattern: &[T], text: &[T], star: impl Fn(&T) -> bool, same: impl Fn(&T, &T) -> bool) -> bool {
    let (mut p, mut t, mut back) = (0, 0, None);
    while t < text.len() {
        if pattern.get(p).is_some_and(&star) {
            back = Some((p, t));
            p += 1;
        } else if pattern.get(p).is_some_and(|one| same(one, &text[t])) {
            (p, t) = (p + 1, t + 1);
        } else if let Some((from, seen)) = back {
            (p, t, back) = (from + 1, seen + 1, Some((from, seen + 1)));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(star)
}

/// 用别的版本顶替了哪些包。写在这里的，装的和声明的本来就不一样。
fn overridden(at: &Path) -> String {
    let doc = package(at).unwrap_or_default();
    let lists = [&doc["overrides"], &doc["resolutions"], &doc["pnpm"]["overrides"]];
    let text = sys::read_text(&at.join("pnpm-workspace.yaml")).unwrap_or_default();
    let more = text.split_once("overrides:").map(|(_, rest)| rest.to_owned()).unwrap_or_default();
    lists.iter().filter(|v| v.is_object()).map(|v| v.to_string()).collect::<String>() + &more
}

fn node(host: &Host, root: &Path, parts: &[&Path], found: &mut Found, gaps: &mut Vec<Gap>) {
    // 同一个工作区里的几个子包，是一条命令一起装的。
    let mut tallies: BTreeMap<PathBuf, (Tally, Plan, Vec<&Path>)> = BTreeMap::new();
    let mut cache: HashMap<(PathBuf, String), Option<String>> = HashMap::new();
    for dir in parts {
        let Some(doc) = package(dir) else { continue };
        // 写在这里的，装不上也没关系。
        let spare = |name: &str| doc["optionalDependencies"].get(name).is_some();
        let list = |key: &str| -> Vec<(String, String, bool)> {
            let list = doc[key].as_object().into_iter().flatten().filter(|(name, _)| !spare(name));
            let dev = key == "devDependencies";
            list.filter_map(|(name, spec)| Some((name.clone(), spec.as_str()?.to_owned(), dev))).collect()
        };
        let deps = [list("dependencies"), list("devDependencies")].concat();
        if deps.is_empty() {
            continue;
        }
        host.absent(Runtime::Node, dir, gaps);
        let within = || dir.ancestors().take_while(|up| up.starts_with(root));
        let plan = plan(root, dir);
        let loose = overridden(&plan.at);
        let (tally, _, dirs) = tallies.entry(plan.at.clone()).or_insert_with(|| (Tally::default(), plan, Vec::new()));
        dirs.push(dir);
        // Yarn 的 PnP 不用 node_modules，也有人让 pnpm 装到别的目录，看不出装没装。
        let moved = |up: &Path| sys::read_text(&up.join(".npmrc")).is_some_and(|text| text.contains("modules-dir"));
        if within().any(|up| up.join(".pnp.cjs").exists() || moved(up)) {
            continue;
        }
        for (name, spec, dev) in deps {
            // 和 Node 一样逐级往上找。
            let version = dir.ancestors().take_while(|up| !host.home.starts_with(up)).find_map(|up| {
                let place = up.join("node_modules");
                let look = || place.join(&name).is_dir().then(|| pkgs::module(&place, &name).unwrap_or_default());
                let version = cache.entry((up.to_owned(), name.clone())).or_insert_with(look).clone()?;
                if let Some(list) = found.get_mut(up).filter(|_| is_name(&name) && !local(&place.join(&name))) {
                    list.insert(name.clone(), version.clone());
                }
                Some(version)
            });
            let spec = if loose.contains(&name) { "*" } else { &spec };
            tally.check(Runtime::Node, &name, spec, version.as_deref());
            if dev {
                tally.dev = (tally.dev.0 + 1, tally.dev.1 + usize::from(version.is_none()));
            }
        }
    }
    for (at, (mut tally, mut plan, dirs)) in tallies {
        tally.omit_dev();
        let Some(text) = tally.text("") else { continue };
        if let Some(cmd) = plan.tool {
            gaps.extend(tool(host, cmd, "", &at));
        }
        if plan.how == "npm install" && clean_install(&at, &dirs) {
            plan.how = "npm ci".into();
        }
        let line = host.line(&plan.how);
        let (text, fix) = match host.fit(Runtime::Node, root, &at, &|_| true) {
            Fit::Plain => (text, line),
            Fit::This(i) => {
                let bin = ui::arg(i.bin(), host.home);
                let how = if plan.how.starts_with("node ") {
                    // 自带的 Yarn 要用这一份 Node 来跑，不是终端里默认的那份。
                    format!("$PATH {}", plan.how)
                } else {
                    // 包管理器可能装在另一个目录里，原来写着的也要留着。
                    line.strip_prefix("PATH=").map_or_else(|| format!("$PATH {line}"), str::to_owned)
                };
                let how = how.strip_prefix(&format!("{bin}:")).unwrap_or(&how);
                (text, format!("PATH={bin}:{how}"))
            }
            Fit::Wait(first) => (format!("{text}；先装上 {first}"), String::new()),
        };
        gaps.push(Gap { kind: Miss::Deps, what: "Node 依赖".into(), text, fix, dir: at, spare: None });
    }
}

/// 链接到仓库里另一个子项目的，不是装来的包。pnpm、bun 的链接指向的还是某个 `node_modules`。
fn local(place: &Path) -> bool {
    let linked = place.symlink_metadata().is_ok_and(|m| m.is_symlink());
    let real = || fs::canonicalize(place).unwrap_or_default();
    linked && !real().components().any(|c| c.as_os_str() == "node_modules")
}

/// Poetry 用来区分各个项目的 8 个字符：项目真实路径的 SHA-256，写成 base64 取开头。
fn poetry_mark(dir: &Path) -> String {
    const SET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let hash = Sha256::digest(dir.as_os_str().as_encoded_bytes());
    let bits = hash.iter().take(6).fold(0u64, |bits, byte| bits << 8 | u64::from(*byte));
    (0..8).map(|i| char::from(SET[(bits >> (42 - 6 * i) & 63) as usize])).collect()
}

/// 有的工具把各个项目的虚拟环境集中放在别处，要按它们自己的规矩对上。对不上就会说“还没有虚拟环境”，
/// AI 又会去建一个。
fn stored<'a>(host: &'a Host, dir: &Path) -> Vec<&'a Env> {
    // Poetry 的环境叫 `名字-标记-py3.12`。
    let mark = format!("-{}-py", poetry_mark(dir));
    // pyenv 的虚拟环境，名字写在 `.python-version` 里。
    let pinned = sys::read_text(&dir.join(".python-version")).unwrap_or_default();
    let pinned = pinned.split_whitespace().next();
    let mine = |e: &&Env| {
        // Pipenv 和 virtualenvwrapper 在环境里记着项目的位置。
        if let Some(noted) = noted(e) {
            return noted == dir;
        }
        let name = e.root.file_name().and_then(OsStr::to_str);
        name.is_some_and(|n| n.contains(&mark)) || name.is_some() && name == pinned && pkgs::pooled(&e.root)
    };
    // 解压来的包里也可以有一个自称是这个项目的环境。工具自己的目录都在家目录里，名字以点开头。
    let genuine = |e: &&Env| {
        let first = e.root.strip_prefix(host.home).ok().and_then(|rest| rest.components().next());
        e.here || first.is_some_and(|dir| dir.as_os_str().as_encoded_bytes().starts_with(b"."))
    };
    host.envs.iter().filter(|e| e.kind == Kind::Venv && !e.foreign).filter(genuine).filter(mine).collect()
}

/// 环境里记着的项目位置。
fn noted(e: &Env) -> Option<PathBuf> {
    let text = sys::read_text(&e.root.join(".project"))?;
    Some(sys::noted_path(&text).unwrap_or_default())
}

/// 不专属于哪个项目的 Python：全局的、conda 的、单独放着的虚拟环境。
/// 里面依赖都齐全的话，项目多半就是用它跑的。
fn common(dir: &Path, e: &Env) -> bool {
    let beside = || project::is_marked(&e.root) || e.root.parent().is_some_and(project::is_marked);
    match e.kind {
        _ if e.foreign => false,
        Kind::Global | Kind::Conda => e.runtime == Runtime::Python,
        Kind::Venv => noted(e).is_none_or(|place| place == dir) && !beside(),
        _ => false,
    }
}

/// 项目目录里别的虚拟环境：名字不常见的、direnv、conda、PyPy 建的。
fn inside(e: &Env, dir: &Path) -> bool {
    let Ok(place) = e.root.strip_prefix(dir) else { return false };
    // tox、nox 的是拿来跑测试的，缺不缺都不说明什么。
    let testing = place.iter().next().is_some_and(|name| name == ".tox" || name == ".nox");
    let near = place.components().count() <= 3 && !testing;
    // 直接建在项目目录里的（`python -m venv .`），它的上级已经不在项目里了。
    let nested =
        || e.root.ancestors().skip(1).take_while(|up| up.starts_with(dir) && *up != dir).any(project::is_marked);
    near && matches!(e.kind, Kind::Venv | Kind::Conda) && !nested()
}

/// uv 的工作区：锁文件和虚拟环境都在最上面那一层。
fn hub(root: &Path, dir: &Path) -> Option<PathBuf> {
    let covers = |up: &&Path| {
        let Some(doc) = table(&up.join("pyproject.toml")) else { return false };
        let Some(space) = doc.get("tool").and_then(|t| t.get("uv")?.get("workspace")) else { return false };
        let list = |key: &str| -> Vec<String> {
            let list = space.get(key).and_then(|v| v.as_array()).into_iter().flatten();
            list.filter_map(|v| v.as_str().map(str::to_owned)).collect()
        };
        let place = dir.strip_prefix(up).ok().and_then(Path::to_str).unwrap_or_default();
        place.is_empty() || member(&list("members"), place) && !member(&list("exclude"), place)
    };
    dir.ancestors().take_while(|up| up.starts_with(root)).find(covers).map(Path::to_owned)
}

fn table(file: &Path) -> Option<toml::Table> {
    sys::read_text(file)?.parse().ok()
}

/// `environment.yml` 里写着的环境名。
fn conda_name(dir: &Path) -> Option<String> {
    let text = ["environment.yml", "environment.yaml"].iter().find_map(|name| sys::read_text(&dir.join(name)))?;
    let name = text.lines().find_map(|l| l.strip_prefix("name:"))?.split(" #").next()?.trim();
    Some(name.trim_matches(['"', '\'']).to_owned())
}

/// 一条 Python 依赖：(名字, 版本要求)。
type Want = (String, String);

fn python(host: &Host, root: &Path, dir: &Path, gaps: &mut Vec<Gap>) {
    let has = |name: &str| dir.join(name).exists();
    let doc = table(&dir.join("pyproject.toml")).unwrap_or_default();
    let tools = |name: &str| doc.get("tool").and_then(|t| t.get(name));
    // pixi 有自己的一套锁文件和环境。
    if has("pixi.toml") || tools("pixi").is_some() {
        return;
    }
    let hub = hub(root, dir);
    let at = hub.as_deref().unwrap_or(dir);
    let list = has("requirements.txt");
    // 依赖写在 Poetry 自己的格式里，只有它读得懂。
    let poetry = doc.get("project").is_none_or(|p| p.get("dependencies").is_none())
        && tools("poetry").is_some_and(|t| t.get("dependencies").is_some());
    let locked = if hub.is_some() || has("uv.lock") {
        Some("uv")
    } else if has("poetry.lock") || poetry && !list {
        Some("poetry")
    } else {
        has("Pipfile").then_some("pipenv")
    };
    let listed = || requirements(&dir.join("requirements.txt"), &mut HashSet::new());
    let listed = if locked.is_none() && list { listed() } else { None };
    if locked.is_none() && list && listed.is_none() {
        return;
    }
    let Some(wants) = listed.or_else(|| declared(dir)).filter(|w| !w.is_empty()) else { return };
    host.absent(Runtime::Python, dir, gaps);
    let tally = |env: &Env| {
        let mut have: HashMap<String, &str> = HashMap::new();
        env.usable().for_each(|p| _ = have.entry(normal(&p.name)).or_insert(&p.version));
        let mut tally = Tally::default();
        wants
            .iter()
            .for_each(|(name, spec)| tally.check(Runtime::Python, name, spec, have.get(&normal(name)).copied()));
        tally
    };
    let drifted = |e: &Env| match venv::inspect(&e.root)?.damage? {
        venv::Damage::Drift { now } => Some(now),
        venv::Damage::BaseMissing => None,
    };
    // 自带解释器的，原来那份 Python 没了就启动不了，也接不到别的上去。
    let dead = |e: &Env| {
        venv::carries(&e.root) && venv::inspect(&e.root).is_some_and(|v| v.damage == Some(venv::Damage::BaseMissing))
    };
    let whole = |e: &&Env| e.exe.is_some() && !dead(e) && drifted(e).is_none() && tally(e).text("").is_none();
    // 虚拟环境可能是链接，盘点时记的是真实路径。
    let places = dir.ancestors().take_while(|up| up.starts_with(root));
    let near = places.flat_map(|up| scan::VENVS.map(|name| up.join(name)).into_iter().chain([up.to_owned()]));
    let near: Vec<(PathBuf, PathBuf)> = near.filter_map(|spot| Some((fs::canonicalize(&spot).ok()?, spot))).collect();
    let mut own: Vec<&Env> = near.iter().filter_map(|(place, _)| host.envs.iter().find(|e| e.root == *place)).collect();
    own.extend(host.envs.iter().filter(|e| inside(e, dir)));
    own.extend(stored(host, dir));
    let named = conda_name(dir).map(|name| Path::new("envs").join(name));
    own.extend(
        host.envs.iter().filter(|e| e.kind == Kind::Conda && named.as_ref().is_some_and(|n| e.root.ends_with(n))),
    );
    // 换过 Python 版本的，会留下几个，取齐全的那个。
    let own = own.iter().copied().find(|e| whole(e)).or(own.first().copied());
    // 跟着仓库来的不能照着用，里面的 python 可以是任何程序。先挪开，再照没有的来，什么都不会丢。
    let alien = own.filter(|e| e.foreign && !whole(e) || dead(e));
    let own = own.filter(|_| alien.is_none());
    let venv = at.join(".venv");
    let text = match own {
        Some(env) if env.exe.is_none() => Some("虚拟环境打不开了，它靠的 Python 已经不在".to_owned()),
        Some(env) => match drifted(env) {
            Some(now) => Some(format!("虚拟环境不能用了，它靠的 Python 换成了 {now}，里面的包要重新接上")),
            None => tally(env).text(""),
        },
        None if host.envs.iter().filter(|e| common(dir, e)).any(|e| whole(&e)) => None,
        None if let Some(env) = alien => {
            let why = match env.foreign {
                true => "虚拟环境是提交在仓库里的，或者从别处搬来的，不能放心用",
                false => "虚拟环境打不开了，它靠的 Python 已经不在",
            };
            Some(format!("{why}，{} 个依赖要重新装", wants.len()))
        }
        None if venv.symlink_metadata().is_ok() => {
            Some(format!(".venv 不是能用的虚拟环境，{} 个依赖没装", wants.len()))
        }
        None => Some(format!("还没有虚拟环境，{} 个依赖没装", wants.len())),
    };
    let Some(text) = text else { return };
    if let Some(cmd) = locked {
        gaps.extend(tool(host, cmd, "", at));
    }
    let what = |uv: bool| if list { "-r requirements.txt".to_owned() } else { listed_by_hand(&doc, uv) };
    let (text, fix) = match (own, locked) {
        (Some(env), _) if env.exe.is_none() || drifted(env).is_some() => (text, "codamend rescue".to_owned()),
        // 容器里用 root 建的，在外面改不了。
        (Some(env), _) if !sys::can_write(&env.root) => {
            (format!("{text}。它归别的账户所有，这里改不了"), String::new())
        }
        (Some(env), None) => (text, fill(host, dir, env, &what)),
        (Some(_), Some(cmd)) => (text, sync(host, cmd, None, hub.is_some())),
        (None, cmd) => {
            let (first, fix) = create(host, root, dir, cmd, hub.is_some(), &what);
            let spot = |e: &Env| near.iter().find(|(place, _)| *place == e.root).map(|(_, spot)| spot.clone());
            // 直接建在项目目录里的没法挪，另外建一个 `.venv` 就是。
            let apart = |e: &&Env| !at.starts_with(&e.root);
            let old = alien.filter(apart).map(|e| spot(e).unwrap_or_else(|| e.root.clone()));
            // 占着 `.venv` 这个名字的不挪开，新的建不出来，或者会混进里面原有的东西。
            let made = ["-m venv ", "uv venv", "uv sync"].iter().any(|cmd| fix.contains(cmd));
            let old = old.or_else(|| (made && venv.symlink_metadata().is_ok()).then(|| venv.clone()));
            let aside = old.filter(|_| !fix.is_empty()).map_or_else(String::new, |old| aside(host, at, &old));
            (format!("{text}{first}"), aside + &fix)
        }
    };
    gaps.push(Gap { kind: Miss::Deps, what: "Python 依赖".into(), text, fix, dir: at.to_owned(), spare: None });
}

/// 在 `at` 里把 `old` 挪开的命令，后面还要接着写。
fn aside(host: &Host, at: &Path, old: &Path) -> String {
    let short = old.strip_prefix(at).ok().filter(|p| !p.to_string_lossy().starts_with('-')).unwrap_or(old);
    // 目标已经有了的话，`mv` 会把它放进那里面去。
    let mut free = format!("{}.old", short.display());
    while fs::symlink_metadata(at.join(&free)).is_ok() {
        free.push_str(".old");
    }
    let [from, to] = [short, Path::new(&free)].map(|p| ui::arg(p, host.home));
    format!("mv {from} {to} && ")
}

/// `pyproject.toml` 里的依赖怎么交给 pip。
///
/// 没有写怎么构建的只是一个普通目录，`pip install -e .` 常常会失败，把依赖逐个写出来才稳妥。
fn listed_by_hand(doc: &toml::Table, uv: bool) -> String {
    if doc.contains_key("build-system") {
        return "-e .".into();
    }
    // 只有 uv 能直接读它。
    if uv {
        return "-r pyproject.toml".into();
    }
    let list = doc.get("project").and_then(|p| p.get("dependencies")?.as_array());
    let list: Vec<&str> = list.into_iter().flatten().filter_map(|v| v.as_str()).collect();
    let clean = |s: &&str| !s.is_empty() && !s.starts_with('-') && s.chars().all(|c| c == ' ' || c.is_ascii_graphic());
    if list.is_empty() || !list.iter().all(clean) {
        return "-e .".into();
    }
    list.iter().map(|s| sys::quote(Path::new(s))).collect::<Vec<_>>().join(" ")
}

/// 往已有的虚拟环境里补装。
///
/// 一律写成 `python -m pip`：复制来的、改过名的项目里，`bin/pip` 指着的还是原来那个环境。
fn fill(host: &Host, dir: &Path, env: &Env, what: &dyn Fn(bool) -> String) -> String {
    let short = |path: &Path| ui::arg(path.strip_prefix(dir).unwrap_or(path), host.home);
    let exe = short(&venv::python(&env.root));
    if env.pkgs.iter().any(|p| p.name == "pip") {
        return format!("{exe} -m pip install {}", what(false));
    }
    // uv 建的环境里没有 pip。
    match (host.call)("uv") {
        Some(uv) => {
            let place = if env.root == dir { exe } else { short(&env.root) };
            format!("{uv} pip install --python {place} {}", what(true))
        }
        None => format!("{exe} -m ensurepip && {exe} -m pip install {}", what(false)),
    }
}

/// 照锁文件安装。`exe` 是默认的 Python 不合要求时该用的那一份，`all` 是把工作区里各个成员的都装上。
fn sync(host: &Host, cmd: &str, exe: Option<&str>, all: bool) -> String {
    let run = (host.call)(cmd).unwrap_or_else(|| cmd.to_owned());
    match (cmd, exe) {
        ("uv", _) => {
            let all = if all { " --all-packages" } else { "" };
            let exe = exe.map(|exe| format!(" --python {exe}")).unwrap_or_default();
            format!("{run} sync{all}{exe}")
        }
        ("poetry", Some(exe)) => format!("{run} env use {exe} && {run} install"),
        (_, None) => format!("{run} install"),
        (_, Some(exe)) => format!("{run} install --python {exe}"),
    }
}

/// 建一个虚拟环境，再把依赖装进去：(要先做什么, 命令)。
fn create(
    host: &Host,
    root: &Path,
    dir: &Path,
    locked: Option<&str>,
    all: bool,
    what: &dyn Fn(bool) -> String,
) -> (String, String) {
    let uv = (host.call)("uv").filter(|_| locked.is_none());
    let alone = uv.is_none() && locked.is_none();
    let fit = host.fit(Runtime::Python, root, dir, &|i| !alone || !i.lacks("no-venv"));
    // uv 会按项目写明的版本去找自己装的那几份。
    let by_itself = |i: &Install| i.owner.name == "uv" && (uv.is_some() || locked == Some("uv"));
    let exe = match &fit {
        Fit::This(i) if !by_itself(i) => Some(ui::arg(&i.exe, host.home)),
        _ => None,
    };
    let mut first = String::new();
    let fix = match (locked, uv, fit) {
        // uv 缺哪个版本会自己去装。
        (Some("uv"), ..) => sync(host, "uv", exe.as_deref(), all),
        (None, Some(uv), _) => {
            let exe = exe.map(|exe| format!(" --python {exe}")).unwrap_or_default();
            // 不写明装到哪里，就会装进终端里正激活着的另一个环境。
            format!("{uv} venv{exe} && {uv} pip install --python .venv {}", what(true))
        }
        (_, _, Fit::Wait(missing)) => match host.fit(Runtime::Python, root, dir, &|_| true) {
            Fit::Wait(_) => {
                first = format!("；先装上 {missing}");
                String::new()
            }
            // 版本是对的，只是建不了虚拟环境：Debian 把它拆成了单独的一个包。
            Fit::Plain if Path::new("/usr/bin/apt-get").exists() => {
                let (sudo, what) = (sys::sudo(), what(false));
                format!(
                    "{sudo}apt-get install -y python3-venv && python3 -m venv .venv && .venv/bin/python -m pip install {what}"
                )
            }
            _ => {
                first = "；本机的 Python 建不了虚拟环境，先装一份完整的".into();
                "codamend install python".into()
            }
        },
        (Some(cmd), ..) => sync(host, cmd, exe.as_deref(), all),
        _ => {
            let python = exe.unwrap_or_else(|| "python3".into());
            format!("{python} -m venv .venv && .venv/bin/python -m pip install {}", what(false))
        }
    };
    (first, fix)
}

/// `requirements.txt` 里的依赖，`-r` 引用的也算。`conda list -e` 导出的长得像，却不是给 pip 用的，不下结论。
///
/// `seen` 是已经读过的：几个文件可以互相引用，一行行都写着对方的话，读多少遍都读不完。
fn requirements(file: &Path, seen: &mut HashSet<PathBuf>) -> Option<Vec<Want>> {
    if seen.len() >= 50 || !seen.insert(sys::real_path(file)) {
        return None;
    }
    let text = sys::read_text(file)?.replace("\\\n", " ");
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.split(" #").next().unwrap_or_default().trim();
        if line.starts_with('#') {
            continue;
        }
        let conda =
            |line: &str| line.split_once('=').is_some_and(|(name, rest)| is_name(name) && !rest.starts_with('='));
        if conda(line) {
            return None;
        }
        let other = ["--requirement", "-r"].iter().find_map(|flag| line.strip_prefix(flag));
        match other.map(|other| other.trim_start_matches(['=', ' ', '\t']).trim()) {
            Some(other) => out.extend(requirements(&file.with_file_name(other), seen).unwrap_or_default()),
            None => out.extend(requirement(line)),
        }
    }
    Some(out)
}

/// `pandas[excel]>=2.2,<3  # 注释` → `("pandas", ">=2.2,<3")`。带条件的不一定该装，跳过。
fn requirement(line: &str) -> Option<Want> {
    let line = line.split(" #").next()?.split(" --").next()?.trim();
    if line.contains(';') {
        return None;
    }
    let end = line.find(|c: char| !(c.is_ascii_alphanumeric() || "._-".contains(c))).unwrap_or(line.len());
    let (name, rest) = line.split_at(end);
    let rest = rest.trim();
    let rest = if rest.starts_with('[') { rest.split_once(']')?.1.trim() } else { rest };
    // 直接写路径、网址、选项的都没有名字。
    let named = name.starts_with(|c: char| c.is_ascii_alphanumeric()) && !rest.starts_with([':', '/', '+', '\\']);
    let spec = if rest.starts_with('@') { "" } else { rest.trim_matches(['(', ')']) };
    named.then(|| (name.to_owned(), spec.to_owned()))
}

/// `pyproject.toml`、`Pipfile` 里的依赖。
fn declared(dir: &Path) -> Option<Vec<Want>> {
    // 除了这些，别的都是条件：`python = "<3.8"`、`sys_platform = "== 'win32'"`。
    const PLAIN: &[&str] = &[
        "version",
        "extras",
        "index",
        "source",
        "git",
        "url",
        "path",
        "file",
        "ref",
        "rev",
        "tag",
        "branch",
        "subdirectory",
        "editable",
        "develop",
        "allow-prereleases",
    ];
    let wants = |t: &toml::Table| -> Vec<Want> {
        let want = |(name, value): (&String, &toml::Value)| {
            let spec = match value {
                toml::Value::String(spec) => spec.clone(),
                toml::Value::Table(t) if t.keys().all(|key| PLAIN.contains(&key.as_str())) => {
                    t.get("version").and_then(|v| v.as_str()).unwrap_or_default().to_owned()
                }
                // 分几种情况写的，也说不准该装哪一个。
                _ => return None,
            };
            (name != "python").then(|| (name.clone(), spec))
        };
        t.iter().filter_map(want).collect()
    };
    if let Some(doc) = table(&dir.join("pyproject.toml")) {
        if let Some(list) = doc.get("project").and_then(|p| p.get("dependencies")?.as_array()) {
            return Some(list.iter().filter_map(|v| requirement(v.as_str()?)).collect());
        }
        if let Some(list) = doc.get("tool").and_then(|t| t.get("poetry")?.get("dependencies")?.as_table()) {
            return Some(wants(list));
        }
    }
    Some(wants(table(&dir.join("Pipfile"))?.get("packages")?.as_table()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(path: PathBuf, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// 每个项目一行：`目录：缺口…`。
    #[cfg(unix)]
    fn show(home: &Path, installs: &[Install], envs: &[Env], tools: &[&str], dirs: &[&str]) -> Vec<String> {
        let dirs: Vec<PathBuf> = dirs.iter().map(|d| home.join(d)).collect();
        let modules: Vec<PathBuf> = dirs.iter().filter(|d| d.join("node_modules").exists()).cloned().collect();
        // 写成 `bun=~/x/bun` 的，表示它不在 PATH 里。
        let call = |cmd: &str| {
            let pairs = tools.iter().map(|t| t.split_once('=').unwrap_or((t, t)));
            pairs.into_iter().find(|(name, _)| *name == cmd).map(|(_, how)| how.to_owned())
        };
        // 第一份是终端里默认用的。
        let current = installs.iter().rev().map(|i| (i.runtime, i.exe.clone())).collect();
        let (npm_open, attached) = (!tools.contains(&"系统的"), tools.contains(&"接入了"));
        let host = Host { home, installs, envs, call: &call, npm_open, current: &current, attached };
        let (projects, _) = survey(&host, &dirs, &modules);
        let mut out: Vec<String> = projects
            .iter()
            .map(|p| {
                let name = p.root.strip_prefix(home).unwrap().display();
                let gaps: Vec<_> = p.gaps.iter().map(|g| format!("{} → {}", g.text, g.fix)).collect();
                format!("{name}：{}", gaps.join(" | "))
            })
            .collect();
        out.sort();
        out
    }

    #[cfg(unix)]
    #[test]
    fn reports_missing_node_things_once_per_project() {
        let home = fs::canonicalize(sys::temp_dir("needs-node")).unwrap();
        let installs = [Install::sample(Runtime::Node, "22.3.0", &home.join("n"))];
        let module = |dir: &str, name: &str, version: &str| {
            put(
                home.join(dir).join("node_modules").join(name).join("package.json"),
                &format!(r#"{{"version":"{version}"}}"#),
            );
        };
        // 齐全的：依赖装在上级目录，预发布版本和看不懂的写法都不算缺。
        put(home.join("ok/.git/HEAD"), "");
        put(
            home.join("ok/package.json"),
            r#"{"devDependencies":{"vite":"^5.1.0","rc":"^19.0.0","mine":"workspace:*"}}"#,
        );
        put(home.join("ok/packages/a/package.json"), r#"{"dependencies":{"@s/x":"~1.2.0","alias":"npm:other@^9"}}"#);
        [("vite", "5.4.0"), ("rc", "19.0.0-rc.1"), ("mine", "0.0.1"), ("@s/x", "1.2.9"), ("alias", "1.0.0")]
            .iter()
            .for_each(|(n, v)| module("ok", n, v));
        // 缺的：版本不对、少一个；示例目录里的不管。
        put(home.join("bad/.git/HEAD"), "");
        put(home.join("bad/.nvmrc"), "24.1.0\n");
        put(home.join("bad/pnpm-lock.yaml"), "");
        put(home.join("bad/package.json"), r#"{"dependencies":{"axios":"^1.6.0","zod":"3"}}"#);
        put(home.join("bad/packages/b/package.json"), r#"{"dependencies":{"left":"1"}}"#);
        put(home.join("bad/examples/demo/package.json"), r#"{"dependencies":{"never":"1"}}"#);
        module("bad", "axios", "0.27.2");
        module("bad/packages/b", "left", "1.0.0");
        // 一个都没装。
        put(home.join("new/package.json"), r#"{"dependencies":{"a":"1","b":"2"},"engines":{"node":">=30"}}"#);
        let dirs = ["ok", "ok/packages/a", "bad", "bad/packages/b", "bad/examples/demo", "new"];
        let want = [
            "bad：要用 Node.js 24.1.0，本机最高是 22.3.0 → codamend install node@24.1.0 | 要用 pnpm，本机没有 → npm install -g pnpm | \
             依赖里还缺 zod；版本不符：axios 要 ^1.6.0，装的是 0.27.2；先装上 Node.js 24.1.0 → ",
            "new：建议用 Node.js >=30，本机最高是 22.3.0 → codamend install | 依赖还没装，共 2 个 → npm install",
            "ok：",
        ];
        assert_eq!(show(&home, &installs, &[], &["npm"], &dirs), want);
        // 怎么装、怎么运行，要看这台机器上的情况。
        let one = |tools: &[&str]| show(&home, &installs, &[], tools, &["bad"]).concat();
        assert!(one(&["npm", "系统的"]).contains("本机没有 → npm install -g --prefix ~/.local pnpm |"));
        assert!(one(&[]).contains("要用 pnpm，本机没有 →  |"), "没有 npm，这条命令就运行不了");
        // 默认的那份不合要求，装依赖时要带上合适的；接入之后由垫片挑。
        let two = [&installs[0], &Install::sample(Runtime::Node, "24.1.0", &home.join("n24"))].map(Clone::clone);
        let last = |installs: &[Install], tools: &[&str]| {
            let text = show(&home, installs, &[], tools, &["bad"]).concat();
            text.rsplit("→ ").next().unwrap().to_owned()
        };
        assert_eq!(last(&two, &["pnpm"]), "PATH=~/n24/bin:$PATH pnpm install");
        assert_eq!(last(&two, &["pnpm=PATH=~/x:$PATH pnpm"]), "PATH=~/n24/bin:~/x:$PATH pnpm install");
        assert_eq!(last(&two, &["pnpm=PATH=~/n24/bin:$PATH pnpm"]), "PATH=~/n24/bin:$PATH pnpm install");
        assert_eq!(last(&two, &["pnpm=~/x/pnpm", "接入了"]), "~/x/pnpm install");
        // 有一份合适的，只是没有登记过：不用再下载。随便哪个仓库里带着的不算。
        let mut idle = Install::sample(Runtime::Node, "24.1.0", &home.join("my node"));
        idle.health = Health::Unverified;
        let reuse =
            |idle: &Install| show(&home, &[installs[0].clone(), idle.clone()], &[], &["pnpm"], &["bad"]).concat();
        let why = "本机有一份 24.1.0，没有运行过，说不准来路";
        let want = format!("要用 Node.js 24.1.0，{why} → codamend adopt '{}'", idle.root.display());
        assert!(reuse(&idle).contains(&want), "{}", reuse(&idle));
        idle.owner.kind = crate::model::OwnerKind::Project;
        assert!(reuse(&idle).contains("→ codamend install node@24.1.0"));
        // 一份 Node 都没有的机器。
        assert!(show(&home, &[], &[], &[], &["new"])[0].contains("建议用 Node.js >=30，本机没有 → codamend install"));
        put(home.join("bare/package.json"), r#"{"dependencies":{"a":"1"}}"#);
        let bare = "bare：要用 Node.js，本机没有 → codamend install node | 依赖还没装，共 1 个；先装上 Node.js → ";
        assert_eq!(show(&home, &[], &[], &[], &["bare"]), [bare]);
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn node_packages_are_installed_the_way_the_repository_expects() {
        let home = fs::canonicalize(sys::temp_dir("needs-how")).unwrap();
        let installs = [Install::sample(Runtime::Node, "22.3.0", &home.join("n"))];
        let file = |path: &str, text: &str| put(home.join(path), text);
        let deps = r#"{"dependencies":{"a":"1"}}"#;
        let whole = |dirs: &[&str]| show(&home, &installs, &[], &["npm", "pnpm", "yarn", "npx"], dirs).concat();
        let last = |dir: &str| whole(&[dir]).rsplit("→ ").next().unwrap().to_owned();
        // Yarn 2 起不再发布成 `yarn` 这个包；自己带着 Yarn 的仓库用自己的那份。
        file("berry/package.json", deps);
        file("berry/yarn.lock", "# yarn lockfile v1\n\n\na@1:\n  version \"1.0.0\"\n");
        assert_eq!(last("berry"), "yarn install");
        for (version, want) in [("8", "4"), ("6", "3")] {
            file("berry/yarn.lock", &format!("# 说明\n\n__metadata:\n  version: {version}\n  cacheKey: 10\n"));
            assert_eq!(last("berry"), format!("npx -y @yarnpkg/cli-dist@{want} install"));
        }
        let field = r#"{"packageManager":"yarn@4.9.1+sha512.ab","dependencies":{"a":"1"}}"#;
        file("berry/package.json", field);
        assert_eq!(last("berry"), "npx -y @yarnpkg/cli-dist@4.9.1 install");
        file("berry/.yarnrc.yml", "yarnPath: .yarn/releases/yarn-4.9.1.cjs\n");
        assert_eq!(last("berry"), "npx -y @yarnpkg/cli-dist@4.9.1 install", "写着却没有这个文件");
        file("berry/.yarn/releases/yarn-4.9.1.cjs", "");
        assert_eq!(last("berry"), "node .yarn/releases/yarn-4.9.1.cjs install");
        // 旧格式的 pnpm 锁文件，新版 pnpm 会丢开它。写明了用哪个包管理器的，不看留下来的旧锁文件。
        file("old/package.json", deps);
        for (lock, want) in [("5.4", "npx -y pnpm@7"), ("'6.0'", "npx -y pnpm@8"), ("'9.0'", "pnpm")] {
            file("old/pnpm-lock.yaml", &format!("lockfileVersion: {lock}\n"));
            assert_eq!(last("old"), format!("{want} install"));
        }
        file("old/package.json", r#"{"packageManager":"npm@10.2.0","dependencies":{"a":"1"}}"#);
        assert_eq!(last("old"), "npm install");
        file("old/package.json", r#"{"packageManager":"pnpm@8.1.0; id","dependencies":{"a":"1"}}"#);
        file("old/pnpm-lock.yaml", "lockfileVersion: '6.0'\n");
        assert_eq!(last("old"), "npx -y pnpm@8 install", "写法不正常的不能带进命令里");
        // `npm ci` 会清空已经装好的，锁文件跟不上声明时还会失败。
        let lock = |own: &str| format!(r#"{{"lockfileVersion":3,"packages":{{"":{own},"node_modules/a":{{}}}}}}"#);
        file("ci/package.json", deps);
        file("ci/package-lock.json", &lock(deps));
        assert_eq!(last("ci"), "npm ci");
        file("ci/package-lock.json", &lock(r#"{"dependencies":{"b":"1"}}"#));
        assert_eq!(last("ci"), "npm install");
        file("ci/package-lock.json", &lock(deps));
        file("ci/node_modules/kept/package.json", "{}");
        assert_eq!(last("ci"), "npm install");
        file("ci/package-lock.json", r#"{"lockfileVersion":1,"dependencies":{"a":{"version":"1.0.0"}}}"#);
        fs::remove_dir_all(home.join("ci/node_modules")).unwrap();
        assert_eq!(last("ci"), "npm ci");
        // 只装了运行时要用的，是故意的。
        file("prod/package.json", r#"{"dependencies":{"a":"1"},"devDependencies":{"x":"1","y":"1"}}"#);
        file("prod/node_modules/a/package.json", r#"{"version":"1.0.0"}"#);
        assert_eq!(whole(&["prod"]), "prod：");
        file("prod/node_modules/x/package.json", r#"{"version":"1.0.0"}"#);
        assert_eq!(whole(&["prod"]), "prod：依赖里还缺 y → npm install");
        // 既在这里又写成可选的，装不上也没关系。
        file("prod/package.json", r#"{"dependencies":{"a":"1","y":"1"},"optionalDependencies":{"y":"1"}}"#);
        assert_eq!(whole(&["prod"]), "prod：");
        // 工作区里的在最上面装一次；工作区没有写着的，是独立的项目。
        file("mono/.git/HEAD", "");
        file("mono/package.json", r#"{"workspaces":["packages/*","!packages/old"]}"#);
        file("mono/package-lock.json", "{}");
        ["packages/a", "packages/b", "packages/old", "site"]
            .iter()
            .for_each(|dir| file(&format!("mono/{dir}/package.json"), deps));
        let dirs = ["mono", "mono/packages/a", "mono/packages/b", "mono/packages/old", "mono/site"];
        let dirs: Vec<PathBuf> = dirs.iter().map(|dir| home.join(dir)).collect();
        let call = |cmd: &str| Some(cmd.to_owned());
        let current = BTreeMap::from([(Runtime::Node, installs[0].exe.clone())]);
        let (home_, attached) = (home.as_path(), false);
        let host = Host {
            home: home_,
            installs: &installs,
            envs: &[],
            call: &call,
            npm_open: true,
            current: &current,
            attached,
        };
        let gaps = survey(&host, &dirs, &[]).0.remove(0).gaps;
        let places: Vec<_> = gaps.iter().map(|g| (g.dir.strip_prefix(home.join("mono")).unwrap(), &*g.fix)).collect();
        let want = ["", "packages/old", "site"].map(|dir| (Path::new(dir), "npm install"));
        assert_eq!(places, want);
        // 用别的版本顶替了的，和声明的不一样是应该的。
        file("pnpm/package.json", deps);
        file("pnpm/node_modules/a/package.json", r#"{"version":"2.0.0"}"#);
        file("pnpm/pnpm-workspace.yaml", "packages: ['x']\n");
        assert_eq!(whole(&["pnpm"]), "pnpm：版本不符：a 要 1，装的是 2.0.0 → pnpm install");
        file("pnpm/pnpm-workspace.yaml", "packages:\n  - x\noverrides:\n  a: 2.0.0\n");
        assert_eq!(whole(&["pnpm"]), "pnpm：");
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn workspace_patterns_work_like_the_package_managers_do() {
        let hit = |list: &[&str], place| member(&list.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(), place);
        assert!(hit(&["packages/*"], "packages/a") && !hit(&["packages/*"], "packages/a/b"));
        assert!(hit(&["./apps/**/"], "apps/a/b") && hit(&["**"], "x") && !hit(&["apps"], "apps/a"));
        assert!(hit(&["{apps,libs}/*-ui"], "libs/new-ui") && !hit(&["{apps,libs}/*-ui"], "libs/new"));
        assert!(!hit(&["packages/*", "!**/test"], "packages/test") && !hit(&[], "x"));
        // 别人仓库里写什么都有可能，不能因此卡住。
        let (hard, deep) =
            ("**/a*a*a*/".repeat(40) + "x", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/".repeat(60) + "y");
        assert!(!hit(&[&hard, &"{a,b}".repeat(60)], &deep));
        let many = format!("{{{}}}", (0..300).map(|n| n.to_string()).collect::<Vec<_>>().join(","));
        assert!(!hit(&[&many.repeat(3), &format!("{{a,b}}{}", "x".repeat(1 << 20))], "x") && hit(&[&many], "299"));
        assert_eq!(relative(Path::new("/r/.yarn/y.cjs"), Path::new("/r/a/b")), "../../.yarn/y.cjs");
    }

    #[cfg(unix)]
    #[test]
    fn reports_missing_python_things_and_how_to_get_them() {
        let home = fs::canonicalize(sys::temp_dir("needs-py")).unwrap();
        let env = |root: PathBuf, kind, list: &[(&str, &str)]| {
            fs::create_dir_all(&root).unwrap();
            let pkg = |(name, version): &(&str, &str)| Pkg {
                name: (*name).into(),
                version: (*version).into(),
                direct: true,
                size: 0,
                shared: false,
            };
            let pkgs: Vec<Pkg> = list.iter().chain(&[("pip", "24.0")]).map(pkg).collect();
            let exe = Some(root.join("bin/python"));
            Env { version: "3.12.1".into(), exe, reusable: true, ..Env::new(kind, Runtime::Python, root, pkgs) }
        };
        let all = "# 注释\nPyYAML>=6  # 说明\nscikit_learn[all]~=1.5.0 --hash=sha256:x\nwin; sys_platform == 'win32'\n-e .\n-rmore.txt  # 另一份\nx @ https://e.com/x.whl\n./local.whl\n";
        for dir in ["ok", "old", "none"] {
            put(home.join(dir).join("requirements.txt"), all);
            put(home.join(dir).join("more.txt"), "torch==2.1.0\n");
        }
        put(home.join("global/pyproject.toml"), "[project]\ndependencies = [\"six\"]\n");
        put(
            home.join("lock/pyproject.toml"),
            "[tool.poetry.dependencies]\npython = \"^3.10\"\nhttpx = \"^0.27\"\nmaybe = {version = \"1\", optional = true}\n",
        );
        put(home.join("lock/poetry.lock"), "");
        let whole = [("pyyaml", "6.0.2"), ("scikit-learn", "1.5.2"), ("torch", "2.1.0+cu118"), ("X", "1")];
        let envs = [
            env(home.join("ok/.venv"), Kind::Venv, &whole),
            env(
                home.join("old/.venv"),
                Kind::Venv,
                &[("pyyaml", "5.4"), ("scikit-learn", "1.5.0.post1"), ("torch", "2.1.0")],
            ),
            env(home.join("sys"), Kind::Global, &[("six", "1.17.0")]),
        ];
        let want = [
            "global：",
            "lock：要用 Poetry，本机没有 →  | 还没有虚拟环境，1 个依赖没装 → poetry install",
            "none：还没有虚拟环境，4 个依赖没装 → python3 -m venv .venv && .venv/bin/python -m pip install -r requirements.txt",
            "ok：",
            "old：依赖里还缺 x；版本不符：PyYAML 要 >=6，装的是 5.4 → .venv/bin/python -m pip install -r requirements.txt",
        ];
        let installs = [Install::sample(Runtime::Python, "3.12.1", &home.join("p"))];
        assert_eq!(show(&home, &installs, &envs, &[], &["ok", "old", "none", "global", "lock"]), want);
        let uv = show(&home, &installs, &envs, &["uv"], &["none"]);
        let uv_pip = "uv pip install --python .venv";
        assert!(uv[0].ends_with(&format!("→ uv venv && {uv_pip} -r requirements.txt")), "{uv:?}");
        // 项目写明的版本不是默认的那份，用错了建出来的环境就是错的。
        put(home.join("none/.python-version"), "3.10\n");
        let fix = |installs: &[Install], tools: &[&str], dir: &str| {
            let text = show(&home, installs, &[], tools, &[dir]).concat();
            text.rsplit("→ ").next().unwrap().to_owned()
        };
        let mut two = [&installs[0], &Install::sample(Runtime::Python, "3.10.4", &home.join("p10"))].map(Clone::clone);
        let pip = ".venv/bin/python -m pip install -r requirements.txt";
        assert_eq!(fix(&two, &[], "none"), format!("~/p10/bin/python3 -m venv .venv && {pip}"));
        let line = format!("uv venv --python ~/p10/bin/python3 && {uv_pip} -r requirements.txt");
        assert_eq!(fix(&two, &["uv"], "none"), line);
        assert_eq!(fix(&two, &["接入了"], "none"), format!("python3 -m venv .venv && {pip}"));
        let text = show(&home, &installs, &[], &[], &["none"]).concat();
        assert!(text.ends_with("4 个依赖没装；先装上 Python 3.10 → "), "{text}");
        put(home.join("lock/.python-version"), "3.10\n");
        assert_eq!(fix(&two, &["poetry"], "lock"), "poetry env use ~/p10/bin/python3 && poetry install");
        fs::remove_file(home.join("lock/.python-version")).unwrap();
        // 建不了虚拟环境的那份不能用。
        fs::remove_file(home.join("none/.python-version")).unwrap();
        two[0].health = Health::Ok { notes: vec!["no-venv".into()] };
        assert_eq!(fix(&two, &[], "none"), format!("~/p10/bin/python3 -m venv .venv && {pip}"));
        // 没有写怎么构建的，装不了它自己，只装它的依赖。
        let deps = "[project]\ndependencies = ['six>=1.0', 'uvicorn[standard]; python_version < \"4\"']\n";
        put(home.join("plain/pyproject.toml"), deps);
        let list = "'six>=1.0' 'uvicorn[standard]; python_version < \"4\"'";
        let pip = ".venv/bin/python -m pip install";
        assert_eq!(fix(&installs, &[], "plain"), format!("python3 -m venv .venv && {pip} {list}"));
        assert_eq!(fix(&installs, &["uv"], "plain"), format!("uv venv && {uv_pip} -r pyproject.toml"));
        put(home.join("plain/pyproject.toml"), &format!("{deps}[build-system]\nrequires = []\n"));
        assert_eq!(fix(&installs, &["uv"], "plain"), format!("uv venv && {uv_pip} -e ."));
        // 环境放在项目外面的：缺了要说，但不能叫人再建一个。只是同名的，不知道是不是它的，不能叫人去改。
        let pool = home.join(".virtualenvs/none");
        let outside = [env(pool.clone(), Kind::Venv, &whole[..3])];
        assert!(show(&home, &installs, &outside, &[], &["none"])[0].contains("还没有虚拟环境"));
        // 解压来的包里也有一个，写着“你在哪个目录里，我就是哪个项目的”。
        put(pool.join(".project"), "/proc/self/cwd");
        assert!(show(&home, &installs, &outside, &[], &["none"])[0].contains("还没有虚拟环境"));
        put(pool.join(".project"), "/somewhere/else");
        assert!(show(&home, &installs, &outside, &[], &["none"])[0].contains("还没有虚拟环境"));
        put(pool.join(".project"), &home.join("none").display().to_string());
        let want = "none：依赖里还缺 x → ~/.virtualenvs/none/bin/python -m pip install -r requirements.txt";
        assert_eq!(show(&home, &installs, &outside, &[], &["none"]), [want]);
        // 放在别处、又不是在那里建出来的，自称是哪个项目的都不算。
        let far = home.join("unpacked/.virtualenvs/none");
        put(far.join(".project"), &home.join("none").display().to_string());
        let mut far = env(far, Kind::Venv, &whole[..3]);
        assert!(show(&home, &installs, &[far.clone()], &[], &["none"])[0].contains("还没有虚拟环境"));
        far.here = true;
        assert!(show(&home, &installs, &[far], &[], &["none"])[0].contains("依赖里还缺 x"));
        let place = format!(".cache/pypoetry/virtualenvs/app-{}-py3.12", poetry_mark(&home.join("lock")));
        let done = [env(home.join(place), Kind::Venv, &[("httpx", "0.27.2")])];
        assert_eq!(show(&home, &installs, &done, &["poetry"], &["lock"]), ["lock："]);
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn finds_the_environment_wherever_it_is() {
        let home = fs::canonicalize(sys::temp_dir("needs-env")).unwrap();
        let installs = [Install::sample(Runtime::Python, "3.12.1", &home.join("p"))];
        let env = |place: &str, kind, names: &[&str]| {
            let root = home.join(place);
            fs::create_dir_all(&root).unwrap();
            let pkg = |name: &&str| Pkg {
                name: (*name).into(),
                version: "1.0.0".into(),
                direct: true,
                size: 0,
                shared: false,
            };
            let exe = Some(root.join("bin/python"));
            Env { exe, ..Env::new(kind, Runtime::Python, root, names.iter().map(pkg).collect()) }
        };
        put(home.join("app/requirements.txt"), "six\n");
        let fine = |envs: &[Env]| show(&home, &installs, envs, &["uv"], &["app"]).concat() == "app：";
        let places = [
            ("app/myenv", Kind::Venv),
            ("app/.direnv/python-3.13", Kind::Venv),
            ("app/.conda", Kind::Conda),
            ("miniforge3/envs/any", Kind::Conda),
            ("miniforge3", Kind::Global),
            ("venvs/shared", Kind::Venv),
        ];
        places.iter().for_each(|(place, kind)| assert!(fine(&[env(place, *kind, &["six"])]), "{place}"));
        // 直接建在项目目录里的：`cd app && python -m venv .`。写成 `/bin/python` 就装进系统里去了。
        assert!(fine(&[env("app", Kind::Venv, &["six"])]));
        let text = |envs: &[Env], tools: &[&str]| show(&home, &installs, envs, tools, &["app"]).concat();
        let here = [env("app", Kind::Venv, &["pip"])];
        assert!(text(&here, &["uv"]).ends_with("→ bin/python -m pip install -r requirements.txt"));
        let bare = [env("app", Kind::Venv, &[])];
        assert!(text(&bare, &["uv"]).ends_with("→ uv pip install --python bin/python -r requirements.txt"));
        let again = "→ bin/python -m ensurepip && bin/python -m pip install -r requirements.txt";
        assert!(text(&bare, &[]).ends_with(again), "{}", text(&bare, &[]));
        // 跟着仓库来的不能用。`.venv` 能挪开；直接在项目目录里的挪不了，另外建一个就是。
        let alien = |place: &str, kind| [Env { foreign: true, ..env(place, kind, &["pip"]) }];
        let made = "uv venv && uv pip install --python .venv -r requirements.txt";
        assert!(text(&alien("app/env", Kind::Conda), &["uv"]).ends_with(&format!("→ mv env env.old && {made}")));
        assert!(text(&alien("app", Kind::Venv), &["uv"]).ends_with(&format!("→ {made}")));
        assert!(!fine(&[Env { foreign: true, ..env("elsewhere/shared", Kind::Venv, &["six"]) }]), "别处的也不能指望");
        // 装给某个工具自用的、测试时临时建的、别的项目的，都不算它的。
        put(home.join("other/requirements.txt"), "six\n");
        put(home.join("app/sub/requirements.txt"), "six\n");
        let others = [("tools/ruff", Kind::Tool), ("other/.venv", Kind::Venv), ("app/sub/.venv", Kind::Venv)];
        others.iter().for_each(|(place, kind)| assert!(!fine(&[env(place, *kind, &["six"])]), "{place}"));
        let gone = show(&home, &installs, &[env("app/.tox/py312", Kind::Venv, &[])], &["uv"], &["app"]).concat();
        assert!(gone.contains("还没有虚拟环境"), "{gone}");
        // 借用系统里的包。
        let mut open = env("app/.venv", Kind::Venv, &[]);
        open.borrowed = env("x", Kind::Global, &["six"]).pkgs;
        assert!(fine(&[open]));
        // conda 环境的名字写在 environment.yml 里。
        put(home.join("app/environment.yaml"), "name: \"ml\"  # 说明\n");
        let named = [env("miniforge3/envs/ml", Kind::Conda, &["pip"])];
        let text = show(&home, &installs, &named, &["uv"], &["app"]).concat();
        assert_eq!(
            text,
            "app：依赖还没装，共 1 个 → ~/miniforge3/envs/ml/bin/python -m pip install -r requirements.txt"
        );
        // uv 的工作区：几个成员共用一个环境，在最上面装一次。
        put(home.join("uv/pyproject.toml"), "[tool.uv.workspace]\nmembers = ['libs/*']\nexclude = ['libs/old']\n");
        put(home.join("uv/.git/HEAD"), "");
        for name in ["a", "b", "old"] {
            put(home.join(format!("uv/libs/{name}/pyproject.toml")), "[project]\ndependencies = ['six']\n");
        }
        let text = show(&home, &installs, &[], &["uv"], &["uv/libs/a", "uv/libs/b", "uv/libs/old"]).concat();
        let member = "还没有虚拟环境，1 个依赖没装 → uv sync --all-packages";
        let alone = "还没有虚拟环境，1 个依赖没装 → uv venv && uv pip install --python .venv -r pyproject.toml";
        assert_eq!(text, format!("uv：{member} | {alone}"));
        // 只用 Poetry 的写法声明的，别的工具读不懂。
        put(home.join("poem/pyproject.toml"), "[tool.poetry.dependencies]\nsix = '*'\nwin = [{version = '1'}]\n");
        let text = show(&home, &installs, &[], &["poetry"], &["poem"]).concat();
        assert_eq!(text, "poem：还没有虚拟环境，1 个依赖没装 → poetry install");
        // conda 导出的清单不是给 pip 用的。
        put(home.join("list/requirements.txt"), "# platform: linux-64\nsix=1.17.0=pyh_0\n");
        assert_eq!(show(&home, &installs, &[], &[], &["list"]), ["list："]);
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn what_came_with_the_repository_is_moved_aside_instead_of_used() {
        let home = fs::canonicalize(sys::temp_dir("needs-alien")).unwrap();
        let installs = [Install::sample(Runtime::Python, "3.12.1", &home.join("p"))];
        put(home.join("app/requirements.txt"), "six\nrich\n");
        let env = |place: &str, names: &[&str]| {
            let pkg = |name: &&str| Pkg {
                name: (*name).into(),
                version: "1.0.0".into(),
                direct: true,
                size: 0,
                shared: false,
            };
            let root = home.join(place);
            put(root.join("bin/python"), "");
            let list = names.iter().map(pkg).collect();
            Env {
                exe: Some(root.join("bin/python")),
                foreign: true,
                ..Env::new(Kind::Venv, Runtime::Python, root, list)
            }
        };
        let ask = |envs: &[Env], tools: &[&str]| show(&home, &installs, envs, tools, &["app"]).concat();
        let why = "虚拟环境是提交在仓库里的，或者从别处搬来的，不能放心用，2 个依赖要重新装";
        let alien = [env("app/.venv", &["six"])];
        let pip = "python3 -m venv .venv && .venv/bin/python -m pip install -r requirements.txt";
        assert_eq!(ask(&alien, &[]), format!("app：{why} → mv .venv .venv.old && {pip}"));
        let uv = "uv venv && uv pip install --python .venv -r requirements.txt";
        assert_eq!(ask(&alien, &["uv"]), format!("app：{why} → mv .venv .venv.old && {uv}"));
        // 该有的都有，说明用得好好的，不去打扰。
        assert_eq!(ask(&[env("app/.venv", &["six", "rich"])], &[]), "app：");
        // 本来就不是虚拟环境的也要挪开，不然新的建不出来。
        let text = ask(&[], &[]);
        assert_eq!(text, format!("app：.venv 不是能用的虚拟环境，2 个依赖没装 → mv .venv .venv.old && {pip}"));
        // `.venv` 是个链接的，挪开的是链接。
        fs::rename(home.join("app/.venv"), home.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(home.join("elsewhere"), home.join("app/.venv")).unwrap();
        assert_eq!(ask(&[env("elsewhere", &[])], &[]), format!("app：{why} → mv .venv .venv.old && {pip}"));
        // 上次挪开的还在。
        fs::create_dir_all(home.join("app/.venv.old")).unwrap();
        assert_eq!(ask(&[env("elsewhere", &[])], &[]), format!("app：{why} → mv .venv .venv.old.old && {pip}"));
        // 名字特别的，写出来不能变成选项。
        fs::remove_file(home.join("app/.venv")).unwrap();
        let odd = ask(&[env("app/-t", &[])], &[]);
        assert!(odd.contains(&format!("→ mv ~/app/-t ~/app/-t.old && {pip}")), "{odd}");
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn poetry_marks_are_computed_like_poetry_does() {
        // base64.urlsafe_b64encode(hashlib.sha256(b"/home/me/shop").digest())[:8]
        assert_eq!(poetry_mark(Path::new("/home/me/shop")), "SmjHJqoF");
        assert_eq!(poetry_mark(Path::new("/srv/app")), "2uZo5AhP");
    }

    #[test]
    fn only_known_commands_can_run_with_one_click() {
        assert!(simple("npm install -g pnpm") && simple("npm install -g --prefix ~/.local pnpm"));
        for text in [
            "",
            "npm install -g left-pad",
            "npm install -g pnpm; id",
            "curl -LsSf https://astral.sh/uv/install.sh | sh",
        ] {
            assert!(!simple(text), "{text}");
        }
    }

    #[test]
    fn worktrees_belong_to_their_repository() {
        let home = fs::canonicalize(sys::temp_dir("needs-tree")).unwrap();
        put(home.join("tree/.git"), "gitdir: /srv/main/.git/worktrees/tree\n");
        put(home.join("sub/.git"), "gitdir: ../main/.git/modules/sub\n");
        put(home.join("bare/.git"), "gitdir: /srv/main.git/worktrees/bare\n");
        assert_eq!(repo_of(&home.join("tree")), Path::new("/srv/main"));
        assert_eq!(repo_of(&home.join("bare")), Path::new("/srv/main.git"));
        assert_eq!(repo_of(&home.join("sub")), home.join("sub"));
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn copies_on_a_backup_disk_belong_to_the_original() {
        let project =
            |root: &str| Project { root: root.into(), repo: root.into(), at: 0, uses: Vec::new(), gaps: Vec::new() };
        let mut list =
            ["/home/u/shop", "/backup/daily.0/home/u/shop", "/backup/daily.1/home/u/shop", "/srv/shop"].map(project);
        group_backups(&mut list);
        let repos = list.map(|p| p.repo.display().to_string());
        assert_eq!(repos, ["/home/u/shop", "/home/u/shop", "/home/u/shop", "/srv/shop"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_home_directory_kept_in_git_is_not_a_project() {
        let home = fs::canonicalize(sys::temp_dir("needs-home")).unwrap();
        put(home.join(".git/HEAD"), "");
        put(home.join("work/app/web/package.json"), "{}");
        put(home.join("work/app/package.json"), "{}");
        assert_eq!(show(&home, &[], &[], &[], &["work/app/web", "work/app"]), ["work/app："]);
        fs::remove_dir_all(home).unwrap();
    }
}
