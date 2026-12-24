//! 体检：收集事实，给出诊断。全程只读。

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use serde::Serialize;

use crate::{
    model::{Health, Install, OwnerKind, Runtime},
    owner,
    probe::{self, Probe, Probes, Scene},
    project::{self, Pin},
    rc::{self, Analysis, Evidence, Flaw, Rc},
    scan::{self, Scan},
    state::{Ctx, Matching},
    sys,
    table::{self, Lister, Table},
    venv::{self, Damage, Venv},
    version::Version,
};

/// 某个场景里，一个运行时的主命令实际落到哪里。
#[derive(Clone, Debug)]
pub struct Hit {
    pub path: PathBuf,
    /// 最终的可执行文件；经过别的管理器的垫片时已经追到底。
    pub exe: Option<PathBuf>,
    pub version: Option<Version>,
    /// PATH 里常驻的虚拟环境。
    pub venv: Option<PathBuf>,
}

pub struct Orphan {
    pub file: PathBuf,
    pub interpreter: PathBuf,
}

pub struct Facts {
    pub scan: Scan,
    pub probes: Probes,
    /// 与 `probes.ok` 一一对应。
    pub tables: Vec<Table>,
    pub hits: Vec<BTreeMap<Runtime, Hit>>,
    pub rcs: Vec<(Rc, Analysis)>,
    /// 只包含有损伤的虚拟环境。
    pub venvs: Vec<Venv>,
    /// 用户命令目录里的断链及其原目标。
    pub dangling: Vec<(PathBuf, PathBuf)>,
    /// 解释器已经不在的脚本命令。
    pub orphans: Vec<Orphan>,
    pub attached: bool,
}

impl Facts {
    /// 用户最常面对的场景：能取到环境的第一个入口。
    pub fn main(&self) -> &Probe {
        &self.probes.ok[0]
    }
}

#[derive(Default)]
pub struct Gather {
    /// 遍历整块磁盘，否则只看常见位置和上次的结果。
    pub full: bool,
    pub sizes: bool,
    /// 只扫描这些目录。
    pub roots: Vec<PathBuf>,
    pub retire: Vec<String>,
}

pub fn gather(ctx: &Ctx, how: &Gather) -> Facts {
    let probes = probe::collect(ctx);
    let mut path_dirs: Vec<PathBuf> = probes.ok.iter().flat_map(|p| p.path.iter().cloned()).collect();
    path_dirs.sort();
    path_dirs.dedup();
    path_dirs.retain(|d| !ctx.layout.owns(d));
    let options = scan::Options {
        roots: how.roots.clone(),
        quick: !how.full,
        sizes: how.sizes,
        path_dirs: path_dirs.clone(),
        only: None,
    };
    let mut scan = scan::run(ctx, &options);

    let mut lister = Lister::default();
    let tables: Vec<Table> = probes.ok.iter().map(|p| lister.table(&p.path)).collect();
    let hits: Vec<BTreeMap<Runtime, Hit>> = probes
        .ok
        .iter()
        .zip(&tables)
        .map(|(p, t)| {
            Runtime::ALL.into_iter().filter_map(|rt| Some((rt, resolve_hit(p, t, rt, &scan.installs)?))).collect()
        })
        .collect();

    // 经由别家垫片正在运行的那份，用户天天在用，和放进 PATH 的一样可信。
    let doubted = |exe: &PathBuf| scan.installs.iter().any(|i| i.exe == *exe && i.health == Health::Unverified);
    let mut behind: Vec<PathBuf> = hits.iter().flat_map(BTreeMap::values).filter_map(|h| h.exe.clone()).collect();
    behind.retain(doubted);
    for sure in behind.iter().flat_map(|exe| scan::identify_path(ctx, exe)) {
        scan.installs.iter_mut().filter(|i| i.exe == sure.exe).for_each(|i| *i = sure.clone());
    }
    // 结果只是缓存，写不进去也不影响诊断。
    if how.full && how.roots.is_empty() {
        let _ = scan::save(ctx, &scan);
    }

    let mut errors: Vec<String> = probes.ok.iter().flat_map(|p| p.errors.iter().cloned()).collect();
    errors.sort();
    errors.dedup();
    let main = &probes.ok[0];
    let evidence = Evidence { vars: main.env.clone(), known: tables[0].clone(), errors };
    let rcs: Vec<(Rc, Analysis)> = probe::shells(ctx)
        .into_iter()
        .flat_map(|(kind, _)| rc::files(kind, &ctx.home, &main.env))
        .map(|file| {
            let analysis = rc::analyze(&file, &evidence, &how.retire);
            (file, analysis)
        })
        .collect();
    let attached = rcs.iter().any(|(r, _)| r.text.as_deref().is_some_and(rc::attached));

    // 临时目录里的本来就是一次性的；别人的不归我们管。
    let own = |v: &&PathBuf| !owner::is_temp(v) && sys::uid_of(v) == Some(sys::euid());
    let venvs = scan.venvs.iter().filter(own).filter_map(|v| venv::inspect(v)).filter(|v| v.damage.is_some()).collect();
    let mine = own_bins(&path_dirs, &ctx.home);
    let dangling = mine.iter().flat_map(|d| dangling_links(d)).collect();
    let orphans = mine.iter().flat_map(|d| orphans_in(d)).collect();
    Facts { scan, probes, tables, hits, rcs, venvs, dangling, orphans, attached }
}

