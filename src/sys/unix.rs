//! 平台原语。其余模块不直接碰 libc，移植到新平台时先补齐这里。

use std::{
    collections::HashSet,
    ffi::{CStr, CString, OsStr, OsString},
    fs, io,
    net::SocketAddr,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink},
        io::{AsRawFd, FromRawFd, OwnedFd},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    ptr::null_mut,
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

/// 新登录会话的默认 PATH；`/etc/environment` 没写时用它。
pub const BASE_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// 当前进程的环境变量；设成空的等于没设。
pub fn env(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|v| !v.is_empty())
}

/// PATH 里的目录，写成相对路径的不要：`./bin` 在哪个目录里就指哪里，不能让碰巧所在的那个仓库说了算。
pub fn path_dirs<T: AsRef<OsStr> + ?Sized>(path: &T) -> impl Iterator<Item = PathBuf> {
    std::env::split_paths(path).filter(|dir| dir.is_absolute())
}

/// 运行系统自带的一个小工具。没有的话，启动时会报错。
pub fn tool(name: &str) -> Command {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let found = path_dirs(&path).chain(path_dirs(BASE_PATH)).map(|dir| dir.join(name)).find(|exe| is_executable(exe));
    Command::new(found.unwrap_or_else(|| Path::new("/usr/bin").join(name)))
}

/// Rust 默认忽略 SIGPIPE，`codamend scan | head` 会因此报错退出，恢复成系统默认行为。
pub fn restore_sigpipe() {
    // SAFETY: 只在进程启动时、尚未创建线程前调用。
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
}

pub fn euid() -> u32 {
    // SAFETY: geteuid 总是成功。
    unsafe { libc::geteuid() }
}

pub fn uid_of(path: &Path) -> Option<u32> {
    fs::symlink_metadata(path).ok().map(|m| m.uid())
}

/// 只有 root 改得了的目录。
pub fn only_root_writes(dir: &Path) -> bool {
    fs::metadata(dir).is_ok_and(|m| m.uid() == 0 && m.mode() & 0o022 == 0)
}

/// 归某个服务账户所有，例如 `www-data`、`postgres`。压缩包里也会带着奇怪的编号，机器上没有这个账户就不算。
pub fn is_of_service(dir: &Path) -> bool {
    let Some(uid) = uid_of(dir).filter(|uid| (1..1000).contains(uid)) else { return false };
    let own = |line: &str| line.split(':').nth(2).and_then(|text| text.parse().ok()) == Some(uid);
    fs::read_to_string("/etc/passwd").is_ok_and(|text| text.lines().any(own))
}

/// 自己或 root 的目录，而且不是谁都能往里写。同组的人可写是很多系统的默认权限，不算。
pub fn is_ours(dir: &Path) -> bool {
    fs::metadata(dir).is_ok_and(|m| [0, euid()].contains(&m.uid()) && m.mode() & 0o002 == 0)
}

/// 移动目录。容器的 overlay 文件系统不允许给底层目录改名，这时改为复制后删除。
pub fn move_dir(from: &Path, to: &Path) -> io::Result<()> {
    if let Some(dir) = to.parent() {
        fs::create_dir_all(dir)?;
    }
    match fs::rename(from, to) {
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {}
        done => return done,
    }
    // 复制完整之后才换成正式名字，中途断电时原目录仍是唯一有效的一份。
    let tmp = sibling(to, "tmp");
    let copied = tool("cp").arg("-a").arg(from).arg(&tmp).stdin(Stdio::null()).stderr(Stdio::null()).status();
    if !copied.is_ok_and(|s| s.success()) {
        let _ = fs::remove_dir_all(&tmp);
        return Err(io::Error::other(format!("无法复制到 {}", to.display())));
    }
    fs::rename(&tmp, to)?;
    fs::remove_dir_all(from)
}

/// 修改时间，单位秒。
pub fn mtime(path: &Path) -> Option<i64> {
    fs::metadata(path).ok().map(|m| m.mtime())
}

#[cfg(test)]
pub fn set_mtime(path: &Path, secs: u64) {
    let file = fs::File::options().write(true).open(path).unwrap();
    file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(secs)).unwrap();
}

/// 写一个只有自己能读的文件，从建出来那一刻起就是。
pub fn write_private(path: &Path, text: &str) -> io::Result<()> {
    let _ = fs::remove_file(path);
    let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    io::Write::write_all(&mut file, text.as_bytes())
}

/// 猜不出来的一串字符，32 个十六进制数字。
pub fn random() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    io::Read::read_exact(&mut fs::File::open("/dev/urandom")?, &mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// 本机这条连接的另一头是哪个用户。查不到时返回 None。
pub fn peer_uid(server: SocketAddr, client: SocketAddr) -> Option<u32> {
    // 内核把地址写成十六进制，IPv4 的字节是倒着的；双栈程序的连接记在 tcp6 里，只有末尾这一段一样。
    let shown = |a: SocketAddr| match a {
        SocketAddr::V4(a) => format!("{:08X}:{:04X}", u32::from_le_bytes(a.ip().octets()), a.port()),
        SocketAddr::V6(a) => format!("?:{:04X}", a.port()),
    };
    let (server, client) = (shown(server), shown(client));
    let tables = ["/proc/net/tcp", "/proc/net/tcp6"].map(|p| fs::read_to_string(p).unwrap_or_default());
    tables.iter().flat_map(|t| t.lines()).find_map(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        (f.get(1)?.ends_with(&client) && f.get(2)?.ends_with(&server)).then(|| f.get(7)?.parse().ok())?
    })
}

