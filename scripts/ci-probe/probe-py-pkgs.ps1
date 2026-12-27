$ErrorActionPreference = 'Continue'
if ($env:GITHUB_ACTIONS -ne 'true') {
    throw "SAFETY ABORT: probe-py-pkgs.ps1 must ONLY run on disposable GitHub Actions runner (GITHUB_ACTIONS=true)!"
}

$work = Join-Path $env:RUNNER_TEMP "py-pkgs-probe"
New-Item -ItemType Directory -Force -Path $work | Out-Null

Write-Output "============================================================"
Write-Output "1. WINDOWS DEFENDER STATUS ON WINDOWS-LATEST"
Write-Output "============================================================"
Get-MpComputerStatus | Select-Object AMServiceEnabled, AntivirusEnabled, AntispywareEnabled, BehaviorMonitorEnabled, IoavProtectionEnabled, RealTimeProtectionEnabled, TamperProtectionSource | Format-List
Get-Service WinDefend, WdNisSvc -ErrorAction SilentlyContinue | Format-Table Name, Status, StartType -AutoSize

Write-Output "============================================================"
Write-Output "2. COMPILE RUST WIN32 PROBE & BENCHMARK BINARY"
Write-Output "============================================================"
$rustSrc = Join-Path $work "probe_bench.rs"
@'
#![allow(dead_code)]
use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

type HANDLE = isize;
type BOOL = i32;
type DWORD = u32;
type WORD = u16;
type ULONG = u32;

const INVALID_HANDLE_VALUE: HANDLE = -1;
const FILE_SHARE_READ: DWORD = 0x00000001;
const FILE_SHARE_WRITE: DWORD = 0x00000002;
const FILE_SHARE_DELETE: DWORD = 0x00000004;
const OPEN_EXISTING: DWORD = 3;
const FILE_READ_ATTRIBUTES: DWORD = 0x0080;
const FILE_LIST_DIRECTORY: DWORD = 0x0001;
const GENERIC_READ: DWORD = 0x80000000;
const GENERIC_WRITE: DWORD = 0x40000000;

const FILE_FLAG_BACKUP_SEMANTICS: DWORD = 0x02000000;
const FILE_FLAG_OPEN_REPARSE_POINT: DWORD = 0x00200000;

const FILE_ATTRIBUTE_DIRECTORY: DWORD = 0x00000010;
const FILE_ATTRIBUTE_REPARSE_POINT: DWORD = 0x00000400;

const FSCTL_GET_REPARSE_POINT: DWORD = 0x000900A8;
const FSCTL_SET_COMPRESSION: DWORD = 0x0009C040;
const FSCTL_SET_SPARSE: DWORD = 0x000900C4;
const COMPRESSION_FORMAT_DEFAULT: WORD = 1;

const IO_REPARSE_TAG_MOUNT_POINT: DWORD = 0xA0000003;
const IO_REPARSE_TAG_SYMLINK: DWORD = 0xA000000C;
const IO_REPARSE_TAG_APPEXECLINK: DWORD = 0x8000001B;
const IO_REPARSE_TAG_WOF: DWORD = 0x80000017;

const FILE_STANDARD_INFO_CLASS: i32 = 1;
const FILE_ID_INFO_CLASS: i32 = 18;
const FILE_ID_EXTD_DIR_INFO_CLASS: i32 = 19;
const FILE_ID_EXTD_DIR_RESTART_INFO_CLASS: i32 = 20;