/// 用户自己放命令的目录：家目录之下，或 root 用户的 /usr/local。
fn own_bins(path_dirs: &[PathBuf], home: &Path) -> Vec<PathBuf> {
    let mut dirs: BTreeSet<PathBuf> = [".local/bin", "bin"].iter().map(|d| home.join(d)).collect();
    dirs.extend(path_dirs.iter().filter(|d| d.starts_with(home) || **d == Path::new("/usr/local/bin")).cloned());
    dirs.into_iter().filter(|d| sys::uid_of(d) == Some(sys::euid())).collect()
}

fn dangling_links(dir: &Path) -> Vec<(PathBuf, PathBuf)> {
    let links = fs::read_dir(dir).into_iter().flatten().flatten().filter(|e| e.path().is_symlink());
    links
        .filter_map(|e| {
            let target = fs::read_link(e.path()).ok()?;
            let full = if target.is_absolute() { target.clone() } else { dir.join(&target) };
            (!e.path().exists() && rc::gone(&full.display().to_string())).then(|| (e.path(), target))
        })
        .collect()
}

fn orphans_in(dir: &Path) -> Vec<Orphan> {
    let files = fs::read_dir(dir).into_iter().flatten().flatten().filter(|e| sys::is_executable(&e.path()));
    files
        .filter_map(|e| {
            let (interpreter, _) = table::shebang(&e.path())?;
            rc::gone(&interpreter.display().to_string()).then(|| Orphan { file: e.path(), interpreter })
        })
        .collect()
}

fn resolve_hit(probe: &Probe, table: &Table, rt: Runtime, installs: &[Install]) -> Option<Hit> {
    let path = table.get(rt.command()).or_else(|| (rt == Runtime::Python).then(|| table.get("python"))?)?.clone();
    let venv = path.parent().and_then(Path::parent).filter(|r| r.join("pyvenv.cfg").is_file()).map(Path::to_owned);
    let real = fs::canonicalize(&path).ok()?;
    if let Some(i) = installs.iter().find(|i| i.exe == real) {
        // 坏掉的那份运行不了，不能把静态识别出的版本当成正在用的。
        let version = (!matches!(i.health, Health::Broken { .. })).then(|| i.version.clone());
        return Some(Hit { path, exe: Some(real), version, venv });
    }
    let (version, exe) = ask(rt, &path, probe).unwrap_or((None, None));
    Some(Hit { path, exe, version, venv })
}

