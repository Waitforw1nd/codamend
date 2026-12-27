//! Windows 注册表读写与可替换根抽象。
//!
//! 红线约束：
//! 1. 测试绝不触碰本机真实环境变量，一律通过 `RegRoot::Redirected` 或环境变量 `CODAMEND_TEST_REG_ROOT`
//!    重定向到 `HKCU\Software\codamend-test\...` 之下。
//! 2. 读取时必须保留未展开 `%VAR%` 的原文与原始值类型（`REG_SZ` / `REG_EXPAND_SZ` / 其他）。
//! 3. 第一步仅实现只读查询与 `.reg` 备份导出；写入与 `WM_SETTINGCHANGE` 广播留到第三步。

#[cfg(windows)]
use std::fs;
use std::{collections::BTreeMap, io, path::Path};

use serde::{Deserialize, Serialize};

/// 测试换根环境变量名：设置后所有注册表读写重定向至 `HKCU\Software\codamend-test\...`。
pub const ENV_TEST_REG_ROOT: &str = "CODAMEND_TEST_REG_ROOT";

/// 测试重定向允许的命名前缀（位于 `HKCU` 下），防止误配置指回真实 `Environment`。
pub const TEST_PREFIX_GUARD: &str = r"software\codamend-test";

/// 系统环境变量所在的注册表子项（`HKLM` 下）。
pub const SYSTEM_ENV_SUBKEY: &str = r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment";

/// 用户环境变量所在的注册表子项（`HKCU` 下）。
pub const USER_ENV_SUBKEY: &str = "Environment";

/// `cmd.exe` 启动自动执行命令所在的子项。
pub const CMD_AUTORUN_SUBKEY: &str = r"Software\Microsoft\Command Processor";

/// Windows “已安装的应用”登记位置（配合 `HKLM` 与 `HKCU` 共三处）。
pub const UNINSTALL_SUBKEYS: &[(RegHive, &str)] = &[
    (RegHive::Hklm, r"Software\Microsoft\Windows\CurrentVersion\Uninstall"),
    (RegHive::Hklm, r"Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall"),
    (RegHive::Hkcu, r"Software\Microsoft\Windows\CurrentVersion\Uninstall"),
];

/// PEP 514 Python 官方与第三方发行版注册位置（`HKLM\Software\Python`、`WOW6432Node` 与 `HKCU\Software\Python`）。
pub const PYTHON_PEP514_SUBKEYS: &[(RegHive, &str)] = &[
    (RegHive::Hklm, r"Software\Python"),
    (RegHive::Hklm, r"Software\WOW6432Node\Software\Python"),
    (RegHive::Hkcu, r"Software\Python"),
];

/// 注册表根键。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RegHive {
    Hklm,
    Hkcu,
}

impl RegHive {
    pub fn short_name(self) -> &'static str {
        match self {
            Self::Hklm => "HKLM",
            Self::Hkcu => "HKCU",
        }
    }

    pub fn full_name(self) -> &'static str {
        match self {
            Self::Hklm => "HKEY_LOCAL_MACHINE",
            Self::Hkcu => "HKEY_CURRENT_USER",
        }
    }
}

/// 注册表值类型。撤销时必须连同原始类型一字不差地写回。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "code", rename_all = "snake_case")]
pub enum RegType {
    /// `REG_SZ` (1)：定长字面字符串，系统不会展开其中的 `%VAR%`。
    Sz,
    /// `REG_EXPAND_SZ` (2)：可展开环境变量引用的字符串，`PATH` 应当使用此类型。
    ExpandSz,
    /// 其他原始注册表类型编号（如 `REG_MULTI_SZ` = 7、`REG_DWORD` = 4 等）。
    Other(u32),
}

impl RegType {
    pub const REG_NONE: u32 = 0;
    pub const REG_SZ: u32 = 1;
    pub const REG_EXPAND_SZ: u32 = 2;
    pub const REG_BINARY: u32 = 3;
    pub const REG_DWORD: u32 = 4;
    pub const REG_DWORD_BIG_ENDIAN: u32 = 5;
    pub const REG_MULTI_SZ: u32 = 7;
    pub const REG_QWORD: u32 = 11;

    pub fn from_raw(code: u32) -> Self {
        match code {
            Self::REG_SZ => Self::Sz,
            Self::REG_EXPAND_SZ => Self::ExpandSz,
            other => Self::Other(other),
        }
    }

    pub fn to_raw(self) -> u32 {
        match self {
            Self::Sz => Self::REG_SZ,
            Self::ExpandSz => Self::REG_EXPAND_SZ,
            Self::Other(code) => code,
        }
    }

    pub fn expands_vars(self) -> bool {
        matches!(self, Self::ExpandSz)
    }
}

/// 未展开 `%VAR%` 的注册表原始值与类型。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegValue {
    pub kind: RegType,
    /// 未展开的字符串原文；对于 `REG_DWORD` 等数值类型则保存十进制文本以便盘点直接判读。
    pub text: String,
    /// 非字符串类型或含特殊字节（奇数字节、孤立代理项）时保留原始字节，确保撤销一字不差。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_bytes: Option<Vec<u8>>,
}

impl RegValue {
    pub fn sz(text: impl Into<String>) -> Self {
        Self { kind: RegType::Sz, text: text.into(), raw_bytes: None }
    }

    pub fn expand_sz(text: impl Into<String>) -> Self {
        Self { kind: RegType::ExpandSz, text: text.into(), raw_bytes: None }
    }

    pub fn dword(val: u32) -> Self {
        Self {
            kind: RegType::Other(RegType::REG_DWORD),
            text: val.to_string(),
            raw_bytes: Some(val.to_le_bytes().to_vec()),
        }
    }
}

/// 注册表根抽象：正式运行访问真实 `HKLM`/`HKCU`，测试时重定向到 `HKCU\Software\codamend-test\...`。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", content = "prefix", rename_all = "snake_case")]
pub enum RegRoot {
    /// 真实系统注册表；若进程设置了 `CODAMEND_TEST_REG_ROOT`，`resolve()` 仍会自动走测试根。
    #[default]
    Real,
    /// 重定向到 `HKCU\<prefix>\HKLM\...` 与 `HKCU\<prefix>\HKCU\...`，`<prefix>` 必须在 `Software\codamend-test` 下。
    Redirected(String),
}

impl RegRoot {
    /// 读取环境变量 `CODAMEND_TEST_REG_ROOT` 决定使用真实根还是测试根。
    pub fn from_env() -> io::Result<Self> {
        match std::env::var(ENV_TEST_REG_ROOT) {
            Ok(val) if !val.trim().is_empty() => Self::redirected(val),
            _ => Ok(Self::Real),
        }
    }

