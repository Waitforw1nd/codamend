//! Windows 宿主、账户权限、磁盘卷、PE 架构与本机连接归属原语。

use std::{
    collections::HashSet,
    ffi::{OsStr, OsString, c_void},
    fs, io,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::AsRawHandle,
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    ptr::{null, null_mut},
    sync::OnceLock,
    time::{Duration, Instant},
};

type Handle = *mut c_void;
type Psid = *mut c_void;

const INVALID_HANDLE_VALUE: Handle = (-1isize) as Handle;
const ERROR_SUCCESS: u32 = 0;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

const TOKEN_QUERY: u32 = 0x0008;
const TOKEN_USER_CLASS: u32 = 1;
const TOKEN_OWNER_CLASS: u32 = 4;
const TOKEN_ELEVATION_CLASS: u32 = 20;
const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

const SE_FILE_OBJECT: u32 = 1;
const OWNER_SECURITY_INFORMATION: u32 = 0x0000_0001;
const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;

const ACCESS_ALLOWED_ACE_TYPE: u8 = 0x00;
const ACCESS_DENIED_ACE_TYPE: u8 = 0x01;
const INHERIT_ONLY_ACE: u8 = 0x08;

const FILE_READ_DATA: u32 = 0x0001;
const FILE_WRITE_DATA: u32 = 0x0002;
const FILE_APPEND_DATA: u32 = 0x0004;
const FILE_WRITE_EA: u32 = 0x0010;
const FILE_EXECUTE: u32 = 0x0020;
const FILE_DELETE_CHILD: u32 = 0x0040;
const DELETE: u32 = 0x0001_0000;
const WRITE_DAC: u32 = 0x0004_0000;
const WRITE_OWNER: u32 = 0x0008_0000;
const GENERIC_ALL: u32 = 0x1000_0000;
const GENERIC_EXECUTE: u32 = 0x2000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const GENERIC_READ: u32 = 0x8000_0000;

/// 任何能往目录中放入新程序、篡改现有文件或更换权限的访问位。
const WRITE_MASK: u32 = FILE_WRITE_DATA
    | FILE_APPEND_DATA
    | FILE_WRITE_EA
    | FILE_DELETE_CHILD
    | DELETE
    | WRITE_DAC
    | WRITE_OWNER
    | GENERIC_WRITE
    | GENERIC_ALL;

const FILE_SHARE_ALL: u32 = 0x0000_0001 | 0x0000_0002 | 0x0000_0004;
const OPEN_EXISTING: u32 = 3;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
const INVALID_FILE_ATTRIBUTES: u32 = u32::MAX;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_TYPE_DISK: u32 = 0x0001;
const FILE_BEGIN: u32 = 0;
const FSCTL_GET_REPARSE_POINT: u32 = 0x0009_00A8;
const IO_REPARSE_TAG_APPEXECLINK: u32 = 0x8000_001B;

const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;

const AF_INET: u32 = 2;
const AF_INET6: u32 = 23;
const TCP_TABLE_OWNER_PID_ALL: u32 = 5;
const MIB_TCP_STATE_LISTEN: u32 = 2;

const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
const UOI_FLAGS: i32 = 1;
const WSF_VISIBLE: u32 = 0x0001;
const SW_SHOWNORMAL: i32 = 1;

const TH32CS_SNAPPROCESS: u32 = 0x0000_0002;
const MAX_PATH: usize = 260;

const DRIVE_FIXED: u32 = 3;
const DRIVE_REMOTE: u32 = 4;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const JOB_OBJECT_BASIC_ACCOUNTING_INFORMATION_CLASS: i32 = 1;
const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: i32 = 9;
const JOB_OBJECT_LIMIT_BREAKAWAY_OK: u32 = 0x0000_0800;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

/// 试跑程序默认时限，与 Unix 版保持一致：冷启动或杀毒扫描可能耗时数秒。
const PATIENCE: Duration = Duration::from_secs(20);

#[repr(C)]
struct SidIdentifierAuthority {
    value: [u8; 6],
}

#[repr(C)]
struct SidAndAttributes {
    sid: Psid,
    attributes: u32,
}

#[repr(C)]
struct TokenUser {
    user: SidAndAttributes,
}

#[repr(C)]
struct TokenOwner {
    owner: Psid,
}

#[repr(C)]
struct TokenElevation {
    token_is_elevated: u32,
}