/// 命令是垫片时（包括我们自己的），让它在那个入口的环境里报出真身。
fn ask(rt: Runtime, path: &Path, probe: &Probe) -> Option<(Option<Version>, Option<PathBuf>)> {
    let args: &[&str] = match rt {
        Runtime::Node => &["-p", "process.version+'\\n'+process.execPath"],
        Runtime::Python => {
            &["-c", "import sys,os;print(sys.version.split()[0]);print(os.path.realpath(sys.executable))"]
        }
        Runtime::Java => &["-XshowSettings:properties", "-version"],
        Runtime::Go => &["env", "GOVERSION", "GOROOT"],
    };
    let mut cmd = Command::new(path);
    cmd.args(args).env_clear().envs(&probe.env).env("GOTOOLCHAIN", "local").current_dir("/");
    let out = sys::capture(&mut cmd, Duration::from_secs(10)).filter(|o| o.ok)?;
    let (version, exe) = if rt == Runtime::Java {
        let field = |k: &str| {
            let line = out.stderr.lines().find(|l| l.trim_start().starts_with(k))?;
            Some(line.split_once('=')?.1.trim().to_owned())
        };
        (field("java.version ")?, PathBuf::from(field("java.home ")?).join("bin/java"))
    } else {
        let mut lines = out.stdout.lines().map(str::trim);
        let version = lines.next()?.to_owned();
        let place = PathBuf::from(lines.next()?);
        (version, if rt == Runtime::Go { place.join("bin/go") } else { place })
    };
    Some((Version::parse(rt, &version), fs::canonicalize(exe).ok()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Critical,
    Warning,
    Info,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", content = "how", rename_all = "lowercase")]
pub enum Fix {
    /// `codamend rescue --apply` 会处理。
    Rescue,
    /// 需要用户自己执行的命令。
    Command(String),
    Advice(String),
}

#[derive(Clone, Debug, Serialize)]
pub struct Finding {
    /// 稳定的代号，供脚本和 AI 代理判断。
    pub code: &'static str,
    pub level: Level,
    pub title: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub detail: Vec<String>,
    pub fix: Fix,
}

struct Report(Vec<Finding>);

impl Report {
    fn add(&mut self, code: &'static str, level: Level, title: String, detail: Vec<String>, fix: Fix) {
        self.0.push(Finding { code, level, title, detail, fix });
    }
}

pub fn diagnose(ctx: &Ctx, facts: &Facts) -> Vec<Finding> {
    let mut r = Report(Vec::new());
    scenes(ctx, facts, &mut r);
    startup(ctx, facts, &mut r);
    variables(ctx, facts, &mut r);
    managers(facts, &mut r);
    projects(ctx, facts, &mut r);
    leftovers(ctx, facts, &mut r);
    system(ctx, &mut r);
    installs(ctx, facts, &mut r);
    r.0.sort_by_key(|f| f.level);
    r.0
}

/// 同一条命令在不同入口下应当一致。
fn scenes(ctx: &Ctx, facts: &Facts, r: &mut Report) {
    for rt in Runtime::ALL {
        let seen: Vec<(String, Scene, Option<&Hit>)> =
            facts.probes.ok.iter().zip(&facts.hits).map(|(p, h)| (p.label(), p.scene, h.get(&rt))).collect();
        let text = |h: Option<&Hit>| match h {
            None => "没有".to_owned(),
            Some(h) => {
                format!("{}  {}", h.version.as_ref().map_or("无法运行".into(), Version::to_string), ctx.show(&h.path))
            }
        };
        let key = |h: Option<&Hit>| h.map(|h| h.version.as_ref().map(Version::to_string));
        let (bare, live): (Vec<_>, Vec<_>) = seen.iter().partition(|(_, s, _)| *s == Scene::Bare);
        let kinds: BTreeSet<_> = live.iter().map(|(_, _, h)| key(*h)).collect();
        let lines = |list: &[&(String, Scene, Option<&Hit>)]| -> Vec<String> {
            list.iter().map(|(l, _, h)| format!("{l}：{}", text(*h))).collect()
        };
        if kinds.len() > 1 {
            let title = format!("{} 在不同入口下不是同一个版本", rt.command());
            r.add("SCENE_SPLIT", Level::Critical, title, lines(&live), Fix::Rescue);
        }
        if let (Some(b), Some(l)) = (bare.first(), live.first())
            && b.2.is_some()
            && key(b.2) != key(l.2)
        {
            let title = format!("定时任务和系统服务用的 {} 与终端里不同", rt.command());
            // systemd 不认 `~`，这里要给出真正的绝对路径。
            let shim = ctx.layout.shims().join(rt.command());
            let advice = format!("cron 和 systemd 不读任何 shell 配置，请在任务里写绝对路径，例如 {}", shim.display());
            r.add("SCENE_CRON", Level::Info, title, lines(&[l, b]), Fix::Advice(advice));
        }
        // 能运行，却对不上任何一份识别出来的安装：救援不会接管它，必须让用户知道，不能悄悄漏掉。
        let known = |h: &&Hit| facts.scan.installs.iter().any(|i| Some(&i.exe) == h.exe.as_ref());
        let ours = |h: &&Hit| ctx.layout.owns(&h.path) || h.venv.is_some() || table::on_windows(&h.path);
        if let Some(h) = live.iter().filter_map(|(.., h)| *h).find(|h| h.version.is_some() && !ours(h) && !known(h)) {
            let title = format!("认不出正在用的 {}：{}", rt.command(), ctx.show(&h.path));
            let detail = vec!["它会照常使用，但不会被接管，也不会按项目切换版本".into()];
            let id = rt.id();
            let advice = format!("先用 codamend scan 重新盘点；还是认不出，就换一份常规安装：codamend install {id}");
            r.add("UNRECOGNIZED", Level::Warning, title, detail, Fix::Advice(advice));
        }
        for (label, _, hit) in &live {
            if let Some(venv) = hit.and_then(|h| h.venv.as_ref()) {
                r.add(
                    "VENV_ON_PATH",
                    Level::Warning,
                    format!("PATH 里常驻了虚拟环境 {}", ctx.show(venv)),
                    vec![format!("{label}：不管在哪个目录，python3 都会落进它里面")],
                    Fix::Rescue,
                );
                break;
            }
        }
    }
    // Windows 的目录里没有名为 node 的文件，但有名为 npm 的脚本，它会去调用 Windows 的 node.exe。
    let windows: Vec<String> = ["node", "npm", "npx", "yarn", "pnpm", "python3", "pip", "java", "mvn", "gradle", "go"]
        .iter()
        .filter_map(|c| facts.tables[0].get(*c))
        .filter(|p| table::on_windows(p))
        .map(|p| p.display().to_string())
        .collect();
    if !windows.is_empty() {
        let title = "WSL 里实际用的是 Windows 那边的程序".into();
        let fix = Fix::Command("codamend install node && codamend rescue --apply".into());
        r.add("WSL_WINDOWS_TOOL", Level::Warning, title, windows, fix);
    }
    let mut shadows: BTreeSet<String> = BTreeSet::new();
    for p in &facts.probes.ok {
        shadows
            .extend(p.shadows.iter().map(|(c, t)| format!("{c} 是一个{}", if t == "alias" { "别名" } else { "函数" })));
    }
    if !shadows.is_empty() {
        r.add(
            "SHELL_SHADOW",
            Level::Warning,
            "有命令被 shell 函数或别名遮住，改 PATH 对它们无效".into(),
            shadows.into_iter().collect(),
            Fix::Advice("在启动脚本里删掉对应的函数或别名".into()),
        );
    }
}

fn startup(ctx: &Ctx, facts: &Facts, r: &mut Report) {
    let login = sys::login_shell();
    if probe::ShellKind::of(&login).is_none() {
        let title = format!("还不会处理登录 shell {}", login.display());
        let advice = format!("手动把 {} 加到它的 PATH 最前面", ctx.show(&ctx.layout.shims()));
        r.add("SHELL_UNSUPPORTED", Level::Warning, title, Vec::new(), Fix::Advice(advice));
    }
    for name in &facts.probes.failed {
        r.add(
            "SHELL_UNREACHABLE",
            Level::Warning,
            format!("{name} 启动后拿不到环境"),
            vec!["启动脚本可能用 exec 换掉了 shell、自动进入 tmux，或在等待输入".into()],
            Fix::Advice("让这些语句只在有终端时执行，例如 [ -t 1 ] && exec …".into()),
        );
    }
    let mut dead = Vec::new();
    for (file, analysis) in &facts.rcs {
        let name = ctx.show(&file.path);
        if file.broken {
            r.add(
                "RC_SYNTAX",
                Level::Critical,
                format!("{name} 有语法错误，出错位置之后的内容全都没有执行"),
                Vec::new(),
                Fix::Command(format!("{} -n {name}", file.shell.name())),
            );
        }
        if file.text.as_deref().is_some_and(|t| t.contains("\r\n")) {
            r.add(
                "RC_CRLF",
                Level::Warning,
                format!("{name} 用了 Windows 换行符，每条命令末尾都会多出一个 \\r"),
                Vec::new(),
                Fix::Command(format!("sed -i 's/\\r$//' {name}")),
            );
        }
        for i in &analysis.issues {
            let line = format!("{name}:{}  {}  —— {}", i.line + 1, i.text, i.detail);
            match i.flaw {
                Flaw::Clobber => {
                    let title = "有一行把整个 PATH 覆盖掉了".into();
                    r.add("PATH_CLOBBERED", Level::Critical, title, vec![line], Fix::Rescue);
                }
                Flaw::Loader => {}
                _ => dead.push(line),
            }
        }
    }
    if !dead.is_empty() {
        r.add(
            "RC_DEAD_LINES",
            Level::Warning,
            format!("启动脚本里有 {} 行已失效或重复", dead.len()),
            dead,
            Fix::Rescue,
        );
    }
    let errors: BTreeSet<&String> = facts.probes.ok.iter().flat_map(|p| &p.errors).collect();
    if !errors.is_empty() {
        let shown = errors.iter().take(6).map(|e| e.chars().take(160).collect()).collect();
        r.add(
            "STARTUP_ERRORS",
            Level::Warning,
            format!("每次打开终端都会报 {} 条错", errors.len()),
            shown,
            if facts.rcs.iter().any(|(_, a)| !a.issues.is_empty()) {
                Fix::Rescue
            } else {
                Fix::Advice("按上面的提示检查对应的启动脚本".into())
            },
        );
    }
    let body = |name: &str| fs::read_to_string(ctx.home.join(name)).unwrap_or_default();
    for name in [".bash_profile", ".bash_login"] {
        let text = body(name);
        let sources = |t: &str| t.contains(".bashrc") || t.contains(".profile");
        if !text.is_empty() && !sources(&rc::strip(&text)) && !(body(".profile") + &body(".bashrc")).is_empty() {
            r.add(
                "PROFILE_SHADOWED",
                Level::Warning,
                format!("~/{name} 让 ~/.profile 和 ~/.bashrc 在登录时失效"),
                vec!["bash 登录时只读找到的第一个文件，多半是某个安装程序新建了它".into()],
                Fix::Command(format!("echo '[ -f ~/.profile ] && . ~/.profile' >> ~/{name}")),
            );
        }
    }
    let slow = facts.probes.ok.iter().map(|p| p.elapsed).max().unwrap_or_default();
    let loaders = loaders(facts);
    if slow > Duration::from_millis(700) && !loaders.is_empty() {
        r.add(
            "SLOW_SHELL",
            Level::Info,
            format!("打开一个终端要等 {:.1} 秒", slow.as_secs_f32()),
            vec![format!("启动时在加载：{}", loaders.join("、"))],
            Fix::Advice("收编后它们不再必要：codamend rescue --retire all".into()),
        );
    }
}

pub fn loaders(facts: &Facts) -> Vec<&'static str> {
    let mut out: Vec<_> =
        facts.rcs.iter().flat_map(|(f, _)| rc::loaders(f.text.as_deref().unwrap_or_default())).collect();
    out.sort();
    out.dedup();
    out
}

fn variables(ctx: &Ctx, facts: &Facts, r: &mut Report) {
    let env = &facts.main().env;
    let get = |k: &str| env.get(k).filter(|v| !v.is_empty());
    if let Some(home) = get("JAVA_HOME") {
        let java = Path::new(home).join("bin/java");
        let used = facts.hits[0].get(&Runtime::Java).and_then(|h| h.version.as_ref());
        let theirs = fs::canonicalize(&java).ok();
        let theirs = theirs.and_then(|exe| facts.scan.installs.iter().find(|i| i.exe == exe)).map(|i| &i.version);
        if !java.exists() {
            let detail = vec!["Maven、Gradle、Android 工具链优先看这个变量，会直接失败".into()];
            r.add("JAVA_HOME_DEAD", Level::Critical, format!("JAVA_HOME 指向不存在的 {home}"), detail, Fix::Rescue);
        } else if let (Some(a), Some(b)) = (used, theirs)
            && a != b
        {
            let detail = vec!["java -version 看着正常，Maven 和 Gradle 用的却是另一个版本".into()];
            let title = format!("java 是 {a}，JAVA_HOME 却指向 {b}");
            r.add("JAVA_HOME_SPLIT", Level::Warning, title, detail, Fix::Rescue);
        }
    }
    if let (Some(root), Some(hit)) = (get("GOROOT"), facts.hits[0].get(&Runtime::Go))
        && !ctx.layout.owns(&hit.path)
        && let Some(used) = hit.exe.as_ref().and_then(|e| e.ancestors().nth(2))
        && fs::canonicalize(root).ok().as_deref() != Some(used)
    {
        let detail = vec![
            format!("实际运行的 go 在 {}", ctx.show(used)),
            "编译时会报 compile: version does not match go tool version；go 自己知道标准库在哪，不需要这个变量".into(),
        ];
        r.add("GOROOT_SPLIT", Level::Warning, format!("GOROOT 指向另一份 Go：{root}"), detail, Fix::Rescue);
    }
    if let Some(v) = get("PYTHONHOME") {
        // 写在启动脚本里的由救援停用；来自别处的只能指出来。
        let ours = facts.rcs.iter().any(|(_, a)| a.issues.iter().any(|i| i.flaw == Flaw::Poison));
        let fix = if ours {
            Fix::Rescue
        } else {
            Fix::Advice("找到设置它的地方删掉，多半在 /etc/environment 或 /etc/profile.d".into())
        };
        let detail = vec!["除了它指向的那一份，其他 Python 都会找不到标准库".into()];
        r.add("PYTHONHOME", Level::Critical, format!("全局设置了 PYTHONHOME={v}"), detail, fix);
    }
    if let Some(v) = get("LD_LIBRARY_PATH").filter(|v| v.contains("conda") || v.contains("miniforge")) {
        r.add(
            "LD_LIBRARY_PATH",
            Level::Warning,
            "LD_LIBRARY_PATH 里有 conda 的库目录".into(),
            vec![v.clone(), "git、ssh、curl 会加载到不匹配的 OpenSSL".into()],
            Fix::Advice("从启动脚本里去掉，conda activate 不需要它".into()),
        );
    }
    if let Some(v) = get("NODE_OPTIONS").filter(|v| v.contains("openssl-legacy-provider")) {
        r.add(
            "NODE_OPTIONS",
            Level::Info,
            format!("全局设置了 NODE_OPTIONS={v}"),
            vec!["Node 16 及以下会因此无法启动，新版本则降低了加密强度".into()],
            Fix::Advice("只在需要它的旧项目脚本里设置".into()),
        );
    }
    let npmrc = fs::read_to_string(ctx.home.join(".npmrc")).unwrap_or_default();
    if npmrc.lines().any(|l| l.trim_start().starts_with("prefix")) && loaders(facts).contains(&"nvm") {
        r.add(
            "NPM_PREFIX",
            Level::Warning,
            "~/.npmrc 里的 prefix 与 nvm 冲突，nvm 会拒绝加载任何版本".into(),
            Vec::new(),
            Fix::Command("npm config delete prefix".into()),
        );
    }
}

/// 项目明确要求、本机却没有的版本。
fn projects(ctx: &Ctx, facts: &Facts, r: &mut Report) {
    let strict = ctx.config.matching == Matching::Exact;
    let have = |rt: Runtime, pin: &Pin| {
        let mut usable = facts.scan.installs.iter().filter(|i| i.runtime == rt && i.eligible());
        usable.any(|i| pin.req.matches(rt, &i.version, strict))
    };
    let lines: Vec<String> = facts
        .scan
        .projects
        .iter()
        .flat_map(|dir| project::pins(dir))
        .filter(|(rt, pin)| pin.fallback.is_none() && !have(*rt, pin))
        .map(|(rt, pin)| format!("{}  要求 {} {}", ctx.show(&pin.file), rt.label(), pin.raw))
        .collect();
    if !lines.is_empty() {
        let title = format!("{} 个项目要求的版本本机没有", lines.len());
        let advice = "在项目目录里运行 codamend install 会按声明补齐；没补齐时用默认版本运行，并提醒一次".into();
        r.add("PROJECT_UNMET", Level::Info, title, shorten(lines, 8), Fix::Advice(advice));
    }
}

fn shorten(mut lines: Vec<String>, max: usize) -> Vec<String> {
    if lines.len() > max {
        let more = lines.len() - max;
        lines.truncate(max);
        lines.push(format!("……还有 {more} 个"));
    }
    lines
}

fn managers(facts: &Facts, r: &mut Report) {
    for rt in Runtime::ALL {
        let names: BTreeSet<&str> = facts
            .scan
            .installs
            .iter()
            .filter(|i| i.runtime == rt && i.owner.kind == OwnerKind::Manager)
            .map(|i| i.owner.name.as_str())
            .filter(|n| !matches!(*n, "Go 自动下载" | "golang.org/dl" | "Gradle" | "IntelliJ IDEA"))
            .collect();
        if names.len() > 1 && !facts.attached {
            let list = names.iter().copied().collect::<Vec<_>>().join("、");
            let detail = vec!["谁在启动脚本里排得靠后谁说了算，换个入口结果就变".into()];
            r.add(
                "MANAGER_CONFLICT",
                Level::Warning,
                format!("{} 同时由 {list} 管理", rt.label()),
                detail,
                Fix::Rescue,
            );
        }
    }
}

fn leftovers(ctx: &Ctx, facts: &Facts, r: &mut Report) {
    for v in &facts.venvs {
        let minor = v.minor_text();
        let why = match &v.damage {
            Some(Damage::Drift { now }) => format!("里面的包是给 {minor} 装的，基础解释器却变成了 {now}"),
            _ => format!("它依赖的 Python {minor} 已被卸载或搬走"),
        };
        let mut detail = vec![why];
        let fix = match v.successor(&facts.scan.installs) {
            Some(_) => Fix::Rescue,
            None => {
                detail.push(format!("需要一份 Python {minor} 才能接回；如果已经下载不到，只能重建这个环境"));
                Fix::Command(format!("codamend install python@{minor} && codamend rescue --apply"))
            }
        };
        r.add("VENV_BROKEN", Level::Warning, format!("虚拟环境失效：{}", ctx.show(&v.root)), detail, fix);
    }
    let saved: Vec<&Venv> = facts.venvs.iter().filter(|v| v.successor(&facts.scan.installs).is_some()).collect();
    let (soon, lost): (Vec<&Orphan>, Vec<&Orphan>) =
        facts.orphans.iter().partition(|o| saved.iter().any(|v| resolved_in(&o.interpreter, &v.root)));
    let line = |o: &&Orphan| format!("{}  解释器 {} 已不存在", ctx.show(&o.file), ctx.show(&o.interpreter));
    if !soon.is_empty() {
        let title = format!("{} 个命令因虚拟环境失效而无法运行", soon.len());
        r.add("COMMAND_BROKEN", Level::Warning, title, soon.iter().map(line).collect(), Fix::Rescue);
    }
    if !lost.is_empty() {
        let title = format!("{} 个命令的解释器已不存在", lost.len());
        let advice = Fix::Advice("用原来的方式重装这些工具（pipx、uv tool、npm -g）".into());
        r.add("COMMAND_BROKEN", Level::Warning, title, lost.iter().map(line).collect(), advice);
    }
    if !facts.dangling.is_empty() {
        let lines = facts.dangling.iter().map(|(l, t)| format!("{} → {}", ctx.show(l), t.display())).collect();
        let title = format!("{} 个命令是断掉的链接", facts.dangling.len());
        r.add("DANGLING_LINK", Level::Info, title, lines, Fix::Rescue);
    }
}

fn resolved_in(interpreter: &Path, venv: &Path) -> bool {
    interpreter.starts_with(venv)
        || interpreter
            .parent()
            .and_then(|p| fs::canonicalize(p).ok())
            .is_some_and(|p| fs::canonicalize(venv).is_ok_and(|v| p.starts_with(v)))
}

/// Debian 系记录着系统 Python 应有的版本；被人改指后 apt 等系统工具会直接坏掉。
/// 返回 (现在指向, 应该指向)。
pub fn relinked_system_python() -> Option<(PathBuf, PathBuf)> {
    let text = fs::read_to_string("/usr/share/python3/debian_defaults").ok()?;
    let want =
        PathBuf::from(text.lines().find_map(|l| l.trim().strip_prefix("default-version"))?.split('=').nth(1)?.trim());
    let now = fs::read_link("/usr/bin/python3").ok()?;
    let same = fs::canonicalize("/usr/bin/python3").ok() == fs::canonicalize(Path::new("/usr/bin").join(&want)).ok();
    (!same && Path::new("/usr/bin").join(&want).exists()).then_some((now, want))
}

fn system(ctx: &Ctx, r: &mut Report) {
    if let Some((now, want)) = relinked_system_python() {
        let want = want.display();
        let fix =
            if sys::euid() == 0 { Fix::Rescue } else { Fix::Command(format!("sudo ln -sfn {want} /usr/bin/python3")) };
        let detail = vec![
            "apt、add-apt-repository 等系统工具依赖发行版自带的那一份，换掉就会报 No module named 'apt_pkg'".into(),
        ];
        let title = format!("系统的 /usr/bin/python3 被改指到 {}，本应是 {want}", now.display());
        r.add("SYSTEM_PYTHON", Level::Critical, title, detail, fix);
    }
    let broken: Vec<String> = fs::read_dir("/etc/alternatives")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            matches!(name.as_str(), "java" | "javac" | "python" | "python3" | "node" | "nodejs" | "npm" | "go")
                && !e.path().exists()
        })
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    for name in broken {
        let fix = Fix::Command(format!("sudo update-alternatives --auto {name}"));
        r.add("ALTERNATIVES", Level::Warning, format!("系统的 {name} 候选项指向已删除的程序"), Vec::new(), fix);
    }
    let shadowed = shadowed_packages();
    if !shadowed.is_empty() {
        let names = shadowed.join(" ");
        r.add(
            "SYSTEM_PACKAGES",
            Level::Warning,
            format!("用 pip 装进系统 Python 的 {} 个包盖住了发行版自带的同名包", shadowed.len()),
            vec![names.clone(), "依赖这些包的系统工具可能因版本不符而出错".into()],
            Fix::Command(format!("sudo /usr/bin/python3 -m pip uninstall --break-system-packages {names}")),
        );
    }
    if sys::euid() != 0 {
        let owned: Vec<String> =
            [".npm", ".cache", ".local", ".config", ".nvm", ".cache/pip", ".cache/uv", ".npm/_cacache"]
                .iter()
                .filter(|d| sys::uid_of(&ctx.home.join(d)) == Some(0))
                .map(|d| format!("~/{d}"))
                .collect();
        if !owned.is_empty() {
            let fix = Fix::Command(format!("sudo chown -R \"$(id -u):$(id -g)\" {}", owned.join(" ")));
            let detail = vec!["以前用 sudo 跑过 npm 或 pip，之后普通用户安装会报 EACCES".into()];
            r.add("ROOT_OWNED", Level::Warning, format!("{} 属于 root", owned.join("、")), detail, fix);
        }
    }
}

