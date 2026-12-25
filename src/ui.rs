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
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// 写进命令里的路径，能直接照抄：有空格之类的字符时加引号。
pub fn arg(path: &Path, home: &Path) -> String {
    let shown = tilde(path, home);
    let plain = |c: char| c.is_alphanumeric() || "/._-+@:=,%".contains(c);
    if shown.trim_start_matches('~').chars().all(plain) { shown } else { crate::sys::quote(path) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_in_commands_can_be_pasted() {
        let home = Path::new("/home/u");
        assert_eq!(arg(Path::new("/home/u/jdk-17.0.9+9"), home), "~/jdk-17.0.9+9");
        assert_eq!(arg(Path::new("/home/u/我的 项目/it's"), home), r"'/home/u/我的 项目/it'\''s'");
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