const FIND_EX_INFO_BASIC: i32 = 1;
const FIND_EX_SEARCH_NAME_MATCH: i32 = 0;
const FIND_FIRST_EX_LARGE_FETCH: DWORD = 0x00000002;

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct FILETIME { low: DWORD, high: DWORD }

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct WIN32_FILE_ATTRIBUTE_DATA {
    file_attributes: DWORD,
    creation_time: FILETIME,
    last_access_time: FILETIME,
    last_write_time: FILETIME,
    file_size_high: DWORD,
    file_size_low: DWORD,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct WIN32_FIND_DATAW {
    file_attributes: DWORD,
    creation_time: FILETIME,
    last_access_time: FILETIME,
    last_write_time: FILETIME,
    file_size_high: DWORD,
    file_size_low: DWORD,
    reserved0: DWORD,
    reserved1: DWORD,
    file_name: [u16; 260],
    alternate_file_name: [u16; 14],
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct BY_HANDLE_FILE_INFORMATION {
    file_attributes: DWORD,
    creation_time: FILETIME,
    last_access_time: FILETIME,
    last_write_time: FILETIME,
    volume_serial_number: DWORD,
    file_size_high: DWORD,
    file_size_low: DWORD,
    number_of_links: DWORD,
    file_index_high: DWORD,
    file_index_low: DWORD,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct FILE_STANDARD_INFO {
    allocation_size: i64,
    end_of_file: i64,
    number_of_links: DWORD,
    delete_pending: u8,
    directory: u8,
    _pad: [u8; 2],
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct FILE_ID_INFO {
    volume_serial_number: u64,
    file_id: [u8; 16],
}

#[repr(C)]
struct FILE_ID_EXTD_DIR_INFO {
    next_entry_offset: ULONG,
    file_index: ULONG,
    creation_time: i64,
    last_access_time: i64,
    last_write_time: i64,
    change_time: i64,
    end_of_file: i64,
    allocation_size: i64,
    file_attributes: ULONG,
    file_name_length: ULONG,
    ea_size: ULONG,
    reparse_point_tag: ULONG,
    file_id: [u8; 16],
    file_name: [u16; 1],
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetLastError() -> DWORD;
    fn CloseHandle(h: HANDLE) -> BOOL;
    fn CreateFileW(name: *const u16, access: DWORD, share: DWORD, sa: *const u8, disp: DWORD, flags: DWORD, template: HANDLE) -> HANDLE;
    fn GetFileAttributesExW(name: *const u16, level: i32, info: *mut WIN32_FILE_ATTRIBUTE_DATA) -> BOOL;
    fn GetCompressedFileSizeW(name: *const u16, high: *mut DWORD) -> DWORD;
    fn GetFileInformationByHandle(h: HANDLE, info: *mut BY_HANDLE_FILE_INFORMATION) -> BOOL;
    fn GetFileInformationByHandleEx(h: HANDLE, class: i32, buf: *mut u8, size: DWORD) -> BOOL;
    fn DeviceIoControl(h: HANDLE, code: DWORD, in_buf: *const u8, in_size: DWORD, out_buf: *mut u8, out_size: DWORD, returned: *mut DWORD, overlapped: *mut u8) -> BOOL;
    fn FindFirstFileExW(name: *const u16, info_level: i32, find_data: *mut WIN32_FIND_DATAW, search_op: i32, filter: *const u8, flags: DWORD) -> HANDLE;
    fn FindNextFileW(h: HANDLE, find_data: *mut WIN32_FIND_DATAW) -> BOOL;
    fn FindClose(h: HANDLE) -> BOOL;
}

fn to_long_wide(p: &Path) -> Vec<u16> {
    let raw: Vec<u16> = p.as_os_str().encode_wide().collect();
    if raw.len() >= 3 && raw[1] == b':' as u16 && (raw[2] == b'\\' as u16 || raw[2] == b'/' as u16) {
        let mut out = vec![b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
        for c in raw { out.push(if c == b'/' as u16 { b'\\' as u16 } else { c }); }
        out.push(0);
        out
    } else {
        let mut out = raw;
        out.push(0);
        out
    }
}

fn tag_name(tag: DWORD) -> &'static str {
    match tag {
        IO_REPARSE_TAG_APPEXECLINK => "IO_REPARSE_TAG_APPEXECLINK",
        IO_REPARSE_TAG_SYMLINK => "IO_REPARSE_TAG_SYMLINK",
        IO_REPARSE_TAG_MOUNT_POINT => "IO_REPARSE_TAG_MOUNT_POINT",
        IO_REPARSE_TAG_WOF => "IO_REPARSE_TAG_WOF",
        0 => "NONE",
        _ => "OTHER",
    }
}

fn format_attrs(a: DWORD) -> String {
    let mut parts = Vec::new();
    for (bit, name) in [
        (0x1, "READONLY"), (0x2, "HIDDEN"), (0x4, "SYSTEM"), (0x10, "DIRECTORY"),
        (0x20, "ARCHIVE"), (0x200, "SPARSE"), (0x400, "REPARSE_POINT"), (0x800, "COMPRESSED"),
    ] {
        if a & bit != 0 { parts.push(name); }
    }
    format!("0x{a:08X} [{}]", parts.join("|"))
}

fn pe_arch(path: &Path) -> Result<String, String> {
    let mut f = fs::File::open(path).map_err(|e| format!("open err: {e} (raw={:?})", e.raw_os_error()))?;
    let mut buf = [0u8; 1024];
    let n = f.read(&mut buf).map_err(|e| format!("read err: {e} (raw={:?})", e.raw_os_error()))?;
    if n < 64 || &buf[0..2] != b"MZ" { return Ok(format!("not-MZ (read {n} bytes)")); }
    let lfanew = u32::from_le_bytes([buf[60], buf[61], buf[62], buf[63]]) as usize;
    if lfanew + 6 > n { return Ok(format!("MZ but lfanew={lfanew} > {n}")); }
    if &buf[lfanew..lfanew + 4] != b"PE\0\0" { return Ok("MZ but not PE".into()); }
    let machine = u16::from_le_bytes([buf[lfanew + 4], buf[lfanew + 5]]);
    let arch = match machine {
        0x8664 => "x64 (0x8664)",
        0xAA64 => "arm64 (0xAA64)",
        0x014C => "x86 (0x014C)",
        other => return Ok(format!("PE machine=0x{other:04X}")),
    };
    Ok(format!("PE {arch}"))
}

fn inspect_one(path: &Path) {
    println!("------------------------------------------------------------");
    println!("PATH: {}", path.display());
    let wide = to_long_wide(path);
    let mut attr_data = WIN32_FILE_ATTRIBUTE_DATA::default();
    if unsafe { GetFileAttributesExW(wide.as_ptr(), 0, &mut attr_data) } != 0 {
        let sz = ((attr_data.file_size_high as u64) << 32) | (attr_data.file_size_low as u64);
        println!("  GetFileAttributesExW: size={sz}, attrs={}", format_attrs(attr_data.file_attributes));
    } else {
        println!("  GetFileAttributesExW: FAILED err={}", unsafe { GetLastError() });
    }
    let mut fdata: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    let fh = unsafe { FindFirstFileExW(wide.as_ptr(), FIND_EX_INFO_BASIC, &mut fdata, FIND_EX_SEARCH_NAME_MATCH, null(), 0) };
    if fh != INVALID_HANDLE_VALUE {
        unsafe { FindClose(fh) };
        let sz = ((fdata.file_size_high as u64) << 32) | (fdata.file_size_low as u64);
        let tag = if fdata.file_attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 { fdata.reserved0 } else { 0 };
        println!("  FindFirstFileExW:     size={sz}, dwReserved0=0x{tag:08X} ({})", tag_name(tag));
    }
    let h = unsafe {
        CreateFileW(wide.as_ptr(), 0, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, null(), OPEN_EXISTING, FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS, 0)
    };
    let mut target_exe: Option<String> = None;
    if h != INVALID_HANDLE_VALUE {
        let mut by_h = BY_HANDLE_FILE_INFORMATION::default();
        if unsafe { GetFileInformationByHandle(h, &mut by_h) } != 0 {
            let idx = ((by_h.file_index_high as u64) << 32) | (by_h.file_index_low as u64);
            println!("  ByHandle(reparse):    vol=0x{:08X}, idx=0x{idx:016X}, nlink={}", by_h.volume_serial_number, by_h.number_of_links);
        }
        let mut rbuf = [0u8; 16384];
        let mut ret: DWORD = 0;
        let ok_rep = unsafe { DeviceIoControl(h, FSCTL_GET_REPARSE_POINT, null(), 0, rbuf.as_mut_ptr(), rbuf.len() as DWORD, &mut ret, null_mut()) };
        if ok_rep != 0 && ret >= 8 {
            let rtag = u32::from_le_bytes([rbuf[0], rbuf[1], rbuf[2], rbuf[3]]);
            let rlen = u16::from_le_bytes([rbuf[4], rbuf[5]]) as usize;
            println!("  FSCTL_GET_REPARSE:    tag=0x{rtag:08X} ({}), data_len={rlen}, ret={ret}", tag_name(rtag));
            let payload = &rbuf[8..(8 + rlen).min(ret as usize).min(rbuf.len())];
            if rtag == IO_REPARSE_TAG_APPEXECLINK && payload.len() >= 4 {
                let ver = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
                println!("  APPEXECLINK Version:  {ver}");
                let u16s: Vec<u16> = payload[4..].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                for (i, part) in u16s.split(|c| *c == 0).enumerate() {
                    if part.is_empty() && i >= 4 { break; }
                    let s = OsString::from_wide(part).to_string_lossy().into_owned();
                    println!("    String[{i}]: {s:?}");
                    if i == 2 && !s.is_empty() { target_exe = Some(s); }
                }
            } else if (rtag == IO_REPARSE_TAG_SYMLINK || rtag == IO_REPARSE_TAG_MOUNT_POINT) && payload.len() >= 8 {
                let sub_off = u16::from_le_bytes([payload[0], payload[1]]) as usize;
                let sub_len = u16::from_le_bytes([payload[2], payload[3]]) as usize;
                let prt_off = u16::from_le_bytes([payload[4], payload[5]]) as usize;
                let prt_len = u16::from_le_bytes([payload[6], payload[7]]) as usize;
                let hdr = if rtag == IO_REPARSE_TAG_SYMLINK { 12 } else { 8 };
                let decode = |off: usize, len: usize| -> String {
                    if hdr + off + len <= payload.len() {
                        let w: Vec<u16> = payload[hdr + off..hdr + off + len].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                        OsString::from_wide(&w).to_string_lossy().into_owned()
                    } else { "<oob>".into() }
                };
                println!("  Link Target:          sub={:?}, print={:?}", decode(sub_off, sub_len), decode(prt_off, prt_len));
            }
        }
        unsafe { CloseHandle(h) };
    }
    match fs::symlink_metadata(path) {
        Ok(m) => println!("  std::symlink_metadata: is_file={}, is_dir={}, is_symlink={}, len={}, attrs=0x{:X}", m.is_file(), m.is_dir(), m.is_symlink(), m.len(), m.file_attributes()),
        Err(e) => println!("  std::symlink_metadata: ERR {e} (raw={:?})", e.raw_os_error()),
    }
    match fs::canonicalize(path) {
        Ok(p) => println!("  std::canonicalize:     OK -> {}", p.display()),
        Err(e) => println!("  std::canonicalize:     ERR {e} (raw={:?})", e.raw_os_error()),
    }
    println!("  PE header read:        {:?}", pe_arch(path));
    if let Some(t) = target_exe {
        let tp = Path::new(&t);
        println!("  APPEXECLINK Target[2] direct PE read ({t}): {:?}, symlink_meta={:?}", pe_arch(tp), fs::symlink_metadata(tp).map(|m| m.len()));
    }
}

fn gen_bench_tree(base: &Path) {
    let t0 = Instant::now();
    let _ = fs::remove_dir_all(base);
    let store = base.join("store");
    let nm = base.join("node_modules");
    fs::create_dir_all(&store).unwrap();
    fs::create_dir_all(&nm).unwrap();
    let store_buckets: Vec<PathBuf> = (0..80).map(|b| { let d = store.join(format!("b{b:02}")); fs::create_dir_all(&d).unwrap(); d }).collect();
    std::thread::scope(|s| {
        for t in 0..8 {
            let store_buckets = &store_buckets;
            s.spawn(move || {
                let payload_small = vec![b'x'; 1200];
                let payload_med = vec![b'y'; 9000];
                for i in (t..8000).step_by(8) {
                    let p = store_buckets[i % 80].join(format!("f_{i:05}.js"));
                    fs::write(p, if i % 4 == 0 { &payload_med } else { &payload_small }).unwrap();
                }
            });
        }
    });
    std::thread::scope(|s| {
        for t in 0..8 {
            let (nm, store_buckets) = (&nm, &store_buckets);
            s.spawn(move || {
                let payload_small = vec![b'a'; 1500];
                let payload_med = vec![b'b'; 8500];
                let pkg_json = br#"{"name":"demo","version":"1.0.0"}"#;
                for pkg_idx in (t..400).step_by(8) {
                    let pkg_dir = if pkg_idx % 5 == 0 { nm.join(format!("@scope{}/pkg_{pkg_idx:03}", pkg_idx % 10)) } else { nm.join(format!("pkg_{pkg_idx:03}")) };
                    let (lib_dir, dist_dir) = (pkg_dir.join("lib"), pkg_dir.join("dist"));
                    fs::create_dir_all(&lib_dir).unwrap();
                    fs::create_dir_all(&dist_dir).unwrap();
                    fs::write(pkg_dir.join("package.json"), pkg_json).unwrap();
                    for f in 1..40 {
                        let sub = match f % 3 { 0 => &pkg_dir, 1 => &lib_dir, _ => &dist_dir };
                        fs::write(sub.join(format!("mod_{f:02}.js")), if f % 5 == 0 { &payload_med[..] } else { &payload_small[..] }).unwrap();
                    }
                    let h_dir = nm.join(".pnpm").join(format!("hpkg_{pkg_idx:03}@1.0.0")).join("node_modules").join(format!("hpkg_{pkg_idx:03}"));
                    let (h_lib, h_dist) = (h_dir.join("lib"), h_dir.join("dist"));
                    fs::create_dir_all(&h_lib).unwrap();
                    fs::create_dir_all(&h_dist).unwrap();
                    for f in 0..40 {
                        let store_id = ((pkg_idx % 200) * 40) + f;
                        let src = store_buckets[store_id % 80].join(format!("f_{store_id:05}.js"));
                        let sub = match f % 3 { 0 => &h_dir, 1 => &h_lib, _ => &h_dist };
                        let dst = if f == 0 { sub.join("package.json") } else { sub.join(format!("chunk_{f:02}.js")) };
                        fs::hard_link(src, dst).unwrap();
                    }
                }
            });
        }
    });
    println!("Generated 32,000-file node_modules + 8,000-file store in {:.1} ms", t0.elapsed().as_secs_f64() * 1000.0);
}

#[derive(Default, Debug)]
struct BenchOut { dirs: u64, files: u64, handles_opened: u64, own_bytes: u64, shared_unique_bytes: u64, shared_unique_files: usize, ms: f64 }

fn parallel_walk<F: Fn(&Path, &mut Vec<PathBuf>) + Sync>(root: &Path, threads: usize, visit_dir: F) -> u64 {
    let queue = Mutex::new((vec![root.to_path_buf()], 0usize));
    let cvar = std::sync::Condvar::new();
    let dir_count = AtomicU64::new(0);
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                let mut subdirs = Vec::new();
                loop {
                    let batch = {
                        let mut q = queue.lock().unwrap();
                        while q.0.is_empty() && q.1 > 0 { q = cvar.wait(q).unwrap(); }
                        if q.0.is_empty() { cvar.notify_all(); return; }
                        q.1 += 1;
                        let take = (q.0.len() / threads).clamp(1, 32);
                        let at = q.0.len() - take;
                        q.0.split_off(at)
                    };
                    subdirs.clear();
                    for dir in batch {
                        dir_count.fetch_add(1, Ordering::Relaxed);
                        visit_dir(&dir, &mut subdirs);
                    }
                    let mut q = queue.lock().unwrap();
                    q.0.append(&mut subdirs);
                    q.1 -= 1;
                    cvar.notify_all();
                }
            });
        }
    });
    dir_count.into_inner()
}

