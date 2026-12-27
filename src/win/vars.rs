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

/// `CreateEnvironmentBlock` 在 `HKLM` 阶段尚未注入、必须等到用户配置/外壳目录阶段才就绪的变量名。
const HKLM_DELAYED_VARS: &[&str] = &[
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "HOMEDRIVE",
    "HOMEPATH",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
    "CommonProgramFiles",
    "CommonProgramFiles(x86)",
    "CommonProgramW6432",
    "ALLUSERSPROFILE",
    "ProgramData",
    "PUBLIC",
    "OneDrive",
    "OneDriveConsumer",
    "OneDriveCommercial",
];

/// `NODE_OPTIONS` 中明确禁止出现、一设置就会让所有 `node`/`npm`/`npx` 以退出码 9 立即失败的命令行开关。
const DISALLOWED_NODE_OPTIONS: &[&str] = &[
    "--version",
    "-v",
    "--help",
    "-h",
    "--eval",
    "-e",
    "--print",
    "-p",
    "--check",
    "-c",
    "--interactive",
    "-i",
    "--v8-options",
];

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

impl EnvInput {
    /// 取指定作用域内 `Path` 键的原始名字（保留用户原有的 `Path` / `PATH` / `path` 大小写，不存在时回退 `"Path"`）。
    pub fn path_key_name(&self, scope: Scope) -> &str {
        self.var_key_name(scope, "Path")
    }

    /// 取指定作用域内某变量的原始键名（大小写不敏感匹配，保留原大小写；不存在时返回 `default_name`）。
    pub fn var_key_name<'a>(&'a self, scope: Scope, default_name: &'a str) -> &'a str {
        let map = match scope {
            Scope::System => &self.system,
            Scope::User => &self.user,
        };
        get_reg_ci(map, default_name).map_or(default_name, |(k, _)| k.as_str())
    }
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
    /// `Path` 超过 1024 / 2047 / 8192 / 32600 / 32767 阈值。
    PathTooLong,
    /// `Path` 中存在已删除目录、重复项、包裹引号、相对路径或写在系统键里的延迟变量。
    PathMessyEntries,
    /// `WindowsApps` 应用商店占位程序排在前面或抢先拦截命令。
    WindowsAppsStub,
    /// Oracle `javapath` 抢先接管 `java` 或与 `JAVA_HOME` 分裂。
    OracleJavapath,
    /// `PATHEXT` 缺失 `.EXE` 或 `.CMD` 等核心扩展名。
    PathextBroken,
    /// `JAVA_HOME` 指向不存在的目录、带引号、误指 `bin` 子目录或未展开。
    JavaHomeDead,
    /// `GOROOT` 指向不存在的目录、带引号、误指 `bin` 子目录或未展开。
    GorootDead,
    /// 全局设置了 `PYTHONHOME`，会弄坏其他版本的 Python。
    PythonHomeSet,
    /// 全局设置了有害或脆弱的 `NODE_OPTIONS`（如禁入开关、未闭合引号、`--openssl-legacy-provider` 或失效 `--require`）。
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

impl RepairedEnv {
    /// 是否没有任何需要写入注册表的改动。
    pub fn is_empty(&self) -> bool {
        self.system_path.is_none()
            && self.user_path.is_none()
            && self.pathext.is_none()
            && self.clear_autoruns.is_empty()
    }

    /// 生成待写回注册表的 `(作用域, 保留原大小写的键名, 新值)` 列表。
    pub fn writes_for<'a>(&'a self, input: &'a EnvInput) -> Vec<(Scope, &'a str, &'a RegValue)> {
        let mut out = Vec::new();
        if let Some(val) = &self.system_path {
            out.push((Scope::System, input.path_key_name(Scope::System), val));
        }
        if let Some(val) = &self.user_path {
            out.push((Scope::User, input.path_key_name(Scope::User), val));
        }
        if let Some((scope, val)) = &self.pathext {
            out.push((*scope, input.var_key_name(*scope, "PATHEXT"), val));
        }
        out
    }

