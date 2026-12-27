//! 终端输出的小工具。

#[cfg(unix)]
use std::io::IsTerminal;
use std::{fmt::Write as _, path::Path, sync::OnceLock};

static COLORED: OnceLock<bool> = OnceLock::new();

#[cfg(any(windows, test))]
fn decide_color(out_vt: bool, err_vt: bool, no_color: bool, term: Option<&str>) -> bool {
    !no_color && !term.is_some_and(|t| t.eq_ignore_ascii_case("dumb")) && out_vt && err_vt
}

#[cfg(unix)]
pub struct ConsoleGuard;

#[cfg(unix)]
pub fn init_console() -> ConsoleGuard {
    ConsoleGuard
}

#[cfg(windows)]
pub struct ConsoleGuard {
    restore_cp: Option<u32>,
}

#[cfg(windows)]
impl Drop for ConsoleGuard {
    fn drop(&mut self) {
        if let Some(cp) = self.restore_cp {
            use std::io::Write;
            let _ = std::io::stdout().flush();
            let _ = std::io::stderr().flush();
            win_console::restore_output_cp(cp);
        }
    }
}

#[cfg(windows)]
pub fn init_console() -> ConsoleGuard {
    let (can_color, restore_cp) = win_console::setup();
    let _ = COLORED.set(can_color);
    ConsoleGuard { restore_cp }
}

#[cfg(windows)]
mod win_console {
    use std::{ffi::c_void, io::IsTerminal};

    type Handle = *mut c_void;

    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    const STD_ERROR_HANDLE: u32 = -12i32 as u32;
    const INVALID_HANDLE_VALUE: Handle = (-1isize) as Handle;
    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;
    const CP_UTF8: u32 = 65001;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(std_handle: u32) -> Handle;
        fn GetConsoleMode(console_handle: Handle, mode: *mut u32) -> i32;
        fn SetConsoleMode(console_handle: Handle, mode: u32) -> i32;
        fn GetConsoleOutputCP() -> u32;
        fn SetConsoleOutputCP(wCodePageID: u32) -> i32;
    }

    /// 返回 `(是否为真实控制台句柄, 是否可用 ANSI 转义码)`。
    fn probe_handle_vt(std_handle: u32, is_term: bool) -> (bool, bool) {
        // SAFETY: `GetStdHandle` 只读查询进程标准句柄，传入标准常量无内存安全前提。
        let handle = unsafe { GetStdHandle(std_handle) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return (false, false);
        }
        let mut mode = 0u32;
        // SAFETY: `mode` 为栈上有效 `u32` 指针；非控制台句柄（如管道、文件）时安全返回 0。
        if unsafe { GetConsoleMode(handle, &mut mode) } != 0 {
            if mode & ENABLE_VIRTUAL_TERMINAL_PROCESSING != 0 {
                return (true, true);
            }
            // SAFETY: 仅在已确认句柄是控制台时尝试附加 `ENABLE_VIRTUAL_TERMINAL_PROCESSING`，不支持的旧控制台返回 0。
            let ok = unsafe { SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) } != 0;
            return (true, ok);
        }
        // 非 Win32 控制台句柄：PowerShell / cmd 管道与文件重定向的 `is_term` 为 false；仅 MSYS / mintty 伪终端为 true。
        let pty_vt = is_term && std::env::var("TERM").is_ok_and(|t| !t.is_empty() && !t.eq_ignore_ascii_case("dumb"));
        (false, pty_vt)
    }

    pub(super) fn detect_color() -> bool {
        let (_, out_vt) = probe_handle_vt(STD_OUTPUT_HANDLE, std::io::stdout().is_terminal());
        let (_, err_vt) = probe_handle_vt(STD_ERROR_HANDLE, std::io::stderr().is_terminal());
        super::decide_color(
            out_vt,
            err_vt,
            std::env::var_os("NO_COLOR").is_some(),
            std::env::var("TERM").ok().as_deref(),
        )
    }

    pub(super) fn setup() -> (bool, Option<u32>) {
        let (out_con, out_vt) = probe_handle_vt(STD_OUTPUT_HANDLE, std::io::stdout().is_terminal());
        let (err_con, err_vt) = probe_handle_vt(STD_ERROR_HANDLE, std::io::stderr().is_terminal());
        let can_color = super::decide_color(
            out_vt,
            err_vt,
            std::env::var_os("NO_COLOR").is_some(),
            std::env::var("TERM").ok().as_deref(),
        );
        // 仅在存在真实控制台句柄时临时切到 UTF-8 代码页，退出时还原，不污染父 shell 的活动代码页；管道输出本来就是 UTF-8。
        let restore_cp = if out_con || err_con {
            // SAFETY: 无参数查询与设置当前控制台输出代码页；无控制台时返回 0。
            unsafe {
                let old = GetConsoleOutputCP();
                if old != 0 && old != CP_UTF8 && SetConsoleOutputCP(CP_UTF8) != 0 { Some(old) } else { None }
            }
        } else {
            None
        };
        (can_color, restore_cp)
    }

    pub(super) fn restore_output_cp(cp: u32) {
        // SAFETY: 恢复本进程启动时记录的代码页；若中途已 `FreeConsole()` 则安全返回 0。
        unsafe { _ = SetConsoleOutputCP(cp) };
    }

    #[cfg(test)]
    pub(super) fn current_output_cp() -> u32 {
        // SAFETY: 只读查询当前控制台输出代码页。
        unsafe { GetConsoleOutputCP() }
    }
}