fn is_dot_or_dotdot(w: &[u16]) -> bool { w == [b'.' as u16] || w == [b'.' as u16, b'.' as u16] }

fn bench_m1(root: &Path, threads: usize, use_generic_read: bool, max_files: u64) -> BenchOut {
    let t0 = Instant::now();
    let (files, handles, own) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
    let shared: Mutex<HashMap<(u32, u64), u64>> = Mutex::new(HashMap::new());
    let access = if use_generic_read { GENERIC_READ } else { FILE_READ_ATTRIBUTES };
    let dirs = parallel_walk(root, threads, |dir, subdirs| {
        if max_files > 0 && files.load(Ordering::Relaxed) >= max_files { return; }
        let Ok(rd) = fs::read_dir(dir) else { return };
        let mut local_own = 0u64;
        let mut local_shared = Vec::new();
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            let p = entry.path();
            if ft.is_dir() { subdirs.push(p); }
            else if ft.is_file() {
                let c = files.fetch_add(1, Ordering::Relaxed);
                if max_files > 0 && c >= max_files { break; }
                let w = to_long_wide(&p);
                let mut hi: DWORD = 0;
                let lo = unsafe { GetCompressedFileSizeW(w.as_ptr(), &mut hi) };
                let bytes = if lo == 0xFFFFFFFF && unsafe { GetLastError() } != 0 { 0 } else { ((hi as u64) << 32) | (lo as u64) };
                handles.fetch_add(1, Ordering::Relaxed);
                let h = unsafe { CreateFileW(w.as_ptr(), access, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, null(), OPEN_EXISTING, FILE_FLAG_OPEN_REPARSE_POINT, 0) };
                if h != INVALID_HANDLE_VALUE {
                    let mut info = BY_HANDLE_FILE_INFORMATION::default();
                    if unsafe { GetFileInformationByHandle(h, &mut info) } != 0 {
                        if info.number_of_links > 1 {
                            let idx = ((info.file_index_high as u64) << 32) | (info.file_index_low as u64);
                            local_shared.push(((info.volume_serial_number, idx), bytes));
                        } else { local_own += bytes; }
                    }
                    unsafe { CloseHandle(h) };
                }
            }
        }
        if local_own > 0 { own.fetch_add(local_own, Ordering::Relaxed); }
        if !local_shared.is_empty() { let mut map = shared.lock().unwrap(); for (k, v) in local_shared { map.insert(k, v); } }
    });
    let map = shared.into_inner().unwrap();
    BenchOut { dirs, files: files.into_inner().min(if max_files > 0 { max_files } else { u64::MAX }), handles_opened: handles.into_inner(), own_bytes: own.into_inner(), shared_unique_bytes: map.values().sum(), shared_unique_files: map.len(), ms: t0.elapsed().as_secs_f64() * 1000.0 }
}