/// 用户眼前有没有桌面，能直接弹出浏览器。
pub fn has_desktop() -> bool {
    in_wsl() || ["DISPLAY", "WAYLAND_DISPLAY"].iter().any(|v| env(v).is_some())
}

/// 用浏览器打开网址。VS Code 的远程终端会设好 `BROWSER`，页面开在用户自己的电脑上。
pub fn browse(url: &str) -> bool {
    let set = env("BROWSER").map(|b| b.to_string_lossy().into_owned());
    let named = set.iter().flat_map(|b| b.split(':')).map(|b| vec![b.to_owned()]);
    let desktop: &[&[&str]] = if in_wsl() {
        &[&["wslview"], &["explorer.exe"]]
    } else if has_desktop() {
        &[&["xdg-open"], &["gio", "open"]]
    } else {
        &[]
    };
    let desktop = desktop.iter().map(|cmd| cmd.iter().map(|s| (*s).to_owned()).collect());
    named.chain(desktop).any(|cmd| {
        let exe = if cmd[0].starts_with('/') { Command::new(&cmd[0]) } else { tool(&cmd[0]) };
        let mut cmd =
            { exe }.args(&cmd[1..]).arg(url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
        // 有的会一直跟着浏览器运行，不等它结束；启动就失败的，换下一个。
        std::thread::sleep(Duration::from_millis(300));
        cmd.as_mut().is_ok_and(|child| child.try_wait().is_ok_and(|done| done.is_none_or(|s| s.success())))
    })
}

/// 用目标程序替换当前进程；只有失败时才会返回。
pub fn replace_process(cmd: &mut Command) -> io::Error {
    cmd.exec()
}

/// 启动本进程的程序和它的参数。
pub fn parent() -> Option<(PathBuf, Vec<String>)> {
    let dir = PathBuf::from(format!("/proc/{}", std::os::unix::process::parent_id()));
    let args = fs::read(dir.join("cmdline")).ok()?;
    let args = args.split(|b| *b == 0).map(|a| String::from_utf8_lossy(a).into_owned()).collect();
    Some((fs::read_link(dir.join("exe")).ok()?, args))
}

/// 立刻结束启动本进程的程序，不给它收尾的机会。
pub fn kill_parent() {
    // SAFETY: 只发一个信号。
    unsafe { libc::kill(libc::getppid(), libc::SIGKILL) };
}

struct Process {
    id: u32,
    name: String,
    /// 启动它的进程。从外面直接放进容器里的没有，和第一个进程一样是 0。
    parent: u32,
}

/// 从自己开始逐级向上的进程。
fn lineage() -> impl Iterator<Item = Process> {
    let mut next = std::process::id();
    std::iter::from_fn(move || {
        let id = next;
        let stat = fs::read_to_string(format!("/proc/{id}/stat")).ok()?;
        // 程序名写在括号里，本身可能带空格和括号。
        let (name, rest) = stat.split_once('(')?.1.rsplit_once(')')?;
        let parent = rest.split_whitespace().nth(1)?.parse().ok()?;
        next = parent;
        Some(Process { id, name: name.to_owned(), parent })
    })
}

/// 这个环境变量现在的值，是不是在终端里敲命令改出来的。脚本里改的不算。
///
/// 往上找到启动时还不是这个值的那一层，就是它改的。只看它是怎么启动的，不读脚本的内容：
/// 脚本可能正从管道里一段一段地来，替它读掉，剩下的步骤就没了。
pub fn typed(name: &str) -> bool {
    let now = std::env::var_os(name);
    let get = |env: &[u8]| {
        let mut vars = env.split(|b| *b == 0);
        vars.find_map(|kv| Some(OsString::from_vec(kv.strip_prefix(name.as_bytes())?.strip_prefix(b"=")?.to_vec())))
    };
    let mut found: Option<(u32, Vec<u8>)> = None;
    for Process { id, .. } in lineage().skip(1) {
        let Ok(env) = fs::read(format!("/proc/{id}/environ")) else { break };
        match &mut found {
            None if get(&env) == now => {}
            None => found = Some((id, env)),
            // 管道和括号里的，是那个 shell 分出来的一份，启动时的环境一模一样。
            Some((last, same)) if *same == env => *last = id,
            Some(_) => break,
        }
    }
    found.is_some_and(|(id, _)| at_prompt(id))
}

/// 是不是终端里等人敲命令的 shell，而不是在运行脚本。
fn at_prompt(id: u32) -> bool {
    // 按设备号认：4 是控制台和串口，5 是 /dev/tty 和 /dev/console，136 到 143 是终端窗口和 SSH。
    let input = fs::metadata(format!("/proc/{id}/fd/0"));
    if !input.is_ok_and(|m| matches!(libc::major(m.rdev()), 4 | 5 | 136..=143)) {
        return false;
    }
    let args = fs::read(format!("/proc/{id}/cmdline")).unwrap_or_default();
    let args = String::from_utf8_lossy(&args);
    let mut args = args.split_terminator('\0');
    let shell = args.next().and_then(|arg| arg.trim_start_matches('-').rsplit('/').next()).unwrap_or_default();
    while let Some(arg) = args.next() {
        match arg {
            // 编辑器里的终端会这样带上自己的启动脚本。
            "-o" | "+o" | "-O" | "+O" | "-C" | "--rcfile" | "--init-file" | "--init-command" => drop(args.next()),
            _ if arg.starts_with("--") || arg.starts_with('+') => {}
            _ if arg.starts_with('-') && !arg.contains('c') => {}
            _ => return false,
        }
    }
    ["sh", "bash", "dash", "zsh", "ksh", "ash", "fish"].contains(&shell)
}

pub fn in_wsl() -> bool {
    env("WSL_DISTRO_NAME").is_some()
}

/// 容器和 WSL 里，PATH 等变量由外面给出，不写在任何启动脚本里。返回会话最初得到的环境，普通机器上没有。
///
/// 往上找，最后一个读得到环境的进程就是会话的入口：`docker exec` 启动的程序、WSL 的登录 shell。
/// `/proc` 里存的是进程启动那一刻的环境，没有被启动脚本改过。
///
/// 有两种例外。`docker exec … bash -lc 'codamend rescue'`：bash 读完启动脚本，就换成了我们；tmux 的后台进程：
/// 它是从终端里启动的。这时改看容器的第一个进程，它的环境同样来自镜像；没有权限看，第二个返回值就是真。
pub fn given_env() -> Option<(Vec<u8>, bool)> {
    let mut found = None;
    let mut entered = false;
    for Process { id, name, parent } in lineage() {
        // 经由 SSH 进来的会话不继承容器的环境。
        if name.starts_with("sshd") || name == "dropbear" {
            return None;
        }
        let init = ["systemd", "init", "SessionLeader"].contains(&name.as_str()) || name.starts_with("Relay(");
        let env = fs::read(format!("/proc/{id}/environ")).ok().filter(|env| !env.is_empty() && !init);
        let Some(env) = env else { break };
        found = Some((id, env));
        entered = parent == 0 && id != 1;
    }
    let marks = ["/.dockerenv", "/run/.containerenv"].iter().any(|f| Path::new(f).exists());
    let outside = entered || marks || in_wsl() || env("KUBERNETES_SERVICE_HOST").is_some();
    let (id, given) = found.filter(|_| outside)?;
    // 只有 shell 会设 SHLVL。distrobox 例外：它把宿主机的环境整个带进来，里面本来就有，另外会设 CONTAINER_ID。
    let has = |env: &[u8], name: &[u8]| env.split(|b| *b == 0).any(|kv| kv.starts_with(name));
    let touched = |env: &[u8]| has(env, b"SHLVL=") && !has(env, b"CONTAINER_ID=");
    // 容器里的一切都来自第一个进程，不管它自己是怎么来的，除非它就是我们。
    if !touched(&given) || (id == 1 && std::process::id() != 1) {
        return Some((given, false));
    }
    // 与宿主机共用进程编号时，1 号不是这个容器里的。
    let space = |id: &str| fs::read_link(format!("/proc/{id}/ns/mnt")).ok();
    let inside = id != 1 && !in_wsl() && space("1").is_some_and(|first| Some(first) == space("self"));
    let first = inside.then(|| fs::read("/proc/1/environ").ok()).flatten().filter(|env| !env.is_empty());
    let given = first.unwrap_or(given);
    let touched = touched(&given);
    Some((given, touched))
}

/// Ctrl-C、`kill`、关闭终端。
const STOP: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];
static STOPPED: AtomicBool = AtomicBool::new(false);

