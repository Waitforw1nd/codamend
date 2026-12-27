//! 并行目录遍历。只读目录项，不跟随符号链接，不打开文件内容。

use std::{
    collections::HashSet,
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Condvar, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::sys;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Dir,
    File,
    Link,
}

pub struct Entry {
    pub name: OsString,
    pub kind: Kind,
}

#[derive(Default)]
pub struct Stats {
    pub dirs: u64,
    /// 没有权限进入的目录数。
    pub denied: u64,
}

struct Queue {
    /// 待处理目录（附剩余深度）与正在处理的线程数。
    state: Mutex<(Vec<(PathBuf, u16)>, usize)>,
    wake: Condvar,
}

impl Queue {
    fn lock(&self) -> MutexGuard<'_, (Vec<(PathBuf, u16)>, usize)> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// 接下来进哪些子目录。
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Next {
    All,
    None,
    /// 除了这几个。
    But(&'static [&'static str]),
}

/// `visit` 收到每个目录的条目并返回接下来进哪些；`skip` 按名字剪掉子目录。
pub fn walk<V, S>(roots: Vec<(PathBuf, u16)>, visit: V, skip: S) -> Stats
where
    V: Fn(&Path, &[Entry]) -> Next + Sync,
    S: Fn(&Path, &OsStr) -> bool + Sync,
{
    let queue = Queue { state: Mutex::new((roots, 0)), wake: Condvar::new() };
    let (dirs, denied) = (AtomicU64::new(0), AtomicU64::new(0));
    // 冷缓存时瓶颈在磁盘等待，线程数取核数的两倍更快。
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get() * 2).clamp(4, 16);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                let mut entries = Vec::new();
                loop {
                    let batch = {
                        let mut q = queue.lock();
                        while q.0.is_empty() && q.1 > 0 {
                            q = queue.wake.wait(q).unwrap_or_else(|e| e.into_inner());
                        }
                        if q.0.is_empty() {
                            queue.wake.notify_all();
                            return;
                        }
                        q.1 += 1;
                        let take = (q.0.len() / threads).clamp(1, 32);
                        let at = q.0.len() - take;
                        q.0.split_off(at)
                    };
                    let mut found = Vec::new();
                    for (dir, depth) in batch {
                        dirs.fetch_add(1, Ordering::Relaxed);
                        entries.clear();
                        match fs::read_dir(&dir) {
                            Ok(list) => entries.extend(list.flatten().filter_map(|e| {
                                let t = e.file_type().ok()?;
                                #[cfg(unix)]
                                let kind = if t.is_dir() {
                                    Kind::Dir
                                } else if t.is_symlink() {
                                    Kind::Link
                                } else if t.is_file() {
                                    Kind::File
                                } else {
                                    return None;
                                };
                                #[cfg(windows)]
                                let kind = classify_win_entry(&e, &t)?;
                                Some(Entry { name: e.file_name(), kind })
                            })),
                            Err(e) => {
                                if e.kind() == io::ErrorKind::PermissionDenied {
                                    denied.fetch_add(1, Ordering::Relaxed);
                                }
                                continue;
                            }
                        }
                        let next = visit(&dir, &entries);
                        if next != Next::None && depth > 0 {
                            let left = |name: &OsStr| {
                                #[cfg(unix)]
                                {
                                    matches!(next, Next::But(list) if list.iter().any(|n| name == *n))
                                }
                                #[cfg(windows)]
                                {
                                    matches!(next, Next::But(list) if list.iter().any(|n| name.eq_ignore_ascii_case(n)))
                                }
                            };
                            let into = |e: &&Entry| e.kind == Kind::Dir && !left(&e.name) && !skip(&dir, &e.name);
                            let subdirs = entries.iter().filter(into);
                            found.extend(subdirs.map(|e| (dir.join(&e.name), depth - 1)));
                        }
                    }
                    let mut q = queue.lock();
                    q.0.append(&mut found);
                    q.1 -= 1;
                    queue.wake.notify_all();
                }
            });
        }
    });
    Stats { dirs: dirs.into_inner(), denied: denied.into_inner() }
}

