//! 场景探测：同一个用户在不同入口下实际得到的环境。
//!
//! Linux 的 PATH 不是一份数据，而是一串启动脚本执行出来的结果，读文件推断不可靠。
//! 所以像真的打开一个终端那样把 shell 启动一遍，再取它的环境。
//! Windows 的基准环境由系统与用户两处注册表按 `CreateEnvironmentBlock` 规则合成，
//! 再以此干净基准启动加载配置文件的 PowerShell、cmd 与 Git Bash，对比各入口差异。

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
#[cfg(unix)]
use std::{process::Command, sync::OnceLock, time::Instant};

use crate::{
    rc::{self, Handover},
    state::Ctx,
    sys,
};

/// 一份环境变量。
pub type Vars = BTreeMap<String, String>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellKind {
    Bash,
    Zsh,
    Fish,
    /// dash、ash、ksh 等，只读 `.profile`。服务器上新建的账户常常就是 `/bin/sh`。
    Sh,
    #[cfg(windows)]
    PowerShell,
    #[cfg(windows)]
    Pwsh,
    #[cfg(windows)]
    Cmd,
    #[cfg(windows)]
    GitBash,
}

impl ShellKind {
    pub fn name(self) -> &'static str {
        match self {
            ShellKind::Bash => "bash",
            ShellKind::Zsh => "zsh",
            ShellKind::Fish => "fish",
            ShellKind::Sh => "sh",
            #[cfg(windows)]
            ShellKind::PowerShell => "powershell",
            #[cfg(windows)]
            ShellKind::Pwsh => "pwsh",
            #[cfg(windows)]
            ShellKind::Cmd => "cmd",
            #[cfg(windows)]
            ShellKind::GitBash => "git-bash",
        }
    }

    pub fn of(path: &Path) -> Option<Self> {
        let name = path.file_name()?.to_str()?;
        #[cfg(windows)]
        {
            match name.to_ascii_lowercase().as_str() {
                "powershell" | "powershell.exe" => return Some(ShellKind::PowerShell),
                "pwsh" | "pwsh.exe" => return Some(ShellKind::Pwsh),
                "cmd" | "cmd.exe" => return Some(ShellKind::Cmd),
                "bash.exe" => return Some(ShellKind::GitBash),
                _ => {}
            }
        }
        match name {
            "bash" => Some(ShellKind::Bash),
            "zsh" => Some(ShellKind::Zsh),
            "fish" => Some(ShellKind::Fish),
            "sh" | "dash" | "ash" | "ksh" | "mksh" => Some(ShellKind::Sh),
            _ => None,
        }
    }

    pub fn find(self) -> Option<PathBuf> {
        #[cfg(windows)]
        {
            match self {
                ShellKind::PowerShell => win::find_powershell_5(),
                ShellKind::Pwsh => win::find_pwsh(None),
                ShellKind::Cmd => win::find_cmd(),
                ShellKind::GitBash => win::find_git_bash(None),
                ShellKind::Bash | ShellKind::Zsh | ShellKind::Fish | ShellKind::Sh => None,
            }
        }
        #[cfg(unix)]
        {
            ["/bin", "/usr/bin", "/usr/local/bin"].iter().map(|d| Path::new(d).join(self.name())).find(|p| p.is_file())
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scene {
    /// SSH 登录：登录 + 交互。
    Login,
    /// 桌面终端的新标签页：继承会话环境，再走交互配置。
    Terminal,
    /// AI 代理、CI 常用的 `bash -lc`（Windows 上为注册表无配置基准 `-NoProfile` 及 `Git Bash -lc`）。
    Agent,
    /// `ssh 主机 '命令'`：既不登录也不交互。部署脚本、rsync、编辑器的远程开发都从这里进来。
    Remote,
    /// cron、systemd：什么配置都不读。
    Bare,
}

pub struct Probe {
    pub scene: Scene,
    pub shell: ShellKind,
    /// 登录 shell 是它，但它的启动脚本里换成了 `shell`。
    pub via: Option<ShellKind>,
    pub env: Vars,
    pub path: Vec<PathBuf>,
    /// 被函数或别名遮住的命令。
    pub shadows: Vec<(String, String)>,
    /// 启动过程中打印的错误。
    pub errors: Vec<String>,
    pub elapsed: Duration,
}

impl Probe {
    pub fn label(&self) -> String {
        #[cfg(windows)]
        {
            match (self.scene, self.shell) {
                (Scene::Agent, ShellKind::PowerShell) => return "新开终端 / AI 代理（注册表基准）".into(),
                (Scene::Terminal, ShellKind::PowerShell) => return "新开终端 (PowerShell 5.1)".into(),
                (Scene::Terminal, ShellKind::Pwsh) => return "新开终端 (PowerShell 7)".into(),
                (Scene::Agent, ShellKind::Pwsh) => return "AI 代理 (pwsh -NoProfile)".into(),
                (Scene::Terminal, ShellKind::Cmd) => return "命令提示符 (cmd)".into(),
                (Scene::Agent, ShellKind::GitBash) => return "AI 代理 (Git Bash -lc)".into(),
                _ => {}
            }
        }
        let sh = self.shell.name();
        let sh = self.via.map_or(sh.to_owned(), |from| format!("{} → {sh}", from.name()));
        match self.scene {
            Scene::Login => format!("SSH 登录 ({sh})"),
            Scene::Terminal => format!("新开终端 ({sh})"),
            Scene::Agent => format!("AI 代理/CI ({sh} -lc)"),
            Scene::Remote => format!("SSH 远程命令 ({sh})"),
            Scene::Bare => "cron/systemd".into(),
        }
    }

    /// 是不是同一个入口。
    pub fn same(&self, other: &Probe) -> bool {
        (self.scene, self.shell, self.via) == (other.scene, other.shell, other.via)
    }

    /// 一打开就激活了的 Python 环境，给出它的根目录。那里的 python 本来就归它，接管之后也一样。
    ///
    /// conda 的 base 不算：平时用的就是那一份，和装在别处的 Python 没有区别。
    pub fn activated(&self) -> Option<&Path> {
        #[cfg(unix)]
        let get = |name: &str| self.env.get(name).filter(|v| !v.is_empty()).map(Path::new);
        #[cfg(windows)]
        let get = |name: &str| win::get_ci(&self.env, name).filter(|v| !v.is_empty()).map(Path::new);
        #[cfg(unix)]
        let conda_env = self.env.get("CONDA_DEFAULT_ENV").map(String::as_str);
        #[cfg(windows)]
        let conda_env = win::get_ci(&self.env, "CONDA_DEFAULT_ENV");
        let named = conda_env.is_some_and(|name| !name.is_empty() && name != "base");
        let listed = |root: &&Path| {
            #[cfg(unix)]
            {
                let bin = sys::real_path(&root.join("bin"));
                self.path.iter().any(|dir| sys::real_path(dir) == bin)
            }
            #[cfg(windows)]
            {
                let bins = [sys::real_path(&root.join("Scripts")), sys::real_path(root)];
                self.path.iter().any(|dir| {
                    let real = sys::real_path(dir);
                    bins.iter().any(|b| {
                        crate::win::vars::normalize_win_path(&b.to_string_lossy())
                            == crate::win::vars::normalize_win_path(&real.to_string_lossy())
                    })
                })
            }
        };
        get("VIRTUAL_ENV").filter(listed).or_else(|| get("CONDA_PREFIX").filter(|_| named).filter(listed))
    }
}

const WATCHED: &str = "node npm npx python python3 pip pip3 java go";

/// 当前用户在用的 shell，登录 shell 排第一。
#[cfg(unix)]
pub fn shells(ctx: &Ctx) -> Vec<(ShellKind, PathBuf)> {
    let login = sys::login_shell();
    let mut out: Vec<_> = ShellKind::of(&login).map(|k| (k, login)).into_iter().collect();
    let next = out.first().and_then(|(kind, _)| handover(ctx, *kind, Scene::Login)?.shell);
    // AI 代理几乎都用 bash，只要机器上有就一并照顾；其余看用户有没有配置过。
    let has = |files: &[&str]| files.iter().any(|f| ctx.home.join(f).exists());
    let zsh = has(&[".zshrc", ".zshenv", ".zprofile"]);
    for (kind, used) in
        [(ShellKind::Bash, true), (ShellKind::Zsh, zsh), (ShellKind::Fish, has(&[".config/fish/config.fish"]))]
    {
        if (used || next == Some(kind))
            && !out.iter().any(|(k, _)| *k == kind)
            && let Some(exe) = kind.find()
        {
            out.push((kind, exe));
        }
    }
    out
}

/// Windows 上本机可用的 shell，Windows PowerShell 5.1 排第一。
#[cfg(windows)]
pub fn shells(ctx: &Ctx) -> Vec<(ShellKind, PathBuf)> {
    win::shells(ctx)
}

/// 启动脚本里写着要换成另一个 shell，如 `[ -t 1 ] && exec zsh`。
///
/// 不能用 `chsh` 的机器上大家都这样写。多半带着“有终端才换”的条件，普通的试跑看不出来，所以先从文本里认。
fn handover(ctx: &Ctx, kind: ShellKind, scene: Scene) -> Option<Handover> {
    let vars = Vars::from([("HOME".to_owned(), ctx.home.display().to_string())]);
    let read = |path: &Path| sys::read_text(path).unwrap_or_default();
    let texts: Vec<(PathBuf, String)> =
        rc::paths(kind, &ctx.home, &vars).into_iter().map(|p| (p.clone(), read(&p))).collect();
    let rc = |path: &Path| path.ends_with(".bashrc");
    // 新标签页不读登录配置；登录时读不读 .bashrc，要看登录配置里有没有加载它。
    let loaded = texts.iter().any(|(path, text)| !rc(path) && text.contains("bashrc"));
    let counts = |path: &Path| kind != ShellKind::Bash || rc(path) != (scene == Scene::Login) || (rc(path) && loaded);
    texts.iter().filter(|(path, _)| counts(path)).find_map(|(_, text)| {
        // 很多人把配置拆到别的文件里，再往下看一层。很大的是 nvm.sh 这类程序，不是配置。
        let inner = rc::sourced(text, &vars).into_iter().map(|p| read(&p)).filter(|t| t.len() < 64 << 10);
        std::iter::once(text.clone()).chain(inner).find_map(|t| rc::handover(&t)).filter(|h| h.shell != Some(kind))
    })
}

/// 写在配置里、打开终端却看不到的变量。懒加载的 nvm 用到时才设，也有人忘了 `export`；
/// `environment.d` 只有桌面会话才读，`go env -w` 记在 Go 自己的文件里。
#[cfg(unix)]
pub fn written(ctx: &Ctx, vars: &Vars) -> Vars {
    let read = |path: &Path| sys::read_text(path).unwrap_or_default();
    let config = vars.get("XDG_CONFIG_HOME").map_or_else(|| ctx.home.join(".config"), PathBuf::from);
    let scripts = shells(ctx).into_iter().flat_map(|(kind, _)| rc::paths(kind, &ctx.home, vars));
    let mut texts: Vec<String> = scripts.map(|path| read(&path)).collect();
    // 很多人把配置拆到别的文件里，再往下看一层。很大的是 nvm.sh 这类程序，不是配置。
    let inner: Vec<PathBuf> = texts.iter().flat_map(|text| rc::sourced(text, vars)).collect();
    texts.extend(inner.iter().map(|path| read(path)).filter(|text| text.len() < 64 << 10));
    let drops = fs::read_dir(config.join("environment.d")).into_iter().flatten().flatten().map(|e| e.path());
    let drops = drops.filter(|path| path.extension().is_some_and(|ext| ext == "conf"));
    texts.extend(drops.chain([config.join("go/env")]).map(|path| read(&path)));
    texts.iter().flat_map(|text| rc::assigned(text, vars)).collect()
}

/// Windows 上写在 PowerShell `$PROFILE`、Git Bash 启动文件与 `%AppData%\go\env` 里的变量。
#[cfg(windows)]
pub fn written(ctx: &Ctx, vars: &Vars) -> Vars {
    win::written(ctx, vars)
}

/// 一次全新会话的初始环境，不沿用当前进程里可能已经弄脏的变量。`given` 是容器和 WSL 从外面给的那些。
#[cfg(unix)]
fn fresh_env(ctx: &Ctx, given: Option<Vars>) -> Vars {
    // 这个文件由 SSH、桌面的登录过程读取，从外面直接进容器时没有这一步。
    let global = if given.is_some() { None } else { fs::read_to_string("/etc/environment").ok() };
    let mut env = given.unwrap_or_default();
    env.entry("PATH".to_owned()).or_insert_with(|| sys::BASE_PATH.to_owned());
    env.extend([
        ("HOME".to_owned(), sys::home_dir().unwrap_or_else(|| ctx.home.clone()).display().to_string()),
        ("SHELL".to_owned(), sys::login_shell().display().to_string()),
        ("TERM".to_owned(), "xterm-256color".to_owned()),
    ]);
    env.remove("SHLVL");
    for key in ["USER", "LOGNAME", "LANG", "XDG_RUNTIME_DIR", "SSH_AUTH_SOCK", "WSL_DISTRO_NAME", "CODAMEND_HOME"] {
        if let Ok(v) = std::env::var(key) {
            env.insert(key.to_owned(), v);
        }
    }
    for line in global.unwrap_or_default().lines() {
        if let Some((k, v)) = line.trim().trim_start_matches("export ").split_once('=')
            && !k.starts_with('#')
        {
            env.insert(k.trim().to_owned(), v.trim().trim_matches(['"', '\'']).to_owned());
        }
    }
    env
}

/// 夹在 PATH 两头的记号，真实的目录里没有它们。
#[cfg(unix)]
const ENDS: [&str; 2] = ["/codamend-head", "/codamend-tail"];

/// 一种启动方式，和看到的 PATH 对得上多少。
#[cfg(unix)]
#[derive(Debug, PartialEq)]
struct Trace {
    /// 去掉启动脚本加的，剩下哪几项，那就是原来有的。
    left: Vec<usize>,
    /// 启动脚本加的目录里，有几项没找到。
    odd: usize,
    /// PATH 被整个重设，原来有什么已经看不出来。Debian 的 `/etc/profile` 就是这样。
    reset: bool,
}

/// 启动脚本把夹着记号的 PATH 变成了 `ran`，看 `now` 是不是也这样来的。
#[cfg(unix)]
fn trace(now: &[PathBuf], ran: &[PathBuf]) -> Option<Trace> {
    let at = |end: &str| ran.iter().position(|dir| dir == Path::new(end));
    let ends = at(ENDS[0]).zip(at(ENDS[1]));
    let (front, back) = ends.map_or((ran, &[][..]), |(head, tail)| (&ran[..head], &ran[tail + 1..]));
    let mut left: Vec<usize> = (0..now.len()).collect();
    let mut odd = 0;
    // 加在前面的从前往后找，加在后面的从后往前找：原来就有的同一个目录要留着。
    for dir in front {
        left.iter().position(|i| now[*i] == *dir).map_or_else(|| odd += 1, |i| _ = left.remove(i));
    }
    for dir in back.iter().rev() {
        left.iter().rposition(|i| now[*i] == *dir).map_or_else(|| odd += 1, |i| _ = left.remove(i));
    }
    let found = Trace { left, odd, reset: ends.is_none() };
    // 重设过的就只剩启动脚本给的，一项都不会少。
    (found.left.len() < now.len() && (odd == 0 || !found.reset)).then_some(found)
}

/// 容器和 WSL 从外面给的环境。
#[cfg(unix)]
struct Given {
    env: Vars,
    /// 退不回最初的样子，这份是猜的。
    guess: bool,
}

/// 会话最初得到的环境。只看得到启动脚本改过之后的，就把各种启动方式都重演一遍，认出是哪一种造成的，再退回去。
#[cfg(unix)]
fn given(ctx: &Ctx, shells: &[(ShellKind, PathBuf)]) -> Option<Given> {
    let (env, touched) = sys::given_env()?;
    let mut env = parse_env(&env);
    if !touched {
        return Some(Given { env, guess: false });
    }
    let real = |list: &[PathBuf]| list.iter().map(|dir| sys::real_path(dir)).collect::<Vec<_>>();
    // 这里比的是 PATH 里怎么写的，波浪号照原样。
    let split = |env: &Vars| split_path(env, ShellKind::Sh);
    let path = split(&env);
    let now = real(&path);
    // Dev Containers 会把镜像给的变量抄一份到 /etc/environment。WSL 的那份里没有 Windows 的 PATH，不能用。
    let copy = fresh_env(ctx, None);
    let told = !sys::in_wsl() && copy.get("PATH").is_some_and(|path| path != sys::BASE_PATH);
    if told && real(&split(&copy)).iter().all(|dir| now.contains(dir)) {
        return Some(Given { env: copy, guess: false });
    }
    let marked = format!("{}:{}:{}", ENDS[0], sys::BASE_PATH, ENDS[1]);
    let clean = &fresh_env(ctx, Some(Vars::from([("PATH".to_owned(), marked)])));
    let runs: Vec<Probe> = std::thread::scope(|scope| {
        let ways = shells.iter().flat_map(|shell| [Scene::Agent, Scene::Login, Scene::Terminal].map(|s| (s, shell)));
        let jobs: Vec<_> = ways.map(|(s, (kind, exe))| scope.spawn(move || start(s, *kind, exe, clean))).collect();
        jobs.into_iter().filter_map(|job| job.join().ok().flatten()).collect()
    });
    // 完全对得上的优先，其次看哪一种对上的多：先看 PATH，再看别的变量。
    let same = |run: &Probe| run.env.iter().filter(|(key, value)| env.get(*key) == Some(value)).count();
    let fits = runs.iter().filter_map(|run| Some((run, trace(&now, &real(&split(&run.env)))?)));
    let Some((run, found)) = fits.max_by_key(|(run, t)| (t.odd == 0, now.len() - t.left.len(), same(run))) else {
        // 没有启动脚本的痕迹，只是经过了 `bash -c`。
        return Some(Given { env, guess: false });
    };
    env.retain(|key, value| run.env.get(key) != Some(value) || clean.get(key) == Some(value));
    let rest = std::env::join_paths(found.left.iter().map(|i| &path[*i])).unwrap_or_default();
    let rest = if found.reset { sys::BASE_PATH.to_owned() } else { rest.to_string_lossy().into_owned() };
    env.insert("PATH".to_owned(), rest);
    Some(Given { env, guess: found.reset || found.odd > 0 })
}

#[cfg(unix)]
fn start(scene: Scene, kind: ShellKind, exe: &Path, base: &Vars) -> Option<Probe> {
    let flags: &[&str] = match scene {
        Scene::Login => &["-l", "-i"],
        Scene::Terminal => &["-i"],
        Scene::Agent => &["-l"],
        Scene::Remote | Scene::Bare => &[],
    };
    if scene != Scene::Remote {
        return launch(scene, kind, exe, flags, base);
    }
    let mut base = base.clone();
    base.extend(OVER_SSH.map(|(k, v)| (k.to_owned(), v.to_owned())));
    launch(scene, kind, exe, flags, &base)
}

/// sshd 会给的变量，bash 靠它们认出自己是被远程启动的。
#[cfg(unix)]
const OVER_SSH: [(&str, &str); 2] =
    [("SSH_CLIENT", "127.0.0.1 50000 22"), ("SSH_CONNECTION", "127.0.0.1 50000 127.0.0.1 22")];

/// 用 `ssh 主机 '命令'` 启动时，这个 shell 读不读启动脚本。不读的和定时任务一样，救援影响不到它。
///
/// zsh 读 `.zshenv`，fish 读全部，dash 不读。bash 读不读 `.bashrc` 是编译时定的：
/// Debian、Ubuntu、Fedora 的读，Arch、Alpine 的不读，所以拿一个空的家目录试一次。
#[cfg(unix)]
fn reads_over_ssh(kind: ShellKind, exe: &Path) -> bool {
    static BASH: OnceLock<bool> = OnceLock::new();
    let ask = || {
        let home = sys::temp_dir("ssh");
        let _ = fs::write(home.join(".bashrc"), "echo codamend-read\n");
        let mut cmd = Command::new(exe);
        let out = sys::capture(cmd.args(["-c", ":"]).env_clear().env("HOME", &home).envs(OVER_SSH));
        let _ = fs::remove_dir_all(home);
        out.is_ok_and(|out| out.stdout.contains("codamend-read"))
    };
    match kind {
        ShellKind::Bash => *BASH.get_or_init(ask),
        ShellKind::Zsh | ShellKind::Fish => true,
        ShellKind::Sh => false,
    }
}

/// 让 shell 把自己的环境写进文件的命令。
#[cfg(unix)]
fn dump(file: &Path) -> Option<String> {
    Some(format!("{} __env {}", sys::quote(&std::env::current_exe().ok()?), sys::quote(file)))
}

#[cfg(unix)]
fn launch(scene: Scene, kind: ShellKind, exe: &Path, flags: &[&str], base: &Vars) -> Option<Probe> {
    let dir = sys::temp_dir("probe");
    let (env_file, type_file) = (dir.join("env"), dir.join("types"));
    let dump = dump(&env_file)?;
    let types = match kind {
        ShellKind::Bash => {
            format!("for c in {WATCHED}; do echo \"$c $(type -t $c)\"; done > {}", sys::quote(&type_file))
        }
        ShellKind::Zsh => {
            format!("for c in {WATCHED}; do echo \"$c ${{$(whence -w $c)##*: }}\"; done > {}", sys::quote(&type_file))
        }
        ShellKind::Fish => {
            format!("for c in {WATCHED}; echo $c (type -t $c 2>/dev/null); end > {}", sys::quote(&type_file))
        }
        ShellKind::Sh => ":".into(),
    };
    let mut cmd = Command::new(exe);
    cmd.args(flags).arg("-c").arg(format!("{dump}; {types}")).env_clear().envs(base);
    let out = sys::capture(cmd.current_dir(sys::start_dir(base))).ok();
    let env = fs::read(&env_file).ok().map(|b| parse_env(&b));
    let types = fs::read_to_string(&type_file).unwrap_or_default();
    let _ = fs::remove_dir_all(dir);
    let (mut env, out) = (env?, out?);
    env.remove(BY);
    let shadows = types
        .lines()
        .filter_map(|l| l.split_once(' '))
        .filter(|(_, t)| matches!(*t, "function" | "alias"))
        .map(|(c, t)| (c.to_owned(), t.to_owned()))
        .collect();
    // 没有终端时交互式 shell 的固定抱怨，不是用户的问题。
    let noise = [
        "cannot set terminal process group",
        "no job control in this shell",
        "can't change option: zle",
        "can't access tty",
        "job control turned off",
        // 自动进 tmux、screen 的语句，在真的终端里不会这样。
        "open terminal failed: not a terminal",
        "no sessions",
        "no server running on",
        "Must be connected to a terminal",
    ];
    let errors = out
        .stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !noise.iter().any(|n| l.contains(n)))
        .map(str::to_owned)
        .collect();
    let path = split_path(&env, kind);
    Some(Probe { scene, shell: kind, via: None, path, env, shadows, errors, elapsed: out.elapsed })
}

/// 启动脚本换上来的 shell，和它继承到的环境。
#[cfg(unix)]
struct Relay {
    kind: ShellKind,
    exe: PathBuf,
    login: bool,
    env: Vars,
    /// 换上来之前花的时间。
    before: Duration,
}

/// 假装已经在里面，免得真的打开 tmux 之类的会话。
#[cfg(unix)]
const INSIDE: [(&str, &str); 3] = [("TMUX", "/tmp/codamend,0,0"), ("STY", "0.codamend"), ("ZELLIJ", "0")];

/// 看启动脚本最后把终端交给了谁。
///
/// 输出接在伪终端上，“有终端才换”的条件就成立；命令从标准输入喂进去，接着读它的就是用户真正面对的那个 shell。
/// 换上来的 shell 这时不是交互式的，不会读自己的交互配置，取到的正好是交接那一刻的环境。
#[cfg(unix)]
fn relay(scene: Scene, exe: &Path, base: &Vars) -> Option<Relay> {
    let dir = sys::temp_dir("relay");
    let (input, env_file) = (dir.join("in"), dir.join("env"));
    // 启动脚本里有提问时会吃掉几行，所以多写几遍。
    // 写完就结束那个 shell：正常退出的话，这几行会记进用户的历史。
    fs::write(&input, format!("{} --last\n", dump(&env_file)?).repeat(5)).ok()?;
    let mut cmd = Command::new(exe);
    cmd.args(if scene == Scene::Login { &["-l", "-i"][..] } else { &["-i"] }).env_clear().envs(base).envs(INSIDE);
    let began = Instant::now();
    let _ = sys::run_on_screen(cmd.current_dir(sys::start_dir(base)), &input);
    let before = began.elapsed();
    let env = fs::read(&env_file).ok().map(|b| parse_env(&b));
    let _ = fs::remove_dir_all(dir);
    let mut env = env?;
    let by = env.remove(BY)?;
    let mut words = by.split('\n');
    let exe = PathBuf::from(words.next()?);
    let login = words.next().is_some_and(|name| name.starts_with('-')) || words.any(|w| ["-l", "--login"].contains(&w));
    env.retain(|k, v| !INSIDE.contains(&(k.as_str(), v.as_str())));
    Some(Relay { kind: ShellKind::of(&exe)?, exe, login, env, before })
}

/// 记着是哪个程序启动了 `codamend __env`：路径和各个参数，一行一个。
const BY: &str = "_CODAMEND_BY";

/// 由 `codamend __env` 写出：以 NUL 分隔的环境变量。`last` 表示写完就结束启动它的 shell。
pub fn dump_env(file: &Path, last: bool) -> std::io::Result<()> {
    let mut buf = Vec::new();
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        for (k, v) in std::env::vars_os() {
            buf.extend_from_slice(k.as_bytes());
            buf.push(b'=');
            buf.extend_from_slice(v.as_bytes());
            buf.push(0);
        }
        if let Some((exe, args)) = sys::parent() {
            buf.extend_from_slice(format!("{BY}={}\n{}\0", exe.display(), args.join("\n")).as_bytes());
        }
    }
    #[cfg(windows)]
    {
        for (k, v) in std::env::vars_os() {
            buf.extend_from_slice(k.to_string_lossy().as_bytes());
            buf.push(b'=');
            buf.extend_from_slice(v.to_string_lossy().as_bytes());
            buf.push(0);
        }
        if let Some((exe, args)) = win::safe_parent() {
            buf.extend_from_slice(format!("{BY}={}\n{}\0", exe.display(), args.join("\n")).as_bytes());
        }
    }
    // 先写的算数：换上来的 shell 退出之后，原来的那个可能又接着读。
    let wrote = fs::File::create_new(file).and_then(|mut file| std::io::Write::write_all(&mut file, &buf));
    if last {
        #[cfg(unix)]
        sys::kill_parent();
        #[cfg(windows)]
        let _ = std::panic::catch_unwind(sys::kill_parent);
    }
    wrote
}