extern "C" fn stop(_: libc::c_int) {
    STOPPED.store(true, Ordering::Relaxed);
}

/// 存续期间，要求退出的信号只记一笔：改到一半的东西要先退回去。
pub struct Hold([libc::sighandler_t; 3]);

pub fn hold() -> Hold {
    Hold(STOP.map(|signal| {
        // SAFETY: 处理函数只写一个原子变量。
        unsafe {
            let old = libc::signal(signal, stop as extern "C" fn(libc::c_int) as libc::sighandler_t);
            // nohup 让它忽略的，照旧忽略。
            if old == libc::SIG_IGN {
                libc::signal(signal, old);
            }
            old
        }
    }))
}

impl Drop for Hold {
    fn drop(&mut self) {
        // SAFETY: 换回原来的处置。
        STOP.iter().zip(self.0).for_each(|(signal, old)| unsafe { _ = libc::signal(*signal, old) });
        // 事情已经做完才收到的，不影响接下来的汇报。
        if !self.0.contains(&(stop as extern "C" fn(libc::c_int) as libc::sighandler_t)) {
            STOPPED.store(false, Ordering::Relaxed);
        }
    }
}

/// `hold` 期间有没有收到过要求退出的信号。
pub fn stopped() -> bool {
    STOPPED.load(Ordering::Relaxed)
}

/// 前台运行并等待，返回退出码。Ctrl-C 只交给子进程处理，自己不能先退出。
pub fn run_foreground(cmd: &mut Command) -> io::Result<u8> {
    let mut child = cmd.spawn()?;
    // SAFETY: 只改变本进程的信号处置；子进程已经启动，不受影响。
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGQUIT, libc::SIG_IGN);
    }
    let status = child.wait()?;
    let signal = std::os::unix::process::ExitStatusExt::signal(&status).map(|s| 128 + s);
    Ok(status.code().or(signal).unwrap_or(1) as u8)
}

/// 文件的身份，会跟随符号链接；硬链接的身份相同。
pub fn file_id(path: &Path) -> Option<(u64, u64)> {
    fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

/// 能不能往这个目录里写。
pub fn can_write(dir: &Path) -> bool {
    let path = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()).unwrap_or_default();
    // SAFETY: 传入的是以 NUL 结尾的字符串。
    unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
}

pub fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// 与主人不同组的账户也能运行它，是目录的话能进得去。
pub fn open_to_all(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o001 != 0)
}

pub fn make_executable(path: &Path) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
}

/// 实际占用的磁盘空间，硬链接只在第一次出现时计入。
pub fn disk_usage(meta: &fs::Metadata) -> (u64, Option<(u64, u64)>) {
    (meta.blocks() * 512, (meta.nlink() > 1).then(|| (meta.dev(), meta.ino())))
}