/// 文件占的地方，和它的编号；没有别的硬链接就没有编号。
pub type Weight = (u64, Option<(u64, u64)>);

/// 逐个目录给出里面每个文件占多大地方。目录自己也算一份：`node_modules` 里光是目录就能占掉几个 GB。
#[cfg(unix)]
pub fn files(root: &Path, visit: impl Fn(&Path, Vec<Weight>) + Sync) {
    let weigh = |path: &Path| Some(sys::disk_usage(&fs::symlink_metadata(path).ok()?));
    let each = |dir: &Path, entries: &[Entry]| {
        let files = entries.iter().filter(|e| e.kind == Kind::File).filter_map(|e| weigh(&dir.join(&e.name)));
        visit(dir, files.chain(weigh(dir).map(|(bytes, _)| (bytes, None))).collect());
        Next::All
    };
    // conda 的基础环境里，`envs` 是另外几个环境，`pkgs` 是下载缓存，都单独算。
    let conda = root.join("conda-meta").is_dir();
    let apart = |dir: &Path, name: &OsStr| conda && dir == root && (name == "envs" || name == "pkgs");
    walk(vec![(root.to_owned(), u16::MAX)], each, apart);
}

/// 逐个目录给出里面每个文件占多大地方（Windows 目录级批量取 `AllocationSize` 与 128 位 `FileId`）。
// Windows 下 `pkgs.rs` 走自身的三态硬链接批量统计，保留与 Unix 对称的遍历接口供单测与后续模块调用。
#[cfg(windows)]
#[allow(dead_code)]
pub fn files(root: &Path, visit: impl Fn(&Path, Vec<Weight>) + Sync) {
    let each = |dir: &Path, entries: &[Entry]| {
        if let Some(batch) = win_dir_file_records(dir, true) {
            visit(dir, batch.into_iter().map(|(bytes, id, multi)| (bytes, multi.then_some(id))).collect());
        } else {
            let fallback = entries.iter().filter(|e| e.kind == Kind::File).filter_map(|e| {
                let len = fs::symlink_metadata(dir.join(&e.name)).ok()?.len();
                Some((align_cluster(len), None))
            });
            visit(dir, fallback.collect());
        }
        Next::All
    };
    let conda = root.join("conda-meta").is_dir();
    let apart = |dir: &Path, name: &OsStr| {
        conda && dir == root && (name.eq_ignore_ascii_case("envs") || name.eq_ignore_ascii_case("pkgs"))
    };
    walk(vec![(root.to_owned(), u16::MAX)], each, apart);
}

/// 目录实际占用的磁盘空间，硬链接只算一次。
#[cfg(unix)]
pub fn size(root: &Path) -> u64 {
    let total = AtomicU64::new(0);
    let seen = Mutex::new(HashSet::new());
    files(root, |_, files| {
        let first = |id: &Option<_>| id.is_none_or(|id| seen.lock().unwrap_or_else(|e| e.into_inner()).insert(id));
        total.fetch_add(files.iter().filter(|(_, id)| first(id)).map(|(bytes, _)| bytes).sum(), Ordering::Relaxed);
    });
    total.into_inner()
}