    /// 构造测试换根，强制校验前缀位于 `HKCU\Software\codamend-test` 之下，杜绝误写本机真实环境。
    pub fn redirected(raw: impl AsRef<str>) -> io::Result<Self> {
        let trimmed = raw.as_ref().trim().replace('/', r"\");
        let stripped = trimmed
            .strip_prefix(r"HKCU\")
            .or_else(|| trimmed.strip_prefix(r"hkcu\"))
            .or_else(|| trimmed.strip_prefix(r"HKEY_CURRENT_USER\"))
            .or_else(|| trimmed.strip_prefix(r"hkey_current_user\"))
            .unwrap_or(&trimmed)
            .trim_matches('\\');
        let lower = stripped.to_ascii_lowercase();
        let allowed = lower == TEST_PREFIX_GUARD || lower.starts_with(&format!(r"{TEST_PREFIX_GUARD}\"));
        if !allowed || stripped.split('\\').any(|seg| seg == "..") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(r"测试注册表根必须位于 HKCU\Software\codamend-test 之下，拒绝使用：{}", raw.as_ref()),
            ));
        }
        Ok(Self::Redirected(stripped.to_owned()))
    }

    pub fn is_redirected(&self) -> bool {
        matches!(self, Self::Redirected(_))
    }

    /// 解析实际应当打开的 `(RegHive, 子项路径)`；即使传入 `RegRoot::Real`，只要环境变量设了 `CODAMEND_TEST_REG_ROOT` 也优先换根。
    pub fn resolve(&self, hive: RegHive, subkey: &str) -> io::Result<(RegHive, String)> {
        let sub = subkey.trim_matches('\\');
        let active = match self {
            Self::Redirected(prefix) => Some(prefix.clone()),
            Self::Real => match Self::from_env()? {
                Self::Redirected(prefix) => Some(prefix),
                Self::Real => None,
            },
        };
        Ok(match active {
            None => (hive, sub.to_owned()),
            Some(prefix) if sub.is_empty() => (RegHive::Hkcu, format!(r"{prefix}\{}", hive.short_name())),
            Some(prefix) => (RegHive::Hkcu, format!(r"{prefix}\{}\{sub}", hive.short_name())),
        })
    }

    /// 解析系统或用户 `Environment` 键的实际位置。
    pub fn env_location(&self, hive: RegHive) -> io::Result<(RegHive, String)> {
        let subkey = match hive {
            RegHive::Hklm => SYSTEM_ENV_SUBKEY,
            RegHive::Hkcu => USER_ENV_SUBKEY,
        };
        self.resolve(hive, subkey)
    }
}

#[cfg(windows)]
type Hkey = isize;

// 64 位 Windows 上预定义根键由 32 位有符号数符号扩展而来（如 0xFFFFFFFF_80000001），零扩展会报无效句柄。
#[cfg(windows)]
const HKEY_CURRENT_USER: Hkey = 0x8000_0001u32 as i32 as isize;
#[cfg(windows)]
const HKEY_LOCAL_MACHINE: Hkey = 0x8000_0002u32 as i32 as isize;

#[cfg(windows)]
const KEY_READ: u32 = 0x0002_0019;

#[cfg(windows)]
const ERROR_SUCCESS: i32 = 0;
#[cfg(windows)]
const ERROR_FILE_NOT_FOUND: i32 = 2;
#[cfg(windows)]
const ERROR_PATH_NOT_FOUND: i32 = 3;
#[cfg(windows)]
const ERROR_MORE_DATA: i32 = 234;
#[cfg(windows)]
const ERROR_NO_MORE_ITEMS: i32 = 259;

// 第一步生产代码只声明只读注册表 API；不带 RRF_NOEXPAND 的 RegGetValueW 会展开 %VAR% 并谎报成 REG_SZ，一律不用。
#[cfg(windows)]
#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegOpenKeyExW(hkey: Hkey, sub_key: *const u16, options: u32, sam_desired: u32, phk_result: *mut Hkey) -> i32;
    fn RegCloseKey(hkey: Hkey) -> i32;
    fn RegQueryValueExW(
        hkey: Hkey,
        value_name: *const u16,
        reserved: *mut u32,
        lp_type: *mut u32,
        lp_data: *mut u8,
        lpcb_data: *mut u32,
    ) -> i32;
    fn RegQueryInfoKeyW(
        hkey: Hkey,
        lp_class: *mut u16,
        lpcch_class: *mut u32,
        lp_reserved: *mut u32,
        lpc_sub_keys: *mut u32,
        lpcb_max_sub_key_len: *mut u32,
        lpcb_max_class_len: *mut u32,
        lpc_values: *mut u32,
        lpcb_max_value_name_len: *mut u32,
        lpcb_max_value_len: *mut u32,
        lpcb_security_descriptor: *mut u32,
        lpft_last_write_time: *mut [u32; 2],
    ) -> i32;
    fn RegEnumValueW(
        hkey: Hkey,
        dw_index: u32,
        lp_value_name: *mut u16,
        lpcch_value_name: *mut u32,
        lp_reserved: *mut u32,
        lp_type: *mut u32,
        lp_data: *mut u8,
        lpcb_data: *mut u32,
    ) -> i32;
    fn RegEnumKeyExW(
        hkey: Hkey,
        dw_index: u32,
        lp_name: *mut u16,
        lpcch_name: *mut u32,
        lp_reserved: *mut u32,
        lp_class: *mut u16,
        lpcch_class: *mut u32,
        lpft_last_write_time: *mut [u32; 2],
    ) -> i32;
}

#[cfg(windows)]
struct OpenedKey(Hkey);

#[cfg(windows)]
impl Drop for OpenedKey {
    fn drop(&mut self) {
        // SAFETY: `self.0` 由 `RegOpenKeyExW` 成功返回，只在生命周期结束时关闭一次。
        unsafe { _ = RegCloseKey(self.0) };
    }
}

#[cfg(windows)]
fn hive_handle(hive: RegHive) -> Hkey {
    match hive {
        RegHive::Hklm => HKEY_LOCAL_MACHINE,
        RegHive::Hkcu => HKEY_CURRENT_USER,
    }
}

#[cfg(windows)]
fn to_wide(s: &str) -> io::Result<Vec<u16>> {
    if s.contains('\0') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "注册表路径或键名含有空字符"));
    }
    Ok(s.encode_utf16().chain(std::iter::once(0)).collect())
}

#[cfg(windows)]
fn open_key_read(actual_hive: RegHive, actual_subkey: &str) -> io::Result<Option<OpenedKey>> {
    let wide = to_wide(actual_subkey)?;
    let mut hkey: Hkey = 0;
    // SAFETY: `wide` 以 `0u16` 结尾且在调用期间存活，`hkey` 为有效输出指针。
    let status = unsafe { RegOpenKeyExW(hive_handle(actual_hive), wide.as_ptr(), 0, KEY_READ, &mut hkey) };
    match status {
        ERROR_SUCCESS => Ok(Some(OpenedKey(hkey))),
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(None),
        other => Err(io::Error::from_raw_os_error(other)),
    }
}

#[cfg(windows)]
fn query_key_limits(hkey: Hkey) -> io::Result<(u32, u32, u32)> {
    let mut max_subkey_cch: u32 = 0;
    let mut max_value_name_cch: u32 = 0;
    let mut max_value_data_cb: u32 = 0;
    // SAFETY: `hkey` 为已打开的注册表只读句柄，输出指针均指向当前栈变量，无需的字段均传空指针。
    let status = unsafe {
        RegQueryInfoKeyW(
            hkey,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut max_subkey_cch,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut max_value_name_cch,
            &mut max_value_data_cb,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status));
    }
    Ok((max_subkey_cch, max_value_name_cch, max_value_data_cb))
}

#[cfg(windows)]
fn query_value_with_cap(hkey: Hkey, name: &str, initial_cap: usize) -> io::Result<Option<RegValue>> {
    let wide_name = to_wide(name)?;
    let mut buf = vec![0u8; initial_cap.max(2)];
    for _ in 0..16 {
        let mut raw_type: u32 = 0;
        let mut cb_data: u32 = u32::try_from(buf.len()).unwrap_or(u32::MAX);
        // SAFETY: `hkey` 有效，`wide_name` 以 `0u16` 结尾，`buf` 可写长度与 `cb_data` 一致。
        let status = unsafe {
            RegQueryValueExW(
                hkey,
                wide_name.as_ptr(),
                std::ptr::null_mut(),
                &mut raw_type,
                buf.as_mut_ptr(),
                &mut cb_data,
            )
        };
        match status {
            ERROR_SUCCESS => {
                let actual_len = (cb_data as usize).min(buf.len());
                buf.truncate(actual_len);
                return Ok(Some(decode_reg_value(raw_type, buf)));
            }
            ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => return Ok(None),
            ERROR_MORE_DATA => {
                let next = (cb_data as usize).max(buf.len().saturating_mul(2)).saturating_add(16);
                buf.resize(next, 0);
            }
            other => return Err(io::Error::from_raw_os_error(other)),
        }
    }
    Err(io::Error::from_raw_os_error(ERROR_MORE_DATA))
}

#[cfg(windows)]
fn read_values_resolved(actual_hive: RegHive, actual_subkey: &str) -> io::Result<BTreeMap<String, RegValue>> {
    let Some(key) = open_key_read(actual_hive, actual_subkey)? else {
        return Ok(BTreeMap::new());
    };
    let (_, max_name_cch, max_data_cb) = query_key_limits(key.0)?;
    let mut name_buf = vec![0u16; (max_name_cch as usize).saturating_add(2).max(64)];
    let mut data_buf = vec![0u8; (max_data_cb as usize).saturating_add(16).max(64)];
    let mut values = BTreeMap::new();
    let mut index: u32 = 0;
    let mut retries: u8 = 0;

    loop {
        let mut name_cch = u32::try_from(name_buf.len()).unwrap_or(u32::MAX);
        let mut raw_type: u32 = 0;
        let mut data_cb = u32::try_from(data_buf.len()).unwrap_or(u32::MAX);
        // SAFETY: `name_buf`（按 WCHAR 计）与 `data_buf`（按字节计）容量均传入对应长度入参。
        let status = unsafe {
            RegEnumValueW(
                key.0,
                index,
                name_buf.as_mut_ptr(),
                &mut name_cch,
                std::ptr::null_mut(),
                &mut raw_type,
                data_buf.as_mut_ptr(),
                &mut data_cb,
            )
        };
        match status {
            ERROR_NO_MORE_ITEMS => break,
            ERROR_SUCCESS => {
                let nlen = (name_cch as usize).min(name_buf.len());
                let dlen = (data_cb as usize).min(data_buf.len());
                let name = String::from_utf16_lossy(&name_buf[..nlen]);
                let bytes = data_buf[..dlen].to_vec();
                values.insert(name, decode_reg_value(raw_type, bytes));
                index = index.saturating_add(1);
                retries = 0;
            }
            // 枚举期间若有其它进程并发写入更长的键名或数据，重查上限并扩容后重试同一序号。
            ERROR_MORE_DATA if retries < 16 => {
                retries += 1;
                let (_, refreshed_name, refreshed_data) = query_key_limits(key.0).unwrap_or((0, 0, 0));
                let next_name =
                    (refreshed_name as usize).saturating_add(2).max(name_buf.len().saturating_mul(2)).min(32_768);
                let next_data = (data_cb as usize)
                    .max(refreshed_data as usize)
                    .max(data_buf.len().saturating_mul(2))
                    .saturating_add(16);
                name_buf.resize(next_name, 0);
                data_buf.resize(next_data, 0);
            }
            other => return Err(io::Error::from_raw_os_error(other)),
        }
    }
    Ok(values)
}

#[cfg(windows)]
fn list_subkeys_resolved(actual_hive: RegHive, actual_subkey: &str) -> io::Result<Vec<String>> {
    let Some(key) = open_key_read(actual_hive, actual_subkey)? else {
        return Ok(Vec::new());
    };
    let (max_subkey_cch, _, _) = query_key_limits(key.0)?;
    let mut name_buf = vec![0u16; (max_subkey_cch as usize).saturating_add(2).max(260)];
    let mut subkeys = Vec::new();
    let mut index: u32 = 0;
    let mut retries: u8 = 0;

    loop {
        let mut name_cch = u32::try_from(name_buf.len()).unwrap_or(u32::MAX);
        // SAFETY: `name_buf` 容量以 WCHAR 传入 `name_cch`，其余可选输出传空指针。
        let status = unsafe {
            RegEnumKeyExW(
                key.0,
                index,
                name_buf.as_mut_ptr(),
                &mut name_cch,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        match status {
            ERROR_NO_MORE_ITEMS => break,
            ERROR_SUCCESS => {
                let nlen = (name_cch as usize).min(name_buf.len());
                subkeys.push(String::from_utf16_lossy(&name_buf[..nlen]));
                index = index.saturating_add(1);
                retries = 0;
            }
            ERROR_MORE_DATA if retries < 16 => {
                retries += 1;
                name_buf.resize(name_buf.len().saturating_mul(2).min(32_768), 0);
            }
            other => return Err(io::Error::from_raw_os_error(other)),
        }
    }
    subkeys.sort();
    Ok(subkeys)
}

#[cfg(windows)]
fn collect_reg_tree(
    actual_hive: RegHive,
    actual_subkey: &str,
    logical_path: &str,
    depth: usize,
    sections: &mut Vec<(String, BTreeMap<String, RegValue>)>,
) -> io::Result<()> {
    if depth > 64 {
        return Ok(());
    }
    if open_key_read(actual_hive, actual_subkey)?.is_none() {
        if depth == 0 {
            return Err(io::Error::from_raw_os_error(ERROR_FILE_NOT_FOUND));
        }
        return Ok(());
    }
    let values = read_values_resolved(actual_hive, actual_subkey)?;
    let children = list_subkeys_resolved(actual_hive, actual_subkey)?;
    sections.push((logical_path.to_owned(), values));
    for child in children {
        let child_actual = if actual_subkey.is_empty() { child.clone() } else { format!(r"{actual_subkey}\{child}") };
        let child_logical = format!(r"{logical_path}\{child}");
        collect_reg_tree(actual_hive, &child_actual, &child_logical, depth + 1, sections)?;
    }
    Ok(())
}

#[cfg(not(windows))]
fn unsupported() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "仅 Windows 支持访问注册表")
}

/// 将原始注册表类型编号和字节解码为保留未展开原文的 `RegValue`。
fn decode_reg_value(raw_type: u32, bytes: Vec<u8>) -> RegValue {
    let kind = RegType::from_raw(raw_type);
    match kind {
        RegType::Sz | RegType::ExpandSz => {
            let (pairs, rem) = bytes.as_chunks::<2>();
            let mut words: Vec<u16> = pairs.iter().copied().map(u16::from_le_bytes).collect();
            // 安装程序写出的值末尾可能有 0 个、1 个或多个 0u16，甚至 cbData == 0；必须循环剥净。
            while words.last() == Some(&0) {
                words.pop();
            }
            let has_odd_byte = !rem.is_empty();
            match String::from_utf16(&words) {
                Ok(text) if !has_odd_byte => RegValue { kind, text, raw_bytes: None },
                Ok(text) => RegValue { kind, text, raw_bytes: Some(bytes) },
                Err(_) => {
                    let text = String::from_utf16_lossy(&words);
                    RegValue { kind, text, raw_bytes: Some(bytes) }
                }
            }
        }
        // `Uninstall` 与 PEP 514 里的 `SystemComponent`、`WindowsInstaller`、`ManagedByPyManager` 等
        // 均为 `REG_DWORD`，转成十进制文本便于上层直接判读 `"1"`，同时在 `raw_bytes` 保留原字节。
        RegType::Other(RegType::REG_DWORD) => {
            let text = if let Ok(arr) = <[u8; 4]>::try_from(bytes.as_slice()) {
                u32::from_le_bytes(arr).to_string()
            } else {
                hex_encode(&bytes)
            };
            RegValue { kind, text, raw_bytes: Some(bytes) }
        }
        RegType::Other(RegType::REG_DWORD_BIG_ENDIAN) => {
            let text = if let Ok(arr) = <[u8; 4]>::try_from(bytes.as_slice()) {
                u32::from_be_bytes(arr).to_string()
            } else {
                hex_encode(&bytes)
            };
            RegValue { kind, text, raw_bytes: Some(bytes) }
        }
        RegType::Other(RegType::REG_QWORD) => {
            let text = if let Ok(arr) = <[u8; 8]>::try_from(bytes.as_slice()) {
                u64::from_le_bytes(arr).to_string()
            } else {
                hex_encode(&bytes)
            };
            RegValue { kind, text, raw_bytes: Some(bytes) }
        }
        RegType::Other(RegType::REG_MULTI_SZ) => {
            let mut words: Vec<u16> = bytes.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).collect();
            while words.last() == Some(&0) {
                words.pop();
            }
            let text = if words.is_empty() {
                String::new()
            } else {
                words.split(|&w| w == 0).map(String::from_utf16_lossy).collect::<Vec<_>>().join("\n")
            };
            RegValue { kind, text, raw_bytes: Some(bytes) }
        }
        RegType::Other(_) => {
            let text = hex_encode(&bytes);
            RegValue { kind, text, raw_bytes: Some(bytes) }
        }
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn escape_reg_quoted(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str(r"\\"),
            '"' => out.push_str(r#"\""#),
            other => out.push(other),
        }
    }
    out
}

fn utf16le_nul_bytes(s: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity((s.len() + 1) * 2);
    for unit in s.encode_utf16().chain(std::iter::once(0u16)) {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

fn append_reg_hex(out: &mut String, lhs: &str, type_code: u32, bytes: &[u8]) {
    let prefix = format!("{lhs}hex({type_code:x}):");
    out.push_str(&prefix);
    if bytes.is_empty() {
        out.push_str("\r\n");
        return;
    }
    let mut col = prefix.chars().count();
    for (idx, &byte) in bytes.iter().enumerate() {
        let is_last = idx + 1 == bytes.len();
        // 与系统 `reg.exe export` 的 80 列折行对齐：非末字节需容纳 `xx,\` 共 4 列，末字节 `xx` 共 2 列。
        let needed = if is_last { 2 } else { 4 };
        if idx > 0 && col + needed > 79 {
            out.push_str("\\\r\n  ");
            col = 2;
        }
        const HEX: &[u8; 16] = b"0123456789abcdef";
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
        col += 2;
        if !is_last {
            out.push(',');
            col += 1;
        }
    }
    out.push_str("\r\n");
}

fn append_reg_value(out: &mut String, name: &str, val: &RegValue) {
    let lhs = if name.is_empty() { "@=".to_owned() } else { format!("\"{}\"=", escape_reg_quoted(name)) };
    match val.kind {
        // `.reg` 引号字面量不支持跨行或 `\n` 转义：含换行、内嵌 NUL 或原始畸形字节时改用 `hex(1):` 才能一字不差导回。
        RegType::Sz => {
            if val.raw_bytes.is_none() && !val.text.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
                out.push_str(&lhs);
                out.push('"');
                out.push_str(&escape_reg_quoted(&val.text));
                out.push_str("\"\r\n");
            } else {
                let raw = val.raw_bytes.clone().unwrap_or_else(|| utf16le_nul_bytes(&val.text));
                append_reg_hex(out, &lhs, RegType::REG_SZ, &raw);
            }
        }
        RegType::ExpandSz => {
            let raw = val.raw_bytes.clone().unwrap_or_else(|| utf16le_nul_bytes(&val.text));
            append_reg_hex(out, &lhs, RegType::REG_EXPAND_SZ, &raw);
        }
        RegType::Other(RegType::REG_DWORD) => {
            let parsed_dword = match val.raw_bytes.as_deref() {
                Some(b) => <[u8; 4]>::try_from(b).ok().map(u32::from_le_bytes),
                None => val.text.parse::<u32>().ok(),
            };
            if let Some(n) = parsed_dword {
                out.push_str(&format!("{lhs}dword:{n:08x}\r\n"));
            } else {
                let raw = val.raw_bytes.as_deref().unwrap_or(&[]);
                append_reg_hex(out, &lhs, RegType::REG_DWORD, raw);
            }
        }
        RegType::Other(code) => {
            let raw = val.raw_bytes.as_deref().unwrap_or(&[]);
            append_reg_hex(out, &lhs, code, raw);
        }
    }
}

fn format_reg_sections(sections: &[(String, BTreeMap<String, RegValue>)]) -> String {
    let mut out = String::from("Windows Registry Editor Version 5.00\r\n\r\n");
    for (section_path, values) in sections {
        out.push('[');
        out.push_str(section_path);
        out.push_str("]\r\n");
        for (name, val) in values {
            append_reg_value(&mut out, name, val);
        }
        out.push_str("\r\n");
    }
    out
}

fn encode_utf16le_bom(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(2 + text.len() * 2);
    bytes.extend_from_slice(&[0xFF, 0xFE]);
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

/// 只读读取单个未展开的注册表键值与类型；键或值不存在时返回 `Ok(None)`。
pub fn read_value(root: &RegRoot, hive: RegHive, subkey: &str, name: &str) -> io::Result<Option<RegValue>> {
    #[cfg(windows)]
    {
        let (actual_hive, actual_subkey) = root.resolve(hive, subkey)?;
        let Some(key) = open_key_read(actual_hive, &actual_subkey)? else {
            return Ok(None);
        };
        query_value_with_cap(key.0, name, 256)
    }
    #[cfg(not(windows))]
    {
        let _ = (root, hive, subkey, name);
        Err(unsupported())
    }
}

/// 只读读取指定注册表项下的全部键值（未展开原文 + 原始类型）；键不存在时返回空表。
pub fn read_values(root: &RegRoot, hive: RegHive, subkey: &str) -> io::Result<BTreeMap<String, RegValue>> {
    #[cfg(windows)]
    {
        let (actual_hive, actual_subkey) = root.resolve(hive, subkey)?;
        read_values_resolved(actual_hive, &actual_subkey)
    }
    #[cfg(not(windows))]
    {
        let _ = (root, hive, subkey);
        Err(unsupported())
    }
}

/// 只读列举指定注册表项下的全部直接子项名称（供 `Uninstall` 与 `Software\Python` 盘点使用）。
pub fn list_subkeys(root: &RegRoot, hive: RegHive, subkey: &str) -> io::Result<Vec<String>> {
    #[cfg(windows)]
    {
        let (actual_hive, actual_subkey) = root.resolve(hive, subkey)?;
        list_subkeys_resolved(actual_hive, &actual_subkey)
    }
    #[cfg(not(windows))]
    {
        let _ = (root, hive, subkey);
        Err(unsupported())
    }
}

/// 一次读取系统与用户两处 `Environment` 的全部未展开键值。
pub fn read_env_raw(root: &RegRoot) -> io::Result<(BTreeMap<String, RegValue>, BTreeMap<String, RegValue>)> {
    #[cfg(windows)]
    {
        // `env_location` 已经完成换根解析，直接交给底层读取以免二次拼接重定向前缀。
        let (sys_hive, sys_subkey) = root.env_location(RegHive::Hklm)?;
        let (usr_hive, usr_subkey) = root.env_location(RegHive::Hkcu)?;
        let system_map = read_values_resolved(sys_hive, &sys_subkey)?;
        let user_map = read_values_resolved(usr_hive, &usr_subkey)?;
        Ok((system_map, user_map))
    }
    #[cfg(not(windows))]
    {
        let _ = root;
        Err(unsupported())
    }
}

/// 将指定注册表项导出为与 `reg.exe export` 兼容的 UTF-16LE `.reg` 备份文件，供用户双击原样导回。
pub fn export_reg(root: &RegRoot, hive: RegHive, subkey: &str, dest: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        let (actual_hive, actual_subkey) = root.resolve(hive, subkey)?;
        let clean_sub = subkey.trim_matches('\\');
        let logical_path = if clean_sub.is_empty() {
            hive.full_name().to_owned()
        } else {
            format!(r"{}\{}", hive.full_name(), clean_sub)
        };
        let mut sections = Vec::new();
        collect_reg_tree(actual_hive, &actual_subkey, &logical_path, 0, &mut sections)?;
        let doc = format_reg_sections(&sections);
        let encoded = encode_utf16le_bom(&doc);
        if let Some(parent) = dest.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        fs::write(dest, encoded)
    }
    #[cfg(not(windows))]
    {
        let _ = (root, hive, subkey, dest);
        Err(unsupported())
    }
}

/// 按 `value.kind` 写入注册表键值（第三步实现，第一步严禁写入注册表）。
pub fn write_value(_root: &RegRoot, _hive: RegHive, _subkey: &str, _name: &str, _value: &RegValue) -> io::Result<()> {
    todo!("step3: RegSetValueExW 按原始/指定类型写入注册表值")
}

/// 删除指定注册表值（第三步实现，第一步严禁写入注册表）。
pub fn delete_value(_root: &RegRoot, _hive: RegHive, _subkey: &str, _name: &str) -> io::Result<()> {
    todo!("step3: RegDeleteValueW 删除注册表值")
}

/// 广播 `WM_SETTINGCHANGE` (`lParam = "Environment"`) 通知资源管理器与新开终端刷新环境（第三步实现）。
pub fn broadcast_env_change() -> io::Result<()> {
    todo!("step3: SendMessageTimeoutW 广播 WM_SETTINGCHANGE(Environment)")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirected_root_maps_both_hives_under_hkcu_test_sandbox() {
        let root = RegRoot::redirected(r"HKCU\Software\codamend-test\case-1").unwrap();
        assert!(root.is_redirected());
        assert_eq!(
            root.env_location(RegHive::Hklm).unwrap(),
            (
                RegHive::Hkcu,
                r"Software\codamend-test\case-1\HKLM\SYSTEM\CurrentControlSet\Control\Session Manager\Environment"
                    .into()
            )
        );
        assert_eq!(
            root.env_location(RegHive::Hkcu).unwrap(),
            (RegHive::Hkcu, r"Software\codamend-test\case-1\HKCU\Environment".into())
        );
    }

    #[test]
    fn refuses_unsafe_test_root_outside_codamend_test_namespace() {
        for bad in [
            r"HKCU\Environment",
            r"Software\Microsoft\Windows",
            r"HKCU\Software\codamend-test\..\Environment",
            r"Software\codamend-testing\x",
        ] {
            assert!(RegRoot::redirected(bad).is_err(), "应当拒绝不安全的测试根：{bad}");
        }
    }

    #[test]
    fn reg_type_preserves_exact_win32_codes() {
        assert_eq!(RegType::from_raw(1), RegType::Sz);
        assert_eq!(RegType::from_raw(2), RegType::ExpandSz);
        assert_eq!(RegType::from_raw(7), RegType::Other(7));
        assert_eq!(RegType::Other(7).to_raw(), 7);
        assert!(!RegType::Sz.expands_vars() && RegType::ExpandSz.expands_vars());
    }

    #[test]
    fn decode_handles_varying_trailing_nuls_odd_bytes_surrogates_and_dwords() {
        // cbData == 0
        let empty = decode_reg_value(RegType::REG_SZ, Vec::new());
        assert_eq!(empty, RegValue::sz(""));

        // 0 个末尾 NUL
        let no_nul: Vec<u8> = r"%JAVA_HOME%\bin".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(decode_reg_value(RegType::REG_EXPAND_SZ, no_nul), RegValue::expand_sz(r"%JAVA_HOME%\bin"));

        // 多个末尾 NUL
        let multi_nul: Vec<u8> =
            r"C:\中文\工具".encode_utf16().chain([0, 0, 0, 0]).flat_map(u16::to_le_bytes).collect();
        assert_eq!(decode_reg_value(RegType::REG_SZ, multi_nul), RegValue::sz(r"C:\中文\工具"));

        // 奇数字节：保留 raw_bytes 供第三步原样还原
        let odd = vec![b'A', 0, b'B', 0, 0, 0, 0x7f];
        let decoded_odd = decode_reg_value(RegType::REG_SZ, odd.clone());
        assert_eq!(decoded_odd.kind, RegType::Sz);
        assert_eq!(decoded_odd.text, "AB");
        assert_eq!(decoded_odd.raw_bytes, Some(odd));

        // 孤立代理项（0xD800）：保留 raw_bytes
        let lone_surrogate: Vec<u8> = [0x0041u16, 0xD800, 0x0000].into_iter().flat_map(u16::to_le_bytes).collect();
        let decoded_sur = decode_reg_value(RegType::REG_EXPAND_SZ, lone_surrogate.clone());
        assert_eq!(decoded_sur.kind, RegType::ExpandSz);
        assert!(decoded_sur.text.starts_with('A'));
        assert_eq!(decoded_sur.raw_bytes, Some(lone_surrogate));

        // REG_DWORD：text 为十进制字符串（如 "1"），raw_bytes 保留 4 字节小端数据
        let dw = decode_reg_value(RegType::REG_DWORD, 1u32.to_le_bytes().to_vec());
        assert_eq!(dw.kind, RegType::Other(RegType::REG_DWORD));
        assert_eq!(dw.text, "1");
        assert_eq!(dw.raw_bytes, Some(vec![1, 0, 0, 0]));
    }

    #[test]
    fn reg_formatter_emits_utf16le_bom_crlf_and_standard_value_encodings() {
        let mut values = BTreeMap::new();
        values.insert(String::new(), RegValue::sz(r"C:\Python312\"));
        values.insert("Plain".into(), RegValue::sz(r#"C:\Tools\"bin""#));
        values.insert("Multiline".into(), RegValue::sz("first\r\nsecond"));
        values.insert("Path".into(), RegValue::expand_sz(r"%JAVA_HOME%\bin;%SystemRoot%\system32"));
        values.insert("SystemComponent".into(), RegValue::dword(1));
        values.insert(
            "QwordVal".into(),
            RegValue {
                kind: RegType::Other(RegType::REG_QWORD),
                text: "42".into(),
                raw_bytes: Some(42u64.to_le_bytes().to_vec()),
            },
        );

        let sections = vec![("HKEY_CURRENT_USER\\Environment".to_owned(), values)];
        let text = format_reg_sections(&sections);
        let bytes = encode_utf16le_bom(&text);
        assert_eq!(&bytes[..2], &[0xFF, 0xFE]);

        let units: Vec<u16> = bytes[2..].as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).collect();
        let round = String::from_utf16(&units).unwrap();
        assert!(round.starts_with("Windows Registry Editor Version 5.00\r\n\r\n[HKEY_CURRENT_USER\\Environment]\r\n"));
        assert!(round.contains("@=\"C:\\\\Python312\\\\\"\r\n"));
        assert!(round.contains("\"Plain\"=\"C:\\\\Tools\\\\\\\"bin\\\"\"\r\n"));
        assert!(round.contains("\"Multiline\"=hex(1):"));
        assert!(round.contains("\"Path\"=hex(2):"));
        assert!(round.contains(",00,00\r\n"));
        assert!(round.contains("\"SystemComponent\"=dword:00000001\r\n"));
        assert!(round.contains("\"QwordVal\"=hex(b):2a,00,00,00,00,00,00,00\r\n"));
    }

    #[cfg(windows)]
    mod win_tests {
        use std::{
            path::PathBuf,
            process::Command,
            sync::{
                Mutex,
                atomic::{AtomicUsize, Ordering},
            },
        };

        use super::*;

        const KEY_WRITE: u32 = 0x0002_0006;
        const KEY_ALL_ACCESS: u32 = 0x000F_003F;

        // 仅存在于 `#[cfg(test)]` 的沙盒写入与清理 FFI，生产代码绝不包含这些符号。
        #[link(name = "advapi32")]
        unsafe extern "system" {
            fn RegCreateKeyExW(
                hkey: Hkey,
                sub_key: *const u16,
                reserved: u32,
                lp_class: *mut u16,
                dw_options: u32,
                sam_desired: u32,
                lp_security_attributes: *const u8,
                phk_result: *mut Hkey,
                lpdw_disposition: *mut u32,
            ) -> i32;
            fn RegSetValueExW(
                hkey: Hkey,
                lp_value_name: *const u16,
                reserved: u32,
                dw_type: u32,
                lp_data: *const u8,
                cb_data: u32,
            ) -> i32;
            fn RegDeleteTreeW(hkey: Hkey, lp_sub_key: *const u16) -> i32;
            fn RegDeleteKeyW(hkey: Hkey, lp_sub_key: *const u16) -> i32;
        }

        static SANDBOX_SEQ: AtomicUsize = AtomicUsize::new(0);
        static ACTIVE_SANDBOXES: AtomicUsize = AtomicUsize::new(0);
        static SANDBOX_LIFECYCLE: Mutex<()> = Mutex::new(());

        fn assert_sandbox_subkey(subkey: &str) {
            let norm = subkey.trim_matches('\\').to_ascii_lowercase();
            assert!(
                norm.starts_with(r"software\codamend-test\dev-reg-"),
                "测试辅助函数严禁操作沙盒以外的注册表路径：{subkey}"
            );
        }

        fn pid_root_subkey() -> String {
            format!(r"Software\codamend-test\dev-reg-{}", std::process::id())
        }

        /// 测试专用沙盒守卫：所有测试数据严格限制在 `HKCU\Software\codamend-test\dev-reg-<pid>\case-<n>` 下，
        /// 退出（含 panic 栈展开）时自动调用 `RegDeleteTreeW` 彻底删净。
        struct TestSandbox {
            case_subkey: String,
            root: RegRoot,
        }

        impl TestSandbox {
            fn new(label: &str) -> Self {
                let _guard = SANDBOX_LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
                ACTIVE_SANDBOXES.fetch_add(1, Ordering::SeqCst);
                let n = SANDBOX_SEQ.fetch_add(1, Ordering::SeqCst);
                let case_subkey = format!(r"{}\{label}-{n}", pid_root_subkey());
                assert_sandbox_subkey(&case_subkey);
                let root = RegRoot::redirected(&case_subkey).unwrap();
                Self { case_subkey, root }
            }

            fn create_subkey(&self, hive: RegHive, subkey: &str) -> OpenedKey {
                let (actual_hive, actual_subkey) = self.root.resolve(hive, subkey).unwrap();
                assert_eq!(actual_hive, RegHive::Hkcu);
                create_raw_hkcu_key(&actual_subkey)
            }

            fn set_raw_bytes(&self, hive: RegHive, subkey: &str, name: &str, raw_type: u32, data: &[u8]) {
                let key = self.create_subkey(hive, subkey);
                set_raw_value(key.0, name, raw_type, data);
            }

            fn set_utf16_with_nuls(
                &self,
                hive: RegHive,
                subkey: &str,
                name: &str,
                raw_type: u32,
                s: &str,
                nuls: usize,
            ) {
                let bytes: Vec<u8> =
                    s.encode_utf16().chain(std::iter::repeat_n(0u16, nuls)).flat_map(u16::to_le_bytes).collect();
                self.set_raw_bytes(hive, subkey, name, raw_type, &bytes);
            }

            fn set_dword(&self, hive: RegHive, subkey: &str, name: &str, val: u32) {
                self.set_raw_bytes(hive, subkey, name, RegType::REG_DWORD, &val.to_le_bytes());
            }
        }

        impl Drop for TestSandbox {
            fn drop(&mut self) {
                let _guard = SANDBOX_LIFECYCLE.lock().unwrap_or_else(|e| e.into_inner());
                delete_tree_hkcu(&self.case_subkey);
                if ACTIVE_SANDBOXES.fetch_sub(1, Ordering::SeqCst) == 1 {
                    let pid_key = pid_root_subkey();
                    delete_tree_hkcu(&pid_key);
                    if let Ok(wide_root) = to_wide(r"Software\codamend-test") {
                        // 若父项下已无其它并行测试进程的子项，顺带把空壳父项也一并移走，确保零残留。
                        unsafe { _ = RegDeleteKeyW(HKEY_CURRENT_USER, wide_root.as_ptr()) };
                    }
                }
            }
        }

        fn create_raw_hkcu_key(subkey: &str) -> OpenedKey {
            assert_sandbox_subkey(subkey);
            let wide = to_wide(subkey).unwrap();
            let mut hkey: Hkey = 0;
            let status = unsafe {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    wide.as_ptr(),
                    0,
                    std::ptr::null_mut(),
                    0,
                    KEY_WRITE | KEY_READ,
                    std::ptr::null(),
                    &mut hkey,
                    std::ptr::null_mut(),
                )
            };
            assert_eq!(status, ERROR_SUCCESS, "创建测试注册表项失败 {subkey}: os error {status}");
            OpenedKey(hkey)
        }

        fn set_raw_value(hkey: Hkey, name: &str, raw_type: u32, data: &[u8]) {
            let wide_name = to_wide(name).unwrap();
            let ptr = if data.is_empty() { [0u8; 1].as_ptr() } else { data.as_ptr() };
            let status = unsafe {
                RegSetValueExW(hkey, wide_name.as_ptr(), 0, raw_type, ptr, u32::try_from(data.len()).unwrap())
            };
            assert_eq!(status, ERROR_SUCCESS, "写入测试注册表值失败 {name}: os error {status}");
        }

        fn delete_tree_hkcu(subkey: &str) {
            assert_sandbox_subkey(subkey);
            if let Ok(wide) = to_wide(subkey) {
                unsafe {
                    _ = RegDeleteTreeW(HKEY_CURRENT_USER, wide.as_ptr());
                    _ = RegDeleteKeyW(HKEY_CURRENT_USER, wide.as_ptr());
                }
            }
        }

        struct TempDirGuard(PathBuf);

        impl TempDirGuard {
            fn new() -> Self {
                Self(crate::sys::temp_dir("run"))
            }
        }

        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        #[test]
        fn real_root_reads_host_system_environment_readonly() {
            if std::env::var_os(ENV_TEST_REG_ROOT).is_some() {
                return;
            }
            let path_val = read_value(&RegRoot::Real, RegHive::Hklm, SYSTEM_ENV_SUBKEY, "Path")
                .unwrap()
                .expect("本机 HKLM 系统环境变量必须存在 Path");
            assert!(matches!(path_val.kind, RegType::ExpandSz | RegType::Sz));
            let lower = path_val.text.to_ascii_lowercase();
            assert!(
                lower.contains("%systemroot%") || lower.contains("windows"),
                "读取到的系统 Path 应含 %SystemRoot% 或 Windows，实际为：{}",
                path_val.text
            );

            // 键名大小写不敏感读取应返回一致内容。
            let upper_query = read_value(&RegRoot::Real, RegHive::Hklm, SYSTEM_ENV_SUBKEY, "PATH").unwrap();
            assert_eq!(upper_query.as_ref(), Some(&path_val));

            // 不存在的值与不存在的键都应返回 Ok(None) / 空集合。
            assert_eq!(
                read_value(&RegRoot::Real, RegHive::Hklm, SYSTEM_ENV_SUBKEY, "CODAMEND_NO_SUCH_VAL_7F3A").unwrap(),
                None
            );
            assert_eq!(
                read_value(&RegRoot::Real, RegHive::Hkcu, r"Software\codamend-no-such-key-7f3a", "x").unwrap(),
                None
            );
            assert!(
                read_values(&RegRoot::Real, RegHive::Hkcu, r"Software\codamend-no-such-key-7f3a").unwrap().is_empty()
            );
            assert!(
                list_subkeys(&RegRoot::Real, RegHive::Hkcu, r"Software\codamend-no-such-key-7f3a").unwrap().is_empty()
            );

            // read_env_raw 一次返回系统与用户两张表，且系统表中的 Path 与单读一致。
            let (sys_map, _usr_map) = read_env_raw(&RegRoot::Real).unwrap();
            let (_, from_map) = sys_map.iter().find(|(k, _)| k.eq_ignore_ascii_case("Path")).unwrap();
            assert_eq!(from_map, &path_val);
        }

        #[test]
        fn sandbox_verifies_unexpanded_reads_nuls_dwords_subkeys_and_more_data_loop() {
            let sb = TestSandbox::new("reads");

            // 1. 写入含 %JAVA_HOME%\bin、中文路径、0 个/多个末尾 NUL、空字节、奇数字节与 DWORD 的测试数据。
            let sub = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\codamend-entry";
            sb.set_utf16_with_nuls(RegHive::Hklm, sub, "ExpandNoNul", RegType::REG_EXPAND_SZ, r"%JAVA_HOME%\bin", 0);
            sb.set_utf16_with_nuls(
                RegHive::Hklm,
                sub,
                "ExpandMultiNul",
                RegType::REG_EXPAND_SZ,
                r"%SystemRoot%\system32;D:\中文目录\工具",
                4,
            );
            sb.set_utf16_with_nuls(RegHive::Hklm, sub, "LiteralSz", RegType::REG_SZ, r"%JAVA_HOME%\不动", 1);
            sb.set_raw_bytes(RegHive::Hklm, sub, "EmptyZeroBytes", RegType::REG_SZ, &[]);
            sb.set_raw_bytes(RegHive::Hklm, sub, "OddBytes", RegType::REG_SZ, &[b'X', 0, 0x99]);
            sb.set_raw_bytes(
                RegHive::Hklm,
                sub,
                "LoneSurrogate",
                RegType::REG_SZ,
                &[0x41, 0x00, 0x00, 0xd8, 0x00, 0x00],
            );
            sb.set_utf16_with_nuls(RegHive::Hklm, sub, "", RegType::REG_SZ, r"C:\Python313\", 1);
            sb.set_dword(RegHive::Hklm, sub, "SystemComponent", 1);
            sb.set_dword(RegHive::Hklm, sub, "WindowsInstaller", 1);
            sb.set_dword(RegHive::Hklm, sub, "ManagedByPyManager", 1);

            // 超长值覆盖 ERROR_MORE_DATA (234) 扩容循环（默认初始缓冲 256 字节，再额外测 2 字节极限起始缓冲）。
            let long_path =
                (0..120).map(|i| format!(r"C:\Tools\目录-{i};%JAVA_HOME%\bin")).collect::<Vec<_>>().join(";");
            sb.set_utf16_with_nuls(RegHive::Hklm, sub, "HugePath", RegType::REG_EXPAND_SZ, &long_path, 2);

            assert_eq!(
                read_value(&sb.root, RegHive::Hklm, sub, "ExpandNoNul").unwrap(),
                Some(RegValue::expand_sz(r"%JAVA_HOME%\bin"))
            );
            assert_eq!(
                read_value(&sb.root, RegHive::Hklm, sub, "ExpandMultiNul").unwrap(),
                Some(RegValue::expand_sz(r"%SystemRoot%\system32;D:\中文目录\工具"))
            );
            assert_eq!(
                read_value(&sb.root, RegHive::Hklm, sub, "LiteralSz").unwrap(),
                Some(RegValue::sz(r"%JAVA_HOME%\不动"))
            );
            assert_eq!(read_value(&sb.root, RegHive::Hklm, sub, "EmptyZeroBytes").unwrap(), Some(RegValue::sz("")));
            let odd = read_value(&sb.root, RegHive::Hklm, sub, "OddBytes").unwrap().unwrap();
            assert_eq!(odd.text, "X");
            // KernelBase!RegQueryValueExW 对奇数字节字符串会将末字节抹零，但仍返回奇数 cbData=3，需原样保留 3 字节。
            assert_eq!(odd.raw_bytes.as_ref().map(Vec::len), Some(3));
            let sur = read_value(&sb.root, RegHive::Hklm, sub, "LoneSurrogate").unwrap().unwrap();
            assert!(sur.text.starts_with('A'));
            assert_eq!(sur.raw_bytes, Some(vec![0x41, 0x00, 0x00, 0xd8, 0x00, 0x00]));
            assert_eq!(read_value(&sb.root, RegHive::Hklm, sub, "").unwrap(), Some(RegValue::sz(r"C:\Python313\")));

            for flag in ["SystemComponent", "WindowsInstaller", "ManagedByPyManager"] {
                let v = read_value(&sb.root, RegHive::Hklm, sub, flag).unwrap().unwrap();
                assert_eq!(v.kind, RegType::Other(RegType::REG_DWORD));
                assert_eq!(v.text, "1");
                assert_eq!(v.raw_bytes, Some(vec![1, 0, 0, 0]));
            }

            assert_eq!(
                read_value(&sb.root, RegHive::Hklm, sub, "HugePath").unwrap(),
                Some(RegValue::expand_sz(&long_path))
            );
            let (actual_hive, actual_sub) = sb.root.resolve(RegHive::Hklm, sub).unwrap();
            let opened = open_key_read(actual_hive, &actual_sub).unwrap().unwrap();
            assert_eq!(query_value_with_cap(opened.0, "HugePath", 2).unwrap(), Some(RegValue::expand_sz(&long_path)));

            // 2. 验证 read_values 全量枚举与上述单读完全一致。
            let all = read_values(&sb.root, RegHive::Hklm, sub).unwrap();
            assert_eq!(all.get("ExpandNoNul"), Some(&RegValue::expand_sz(r"%JAVA_HOME%\bin")));
            assert_eq!(all.get("LiteralSz"), Some(&RegValue::sz(r"%JAVA_HOME%\不动")));
            assert_eq!(all.get("SystemComponent").map(|v| v.text.as_str()), Some("1"));
            assert_eq!(all.get(""), Some(&RegValue::sz(r"C:\Python313\")));
            assert_eq!(all.get("HugePath"), Some(&RegValue::expand_sz(&long_path)));

            // 3. 验证 list_subkeys 子项列举。
            let parent = r"Software\Microsoft\Windows\CurrentVersion\Uninstall";
            let _ = sb.create_subkey(RegHive::Hklm, r"Software\Microsoft\Windows\CurrentVersion\Uninstall\{GUID-A}");
            let _ =
                sb.create_subkey(RegHive::Hklm, r"Software\Microsoft\Windows\CurrentVersion\Uninstall\pymanager-313");
            assert_eq!(
                list_subkeys(&sb.root, RegHive::Hklm, parent).unwrap(),
                vec!["codamend-entry".to_owned(), "pymanager-313".to_owned(), "{GUID-A}".to_owned()]
            );

            // 4. 验证 read_env_raw 同时读取系统与用户两处 Environment，不发生二次换根错位。
            sb.set_utf16_with_nuls(
                RegHive::Hklm,
                SYSTEM_ENV_SUBKEY,
                "Path",
                RegType::REG_EXPAND_SZ,
                r"%SystemRoot%\system32;C:\Program Files\nodejs",
                1,
            );
            sb.set_utf16_with_nuls(
                RegHive::Hkcu,
                USER_ENV_SUBKEY,
                "Path",
                RegType::REG_SZ,
                r"%USERPROFILE%\.pyenv\pyenv-win\bin;D:\中文工具",
                1,
            );
            let (sys_env, usr_env) = read_env_raw(&sb.root).unwrap();
            assert_eq!(
                sys_env.get("Path"),
                Some(&RegValue::expand_sz(r"%SystemRoot%\system32;C:\Program Files\nodejs"))
            );
            assert_eq!(usr_env.get("Path"), Some(&RegValue::sz(r"%USERPROFILE%\.pyenv\pyenv-win\bin;D:\中文工具")));
        }

        #[test]
        fn sandbox_export_reg_writes_standard_header_and_roundtrips_via_reg_exe() {
            let sb = TestSandbox::new("export");
            let tmp = TempDirGuard::new();

            // 1. 重定向根导出时，文件头必须写标准 `[HKEY_CURRENT_USER\Environment]`，供用户在真实机器上双击恢复。
            sb.set_utf16_with_nuls(
                RegHive::Hkcu,
                USER_ENV_SUBKEY,
                "Path",
                RegType::REG_EXPAND_SZ,
                r"%JAVA_HOME%\bin;C:\中文工具\bin",
                1,
            );
            sb.set_utf16_with_nuls(
                RegHive::Hkcu,
                USER_ENV_SUBKEY,
                "QuotedVar",
                RegType::REG_SZ,
                r#"C:\Path\"With"\Quotes"#,
                1,
            );
            sb.set_dword(RegHive::Hkcu, USER_ENV_SUBKEY, "Flag", 0x1234_5678);

            let env_reg = tmp.0.join("hkcu-env.reg");
            export_reg(&sb.root, RegHive::Hkcu, USER_ENV_SUBKEY, &env_reg).unwrap();
            let raw_file = fs::read(&env_reg).unwrap();
            assert_eq!(&raw_file[..2], &[0xFF, 0xFE], ".reg 文件必须带 UTF-16LE BOM");
            let units: Vec<u16> = raw_file[2..].as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).collect();
            let decoded = String::from_utf16(&units).unwrap();
            assert!(
                decoded.starts_with("Windows Registry Editor Version 5.00\r\n\r\n[HKEY_CURRENT_USER\\Environment]\r\n")
            );
            assert!(decoded.contains("\"QuotedVar\"=\"C:\\\\Path\\\\\\\"With\\\"\\\\Quotes\"\r\n"));
            assert!(decoded.contains("\"Flag\"=dword:12345678\r\n"));
            assert!(decoded.contains("\"Path\"=hex(2):"));

            // 2. 在沙盒内部子项做真机 `reg.exe import` 闭环往返验证：导出 -> 删光 -> `reg.exe import` -> 逐项比对。
            if std::env::var_os(ENV_TEST_REG_ROOT).is_none() {
                let round_sub = format!(r"{}\roundtrip", sb.case_subkey);
                let round_child = format!(r"{round_sub}\ChildKey");
                {
                    let k = create_raw_hkcu_key(&round_sub);
                    let sz_bytes = utf16le_nul_bytes(r#"D:\中文路径\"quoted"\bin"#);
                    set_raw_value(k.0, "NormalSz", RegType::REG_SZ, &sz_bytes);
                    let nl_bytes = utf16le_nul_bytes("第一行\r\n第二行\n第三行");
                    set_raw_value(k.0, "NewlineSz", RegType::REG_SZ, &nl_bytes);
                    let exp_bytes = utf16le_nul_bytes(r"%JAVA_HOME%\bin;%SystemRoot%\system32");
                    set_raw_value(k.0, "ExpandPath", RegType::REG_EXPAND_SZ, &exp_bytes);
                    let def_bytes = utf16le_nul_bytes("默认键值");
                    set_raw_value(k.0, "", RegType::REG_SZ, &def_bytes);
                    set_raw_value(k.0, "InstallerFlag", RegType::REG_DWORD, &1u32.to_le_bytes());
                    set_raw_value(k.0, "RawBin", RegType::REG_BINARY, &[0xde, 0xad, 0xbe, 0xef]);

                    let ck = create_raw_hkcu_key(&round_child);
                    set_raw_value(ck.0, "ChildDword", RegType::REG_DWORD, &99u32.to_le_bytes());
                }

                let before_main = read_values(&RegRoot::Real, RegHive::Hkcu, &round_sub).unwrap();
                let before_child = read_values(&RegRoot::Real, RegHive::Hkcu, &round_child).unwrap();

                let round_reg = tmp.0.join("roundtrip.reg");
                export_reg(&RegRoot::Real, RegHive::Hkcu, &round_sub, &round_reg).unwrap();

                delete_tree_hkcu(&round_sub);
                assert!(read_values(&RegRoot::Real, RegHive::Hkcu, &round_sub).unwrap().is_empty());

                let status =
                    Command::new(r"C:\Windows\System32\reg.exe").args(["import"]).arg(&round_reg).status().unwrap();
                assert!(status.success(), "系统 reg.exe import 应当原样接受导出的 .reg 文件");

                let after_main = read_values(&RegRoot::Real, RegHive::Hkcu, &round_sub).unwrap();
                let after_child = read_values(&RegRoot::Real, RegHive::Hkcu, &round_child).unwrap();
                assert_eq!(after_main, before_main);
                assert_eq!(after_child, before_child);
            }
        }

        #[test]
        fn raii_guard_cleans_up_sandbox_even_on_panic_and_supports_env_redirection() {
            let leaked_subkey;
            {
                let sb = TestSandbox::new("panic-guard");
                sb.set_utf16_with_nuls(RegHive::Hkcu, USER_ENV_SUBKEY, "JAVA_HOME", RegType::REG_SZ, r"C:\JDK21", 1);
                leaked_subkey = sb.case_subkey.clone();

                // 通过独立子进程设置 `CODAMEND_TEST_REG_ROOT`，验证 `RegRoot::Real` 自动切往测试根且不污染当前多线程进程环境。
                let exe = std::env::current_exe().unwrap();
                let out = Command::new(exe)
                    .env(ENV_TEST_REG_ROOT, &sb.case_subkey)
                    .args(["--exact", "win::registry::tests::win_tests::env_var_redirect_child_probe", "--nocapture"])
                    .output()
                    .unwrap();
                assert!(
                    out.status.success(),
                    "子进程 CODAMEND_TEST_REG_ROOT 探测失败：{}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            assert!(
                open_key_read(RegHive::Hkcu, &leaked_subkey).unwrap().is_none(),
                "TestSandbox Drop 后对应注册表树必须已彻底删净"
            );

            // 模拟测试中途 panic，确认栈展开期间同样删净注册表树。
            let mut panic_subkey = String::new();
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let sb = TestSandbox::new("unwind");
                sb.set_dword(RegHive::Hkcu, USER_ENV_SUBKEY, "Marker", 7);
                panic_subkey = sb.case_subkey.clone();
                assert!(open_key_read(RegHive::Hkcu, &panic_subkey).unwrap().is_some());
                panic!("模拟断言失败触发栈展开");
            }));
            assert!(res.is_err());
            assert!(
                open_key_read(RegHive::Hkcu, &panic_subkey).unwrap().is_none(),
                "panic 栈展开后 TestSandbox 必须通过 RegDeleteTreeW 彻底删净沙盒项"
            );
            let _ = KEY_ALL_ACCESS;
        }

        #[test]
        fn env_var_redirect_child_probe() {
            let Ok(prefix) = std::env::var(ENV_TEST_REG_ROOT) else {
                return;
            };
            if !prefix.contains("panic-guard") {
                return;
            }
            let v = read_value(&RegRoot::Real, RegHive::Hkcu, USER_ENV_SUBKEY, "JAVA_HOME").unwrap();
            assert_eq!(v, Some(RegValue::sz(r"C:\JDK21")));
        }
    }
}