/// 先建临时链接再改名，任何时刻都不会出现“链接不存在”的空窗。
pub fn replace_link(target: &Path, link: &Path) -> io::Result<()> {
    let tmp = sibling(link, "lnk");
    let _ = fs::remove_file(&tmp);
    symlink(target, &tmp)?;
    fs::rename(&tmp, link).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// 让 `path` 成为 `source` 的硬链接；文件系统不支持时退回复制。
pub fn share_file(source: &Path, path: &Path) -> io::Result<()> {
    let id = |p: &Path| fs::symlink_metadata(p).map(|m| (m.dev(), m.ino())).ok();
    if id(source).is_some() && id(source) == id(path) {
        return Ok(());
    }
    let tmp = sibling(path, "lnk");
    let _ = fs::remove_file(&tmp);
    if fs::hard_link(source, &tmp).is_err() {
        fs::copy(source, &tmp)?;
    }
    fs::rename(&tmp, path)
}

fn sibling(path: &Path, tag: &str) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!(".{name}.codamend-{tag}-{}", std::process::id()))
}

/// 清掉 `path` 旁边的半成品：写到一半、搬到一半被强制结束时会留下。
pub fn tidy(path: &Path) {
    for path in [path, &real_path(path)] {
        let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else { continue };
        let mark = format!(".{}.codamend-", name.to_string_lossy());
        let half = |e: &fs::DirEntry| e.file_name().to_string_lossy().starts_with(&mark);
        for e in fs::read_dir(dir).into_iter().flatten().flatten().filter(half) {
            let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
            let _ = if is_dir { fs::remove_dir_all(e.path()) } else { fs::remove_file(e.path()) };
        }
    }
}

/// 原子写入：保留原有权限与属主；目标是符号链接时写到它指向的文件，不破坏 dotfiles 仓库。
pub fn write_file(path: &Path, text: &str) -> io::Result<()> {
    let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let old = fs::metadata(&real).ok();
    let tmp = sibling(&real, "tmp");
    let _ = fs::remove_file(&tmp);
    let atomic = (|| {
        // 原文件可能是 600，内容写完、权限改好之前不能让别人读到。
        let mode = if old.is_some() { 0o600 } else { 0o666 };
        let file = fs::OpenOptions::new().write(true).create_new(true).mode(mode).open(&tmp)?;
        io::Write::write_all(&mut &file, text.as_bytes())?;
        if let Some(meta) = &old {
            file.set_permissions(meta.permissions())?;
            if euid() == 0 {
                std::os::unix::fs::chown(&tmp, Some(meta.uid()), Some(meta.gid()))?;
            }
        }
        file.sync_all()?;
        fs::rename(&tmp, &real)
    })();
    let Err(e) = atomic else { return Ok(()) };
    let _ = fs::remove_file(&tmp);
    // 目录不可写、或文件是单独挂载进容器的，只能原地覆盖。其他错误（尤其是磁盘已满）绝不能这样做：
    // 覆盖要先清空原文件，写到一半失败，用户的启动脚本就没了。
    let blocked = matches!(
        e.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::ResourceBusy | io::ErrorKind::ReadOnlyFilesystem
    );
    if !blocked || old.is_none() {
        return Err(e);
    }
    // 尽快落盘：在那之前断电，留下的可能是空文件。记录里有原文，`Step::revert` 认得出半截的。
    let file = fs::OpenOptions::new().write(true).truncate(true).open(&real)?;
    io::Write::write_all(&mut &file, text.as_bytes())?;
    file.sync_all()
}

/// 让目录里刚改过的名字落盘，断电后也还在。有的文件系统不支持，只是少一层保险。
pub fn sync_dir(dir: &Path) {
    let _ = fs::File::open(dir).and_then(|dir| dir.sync_all());
}

/// 占住一块磁盘空间。不支持预分配的文件系统上，只是少一层保险。
pub fn reserve(path: &Path, bytes: u64) -> io::Result<()> {
    let file = fs::File::create(path)?;
    // SAFETY: 描述符在调用期间一直有效。
    if unsafe { libc::fallocate(file.as_raw_fd(), 0, 0, bytes as libc::off_t) } == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    if matches!(e.raw_os_error(), Some(libc::EOPNOTSUPP | libc::ENOSYS)) { Ok(()) } else { Err(e) }
}

/// 能放临时文件的地方。
///
/// 磁盘写满正是用户会来运行 doctor 和 clean 的时候：`/tmp` 写不进去就换到内存盘，
/// 否则每个程序都“运行失败”，好好的环境会被说成全坏了。
pub fn scratch() -> Option<&'static Path> {
    static BASE: OnceLock<Option<PathBuf>> = OnceLock::new();
    let writable = |dir: &PathBuf| {
        let probe = dir.join(format!(".codamend-{}", std::process::id()));
        // 要真的写点内容：磁盘满了照样能建空文件。
        let file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&probe);
        let wrote = file.and_then(|file| io::Write::write_all(&mut &file, &[0; 64 << 10]));
        let _ = fs::remove_file(&probe);
        wrote.is_ok()
    };
    let places = || [std::env::temp_dir(), "/dev/shm".into(), format!("/run/user/{}", euid()).into()];
    BASE.get_or_init(|| places().into_iter().find(writable)).as_deref()
}

/// 临时目录的用途，写在名字里。`sweep` 只认这几个。
const TAGS: &[&str] = &["probe", "ssh", "relay", "syntax", "run"];