fn bench_m2(root: &Path, threads: usize) -> BenchOut {
    let t0 = Instant::now();
    let (files, handles, own) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
    let shared: Mutex<HashMap<[u8; 16], u64>> = Mutex::new(HashMap::new());
    let dirs = parallel_walk(root, threads, |dir, subdirs| {
        let wpat = to_long_wide(&dir.join("*"));
        let mut fdata: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
        let fh = unsafe { FindFirstFileExW(wpat.as_ptr(), FIND_EX_INFO_BASIC, &mut fdata, FIND_EX_SEARCH_NAME_MATCH, null(), FIND_FIRST_EX_LARGE_FETCH) };
        if fh == INVALID_HANDLE_VALUE { return; }
        let mut local_own = 0u64;
        let mut local_shared = Vec::new();
        loop {
            let nlen = fdata.file_name.iter().position(|&c| c == 0).unwrap_or(fdata.file_name.len());
            let name_w = &fdata.file_name[..nlen];
            if !is_dot_or_dotdot(name_w) {
                let attrs = fdata.file_attributes;
                let (is_reparse, is_dir) = (attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0, attrs & FILE_ATTRIBUTE_DIRECTORY != 0);
                let name = OsString::from_wide(name_w);
                if is_dir && !is_reparse { subdirs.push(dir.join(name)); }
                else if !is_dir && !is_reparse {
                    files.fetch_add(1, Ordering::Relaxed);
                    handles.fetch_add(1, Ordering::Relaxed);
                    let wp = to_long_wide(&dir.join(name));
                    let h = unsafe { CreateFileW(wp.as_ptr(), FILE_READ_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, null(), OPEN_EXISTING, FILE_FLAG_OPEN_REPARSE_POINT, 0) };
                    if h != INVALID_HANDLE_VALUE {
                        let mut sinfo = FILE_STANDARD_INFO::default();
                        if unsafe { GetFileInformationByHandleEx(h, FILE_STANDARD_INFO_CLASS, &mut sinfo as *mut _ as *mut u8, std::mem::size_of::<FILE_STANDARD_INFO>() as DWORD) } != 0 {
                            let bytes = sinfo.allocation_size.max(0) as u64;
                            if sinfo.number_of_links > 1 {
                                let mut idinfo = FILE_ID_INFO::default();
                                unsafe { GetFileInformationByHandleEx(h, FILE_ID_INFO_CLASS, &mut idinfo as *mut _ as *mut u8, std::mem::size_of::<FILE_ID_INFO>() as DWORD); }
                                local_shared.push((idinfo.file_id, bytes));
                            } else { local_own += bytes; }
                        }
                        unsafe { CloseHandle(h) };
                    }
                }
            }
            if unsafe { FindNextFileW(fh, &mut fdata) } == 0 { break; }
        }
        unsafe { FindClose(fh) };
        if local_own > 0 { own.fetch_add(local_own, Ordering::Relaxed); }
        if !local_shared.is_empty() { let mut map = shared.lock().unwrap(); for (k, v) in local_shared { map.insert(k, v); } }
    });
    let map = shared.into_inner().unwrap();
    BenchOut { dirs, files: files.into_inner(), handles_opened: handles.into_inner(), own_bytes: own.into_inner(), shared_unique_bytes: map.values().sum(), shared_unique_files: map.len(), ms: t0.elapsed().as_secs_f64() * 1000.0 }
}