#[repr(C)]
struct Acl {
    acl_revision: u8,
    sbz1: u8,
    acl_size: u16,
    ace_count: u16,
    sbz2: u16,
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
struct MibTcpRowOwnerPid {
    dw_state: u32,
    dw_local_addr: u32,
    dw_local_port: u32,
    dw_remote_addr: u32,
    dw_remote_port: u32,
    dw_owning_pid: u32,
}

#[repr(C)]
struct MibTcp6RowOwnerPid {
    uc_local_addr: [u8; 16],
    dw_local_scope_id: u32,
    dw_local_port: u32,
    uc_remote_addr: [u8; 16],
    dw_remote_scope_id: u32,
    dw_remote_port: u32,
    dw_state: u32,
    dw_owning_pid: u32,
}

#[repr(C)]
struct UserObjectFlags {
    f_inherit: i32,
    f_reserved: i32,
    dw_flags: u32,
}

#[repr(C)]
struct ProcessEntry32W {
    dw_size: u32,
    cnt_usage: u32,
    th32_process_id: u32,
    th32_default_heap_id: usize,
    th32_module_id: u32,
    cnt_threads: u32,
    th32_parent_process_id: u32,
    pc_pri_class_base: i32,
    dw_flags: u32,
    sz_exe_file: [u16; MAX_PATH],
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct SystemTime {
    w_year: u16,
    w_month: u16,
    w_day_of_week: u16,
    w_day: u16,
    w_hour: u16,
    w_minute: u16,
    w_second: u16,
    w_milliseconds: u16,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct FileTime {
    dw_low_date_time: u32,
    dw_high_date_time: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct IoCounters {
    read_operation_count: u64,
    write_operation_count: u64,
    other_operation_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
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
#[derive(Default, Clone, Copy)]
struct JobObjectExtendedLimitInformation {
    basic_limit_information: JobObjectBasicLimitInformation,
    io_info: IoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct JobObjectBasicAccountingInformation {
    total_user_time: i64,
    total_kernel_time: i64,
    this_period_total_user_time: i64,
    this_period_total_kernel_time: i64,
    total_page_fault_count: u32,
    total_processes: u32,
    active_processes: u32,
    total_terminated_processes: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CloseHandle(h_object: Handle) -> i32;
    fn LocalFree(h_mem: Handle) -> Handle;
    fn GetLastError() -> u32;
    fn GetCurrentProcess() -> Handle;
    fn GetCurrentProcessId() -> u32;
    fn OpenProcess(desired_access: u32, inherit_handle: i32, process_id: u32) -> Handle;
    fn ProcessIdToSessionId(process_id: u32, session_id: *mut u32) -> i32;
    fn QueryFullProcessImageNameW(process: Handle, flags: u32, exe_name: *mut u16, size: *mut u32) -> i32;

    fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32;
    fn GetWindowsDirectoryW(buffer: *mut u16, size: u32) -> u32;
    fn GetLogicalDriveStringsW(buffer_length: u32, buffer: *mut u16) -> u32;
    fn GetDriveTypeW(root_path_name: *const u16) -> u32;
    fn GetLocalTime(system_time: *mut SystemTime);
    fn GetSystemTimes(idle_time: *mut FileTime, kernel_time: *mut FileTime, user_time: *mut FileTime) -> i32;

    fn GetConsoleProcessList(process_list: *mut u32, process_count: u32) -> u32;
    fn GetConsoleWindow() -> Handle;
    fn GetStdHandle(std_handle: u32) -> Handle;
    fn GetConsoleMode(console_handle: Handle, mode: *mut u32) -> i32;
    fn FreeConsole() -> i32;

    fn CreateToolhelp32Snapshot(flags: u32, th32_process_id: u32) -> Handle;
    fn Process32FirstW(snapshot: Handle, lppe: *mut c_void) -> i32;
    fn Process32NextW(snapshot: Handle, lppe: *mut c_void) -> i32;

    fn CreateJobObjectW(job_attributes: *mut c_void, name: *const u16) -> Handle;
    fn SetInformationJobObject(job: Handle, info_class: i32, info: *const c_void, info_len: u32) -> i32;
    fn QueryInformationJobObject(
        job: Handle,
        info_class: i32,
        info: *mut c_void,
        info_len: u32,
        return_len: *mut u32,
    ) -> i32;
    fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
    fn TerminateJobObject(job: Handle, exit_code: u32) -> i32;

    fn CreateFileW(
        file_name: *const u16,
        desired_access: u32,
        share_mode: u32,
        security_attributes: *const c_void,
        creation_disposition: u32,
        flags_and_attributes: u32,
        template_file: Handle,
    ) -> Handle;
    fn GetFileType(file: Handle) -> u32;
    fn GetFileAttributesW(file_name: *const u16) -> u32;
    fn ReadFile(
        file: Handle,
        buffer: *mut u8,
        bytes_to_read: u32,
        bytes_read: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
    fn SetFilePointerEx(file: Handle, distance_to_move: i64, new_file_pointer: *mut i64, move_method: u32) -> i32;
    fn DeviceIoControl(
        device: Handle,
        io_control_code: u32,
        in_buffer: *const c_void,
        in_buffer_size: u32,
        out_buffer: *mut c_void,
        out_buffer_size: u32,
        bytes_returned: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(process_handle: Handle, desired_access: u32, token_handle: *mut Handle) -> i32;
    fn GetTokenInformation(
        token_handle: Handle,
        token_information_class: u32,
        token_information: *mut c_void,
        token_information_length: u32,
        return_length: *mut u32,
    ) -> i32;
    fn IsValidSid(sid: Psid) -> i32;
    fn EqualSid(sid1: Psid, sid2: Psid) -> i32;
    fn GetLengthSid(sid: Psid) -> u32;
    fn GetSidIdentifierAuthority(sid: Psid) -> *const c_void;
    fn GetSidSubAuthorityCount(sid: Psid) -> *const u8;
    fn GetSidSubAuthority(sid: Psid, sub_authority: u32) -> *const u32;
    fn GetNamedSecurityInfoW(
        object_name: *const u16,
        object_type: u32,
        security_info: u32,
        ppsid_owner: *mut Psid,
        ppsid_group: *mut Psid,
        pp_dacl: *mut *mut c_void,
        pp_sacl: *mut *mut c_void,
        pp_security_descriptor: *mut Handle,
    ) -> u32;
    fn GetAce(acl: *const c_void, ace_index: u32, ace: *mut *mut c_void) -> i32;
    fn LookupAccountSidW(
        system_name: *const u16,
        sid: Psid,
        name: *mut u16,
        cch_name: *mut u32,
        referenced_domain_name: *mut u16,
        cch_referenced_domain_name: *mut u32,
        pe_use: *mut u32,
    ) -> i32;
}

#[link(name = "shell32")]
unsafe extern "system" {
    fn ShellExecuteW(
        hwnd: Handle,
        operation: *const u16,
        file: *const u16,
        parameters: *const u16,
        directory: *const u16,
        show_cmd: i32,
    ) -> isize;
}

#[link(name = "iphlpapi")]
unsafe extern "system" {
    fn GetExtendedTcpTable(
        tcp_table: *mut c_void,
        size: *mut u32,
        order: i32,
        af: u32,
        table_class: u32,
        reserved: u32,
    ) -> u32;
}

#[link(name = "bcrypt")]
unsafe extern "system" {
    fn BCryptGenRandom(algorithm: Handle, buffer: *mut u8, buffer_len: u32, flags: u32) -> i32;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetProcessWindowStation() -> Handle;
    fn GetUserObjectInformationW(obj: Handle, index: i32, info: *mut c_void, len: u32, len_needed: *mut u32) -> i32;
}

#[link(name = "userenv")]
unsafe extern "system" {
    fn GetUserProfileDirectoryW(token: Handle, profile_dir: *mut u16, cch_size: *mut u32) -> i32;
}

struct OwnedHandle(Handle);

impl OwnedHandle {
    fn new(h: Handle) -> Option<Self> {
        (!h.is_null() && h != INVALID_HANDLE_VALUE).then_some(Self(h))
    }

    fn raw(&self) -> Handle {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: `OwnedHandle` 独占有效的内核句柄，仅在此处关闭一次。
            unsafe { _ = CloseHandle(self.0) };
        }
    }
}

struct LocalGuard(Handle);

impl Drop for LocalGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `GetNamedSecurityInfoW` 分配的安全描述符必须由 `LocalFree` 释放。
            unsafe { _ = LocalFree(self.0) };
        }
    }
}

/// 保证 SID 字节按 8 字节对齐存放，直接转回 `PSID` 传给 Win32 API 时满足对齐要求。
#[repr(align(8))]
struct AlignedSid {
    len: usize,
    bytes: [u8; 68],
}

impl AlignedSid {
    fn from_psid(sid: Psid) -> Option<Self> {
        // SAFETY: 先经 `IsValidSid` 校验结构合法，再按 `GetLengthSid` 精确读取字节。
        unsafe {
            if sid.is_null() || IsValidSid(sid) == 0 {
                return None;
            }
            let len = GetLengthSid(sid) as usize;
            if len == 0 || len > 68 {
                return None;
            }
            let mut bytes = [0u8; 68];
            let slice = std::slice::from_raw_parts(sid.cast::<u8>(), len);
            bytes[..len].copy_from_slice(slice);
            Some(Self { len, bytes })
        }
    }

    fn as_psid(&self) -> Psid {
        self.bytes.as_ptr().cast_mut().cast()
    }
}

#[derive(Debug)]
pub struct Captured {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
    pub elapsed: Duration,
}

fn to_wide(s: &OsStr) -> Option<Vec<u16>> {
    let mut wide: Vec<u16> = s.encode_wide().collect();
    if wide.contains(&0) {
        return None;
    }
    wide.push(0);
    Some(wide)
}

/// 超长路径或末尾含空格/点时转为 `\\?\` 扩展路径，避免 Win32 API 受 260 字符截断。
fn to_wide_path(path: &Path) -> Option<Vec<u16>> {
    let raw: Vec<u16> = path.as_os_str().encode_wide().collect();
    if raw.is_empty() || raw.contains(&0) {
        return None;
    }
    // 已经是 `\\?\` 或 `\\.\` 前缀时保持幂等。
    let verbatim = raw.len() >= 4
        && raw[0] == b'\\' as u16
        && raw[1] == b'\\' as u16
        && (raw[2] == b'?' as u16 || raw[2] == b'.' as u16)
        && raw[3] == b'\\' as u16;
    if verbatim {
        let mut out = raw;
        out.push(0);
        return Some(out);
    }
    let trailing_odd = matches!(raw.last().copied(), Some(c) if c == b' ' as u16 || c == b'.' as u16);
    if path.is_absolute() && (raw.len() >= 248 || trailing_odd) {
        let norm: Vec<u16> = raw.iter().map(|&c| if c == b'/' as u16 { b'\\' as u16 } else { c }).collect();
        let mut out = Vec::with_capacity(norm.len() + 9);
        if norm.starts_with(&[b'\\' as u16, b'\\' as u16]) {
            // `\\server\share` -> `\\?\UNC\server\share`
            out.extend_from_slice(&[
                b'\\' as u16,
                b'\\' as u16,
                b'?' as u16,
                b'\\' as u16,
                b'U' as u16,
                b'N' as u16,
                b'C' as u16,
                b'\\' as u16,
            ]);
            out.extend_from_slice(&norm[2..]);
        } else {
            out.extend_from_slice(&[b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16]);
            out.extend_from_slice(&norm);
        }
        out.push(0);
        return Some(out);
    }
    let mut out = raw;
    out.push(0);
    Some(out)
}

fn from_wide_nul(buf: &[u16]) -> OsString {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    OsString::from_wide(&buf[..end])
}

fn system_dir() -> PathBuf {
    let mut buf = [0u16; MAX_PATH];
    // SAFETY: 传入有效栈缓冲区长度。
    let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len > 0 && len < buf.len() {
        return PathBuf::from(OsString::from_wide(&buf[..len]));
    }
    if len >= buf.len() {
        let mut big = vec![0u16; len + 1];
        // SAFETY: 按首次返回所需长度分配了足够缓冲区。
        let len2 = unsafe { GetSystemDirectoryW(big.as_mut_ptr(), big.len() as u32) } as usize;
        if len2 > 0 && len2 < big.len() {
            return PathBuf::from(OsString::from_wide(&big[..len2]));
        }
    }
    PathBuf::from(r"C:\Windows\System32")
}

fn windows_dir() -> PathBuf {
    let mut buf = [0u16; MAX_PATH];
    // SAFETY: 传入有效栈缓冲区长度。
    let len = unsafe { GetWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len > 0 && len < buf.len() {
        return PathBuf::from(OsString::from_wide(&buf[..len]));
    }
    PathBuf::from(r"C:\Windows")
}

/// 运行系统目录里的自带工具，忽略 PATH 里的相对目录。
pub fn tool(name: &str) -> Command {
    let sys32 = system_dir();
    let win = windows_dir();
    let has_ext = Path::new(name).extension().is_some();
    let names: Vec<String> = if has_ext {
        vec![name.to_owned()]
    } else {
        vec![format!("{name}.exe"), format!("{name}.com"), format!("{name}.cmd"), format!("{name}.bat")]
    };
    let trusted_dirs =
        [sys32.clone(), sys32.join(r"WindowsPowerShell\v1.0"), sys32.join("Wbem"), sys32.join("OpenSSH"), win];
    for dir in &trusted_dirs {
        for candidate_name in &names {
            let exe = dir.join(candidate_name);
            if super::fs::is_executable(&exe) {
                return Command::new(exe);
            }
        }
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    for dir in super::path_dirs(&path) {
        for candidate_name in &names {
            let exe = dir.join(candidate_name);
            if super::fs::is_executable(&exe) {
                return Command::new(exe);
            }
        }
    }
    // 找不到时也必须给绝对路径，防止 CreateProcessW 回退搜索当前工作目录。
    let fallback = if has_ext { name.to_owned() } else { format!("{name}.exe") };
    Command::new(sys32.join(fallback))
}

fn process_token_sid(process: Handle) -> Option<AlignedSid> {
    let mut raw_token: Handle = null_mut();
    // SAFETY: `process` 为当前进程伪句柄或已打开的进程句柄，只申请 `TOKEN_QUERY`。
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut raw_token) } == 0 {
        return None;
    }
    let token = OwnedHandle::new(raw_token)?;
    let mut needed = 0u32;
    // SAFETY: 首次传空缓冲区探测 `TokenUser` 所需字节数。
    unsafe { _ = GetTokenInformation(token.raw(), TOKEN_USER_CLASS, null_mut(), 0, &mut needed) };
    if needed == 0 {
        return None;
    }
    let words = (needed as usize).div_ceil(8);
    let mut buf = vec![0u64; words];
    // SAFETY: `buf` 按 8 字节对齐且字节数 >= `needed`。
    let ok = unsafe {
        GetTokenInformation(token.raw(), TOKEN_USER_CLASS, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut needed)
    };
    if ok == 0 {
        return None;
    }
    // SAFETY: `GetTokenInformation` 成功写入 `TOKEN_USER` 结构。
    let tu = unsafe { &*(buf.as_ptr().cast::<TokenUser>()) };
    AlignedSid::from_psid(tu.user.sid)
}

fn current_user_sid() -> Option<&'static AlignedSid> {
    static ME: OnceLock<Option<AlignedSid>> = OnceLock::new();
    // SAFETY: `GetCurrentProcess` 返回当前进程伪句柄。
    ME.get_or_init(|| process_token_sid(unsafe { GetCurrentProcess() })).as_ref()
}

fn sid_equal(a: Psid, b: Psid) -> bool {
    // SAFETY: 两个指针均先经 `IsValidSid` 校验，避免向 `EqualSid` 传入非法指针。
    unsafe { !a.is_null() && !b.is_null() && IsValidSid(a) != 0 && IsValidSid(b) != 0 && EqualSid(a, b) != 0 }
}

fn is_current_user_sid(sid: Psid) -> bool {
    current_user_sid().is_some_and(|me| sid_equal(sid, me.as_psid()))
}

fn sid_parts(sid: Psid) -> Option<([u8; 6], Vec<u32>)> {
    // SAFETY: 经 `IsValidSid` 验证后按子权限计数读取 `SID` 头部与各 `RID`。
    unsafe {
        if sid.is_null() || IsValidSid(sid) == 0 {
            return None;
        }
        let auth_ptr = GetSidIdentifierAuthority(sid).cast::<SidIdentifierAuthority>();
        let count_ptr = GetSidSubAuthorityCount(sid);
        if auth_ptr.is_null() || count_ptr.is_null() {
            return None;
        }
        let auth = (*auth_ptr).value;
        let count = *count_ptr as u32;
        if count > 15 {
            return None;
        }
        let mut subs = Vec::with_capacity(count as usize);
        for i in 0..count {
            let sub_ptr = GetSidSubAuthority(sid, i);
            if sub_ptr.is_null() {
                return None;
            }
            subs.push(*sub_ptr);
        }
        Some((auth, subs))
    }
}

const NT_AUTHORITY: [u8; 6] = [0, 0, 0, 0, 0, 5];
const WORLD_AUTHORITY: [u8; 6] = [0, 0, 0, 0, 0, 1];
const TRUSTED_INSTALLER_SUBS: [u32; 6] = [80, 956_008_885, 3_418_522_649, 1_831_038_044, 1_853_292_631, 2_271_478_464];

fn is_admins_sid(sid: Psid) -> bool {
    sid_parts(sid).is_some_and(|(auth, subs)| auth == NT_AUTHORITY && subs.as_slice() == [32, 544])
}

/// 当前进程新建的对象属主是不是 `BUILTIN\Administrators`：提权的管理员令牌如此，建出来的目录不写个人 SID。
fn creates_as_admins() -> bool {
    static ADMINS: OnceLock<bool> = OnceLock::new();
    *ADMINS.get_or_init(|| {
        let mut raw_token: Handle = null_mut();
        // SAFETY: 只以 `TOKEN_QUERY` 打开当前进程自己的令牌。
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) } == 0 {
            return false;
        }
        let Some(token) = OwnedHandle::new(raw_token) else { return false };
        let mut buf = [0u64; 16];
        let mut needed = 0u32;
        // SAFETY: `buf` 按 8 字节对齐，128 字节足以容纳 `TOKEN_OWNER` 及其后的 SID。
        let ok = unsafe {
            GetTokenInformation(
                token.raw(),
                TOKEN_OWNER_CLASS,
                buf.as_mut_ptr().cast(),
                size_of_val(&buf) as u32,
                &mut needed,
            )
        };
        // SAFETY: 调用成功时 `buf` 开头就是 `TOKEN_OWNER`。
        ok != 0 && is_admins_sid(unsafe { (*buf.as_ptr().cast::<TokenOwner>()).owner })
    })
}

/// 系统核心特权组：`LOCAL SYSTEM`、`BUILTIN\Administrators` 与 `NT SERVICE\TrustedInstaller`。
fn is_root_sid(sid: Psid) -> bool {
    let Some((auth, subs)) = sid_parts(sid) else { return false };
    auth == NT_AUTHORITY
        && (subs.as_slice() == [18] || subs.as_slice() == [32, 544] || subs.as_slice() == TRUSTED_INSTALLER_SUBS)
}

/// 服务类账户（`NETWORK SERVICE`、`LOCAL SERVICE`、`IUSR`、`IIS_IUSRS`、除 `TrustedInstaller` 外的 `NT SERVICE\*`、`IIS AppPool\*`）。
fn is_service_sid(sid: Psid) -> bool {
    let Some((auth, subs)) = sid_parts(sid) else { return false };
    if auth != NT_AUTHORITY || subs.as_slice() == TRUSTED_INSTALLER_SUBS {
        return false;
    }
    matches!(subs.as_slice(), [17] | [19] | [20] | [32, 568] | [80, ..] | [82, ..] | [83, ..])
}

/// 对本机所有普通登录账户开放的宽泛主体：`Everyone`、`BUILTIN\Users`、`Authenticated Users`。
fn is_broad_sid(sid: Psid) -> bool {
    let Some((auth, subs)) = sid_parts(sid) else { return false };
    (auth == WORLD_AUTHORITY && subs.as_slice() == [0])
        || (auth == NT_AUTHORITY && (subs.as_slice() == [11] || subs.as_slice() == [32, 545]))
}

fn hash_sid(sid: Psid) -> Option<u32> {
    // SAFETY: 先校验 `IsValidSid` 再按 `GetLengthSid` 计算稳定 FNV-1a 哈希。
    unsafe {
        if sid.is_null() || IsValidSid(sid) == 0 {
            return None;
        }
        let len = GetLengthSid(sid) as usize;
        if len == 0 {
            return None;
        }
        let bytes = std::slice::from_raw_parts(sid.cast::<u8>(), len);
        let mut h: u32 = 0x811c_9dc5;
        for &b in bytes {
            h ^= b as u32;
            h = h.wrapping_mul(0x0100_0193);
        }
        // 避开 0（管理员/SYSTEM）、1（当前用户 euid）与 u32::MAX（拒绝访问哨兵）。
        Some((h % (u32::MAX - 3)) + 2)
    }
}

struct SecurityInfo {
    _guard: LocalGuard,
    owner: Psid,
    dacl: *const Acl,
}

fn query_security(path: &Path, flags: u32) -> Option<SecurityInfo> {
    let wide = to_wide_path(path)?;
    let mut owner: Psid = null_mut();
    let mut dacl: *mut c_void = null_mut();
    let mut sd: Handle = null_mut();
    // SAFETY: `wide` 以 NUL 结尾，返回的 `sd` 由 `LocalGuard` 负责 `LocalFree`。
    let code = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            flags,
            if (flags & OWNER_SECURITY_INFORMATION) != 0 { &mut owner } else { null_mut() },
            null_mut(),
            if (flags & DACL_SECURITY_INFORMATION) != 0 { &mut dacl } else { null_mut() },
            null_mut(),
            &mut sd,
        )
    };
    if code != ERROR_SUCCESS || sd.is_null() {
        return None;
    }
    Some(SecurityInfo { _guard: LocalGuard(sd), owner, dacl: dacl.cast::<Acl>() })
}

