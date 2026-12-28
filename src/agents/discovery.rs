//! 只负责定位 AI 工具正在使用的规则文件，不写入清单。
use crate::sys;
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
};

/// 会读全局规则文件的 AI 工具。
#[cfg(unix)]
struct Tool {
    name: &'static str,
    /// 配置目录，相对家目录。
    dir: &'static str,
    /// 把配置目录换到别处的环境变量，和要接在它后面的一段。
    var: (&'static str, &'static str),
    /// 规则文件。工具会读整个规则目录的，放一个自己的文件。
    file: &'static str,
    /// 配置目录里有其中一样，才说明真的用过：空目录常常是别的工具顺手建的。
    signs: &'static [&'static str],
    claude: Claude,
}

/// 和 Claude Code 的规则文件是什么关系。
#[derive(Clone, Copy, PartialEq)]
enum Claude {
    No,
    /// 自己的规则文件不存在时才读那一份。替它新建一个，反而会把那一份盖住。
    Instead,
    /// 两份都读，再写一遍就重复了。
    Also,
}

#[cfg(unix)]
const fn tool(
    name: &'static str,
    dir: &'static str,
    var: (&'static str, &'static str),
    file: &'static str,
    signs: &'static [&'static str],
) -> Tool {
    Tool { name, dir, var, file, signs, claude: Claude::No }
}

/// 2026-12 逐个查过官方文档或源码。Claude Code 要排在最前面，后面的要看它在不在。
#[cfg(unix)]
const TOOLS: &[Tool] = &[
    tool(
        "Claude Code",
        ".claude",
        ("CLAUDE_CONFIG_DIR", ""),
        "CLAUDE.md",
        &["projects", "settings.json", ".claude.json"],
    ),
    tool(
        "Codex",
        ".codex",
        ("CODEX_HOME", ""),
        "AGENTS.md",
        &["config.toml", "history.jsonl", "auth.json", "sessions"],
    ),
    tool("Gemini CLI", ".gemini", ("GEMINI_CLI_HOME", ".gemini"), "GEMINI.md", &["settings.json", "installation_id"]),
    tool("Antigravity", ".gemini", ("", ""), "GEMINI.md", &["antigravity", "antigravity-cli", "config"]),
    tool("Copilot CLI", ".copilot", ("COPILOT_HOME", ""), "copilot-instructions.md", &["config.json", "session-state"]),
    Tool {
        claude: Claude::Instead,
        ..tool("opencode", ".config/opencode", ("XDG_CONFIG_HOME", "opencode"), "AGENTS.md", &["."])
    },
    Tool {
        claude: Claude::Instead,
        ..tool("Kilo Code", ".config/kilo", ("XDG_CONFIG_HOME", "kilo"), "AGENTS.md", &["."])
    },
    Tool { claude: Claude::Also, ..tool("Devin", ".config/devin", ("", ""), "AGENTS.md", &["config.json"]) },
    Tool { claude: Claude::Also, ..tool("Grok", ".grok", ("GROK_HOME", ""), "AGENTS.md", &["config.toml"]) },
    tool("Qwen Code", ".qwen", ("QWEN_HOME", ""), "QWEN.md", &["settings.json", "projects"]),
    tool("Kimi Code", ".kimi-code", ("KIMI_CODE_HOME", ""), "AGENTS.md", &["config.toml", "sessions"]),
    tool("CodeBuddy", ".codebuddy", ("CODEBUDDY_CONFIG_DIR", ""), "CODEBUDDY.md", &["settings.json", "projects"]),
    tool("Qoder", ".qoder", ("QODER_CONFIG_DIR", ""), "AGENTS.md", &["settings.json", "projects"]),
    tool("TRAE CLI", ".trae", ("", ""), "AGENTS.md", &["traecli.toml"]),
    tool("Cline", ".cline", ("CLINE_DIR", ""), "rules/codamend.md", &["data"]),
    tool("Amp", ".config/amp", ("", ""), "AGENTS.md", &["settings.json", "settings.jsonc"]),
    tool("Droid", ".factory", ("", ""), "AGENTS.md", &["settings.json"]),
    tool("Crush", ".config/crush", ("XDG_CONFIG_HOME", "crush"), "CRUSH.md", &["crush.json", "crushrc"]),
    tool("Goose", ".config/goose", ("", ""), ".goosehints", &["config.yaml"]),
    tool("Zed", ".config/zed", ("XDG_CONFIG_HOME", "zed"), "AGENTS.md", &["settings.json"]),
    tool("Kiro", ".kiro", ("KIRO_HOME", ""), "steering/codamend.md", &["settings"]),
    tool("Augment", ".augment", ("", ""), "rules/codamend.md", &["."]),
];