struct DirFileEntry { name: OsString, alloc_bytes: u64, eof_bytes: u64, file_id: [u8; 16] }

fn read_dir_extd(dir: &Path, subdirs: &mut Vec<PathBuf>, out_files: &mut Vec<DirFileEntry>) -> bool {
    let wdir = to_long_wide(dir);
    let hd = unsafe { CreateFileW(wdir.as_ptr(), FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, null(), OPEN_EXISTING, FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT, 0) };
    if hd == INVALID_HANDLE_VALUE { return false; }
    let mut buf = [0u8; 65536];
    let mut class = FILE_ID_EXTD_DIR_RESTART_INFO_CLASS;
    unsafe {
        while GetFileInformationByHandleEx(hd, class, buf.as_mut_ptr(), buf.len() as DWORD) != 0 {
            class = FILE_ID_EXTD_DIR_INFO_CLASS;
            let mut off = 0usize;
            loop {
                let entry = &*(buf.as_ptr().add(off) as *const FILE_ID_EXTD_DIR_INFO);
                let nlen = (entry.file_name_length as usize) / 2;
                let name_w = std::slice::from_raw_parts(entry.file_name.as_ptr(), nlen);
                if !is_dot_or_dotdot(name_w) {
                    let (is_reparse, is_dir) = (entry.file_attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0, entry.file_attributes & FILE_ATTRIBUTE_DIRECTORY != 0);
                    let name = OsString::from_wide(name_w);
                    if is_dir && !is_reparse { subdirs.push(dir.join(name)); }
                    else if !is_dir && !is_reparse {
                        out_files.push(DirFileEntry { name, alloc_bytes: entry.allocation_size.max(0) as u64, eof_bytes: entry.end_of_file.max(0) as u64, file_id: entry.file_id });
                    }
                }
                if entry.next_entry_offset == 0 { break; }
                off += entry.next_entry_offset as usize;
            }
        }
        CloseHandle(hd);
    }
    true
}

fn query_nlink(path: &Path) -> Option<u32> {
    let wp = to_long_wide(path);
    let h = unsafe { CreateFileW(wp.as_ptr(), FILE_READ_ATTRIBUTES, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, null(), OPEN_EXISTING, FILE_FLAG_OPEN_REPARSE_POINT, 0) };
    if h == INVALID_HANDLE_VALUE { return None; }
    let mut sinfo = FILE_STANDARD_INFO::default();
    let ok = unsafe { GetFileInformationByHandleEx(h, FILE_STANDARD_INFO_CLASS, &mut sinfo as *mut _ as *mut u8, std::mem::size_of::<FILE_STANDARD_INFO>() as DWORD) };
    unsafe { CloseHandle(h) };
    (ok != 0).then_some(sinfo.number_of_links)
}