/// 当前用户的数值标识（Windows 固定将当前进程用户映射为 `1`）。
pub fn euid() -> u32 {
    1
}

/// 文件或目录属主的数值标识（当前用户返回 `Some(1)`，管理员/SYSTEM/TrustedInstaller 返回 `Some(0)`，其他返回稳定非 0 非 1 哈希值）。
///
/// 提权的管理员进程建的东西，属主写的是 `Administrators` 而不是个人 SID，只看属主会把用户自己的项目当成系统的。
/// 所以属主是 `Administrators`、又不在别人家目录里时，再看 DACL：直接给了本人写权限，或者本进程就以
/// `Administrators` 身份建东西、而这里也不是只有管理员能写，都算本人的。
pub fn uid_of(path: &Path) -> Option<u32> {
    let info = query_security(path, OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION)?;
    let mine = || other_user(path, true).is_none();
    owner_uid(info.owner, info.dacl, mine, creates_as_admins())
}

fn owner_uid(owner: Psid, dacl: *const Acl, mine: impl FnOnce() -> bool, admin_creator: bool) -> Option<u32> {
    if is_current_user_sid(owner) {
        return Some(euid());
    }
    if is_admins_sid(owner) && !dacl.is_null() && mine() {
        let granted = current_user_sid().is_some_and(|me| dacl_grants_write(dacl, me.as_psid()));
        if granted || (admin_creator && !dacl_root_only(dacl)) {
            return Some(euid());
        }
    }
    if is_root_sid(owner) { Some(0) } else { hash_sid(owner) }
}

/// 按 ACE 顺序看 `sid` 本身有没有写权限：先遇到拒绝写的算没有。只看直接写给它的，不展开组。
fn dacl_grants_write(dacl: *const Acl, sid: Psid) -> bool {
    // SAFETY: 调用方保证 `dacl` 指向有效 ACL。
    let count = unsafe { (*dacl).ace_count } as u32;
    for i in 0..count {
        let mut ace_ptr: *mut c_void = null_mut();
        // SAFETY: `0 <= i < ace_count`。
        if unsafe { GetAce(dacl.cast(), i, &mut ace_ptr) } == 0 || ace_ptr.is_null() {
            return false;
        }
        // SAFETY: 所有 ACE 头部均为 `AceHeader`。
        let header = unsafe { &*(ace_ptr.cast::<AceHeader>()) };
        if (header.ace_flags & INHERIT_ONLY_ACE) != 0
            || !matches!(header.ace_type, ACCESS_ALLOWED_ACE_TYPE | ACCESS_DENIED_ACE_TYPE)
        {
            continue;
        }
        // SAFETY: 允许与拒绝两种 ACE 布局相同。
        let ace = unsafe { &*(ace_ptr.cast::<AccessAllowedAce>()) };
        let ace_sid: Psid = (&raw const ace.sid_start).cast_mut().cast();
        if (ace.mask & WRITE_MASK) != 0 && sid_equal(ace_sid, sid) {
            return header.ace_type == ACCESS_ALLOWED_ACE_TYPE;
        }
    }
    false
}

/// 当前进程是否已通过 UAC 提权为管理员。
pub fn is_elevated() -> bool {
    let mut raw_token: Handle = null_mut();
    // SAFETY: 查询当前进程自身的令牌提权状态。
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) } == 0 {
        return false;
    }
    let Some(token) = OwnedHandle::new(raw_token) else { return false };
    let mut elev = TokenElevation { token_is_elevated: 0 };
    let mut ret_len = 0u32;
    // SAFETY: `elev` 大小与 `TOKEN_ELEVATION` 一致。
    let ok = unsafe {
        GetTokenInformation(
            token.raw(),
            TOKEN_ELEVATION_CLASS,
            (&raw mut elev).cast(),
            size_of::<TokenElevation>() as u32,
            &mut ret_len,
        )
    };
    ok != 0 && elev.token_is_elevated != 0
}

/// 只有管理员和 SYSTEM 才能写入的受保护目录（例如 `C:\Program Files`；`C:\` 根下普通新建目录继承 `Authenticated Users` 写权限，返回 `false`）。
pub fn only_root_writes(dir: &Path) -> bool {
    query_security(dir, DACL_SECURITY_INFORMATION).is_some_and(|info| dacl_root_only(info.dacl))
}

/// DACL 里能写的只有 SYSTEM、Administrators、TrustedInstaller，且至少有一个。NULL DACL 等于谁都能写。
fn dacl_root_only(dacl: *const Acl) -> bool {
    if dacl.is_null() {
        return false;
    }
    // SAFETY: 调用方保证 `dacl` 指向有效 ACL。
    let count = unsafe { (*dacl).ace_count } as u32;
    let mut has_root_writer = false;
    for i in 0..count {
        let mut ace_ptr: *mut c_void = null_mut();
        // SAFETY: `0 <= i < ace_count`。
        if unsafe { GetAce(dacl.cast(), i, &mut ace_ptr) } == 0 || ace_ptr.is_null() {
            return false;
        }
        // SAFETY: 所有 ACE 头部均为 `AceHeader`。
        let header = unsafe { &*(ace_ptr.cast::<AceHeader>()) };
        if (header.ace_flags & INHERIT_ONLY_ACE) != 0 {
            continue;
        }
        if header.ace_type == ACCESS_ALLOWED_ACE_TYPE {
            // SAFETY: `ACCESS_ALLOWED_ACE_TYPE` 对应 `AccessAllowedAce` 布局。
            let allow = unsafe { &*(ace_ptr.cast::<AccessAllowedAce>()) };
            if (allow.mask & WRITE_MASK) != 0 {
                let sid: Psid = (&raw const allow.sid_start).cast_mut().cast();
                if is_root_sid(sid) {
                    has_root_writer = true;
                } else {
                    return false;
                }
            }
        } else if header.ace_type != ACCESS_DENIED_ACE_TYPE {
            // 遇到未知类型的允许型 ACE 保守视为非管理员独占。
            return false;
        }
    }
    has_root_writer
}

/// 归服务账户（如 `IIS_IUSRS`、`NETWORK SERVICE`、普通 `NT SERVICE\*`）所有的目录。
pub fn is_of_service(dir: &Path) -> bool {
    let Some(info) = query_security(dir, OWNER_SECURITY_INFORMATION) else { return false };
    is_service_sid(info.owner)
}

