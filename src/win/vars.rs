//! Windows 环境变量纯逻辑分析与修复计算。
//!
//! 本模块绝不直接读取系统注册表或访问磁盘：所有输入（系统与用户注册表原文和类型、各目录在磁盘上的事实）
//! 均由外部显式传入，从而可在任意平台做确定性的详尽单元测试。第一步用于诊断与网页展示，第三步用于生成修复值。

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::win::registry::{RegType, RegValue};

/// `setx.exe` 的截断上限（超出直接截断，是 Windows PATH 丢失头号元凶）。
pub const SETX_LIMIT: usize = 1024;
/// `sysdm.cpl` 与旧式安装器（部分 NSIS / Win32 面板缓冲区）的上限。
pub const LEGACY_PATH_LIMIT: usize = 2047;
/// `cmd.exe` 的致命断崖：`PATH >= 8192` 字符时 `cmd.exe` 会将整条 `PATH` 置空归零。
pub const CMD_PATH_LIMIT: usize = 8191;
/// Win32 子进程启动加载器上限：超过 `32714 - exe目录长度`（约 32600）会触发 `ntdll.dll` `0xC0000017` 猝死。
pub const LOADER_PATH_LIMIT: usize = 32600;
/// Windows `SearchPathW` / 单个环境变量硬上限。
pub const MAX_ENV_VAR_LIMIT: usize = 32767;

/// 系统 PATH 必须具备的基本目录（按标准未展开写法，补回时使用）。
pub const ESSENTIAL_SYSTEM_DIRS: &[&str] = &[
    r"%SystemRoot%\system32",
    r"%SystemRoot%",
    r"%SystemRoot%\System32\Wbem",
    r"%SYSTEMROOT%\System32\WindowsPowerShell\v1.0\",
];

/// `PATHEXT` 的系统默认值。
pub const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD;.VBS;.VBE;.JS;.JSE;.WSF;.WSH;.MSC";
/// 缺少其中任何一个都会导致基础程序或脚本找不到。
pub const REQUIRED_PATHEXT: &[&str] = &[".COM", ".EXE", ".BAT", ".CMD"];

/// 变量所在的作用域。新进程的 `PATH` 由 `System` 在前、`User` 在后拼接而成。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    System,
    User,
}

impl Scope {
    pub fn label(self) -> &'static str {
        match self {
            Self::System => "系统",
            Self::User => "用户",
        }
    }
}

/// 外部探测到的单个目录事实（纯数据输入）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirInfo {
    /// 目录在磁盘上是否存在。
    pub exists: bool,
    /// 是否位于未连接的网络盘或未就绪卷（不能当成已卸载目录误删）。
    pub unreachable_drive: bool,
    /// 该目录内存在的关键命令名（不含扩展名的小写名，如 `"node"`、`"python"`、`"java"`、`"npm"`）。
    pub commands: Vec<String>,
    /// 是否为 `%LocalAppData%\Microsoft\WindowsApps`（含商店占位程序，但同时放着 `winget`，绝不能删目录条目）。
    pub is_windows_apps: bool,
    /// 是否为 Oracle 安装程序塞到前面的 `Common Files\Oracle\Java\javapath`。
    pub is_oracle_javapath: bool,
}

/// `cmd.exe` 的 `Command Processor\AutoRun` 检查事实。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoRunInput {
    pub scope: Scope,
    pub raw: RegValue,
    /// `AutoRun` 里引用的目标脚本或程序是否仍然存在；语法复杂无法判断时传 `None`（不动）。
    pub target_exists: Option<bool>,
}

/// 纯逻辑分析所需的完整输入快照。
#[derive(Clone, Debug, Default)]
pub struct EnvInput {
    /// `HKLM\...\Environment` 的原始键值与类型。
    pub system: BTreeMap<String, RegValue>,
    /// `HKCU\Environment` 的原始键值与类型。
    pub user: BTreeMap<String, RegValue>,
    /// 注册表 `Environment` 之外由系统预先提供的基准变量（如 `SystemRoot`、`USERPROFILE`、`LOCALAPPDATA`）。
    pub builtin: BTreeMap<String, String>,
    /// 已规范化路径（`normalize_win_path`）→ 目录事实。传入未规范化键名时分析器也会自动按大小写不敏感匹配。
    pub dirs: BTreeMap<String, DirInfo>,
    /// `HKLM` / `HKCU` 的 `Command Processor\AutoRun` 状态。
    pub autoruns: Vec<AutoRunInput>,
}

/// 单条 PATH 项的健康判断。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum EntryStatus {
    /// 有效目录。
    Ok,
    /// 目录在本地磁盘上已不存在。
    Missing,
    /// 与排在前面的目录重复。
    Duplicate { first_scope: Scope, first_index: usize },
    /// 连续分号产生的空项。
    Empty,
    /// 含有未展开的 `%VAR%`：`wrong_reg_type` 表示注册表值被误写成了 `REG_SZ` 导致系统不展开。
    Unexpanded { vars: Vec<String>, wrong_reg_type: bool },
    /// 相对路径（如 `.\bin`、`bin`），会随当前目录漂移。
    Relative,
    /// 断开的网络盘或未挂载卷，保留不动。
    Unreachable,
}

/// 该目录里的某条命令被排在前面的另一项抢先了。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowedCmd {
    pub command: String,
    pub by_scope: Scope,
    pub by_index: usize,
    pub by_dir: String,
    pub by_windows_apps: bool,
    pub by_oracle_javapath: bool,
}

/// 逐条 PATH 解析与判断结果（网页“环境变量”页与 `doctor.rs` 直接消费）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathEntry {
    pub scope: Scope,
    /// 在所属作用域（系统或用户）内的原始序号（从 0 开始）。
    pub index: usize,
    /// 注册表中的原始片段。
    pub raw: String,
    /// 去掉包裹引号、并按该键实际注册表类型规则展开后的路径。
    pub expanded: String,
    /// 原始条目是否带了包裹双引号（如 `"C:\Program Files\nodejs"`）。
    pub quoted: bool,
    pub status: EntryStatus,
    /// 该条目提供的命令中，被前面条目抢先的列表。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shadowed: Vec<ShadowedCmd>,
}