/// pip 装到 /usr/local 的包与发行版自带的重名。
fn shadowed_packages() -> Vec<String> {
    let names = |dir: &Path| -> BTreeSet<String> {
        fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                let stem = name.strip_suffix(".dist-info").or_else(|| name.strip_suffix(".egg-info"))?;
                Some(stem.split('-').next()?.to_ascii_lowercase().replace('_', "-"))
            })
            .collect()
    };
    let system = names(Path::new("/usr/lib/python3/dist-packages"));
    fs::read_dir("/usr/local/lib")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("python3"))
        .flat_map(|e| names(&e.path().join("dist-packages")))
        .filter(|n| system.contains(n))
        .collect()
}

/// 坏掉的安装怎么处置。只有没有主人、又独占一个目录的，才能让用户删目录：
/// 系统自带的 Node 坏了时，它的“目录”是 `/usr`。
fn disposal(i: &Install) -> Fix {
    if let Some(command) = &i.owner.remove {
        return Fix::Command(command.clone());
    }
    let (id, name) = (i.runtime.id(), &i.owner.name);
    Fix::Advice(match i.owner.kind {
        OwnerKind::System => {
            format!("它是系统软件包，用包管理器重装或升级，不要自己删文件。也可以另装一份：codamend install {id}")
        }
        OwnerKind::Manager => format!("它来自 {name}，用原来的方式重装或卸载"),
        OwnerKind::Bundled => "它是某个应用自带的，重装那个应用".into(),
        OwnerKind::Other => format!("它属于{name}，请对方处理"),
        _ if i.exclusive() => "确认无用后删除该目录".into(),
        _ => "确认无用后只删这一个文件，所在的目录里还有别的东西".into(),
    })
}