/// 归当前用户自己或管理员所有，且不允许其他普通账户（如 `Authenticated Users`、`Users`、`Everyone` 或其他用户）写入的目录。
pub fn is_ours(dir: &Path) -> bool {
    let Some(info) = query_security(dir, OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION) else {
        return false;
    };
    if info.dacl.is_null() || (!is_current_user_sid(info.owner) && !is_root_sid(info.owner)) {
        return false;
    }
    // SAFETY: `info.dacl` 在 `info._guard` 存活期间有效。
    let count = unsafe { (*info.dacl).ace_count } as u32;
    let mut has_own_writer = false;
    for i in 0..count {
        let mut ace_ptr: *mut c_void = null_mut();
        // SAFETY: `0 <= i < ace_count`。
        if unsafe { GetAce(info.dacl.cast(), i, &mut ace_ptr) } == 0 || ace_ptr.is_null() {
            return false;
        }
        // SAFETY: 所有 ACE 头部均为 `AceHeader`。
        let header = unsafe { &*(ace_ptr.cast::<AceHeader>()) };
        if (header.ace_flags & INHERIT_ONLY_ACE) != 0 {
            continue;
        }
        if header.ace_type == ACCESS_ALLOWED_ACE_TYPE {
            // SAFETY: `ACCESS_ALLOWED_ACE_TYPE` 对应 `AccessAllowedAce` 布局。
            let allow = unsafe { &*(ace_ptr.cast::<AccessAllowedAce>()) };
            if (allow.mask & WRITE_MASK) != 0 {
                let sid: Psid = (&raw const allow.sid_start).cast_mut().cast();
                if is_current_user_sid(sid) || is_root_sid(sid) {
                    has_own_writer = true;
                } else {
                    return false;
                }
            }
        } else if header.ace_type != ACCESS_DENIED_ACE_TYPE {
            return false;
        }
    }
    has_own_writer
}

/// 其他账户也能读取与执行的路径。
pub fn open_to_all(path: &Path) -> bool {
    let Some(info) = query_security(path, DACL_SECURITY_INFORMATION) else {
        return false;
    };
    if info.dacl.is_null() {
        return true;
    }
    let read_bits = FILE_READ_DATA | GENERIC_READ | GENERIC_ALL;
    let exec_bits = FILE_EXECUTE | GENERIC_EXECUTE | GENERIC_ALL;
    // SAFETY: `info.dacl` 在 `info._guard` 存活期间有效。
    let count = unsafe { (*info.dacl).ace_count } as u32;
    let mut denied: Vec<AlignedSid> = Vec::new();
    for i in 0..count {
        let mut ace_ptr: *mut c_void = null_mut();
        // SAFETY: `0 <= i < ace_count`。
        if unsafe { GetAce(info.dacl.cast(), i, &mut ace_ptr) } == 0 || ace_ptr.is_null() {
            break;
        }
        // SAFETY: 所有 ACE 头部均为 `AceHeader`。
        let header = unsafe { &*(ace_ptr.cast::<AceHeader>()) };
        if (header.ace_flags & INHERIT_ONLY_ACE) != 0 {
            continue;
        }
        if header.ace_type == ACCESS_DENIED_ACE_TYPE {
            // SAFETY: `ACCESS_DENIED_ACE_TYPE` 与 `AccessAllowedAce` 偏移一致。
            let deny = unsafe { &*(ace_ptr.cast::<AccessAllowedAce>()) };
            let sid: Psid = (&raw const deny.sid_start).cast_mut().cast();
            if is_broad_sid(sid)
                && ((deny.mask & read_bits) != 0 || (deny.mask & exec_bits) != 0)
                && let Some(copy) = AlignedSid::from_psid(sid)
            {
                denied.push(copy);
            }
        } else if header.ace_type == ACCESS_ALLOWED_ACE_TYPE {
            // SAFETY: `ACCESS_ALLOWED_ACE_TYPE` 对应 `AccessAllowedAce` 布局。
            let allow = unsafe { &*(ace_ptr.cast::<AccessAllowedAce>()) };
            let sid: Psid = (&raw const allow.sid_start).cast_mut().cast();
            let has_read = (allow.mask & read_bits) != 0;
            let has_exec = (allow.mask & exec_bits) != 0;
            if is_broad_sid(sid) && has_read && has_exec && !denied.iter().any(|d| sid_equal(d.as_psid(), sid)) {
                return true;
            }
        }
    }
    false
}

fn path_starts_with_ci(path: &Path, base: &Path) -> bool {
    let mut p_iter = path.components();
    for b_comp in base.components() {
        let Some(p_comp) = p_iter.next() else { return false };
        if !p_comp.as_os_str().eq_ignore_ascii_case(b_comp.as_os_str()) {
            return false;
        }
    }
    true
}

fn strip_prefix_ci<'a>(path: &'a Path, base: &Path) -> Option<Vec<&'a OsStr>> {
    let mut p_iter = path.components();
    for b_comp in base.components() {
        let p_comp = p_iter.next()?;
        if !p_comp.as_os_str().eq_ignore_ascii_case(b_comp.as_os_str()) {
            return None;
        }
    }
    Some(p_iter.map(|c| c.as_os_str()).collect())
}

fn lookup_user_account_name(sid: Psid) -> Option<String> {
    if is_current_user_sid(sid) || is_root_sid(sid) || is_service_sid(sid) || is_broad_sid(sid) {
        return None;
    }
    let mut name_len = 0u32;
    let mut domain_len = 0u32;
    let mut sid_use = 0u32;
    // SAFETY: 首次传空缓冲区查询账户名和域名长度。
    unsafe {
        _ = LookupAccountSidW(null(), sid, null_mut(), &mut name_len, null_mut(), &mut domain_len, &mut sid_use);
    }
    if name_len == 0 {
        return None;
    }
    let mut name_buf = vec![0u16; name_len as usize];
    let mut domain_buf = vec![0u16; domain_len.max(1) as usize];
    // SAFETY: 缓冲区按首次返回长度分配。
    let ok = unsafe {
        LookupAccountSidW(
            null(),
            sid,
            name_buf.as_mut_ptr(),
            &mut name_len,
            domain_buf.as_mut_ptr(),
            &mut domain_len,
            &mut sid_use,
        )
    };
    // `SidTypeUser == 1`：排除内置别名组、知名组与系统虚拟主体。
    if ok == 0 || sid_use != 1 {
        return None;
    }
    let name = from_wide_nul(&name_buf).to_string_lossy().into_owned();
    (!name.is_empty()).then_some(name)
}

/// 路径属于本机哪个其他普通用户；`home_only` 时只看是否位于其他用户的 `C:\Users\<name>` 下。
pub fn other_user(path: &Path, home_only: bool) -> Option<String> {
    // 展开 8.3 短路径（如 `ADMINI~1` -> `Administrator`）后再比较，防止把自己的 `%TEMP%` 误判成他人家目录。
    let real = super::fs::real_path(path);
    let my_home = home_dir().map(|h| super::fs::real_path(&h));
    if let Some(home) = &my_home
        && path_starts_with_ci(&real, home)
    {
        return None;
    }
    let mut profile_roots = Vec::with_capacity(2);
    if let Some(parent) = my_home.as_ref().and_then(|h| h.parent()) {
        profile_roots.push(parent.to_path_buf());
    }
    let sys_drive_users = windows_dir()
        .components()
        .next()
        .map(|c| PathBuf::from(format!(r"{}\Users", c.as_os_str().to_string_lossy())))
        .unwrap_or_else(|| PathBuf::from(r"C:\Users"));
    if !profile_roots.iter().any(|r| r.as_os_str().eq_ignore_ascii_case(sys_drive_users.as_os_str())) {
        profile_roots.push(sys_drive_users);
    }

    const SHARED_PROFILES: &[&str] = &["Public", "Default", "Default User", "All Users", "desktop.ini"];
    for users_root in &profile_roots {
        if let Some(rest) = strip_prefix_ci(&real, users_root)
            && let Some(first) = rest.first().and_then(|s| s.to_str())
        {
            if SHARED_PROFILES.iter().any(|s| first.eq_ignore_ascii_case(s)) {
                continue;
            }
            if let Some(home) = &my_home {
                let candidate_home = super::fs::real_path(&users_root.join(first));
                if path_starts_with_ci(&candidate_home, home) && path_starts_with_ci(home, &candidate_home) {
                    continue;
                }
            }
            return Some(first.to_owned());
        }
    }

    if !home_only && let Some(info) = query_security(&real, OWNER_SECURITY_INFORMATION) {
        return lookup_user_account_name(info.owner);
    }
    None
}

