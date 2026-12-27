//! Windows 文件系统原语：文件标识、硬链接计数、目录联接、实际占用大小与长路径处理。

use std::{
    collections::{HashMap, HashSet},
    ffi::{OsStr, OsString, c_void},
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle, RawHandle},
    },
    path::{Component, Path, PathBuf},
    ptr::{null, null_mut},
    sync::{
        OnceLock,
        atomic::{AtomicU32, Ordering},
    },
    time::{Duration, Instant, UNIX_EPOCH},
};

const INVALID_HANDLE_VALUE: RawHandle = -1isize as RawHandle;
const INVALID_FILE_ATTRIBUTES: u32 = u32::MAX;

const FILE_TYPE_DISK: u32 = 0x0001;

const FILE_LIST_DIRECTORY: u32 = 0x0001;
const FILE_ADD_FILE: u32 = 0x0002;
const FILE_ADD_SUBDIRECTORY: u32 = 0x0004;
const FILE_READ_ATTRIBUTES: u32 = 0x0080;
const DELETE: u32 = 0x0001_0000;
const READ_CONTROL: u32 = 0x0002_0000;
const GENERIC_ALL: u32 = 0x1000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const GENERIC_READ: u32 = 0x8000_0000;

const FILE_SHARE_READ: u32 = 0x0000_0001;
const FILE_SHARE_WRITE: u32 = 0x0000_0002;
const FILE_SHARE_DELETE: u32 = 0x0000_0004;
const FILE_SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

const CREATE_NEW: u32 = 1;
const OPEN_EXISTING: u32 = 3;

const FILE_ATTRIBUTE_READONLY: u32 = 0x0000_0001;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

const MOVEFILE_REPLACE_EXISTING: u32 = 0x0000_0001;

const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x0000_0001;
const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x0000_0002;
/// 锁定 1 GiB 偏移处的 1 个字节，留出文件开头供等待方无锁读取持有者 PID。
const LOCK_SENTINEL_OFFSET: u32 = 0x4000_0000;

const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;
const FSCTL_GET_REPARSE_POINT: u32 = 0x0009_00A8;
const FSCTL_DELETE_REPARSE_POINT: u32 = 0x0009_00AC;
const MAXIMUM_REPARSE_DATA_BUFFER_SIZE: usize = 16 * 1024;
const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
const IO_REPARSE_TAG_APPEXECLINK: u32 = 0x8000_001B;

const FILE_STANDARD_INFO_CLASS: u32 = 1;
const FILE_ID_INFO_CLASS: u32 = 18;
const FILE_ID_EXTD_DIR_INFO_CLASS: u32 = 19;

const ERROR_NOT_SAME_DEVICE: u32 = 17;
const ERROR_SHARING_VIOLATION: u32 = 32;
const ERROR_LOCK_VIOLATION: u32 = 33;
const ERROR_ALREADY_EXISTS: u32 = 183;
const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;
const ERROR_NOT_A_REPARSE_POINT: i32 = 4390;
const ERROR_REPARSE_TAG_MISMATCH: i32 = 4394;

const TOKEN_QUERY: u32 = 0x0008;
const TOKEN_USER_CLASS: u32 = 1;
const TOKEN_OWNER_CLASS: u32 = 4;
const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
const ACL_REVISION: u32 = 2;
const ACL_SIZE_INFORMATION_CLASS: u32 = 2;
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const OBJECT_INHERIT_ACE: u32 = 0x01;
const CONTAINER_INHERIT_ACE: u32 = 0x02;
const SE_DACL_PROTECTED: u16 = 0x1000;
const SE_FILE_OBJECT: u32 = 1;
const OWNER_SECURITY_INFORMATION: u32 = 0x0000_0001;
const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;

const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

const MAX_READ_FILE_BYTES: u64 = 64 << 20;
const LONG_PATH_THRESHOLD: usize = 248;
const LOCK_WAIT_LIMIT: Duration = Duration::from_secs(10);

#[repr(C)]
struct SecurityAttributes {
    length: u32,
    descriptor: *mut c_void,
    inherit_handle: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FileTime {
    low: u32,
    high: u32,
}

impl FileTime {
    fn as_u64(self) -> u64 {
        ((self.high as u64) << 32) | (self.low as u64)
    }
}

#[repr(C)]
#[derive(Default)]
struct ByHandleFileInformation {
    file_attributes: u32,
    creation_time: FileTime,
    last_access_time: FileTime,
    last_write_time: FileTime,
    volume_serial_number: u32,
    file_size_high: u32,
    file_size_low: u32,
    number_of_links: u32,
    file_index_high: u32,
    file_index_low: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FileStandardInfo {
    allocation_size: i64,
    end_of_file: i64,
    number_of_links: u32,
    delete_pending: u8,
    directory: u8,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FileIdInfo {
    volume_serial_number: u64,
    file_id: [u8; 16],
}

#[repr(C)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    event: RawHandle,
}

#[repr(C)]
struct TokenUser {
    sid: *mut c_void,
    attributes: u32,
}

#[repr(C)]
struct TokenOwner {
    owner: *mut c_void,
}

#[repr(C)]
#[derive(Default)]
struct AclSizeInformation {
    ace_count: u32,
    acl_bytes_in_use: u32,
    acl_bytes_free: u32,
}

#[repr(C)]
struct AceHeader {
    ace_type: u8,
    ace_flags: u8,
    ace_size: u16,
}

#[repr(C)]
struct AccessAllowedAce {
    header: AceHeader,
    mask: u32,
    sid_start: u32,
}

#[repr(C)]
struct ProcessEntry32W {
    size: u32,
    usage: u32,
    process_id: u32,
    default_heap_id: usize,
    module_id: u32,
    threads: u32,
    parent_process_id: u32,
    pri_class_base: i32,
    flags: u32,
    exe_file: [u16; 260],
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CloseHandle(handle: RawHandle) -> i32;
    fn GetLastError() -> u32;
    fn LocalFree(mem: *mut c_void) -> *mut c_void;
    fn GetCurrentProcess() -> RawHandle;
    fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        sa: *const c_void,
        disposition: u32,
        flags: u32,
        template: RawHandle,
    ) -> RawHandle;
    fn GetFileType(file: RawHandle) -> u32;
    fn GetFileAttributesW(name: *const u16) -> u32;
    fn SetFileAttributesW(name: *const u16, attrs: u32) -> i32;
    fn CreateDirectoryW(path: *const u16, sa: *const c_void) -> i32;
    fn RemoveDirectoryW(path: *const u16) -> i32;
    fn DeleteFileW(path: *const u16) -> i32;
    fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    fn CreateHardLinkW(file_name: *const u16, existing_file_name: *const u16, sa: *mut c_void) -> i32;
    fn DeviceIoControl(
        device: RawHandle,
        code: u32,
        in_buf: *const c_void,
        in_size: u32,
        out_buf: *mut c_void,
        out_size: u32,
        returned: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
    fn GetFileInformationByHandle(file: RawHandle, info: *mut ByHandleFileInformation) -> i32;
    fn GetFileInformationByHandleEx(file: RawHandle, class: u32, buf: *mut c_void, size: u32) -> i32;
    fn LockFileEx(file: RawHandle, flags: u32, reserved: u32, low: u32, high: u32, overlapped: *mut Overlapped) -> i32;
    fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> RawHandle;
    fn Process32FirstW(snapshot: RawHandle, entry: *mut c_void) -> i32;
    fn Process32NextW(snapshot: RawHandle, entry: *mut c_void) -> i32;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> RawHandle;
    fn GetProcessTimes(
        process: RawHandle,
        creation: *mut FileTime,
        exit: *mut FileTime,
        kernel: *mut FileTime,
        user: *mut FileTime,
    ) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(process: RawHandle, access: u32, token: *mut RawHandle) -> i32;
    fn GetTokenInformation(token: RawHandle, class: u32, info: *mut c_void, len: u32, ret_len: *mut u32) -> i32;
    fn IsValidSid(sid: *mut c_void) -> i32;
    fn GetLengthSid(sid: *mut c_void) -> u32;
    fn EqualSid(sid1: *mut c_void, sid2: *mut c_void) -> i32;
    fn InitializeSecurityDescriptor(sd: *mut c_void, revision: u32) -> i32;
    fn SetSecurityDescriptorControl(sd: *mut c_void, bits_of_interest: u16, bits_to_set: u16) -> i32;
    fn GetSecurityDescriptorControl(sd: *mut c_void, control: *mut u16, revision: *mut u32) -> i32;
    fn SetSecurityDescriptorDacl(sd: *mut c_void, present: i32, dacl: *const c_void, defaulted: i32) -> i32;
    fn InitializeAcl(acl: *mut c_void, len: u32, revision: u32) -> i32;
    fn AddAccessAllowedAceEx(acl: *mut c_void, rev: u32, flags: u32, mask: u32, sid: *mut c_void) -> i32;
    fn GetAclInformation(acl: *const c_void, info: *mut c_void, len: u32, class: u32) -> i32;
    fn GetAce(acl: *const c_void, index: u32, ace: *mut *mut c_void) -> i32;
    fn GetSecurityInfo(
        handle: RawHandle,
        obj_type: u32,
        info: u32,
        owner: *mut *mut c_void,
        group: *mut *mut c_void,
        dacl: *mut *mut c_void,
        sacl: *mut *mut c_void,
        sd: *mut *mut c_void,
    ) -> u32;
}

struct Handle(RawHandle);

impl Handle {
    fn open(path: &Path, access: u32, share: u32, disposition: u32, flags: u32) -> io::Result<Self> {
        let wide = to_wide(path);
        // SAFETY: `wide` 以 NUL 结尾且在调用期间存活；返回的句柄经校验后交由 RAII 托管。
        let raw = unsafe { CreateFileW(wide.as_ptr(), access, share, null(), disposition, flags, null_mut()) };
        if raw.is_null() || raw == INVALID_HANDLE_VALUE { Err(io::Error::last_os_error()) } else { Ok(Self(raw)) }
    }