fn parse_env(bytes: &[u8]) -> Vars {
    bytes
        .split(|b| *b == 0)
        .filter_map(|kv| {
            let text = String::from_utf8_lossy(kv);
            let (k, v) = text.split_once('=')?;
            (!k.is_empty()).then(|| (k.to_owned(), v.to_owned()))
        })
        .collect()
}

/// PATH 里的目录。家目录是符号链接时换成真实路径的写法，才能和盘点的结果对上。
///
/// 只换家目录这一段：更深处的链接（如 SDKMAN 的 `current`）是用户的选择，要原样保留。
#[cfg(unix)]
fn split_path(env: &Vars, shell: ShellKind) -> Vec<PathBuf> {
    let home = env.get("HOME").map(PathBuf::from).unwrap_or_default();
    let real = sys::real_path(&home);
    let dirs = env.get("PATH").into_iter().flat_map(std::env::split_paths);
    dirs.map(|dir| match (dir.strip_prefix(&home), dir.strip_prefix("~")) {
        (Ok(rest), _) if home != real => real.join(rest),
        // `PATH="~/bin:$PATH"` 里的波浪号没有展开，只有 bash 找命令时会自己展开。
        (_, Ok(rest)) if shell == ShellKind::Bash => real.join(rest),
        _ => dir,
    })
    .collect()
}

/// 会话最初的环境退不回去时，看不到的是这个入口：它直接用镜像给的 PATH，不经过登录脚本。
pub const DIRECT: &str = "直接在容器里打开的终端";

pub struct Probes {
    pub ok: Vec<Probe>,
    /// 没能取到环境的入口：那里用的是哪个版本，我们不知道。
    pub blind: Vec<String>,
}

/// 试着打开一个入口的结果。没有环境的，用 `name` 告诉用户是哪一个。
#[cfg(unix)]
struct Entry {
    scene: Scene,
    name: String,
    probe: Option<Probe>,
}