    /// 将修复提案应用到系统与用户键值表上，严格保持原有的键名大小写（如 `PATH`、`path`、`Path`）。
    pub fn apply_to(&self, system: &mut BTreeMap<String, RegValue>, user: &mut BTreeMap<String, RegValue>) {
        if let Some(val) = &self.system_path {
            upsert_reg_preserving_case(system, "Path", val.clone());
        }
        if let Some(val) = &self.user_path {
            upsert_reg_preserving_case(user, "Path", val.clone());
        }
        if let Some((scope, val)) = &self.pathext {
            let target = match scope {
                Scope::System => system,
                Scope::User => user,
            };
            upsert_reg_preserving_case(target, "PATHEXT", val.clone());
        }
    }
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

fn is_var_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "_(){}[]$-.".contains(c)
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
            let valid = !name.is_empty() && name.chars().all(is_var_name_char);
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
        let valid = !name.is_empty() && name.chars().all(is_var_name_char);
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

/// 规范化 Windows 路径用于大小写不敏感的等价比较：去引号、剥离 `\\?\` 本地长路径前缀、斜杠统一为 `\`、
/// 折叠多余斜杠、去末尾 `\`（盘符根如 `c:\` 除外）、转小写。
pub fn normalize_win_path(path: &str) -> String {
    let (unquoted, _) = unquote_segment(path.trim());
    let trimmed = unquoted.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut replaced = trimmed.replace('/', r"\");
    if let Some(rest) = replaced.strip_prefix(r"\\?\") {
        if rest.get(..4).is_some_and(|p| p.eq_ignore_ascii_case(r"UNC\")) {
            replaced = format!(r"\\{}", rest.get(4..).unwrap_or(""));
        } else if rest.len() >= 3
            && rest.as_bytes()[0].is_ascii_alphabetic()
            && rest.as_bytes()[1] == b':'
            && rest.as_bytes()[2] == b'\\'
        {
            replaced = rest.to_owned();
        }
    }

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
        let min_len = if is_unc { 2 } else { 1 };
        while collapsed.ends_with('\\') && collapsed.len() > min_len {
            collapsed.pop();
        }
    }
    collapsed
}

/// 从 `Command Processor\AutoRun` 命令文本中提取被引用的批处理或可执行文件候选路径（纯字符串解析，不访问磁盘）。
pub fn extract_autorun_paths(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_unique = |candidate: &str| {
        let c = candidate.trim();
        if is_win_absolute(c) && !out.iter().any(|seen: &String| normalize_win_path(seen) == normalize_win_path(c)) {
            out.push(c.to_owned());
        }
    };

    // 先提取双引号包裹的绝对路径（如 `if exist "C:\Miniconda3\condabin\conda_hook.bat" call "..."`）。
    let mut rest = raw;
    while let Some(start) = rest.find('"') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('"') else {
            push_unique(after);
            break;
        };
        push_unique(&after[..end]);
        rest = &after[end + 1..];
    }

    // 再扫描未加引号的空白分隔片段（如 `C:\tools\clink\clink_x64.exe inject --autorun`）。
    for token in raw.split(|c: char| c.is_whitespace() || matches!(c, '&' | '|' | ';' | '(' | ')')) {
        let clean = token.trim_matches('"');
        if !clean.is_empty() {
            push_unique(clean);
        }
    }
    out
}

/// 按 `userenv.dll!CreateEnvironmentBlock` 真实规则从注册表快照合成新进程拿到的完整环境变量表。
///
/// 规则：
/// 1. `HKLM` 阶段只有 `SystemRoot`、`windir`、`SystemDrive` 就绪，同键内先 `REG_SZ` 后 `REG_EXPAND_SZ`；
/// 2. 外壳目录变量（`USERPROFILE`、`APPDATA`、`LOCALAPPDATA`、`ProgramFiles` 等）在 `HKLM` 之后、`HKCU` 之前注入；
/// 3. 除 `Path` 按 `<系统展开值>;<用户展开值>` 拼接外，其余变量（含 `PATHEXT`）一律是用户覆盖系统。
pub fn synthesize_env(input: &EnvInput) -> BTreeMap<String, String> {
    let built = build_env_stages(input);
    let mut env = built.user_expanded;
    // 移除内部用于展开 HKCU `%PATH%` 自引用的过渡 Path，改写为最终拼接后的有效 Path。
    if let Some(existing) = env.keys().find(|k| k.eq_ignore_ascii_case("Path")).cloned() {
        env.remove(&existing);
    }
    if built.has_any_path {
        let key = if get_reg_ci(&input.system, "Path").is_some() {
            input.path_key_name(Scope::System)
        } else {
            input.path_key_name(Scope::User)
        };
        env.insert(key.to_owned(), built.merged_path);
    }
    env
}

/// 剥离条目首尾的多余双引号（含重复包裹 `""...""` 或截断残留的单侧引号 `"C:\foo`）。
fn unquote_segment(s: &str) -> (&str, bool) {
    if s.starts_with('"') || s.ends_with('"') { (s.trim_matches('"'), true) } else { (s, false) }
}

fn strip_outer_quotes(s: &str) -> &str {
    unquote_segment(s).0
}

fn is_win_absolute(path: &str) -> bool {
    let p = path.trim();
    if let Some(rest) = p.strip_prefix(r"\\?\").or_else(|| p.strip_prefix("//?/")) {
        if rest.get(..3).is_some_and(|u| u.eq_ignore_ascii_case("UNC"))
            && rest.as_bytes().get(3).is_some_and(|b| matches!(*b, b'\\' | b'/'))
        {
            return rest.get(4..).is_some_and(|tail| tail.chars().any(|c| c != '\\' && c != '/'));
        }
        let rb = rest.as_bytes();
        return rb.len() >= 3 && rb[0].is_ascii_alphabetic() && rb[1] == b':' && (rb[2] == b'\\' || rb[2] == b'/');
    }
    let bytes = p.as_bytes();
    let drive_abs = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/');
    let unc_abs = (p.starts_with(r"\\") || p.starts_with("//"))
        && !p.starts_with(r"\\.\")
        && !p.starts_with("//./")
        && p.get(2..).is_some_and(|tail| tail.chars().any(|c| c != '\\' && c != '/'));
    drive_abs || unc_abs
}

/// 判断是否为 UNC 网络共享路径（如 `\\server\share\bin` 或 `\\?\UNC\server\share`），排除 `\\?\C:\` 本地设备前缀。
fn is_unc_network_path(path: &str) -> bool {
    let p = strip_outer_quotes(path.trim()).trim().replace('/', r"\");
    if let Some(rest) = p.strip_prefix(r"\\?\") {
        return rest.get(..4).is_some_and(|u| u.eq_ignore_ascii_case(r"UNC\"))
            && rest.get(4..).is_some_and(|tail| tail.chars().any(|c| c != '\\'));
    }
    if p.starts_with(r"\\.\") {
        return false;
    }
    p.starts_with(r"\\") && p.get(2..).is_some_and(|tail| tail.chars().any(|c| c != '\\'))
}

fn is_windows_apps_norm(norm: &str) -> bool {
    norm.ends_with(r"\microsoft\windowsapps")
}

fn is_oracle_javapath_norm(norm: &str) -> bool {
    norm.ends_with(r"\oracle\java\javapath")
        || norm.contains(r"\oracle\java\javapath\")
        || norm.contains(r"\oracle\java\javapath_")
        || norm.ends_with(r"\oracle\java\java8path")
        || norm.contains(r"\oracle\java\java8path\")
}

fn get_reg_ci<'a>(map: &'a BTreeMap<String, RegValue>, key: &str) -> Option<(&'a String, &'a RegValue)> {
    map.iter().find(|(k, _)| k.eq_ignore_ascii_case(key))
}

fn get_str_ci<'a>(map: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    map.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str())
}

fn insert_str_ci(map: &mut BTreeMap<String, String>, key: &str, val: String) {
    if let Some(existing) = map.keys().find(|ek| ek.eq_ignore_ascii_case(key)).cloned() {
        map.remove(&existing);
    }
    map.insert(key.to_owned(), val);
}

fn upsert_reg_preserving_case(map: &mut BTreeMap<String, RegValue>, default_key: &str, val: RegValue) {
    let key = map.keys().find(|ek| ek.eq_ignore_ascii_case(default_key)).cloned().unwrap_or_else(|| default_key.into());
    map.insert(key, val);
}

struct EnvStages {
    sys_expanded: BTreeMap<String, String>,
    user_expanded: BTreeMap<String, String>,
    sys_path_expanded_raw: Option<String>,
    merged_path: String,
    has_any_path: bool,
}

/// 在单个注册表作用域内按“先 `REG_SZ`、后 `REG_EXPAND_SZ`”展开非 `Path` 变量。
///
/// 对自引用（如 `HKCU` 的 `FOO=%FOO%;bar` 或 `PATHEXT=%PATHEXT%;.PY`）只取进入本作用域前的旧值展开一次；
/// 对互相引用环（如 `A=%B%`、`B=%A%`）靠 `visiting` 集合立即断环，绝不死循环。
fn resolve_scope_vars(
    base: &BTreeMap<String, String>,
    raw_scope: &BTreeMap<String, RegValue>,
) -> BTreeMap<String, String> {
    let mut stage_base = base.clone();
    for (k, v) in raw_scope {
        if k.eq_ignore_ascii_case("Path") || v.kind.expands_vars() {
            continue;
        }
        insert_str_ci(&mut stage_base, k, v.text.clone());
    }

    let expand_entries: Vec<(&str, &str)> = raw_scope
        .iter()
        .filter(|(k, v)| !k.eq_ignore_ascii_case("Path") && v.kind.expands_vars())
        .map(|(k, v)| (k.as_str(), v.text.as_str()))
        .collect();

    fn eval_var(
        key: &str,
        raw_text: &str,
        stage_base: &BTreeMap<String, String>,
        expand_entries: &[(&str, &str)],
        visiting: &mut BTreeSet<String>,
        depth: usize,
    ) -> String {
        if depth > 16 {
            return raw_text.to_owned();
        }
        visiting.insert(key.to_ascii_lowercase());
        let resolved = expand_percent(raw_text, &|name| {
            let low = name.to_ascii_lowercase();
            // 自引用或遇到环时，取本轮 `REG_EXPAND_SZ` 覆盖之前的基准值（例如 HKLM 传下来的旧值）。
            if visiting.contains(&low) {
                return get_str_ci(stage_base, name).map(str::to_owned);
            }
            if let Some(&(sib_key, sib_raw)) = expand_entries.iter().find(|(ek, _)| ek.eq_ignore_ascii_case(name)) {
                let mut child_visiting = visiting.clone();
                return Some(eval_var(sib_key, sib_raw, stage_base, expand_entries, &mut child_visiting, depth + 1));
            }
            get_str_ci(stage_base, name).map(str::to_owned)
        })
        .0;
        visiting.remove(&key.to_ascii_lowercase());
        resolved
    }

    let mut out = stage_base.clone();
    for &(k, raw_text) in &expand_entries {
        let mut visiting = BTreeSet::new();
        let val = eval_var(k, raw_text, &stage_base, &expand_entries, &mut visiting, 0);
        insert_str_ci(&mut out, k, val);
    }
    out
}

fn build_env_stages(input: &EnvInput) -> EnvStages {
    let sys_root_init = get_str_ci(&input.builtin, "SystemRoot").unwrap_or(r"C:\Windows");
    let derived_drive = if sys_root_init.len() >= 2
        && sys_root_init.as_bytes()[0].is_ascii_alphabetic()
        && sys_root_init.as_bytes()[1] == b':'
    {
        sys_root_init.get(..2).unwrap_or("C:")
    } else {
        "C:"
    };

    let mut early: BTreeMap<String, String> = BTreeMap::new();
    early.insert("SystemRoot".into(), sys_root_init.to_owned());
    early.insert("windir".into(), sys_root_init.to_owned());
    early.insert("SystemDrive".into(), derived_drive.to_owned());
    for (k, v) in &input.builtin {
        if ["SystemRoot", "windir", "SystemDrive"].iter().any(|e| k.eq_ignore_ascii_case(e)) {
            insert_str_ci(&mut early, k, v.clone());
        }
    }

    let sys_expanded = resolve_scope_vars(&early, &input.system);

    let sys_path = get_reg_ci(&input.system, "Path").map(|(_, v)| v);
    let sys_path_expanded_raw = sys_path.map(|v| {
        if v.kind.expands_vars() {
            expand_percent(&v.text, &|name| get_str_ci(&sys_expanded, name).map(str::to_owned)).0
        } else {
            v.text.clone()
        }
    });

    // `HKLM` 展开完毕后，系统才注入 `ProgramFiles`、`ALLUSERSPROFILE` 与用户目录变量（`USERPROFILE`、`APPDATA` 等）。
    let mut user_base = sys_expanded.clone();
    let drive = get_str_ci(&user_base, "SystemDrive").unwrap_or("C:").to_owned();
    let shell_defaults = [
        ("ProgramFiles", format!(r"{drive}\Program Files")),
        ("ProgramFiles(x86)", format!(r"{drive}\Program Files (x86)")),
        ("ProgramW6432", format!(r"{drive}\Program Files")),
        ("CommonProgramFiles", format!(r"{drive}\Program Files\Common Files")),
        ("CommonProgramFiles(x86)", format!(r"{drive}\Program Files (x86)\Common Files")),
        ("CommonProgramW6432", format!(r"{drive}\Program Files\Common Files")),
        ("ALLUSERSPROFILE", format!(r"{drive}\ProgramData")),
        ("ProgramData", format!(r"{drive}\ProgramData")),
        ("PUBLIC", format!(r"{drive}\Users\Public")),
    ];
    for (k, v) in &input.builtin {
        if !["SystemRoot", "windir", "SystemDrive"].iter().any(|e| k.eq_ignore_ascii_case(e))
            && !input.system.keys().any(|sk| sk.eq_ignore_ascii_case(k))
        {
            insert_str_ci(&mut user_base, k, v.clone());
        }
    }
    for (k, def_val) in shell_defaults {
        if get_str_ci(&user_base, k).is_none() {
            user_base.insert(k.into(), def_val);
        }
    }
    if let Some(profile) = get_str_ci(&user_base, "USERPROFILE").map(str::to_owned) {
        if get_str_ci(&user_base, "APPDATA").is_none() {
            user_base.insert("APPDATA".into(), format!(r"{profile}\AppData\Roaming"));
        }
        if get_str_ci(&user_base, "LOCALAPPDATA").is_none() {
            user_base.insert("LOCALAPPDATA".into(), format!(r"{profile}\AppData\Local"));
        }
    }
    // `CreateEnvironmentBlock` 在展开 `HKCU` 时环境块中已有系统 `Path`；用户在 `HKCU\Environment\Path`
    // 误写 `%PATH%;C:\foo` 时，这里使其按真实行为展开为系统 `Path`，随后拼接时就会暴露整条重复。
    if let Some(ref sp) = sys_path_expanded_raw {
        insert_str_ci(&mut user_base, "Path", sp.clone());
    }

    let user_expanded = resolve_scope_vars(&user_base, &input.user);

    let usr_path = get_reg_ci(&input.user, "Path").map(|(_, v)| v);
    let usr_path_expanded_raw = usr_path.map(|v| {
        if v.kind.expands_vars() {
            expand_percent(&v.text, &|name| get_str_ci(&user_expanded, name).map(str::to_owned)).0
        } else {
            v.text.clone()
        }
    });

    let has_any_path = sys_path_expanded_raw.is_some() || usr_path_expanded_raw.is_some();
    let merged_path = match (&sys_path_expanded_raw, &usr_path_expanded_raw) {
        (Some(s), Some(u)) if !s.is_empty() && !u.is_empty() => {
            if s.ends_with(';') {
                format!("{s}{u}")
            } else {
                format!("{s};{u}")
            }
        }
        (Some(s), Some(u)) => format!("{s}{u}"),
        (Some(s), None) => s.clone(),
        (None, Some(u)) => u.clone(),
        (None, None) => String::new(),
    };

    EnvStages { sys_expanded, user_expanded, sys_path_expanded_raw, merged_path, has_any_path }
}

fn is_hklm_delayed_var(
    var: &str,
    sys_expanded: &BTreeMap<String, String>,
    user_expanded: &BTreeMap<String, String>,
) -> bool {
    if get_str_ci(sys_expanded, var).is_some() {
        return false;
    }
    HKLM_DELAYED_VARS.iter().any(|d| var.eq_ignore_ascii_case(d)) || get_str_ci(user_expanded, var).is_some()
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn has_unclosed_double_quote(s: &str) -> bool {
    let mut in_quote = false;
    let mut escaped = false;
    for ch in s.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quote && ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_quote = !in_quote;
        }
    }
    in_quote
}

fn find_disallowed_node_option(text: &str) -> Option<&'static str> {
    for tok in text.split_whitespace() {
        let clean = tok.trim_matches('"').trim_matches('\'');
        for &bad in DISALLOWED_NODE_OPTIONS {
            if clean == bad
                || (bad.starts_with("--") && clean.starts_with(&format!("{bad}=")))
                || (bad == "-e" && clean.starts_with("-e") && clean.len() > 2)
                || (bad == "-p" && clean.starts_with("-p") && clean.len() > 2)
            {
                return Some(bad);
            }
        }
    }
    None
}

/// 分析系统与用户两处注册表环境变量，给出逐条 PATH 判断、诊断项及修复提案。
pub fn analyze(input: &EnvInput) -> VarsReport {
    let stages = build_env_stages(input);
    let sys_expanded = &stages.sys_expanded;
    let user_expanded = &stages.user_expanded;

    let norm_dirs: BTreeMap<String, &DirInfo> =
        input.dirs.iter().map(|(k, info)| (normalize_win_path(k), info)).collect();

    let sys_path = get_reg_ci(&input.system, "Path").map(|(_, v)| v);
    let usr_path = get_reg_ci(&input.user, "Path").map(|(_, v)| v);
    let system_path_type = sys_path.map(|v| v.kind);
    let user_path_type = usr_path.map(|v| v.kind);
    let system_path_len = sys_path.map_or(0, |v| utf16_len(&v.text));
    let user_path_len = usr_path.map_or(0, |v| utf16_len(&v.text));

    // 2. 逐条扫描系统与用户 PATH。
    let mut entries: Vec<PathEntry> = Vec::new();
    let mut effective_dirs: Vec<String> = Vec::new();
    // 归一化路径 -> (首次出现的作用域, 序号)
    let mut seen_paths: BTreeMap<String, (Scope, usize)> = BTreeMap::new();
    // 命令名 -> (首次提供该命令的作用域, 序号, 展开后路径, is_windows_apps, is_oracle_javapath)
    let mut first_cmd: BTreeMap<String, (Scope, usize, String, bool, bool)> = BTreeMap::new();

    let register_commands = |norm: &str,
                             scope: Scope,
                             index: usize,
                             dir_display: &str,
                             info: &DirInfo,
                             first_cmd: &mut BTreeMap<String, (Scope, usize, String, bool, bool)>,
                             shadowed: &mut Vec<ShadowedCmd>| {
        let is_apps = info.is_windows_apps || is_windows_apps_norm(norm);
        let is_oracle = info.is_oracle_javapath || is_oracle_javapath_norm(norm);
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
                first_cmd.insert(cmd_key, (scope, index, dir_display.to_owned(), is_apps, is_oracle));
            }
        }
    };

    for (scope, reg_val, env_table) in [(Scope::System, sys_path, sys_expanded), (Scope::User, usr_path, user_expanded)]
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
            let (unquoted_raw, quoted) = unquote_segment(trimmed);
            let unquoted = unquoted_raw.trim();
            if unquoted.is_empty() {
                entries.push(PathEntry {
                    scope,
                    index,
                    raw: part.to_owned(),
                    expanded: String::new(),
                    quoted,
                    status: EntryStatus::Empty,
                    shadowed: Vec::new(),
                });
                continue;
            }

            let raw_vars = extract_percent_vars(unquoted);
            let (expanded, unresolved) = if reg_val.kind.expands_vars() {
                expand_percent(unquoted, &|name| get_str_ci(env_table, name).map(str::to_owned))
            } else {
                (unquoted.to_owned(), raw_vars.clone())
            };

            let mut shadowed = Vec::new();
            let status = if !unresolved.is_empty() {
                // `HKLM` 中写 `%USERPROFILE%`、`%ProgramFiles%` 等延迟变量时，即便键改成 `REG_EXPAND_SZ` 也不会展开；
                // 只有该作用域中原本可展开的变量因 `REG_SZ` 被拦住时，才标 `wrong_reg_type: true`。
                let all_hklm_delayed = scope == Scope::System
                    && raw_vars.iter().all(|v| is_hklm_delayed_var(v, sys_expanded, user_expanded));
                let wrong_reg_type = !reg_val.kind.expands_vars() && !raw_vars.is_empty() && !all_hklm_delayed;
                EntryStatus::Unexpanded { vars: unresolved, wrong_reg_type }
            } else if scope == Scope::User
                && unquoted.eq_ignore_ascii_case("%PATH%")
                && stages.sys_path_expanded_raw.is_some()
            {
                // 用户在 `HKCU\Environment\Path` 中误写 `%PATH%`，会把系统 PATH 整条重复拼一遍。
                EntryStatus::Duplicate { first_scope: Scope::System, first_index: 0 }
            } else if expanded.contains(';') {
                // 某个自定义变量展开出多段 `;` 分隔路径时，逐段去重并收集有效目录。
                let mut first_dup: Option<(Scope, usize)> = None;
                let mut any_kept = false;
                let mut any_relative = false;
                for sub in expanded.split(';') {
                    let sub_clean = strip_outer_quotes(sub.trim()).trim();
                    if sub_clean.is_empty() {
                        continue;
                    }
                    if !is_win_absolute(sub_clean) {
                        any_relative = true;
                        continue;
                    }
                    let norm = normalize_win_path(sub_clean);
                    if let Some(&dup) = seen_paths.get(&norm) {
                        first_dup.get_or_insert(dup);
                        continue;
                    }
                    let is_unc = is_unc_network_path(sub_clean);
                    match norm_dirs.get(&norm).copied() {
                        Some(info) if !info.exists && !info.unreachable_drive && !is_unc => {}
                        Some(info) => {
                            seen_paths.insert(norm.clone(), (scope, index));
                            if info.exists && !info.unreachable_drive {
                                register_commands(&norm, scope, index, sub_clean, info, &mut first_cmd, &mut shadowed);
                            }
                            effective_dirs.push(sub_clean.to_owned());
                            any_kept = true;
                        }
                        None => {
                            seen_paths.insert(norm, (scope, index));
                            effective_dirs.push(sub_clean.to_owned());
                            any_kept = true;
                        }
                    }
                }
                if any_kept {
                    EntryStatus::Ok
                } else if let Some((first_scope, first_index)) = first_dup {
                    EntryStatus::Duplicate { first_scope, first_index }
                } else if any_relative {
                    EntryStatus::Relative
                } else {
                    EntryStatus::Empty
                }
            } else if !is_win_absolute(&expanded) {
                EntryStatus::Relative
            } else {
                let norm = normalize_win_path(&expanded);
                let is_unc = is_unc_network_path(&expanded);
                if let Some(&(first_scope, first_index)) = seen_paths.get(&norm) {
                    EntryStatus::Duplicate { first_scope, first_index }
                } else {
                    match norm_dirs.get(&norm).copied() {
                        Some(info) if info.unreachable_drive => {
                            seen_paths.insert(norm, (scope, index));
                            effective_dirs.push(expanded.clone());
                            EntryStatus::Unreachable
                        }
                        Some(info) if !info.exists && is_unc => {
                            // 断开的 UNC 网络共享（`\\server\share`）标为 Unreachable，绝不误判为已卸载目录删除。
                            seen_paths.insert(norm, (scope, index));
                            effective_dirs.push(expanded.clone());
                            EntryStatus::Unreachable
                        }
                        None if is_unc => {
                            seen_paths.insert(norm, (scope, index));
                            effective_dirs.push(expanded.clone());
                            EntryStatus::Unreachable
                        }
                        Some(info) if !info.exists => EntryStatus::Missing,
                        Some(info) => {
                            seen_paths.insert(norm.clone(), (scope, index));
                            register_commands(&norm, scope, index, &expanded, info, &mut first_cmd, &mut shadowed);
                            effective_dirs.push(expanded.clone());
                            EntryStatus::Ok
                        }
                        // 未在 dirs 快照中声明事实但写法合法的本地绝对路径，按保守原则视为有效（看不准的不误判为失效）。
                        None => {
                            seen_paths.insert(norm, (scope, index));
                            effective_dirs.push(expanded.clone());
                            EntryStatus::Ok
                        }
                    }
                }
            };

            entries.push(PathEntry { scope, index, raw: part.to_owned(), expanded, quoted, status, shadowed });
        }
    }

    // `CreateEnvironmentBlock` 不会替用户去重或剔除失效目录，`cmd.exe`（8192）与 `ntdll.dll`（~32600）
    // 面对的是系统与用户实际展开拼接后的完整 `PATH` 字符串长度。
    let effective_path_len = utf16_len(&stages.merged_path);

    // 3. 检查 System32 四项基本目录是否齐全。
    let sys_root = get_str_ci(sys_expanded, "SystemRoot").unwrap_or(r"C:\Windows");
    let effective_sys_norms: BTreeSet<String> = entries
        .iter()
        .filter(|e| e.scope == Scope::System && matches!(e.status, EntryStatus::Ok))
        .map(|e| normalize_win_path(&e.expanded))
        .collect();
    let mut missing_system_dirs = Vec::new();
    let mut essential_norms = BTreeSet::new();
    for &essential in ESSENTIAL_SYSTEM_DIRS {
        let want_expanded = expand_percent(essential, &|name| {
            if name.eq_ignore_ascii_case("SystemRoot") {
                Some(sys_root.to_owned())
            } else {
                get_str_ci(sys_expanded, name).map(str::to_owned)
            }
        })
        .0;
        let want_norm = normalize_win_path(&want_expanded);
        if !effective_sys_norms.contains(&want_norm) {
            missing_system_dirs.push(essential.to_owned());
        }
        essential_norms.insert(want_norm);
    }

    // 4. 汇总诊断问题。
    let mut issues = Vec::new();

    for (scope, reg_val, env_table) in [(Scope::System, sys_path, sys_expanded), (Scope::User, usr_path, user_expanded)]
    {
        if let Some(v) = reg_val
            && !v.kind.expands_vars()
        {
            let vars = extract_percent_vars(&v.text);
            let has_expandable = vars.iter().any(|name| {
                get_str_ci(env_table, name).is_some()
                    || (scope == Scope::User && !is_hklm_delayed_var(name, sys_expanded, user_expanded))
            });
            // `HKLM` 里若只有 `%USERPROFILE%` 这类延迟变量，即使改类型也不会展开；只要含可展开引用（或非纯延迟变量）即报 `PathRegSz`。
            let only_hklm_delayed = scope == Scope::System
                && !vars.is_empty()
                && vars.iter().all(|name| is_hklm_delayed_var(name, sys_expanded, user_expanded));
            if !vars.is_empty() && (has_expandable || !only_hklm_delayed) {
                let mut detail = vec![
                    "多半是某个程序用 .NET SetEnvironmentVariable、setx 或安装脚本写坏的，应改为 REG_EXPAND_SZ".into(),
                ];
                let delayed_in_sys: Vec<&str> = if scope == Scope::System {
                    vars.iter()
                        .map(String::as_str)
                        .filter(|n| is_hklm_delayed_var(n, sys_expanded, user_expanded))
                        .collect()
                } else {
                    Vec::new()
                };
                if !delayed_in_sys.is_empty() {
                    detail.push(format!(
                        "注意：其中 %{}% 在系统键展开时尚未注入，就算改为 REG_EXPAND_SZ 在 HKLM 中也不会展开",
                        delayed_in_sys.join("%、%")
                    ));
                }
                issues.push(VarIssue {
                    code: VarCode::PathRegSz,
                    scope: Some(scope),
                    title: format!("{} Path 的注册表类型是 REG_SZ，里面的 %变量% 不会展开", scope.label()),
                    detail,
                });
            }
        }
    }

    if !missing_system_dirs.is_empty() {
        issues.push(VarIssue {
            code: VarCode::PathMissingSystem32,
            scope: Some(Scope::System),
            title: "系统 Path 缺少 System32 等基本目录，ping、where、cmd 等系统命令都会找不到".into(),
            detail: missing_system_dirs.clone(),
        });
    }

    for (scope, len, reg_val) in [(Scope::System, system_path_len, sys_path), (Scope::User, user_path_len, usr_path)] {
        if (SETX_LIMIT - 1..=SETX_LIMIT).contains(&len) {
            let last_entry = entries.iter().rev().find(|e| e.scope == scope);
            let tail_confirmed_intact = reg_val.is_some_and(|v| v.kind.expands_vars())
                && last_entry.is_some_and(|e| {
                    !e.quoted
                        && matches!(e.status, EntryStatus::Ok)
                        && norm_dirs.get(&normalize_win_path(&e.expanded)).is_some_and(|d| d.exists)
                });
            if !tail_confirmed_intact {
                let mut detail =
                    vec!["setx.exe 最多写 1024 个字符，超出部分会被硬截断砍掉，并把类型覆写成 REG_SZ".into()];
                if let Some(last) = last_entry
                    && matches!(last.status, EntryStatus::Missing)
                {
                    detail.push(format!("末尾条目“{}”在磁盘上不存在，像是被半路截断的残缺路径", last.raw));
                }
                issues.push(VarIssue {
                    code: VarCode::PathTruncatedSetx,
                    scope: Some(scope),
                    title: format!("{} Path 长度恰好是 {len} 个字符，疑似被 setx 在 1024 上限处截断", scope.label()),
                    detail,
                });
            }
        } else if len > MAX_ENV_VAR_LIMIT {
            issues.push(VarIssue {
                code: VarCode::PathTooLong,
                scope: Some(scope),
                title: format!("{} Path 长度达 {len} 个字符，已超出 Windows 单变量 32767 硬上限", scope.label()),
                detail: vec![
                    "超出 UNICODE_STRING 32767 WCHAR 上限后 SearchPathW 报错误码 206，任何 Win32 子进程都会在启动阶段触发 ntdll.dll 0xC0000017 崩溃"
                        .into(),
                ],
            });
        } else if len > LEGACY_PATH_LIMIT {
            issues.push(VarIssue {
                code: VarCode::PathTooLong,
                scope: Some(scope),
                title: format!(
                    "{} Path 长度达 {len} 个字符，超过 2047 上限（sysdm.cpl 图形界面无法编辑）",
                    scope.label()
                ),
                detail: vec![
                    "系统“环境变量”对话框（sysdm.cpl）会报“此环境变量太大”拒绝保存，老旧 NSIS 安装包更新 PATH 时也有覆写清空风险；清理重复和失效项可缩短长度"
                        .into(),
                ],
            });
        } else if len > SETX_LIMIT {
            issues.push(VarIssue {
                code: VarCode::PathTooLong,
                scope: Some(scope),
                title: format!("{} Path 长度为 {len} 个字符（超过 setx 的 1024 字符上限）", scope.label()),
                detail: vec!["切勿对其运行 setx，否则超出的条目会被硬截断到 1024 字符并被改成 REG_SZ".into()],
            });
        }
    }

    if effective_path_len > LOADER_PATH_LIMIT {
        issues.push(VarIssue {
            code: VarCode::PathTooLong,
            scope: None,
            title: format!(
                "系统与用户合并展开后的 PATH 达 {effective_path_len} 个字符（> 32600），所有 Win32 子进程启动都会触发 ntdll.dll 0xC0000017 猝死"
            ),
            detail: vec![
                "ntdll.dll 启动进程时会把 exe 目录与系统目录拼在 PATH 前写入上限 32767 WCHAR 的 UNICODE_STRING，超过约 32600 字符后 powershell.exe、cmd.exe、where.exe 等任何子进程都会在进入 main() 前直接以 0xC0000017 (STATUS_NO_MEMORY) 崩溃"
                    .into(),
            ],
        });
    } else if effective_path_len > CMD_PATH_LIMIT {
        issues.push(VarIssue {
            code: VarCode::PathTooLong,
            scope: None,
            title: format!(
                "合并展开后的 PATH 达 {effective_path_len} 个字符（>= 8192），cmd.exe 会将整条 PATH 置空归零"
            ),
            detail: vec![
                "PATH 满 8192 字符时 cmd.exe 会直接把内部 PATH 清空（只剩 PATH=），连排第 1 位的 System32 基础命令以及所有 .bat/.cmd 脚本全部失效"
                    .into(),
            ],
        });
    } else if effective_path_len > LEGACY_PATH_LIMIT
        && system_path_len <= LEGACY_PATH_LIMIT
        && user_path_len <= LEGACY_PATH_LIMIT
    {
        issues.push(VarIssue {
            code: VarCode::PathTooLong,
            scope: None,
            title: format!(
                "系统与用户合并展开后的 PATH 达 {effective_path_len} 个字符，超过 2047 字符上限（sysdm.cpl 单项上限）"
            ),
            detail: vec!["部分旧式 NSIS 安装器读取合并 PATH 超过 2047 字符时有截断或覆写风险".into()],
        });
    }

    let messy: Vec<String> = entries
        .iter()
        .filter_map(|e| match &e.status {
            EntryStatus::Unexpanded { vars, wrong_reg_type: false } => {
                let delayed_in_hklm = e.scope == Scope::System
                    && vars.iter().any(|v| is_hklm_delayed_var(v, sys_expanded, user_expanded));
                if delayed_in_hklm {
                    Some(format!(
                        "[系统] {}（CreateEnvironmentBlock 加载系统键时 %{}% 尚未注入，字面残留不会展开；系统键应写字面路径，用户目录应移到用户 Path）",
                        e.raw,
                        vars.join("%、%")
                    ))
                } else {
                    Some(format!("[{}] {}（变量 %{}% 未定义，字面残留未展开）", e.scope.label(), e.raw, vars.join("%、%")))
                }
            }
            EntryStatus::Missing => Some(format!("[{}] {}（目录已不存在）", e.scope.label(), e.raw)),
            EntryStatus::Duplicate { first_scope, first_index } => {
                if e.scope == Scope::User && strip_outer_quotes(e.raw.trim()).trim().eq_ignore_ascii_case("%PATH%") {
                    Some("[用户] %PATH%（自引用导致把系统 Path 整条重复拼了一遍）".into())
                } else {
                    Some(format!(
                        "[{}] {}（与{}第 {} 项重复）",
                        e.scope.label(),
                        e.raw,
                        first_scope.label(),
                        first_index + 1
                    ))
                }
            }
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
            title: format!("PATH 中有 {} 处失效、重复、未展开、带引号或相对路径条目", messy.len()),
            detail: messy,
        });
    }

    // WindowsApps 占位抢先或占据 python / python3。
    let mut apps_shadows: Vec<String> = entries
        .iter()
        .flat_map(|e| {
            e.shadowed
                .iter()
                .filter(|s| s.by_windows_apps)
                .map(move |s| format!("{}（位于 {}）被 WindowsApps 占位程序抢先", s.command, e.expanded))
        })
        .collect();
    if !apps_shadows.is_empty() {
        apps_shadows
            .push("注意：不能从 PATH 删除 WindowsApps 目录（winget、wt 也在里面），应把真程序或垫片排到它前面".into());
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
    } else if first_cmd.get("python3").is_some_and(|(.., by_apps, _)| *by_apps) {
        issues.push(VarIssue {
            code: VarCode::WindowsAppsStub,
            scope: Some(Scope::User),
            title: "当前 PATH 里的 python3 会落到 WindowsApps 应用商店占位程序（Windows 官方 Python 不带 python3.exe）"
                .into(),
            detail: vec![
                "不能删掉 WindowsApps 目录（winget 也在里面），在 Windows 上应使用 python 命令或让垫片接管".into(),
            ],
        });
    }

    // 先检查 JAVA_HOME 与 GOROOT 的自身健康状态，以便在 Oracle javapath / JAVA_HOME 一致性核对时复用。
    let mut healthy_java_home: Option<(String, String)> = None;
    let mut home_issues: Vec<VarIssue> = Vec::new();
    for (var_name, code) in [("JAVA_HOME", VarCode::JavaHomeDead), ("GOROOT", VarCode::GorootDead)] {
        let found = get_reg_ci(&input.user, var_name)
            .map(|(_, v)| (Scope::User, v, user_expanded))
            .or_else(|| get_reg_ci(&input.system, var_name).map(|(_, v)| (Scope::System, v, sys_expanded)));
        let Some((scope, raw, table)) = found else { continue };
        let raw_trimmed = raw.text.trim();
        if raw_trimmed.is_empty() {
            continue;
        }
        let expanded = get_str_ci(table, var_name).unwrap_or(&raw.text).trim();
        let has_quotes = raw_trimmed.contains('"') || expanded.contains('"');
        let (unquoted_raw, _) = unquote_segment(expanded);
        let unquoted = unquoted_raw.trim();
        let norm = normalize_win_path(unquoted);
        let wrong_type = !raw.kind.expands_vars() && contains_percent_var(&raw.text);
        let unexpanded_vars = if raw.kind.expands_vars() { extract_percent_vars(expanded) } else { Vec::new() };
        let has_semicolon = unquoted.contains(';');
        let not_abs = !has_semicolon && unexpanded_vars.is_empty() && !wrong_type && !is_win_absolute(unquoted);
        let is_unc = is_unc_network_path(unquoted);
        let dead = !wrong_type
            && unexpanded_vars.is_empty()
            && !not_abs
            && !is_unc
            && norm_dirs.get(&norm).is_some_and(|d| !d.exists && !d.unreachable_drive);
        let points_to_bin = !wrong_type
            && unexpanded_vars.is_empty()
            && !not_abs
            && !dead
            && (norm.ends_with(r"\bin") || norm == "bin");

        if wrong_type {
            home_issues.push(VarIssue {
                code,
                scope: Some(scope),
                title: format!("{var_name} 类型是 REG_SZ，里面的 {} 没有展开", raw.text),
                detail: Vec::new(),
            });
        } else if !unexpanded_vars.is_empty() {
            home_issues.push(VarIssue {
                code,
                scope: Some(scope),
                title: format!("{var_name} 含有未展开的变量引用（{expanded}）"),
                detail: vec![format!("未展开变量：%{}%", unexpanded_vars.join("%、%"))],
            });
        } else if has_quotes {
            let detail = if var_name == "JAVA_HOME" {
                vec![
                    "带双引号（尤其路径含空格时）会导致 mvn.cmd、gradlew.bat 在 cmd.exe 中引号破裂语法报错，应去掉引号"
                        .into(),
                ]
            } else {
                vec!["GOROOT 带双引号会导致 go version 与 go env 直接以退出码 2 失败，应去掉引号或清除 GOROOT".into()]
            };
            home_issues.push(VarIssue {
                code,
                scope: Some(scope),
                title: format!("{var_name} 带有双引号（{expanded}）"),
                detail,
            });
        } else if has_semicolon {
            home_issues.push(VarIssue {
                code,
                scope: Some(scope),
                title: format!("{var_name} 填写了多个分号分隔路径（{unquoted}），只能指向单个安装根目录"),
                detail: Vec::new(),
            });
        } else if not_abs {
            home_issues.push(VarIssue {
                code,
                scope: Some(scope),
                title: format!("{var_name} 不是有效的绝对路径（{unquoted}）"),
                detail: Vec::new(),
            });
        } else if dead {
            let detail = if var_name == "GOROOT" {
                vec!["GOROOT 指向不存在目录会导致 go version 与 go env 直接以退出码 2 失败；Go 自带编译期路径，清除 GOROOT 即可恢复".into()]
            } else {
                vec!["JAVA_HOME 目录不存在会导致 mvn.cmd、gradlew.bat 直接以退出码 1 失败".into()]
            };
            home_issues.push(VarIssue {
                code,
                scope: Some(scope),
                title: format!("{var_name} 指向不存在的目录 {unquoted}"),
                detail,
            });
        } else if points_to_bin {
            let detail = if var_name == "JAVA_HOME" {
                vec!["Maven 与 Gradle 会拼接 %JAVA_HOME%\\bin\\java.exe，指到 bin 会变成 bin\\bin 并以退出码 1 报错；应去掉末尾 \\bin".into()]
            } else {
                vec!["GOROOT 误指 bin 子目录会导致 go build 以退出码 1 报 package fmt is not in std；应指向 Go 根目录或直接清除 GOROOT".into()]
            };
            home_issues.push(VarIssue {
                code,
                scope: Some(scope),
                title: format!("{var_name} 误指到了 bin 子目录（{unquoted}），应指向它的上一级根目录"),
                detail,
            });
        } else if var_name == "JAVA_HOME" {
            healthy_java_home = Some((unquoted.to_owned(), format!(r"{norm}\bin")));
        }
    }

    // Oracle javapath 抢先或 PATH 中的 java 与 JAVA_HOME 目录不一致。
    let mut oracle_shadows: Vec<String> = entries
        .iter()
        .flat_map(|e| {
            e.shadowed
                .iter()
                .filter(|s| s.by_oracle_javapath)
                .map(move |s| format!("{}（位于 {}）被 {} 抢先", s.command, e.expanded, s.by_dir))
        })
        .collect();
    let active_java = first_cmd.get("java");
    let oracle_entry_scope = entries
        .iter()
        .find(|e| matches!(e.status, EntryStatus::Ok) && is_oracle_javapath_norm(&normalize_win_path(&e.expanded)))
        .map(|e| e.scope);
    if !oracle_shadows.is_empty() || active_java.is_some_and(|(.., by_oracle)| *by_oracle) {
        if let Some((jh_display, jh_bin_norm)) = &healthy_java_home
            && let Some((_, _, java_dir, ..)) = active_java
            && normalize_win_path(java_dir) != *jh_bin_norm
        {
            oracle_shadows.push(format!(
                "当前 PATH 中的 java 来自 {java_dir}，与 JAVA_HOME（{jh_display}）不一致，运行与 Maven/Gradle 编译会用到不同 JDK"
            ));
        }
        let scope = active_java
            .filter(|(.., by_oracle)| *by_oracle)
            .map(|(s, ..)| *s)
            .or(oracle_entry_scope)
            .unwrap_or(Scope::System);
        issues.push(VarIssue {
            code: VarCode::OracleJavapath,
            scope: Some(scope),
            title: "Oracle 安装程序的 javapath 排在前面接管了 java，容易与 JAVA_HOME 不一致".into(),
            detail: oracle_shadows,
        });
    } else if let (Some((jh_display, jh_bin_norm)), Some((by_scope, _, java_dir, _, _))) =
        (&healthy_java_home, active_java)
        && normalize_win_path(java_dir) != *jh_bin_norm
    {
        issues.push(VarIssue {
            code: VarCode::OracleJavapath,
            scope: Some(*by_scope),
            title: format!("PATH 中生效的 java（{java_dir}）与 JAVA_HOME（{jh_display}）目录不一致"),
            detail: vec![
                "java.exe 完全不看 JAVA_HOME，而 Maven、Gradle 只看 JAVA_HOME，两边指向不同目录会导致命令行与构建版本分裂"
                    .into(),
            ],
        });
    }

    // PATHEXT 校验（Windows 中用户 PATHEXT 直接覆盖系统 PATHEXT，绝不拼接；按展开后实际生效的那份检查）。
    let pathext_src = get_reg_ci(&input.user, "PATHEXT")
        .map(|(_, v)| (Scope::User, v, user_expanded))
        .or_else(|| get_reg_ci(&input.system, "PATHEXT").map(|(_, v)| (Scope::System, v, sys_expanded)));
    let mut repaired_pathext = None;
    if let Some((scope, val, table)) = pathext_src {
        let effective_text = get_str_ci(table, "PATHEXT").unwrap_or(&val.text);
        let exts: Vec<String> =
            effective_text.split(';').map(|s| s.trim().to_ascii_uppercase()).filter(|s| !s.is_empty()).collect();
        let missing_exts: Vec<&str> =
            REQUIRED_PATHEXT.iter().copied().filter(|req| !exts.iter().any(|e| e == req)).collect();
        let has_dotless = exts.iter().any(|e| !e.starts_with('.'));
        if !missing_exts.is_empty() || has_dotless {
            let mut detail =
                vec![format!("当前值：{}", if effective_text.trim().is_empty() { "（空）" } else { effective_text })];
            if scope == Scope::User && get_reg_ci(&input.system, "PATHEXT").is_some() {
                detail
                    .push("Windows 中用户级 PATHEXT 会直接覆盖（而非拼接）系统 PATHEXT，抹掉了系统原有的扩展名".into());
            }
            if effective_text.trim().is_empty() {
                detail.push("PATHEXT 为空时 PowerShell 与 where.exe 无回退机制，所有不带后缀的命令都会找不到".into());
            }
            let title = if !missing_exts.is_empty() {
                format!("{} PATHEXT 缺少 {}，会导致命令无法直接运行", scope.label(), missing_exts.join("、"))
            } else {
                format!("{} PATHEXT 中存在漏写前导点号的扩展名，会导致对应后缀无法匹配", scope.label())
            };
            issues.push(VarIssue { code: VarCode::PathextBroken, scope: Some(scope), title, detail });

            let mut merged: Vec<String> = REQUIRED_PATHEXT.iter().map(|s| (*s).to_owned()).collect();
            for ext in effective_text.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                if ext.contains('%') {
                    continue;
                }
                let normalized_ext = if ext.starts_with('.') {
                    ext.to_ascii_uppercase()
                } else {
                    format!(".{}", ext.to_ascii_uppercase())
                };
                if normalized_ext.len() > 1 && !merged.iter().any(|m| m.eq_ignore_ascii_case(&normalized_ext)) {
                    merged.push(normalized_ext);
                }
            }
            for def in DEFAULT_PATHEXT.split(';') {
                if !merged.iter().any(|m| m.eq_ignore_ascii_case(def)) {
                    merged.push(def.to_owned());
                }
            }
            let repaired_kind = match val.kind {
                RegType::Sz | RegType::ExpandSz => val.kind,
                RegType::Other(_) => RegType::Sz,
            };
            repaired_pathext = Some((scope, RegValue { kind: repaired_kind, text: merged.join(";"), raw_bytes: None }));
        }
    }

    // 汇入 JAVA_HOME 与 GOROOT 诊断。
    issues.extend(home_issues);

    // PYTHONHOME 与 NODE_OPTIONS：按“用户覆盖系统”取实际生效的非空定义。
    if let Some((scope, val)) = get_reg_ci(&input.user, "PYTHONHOME")
        .map(|(_, v)| (Scope::User, v))
        .or_else(|| get_reg_ci(&input.system, "PYTHONHOME").map(|(_, v)| (Scope::System, v)))
        .filter(|(_, v)| !v.text.trim().is_empty())
    {
        issues.push(VarIssue {
            code: VarCode::PythonHomeSet,
            scope: Some(scope),
            title: format!("{}环境变量设置了 PYTHONHOME={}", scope.label(), val.text),
            detail: vec![
                "除了它指向的那一份，其他版本的 Python 运行代码都会以退出码 1 报 init_fs_encoding / No module named 'encodings' 致命错误（python -V 不加载标准库不会暴露），应清除全局 PYTHONHOME"
                    .into(),
            ],
        });
    }

    if let Some((scope, val)) = get_reg_ci(&input.user, "NODE_OPTIONS")
        .map(|(_, v)| (Scope::User, v))
        .or_else(|| get_reg_ci(&input.system, "NODE_OPTIONS").map(|(_, v)| (Scope::System, v)))
        .filter(|(_, v)| !v.text.trim().is_empty())
    {
        let text = val.text.trim();
        let mut detail = Vec::new();
        if has_unclosed_double_quote(text) {
            detail.push("包含未闭合的双引号，所有 node、npm、npx 进程一启动就会直接以退出码 9 失败".into());
        }
        if let Some(bad_flag) = find_disallowed_node_option(text) {
            detail
                .push(format!("包含 NODE_OPTIONS 禁入参数 {bad_flag}，所有 node、npm、npx 一运行就会以退出码 9 退出"));
        }
        if text.contains("openssl-legacy-provider") {
            detail.push(
                "openssl-legacy-provider 在不支持的版本上会让 node 以退出码 9 退出，在支持的版本上会降低全局加密强度"
                    .into(),
            );
        }
        if text.contains("--require")
            || text.contains("-r ")
            || text.starts_with("-r")
            || text.contains("--import")
            || text.contains("--loader")
            || text.contains("--experimental-loader")
        {
            detail.push(
                "全局预加载模块一旦移动、删除或跨项目找不到依赖，所有 node 与 npm 进程都会以退出码 9 崩溃".into(),
            );
        }
        if text.contains("--inspect") {
            detail.push("全局开启调试器会让并发 node/npm 子进程争抢调试端口报错，并暴露本地调试接口".into());
        }
        if detail.is_empty() {
            detail.push(
                "全局注册表中的 NODE_OPTIONS 会注入本机所有 Node 版本与工具进程，遇到版本不兼容开关会让 node、npm、npx 直接以退出码 9 失败；建议仅在单个项目或终端按需设置"
                    .into(),
            );
        }
        issues.push(VarIssue {
            code: VarCode::NodeOptionsSet,
            scope: Some(scope),
            title: format!("{}环境变量全局设置了 NODE_OPTIONS={text}", scope.label()),
            detail,
        });
    }

    let mut clear_autoruns = Vec::new();
    for ar in &input.autoruns {
        if ar.target_exists == Some(false) && !ar.raw.text.trim().is_empty() {
            if !clear_autoruns.contains(&ar.scope) {
                clear_autoruns.push(ar.scope);
            }
            issues.push(VarIssue {
                code: VarCode::CmdAutorunBroken,
                scope: Some(ar.scope),
                title: format!(
                    "{} cmd AutoRun 指向的文件已不存在，每次打开 cmd 或跑 npm 脚本都会报错",
                    ar.scope.label()
                ),
                detail: vec![
                    ar.raw.text.clone(),
                    "非交互 cmd /c 也会触发 AutoRun 报“系统找不到指定的路径”，应清理该残留钩子".into(),
                ],
            });
        }
    }

    // 5. 生成保守的修复后新值提案：
    //    - 类型统一升级为 REG_EXPAND_SZ；
    //    - 系统 PATH 缺的基本目录补回最前（保持 System32 排第 1）；
    //    - 去包裹引号、去空项、去用户 PATH 自引用的 `%PATH%`、去确认已删除的本地目录（Missing）、去重复（只留首次出现）；
    //    - 看不懂的变量（Unexpanded）、相对路径、断开的网络盘与 UNC 路径（Unreachable）、WindowsApps、System32 基本目录一律绝不删除！
    let repaired = build_repaired_paths(
        input,
        sys_expanded,
        user_expanded,
        &norm_dirs,
        &essential_norms,
        repaired_pathext,
        clear_autoruns,
    );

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
    essential_norms: &BTreeSet<String>,
    pathext: Option<(Scope, RegValue)>,
    clear_autoruns: Vec<Scope>,
) -> RepairedEnv {
    let sys_path = get_reg_ci(&input.system, "Path").map(|(_, v)| v);
    let usr_path = get_reg_ci(&input.user, "Path").map(|(_, v)| v);
    let sys_root = get_str_ci(sys_expanded, "SystemRoot").unwrap_or(r"C:\Windows");
    let sys32_norm = normalize_win_path(&format!(r"{sys_root}\system32"));

    let mut kept_norms: BTreeSet<String> = BTreeSet::new();

    let clean_items = |items: Vec<&str>,
                       scope: Scope,
                       table: &BTreeMap<String, String>,
                       kept_norms: &mut BTreeSet<String>|
     -> Vec<String> {
        let mut out = Vec::new();
        for item in items {
            let trimmed = item.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (unquoted_raw, _) = unquote_segment(trimmed);
            let unquoted = unquoted_raw.trim();
            if unquoted.is_empty() {
                continue;
            }
            // 用户 Path 会由系统自动拼在系统 Path 后面，剔除误写的 `%PATH%` 自引用即可消除整条重复。
            if scope == Scope::User && unquoted.eq_ignore_ascii_case("%PATH%") {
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
                // 含未知/延迟变量或相对路径：看不懂的不擅自删，只去掉外层多余双引号。
                out.push(unquoted.to_owned());
                continue;
            }
            let norm = normalize_win_path(&expanded);
            let is_unc = is_unc_network_path(&expanded);
            let is_protected = is_unc || is_windows_apps_norm(&norm) || essential_norms.contains(&norm);
            if !is_protected
                && let Some(info) = norm_dirs.get(&norm).copied()
                && !info.exists
                && !info.unreachable_drive
                && !info.is_windows_apps
            {
                continue;
            }
            if kept_norms.insert(norm) {
                out.push(unquoted.to_owned());
            }
        }
        out
    };

    // 判断升级为 ExpandSz 后系统 PATH 已经涵盖哪些基本目录（即使某项基本目录在 dirs 中被标了 exists=false 也不重复插入）。
    let existing_sys_text = sys_path.map_or("", |v| v.text.as_str());
    let mut probe_sys_norms = BTreeSet::new();
    let mut first_sys_norm: Option<String> = None;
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
            first_sys_norm.get_or_insert_with(|| norm.clone());
            if essential_norms.contains(&norm) || norm_dirs.get(&norm).is_none_or(|d| d.exists || d.unreachable_drive) {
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
            sys_prepend.push(essential);
        }
    }

    let repaired_sys = if sys_path.is_some() || !sys_prepend.is_empty() {
        let raw_parts: Vec<&str> = existing_sys_text.split(';').collect();
        // 若原系统 PATH 首项已经是 System32，把缺失的其余基本目录补在首项之后，避免把 `%SystemRoot%` 排到 `system32` 前面。
        let ordered: Vec<&str> = if !sys_prepend.is_empty()
            && first_sys_norm.as_deref() == Some(sys32_norm.as_str())
            && !raw_parts.is_empty()
        {
            let mut v = Vec::with_capacity(raw_parts.len() + sys_prepend.len());
            let mut inserted = false;
            for part in raw_parts {
                v.push(part);
                if !inserted && !strip_outer_quotes(part.trim()).trim().is_empty() {
                    v.extend(sys_prepend.iter().copied());
                    inserted = true;
                }
            }
            v
        } else {
            sys_prepend.into_iter().chain(raw_parts).collect()
        };
        let list = clean_items(ordered, Scope::System, sys_expanded, &mut kept_norms);
        let new_val = RegValue::expand_sz(list.join(";"));
        let changed = sys_path.is_none_or(|old| old.kind != new_val.kind || old.text != new_val.text);
        changed.then_some(new_val)
    } else {
        None
    };

    let repaired_usr = usr_path.and_then(|u| {
        let list = clean_items(u.text.split(';').collect(), Scope::User, user_expanded, &mut kept_norms);
        let new_val = RegValue::expand_sz(list.join(";"));
        (u.kind != new_val.kind || u.text != new_val.text).then_some(new_val)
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

    fn dead_dir() -> DirInfo {
        DirInfo { exists: false, ..DirInfo::default() }
    }

    fn system32_dirs() -> BTreeMap<String, DirInfo> {
        BTreeMap::from([
            (r"C:\Windows\system32".into(), ok_dir(&["cmd", "ping", "where"])),
            (r"C:\Windows".into(), ok_dir(&["explorer"])),
            (r"C:\Windows\System32\Wbem".into(), ok_dir(&[])),
            (r"C:\Windows\System32\WindowsPowerShell\v1.0".into(), ok_dir(&["powershell"])),
        ])
    }

    fn healthy_system_path() -> RegValue {
        RegValue::expand_sz(
            r"%SystemRoot%\system32;%SystemRoot%;%SystemRoot%\System32\Wbem;%SYSTEMROOT%\System32\WindowsPowerShell\v1.0\",
        )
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
        dirs.insert(r"C:\Old\Deleted\bin".into(), dead_dir());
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
        dirs.insert(r"C:\Dead\Jdk".into(), dead_dir());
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

    #[test]
    fn path_key_case_insensitive_lookup_and_preserves_original_key_casing_on_repair() {
        let mut dirs = system32_dirs();
        dirs.insert(r"C:\Gone\Bin".into(), dead_dir());
        dirs.insert(r"C:\Tools\Bin".into(), ok_dir(&["rg"]));

        let mut input = EnvInput {
            system: BTreeMap::from([(
                "PATH".into(),
                RegValue::sz(
                    r"%SystemRoot%\system32;%SystemRoot%;%SystemRoot%\System32\Wbem;%SYSTEMROOT%\System32\WindowsPowerShell\v1.0\;C:\Gone\Bin",
                ),
            )]),
            user: BTreeMap::from([
                ("path".into(), RegValue::sz(r#""C:\Tools\Bin";;"#)),
                ("Pathext".into(), RegValue::sz(".PY")),
            ]),
            builtin: builtin(),
            dirs,
            autoruns: Vec::new(),
        };

        assert_eq!(input.path_key_name(Scope::System), "PATH");
        assert_eq!(input.path_key_name(Scope::User), "path");
        assert_eq!(input.var_key_name(Scope::User, "PATHEXT"), "Pathext");

        let report = analyze(&input);
        let writes = report.repaired.writes_for(&input);
        assert_eq!(writes.len(), 3);
        assert_eq!(writes[0].0, Scope::System);
        assert_eq!(writes[0].1, "PATH");
        assert_eq!(writes[1].0, Scope::User);
        assert_eq!(writes[1].1, "path");
        assert_eq!(writes[2].0, Scope::User);
        assert_eq!(writes[2].1, "Pathext");

        report.repaired.apply_to(&mut input.system, &mut input.user);
        assert!(input.system.contains_key("PATH") && !input.system.contains_key("Path"));
        assert!(input.user.contains_key("path") && !input.user.contains_key("Path"));
        assert!(input.user.contains_key("Pathext") && !input.user.contains_key("PATHEXT"));

        // 修复结果再次分析应幂等（零剩余待写回项）。
        let second = analyze(&input);
        assert!(second.repaired.is_empty(), "修复写回后再次分析不应再产生二次修改：{:?}", second.repaired);
    }

    #[test]
    fn hklm_delayed_and_user_vars_stay_unexpanded_with_wrong_reg_type_false_and_emit_reminder() {
        let input = EnvInput {
            system: BTreeMap::from([(
                "Path".into(),
                RegValue::expand_sz(
                    r"%SystemRoot%\system32;%SystemRoot%;%SystemRoot%\System32\Wbem;%SYSTEMROOT%\System32\WindowsPowerShell\v1.0\;%USERPROFILE%\bin;%APPDATA%\npm;%LOCALAPPDATA%\Programs\Python;%ProgramFiles%\nodejs;%ProgramFiles(x86)%\Git\cmd",
                ),
            )]),
            user: BTreeMap::new(),
            builtin: builtin(),
            dirs: system32_dirs(),
            autoruns: Vec::new(),
        };

        let report = analyze(&input);
        // 键本身已经是 REG_EXPAND_SZ，绝不能误报 PathRegSz。
        assert!(!report.issues.iter().any(|i| i.code == VarCode::PathRegSz));

        for (raw, expected_var) in [
            (r"%USERPROFILE%\bin", "USERPROFILE"),
            (r"%APPDATA%\npm", "APPDATA"),
            (r"%LOCALAPPDATA%\Programs\Python", "LOCALAPPDATA"),
            (r"%ProgramFiles%\nodejs", "ProgramFiles"),
            (r"%ProgramFiles(x86)%\Git\cmd", "ProgramFiles(x86)"),
        ] {
            let entry = report.entries.iter().find(|e| e.raw == raw).expect("应找到对应条目");
            assert_eq!(
                entry.status,
                EntryStatus::Unexpanded { vars: vec![expected_var.into()], wrong_reg_type: false },
                "{raw} 在 HKLM 中必须标为 Unexpanded 且 wrong_reg_type=false"
            );
        }

        // 诊断中必须给出明确提醒，且修复方案绝不擅自删除这些条目。
        let messy = report.issues.iter().find(|i| i.code == VarCode::PathMessyEntries).expect("应提醒 HKLM 延迟变量");
        assert!(messy.detail.iter().any(|d| d.contains("尚未注入") && d.contains("ProgramFiles")));
        assert!(messy.detail.iter().any(|d| d.contains("尚未注入") && d.contains("USERPROFILE")));
        assert!(report.repaired.system_path.is_none());
    }

    #[test]
    fn hklm_reg_sz_distinguishes_expandable_system_vars_from_delayed_user_vars() {
        let mut dirs = system32_dirs();
        dirs.insert(r"C:\Java\jdk-21\bin".into(), ok_dir(&["java"]));
        let input = EnvInput {
            system: BTreeMap::from([
                ("JAVA_HOME".into(), RegValue::sz(r"C:\Java\jdk-21")),
                (
                    "Path".into(),
                    RegValue::sz(r"%SystemRoot%\system32;%JAVA_HOME%\bin;%USERPROFILE%\tools;%ProgramFiles%\nodejs"),
                ),
            ]),
            user: BTreeMap::new(),
            builtin: builtin(),
            dirs,
            autoruns: Vec::new(),
        };

        let report = analyze(&input);
        let reg_sz_issue = report.issues.iter().find(|i| i.code == VarCode::PathRegSz).expect("应报 PathRegSz");
        assert!(reg_sz_issue.detail.iter().any(|d| d.contains("就算改为 REG_EXPAND_SZ 在 HKLM 中也不会展开")));

        let e_sys = &report.entries[0];
        let e_java = &report.entries[1];
        let e_user = &report.entries[2];
        let e_pf = &report.entries[3];
        assert!(matches!(e_sys.status, EntryStatus::Unexpanded { wrong_reg_type: true, .. }));
        assert!(matches!(e_java.status, EntryStatus::Unexpanded { wrong_reg_type: true, .. }));
        assert!(matches!(e_user.status, EntryStatus::Unexpanded { wrong_reg_type: false, .. }));
        assert!(matches!(e_pf.status, EntryStatus::Unexpanded { wrong_reg_type: false, .. }));
    }

    #[test]
    fn hkcu_expands_user_appdata_and_program_files_vars_correctly() {
        let mut dirs = system32_dirs();
        dirs.insert(r"C:\Users\Alice 张\bin".into(), ok_dir(&[]));
        dirs.insert(r"C:\Users\Alice 张\AppData\Roaming\npm".into(), ok_dir(&["pnpm"]));
        dirs.insert(r"C:\Users\Alice 张\AppData\Local\Programs\Python\Python312".into(), ok_dir(&["python"]));
        dirs.insert(r"C:\Program Files\Git\cmd".into(), ok_dir(&["git"]));

        let input = EnvInput {
            system: BTreeMap::from([("Path".into(), healthy_system_path())]),
            user: BTreeMap::from([(
                "Path".into(),
                RegValue::expand_sz(
                    r"%USERPROFILE%\bin;%APPDATA%\npm;%LOCALAPPDATA%\Programs\Python\Python312;%ProgramFiles%\Git\cmd",
                ),
            )]),
            builtin: builtin(),
            dirs,
            autoruns: Vec::new(),
        };

        let report = analyze(&input);
        assert!(report.issues.is_empty(), "HKCU 正常展开所有用户与外壳目录变量：{:?}", report.issues);
        assert!(report.entries.iter().all(|e| e.status == EntryStatus::Ok));
        assert!(report.effective_dirs.contains(&r"C:\Users\Alice 张\AppData\Roaming\npm".to_owned()));
        assert!(report.effective_dirs.contains(&r"C:\Program Files\Git\cmd".to_owned()));
    }

    #[test]
    fn hkcu_path_self_reference_duplicates_system_path_without_infinite_loop_and_repairs_cleanly() {
        let mut dirs = system32_dirs();
        dirs.insert(r"C:\Users\Alice 张\.cargo\bin".into(), ok_dir(&["cargo", "rustc"]));

        let input = EnvInput {
            system: BTreeMap::from([("Path".into(), healthy_system_path())]),
            user: BTreeMap::from([("Path".into(), RegValue::expand_sz(r"%PATH%;%USERPROFILE%\.cargo\bin"))]),
            builtin: builtin(),
            dirs,
            autoruns: Vec::new(),
        };

        let report = analyze(&input);
        let self_ref = report.entries.iter().find(|e| e.scope == Scope::User && e.index == 0).unwrap();
        assert_eq!(self_ref.raw, "%PATH%");
        assert_eq!(self_ref.status, EntryStatus::Duplicate { first_scope: Scope::System, first_index: 0 });
        assert!(self_ref.expanded.contains(r"C:\Windows\system32"));

        // 合成的进程 PATH 确实把系统 PATH 拼了两遍，因此 effective_path_len 大于单遍长度。
        let env = synthesize_env(&input);
        let actual_path = env.get("Path").unwrap();
        assert_eq!(actual_path.matches(r"C:\Windows\system32").count(), 2);
        assert_eq!(report.effective_path_len, actual_path.encode_utf16().count());

        let messy = report.issues.iter().find(|i| i.code == VarCode::PathMessyEntries).unwrap();
        assert!(messy.detail.iter().any(|d| d.contains("%PATH%") && d.contains("自引用")));

        // 修复计划把 `%PATH%` 剔除，只保留用户新增的 `%USERPROFILE%\.cargo\bin`。
        let fixed_usr = report.repaired.user_path.unwrap();
        assert_eq!(fixed_usr, RegValue::expand_sz(r"%USERPROFILE%\.cargo\bin"));
    }

    #[test]
    fn hklm_path_self_reference_and_mutual_variable_cycles_never_infinite_loop() {
        let input = EnvInput {
            system: BTreeMap::from([
                ("A_DIR".into(), RegValue::expand_sz(r"%B_DIR%\a")),
                ("B_DIR".into(), RegValue::expand_sz(r"%A_DIR%\b")),
                ("CHAIN_1".into(), RegValue::expand_sz(r"%CHAIN_2%\bin")),
                ("CHAIN_2".into(), RegValue::expand_sz(r"%SystemRoot%\sdk")),
                ("FOO".into(), RegValue::sz("sys")),
                ("Path".into(), RegValue::expand_sz(r"%PATH%;%CHAIN_1%;%SystemRoot%\system32")),
            ]),
            user: BTreeMap::from([
                // 自引用同名的 HKLM 变量 FOO，应只展开一次成 `sys;usr`，绝不能二次展开成 `sys;usr;usr`。
                ("FOO".into(), RegValue::expand_sz("%FOO%;usr")),
                ("X_CYCLE".into(), RegValue::expand_sz("%Y_CYCLE%")),
                ("Y_CYCLE".into(), RegValue::expand_sz("%X_CYCLE%")),
            ]),
            builtin: builtin(),
            dirs: system32_dirs(),
            autoruns: Vec::new(),
        };

        let env = synthesize_env(&input);
        assert_eq!(env.get("FOO").map(String::as_str), Some("sys;usr"));
        assert_eq!(env.get("CHAIN_1").map(String::as_str), Some(r"C:\Windows\sdk\bin"));

        let report = analyze(&input);
        // HKLM 展开时尚无前置 PATH，`%PATH%` 在系统键中保持未展开且不死循环。
        assert_eq!(
            report.entries[0].status,
            EntryStatus::Unexpanded { vars: vec!["PATH".into()], wrong_reg_type: false }
        );
        assert_eq!(report.entries[1].expanded, r"C:\Windows\sdk\bin");
    }

    #[test]
    fn unclosed_single_percent_double_percent_and_malformed_percent_sequences_never_loop_or_panic() {
        let mut dirs = system32_dirs();
        dirs.insert(r"C:\100%\bin".into(), ok_dir(&[]));
        dirs.insert(r"C:\用户%目录\C:\Users\Alice 张\工具%".into(), ok_dir(&[]));

        for raw in ["%", "%%", "%%%", "%SystemRoot", "SystemRoot%", r"C:\foo%bar\baz%qux"] {
            let (exp, unresolved) = expand_percent(raw, &|_| Some(r"C:\Windows".into()));
            assert_eq!(exp, raw);
            assert!(unresolved.is_empty());
            assert!(!contains_percent_var(raw));
        }

        let (exp2, unres2) =
            expand_percent("%%SystemRoot%%", &|n| n.eq_ignore_ascii_case("SystemRoot").then(|| r"C:\Windows".into()));
        assert_eq!(exp2, r"%C:\Windows%");
        assert!(unres2.is_empty());

        let input = EnvInput {
            system: BTreeMap::from([("Path".into(), healthy_system_path())]),
            user: BTreeMap::from([(
                "Path".into(),
                RegValue::expand_sz(r"%;%%;C:\100%\bin;C:\foo%bar;D:\baz%qux;C:\用户%目录\%USERPROFILE%\工具%"),
            )]),
            builtin: builtin(),
            dirs,
            autoruns: Vec::new(),
        };
        let report = analyze(&input);
        assert!(report.entries.iter().any(|e| e.expanded == r"C:\100%\bin" && e.status == EntryStatus::Ok));
    }

    #[test]
    fn pathext_user_overrides_system_without_concatenation_detects_missing_core_exts() {
        let input = EnvInput {
            system: BTreeMap::from([
                ("Path".into(), healthy_system_path()),
                ("PATHEXT".into(), RegValue::sz(DEFAULT_PATHEXT)),
            ]),
            user: BTreeMap::from([
                // 用户误以为 PATHEXT 和 PATH 一样会拼接，只写了 `.PY`，结果抹掉了 `.COM;.EXE;.BAT;.CMD`！
                ("PATHEXT".into(), RegValue::sz(".PY")),
            ]),
            builtin: builtin(),
            dirs: system32_dirs(),
            autoruns: Vec::new(),
        };

        let env = synthesize_env(&input);
        assert_eq!(env.get("PATHEXT").map(String::as_str), Some(".PY"));

        let report = analyze(&input);
        let issue = report.issues.iter().find(|i| i.code == VarCode::PathextBroken).expect("应检出 PathextBroken");
        assert_eq!(issue.scope, Some(Scope::User));
        for req in REQUIRED_PATHEXT {
            assert!(issue.title.contains(req), "标题应列出缺失的 {req}：{}", issue.title);
        }
        assert!(issue.detail.iter().any(|d| d.contains("直接覆盖")));

        let (scope, fixed) = report.repaired.pathext.unwrap();
        assert_eq!(scope, Scope::User);
        assert!(fixed.text.starts_with(".COM;.EXE;.BAT;.CMD;"));
        assert!(fixed.text.contains(";.PY"), "修复后应保留用户自定义的 .PY：{}", fixed.text);
    }

    #[test]
    fn pathext_empty_string_and_dotless_extensions_detected_and_repaired() {
        let empty_input = EnvInput {
            system: BTreeMap::from([
                ("Path".into(), healthy_system_path()),
                ("PATHEXT".into(), RegValue::sz(DEFAULT_PATHEXT)),
            ]),
            user: BTreeMap::from([("PATHEXT".into(), RegValue::sz("   "))]),
            builtin: builtin(),
            dirs: system32_dirs(),
            autoruns: Vec::new(),
        };
        let r_empty = analyze(&empty_input);
        let issue_empty = r_empty.issues.iter().find(|i| i.code == VarCode::PathextBroken).unwrap();
        assert!(issue_empty.detail.iter().any(|d| d.contains("PowerShell")));
        assert_eq!(r_empty.repaired.pathext.unwrap().1.text, DEFAULT_PATHEXT);

        let dotless_input = EnvInput {
            system: BTreeMap::from([
                ("Path".into(), healthy_system_path()),
                ("PATHEXT".into(), RegValue::sz(".COM;EXE;.BAT;CMD;PY")),
            ]),
            user: BTreeMap::new(),
            builtin: builtin(),
            dirs: system32_dirs(),
            autoruns: Vec::new(),
        };
        let r_dotless = analyze(&dotless_input);
        assert!(r_dotless.issues.iter().any(|i| i.code == VarCode::PathextBroken));
        let fixed_text = r_dotless.repaired.pathext.unwrap().1.text;
        assert!(fixed_text.split(';').all(|ext| ext.starts_with('.')), "修复后的扩展名必须全部带前导点：{fixed_text}");
        assert!(fixed_text.contains(";.PY"));
    }

    #[test]
    fn pathext_hkcu_expand_sz_referencing_system_pathext_is_valid_while_reg_sz_is_broken() {
        let valid_input = EnvInput {
            system: BTreeMap::from([
                ("Path".into(), healthy_system_path()),
                ("PATHEXT".into(), RegValue::sz(DEFAULT_PATHEXT)),
            ]),
            user: BTreeMap::from([("PATHEXT".into(), RegValue::expand_sz("%PATHEXT%;.PY"))]),
            builtin: builtin(),
            dirs: system32_dirs(),
            autoruns: Vec::new(),
        };
        let r_valid = analyze(&valid_input);
        assert!(!r_valid.issues.iter().any(|i| i.code == VarCode::PathextBroken));
        assert!(r_valid.repaired.pathext.is_none());

        let broken_sz =
            EnvInput { user: BTreeMap::from([("PATHEXT".into(), RegValue::sz("%PATHEXT%;.PY"))]), ..valid_input };
        let r_broken = analyze(&broken_sz);
        assert!(r_broken.issues.iter().any(|i| i.code == VarCode::PathextBroken));
        let fixed = r_broken.repaired.pathext.unwrap().1.text;
        assert!(!fixed.contains("%PATHEXT%"));
        assert!(fixed.contains(".EXE") && fixed.contains(".PY"));
    }

    #[test]
    fn length_cliff_1023_1024_setx_truncation_with_broken_tail_vs_intact_existing_tail() {
        let mut dirs_broken = system32_dirs();
        dirs_broken.insert(r"C:\Program Files\Git\cm".into(), dead_dir());

        // 1022 字符：未达 1023..=1024 截断窗口，不报 PathTruncatedSetx。
        let path_1022 = format!("C:\\{};C:\\Program Files\\Git\\cm", "a".repeat(995));
        assert_eq!(path_1022.len(), 1022);
        let r_1022 = analyze(&EnvInput {
            system: BTreeMap::from([("Path".into(), healthy_system_path())]),
            user: BTreeMap::from([("Path".into(), RegValue::sz(&path_1022))]),
            builtin: builtin(),
            dirs: dirs_broken.clone(),
            autoruns: Vec::new(),
        });
        assert!(!r_1022.issues.iter().any(|i| i.code == VarCode::PathTruncatedSetx));

        // 1023 与 1024 字符且尾项残缺不存在 -> 检出 PathTruncatedSetx 并点名残缺尾项。
        for pad in [996usize, 997usize] {
            let truncated = format!("C:\\{};C:\\Program Files\\Git\\cm", "a".repeat(pad));
            assert!((1023..=1024).contains(&truncated.len()));
            let r_trunc = analyze(&EnvInput {
                system: BTreeMap::from([("Path".into(), healthy_system_path())]),
                user: BTreeMap::from([("Path".into(), RegValue::sz(&truncated))]),
                builtin: builtin(),
                dirs: dirs_broken.clone(),
                autoruns: Vec::new(),
            });
            let trunc_issue = r_trunc
                .issues
                .iter()
                .find(|i| i.code == VarCode::PathTruncatedSetx)
                .expect("1023..=1024 残缺尾项应报 setx 截断");
            assert!(trunc_issue.detail.iter().any(|d| d.contains(r"C:\Program Files\Git\cm")));
        }

        // 恰好 1024 字符但类型是 REG_EXPAND_SZ 且末尾目录在磁盘上真实完好存在 -> 不误报 setx 截断！
        let intact_tail = r"C:\Program Files\nodejs";
        let pad_len = 1024 - intact_tail.len() - 4; // `C:\<pad>;`
        let intact_1024 = format!(r"C:\{};{intact_tail}", "d".repeat(pad_len));
        assert_eq!(intact_1024.len(), 1024);
        let mut dirs_intact = system32_dirs();
        dirs_intact.insert(format!(r"C:\{}", "d".repeat(pad_len)), ok_dir(&[]));
        dirs_intact.insert(intact_tail.into(), ok_dir(&["node"]));

        let r_intact = analyze(&EnvInput {
            system: BTreeMap::from([("Path".into(), healthy_system_path())]),
            user: BTreeMap::from([("Path".into(), RegValue::expand_sz(intact_1024))]),
            builtin: builtin(),
            dirs: dirs_intact,
            autoruns: Vec::new(),
        });
        assert!(
            !r_intact.issues.iter().any(|i| i.code == VarCode::PathTruncatedSetx),
            "末尾目录真实完好存在时不应误报 setx 截断：{:?}",
            r_intact.issues
        );

        // 1025 字符：超过 setx 1024 上限但未到 2047。
        let path_1025 = format!(r"C:\{}", "e".repeat(1022));
        assert_eq!(path_1025.len(), 1025);
        let r_1025 = analyze(&EnvInput {
            system: BTreeMap::from([("Path".into(), healthy_system_path())]),
            user: BTreeMap::from([("Path".into(), RegValue::expand_sz(path_1025))]),
            builtin: builtin(),
            dirs: system32_dirs(),
            autoruns: Vec::new(),
        });
        assert!(r_1025.issues.iter().any(|i| i.code == VarCode::PathTooLong && i.title.contains("1024")));
    }

    #[test]
    fn length_cliff_above_2047_warns_sysdm_cpl_gui_cannot_edit() {
        let user_2048 = format!(r"C:\{}", "x".repeat(2045));
        assert_eq!(user_2048.len(), 2048);

        let report = analyze(&EnvInput {
            system: BTreeMap::from([("Path".into(), healthy_system_path())]),
            user: BTreeMap::from([("Path".into(), RegValue::expand_sz(user_2048))]),
            builtin: builtin(),
            dirs: system32_dirs(),
            autoruns: Vec::new(),
        });
        let issue = report
            .issues
            .iter()
            .find(|i| i.code == VarCode::PathTooLong && i.scope == Some(Scope::User))
            .expect("2048 应报 >2047");
        assert!(
            issue.title.contains("sysdm.cpl") || issue.detail.iter().any(|d| d.contains("sysdm.cpl")),
            "诊断文案必须写清 sysdm.cpl 图形界面无法编辑：{issue:?}"
        );
    }

    #[test]
    fn length_cliff_8192_warns_cmd_exe_wipes_entire_path_to_empty() {
        let sys =
            r"C:\Windows\system32;C:\Windows;C:\Windows\System32\Wbem;C:\Windows\System32\WindowsPowerShell\v1.0\";
        // 构造合并长度恰好 8191（cmd 仍正常）与 8192（cmd 整条归零，且靠重复目录撑爆以验证真实合并长度计算）。
        let remain_8191 = 8191 - sys.len() - 1;
        let usr_8191 = format!(r"C:\{}", "m".repeat(remain_8191 - 3));
        let r_8191 = analyze(&EnvInput {
            system: BTreeMap::from([("Path".into(), RegValue::expand_sz(sys))]),
            user: BTreeMap::from([("Path".into(), RegValue::expand_sz(&usr_8191))]),
            builtin: builtin(),
            dirs: system32_dirs(),
            autoruns: Vec::new(),
        });
        assert_eq!(r_8191.effective_path_len, 8191);
        assert!(!r_8191.issues.iter().any(|i| i.title.contains("8192")));

        // 用重复的 `C:\Windows\system32` 把用户 PATH 撑过 8192 字符，确认去重前真实合并长度触发 8192 告警！
        let repeated_dups = vec![r"C:\Windows\system32"; 450].join(";");
        let r_8192 = analyze(&EnvInput {
            system: BTreeMap::from([("Path".into(), RegValue::expand_sz(sys))]),
            user: BTreeMap::from([("Path".into(), RegValue::expand_sz(repeated_dups))]),
            builtin: builtin(),
            dirs: system32_dirs(),
            autoruns: Vec::new(),
        });
        assert!(r_8192.effective_path_len >= 8192);
        let cmd_issue = r_8192
            .issues
            .iter()
            .find(|i| i.code == VarCode::PathTooLong && i.scope.is_none())
            .expect(">=8192 必须报合并长度断崖");
        assert!(cmd_issue.title.contains("cmd.exe") && cmd_issue.title.contains("置空归零"));
    }

    #[test]
    fn length_cliff_above_32600_warns_ntdll_0xc0000017_child_process_crash() {
        let sys =
            r"C:\Windows\system32;C:\Windows;C:\Windows\System32\Wbem;C:\Windows\System32\WindowsPowerShell\v1.0\";
        let huge_user = vec![r"C:\Windows\system32"; 1800].join(";");
        assert!(huge_user.len() > MAX_ENV_VAR_LIMIT);

        let report = analyze(&EnvInput {
            system: BTreeMap::from([("Path".into(), RegValue::expand_sz(sys))]),
            user: BTreeMap::from([("Path".into(), RegValue::expand_sz(huge_user))]),
            builtin: builtin(),
            dirs: system32_dirs(),
            autoruns: Vec::new(),
        });
        assert!(report.effective_path_len > LOADER_PATH_LIMIT);
        let crash_issue = report
            .issues
            .iter()
            .find(|i| i.code == VarCode::PathTooLong && i.scope.is_none())
            .expect(">32600 必须报加载器猝死线");
        assert!(
            crash_issue.title.contains("0xC0000017")
                && crash_issue.detail.iter().any(|d| d.contains("ntdll.dll") && d.contains("0xC0000017")),
            "文案必须清楚写明 ntdll.dll 0xC0000017 子进程崩溃：{crash_issue:?}"
        );
    }

    #[test]
    fn normalize_win_path_deduplicates_quotes_slashes_trailing_backslashes_and_case() {
        let variants = [
            r#""C:\Program Files\nodejs""#,
            r#"c:/program files/nodejs/"#,
            r#"C:\\Program Files\\nodejs\\"#,
            r#"""C:\Program Files\nodejs\"""#,
            r#""C:\Program Files\nodejs"#, // 截断留下的单侧引号
            r#"\\?\C:\Program Files\nodejs\"#,
        ];
        for v in variants {
            assert_eq!(normalize_win_path(v), r"c:\program files\nodejs", "规范化失败：{v}");
        }
        assert_eq!(normalize_win_path(r"C:\"), r"c:\");
        assert_eq!(normalize_win_path("c:///"), r"c:\");
        assert_eq!(normalize_win_path(r"\\Server\Share\Tools\"), r"\\server\share\tools");
        assert_eq!(normalize_win_path(r"\\?\UNC\Server\Share\Tools\"), r"\\server\share\tools");

        let mut dirs = system32_dirs();
        dirs.insert(r"C:\Program Files\nodejs".into(), ok_dir(&["node"]));
        let input = EnvInput {
            system: BTreeMap::from([("Path".into(), healthy_system_path())]),
            user: BTreeMap::from([(
                "Path".into(),
                RegValue::expand_sz(
                    r#""C:\Program Files\nodejs";C:\Program Files\nodejs\;c:/program files/nodejs;""C:\Program Files\nodejs"""#,
                ),
            )]),
            builtin: builtin(),
            dirs,
            autoruns: Vec::new(),
        };
        let report = analyze(&input);
        let usr_entries: Vec<&PathEntry> = report.entries.iter().filter(|e| e.scope == Scope::User).collect();
        assert_eq!(usr_entries[0].status, EntryStatus::Ok);
        assert!(usr_entries[0].quoted);
        for dup in &usr_entries[1..] {
            assert_eq!(dup.status, EntryStatus::Duplicate { first_scope: Scope::User, first_index: 0 });
        }
        assert_eq!(report.repaired.user_path.unwrap().text, r"C:\Program Files\nodejs");
    }

    #[test]
    fn unreachable_network_drive_and_unc_paths_marked_unreachable_and_never_deleted() {
        let mut dirs = system32_dirs();
        dirs.insert(
            r"Z:\MappedTools\bin".into(),
            DirInfo { exists: false, unreachable_drive: true, ..DirInfo::default() },
        );
        // 离线 UNC 共享：哪怕外部 `Path::exists()` 返回 false 且未标 `unreachable_drive`，也必须识别为 Unreachable！
        dirs.insert(r"\\corp-fs\devtools\bin".into(), dead_dir());

        let input = EnvInput {
            system: BTreeMap::from([("Path".into(), healthy_system_path())]),
            user: BTreeMap::from([(
                "Path".into(),
                RegValue::expand_sz(r"Z:\MappedTools\bin;\\corp-fs\devtools\bin;//nas01/sdk/bin;C:\ConfirmedDead"),
            )]),
            builtin: builtin(),
            dirs: {
                dirs.insert(r"C:\ConfirmedDead".into(), dead_dir());
                dirs
            },
            autoruns: Vec::new(),
        };

        let report = analyze(&input);
        for raw in [r"Z:\MappedTools\bin", r"\\corp-fs\devtools\bin", "//nas01/sdk/bin"] {
            let e = report.entries.iter().find(|e| e.raw == raw).unwrap();
            assert_eq!(e.status, EntryStatus::Unreachable, "{raw} 应标为 Unreachable");
        }
        let fixed_usr = report.repaired.user_path.unwrap().text;
        assert!(fixed_usr.contains(r"Z:\MappedTools\bin"));
        assert!(fixed_usr.contains(r"\\corp-fs\devtools\bin"));
        assert!(fixed_usr.contains("//nas01/sdk/bin"));
        assert!(!fixed_usr.contains("ConfirmedDead"));
    }

    #[test]
    fn windows_apps_never_deleted_even_if_marked_missing_and_detects_python_and_python3_shadowing() {
        let win_apps = r"C:\Users\Alice 张\AppData\Local\Microsoft\WindowsApps";

        // 场景 A：真 Python 排在 WindowsApps 前面，因此 `python` 正常，但官方 Python 无 `python3.exe`，`python3` 仍落入商店占位！
        let mut dirs_py3 = system32_dirs();
        dirs_py3.insert(r"C:\Users\Alice 张\AppData\Local\Programs\Python\Python312".into(), ok_dir(&["python"]));
        dirs_py3.insert(win_apps.into(), ok_dir(&["python", "python3", "winget"])); // 故意不设 is_windows_apps 验证路径兜底识别

        let r_py3 = analyze(&EnvInput {
            system: BTreeMap::from([("Path".into(), healthy_system_path())]),
            user: BTreeMap::from([(
                "Path".into(),
                RegValue::expand_sz(r"%LOCALAPPDATA%\Programs\Python\Python312;%LOCALAPPDATA%\Microsoft\WindowsApps"),
            )]),
            builtin: builtin(),
            dirs: dirs_py3,
            autoruns: Vec::new(),
        });
        let stub =
            r_py3.issues.iter().find(|i| i.code == VarCode::WindowsAppsStub).expect("应检出 python3 落到商店占位");
        assert!(stub.title.contains("python3"));

        // 场景 B：即便 dirs 误标 WindowsApps exists=false 且 is_windows_apps=false，修复计划也绝不删除该目录！
        let mut dirs_missing = system32_dirs();
        dirs_missing.insert(win_apps.into(), dead_dir());
        dirs_missing.insert(r"C:\Dead\Tool".into(), dead_dir());
        let r_keep = analyze(&EnvInput {
            system: BTreeMap::from([("Path".into(), healthy_system_path())]),
            user: BTreeMap::from([(
                "Path".into(),
                RegValue::expand_sz(r"%LOCALAPPDATA%\Microsoft\WindowsApps;C:\Dead\Tool"),
            )]),
            builtin: builtin(),
            dirs: dirs_missing,
            autoruns: Vec::new(),
        });
        let fixed_usr = r_keep.repaired.user_path.unwrap().text;
        assert_eq!(fixed_usr, r"%LOCALAPPDATA%\Microsoft\WindowsApps");
    }

    #[test]
    fn oracle_javapath_preempts_jdk_or_splits_from_java_home() {
        // 场景 A：Oracle javapath 排在真 JDK 前面抢先接管 java，且与 JAVA_HOME 不一致。
        let mut dirs = system32_dirs();
        dirs.insert(r"C:\Program Files\Common Files\Oracle\Java\javapath".into(), ok_dir(&["java", "javac"]));
        dirs.insert(r"C:\Program Files\Eclipse Adoptium\jdk-21.0.2\bin".into(), ok_dir(&["java", "javac"]));
        dirs.insert(r"C:\Program Files\Eclipse Adoptium\jdk-21.0.2".into(), ok_dir(&[]));

        let r_oracle = analyze(&EnvInput {
            system: BTreeMap::from([
                ("JAVA_HOME".into(), RegValue::sz(r"C:\Program Files\Eclipse Adoptium\jdk-21.0.2")),
                (
                    "Path".into(),
                    RegValue::expand_sz(
                        r"%SystemRoot%\system32;%SystemRoot%;%SystemRoot%\System32\Wbem;%SYSTEMROOT%\System32\WindowsPowerShell\v1.0\;C:\Program Files\Common Files\Oracle\Java\javapath;%JAVA_HOME%\bin",
                    ),
                ),
            ]),
            user: BTreeMap::new(),
            builtin: builtin(),
            dirs: dirs.clone(),
            autoruns: Vec::new(),
        });
        let issue = r_oracle.issues.iter().find(|i| i.code == VarCode::OracleJavapath).unwrap();
        assert!(issue.detail.iter().any(|d| d.contains("抢先")));
        assert!(issue.detail.iter().any(|d| d.contains("JAVA_HOME")));

        // 场景 B：没有 Oracle javapath，但 PATH 里排在前面的是 JDK 21，而 JAVA_HOME 指向 JDK 8（版本目录分裂）！
        dirs.insert(r"C:\Program Files\Java\jdk1.8.0_401".into(), ok_dir(&[]));
        let r_split = analyze(&EnvInput {
            system: BTreeMap::from([
                ("JAVA_HOME".into(), RegValue::sz(r"C:\Program Files\Java\jdk1.8.0_401")),
                (
                    "Path".into(),
                    RegValue::expand_sz(
                        r"%SystemRoot%\system32;%SystemRoot%;%SystemRoot%\System32\Wbem;%SYSTEMROOT%\System32\WindowsPowerShell\v1.0\;C:\Program Files\Eclipse Adoptium\jdk-21.0.2\bin",
                    ),
                ),
            ]),
            user: BTreeMap::new(),
            builtin: builtin(),
            dirs: dirs.clone(),
            autoruns: Vec::new(),
        });
        let split_issue =
            r_split.issues.iter().find(|i| i.code == VarCode::OracleJavapath).expect("java 与 JAVA_HOME 分裂应告警");
        assert!(split_issue.title.contains("不一致"));

        // 场景 C：PATH 中的 java 恰好就是 `%JAVA_HOME%\bin` -> 完好无告警！
        let r_consistent = analyze(&EnvInput {
            system: BTreeMap::from([
                ("JAVA_HOME".into(), RegValue::sz(r"C:\Program Files\Eclipse Adoptium\jdk-21.0.2\")),
                (
                    "Path".into(),
                    RegValue::expand_sz(
                        r"%SystemRoot%\system32;%SystemRoot%;%SystemRoot%\System32\Wbem;%SYSTEMROOT%\System32\WindowsPowerShell\v1.0\;%JAVA_HOME%\bin",
                    ),
                ),
            ]),
            user: BTreeMap::new(),
            builtin: builtin(),
            dirs,
            autoruns: Vec::new(),
        });
        assert!(r_consistent.issues.is_empty(), "一致的 JAVA_HOME 不应告警：{:?}", r_consistent.issues);
    }

    #[test]
    fn java_home_pointing_to_bin_subdir_quoted_nonexistent_or_unexpanded_detected() {
        let mut dirs = system32_dirs();
        dirs.insert(r"C:\Program Files\Java\jdk-21".into(), ok_dir(&[]));
        dirs.insert(r"C:\Program Files\Java\jdk-21\bin".into(), ok_dir(&["java"]));
        dirs.insert(r"C:\Removed\jdk-17".into(), dead_dir());

        let check_case = |sys_jh: Option<RegValue>, usr_jh: Option<RegValue>| -> VarIssue {
            let mut system = BTreeMap::from([("Path".into(), healthy_system_path())]);
            if let Some(v) = sys_jh {
                system.insert("JAVA_HOME".into(), v);
            }
            let mut user = BTreeMap::new();
            if let Some(v) = usr_jh {
                user.insert("JAVA_HOME".into(), v);
            }
            let r = analyze(&EnvInput { system, user, builtin: builtin(), dirs: dirs.clone(), autoruns: Vec::new() });
            r.issues.into_iter().find(|i| i.code == VarCode::JavaHomeDead).expect("应检出 JavaHomeDead")
        };

        // 1. 误指到 bin 子目录（含末尾反斜杠）
        let bin_issue = check_case(None, Some(RegValue::sz(r"C:\Program Files\Java\jdk-21\bin\")));
        assert!(bin_issue.title.contains("bin 子目录"));

        // 2. 带包裹双引号
        let quote_issue = check_case(None, Some(RegValue::sz(r#""C:\Program Files\Java\jdk-21""#)));
        assert!(quote_issue.title.contains("双引号"));

        // 3. 目录不存在
        let dead_issue = check_case(Some(RegValue::sz(r"C:\Removed\jdk-17")), None);
        assert!(dead_issue.title.contains("不存在"));

        // 4. REG_SZ 含变量未展开
        let sz_issue = check_case(Some(RegValue::sz(r"%SystemDrive%\Program Files\Java\jdk-21")), None);
        assert!(sz_issue.title.contains("REG_SZ"));

        // 5. HKLM REG_EXPAND_SZ 误用尚未注入的 `%ProgramFiles%` 导致字面残留未展开
        let hklm_pf_issue = check_case(Some(RegValue::expand_sz(r"%ProgramFiles%\Java\jdk-21")), None);
        assert!(hklm_pf_issue.title.contains("未展开"));
    }

    #[test]
    fn goroot_dead_quoted_or_pointing_to_bin_subdir_detected() {
        let mut dirs = system32_dirs();
        dirs.insert(r"C:\Program Files\Go".into(), ok_dir(&[]));
        dirs.insert(r"C:\Program Files\Go\bin".into(), ok_dir(&["go"]));
        dirs.insert(r"C:\OldGo".into(), dead_dir());

        for bad in [r"C:\OldGo", r#""C:\Program Files\Go""#, r"C:\Program Files\Go\bin"] {
            let r = analyze(&EnvInput {
                system: BTreeMap::from([("Path".into(), healthy_system_path())]),
                user: BTreeMap::from([("GOROOT".into(), RegValue::sz(bad))]),
                builtin: builtin(),
                dirs: dirs.clone(),
                autoruns: Vec::new(),
            });
            assert!(
                r.issues.iter().any(|i| i.code == VarCode::GorootDead),
                "损坏的 GOROOT={bad} 必须报 GorootDead：{:?}",
                r.issues
            );
        }

        // UNC 网络共享上的 GOROOT 即使离线也不误报为已卸载死目录。
        dirs.insert(r"\\corp\go-sdk".into(), dead_dir());
        let r_unc = analyze(&EnvInput {
            system: BTreeMap::from([("Path".into(), healthy_system_path())]),
            user: BTreeMap::from([("GOROOT".into(), RegValue::sz(r"\\corp\go-sdk"))]),
            builtin: builtin(),
            dirs,
            autoruns: Vec::new(),
        });
        assert!(!r_unc.issues.iter().any(|i| i.code == VarCode::GorootDead));
    }

    #[test]
    fn pythonhome_globally_set_in_system_or_user_detected_unless_cleared() {
        let r_sys = analyze(&EnvInput {
            system: BTreeMap::from([
                ("Path".into(), healthy_system_path()),
                ("PYTHONHOME".into(), RegValue::sz(r"C:\Python38")),
            ]),
            user: BTreeMap::new(),
            builtin: builtin(),
            dirs: system32_dirs(),
            autoruns: Vec::new(),
        });
        let issue = r_sys.issues.iter().find(|i| i.code == VarCode::PythonHomeSet).unwrap();
        assert_eq!(issue.scope, Some(Scope::System));
        assert!(issue.detail.iter().any(|d| d.contains("encodings")));

        // 用户显式以空串覆盖系统 PYTHONHOME 时不再告警。
        let r_cleared = analyze(&EnvInput {
            system: BTreeMap::from([
                ("Path".into(), healthy_system_path()),
                ("PYTHONHOME".into(), RegValue::sz(r"C:\Python38")),
            ]),
            user: BTreeMap::from([("PYTHONHOME".into(), RegValue::sz(""))]),
            builtin: builtin(),
            dirs: system32_dirs(),
            autoruns: Vec::new(),
        });
        assert!(!r_cleared.issues.iter().any(|i| i.code == VarCode::PythonHomeSet));
    }

    #[test]
    fn node_options_globally_set_detects_illegal_flags_unclosed_quotes_legacy_openssl_and_generic() {
        for (opt, expect_keyword) in [
            ("--version", "--version"),
            (r#"--require "C:\unclosed\hook.js"#, "未闭合的双引号"),
            ("--openssl-legacy-provider", "openssl-legacy-provider"),
            ("--inspect=9229", "调试"),
            ("--max-old-space-size=4096", "退出码 9"),
        ] {
            let r = analyze(&EnvInput {
                system: BTreeMap::from([("Path".into(), healthy_system_path())]),
                user: BTreeMap::from([("NODE_OPTIONS".into(), RegValue::sz(opt))]),
                builtin: builtin(),
                dirs: system32_dirs(),
                autoruns: Vec::new(),
            });
            let issue =
                r.issues.iter().find(|i| i.code == VarCode::NodeOptionsSet).unwrap_or_else(|| panic!("漏检 {opt}"));
            assert!(
                issue.detail.iter().any(|d| d.contains(expect_keyword)),
                "NODE_OPTIONS={opt} 的详情应提及 {expect_keyword}：{issue:?}"
            );
        }
    }

    #[test]
    fn cmd_autorun_broken_detected_and_unknown_complex_autorun_left_untouched() {
        let raw_hook =
            r#"if exist "C:\Miniconda3\condabin\conda_hook.bat" call "C:\Miniconda3\condabin\conda_hook.bat""#;
        assert_eq!(extract_autorun_paths(raw_hook), vec![r"C:\Miniconda3\condabin\conda_hook.bat".to_owned()]);
        assert_eq!(
            extract_autorun_paths(r"C:\tools\clink\clink_x64.exe inject --autorun"),
            vec![r"C:\tools\clink\clink_x64.exe".to_owned()]
        );

        let r = analyze(&EnvInput {
            system: BTreeMap::from([("Path".into(), healthy_system_path())]),
            user: BTreeMap::new(),
            builtin: builtin(),
            dirs: system32_dirs(),
            autoruns: vec![
                AutoRunInput {
                    scope: Scope::System,
                    raw: RegValue::sz(r"C:\Dead\hook.cmd"),
                    target_exists: Some(false),
                },
                // 语法复杂无法判断（`None`）以及文件仍存在（`Some(true)`）的一律不动！
                AutoRunInput {
                    scope: Scope::User,
                    raw: RegValue::sz(r"for /f %i in ('ver') do @echo %i"),
                    target_exists: None,
                },
            ],
        });
        assert_eq!(r.repaired.clear_autoruns, vec![Scope::System]);
        assert_eq!(r.issues.iter().filter(|i| i.code == VarCode::CmdAutorunBroken).count(), 1);
    }

    #[test]
    fn clean_healthy_environment_produces_zero_issues_and_none_repairs_even_with_raw_bytes() {
        let mut sys_path = healthy_system_path();
        sys_path.raw_bytes = Some(vec![1, 2, 3, 0, 0]);
        let mut usr_path = RegValue::expand_sz(r"%LOCALAPPDATA%\Programs\Python\Python312");
        usr_path.raw_bytes = Some(vec![4, 5, 0, 0]);

        let mut dirs = system32_dirs();
        dirs.insert(r"C:\Users\Alice 张\AppData\Local\Programs\Python\Python312".into(), ok_dir(&["python"]));

        let report = analyze(&EnvInput {
            system: BTreeMap::from([("Path".into(), sys_path), ("PATHEXT".into(), RegValue::sz(DEFAULT_PATHEXT))]),
            user: BTreeMap::from([("Path".into(), usr_path)]),
            builtin: builtin(),
            dirs,
            autoruns: vec![AutoRunInput {
                scope: Scope::User,
                raw: RegValue::sz(r"C:\Alive\hook.bat"),
                target_exists: Some(true),
            }],
        });

        assert!(report.issues.is_empty(), "健康环境不应有任何告警：{:?}", report.issues);
        assert!(report.repaired.is_empty(), "健康环境（即使附带 raw_bytes）不应生成多余修复：{:?}", report.repaired);
    }

    #[test]
    fn essential_system_dirs_never_deleted_even_if_marked_missing_and_system32_stays_first() {
        let mut dirs = system32_dirs();
        // 精简镜像中 Wbem 可能在磁盘上不存在，修复计划也绝不能从系统 PATH 里删除基本目录！
        dirs.insert(r"C:\Windows\System32\Wbem".into(), dead_dir());
        dirs.insert(r"C:\Tools".into(), ok_dir(&[]));

        let report = analyze(&EnvInput {
            system: BTreeMap::from([("Path".into(), RegValue::expand_sz(r"%SystemRoot%\system32;C:\Tools"))]),
            user: BTreeMap::new(),
            builtin: builtin(),
            dirs,
            autoruns: Vec::new(),
        });

        let fixed = report.repaired.system_path.unwrap().text;
        let parts: Vec<&str> = fixed.split(';').collect();
        assert_eq!(parts[0], r"%SystemRoot%\system32", "System32 必须保持排第 1：{fixed}");
        assert!(fixed.contains(r"%SystemRoot%\System32\Wbem"), "基本目录 Wbem 绝不能被当作失效目录删掉：{fixed}");
        assert_eq!(*parts.last().unwrap(), r"C:\Tools");
    }

    #[test]
    fn relative_paths_and_empty_quoted_segments_classified_accurately() {
        let input = EnvInput {
            system: BTreeMap::from([("Path".into(), healthy_system_path())]),
            user: BTreeMap::from([(
                "Path".into(),
                RegValue::expand_sz(r#".\bin;..\tools;bin;C:rel;\root-rel;/unix/bin;"";"   ""#),
            )]),
            builtin: builtin(),
            dirs: system32_dirs(),
            autoruns: Vec::new(),
        };

        let report = analyze(&input);
        let usr: Vec<&PathEntry> = report.entries.iter().filter(|e| e.scope == Scope::User).collect();
        for e in &usr[..6] {
            assert_eq!(e.status, EntryStatus::Relative, "{} 应判定为相对路径", e.raw);
        }
        for e in &usr[6..] {
            assert_eq!(e.status, EntryStatus::Empty, "{} 应判定为空条目", e.raw);
            assert!(e.quoted);
        }

        // 相对路径不擅自替用户删除，但空双引号 `""` 会被清理干净。
        let fixed_usr = report.repaired.user_path.unwrap().text;
        assert_eq!(fixed_usr, r".\bin;..\tools;bin;C:rel;\root-rel;/unix/bin");
    }

    #[test]
    fn unicode_chinese_spaces_parens_and_brackets_in_paths_and_usernames() {
        let custom_builtin = BTreeMap::from([
            ("SystemRoot".into(), r"D:\Windows".into()),
            ("USERPROFILE".into(), r"D:\Users\王小明 (Admin)".into()),
        ]);
        let py_dir = r"D:\Users\王小明 (Admin)\AppData\Local\Programs\Python [3.12]";
        let x86_dir = r"D:\Program Files (x86)\nodejs";
        let mut dirs = BTreeMap::from([
            (r"D:\Windows\system32".into(), ok_dir(&["cmd"])),
            (r"D:\Windows".into(), ok_dir(&[])),
            (r"D:\Windows\System32\Wbem".into(), ok_dir(&[])),
            (r"D:\Windows\System32\WindowsPowerShell\v1.0".into(), ok_dir(&["powershell"])),
            (py_dir.into(), ok_dir(&["python"])),
            (x86_dir.into(), ok_dir(&["node"])),
        ]);

        let report = analyze(&EnvInput {
            system: BTreeMap::from([("Path".into(), healthy_system_path())]),
            user: BTreeMap::from([(
                "Path".into(),
                RegValue::expand_sz(r"%LOCALAPPDATA%\Programs\Python [3.12];%ProgramFiles(x86)%\nodejs"),
            )]),
            builtin: custom_builtin,
            dirs: std::mem::take(&mut dirs),
            autoruns: Vec::new(),
        });

        assert!(report.issues.is_empty(), "非 C 盘与含中文/空格/括号/方括号路径应零误报：{:?}", report.issues);
        assert!(report.effective_dirs.contains(&py_dir.to_owned()));
        assert!(report.effective_dirs.contains(&x86_dir.to_owned()));
    }

    #[test]
    fn synthesize_env_follows_create_environment_block_rules_end_to_end() {
        let input = EnvInput {
            system: BTreeMap::from([
                // 同键内 REG_EXPAND_SZ 引用同级 REG_SZ，即便字母序排在前面也应成功展开。
                ("A_SDK_BIN".into(), RegValue::expand_sz(r"%Z_SDK_ROOT%\bin")),
                ("Z_SDK_ROOT".into(), RegValue::sz(r"C:\SDK")),
                // HKLM 里误写 %USERPROFILE% 不会展开。
                ("SYS_BAD".into(), RegValue::expand_sz(r"%USERPROFILE%\sys")),
                ("SHARED_VAR".into(), RegValue::sz("from_system")),
                ("Path".into(), RegValue::expand_sz(r"%SystemRoot%\system32;%A_SDK_BIN%")),
            ]),
            user: BTreeMap::from([
                ("SHARED_VAR".into(), RegValue::sz("from_user")),
                ("USR_GOOD".into(), RegValue::expand_sz(r"%USERPROFILE%\usr")),
                ("Path".into(), RegValue::expand_sz(r"%APPDATA%\npm")),
            ]),
            builtin: builtin(),
            dirs: system32_dirs(),
            autoruns: Vec::new(),
        };

        let env = synthesize_env(&input);
        assert_eq!(env.get("A_SDK_BIN").map(String::as_str), Some(r"C:\SDK\bin"));
        assert_eq!(env.get("SYS_BAD").map(String::as_str), Some(r"%USERPROFILE%\sys"));
        assert_eq!(env.get("USR_GOOD").map(String::as_str), Some(r"C:\Users\Alice 张\usr"));
        assert_eq!(env.get("SHARED_VAR").map(String::as_str), Some("from_user"));
        assert_eq!(
            env.get("Path").map(String::as_str),
            Some(r"C:\Windows\system32;C:\SDK\bin;C:\Users\Alice 张\AppData\Roaming\npm")
        );
    }

    #[test]
    fn custom_multi_dir_variable_in_path_expands_and_deduplicates_sub_segments() {
        let mut dirs = system32_dirs();
        dirs.insert(r"C:\Tools\A".into(), ok_dir(&["tool_a"]));
        dirs.insert(r"C:\Tools\B".into(), ok_dir(&["tool_b"]));

        let input = EnvInput {
            system: BTreeMap::from([("Path".into(), healthy_system_path())]),
            user: BTreeMap::from([
                ("EXTRA_PATHS".into(), RegValue::sz(r"C:\Tools\A;C:\Tools\B")),
                ("Path".into(), RegValue::expand_sz(r"%EXTRA_PATHS%;C:\Tools\A")),
            ]),
            builtin: builtin(),
            dirs,
            autoruns: Vec::new(),
        };

        let report = analyze(&input);
        let usr: Vec<&PathEntry> = report.entries.iter().filter(|e| e.scope == Scope::User).collect();
        assert_eq!(usr[0].status, EntryStatus::Ok);
        assert_eq!(usr[1].status, EntryStatus::Duplicate { first_scope: Scope::User, first_index: 0 });
        assert!(report.effective_dirs.contains(&r"C:\Tools\A".to_owned()));
        assert!(report.effective_dirs.contains(&r"C:\Tools\B".to_owned()));
    }

    #[test]
    fn adversarial_utf8_boundaries_and_weird_inputs_never_panic() {
        let weird_paths = [
            "",
            ";;;;",
            "\"",
            "\"\"\"",
            r"\\",
            r"\\\",
            "//",
            r"\\?\",
            "//?/",
            r"\\?\中",
            r"\\?\a中",
            r"\\?\ab中",
            r"\\?\a中b",
            r"\\?\UNC\",
            r"\\?\UNC\中",
            r"\\?\UNC\服务器\共享\工具\",
            r"\\服务器\共享\bin",
            r"\\.\pipe\not_a_dir",
            "中:\\invalid_drive",
            "%中%",
            "%%%USERPROFILE%%%",
        ];
        for p in weird_paths {
            let _ = normalize_win_path(p);
            let _ = contains_percent_var(p);
            let _ = expand_percent(p, &|_| None);
            let _ = extract_autorun_paths(p);
        }

        let input = EnvInput {
            system: BTreeMap::from([("Path".into(), RegValue::expand_sz(weird_paths.join(";")))]),
            user: BTreeMap::from([
                ("Path".into(), RegValue::sz(weird_paths.join(";"))),
                ("JAVA_HOME".into(), RegValue::sz(r"\\?\ab中")),
                ("GOROOT".into(), RegValue::sz(r"\\")),
                ("PATHEXT".into(), RegValue { kind: RegType::Other(7), text: String::new(), raw_bytes: None }),
            ]),
            builtin: BTreeMap::from([("SystemRoot".into(), "中:\\Windows".into())]),
            dirs: BTreeMap::new(),
            autoruns: Vec::new(),
        };
        let report = analyze(&input);
        let _ = synthesize_env(&input);
        assert!(!report.entries.is_empty());
    }

    #[test]
    fn var_code_as_str_stability_contract() {
        let expected = [
            (VarCode::PathRegSz, "WIN_PATH_REG_SZ"),
            (VarCode::PathMissingSystem32, "WIN_PATH_NO_SYSTEM32"),
            (VarCode::PathTruncatedSetx, "WIN_PATH_SETX_TRUNCATED"),
            (VarCode::PathTooLong, "WIN_PATH_TOO_LONG"),
            (VarCode::PathMessyEntries, "WIN_PATH_MESSY"),
            (VarCode::WindowsAppsStub, "WIN_STORE_STUB"),
            (VarCode::OracleJavapath, "WIN_ORACLE_JAVAPATH"),
            (VarCode::PathextBroken, "WIN_PATHEXT_BROKEN"),
            (VarCode::JavaHomeDead, "JAVA_HOME_DEAD"),
            (VarCode::GorootDead, "GOROOT_SPLIT"),
            (VarCode::PythonHomeSet, "PYTHONHOME"),
            (VarCode::NodeOptionsSet, "NODE_OPTIONS"),
            (VarCode::CmdAutorunBroken, "WIN_CMD_AUTORUN_DEAD"),
        ];
        for (code, s) in expected {
            assert_eq!(code.as_str(), s);
        }
    }
}