fn colored() -> bool {
    *COLORED.get_or_init(|| {
        #[cfg(unix)]
        {
            std::io::stdout().is_terminal()
                && std::env::var_os("NO_COLOR").is_none()
                && std::env::var("TERM").is_ok_and(|t| t != "dumb")
        }
        #[cfg(windows)]
        {
            win_console::detect_color()
        }
    })
}

fn paint(code: &str, s: &str) -> String {
    if colored() { format!("\x1b[{code}m{s}\x1b[0m") } else { s.to_owned() }
}
pub fn bold(s: &str) -> String {
    paint("1", s)
}
pub fn dim(s: &str) -> String {
    paint("2", s)
}
pub fn red(s: &str) -> String {
    paint("31", s)
}
pub fn green(s: &str) -> String {
    paint("32", s)
}
pub fn yellow(s: &str) -> String {
    paint("33", s)
}
pub fn cyan(s: &str) -> String {
    paint("36", s)
}

/// 显示宽度：中日韩字符与全角标点占两格，颜色控制码不占位。
pub fn width(s: &str) -> usize {
    let mut n = 0;
    let mut escape = false;
    for c in s.chars() {
        match c {
            '\x1b' => escape = true,
            _ if escape => escape = c != 'm',
            '\u{1100}'..='\u{115f}'
            | '\u{2e80}'..='\u{a4cf}'
            | '\u{ac00}'..='\u{d7a3}'
            | '\u{f900}'..='\u{faff}'
            | '\u{fe30}'..='\u{fe6f}'
            | '\u{ff00}'..='\u{ff60}'
            | '\u{ffe0}'..='\u{ffe6}'
            | '\u{1f300}'..='\u{1faff}'
            | '\u{20000}'..='\u{3fffd}' => n += 2,
            _ => n += 1,
        }
    }
    n
}

pub fn pad(s: &str, w: usize) -> String {
    format!("{s}{}", " ".repeat(w.saturating_sub(width(s))))
}

/// 按列对齐打印，最后一列不补空格。
pub fn table(indent: usize, rows: &[Vec<String>]) {
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> =
        (0..cols).map(|c| rows.iter().filter_map(|r| r.get(c)).map(|s| width(s)).max().unwrap_or(0)).collect();
    for row in rows {
        let mut line = " ".repeat(indent);
        for (i, cell) in row.iter().enumerate() {
            if i + 1 == row.len() { line.push_str(cell) } else { line.push_str(&pad(cell, widths[i] + 2)) }
        }
        println!("{}", line.trim_end());
    }
}