/// 新建一个只有自己能读的临时目录：里面会放环境变量，可能含有令牌。
///
/// 目录已存在就换个名字，绝不复用，防止别人抢先建好同名目录。
pub fn temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let base = scratch().map_or_else(std::env::temp_dir, Path::to_owned);
    loop {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("codamend-{tag}-{}-{n}", std::process::id()));
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            // 其他错误留给随后的写入去报告。
            _ => return dir,
        }
    }
}

/// 是不是 `temp_dir` 起的名字：`codamend-用途-进程号-序号`。
fn is_scratch(name: &OsStr) -> bool {
    let number = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let parts = name.to_str().map(|name| name.split('-').collect::<Vec<_>>()).unwrap_or_default();
    matches!(parts[..], ["codamend", tag, pid, n] if TAGS.contains(&tag) && number(pid) && number(n))
}

/// 清掉以前被强制结束时留下的临时目录，里面有环境变量的副本。用户自己放在这里的，名字再像也不能碰。
pub fn sweep() {
    let Some(base) = scratch() else { return };
    for entry in fs::read_dir(base).into_iter().flatten().flatten() {
        // 别的容器可能共用这个目录，那里的进程在这边看不到，所以只清旧的。
        let old = |m: fs::Metadata| m.modified().ok()?.elapsed().ok().map(|age| age > Duration::from_secs(3600));
        let ours = |m: &fs::Metadata| m.is_dir() && m.uid() == euid();
        if is_scratch(&entry.file_name()) && entry.metadata().ok().filter(ours).and_then(old) == Some(true) {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

pub struct Captured {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
    pub elapsed: Duration,
}

/// 试跑一个程序最多等多久。机械硬盘上的冷启动、虚拟机里都可能要好几秒，宁可多等，不能把好的说成坏的。
const PATIENCE: Duration = Duration::from_secs(20);

/// 在独立会话里运行命令并收集输出，没能跑完时返回给用户看的原因。
pub fn capture(cmd: &mut Command) -> Result<Captured, String> {
    capture_within(cmd, PATIENCE)
}

/// 指定时限的 `capture`，超时连同它的子进程一起结束。机器忙时会自动放宽。
///
/// 输出落到文件而不是管道：启动脚本可能留下后台进程占着管道不放。
pub fn capture_within(cmd: &mut Command, timeout: Duration) -> Result<Captured, String> {
    let failed = |e: io::Error| format!("无法启动：{e}");
    let dir = temp_dir("run");
    let result = (|| {
        let (out, err) = (dir.join("out"), dir.join("err"));
        cmd.stdin(Stdio::null());
        cmd.stdout(fs::File::create(&out).map_err(failed)?).stderr(fs::File::create(&err).map_err(failed)?);
        let (status, elapsed) = run_apart(cmd, timeout)?;
        let read = |p| fs::read(p).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        Ok(Captured { ok: status.success(), stdout: read(&out), stderr: read(&err), elapsed })
    })();
    let _ = fs::remove_dir_all(dir);
    result
}

/// 输出接到一个伪终端上运行，`[ -t 1 ]` 因此成立；输入取自文件。屏幕上的内容不要。
pub fn run_on_screen(cmd: &mut Command, input: &Path) -> Result<(), String> {
    let failed = |e: io::Error| format!("无法启动：{e}");
    let (mut screen, mut line) = (-1, -1);
    // SAFETY: 两个整数由 openpty 写入，其余参数可以为空。
    if unsafe { libc::openpty(&mut screen, &mut line, null_mut(), null_mut(), null_mut()) } != 0 {
        return Err(failed(io::Error::last_os_error()));
    }
    // SAFETY: 刚打开的描述符，除此之外没有别的所有者。
    let (screen, line) = unsafe { (fs::File::from_raw_fd(screen), OwnedFd::from_raw_fd(line)) };
    cmd.stdin(fs::File::open(input).map_err(failed)?);
    cmd.stdout(line.try_clone().map_err(failed)?).stderr(line);
    // 没人读的话，写满缓冲区之后它就卡住了。那一头全部关闭时读会报错，线程随之结束。
    std::thread::spawn(move || io::copy(&mut &screen, &mut io::sink()));
    run_apart(cmd, PATIENCE).map(|_| ())
}

/// 在独立会话里跑完一条命令。
///
/// 必须脱离当前终端：交互式 shell 会抢占前台进程组，否则我们自己会被挂起。
fn run_apart(cmd: &mut Command, timeout: Duration) -> Result<(ExitStatus, Duration), String> {
    let failed = |e: io::Error| format!("无法启动：{e}");
    // SAFETY: 闭包只做系统调用，都是异步信号安全的。
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            // 脱离终端之后收不到 Ctrl-C。我们被打断时让它一起结束，不留在后台空转。
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong);
            Ok(())
        })
    };
    let start = Instant::now();
    let mut child = cmd.spawn().map_err(failed)?;
    loop {
        let late = start.elapsed() > timeout;
        match child.try_wait().map_err(failed)? {
            Some(status) => return Ok((status, start.elapsed())),
            None if stopped() || late && start.elapsed() > timeout.mul_f64(crowding()) => {
                // SAFETY: 子进程是自己会话的首进程，负号表示整个进程组。
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                let _ = child.wait();
                return Err(format!("等了 {} 秒没有响应", start.elapsed().as_secs()));
            }
            None => std::thread::sleep(Duration::from_millis(if late { 100 } else { 2 })),
        }
    }
}

/// 每个 CPU 上排着几个任务，1 到 5。
///
/// 机器很忙时，正常的命令也会慢上好几倍。时限不跟着放宽，就会把它误判成运行不了。
fn crowding() -> f64 {
    let load = fs::read_to_string("/proc/loadavg").ok().and_then(|t| t.split(' ').next()?.parse().ok());
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    (load.unwrap_or(0.0) / cpus as f64).clamp(1.0, 5.0)
}