/// 目录实际占用的磁盘空间，硬链接只算一次（Windows 单目录仅开 1 个句柄，不逐文件调 `CreateFileW`）。
#[cfg(windows)]
pub fn size(root: &Path) -> u64 {
    let total = AtomicU64::new(0);
    let seen = Mutex::new(HashSet::new());
    let each = |dir: &Path, entries: &[Entry]| {
        if let Some(batch) = win_dir_file_records(dir, false) {
            let mut sum = 0u64;
            let mut guard = seen.lock().unwrap_or_else(|e| e.into_inner());
            for (bytes, id, _) in batch {
                if id == (0, 0) || guard.insert(id) {
                    sum += bytes;
                }
            }
            drop(guard);
            total.fetch_add(sum, Ordering::Relaxed);
        } else {
            let sum: u64 = entries
                .iter()
                .filter(|e| e.kind == Kind::File)
                .filter_map(|e| Some(align_cluster(fs::symlink_metadata(dir.join(&e.name)).ok()?.len())))
                .sum();
            total.fetch_add(sum, Ordering::Relaxed);
        }
        Next::All
    };
    let conda = root.join("conda-meta").is_dir();
    let apart = |dir: &Path, name: &OsStr| {
        conda && dir == root && (name.eq_ignore_ascii_case("envs") || name.eq_ignore_ascii_case("pkgs"))
    };
    walk(vec![(root.to_owned(), u16::MAX)], each, apart);
    total.into_inner()
}

/// Windows 目录条目分类：任何目录联接、符号链接与非普通目录重解析点一律归为 `Kind::Link`，杜绝递归死循环；
/// `0x8000001B` `AppExecLink` 等非目录重解析点同样归为 `Kind::Link`，供上层按文件候选检查。
#[cfg(windows)]
fn classify_win_entry(e: &fs::DirEntry, t: &fs::FileType) -> Option<Kind> {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

    if t.is_symlink() {
        return Some(Kind::Link);
    }
    let attr = e.metadata().ok().map(|m| m.file_attributes()).unwrap_or(0);
    if attr & FILE_ATTRIBUTE_DIRECTORY != 0 {
        // 仅真正的目录（不含 Junction / Symlink）才可递归进入。
        Some(if t.is_dir() { Kind::Dir } else { Kind::Link })
    } else if attr & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        Some(Kind::Link)
    } else if t.is_file() {
        Some(Kind::File)
    } else {
        None
    }
}

/// Windows 全盘扫描大小写不敏感跳过目录名（单段名，任意层级跳过）。
#[cfg(windows)]
pub const WIN_SKIP_NAMES: &[&str] = &[
    "node_modules",
    "site-packages",
    "dist-packages",
    "__pycache__",
    ".git",
    ".hg",
    ".svn",
    "lost+found",
    "_cacache",
    "_npx",
    "npm-cache",
    "overlay2",
    "io.containerd.snapshotter.v1.overlayfs",
    "fnm_multishells",
    "$Recycle.Bin",
    "Recycler",
    "System Volume Information",
    "Recovery",
    "PerfLogs",
    "Config.Msi",
    "Documents and Settings",
    ".pnpm-store",
    "$WinREAgent",
    "$SysReset",
    "$Windows.~BT",
    "$Windows.~WS",
];

/// Windows 多段目录后缀大小写不敏感跳过名单（避开系统巨型存储、临时目录与 UWP 沙盒）。
#[cfg(windows)]
const WIN_SKIP_SUFFIXES: &[&[&str]] = &[
    &["Windows", "WinSxS"],
    &["Windows", "Installer"],
    &["Windows", "SoftwareDistribution"],
    &["Windows", "servicing"],
    &["Windows", "Temp"],
    &["Windows", "Logs"],
    &["Windows", "Prefetch"],
    &["Windows", "Panther"],
    &["Windows", "CSC"],
    &["AppData", "Local", "Temp"],
    &["AppData", "Local", "Packages"],
    &["AppData", "Local", "npm-cache"],
    &["AppData", "Local", "pip", "Cache"],
    &["AppData", "Local", "uv", "cache"],
    &["AppData", "Local", "pnpm", "store"],
    &["AppData", "Local", "go-build"],
    &["AppData", "Local", "node-gyp", "Cache"],
    &["AppData", "Local", "Yarn", "Cache"],
    &["AppData", "Local", "Yarn", "Berry", "cache"],
    &["Python", "_cache"],
    &[".cargo", "registry"],
    &[".rustup", "toolchains"],
    &[".m2", "repository"],
    &[".gradle", "caches"],
    &[".bun", "install", "cache"],
    &["Lib", "venv", "scripts"],
    &["chocolatey", "lib-bad"],
    &["chocolatey", "lib-bkp"],
];

