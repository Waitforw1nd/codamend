//! 场景探测：同一个用户在不同入口下实际得到的环境。
//!
//! Linux 的 PATH 不是一份数据，而是一串启动脚本执行出来的结果，读文件推断不可靠。
//! 所以像真的打开一个终端那样把 shell 启动一遍，再取它的环境。

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
    time::{Duration, Instant},
};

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
        if matches!(self, ShellKind::PowerShell | ShellKind::Pwsh | ShellKind::Cmd | ShellKind::GitBash) {
            todo!("step1: 定位 Windows 上的 PowerShell 5.1 / PowerShell 7 / cmd.exe / Git Bash 可执行文件");
        }
        ["/bin", "/usr/bin", "/usr/local/bin"].iter().map(|d| Path::new(d).join(self.name())).find(|p| p.is_file())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scene {
    /// SSH 登录：登录 + 交互。
    Login,
    /// 桌面终端的新标签页：继承会话环境，再走交互配置。
    Terminal,
    /// AI 代理、CI 常用的 `bash -lc`：登录但非交互。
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
        let get = |name: &str| self.env.get(name).filter(|v| !v.is_empty()).map(Path::new);
        let named = self.env.get("CONDA_DEFAULT_ENV").is_some_and(|name| !name.is_empty() && name != "base");
        let listed = |root: &&Path| {
            #[cfg(unix)]
            {
                let bin = sys::real_path(&root.join("bin"));
                self.path.iter().any(|dir| sys::real_path(dir) == bin)
            }
            #[cfg(windows)]
            {
                let bins = [sys::real_path(&root.join("Scripts")), sys::real_path(root)];
                self.path.iter().any(|dir| bins.contains(&sys::real_path(dir)))
            }
        };
        get("VIRTUAL_ENV").filter(listed).or_else(|| get("CONDA_PREFIX").filter(|_| named).filter(listed))
    }
}

const WATCHED: &str = "node npm npx python python3 pip pip3 java go";

/// 当前用户在用的 shell，登录 shell 排第一。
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

/// 一次全新会话的初始环境，不沿用当前进程里可能已经弄脏的变量。`given` 是容器和 WSL 从外面给的那些。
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
const ENDS: [&str; 2] = ["/codamend-head", "/codamend-tail"];

/// 一种启动方式，和看到的 PATH 对得上多少。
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
struct Given {
    env: Vars,
    /// 退不回最初的样子，这份是猜的。
    guess: bool,
}

/// 会话最初得到的环境。只看得到启动脚本改过之后的，就把各种启动方式都重演一遍，认出是哪一种造成的，再退回去。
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
const OVER_SSH: [(&str, &str); 2] =
    [("SSH_CLIENT", "127.0.0.1 50000 22"), ("SSH_CONNECTION", "127.0.0.1 50000 127.0.0.1 22")];

/// 用 `ssh 主机 '命令'` 启动时，这个 shell 读不读启动脚本。不读的和定时任务一样，救援影响不到它。
///
/// zsh 读 `.zshenv`，fish 读全部，dash 不读。bash 读不读 `.bashrc` 是编译时定的：
/// Debian、Ubuntu、Fedora 的读，Arch、Alpine 的不读，所以拿一个空的家目录试一次。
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
        #[cfg(windows)]
        ShellKind::PowerShell | ShellKind::Pwsh | ShellKind::Cmd | ShellKind::GitBash => false,
    }
}

/// 让 shell 把自己的环境写进文件的命令。
fn dump(file: &Path) -> Option<String> {
    Some(format!("{} __env {}", sys::quote(&std::env::current_exe().ok()?), sys::quote(file)))
}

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
        #[cfg(windows)]
        ShellKind::PowerShell | ShellKind::Pwsh | ShellKind::Cmd | ShellKind::GitBash => String::new(),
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
struct Relay {
    kind: ShellKind,
    exe: PathBuf,
    login: bool,
    env: Vars,
    /// 换上来之前花的时间。
    before: Duration,
}

/// 假装已经在里面，免得真的打开 tmux 之类的会话。
const INSIDE: [(&str, &str); 3] = [("TMUX", "/tmp/codamend,0,0"), ("STY", "0.codamend"), ("ZELLIJ", "0")];

/// 看启动脚本最后把终端交给了谁。
///
/// 输出接在伪终端上，“有终端才换”的条件就成立；命令从标准输入喂进去，接着读它的就是用户真正面对的那个 shell。
/// 换上来的 shell 这时不是交互式的，不会读自己的交互配置，取到的正好是交接那一刻的环境。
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
    }
    #[cfg(windows)]
    {
        for (k, v) in std::env::vars_os() {
            buf.extend_from_slice(k.to_string_lossy().as_bytes());
            buf.push(b'=');
            buf.extend_from_slice(v.to_string_lossy().as_bytes());
            buf.push(0);
        }
    }
    if let Some((exe, args)) = sys::parent() {
        buf.extend_from_slice(format!("{BY}={}\n{}\0", exe.display(), args.join("\n")).as_bytes());
    }
    // 先写的算数：换上来的 shell 退出之后，原来的那个可能又接着读。
    let wrote = fs::File::create_new(file).and_then(|mut file| std::io::Write::write_all(&mut file, &buf));
    if last {
        sys::kill_parent();
    }
    wrote
}

fn parse_env(bytes: &[u8]) -> Vars {
    bytes
        .split(|b| *b == 0)
        .filter_map(|kv| {
            let text = String::from_utf8_lossy(kv);
            text.split_once('=').map(|(k, v)| (k.to_owned(), v.to_owned()))
        })
        .collect()
}

/// PATH 里的目录。家目录是符号链接时换成真实路径的写法，才能和盘点的结果对上。
///
/// 只换家目录这一段：更深处的链接（如 SDKMAN 的 `current`）是用户的选择，要原样保留。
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
struct Entry {
    scene: Scene,
    name: String,
    probe: Option<Probe>,
}

/// 打开一个交互式入口。启动脚本里换了 shell 的，用户真正面对的是换上来的那个，排在前面。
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