fn bench_m4(root: &Path, threads: usize) -> BenchOut {
    let t0 = Instant::now();
    let files = AtomicU64::new(0);
    let all_ids: Mutex<HashMap<[u8; 16], (u64, u32)>> = Mutex::new(HashMap::new());
    let dirs = parallel_walk(root, threads, |dir, subdirs| {
        let mut f_entries = Vec::new();
        if !read_dir_extd(dir, subdirs, &mut f_entries) || f_entries.is_empty() { return; }
        files.fetch_add(f_entries.len() as u64, Ordering::Relaxed);
        let mut map = all_ids.lock().unwrap();
        for f in f_entries { map.entry(f.file_id).or_insert((f.alloc_bytes, 0)).1 += 1; }
    });
    let map = all_ids.into_inner().unwrap();
    let (mut own_bytes, mut shared_bytes, mut shared_files) = (0u64, 0u64, 0usize);
    for (_, (bytes, seen)) in map {
        if seen > 1 { shared_bytes += bytes; shared_files += 1; } else { own_bytes += bytes; }
    }
    BenchOut { dirs, files: files.into_inner(), handles_opened: 0, own_bytes, shared_unique_bytes: shared_bytes, shared_unique_files: shared_files, ms: t0.elapsed().as_secs_f64() * 1000.0 }
}

fn bench_m5(root: &Path, threads: usize) -> BenchOut {
    let t0 = Instant::now();
    let (files, handles, own) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
    let shared: Mutex<HashMap<[u8; 16], u64>> = Mutex::new(HashMap::new());
    let dirs = parallel_walk(root, threads, |dir, subdirs| {
        let mut f_entries = Vec::new();
        if !read_dir_extd(dir, subdirs, &mut f_entries) || f_entries.is_empty() { return; }
        files.fetch_add(f_entries.len() as u64, Ordering::Relaxed);
        let first_idx = 0usize;
        let largest_idx = f_entries.iter().enumerate().max_by_key(|(_, e)| e.eof_bytes).map(|(i, _)| i).unwrap_or(0);
        handles.fetch_add(1, Ordering::Relaxed);
        let first_nlink = query_nlink(&dir.join(&f_entries[first_idx].name)).unwrap_or(1);
        let largest_nlink = if largest_idx != first_idx { handles.fetch_add(1, Ordering::Relaxed); query_nlink(&dir.join(&f_entries[largest_idx].name)).unwrap_or(1) } else { first_nlink };
        if first_nlink == 1 && largest_nlink == 1 {
            own.fetch_add(f_entries.iter().map(|e| e.alloc_bytes).sum::<u64>(), Ordering::Relaxed);
        } else if first_nlink > 1 && largest_nlink > 1 {
            let mut map = shared.lock().unwrap();
            for e in f_entries { map.insert(e.file_id, e.alloc_bytes); }
        } else {
            let known: HashSet<[u8; 16]> = { let map = shared.lock().unwrap(); f_entries.iter().filter(|e| map.contains_key(&e.file_id)).map(|e| e.file_id).collect() };
            let (mut local_own, mut local_shared) = (0u64, Vec::new());
            for (i, e) in f_entries.into_iter().enumerate() {
                if known.contains(&e.file_id) { continue; }
                let nl = if i == first_idx { first_nlink } else if i == largest_idx { largest_nlink } else { handles.fetch_add(1, Ordering::Relaxed); query_nlink(&dir.join(&e.name)).unwrap_or(1) };
                if nl > 1 { local_shared.push((e.file_id, e.alloc_bytes)); } else { local_own += e.alloc_bytes; }
            }
            if local_own > 0 { own.fetch_add(local_own, Ordering::Relaxed); }
            if !local_shared.is_empty() { let mut map = shared.lock().unwrap(); for (k, v) in local_shared { map.insert(k, v); } }
        }
    });
    let map = shared.into_inner().unwrap();
    BenchOut { dirs, files: files.into_inner(), handles_opened: handles.into_inner(), own_bytes: own.into_inner(), shared_unique_bytes: map.values().sum(), shared_unique_files: map.len(), ms: t0.elapsed().as_secs_f64() * 1000.0 }
}

fn print_bench(label: &str, b: &BenchOut) {
    println!("{label:<46} | {:>8.2} ms | dirs={:<5} files={:<6} file_handles={:<6} | own={:<10} shared_uniq={} ({} files)", b.ms, b.dirs, b.files, b.handles_opened, b.own_bytes, b.shared_unique_bytes, b.shared_unique_files);
}

fn main() {
    let args: Vec<String> = env::args().collect();
    match args.get(1).map(String::as_str).unwrap_or("") {
        "inspect" => for p in &args[2..] { inspect_one(Path::new(p)); },
        "gen-bench" => gen_bench_tree(Path::new(&args[2])),
        "bench" => {
            let dir = Path::new(&args[2]);
            println!("=== Benchmark on {} ===", dir.display());
            print_bench("M1(1T) read_dir+ByHandle+GetCompressedSize", &bench_m1(dir, 1, false, 0));
            print_bench("M1(8T) read_dir+ByHandle+GetCompressedSize", &bench_m1(dir, 8, false, 0));
            print_bench("M2(1T) FindFirstBasic+FileStdInfo+FileId128", &bench_m2(dir, 1));
            print_bench("M2(8T) FindFirstBasic+FileStdInfo+FileId128", &bench_m2(dir, 8));
            print_bench("M3(1T,4k subset) CreateFile(GENERIC_READ)", &bench_m1(dir, 1, true, 4000));
            print_bench("M3(8T,4k subset) CreateFile(GENERIC_READ)", &bench_m1(dir, 8, true, 4000));
            print_bench("M4(1T) FileIdExtdDirInfo (0 file handles)", &bench_m4(dir, 1));
            print_bench("M4(8T) FileIdExtdDirInfo (0 file handles)", &bench_m4(dir, 8));
            print_bench("M5(1T) FileIdExtdDirInfo + SmartDirProbe", &bench_m5(dir, 1));
            print_bench("M5(8T) FileIdExtdDirInfo + SmartDirProbe", &bench_m5(dir, 8));
        }
        _ => std::process::exit(1),
    }
}
'@ | Set-Content -Path $rustSrc -Encoding UTF8

$probeExe = Join-Path $work "probe_bench.exe"
rustc --edition 2021 -C opt-level=3 $rustSrc -o $probeExe
Write-Output "rustc exit code: $LASTEXITCODE"