/// 判断 Windows 子目录 `(dir, name)` 是否命中大小写不敏感跳过名单。
#[cfg(windows)]
pub fn win_should_skip(dir: &Path, name: &OsStr) -> bool {
    if WIN_SKIP_NAMES.iter().any(|s| name.eq_ignore_ascii_case(s)) {
        return true;
    }
    if name.to_str().is_some_and(|s| s.to_ascii_lowercase().starts_with("bun-node-")) {
        return true;
    }
    WIN_SKIP_SUFFIXES.iter().any(|parts| ends_with_components_ci(dir, name, parts))
}

#[cfg(windows)]
fn ends_with_components_ci(dir: &Path, name: &OsStr, parts: &[&str]) -> bool {
    let Some((last, prefix)) = parts.split_last() else { return false };
    if !name.eq_ignore_ascii_case(last) {
        return false;
    }
    let mut rev = dir.components().rev();
    for want in prefix.iter().rev() {
        match rev.next() {
            Some(std::path::Component::Normal(seg)) if seg.eq_ignore_ascii_case(want) => {}
            _ => return false,
        }
    }
    true
}

/// Windows 全盘扫描起点：只取本地固定磁盘（`sys::local_fixed_drives()`），避开网络盘与 `foreign_mounts`。
#[cfg(windows)]
pub fn win_fixed_roots(foreign: &HashSet<PathBuf>) -> Vec<PathBuf> {
    let norm = |p: &Path| p.display().to_string().replace('\\', "/").trim_end_matches('/').to_ascii_lowercase();
    let foreign_keys: HashSet<String> = foreign.iter().map(|p| norm(p)).collect();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for drive in query_local_fixed_drives() {
        let key = norm(&drive);
        if !key.is_empty() && !foreign_keys.contains(&key) && seen.insert(key) {
            out.push(drive);
        }
    }
    out
}

#[cfg(all(windows, not(test)))]
fn query_local_fixed_drives() -> Vec<PathBuf> {
    sys::local_fixed_drives()
}

/// 单测兼容：在 `win/host` 合入前若 `sys::local_fixed_drives` 仍为 `todo!`，自动回退只读枚举 `DRIVE_FIXED`。
#[cfg(all(windows, test))]
fn query_local_fixed_drives() -> Vec<PathBuf> {
    use std::sync::OnceLock;
    static READY: OnceLock<bool> = OnceLock::new();
    let ready = *READY.get_or_init(|| std::panic::catch_unwind(sys::local_fixed_drives).is_ok());
    if ready {
        return sys::local_fixed_drives();
    }
    win_enum_fixed_drives_fallback()
}

#[cfg(windows)]
fn align_cluster(len: u64) -> u64 {
    if len == 0 { 0 } else { (len.saturating_add(4095)) & !4095 }
}

#[cfg(windows)]
fn to_wide_long(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let raw = path.as_os_str();
    let text = path.to_string_lossy();
    if text.len() >= 248 && !text.starts_with(r"\\?\") && !text.starts_with(r"\\.\") && path.is_absolute() {
        let extended =
            if let Some(unc) = text.strip_prefix(r"\\") { format!(r"\\?\UNC\{unc}") } else { format!(r"\\?\{text}") };
        OsStr::new(&extended).encode_wide().chain(std::iter::once(0)).collect()
    } else {
        raw.encode_wide().chain(std::iter::once(0)).collect()
    }
}

#[cfg(windows)]
type WinFileRecord = (u64, (u64, u64), bool);