/// Windows 上配置目录所在的基准位置：并非所有工具都在 `%UserProfile%` 下。
#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum WinBase {
    Home,
    AppData,
    Documents,
}

/// 配置目录之外的补充“用过”特征（例如状态目录在 `%LocalAppData%`，或纯 VS Code 插件用户）。
#[cfg(windows)]
#[derive(Clone, Copy)]
enum WinExtra {
    None,
    /// 未设 `CLAUDE_CONFIG_DIR` 时，`%UserProfile%\.claude.json` 也是使用痕迹。
    ClaudeHomeJson,
    /// Crush 把运行时状态放在 `%LocalAppData%\crush`。
    CrushLocalState,
    /// AWS Kiro 桌面端配置在 `%AppData%\Kiro\User\settings.json`。
    KiroIdeSettings,
    /// 对应的 VS Code（含 Insiders）`globalStorage\<ext>` 目录非空。
    VsCodeExt(&'static str),
    /// 配置目录自身非空，或对应的 VS Code `globalStorage\<ext>` 非空。
    NonEmptyOrVsCodeExt(&'static str),
}

#[cfg(windows)]
struct WinTool {
    name: &'static str,
    base: WinBase,
    dir: &'static str,
    var: (&'static str, &'static str),
    file: &'static str,
    signs: &'static [&'static str],
    claude: Claude,
    extra: WinExtra,
}

#[cfg(windows)]
const fn win_tool(
    name: &'static str,
    base: WinBase,
    dir: &'static str,
    var: (&'static str, &'static str),
    file: &'static str,
    signs: &'static [&'static str],
) -> WinTool {
    WinTool { name, base, dir, var, file, signs, claude: Claude::No, extra: WinExtra::None }
}