/// 猜不出来的一串字符，32 个十六进制数字。
pub fn random() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    // SAFETY: `bytes` 为 16 字节可写栈数组，使用系统首选密码学随机数源。
    let status =
        unsafe { BCryptGenRandom(null_mut(), bytes.as_mut_ptr(), bytes.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    if status < 0 {
        return Err(io::Error::other(format!("BCryptGenRandom 失败：{status:#x}")));
    }
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn decode_tcp_port(raw_port: u32) -> u16 {
    u16::from_be((raw_port & 0xFFFF) as u16)
}

fn normalize_v4(addr: SocketAddr) -> Option<SocketAddrV4> {
    match addr {
        SocketAddr::V4(v4) => Some(v4),
        SocketAddr::V6(v6) => v6.ip().to_ipv4_mapped().map(|ip| SocketAddrV4::new(ip, v6.port())),
    }
}

fn find_tcp4_owner_pid(server: SocketAddrV4, client: SocketAddrV4) -> Option<u32> {
    let mut size = 0u32;
    // SAFETY: 首次传空缓冲区探测 IPv4 TCP 表字节大小。
    let mut code = unsafe { GetExtendedTcpTable(null_mut(), &mut size, 0, AF_INET, TCP_TABLE_OWNER_PID_ALL, 0) };
    for _ in 0..6 {
        if code != ERROR_INSUFFICIENT_BUFFER || size == 0 {
            break;
        }
        let alloc = (size as usize + 4096).div_ceil(4);
        let mut buf = vec![0u32; alloc];
        size = (buf.len() * 4) as u32;
        // SAFETY: `buf` 按 4 字节对齐且容量为 `size` 字节。
        code =
            unsafe { GetExtendedTcpTable(buf.as_mut_ptr().cast(), &mut size, 0, AF_INET, TCP_TABLE_OWNER_PID_ALL, 0) };
        if code == ERROR_SUCCESS {
            let count = *buf.first()? as usize;
            let bytes_avail = (buf.len() * 4).saturating_sub(4);
            let max_rows = bytes_avail / size_of::<MibTcpRowOwnerPid>();
            // SAFETY: 紧跟 `dwNumEntries` 之后连续存放 `MibTcpRowOwnerPid` 数组。
            let rows = unsafe {
                std::slice::from_raw_parts(buf.as_ptr().add(1).cast::<MibTcpRowOwnerPid>(), count.min(max_rows))
            };
            for row in rows {
                if row.dw_state == MIB_TCP_STATE_LISTEN {
                    continue;
                }
                let local_ip = Ipv4Addr::from(row.dw_local_addr.to_ne_bytes());
                let local_port = decode_tcp_port(row.dw_local_port);
                let remote_ip = Ipv4Addr::from(row.dw_remote_addr.to_ne_bytes());
                let remote_port = decode_tcp_port(row.dw_remote_port);
                if local_ip == *client.ip()
                    && local_port == client.port()
                    && remote_ip == *server.ip()
                    && remote_port == server.port()
                {
                    return Some(row.dw_owning_pid);
                }
            }
            return None;
        }
    }
    None
}

fn find_tcp6_owner_pid(server: SocketAddrV6, client: SocketAddrV6) -> Option<u32> {
    let mut size = 0u32;
    // SAFETY: 首次传空缓冲区探测 IPv6 TCP 表字节大小。
    let mut code = unsafe { GetExtendedTcpTable(null_mut(), &mut size, 0, AF_INET6, TCP_TABLE_OWNER_PID_ALL, 0) };
    for _ in 0..6 {
        if code != ERROR_INSUFFICIENT_BUFFER || size == 0 {
            break;
        }
        let alloc = (size as usize + 4096).div_ceil(4);
        let mut buf = vec![0u32; alloc];
        size = (buf.len() * 4) as u32;
        // SAFETY: `buf` 按 4 字节对齐且容量为 `size` 字节。
        code =
            unsafe { GetExtendedTcpTable(buf.as_mut_ptr().cast(), &mut size, 0, AF_INET6, TCP_TABLE_OWNER_PID_ALL, 0) };
        if code == ERROR_SUCCESS {
            let count = *buf.first()? as usize;
            let bytes_avail = (buf.len() * 4).saturating_sub(4);
            let max_rows = bytes_avail / size_of::<MibTcp6RowOwnerPid>();
            // SAFETY: 紧跟 `dwNumEntries` 之后连续存放 `MibTcp6RowOwnerPid` 数组。
            let rows = unsafe {
                std::slice::from_raw_parts(buf.as_ptr().add(1).cast::<MibTcp6RowOwnerPid>(), count.min(max_rows))
            };
            for row in rows {
                if row.dw_state == MIB_TCP_STATE_LISTEN {
                    continue;
                }
                let local_ip = Ipv6Addr::from(row.uc_local_addr);
                let local_port = decode_tcp_port(row.dw_local_port);
                let remote_ip = Ipv6Addr::from(row.uc_remote_addr);
                let remote_port = decode_tcp_port(row.dw_remote_port);
                if local_ip == *client.ip()
                    && local_port == client.port()
                    && remote_ip == *server.ip()
                    && remote_port == server.port()
                {
                    return Some(row.dw_owning_pid);
                }
            }
            return None;
        }
    }
    None
}

/// 查指定 PID 对应的用户标识；无法打开进程（含 `ERROR_ACCESS_DENIED (5)`）或 SID 与当前用户不同，一律 Fail-Closed 返回 `u32::MAX`。
fn pid_owner_uid(pid: u32) -> u32 {
    if pid == 0 {
        return u32::MAX;
    }
    // SAFETY: 仅请求最低限度的 `PROCESS_QUERY_LIMITED_INFORMATION`。
    let raw_proc = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    let Some(proc_handle) = OwnedHandle::new(raw_proc) else {
        let _err = unsafe { GetLastError() };
        return u32::MAX;
    };
    let Some(peer_sid) = process_token_sid(proc_handle.raw()) else {
        return u32::MAX;
    };
    if is_current_user_sid(peer_sid.as_psid()) { euid() } else { u32::MAX }
}

/// 本机回环连接的另一端进程属于哪个用户。
///
/// 安全约束（Fail-Closed）：只要在 TCP 表中定位到对端连接，凡 `OpenProcess` 返回 `ERROR_ACCESS_DENIED (5)`、
/// 无法读取令牌或 SID 与当前用户不一致，一律返回 `Some(u32::MAX)` 拒绝放行。
pub fn peer_uid(server: SocketAddr, client: SocketAddr) -> Option<u32> {
    let pid = match (server, client) {
        (SocketAddr::V6(s6), SocketAddr::V6(c6)) => find_tcp6_owner_pid(s6, c6).or_else(|| {
            normalize_v4(server).zip(normalize_v4(client)).and_then(|(s4, c4)| find_tcp4_owner_pid(s4, c4))
        }),
        _ => normalize_v4(server).zip(normalize_v4(client)).and_then(|(s4, c4)| find_tcp4_owner_pid(s4, c4)),
    }?;
    Some(pid_owner_uid(pid))
}

/// 当前会话是否有交互式桌面可供打开浏览器。
pub fn has_desktop() -> bool {
    if super::env("SSH_CONNECTION").is_some() || super::env("SSH_CLIENT").is_some() {
        return false;
    }
    let mut session_id = 0u32;
    // SAFETY: 查询当前进程所属会话编号；Session 0 为服务隔离会话，无用户桌面。
    if unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session_id) } == 0 || session_id == 0 {
        return false;
    }
    // SAFETY: `GetProcessWindowStation` 返回的窗口站句柄归进程所有，不可调用 `CloseWindowStation`。
    let hwinsta = unsafe { GetProcessWindowStation() };
    if hwinsta.is_null() {
        return false;
    }
    let mut flags = UserObjectFlags { f_inherit: 0, f_reserved: 0, dw_flags: 0 };
    let mut needed = 0u32;
    // SAFETY: `flags` 结构对应 `UOI_FLAGS`。
    let ok = unsafe {
        GetUserObjectInformationW(
            hwinsta,
            UOI_FLAGS,
            (&raw mut flags).cast(),
            size_of::<UserObjectFlags>() as u32,
            &mut needed,
        )
    };
    ok != 0 && (flags.dw_flags & WSF_VISIBLE) != 0
}

fn is_valid_loopback_http_url(url: &str) -> bool {
    if url.bytes().any(|b| b.is_ascii_control() || b == b' ' || b == b'"') {
        return false;
    }
    let Some(rest) = url.strip_prefix("http://127.0.0.1:").or_else(|| url.strip_prefix("http://[::1]:")) else {
        return false;
    };
    // 端口号之后只能紧跟 `/`、`?`、`#` 或字符串结尾，防止 `http://127.0.0.1:80@evil.com` 绕过前缀校验。
    let port_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    if port_len == 0 || port_len > 5 {
        return false;
    }
    let Ok(port) = rest[..port_len].parse::<u16>() else { return false };
    if port == 0 {
        return false;
    }
    matches!(rest.as_bytes().get(port_len), None | Some(b'/' | b'?' | b'#'))
}

/// 用系统默认浏览器打开本机回环网址。
pub fn browse(url: &str) -> bool {
    if !is_valid_loopback_http_url(url) || !has_desktop() {
        return false;
    }
    let (Some(op), Some(target)) = (to_wide(OsStr::new("open")), to_wide(OsStr::new(url))) else {
        return false;
    };
    // SAFETY: `op` 与 `target` 均为 NUL 结尾宽字符串，返回值 > 32 表示成功启动默认浏览器。
    let code = unsafe { ShellExecuteW(null_mut(), op.as_ptr(), target.as_ptr(), null(), null(), SW_SHOWNORMAL) };
    code > 32
}

/// 是否由资源管理器双击直接启动。
///
/// 必须同时满足 `GetConsoleProcessList == 1`、`GetConsoleWindow() != NULL` 且 `GetConsoleMode(stdout) != 0`，
/// 防止将后台 `CREATE_NO_WINDOW` 无参调用误判为双击。
pub fn is_double_clicked() -> bool {
    let mut pids = [0u32; 2];
    // SAFETY: 传入容量为 2 的进程数组，独立启动的控制台仅含自身 1 个进程。
    let count = unsafe { GetConsoleProcessList(pids.as_mut_ptr(), pids.len() as u32) };
    if count != 1 {
        return false;
    }
    // SAFETY: 无参数查询控制台窗口句柄。
    let hwnd = unsafe { GetConsoleWindow() };
    if hwnd.is_null() {
        return false;
    }
    // SAFETY: 检查标准输出是否为有效控制台屏幕缓冲区而非重定向管道/空设备。
    let h_out = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    if h_out.is_null() || h_out == INVALID_HANDLE_VALUE {
        return false;
    }
    let mut mode = 0u32;
    // SAFETY: `h_out` 非空，若不是真控制台句柄则 `GetConsoleMode` 返回 0。
    unsafe { GetConsoleMode(h_out, &mut mode) != 0 }
}

/// 双击启动转入 `codamend open` 时释放控制台，使 Windows Terminal / `conhost` 窗口立即自动关闭。
pub fn hide_console_window() {
    // SAFETY: 释放当前进程关联的控制台，后续标准库输出在无控制台下仍安全降级。
    unsafe { _ = FreeConsole() };
}

pub(crate) fn query_process_image(pid: u32) -> Option<PathBuf> {
    // SAFETY: 请求 `PROCESS_QUERY_LIMITED_INFORMATION` 以查询父进程完整镜像路径。
    let raw_proc = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    let proc_handle = OwnedHandle::new(raw_proc)?;
    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: `buf` 具备 `len` 个 `u16` 的可写空间。
    if unsafe { QueryFullProcessImageNameW(proc_handle.raw(), 0, buf.as_mut_ptr(), &mut len) } != 0 && len > 0 {
        return Some(PathBuf::from(OsString::from_wide(&buf[..len as usize])));
    }
    None
}

/// 全系统进程快照：(进程号, 父进程号, 程序文件名)。
pub(crate) fn snapshot_processes() -> Option<Vec<(u32, u32, OsString)>> {
    // SAFETY: 创建全系统进程快照，句柄由 `OwnedHandle` 关闭。
    let raw_snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    let snap = OwnedHandle::new(raw_snap)?;
    let mut entry = ProcessEntry32W {
        dw_size: size_of::<ProcessEntry32W>() as u32,
        cnt_usage: 0,
        th32_process_id: 0,
        th32_default_heap_id: 0,
        th32_module_id: 0,
        cnt_threads: 0,
        th32_parent_process_id: 0,
        pc_pri_class_base: 0,
        dw_flags: 0,
        sz_exe_file: [0u16; MAX_PATH],
    };
    let mut out = Vec::new();
    // SAFETY: `entry.dw_size` 已初始化为 `ProcessEntry32W` 精确大小。
    let mut more = unsafe { Process32FirstW(snap.raw(), (&raw mut entry).cast()) } != 0;
    while more {
        out.push((entry.th32_process_id, entry.th32_parent_process_id, from_wide_nul(&entry.sz_exe_file)));
        // SAFETY: 继续枚举快照中的下一条进程记录。
        more = unsafe { Process32NextW(snap.raw(), (&raw mut entry).cast()) } != 0;
    }
    Some(out)
}

/// 启动本进程的父进程可执行文件与参数。
pub fn parent() -> Option<(PathBuf, Vec<String>)> {
    let procs = snapshot_processes()?;
    // SAFETY: 无参数查询当前进程号。
    let me = unsafe { GetCurrentProcessId() };
    let ppid = procs.iter().find(|(pid, ..)| *pid == me)?.1;
    if ppid == 0 {
        return None;
    }
    // 打不开父进程（别的账户、受保护进程）时，退回快照里父进程自己的那一条，只有文件名。
    let exe = query_process_image(ppid).or_else(|| {
        let name = &procs.iter().find(|(pid, ..)| *pid == ppid)?.2;
        (!name.is_empty()).then(|| PathBuf::from(name))
    })?;
    let arg0 = exe.display().to_string();
    Some((exe, vec![arg0]))
}

fn filetime_to_u64(ft: FileTime) -> u64 {
    ((ft.dw_high_date_time as u64) << 32) | (ft.dw_low_date_time as u64)
}

#[derive(Clone, Copy)]
struct CpuSample {
    idle: u64,
    total: u64,
}

fn sample_cpu() -> Option<CpuSample> {
    let mut idle = FileTime::default();
    let mut kernel = FileTime::default();
    let mut user = FileTime::default();
    // SAFETY: 传入三个有效 `FileTime` 指针；Windows 的 `kernel` 已包含 `idle`。
    if unsafe { GetSystemTimes(&raw mut idle, &raw mut kernel, &raw mut user) } == 0 {
        return None;
    }
    let idle_ticks = filetime_to_u64(idle);
    let total_ticks = filetime_to_u64(kernel).saturating_add(filetime_to_u64(user));
    Some(CpuSample { idle: idle_ticks, total: total_ticks })
}