/// 需要管理员权限的命令前缀。root 用户的容器里往往没有 sudo。
pub fn sudo() -> &'static str {
    if euid() == 0 { "" } else { "sudo " }
}

/// 写进 shell 命令里的路径。
pub fn quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
}

/// 当前用户的登录 shell。
pub fn login_shell() -> PathBuf {
    let from_env = std::env::var_os("SHELL").map(PathBuf::from).filter(|p| p.is_file());
    from_env.or_else(|| account().map(|(_, shell)| shell).filter(|p| p.is_file())).unwrap_or_else(|| "/bin/sh".into())
}

/// 会话一开始所在的目录。
pub fn start_dir(env: &std::collections::BTreeMap<String, String>) -> &Path {
    env.get("HOME").map(Path::new).filter(|p| p.is_dir()).unwrap_or(Path::new("/"))
}

/// 家目录。系统服务里通常没有 HOME 变量，这时查账户库，垫片在那里也要能用。
pub fn home_dir() -> Option<PathBuf> {
    let from_env = std::env::var_os("HOME").map(PathBuf::from).filter(|p| p.is_absolute());
    from_env.or_else(|| account().map(|(home, _)| home).filter(|p| p.is_absolute()))
}

/// 现在的时间，1970 年以来的秒数。
pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// 读别人写的小文件：锁文件、包的说明。磁盘上什么都可能有，管道会让人永远等下去，几个 GB 的会占满内存。
pub fn read_file(path: &Path) -> Option<Vec<u8>> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > 64 << 20 { None } else { fs::read(path).ok() }
}

/// 同上，不是 UTF-8 的不要，开头的 BOM 去掉。
pub fn read_text(path: &Path) -> Option<String> {
    let text = String::from_utf8(read_file(path)?).ok()?;
    Some(text.strip_prefix('\u{feff}').map(str::to_owned).unwrap_or(text))
}

/// 解开路径里的符号链接；还不存在的部分原样保留。
pub fn real_path(path: &Path) -> PathBuf {
    let base = path.ancestors().find_map(|dir| Some((fs::canonicalize(dir).ok()?, path.strip_prefix(dir).ok()?)));
    base.map_or_else(|| path.to_owned(), |(real, rest)| real.components().chain(rest.components()).collect())
}

/// 别人写在文件里的一个位置，已经解开链接。不是完整写法的不要：`/proc/self/cwd` 谁来读就是谁所在的目录，
/// 压缩包里这样写，解压到哪里都对得上。
pub fn noted_path(text: &str) -> Option<PathBuf> {
    let path = Path::new(text.trim());
    let whole = path.is_absolute() && !path.components().any(|part| part == std::path::Component::ParentDir);
    let fixed = !["/proc", "/dev"].iter().any(|dir| path.starts_with(dir));
    (whole && fixed).then(|| real_path(path))
}

/// 路径属于本机哪个其他用户；`home_only` 时只看是否位于他的家目录里。
///
/// 只算普通账户。root 解压官方压缩包会留下 1000 之类的 uid，恰好与某个用户相同，
/// 所以单凭文件属主不能断定是别人的。
pub fn other_user(path: &Path, home_only: bool) -> Option<String> {
    let owner = uid_of(path);
    let passwd = fs::read_to_string("/etc/passwd").ok()?;
    passwd.lines().find_map(|l| {
        let f: Vec<&str> = l.split(':').collect();
        let uid: u32 = f.get(2)?.parse().ok()?;
        let home = Path::new(f.get(5)?);
        let person = (1000..65534).contains(&uid) && uid != euid();
        let inside = home.components().count() > 1 && path.starts_with(home);
        (person && (inside || (!home_only && owner == Some(uid)))).then(|| f[0].to_owned())
    })
}

/// 账户库里登记的 (家目录, 登录 shell)。
fn account() -> Option<(PathBuf, PathBuf)> {
    // SAFETY: getpwuid 返回静态缓冲区，立即拷贝出来，此时没有其他线程调用它。
    unsafe {
        let entry = libc::getpwuid(euid());
        let copy = |p| PathBuf::from(OsStr::from_bytes(CStr::from_ptr(p).to_bytes()));
        (!entry.is_null()).then(|| (copy((*entry).pw_dir), copy((*entry).pw_shell)))
    }
}

/// 放着用户文件、但不在本机磁盘上的：网络盘、虚拟机共享目录、WSL 里的 Windows 盘。
const REMOTE: &[&str] =
    &["nfs", "nfs4", "cifs", "smb3", "9p", "drvfs", "virtiofs", "ceph", "glusterfs", "fuse.sshfs", "fuse.rclone"];
/// 虚拟文件系统和容器层，里面没有用户的文件。
const VIRTUAL: &[&str] = &[
    "proc",
    "sysfs",
    "devtmpfs",
    "devpts",
    "securityfs",
    "pstore",
    "bpf",
    "tracefs",
    "debugfs",
    "configfs",
    "fusectl",
    "mqueue",
    "hugetlbfs",
    "binfmt_misc",
    "autofs",
    "nsfs",
    "rpc_pipefs",
    "efivarfs",
    "ramfs",
    "squashfs",
    "overlay",
];

/// 全部挂载点：(目录, 文件系统类型)。
fn mounts() -> Vec<(PathBuf, String)> {
    let text = fs::read_to_string("/proc/mounts").unwrap_or_default();
    let parse = |line: &str| {
        let mut f = line.split(' ').skip(1);
        Some((PathBuf::from(unescape_mount(f.next()?)), f.next()?.to_owned()))
    };
    text.lines().filter_map(parse).collect()
}

