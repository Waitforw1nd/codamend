//! Windows 平台原语，按文件系统、宿主探针、进程控制与资源读取拆分。
#![allow(dead_code)]

pub mod fs;
pub mod host;
pub mod process;
mod resources;

use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub use fs::*;
pub use host::*;
pub use process::*;
pub use resources::read_pe_rcdata_utf8;

/// 系统 PATH 缺失基本目录时的兜底基准。
pub const BASE_PATH: &str =
    r"C:\Windows\system32;C:\Windows;C:\Windows\System32\Wbem;C:\Windows\System32\WindowsPowerShell\v1.0\";

/// 当前进程的环境变量；设成空的等于没设。
pub fn env(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|v| !v.is_empty())
}

/// PATH 里的目录：相对路径会落到当前目录（可能是别人的仓库），UNC 网络共享会触发数十秒 SMB 阻塞超时，一律过滤。
pub fn path_dirs<T: AsRef<OsStr> + ?Sized>(path: &T) -> impl Iterator<Item = PathBuf> {
    std::env::split_paths(path).filter(|dir| is_local_drive_path(dir))
}

/// 现在的时间，1970 年以来的秒数。
pub fn now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// 写进 Windows PowerShell 命令行的完整单引号路径引用（不使用 `~`，单引号杜绝 `$` 变量展开）。
pub fn quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "''"))
}

/// 会话一开始所在的目录。
pub fn start_dir(env: &BTreeMap<String, String>) -> &Path {
    env.get("USERPROFILE")
        .or_else(|| env.get("HOME"))
        .map(Path::new)
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| Path::new(r"C:\"))
}

pub fn in_wsl() -> bool {
    false
}

/// 容器和 WSL 才有外部注入的会话初始环境，原生 Windows 直接读注册表。
pub fn given_env() -> Option<(Vec<u8>, bool)> {
    None
}

pub fn is_musl() -> bool {
    false
}

pub fn glibc() -> Option<(u64, u64)> {
    None
}

/// 在首次调用 `SHGetKnownFolderPath` / Shell COM 之前先完成一次回环套接字初始化。
///
/// 部分 Windows 机器装有第三方 Winsock LSP，首次 `WSASocketW` 会在持有 `LoaderLock` 时调 `SHGetSpecialFolderPathW`；
/// 若另一线程同时首次进入 `SHGetKnownFolderPath`（持有 `windows.storage` 初始化锁再去解析延迟加载 DLL），会形成操作系统级 AB-BA 死锁。
pub fn warm_winsock_before_shell() {
    static READY: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    READY.get_or_init(|| {
        let _ = std::net::UdpSocket::bind("127.0.0.1:0");
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hold_stopped_and_reserve_work_without_panicking() {
        let dir = temp_dir("win-sys");
        let guard = hold();
        assert!(!stopped());
        drop(guard);
        let reserved = dir.join("reserve.bin");
        reserve(&reserved, 128 << 10).unwrap();
        assert_eq!(std::fs::metadata(&reserved).unwrap().len(), 128 << 10);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn path_dirs_filters_unc_and_profile_home_rejects_redirected_dirs() {
        let raw = r"\\192.0.2.1\share\bin;//192.0.2.1/other/bin;\\?\UNC\192.0.2.1\share\bin;.\rel;C:rel;\root_rel;\\.\pipe\foo;C:\Windows\System32;\\?\D:\tools\bin";
        let got: Vec<PathBuf> = path_dirs(raw).collect();
        assert_eq!(got, vec![PathBuf::from(r"C:\Windows\System32"), PathBuf::from(r"\\?\D:\tools\bin")]);

        let fake_home = temp_dir("fake-home");
        assert!(!is_real_profile_home(&fake_home), "临时目录绝不能被当作进程真实家目录");
        std::fs::remove_dir_all(fake_home).unwrap();
    }
}