/// Windows 环境变量诊断代号（对外稳定接口）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum VarCode {
    /// `Path` 或关键路径变量被存成 `REG_SZ`，其中的 `%VAR%` 不会展开。
    PathRegSz,
    /// 系统 `Path` 丢了 `System32` 等基本目录，`ping`、`where` 都找不到。
    PathMissingSystem32,
    /// `Path` 长度恰在 `setx` 1024 截断处，疑似已被截断。
    PathTruncatedSetx,
    /// `Path` 超过 1024 / 2047 / 32767 阈值。
    PathTooLong,
    /// `Path` 中存在已删除目录、重复项、包裹引号或相对路径。
    PathMessyEntries,
    /// `WindowsApps` 应用商店占位程序排在前面或抢先拦截命令。
    WindowsAppsStub,
    /// Oracle `javapath` 抢先接管 `java` 或与 `JAVA_HOME` 分裂。
    OracleJavapath,
    /// `PATHEXT` 缺失 `.EXE` 或 `.CMD` 等核心扩展名。
    PathextBroken,
    /// `JAVA_HOME` 指向不存在的目录或未展开。
    JavaHomeDead,
    /// `GOROOT` 指向不存在的目录。
    GorootDead,
    /// 全局设置了 `PYTHONHOME`，会弄坏其他版本的 Python。
    PythonHomeSet,
    /// 全局设置了有害或脆弱的 `NODE_OPTIONS`（如 `--openssl-legacy-provider` 或失效的 `--require`）。
    NodeOptionsSet,
    /// `cmd.exe` 的 `AutoRun` 指向已删除的文件。
    CmdAutorunBroken,
}

impl VarCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PathRegSz => "WIN_PATH_REG_SZ",
            Self::PathMissingSystem32 => "WIN_PATH_NO_SYSTEM32",
            Self::PathTruncatedSetx => "WIN_PATH_SETX_TRUNCATED",
            Self::PathTooLong => "WIN_PATH_TOO_LONG",
            Self::PathMessyEntries => "WIN_PATH_MESSY",
            Self::WindowsAppsStub => "WIN_STORE_STUB",
            Self::OracleJavapath => "WIN_ORACLE_JAVAPATH",
            Self::PathextBroken => "WIN_PATHEXT_BROKEN",
            Self::JavaHomeDead => "JAVA_HOME_DEAD",
            Self::GorootDead => "GOROOT_SPLIT",
            Self::PythonHomeSet => "PYTHONHOME",
            Self::NodeOptionsSet => "NODE_OPTIONS",
            Self::CmdAutorunBroken => "WIN_CMD_AUTORUN_DEAD",
        }
    }
}

/// 纯逻辑产出的单条环境变量问题。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VarIssue {
    pub code: VarCode,
    pub scope: Option<Scope>,
    pub title: String,
    pub detail: Vec<String>,
}

/// 修复后的注册表新值提案（保持未展开的 `%VAR%` 写法，且 `Path` 一律使用 `RegType::ExpandSz`）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairedEnv {
    /// 需要改写系统 `Path` 时给出新值；无需改动时为 `None`。
    pub system_path: Option<RegValue>,
    /// 需要改写用户 `Path` 时给出新值；无需改动时为 `None`。
    pub user_path: Option<RegValue>,
    /// `PATHEXT` 损坏时给出 `(作用域, 修复后新值)`；完好时为 `None`。
    pub pathext: Option<(Scope, RegValue)>,
    /// `AutoRun` 指向已不存在文件时给出待清理的作用域列表。
    pub clear_autoruns: Vec<Scope>,
}

/// 环境变量分析完整报告。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VarsReport {
    pub system_path_type: Option<RegType>,
    pub user_path_type: Option<RegType>,
    pub system_path_len: usize,
    pub user_path_len: usize,
    pub effective_path_len: usize,
    pub entries: Vec<PathEntry>,
    /// 新终端按注册表规则实际拿到的有效展开目录顺序。
    pub effective_dirs: Vec<String>,
    /// 系统 PATH 缺失的基本目录（原始 `%SystemRoot%\...` 写法）。
    pub missing_system_dirs: Vec<String>,
    pub issues: Vec<VarIssue>,
    pub repaired: RepairedEnv,
}

/// 判断字符串中是否含有 `%VAR%` 形式的变量引用。
pub fn contains_percent_var(raw: &str) -> bool {
    !extract_percent_vars(raw).is_empty()
}