/// 根据执行窗口内的 CPU 繁忙率将超时放宽 1~5 倍，与 `unix.rs` 的 `crowding` 保持一致。
fn crowding_since(start_cpu: Option<CpuSample>) -> f64 {
    let (Some(t0), Some(t1)) = (start_cpu, sample_cpu()) else { return 1.0 };
    let d_total = t1.total.saturating_sub(t0.total);
    if d_total == 0 {
        return 1.0;
    }
    let d_idle = t1.idle.saturating_sub(t0.idle).min(d_total);
    let busy = (d_total - d_idle) as f64 / d_total as f64;
    if busy <= 0.5 { 1.0 } else { (1.0 + (busy - 0.5) * 8.0).clamp(1.0, 5.0) }
}

fn create_kill_job() -> Option<OwnedHandle> {
    // SAFETY: 创建匿名作业对象以统一托管子进程生命周期。
    let raw_job = unsafe { CreateJobObjectW(null_mut(), null()) };
    let job = OwnedHandle::new(raw_job)?;
    let mut info = JobObjectExtendedLimitInformation::default();
    // 用 BREAKAWAY_OK 而非 SILENT_BREAKAWAY_OK：后者会让子进程派生的所有孙进程自动脱离作业对象，
    // 导致超时 TerminateJobObject 或主进程退出关闭句柄时无法清理孙进程树。
    info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
    // SAFETY: `info` 与 `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` 大小布局完全一致。
    let ok = unsafe {
        SetInformationJobObject(
            job.raw(),
            JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
            (&raw const info).cast(),
            size_of::<JobObjectExtendedLimitInformation>() as u32,
        )
    };
    (ok != 0).then_some(job)
}

fn wait_job_empty(job: &OwnedHandle) {
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        let mut acc = JobObjectBasicAccountingInformation::default();
        let mut ret = 0u32;
        // SAFETY: 查询作业对象内尚存的活跃进程数，确保文件句柄已全部释放。
        let ok = unsafe {
            QueryInformationJobObject(
                job.raw(),
                JOB_OBJECT_BASIC_ACCOUNTING_INFORMATION_CLASS,
                (&raw mut acc).cast(),
                size_of::<JobObjectBasicAccountingInformation>() as u32,
                &mut ret,
            )
        };
        if ok == 0 || acc.active_processes == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// 兜底清理已脱离作业对象的后代进程树，确保超时后不留孤儿进程。
fn kill_descendant_tree(root_pid: u32) {
    let Some(procs) = snapshot_processes() else { return };
    let pairs: Vec<(u32, u32)> = procs.into_iter().map(|(pid, ppid, _)| (pid, ppid)).collect();
    let mut tree = HashSet::from([root_pid]);
    let mut grew = true;
    while grew {
        grew = false;
        for &(pid, ppid) in &pairs {
            if pid != 0 && tree.contains(&ppid) && tree.insert(pid) {
                grew = true;
            }
        }
    }
    tree.remove(&root_pid);
    for pid in tree {
        // `PROCESS_TERMINATE (0x0001) | SYNCHRONIZE (0x0010_0000)`
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn TerminateProcess(process: Handle, exit_code: u32) -> i32;
            fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
        }
        // SAFETY: 仅终止并等待本次 `capture_within` 超时子进程派生的后代进程结束。
        let raw_p = unsafe { OpenProcess(0x0010_0001, 0, pid) };
        if let Some(h) = OwnedHandle::new(raw_p) {
            unsafe {
                _ = TerminateProcess(h.raw(), 1);
                _ = WaitForSingleObject(h.raw(), 500);
            }
        }
    }
}

fn run_in_job(cmd: &mut Command, timeout: Duration) -> Result<(ExitStatus, Duration), String> {
    let failed = |e: io::Error| format!("无法启动：{e}");
    let job = create_kill_job();
    let cpu0 = sample_cpu();
    // 强制附加 CREATE_NO_WINDOW，防止双击释放控制台后后台探测弹出几十个黑窗口。
    cmd.creation_flags(CREATE_NO_WINDOW);
    let start = Instant::now();
    let spawn_res = cmd.spawn();
    // 立即卸掉 `Command` 内部持有的输出文件句柄，否则子进程结束后临时目录在 Windows 上因句柄未关无法删净。
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = spawn_res.map_err(failed)?;
    let root_pid = child.id();
    if let Some(ref j) = job {
        // SAFETY: `child.as_raw_handle()` 在 `child` 存活期间有效。
        unsafe { _ = AssignProcessToJobObject(j.raw(), child.as_raw_handle()) };
    }
    loop {
        let late = start.elapsed() > timeout;
        match child.try_wait().map_err(failed)? {
            Some(status) => {
                let elapsed = start.elapsed();
                if let Some(j) = job {
                    // 清理启动脚本可能留在后台占着输出文件句柄的附属进程。
                    unsafe { _ = TerminateJobObject(j.raw(), 0) };
                    wait_job_empty(&j);
                }
                return Ok((status, elapsed));
            }
            None if super::process::stopped() || (late && start.elapsed() > timeout.mul_f64(crowding_since(cpu0))) => {
                if let Some(ref j) = job {
                    // SAFETY: 超时终止整个作业对象。
                    unsafe { _ = TerminateJobObject(j.raw(), 1) };
                }
                kill_descendant_tree(root_pid);
                let _ = child.kill();
                let _ = child.wait();
                if let Some(ref j) = job {
                    wait_job_empty(j);
                }
                return Err(format!("等了 {} 秒没有响应", start.elapsed().as_secs()));
            }
            None => std::thread::sleep(Duration::from_millis(if late { 100 } else { 2 })),
        }
    }
}

/// 在独立作业对象中运行命令并带超时收集输出。
pub fn capture(cmd: &mut Command) -> Result<Captured, String> {
    capture_within(cmd, PATIENCE)
}

/// 指定时限的 `capture`，超时连同整个子进程树一并终止，CPU 繁忙时自动放宽时限。
pub fn capture_within(cmd: &mut Command, timeout: Duration) -> Result<Captured, String> {
    let failed = |e: io::Error| format!("无法启动：{e}");
    let dir = super::fs::temp_dir("run");
    let result = (|| {
        let (out, err) = (dir.join("out"), dir.join("err"));
        cmd.stdin(Stdio::null());
        cmd.stdout(fs::File::create(&out).map_err(failed)?).stderr(fs::File::create(&err).map_err(failed)?);
        let (status, elapsed) = run_in_job(cmd, timeout)?;
        let read = |p: &Path| fs::read(p).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        Ok(Captured { ok: status.success(), stdout: read(&out), stderr: read(&err), elapsed })
    })();
    let _ = fs::remove_dir_all(&dir);
    result
}

/// 需要管理员权限的命令前缀提示（Windows 无通用无交互 sudo，留空并由提权流程或明确文案处理）。
pub fn sudo() -> &'static str {
    ""
}

/// 当前用户的默认命令行 shell。
pub fn login_shell() -> PathBuf {
    let ps = system_dir().join(r"WindowsPowerShell\v1.0\powershell.exe");
    if ps.is_file() {
        return ps;
    }
    if let Some(comspec) = super::env("COMSPEC").map(PathBuf::from).filter(|p| p.is_absolute() && p.is_file()) {
        return comspec;
    }
    system_dir().join("cmd.exe")
}

fn token_profile_dir() -> Option<PathBuf> {
    let mut raw_token: Handle = null_mut();
    // SAFETY: 打开当前进程令牌以读取系统登记的用户配置目录。
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) } == 0 {
        return None;
    }
    let token = OwnedHandle::new(raw_token)?;
    let mut size = 0u32;
    // SAFETY: 首次传空指针获取所需 `WCHAR` 数量（含结尾 NUL）。
    unsafe { _ = GetUserProfileDirectoryW(token.raw(), null_mut(), &mut size) };
    if size == 0 {
        return None;
    }
    let mut buf = vec![0u16; size as usize];
    // SAFETY: `buf` 长度与 `size` 一致。
    if unsafe { GetUserProfileDirectoryW(token.raw(), buf.as_mut_ptr(), &mut size) } == 0 {
        return None;
    }
    Some(PathBuf::from(from_wide_nul(&buf))).filter(|p| p.is_absolute())
}

/// 当前用户的家目录（优先 `USERPROFILE` / `HOME`，环境变量被清空时回退查进程令牌 `GetUserProfileDirectoryW`）。
pub fn home_dir() -> Option<PathBuf> {
    super::env("USERPROFILE")
        .or_else(|| super::env("HOME"))
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(token_profile_dir)
}

/// 是否为本地盘符绝对路径（如 `C:\...` 或 `\\?\C:\...`），拒绝 UNC 网络路径（`\\server\share`、`\\?\UNC\...`）、设备路径与相对路径。
pub fn is_local_drive_path(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    let mut comps = path.components();
    matches!(
        (comps.next(), comps.next()),
        (Some(Component::Prefix(p)), Some(Component::RootDir))
            if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
    )
}

/// `home` 是否确为当前进程令牌所属账户的真实系统家目录（且未启用 `CODAMEND_TEST_REG_ROOT` 注册表隔离）。
///
/// 单测或沙盒重定向 `USERPROFILE` / `CODAMEND_TEST_REG_ROOT` 时返回 `false`，防止越界读取宿主机真实“文档”目录或全盘驱动器。
pub fn is_real_profile_home(home: &Path) -> bool {
    if super::env(crate::win::registry::ENV_TEST_REG_ROOT).is_some() {
        return false;
    }
    token_profile_dir().is_some_and(|real| {
        crate::win::vars::normalize_win_path(&super::fs::real_path(&real).display().to_string())
            == crate::win::vars::normalize_win_path(&super::fs::real_path(home).display().to_string())
    })
}

fn logical_drives_with_type() -> Vec<(PathBuf, u32)> {
    // SAFETY: 传 0 探测所有逻辑盘符字符串总长度。
    let needed = unsafe { GetLogicalDriveStringsW(0, null_mut()) } as usize;
    if needed == 0 {
        return Vec::new();
    }
    let mut buf = vec![0u16; needed + 2];
    // SAFETY: `buf` 足够容纳双 NUL 结尾的盘符列表。
    let written = unsafe { GetLogicalDriveStringsW(buf.len() as u32, buf.as_mut_ptr()) } as usize;
    if written == 0 || written >= buf.len() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for slice in buf[..written].split(|&c| c == 0).filter(|s| !s.is_empty()) {
        let mut root_wide = Vec::with_capacity(slice.len() + 1);
        root_wide.extend_from_slice(slice);
        root_wide.push(0);
        // SAFETY: `root_wide` 为以 NUL 结尾的盘符根路径（如 `C:\`）。
        let kind = unsafe { GetDriveTypeW(root_wide.as_ptr()) };
        out.push((PathBuf::from(OsString::from_wide(slice)), kind));
    }
    out
}

/// 列举本机所有本地固定磁盘的根目录（如 `C:\`、`D:\`）。
pub fn local_fixed_drives() -> Vec<PathBuf> {
    logical_drives_with_type().into_iter().filter(|(_, kind)| *kind == DRIVE_FIXED).map(|(root, _)| root).collect()
}