    fn into_raw(self) -> RawHandle {
        let raw = self.0;
        std::mem::forget(self);
        raw
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: `self.0` 为独占持有的有效内核句柄。
            unsafe { _ = CloseHandle(self.0) };
        }
    }
}

struct LocalAllocGuard(*mut c_void);

impl Drop for LocalAllocGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` 由 `GetSecurityInfo` 通过 `LocalAlloc` 分配。
            unsafe { _ = LocalFree(self.0) };
        }
    }
}

fn to_wide(path: &Path) -> Vec<u16> {
    long_path(path).as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

fn file_attrs(path: &Path) -> Option<u32> {
    let wide = to_wide(path);
    // SAFETY: `wide` 以 NUL 结尾且在调用期间有效。
    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    (attrs != INVALID_FILE_ATTRIBUTES).then_some(attrs)
}

/// 修改时间，单位秒。
pub fn mtime(path: &Path) -> Option<i64> {
    let modified = fs::metadata(long_path(path)).ok()?.modified().ok()?;
    Some(modified.duration_since(UNIX_EPOCH).ok()?.as_secs() as i64)
}

/// 读别人写的小文件：打开句柄后立刻校验 `GetFileType == FILE_TYPE_DISK`，拦截命名管道和字符设备，上限 64MB。
pub fn read_file(path: &Path) -> Option<Vec<u8>> {
    let handle = Handle::open(path, GENERIC_READ, FILE_SHARE_ALL, OPEN_EXISTING, SECURITY_SQOS_PRESENT).ok()?;
    // SAFETY: `handle.0` 是已打开的有效句柄；非磁盘文件立即返回并在 Drop 中关闭，绝不调用 ReadFile 阻塞。
    if unsafe { GetFileType(handle.0) } != FILE_TYPE_DISK {
        return None;
    }
    let mut info = ByHandleFileInformation::default();
    // SAFETY: `info` 可写且大小固定，`handle.0` 有效。
    if unsafe { GetFileInformationByHandle(handle.0, &mut info) } == 0 {
        return None;
    }
    if (info.file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0 {
        return None;
    }
    let size = ((info.file_size_high as u64) << 32) | (info.file_size_low as u64);
    if size > MAX_READ_FILE_BYTES {
        return None;
    }
    // SAFETY: 转移独占句柄所有权给 `fs::File`，原 `Handle` 已 `forget` 不会二次关闭。
    let file = unsafe { fs::File::from_raw_handle(handle.into_raw()) };
    let mut buf = Vec::with_capacity(size as usize);
    let read = file.take(MAX_READ_FILE_BYTES + 1).read_to_end(&mut buf).ok()? as u64;
    (read <= MAX_READ_FILE_BYTES).then_some(buf)
}

/// 同上，不是 UTF-8 的不要，开头的 BOM 去掉。
pub fn read_text(path: &Path) -> Option<String> {
    let text = String::from_utf8(read_file(path)?).ok()?;
    Some(text.strip_prefix('\u{feff}').map(str::to_owned).unwrap_or(text))
}

/// 去掉 `fs::canonicalize` 在 Windows 上附加的 `\\?\` 前缀，保持与环境变量及注册表中的常规路径一致。
pub fn strip_verbatim(path: PathBuf) -> PathBuf {
    let Some(text) = path.to_str() else { return path };
    if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(plain) = text.strip_prefix(r"\\?\") {
        if plain.to_ascii_lowercase().starts_with("volume{") { path } else { PathBuf::from(plain) }
    } else {
        path
    }
}

/// 解开路径里的符号链接与目录联接；还不存在的部分原样保留。
pub fn real_path(path: &Path) -> PathBuf {
    let base = path.ancestors().find_map(|dir| {
        if dir.as_os_str().is_empty() {
            return None;
        }
        let canon = strip_verbatim(fs::canonicalize(long_path(dir)).ok()?);
        Some((canon, path.strip_prefix(dir).ok()?))
    });
    base.map_or_else(
        || strip_verbatim(path.to_owned()),
        |(real, rest)| real.components().chain(rest.components()).collect(),
    )
}

/// 别人写在文件里的一个位置，已解开链接；相对路径、带 `..` 或设备路径一律拒绝。
pub fn noted_path(text: &str) -> Option<PathBuf> {
    let trimmed = text.trim();
    let path = Path::new(trimmed);
    let whole = path.is_absolute() && !path.components().any(|part| part == Component::ParentDir);
    let device = trimmed.starts_with(r"\\.\")
        || trimmed.starts_with(r"\\?\")
        || trimmed.starts_with("/proc")
        || trimmed.starts_with("/dev");
    (whole && !device).then(|| real_path(path))
}

/// 绝对路径 >= 248 字符或含尾空格/尾点号时自动转为 `\\?\C:\...` 或 `\\?\UNC\server\share\...`，已是扩展前缀的保持幂等。
pub fn long_path(path: &Path) -> PathBuf {
    let raw: Vec<u16> = path.as_os_str().encode_wide().collect();
    let bs = b'\\' as u16;
    if raw.starts_with(&[bs, bs, b'?' as u16, bs]) || raw.starts_with(&[bs, bs, b'.' as u16, bs]) {
        return path.to_owned();
    }
    if !path.is_absolute() {
        return path.to_owned();
    }
    let is_sep = |c: u16| c == bs || c == b'/' as u16;
    let is_drive = raw.len() >= 3
        && raw[1] == b':' as u16
        && is_sep(raw[2])
        && ((raw[0] >= b'A' as u16 && raw[0] <= b'Z' as u16) || (raw[0] >= b'a' as u16 && raw[0] <= b'z' as u16));

    let (mut out, rest, root_has_trailing_sep) = if is_drive {
        (vec![bs, bs, b'?' as u16, bs, raw[0], b':' as u16, bs], &raw[3..], true)
    } else if raw.len() >= 2 && is_sep(raw[0]) && is_sep(raw[1]) {
        let mut idx = 2;
        while idx < raw.len() && is_sep(raw[idx]) {
            idx += 1;
        }
        let srv_start = idx;
        while idx < raw.len() && !is_sep(raw[idx]) {
            idx += 1;
        }
        let server = &raw[srv_start..idx];
        while idx < raw.len() && is_sep(raw[idx]) {
            idx += 1;
        }
        let share_start = idx;
        while idx < raw.len() && !is_sep(raw[idx]) {
            idx += 1;
        }
        let share = &raw[share_start..idx];
        if server.is_empty() || share.is_empty() {
            return path.to_owned();
        }
        let mut prefix = vec![bs, bs, b'?' as u16, bs, b'U' as u16, b'N' as u16, b'C' as u16, bs];
        prefix.extend_from_slice(server);
        prefix.push(bs);
        prefix.extend_from_slice(share);
        (prefix, &raw[idx..], false)
    } else {
        return path.to_owned();
    };

    let dot = b'.' as u16;
    let space = b' ' as u16;
    let mut stack: Vec<&[u16]> = Vec::new();
    let mut trailing_special = false;
    for seg in rest.split(|&c| is_sep(c)).filter(|s| !s.is_empty()) {
        if seg == [dot] {
            continue;
        } else if seg == [dot, dot] {
            stack.pop();
        } else {
            if matches!(seg.last().copied(), Some(c) if c == dot || c == space) {
                trailing_special = true;
            }
            stack.push(seg);
        }
    }

    for (i, seg) in stack.iter().enumerate() {
        if i > 0 || !root_has_trailing_sep {
            out.push(bs);
        }
        out.extend_from_slice(seg);
    }

    // `\\?\` 扩展后的总长度减去 4（或 UNC 减去 6）即为规范化后的传统路径长度。
    let plain_len = out.len().saturating_sub(if is_drive { 4 } else { 6 });
    if raw.len() < LONG_PATH_THRESHOLD && plain_len < LONG_PATH_THRESHOLD && !trailing_special {
        return path.to_owned();
    }
    PathBuf::from(OsString::from_wide(&out))
}

/// 读取重解析点原始缓冲区，返回 `(ReparseTag, 有效字节切片)`。
fn query_reparse_point(path: &Path) -> io::Result<(u32, Vec<u8>)> {
    let handle = Handle::open(
        path,
        0,
        FILE_SHARE_ALL,
        OPEN_EXISTING,
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
    )?;
    let mut aligned = vec![0u64; MAXIMUM_REPARSE_DATA_BUFFER_SIZE / 8];
    let mut returned = 0u32;
    // SAFETY: `aligned` 容量为 16384 字节且 8 字节对齐，`returned` 接收内核实际写入字节数。
    let ok = unsafe {
        DeviceIoControl(
            handle.0,
            FSCTL_GET_REPARSE_POINT,
            null(),
            0,
            aligned.as_mut_ptr().cast(),
            MAXIMUM_REPARSE_DATA_BUFFER_SIZE as u32,
            &mut returned,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let len = (returned as usize).min(MAXIMUM_REPARSE_DATA_BUFFER_SIZE);
    if len < 8 {
        return Err(io::Error::from_raw_os_error(ERROR_NOT_A_REPARSE_POINT));
    }
    // SAFETY: `aligned` 连续占 `MAXIMUM_REPARSE_DATA_BUFFER_SIZE` 字节，`len` 不越界。
    let raw = unsafe { std::slice::from_raw_parts(aligned.as_ptr().cast::<u8>(), len) };
    let tag = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
    let data_len = u16::from_le_bytes([raw[4], raw[5]]) as usize;
    let valid = len.min(8 + data_len);
    Ok((tag, raw[..valid].to_vec()))
}

/// 判断路径是否为 NTFS 目录联接（junction，`IO_REPARSE_TAG_MOUNT_POINT`）。
pub fn is_junction(path: &Path) -> bool {
    let need = FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT;
    if file_attrs(path).is_none_or(|a| (a & need) != need) {
        return false;
    }
    query_reparse_point(path).is_ok_and(|(tag, _)| tag == IO_REPARSE_TAG_MOUNT_POINT)
}

/// 读取目录联接指向的目标路径（剥除内核 `\??\` 前缀）。
pub fn read_junction(path: &Path) -> io::Result<PathBuf> {
    let (tag, buf) = query_reparse_point(path)?;
    if tag != IO_REPARSE_TAG_MOUNT_POINT || buf.len() < 16 {
        return Err(io::Error::from_raw_os_error(ERROR_NOT_A_REPARSE_POINT));
    }
    let sub_off = u16::from_le_bytes([buf[8], buf[9]]) as usize;
    let sub_len = u16::from_le_bytes([buf[10], buf[11]]) as usize;
    let path_buf = &buf[16..];
    if !sub_len.is_multiple_of(2) || sub_off.saturating_add(sub_len) > path_buf.len() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "目录联接路径缓冲区损坏"));
    }
    let mut wide: Vec<u16> =
        path_buf[sub_off..sub_off + sub_len].as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).collect();
    while wide.last() == Some(&0) {
        wide.pop();
    }
    let bs = b'\\' as u16;
    let qm = b'?' as u16;
    let cleaned = if wide.len() >= 8
        && wide[..4] == [bs, qm, qm, bs]
        && wide[4].to_ascii_upper_u16() == b'U' as u16
        && wide[5].to_ascii_upper_u16() == b'N' as u16
        && wide[6].to_ascii_upper_u16() == b'C' as u16
        && wide[7] == bs
    {
        let mut unc = vec![bs, bs];
        unc.extend_from_slice(&wide[8..]);
        unc
    } else if wide.starts_with(&[bs, qm, qm, bs]) {
        let rest = &wide[4..];
        let is_vol = rest.len() >= 7
            && rest[..7].iter().zip("VOLUME{".encode_utf16()).all(|(&a, b)| a.to_ascii_upper_u16() == b);
        if is_vol {
            let mut vol = vec![bs, bs, qm, bs];
            vol.extend_from_slice(rest);
            vol
        } else {
            rest.to_vec()
        }
    } else {
        wide
    };
    Ok(PathBuf::from(OsString::from_wide(&cleaned)))
}

trait U16AsciiExt {
    fn to_ascii_upper_u16(self) -> u16;
}

impl U16AsciiExt for u16 {
    fn to_ascii_upper_u16(self) -> u16 {
        if self >= b'a' as u16 && self <= b'z' as u16 { self - 32 } else { self }
    }
}

/// 将目标路径规范化为目录联接所需的干净 DOS/UNC 绝对路径（反斜杠分隔、无 `\\?\` 前缀、消解 `.`/`..`）。
fn resolve_for_link(target: &Path, link: &Path) -> io::Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    let abs_link = if link.is_absolute() { strip_verbatim(link.to_owned()) } else { cwd.join(link) };
    let raw = if target.is_absolute() {
        strip_verbatim(target.to_owned())
    } else {
        let by_parent = abs_link.parent().unwrap_or(&cwd).join(target);
        if file_attrs(&by_parent).is_some() {
            by_parent
        } else {
            let by_cwd = cwd.join(target);
            if file_attrs(&by_cwd).is_some() { by_cwd } else { by_parent }
        }
    };
    let mut out = PathBuf::new();
    for comp in raw.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(r"\"),
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = out.pop();
            }
            Component::Normal(part) => out.push(part),
        }
    }
    Ok(strip_verbatim(out))
}

fn build_mount_point_buffer(clean_target: &Path) -> io::Result<Vec<u8>> {
    let print_w: Vec<u16> = clean_target.as_os_str().encode_wide().collect();
    if print_w.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "目录联接目标不能为空"));
    }
    let bs = b'\\' as u16;
    let qm = b'?' as u16;
    let mut sub_w = vec![bs, qm, qm, bs];
    if print_w.starts_with(&[bs, bs]) {
        sub_w.extend_from_slice(&[b'U' as u16, b'N' as u16, b'C' as u16, bs]);
        sub_w.extend_from_slice(&print_w[2..]);
    } else {
        sub_w.extend_from_slice(&print_w);
    }
    let sub_bytes = sub_w.len() * 2;
    let print_bytes = print_w.len() * 2;
    let path_buf_bytes = sub_bytes + 2 + print_bytes + 2;
    let data_len = 8 + path_buf_bytes;
    let total_len = 8 + data_len;
    if total_len > MAXIMUM_REPARSE_DATA_BUFFER_SIZE || data_len > u16::MAX as usize {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "目录联接目标路径过长"));
    }
    let mut buf = Vec::with_capacity(total_len);
    buf.extend_from_slice(&IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
    buf.extend_from_slice(&(data_len as u16).to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes()); // SubstituteNameOffset
    buf.extend_from_slice(&(sub_bytes as u16).to_le_bytes()); // SubstituteNameLength
    buf.extend_from_slice(&((sub_bytes + 2) as u16).to_le_bytes()); // PrintNameOffset
    buf.extend_from_slice(&(print_bytes as u16).to_le_bytes()); // PrintNameLength
    for ch in sub_w {
        buf.extend_from_slice(&ch.to_le_bytes());
    }
    buf.extend_from_slice(&0u16.to_le_bytes());
    for ch in print_w {
        buf.extend_from_slice(&ch.to_le_bytes());
    }
    buf.extend_from_slice(&0u16.to_le_bytes());
    Ok(buf)
}

fn set_junction_on_dir(dir: &Path, reparse_buf: &[u8]) -> io::Result<()> {
    let handle = Handle::open(
        dir,
        GENERIC_WRITE,
        FILE_SHARE_ALL,
        OPEN_EXISTING,
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
    )?;
    let mut returned = 0u32;
    // SAFETY: `reparse_buf` 按 `REPARSE_DATA_BUFFER` 精确编码，长度不超上限。
    let ok = unsafe {
        DeviceIoControl(
            handle.0,
            FSCTL_SET_REPARSE_POINT,
            reparse_buf.as_ptr().cast(),
            reparse_buf.len() as u32,
            null_mut(),
            0,
            &mut returned,
            null_mut(),
        )
    };
    if ok != 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(ERROR_REPARSE_TAG_MISMATCH)
        && let Ok((old_tag, _)) = query_reparse_point(dir)
    {
        let mut del_hdr = [0u8; 8];
        del_hdr[..4].copy_from_slice(&old_tag.to_le_bytes());
        // SAFETY: 传入 8 字节 `REPARSE_GUID_DATA_BUFFER` 头部先卸掉旧标签再写入目录联接标签。
        let cleared = unsafe {
            DeviceIoControl(
                handle.0,
                FSCTL_DELETE_REPARSE_POINT,
                del_hdr.as_ptr().cast(),
                del_hdr.len() as u32,
                null_mut(),
                0,
                &mut returned,
                null_mut(),
            )
        };
        if cleared != 0 {
            // SAFETY: 同上，此时旧标签已清除。
            let retry = unsafe {
                DeviceIoControl(
                    handle.0,
                    FSCTL_SET_REPARSE_POINT,
                    reparse_buf.as_ptr().cast(),
                    reparse_buf.len() as u32,
                    null_mut(),
                    0,
                    &mut returned,
                    null_mut(),
                )
            };
            if retry != 0 {
                return Ok(());
            }
            return Err(io::Error::last_os_error());
        }
    }
    Err(err)
}

/// 创建或原子替换目录联接（用于 `JAVA_HOME` 等，无需管理员权限）。
pub fn create_junction(target: &Path, link: &Path) -> io::Result<()> {
    let clean_target = resolve_for_link(target, link)?;
    let reparse_buf = build_mount_point_buffer(&clean_target)?;

    if let Some(attrs) = file_attrs(link) {
        let is_reparse_dir = (attrs & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT))
            == (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT);
        if !is_reparse_dir {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "目标位置已存在普通文件或非联接目录"));
        }
        return set_junction_on_dir(link, &reparse_buf);
    }

    if let Some(parent) = link.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(long_path(parent))?;
    }
    // 先在隐藏的同目录临时目录上写好重解析点，再原子改名到位，避免中途暴露空目录。
    let tmp = sibling(link, "jnc");
    let _ = remove_tree(&tmp);
    fs::create_dir(long_path(&tmp))?;
    if let Err(e) = set_junction_on_dir(&tmp, &reparse_buf) {
        let _ = remove_dir_raw(&tmp);
        return Err(e);
    }
    let tmp_w = to_wide(&tmp);
    let link_w = to_wide(link);
    // SAFETY: 两个宽字符串均以 NUL 结尾。
    if unsafe { MoveFileExW(tmp_w.as_ptr(), link_w.as_ptr(), 0) } != 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    let _ = remove_dir_raw(&tmp);
    // 并发创建重解析目录时退回原地切换重解析数据。
    if let Some(attrs) = file_attrs(link)
        && (attrs & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT))
            == (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
    {
        return set_junction_on_dir(link, &reparse_buf);
    }
    Err(err)
}

/// 解析 `IO_REPARSE_TAG_APPEXECLINK (0x8000001B)` 应用执行别名，返回 `(AppUserModelId, 真实目标路径)`。
///
/// `%LocalAppData%\Microsoft\WindowsApps` 下无论未安装的商店占位程序（`!PythonRedirector`）还是真装好的商店 Python、`winget.exe`
/// 在磁盘上都是 0 字节 `0x8000001B` 重解析点，必须靠 `FSCTL_GET_REPARSE_POINT` 区分。
pub fn app_exec_link_target(path: &Path) -> Option<(String, PathBuf)> {
    let attrs = file_attrs(path)?;
    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) == 0 {
        return None;
    }
    let (tag, buf) = query_reparse_point(path).ok()?;
    if tag != IO_REPARSE_TAG_APPEXECLINK || buf.len() < 12 {
        return None;
    }
    let version = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
    if version != 3 {
        return None;
    }
    let payload = &buf[12..];
    let wide: Vec<u16> = payload.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).collect();
    // Version 3 顺序存放 4 个以 NUL 结尾的 UTF-16LE 字符串：[0] 包家族名、[1] AppUserModelId、[2] 目标 exe、[3] 标志。
    let mut fields = Vec::with_capacity(4);
    let mut start = 0;
    for (idx, &ch) in wide.iter().enumerate() {
        if ch == 0 {
            fields.push(&wide[start..idx]);
            start = idx + 1;
            if fields.len() == 4 {
                break;
            }
        }
    }
    if fields.len() < 3 || fields[1].is_empty() || fields[2].is_empty() {
        return None;
    }
    let aumid = String::from_utf16(fields[1]).ok()?;
    let target = strip_verbatim(PathBuf::from(OsString::from_wide(fields[2])));
    Some((aumid, target))
}

/// 将 128 位 `FILE_ID_128` 折叠为 64 位标识：NTFS 高 64 位为 0 时直接保留低 64 位，ReFS 混合高低 64 位防碰撞。
fn fold_file_id_128(id: [u8; 16]) -> u64 {
    let lo = u64::from_le_bytes([id[0], id[1], id[2], id[3], id[4], id[5], id[6], id[7]]);
    let hi = u64::from_le_bytes([id[8], id[9], id[10], id[11], id[12], id[13], id[14], id[15]]);
    if hi == 0 { lo } else { lo ^ hi.rotate_left(29).wrapping_mul(0x9E37_79B9_7F4A_7C15) }
}

fn handle_file_id(handle: &Handle) -> Option<(u64, u64)> {
    let mut id_info = FileIdInfo::default();
    // SAFETY: `id_info` 布局与 `FILE_ID_INFO` 一致（24 字节）。
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle.0,
            FILE_ID_INFO_CLASS,
            (&raw mut id_info).cast(),
            size_of::<FileIdInfo>() as u32,
        )
    };
    if ok != 0 {
        return Some((id_info.volume_serial_number, fold_file_id_128(id_info.file_id)));
    }
    let mut bhfi = ByHandleFileInformation::default();
    // SAFETY: 回退兼容不支持 `FileIdInfo` 的旧文件系统（如 FAT32）。
    if unsafe { GetFileInformationByHandle(handle.0, &mut bhfi) } != 0 {
        let idx = ((bhfi.file_index_high as u64) << 32) | (bhfi.file_index_low as u64);
        Some((bhfi.volume_serial_number as u64, idx))
    } else {
        None
    }
}

fn file_id_with_flags(path: &Path, extra_flags: u32) -> Option<(u64, u64)> {
    let handle = Handle::open(path, 0, FILE_SHARE_ALL, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS | extra_flags).ok()?;
    handle_file_id(&handle)
}

/// 文件的唯一身份（卷标识与折叠后的文件 ID，兼容 NTFS 64 位与 ReFS 128 位 `FILE_ID_128`），跟随链接且硬链接共享同一身份。
pub fn file_id(path: &Path) -> Option<(u64, u64)> {
    file_id_with_flags(path, 0)
}

/// 查询单个路径的真实物理分配字节数、硬链接计数与 128 位折叠文件 ID（基于 `FileStandardInfo` + `FileIdInfo`）。
pub fn file_allocation_and_id(path: &Path) -> Option<(u64, u32, (u64, u64))> {
    let handle = Handle::open(path, FILE_READ_ATTRIBUTES, FILE_SHARE_ALL, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS)
        .or_else(|_| Handle::open(path, 0, FILE_SHARE_ALL, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS))
        .ok()?;
    let mut std_info = FileStandardInfo::default();
    // SAFETY: `std_info` 与 `FILE_STANDARD_INFO` 布局一致（24 字节）。
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle.0,
            FILE_STANDARD_INFO_CLASS,
            (&raw mut std_info).cast(),
            size_of::<FileStandardInfo>() as u32,
        )
    };
    if ok == 0 {
        return None;
    }
    let id = handle_file_id(&handle)?;
    Some((std_info.allocation_size.max(0) as u64, std_info.number_of_links, id))
}

/// 基于 `FileIdExtdDirectoryInfo` 64KB 批量读取目录树的真实物理分配空间：自动对硬链接去重，跳过重解析点子目录防死循环。
pub fn dir_disk_usage(root: &Path) -> u64 {
    const BUF_U64S: usize = (64 << 10) / 8;
    const ENTRY_FIXED_SIZE: usize = 88;

    let mut total = 0u64;
    let mut seen: HashSet<(u64, u64)> = HashSet::new();
    let mut stack = vec![root.to_owned()];
    let mut buf = vec![0u64; BUF_U64S];

    while let Some(dir) = stack.pop() {
        let Ok(handle) = Handle::open(
            &dir,
            FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES,
            FILE_SHARE_ALL,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
        ) else {
            continue;
        };
        let vol = handle_file_id(&handle).map_or(0, |(v, _)| v);
        loop {
            // SAFETY: `buf` 8 字节对齐且固定 64KB，满足 `FileIdExtdDirectoryInfo` 对齐与最小长度要求。
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    handle.0,
                    FILE_ID_EXTD_DIR_INFO_CLASS,
                    buf.as_mut_ptr().cast(),
                    (BUF_U64S * 8) as u32,
                )
            };
            if ok == 0 {
                break;
            }
            // SAFETY: 读取内核刚写入的固定 64KB 缓冲区。
            let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), BUF_U64S * 8) };
            let mut offset = 0usize;
            loop {
                if offset.saturating_add(ENTRY_FIXED_SIZE) > bytes.len() {
                    break;
                }
                let entry = &bytes[offset..];
                let next = u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]) as usize;
                let alloc = i64::from_le_bytes([
                    entry[48], entry[49], entry[50], entry[51], entry[52], entry[53], entry[54], entry[55],
                ])
                .max(0) as u64;
                let attrs = u32::from_le_bytes([entry[56], entry[57], entry[58], entry[59]]);
                let name_len = u32::from_le_bytes([entry[60], entry[61], entry[62], entry[63]]) as usize;
                let mut raw_id = [0u8; 16];
                raw_id.copy_from_slice(&entry[72..88]);

                if name_len.is_multiple_of(2) && ENTRY_FIXED_SIZE.saturating_add(name_len) <= entry.len() {
                    let name_bytes = &entry[ENTRY_FIXED_SIZE..ENTRY_FIXED_SIZE + name_len];
                    let is_dot = name_bytes == [b'.', 0] || name_bytes == [b'.', 0, b'.', 0];
                    if !is_dot && (attrs & FILE_ATTRIBUTE_REPARSE_POINT) == 0 {
                        if (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
                            let wide: Vec<u16> =
                                name_bytes.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).collect();
                            stack.push(dir.join(OsString::from_wide(&wide)));
                        } else if seen.insert((vol, fold_file_id_128(raw_id))) {
                            total = total.saturating_add(alloc);
                        }
                    }
                }
                if next == 0 {
                    break;
                }
                offset = offset.saturating_add(next);
            }
        }
    }
    total
}

/// 实际占用的磁盘簇空间（按 4KB 常规簇对齐估算；精确硬链接去重与物理分配见 `dir_disk_usage` 与 `file_allocation_and_id`）。
pub fn disk_usage(meta: &fs::Metadata) -> (u64, Option<(u64, u64)>) {
    const CLUSTER: u64 = 4096;
    if meta.is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        (0, None)
    } else if meta.is_dir() {
        (CLUSTER, None)
    } else {
        let len = meta.len();
        let bytes = if len == 0 { 0 } else { len.div_ceil(CLUSTER) * CLUSTER };
        (bytes, None)
    }
}

/// 当前用户能否往这个目录里新建文件与子目录（纯只读句柄权限检查，不落盘探测文件）。
pub fn can_write(dir: &Path) -> bool {
    if file_attrs(dir).is_none_or(|a| (a & FILE_ATTRIBUTE_DIRECTORY) == 0) {
        return false;
    }
    Handle::open(dir, FILE_ADD_FILE | FILE_ADD_SUBDIRECTORY, FILE_SHARE_ALL, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS)
        .is_ok()
}

/// 是否为可直接执行的文件（按 `PATHEXT` 或 `.com`/`.exe`/`.bat`/`.cmd` 扩展名判断，兼容 `WindowsApps` 别名重解析点）。
pub fn is_executable(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else { return false };
    let dot_ext = format!(".{}", ext.to_ascii_lowercase());
    let in_pathext = std::env::var("PATHEXT")
        .ok()
        .is_some_and(|raw| raw.split(';').any(|item| item.trim().eq_ignore_ascii_case(&dot_ext)));
    let core = [".com", ".exe", ".bat", ".cmd"].contains(&dot_ext.as_str());
    if !core && !in_pathext {
        return false;
    }
    let long = long_path(path);
    fs::metadata(&long)
        .map(|m| m.is_file())
        .or_else(|_| fs::symlink_metadata(&long).map(|m| !m.is_dir()))
        .unwrap_or(false)
}

pub fn make_executable(_path: &Path) -> io::Result<()> {
    Ok(())
}

fn remove_dir_raw(path: &Path) -> io::Result<()> {
    let wide = to_wide(path);
    if let Some(attrs) = file_attrs(path)
        && (attrs & FILE_ATTRIBUTE_READONLY) != 0
    {
        // SAFETY: `wide` 以 NUL 结尾。
        unsafe { _ = SetFileAttributesW(wide.as_ptr(), attrs & !FILE_ATTRIBUTE_READONLY) };
    }
    // SAFETY: `wide` 以 NUL 结尾；`RemoveDirectoryW` 删除空目录或目录重解析点本身而不跟随目标。
    if unsafe { RemoveDirectoryW(wide.as_ptr()) } != 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

fn delete_file_raw(path: &Path) -> io::Result<()> {
    let wide = to_wide(path);
    if let Some(attrs) = file_attrs(path)
        && (attrs & FILE_ATTRIBUTE_READONLY) != 0
    {
        // SAFETY: `wide` 以 NUL 结尾。
        unsafe { _ = SetFileAttributesW(wide.as_ptr(), attrs & !FILE_ATTRIBUTE_READONLY) };
    }
    // SAFETY: `wide` 以 NUL 结尾。
    if unsafe { DeleteFileW(wide.as_ptr()) } != 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// 递归删除文件或目录树：剥除只读属性，优先摘除重解析点再删实体目录，绝不跟随目录联接或符号链接。
fn remove_tree(path: &Path) -> io::Result<()> {
    let Some(attrs) = file_attrs(path) else { return Ok(()) };
    remove_tree_with_attrs(path, attrs)
}

fn remove_tree_with_attrs(path: &Path, attrs: u32) -> io::Result<()> {
    let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;
    let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0;
    if is_dir && is_reparse {
        return remove_dir_raw(path);
    }
    if !is_dir {
        return delete_file_raw(path);
    }
    let mut children = Vec::new();
    for entry in fs::read_dir(long_path(path))? {
        let entry = entry?;
        let child_path = path.join(entry.file_name());
        let child_attrs = entry.metadata().map(|m| m.file_attributes()).ok().or_else(|| file_attrs(&child_path));
        if let Some(a) = child_attrs {
            children.push((child_path, a));
        }
    }
    // 先删重解析点再删普通文件与实体子目录，防止先删目标目录后过滤驱动拦截悬空联接的删除。
    children.sort_by_key(|(_, a)| (*a & FILE_ATTRIBUTE_REPARSE_POINT) == 0);
    for (child_path, child_attrs) in children {
        remove_tree_with_attrs(&child_path, child_attrs)?;
    }
    remove_dir_raw(path)
}

/// 预检源目录树中是否有文件被独占打开（`ERROR_SHARING_VIOLATION` / `ERROR_LOCK_VIOLATION`），防止跨卷搬移半路失败。
fn ensure_tree_movable(root: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(long_path(root))?;
    let attrs = meta.file_attributes();
    let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;
    let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0;
    let flags = if is_reparse {
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT
    } else if is_dir {
        FILE_FLAG_BACKUP_SEMANTICS
    } else {
        0
    };
    let access = if is_dir || is_reparse { DELETE } else { GENERIC_READ | DELETE };
    // 只读属性会导致请求 `DELETE` 返回 `ACCESS_DENIED`，但并不代表有其他进程占用；此处专门拦截共享/字节锁冲突。
    if let Err(e) = Handle::open(root, access, FILE_SHARE_ALL, OPEN_EXISTING, flags)
        && matches!(e.raw_os_error().map(|c| c as u32), Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION))
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} 正被其他进程占用，已中止移动：{e}", root.display()),
        ));
    }
    if is_dir && !is_reparse {
        for entry in fs::read_dir(long_path(root))? {
            let entry = entry?;
            ensure_tree_movable(&root.join(entry.file_name()))?;
        }
    }
    Ok(())
}

fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(long_path(from))?;
    let attrs = meta.file_attributes();
    let is_dir = (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;
    let is_reparse = (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0;
    if is_dir && is_reparse {
        if is_junction(from) {
            let target = read_junction(from)?;
            return create_junction(&target, to);
        }
        let target = fs::read_link(long_path(from))?;
        return std::os::windows::fs::symlink_dir(target, long_path(to))
            .or_else(|_| create_junction(&real_path(from), to));
    }
    if meta.file_type().is_symlink_file() {
        let target = fs::read_link(long_path(from))?;
        return std::os::windows::fs::symlink_file(target, long_path(to)).or_else(|_| {
            fs::copy(long_path(from), long_path(to))?;
            Ok(())
        });
    }
    if !is_dir {
        fs::copy(long_path(from), long_path(to))?;
        if let Ok(modified) = meta.modified()
            && let Ok(dest) = fs::File::options().write(true).open(long_path(to))
        {
            let _ = dest.set_modified(modified);
        }
        return Ok(());
    }
    fs::create_dir_all(long_path(to))?;
    for entry in fs::read_dir(long_path(from))? {
        let entry = entry?;
        let name = entry.file_name();
        copy_tree(&from.join(&name), &to.join(&name))?;
    }
    Ok(())
}

/// 跨卷完整复制后原子切换并清理源目录：先在源卷整目录改名确认零文件占用后再删除，绝不半删。
fn copy_and_swap_dir(from: &Path, to: &Path) -> io::Result<()> {
    if file_attrs(to).is_some() {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("目标目录已存在：{}", to.display())));
    }
    ensure_tree_movable(from)?;
    let tmp = sibling(to, "tmp");
    let _ = remove_tree(&tmp);
    if let Err(e) = copy_tree(from, &tmp) {
        let _ = remove_tree(&tmp);
        return Err(e);
    }
    let tmp_w = to_wide(&tmp);
    let to_w = to_wide(to);
    // SAFETY: 宽字符串均以 NUL 结尾。
    if unsafe { MoveFileExW(tmp_w.as_ptr(), to_w.as_ptr(), 0) } == 0 {
        let err = io::Error::last_os_error();
        let _ = remove_tree(&tmp);
        return Err(err);
    }
    // 在源卷同目录先把 `from` 整体改名成 `.codamend-del-*`：一旦其内部有新打开的占用句柄，内核会整笔拒绝，不会半删。
    let del = sibling(from, "del");
    let _ = remove_tree(&del);
    let from_w = to_wide(from);
    let del_w = to_wide(&del);
    // SAFETY: 宽字符串均以 NUL 结尾。
    if unsafe { MoveFileExW(from_w.as_ptr(), del_w.as_ptr(), 0) } == 0 {
        let err = io::Error::last_os_error();
        let _ = remove_tree(to);
        return Err(err);
    }
    remove_tree(&del)
}

/// 移动目录；同卷走 `MoveFileExW` 原子移动，跨卷先完整复制再切换，文件被占用时立即报错且绝不半删。
pub fn move_dir(from: &Path, to: &Path) -> io::Result<()> {
    if let Some(dir) = to.parent()
        && !dir.as_os_str().is_empty()
    {
        fs::create_dir_all(long_path(dir))?;
    }
    let from_w = to_wide(from);
    let to_w = to_wide(to);
    // SAFETY: 宽字符串均以 NUL 结尾；不传 `MOVEFILE_COPY_ALLOWED` 以识别跨卷返回 `ERROR_NOT_SAME_DEVICE`。
    if unsafe { MoveFileExW(from_w.as_ptr(), to_w.as_ptr(), 0) } != 0 {
        return Ok(());
    }
    // SAFETY: 紧接失败的 Win32 调用读取当前线程错误码。
    let code = unsafe { GetLastError() };
    if matches!(code, ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} 中有文件正被占用（错误码 {code}）", from.display()),
        ));
    }
    if code != ERROR_NOT_SAME_DEVICE {
        return Err(io::Error::from_raw_os_error(code as i32));
    }
    copy_and_swap_dir(from, to)
}

fn query_token_sid(class: u32) -> Option<Vec<u8>> {
    let mut raw_token: RawHandle = null_mut();
    // SAFETY: `GetCurrentProcess` 返回伪句柄，`raw_token` 接收新打开的令牌句柄。
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) } == 0 {
        return None;
    }
    let token = Handle(raw_token);
    let mut needed = 0u32;
    // SAFETY: 首次调用传空缓冲区查询所需字节数。
    unsafe { _ = GetTokenInformation(token.0, class, null_mut(), 0, &mut needed) };
    if needed == 0 {
        return None;
    }
    let words = (needed as usize).div_ceil(size_of::<usize>());
    let mut buf = vec![0usize; words];
    // SAFETY: `buf` 按指针宽度对齐且容量不小于 `needed`。
    if unsafe {
        GetTokenInformation(token.0, class, buf.as_mut_ptr().cast(), (words * size_of::<usize>()) as u32, &mut needed)
    } == 0
    {
        return None;
    }
    // SAFETY: `TokenUser` 与 `TokenOwner` 首字段均为指向 `buf` 内部的 `PSID`。
    let sid = unsafe {
        if class == TOKEN_OWNER_CLASS {
            (*(buf.as_ptr().cast::<TokenOwner>())).owner
        } else {
            (*(buf.as_ptr().cast::<TokenUser>())).sid
        }
    };
    // SAFETY: 校验 SID 有效后按实际长度复制字节。
    unsafe {
        if sid.is_null() || IsValidSid(sid) == 0 {
            return None;
        }
        let len = GetLengthSid(sid) as usize;
        Some(std::slice::from_raw_parts(sid.cast::<u8>(), len).to_vec())
    }
}

/// 获取并缓存当前进程令牌的用户 SID 字节（`TokenUser`）。
fn current_user_sid() -> Option<&'static [u8]> {
    static SID: OnceLock<Option<Vec<u8>>> = OnceLock::new();
    SID.get_or_init(|| query_token_sid(TOKEN_USER_CLASS)).as_deref()
}

/// 获取并缓存当前进程新建对象时的默认属主 SID（`TokenOwner`，提权管理员下常为 `BUILTIN\Administrators`）。
fn current_owner_sid() -> Option<&'static [u8]> {
    static SID: OnceLock<Option<Vec<u8>>> = OnceLock::new();
    SID.get_or_init(|| query_token_sid(TOKEN_OWNER_CLASS)).as_deref()
}

/// 持有自包含的 `SECURITY_DESCRIPTOR` 与仅授权当前用户指定访问掩码的受保护 DACL。
struct PrivateSecurity {
    sd: [u64; 8],
    acl: Vec<u32>,
    _sid: Vec<u8>,
}

impl PrivateSecurity {
    fn new(inheritable: bool) -> io::Result<Self> {
        Self::new_with_mask(inheritable, GENERIC_ALL)
    }

    fn new_with_mask(inheritable: bool, access_mask: u32) -> io::Result<Self> {
        let sid_bytes = current_user_sid().ok_or_else(|| io::Error::other("无法读取当前进程用户 SID"))?.to_vec();
        let acl_bytes = (16 + sid_bytes.len() + 15) & !3;
        let mut sec = Self { sd: [0u64; 8], acl: vec![0u32; acl_bytes / 4], _sid: sid_bytes };
        let sd_ptr = sec.sd.as_mut_ptr().cast::<c_void>();
        let acl_ptr = sec.acl.as_mut_ptr().cast::<c_void>();
        let sid_ptr = sec._sid.as_mut_ptr().cast::<c_void>();
        let ace_flags = if inheritable { OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE } else { 0 };
        // SAFETY: `sd`（64 字节 >= `SECURITY_DESCRIPTOR_MIN_LENGTH`）、`acl` 与 `_sid` 均在 `sec` 内对齐存活。
        unsafe {
            if InitializeAcl(acl_ptr, (sec.acl.len() * 4) as u32, ACL_REVISION) == 0 {
                return Err(io::Error::last_os_error());
            }
            if AddAccessAllowedAceEx(acl_ptr, ACL_REVISION, ace_flags, access_mask, sid_ptr) == 0 {
                return Err(io::Error::last_os_error());
            }
            if InitializeSecurityDescriptor(sd_ptr, SECURITY_DESCRIPTOR_REVISION) == 0 {
                return Err(io::Error::last_os_error());
            }
            if SetSecurityDescriptorDacl(sd_ptr, 1, acl_ptr, 0) == 0 {
                return Err(io::Error::last_os_error());
            }
            if SetSecurityDescriptorControl(sd_ptr, SE_DACL_PROTECTED, SE_DACL_PROTECTED) == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(sec)
    }

    fn attrs(&mut self) -> SecurityAttributes {
        SecurityAttributes {
            length: size_of::<SecurityAttributes>() as u32,
            descriptor: self.sd.as_mut_ptr().cast(),
            inherit_handle: 0,
        }
    }
}

/// 读取现有文件的 DACL 构造新文件的创建期安全描述符，用于在 `write_file` 原子替换中完整保留原文件访问控制。
struct ExistingDacl {
    sd: [u64; 8],
    _alloc: LocalAllocGuard,
}

impl ExistingDacl {
    fn from_path(path: &Path) -> Option<Self> {
        let handle = Handle::open(path, READ_CONTROL, FILE_SHARE_ALL, OPEN_EXISTING, 0).ok()?;
        let mut dacl: *mut c_void = null_mut();
        let mut raw_sd: *mut c_void = null_mut();
        // SAFETY: `handle.0` 具备 `READ_CONTROL` 权限，成功时 `raw_sd` 由 `LocalAllocGuard` 负责释放。
        let status = unsafe {
            GetSecurityInfo(
                handle.0,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut raw_sd,
            )
        };
        if status != 0 || raw_sd.is_null() {
            return None;
        }
        let guard = LocalAllocGuard(raw_sd);
        let mut control = 0u16;
        let mut rev = 0u32;
        // SAFETY: `raw_sd` 是内核刚返回的有效安全描述符。
        if unsafe { GetSecurityDescriptorControl(raw_sd, &mut control, &mut rev) } == 0 {
            return None;
        }
        let mut out = Self { sd: [0u64; 8], _alloc: guard };
        let sd_ptr = out.sd.as_mut_ptr().cast::<c_void>();
        // SAFETY: `dacl` 指向 `_alloc` 托管内存内部，生命周期与 `out` 绑定。
        unsafe {
            if InitializeSecurityDescriptor(sd_ptr, SECURITY_DESCRIPTOR_REVISION) == 0 {
                return None;
            }
            if SetSecurityDescriptorDacl(sd_ptr, 1, dacl, 0) == 0 {
                return None;
            }
            if (control & SE_DACL_PROTECTED) != 0
                && SetSecurityDescriptorControl(sd_ptr, SE_DACL_PROTECTED, SE_DACL_PROTECTED) == 0
            {
                return None;
            }
        }
        Some(out)
    }

    fn attrs(&mut self) -> SecurityAttributes {
        SecurityAttributes {
            length: size_of::<SecurityAttributes>() as u32,
            descriptor: self.sd.as_mut_ptr().cast(),
            inherit_handle: 0,
        }
    }
}

fn write_private_bytes(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if file_attrs(path).is_some() {
        let _ = delete_file_raw(path);
    }
    let mut sec = PrivateSecurity::new(false)?;
    let sa = sec.attrs();
    let wide = to_wide(path);
    // SAFETY: `CREATE_NEW` + 显式受保护 DACL 在文件诞生瞬间即锁定为仅当前用户 SID `GENERIC_ALL`。
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_WRITE,
            0,
            (&raw const sa).cast(),
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    };
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: 独占接管新建的有效文件句柄。
    let mut file = unsafe { fs::File::from_raw_handle(raw) };
    if let Err(e) = file.write_all(bytes) {
        drop(file);
        let _ = delete_file_raw(path);
        return Err(e);
    }
    Ok(())
}

/// 写一个仅当前用户自己可读的文件（建出那一刻即通过 `SECURITY_ATTRIBUTES` 收紧 DACL，绝不先裸建后改权限）。
pub fn write_private(path: &Path, text: &str) -> io::Result<()> {
    write_private_bytes(path, text.as_bytes())
}

/// 沿符号链接与目录联接追随最终目标文件路径（包括悬空符号链接），避免覆盖链接本身。
fn resolve_link_target_file(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(long_path(path)) {
        return strip_verbatim(canon);
    }
    let mut cur = path.to_owned();
    for _ in 0..32 {
        let Ok(next) = fs::read_link(long_path(&cur)) else { break };
        cur = if next.is_absolute() {
            strip_verbatim(next)
        } else {
            cur.parent().unwrap_or_else(|| Path::new(".")).join(next)
        };
        if let Ok(canon) = fs::canonicalize(long_path(&cur)) {
            return strip_verbatim(canon);
        }
    }
    real_path(&cur)
}

/// 原子写入文本文件：追随最终链接目标，在同目录写 `.codamend-*` 临时文件后 `MoveFileExW(MOVEFILE_REPLACE_EXISTING)` 原子替换。
pub fn write_file(path: &Path, text: &str) -> io::Result<()> {
    let real = resolve_link_target_file(path);
    if let Some(attrs) = file_attrs(&real) {
        if (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "目标是目录，无法作为文本文件写入"));
        }
        if (attrs & FILE_ATTRIBUTE_READONLY) != 0 {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "目标文件为只读"));
        }
    }
    let mut kept_dacl = ExistingDacl::from_path(&real);
    let tmp = sibling(&real, "tmp");
    if file_attrs(&tmp).is_some() {
        let _ = delete_file_raw(&tmp);
    }
    let tmp_w = to_wide(&tmp);
    let sa = kept_dacl.as_mut().map(ExistingDacl::attrs);
    let sa_ptr = sa.as_ref().map_or(null(), |a| (&raw const *a).cast::<c_void>());
    // SAFETY: `tmp_w` 以 NUL 结尾，`sa_ptr` 及其引用的 `kept_dacl` 在 `CreateFileW` 返回前始终存活。
    let raw =
        unsafe { CreateFileW(tmp_w.as_ptr(), GENERIC_WRITE, 0, sa_ptr, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, null_mut()) };
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: 接管刚创建的文件句柄。
    let mut file = unsafe { fs::File::from_raw_handle(raw) };
    let written = file.write_all(text.as_bytes()).and_then(|()| file.sync_all());
    drop(file);
    if let Err(e) = written {
        let _ = delete_file_raw(&tmp);
        return Err(e);
    }
    let real_w = to_wide(&real);
    // SAFETY: `tmp_w` 句柄已关闭，同目录 `MOVEFILE_REPLACE_EXISTING` 原子替换且失败绝不截断原文件。
    if unsafe { MoveFileExW(tmp_w.as_ptr(), real_w.as_ptr(), MOVEFILE_REPLACE_EXISTING) } == 0 {
        let err = io::Error::last_os_error();
        let _ = delete_file_raw(&tmp);
        return Err(err);
    }
    Ok(())
}

pub fn sync_dir(_dir: &Path) {
    // Windows 目录项刷新在原子重命名中已完成，保留同名空操作供跨平台调用。
}

fn sibling(path: &Path, tag: &str) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    path.with_file_name(format!(".{name}.codamend-{tag}-{}", std::process::id()))
}

/// 清掉 `path` 旁边上次中断留下的 `.codamend-*` 临时半成品。
pub fn tidy(path: &Path) {
    for candidate in [path.to_owned(), real_path(path)] {
        let (Some(dir), Some(name)) = (candidate.parent(), candidate.file_name()) else { continue };
        let name_lossy = name.to_string_lossy();
        let mark_a = format!(".{name_lossy}.codamend-");
        let mark_b = format!(".codamend-{name_lossy}-");
        for entry in fs::read_dir(long_path(dir)).into_iter().flatten().flatten() {
            let entry_name = entry.file_name();
            let text = entry_name.to_string_lossy();
            if text.starts_with(&mark_a) || text.starts_with(&mark_b) {
                let _ = remove_tree(&dir.join(entry_name));
            }
        }
    }
}

/// 建立或替换链接：目标为目录时用无需管理员权限的目录联接（junction），为文件时优先符号链接、无特权时退回硬链接或复制。
pub fn replace_link(target: &Path, link: &Path) -> io::Result<()> {
    let resolved = resolve_for_link(target, link)?;
    let target_is_dir = file_attrs(&resolved).is_some_and(|a| (a & FILE_ATTRIBUTE_DIRECTORY) != 0);
    if target_is_dir {
        if let Some(attrs) = file_attrs(link)
            && (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0
        {
            delete_file_raw(link)?;
        }
        return create_junction(&resolved, link);
    }

    if let Some(parent) = link.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(long_path(parent))?;
    }
    let tmp = sibling(link, "lnk");
    let _ = remove_tree(&tmp);
    match std::os::windows::fs::symlink_file(target, long_path(&tmp)) {
        Ok(()) => {
            if let Some(attrs) = file_attrs(link)
                && (attrs & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT))
                    == (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
            {
                let _ = remove_dir_raw(link);
            }
            let tmp_w = to_wide(&tmp);
            let link_w = to_wide(link);
            // SAFETY: 宽字符串均以 NUL 结尾。
            if unsafe { MoveFileExW(tmp_w.as_ptr(), link_w.as_ptr(), MOVEFILE_REPLACE_EXISTING) } != 0 {
                Ok(())
            } else {
                let err = io::Error::last_os_error();
                let _ = delete_file_raw(&tmp);
                Err(err)
            }
        }
        Err(e) if e.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD) && file_attrs(&resolved).is_some() => {
            share_file(&resolved, link)
        }
        Err(e) => Err(e),
    }
}

/// 让 `path` 成为 `source` 的硬链接；跨卷或不支持硬链接时退回复制。
pub fn share_file(source: &Path, path: &Path) -> io::Result<()> {
    let src_id = file_id_with_flags(source, FILE_FLAG_OPEN_REPARSE_POINT);
    let dst_id = file_id_with_flags(path, FILE_FLAG_OPEN_REPARSE_POINT);
    if src_id.is_some() && src_id == dst_id {
        return Ok(());
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(long_path(parent))?;
    }
    let tmp = sibling(path, "lnk");
    if file_attrs(&tmp).is_some() {
        let _ = delete_file_raw(&tmp);
    }
    let src_w = to_wide(source);
    let tmp_w = to_wide(&tmp);
    // SAFETY: 宽字符串均以 NUL 结尾，安全属性传空继承目标目录。
    let linked = unsafe { CreateHardLinkW(tmp_w.as_ptr(), src_w.as_ptr(), null_mut()) } != 0;
    if !linked {
        fs::copy(long_path(source), long_path(&tmp))?;
    }
    if let Some(attrs) = file_attrs(path)
        && (attrs & FILE_ATTRIBUTE_READONLY) != 0
    {
        let path_w = to_wide(path);
        // SAFETY: `path_w` 以 NUL 结尾，清理旧垫片的只读属性以便替换。
        unsafe { _ = SetFileAttributesW(path_w.as_ptr(), attrs & !FILE_ATTRIBUTE_READONLY) };
    }
    let path_w = to_wide(path);
    // SAFETY: 宽字符串均以 NUL 结尾。
    if unsafe { MoveFileExW(tmp_w.as_ptr(), path_w.as_ptr(), MOVEFILE_REPLACE_EXISTING) } == 0 {
        let err = io::Error::last_os_error();
        let _ = delete_file_raw(&tmp);
        return Err(err);
    }
    Ok(())
}

/// 占住一块真实磁盘空间，供记账还原时释放使用（写入零字节簇并落盘，防止稀疏或延迟分配绕过磁盘满检查）。
pub fn reserve(path: &Path, mut bytes: u64) -> io::Result<()> {
    let mut file = fs::File::create(long_path(path))?;
    let buf = [0u8; 64 << 10];
    while bytes > 0 {
        let chunk = (bytes.min(buf.len() as u64)) as usize;
        file.write_all(&buf[..chunk])?;
        bytes -= chunk as u64;
    }
    file.sync_all()
}

/// 能真正写入临时文件的目录（在 `%TEMP%` 真实写入 64KB 探针后删除，通过 `OnceLock` 缓存）。
pub fn scratch() -> Option<&'static Path> {
    static BASE: OnceLock<Option<PathBuf>> = OnceLock::new();
    let probe_ok = |dir: &Path| -> Option<PathBuf> {
        if file_attrs(dir).is_none_or(|a| (a & FILE_ATTRIBUTE_DIRECTORY) == 0) {
            return None;
        }
        let clean = real_path(dir);
        let probe = clean.join(format!(".codamend-{}", std::process::id()));
        let ok = write_private_bytes(&probe, &[0u8; 64 << 10]).is_ok();
        let _ = delete_file_raw(&probe);
        ok.then_some(clean)
    };
    BASE.get_or_init(|| {
        let primary = std::env::temp_dir();
        if let Some(found) = probe_ok(&primary) {
            return Some(found);
        }
        let fallback = super::env("LOCALAPPDATA").map(|p| PathBuf::from(p).join("Temp"))?;
        probe_ok(&fallback)
    })
    .as_deref()
}

/// 临时目录的用途标记，`sweep` 只清理认得的名字。
const TAGS: &[&str] = &["probe", "ssh", "relay", "syntax", "run"];

/// 新建一个不复用的临时目录，创建瞬间即附带仅当前进程用户 SID 可读写的受保护 DACL。
pub fn temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let base = scratch().map_or_else(|| real_path(&std::env::temp_dir()), Path::to_owned);
    let mut sec = PrivateSecurity::new(true).ok();
    loop {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("codamend-{tag}-{}-{n}", std::process::id()));
        let wide = to_wide(&dir);
        let sa = sec.as_mut().map(PrivateSecurity::attrs);
        let sa_ptr = sa.as_ref().map_or(null(), |a| (&raw const *a).cast::<c_void>());
        // SAFETY: `wide` 以 NUL 结尾，`sa_ptr` 在调用期间有效；已存在时绝不复用。
        if unsafe { CreateDirectoryW(wide.as_ptr(), sa_ptr) } != 0 {
            return dir;
        }
        // SAFETY: 读取紧接 `CreateDirectoryW` 的线程错误码。
        if unsafe { GetLastError() } != ERROR_ALREADY_EXISTS {
            return dir;
        }
    }
}

/// 判断目录名是否由 `temp_dir` 生成：`codamend-用途-进程号-序号`。
pub fn is_scratch(name: &OsStr) -> bool {
    let number = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let parts = name.to_str().map(|name| name.split('-').collect::<Vec<_>>()).unwrap_or_default();
    matches!(parts[..], ["codamend", tag, pid, n] if TAGS.contains(&tag) && number(pid) && number(n))
}

fn sid_eq(raw_sid: *mut c_void, expected: &[u8]) -> bool {
    let exp_ptr = expected.as_ptr().cast_mut().cast::<c_void>();
    // SAFETY: 先通过 `IsValidSid` 校验两侧指针均为合法 SID，再调用 `EqualSid`。
    unsafe {
        !raw_sid.is_null() && IsValidSid(raw_sid) != 0 && IsValidSid(exp_ptr) != 0 && EqualSid(raw_sid, exp_ptr) != 0
    }
}

fn dacl_allows_sid(dacl: *const c_void, expected_sid: &[u8]) -> bool {
    if dacl.is_null() {
        return false;
    }
    let mut size_info = AclSizeInformation::default();
    // SAFETY: `dacl` 来自 `GetSecurityInfo` 返回的有效 ACL。
    if unsafe {
        GetAclInformation(
            dacl,
            (&raw mut size_info).cast(),
            size_of::<AclSizeInformation>() as u32,
            ACL_SIZE_INFORMATION_CLASS,
        )
    } == 0
    {
        return false;
    }
    for i in 0..size_info.ace_count {
        let mut ace_ptr: *mut c_void = null_mut();
        // SAFETY: `i < size_info.ace_count`。
        if unsafe { GetAce(dacl, i, &mut ace_ptr) } == 0 || ace_ptr.is_null() {
            continue;
        }
        // SAFETY: 先读通用 `AceHeader` 判断为 `ACCESS_ALLOWED_ACE_TYPE` 后再读取 `AccessAllowedAce.sid_start`。
        let hdr = unsafe { &*(ace_ptr.cast::<AceHeader>()) };
        if hdr.ace_type == ACCESS_ALLOWED_ACE_TYPE {
            // SAFETY: 已确认类型为 `ACCESS_ALLOWED_ACE`。
            let ace = unsafe { &*(ace_ptr.cast::<AccessAllowedAce>()) };
            let ace_sid = (&raw const ace.sid_start).cast_mut().cast::<c_void>();
            if sid_eq(ace_sid, expected_sid) {
                return true;
            }
        }
    }
    false
}

fn owned_by_current_user(path: &Path, user_sid: &[u8]) -> bool {
    let Ok(handle) = Handle::open(
        path,
        READ_CONTROL,
        FILE_SHARE_ALL,
        OPEN_EXISTING,
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
    ) else {
        return false;
    };
    let mut owner: *mut c_void = null_mut();
    let mut dacl: *mut c_void = null_mut();
    let mut raw_sd: *mut c_void = null_mut();
    // SAFETY: `handle.0` 具备 `READ_CONTROL` 权限，返回的 `raw_sd` 由 `LocalAllocGuard` 释放。
    let status = unsafe {
        GetSecurityInfo(
            handle.0,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut dacl,
            null_mut(),
            &mut raw_sd,
        )
    };
    if status != 0 || raw_sd.is_null() || owner.is_null() {
        return false;
    }
    let _guard = LocalAllocGuard(raw_sd);
    if sid_eq(owner, user_sid) {
        return true;
    }
    // 提权管理员进程新建目录时内核将 Owner 设为 `TokenOwner`（`BUILTIN\Administrators`），须同时确认 DACL 授权了当前用户本人 SID。
    current_owner_sid().is_some_and(|tok_owner| sid_eq(owner, tok_owner)) && dacl_allows_sid(dacl, user_sid)
}

fn sweep_in(base: &Path) {
    let Some(my_sid) = current_user_sid() else { return };
    for entry in fs::read_dir(long_path(base)).into_iter().flatten().flatten() {
        if !is_scratch(&entry.file_name()) {
            continue;
        }
        let path = base.join(entry.file_name());
        let Ok(meta) = fs::symlink_metadata(long_path(&path)) else { continue };
        let attrs = meta.file_attributes();
        if (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0 || (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            continue;
        }
        let expired =
            meta.modified().ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > Duration::from_secs(3600));
        if expired && owned_by_current_user(&path, my_sid) {
            let _ = remove_tree(&path);
        }
    }
}

/// 清掉以前被强制结束时留下的过期临时目录（只删 `is_scratch` 为真、归属当前用户 SID 且满 1 小时的目录）。
pub fn sweep() {
    if let Some(base) = scratch() {
        sweep_in(base);
    }
}

fn process_creation_time(pid: u32) -> Option<u64> {
    // SAFETY: 以最小查询权限打开进程读取创建时间，用于拦截 PID 复用造成的假祖先环。
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return None;
    }
    let handle = Handle(raw);
    let (mut create, mut exit, mut kernel, mut user) =
        (FileTime::default(), FileTime::default(), FileTime::default(), FileTime::default());
    // SAFETY: 四个 `FileTime` 均可写，`handle.0` 有效。
    if unsafe { GetProcessTimes(handle.0, &mut create, &mut exit, &mut kernel, &mut user) } != 0 {
        Some(create.as_u64())
    } else {
        None
    }
}

/// 判断 `holder_pid` 是否为当前进程自身或其祖先进程，防止父子 codamend 互等死锁。
fn is_self_or_ancestor(holder_pid: u32) -> bool {
    let me = std::process::id();
    if holder_pid == 0 {
        return false;
    }
    if holder_pid == me {
        return true;
    }
    // SAFETY: 拍摄系统进程快照读取父子 PID 映射。
    let raw_snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw_snap.is_null() || raw_snap == INVALID_HANDLE_VALUE {
        return false;
    }
    let snap = Handle(raw_snap);
    let mut parents = HashMap::new();
    let mut entry = ProcessEntry32W {
        size: size_of::<ProcessEntry32W>() as u32,
        usage: 0,
        process_id: 0,
        default_heap_id: 0,
        module_id: 0,
        threads: 0,
        parent_process_id: 0,
        pri_class_base: 0,
        flags: 0,
        exe_file: [0u16; 260],
    };
    // SAFETY: `entry.size` 已按 API 要求设为 `sizeof(PROCESSENTRY32W)`。
    if unsafe { Process32FirstW(snap.0, (&raw mut entry).cast()) } != 0 {
        loop {
            parents.insert(entry.process_id, entry.parent_process_id);
            // SAFETY: 继续枚举同一个进程快照。
            if unsafe { Process32NextW(snap.0, (&raw mut entry).cast()) } == 0 {
                break;
            }
        }
    }
    let mut cur = me;
    let mut visited = HashSet::new();
    while visited.insert(cur) {
        let Some(&parent) = parents.get(&cur) else { break };
        if parent == 0 || parent == cur {
            break;
        }
        if let (Some(child_t), Some(parent_t)) = (process_creation_time(cur), process_creation_time(parent))
            && parent_t > child_t
        {
            // 父 PID 的创建时间晚于子进程，说明原父进程已退出且 PID 被新进程复用。
            break;
        }
        if parent == holder_pid {
            return true;
        }
        cur = parent;
    }
    false
}

fn open_lock_file(path: &Path) -> io::Result<fs::File> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(long_path(parent))?;
    }
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(FILE_SHARE_ALL)
        .open(long_path(path))
}

fn try_lock_exclusive(file: &fs::File) -> bool {
    let mut overlapped =
        Overlapped { internal: 0, internal_high: 0, offset: LOCK_SENTINEL_OFFSET, offset_high: 0, event: null_mut() };
    // SAFETY: `file` 句柄在调用期间有效；仅锁定高偏移 1 字节，文件关闭或进程退出时由内核自动释放。
    unsafe {
        LockFileEx(file.as_raw_handle(), LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY, 0, 1, 0, &mut overlapped)
            != 0
    }
}

fn record_holder_pid(mut file: &fs::File) {
    let _ = file
        .set_len(0)
        .and_then(|()| file.seek(SeekFrom::Start(0)))
        .and_then(|_| file.write_all(std::process::id().to_string().as_bytes()))
        .and_then(|()| file.flush());
}

fn read_holder_pid(mut file: &fs::File) -> Option<u32> {
    let _ = file.seek(SeekFrom::Start(0)).ok()?;
    let mut buf = [0u8; 32];
    let n = file.read(&mut buf).ok()?;
    std::str::from_utf8(&buf[..n]).ok()?.trim().parse().ok()
}

/// 独占文件锁，防止两个 codamend 同时修改环境；被自身或祖先进程持有时立即返回 `Ok(None)` 防死锁。
pub fn lock(path: &Path) -> io::Result<Option<fs::File>> {
    let file = open_lock_file(path)?;
    let start = Instant::now();
    while !try_lock_exclusive(&file) {
        let holder = read_holder_pid(&file);
        if super::stopped() || start.elapsed() > LOCK_WAIT_LIMIT || holder.is_some_and(is_self_or_ancestor) {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    record_holder_pid(&file);
    Ok(Some(file))
}

/// 同 `lock`，已被占用时立即返回 `None`。
pub fn lock_now(path: &Path) -> Option<fs::File> {
    let file = open_lock_file(path).ok()?;
    if try_lock_exclusive(&file) {
        record_holder_pid(&file);
        Some(file)
    } else {
        None
    }
}

#[cfg(test)]
pub fn set_mtime(path: &Path, secs: u64) {
    let opened = fs::File::options().write(true).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(long_path(path));
    assert!(opened.and_then(|f| f.set_modified(UNIX_EPOCH + Duration::from_secs(secs))).is_ok());
}

#[cfg(test)]
mod tests {
    use super::*;

    const PIPE_ACCESS_OUTBOUND: u32 = 0x0000_0002;
    const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
    const FILE_GENERIC_READ: u32 = 0x0012_0089;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateNamedPipeW(
            name: *const u16,
            open_mode: u32,
            pipe_mode: u32,
            max_instances: u32,
            out_buf: u32,
            in_buf: u32,
            timeout: u32,
            sa: *const c_void,
        ) -> RawHandle;
    }

    /// 检查文件或目录的 DACL 是否受保护且严格只有当前用户 1 条允许 ACE。
    fn assert_strictly_private_dacl(path: &Path) {
        let my_sid = current_user_sid().expect("current_user_sid");
        let handle = Handle::open(path, READ_CONTROL, FILE_SHARE_ALL, OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS)
            .expect("open for READ_CONTROL");
        let mut dacl: *mut c_void = null_mut();
        let mut raw_sd: *mut c_void = null_mut();
        let status = unsafe {
            GetSecurityInfo(
                handle.0,
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut raw_sd,
            )
        };
        assert_eq!(status, 0);
        assert!(!raw_sd.is_null() && !dacl.is_null());
        let _guard = LocalAllocGuard(raw_sd);

        let mut control = 0u16;
        let mut rev = 0u32;
        assert_ne!(unsafe { GetSecurityDescriptorControl(raw_sd, &mut control, &mut rev) }, 0);
        assert_ne!(control & SE_DACL_PROTECTED, 0, "DACL 必须带 SE_DACL_PROTECTED，禁止继承父目录宽松权限");

        let mut size_info = AclSizeInformation::default();
        assert_ne!(
            unsafe {
                GetAclInformation(
                    dacl,
                    (&raw mut size_info).cast(),
                    size_of::<AclSizeInformation>() as u32,
                    ACL_SIZE_INFORMATION_CLASS,
                )
            },
            0
        );
        assert_eq!(size_info.ace_count, 1, "私有对象只能包含当前用户自己的 1 条 ACE");

        let mut ace_ptr: *mut c_void = null_mut();
        assert_ne!(unsafe { GetAce(dacl, 0, &mut ace_ptr) }, 0);
        let ace = unsafe { &*(ace_ptr.cast::<AccessAllowedAce>()) };
        assert_eq!(ace.header.ace_type, ACCESS_ALLOWED_ACE_TYPE);
        let ace_sid = (&raw const ace.sid_start).cast_mut().cast::<c_void>();
        let same_sid = unsafe { EqualSid(ace_sid, my_sid.as_ptr().cast_mut().cast()) != 0 };
        assert!(same_sid, "唯一 ACE 的 SID 必须等于当前进程用户 SID");
        // 文件映射后至少包含标准读写与控制位（FILE_ALL_ACCESS = 0x001F01FF 或 GENERIC_ALL）。
        assert!(ace.mask & 0x001F_0000 == 0x001F_0000 || ace.mask & GENERIC_ALL != 0);
    }

    #[test]
    fn long_path_handles_over_260_chars_unc_trailing_dots_and_idempotency() {
        let short = Path::new(r"C:\Users\demo\file.txt");
        assert_eq!(long_path(short), short);
        assert_eq!(long_path(Path::new(r"relative\sub\a.txt")), Path::new(r"relative\sub\a.txt"));

        let verbatim = Path::new(r"\\?\C:\already\verbatim");
        assert_eq!(long_path(verbatim), verbatim);
        let device = Path::new(r"\\.\pipe\codamend-demo");
        assert_eq!(long_path(device), device);

        let trailing_dot = Path::new(r"C:\Temp\weird.");
        assert_eq!(long_path(trailing_dot), Path::new(r"\\?\C:\Temp\weird."));
        let trailing_space = Path::new(r"C:\Temp\weird ");
        assert_eq!(long_path(trailing_space), Path::new(r"\\?\C:\Temp\weird "));

        let deep_seg = "a".repeat(90);
        let raw_drive = PathBuf::from(format!(r"C:/alpha\.\beta\..\{deep_seg}\{deep_seg}\{deep_seg}\leaf.txt"));
        assert!(raw_drive.as_os_str().len() > 260);
        let lp_drive = long_path(&raw_drive);
        assert_eq!(lp_drive, PathBuf::from(format!(r"\\?\C:\alpha\{deep_seg}\{deep_seg}\{deep_seg}\leaf.txt")));
        assert_eq!(long_path(&lp_drive), lp_drive, "已是 \\\\?\\ 前缀必须保持幂等");

        let raw_unc = PathBuf::from(format!(r"\\filesrv\share\sub\..\{deep_seg}\{deep_seg}\{deep_seg}\leaf.txt"));
        let lp_unc = long_path(&raw_unc);
        assert_eq!(lp_unc, PathBuf::from(format!(r"\\?\UNC\filesrv\share\{deep_seg}\{deep_seg}\{deep_seg}\leaf.txt")));
        assert_eq!(long_path(&lp_unc), lp_unc);

        // 在 %TEMP% 内真实落盘超过 300 字符的深层目录与文件，验证全套原语畅通并清理干净。
        let root = temp_dir("run");
        let seg = "long_segment_".to_owned() + &"x".repeat(65);
        let deep_dir = root.join(&seg).join(&seg).join(&seg).join(&seg);
        assert!(deep_dir.as_os_str().len() > 300);
        fs::create_dir_all(long_path(&deep_dir)).unwrap();
        let deep_file = deep_dir.join("payload.txt");
        write_file(&deep_file, "\u{feff}超长路径内容").unwrap();
        assert_eq!(read_text(&deep_file).as_deref(), Some("超长路径内容"));
        assert!(file_id(&deep_file).is_some());
        assert!(mtime(&deep_file).is_some());

        let deep_junc = root.join(&seg).join("deep_junction");
        create_junction(&deep_dir, &deep_junc).unwrap();
        assert!(is_junction(&deep_junc));
        assert_eq!(read_junction(&deep_junc).unwrap(), strip_verbatim(deep_dir.clone()));
        assert_eq!(read_text(&deep_junc.join("payload.txt")).as_deref(), Some("超长路径内容"));

        remove_tree(&root).unwrap();
        assert!(!root.exists());
    }

    #[test]
    fn read_file_rejects_named_pipes_char_devices_dirs_and_oversized_files() {
        let dir = temp_dir("probe");
        assert_eq!(read_file(&dir), None, "目录不能当作普通文件读取");

        // 创建无写入数据的命名管道：若误调 ReadFile 将永久挂死；GetFileType 必须立即拦截。
        let pipe_name = format!(r"\\.\pipe\codamend-fs-test-{}-{}", std::process::id(), super::super::now());
        let pipe_w: Vec<u16> = OsStr::new(&pipe_name).encode_wide().chain(std::iter::once(0)).collect();
        let raw_pipe = unsafe {
            CreateNamedPipeW(pipe_w.as_ptr(), PIPE_ACCESS_OUTBOUND, PIPE_TYPE_BYTE, 2, 4096, 4096, 50, null())
        };
        assert!(raw_pipe != INVALID_HANDLE_VALUE && !raw_pipe.is_null());
        let _pipe_server = Handle(raw_pipe);

        let start = Instant::now();
        assert_eq!(read_file(Path::new(&pipe_name)), None, "命名管道必须被 GetFileType 立即拦截");
        assert_eq!(read_file(Path::new("NUL")), None, "字符设备 NUL 必须被拦截");
        assert_eq!(read_file(Path::new(r"\\.\NUL")), None, "设备路径 \\\\.\\NUL 必须被拦截");
        assert_eq!(read_file(Path::new("CON")), None, "控制台字符设备 CON 绝不能阻塞等待输入");
        assert!(start.elapsed() < Duration::from_secs(2));

        // 超过 64MB 上限的文件直接拒绝读入内存。
        let huge = dir.join("huge.bin");
        let f = fs::File::create(long_path(&huge)).unwrap();
        f.set_len(MAX_READ_FILE_BYTES + 1).unwrap();
        drop(f);
        assert_eq!(read_file(&huge), None);

        let bad_utf8 = dir.join("bad.bin");
        fs::write(long_path(&bad_utf8), [0xFF, 0xFE, 0xFD]).unwrap();
        assert_eq!(read_file(&bad_utf8), Some(vec![0xFF, 0xFE, 0xFD]));
        assert_eq!(read_text(&bad_utf8), None);

        remove_tree(&dir).unwrap();
    }

    #[test]
    fn junctions_create_read_retarget_atomically_and_protect_real_dirs() {
        let dir = temp_dir("run");
        let (target_a, target_b, real_dir, junc) =
            (dir.join("jdk-17"), dir.join("jdk-21"), dir.join("real"), dir.join("current"));
        fs::create_dir_all(&target_a).unwrap();
        fs::create_dir_all(&target_b).unwrap();
        fs::create_dir_all(&real_dir).unwrap();
        fs::write(target_a.join("release"), "17").unwrap();
        fs::write(target_b.join("release"), "21").unwrap();
        fs::write(real_dir.join("keep.txt"), "safe").unwrap();

        create_junction(&target_a, &junc).unwrap();
        assert!(is_junction(&junc));
        assert!(!is_junction(&target_a));
        assert_eq!(read_junction(&junc).unwrap(), target_a);
        assert_eq!(read_text(&junc.join("release")).as_deref(), Some("17"));

        // 原地原子切换联接目标到 jdk-21，原 jdk-17 内容完好无损。
        create_junction(&target_b, &junc).unwrap();
        assert!(is_junction(&junc));
        assert_eq!(read_junction(&junc).unwrap(), target_b);
        assert_eq!(read_text(&junc.join("release")).as_deref(), Some("21"));
        assert_eq!(read_text(&target_a.join("release")).as_deref(), Some("17"));

        // 绝不能覆盖非联接的真实用户目录。
        assert!(create_junction(&target_b, &real_dir).is_err());
        assert_eq!(read_text(&real_dir.join("keep.txt")).as_deref(), Some("safe"));

        // replace_link 对目录同样使用 junction。
        let link2 = dir.join("java_home");
        replace_link(&target_a, &link2).unwrap();
        assert!(is_junction(&link2));
        replace_link(&target_b, &link2).unwrap();
        assert_eq!(read_junction(&link2).unwrap(), target_b);

        remove_tree(&dir).unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn app_exec_link_target_parses_windows_apps_reparse_points_readonly() {
        let dir = temp_dir("probe");
        let plain = dir.join("plain.exe");
        fs::write(&plain, b"MZ").unwrap();
        assert_eq!(app_exec_link_target(&plain), None);
        let sub = dir.join("sub");
        let junc = dir.join("junc");
        fs::create_dir(&sub).unwrap();
        create_junction(&sub, &junc).unwrap();
        assert_eq!(app_exec_link_target(&junc), None);
        remove_tree(&dir).unwrap();

        let Some(local) = super::super::env("LOCALAPPDATA") else { return };
        let apps = PathBuf::from(local).join(r"Microsoft\WindowsApps");
        let Ok(entries) = fs::read_dir(&apps) else { return };

        let mut parsed_count = 0usize;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()).is_none_or(|e| !e.eq_ignore_ascii_case("exe")) {
                continue;
            }
            if let Some((aumid, target)) = app_exec_link_target(&path) {
                assert!(aumid.contains('!'), "AppUserModelId 应含 '!'：{aumid}");
                assert!(target.is_absolute(), "目标路径应为绝对路径：{}", target.display());
                let name = path.file_name().unwrap().to_string_lossy().to_ascii_lowercase();
                if matches!(name.as_str(), "python.exe" | "python3.exe") {
                    // 无论未装的商店占位符 (!PythonRedirector) 还是已装的商店真 Python / PyManager，均能零执行识别。
                    let target_str = target.display().to_string();
                    assert!(
                        aumid.ends_with("!PythonRedirector")
                            || target_str.ends_with("AppInstallerPythonRedirector.exe")
                            || aumid.starts_with("PythonSoftwareFoundation."),
                        "意外的 Python 别名目标: {aumid} -> {target_str}"
                    );
                }
                parsed_count += 1;
            }
        }
        assert!(parsed_count > 0, "本机 WindowsApps 下应至少解析出 1 个 0x8000001B 应用执行别名");
    }

    #[test]
    fn hard_links_share_file_id_and_dir_disk_usage_deduplicates_them() {
        let dir = temp_dir("run");
        let f1 = dir.join("orig.bin");
        let f2 = dir.join("hard.bin");
        let f3 = dir.join("other.bin");
        let sub = dir.join("sub");
        fs::create_dir(&sub).unwrap();
        let f4 = sub.join("shared_via_helper.bin");

        let payload = vec![0x5Au8; 100_000];
        fs::write(&f1, &payload).unwrap();
        fs::hard_link(&f1, &f2).unwrap();
        share_file(&f1, &f4).unwrap();
        fs::write(&f3, b"distinct").unwrap();

        let (id1, id2, id3, id4) = (file_id(&f1), file_id(&f2), file_id(&f3), file_id(&f4));
        assert!(id1.is_some());
        assert_eq!(id1, id2, "硬链接必须拥有相同的 128 位折叠 file_id");
        assert_eq!(id1, id4, "share_file 同卷创建的硬链接必须共享同一 file_id");
        assert_ne!(id1, id3, "不同文件的 file_id 必须不同");

        let (alloc, links, std_id) = file_allocation_and_id(&f1).expect("file_allocation_and_id");
        assert_eq!(links, 3, "orig + hard + shared_via_helper 共 3 个硬链接");
        assert_eq!(Some(std_id), id1);
        assert!((100_000..=131_072).contains(&alloc), "分配大小应按簇对齐: {alloc}");

        // 在目录内放入指向自身的目录联接，验证 dir_disk_usage 跳过重解析点不死循环，且 3 个硬链接只计 1 次。
        let loop_junc = dir.join("loop_back");
        create_junction(&dir, &loop_junc).unwrap();
        let total_bytes = dir_disk_usage(&dir);
        assert!(
            (100_000..160_000).contains(&total_bytes),
            "3 份 100KB 硬链接只能统计 1 次（~102.4KB），实际统计 {total_bytes}"
        );

        let meta = fs::metadata(&f1).unwrap();
        assert_eq!(disk_usage(&meta), (102_400, None));

        remove_tree(&dir).unwrap();
    }

    #[test]
    fn write_private_and_temp_dir_enforce_current_user_only_dacl_from_creation() {
        let dir = temp_dir("run");
        assert_strictly_private_dacl(&dir);

        let secret = dir.join("open.json");
        write_private(&secret, r#"{"token":"secret"}"#).unwrap();
        assert_eq!(read_text(&secret).as_deref(), Some(r#"{"token":"secret"}"#));
        assert_strictly_private_dacl(&secret);

        // 二次覆写私有文件同样保持严格单用户 DACL。
        write_private(&secret, r#"{"token":"rotated"}"#).unwrap();
        assert_eq!(read_text(&secret).as_deref(), Some(r#"{"token":"rotated"}"#));
        assert_strictly_private_dacl(&secret);

        // write_file 原子更新已有私有文件时，必须完整继承原文件的紧缩 DACL，且通过联接写入不破坏联接。
        let view_dir = dir.join("view");
        let target_dir = dir.join("real_cfg");
        fs::create_dir(&target_dir).unwrap();
        let real_cfg = target_dir.join("settings.json");
        write_private(&real_cfg, "v1").unwrap();
        create_junction(&target_dir, &view_dir).unwrap();

        write_file(&view_dir.join("settings.json"), "v2").unwrap();
        assert!(is_junction(&view_dir));
        assert_eq!(read_text(&real_cfg).as_deref(), Some("v2"));
        assert_strictly_private_dacl(&real_cfg);

        // 只读文件拒绝写入且绝不清空原文。
        let ro = dir.join("readonly.txt");
        fs::write(&ro, "keep-me").unwrap();
        let mut perms = fs::metadata(&ro).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&ro, perms).unwrap();
        assert!(write_file(&ro, "clobber").is_err());
        assert_eq!(read_text(&ro).as_deref(), Some("keep-me"));

        // tidy 清理同目录遗留的 .codamend-* 半成品。
        let leftover = dir.join(".readonly.txt.codamend-tmp-99999");
        fs::write(&leftover, "partial").unwrap();
        tidy(&ro);
        assert!(!leftover.exists());

        remove_tree(&dir).unwrap();
    }

    #[test]
    fn can_write_move_dir_and_sweep_behave_safely() {
        let dir = temp_dir("run");
        assert!(can_write(&dir));
        let f = dir.join("file.txt");
        fs::write(&f, "x").unwrap();
        assert!(!can_write(&f), "普通文件不能判为可写目录");
        assert!(!can_write(&dir.join("missing")));

        // 构造仅授予当前用户只读与自身删除位（无 FILE_ADD_FILE / FILE_ADD_SUBDIRECTORY）的受保护 DACL 目录，
        // 即使在管理员令牌下 can_write 也必须返回 false。
        let ro_dir = dir.join("ro_acl_dir");
        let mut ro_sec = PrivateSecurity::new_with_mask(false, FILE_GENERIC_READ | DELETE).unwrap();
        let ro_sa = ro_sec.attrs();
        let ro_w = to_wide(&ro_dir);
        assert_ne!(unsafe { CreateDirectoryW(ro_w.as_ptr(), (&raw const ro_sa).cast()) }, 0);
        assert!(!can_write(&ro_dir), "DACL 禁止新建文件的目录必须返回 false");

        // move_dir 同卷移动、跨卷复制切换辅助函数与文件被独占锁定时的零半删保护。
        let src = dir.join("src_tree");
        fs::create_dir_all(src.join("nested")).unwrap();
        fs::write(src.join("a.txt"), "alpha").unwrap();
        fs::write(src.join("nested/b.txt"), "beta").unwrap();

        let locked_handle =
            fs::OpenOptions::new().read(true).write(true).share_mode(0).open(src.join("nested/b.txt")).unwrap();
        let dst_blocked = dir.join("dst_blocked");
        assert!(move_dir(&src, &dst_blocked).is_err(), "存在独占占用句柄时同卷 move_dir 必须失败");
        assert!(copy_and_swap_dir(&src, &dst_blocked).is_err(), "存在独占占用句柄时跨卷搬移必须失败且不半删");
        assert!(!dst_blocked.exists());
        assert_eq!(read_text(&src.join("a.txt")).as_deref(), Some("alpha"), "被拦截后兄弟文件绝不能被半删");
        drop(locked_handle);

        let dst_same = dir.join("dst_same");
        move_dir(&src, &dst_same).unwrap();
        assert!(!src.exists());
        assert_eq!(read_text(&dst_same.join("nested/b.txt")).as_deref(), Some("beta"));

        let dst_cross = dir.join("dst_cross");
        copy_and_swap_dir(&dst_same, &dst_cross).unwrap();
        assert!(!dst_same.exists());
        assert_eq!(read_text(&dst_cross.join("a.txt")).as_deref(), Some("alpha"));
        assert_eq!(read_text(&dst_cross.join("nested/b.txt")).as_deref(), Some("beta"));

        // sweep_in 只删满 1 小时、属于当前用户且命中 is_scratch 的目录，绝不碰用户目录、新鲜目录或联接。
        let sandbox = dir.join("sweep_sandbox");
        fs::create_dir(&sandbox).unwrap();
        let expired_scratch = sandbox.join("codamend-probe-1234-0");
        let fresh_scratch = sandbox.join("codamend-run-1234-1");
        let user_backup = sandbox.join("codamend-备份");
        let lookalike_junc = sandbox.join("codamend-ssh-1234-2");
        for d in [&expired_scratch, &fresh_scratch, &user_backup] {
            fs::create_dir(d).unwrap();
        }
        create_junction(&user_backup, &lookalike_junc).unwrap();
        let two_hours_ago = (super::super::now() - 7200).max(1) as u64;
        set_mtime(&expired_scratch, two_hours_ago);
        set_mtime(&user_backup, two_hours_ago);
        set_mtime(&lookalike_junc, two_hours_ago);

        sweep_in(&sandbox);
        assert!(!expired_scratch.exists(), "过期临时目录应被清理");
        assert!(fresh_scratch.exists(), "未满 1 小时的临时目录不能误删");
        assert!(user_backup.exists(), "非 is_scratch 命名的用户目录绝不能碰");
        assert!(is_junction(&lookalike_junc), "重解析点目录绝不能被当成临时目录删除");

        assert!(scratch().is_some());
        remove_tree(&dir).unwrap();
    }

    #[test]
    fn lock_and_lock_now_enforce_mutual_exclusion_and_prevent_self_deadlock() {
        let dir = temp_dir("run");
        let path = dir.join("state.lock");

        let g1 = lock_now(&path).expect("首次非阻塞加锁应成功");
        assert!(lock_now(&path).is_none(), "锁被持有时 lock_now 必须立即返回 None");

        // 同进程（或子进程）调阻塞版 lock 检测到持有者 PID 为自身/祖先时必须立刻返回 Ok(None) 防死锁。
        let start = Instant::now();
        assert!(lock(&path).unwrap().is_none());
        assert!(start.elapsed() < Duration::from_secs(1));

        // 模拟无关进程持有并在 80ms 后释放：等待线程应顺利接手锁。
        fs::write(&path, "999999999").unwrap();
        let acquired = std::thread::scope(|scope| {
            let waiter = scope.spawn(|| lock(&path).unwrap().is_some());
            std::thread::sleep(Duration::from_millis(80));
            drop(g1);
            waiter.join().unwrap()
        });
        assert!(acquired, "锁释放后等待方应成功获取独占锁");
        assert!(lock_now(&path).is_some(), "前一个作用域释放后可再次获取");

        remove_tree(&dir).unwrap();
    }

    #[test]
    fn noted_path_and_is_scratch_reject_unsafe_inputs() {
        let dir = real_path(&temp_dir("run"));
        let real = dir.join("real");
        let link = dir.join("link");
        fs::create_dir_all(&real).unwrap();
        create_junction(&real, &link).unwrap();

        let raw = format!("  {}\r\n", link.join(r".venv\Scripts\python.exe").display());
        assert_eq!(noted_path(&raw), Some(real.join(r".venv\Scripts\python.exe")));
        for bad in [
            r"\\.\pipe\evil",
            r"\\?\C:\Windows\System32",
            r"C:\Users\..\Windows",
            "/proc/self/cwd",
            "/dev/null",
            r"relative\path",
            r".\x",
            "~/x",
            "",
        ] {
            assert_eq!(noted_path(bad), None, "{bad}");
        }

        for tag in TAGS {
            let d = temp_dir(tag);
            assert!(is_scratch(d.file_name().unwrap()), "{tag}");
            remove_tree(&d).unwrap();
        }
        for name in [
            "codamend-src",
            "codamend-0.2.0",
            "codamend-run",
            "codamend-run-1",
            "codamend-run-1-2-3",
            "codamend-demo-12-3",
            "codamend-run-a-3",
        ] {
            assert!(!is_scratch(OsStr::new(name)), "{name}");
        }

        remove_tree(&dir).unwrap();
    }
}