Write-Output "============================================================"
Write-Output "3. 32,000-FILE BENCHMARK WITH WINDOWS DEFENDER ENABLED"
Write-Output "============================================================"
$simDir = Join-Path $work "sim32k"
& $probeExe gen-bench $simDir
& $probeExe bench (Join-Path $simDir "node_modules")
Remove-Item -Recurse -Force $simDir -ErrorAction SilentlyContinue

Write-Output "============================================================"
Write-Output "4. WINDOWSAPPS BEFORE PYMANAGER"
Write-Output "============================================================"
$wa = "$env:LOCALAPPDATA\Microsoft\WindowsApps"
Get-ChildItem $wa -Force -ErrorAction SilentlyContinue | Select-Object Name, Length, Attributes | Format-Table -AutoSize
foreach ($f in @('python.exe', 'python3.exe', 'py.exe', 'winget.exe')) {
    $fp = Join-Path $wa $f
    if (Test-Path $fp) { & $probeExe inspect $fp }
}

Write-Output "============================================================"
Write-Output "5. INSTALL PYTHON INSTALL MANAGER (PYMANAGER 26.5 MSIX & MSI)"
Write-Output "============================================================"
$msixPath = Join-Path $work "python-manager-26.5.msix"
$msiPath  = Join-Path $work "python-manager-26.5.msi"
Invoke-WebRequest -Uri "https://www.python.org/ftp/python/pymanager/python-manager-26.5.msix" -OutFile $msixPath -UseBasicParsing
Invoke-WebRequest -Uri "https://www.python.org/ftp/python/pymanager/python-manager-26.5.msi"  -OutFile $msiPath  -UseBasicParsing

Write-Output "--- 5A. Installing python-manager-26.5.msix via Add-AppxPackage ---"
Add-AppxPackage -Path $msixPath
Get-AppxPackage *Python* | Select-Object Name, PackageFamilyName, PackageFullName, InstallLocation, Version | Format-List

Write-Output "--- WindowsApps right after Add-AppxPackage (MSIX pymanager) ---"
Get-ChildItem $wa -Force | Where-Object { $_.Name -match 'py|Python' } | Select-Object Name, Length, Attributes | Format-Table -AutoSize
foreach ($item in (Get-ChildItem $wa -Force | Where-Object { $_.Name -match '^(py|python).*\.exe$' })) {
    & $probeExe inspect $item.FullName
}

Write-Output "--- Running py / pymanager to install Python 3.13 ---"
$pyAlias = Join-Path $wa "py.exe"
if (-not (Test-Path $pyAlias)) { $pyAlias = "py" }
& $pyAlias --version
& $pyAlias list
& $pyAlias help install
& $pyAlias install 3.13 --yes 2>&1
if ($LASTEXITCODE -ne 0) {
    & $pyAlias install 3.13 -y 2>&1
}
& $pyAlias install --configure 2>&1
& $pyAlias list

Write-Output "--- Inspecting %LocalAppData%\Python after pymanager install 3.13 ---"
$localPy = "$env:LOCALAPPDATA\Python"
if (Test-Path $localPy) {
    Get-ChildItem $localPy -Depth 2 -Force | Select-Object FullName, Length, Attributes | Format-Table -AutoSize
    if (Test-Path "$localPy\bin") {
        foreach ($item in (Get-ChildItem "$localPy\bin" -Force)) {
            & $probeExe inspect $item.FullName
        }
    }
    foreach ($core in (Get-ChildItem $localPy -Directory -Filter "pythoncore-*")) {
        $cexe = Join-Path $core.FullName "python.exe"
        if (Test-Path $cexe) {
            & $probeExe inspect $cexe
            & $cexe -I -c "import sys, site; print('EXE:', sys.executable); print('PREFIX:', sys.prefix); print('SITES:', site.getsitepackages()); print('USERSITE:', site.getusersitepackages())"
        }
    }
}
Write-Output "--- WindowsApps after pymanager install 3.13 ---"
foreach ($item in (Get-ChildItem $wa -Force | Where-Object { $_.Name -match '^(py|python).*\.exe$' })) {
    & $probeExe inspect $item.FullName
}
Write-Output "--- PEP 514 HKCU:\Software\Python after MSIX pymanager ---"
if (Test-Path "HKCU:\Software\Python") {
    Get-ChildItem "HKCU:\Software\Python" -Recurse | ForEach-Object {
        Write-Output "KEY: $($_.Name)"
        Get-ItemProperty $_.PSPath | Format-List
    }
}