/// 不属于本机固定磁盘的挂载目录（网络映射盘、可移动盘、光驱等），全盘扫描时跳过。
pub fn foreign_mounts() -> HashSet<PathBuf> {
    logical_drives_with_type().into_iter().filter(|(_, kind)| *kind != DRIVE_FIXED).map(|(root, _)| root).collect()
}

/// 扫描未覆盖但可能放着用户项目的远程/网络盘列表。
pub fn remote_mounts() -> Vec<PathBuf> {
    logical_drives_with_type().into_iter().filter(|(_, kind)| *kind == DRIVE_REMOTE).map(|(root, _)| root).collect()
}

/// 本地时间，形如 `20261224-163012`，用作记录编号。
pub fn stamp() -> String {
    let mut st = SystemTime::default();
    // SAFETY: `GetLocalTime` 总是成功写入本地日历时间。
    unsafe { GetLocalTime(&raw mut st) };
    format!("{:04}{:02}{:02}-{:02}{:02}{:02}", st.w_year, st.w_month, st.w_day, st.w_hour, st.w_minute, st.w_second)
}

fn is_device_or_pipe_path(path: &Path) -> bool {
    let text = path.as_os_str().to_string_lossy();
    let lower = text.to_ascii_lowercase();
    if lower.starts_with(r"\\.\") || lower.starts_with(r"\\?\pipe\") || lower.starts_with("//./") {
        return true;
    }
    let Some(stem) = path.file_stem().and_then(OsStr::to_str) else { return false };
    let up = stem.to_ascii_uppercase();
    matches!(
        up.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "CONIN$"
            | "CONOUT$"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// 解析 `0x8000001B` (`IO_REPARSE_TAG_APPEXECLINK`)，返回 `(PackageId, AppUserModelId, TargetExe)`。
fn read_app_exec_link(path: &Path) -> Option<(String, String, PathBuf)> {
    let wide = to_wide_path(path)?;
    // SAFETY: 以 0 访问权限加 `FILE_FLAG_OPEN_REPARSE_POINT` 打开重解析点本身，不触发商店重定向或文件锁定。
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0,
            FILE_SHARE_ALL,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
            null_mut(),
        )
    };
    let handle = OwnedHandle::new(raw)?;
    let mut buf = vec![0u8; 16 * 1024];
    let mut returned = 0u32;
    // SAFETY: 读取重解析点原始数据至 `buf`。
    let ok = unsafe {
        DeviceIoControl(
            handle.raw(),
            FSCTL_GET_REPARSE_POINT,
            null(),
            0,
            buf.as_mut_ptr().cast(),
            buf.len() as u32,
            &mut returned,
            null_mut(),
        )
    };
    if ok == 0 || (returned as usize) < 12 {
        return None;
    }
    let data = &buf[..returned as usize];
    let tag = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    if tag != IO_REPARSE_TAG_APPEXECLINK {
        return None;
    }
    let data_len = u16::from_le_bytes([data[4], data[5]]) as usize;
    let payload = data.get(8..8 + data_len.min(data.len().saturating_sub(8)))?;
    if payload.len() < 4 {
        return None;
    }
    let version = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
    if version != 3 {
        return None;
    }
    let utf16_bytes = &payload[4..];
    let mut words = Vec::with_capacity(utf16_bytes.len() / 2);
    for &[lo, hi] in utf16_bytes.as_chunks::<2>().0 {
        words.push(u16::from_le_bytes([lo, hi]));
    }
    let mut strings = words.split(|&c| c == 0);
    let pkg_id = OsString::from_wide(strings.next()?).to_string_lossy().into_owned();
    let aumid = OsString::from_wide(strings.next()?).to_string_lossy().into_owned();
    let target = PathBuf::from(OsString::from_wide(strings.next()?));
    (!target.as_os_str().is_empty()).then_some((pkg_id, aumid, target))
}

fn read_exact_at(handle: Handle, offset: u64, out: &mut [u8]) -> bool {
    // SAFETY: `handle` 为有效磁盘文件句柄，先移动文件指针再精确读取 `out.len()` 字节。
    unsafe {
        if SetFilePointerEx(handle, offset as i64, null_mut(), FILE_BEGIN) == 0 {
            return false;
        }
        let mut total = 0usize;
        while total < out.len() {
            let mut got = 0u32;
            let remain = (out.len() - total) as u32;
            if ReadFile(handle, out[total..].as_mut_ptr(), remain, &mut got, null_mut()) == 0 || got == 0 {
                return false;
            }
            total += got as usize;
        }
        true
    }
}

fn binary_arch_depth(path: &Path, depth: u8) -> Option<String> {
    if depth > 2 || is_device_or_pipe_path(path) {
        return None;
    }
    // 属性也用扩展宽路径读：`LongPathsEnabled = 0` 时标准库取元数据遇到超长路径会直接失败。
    let wide = to_wide_path(path)?;
    // SAFETY: `wide` 以 NUL 结尾；不跟随重解析点，读到的是链接本身的属性。
    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    if attrs == INVALID_FILE_ATTRIBUTES || (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0 {
        return None;
    }
    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
        && let Some((pkg_id, aumid, target)) = read_app_exec_link(path)
    {
        let aumid_low = aumid.to_ascii_lowercase();
        let target_low = target.as_os_str().to_string_lossy().to_ascii_lowercase();
        let pkg_low = pkg_id.to_ascii_lowercase();
        // 未安装的应用商店 Python 占位程序及 pymanager 路由跳板均不是真实运行时二进制。
        if aumid_low.ends_with("!pythonredirector")
            || target_low.ends_with(r"\appinstallerpythonredirector.exe")
            || pkg_low.starts_with("pythonsoftwarefoundation.pythonmanager_")
        {
            return None;
        }
        return binary_arch_depth(&target, depth + 1);
    }

    // SAFETY: 打开文件后立即用 `GetFileType` 校验必须为磁盘普通文件，防止命名管道或字符设备阻塞。
    let raw = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_ALL,
            null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    };
    let handle = OwnedHandle::new(raw)?;
    // SAFETY: 校验打开的句柄确为磁盘文件。
    if unsafe { GetFileType(handle.raw()) } != FILE_TYPE_DISK {
        return None;
    }

    let mut dos = [0u8; 64];
    if !read_exact_at(handle.raw(), 0, &mut dos) || &dos[..2] != b"MZ" {
        return None;
    }
    let e_lfanew = u32::from_le_bytes([dos[60], dos[61], dos[62], dos[63]]);
    if !(4..=0x0400_0000).contains(&e_lfanew) {
        return None;
    }
    let mut pe = [0u8; 6];
    if !read_exact_at(handle.raw(), e_lfanew as u64, &mut pe) || &pe[..4] != b"PE\0\0" {
        return None;
    }
    let machine = u16::from_le_bytes([pe[4], pe[5]]);
    Some(match machine {
        0x8664 => "x64".into(),
        0xAA64 | 0xA641 => "arm64".into(),
        0x014C => "x86".into(),
        0x01C0 | 0x01C2 | 0x01C4 => "arm".into(),
        0x5064 => "riscv64".into(),
        other => format!("pe-{other:#x}"),
    })
}