/// Windows 实测与源码核实的全局规则位置。Claude Code 必须排第一，供 `Claude::Instead` / `Claude::Also` 复用。
#[cfg(windows)]
const WIN_TOOLS: &[WinTool] = &[
    WinTool {
        extra: WinExtra::ClaudeHomeJson,
        ..win_tool(
            "Claude Code",
            WinBase::Home,
            ".claude",
            ("CLAUDE_CONFIG_DIR", ""),
            "CLAUDE.md",
            &["projects", "settings.json", ".claude.json", "sessions", "history.jsonl"],
        )
    },
    win_tool(
        "Codex",
        WinBase::Home,
        ".codex",
        ("CODEX_HOME", ""),
        "AGENTS.md",
        &["config.toml", "history.jsonl", "auth.json", "sessions"],
    ),
    win_tool(
        "Gemini CLI",
        WinBase::Home,
        ".gemini",
        ("GEMINI_CLI_HOME", ".gemini"),
        "GEMINI.md",
        &["settings.json", "installation_id", "oauth_creds.json"],
    ),
    win_tool(
        "Antigravity",
        WinBase::Home,
        ".gemini",
        ("", ""),
        "GEMINI.md",
        &["antigravity", "antigravity-cli", "config"],
    ),
    win_tool(
        "Copilot CLI",
        WinBase::Home,
        ".copilot",
        ("COPILOT_HOME", ""),
        "copilot-instructions.md",
        &["config.json", "session-state"],
    ),
    WinTool {
        claude: Claude::Instead,
        ..win_tool("opencode", WinBase::Home, ".config/opencode", ("XDG_CONFIG_HOME", "opencode"), "AGENTS.md", &["."])
    },
    WinTool {
        claude: Claude::Instead,
        ..win_tool("Kilo Code", WinBase::Home, ".config/kilo", ("XDG_CONFIG_HOME", "kilo"), "AGENTS.md", &["."])
    },
    WinTool {
        claude: Claude::Also,
        ..win_tool(
            "Devin",
            WinBase::AppData,
            "devin",
            ("DEVIN_CONFIG_HOME", ""),
            "AGENTS.md",
            &["config.json", "mcp_config.json", "cli"],
        )
    },
    WinTool {
        claude: Claude::Also,
        ..win_tool(
            "Grok",
            WinBase::Home,
            ".grok",
            ("GROK_HOME", ""),
            "AGENTS.md",
            &["config.toml", "sessions", "auth.json"],
        )
    },
    win_tool("Qwen Code", WinBase::Home, ".qwen", ("QWEN_HOME", ""), "QWEN.md", &["settings.json", "projects"]),
    win_tool(
        "Kimi Code",
        WinBase::Home,
        ".kimi-code",
        ("KIMI_CODE_HOME", ""),
        "AGENTS.md",
        &["config.toml", "sessions"],
    ),
    win_tool(
        "CodeBuddy",
        WinBase::Home,
        ".codebuddy",
        ("CODEBUDDY_CONFIG_DIR", ""),
        "CODEBUDDY.md",
        &["settings.json", "projects", "models.json", "mcp.json"],
    ),
    win_tool("Qoder", WinBase::Home, ".qoder", ("QODER_CONFIG_DIR", ""), "AGENTS.md", &["settings.json", "projects"]),
    win_tool(
        "Qoder CN",
        WinBase::Home,
        ".qoder-cn",
        ("QODERCN_CONFIG_DIR", ""),
        "AGENTS.md",
        &["settings.json", "projects"],
    ),
    win_tool("TRAE CLI", WinBase::Home, ".trae", ("", ""), "AGENTS.md", &["traecli.toml"]),
    win_tool("Cline", WinBase::Home, ".cline", ("CLINE_DIR", ""), "rules/codamend.md", &["data"]),
    WinTool {
        extra: WinExtra::VsCodeExt("saoudrizwan.claude-dev"),
        ..win_tool("Cline", WinBase::Documents, "Cline", ("", ""), "Rules/codamend.md", &[])
    },
    WinTool {
        extra: WinExtra::VsCodeExt("sourcegraph.amp"),
        ..win_tool("Amp", WinBase::Home, ".config/amp", ("", ""), "AGENTS.md", &["settings.json", "settings.jsonc"])
    },
    win_tool("Droid", WinBase::Home, ".factory", ("", ""), "AGENTS.md", &["settings.json", "sessions"]),
    WinTool {
        extra: WinExtra::CrushLocalState,
        ..win_tool(
            "Crush",
            WinBase::Home,
            ".config/crush",
            ("XDG_CONFIG_HOME", "crush"),
            "CRUSH.md",
            &["crush.json", "crushrc"],
        )
    },
    win_tool(
        "Goose",
        WinBase::AppData,
        "Block/goose/config",
        ("GOOSE_PATH_ROOT", "config"),
        ".goosehints",
        &["config.yaml", "permission.yaml", "AGENTS.md"],
    ),
    win_tool("Zed", WinBase::AppData, "Zed", ("", ""), "AGENTS.md", &["settings.json", "keymap.json"]),
    WinTool {
        extra: WinExtra::KiroIdeSettings,
        ..win_tool("Kiro", WinBase::Home, ".kiro", ("KIRO_HOME", ""), "steering/codamend.md", &["settings", "agents"])
    },
    WinTool {
        extra: WinExtra::VsCodeExt("augment.vscode-augment"),
        ..win_tool("Augment", WinBase::Home, ".augment", ("", ""), "rules/codamend.md", &["."])
    },
    WinTool {
        extra: WinExtra::NonEmptyOrVsCodeExt("rooveterinaryinc.roo-cline"),
        ..win_tool("Roo Code", WinBase::Home, ".roo", ("", ""), "rules/codamend.md", &[])
    },
    WinTool {
        extra: WinExtra::NonEmptyOrVsCodeExt("continue.continue"),
        ..win_tool("Continue", WinBase::Home, ".continue", ("CONTINUE_GLOBAL_DIR", ""), "rules/codamend.md", &[])
    },
];