Write-Output "--- 5B. Removing MSIX pymanager and testing python-manager-26.5.msi ---"
Get-AppxPackage *PythonManager* | Remove-AppxPackage
Start-Process msiexec.exe -ArgumentList "/i `"$msiPath`" /qn" -Wait -NoNewWindow
Write-Output "WindowsApps python.exe after MSIX removal + MSI install:"
foreach ($f in @('python.exe', 'python3.exe', 'py.exe')) {
    $fp = Join-Path $wa $f
    if (Test-Path $fp) { & $probeExe inspect $fp }
}
foreach ($p in @("C:\Windows\py.exe", "$env:ProgramFiles\PythonManager\py.exe", "$env:LOCALAPPDATA\Programs\Python\Launcher\py.exe")) {
    if (Test-Path $p) { & $probeExe inspect $p }
}
Get-Command py, pymanager, python, python3 -All -ErrorAction SilentlyContinue | Select-Object Name, Source | Format-Table -AutoSize

Write-Output "============================================================"
Write-Output "6. CONDA, NPM, PNPM PACKAGE METADATA & HARDLINKS ON WINDOWS"
Write-Output "============================================================"
function Show-LineEndingsAndSample([string]$label, [string]$filePath, [int]$maxLines = 12) {
    if (-not (Test-Path $filePath)) { Write-Output "$label : MISSING ($filePath)"; return }
    $bytes = [System.IO.File]::ReadAllBytes($filePath)
    $crlf = 0; $lfOnly = 0
    for ($i = 0; $i -lt $bytes.Length; $i++) {
        if ($bytes[$i] -eq 10) {
            if ($i -gt 0 -and $bytes[$i - 1] -eq 13) { $crlf++ } else { $lfOnly++ }
        }
    }
    Write-Output "$label ($filePath) -> size=$($bytes.Length), CRLF=$crlf, LF_only=$lfOnly"
    Get-Content $filePath -TotalCount $maxLines | ForEach-Object { Write-Output "  | $_" }
}

Write-Output "--- 6A. CONDA BASE & NAMED SUB-ENV ---"
$condaRoot = $env:CONDA
if (-not $condaRoot -or -not (Test-Path $condaRoot)) { $condaRoot = "C:\Miniconda" }
if (Test-Path $condaRoot) {
    Write-Output "Conda root: $condaRoot"
    Get-ChildItem $condaRoot | Select-Object Name, Mode | Format-Table -AutoSize
    Write-Output "Has Lib\site-packages: $(Test-Path "$condaRoot\Lib\site-packages") | Has lib: $(Test-Path "$condaRoot\lib")"
    Show-LineEndingsAndSample "Base conda-meta\history" "$condaRoot\conda-meta\history" 20
    $sampleJson = Get-ChildItem "$condaRoot\conda-meta\*.json" | Select-Object -First 1
    if ($sampleJson) { Show-LineEndingsAndSample "Sample conda-meta json" $sampleJson.FullName 25 }
    $sampleDist = Get-ChildItem "$condaRoot\Lib\site-packages\*.dist-info" | Select-Object -First 2
    foreach ($d in $sampleDist) {
        Show-LineEndingsAndSample "$($d.Name)/INSTALLER" (Join-Path $d.FullName "INSTALLER") 5
        Show-LineEndingsAndSample "$($d.Name)/REQUESTED" (Join-Path $d.FullName "REQUESTED") 5
        Show-LineEndingsAndSample "$($d.Name)/METADATA"  (Join-Path $d.FullName "METADATA")  10
        Show-LineEndingsAndSample "$($d.Name)/RECORD"    (Join-Path $d.FullName "RECORD")    12
    }
    & "$condaRoot\Scripts\conda.exe" create -n sub311 python=3.11 pip six -y | Out-Null
    & "$condaRoot\Scripts\conda.exe" create -p "$work\p_conda_env" python=3.11 six -y | Out-Null
    Show-LineEndingsAndSample "~/.conda/environments.txt" "$env:USERPROFILE\.conda\environments.txt" 20
    $subDir = "$condaRoot\envs\sub311"
    if (Test-Path $subDir) {
        Write-Output "Sub-env ($subDir) entries:"
        Get-ChildItem $subDir | Select-Object Name, Mode | Format-Table -AutoSize
        Write-Output "Sub-env Has Lib\site-packages: $(Test-Path "$subDir\Lib\site-packages") | Has lib: $(Test-Path "$subDir\lib")"
        Show-LineEndingsAndSample "Sub-env conda-meta\history" "$subDir\conda-meta\history" 20
        $sixDist = Get-ChildItem "$subDir\Lib\site-packages\six-*.dist-info" | Select-Object -First 1
        if ($sixDist) {
            Show-LineEndingsAndSample "Sub-env six/INSTALLER" (Join-Path $sixDist.FullName "INSTALLER") 5
            Show-LineEndingsAndSample "Sub-env six/REQUESTED" (Join-Path $sixDist.FullName "REQUESTED") 5
            Show-LineEndingsAndSample "Sub-env six/RECORD"    (Join-Path $sixDist.FullName "RECORD")    12
        }
    }
}

Write-Output "--- 6B. NPM GLOBAL DEFAULT & CUSTOM PREFIX ---"
Write-Output "Default npm prefix: $(npm config get prefix)"
Write-Output "Default npm root -g: $(npm root -g)"
npm install -g is-odd@3.0.1 --no-audit --no-fund | Out-Null
if (Test-Path "$env:APPDATA\npm") {
    Get-ChildItem "$env:APPDATA\npm" -Depth 2 | Select-Object FullName | Format-Table -AutoSize
}
$customPrefix = Join-Path $work "custom-npm-global"
npm config set prefix $customPrefix
npm install -g is-number@7.0.0 --no-audit --no-fund | Out-Null
Show-LineEndingsAndSample "~/.npmrc after npm config set prefix" "$env:USERPROFILE\.npmrc" 10
Get-ChildItem $customPrefix -Depth 2 | Select-Object FullName | Format-Table -AutoSize

Write-Output "--- 6C. PNPM GLOBAL ---"
$env:PNPM_HOME = "$env:LOCALAPPDATA\pnpm"
New-Item -ItemType Directory -Force -Path $env:PNPM_HOME | Out-Null
$env:PATH = "$env:PNPM_HOME;$env:PATH"
pnpm add -g is-odd@3.0.1 | Out-Null
Write-Output "pnpm root -g: $(pnpm root -g)"
Write-Output "pnpm store path: $(pnpm store path)"
Get-ChildItem "$env:LOCALAPPDATA\pnpm" -Depth 4 -Force | Select-Object FullName | Format-Table -AutoSize
foreach ($pj in (Get-ChildItem "$env:LOCALAPPDATA\pnpm\global" -Recurse -Filter "package.json" -Depth 3 -ErrorAction SilentlyContinue)) {
    Show-LineEndingsAndSample "pnpm global package.json" $pj.FullName 20
}
$pnpmSampleFile = Get-ChildItem "$env:LOCALAPPDATA\pnpm\global" -Recurse -Filter "index.js" -ErrorAction SilentlyContinue | Select-Object -First 1
if ($pnpmSampleFile) {
    & $probeExe inspect $pnpmSampleFile.FullName
}

Write-Output "=== PROBE-PY-PKGS COMPLETE ==="