/// 不属于本机磁盘的挂载点，全盘扫描时跳过。
pub fn foreign_mounts() -> HashSet<PathBuf> {
    let foreign = |kind: &str| {
        REMOTE.contains(&kind) || VIRTUAL.contains(&kind) || kind.starts_with("cgroup") || kind.starts_with("fuse.")
    };
    // 容器里根目录本身就是 overlay。
    mounts().into_iter().filter(|(dir, kind)| foreign(kind) && dir != Path::new("/")).map(|(dir, _)| dir).collect()
}

/// 扫描没有覆盖到、但可能放着用户项目的挂载点。
pub fn remote_mounts() -> Vec<PathBuf> {
    // WSL 自己也用 9p 挂了几个系统目录。
    let inner = |dir: &Path| ["/usr", "/run", "/mnt/wslg", "/init"].iter().any(|p| dir.starts_with(p));
    let remote = mounts().into_iter().filter(|(dir, kind)| REMOTE.contains(&kind.as_str()) && !inner(dir));
    remote.map(|(dir, _)| dir).collect()
}

/// `/proc/mounts` 用八进制转义空格等字符。
fn unescape_mount(s: &str) -> OsString {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let code = (b[i] == b'\\').then(|| s.get(i + 1..i + 4)).flatten().and_then(|o| u8::from_str_radix(o, 8).ok());
        out.push(code.unwrap_or(b[i]));
        i += if code.is_some() { 4 } else { 1 };
    }
    OsString::from_vec(out)
}

/// 本地时间，形如 `20261224-163012`，用作记录编号。
pub fn stamp() -> String {
    let mut buf = [0u8; 32];
    // SAFETY: 缓冲区足够容纳固定长度的格式，tm 由 localtime_r 完整写入。
    unsafe {
        let now = libc::time(null_mut());
        let mut tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        let fmt = CString::new("%Y%m%d-%H%M%S").unwrap_or_default();
        let n = libc::strftime(buf.as_mut_ptr().cast(), buf.len(), fmt.as_ptr(), &tm);
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }
}