/// 对目录句柄调 `GetFileInformationByHandleEx(FileIdExtdDirectoryInfo)` 一次取回所有普通文件的
/// `(AllocationSize, 折叠 128 位 FileId, 是否多硬链接)`；跳过子目录与重解析点。
#[cfg(windows)]
fn win_dir_file_records(dir: &Path, check_nlink: bool) -> Option<Vec<WinFileRecord>> {
    use std::{ffi::c_void, os::windows::io::RawHandle};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            sa: *const c_void,
            disposition: u32,
            flags: u32,
            template: RawHandle,
        ) -> RawHandle;
        fn CloseHandle(handle: RawHandle) -> i32;
        fn GetFileInformationByHandleEx(file: RawHandle, class: u32, buf: *mut c_void, size: u32) -> i32;
    }

    const INVALID_HANDLE_VALUE: RawHandle = -1isize as RawHandle;
    const FILE_LIST_DIRECTORY: u32 = 0x0001;
    const FILE_READ_ATTRIBUTES: u32 = 0x0080;
    const FILE_SHARE_ALL: u32 = 0x0001 | 0x0002 | 0x0004;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_STANDARD_INFO: u32 = 1;
    const FILE_ID_INFO: u32 = 18;
    const FILE_ID_EXTD_DIRECTORY_INFO: u32 = 19;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

    struct Guard(RawHandle);
    impl Drop for Guard {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                // SAFETY: 句柄由 CreateFileW 成功打开且仅在此处关闭一次。
                unsafe { _ = CloseHandle(self.0) };
            }
        }
    }

    let wide = to_wide_long(dir);
    // SAFETY: wide 以 0u16 结尾，只读打开目录自身（不跟随重解析点）。
    let h = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES,
            FILE_SHARE_ALL,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return None;
    }
    let _guard = Guard(h);

    #[repr(C)]
    struct FileIdInfo {
        volume_serial: u64,
        file_id: [u8; 16],
    }
    let mut id_info = FileIdInfo { volume_serial: 0, file_id: [0; 16] };
    // SAFETY: id_info 大小与 Win32 FILE_ID_INFO (24 字节) 完全一致。
    let has_vol = unsafe {
        GetFileInformationByHandleEx(
            h,
            FILE_ID_INFO,
            (&raw mut id_info).cast::<c_void>(),
            std::mem::size_of::<FileIdInfo>() as u32,
        ) != 0
    };
    let vol = if has_vol { id_info.volume_serial } else { 0 };

    // 8 字节对齐的 64 KiB 缓冲区。
    let mut buf = vec![0u64; 8192];
    let byte_len = (buf.len() * 8) as u32;
    let mut out = Vec::new();
    let mut first_call = true;

    loop {
        // SAFETY: buf 具备 8 字节对齐和 byte_len 连续可写空间。
        let ok = unsafe {
            GetFileInformationByHandleEx(h, FILE_ID_EXTD_DIRECTORY_INFO, buf.as_mut_ptr().cast::<c_void>(), byte_len)
        };
        if ok == 0 {
            return if first_call { None } else { Some(out) };
        }
        first_call = false;
        let bytes: &[u8] =
            // SAFETY: buf 长度固定为 byte_len 字节且已初始化为 0。
            unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), byte_len as usize) };
        let mut off = 0usize;
        while off + 88 <= bytes.len() {
            let next = u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]) as usize;
            let alloc = i64::from_le_bytes([
                bytes[off + 48],
                bytes[off + 49],
                bytes[off + 50],
                bytes[off + 51],
                bytes[off + 52],
                bytes[off + 53],
                bytes[off + 54],
                bytes[off + 55],
            ]);
            let attr = u32::from_le_bytes([bytes[off + 56], bytes[off + 57], bytes[off + 58], bytes[off + 59]]);
            let name_len =
                u32::from_le_bytes([bytes[off + 60], bytes[off + 61], bytes[off + 62], bytes[off + 63]]) as usize;
            if attr & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) == 0
                && off + 88 + name_len <= bytes.len()
            {
                let mut lo_bytes = [0u8; 8];
                let mut hi_bytes = [0u8; 8];
                lo_bytes.copy_from_slice(&bytes[off + 72..off + 80]);
                hi_bytes.copy_from_slice(&bytes[off + 80..off + 88]);
                let lo = u64::from_le_bytes(lo_bytes);
                let hi = u64::from_le_bytes(hi_bytes);
                let folded_id = (vol ^ hi.rotate_left(17), lo ^ hi);
                let alloc_u64 = u64::try_from(alloc).unwrap_or(0);

                let multi = if check_nlink {
                    let u16_count = name_len / 2;
                    let mut name_u16 = Vec::with_capacity(u16_count);
                    for &chunk in bytes[off + 88..off + 88 + u16_count * 2].as_chunks::<2>().0 {
                        name_u16.push(u16::from_le_bytes(chunk));
                    }
                    use std::os::windows::ffi::OsStringExt;
                    let file_path = dir.join(OsString::from_wide(&name_u16));
                    let fw = to_wide_long(&file_path);
                    // SAFETY: 只读查询 FILE_READ_ATTRIBUTES，不读取文件内容、不阻塞。
                    let fh = unsafe {
                        CreateFileW(
                            fw.as_ptr(),
                            FILE_READ_ATTRIBUTES,
                            FILE_SHARE_ALL,
                            std::ptr::null(),
                            OPEN_EXISTING,
                            FILE_FLAG_OPEN_REPARSE_POINT,
                            std::ptr::null_mut(),
                        )
                    };
                    if fh != INVALID_HANDLE_VALUE {
                        let _fg = Guard(fh);
                        #[repr(C)]
                        struct FileStandardInfo {
                            allocation_size: i64,
                            end_of_file: i64,
                            number_of_links: u32,
                            delete_pending: u8,
                            directory: u8,
                            _pad: [u8; 2],
                        }
                        let mut std_info = FileStandardInfo {
                            allocation_size: 0,
                            end_of_file: 0,
                            number_of_links: 1,
                            delete_pending: 0,
                            directory: 0,
                            _pad: [0; 2],
                        };
                        // SAFETY: std_info 与 Win32 FILE_STANDARD_INFO (24 字节) 布局完全一致。
                        let got = unsafe {
                            GetFileInformationByHandleEx(
                                fh,
                                FILE_STANDARD_INFO,
                                (&raw mut std_info).cast::<c_void>(),
                                std::mem::size_of::<FileStandardInfo>() as u32,
                            ) != 0
                        };
                        got && std_info.number_of_links > 1
                    } else {
                        false
                    }
                } else {
                    true
                };
                out.push((alloc_u64, folded_id, multi));
            }
            if next == 0 {
                break;
            }
            off = off.saturating_add(next);
        }
    }
}