/// 打开一个交互式入口。启动脚本里换了 shell 的，用户真正面对的是换上来的那个，排在前面。
#[cfg(unix)]
fn open(ctx: &Ctx, scene: Scene, kind: ShellKind, exe: &Path, base: &Vars) -> Vec<Entry> {
    let name = format!("{} {}", kind.name(), if scene == Scene::Login { "-lic" } else { "-ic" });
    let began = Instant::now();
    // 等了很久才放弃的是卡住了，再试一次只会再等一遍。
    let quick = || began.elapsed() < Duration::from_secs(10);
    let seen = start(scene, kind, exe, base).or_else(|| {
        // 很多人让终端一打开就进 tmux。那样看到的是 tmux 里面的 shell，所以装作已经在里面再试一次。
        let mut inside = base.clone();
        inside.extend(INSIDE.map(|(k, v)| (k.to_owned(), v.to_owned())));
        quick().then(|| start(scene, kind, exe, &inside))?
    });
    let sign = handover(ctx, kind, scene);
    let mut out = Vec::new();
    if (seen.is_none() && quick()) || sign.is_some() {
        let taken = relay(scene, exe, base).filter(|r| seen.is_none() || r.kind != kind);
        // `exec "$SHELL"` 要看那时 SHELL 是什么。
        let shell = || seen.as_ref().and_then(|p| ShellKind::of(Path::new(p.env.get("SHELL")?)));
        let next = sign.as_ref().and_then(|s| s.shell.or_else(shell)).filter(|next| *next != kind);
        // 写着要换，却没有换：多半是条件模拟不出来，比如要求输入也来自终端。拿它跑完启动脚本之后的环境接着看。
        let taken = taken.or_else(|| {
            let (kind, seen) = (next?, seen.as_ref()?);
            let (env, before) = (seen.env.clone(), seen.elapsed);
            Some(Relay { kind, exe: kind.find()?, login: sign.as_ref()?.login, env, before })
        });
        if let Some(to) = taken.as_ref().map(|r| r.kind).or(next) {
            let probe = taken.and_then(|r| {
                let flags: &[&str] = if r.login { &["-l", "-i"] } else { &["-i"] };
                let via = (r.kind != kind).then_some(kind);
                let probe = launch(scene, r.kind, &r.exe, flags, &r.env)?;
                Some(Probe { via, elapsed: r.before + probe.elapsed, ..probe })
            });
            out.push(Entry { scene, name: format!("{name} → {}", to.name()), probe });
        }
    }
    // 换掉了就不会再回来，原来那个本来就没有环境可看。
    if seen.is_some() || out.is_empty() {
        out.push(Entry { scene, name, probe: seen });
    }
    out
}

/// 并行探测全部入口，日常面对的排在前面。
///
/// 登录 shell 看四个入口。其余的只要配置过，也要看新标签页和代理入口：有人在终端软件或 tmux 里指定了它，
/// 而救援会改它的启动脚本，改过的都得真的跑一遍。
#[cfg(unix)]
pub fn collect(ctx: &Ctx) -> Probes {
    let shells = shells(ctx);
    // 救援前后要从同一个起点看，而启动脚本改过之后就认不出来了，所以只认一次。
    static GIVEN: OnceLock<Option<Given>> = OnceLock::new();
    let given = GIVEN.get_or_init(|| given(ctx, &shells)).as_ref();
    let container = given.is_some() && !sys::in_wsl();
    let guess = container && given.is_some_and(|g| g.guess);
    let base = fresh_env(ctx, given.map(|g| g.env.clone()));
    let agent = |(kind, exe): &(ShellKind, PathBuf)| Entry {
        scene: Scene::Agent,
        name: format!("{} -lc", kind.name()),
        probe: start(Scene::Agent, *kind, exe, &base),
    };
    let first = shells.first().map(agent);
    // 桌面会话登录时已经跑过一遍登录配置，新标签页在它之上再读交互配置。容器里没有登录这一步。
    let login = first.as_ref().and_then(|e| e.probe.as_ref()).filter(|_| !container);
    let mut session = login.map_or_else(|| base.clone(), |p| p.env.clone());
    // 终端里的 shell 是第一层，有些启动脚本靠这个判断要不要换 shell。
    session.remove("SHLVL");
    let (base, session, agent) = (&base, &session, &agent);
    let (mut entries, remote): (Vec<Entry>, Option<Entry>) = std::thread::scope(|scope| {
        let mut jobs = Vec::new();
        let far = shells.first().map(|(kind, exe)| {
            scope.spawn(move || {
                reads_over_ssh(*kind, exe).then(|| Entry {
                    scene: Scene::Remote,
                    name: format!("{} -c（ssh 主机 '命令'）", kind.name()),
                    probe: start(Scene::Remote, *kind, exe, base),
                })
            })
        });
        for (i, shell) in shells.iter().enumerate() {
            let (kind, exe) = shell;
            if i == 0 {
                jobs.push(scope.spawn(move || open(ctx, Scene::Login, *kind, exe, base)));
            }
            jobs.push(scope.spawn(move || open(ctx, Scene::Terminal, *kind, exe, session)));
            if i > 0 {
                jobs.push(scope.spawn(move || vec![agent(shell)]));
            }
        }
        let found = jobs.into_iter().flat_map(|job| job.join().unwrap_or_default()).collect();
        (found, far.and_then(|job| job.join().ok()?))
    });
    let own = shells.first().map_or("", |(kind, _)| kind.name());
    let at = entries.iter().position(|e| !e.name.starts_with(&format!("{own} "))).unwrap_or(entries.len());
    remote.into_iter().chain(first).for_each(|e| entries.insert(at, e));
    if container {
        // 平时是直接在容器里打开一个 shell，不经过登录。
        entries.sort_by_key(|e| e.scene != Scene::Terminal);
    }
    let relayed: Vec<ShellKind> =
        entries.iter().filter_map(|e| e.probe.as_ref().filter(|p| p.via.is_some())).map(|p| p.shell).collect();
    let mut out = Probes { ok: Vec::new(), blind: Vec::new() };
    if guess {
        // 猜出来的不能当真。
        entries.retain(|e| e.scene != Scene::Terminal);
        out.blind.push(DIRECT.into());
    }
    for Entry { name, probe, .. } in entries {
        match probe {
            // 已经看过它从登录 shell 里换上来的样子，那才是用户平时见到的。
            Some(p) if p.via.is_none() && p.scene == Scene::Terminal && relayed.contains(&p.shell) => {}
            Some(p) => out.ok.push(p),
            None => out.blind.push(name),
        }
    }
    out.ok.push(Probe {
        scene: Scene::Bare,
        shell: ShellKind::Bash,
        via: None,
        // cron 用 sh 运行命令，不展开波浪号。
        path: split_path(base, ShellKind::Sh),
        env: base.clone(),
        shadows: Vec::new(),
        errors: Vec::new(),
        elapsed: Duration::ZERO,
    });
    out
}

/// Windows 入口探测：先从注册表按 `CreateEnvironmentBlock` 合成干净基准，再并行核对 PowerShell、cmd 与 Git Bash。
#[cfg(windows)]
pub fn collect(ctx: &Ctx) -> Probes {
    win::collect(ctx)
}

#[cfg(windows)]
mod win {
    use std::{
        collections::BTreeMap,
        ffi::OsStr,
        fs, io,
        os::windows::{ffi::OsStrExt, process::CommandExt},
        panic::{AssertUnwindSafe, catch_unwind},
        path::{Path, PathBuf},
        process::{Command, Stdio},
        ptr::{null, null_mut},
        time::{Duration, Instant},
    };

    use super::{Probe, Probes, Scene, ShellKind, Vars, WATCHED, parse_env};
    use crate::{
        git, rc,
        state::Ctx,
        sys::{self, Captured},
        win::{
            registry::{CMD_AUTORUN_SUBKEY, ENV_TEST_REG_ROOT, RegHive, RegRoot, RegType, RegValue},
            vars::{DEFAULT_PATHEXT, LOADER_PATH_LIMIT, expand_percent, normalize_win_path},
        },
    };

    /// 单个 shell 探测超时：并发编译机器负载高时留足余量，又防止配置脚本阻塞等待输入。
    const SHELL_TIMEOUT: Duration = Duration::from_secs(15);

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const HKEY_CURRENT_USER: isize = -0x7FFF_FFFFisize; // 0x80000001
    const HKEY_LOCAL_MACHINE: isize = -0x7FFF_FFFEisize; // 0x80000002
    const KEY_READ: u32 = 0x20019;
    const ERROR_SUCCESS: u32 = 0;
    const ERROR_FILE_NOT_FOUND: u32 = 2;
    const ERROR_MORE_DATA: u32 = 234;
    const ERROR_NO_MORE_ITEMS: u32 = 259;

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    const JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK: u32 = 0x0000_1000;
    const KF_FLAG_DONT_VERIFY: u32 = 0x0000_4000;

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    /// `FOLDERID_Documents` (`{FDD39AD0-238F-46AF-ADB4-6C85480369C7}`)，兼容 OneDrive 文档重定向。
    const FOLDERID_DOCUMENTS: Guid = Guid {
        data1: 0xFDD3_9AD0,
        data2: 0x238F,
        data3: 0x46AF,
        data4: [0xAD, 0xB4, 0x6C, 0x85, 0x48, 0x03, 0x69, 0xC7],
    };

    /// `FOLDERID_RoamingAppData` (`{3EB685DB-65F9-4CF6-A03A-E3EF65729F3D}`)。
    const FOLDERID_ROAMING_APPDATA: Guid = Guid {
        data1: 0x3EB6_85DB,
        data2: 0x65F9,
        data3: 0x4CF6,
        data4: [0xA0, 0x3A, 0xE3, 0xEF, 0x65, 0x72, 0x9F, 0x3D],
    };