pub fn human(bytes: u64) -> String {
    let mut n = bytes as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if n < 1024.0 {
            return if unit == "B" || n >= 100.0 { format!("{n:.0} {unit}") } else { format!("{n:.1} {unit}") };
        }
        n /= 1024.0;
    }
    format!("{n:.1} TB")
}

pub fn tilde(path: &Path, home: &Path) -> String {
    #[cfg(unix)]
    {
        match path.strip_prefix(home) {
            Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
            Ok(rest) => format!("~/{}", rest.display()),
            Err(_) => path.display().to_string(),
        }
    }
    #[cfg(windows)]
    {
        let _ = home;
        path.display().to_string()
    }
}

/// 写进命令里的路径，能直接照抄：有空格之类的字符时加引号。
pub fn arg(path: &Path, home: &Path) -> String {
    #[cfg(unix)]
    {
        let shown = tilde(path, home);
        let plain = |c: char| c.is_alphanumeric() || "/._-+@:=,%".contains(c);
        if shown.trim_start_matches('~').chars().all(plain) { shown } else { crate::sys::quote(path) }
    }
    #[cfg(windows)]
    {
        CommandDialect::host().path_arg(path, home)
    }
}

/// 写进命令首词（命令位）的可执行文件路径：PowerShell 下若路径带引号则自动前置 `& `。
pub fn cmd_path(exe: &Path, home: &Path) -> String {
    #[cfg(unix)]
    {
        arg(exe, home)
    }
    #[cfg(windows)]
    {
        CommandDialect::host().call_program(exe, home)
    }
}

/// 把 JSON 字符串里的非 ASCII 字符转为标准 `\uXXXX` 转义（超出 BMP 的编码为 UTF-16 代理对）。
///
/// Windows PowerShell 5.1 读外部程序管道时默认按活动代码页（如 GBK 936）而非 UTF-8 解码，
/// 裸 UTF-8 中文既会乱码，奇数字节（如 `张三\` 里的 `0x89 0x5C`）还会吞掉转义反斜杠吃掉右引号导致 `ConvertFrom-Json` 语法报错。
pub fn json_ascii(json: &str) -> String {
    if json.is_ascii() {
        return json.to_owned();
    }
    let mut out = String::with_capacity(json.len() + json.len() / 4);
    let mut utf16 = [0u16; 2];
    for c in json.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            for unit in c.encode_utf16(&mut utf16) {
                let _ = write!(out, "\\u{unit:04x}");
            }
        }
    }
    out
}

/// 写进网页与 AI 清单的命令方言抽象。
///
/// Windows 上粘贴目标可能是 Windows PowerShell 5.1（不支持 `&&`）、PowerShell 7、`cmd.exe`（不展开 `~`）
/// 或 Git Bash（反斜杠是转义符），所有 Windows 方言一律输出全路径、绝不使用 `~`。
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandDialect {
    /// Linux / macOS POSIX shell（`sh`、`bash`、`zsh`）。
    Posix,
    /// Windows PowerShell 5.1（默认安装，不支持 `&&`）。
    PowerShell,
    /// PowerShell 7+ (`pwsh`)。
    PowerShell7,
    /// Windows `cmd.exe`。
    Cmd,
    /// Windows 上的 Git Bash / MSYS2（路径统一用正斜杠，不写 `~`）。
    GitBash,
}

#[allow(dead_code)]
impl CommandDialect {
    pub const fn host() -> Self {
        if cfg!(windows) { Self::PowerShell } else { Self::Posix }
    }