#[cfg(all(windows, test))]
fn win_enum_fixed_drives_fallback() -> Vec<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLogicalDriveStringsW(len: u32, buf: *mut u16) -> u32;
        fn GetDriveTypeW(root: *const u16) -> u32;
    }
    const DRIVE_FIXED: u32 = 3;
    let mut buf = vec![0u16; 256];
    // SAFETY: buf 具备 256 个 u16 可写空间。
    let n = unsafe { GetLogicalDriveStringsW(buf.len() as u32, buf.as_mut_ptr()) } as usize;
    if n == 0 || n >= buf.len() {
        return vec![PathBuf::from(r"C:\")];
    }
    let mut out = Vec::new();
    for seg in buf[..n].split(|c| *c == 0).filter(|s| !s.is_empty()) {
        let mut nul = seg.to_vec();
        nul.push(0);
        // SAFETY: nul 以 0u16 结尾。
        if unsafe { GetDriveTypeW(nul.as_ptr()) } == DRIVE_FIXED {
            out.push(PathBuf::from(OsString::from_wide(seg)));
        }
    }
    out
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn visits_everything_once_and_honours_limits() {
        let dir = sys::temp_dir("walk");
        for i in 0..40 {
            fs::create_dir_all(dir.join(format!("a{i}/b/c"))).unwrap();
            fs::create_dir_all(dir.join(format!("a{i}/skipme/deep"))).unwrap();
        }
        std::os::unix::fs::symlink(&dir, dir.join("loop")).unwrap();
        let skip = |_: &Path, n: &OsStr| n == "skipme";
        assert_eq!(walk(vec![(dir.clone(), u16::MAX)], |_, _| Next::All, skip).dirs, 1 + 40 * 3);
        assert_eq!(walk(vec![(dir.clone(), u16::MAX)], |_, _| Next::But(&["b", "a7"]), skip).dirs, 1 + 39);
        assert_eq!(walk(vec![(dir.clone(), 1)], |_, _| Next::All, skip).dirs, 1 + 40);
        fs::write(dir.join("f1"), vec![1u8; 100_000]).unwrap();
        fs::hard_link(dir.join("f1"), dir.join("a0/f2")).unwrap();
        // 目录占多少因文件系统而异，先减掉。
        let before = {
            let dirs = AtomicU64::new(0);
            let own = |d: &Path| fs::metadata(d).map_or(0, |m| sys::disk_usage(&m).0);
            walk(
                vec![(dir.clone(), u16::MAX)],
                |d, _| {
                    dirs.fetch_add(own(d), Ordering::Relaxed);
                    Next::All
                },
                |_, _| false,
            );
            dirs.into_inner()
        };
        let bytes = size(&dir) - before;
        assert!((100_000..150_000).contains(&bytes), "硬链接只应计一次，实际 {bytes}");
        fs::remove_dir_all(dir).unwrap();
    }
}

#[cfg(all(test, windows))]
mod win_tests {
    use super::*;
    use std::process::Command;

    fn make_junction(link: &Path, target: &Path) {
        let status = Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .status()
            .expect("mklink /J 执行失败");
        assert!(status.success(), "创建测试目录联接失败：{} -> {}", link.display(), target.display());
    }

    #[test]
    fn windows_walk_never_loops_on_junctions_and_deduplicates_hardlinks() {
        let dir = sys::real_path(&sys::temp_dir("win-walk"));
        for i in 0..20 {
            fs::create_dir_all(dir.join(format!("a{i}/b/c"))).unwrap();
            fs::create_dir_all(dir.join(format!("a{i}/SKIPME/deep"))).unwrap();
        }
        // 自指目录联接（模拟 Application Data -> Application Data 死循环）：绝不能跟随递归。
        make_junction(&dir.join("loop-junction"), &dir);
        let skip = |_: &Path, n: &OsStr| n.eq_ignore_ascii_case("skipme");
        let saw_link = AtomicU64::new(0);
        let stats = walk(
            vec![(dir.clone(), u16::MAX)],
            |_, entries| {
                if entries.iter().any(|e| e.name == "loop-junction" && e.kind == Kind::Link) {
                    saw_link.fetch_add(1, Ordering::Relaxed);
                }
                Next::All
            },
            skip,
        );
        assert_eq!(stats.dirs, 1 + 20 * 3);
        assert_eq!(saw_link.into_inner(), 1, "目录联接应当被标记为 Kind::Link 且不递归进入");

        // Next::But 在 Windows 上大小写不敏感
        assert_eq!(walk(vec![(dir.clone(), u16::MAX)], |_, _| Next::But(&["B", "A7"]), skip).dirs, 1 + 19);
        assert_eq!(walk(vec![(dir.clone(), 1)], |_, _| Next::All, skip).dirs, 1 + 20);

        // NTFS 硬链接只计一次空间，且外部目录联接指向的大文件不计入当前目录体积
        let outside = sys::real_path(&sys::temp_dir("win-walk-ext"));
        fs::write(outside.join("big.bin"), vec![7u8; 500_000]).unwrap();
        make_junction(&dir.join("ext-junc"), &outside);

        fs::write(dir.join("f1.bin"), vec![1u8; 100_000]).unwrap();
        fs::hard_link(dir.join("f1.bin"), dir.join("a0/f2.bin")).unwrap();
        let bytes = size(&dir);
        assert!((100_000..150_000).contains(&bytes), "硬链接只应计一次且不跟随外部联接，实际 {bytes}");

        // walk::files 区分独占文件（None）与多硬链接文件（Some(id)）
        fs::write(dir.join("solo.bin"), vec![2u8; 16_384]).unwrap();
        let solo_none = AtomicU64::new(0);
        let linked_some = AtomicU64::new(0);
        files(&dir, |_, list| {
            for (b, id) in list {
                if b >= 90_000 {
                    assert!(id.is_some(), "多硬链接文件必须携带唯一 FileId");
                    linked_some.fetch_add(1, Ordering::Relaxed);
                } else if (16_000..32_000).contains(&b) {
                    assert!(id.is_none(), "单链接独占文件应为 None 以计入独占体积");
                    solo_none.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        assert_eq!(linked_some.into_inner(), 2);
        assert_eq!(solo_none.into_inner(), 1);

        let _ = Command::new("cmd.exe").args(["/d", "/c", "rmdir"]).arg(dir.join("loop-junction")).status();
        let _ = Command::new("cmd.exe").args(["/d", "/c", "rmdir"]).arg(dir.join("ext-junc")).status();
        fs::remove_dir_all(dir).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[test]
    fn windows_skip_list_and_fixed_drive_roots_work_case_insensitively() {
        for skipped in [
            (r"C:\", "$Recycle.Bin"),
            (r"c:\", "$recycle.bin"),
            (r"D:\", "System Volume Information"),
            (r"C:\", "Recovery"),
            (r"C:\", "recovery"),
            (r"C:\", "PerfLogs"),
            (r"C:\", "Config.Msi"),
            (r"C:\", "Documents and Settings"),
            (r"D:\", ".pnpm-store"),
            (r"D:\proj", "NODE_MODULES"),
            (r"D:\proj", ".GIT"),
            (r"C:\Windows", "WinSxS"),
            (r"c:\windows", "winsxs"),
            (r"C:\Windows", "Installer"),
            (r"C:\Windows", "SoftwareDistribution"),
            (r"C:\Windows", "servicing"),
            (r"C:\Windows", "Temp"),
            (r"C:\Users\Alice\AppData\Local", "Temp"),
            (r"c:\users\alice\appdata\local", "temp"),
            (r"C:\Users\Alice\AppData\Local", "Packages"),
        ] {
            assert!(win_should_skip(Path::new(skipped.0), OsStr::new(skipped.1)), "应当跳过 {:?}", skipped);
        }

        for kept in [
            (r"C:\Users\Alice\AppData\Local", "Programs"),
            (r"C:\Users\Alice\AppData\Local", "Python"),
            (r"C:\Users\Alice\AppData\Roaming", "uv"),
            (r"C:\Program Files", "nodejs"),
            (r"D:\work", "my-app"),
        ] {
            assert!(!win_should_skip(Path::new(kept.0), OsStr::new(kept.1)), "不应跳过 {:?}", kept);
        }

        let roots = win_fixed_roots(&HashSet::new());
        assert!(!roots.is_empty(), "应至少发现一个本地固定磁盘");
        let first = roots[0].clone();
        let filtered = win_fixed_roots(&HashSet::from([first.clone()]));
        assert!(!filtered.contains(&first), "foreign_mounts 中的挂载点必须被排除");
    }
}
