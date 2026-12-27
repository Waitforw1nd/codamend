//! 终端输出的小工具。

use std::{io::IsTerminal, path::Path, sync::OnceLock};

fn colored() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::io::stdout().is_terminal()
            && std::env::var_os("NO_COLOR").is_none()
            && std::env::var("TERM").is_ok_and(|t| t != "dumb")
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
}