/// 读取 PE 头（MZ + PE\0\0 + COFF Machine）识别架构（与 `unix.rs` 一致返回 `x64`、`arm64`、`x86`）；非 PE 或商店占位程序返回 `None`。
pub fn binary_arch(path: &Path) -> Option<String> {
    binary_arch_depth(path, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    fn is_pid_running(pid: u32) -> bool {
        const SYNCHRONIZE: u32 = 0x0010_0000;
        const WAIT_OBJECT_0: u32 = 0;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
        }
        // SAFETY: 0 毫秒等待进程句柄；若返回 `WAIT_OBJECT_0` 说明进程已经退出（即便某处句柄尚未回收）。
        let raw = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
        let Some(h) = OwnedHandle::new(raw) else {
            return false;
        };
        unsafe { WaitForSingleObject(h.raw(), 0) != WAIT_OBJECT_0 }
    }

    #[test]
    fn tool_prefers_system32_and_never_uses_relative_paths() {
        let cmd_prog = PathBuf::from(tool("cmd").get_program());
        assert!(cmd_prog.is_absolute());
        assert!(cmd_prog.is_file());

        let ps_prog = PathBuf::from(tool("powershell").get_program());
        assert!(ps_prog.is_absolute());
        assert!(ps_prog.is_file());

        let missing = PathBuf::from(tool("codamend-no-such-system-tool").get_program());
        assert!(missing.is_absolute());
        assert!(capture(&mut tool("codamend-no-such-system-tool")).is_err());
    }

    #[test]
    fn dacl_distinguishes_program_files_from_temp_and_root() {
        assert_eq!(euid(), 1);
        assert_eq!(uid_of(Path::new(r"C:\Program Files")), Some(0));
        assert_eq!(uid_of(&system_dir().join("cmd.exe")), Some(0));
        assert!(only_root_writes(Path::new(r"C:\Program Files")));
        assert!(!only_root_writes(&std::env::temp_dir()));
        assert!(!only_root_writes(Path::new(r"C:\")));

        // 构造一个模拟其他普通账户 S-1-5-21-11-22-33-1002 的合法二进制 SID，校验稳定非 0 非 1 哈希值。
        #[repr(C, align(8))]
        struct RawSid5 {
            rev: u8,
            sub_count: u8,
            auth: [u8; 6],
            subs: [u32; 5],
        }
        let fake_other = RawSid5 { rev: 1, sub_count: 5, auth: [0, 0, 0, 0, 0, 5], subs: [21, 11, 22, 33, 1002] };
        let fake_psid: Psid = (&raw const fake_other).cast_mut().cast();
        let h1 = hash_sid(fake_psid).unwrap();
        let h2 = hash_sid(fake_psid).unwrap();
        assert_eq!(h1, h2);
        assert!(h1 != 0 && h1 != 1 && h1 != u32::MAX);

        let sub = super::super::fs::temp_dir("run");
        assert_eq!(uid_of(&sub), Some(euid()));
        assert!(!only_root_writes(&sub));
        assert!(!is_of_service(&sub));
        assert!(!is_of_service(Path::new(r"C:\Program Files")));
        assert!(open_to_all(Path::new(r"C:\Program Files")));
        assert!(is_ours(Path::new(r"C:\Program Files")));
        assert!(!is_ours(&std::env::temp_dir()));
        if let Some(home) = home_dir() {
            assert!(is_ours(&home));
        }
        let _ = is_elevated();
        let _ = has_desktop();
        assert!(!is_double_clicked());
        assert_eq!(other_user(&sub, true), None);
        assert_eq!(other_user(&sub, false), None);
        assert_eq!(other_user(Path::new(r"C:\Users\Public\Documents"), true), None);
        assert_eq!(other_user(Path::new(r"C:\Users\Default\NTUSER.DAT"), true), None);
        assert_eq!(
            other_user(Path::new(r"C:\Users\AnotherPersonAccount\project"), true).as_deref(),
            Some("AnotherPersonAccount")
        );
        let _ = fs::remove_dir_all(&sub);
    }

    #[test]
    fn admins_owned_objects_belong_to_the_user_only_when_the_dacl_says_so() {
        #[link(name = "advapi32")]
        unsafe extern "system" {
            fn InitializeAcl(acl: *mut c_void, len: u32, revision: u32) -> i32;
            fn AddAccessAllowedAce(acl: *mut c_void, revision: u32, mask: u32, sid: Psid) -> i32;
            fn AddAccessDeniedAce(acl: *mut c_void, revision: u32, mask: u32, sid: Psid) -> i32;
        }
        #[repr(C, align(8))]
        struct RawSid<const N: usize> {
            rev: u8,
            count: u8,
            auth: [u8; 6],
            subs: [u32; N],
        }
        fn nt<const N: usize>(subs: [u32; N]) -> RawSid<N> {
            RawSid { rev: 1, count: N as u8, auth: NT_AUTHORITY, subs }
        }
        fn psid<const N: usize>(sid: &RawSid<N>) -> Psid {
            (sid as *const RawSid<N>).cast_mut().cast()
        }
        // (允许否, 权限, SID)
        fn acl(entries: &[(bool, u32, Psid)]) -> Vec<u64> {
            let mut buf = vec![0u64; 128];
            let acl = buf.as_mut_ptr().cast::<c_void>();
            unsafe {
                assert_ne!(InitializeAcl(acl, 1024, 2), 0);
                for &(allow, mask, sid) in entries {
                    let ok = if allow {
                        AddAccessAllowedAce(acl, 2, mask, sid)
                    } else {
                        AddAccessDeniedAce(acl, 2, mask, sid)
                    };
                    assert_ne!(ok, 0);
                }
            }
            buf
        }
        const MODIFY: u32 = 0x0013_01BF;
        const READ_EXEC: u32 = 0x0012_00A9;
        let (admins, system, auth_users, users) = (nt([32, 544]), nt([18]), nt([11]), nt([32, 545]));
        let me = current_user_sid().unwrap().as_psid();
        let at = |buf: &Vec<u64>| buf.as_ptr().cast::<Acl>();

        // 提权进程建的目录：属主是 Administrators，DACL 直接给了本人写权限。
        let own = acl(&[(true, MODIFY, psid(&admins)), (true, MODIFY, me)]);
        assert_eq!(owner_uid(psid(&admins), at(&own), || true, false), Some(euid()));
        assert_eq!(owner_uid(psid(&admins), at(&own), || true, true), Some(euid()));
        // 在别人的家目录里就不算。
        assert_eq!(owner_uid(psid(&admins), at(&own), || false, true), Some(0));

        // 只有管理员和 SYSTEM 能写（`C:\Program Files` 那样），提权与否都是系统的。
        let locked =
            acl(&[(true, MODIFY, psid(&admins)), (true, MODIFY, psid(&system)), (true, READ_EXEC, psid(&users))]);
        assert_eq!(owner_uid(psid(&admins), at(&locked), || true, false), Some(0));
        assert_eq!(owner_uid(psid(&admins), at(&locked), || true, true), Some(0));

        // 继承了 Authenticated Users 写权限的工作目录（`D:\a\_temp` 那样）：只有本进程以 Administrators 身份建东西时才算本人的。
        let shared = acl(&[(true, MODIFY, psid(&admins)), (true, MODIFY, psid(&auth_users))]);
        assert_eq!(owner_uid(psid(&admins), at(&shared), || true, true), Some(euid()));
        assert_eq!(owner_uid(psid(&admins), at(&shared), || true, false), Some(0));

        // 先拒绝后允许：拒绝生效。
        let denied = acl(&[(false, FILE_WRITE_DATA, me), (true, MODIFY, me), (true, MODIFY, psid(&admins))]);
        assert_eq!(owner_uid(psid(&admins), at(&denied), || true, false), Some(0));

        // 属主就是本人；属主是 SYSTEM 时 DACL 再宽也是系统的。
        assert_eq!(owner_uid(me, at(&locked), || true, false), Some(euid()));
        assert_eq!(owner_uid(psid(&system), at(&own), || true, true), Some(0));
        assert!(dacl_root_only(at(&locked)) && !dacl_root_only(at(&shared)) && !dacl_root_only(null()));
    }

    #[test]
    fn peer_uid_matches_loopback_and_fails_closed_on_system_pid() {
        // 1. IPv4 本机真实回环连接匹配当前用户。
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server_addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(server_addr).unwrap();
        let (accepted, peer_addr) = listener.accept().unwrap();
        assert_eq!(peer_uid(accepted.local_addr().unwrap(), peer_addr), Some(euid()));
        assert_eq!(peer_uid(server_addr, "127.0.0.1:1".parse().unwrap()), None);
        drop((client, accepted, listener));

        // 2. IPv6 本机真实回环连接匹配当前用户。
        if let Ok(listener6) = TcpListener::bind("[::1]:0") {
            let addr6 = listener6.local_addr().unwrap();
            let client6 = TcpStream::connect(addr6).unwrap();
            let (accepted6, peer6) = listener6.accept().unwrap();
            assert_eq!(peer_uid(accepted6.local_addr().unwrap(), peer6), Some(euid()));
            drop((client6, accepted6, listener6));
        }

        // 3. PID 4 (System) 与 PID 0 跨账户/拒绝访问必须 Fail-Closed 返回 u32::MAX，绝不返回 None 或 0。
        assert_eq!(pid_owner_uid(4), u32::MAX);
        assert_eq!(pid_owner_uid(0), u32::MAX);
        // 若本机 445 (System, PID 4) 或 135 (RpcSs, NetworkService) 在回环口监听，实测完整 GetExtendedTcpTable -> Fail-Closed 链路。
        for sys_port in [445u16, 135u16] {
            let target: SocketAddr = SocketAddr::from(([127, 0, 0, 1], sys_port));
            if let Ok(sock) = TcpStream::connect_timeout(&target, Duration::from_millis(200))
                && let (Ok(local), Ok(remote)) = (sock.local_addr(), sock.peer_addr())
            {
                assert_eq!(peer_uid(local, remote), Some(u32::MAX));
            }
        }
    }

    #[test]
    fn capture_collects_stdio_and_kills_grandchild_tree_on_timeout() {
        let mut echo = tool("cmd");
        echo.args(["/d", "/c", "echo out_ok & echo err_ok 1>&2"]);
        let res = capture(&mut echo).unwrap();
        assert!(res.ok);
        assert_eq!(res.stdout.trim(), "out_ok");
        assert_eq!(res.stderr.trim(), "err_ok");

        // 大输出防管道满死锁验证（同时向 stdout 与 stderr 输出 >256KB）。
        let mut big = tool("powershell");
        big.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$s = 'A' * 300000; [Console]::Out.Write($s); [Console]::Error.Write($s)",
        ]);
        let big_res = capture(&mut big).unwrap();
        assert!(big_res.ok);
        assert_eq!(big_res.stdout.len(), 300_000);
        assert_eq!(big_res.stderr.len(), 300_000);

        // 启动子进程 PowerShell，再由它派生孙进程 ping.exe，超时后父子孙必须全部被杀净。
        let dir = super::super::fs::temp_dir("run");
        let pid_file = dir.join("grandchild.pid");
        let script = format!(
            "$p = Start-Process -PassThru -WindowStyle Hidden -FilePath '{}' -ArgumentList '-n','30','127.0.0.1'; \
             Set-Content -LiteralPath '{}' -Value $p.Id -NoNewline; \
             Start-Sleep -Seconds 30",
            system_dir().join("ping.exe").display(),
            pid_file.display()
        );
        let mut slow = tool("powershell");
        slow.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
        let err = capture_within(&mut slow, Duration::from_millis(1200)).unwrap_err();
        assert!(err.contains("没有响应"), "unexpected error: {err}");

        let grand_pid: u32 = fs::read_to_string(&pid_file)
            .expect("grandchild pid should be recorded before timeout")
            .trim()
            .parse()
            .unwrap();
        assert!(!is_pid_running(grand_pid), "grandchild process {grand_pid} must be terminated on timeout");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn binary_arch_identifies_pe_and_rejects_non_pe_and_devices() {
        let cmd_exe = system_dir().join("cmd.exe");
        let arch = binary_arch(&cmd_exe);
        assert!(matches!(arch.as_deref(), Some("x64" | "arm64" | "x86")), "cmd.exe arch: {arch:?}");
        assert_eq!(arch, binary_arch(&std::env::current_exe().unwrap()));

        let dir = super::super::fs::temp_dir("run");
        let txt = dir.join("fake.exe");
        fs::write(&txt, b"not a valid PE file at all").unwrap();
        assert_eq!(binary_arch(&txt), None);
        assert_eq!(binary_arch(&dir), None);
        assert_eq!(binary_arch(Path::new(r"\\.\pipe\codamend-nonexistent")), None);
        assert_eq!(binary_arch(Path::new("NUL")), None);

        // 超过 260 字符的路径：`LongPathsEnabled = 0` 时也要认得出来。
        let mut deep = dir.clone();
        while deep.as_os_str().len() < 300 {
            deep.push("a-rather-long-directory-name-for-testing");
        }
        fs::create_dir_all(&deep).unwrap();
        let far = deep.join("node.exe");
        fs::copy(&cmd_exe, &far).unwrap();
        assert!(far.as_os_str().len() > 260);
        assert_eq!(binary_arch(&far), arch);

        // 只读检查本机 WindowsApps 下的 python3.exe：若为未安装商店占位程序则必须返回 None，若是真装的则返回架构。
        if let Some(local_app_data) = super::super::env("LOCALAPPDATA").map(PathBuf::from) {
            let alias = local_app_data.join(r"Microsoft\WindowsApps\python3.exe");
            if let Some((_, aumid, _)) = read_app_exec_link(&alias)
                && aumid.to_ascii_lowercase().ends_with("!pythonredirector")
            {
                assert_eq!(binary_arch(&alias), None);
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn drives_random_stamp_home_and_url_guard_work() {
        let drives = local_fixed_drives();
        assert!(!drives.is_empty());
        assert!(drives.iter().any(|d| d.as_os_str().eq_ignore_ascii_case(r"C:\")));
        for d in &drives {
            assert!(!foreign_mounts().contains(d));
        }

        let r1 = random().unwrap();
        let r2 = random().unwrap();
        assert_eq!(r1.len(), 32);
        assert!(r1.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        assert_ne!(r1, r2);

        let ts = stamp();
        assert_eq!(ts.len(), 15);
        assert_eq!(ts.as_bytes()[8], b'-');
        assert!(ts.bytes().enumerate().all(|(i, b)| i == 8 || b.is_ascii_digit()));

        assert!(home_dir().is_some_and(|p| p.is_absolute()));
        assert!(token_profile_dir().is_some_and(|p| p.is_absolute()));
        assert!(login_shell().is_file());
        assert!(parent().is_some_and(|(exe, args)| exe.is_file() && !args.is_empty()));
        let me = std::env::current_exe().unwrap();
        assert!(parent().is_some_and(|(exe, _)| exe.file_name() != me.file_name()), "父进程不是自己");

        assert!(is_valid_loopback_http_url("http://127.0.0.1:8421/#abcdef"));
        assert!(is_valid_loopback_http_url("http://[::1]:8421/"));
        assert!(!is_valid_loopback_http_url("https://example.com"));
        assert!(!is_valid_loopback_http_url("http://127.0.0.1:80@evil.com/"));
        assert!(!browse("https://example.com"));
        assert!(!browse("file:///C:/Windows/System32/calc.exe"));
    }
}