fn installs(ctx: &Ctx, facts: &Facts, r: &mut Report) {
    for i in &facts.scan.installs {
        if let Health::Broken { reason } = &i.health {
            let version = if i.version.nums == [0] { String::new() } else { format!(" {}", i.version) };
            let place = if i.exclusive() { &i.root } else { &i.exe };
            let title = format!("{}{version} 装坏了：{}", i.runtime.label(), ctx.show(place));
            r.add("INSTALL_BROKEN", Level::Warning, title, vec![reason.clone()], disposal(i));
        }
    }
    let main = facts.hits[0].get(&Runtime::Python).and_then(|h| h.exe.as_ref());
    if let Some(i) = main.and_then(|exe| facts.scan.installs.iter().find(|i| i.exe == *exe))
        && let Health::Ok { notes } = &i.health
        && !notes.is_empty()
    {
        let missing: Vec<&str> = notes.iter().map(|n| scan::note_text(n)).collect();
        let fix = if i.owner.kind == OwnerKind::System && i.owner.name == "apt" {
            Fix::Command("sudo apt install python3-pip python3-venv".into())
        } else {
            Fix::Command("codamend install python && codamend use python".into())
        };
        let title = format!("正在用的 Python {} 不完整", i.version);
        r.add("PYTHON_INCOMPLETE", Level::Info, title, vec![missing.join("；")], fix);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Owner;

    #[test]
    fn never_tells_users_to_delete_a_shared_directory() {
        let dir = sys::temp_dir("disposal");
        fs::create_dir_all(dir.join("include/node")).unwrap();
        let advice = |kind: OwnerKind, root: &Path| {
            let install = Install {
                runtime: Runtime::Node,
                version: Version { nums: vec![0], pre: None },
                exe: root.join("bin/node"),
                root: root.to_owned(),
                arch: None,
                flavor: None,
                owner: Owner { kind, name: "某工具".into(), remove: None },
                health: Health::Broken { reason: String::new() },
                size: None,
                mtime: 0,
            };
            match disposal(&install) {
                Fix::Advice(text) => text,
                other => panic!("{other:?}"),
            }
        };
        assert!(advice(OwnerKind::Standalone, &dir).contains("删除该目录"));
        for root in ["/usr", "/usr/local", "/opt"] {
            for kind in [OwnerKind::System, OwnerKind::Standalone, OwnerKind::Temp, OwnerKind::Project] {
                assert!(!advice(kind, Path::new(root)).contains("该目录"), "{root}");
            }
        }
        for kind in [OwnerKind::System, OwnerKind::Manager, OwnerKind::Bundled, OwnerKind::Other] {
            assert!(!advice(kind, &dir).contains("该目录"), "别人的东西不由用户自己删");
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
