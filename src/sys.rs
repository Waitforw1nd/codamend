//! 平台原语。其余模块不直接碰 libc，移植到新平台时先补齐这里。

use std::{
    collections::HashSet,
    ffi::{CStr, CString, OsStr},
    fs, io,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink},
        io::AsRawFd,
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};

/// 新登录会话的默认 PATH；`/etc/environment` 没写时用它。
pub const BASE_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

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
    let copied = Command::new("cp").arg("-a").arg(from).arg(&tmp).stdin(Stdio::null()).stderr(Stdio::null()).status();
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

/// 用目标程序替换当前进程；只有失败时才会返回。
pub fn replace_process(cmd: &mut Command) -> io::Error {
    cmd.exec()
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

pub fn is_executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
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
    if blocked && old.is_some() { fs::write(&real, text) } else { Err(e) }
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

/// 新建一个只有自己能读的临时目录：里面会放环境变量，可能含有令牌。
///
/// 目录已存在就换个名字，绝不复用，防止别人抢先建好同名目录。
pub fn temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    loop {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("codamend-{tag}-{}-{n}", std::process::id()));
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            // 磁盘满等其他错误留给随后的写入去报告。
            _ => return dir,
        }
    }
}

pub struct Captured {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
    pub elapsed: Duration,
}

/// 在独立会话里运行命令并收集输出，超时连同它的子进程一起结束。
///
/// 必须脱离当前终端：交互式 shell 会抢占前台进程组，否则我们自己会被挂起。
/// 输出落到文件而不是管道：启动脚本可能留下后台进程占着管道不放。
pub fn capture(cmd: &mut Command, timeout: Duration) -> Option<Captured> {
    let dir = temp_dir("run");
    let result = (|| {
        let (out, err) = (dir.join("out"), dir.join("err"));
        cmd.stdin(Stdio::null()).stdout(fs::File::create(&out).ok()?).stderr(fs::File::create(&err).ok()?);
        // SAFETY: 闭包只调用异步信号安全的 setsid。
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            })
        };
        let start = Instant::now();
        let mut child = cmd.spawn().ok()?;
        let status = loop {
            let late = start.elapsed() > timeout;
            match child.try_wait().ok()? {
                Some(status) => break status,
                None if late && start.elapsed() > timeout.mul_f64(crowding()) => {
                    // SAFETY: 子进程是自己会话的首进程，负号表示整个进程组。
                    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                    let _ = child.wait();
                    return None;
                }
                None => std::thread::sleep(Duration::from_millis(if late { 100 } else { 2 })),
            }
        };
        let elapsed = start.elapsed();
        let read = |p| fs::read(p).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        Some(Captured { ok: status.success(), stdout: read(&out), stderr: read(&err), elapsed })
    })();
    let _ = fs::remove_dir_all(dir);
    result
}

/// 每个 CPU 上排着几个任务，1 到 10。
///
/// 机器很忙时，正常的命令也会慢上好几倍。时限不跟着放宽，就会把它误判成运行不了。
fn crowding() -> f64 {
    let load = fs::read_to_string("/proc/loadavg").ok().and_then(|t| t.split(' ').next()?.parse().ok());
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    (load.unwrap_or(0.0) / cpus as f64).clamp(1.0, 10.0)
}

/// 当前用户的登录 shell。
pub fn login_shell() -> PathBuf {
    let from_env = std::env::var_os("SHELL").map(PathBuf::from).filter(|p| p.is_file());
    from_env.or_else(|| account().map(|(_, shell)| shell).filter(|p| p.is_file())).unwrap_or_else(|| "/bin/sh".into())
}

/// 家目录。系统服务里通常没有 HOME 变量，这时查账户库，垫片在那里也要能用。
pub fn home_dir() -> Option<PathBuf> {
    let from_env = std::env::var_os("HOME").map(PathBuf::from).filter(|p| p.is_absolute());
    from_env.or_else(|| account().map(|(home, _)| home).filter(|p| p.is_absolute()))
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

/// 不属于本机磁盘的挂载点：虚拟文件系统、网络盘、容器层、WSL 里的 Windows 盘。
pub fn foreign_mounts() -> HashSet<PathBuf> {
    const SKIP: &[&str] = &[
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
        "nfs",
        "nfs4",
        "cifs",
        "smb3",
        "9p",
        "drvfs",
        "virtiofs",
        "ceph",
        "glusterfs",
        "overlay",
    ];
    let text = fs::read_to_string("/proc/mounts").unwrap_or_default();
    text.lines()
        .filter_map(|line| {
            let mut f = line.split(' ').skip(1);
            let (dir, kind) = (f.next()?, f.next()?);
            let foreign = SKIP.contains(&kind) || kind.starts_with("cgroup") || kind.starts_with("fuse.");
            // 容器里根目录本身就是 overlay。
            (foreign && dir != "/").then(|| PathBuf::from(unescape_mount(dir)))
        })
        .collect()
}

/// `/proc/mounts` 用八进制转义空格等字符。
fn unescape_mount(s: &str) -> std::ffi::OsString {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let code = (b[i] == b'\\').then(|| s.get(i + 1..i + 4)).flatten().and_then(|o| u8::from_str_radix(o, 8).ok());
        out.push(code.unwrap_or(b[i]));
        i += if code.is_some() { 4 } else { 1 };
    }
    std::ffi::OsString::from_vec(out)
}

/// 本地时间，形如 `20261224-163012`，用作记录编号。
pub fn stamp() -> String {
    let mut buf = [0u8; 32];
    // SAFETY: 缓冲区足够容纳固定长度的格式，tm 由 localtime_r 完整写入。
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        let fmt = CString::new("%Y%m%d-%H%M%S").unwrap_or_default();
        let n = libc::strftime(buf.as_mut_ptr().cast(), buf.len(), fmt.as_ptr(), &tm);
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }
}

/// 独占锁，防止两个 codamend 同时改环境。返回的文件关闭即释放。
pub fn lock(path: &Path) -> io::Result<Option<fs::File>> {
    let file = fs::OpenOptions::new().create(true).truncate(false).write(true).open(path)?;
    // SAFETY: 描述符在 file 存活期间有效。
    let got = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    Ok(got.then_some(file))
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
    let out = capture(Command::new("getconf").arg("GNU_LIBC_VERSION"), Duration::from_secs(5))?;
    let (major, minor) = out.stdout.trim().strip_prefix("glibc ")?.split_once('.')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

/// 读 ELF 头判断架构；不是 ELF 说明只是脚本垫片，不算真正的运行时。
pub fn binary_arch(path: &Path) -> Option<String> {
    let mut head = [0u8; 20];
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
        assert!(capture(Command::new("sh").args(["-c", "sleep 30 & sleep 30"]), Duration::from_millis(150)).is_none());
        assert!(start.elapsed() < Duration::from_secs(5));
        let out = capture(Command::new("sh").args(["-c", "echo a; echo b >&2"]), Duration::from_secs(5)).unwrap();
        assert_eq!((out.ok, out.stdout.as_str(), out.stderr.as_str()), (true, "a\n", "b\n"));
    }

    #[test]
    fn mount_escapes() {
        assert_eq!(unescape_mount(r"/media/My\040Disk"), "/media/My Disk");
    }
}