    /// `FOLDERID_LocalAppData` (`{F1B32785-6FBA-4FCF-9D55-7B8E7F157091}`)。
    const FOLDERID_LOCAL_APPDATA: Guid = Guid {
        data1: 0xF1B3_2785,
        data2: 0x6FBA,
        data3: 0x4FCF,
        data4: [0x9D, 0x55, 0x7B, 0x8E, 0x7F, 0x15, 0x70, 0x91],
    };

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectExtendedLimitInformation {
        basic: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetWindowsDirectoryW(buf: *mut u16, size: u32) -> u32;
        fn GetSystemDirectoryW(buf: *mut u16, size: u32) -> u32;
        fn CreateJobObjectW(attrs: *const u8, name: *const u16) -> *mut core::ffi::c_void;
        fn SetInformationJobObject(
            job: *mut core::ffi::c_void,
            class: u32,
            info: *const core::ffi::c_void,
            len: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: *mut core::ffi::c_void, proc: *mut core::ffi::c_void) -> i32;
        fn TerminateJobObject(job: *mut core::ffi::c_void, exit_code: u32) -> i32;
        fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
        fn MultiByteToWideChar(
            code_page: u32,
            flags: u32,
            src: *const u8,
            src_len: i32,
            dst: *mut u16,
            dst_len: i32,
        ) -> i32;
    }

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(hive: isize, subkey: *const u16, options: u32, sam: u32, out: *mut isize) -> u32;
        fn RegCloseKey(key: isize) -> u32;
        fn RegQueryInfoKeyW(
            key: isize,
            class: *mut u16,
            class_len: *mut u32,
            reserved: *mut u32,
            subkeys: *mut u32,
            max_subkey_len: *mut u32,
            max_class_len: *mut u32,
            values: *mut u32,
            max_value_name_len: *mut u32,
            max_value_len: *mut u32,
            sec_desc: *mut u32,
            last_write: *mut u64,
        ) -> u32;
        fn RegEnumValueW(
            key: isize,
            index: u32,
            value_name: *mut u16,
            value_name_len: *mut u32,
            reserved: *mut u32,
            kind: *mut u32,
            data: *mut u8,
            data_len: *mut u32,
        ) -> u32;
        fn RegQueryValueExW(
            key: isize,
            value_name: *const u16,
            reserved: *mut u32,
            kind: *mut u32,
            data: *mut u8,
            data_len: *mut u32,
        ) -> u32;
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHGetKnownFolderPath(rfid: *const Guid, flags: u32, token: isize, out_path: *mut *mut u16) -> i32;
    }

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoTaskMemFree(pv: *mut core::ffi::c_void);
    }

    /// 跨模块调用的统一大写规范键名：Windows 环境变量大小写不敏感，但 Rust `BTreeMap` 区分大小写，
    /// 注册表和 `cmd`/`PowerShell` 常输出 `Path`，其余模块固定按 `PATH`、`JAVA_HOME` 等大写键读取。
    const CANONICAL_UPPER_KEYS: &[&str] = &[
        "PATH",
        "PATHEXT",
        "USERPROFILE",
        "HOME",
        "APPDATA",
        "LOCALAPPDATA",
        "TEMP",
        "TMP",
        "HOMEDRIVE",
        "HOMEPATH",
        "USERNAME",
        "USERDOMAIN",
        "COMPUTERNAME",
        "OS",
        "PROCESSOR_ARCHITECTURE",
        "NUMBER_OF_PROCESSORS",
        "ALLUSERSPROFILE",
        "PUBLIC",
        "JAVA_HOME",
        "JDK_HOME",
        "JRE_HOME",
        "GOROOT",
        "GOPATH",
        "GOMODCACHE",
        "PYTHONHOME",
        "PYTHONPATH",
        "NODE_OPTIONS",
        "NODE_PATH",
        "VIRTUAL_ENV",
        "CONDA",
        "CONDA_PREFIX",
        "CONDA_DEFAULT_ENV",
        "CONDA_SHLVL",
        "FNM_DIR",
        "FNM_MULTISHELL_PATH",
        "NVM_HOME",
        "NVM_DIR",
        "NVM_SYMLINK",
        "VOLTA_HOME",
        "PNPM_HOME",
        "MISE_DATA_DIR",
        "PYENV",
        "PYENV_HOME",
        "PYENV_ROOT",
        "PYENV_VERSION",
        "SCOOP",
        "SCOOP_GLOBAL",
        "UV_PYTHON_INSTALL_DIR",
        "UV_TOOL_DIR",
        "JABBA_HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
        "GEMINI_CLI_HOME",
        "COPILOT_HOME",
        "GROK_HOME",
        "QWEN_HOME",
        "KIMI_CODE_HOME",
        "CODEBUDDY_CONFIG_DIR",
        "QODER_CONFIG_DIR",
        "QODERCN_CONFIG_DIR",
        "CLINE_DIR",
        "KIRO_HOME",
        "DEVIN_CONFIG_HOME",
        "GOOSE_PATH_ROOT",
        "CONTINUE_GLOBAL_DIR",
        "CODAMEND_HOME",
        ENV_TEST_REG_ROOT,
    ];

    const CANONICAL_MIXED_KEYS: &[&str] = &[
        "SystemRoot",
        "SystemDrive",
        "ComSpec",
        "windir",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "CommonProgramFiles",
        "CommonProgramFiles(x86)",
        "CommonProgramW6432",
        "ProgramData",
        "ChocolateyInstall",
    ];

    fn canonical_key(key: &str) -> String {
        if let Some(&upper) = CANONICAL_UPPER_KEYS.iter().find(|k| k.eq_ignore_ascii_case(key)) {
            return upper.to_owned();
        }
        if let Some(&mixed) = CANONICAL_MIXED_KEYS.iter().find(|k| k.eq_ignore_ascii_case(key)) {
            return mixed.to_owned();
        }
        key.to_owned()
    }

    pub(super) fn get_ci<'a>(map: &'a Vars, key: &str) -> Option<&'a str> {
        if let Some(v) = map.get(key) {
            return Some(v.as_str());
        }
        map.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str())
    }

    fn insert_ci(map: &mut Vars, key: &str, value: String) {
        let canon = canonical_key(key);
        if !map.contains_key(&canon)
            && let Some(old) = map.keys().find(|k| k.eq_ignore_ascii_case(&canon)).cloned()
        {
            map.remove(&old);
        }
        map.insert(canon, value);
    }

    fn normalize_vars(raw: Vars) -> Vars {
        let mut out = Vars::new();
        for (k, v) in raw {
            if !k.is_empty() && !k.starts_with('=') {
                insert_ci(&mut out, &k, v);
            }
        }
        out
    }

    /// 内核 `GetWindowsDirectoryW`，彻底不依赖当前进程可能被污染或清空的 `std::env`。
    fn windows_dir() -> PathBuf {
        let mut buf = [0u16; 512];
        // SAFETY: 传入栈上固定长 UTF-16 缓冲区与元素长度。
        let len = unsafe { GetWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
        if len > 0 && len < buf.len() {
            PathBuf::from(String::from_utf16_lossy(&buf[..len]))
        } else {
            PathBuf::from(r"C:\Windows")
        }
    }

    /// 内核 `GetSystemDirectoryW`（通常为 `C:\Windows\System32`）。
    fn system32_dir() -> PathBuf {
        let mut buf = [0u16; 512];
        // SAFETY: 传入栈上固定长 UTF-16 缓冲区与元素长度。
        let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
        if len > 0 && len < buf.len() {
            PathBuf::from(String::from_utf16_lossy(&buf[..len]))
        } else {
            windows_dir().join("System32")
        }
    }

    fn known_folder(id: &Guid) -> Option<PathBuf> {
        let mut ptr: *mut u16 = null_mut();
        // SAFETY: `SHGetKnownFolderPath` 成功时分配以 NUL 结尾的 UTF-16 字符串，随后立即由 `CoTaskMemFree` 释放。
        let hr = unsafe { SHGetKnownFolderPath(id, KF_FLAG_DONT_VERIFY, 0, &mut ptr) };
        if hr != 0 || ptr.is_null() {
            if !ptr.is_null() {
                unsafe { CoTaskMemFree(ptr.cast()) };
            }
            return None;
        }
        let text = unsafe {
            let mut len = 0usize;
            while *ptr.add(len) != 0 {
                len += 1;
            }
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len));
            CoTaskMemFree(ptr.cast());
            s
        };
        (!text.is_empty()).then(|| PathBuf::from(text))
    }

    pub(super) fn safe_parent() -> Option<(PathBuf, Vec<String>)> {
        catch_unwind(sys::parent).ok().flatten()
    }

    /// 优先走 `win::registry::read_env_raw`；在独立开发工作树尚未合入 `win/reg` 时平滑回退到本文件只读查询。
    fn read_env_raw_safe(root: &RegRoot) -> io::Result<(BTreeMap<String, RegValue>, BTreeMap<String, RegValue>)> {
        use std::sync::atomic::{AtomicU8, Ordering};
        static STATE: AtomicU8 = AtomicU8::new(0);
        if STATE.load(Ordering::Relaxed) == 2 {
            return fallback_read_env_raw(root);
        }
        match catch_unwind(AssertUnwindSafe(|| crate::win::registry::read_env_raw(root))) {
            Ok(res) => {
                STATE.store(1, Ordering::Relaxed);
                res
            }
            Err(_) => {
                STATE.store(2, Ordering::Relaxed);
                fallback_read_env_raw(root)
            }
        }
    }

    fn read_value_safe(root: &RegRoot, hive: RegHive, subkey: &str, name: &str) -> io::Result<Option<RegValue>> {
        use std::sync::atomic::{AtomicU8, Ordering};
        static STATE: AtomicU8 = AtomicU8::new(0);
        if STATE.load(Ordering::Relaxed) == 2 {
            return fallback_read_value(root, hive, subkey, name);
        }
        match catch_unwind(AssertUnwindSafe(|| crate::win::registry::read_value(root, hive, subkey, name))) {
            Ok(res) => {
                STATE.store(1, Ordering::Relaxed);
                res
            }
            Err(_) => {
                STATE.store(2, Ordering::Relaxed);
                fallback_read_value(root, hive, subkey, name)
            }
        }
    }

    /// 优先走 `sys::capture_within`；在独立开发工作树尚未合入 `win/host` 时平滑回退到带 `CREATE_NO_WINDOW` 的作业对象捕获。
    /// 直接复用原 `cmd` 以完整保留 `cmd.exe` 所需的 `raw_arg` 原始参数。
    fn capture_within_safe(cmd: &mut Command, timeout: Duration) -> Result<Captured, String> {
        use std::sync::atomic::{AtomicU8, Ordering};
        static STATE: AtomicU8 = AtomicU8::new(0);
        if STATE.load(Ordering::Relaxed) == 2 {
            return fallback_capture_within(cmd, timeout);
        }
        match catch_unwind(AssertUnwindSafe(|| sys::capture_within(&mut *cmd, timeout))) {
            Ok(res) => {
                STATE.store(1, Ordering::Relaxed);
                res
            }
            Err(_) => {
                STATE.store(2, Ordering::Relaxed);
                fallback_capture_within(cmd, timeout)
            }
        }
    }

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain([0]).collect()
    }

    fn hive_handle(hive: RegHive) -> isize {
        match hive {
            RegHive::Hklm => HKEY_LOCAL_MACHINE,
            RegHive::Hkcu => HKEY_CURRENT_USER,
        }
    }

    fn decode_reg_value(kind_raw: u32, bytes: &[u8]) -> RegValue {
        let kind = RegType::from_raw(kind_raw);
        if matches!(kind, RegType::Sz | RegType::ExpandSz) {
            let mut u16s: Vec<u16> = bytes.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).collect();
            while u16s.last() == Some(&0) {
                u16s.pop();
            }
            let odd = !bytes.len().is_multiple_of(2);
            match String::from_utf16(&u16s) {
                Ok(text) if !odd => RegValue { kind, text, raw_bytes: None },
                Ok(text) => RegValue { kind, text, raw_bytes: Some(bytes.to_vec()) },
                Err(_) => RegValue { kind, text: String::from_utf16_lossy(&u16s), raw_bytes: Some(bytes.to_vec()) },
            }
        } else if kind_raw == 4 && bytes.len() == 4 {
            let n = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            RegValue { kind, text: n.to_string(), raw_bytes: Some(bytes.to_vec()) }
        } else {
            RegValue { kind, text: String::new(), raw_bytes: Some(bytes.to_vec()) }
        }
    }

    fn fallback_read_values(root: &RegRoot, hive: RegHive, subkey: &str) -> io::Result<BTreeMap<String, RegValue>> {
        let (real_hive, real_sub) = root.resolve(hive, subkey)?;
        let wide_sub = to_wide(&real_sub);
        let mut hkey: isize = 0;
        // SAFETY: 只读打开注册表项，句柄在下方作用域结束前由 `RegCloseKey` 关闭。
        let rc = unsafe { RegOpenKeyExW(hive_handle(real_hive), wide_sub.as_ptr(), 0, KEY_READ, &mut hkey) };
        if rc == ERROR_FILE_NOT_FOUND {
            return Ok(BTreeMap::new());
        }
        if rc != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(rc as i32));
        }
        struct KeyGuard(isize);
        impl Drop for KeyGuard {
            fn drop(&mut self) {
                unsafe { _ = RegCloseKey(self.0) };
            }
        }
        let _guard = KeyGuard(hkey);

        let (mut max_name, mut max_data) = (0u32, 0u32);
        // SAFETY: 只查询名称与数据的最大长度，其余指针允许为空。
        let _ = unsafe {
            RegQueryInfoKeyW(
                hkey,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
                &mut max_name,
                &mut max_data,
                null_mut(),
                null_mut(),
            )
        };
        let mut out = BTreeMap::new();
        let mut index = 0u32;
        loop {
            let mut name_cap = max_name.max(256) + 2;
            let mut data_cap = max_data.max(1024) + 4;
            let (name, val) = loop {
                let mut name_buf = vec![0u16; name_cap as usize];
                let mut data_buf = vec![0u8; data_cap as usize];
                let mut name_len = name_cap;
                let mut data_len = data_cap;
                let mut kind_raw = 0u32;
                // SAFETY: 传入有效缓冲区指针与容量；`RegEnumValueW` 不展开 `REG_EXPAND_SZ`。
                let err = unsafe {
                    RegEnumValueW(
                        hkey,
                        index,
                        name_buf.as_mut_ptr(),
                        &mut name_len,
                        null_mut(),
                        &mut kind_raw,
                        data_buf.as_mut_ptr(),
                        &mut data_len,
                    )
                };
                if err == ERROR_NO_MORE_ITEMS {
                    return Ok(out);
                }
                if err == ERROR_MORE_DATA {
                    name_cap = name_len.max(name_cap * 2) + 2;
                    data_cap = data_len.max(data_cap * 2) + 4;
                    continue;
                }
                if err != ERROR_SUCCESS {
                    return Err(io::Error::from_raw_os_error(err as i32));
                }
                let name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
                let val = decode_reg_value(kind_raw, &data_buf[..data_len as usize]);
                break (name, val);
            };
            out.insert(name, val);
            index += 1;
        }
    }

    fn fallback_read_value(root: &RegRoot, hive: RegHive, subkey: &str, name: &str) -> io::Result<Option<RegValue>> {
        let (real_hive, real_sub) = root.resolve(hive, subkey)?;
        let wide_sub = to_wide(&real_sub);
        let mut hkey: isize = 0;
        // SAFETY: 只读打开注册表项。
        let rc = unsafe { RegOpenKeyExW(hive_handle(real_hive), wide_sub.as_ptr(), 0, KEY_READ, &mut hkey) };
        if rc == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if rc != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(rc as i32));
        }
        struct KeyGuard(isize);
        impl Drop for KeyGuard {
            fn drop(&mut self) {
                unsafe { _ = RegCloseKey(self.0) };
            }
        }
        let _guard = KeyGuard(hkey);

        let wide_name = to_wide(name);
        let mut data_len = 0u32;
        let mut kind_raw = 0u32;
        // SAFETY: `RegQueryValueExW` 不展开 `REG_EXPAND_SZ`，保留原始类型。
        let rc =
            unsafe { RegQueryValueExW(hkey, wide_name.as_ptr(), null_mut(), &mut kind_raw, null_mut(), &mut data_len) };
        if rc == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if rc != ERROR_SUCCESS && rc != ERROR_MORE_DATA {
            return Err(io::Error::from_raw_os_error(rc as i32));
        }
        let mut cap = data_len.max(64);
        loop {
            let mut buf = vec![0u8; cap as usize];
            let mut len = cap;
            let err = unsafe {
                RegQueryValueExW(hkey, wide_name.as_ptr(), null_mut(), &mut kind_raw, buf.as_mut_ptr(), &mut len)
            };
            if err == ERROR_FILE_NOT_FOUND {
                return Ok(None);
            }
            if err == ERROR_MORE_DATA {
                cap = len.max(cap * 2) + 4;
                continue;
            }
            if err != ERROR_SUCCESS {
                return Err(io::Error::from_raw_os_error(err as i32));
            }
            return Ok(Some(decode_reg_value(kind_raw, &buf[..len as usize])));
        }
    }

    fn fallback_read_env_raw(root: &RegRoot) -> io::Result<(BTreeMap<String, RegValue>, BTreeMap<String, RegValue>)> {
        let sys_map = fallback_read_values(root, RegHive::Hklm, crate::win::registry::SYSTEM_ENV_SUBKEY)?;
        let usr_map = fallback_read_values(root, RegHive::Hkcu, crate::win::registry::USER_ENV_SUBKEY)?;
        Ok((sys_map, usr_map))
    }

    /// 解码子进程输出：优先 UTF-8，遇到中文 Windows 代码页（如 GBK 936）错误输出时回退按系统 ACP 解码。
    fn decode_console_bytes(bytes: &[u8]) -> String {
        if bytes.is_empty() {
            return String::new();
        }
        if let Ok(utf8) = std::str::from_utf8(bytes) {
            return utf8.to_owned();
        }
        // SAFETY: `CP_ACP == 0`，先测所需 UTF-16 长度再转换。
        unsafe {
            let needed = MultiByteToWideChar(0, 0, bytes.as_ptr(), bytes.len() as i32, null_mut(), 0);
            if needed > 0 {
                let mut wide = vec![0u16; needed as usize];
                let got = MultiByteToWideChar(0, 0, bytes.as_ptr(), bytes.len() as i32, wide.as_mut_ptr(), needed);
                if got > 0 {
                    return String::from_utf16_lossy(&wide[..got as usize]);
                }
            }
        }
        String::from_utf8_lossy(bytes).into_owned()
    }

    fn fallback_capture_within(cmd: &mut Command, timeout: Duration) -> Result<Captured, String> {
        use std::os::windows::io::AsRawHandle;

        struct JobGuard(*mut core::ffi::c_void);
        impl Drop for JobGuard {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe {
                        _ = TerminateJobObject(self.0, 1);
                        _ = CloseHandle(self.0);
                    }
                }
            }
        }

        let failed = |e: io::Error| format!("无法启动：{e}");
        let dir = sys::temp_dir("run");
        let result = (|| {
            let (out_path, err_path) = (dir.join("out"), dir.join("err"));
            let out_file = fs::File::create(&out_path).map_err(failed)?;
            let err_file = fs::File::create(&err_path).map_err(failed)?;
            cmd.stdin(Stdio::null()).stdout(out_file).stderr(err_file).creation_flags(CREATE_NO_WINDOW);

            // SAFETY: 创建匿名作业对象并开启关闭即终止子进程树标志。
            let job = unsafe { CreateJobObjectW(null(), null()) };
            let job_guard = JobGuard(job);
            if !job.is_null() {
                let mut info = JobObjectExtendedLimitInformation::default();
                info.basic.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;
                unsafe {
                    _ = SetInformationJobObject(
                        job,
                        JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                        (&raw const info).cast(),
                        core::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
                    );
                }
            }

            let start = Instant::now();
            let mut child = cmd.spawn().map_err(failed)?;
            if !job.is_null() {
                unsafe {
                    _ = AssignProcessToJobObject(job, child.as_raw_handle().cast());
                }
            }
            loop {
                match child.try_wait().map_err(failed)? {
                    Some(status) => {
                        let elapsed = start.elapsed();
                        // 正常退出后再显式关作业对象，避免终止仍在写缓冲的瞬间。
                        if !job_guard.0.is_null() {
                            unsafe { _ = CloseHandle(job_guard.0) };
                        }
                        core::mem::forget(job_guard);
                        let stdout = fs::read(&out_path).map(|b| decode_console_bytes(&b)).unwrap_or_default();
                        let stderr = fs::read(&err_path).map(|b| decode_console_bytes(&b)).unwrap_or_default();
                        return Ok(Captured { ok: status.success(), stdout, stderr, elapsed });
                    }
                    None if sys::stopped() || start.elapsed() > timeout => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!("等了 {} 秒没有响应", start.elapsed().as_secs()));
                    }
                    None => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        })();
        let _ = fs::remove_dir_all(dir);
        result
    }

    /// Windows PowerShell 5.1 固定位于系统目录，绝不从当前工作目录查找。
    pub(super) fn find_powershell_5() -> Option<PathBuf> {
        let exe = system32_dir().join(r"WindowsPowerShell\v1.0\powershell.exe");
        exe.is_file().then_some(exe)
    }

    /// `cmd.exe` 固定位于 `System32`。
    pub(super) fn find_cmd() -> Option<PathBuf> {
        let exe = system32_dir().join("cmd.exe");
        exe.is_file().then_some(exe)
    }

    pub(super) fn is_temp_path(path: &Path) -> bool {
        let norm = normalize_win_path(&path.to_string_lossy());
        let sys_tmp = normalize_win_path(&std::env::temp_dir().to_string_lossy());
        (!sys_tmp.is_empty() && (norm == sys_tmp || norm.starts_with(&format!(r"{sys_tmp}\"))))
            || norm.contains(r"\appdata\local\temp\")
            || norm.contains(r"\windows\temp\")
    }

    /// 识别真正的 PowerShell 7（`pwsh.exe` 旁必伴随 `pwsh.dll`），过滤掉改名拷贝的 PS 5.1 或仓库内伪造程序。
    pub(super) fn is_genuine_pwsh(exe: &Path) -> bool {
        if !exe.is_absolute() || !exe.is_file() || is_temp_path(exe) || git::tracks(exe) {
            return false;
        }
        let name_ok = exe.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("pwsh.exe"));
        if !name_ok {
            return false;
        }
        let real = sys::real_path(exe);
        real.parent().is_some_and(|dir| dir.join("pwsh.dll").is_file())
    }

    pub(super) fn find_pwsh(base: Option<&Vars>) -> Option<PathBuf> {
        let win_dir = windows_dir();
        let drive = win_dir.to_str().and_then(|s| s.get(..2)).unwrap_or("C:");
        let mut candidates = vec![
            PathBuf::from(format!(r"{drive}\Program Files\PowerShell\7\pwsh.exe")),
            PathBuf::from(format!(r"{drive}\Program Files\PowerShell\7-preview\pwsh.exe")),
        ];
        let owned;
        let env = match base {
            Some(b) => b,
            None => {
                owned = synthesize_from_env_root(None).0;
                &owned
            }
        };
        if let Some(path_val) = get_ci(env, "PATH") {
            for dir in std::env::split_paths(path_val).filter(|d| d.is_absolute()) {
                candidates.push(dir.join("pwsh.exe"));
            }
        }
        if let Some(local) = get_ci(env, "LOCALAPPDATA") {
            candidates.push(Path::new(local).join(r"Microsoft\PowerShell\pwsh.exe"));
        }
        if let Some(home) = get_ci(env, "USERPROFILE") {
            candidates.push(Path::new(home).join(r"scoop\apps\pwsh\current\pwsh.exe"));
            candidates.push(Path::new(home).join(r".dotnet\tools\pwsh.exe"));
        }
        candidates.into_iter().find(|p| is_genuine_pwsh(p))
    }

    /// 校验是否为真正的 Git for Windows `bash.exe`：
    /// 必须排除 `System32\bash.exe`、`SysWOW64\bash.exe`、`WindowsApps\bash.exe`、`Program Files\WSL\bash.exe` 等 WSL 入口
    /// （未安装 WSL 发行版时启动会卡住或报错），并核实安装根下存在 `usr\bin\msys-2.0.dll`。
    pub(super) fn is_git_bash_at(exe: &Path, sys_root: &Path, allow_temp_for_test: bool) -> bool {
        if !exe.is_absolute() || !exe.is_file() {
            return false;
        }
        if !allow_temp_for_test && is_temp_path(exe) {
            return false;
        }
        if git::tracks(exe) {
            return false;
        }
        let name_ok = exe.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("bash.exe"));
        if !name_ok {
            return false;
        }
        let norm = normalize_win_path(&exe.to_string_lossy());
        let sys_norm = normalize_win_path(&sys_root.to_string_lossy());
        if (!sys_norm.is_empty() && (norm == sys_norm || norm.starts_with(&format!(r"{sys_norm}\"))))
            || norm.contains(r"\windowsapps\")
            || norm.contains(r"\wsl\")
        {
            return false;
        }
        let Some(parent) = exe.parent() else { return false };
        let parent_name = parent.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        if !parent_name.eq_ignore_ascii_case("bin") {
            return false;
        }
        let Some(above) = parent.parent() else { return false };
        let above_name = above.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let git_root = if above_name.eq_ignore_ascii_case("usr") { above.parent() } else { Some(above) };
        let Some(git_root) = git_root else { return false };
        // 拒绝克隆在项目仓库里的伪造目录。
        if git_root.join(".git").exists() {
            return false;
        }
        git_root.join(r"usr\bin\msys-2.0.dll").is_file()
    }

    pub(super) fn find_git_bash(base: Option<&Vars>) -> Option<PathBuf> {
        let win_dir = windows_dir();
        let drive = win_dir.to_str().and_then(|s| s.get(..2)).unwrap_or("C:");
        let mut candidates = vec![
            PathBuf::from(format!(r"{drive}\Program Files\Git\bin\bash.exe")),
            PathBuf::from(format!(r"{drive}\Program Files\Git\usr\bin\bash.exe")),
            PathBuf::from(format!(r"{drive}\Program Files (x86)\Git\bin\bash.exe")),
        ];
        let owned;
        let env = match base {
            Some(b) => b,
            None => {
                owned = synthesize_from_env_root(None).0;
                &owned
            }
        };
        if let Some(path_val) = get_ci(env, "PATH") {
            for dir in std::env::split_paths(path_val).filter(|d| d.is_absolute()) {
                candidates.push(dir.join("bash.exe"));
                // Git for Windows 默认只把 `<Git>\cmd` 放进 PATH，从它旁边找 `<Git>\bin\bash.exe`。
                if dir.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.eq_ignore_ascii_case("cmd"))
                    && let Some(root) = dir.parent()
                {
                    candidates.push(root.join(r"bin\bash.exe"));
                }
            }
        }
        if let Some(local) = get_ci(env, "LOCALAPPDATA") {
            candidates.push(Path::new(local).join(r"Programs\Git\bin\bash.exe"));
        }
        if let Some(home) = get_ci(env, "USERPROFILE") {
            candidates.push(Path::new(home).join(r"scoop\apps\git\current\bin\bash.exe"));
        }
        candidates.into_iter().find(|p| is_git_bash_at(p, &win_dir, false))
    }

    pub(super) fn shells(ctx: &Ctx) -> Vec<(ShellKind, PathBuf)> {
        let (base, _, _) = synthesize_from_env_root(Some(&ctx.home));
        let mut out = Vec::new();
        if let Some(ps5) = find_powershell_5() {
            out.push((ShellKind::PowerShell, ps5));
        }
        if let Some(pwsh) = find_pwsh(Some(&base)) {
            out.push((ShellKind::Pwsh, pwsh));
        }
        if let Some(cmd) = find_cmd() {
            out.push((ShellKind::Cmd, cmd));
        }
        if let Some(bash) = find_git_bash(Some(&base)) {
            out.push((ShellKind::GitBash, bash));
            if let Some(h) = super::handover(ctx, ShellKind::GitBash, Scene::Login)
                && let Some(next) = h.shell
                && (h.login || next != ShellKind::GitBash)
                && !out.iter().any(|(k, _)| *k == next)
                && let Some(exe) = next.find()
            {
                out.push((next, exe));
            }
        }
        out
    }

    /// 按 Windows `userenv.dll!CreateEnvironmentBlock` 真实顺序合成新进程基准环境，绝不继承当前脏进程的 `PATH` / `.venv` / `JAVA_HOME`。
    pub(super) fn synthesize_env(
        system_raw: &BTreeMap<String, RegValue>,
        user_raw: &BTreeMap<String, RegValue>,
        home_override: Option<&Path>,
        redirected: bool,
    ) -> Vars {
        let win_dir = windows_dir();
        let sys_root = win_dir.display().to_string();
        let sys_drive = sys_root.get(..2).filter(|d| d.ends_with(':')).unwrap_or("C:").to_owned();

        // 1. HKLM 阶段：只有内核早期变量（SystemRoot、windir、SystemDrive）及 HKLM 自身变量可见；
        //    ProgramFiles、USERPROFILE、APPDATA、LOCALAPPDATA 此时尚未注入，写在 HKLM 里原样保留不展开。
        let mut sys_table = Vars::new();
        insert_ci(&mut sys_table, "SystemRoot", sys_root.clone());
        insert_ci(&mut sys_table, "windir", sys_root.clone());
        insert_ci(&mut sys_table, "SystemDrive", sys_drive.clone());

        // 同键内先加载 REG_SZ，再展开 REG_EXPAND_SZ，并做二次同级引用展开。
        for (k, v) in system_raw {
            if k.eq_ignore_ascii_case("Path") || !matches!(v.kind, RegType::Sz) {
                continue;
            }
            insert_ci(&mut sys_table, k, v.text.clone());
        }
        for (k, v) in system_raw {
            if k.eq_ignore_ascii_case("Path") || !matches!(v.kind, RegType::ExpandSz) {
                continue;
            }
            let val = expand_percent(&v.text, &|name| get_ci(&sys_table, name).map(str::to_owned)).0;
            insert_ci(&mut sys_table, k, val);
        }
        let snap_sys = sys_table.clone();
        for (k, v) in system_raw {
            if k.eq_ignore_ascii_case("Path") || !matches!(v.kind, RegType::ExpandSz) {
                continue;
            }
            let val = expand_percent(&v.text, &|name| get_ci(&snap_sys, name).map(str::to_owned)).0;
            insert_ci(&mut sys_table, k, val);
        }

        let sys_path_raw = system_raw.iter().find(|(k, _)| k.eq_ignore_ascii_case("Path")).map(|(_, v)| v);
        let sys_path_val = sys_path_raw.map(|v| {
            if v.kind.expands_vars() {
                expand_percent(&v.text, &|name| get_ci(&sys_table, name).map(str::to_owned)).0
            } else {
                v.text.clone()
            }
        });

        // 2. HKLM 之后、HKCU 之前：注入系统目录与用户家目录锚点。
        let mut user_table = sys_table;
        let defaults_post_hklm = [
            ("ProgramFiles", format!(r"{sys_drive}\Program Files")),
            ("ProgramFiles(x86)", format!(r"{sys_drive}\Program Files (x86)")),
            ("ProgramW6432", format!(r"{sys_drive}\Program Files")),
            ("CommonProgramFiles", format!(r"{sys_drive}\Program Files\Common Files")),
            ("CommonProgramFiles(x86)", format!(r"{sys_drive}\Program Files (x86)\Common Files")),
            ("CommonProgramW6432", format!(r"{sys_drive}\Program Files\Common Files")),
            ("ProgramData", format!(r"{sys_drive}\ProgramData")),
            ("ALLUSERSPROFILE", format!(r"{sys_drive}\ProgramData")),
            ("PUBLIC", format!(r"{sys_drive}\Users\Public")),
            ("OS", "Windows_NT".to_owned()),
            ("ComSpec", format!(r"{sys_root}\system32\cmd.exe")),
            ("PROCESSOR_ARCHITECTURE", std::env::consts::ARCH.replace("x86_64", "AMD64").replace("aarch64", "ARM64")),
            ("NUMBER_OF_PROCESSORS", std::thread::available_parallelism().map_or(1, usize::from).to_string()),
        ];
        for (k, v) in defaults_post_hklm {
            if get_ci(&user_table, k).is_none() {
                insert_ci(&mut user_table, k, v);
            }
        }

        let host_home = sys::home_dir();
        let profile_dir = home_override
            .filter(|h| !h.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .or_else(|| host_home.clone())
            .unwrap_or_else(|| PathBuf::from(format!(r"{sys_drive}\Users\Default")));
        let use_real_folders = !redirected
            && host_home.as_ref().is_some_and(|hh| {
                normalize_win_path(&hh.to_string_lossy()) == normalize_win_path(&profile_dir.to_string_lossy())
            });
        let roaming = if use_real_folders {
            known_folder(&FOLDERID_ROAMING_APPDATA).unwrap_or_else(|| profile_dir.join(r"AppData\Roaming"))
        } else {
            profile_dir.join(r"AppData\Roaming")
        };
        let local = if use_real_folders {
            known_folder(&FOLDERID_LOCAL_APPDATA).unwrap_or_else(|| profile_dir.join(r"AppData\Local"))
        } else {
            profile_dir.join(r"AppData\Local")
        };
        let profile_str = profile_dir.display().to_string();
        insert_ci(&mut user_table, "USERPROFILE", profile_str.clone());
        insert_ci(&mut user_table, "APPDATA", roaming.display().to_string());
        insert_ci(&mut user_table, "LOCALAPPDATA", local.display().to_string());
        if let Some(drive) = profile_str.get(..2).filter(|d| d.ends_with(':')) {
            insert_ci(&mut user_table, "HOMEDRIVE", drive.to_owned());
            insert_ci(&mut user_table, "HOMEPATH", profile_str[2..].to_owned());
        }
        if let Some(user_name) = profile_dir.file_name().and_then(|n| n.to_str()).filter(|s| !s.is_empty()) {
            insert_ci(&mut user_table, "USERNAME", user_name.to_owned());
        }
        for id_key in ["COMPUTERNAME", "USERDOMAIN"] {
            if let Ok(val) = std::env::var(id_key)
                && !val.is_empty()
            {
                insert_ci(&mut user_table, id_key, val);
            }
        }

        let has_pathext = system_raw.keys().any(|k| k.eq_ignore_ascii_case("PATHEXT"))
            || user_raw.keys().any(|k| k.eq_ignore_ascii_case("PATHEXT"));
        if !has_pathext {
            insert_ci(&mut user_table, "PATHEXT", DEFAULT_PATHEXT.to_owned());
        }

        // 若用户在 HKCU\Environment\Path 里误写 `%PATH%`，系统展开时看到的是系统 Path。
        if let Some(s) = &sys_path_val {
            insert_ci(&mut user_table, "PATH", s.clone());
        }

        // 3. HKCU 阶段：普通变量（含 PATHEXT、JAVA_HOME 等）为用户覆盖系统，只有 Path 拼接。
        for (k, v) in user_raw {
            if k.eq_ignore_ascii_case("Path") || !matches!(v.kind, RegType::Sz) {
                continue;
            }
            insert_ci(&mut user_table, k, v.text.clone());
        }
        for (k, v) in user_raw {
            if k.eq_ignore_ascii_case("Path") || !matches!(v.kind, RegType::ExpandSz) {
                continue;
            }
            let val = expand_percent(&v.text, &|name| get_ci(&user_table, name).map(str::to_owned)).0;
            insert_ci(&mut user_table, k, val);
        }
        let snap_usr = user_table.clone();
        for (k, v) in user_raw {
            if k.eq_ignore_ascii_case("Path") || !matches!(v.kind, RegType::ExpandSz) {
                continue;
            }
            // 自引用（如 `FOO=%FOO%;bar`）只按上一快照展开一次，绝不死循环。
            let val = expand_percent(&v.text, &|name| get_ci(&snap_usr, name).map(str::to_owned)).0;
            insert_ci(&mut user_table, k, val);
        }

        let usr_path_raw = user_raw.iter().find(|(k, _)| k.eq_ignore_ascii_case("Path")).map(|(_, v)| v);
        let usr_path_val = usr_path_raw.map(|v| {
            if v.kind.expands_vars() {
                expand_percent(&v.text, &|name| get_ci(&user_table, name).map(str::to_owned)).0
            } else {
                v.text.clone()
            }
        });

        let merged_path = match (sys_path_val, usr_path_val) {
            (Some(s), Some(u)) if !s.is_empty() && !u.is_empty() => format!("{s};{u}"),
            (Some(s), _) if !s.is_empty() => s,
            (_, Some(u)) if !u.is_empty() => u,
            _ => String::new(),
        };
        insert_ci(&mut user_table, "PATH", merged_path);

        let fallback_tmp = std::env::temp_dir().display().to_string();
        for tmp_key in ["TEMP", "TMP"] {
            if get_ci(&user_table, tmp_key).is_none_or(str::is_empty) {
                insert_ci(&mut user_table, tmp_key, fallback_tmp.clone());
            }
        }
        for pass_key in ["CODAMEND_HOME", ENV_TEST_REG_ROOT] {
            if let Ok(val) = std::env::var(pass_key)
                && !val.is_empty()
            {
                insert_ci(&mut user_table, pass_key, val);
            }
        }

        user_table
    }

    fn synthesize_from_env_root(home_override: Option<&Path>) -> (Vars, RegRoot, Duration) {
        let began = Instant::now();
        let (root, ok_root) = match RegRoot::from_env() {
            Ok(r) => (r, true),
            Err(_) => (RegRoot::Redirected(r"Software\codamend-test\invalid".into()), false),
        };
        if !ok_root {
            let mut fallback = Vars::new();
            insert_ci(&mut fallback, "PATH", sys::BASE_PATH.to_owned());
            return (fallback, root, began.elapsed());
        }
        match read_env_raw_safe(&root) {
            Ok((sys_raw, usr_raw)) => {
                let env = synthesize_env(&sys_raw, &usr_raw, home_override, root.is_redirected());
                (env, root, began.elapsed())
            }
            Err(_) => {
                let mut fallback =
                    synthesize_env(&BTreeMap::new(), &BTreeMap::new(), home_override, root.is_redirected());
                insert_ci(&mut fallback, "PATH", sys::BASE_PATH.to_owned());
                (fallback, root, began.elapsed())
            }
        }
    }

    pub(super) fn split_path(env: &Vars) -> Vec<PathBuf> {
        let home = get_ci(env, "USERPROFILE").or_else(|| get_ci(env, "HOME")).map(PathBuf::from).unwrap_or_default();
        let real = if home.as_os_str().is_empty() { PathBuf::new() } else { sys::real_path(&home) };
        let Some(raw_path) = get_ci(env, "PATH") else { return Vec::new() };
        std::env::split_paths(raw_path)
            .filter_map(|dir| {
                let trimmed = dir.to_str().map(|s| s.trim().trim_matches('"').trim());
                let clean = match trimmed {
                    Some("") => return None,
                    Some(s) => PathBuf::from(s),
                    None if dir.as_os_str().is_empty() => return None,
                    None => dir,
                };
                if !home.as_os_str().is_empty()
                    && home != real
                    && let Ok(rest) = clean.strip_prefix(&home)
                {
                    return Some(real.join(rest));
                }
                Some(clean)
            })
            .collect()
    }

    /// 解析 `cmd /u /c set` 写出的 UTF-16LE `KEY=VALUE` 文本（支持含换行的多行变量值）。
    fn parse_utf16_set_output(bytes: &[u8]) -> Vars {
        let u16s: Vec<u16> = bytes.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).collect();
        let text = String::from_utf16_lossy(&u16s);
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        let mut raw = Vars::new();
        let mut last_key: Option<String> = None;
        for line in text.split('\n') {
            let line = line.strip_suffix('\r').unwrap_or(line);
            if line.is_empty() {
                continue;
            }
            if line.starts_with('=') {
                last_key = None;
                continue;
            }
            if let Some((k, v)) = line.split_once('=')
                && !k.is_empty()
                && !k.contains([' ', '\t'])
            {
                let canon = canonical_key(k);
                insert_ci(&mut raw, &canon, v.to_owned());
                last_key = Some(canon);
            } else if let Some(prev) = &last_key
                && let Some(val) = raw.get_mut(prev)
            {
                val.push('\n');
                val.push_str(line);
            }
        }
        raw
    }

    fn clean_errors(stderr: &str) -> Vec<String> {
        stderr.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_owned).collect()
    }

    fn parse_shadows(types: &str) -> Vec<(String, String)> {
        types
            .lines()
            .filter_map(|l| l.trim().split_once(' '))
            .filter(|(_, t)| matches!(*t, "function" | "alias"))
            .map(|(c, t)| (c.to_owned(), t.to_owned()))
            .collect()
    }

    fn ps_single_quote(path: &Path) -> String {
        format!("'{}'", path.display().to_string().replace('\'', "''"))
    }

    fn sh_single_quote_posix(path: &Path) -> String {
        format!("'{}'", path.display().to_string().replace('\\', "/").replace('\'', r"'\''"))
    }

    /// 以注册表干净基准环境启动 Windows PowerShell 5.1 或 PowerShell 7（加载 `$PROFILE`），
    /// 真实捕获 `$PROFILE` 中的 `conda`/`fnm`/`jabba` 环境切换及 `Restricted` 执行策略报错。
    fn probe_powershell(kind: ShellKind, exe: &Path, base: &Vars, ctx: &Ctx, redirected: bool) -> Option<Probe> {
        let dir = sys::temp_dir("probe");
        let (env_file, type_file) = (dir.join("env"), dir.join("types"));
        let watched_ps = WATCHED.split_whitespace().map(|c| format!("'{c}'")).collect::<Vec<_>>().join(",");

        let mut cmd = Command::new(exe);
        cmd.arg("-NoLogo").arg("-NonInteractive");

        // 单测使用隔离家目录与 `CODAMEND_TEST_REG_ROOT` 时，PowerShell 内置的 `FOLDERID_Documents` 仍指向宿主机文档目录；
        // 此时用 `-NoProfile` 屏蔽宿主机 `$PROFILE`，改为按真实顺序点源加载测试家目录下的两处 `profile.ps1`（仍遵守当前执行策略）。
        let host_home = sys::home_dir();
        let isolated_test_home = redirected
            && host_home.as_ref().is_none_or(|hh| {
                normalize_win_path(&hh.to_string_lossy()) != normalize_win_path(&ctx.home.to_string_lossy())
            });
        let mut preload = String::new();
        if isolated_test_home {
            cmd.arg("-NoProfile");
            let sub = if kind == ShellKind::Pwsh { "PowerShell" } else { "WindowsPowerShell" };
            let docs = ctx.home.join("Documents").join(sub);
            for name in ["profile.ps1", "Microsoft.PowerShell_profile.ps1"] {
                let p = docs.join(name);
                if p.is_file() {
                    preload.push_str(&format!(". {}; ", ps_single_quote(&p)));
                }
            }
        }

        let script = format!(
            "{preload}$ErrorActionPreference = 'SilentlyContinue'; \
             $u = New-Object System.Text.UTF8Encoding($false); \
             $b = New-Object System.Collections.Generic.List[byte]; \
             foreach ($e in [System.Environment]::GetEnvironmentVariables().GetEnumerator()) {{ \
                 $b.AddRange($u.GetBytes([string]$e.Key + '=' + [string]$e.Value)); \
                 $b.Add(0) \
             }}; \
             [System.IO.File]::WriteAllBytes({}, $b.ToArray()); \
             $s = foreach ($c in {watched_ps}) {{ \
                 $g = Get-Command -Name $c -ErrorAction SilentlyContinue | Select-Object -First 1; \
                 if ($g -and ($g.CommandType -eq 'Function' -or $g.CommandType -eq 'Alias')) {{ \
                     \"$c $($g.CommandType.ToString().ToLowerInvariant())\" \
                 }} \
             }}; \
             if ($s) {{ [System.IO.File]::WriteAllLines({}, [string[]]$s, $u) }}",
            ps_single_quote(&env_file),
            ps_single_quote(&type_file),
        );
        cmd.arg("-Command").arg(script).env_clear().envs(base).current_dir(sys::start_dir(base));

        let out = capture_within_safe(&mut cmd, SHELL_TIMEOUT).ok();
        let env = fs::read(&env_file).ok().map(|b| normalize_vars(parse_env(&b)));
        let types = fs::read_to_string(&type_file).unwrap_or_default();
        let _ = fs::remove_dir_all(dir);
        let (env, out) = (env?, out?);
        let path = split_path(&env);
        Some(Probe {
            scene: Scene::Terminal,
            shell: kind,
            via: None,
            path,
            env,
            shadows: parse_shadows(&types),
            errors: clean_errors(&out.stderr),
            elapsed: out.elapsed,
        })
    }

    /// 以干净注册表基准环境启动 `cmd.exe`，核对 `Command Processor\AutoRun` 的环境改动、报错及 8192 长度置空行为。
    fn probe_cmd(exe: &Path, base: &Vars, root: &RegRoot) -> Option<Probe> {
        let dir = sys::temp_dir("probe");
        let env_file = dir.join("env");
        let mut cmd = Command::new(exe);
        if root.is_redirected() {
            // 测试换根模式下跳过宿主机真实注册表的 AutoRun，改为执行隔离测试注册表根下的 AutoRun。
            let mut chain = String::new();
            for hive in [RegHive::Hklm, RegHive::Hkcu] {
                if let Ok(Some(val)) = read_value_safe(root, hive, CMD_AUTORUN_SUBKEY, "AutoRun") {
                    let trimmed = val.text.trim();
                    if !trimmed.is_empty() {
                        let expanded = if val.kind.expands_vars() {
                            expand_percent(trimmed, &|name| get_ci(base, name).map(str::to_owned)).0
                        } else {
                            trimmed.to_owned()
                        };
                        chain.push_str(&expanded);
                        chain.push_str(" & ");
                    }
                }
            }
            cmd.arg("/d")
                .arg("/s")
                .arg("/u")
                .raw_arg(format!("/c \"{chain}set > \"{}\" & exit /b 0\"", env_file.display()));
        } else {
            // 真实测 `cmd` 用户入口时不加 `/d`，让 `HKLM` 与 `HKCU` 的 `AutoRun` 原样生效。
            cmd.arg("/s").arg("/u").raw_arg(format!("/c \"set > \"{}\" & exit /b 0\"", env_file.display()));
        }
        cmd.env_clear().envs(base).current_dir(sys::start_dir(base));

        let out = capture_within_safe(&mut cmd, SHELL_TIMEOUT).ok();
        let env = fs::read(&env_file).ok().filter(|b| !b.is_empty()).map(|b| parse_utf16_set_output(&b));
        let _ = fs::remove_dir_all(dir);
        let (env, out) = (env?, out?);
        let path = split_path(&env);
        Some(Probe {
            scene: Scene::Terminal,
            shell: ShellKind::Cmd,
            via: None,
            path,
            env,
            shadows: Vec::new(),
            errors: clean_errors(&out.stderr),
            elapsed: out.elapsed,
        })
    }

    /// 以干净注册表基准环境启动 Git for Windows `bash.exe -lc`，
    /// 再由它调用原生 Win32 `cmd.exe /d /u /c set`，取得经过 `msys-2.0.dll` 真实转换回 Win32 格式的 PATH 与变量。
    fn probe_git_bash(exe: &Path, cmd_exe: &Path, base: &Vars, redirected: bool) -> Option<Probe> {
        let dir = sys::temp_dir("probe");
        let (sh_file, env_file, type_file) = (dir.join("probe.sh"), dir.join("env"), dir.join("types"));
        let script = format!(
            "unset IFS; set +f\n\
             for c in {WATCHED}; do echo \"$c $(type -t $c)\"; done > {}\n\
             MSYS2_ARG_CONV_EXCL='*' {} /d /u /c set > {}\n",
            sh_single_quote_posix(&type_file),
            sh_single_quote_posix(cmd_exe),
            sh_single_quote_posix(&env_file),
        );
        if fs::write(&sh_file, script).is_err() {
            let _ = fs::remove_dir_all(dir);
            return None;
        }

        let mut bash_base = base.clone();
        if redirected
            && get_ci(&bash_base, "HOME").is_none()
            && let Some(profile) = get_ci(&bash_base, "USERPROFILE").map(str::to_owned)
        {
            insert_ci(&mut bash_base, "HOME", profile);
        }

        let sh_posix = sh_file.display().to_string().replace('\\', "/");
        let mut cmd = Command::new(exe);
        cmd.args(["-lc", "set -f; IFS=; . $1", "bash", &sh_posix])
            .env_clear()
            .envs(&bash_base)
            .current_dir(sys::start_dir(&bash_base));

        let out = capture_within_safe(&mut cmd, SHELL_TIMEOUT).ok();
        let env = fs::read(&env_file).ok().filter(|b| !b.is_empty()).map(|b| parse_utf16_set_output(&b));
        let types = fs::read_to_string(&type_file).unwrap_or_default();
        let _ = fs::remove_dir_all(dir);
        let (env, out) = (env?, out?);
        let path = split_path(&env);
        Some(Probe {
            scene: Scene::Agent,
            shell: ShellKind::GitBash,
            via: None,
            path,
            env,
            shadows: parse_shadows(&types),
            errors: clean_errors(&out.stderr),
            elapsed: out.elapsed,
        })
    }

    pub(super) fn document_dirs(ctx: &Ctx) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        let host_home = sys::home_dir();
        let is_real_home = host_home.as_ref().is_some_and(|hh| {
            normalize_win_path(&hh.to_string_lossy()) == normalize_win_path(&ctx.home.to_string_lossy())
        });
        if is_real_home && let Some(real_docs) = known_folder(&FOLDERID_DOCUMENTS) {
            dirs.push(real_docs);
        }
        let plain = ctx.home.join("Documents");
        if !dirs
            .iter()
            .any(|d| normalize_win_path(&d.to_string_lossy()) == normalize_win_path(&plain.to_string_lossy()))
        {
            dirs.push(plain);
        }
        dirs
    }

    /// 提取 PowerShell 配置文件里的 `$env:NAME = '...'` / `$env:NAME = "..."` 静态赋值。
    fn parse_ps_assigned(text: &str, vars: &Vars) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for raw_line in text.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            for stmt in line.split(';') {
                let s = stmt.trim();
                let lower = s.to_ascii_lowercase();
                let Some(after_prefix) = lower.strip_prefix("$env:").and_then(|_| s.get(5..)) else { continue };
                let Some((name, rhs)) = after_prefix.split_once('=') else { continue };
                if rhs.starts_with('=') {
                    continue;
                }
                let name = name.trim();
                if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    continue;
                }
                let rhs = rhs.split(" #").next().unwrap_or(rhs).trim();
                let val = if rhs.len() >= 2 && rhs.starts_with('\'') && rhs.ends_with('\'') {
                    Some(rhs[1..rhs.len() - 1].replace("''", "'"))
                } else if rhs.len() >= 2 && rhs.starts_with('"') && rhs.ends_with('"') {
                    let inner = &rhs[1..rhs.len() - 1];
                    (!inner.contains("$(") && !inner.contains('`')).then(|| expand_ps_env_vars(inner, vars)).flatten()
                } else if !rhs.is_empty() && !rhs.contains(['$', '(', ')', ' ', '\t', '|']) {
                    Some(rhs.to_owned())
                } else {
                    None
                };
                if let Some(v) = val.filter(|v| !v.is_empty()) {
                    out.push((canonical_key(name), v));
                }
            }
        }
        out
    }

    fn expand_ps_env_vars(text: &str, vars: &Vars) -> Option<String> {
        let mut out = String::new();
        let mut rest = text;
        while let Some(at) = rest.find('$') {
            out.push_str(&rest[..at]);
            let after = &rest[at + 1..];
            let lower = after.to_ascii_lowercase();
            if !lower.starts_with("env:") {
                return None;
            }
            let var_part = &after[4..];
            let (name, tail) = if let Some(brace) = var_part.strip_prefix('{') {
                brace.split_once('}')?
            } else {
                let end = var_part.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(var_part.len());
                var_part.split_at(end)
            };
            if name.is_empty() {
                return None;
            }
            out.push_str(get_ci(vars, name)?);
            rest = tail;
        }
        out.push_str(rest);
        Some(out)
    }

    pub(super) fn written(ctx: &Ctx, vars: &Vars) -> Vars {
        let read = |path: &Path| sys::read_text(path).unwrap_or_default();
        let mut out = Vars::new();

        for docs in document_dirs(ctx) {
            for sub in ["WindowsPowerShell", "PowerShell"] {
                for file in ["profile.ps1", "Microsoft.PowerShell_profile.ps1"] {
                    let text = read(&docs.join(sub).join(file));
                    for (k, v) in parse_ps_assigned(&text, vars) {
                        insert_ci(&mut out, &k, v);
                    }
                }
            }
        }

        let mut sh_vars = vars.clone();
        sh_vars.entry("HOME".to_owned()).or_insert_with(|| ctx.home.display().to_string());
        let appdata = get_ci(vars, "APPDATA").map_or_else(|| ctx.home.join(r"AppData\Roaming"), PathBuf::from);
        let config = get_ci(vars, "XDG_CONFIG_HOME").map_or_else(|| ctx.home.join(".config"), PathBuf::from);
        let posix_files = [
            ctx.home.join(".bashrc"),
            ctx.home.join(".bash_profile"),
            ctx.home.join(".profile"),
            appdata.join(r"go\env"),
            config.join(r"go\env"),
        ];
        for file in posix_files {
            let text = read(&file);
            for (k, v) in rc::assigned(&text, &sh_vars) {
                insert_ci(&mut out, &k, v);
            }
        }
        out
    }

    pub(super) fn collect(ctx: &Ctx) -> Probes {
        let (base, root, reg_elapsed) = synthesize_from_env_root(Some(&ctx.home));
        let redirected = root.is_redirected();
        let baseline = Probe {
            scene: Scene::Agent,
            shell: ShellKind::PowerShell,
            via: None,
            path: split_path(&base),
            env: base.clone(),
            shadows: Vec::new(),
            errors: Vec::new(),
            elapsed: reg_elapsed,
        };

        // 合并展开后的 PATH 超过 Win32 加载器 ~32600 阈值时，任何子进程在进 main 前都会以 0xC0000017 崩溃；
        // 直接返回注册表基准供诊断模块报出超长崩溃原因。
        let path_utf16_len = get_ci(&base, "PATH").map_or(0, |p| p.encode_utf16().count());
        if path_utf16_len > LOADER_PATH_LIMIT {
            return Probes { ok: vec![baseline], blind: Vec::new() };
        }

        let ps5_exe = find_powershell_5();
        let pwsh_exe = find_pwsh(Some(&base));
        let cmd_exe = find_cmd();
        let git_bash_exe = find_git_bash(Some(&base));

        let (ps5, pwsh, cmd, git_bash) = std::thread::scope(|scope| {
            let base_ref = &base;
            let root_ref = &root;
            let j_ps5 = ps5_exe.as_deref().map(|exe| {
                scope.spawn(move || probe_powershell(ShellKind::PowerShell, exe, base_ref, ctx, redirected))
            });
            let j_pwsh = pwsh_exe
                .as_deref()
                .map(|exe| scope.spawn(move || probe_powershell(ShellKind::Pwsh, exe, base_ref, ctx, redirected)));
            let j_cmd = cmd_exe.as_deref().map(|exe| scope.spawn(move || probe_cmd(exe, base_ref, root_ref)));
            let j_bash = git_bash_exe
                .as_deref()
                .zip(cmd_exe.as_deref())
                .map(|(bash, cmd_bin)| scope.spawn(move || probe_git_bash(bash, cmd_bin, base_ref, redirected)));
            (
                j_ps5.map(|j| j.join().ok().flatten()),
                j_pwsh.map(|j| j.join().ok().flatten()),
                j_cmd.map(|j| j.join().ok().flatten()),
                j_bash.map(|j| j.join().ok().flatten()),
            )
        });

        let mut out = Probes { ok: Vec::new(), blind: Vec::new() };
        match ps5 {
            Some(Some(p)) => {
                out.ok.push(p);
                out.ok.push(baseline);
            }
            Some(None) => {
                out.ok.push(baseline);
                out.blind.push(ShellKind::PowerShell.name().into());
            }
            None => out.ok.push(baseline),
        }
        for (kind, res) in [(ShellKind::Pwsh, pwsh), (ShellKind::Cmd, cmd), (ShellKind::GitBash, git_bash)] {
            match res {
                Some(Some(p)) => out.ok.push(p),
                Some(None) => out.blind.push(kind.name().into()),
                None => {}
            }
        }
        out
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn only_bash_expands_a_tilde_left_in_path() {
        let env =
            Vars::from([("HOME", "/h"), ("PATH", "~/bin:/usr/bin:~other/bin")].map(|(k, v)| (k.into(), v.into())));
        let dirs = |shell| split_path(&env, shell).iter().map(|dir| dir.display().to_string()).collect::<Vec<_>>();
        assert_eq!(dirs(ShellKind::Bash), ["/h/bin", "/usr/bin", "~other/bin"]);
        assert_eq!(dirs(ShellKind::Zsh), ["~/bin", "/usr/bin", "~other/bin"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_path_edited_by_startup_files_can_be_traced_back() {
        let list = |text: &str| text.split_whitespace().map(PathBuf::from).collect::<Vec<_>>();
        let mark = |text: &str| list(&text.replace('^', ENDS[0]).replace('$', ENDS[1]));
        let left = |now: &str, ran: &str| {
            let now = list(now);
            trace(&now, &mark(ran)).map(|t| {
                (t.left.iter().map(|i| now[*i].to_str().unwrap()).collect::<Vec<_>>().join(" "), t.odd, t.reset)
            })
        };
        let some = |text: &str, odd, reset| Some((text.to_owned(), odd, reset));
        // 镜像里本来就有的 /conda，启动脚本又加了一遍：去掉一个，留下一个。
        assert_eq!(left("/nvm /conda /conda /bin /x", "/nvm /conda ^ /bin $ /x"), some("/conda /bin", 0, false));
        // 只读了一部分启动脚本。
        assert_eq!(left("/nvm /go /bin", "/conda /nvm ^ /bin $"), some("/go /bin", 1, false));
        // 重设过的，要一项不缺才认；跟着当前目录走的那一项是多出来的。
        assert_eq!(left("/here /nvm /bin", "/nvm /bin"), some("/here", 0, true));
        assert_eq!(left("/go /bin", "/nvm /bin"), None);
        // 没有痕迹。
        assert_eq!(left("/go /bin", "/nvm ^ /bin $"), None);
        assert_eq!(left("/go /bin", "^ /bin $"), None);
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::{
        ffi::{OsStr, OsString},
        os::windows::ffi::OsStrExt,
        ptr::null_mut,
        sync::{
            Mutex,
            atomic::{AtomicU32, Ordering},
        },
        time::Instant,
    };

    use super::*;
    use crate::win::{
        registry::{CMD_AUTORUN_SUBKEY, ENV_TEST_REG_ROOT, RegHive, RegType, SYSTEM_ENV_SUBKEY, USER_ENV_SUBKEY},
        vars::normalize_win_path,
    };

    /// 串行化修改进程环境变量（`CODAMEND_TEST_REG_ROOT` 与脏变量注入）的用例，防止并行线程互相干扰。
    static ENV_LOCK: Mutex<()> = Mutex::new(());
    static REG_SEQ: AtomicU32 = AtomicU32::new(0);

    const HKEY_CURRENT_USER: isize = -0x7FFF_FFFFisize;
    const KEY_ALL_ACCESS: u32 = 0xF003F;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegCreateKeyExW(
            hive: isize,
            subkey: *const u16,
            reserved: u32,
            class: *const u16,
            options: u32,
            sam: u32,
            sec: *const u8,
            out: *mut isize,
            disp: *mut u32,
        ) -> u32;
        fn RegSetValueExW(
            key: isize,
            name: *const u16,
            reserved: u32,
            kind: u32,
            data: *const u8,
            data_len: u32,
        ) -> u32;
        fn RegCloseKey(key: isize) -> u32;
        fn RegDeleteTreeW(hive: isize, subkey: *const u16) -> u32;
    }

    fn wide(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain([0]).collect()
    }

    /// 仅在 `HKCU\Software\codamend-test\probe-...` 下建测试注册表子树，退出或 panic 时自动删净。
    struct TestRegSandbox {
        prefix: String,
    }

    impl TestRegSandbox {
        fn new(tag: &str) -> Self {
            let n = REG_SEQ.fetch_add(1, Ordering::Relaxed);
            let prefix = format!(r"Software\codamend-test\probe-{}-{}-{}", tag, std::process::id(), n);
            Self { prefix }
        }

        fn root_arg(&self) -> String {
            format!(r"HKCU\{}", self.prefix)
        }

        fn set(&self, hive: RegHive, subkey: &str, name: &str, kind: RegType, text: &str) {
            let full = format!(r"{}\{}\{}", self.prefix, hive.short_name(), subkey.trim_matches('\\'));
            let wide_sub = wide(&full);
            let mut hkey: isize = 0;
            let rc = unsafe {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    wide_sub.as_ptr(),
                    0,
                    null_mut(),
                    0,
                    KEY_ALL_ACCESS,
                    null_mut(),
                    &mut hkey,
                    null_mut(),
                )
            };
            assert_eq!(rc, 0, "创建测试注册表子项失败: {full}");
            let wide_name = wide(name);
            let wide_val = wide(text);
            let bytes = unsafe { std::slice::from_raw_parts(wide_val.as_ptr().cast::<u8>(), wide_val.len() * 2) };
            let set_rc = unsafe {
                RegSetValueExW(hkey, wide_name.as_ptr(), 0, kind.to_raw(), bytes.as_ptr(), bytes.len() as u32)
            };
            unsafe { _ = RegCloseKey(hkey) };
            assert_eq!(set_rc, 0, "写入测试注册表值失败: {name}");
        }
    }

    impl Drop for TestRegSandbox {
        fn drop(&mut self) {
            assert!(self.prefix.to_ascii_lowercase().starts_with(r"software\codamend-test\"));
            let wide_sub = wide(&self.prefix);
            unsafe { _ = RegDeleteTreeW(HKEY_CURRENT_USER, wide_sub.as_ptr()) };
        }
    }

    struct EnvRestore {
        saved: Vec<(String, Option<OsString>)>,
    }

    impl EnvRestore {
        fn new() -> Self {
            Self { saved: Vec::new() }
        }

        fn set(&mut self, key: &str, val: impl AsRef<OsStr>) {
            if !self.saved.iter().any(|(k, _)| k.eq_ignore_ascii_case(key)) {
                self.saved.push((key.to_owned(), std::env::var_os(key)));
            }
            // SAFETY: 已由 `ENV_LOCK` 互斥串行，无并发读写。
            unsafe { std::env::set_var(key, val) };
        }

        fn remove(&mut self, key: &str) {
            if !self.saved.iter().any(|(k, _)| k.eq_ignore_ascii_case(key)) {
                self.saved.push((key.to_owned(), std::env::var_os(key)));
            }
            // SAFETY: 已由 `ENV_LOCK` 互斥串行，无并发读写。
            unsafe { std::env::remove_var(key) };
        }
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            for (k, old) in self.saved.drain(..).rev() {
                // SAFETY: 已由 `ENV_LOCK` 互斥串行。
                unsafe {
                    match old {
                        Some(v) => std::env::set_var(k, v),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }
    }

    #[test]
    fn synthesizes_clean_registry_baseline_ignoring_dirty_parent_env() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let reg = TestRegSandbox::new("clean-base");
        let temp_home = sys::temp_dir("probe");
        let ctx = Ctx::at(&temp_home);

        reg.set(RegHive::Hklm, SYSTEM_ENV_SUBKEY, "JAVA_HOME", RegType::Sz, r"C:\SysJdk17");
        reg.set(RegHive::Hklm, SYSTEM_ENV_SUBKEY, "SYS_SDK", RegType::Sz, r"C:\SysSdk");
        reg.set(RegHive::Hklm, SYSTEM_ENV_SUBKEY, "PATHEXT", RegType::Sz, ".COM;.EXE;.BAT;.CMD");
        // HKLM 中 %SystemRoot% 和 %SYS_SDK% 应展开，而 %USERPROFILE% 与 %ProgramFiles% 按 CreateEnvironmentBlock 规则保留原字面量。
        reg.set(
            RegHive::Hklm,
            SYSTEM_ENV_SUBKEY,
            "Path",
            RegType::ExpandSz,
            r"%SystemRoot%\system32;%SYS_SDK%\bin;%USERPROFILE%\hklm-unexpanded;%ProgramFiles%\hklm-pf",
        );

        reg.set(RegHive::Hkcu, USER_ENV_SUBKEY, "JAVA_HOME", RegType::Sz, r"C:\UserJdk21");
        reg.set(RegHive::Hkcu, USER_ENV_SUBKEY, "PATHEXT", RegType::Sz, ".PY;.EXE");
        reg.set(RegHive::Hkcu, USER_ENV_SUBKEY, "MY_TOOLS", RegType::Sz, r"D:\MyTools");
        reg.set(RegHive::Hkcu, USER_ENV_SUBKEY, "Path", RegType::ExpandSz, r"%USERPROFILE%\.local\bin;%MY_TOOLS%\bin");

        let mut env_guard = EnvRestore::new();
        env_guard.set(ENV_TEST_REG_ROOT, reg.root_arg());
        // 往当前父进程塞入伪造的 .venv、conda、fnm 与脏 JAVA_HOME/GOROOT/PYTHONHOME。
        env_guard.set("PATH", r"C:\DirtyVenv\Scripts;C:\DirtyConda\Library\bin;C:\Windows\system32");
        env_guard.set("VIRTUAL_ENV", r"C:\DirtyVenv");
        env_guard.set("CONDA_PREFIX", r"C:\DirtyConda");
        env_guard.set("CONDA_DEFAULT_ENV", "dirty-conda");
        env_guard.set("FNM_MULTISHELL_PATH", r"C:\DirtyFnm");
        env_guard.set("JAVA_HOME", r"C:\DirtyJdk8");
        env_guard.set("GOROOT", r"C:\DirtyGo");
        env_guard.set("PYTHONHOME", r"C:\DirtyPyHome");

        let probes = collect(&ctx);
        let _ = fs::remove_dir_all(&temp_home);

        assert!(!probes.ok.is_empty(), "探测结果不能为空");
        let baseline = probes
            .ok
            .iter()
            .find(|p| p.scene == Scene::Agent && p.shell == ShellKind::PowerShell)
            .expect("应包含注册表基准入口");

        for p in &probes.ok {
            for dirty in
                ["VIRTUAL_ENV", "CONDA_PREFIX", "CONDA_DEFAULT_ENV", "FNM_MULTISHELL_PATH", "GOROOT", "PYTHONHOME"]
            {
                assert_eq!(p.env.get(dirty), None, "{} 不应泄漏父进程脏变量 {dirty}", p.label());
            }
            let joined_path = p.env.get("PATH").cloned().unwrap_or_default().to_ascii_lowercase();
            assert!(!joined_path.contains("dirtyvenv"), "{} PATH 被父进程 .venv 污染: {joined_path}", p.label());
            assert!(!joined_path.contains("dirtyconda"), "{} PATH 被父进程 conda 污染: {joined_path}", p.label());
            assert_eq!(
                p.env.get("JAVA_HOME").map(String::as_str),
                Some(r"C:\UserJdk21"),
                "{} JAVA_HOME 应为用户注册表值",
                p.label()
            );
        }

        assert_eq!(
            baseline.env.get("PATHEXT").map(String::as_str),
            Some(".PY;.EXE"),
            "PATHEXT 应为用户覆盖系统而非拼接"
        );
        let base_path = baseline.env.get("PATH").expect("基准应有 PATH");
        assert!(base_path.contains(r"C:\SysSdk\bin"), "HKLM 同级变量应展开: {base_path}");
        assert!(
            base_path.contains(r"%USERPROFILE%\hklm-unexpanded"),
            "HKLM 中的 %USERPROFILE% 不应被提前展开: {base_path}"
        );
        assert!(base_path.contains(r"%ProgramFiles%\hklm-pf"), "HKLM 中的 %ProgramFiles% 不应被提前展开: {base_path}");
        assert!(
            base_path.ends_with(&format!(r"{}\.local\bin;D:\MyTools\bin", ctx.home.display())),
            "HKCU PATH 应拼接在系统 PATH 之后并展开用户变量: {base_path}"
        );
    }

    #[test]
    fn reg_sz_path_preserves_unexpanded_percent_literals() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let reg = TestRegSandbox::new("reg-sz");
        let temp_home = sys::temp_dir("probe");
        let ctx = Ctx::at(&temp_home);

        reg.set(RegHive::Hklm, SYSTEM_ENV_SUBKEY, "Path", RegType::Sz, r"%SystemRoot%\system32");
        reg.set(RegHive::Hkcu, USER_ENV_SUBKEY, "Path", RegType::Sz, r"%USERPROFILE%\bin");

        let sys_raw = BTreeMap::from([("Path".into(), crate::win::registry::RegValue::sz(r"%SystemRoot%\system32"))]);
        let usr_raw = BTreeMap::from([("Path".into(), crate::win::registry::RegValue::sz(r"%USERPROFILE%\bin"))]);
        let env = win::synthesize_env(&sys_raw, &usr_raw, Some(&ctx.home), true);
        let _ = fs::remove_dir_all(&temp_home);
        assert_eq!(env.get("PATH").map(String::as_str), Some(r"%SystemRoot%\system32;%USERPROFILE%\bin"));
    }

    #[test]
    fn captures_cmd_autorun_git_bash_and_powershell_profile_differences() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let reg = TestRegSandbox::new("divergent");
        let temp_home = sys::temp_dir("probe");
        let ctx = Ctx::at(&temp_home);

        let conda_env = temp_home.join("Miniconda3").join("envs").join("ml");
        let conda_scripts = conda_env.join("Scripts");
        fs::create_dir_all(&conda_scripts).expect("创建模拟 conda 目录");
        let hook_bat = temp_home.join("conda_hook.bat");
        fs::write(
            &hook_bat,
            format!(
                "@echo off\r\nset \"CONDA_PREFIX={}\"\r\nset \"CONDA_DEFAULT_ENV=ml\"\r\nset \"PATH={};%PATH%\"\r\n",
                conda_env.display(),
                conda_scripts.display()
            ),
        )
        .expect("写入模拟 AutoRun 脚本");

        // 同时放置 PowerShell $PROFILE（在默认 Restricted 机器上报执行策略错误，在开放执行策略的机器上设置 FNM_MULTISHELL_PATH）。
        let ps_profile_dir = temp_home.join("Documents").join("WindowsPowerShell");
        fs::create_dir_all(&ps_profile_dir).expect("创建模拟 PS profile 目录");
        let fnm_dir = temp_home.join("fnm_multishell");
        fs::create_dir_all(&fnm_dir).expect("创建模拟 fnm 目录");
        fs::write(
            ps_profile_dir.join("Microsoft.PowerShell_profile.ps1"),
            format!(
                "$env:FNM_MULTISHELL_PATH = '{}'\r\n$env:PATH = '{};' + $env:PATH\r\n",
                fnm_dir.display(),
                fnm_dir.display()
            ),
        )
        .expect("写入模拟 PS profile");

        // Git Bash 的 ~/.bash_profile 切换到另一份 JAVA_HOME。
        fs::write(temp_home.join(".bash_profile"), "export JAVA_HOME='C:/GitBashJdk17'\n")
            .expect("写入模拟 .bash_profile");

        reg.set(
            RegHive::Hklm,
            SYSTEM_ENV_SUBKEY,
            "Path",
            RegType::ExpandSz,
            r"%SystemRoot%\system32;%SystemRoot%;%SystemRoot%\System32\WindowsPowerShell\v1.0",
        );
        reg.set(RegHive::Hklm, SYSTEM_ENV_SUBKEY, "JAVA_HOME", RegType::Sz, r"C:\BaseJdk21");
        reg.set(
            RegHive::Hkcu,
            CMD_AUTORUN_SUBKEY,
            "AutoRun",
            RegType::Sz,
            &format!("call \"{}\" & call \"C:\\codamend_missing_hook_xyz.bat\"", hook_bat.display()),
        );

        let mut env_guard = EnvRestore::new();
        env_guard.set(ENV_TEST_REG_ROOT, reg.root_arg());

        let probes = collect(&ctx);

        let baseline = probes
            .ok
            .iter()
            .find(|p| p.scene == Scene::Agent && p.shell == ShellKind::PowerShell)
            .expect("应有注册表基准入口");
        assert_eq!(baseline.env.get("CONDA_PREFIX"), None);
        assert_eq!(baseline.env.get("JAVA_HOME").map(String::as_str), Some(r"C:\BaseJdk21"));

        let cmd_probe = probes.ok.iter().find(|p| p.shell == ShellKind::Cmd).expect("应有 cmd.exe 入口");
        assert_eq!(
            cmd_probe.env.get("CONDA_PREFIX").map(|s| normalize_win_path(s)),
            Some(normalize_win_path(&conda_env.to_string_lossy()))
        );
        assert!(cmd_probe.activated().is_some(), "cmd AutoRun 激活的命名 conda 环境应被识别");
        assert!(!cmd_probe.errors.is_empty(), "损坏的 AutoRun 应被捕获到启动错误中");

        let ps5_probe = probes
            .ok
            .iter()
            .find(|p| p.scene == Scene::Terminal && p.shell == ShellKind::PowerShell)
            .expect("应有加载配置的 PowerShell 5.1 入口");
        let ps_applied = ps5_probe.env.contains_key("FNM_MULTISHELL_PATH");
        let ps_blocked_err = !ps5_probe.errors.is_empty();
        assert!(
            ps_applied || ps_blocked_err,
            "PowerShell $PROFILE 要么生效设置 FNM_MULTISHELL_PATH，要么因执行策略被拦截并记录 stderr 错误"
        );

        if let Some(bash_probe) = probes.ok.iter().find(|p| p.shell == ShellKind::GitBash) {
            assert_eq!(bash_probe.env.get("JAVA_HOME").map(String::as_str), Some("C:/GitBashJdk17"));
            assert!(
                bash_probe.path.iter().any(|d| d.is_absolute()),
                "Git Bash 的 PATH 必须已转换为原生 Windows 绝对路径: {:?}",
                bash_probe.path
            );
        }

        let _ = fs::remove_dir_all(&temp_home);
    }

    #[test]
    fn excludes_wsl_and_windowsapps_bash_and_untrusted_pwsh() {
        let sys_root = Path::new(r"C:\Windows");
        for wsl in [
            r"C:\Windows\System32\bash.exe",
            r"C:\Windows\SysWOW64\bash.exe",
            r"C:\Windows\Sysnative\bash.exe",
            r"C:\Users\Alice\AppData\Local\Microsoft\WindowsApps\bash.exe",
            r"C:\Program Files\WSL\bash.exe",
        ] {
            assert!(
                !win::is_git_bash_at(Path::new(wsl), sys_root, true),
                "必须拒绝 WSL 入口防止未装发行版时卡住: {wsl}"
            );
        }

        let dir = sys::temp_dir("probe");
        let fake_git = dir.join("FakeGit");
        fs::create_dir_all(fake_git.join("bin")).expect("建目录");
        let fake_bash = fake_git.join(r"bin\bash.exe");
        fs::write(&fake_bash, b"MZ").expect("写伪 bash");
        assert!(
            !win::is_git_bash_at(&fake_bash, sys_root, true),
            "缺少 usr\\bin\\msys-2.0.dll 的 bash.exe 不应被认作 Git Bash"
        );

        fs::create_dir_all(fake_git.join(r"usr\bin")).expect("建 usr\\bin");
        fs::write(fake_git.join(r"usr\bin\msys-2.0.dll"), b"MZ").expect("写 msys-2.0.dll");
        assert!(win::is_git_bash_at(&fake_bash, sys_root, true), "具备 Git for Windows 目录结构的 bash.exe 应通过校验");
        assert!(!win::is_git_bash_at(&fake_bash, sys_root, false), "位于临时目录下的 bash.exe 在正式运行时必须拒绝");

        fs::create_dir_all(fake_git.join(".git")).expect("模拟克隆仓库");
        assert!(!win::is_git_bash_at(&fake_bash, sys_root, true), "位于 git 仓库里的伪造 Git 目录必须拒绝");

        let fake_pwsh = dir.join("pwsh.exe");
        fs::write(&fake_pwsh, b"MZ").expect("写无 pwsh.dll 的伪 pwsh");
        assert!(!win::is_genuine_pwsh(&fake_pwsh), "缺少同目录 pwsh.dll 或位于临时目录的 pwsh.exe 必须拒绝");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn written_extracts_powershell_profile_and_go_env_assignments() {
        let temp_home = sys::temp_dir("probe");
        let ctx = Ctx::at(&temp_home);
        let ps_dir = temp_home.join(r"Documents\WindowsPowerShell");
        let go_dir = temp_home.join(r"AppData\Roaming\go");
        fs::create_dir_all(&ps_dir).expect("创建 PS 目录");
        fs::create_dir_all(&go_dir).expect("创建 go 目录");

        fs::write(
            ps_dir.join("Microsoft.PowerShell_profile.ps1"),
            "$env:FNM_DIR = 'D:\\Tools\\fnm'\r\n$env:JABBA_HOME = \"$env:USERPROFILE\\.jabba\"\r\n",
        )
        .expect("写 profile.ps1");
        fs::write(go_dir.join("env"), "GOPATH=D:\\GoWorkspace\r\nGOMODCACHE=D:\\GoModCache\r\n").expect("写 go/env");
        fs::write(temp_home.join(".bashrc"), "export VOLTA_HOME='D:/Volta'\n").expect("写 .bashrc");

        let base = Vars::from([
            ("USERPROFILE".into(), temp_home.display().to_string()),
            ("APPDATA".into(), temp_home.join(r"AppData\Roaming").display().to_string()),
        ]);
        let found = written(&ctx, &base);
        let _ = fs::remove_dir_all(&temp_home);

        assert_eq!(found.get("FNM_DIR").map(String::as_str), Some(r"D:\Tools\fnm"));
        assert_eq!(
            found.get("JABBA_HOME").map(String::as_str),
            Some(format!(r"{}\.jabba", temp_home.display()).as_str())
        );
        assert_eq!(found.get("GOPATH").map(String::as_str), Some(r"D:\GoWorkspace"));
        assert_eq!(found.get("GOMODCACHE").map(String::as_str), Some(r"D:\GoModCache"));
        assert_eq!(found.get("VOLTA_HOME").map(String::as_str), Some("D:/Volta"));
    }

    #[test]
    fn probes_real_host_readonly_quickly_without_inheriting_dirty_env() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut env_guard = EnvRestore::new();
        env_guard.remove(ENV_TEST_REG_ROOT);
        env_guard.set("VIRTUAL_ENV", r"C:\CodamendFakeDirtyVenv_99999");
        let orig_path = std::env::var("PATH").unwrap_or_default();
        env_guard.set("PATH", format!(r"C:\CodamendFakeDirtyVenv_99999\Scripts;{orig_path}"));

        let home = sys::home_dir().unwrap_or_else(|| PathBuf::from(r"C:\Users\Default"));
        let ctx = Ctx::at(&home);
        let began = Instant::now();
        let probes = collect(&ctx);
        let elapsed = began.elapsed();

        assert!(elapsed < Duration::from_secs(12), "本机并行只读探测耗时应可控，实际: {elapsed:?}");
        assert!(
            probes.ok.iter().any(|p| p.scene == Scene::Agent && p.shell == ShellKind::PowerShell),
            "应包含注册表基准入口"
        );
        assert!(
            probes.ok.iter().any(|p| p.scene == Scene::Terminal && p.shell == ShellKind::PowerShell),
            "应包含真实启动的 PowerShell 5.1 入口"
        );
        assert!(probes.ok.iter().any(|p| p.shell == ShellKind::Cmd), "应包含真实启动的 cmd.exe 入口");
        if let Some(git_bash) = ShellKind::GitBash.find() {
            let norm = normalize_win_path(&git_bash.to_string_lossy());
            assert!(
                !norm.contains(r"\system32\") && !norm.contains(r"\windowsapps\"),
                "Git Bash 绝不能命中 WSL: {norm}"
            );
            assert!(probes.ok.iter().any(|p| p.shell == ShellKind::GitBash), "本机装有 Git Bash 时应真实完成探测");
        }
        for p in &probes.ok {
            assert!(!p.path.is_empty(), "{} 的 PATH 不应为空", p.label());
            assert_eq!(p.env.get("VIRTUAL_ENV"), None, "{} 不应继承当前进程伪造的 VIRTUAL_ENV", p.label());
            assert!(
                !p.env.get("PATH").cloned().unwrap_or_default().contains("CodamendFakeDirtyVenv_99999"),
                "{} 不应继承当前进程伪造的 .venv PATH",
                p.label()
            );
        }
    }
}
