//! Windows 注册表读写与可替换根抽象。
//!
//! 红线约束：
//! 1. 测试绝不触碰本机真实环境变量，一律通过 `RegRoot::Redirected` 或环境变量 `CODAMEND_TEST_REG_ROOT`
//!    重定向到 `HKCU\Software\codamend-test\...` 之下。
//! 2. 读取时必须保留未展开 `%VAR%` 的原文与原始值类型（`REG_SZ` / `REG_EXPAND_SZ` / 其他）。
//! 3. 第一步仅实现只读查询与 `.reg` 备份导出；写入与 `WM_SETTINGCHANGE` 广播留到第三步。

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
    pub const REG_SZ: u32 = 1;
    pub const REG_EXPAND_SZ: u32 = 2;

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
    /// 未展开的字符串原文。
    pub text: String,
    /// 非字符串类型或含特殊字节时保留原始字节，确保撤销一字不差。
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
}

/// 注册表根抽象：正式运行访问真实 `HKLM`/`HKCU`，测试时重定向到 `HKCU\Software\codamend-test\...`。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", content = "prefix", rename_all = "snake_case")]
pub enum RegRoot {
    /// 真实系统注册表；若进程设置了 `CODAMEND_TEST_REG_ROOT`，`effective()` 仍会自动走测试根。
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

/// 只读读取单个未展开的注册表键值与类型；键或值不存在时返回 `Ok(None)`。
pub fn read_value(_root: &RegRoot, _hive: RegHive, _subkey: &str, _name: &str) -> io::Result<Option<RegValue>> {
    todo!("step1: RegOpenKeyExW + RegQueryValueExW 读取未展开原文与原始类型")
}

/// 只读读取指定注册表项下的全部键值（未展开原文 + 原始类型）。
pub fn read_values(_root: &RegRoot, _hive: RegHive, _subkey: &str) -> io::Result<BTreeMap<String, RegValue>> {
    todo!("step1: RegEnumValueW 列举全部未展开键值与类型")
}

/// 只读列举指定注册表项下的全部子项名称（供 `Uninstall` 与 `Software\Python` 盘点使用）。
pub fn list_subkeys(_root: &RegRoot, _hive: RegHive, _subkey: &str) -> io::Result<Vec<String>> {
    todo!("step1: RegEnumKeyExW 列举子项名")
}

/// 一次读取系统与用户两处 `Environment` 的全部未展开键值。
pub fn read_env_raw(_root: &RegRoot) -> io::Result<(BTreeMap<String, RegValue>, BTreeMap<String, RegValue>)> {
    todo!("step1: 读取 HKLM 与 HKCU 两处 Environment 的未展开原文和类型")
}

/// 将指定注册表项导出为标准 `.reg` 备份文件，供工具打不开时用户双击导回。
pub fn export_reg(_root: &RegRoot, _hive: RegHive, _subkey: &str, _dest: &Path) -> io::Result<()> {
    todo!("step1: 导出注册表项为 UTF-16LE .reg 备份文件")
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
}