fn extract_percent_vars(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(rel_end) = raw[i + 1..].find('%')
        {
            let name = &raw[i + 1..i + 1 + rel_end];
            let valid = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || "_(){}[]$".contains(c));
            if valid {
                if !out.iter().any(|seen: &String| seen.eq_ignore_ascii_case(name)) {
                    out.push(name.to_owned());
                }
                i += rel_end + 2;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// 按 Windows 规则（大小写不敏感）展开 `%VAR%`；未定义的变量保持 `%VAR%` 原样并在第二个返回值中列出。
pub fn expand_percent(raw: &str, lookup: &dyn Fn(&str) -> Option<String>) -> (String, Vec<String>) {
    let mut out = String::with_capacity(raw.len());
    let mut unresolved = Vec::new();
    let mut rest = raw;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('%') else {
            out.push('%');
            rest = after;
            continue;
        };
        let name = &after[..end];
        let valid = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || "_(){}[]$".contains(c));
        if !valid {
            out.push('%');
            rest = after;
            continue;
        }
        if let Some(val) = lookup(name) {
            out.push_str(&val);
        } else {
            out.push('%');
            out.push_str(name);
            out.push('%');
            if !unresolved.iter().any(|v: &String| v.eq_ignore_ascii_case(name)) {
                unresolved.push(name.to_owned());
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    (out, unresolved)
}

/// 规范化 Windows 路径用于大小写不敏感的等价比较：去引号、斜杠统一为 `\`、折叠多余斜杠、去末尾 `\`（盘符根如 `c:\` 除外）、转小写。
pub fn normalize_win_path(path: &str) -> String {
    let trimmed = strip_outer_quotes(path.trim()).trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let replaced = trimmed.replace('/', r"\");
    let is_unc = replaced.starts_with(r"\\");
    let mut collapsed = String::with_capacity(replaced.len());
    let mut prev_slash = false;
    for (idx, ch) in replaced.char_indices() {
        if ch == '\\' {
            if prev_slash && !(is_unc && idx == 1) {
                continue;
            }
            prev_slash = true;
        } else {
            prev_slash = false;
        }
        for low in ch.to_lowercase() {
            collapsed.push(low);
        }
    }
    // `c:\` 保留末尾反斜杠，普通目录去掉末尾反斜杠。
    let is_drive_root = collapsed.len() == 3 && collapsed.as_bytes()[1] == b':' && collapsed.as_bytes()[2] == b'\\';
    if !is_drive_root {
        while collapsed.ends_with('\\') && collapsed.len() > 1 {
            collapsed.pop();
        }
    }
    collapsed
}

fn strip_outer_quotes(s: &str) -> &str {
    strip_outer_quotes_flag(s).0
}

fn strip_outer_quotes_flag(s: &str) -> (&str, bool) {
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') { (&s[1..s.len() - 1], true) } else { (s, false) }
}

fn is_win_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    let drive_abs = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/');
    let unc_abs = path.starts_with(r"\\") || path.starts_with("//");
    drive_abs || unc_abs
}

fn get_reg_ci<'a>(map: &'a BTreeMap<String, RegValue>, key: &str) -> Option<(&'a String, &'a RegValue)> {
    map.iter().find(|(k, _)| k.eq_ignore_ascii_case(key))
}

fn get_str_ci<'a>(map: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    map.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str())
}

/// 分析系统与用户两处注册表环境变量，给出逐条 PATH 判断、诊断项及修复提案。
pub fn analyze(input: &EnvInput) -> VarsReport {
    // 1. 按 Windows `CreateEnvironmentBlock` 真实展开顺序构建两级变量表：
    //    - 展开 `HKLM` 系统变量时，`USERPROFILE`、`LOCALAPPDATA`、`APPDATA`、`ProgramFiles` 尚未注入，
    //      只有内核早期固定变量（`SystemRoot`、`windir`、`SystemDrive`）与 `HKLM` 自身变量可见；
    //    - 展开 `HKCU` 用户变量时，`input.builtin` 中的用户目录与 `ProgramFiles` 等内置变量全部可见。
    let mut sys_expanded: BTreeMap<String, String> = BTreeMap::new();
    sys_expanded.insert("SystemRoot".into(), r"C:\Windows".into());
    sys_expanded.insert("windir".into(), r"C:\Windows".into());
    sys_expanded.insert("SystemDrive".into(), "C:".into());
    for (k, v) in &input.builtin {
        if ["SystemRoot", "windir", "SystemDrive"].iter().any(|early| k.eq_ignore_ascii_case(early)) {
            if let Some(existing) = sys_expanded.keys().find(|ek| ek.eq_ignore_ascii_case(k)).cloned() {
                sys_expanded.remove(&existing);
            }
            sys_expanded.insert(k.clone(), v.clone());
        }
    }

    // 先放入未含引用的系统变量，再展开含引用的系统变量，支持同级变量引用（如 JAVA_HOME）。
    for (k, v) in &input.system {
        if k.eq_ignore_ascii_case("Path") {
            continue;
        }
        let val = if v.kind.expands_vars() {
            expand_percent(&v.text, &|name| get_str_ci(&sys_expanded, name).map(str::to_owned)).0
        } else {
            v.text.clone()
        };
        if let Some(existing) = sys_expanded.keys().find(|ek| ek.eq_ignore_ascii_case(k)).cloned() {
            sys_expanded.remove(&existing);
        }
        sys_expanded.insert(k.clone(), val);
    }
    // 二次展开系统级互相引用的变量。
    let snapshot_sys = sys_expanded.clone();
    for (k, v) in &input.system {
        if k.eq_ignore_ascii_case("Path") || !v.kind.expands_vars() {
            continue;
        }
        let val = expand_percent(&v.text, &|name| get_str_ci(&snapshot_sys, name).map(str::to_owned)).0;
        if let Some(existing) = sys_expanded.keys().find(|ek| ek.eq_ignore_ascii_case(k)).cloned() {
            sys_expanded.insert(existing, val);
        }
    }

    let mut user_expanded = sys_expanded.clone();
    for (k, v) in &input.builtin {
        if !user_expanded.keys().any(|ek| ek.eq_ignore_ascii_case(k)) {
            user_expanded.insert(k.clone(), v.clone());
        }
    }
    for (k, v) in &input.user {
        if k.eq_ignore_ascii_case("Path") {
            continue;
        }
        let val = if v.kind.expands_vars() {
            expand_percent(&v.text, &|name| get_str_ci(&user_expanded, name).map(str::to_owned)).0
        } else {
            v.text.clone()
        };
        if let Some(existing) = user_expanded.keys().find(|ek| ek.eq_ignore_ascii_case(k)).cloned() {
            user_expanded.remove(&existing);
        }
        user_expanded.insert(k.clone(), val);
    }
    let snapshot_user = user_expanded.clone();
    for (k, v) in &input.user {
        if k.eq_ignore_ascii_case("Path") || !v.kind.expands_vars() {
            continue;
        }
        let val = expand_percent(&v.text, &|name| get_str_ci(&snapshot_user, name).map(str::to_owned)).0;
        if let Some(existing) = user_expanded.keys().find(|ek| ek.eq_ignore_ascii_case(k)).cloned() {
            user_expanded.insert(existing, val);
        }
    }

    let norm_dirs: BTreeMap<String, &DirInfo> =
        input.dirs.iter().map(|(k, info)| (normalize_win_path(k), info)).collect();

    let sys_path = get_reg_ci(&input.system, "Path").map(|(_, v)| v);
    let usr_path = get_reg_ci(&input.user, "Path").map(|(_, v)| v);
    let system_path_type = sys_path.map(|v| v.kind);
    let user_path_type = usr_path.map(|v| v.kind);
    let system_path_len = sys_path.map_or(0, |v| v.text.chars().count());
    let user_path_len = usr_path.map_or(0, |v| v.text.chars().count());

    // 2. 逐条扫描系统与用户 PATH。
    let mut entries: Vec<PathEntry> = Vec::new();
    // 归一化路径 -> (首次出现的作用域, 序号)
    let mut seen_paths: BTreeMap<String, (Scope, usize)> = BTreeMap::new();
    // 命令名 -> (首次提供该命令的作用域, 序号, 展开后路径, is_windows_apps, is_oracle_javapath)
    let mut first_cmd: BTreeMap<String, (Scope, usize, String, bool, bool)> = BTreeMap::new();

    for (scope, reg_val, env_table) in
        [(Scope::System, sys_path, &sys_expanded), (Scope::User, usr_path, &user_expanded)]
    {
        let Some(reg_val) = reg_val else { continue };
        for (index, part) in reg_val.text.split(';').enumerate() {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                entries.push(PathEntry {
                    scope,
                    index,
                    raw: part.to_owned(),
                    expanded: String::new(),
                    quoted: false,
                    status: EntryStatus::Empty,
                    shadowed: Vec::new(),
                });
                continue;
            }
            let (unquoted, quoted) = strip_outer_quotes_flag(trimmed);
            let unquoted = unquoted.trim();
            let raw_vars = extract_percent_vars(unquoted);
            let (expanded, unresolved) = if reg_val.kind.expands_vars() {
                expand_percent(unquoted, &|name| get_str_ci(env_table, name).map(str::to_owned))
            } else {
                (unquoted.to_owned(), raw_vars.clone())
            };

            let mut shadowed = Vec::new();
            let status = if !unresolved.is_empty() {
                EntryStatus::Unexpanded {
                    vars: unresolved,
                    wrong_reg_type: !reg_val.kind.expands_vars() && !raw_vars.is_empty(),
                }
            } else if !is_win_absolute(&expanded) {
                EntryStatus::Relative
            } else {
                let norm = normalize_win_path(&expanded);
                if let Some(&(first_scope, first_index)) = seen_paths.get(&norm) {
                    EntryStatus::Duplicate { first_scope, first_index }
                } else {
                    match norm_dirs.get(&norm).copied() {
                        Some(info) if info.unreachable_drive => {
                            seen_paths.insert(norm, (scope, index));
                            EntryStatus::Unreachable
                        }
                        Some(info) if !info.exists => EntryStatus::Missing,
                        Some(info) => {
                            seen_paths.insert(norm, (scope, index));
                            for cmd in &info.commands {
                                let cmd_key = cmd.to_ascii_lowercase();
                                if let Some((by_scope, by_idx, by_dir, by_apps, by_oracle)) = first_cmd.get(&cmd_key) {
                                    shadowed.push(ShadowedCmd {
                                        command: cmd_key,
                                        by_scope: *by_scope,
                                        by_index: *by_idx,
                                        by_dir: by_dir.clone(),
                                        by_windows_apps: *by_apps,
                                        by_oracle_javapath: *by_oracle,
                                    });
                                } else {
                                    first_cmd.insert(
                                        cmd_key,
                                        (scope, index, expanded.clone(), info.is_windows_apps, info.is_oracle_javapath),
                                    );
                                }
                            }
                            EntryStatus::Ok
                        }
                        // 未在 dirs 快照中声明事实但写法合法的绝对路径，按保守原则视为有效（看不准的不误判为失效）。
                        None => {
                            seen_paths.insert(norm, (scope, index));
                            EntryStatus::Ok
                        }
                    }
                }
            };

            entries.push(PathEntry { scope, index, raw: part.to_owned(), expanded, quoted, status, shadowed });
        }
    }

    let effective_dirs: Vec<String> = entries
        .iter()
        .filter(|e| matches!(e.status, EntryStatus::Ok | EntryStatus::Unreachable))
        .map(|e| e.expanded.clone())
        .collect();
    let effective_path_len = effective_dirs.join(";").chars().count();

    // 3. 检查 System32 四项基本目录是否齐全（按如果用 ExpandSz 展开后的规范路径核对，同时也看当前实际生效列表）。
    let sys_root = get_str_ci(&sys_expanded, "SystemRoot").unwrap_or(r"C:\Windows");
    let effective_sys_norms: BTreeSet<String> = entries
        .iter()
        .filter(|e| e.scope == Scope::System && matches!(e.status, EntryStatus::Ok))
        .map(|e| normalize_win_path(&e.expanded))
        .collect();
    let mut missing_system_dirs = Vec::new();
    for &essential in ESSENTIAL_SYSTEM_DIRS {
        let want_expanded = expand_percent(essential, &|name| {
            if name.eq_ignore_ascii_case("SystemRoot") {
                Some(sys_root.to_owned())
            } else {
                get_str_ci(&sys_expanded, name).map(str::to_owned)
            }
        })
        .0;
        let want_norm = normalize_win_path(&want_expanded);
        if !effective_sys_norms.contains(&want_norm) {
            missing_system_dirs.push(essential.to_owned());
        }
    }

    // 4. 汇总诊断问题。
    let mut issues = Vec::new();

    for (scope, reg_val) in [(Scope::System, sys_path), (Scope::User, usr_path)] {
        if let Some(v) = reg_val
            && !v.kind.expands_vars()
            && contains_percent_var(&v.text)
        {
            issues.push(VarIssue {
                code: VarCode::PathRegSz,
                scope: Some(scope),
                title: format!("{} Path 的注册表类型是 REG_SZ，里面的 %变量% 不会展开", scope.label()),
                detail: vec![
                    "多半是某个程序用 .NET SetEnvironmentVariable 或 setx 写坏的，应改为 REG_EXPAND_SZ".into(),
                ],
            });
        }
    }

    if !missing_system_dirs.is_empty() {
        issues.push(VarIssue {
            code: VarCode::PathMissingSystem32,
            scope: Some(Scope::System),
            title: "系统 Path 缺少 System32 等基本目录，ping、where 等系统命令都会找不到".into(),
            detail: missing_system_dirs.clone(),
        });
    }

    for (scope, len) in [(Scope::System, system_path_len), (Scope::User, user_path_len)] {
        if (SETX_LIMIT - 1..=SETX_LIMIT).contains(&len) {
            issues.push(VarIssue {
                code: VarCode::PathTruncatedSetx,
                scope: Some(scope),
                title: format!("{} Path 长度恰好是 {len} 个字符，疑似被 setx 截断在 1024 上限", scope.label()),
                detail: vec!["setx 最多写 1024 个字符，超出部分会被直接砍掉".into()],
            });
        } else if len > MAX_ENV_VAR_LIMIT {
            issues.push(VarIssue {
                code: VarCode::PathTooLong,
                scope: Some(scope),
                title: format!("{} Path 长度达 {len} 个字符，已超出 Windows 32767 硬上限", scope.label()),
                detail: vec!["超出后新进程可能无法继承完整 PATH".into()],
            });
        } else if len > LEGACY_PATH_LIMIT {
            issues.push(VarIssue {
                code: VarCode::PathTooLong,
                scope: Some(scope),
                title: format!("{} Path 长度达 {len} 个字符，超过旧式安装程序 2047 上限", scope.label()),
                detail: vec!["部分旧安装包更新 PATH 时会直接清空或报错，清理重复和失效项可缩短长度".into()],
            });
        } else if len > SETX_LIMIT {
            issues.push(VarIssue {
                code: VarCode::PathTooLong,
                scope: Some(scope),
                title: format!("{} Path 长度为 {len} 个字符（超过 setx 的 1024 字符上限）", scope.label()),
                detail: vec!["切勿对其运行 setx，否则超出的条目会被截断丢失".into()],
            });
        }
    }
    if effective_path_len > LOADER_PATH_LIMIT {
        issues.push(VarIssue {
            code: VarCode::PathTooLong,
            scope: None,
            title: format!(
                "系统与用户合并展开后的 PATH 达 {effective_path_len} 个字符，已触及 Win32 进程加载器 32600/32767 崩溃线"
            ),
            detail: vec!["超过约 32600~32714 字符时，新启动的子进程会在进入 main 前直接以 0xC0000017 崩溃".into()],
        });
    } else if effective_path_len > CMD_PATH_LIMIT {
        issues.push(VarIssue {
            code: VarCode::PathTooLong,
            scope: None,
            title: format!("合并展开后的 PATH 达 {effective_path_len} 个字符，超过 cmd.exe 的 8191 字符上限"),
            detail: vec!["PATH 满 8192 字符时 cmd.exe 会把整条 PATH 置空归零，批处理与 .cmd 命令全部失效".into()],
        });
    }

    let messy: Vec<String> = entries
        .iter()
        .filter_map(|e| match &e.status {
            EntryStatus::Missing => Some(format!("[{}] {}（目录已不存在）", e.scope.label(), e.raw)),
            EntryStatus::Duplicate { first_scope, first_index } => Some(format!(
                "[{}] {}（与{}第 {} 项重复）",
                e.scope.label(),
                e.raw,
                first_scope.label(),
                first_index + 1
            )),
            EntryStatus::Relative => Some(format!("[{}] {}（相对路径）", e.scope.label(), e.raw)),
            EntryStatus::Empty => Some(format!("[{}] 空条目", e.scope.label())),
            _ if e.quoted => Some(format!("[{}] {}（带有多余引号）", e.scope.label(), e.raw)),
            _ => None,
        })
        .collect();
    if !messy.is_empty() {
        issues.push(VarIssue {
            code: VarCode::PathMessyEntries,
            scope: None,
            title: format!("PATH 中有 {} 处失效、重复、带引号或相对路径条目", messy.len()),
            detail: messy,
        });
    }

    // WindowsApps 占位抢先或单独占据 python。
    let apps_shadows: Vec<String> = entries
        .iter()
        .flat_map(|e| {
            e.shadowed
                .iter()
                .filter(|s| s.by_windows_apps)
                .map(move |s| format!("{}（位于 {}）被 WindowsApps 占位程序抢先", s.command, e.expanded))
        })
        .collect();
    if !apps_shadows.is_empty() {
        issues.push(VarIssue {
            code: VarCode::WindowsAppsStub,
            scope: Some(Scope::User),
            title: "输入命令会触发 Microsoft Store 占位程序，真程序排在它后面".into(),
            detail: apps_shadows,
        });
    } else if first_cmd.get("python").is_some_and(|(.., by_apps, _)| *by_apps) {
        issues.push(VarIssue {
            code: VarCode::WindowsAppsStub,
            scope: Some(Scope::User),
            title: "当前 PATH 里的 python 是 WindowsApps 应用商店占位程序，运行会弹出商店".into(),
            detail: vec!["不能删掉 WindowsApps 目录（winget 也在里面），应把真 Python 或垫片排到它前面".into()],
        });
    }

    // Oracle javapath 抢先。
    let oracle_shadows: Vec<String> = entries
        .iter()
        .flat_map(|e| {
            e.shadowed
                .iter()
                .filter(|s| s.by_oracle_javapath)
                .map(move |s| format!("{}（位于 {}）被 {} 抢先", s.command, e.expanded, s.by_dir))
        })
        .collect();
    if !oracle_shadows.is_empty() || first_cmd.get("java").is_some_and(|(.., by_oracle)| *by_oracle) {
        issues.push(VarIssue {
            code: VarCode::OracleJavapath,
            scope: Some(Scope::System),
            title: "Oracle 安装程序的 javapath 排在前面接管了 java，容易与 JAVA_HOME 不一致".into(),
            detail: oracle_shadows,
        });
    }

    // PATHEXT 校验（用户设置会覆盖系统设置，按实际生效的那份检查）。
    let pathext_src = get_reg_ci(&input.user, "PATHEXT")
        .map(|(_, v)| (Scope::User, v))
        .or_else(|| get_reg_ci(&input.system, "PATHEXT").map(|(_, v)| (Scope::System, v)));
    let mut repaired_pathext = None;
    if let Some((scope, val)) = pathext_src {
        let exts: Vec<String> =
            val.text.split(';').map(|s| s.trim().to_ascii_uppercase()).filter(|s| !s.is_empty()).collect();
        let missing_exts: Vec<&str> =
            REQUIRED_PATHEXT.iter().copied().filter(|req| !exts.iter().any(|e| e == req)).collect();
        if !missing_exts.is_empty() {
            issues.push(VarIssue {
                code: VarCode::PathextBroken,
                scope: Some(scope),
                title: format!("{} PATHEXT 缺少 {}，会导致命令无法直接运行", scope.label(), missing_exts.join("、")),
                detail: vec![format!("当前值：{}", val.text)],
            });
            let mut merged: Vec<String> = REQUIRED_PATHEXT.iter().map(|s| (*s).to_owned()).collect();
            for ext in val.text.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                if !merged.iter().any(|m| m.eq_ignore_ascii_case(ext)) {
                    merged.push(ext.to_ascii_uppercase());
                }
            }
            for def in DEFAULT_PATHEXT.split(';') {
                if !merged.iter().any(|m| m.eq_ignore_ascii_case(def)) {
                    merged.push(def.to_owned());
                }
            }
            repaired_pathext = Some((scope, RegValue { kind: val.kind, text: merged.join(";"), raw_bytes: None }));
        }
    }

    // JAVA_HOME、GOROOT、PYTHONHOME 校验。
    for (var_name, code) in [("JAVA_HOME", VarCode::JavaHomeDead), ("GOROOT", VarCode::GorootDead)] {
        let found = get_reg_ci(&input.user, var_name)
            .map(|(_, v)| (Scope::User, v, &user_expanded))
            .or_else(|| get_reg_ci(&input.system, var_name).map(|(_, v)| (Scope::System, v, &sys_expanded)));
        if let Some((scope, raw, table)) = found
            && !raw.text.trim().is_empty()
        {
            let expanded = get_str_ci(table, var_name).unwrap_or(&raw.text);
            let unquoted = strip_outer_quotes(expanded.trim());
            let norm = normalize_win_path(unquoted);
            let wrong_type = !raw.kind.expands_vars() && contains_percent_var(&raw.text);
            let dead = !wrong_type && norm_dirs.get(&norm).is_some_and(|d| !d.exists && !d.unreachable_drive);
            if wrong_type || dead {
                let why = if wrong_type {
                    format!("{var_name} 类型是 REG_SZ，里面的 {} 没有展开", raw.text)
                } else {
                    format!("{var_name} 指向不存在的目录 {unquoted}")
                };
                issues.push(VarIssue { code, scope: Some(scope), title: why, detail: Vec::new() });
            }
        }
    }
    if let Some((scope, val)) = get_reg_ci(&input.user, "PYTHONHOME")
        .map(|(_, v)| (Scope::User, v))
        .or_else(|| get_reg_ci(&input.system, "PYTHONHOME").map(|(_, v)| (Scope::System, v)))
        .filter(|(_, v)| !v.text.trim().is_empty())
    {
        issues.push(VarIssue {
            code: VarCode::PythonHomeSet,
            scope: Some(scope),
            title: format!("{}环境变量设置了 PYTHONHOME={}", scope.label(), val.text),
            detail: vec!["除了它指向的那一份，其他版本的 Python 都会因找不到标准库而崩溃".into()],
        });
    }
    if let Some((scope, val)) = get_reg_ci(&input.user, "NODE_OPTIONS")
        .map(|(_, v)| (Scope::User, v))
        .or_else(|| get_reg_ci(&input.system, "NODE_OPTIONS").map(|(_, v)| (Scope::System, v)))
        .filter(|(_, v)| !v.text.trim().is_empty())
    {
        let text = val.text.trim();
        let risky = text.contains("openssl-legacy-provider")
            || text.contains("--require")
            || text.contains("-r ")
            || text.contains("--import")
            || text.contains("--inspect");
        if risky {
            issues.push(VarIssue {
                code: VarCode::NodeOptionsSet,
                scope: Some(scope),
                title: format!("{}环境变量全局设置了 NODE_OPTIONS={text}", scope.label()),
                detail: vec![
                    "无效参数或失效预加载脚本会让所有 node 进程直接以退出码 9 失败；openssl-legacy-provider 在旧版报错、新版降低加密强度"
                        .into(),
                ],
            });
        }
    }

    let mut clear_autoruns = Vec::new();
    for ar in &input.autoruns {
        if ar.target_exists == Some(false) && !ar.raw.text.trim().is_empty() {
            clear_autoruns.push(ar.scope);
            issues.push(VarIssue {
                code: VarCode::CmdAutorunBroken,
                scope: Some(ar.scope),
                title: format!("{} cmd AutoRun 指向的文件已不存在，每次打开 cmd 都会报错", ar.scope.label()),
                detail: vec![ar.raw.text.clone()],
            });
        }
    }

    // 5. 生成保守的修复后新值提案：
    //    - 类型统一升级为 REG_EXPAND_SZ；
    //    - 系统 PATH 缺的基本目录补回最前；
    //    - 去包裹引号、去空项、去确认已删除的本地目录（Missing）、去重复（只留第一次出现的）；
    //    - 看不懂的变量（Unexpanded）、断开的网络盘（Unreachable）、WindowsApps 一律原样保留！
    let repaired =
        build_repaired_paths(input, &sys_expanded, &user_expanded, &norm_dirs, repaired_pathext, clear_autoruns);

    VarsReport {
        system_path_type,
        user_path_type,
        system_path_len,
        user_path_len,
        effective_path_len,
        entries,
        effective_dirs,
        missing_system_dirs,
        issues,
        repaired,
    }
}