/// 没有可靠的规则文件，只能把清单复制进它的设置里：(名字, 用过的痕迹)。
const PASTE: &[(&str, &str)] = &[("Cursor", ".cursor"), ("Trae", ".trae/user_rules"), ("Trae", ".trae-cn")];

/// 这台机器上的一个规则文件，和读它的工具。
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Target {
    pub name: String,
    pub file: PathBuf,
}

/// 同一份规则可能由不同工具、不同路径读到。保留第一次出现的顺序，每个候选只解析一次真实路径。
#[derive(Default)]
struct Targets {
    files: Vec<Target>,
    index: HashMap<PathBuf, usize>,
}

impl Targets {
    fn add(&mut self, label: &str, mut file: PathBuf, claude: Claude) {
        if label == "Codex" {
            file = codex_file(file);
        }
        let shares = claude == Claude::Also || claude == Claude::Instead && !file.exists();
        if shares && let Some(first) = self.files.first().filter(|f| f.name.starts_with("Claude Code")) {
            file = first.file.clone();
        }
        let real = sys::real_path(&file);
        if let Some(&pos) = self.index.get(&real) {
            let name = &mut self.files[pos].name;
            name.push('、');
            name.push_str(label);
        } else {
            self.index.insert(real, self.files.len());
            self.files.push(Target { name: label.into(), file });
        }
    }
}

pub(super) fn codex_file(file: PathBuf) -> PathBuf {
    let winner = file.with_file_name("AGENTS.override.md");
    if fs::metadata(&winner).is_ok_and(|m| m.is_file() && m.len() > 0) { winner } else { file }
}

/// 本机用过哪些 AI 工具。`env` 要取自用户的终端：换了配置目录的变量写在启动脚本里。
#[cfg(unix)]
pub fn targets(home: &Path, env: &dyn Fn(&str) -> Option<String>) -> Vec<Target> {
    let mut out = Targets::default();
    for t in TOOLS {
        let moved = env(t.var.0).map(PathBuf::from).filter(|dir| dir.is_absolute());
        let dir = moved.map_or_else(|| home.join(t.dir), |dir| dir.join(t.var.1));
        let file = dir.join(t.file);
        if !file.exists() && !t.signs.iter().any(|sign| dir.join(sign).exists()) {
            continue;
        }
        out.add(t.name, file, t.claude);
    }
    out.files
}

#[cfg(windows)]
pub fn targets(home: &Path, env: &dyn Fn(&str) -> Option<String>) -> Vec<Target> {
    let appdata = env_dir(env, &["APPDATA", "AppData"]).unwrap_or_else(|| join_win(home, r"AppData\Roaming"));
    let local_appdata =
        env_dir(env, &["LOCALAPPDATA", "LocalAppData"]).unwrap_or_else(|| join_win(home, r"AppData\Local"));
    let documents = documents_dir(home, env);
    let mut out = Targets::default();
    for t in WIN_TOOLS {
        let moved =
            (!t.var.0.is_empty()).then(|| env(t.var.0)).flatten().map(PathBuf::from).filter(|d| d.is_absolute());
        let base = match t.base {
            WinBase::Home => home,
            WinBase::AppData => &appdata,
            WinBase::Documents => &documents,
        };
        let dir = moved.as_ref().map_or_else(|| join_win(base, t.dir), |d| join_win(d, t.var.1));
        let mut file = join_win(&dir, t.file);
        // Goose 默认读 `.goosehints`，同时认 `AGENTS.md`；用户已经写了后者就跟着它走。
        if t.name == "Goose" {
            let alt = join_win(&dir, "AGENTS.md");
            if (!file.exists() || !super::is_on(&file) && super::is_on(&alt)) && alt.is_file() {
                file = alt;
            }
        }
        let extra_used = match t.extra {
            WinExtra::None => false,
            WinExtra::ClaudeHomeJson => moved.is_none() && join_win(home, ".claude.json").is_file(),
            WinExtra::CrushLocalState => moved.is_none() && join_win(&local_appdata, "crush").is_dir(),
            WinExtra::KiroIdeSettings => moved.is_none() && join_win(&appdata, r"Kiro\User\settings.json").is_file(),
            WinExtra::VsCodeExt(ext) => {
                (t.base == WinBase::Documents && dir_non_empty(&join_win(&dir, "Rules")))
                    || moved.is_none() && vs_code_ext_used(&appdata, ext)
            }
            WinExtra::NonEmptyOrVsCodeExt(ext) => dir_non_empty(&dir) || vs_code_ext_used(&appdata, ext),
        };
        if !file.exists() && !t.signs.iter().any(|sign| join_win(&dir, sign).exists()) && !extra_used {
            continue;
        }
        let label = if t.name == "Cline" && t.base == WinBase::Documents && out.files.iter().any(|o| o.name == "Cline")
        {
            "Cline (VS Code)"
        } else {
            t.name
        };
        out.add(label, file, t.claude);
    }
    out.files
}

