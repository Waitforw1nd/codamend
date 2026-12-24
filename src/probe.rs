//! 场景探测：同一个用户在不同入口下实际得到的环境。
//!
//! Linux 的 PATH 不是一份数据，而是一串启动脚本执行出来的结果，读文件推断不可靠。
//! 所以像真的打开一个终端那样把 shell 启动一遍，再取它的环境。

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use crate::{state::Ctx, sys};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellKind {
    Bash,
    Zsh,
    Fish,
    /// dash、ash、ksh 等，只读 `.profile`。服务器上新建的账户常常就是 `/bin/sh`。
    Sh,
}

impl ShellKind {
    pub fn name(self) -> &'static str {
        match self {
            ShellKind::Bash => "bash",
            ShellKind::Zsh => "zsh",
            ShellKind::Fish => "fish",
            ShellKind::Sh => "sh",
        }
    }

    pub fn of(path: &Path) -> Option<Self> {
        match path.file_name()?.to_str()? {
            "bash" => Some(ShellKind::Bash),
            "zsh" => Some(ShellKind::Zsh),
            "fish" => Some(ShellKind::Fish),
            "sh" | "dash" | "ash" | "ksh" | "mksh" => Some(ShellKind::Sh),
            _ => None,
        }
    }

    pub fn find(self) -> Option<PathBuf> {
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
    /// cron、systemd：什么配置都不读。
    Bare,
}

pub struct Probe {
    pub scene: Scene,
    pub shell: ShellKind,
    pub env: BTreeMap<String, String>,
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
        match self.scene {
            Scene::Login => format!("SSH 登录 ({sh})"),
            Scene::Terminal => format!("新开终端 ({sh})"),
            Scene::Agent => format!("AI 代理/CI ({sh} -lc)"),
            Scene::Bare => "cron/systemd".into(),
        }
    }
}

const WATCHED: &str = "node npm npx python python3 pip pip3 java go";

/// 当前用户在用的 shell，登录 shell 排第一。
pub fn shells(ctx: &Ctx) -> Vec<(ShellKind, PathBuf)> {
    let login = sys::login_shell();
    let mut out: Vec<_> = ShellKind::of(&login).map(|k| (k, login)).into_iter().collect();
    // AI 代理几乎都用 bash，只要机器上有就一并照顾；其余看用户有没有配置过。
    let has = |files: &[&str]| files.iter().any(|f| ctx.home.join(f).exists());
    let zsh = has(&[".zshrc", ".zshenv", ".zprofile"]);
    for (kind, used) in
        [(ShellKind::Bash, true), (ShellKind::Zsh, zsh), (ShellKind::Fish, has(&[".config/fish/config.fish"]))]
    {
        if used
            && !out.iter().any(|(k, _)| *k == kind)
            && let Some(exe) = kind.find()
        {
            out.push((kind, exe));
        }
    }
    out
}

/// 一次全新登录会话的初始环境，不沿用当前进程里可能已经弄脏的变量。
fn fresh_env(ctx: &Ctx) -> BTreeMap<String, String> {
    let mut env = BTreeMap::from([
        ("PATH".to_owned(), sys::BASE_PATH.to_owned()),
        ("HOME".to_owned(), ctx.home.display().to_string()),
        ("SHELL".to_owned(), sys::login_shell().display().to_string()),
        ("TERM".to_owned(), "xterm-256color".to_owned()),
    ]);
    for key in ["USER", "LOGNAME", "LANG", "XDG_RUNTIME_DIR", "SSH_AUTH_SOCK", "WSL_DISTRO_NAME", "CODAMEND_HOME"] {
        if let Ok(v) = std::env::var(key) {
            env.insert(key.to_owned(), v);
        }
    }
    for line in fs::read_to_string("/etc/environment").unwrap_or_default().lines() {
        if let Some((k, v)) = line.trim().trim_start_matches("export ").split_once('=')
            && !k.starts_with('#')
        {
            env.insert(k.trim().to_owned(), v.trim().trim_matches(['"', '\'']).to_owned());
        }
    }
    env
}

fn quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
}