/// 独占锁，防止两个 codamend 同时改环境。返回的文件关闭即释放。
///
/// 别人占着时等一会儿：并行编译会同时启动许多垫片，其中一个在更新登记时，其余的等它做完就好。
pub fn lock(path: &Path) -> io::Result<Option<fs::File>> {
    let file = fs::OpenOptions::new().create(true).truncate(false).write(true).open(path)?;
    let start = Instant::now();
    while !grab(&file) {
        // 占着它的正是启动我们的那个 codamend 时，等下去就成了互相等。
        let holder: Option<u32> = fs::read_to_string(path).ok().and_then(|pid| pid.trim().parse().ok());
        if start.elapsed() > PATIENCE / 2 || holder.is_some_and(|holder| lineage().any(|p| p.id == holder)) {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // 只是给等待的人看的，写不进去也不要紧。
    let _ = file.set_len(0).and_then(|()| io::Write::write_all(&mut &file, std::process::id().to_string().as_bytes()));
    Ok(Some(file))
}

fn grab(file: &fs::File) -> bool {
    // SAFETY: 描述符在 file 存活期间有效。
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

/// 同 `lock`，但别人占着时不等。
pub fn lock_now(path: &Path) -> Option<fs::File> {
    fs::OpenOptions::new().create(true).truncate(false).write(true).open(path).ok().filter(grab)
}

/// 只装了 musl、没有 glibc 加载器的系统（Alpine 等）需要另一套二进制。
pub fn is_musl() -> bool {
    let has = |dir: &str, prefix: &str| {
        fs::read_dir(dir)
            .map(|d| d.flatten().any(|e| e.file_name().to_string_lossy().starts_with(prefix)))
            .unwrap_or(false)
    };
    has("/lib", "ld-musl-") && !has("/lib64", "ld-linux") && !has("/lib", "ld-linux")
}

/// glibc 的版本，如 (2, 17)。musl 系统没有。
pub fn glibc() -> Option<(u64, u64)> {
    let out = capture(tool("getconf").arg("GNU_LIBC_VERSION")).ok()?;
    let (major, minor) = out.stdout.trim().strip_prefix("glibc ")?.split_once('.')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

/// 读 ELF 头判断架构；不是 ELF 说明只是脚本垫片，不算真正的运行时。
pub fn binary_arch(path: &Path) -> Option<String> {
    let mut head = [0u8; 20];
    // 打开一个管道会永远等下去。
    fs::metadata(path).ok().filter(|m| m.is_file())?;
    io::Read::read_exact(&mut fs::File::open(path).ok()?, &mut head).ok()?;
    if &head[..4] != b"\x7fELF" {
        return None;
    }
    Some(match u16::from_le_bytes([head[18], head[19]]) {
        0x3E => "x64".into(),
        0xB7 => "arm64".into(),
        0x03 => "x86".into(),
        0x28 => "arm".into(),
        0xF3 => "riscv64".into(),
        other => format!("elf-{other:#x}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_noted_path_must_mean_the_same_place_for_everyone() {
        let dir = fs::canonicalize(temp_dir("noted")).unwrap();
        fs::create_dir_all(dir.join("real")).unwrap();
        symlink(dir.join("real"), dir.join("link")).unwrap();
        let text = |name: &str| format!("  {}/{name}\n", dir.display());
        assert_eq!(noted_path(&text("link/.venv")), Some(dir.join("real/.venv")));
        // 压缩包里的，解压到哪里都对得上的写法。
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(fs::canonicalize("/proc/self/cwd").unwrap(), fs::canonicalize(&cwd).unwrap());
        for bad in
            ["/proc/self/cwd", "//proc/self/cwd/x", "/usr/../proc/self/cwd", "/dev/fd/0", "real", "./x", "~/x", ""]
        {
            assert_eq!(noted_path(bad), None, "{bad}");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_regular_files_are_opened_to_look_at_their_kind() {
        let dir = temp_dir("arch");
        assert!(binary_arch(&std::env::current_exe().unwrap()).is_some());
        assert!(Command::new("mkfifo").arg(dir.join("node")).status().unwrap().success());
        assert_eq!(binary_arch(&dir.join("node")), None, "打开一个管道会永远等下去");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn write_file_follows_links_and_keeps_mode() {
        let dir = temp_dir("write");
        let (real, link) = (dir.join("real"), dir.join("link"));
        fs::write(&real, "old").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&real, &link).unwrap();
        write_file(&link, "new").unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(&real).unwrap(), "new");
        assert_eq!(fs::metadata(&real).unwrap().permissions().mode() & 0o777, 0o600);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn temp_dirs_are_private_and_never_reused() {
        let (a, b) = (temp_dir("t"), temp_dir("t"));
        assert_ne!(a, b);
        assert_eq!(fs::metadata(&a).unwrap().permissions().mode() & 0o777, 0o700);
        [a, b].iter().for_each(|d| fs::remove_dir(d).unwrap());
    }

    #[test]
    fn failed_writes_never_truncate_the_original() {
        let dir = temp_dir("write");
        let file = dir.join("rc");
        fs::write(&file, "原文").unwrap();
        write_file(&file, "新内容").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "新内容");
        // 名字过长，旁边建不了临时文件；与磁盘写满一样属于写入失败，不能退回原地覆盖。
        let long = dir.join("x".repeat(250));
        fs::write(&long, "原文").unwrap();
        assert!(write_file(&long, "新内容").is_err());
        assert_eq!(fs::read_to_string(&long).unwrap(), "原文");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn capture_times_out_and_kills_children() {
        let start = Instant::now();
        let slow = capture_within(Command::new("sh").args(["-c", "sleep 30 & sleep 30"]), Duration::from_millis(150));
        assert!(slow.is_err_and(|why| why.contains("没有响应")));
        assert!(capture(&mut Command::new("/nonexistent")).is_err_and(|why| why.contains("无法启动")));
        assert!(start.elapsed() < Duration::from_secs(5));
        let out = capture(Command::new("sh").args(["-c", "echo a; echo b >&2"])).unwrap();
        assert_eq!((out.ok, out.stdout.as_str(), out.stderr.as_str()), (true, "a\n", "b\n"));
    }

    #[test]
    fn output_can_look_like_a_terminal() {
        let dir = temp_dir("screen");
        let (input, seen) = (dir.join("in"), dir.join("seen"));
        fs::write(&input, "[ -t 1 ] && [ ! -t 0 ] && printf '%100000s' x && echo ok > \"$SEEN\"\n").unwrap();
        run_on_screen(Command::new("sh").env("SEEN", &seen), &input).unwrap();
        assert_eq!(fs::read_to_string(&seen).unwrap(), "ok\n", "输出很多也不能卡住");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_its_own_leftovers_are_swept_away() {
        for tag in TAGS {
            let dir = temp_dir(tag);
            assert!(is_scratch(dir.file_name().unwrap()), "{tag}");
            fs::remove_dir(dir).unwrap();
        }
        for name in ["codamend-src", "codamend-0.2.0", "codamend-run", "codamend-run-1", "codamend-run-1-2-3"] {
            assert!(!is_scratch(OsStr::new(name)), "{name}");
        }
        assert!(!is_scratch(OsStr::new("codamend-demo-12-3")) && !is_scratch(OsStr::new("codamend-run-a-3")));
    }

    #[test]
    fn helpers_never_come_from_the_current_directory() {
        let dirs: Vec<PathBuf> = path_dirs("./bin:/usr/bin::bin:/opt/x").collect();
        assert_eq!(dirs, [PathBuf::from("/usr/bin"), "/opt/x".into()]);
        assert!(Path::new(tool("sh").get_program()).is_absolute());
        assert!(capture(&mut tool("no-such-tool")).is_err());
    }

    #[test]
    fn locks_wait_for_others_but_never_for_an_ancestor() {
        let dir = temp_dir("lock");
        let path = dir.join("lock");
        let held = lock(&path).unwrap().unwrap();
        let start = Instant::now();
        assert!(lock(&path).unwrap().is_none(), "占着它的就是自己");
        assert!(start.elapsed() < Duration::from_secs(1));
        // 换成一个与我们无关的进程占着：等它放手。
        fs::write(&path, "0").unwrap();
        let waiting = std::thread::scope(|scope| {
            let job = scope.spawn(|| lock(&path).unwrap().is_some());
            std::thread::sleep(Duration::from_millis(100));
            drop(held);
            job.join().unwrap()
        });
        assert!(waiting);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_local_connection_tells_whose_it_is() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = std::net::TcpStream::connect(server.local_addr().unwrap()).unwrap();
        let (accepted, peer) = server.accept().unwrap();
        assert_eq!(peer_uid(accepted.local_addr().unwrap(), peer), Some(euid()));
        assert_eq!(peer_uid(accepted.local_addr().unwrap(), "127.0.0.1:1".parse().unwrap()), None);
        drop(client);
        assert_ne!(random().unwrap(), random().unwrap());
    }

    #[test]
    fn mount_escapes() {
        assert_eq!(unescape_mount(r"/media/My\040Disk"), "/media/My Disk");
    }
}