#[cfg(windows)]
pub(super) fn join_win(base: &Path, rel: &str) -> PathBuf {
    rel.split(['/', '\\']).filter(|s| !s.is_empty()).fold(base.to_path_buf(), |mut p, seg| {
        p.push(seg);
        p
    })
}

#[cfg(windows)]
fn env_dir(env: &dyn Fn(&str) -> Option<String>, names: &[&str]) -> Option<PathBuf> {
    names.iter().find_map(|name| env(name)).map(PathBuf::from).filter(|p| p.is_absolute())
}

#[cfg(windows)]
fn dir_non_empty(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|mut it| it.next().is_some())
}

#[cfg(windows)]
fn vs_code_ext_used(appdata: &Path, ext: &str) -> bool {
    [r"Code\User\globalStorage", r"Code - Insiders\User\globalStorage"]
        .into_iter()
        .any(|sub| dir_non_empty(&join_win(&join_win(appdata, sub), ext)))
}

/// 解析 Windows 系统“文档”目录（兼容 OneDrive 文档备份重定向）。
///
/// 传入虚拟家目录（单测隔离环境）时绝不读取宿主机真实的 KnownFolder 或注册表，防止越界触碰真实用户目录。
#[cfg(windows)]
fn documents_dir(home: &Path, env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    if sys::is_real_profile_home(home)
        && let Some(dir) = known_documents_dir().or_else(registry_personal_dir)
    {
        return dir;
    }
    if let Some(onedrive) = env_dir(env, &["OneDrive", "ONEDRIVE", "OneDriveConsumer", "OneDriveCommercial"]) {
        return join_win(&onedrive, "Documents");
    }
    join_win(home, "Documents")
}

/// 通过 `SHGetKnownFolderPath(FOLDERID_Documents)` 获取系统文档目录（带 `KF_FLAG_DONT_VERIFY` 确保纯只读不建目录）。
#[cfg(windows)]
pub(super) fn known_documents_dir() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;

    #[repr(C)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    // FOLDERID_Documents: {FDD39AD0-238F-46AF-ADB4-6C85480369C7}
    const FOLDERID_DOCUMENTS: Guid = Guid {
        data1: 0xFDD3_9AD0,
        data2: 0x238F,
        data3: 0x46AF,
        data4: [0xAD, 0xB4, 0x6C, 0x85, 0x48, 0x03, 0x69, 0xC7],
    };
    const KF_FLAG_DONT_VERIFY: u32 = 0x0000_4000;

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHGetKnownFolderPath(
            rfid: *const Guid,
            dw_flags: u32,
            h_token: *mut core::ffi::c_void,
            ppsz_path: *mut *mut u16,
        ) -> i32;
    }

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoTaskMemFree(pv: *mut core::ffi::c_void);
    }

    crate::sys::warm_winsock_before_shell();
    let mut raw: *mut u16 = core::ptr::null_mut();
    // SAFETY: `FOLDERID_DOCUMENTS` 与输出指针 `raw` 均有效；无论成功与否均用 `CoTaskMemFree` 释放返回缓冲区。
    unsafe {
        let hr = SHGetKnownFolderPath(&FOLDERID_DOCUMENTS, KF_FLAG_DONT_VERIFY, core::ptr::null_mut(), &mut raw);
        let out = if hr == 0 && !raw.is_null() {
            let mut len = 0usize;
            while *raw.add(len) != 0 {
                len += 1;
            }
            let wide = core::slice::from_raw_parts(raw, len);
            Some(PathBuf::from(std::ffi::OsString::from_wide(wide))).filter(|p| p.is_absolute())
        } else {
            None
        };
        if !raw.is_null() {
            CoTaskMemFree(raw.cast());
        }
        out
    }
}