fn build_repaired_paths(
    input: &EnvInput,
    sys_expanded: &BTreeMap<String, String>,
    user_expanded: &BTreeMap<String, String>,
    norm_dirs: &BTreeMap<String, &DirInfo>,
    pathext: Option<(Scope, RegValue)>,
    clear_autoruns: Vec<Scope>,
) -> RepairedEnv {
    let sys_path = get_reg_ci(&input.system, "Path").map(|(_, v)| v);
    let usr_path = get_reg_ci(&input.user, "Path").map(|(_, v)| v);
    let sys_root = get_str_ci(sys_expanded, "SystemRoot").unwrap_or(r"C:\Windows");

    let mut kept_norms: BTreeSet<String> = BTreeSet::new();

    // 先处理系统 PATH：先扫描升级为 ExpandSz 后已经涵盖哪些基本目录，缺的补在最前面。
    let clean_one_scope = |raw_text: &str,
                           table: &BTreeMap<String, String>,
                           prepend: &[String],
                           kept_norms: &mut BTreeSet<String>|
     -> Vec<String> {
        let mut out = Vec::new();
        for item in prepend.iter().map(String::as_str).chain(raw_text.split(';')) {
            let trimmed = item.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (unquoted, _) = strip_outer_quotes_flag(trimmed);
            let unquoted = unquoted.trim();
            if unquoted.is_empty() {
                continue;
            }
            let (expanded, unresolved) = expand_percent(unquoted, &|name| {
                if name.eq_ignore_ascii_case("SystemRoot") {
                    Some(sys_root.to_owned())
                } else {
                    get_str_ci(table, name).map(str::to_owned)
                }
            });
            if !unresolved.is_empty() || !is_win_absolute(&expanded) {
                // 含未知变量或相对路径：看不懂的不擅自删，只去掉外层多余双引号。
                out.push(unquoted.to_owned());
                continue;
            }
            let norm = normalize_win_path(&expanded);
            if let Some(info) = norm_dirs.get(&norm).copied() {
                // WindowsApps 里有 winget，绝不删除；断开的网络盘也不删除。
                if !info.exists && !info.unreachable_drive && !info.is_windows_apps {
                    continue;
                }
            }
            if kept_norms.insert(norm) {
                out.push(unquoted.to_owned());
            }
        }
        out
    };

    // 判断升级为 ExpandSz 后系统 PATH 仍缺哪些基本目录。
    let existing_sys_text = sys_path.map_or("", |v| v.text.as_str());
    let mut probe_sys_norms = BTreeSet::new();
    for part in existing_sys_text.split(';') {
        let unquoted = strip_outer_quotes(part.trim()).trim();
        if unquoted.is_empty() {
            continue;
        }
        let (expanded, unresolved) = expand_percent(unquoted, &|name| {
            if name.eq_ignore_ascii_case("SystemRoot") {
                Some(sys_root.to_owned())
            } else {
                get_str_ci(sys_expanded, name).map(str::to_owned)
            }
        });
        if unresolved.is_empty() && is_win_absolute(&expanded) {
            let norm = normalize_win_path(&expanded);
            if norm_dirs.get(&norm).is_none_or(|d| d.exists || d.unreachable_drive) {
                probe_sys_norms.insert(norm);
            }
        }
    }
    let mut sys_prepend = Vec::new();
    for &essential in ESSENTIAL_SYSTEM_DIRS {
        let exp = expand_percent(essential, &|name| {
            if name.eq_ignore_ascii_case("SystemRoot") {
                Some(sys_root.to_owned())
            } else {
                get_str_ci(sys_expanded, name).map(str::to_owned)
            }
        })
        .0;
        if !probe_sys_norms.contains(&normalize_win_path(&exp)) {
            sys_prepend.push(essential.to_owned());
        }
    }

    let repaired_sys = if sys_path.is_some() || !sys_prepend.is_empty() {
        let list = clean_one_scope(existing_sys_text, sys_expanded, &sys_prepend, &mut kept_norms);
        let new_val = RegValue::expand_sz(list.join(";"));
        (sys_path != Some(&new_val)).then_some(new_val)
    } else {
        None
    };

    let repaired_usr = usr_path.and_then(|u| {
        let list = clean_one_scope(&u.text, user_expanded, &[], &mut kept_norms);
        let new_val = RegValue::expand_sz(list.join(";"));
        (u != &new_val).then_some(new_val)
    });

    RepairedEnv { system_path: repaired_sys, user_path: repaired_usr, pathext, clear_autoruns }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn builtin() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("SystemRoot".into(), r"C:\Windows".into()),
            ("USERPROFILE".into(), r"C:\Users\Alice 张".into()),
            ("LOCALAPPDATA".into(), r"C:\Users\Alice 张\AppData\Local".into()),
        ])
    }

    fn ok_dir(cmds: &[&str]) -> DirInfo {
        DirInfo { exists: true, commands: cmds.iter().map(|c| (*c).to_owned()).collect(), ..DirInfo::default() }
    }

    fn system32_dirs() -> BTreeMap<String, DirInfo> {
        BTreeMap::from([
            (r"C:\Windows\system32".into(), ok_dir(&["cmd", "ping", "where"])),
            (r"C:\Windows".into(), ok_dir(&["explorer"])),
            (r"C:\Windows\System32\Wbem".into(), ok_dir(&[])),
            (r"C:\Windows\System32\WindowsPowerShell\v1.0".into(), ok_dir(&["powershell"])),
        ])
    }

    #[test]
    fn reg_sz_blocks_expansion_and_repair_upgrades_to_expand_sz() {
        let mut dirs = system32_dirs();
        dirs.insert(r"C:\Program Files\Java\jdk-21\bin".into(), ok_dir(&["java", "javac"]));
        let input = EnvInput {
            system: BTreeMap::from([
                ("JAVA_HOME".into(), RegValue::sz(r"C:\Program Files\Java\jdk-21")),
                // 被 .NET SetEnvironmentVariable 写坏成了 REG_SZ！
                (
                    "Path".into(),
                    RegValue::sz(
                        r"%SystemRoot%\system32;%SystemRoot%;%SystemRoot%\System32\Wbem;%SYSTEMROOT%\System32\WindowsPowerShell\v1.0\;%JAVA_HOME%\bin",
                    ),
                ),
            ]),
            user: BTreeMap::new(),
            builtin: builtin(),
            dirs,
            autoruns: Vec::new(),
        };
        let report = analyze(&input);
        assert!(report.issues.iter().any(|i| i.code == VarCode::PathRegSz));
        // 因为是 REG_SZ，%SystemRoot% 没能展开，导致实际生效的 PATH 缺了 System32！
        assert!(report.issues.iter().any(|i| i.code == VarCode::PathMissingSystem32));
        assert!(
            report.entries.iter().all(|e| matches!(e.status, EntryStatus::Unexpanded { wrong_reg_type: true, .. }))
        );

        // 修复提案只需把类型升级为 ExpandSz，原有的 %SystemRoot% 和 %JAVA_HOME%\bin 就能正常展开，无需重复插一遍 System32！
        let fixed = report.repaired.system_path.unwrap();
        assert_eq!(fixed.kind, RegType::ExpandSz);
        assert_eq!(fixed.text.matches("system32").count() + fixed.text.matches("System32").count(), 3);
        assert!(fixed.text.ends_with(r";%JAVA_HOME%\bin"));
    }

    #[test]
    fn cleans_quotes_duplicates_and_dead_dirs_while_preserving_unknown_vars_network_drives_and_windows_apps() {
        let mut dirs = system32_dirs();
        dirs.insert(r"C:\Program Files\nodejs".into(), ok_dir(&["node", "npm"]));
        dirs.insert(r"C:\Old\Deleted\bin".into(), DirInfo { exists: false, ..DirInfo::default() });
        dirs.insert(
            r"Z:\TeamTools\bin".into(),
            DirInfo { exists: false, unreachable_drive: true, ..DirInfo::default() },
        );
        let win_apps = r"C:\Users\Alice 张\AppData\Local\Microsoft\WindowsApps";
        dirs.insert(
            win_apps.into(),
            DirInfo {
                exists: true,
                commands: vec!["python".into(), "winget".into()],
                is_windows_apps: true,
                ..DirInfo::default()
            },
        );
        dirs.insert(r"C:\Users\Alice 张\AppData\Local\Programs\Python\Python312".into(), ok_dir(&["python"]));

        let input = EnvInput {
            system: BTreeMap::from([(
                "Path".into(),
                // 故意丢了 System32，且带双引号与空项
                RegValue::expand_sz(r#""C:\Program Files\nodejs";;C:\Old\Deleted\bin"#),
            )]),
            user: BTreeMap::from([(
                "Path".into(),
                RegValue::expand_sz(
                    r"c:\program files\nodejs\;Z:\TeamTools\bin;%MY_SECRET_SDK%\bin;%LOCALAPPDATA%\Microsoft\WindowsApps;%LOCALAPPDATA%\Programs\Python\Python312;.\local-bin",
                ),
            )]),
            builtin: builtin(),
            dirs,
            autoruns: Vec::new(),
        };

        let report = analyze(&input);
        assert_eq!(report.missing_system_dirs.len(), 4);
        assert!(report.issues.iter().any(|i| i.code == VarCode::PathMissingSystem32));
        assert!(report.issues.iter().any(|i| i.code == VarCode::PathMessyEntries));
        // 真 Python 排在 WindowsApps 后面，被商店占位程序抢先！
        assert!(report.issues.iter().any(|i| i.code == VarCode::WindowsAppsStub));

        let fixed_sys = report.repaired.system_path.unwrap();
        assert_eq!(fixed_sys.kind, RegType::ExpandSz);
        assert!(fixed_sys.text.starts_with(r"%SystemRoot%\system32;%SystemRoot%;"));
        assert!(fixed_sys.text.contains(r"C:\Program Files\nodejs"));
        assert!(!fixed_sys.text.contains('"'), "包裹引号应去掉");
        assert!(!fixed_sys.text.contains("Deleted"), "确认已删除的本地目录应移除");

        let fixed_usr = report.repaired.user_path.unwrap();
        assert!(!fixed_usr.text.to_ascii_lowercase().contains("nodejs"), "与系统 PATH 重复的目录应去重");
        assert!(fixed_usr.text.contains(r"Z:\TeamTools\bin"), "断开的网络盘绝不能误删");
        assert!(fixed_usr.text.contains(r"%MY_SECRET_SDK%\bin"), "看不懂的变量绝不能误删");
        assert!(fixed_usr.text.contains(r"%LOCALAPPDATA%\Microsoft\WindowsApps"), "WindowsApps 里有 winget，绝不能删");
        assert!(fixed_usr.text.contains(r".\local-bin"), "相对路径只告警，不擅自替用户删除");
    }

    #[test]
    fn detects_length_limits_broken_pathext_and_dead_autorun() {
        let mut dirs = system32_dirs();
        dirs.insert(
            r"C:\Common Files\Oracle\Java\javapath".into(),
            DirInfo { exists: true, commands: vec!["java".into()], is_oracle_javapath: true, ..DirInfo::default() },
        );
        dirs.insert(r"C:\Dead\Jdk".into(), DirInfo { exists: false, ..DirInfo::default() });
        // 构造恰好 1024 字符的用户 PATH（模拟 setx 截断）和超过 2047 字符的系统 PATH。
        let filler_1024 = "C:\\".to_owned() + &"a".repeat(1021);
        assert_eq!(filler_1024.len(), 1024);
        let filler_2100 = format!(
            r"%SystemRoot%\system32;%SystemRoot%;%SystemRoot%\System32\Wbem;%SYSTEMROOT%\System32\WindowsPowerShell\v1.0\;C:\Common Files\Oracle\Java\javapath;C:\{}",
            "b".repeat(2000)
        );
        assert!(filler_2100.len() > LEGACY_PATH_LIMIT);

        let input = EnvInput {
            system: BTreeMap::from([
                (
                    "Path".into(),
                    RegValue::expand_sz(format!(r"{filler_2100};%USERPROFILE%\sys-wrong;%ProgramFiles%\nodejs")),
                ),
                ("PATHEXT".into(), RegValue::sz(".COM;.BAT;.VBS")), // 丢了 .EXE 和 .CMD
                ("JAVA_HOME".into(), RegValue::sz(r"C:\Dead\Jdk")),
            ]),
            user: BTreeMap::from([
                ("Path".into(), RegValue::expand_sz(filler_1024)),
                ("PYTHONHOME".into(), RegValue::sz(r"C:\Python27")),
                ("NODE_OPTIONS".into(), RegValue::sz("--openssl-legacy-provider")),
            ]),
            builtin: builtin(),
            dirs,
            autoruns: vec![AutoRunInput {
                scope: Scope::User,
                raw: RegValue::sz(
                    r#"if exist "C:\Miniconda3\condabin\conda_hook.bat" call "C:\Miniconda3\condabin\conda_hook.bat""#,
                ),
                target_exists: Some(false),
            }],
        };

        let report = analyze(&input);
        let codes: BTreeSet<VarCode> = report.issues.iter().map(|i| i.code).collect();
        assert!(codes.contains(&VarCode::PathTooLong));
        assert!(codes.contains(&VarCode::PathTruncatedSetx));
        assert!(codes.contains(&VarCode::OracleJavapath));
        assert!(codes.contains(&VarCode::PathextBroken));
        assert!(codes.contains(&VarCode::JavaHomeDead));
        assert!(codes.contains(&VarCode::PythonHomeSet));
        assert!(codes.contains(&VarCode::NodeOptionsSet));
        assert!(codes.contains(&VarCode::CmdAutorunBroken));

        // 验证 CreateEnvironmentBlock 规则：写在 HKLM 系统 Path 里的 %USERPROFILE% 和 %ProgramFiles% 不会被展开！
        assert!(report.entries.iter().any(|e| {
            e.scope == Scope::System
                && e.raw == r"%USERPROFILE%\sys-wrong"
                && matches!(&e.status, EntryStatus::Unexpanded { vars, .. } if vars == &["USERPROFILE"])
        }));
        assert!(report.entries.iter().any(|e| {
            e.scope == Scope::System
                && e.raw == r"%ProgramFiles%\nodejs"
                && matches!(&e.status, EntryStatus::Unexpanded { vars, .. } if vars == &["ProgramFiles"])
        }));

        let (scope, fixed_ext) = report.repaired.pathext.unwrap();
        assert_eq!(scope, Scope::System);
        assert!(fixed_ext.text.contains(".EXE") && fixed_ext.text.contains(".CMD"));
        assert_eq!(report.repaired.clear_autoruns, vec![Scope::User]);
    }
}