    /// 把路径格式化成命令参数（Windows 侧一律不用 `~`）。
    pub fn path_arg(self, path: &Path, home: &Path) -> String {
        match self {
            Self::Posix => {
                let shown = match path.strip_prefix(home) {
                    Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
                    Ok(rest) => format!("~/{}", rest.display()),
                    Err(_) => path.display().to_string(),
                };
                let plain = |c: char| c.is_alphanumeric() || "/._-+@:=,%".contains(c);
                if shown.trim_start_matches('~').chars().all(plain) {
                    shown
                } else {
                    format!("'{}'", path.display().to_string().replace('\'', r"'\''"))
                }
            }
            Self::PowerShell | Self::PowerShell7 => {
                let raw = path.display().to_string();
                let plain = |c: char| c.is_alphanumeric() || r"\:/._-+@=".contains(c);
                if !raw.is_empty() && !raw.starts_with(['-', '@']) && raw.chars().all(plain) {
                    raw
                } else {
                    format!("'{}'", raw.replace('\'', "''"))
                }
            }
            Self::Cmd => {
                let raw = path.display().to_string();
                let plain = |c: char| c.is_alphanumeric() || r"\:/._-+@=".contains(c);
                if !raw.is_empty() && raw.chars().all(plain) {
                    raw
                } else {
                    format!("\"{}\"", raw.replace('"', "\"\""))
                }
            }
            Self::GitBash => {
                let raw = path.display().to_string().replace('\\', "/");
                let plain = |c: char| c.is_alphanumeric() || "/:._-+@=".contains(c);
                if !raw.is_empty() && !raw.starts_with('-') && raw.chars().all(plain) {
                    raw
                } else {
                    format!("'{}'", raw.replace('\'', r"'\''"))
                }
            }
        }
    }

    /// 把可执行文件格式化成位于命令首词的调用写法（PowerShell 中带引号的路径前必须加 `& `）。
    pub fn call_program(self, exe: &Path, home: &Path) -> String {
        let formatted = self.path_arg(exe, home);
        match self {
            Self::PowerShell | Self::PowerShell7 if formatted.starts_with(['\'', '"']) => format!("& {formatted}"),
            _ => formatted,
        }
    }

    /// 串联两条前后依赖的命令（前一条成功才执行后一条）。
    pub fn chain(self, first: &str, second: &str) -> String {
        match self {
            Self::PowerShell => format!("{first}; if ($?) {{ {second} }}"),
            Self::Posix | Self::PowerShell7 | Self::Cmd | Self::GitBash => format!("{first} && {second}"),
        }
    }

    /// 临时将若干目录排到 `PATH` 最前面并运行命令。
    pub fn with_path_prefix(self, dirs: &[&Path], command: &str, home: &Path) -> String {
        if dirs.is_empty() {
            return command.to_owned();
        }
        match self {
            Self::Posix => {
                let joined = dirs.iter().map(|d| self.path_arg(d, home)).collect::<Vec<_>>().join(":");
                format!("PATH={joined}:$PATH {command}")
            }
            Self::GitBash => {
                let joined =
                    dirs.iter().map(|d| d.display().to_string().replace('\\', "/")).collect::<Vec<_>>().join(":");
                format!("PATH='{}':\"$PATH\" {command}", joined.replace('\'', r"'\''"))
            }
            Self::PowerShell | Self::PowerShell7 => {
                let joined =
                    dirs.iter().map(|d| d.display().to_string().replace('\'', "''")).collect::<Vec<_>>().join(";");
                format!("$env:PATH = '{joined};' + $env:PATH; {command}")
            }
            Self::Cmd => {
                let joined =
                    dirs.iter().map(|d| d.display().to_string().replace('"', "")).collect::<Vec<_>>().join(";");
                format!("set \"PATH={joined};%PATH%\" && {command}")
            }
        }
    }

    /// 将目录改名挪开的命令（如移走不可信的 `.venv`；PowerShell 必须加 `-ErrorAction Stop` 防止失败后继续跑后续语句）。
    pub fn move_aside(self, from: &Path, to: &Path, home: &Path) -> String {
        let (a, b) = (self.path_arg(from, home), self.path_arg(to, home));
        match self {
            Self::Posix | Self::GitBash => format!("mv {a} {b}"),
            Self::PowerShell | Self::PowerShell7 => {
                format!("Move-Item -LiteralPath {a} -Destination {b} -ErrorAction Stop")
            }
            Self::Cmd => format!("move {a} {b}"),
        }
    }

    /// 切换到指定目录的命令（PowerShell 用 `-LiteralPath` 防 `[]` 通配符与跨盘，Cmd 用 `cd /d` 支持跨盘）。
    pub fn change_dir(self, dir: &Path, home: &Path) -> String {
        let target = self.path_arg(dir, home);
        match self {
            Self::Posix | Self::GitBash => format!("cd {target}"),
            Self::PowerShell | Self::PowerShell7 => format!("Set-Location -LiteralPath {target}"),
            Self::Cmd => format!("cd /d {target}"),
        }
    }