/// `SHGetKnownFolderPath` 不可用时回退只读查询 `HKCU\...\Explorer\User Shell Folders\Personal`。
#[cfg(windows)]
pub(super) fn registry_personal_dir() -> Option<PathBuf> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};

    type Hkey = isize;
    const HKEY_CURRENT_USER: Hkey = 0x8000_0001u32 as i32 as isize;
    const KEY_QUERY_VALUE: u32 = 0x0001;
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(hkey: Hkey, sub_key: *const u16, options: u32, sam_desired: u32, phk_result: *mut Hkey)
        -> i32;
        fn RegCloseKey(hkey: Hkey) -> i32;
        fn RegQueryValueExW(
            hkey: Hkey,
            value_name: *const u16,
            reserved: *mut u32,
            lp_type: *mut u32,
            lp_data: *mut u8,
            lpcb_data: *mut u32,
        ) -> i32;
    }

    let wide_nul = |s: &str| -> Vec<u16> { std::ffi::OsStr::new(s).encode_wide().chain([0]).collect() };
    let subkey = wide_nul(r"Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders");
    let name = wide_nul("Personal");
    let mut key: Hkey = 0;
    // SAFETY: 只读查询当前用户 `User Shell Folders\Personal`，缓冲区按字节长度读取并在退出前关闭句柄。
    unsafe {
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_QUERY_VALUE, &mut key) != 0 {
            return None;
        }
        let mut kind: u32 = 0;
        let mut bytes: u32 = 0;
        let rc =
            RegQueryValueExW(key, name.as_ptr(), core::ptr::null_mut(), &mut kind, core::ptr::null_mut(), &mut bytes);
        if rc != 0 || !matches!(kind, REG_SZ | REG_EXPAND_SZ) || !(2..=65_536).contains(&bytes) {
            _ = RegCloseKey(key);
            return None;
        }
        let mut buf = vec![0u16; (bytes as usize).div_ceil(2)];
        let mut actual = (buf.len() * 2) as u32;
        let rc = RegQueryValueExW(
            key,
            name.as_ptr(),
            core::ptr::null_mut(),
            &mut kind,
            buf.as_mut_ptr().cast(),
            &mut actual,
        );
        _ = RegCloseKey(key);
        if rc != 0 {
            return None;
        }
        buf.truncate((actual as usize) / 2);
        while buf.last() == Some(&0) {
            buf.pop();
        }
        let raw = PathBuf::from(std::ffi::OsString::from_wide(&buf)).to_str()?.to_owned();
        let expanded = if kind == REG_EXPAND_SZ {
            crate::win::vars::expand_percent(&raw, &|var| std::env::var(var).ok()).0
        } else {
            raw
        };
        Some(PathBuf::from(expanded)).filter(|p| p.is_absolute())
    }
}

/// 只能靠用户自己粘贴的工具。
pub fn paste_only(home: &Path) -> Vec<&'static str> {
    let mut out: Vec<&str> = PASTE.iter().filter(|(_, sign)| home.join(sign).exists()).map(|(name, _)| *name).collect();
    #[cfg(windows)]
    {
        for (name, rel) in [
            ("Cursor", r"AppData\Roaming\Cursor\User\globalStorage"),
            ("Trae", r"AppData\Roaming\Trae"),
            ("Trae", r"AppData\Roaming\Trae CN"),
        ] {
            if join_win(home, rel).exists() && !out.contains(&name) {
                out.push(name);
            }
        }
    }
    out.dedup();
    out
}