fn start(scene: Scene, kind: ShellKind, exe: &Path, base: &BTreeMap<String, String>) -> Option<Probe> {
    let me = std::env::current_exe().ok()?;
    let dir = sys::temp_dir("probe");
    let (env_file, type_file) = (dir.join("env"), dir.join("types"));
    let dump = format!("{} __env {}", quote(&me), quote(&env_file));
    let types = match kind {
        ShellKind::Bash => format!("for c in {WATCHED}; do echo \"$c $(type -t $c)\"; done > {}", quote(&type_file)),
        ShellKind::Zsh => {
            format!("for c in {WATCHED}; do echo \"$c ${{$(whence -w $c)##*: }}\"; done > {}", quote(&type_file))
        }
        ShellKind::Fish => format!("for c in {WATCHED}; echo $c (type -t $c 2>/dev/null); end > {}", quote(&type_file)),
        ShellKind::Sh => ":".into(),
    };
    let flags: &[&str] = match scene {
        Scene::Login => &["-l", "-i", "-c"],
        Scene::Terminal => &["-i", "-c"],
        Scene::Agent => &["-l", "-c"],
        Scene::Bare => &["-c"],
    };
    let mut cmd = Command::new(exe);
    cmd.args(flags).arg(format!("{dump}; {types}")).env_clear().envs(base);
    let cwd = base.get("HOME").map(Path::new).filter(|p| p.is_dir()).unwrap_or(Path::new("/"));
    let out = sys::capture(cmd.current_dir(cwd), Duration::from_secs(15));
    let env = fs::read(&env_file).ok().map(|b| parse_env(&b));
    let types = fs::read_to_string(&type_file).unwrap_or_default();
    let _ = fs::remove_dir_all(dir);
    let (env, out) = (env?, out?);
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
    ];
    let errors = out
        .stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !noise.iter().any(|n| l.contains(n)))
        .map(str::to_owned)
        .collect();
    Some(Probe { scene, shell: kind, path: split_path(&env), env, shadows, errors, elapsed: out.elapsed })
}

/// 由 `codamend __env` 写出：以 NUL 分隔的环境变量。
pub fn dump_env(file: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let mut buf = Vec::new();
    for (k, v) in std::env::vars_os() {
        buf.extend_from_slice(k.as_bytes());
        buf.push(b'=');
        buf.extend_from_slice(v.as_bytes());
        buf.push(0);
    }
    fs::write(file, buf)
}

fn parse_env(bytes: &[u8]) -> BTreeMap<String, String> {
    bytes
        .split(|b| *b == 0)
        .filter_map(|kv| {
            let text = String::from_utf8_lossy(kv);
            text.split_once('=').map(|(k, v)| (k.to_owned(), v.to_owned()))
        })
        .collect()
}

fn split_path(env: &BTreeMap<String, String>) -> Vec<PathBuf> {
    env.get("PATH").map(|p| std::env::split_paths(p).collect()).unwrap_or_default()
}

pub struct Probes {
    pub ok: Vec<Probe>,
    /// 没能取到环境的场景，多半是启动脚本里用 exec 换掉了 shell。
    pub failed: Vec<String>,
}

type Named = (String, Option<Probe>);

/// 一个 shell 的三个入口，日常面对的排在前面。
fn all_scenes(kind: ShellKind, exe: &Path, base: &BTreeMap<String, String>) -> Vec<Named> {
    let name = |flags: &str| format!("{} {flags}", kind.name());
    std::thread::scope(|scope| {
        let login = scope.spawn(|| start(Scene::Login, kind, exe, base));
        let agent = start(Scene::Agent, kind, exe, base);
        // 桌面会话登录时已经跑过一遍登录配置，新标签页在它之上再读交互配置。
        let terminal = start(Scene::Terminal, kind, exe, agent.as_ref().map_or(base, |p| &p.env));
        vec![(name("-lic"), login.join().ok().flatten()), (name("-ic"), terminal), (name("-lc"), agent)]
    })
}

/// 并行探测全部场景。登录 shell 看三个入口，其余 shell 只看代理入口。
pub fn collect(ctx: &Ctx) -> Probes {
    let base = fresh_env(ctx);
    let shells = shells(ctx);
    let mut results: Vec<Named> = std::thread::scope(|scope| {
        let base = &base;
        let jobs: Vec<_> = shells
            .iter()
            .enumerate()
            .map(|(i, (kind, exe))| {
                scope.spawn(move || match i {
                    0 => all_scenes(*kind, exe, base),
                    _ => vec![(format!("{} -lc", kind.name()), start(Scene::Agent, *kind, exe, base))],
                })
            })
            .collect();
        jobs.into_iter().flat_map(|j| j.join().unwrap_or_default()).collect()
    });
    // 登录 shell 的交互入口都取不到环境，多半是启动脚本里 `exec zsh` 了：用户真正面对的是后面那个。
    if results.iter().take(2).all(|(_, p)| p.is_none()) {
        for (kind, exe) in shells.iter().skip(1).filter(|(k, _)| *k != ShellKind::Bash) {
            let full = all_scenes(*kind, exe, &base);
            if full[0].1.is_some() {
                let agent = format!("{} -lc", kind.name());
                results.retain(|(name, _)| *name != agent);
                results.splice(0..0, full);
                break;
            }
        }
    }
    let mut out = Probes { ok: Vec::new(), failed: Vec::new() };
    for (name, probe) in results {
        match probe {
            Some(p) => out.ok.push(p),
            None => out.failed.push(name),
        }
    }
    out.ok.push(Probe {
        scene: Scene::Bare,
        shell: ShellKind::Bash,
        path: split_path(&base),
        env: base,
        shadows: Vec::new(),
        errors: Vec::new(),
        elapsed: Duration::ZERO,
    });
    out
}