    /// 在当前会话中清除污染环境变量的命令。
    pub fn unset_var(self, name: &str) -> String {
        match self {
            Self::Posix | Self::GitBash => format!("unset {name}"),
            Self::PowerShell | Self::PowerShell7 => format!("$env:{name} = $null"),
            Self::Cmd => format!("set \"{name}=\""),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn paths_in_commands_can_be_pasted() {
        let home = Path::new("/home/u");
        assert_eq!(arg(Path::new("/home/u/jdk-17.0.9+9"), home), "~/jdk-17.0.9+9");
        assert_eq!(arg(Path::new("/home/u/我的 项目/it's"), home), r"'/home/u/我的 项目/it'\''s'");
    }

    #[test]
    fn windows_command_dialects_never_use_tilde_and_handle_spaces_and_chinese() {
        let home = Path::new(r"C:\Users\张 三");
        let exe = Path::new(r"C:\Users\张 三\AppData\Local\Programs\Python\Python312\python.exe");
        let plain = Path::new(r"C:\Tools\node\node.exe");

        assert_eq!(CommandDialect::PowerShell.path_arg(plain, home), r"C:\Tools\node\node.exe");
        assert_eq!(CommandDialect::PowerShell.call_program(plain, home), r"C:\Tools\node\node.exe");
        assert_eq!(
            CommandDialect::PowerShell.call_program(exe, home),
            r"& 'C:\Users\张 三\AppData\Local\Programs\Python\Python312\python.exe'"
        );
        assert_eq!(
            CommandDialect::Cmd.call_program(exe, home),
            r#""C:\Users\张 三\AppData\Local\Programs\Python\Python312\python.exe""#
        );
        assert_eq!(
            CommandDialect::GitBash.call_program(exe, home),
            r"'C:/Users/张 三/AppData/Local/Programs/Python/Python312/python.exe'"
        );
        assert_eq!(CommandDialect::PowerShell.chain("a", "b"), "a; if ($?) { b }");
        assert_eq!(CommandDialect::PowerShell7.chain("a", "b"), "a && b");
        assert_eq!(CommandDialect::Cmd.chain("a", "b"), "a && b");
        assert_eq!(
            CommandDialect::PowerShell.change_dir(Path::new(r"D:\app\routes\[id]"), home),
            r"Set-Location -LiteralPath 'D:\app\routes\[id]'"
        );
        assert_eq!(CommandDialect::PowerShell.path_arg(Path::new(r"@scope\pkg"), home), r"'@scope\pkg'");
        assert_eq!(CommandDialect::Cmd.change_dir(Path::new(r"D:\app"), home), r"cd /d D:\app");
    }

    #[test]
    fn aligns_mixed_width_text() {
        assert_eq!(width("场景 node"), 9);
        assert_eq!(width("\x1b[31m红\x1b[0m"), 2);
        assert_eq!(pad("中", 4), "中  ");
        assert_eq!(
            (human(512).as_str(), human(1536).as_str(), human(300 << 20).as_str()),
            ("512 B", "1.5 KB", "300 MB")
        );
    }

    #[test]
    fn color_decision_disables_ansi_on_pipes_legacy_consoles_no_color_or_dumb_term() {
        // Windows 终端默认没有 TERM 变量，只要两个标准句柄都支持 VT 且未设 NO_COLOR 就可着色。
        assert!(decide_color(true, true, false, None));
        assert!(decide_color(true, true, false, Some("xterm-256color")));
        // 任一句柄不支持 VT（管道重定向、文件重定向或极老控制台）时必须退回纯文本。
        assert!(!decide_color(false, true, false, None));
        assert!(!decide_color(true, false, false, None));
        assert!(!decide_color(false, false, false, None));
        // NO_COLOR 或 TERM=dumb 时强制关闭 ANSI。
        assert!(!decide_color(true, true, true, None));
        assert!(!decide_color(true, true, false, Some("dumb")));
        assert!(!decide_color(true, true, false, Some("DUMB")));
    }

    #[cfg(windows)]
    #[test]
    fn init_console_preserves_parent_console_code_page_after_drop() {
        let before = win_console::current_output_cp();
        {
            let _guard = init_console();
        }
        assert_eq!(win_console::current_output_cp(), before);
    }

    #[test]
    fn json_ascii_escapes_bmp_and_surrogate_pairs_without_corrupting_backslashes() {
        let original = serde_json::json!({
            "path": r"C:\Users\张三\",
            "project": r#"D:\项目 [v1]\测试 "引号" '单引号'"#,
            "rare": "常规中文·●—生僻字𠀀𠮷𪚥🚀\n第二行\t完",
            "count": 42,
        });
        let pretty = serde_json::to_string_pretty(&original).unwrap();
        let ascii = json_ascii(&pretty);
        assert!(ascii.is_ascii(), "输出必须是纯 ASCII：{ascii}");
        assert!(ascii.contains(r"\u5f20\u4e09\\"), "反斜杠不能与 Unicode 转义粘连：{ascii}");
        assert!(ascii.contains(r"\ud842\udfb7") && ascii.contains(r"\ud869\udea5") && ascii.contains(r"\ud83d\ude80"));
        let decoded: serde_json::Value = serde_json::from_str(&ascii).unwrap();
        assert_eq!(decoded, original);
    }

    #[cfg(windows)]
    #[test]
    fn json_ascii_roundtrips_through_powershell_5_1_gbk_pipeline_convert_from_json() {
        // 特意包含会在 GBK 936 下吞掉反斜杠并吃掉右引号的 `张三\`，以及超出 GBK/BMP 的生僻字 `𠮷𪚥` 与 emoji。
        let want_path = r"C:\Users\张三\";
        let want_dir = r"D:\工作区\项目 (x86) [v1]\测试's Dir";
        let want_note = "诊断：未安装的应用商店占位程序 ● 生僻字𠀀𠮷𪚥 🚀 \"双引号\"\n第二行";
        let payload = serde_json::json!({
            "attached": false,
            "path": want_path,
            "dir": want_dir,
            "note": want_note,
        });
        let ascii = json_ascii(&serde_json::to_string_pretty(&payload).unwrap());
        assert!(ascii.is_ascii());

        let dir = crate::sys::temp_dir("run");
        let json_file = dir.join("scan-output.json");
        std::fs::write(&json_file, &ascii).unwrap();

        // 在 Windows PowerShell 5.1 中显式把管道解码设为 GBK (936)，通过原生外部进程管道 `cmd /d /c type ... | ConvertFrom-Json`
        // 解析，再把解析出的字段按 UTF-8 十六进制打回给 Rust 逐字节比对（避开 PS 自身控制台 stdout 代码页对生僻字的二次损耗）。
        let file_arg = CommandDialect::PowerShell.path_arg(&json_file, Path::new(r"C:\"));
        let script = format!(
            "$ErrorActionPreference = 'Stop'; \
             [Console]::OutputEncoding = [System.Text.Encoding]::GetEncoding(936); \
             $obj = (cmd.exe /d /c type {file_arg} | ConvertFrom-Json); \
             foreach ($s in @($obj.path, $obj.dir, $obj.note)) {{ \
                 $bytes = [System.Text.Encoding]::UTF8.GetBytes([string]$s); \
                 Write-Output ([System.BitConverter]::ToString($bytes).Replace('-', '')) \
             }}"
        );
        let out = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(out.status.success(), "PowerShell ConvertFrom-Json 失败：{}", String::from_utf8_lossy(&out.stderr));
        let decode_hex = |hex: &str| -> String {
            let bytes: Vec<u8> =
                (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()).collect();
            String::from_utf8(bytes).unwrap()
        };
        let lines: Vec<String> = String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(decode_hex)
            .collect();
        assert_eq!(lines, vec![want_path.to_owned(), want_dir.to_owned(), want_note.to_owned()]);
    }
}
