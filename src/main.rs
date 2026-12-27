//! 同一个程序两种身份：以 `codamend` 启动时是管理工具，以 `node`、`python` 等名字启动时是垫片。

mod agents;
mod clean;
mod cli;
mod doctor;
mod git;
mod install;
mod journal;
mod model;
mod needs;
mod overview;
mod owner;
mod pkgs;
mod probe;
mod project;
mod rc;
mod refs;
mod rescue;
mod resolve;
mod scan;
mod shim;
mod state;
mod sys;
mod table;
mod ui;
mod venv;
mod version;
mod walk;
mod web;
mod win;

use std::{ffi::OsStr, path::Path, process::ExitCode};

#[derive(Debug, PartialEq, Eq)]
enum Entry {
    Cli,
    #[cfg(windows)]
    DoubleClickOpen,
    Shim(String),
}

#[cfg(windows)]
fn win_stem_lower(path: &Path) -> String {
    let raw = path.file_name().unwrap_or_default().to_string_lossy();
    let stem = match raw.rsplit_once('.') {
        Some((stem, ext)) if ext.eq_ignore_ascii_case("exe") && !stem.is_empty() => stem,
        _ => &raw,
    };
    stem.to_ascii_lowercase()
}

/// Windows 附加命令垫片同样以硬链接或独立 `.exe` 放在 `shims` / `extras` 下，`current_exe` 会返回该命令名本身，
/// 不能把它误当成用户把下载来的 `codamend.exe` 改了名字。
#[cfg(windows)]
fn in_shim_dir(exe: &Path) -> bool {
    let Some(dir) = exe.parent() else { return false };
    let Some(dir_name) = dir.file_name().and_then(|n| n.to_str()) else { return false };
    if !dir_name.eq_ignore_ascii_case("shims") && !dir_name.eq_ignore_ascii_case("extras") {
        return false;
    }
    dir.parent().is_some_and(|root| {
        let root_name = root.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        root_name.eq_ignore_ascii_case(".codamend")
            || root_name.eq_ignore_ascii_case("codamend")
            || root.join("state.json").exists()
            || root.join(r"bin\codamend.exe").exists()
    })
}

/// 返回垫片要接管的小写命令名；`None` 表示以管理工具身份启动。
#[cfg(windows)]
fn identify(exe: Option<&Path>, arg0: Option<&OsStr>) -> Option<String> {
    // Windows 调用方在 CreateProcessW 里可能传不带 .exe、大写或与程序无关的 argv[0]，优先信 GetModuleFileNameW。
    let real = exe.map(win_stem_lower).filter(|s| !s.is_empty());
    let arg = arg0.map(|a| win_stem_lower(Path::new(a))).filter(|s| !s.is_empty());
    let name = real.as_deref().or(arg.as_deref()).unwrap_or_default();
    let renamed = real.as_deref() == Some(name) && !exe.is_some_and(in_shim_dir);
    // 下载来的文件可能叫 codamend-windows-x64.exe 或 codamend (1).exe，剥去 .exe 后只看开头。
    let manage = name.starts_with("codamend") || name.is_empty() || (!shim::is_tool(name) && renamed);
    (!manage).then(|| name.to_owned())
}

#[cfg(not(windows))]
fn identify(exe: Option<&Path>, arg0: Option<&OsStr>) -> Option<String> {
    let name = arg0.and_then(|a| Path::new(a).file_name()).unwrap_or_default().to_string_lossy().into_owned();
    // 附加命令的垫片都是链接，指向名叫 codamend 的本体。程序文件自己叫别的名字，说明是用户改了名。
    let renamed = || exe.is_some_and(|p| p.file_name() == Some(OsStr::new(&name)));
    // 下载来的文件可能叫 codamend-linux-x64，只看开头。
    let manage = name.starts_with("codamend") || name.is_empty() || (!shim::is_tool(&name) && renamed());
    (!manage).then_some(name)
}

#[cfg(windows)]
fn decide(
    exe: Option<&Path>,
    arg0: Option<&OsStr>,
    no_extra_args: bool,
    is_double_clicked: impl FnOnce() -> bool,
) -> Entry {
    match identify(exe, arg0) {
        Some(tool) => Entry::Shim(tool),
        None if no_extra_args && is_double_clicked() => Entry::DoubleClickOpen,
        None => Entry::Cli,
    }
}

#[cfg(not(windows))]
fn decide(exe: Option<&Path>, arg0: Option<&OsStr>) -> Entry {
    match identify(exe, arg0) {
        Some(tool) => Entry::Shim(tool),
        None => Entry::Cli,
    }
}

#[cfg(windows)]
fn open_double_clicked() -> ExitCode {
    sys::hide_console_window();
    let open = || -> anyhow::Result<()> {
        let mut ctx = state::Ctx::load()?;
        sys::sweep();
        install::sweep(&ctx);
        web::open(&mut ctx, false, false)
    };
    match open() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("codamend: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    sys::restore_sigpipe();
    let exe = std::env::current_exe().ok();
    let mut args = std::env::args_os();
    let arg0 = args.next();
    #[cfg(windows)]
    {
        let no_extra_args = args.next().is_none();
        match decide(exe.as_deref(), arg0.as_deref(), no_extra_args, sys::is_double_clicked) {
            Entry::Cli => cli::run(),
            Entry::DoubleClickOpen => open_double_clicked(),
            Entry::Shim(tool) => shim::run(&tool),
        }
    }
    #[cfg(not(windows))]
    match decide(exe.as_deref(), arg0.as_deref()) {
        Entry::Cli => cli::run(),
        Entry::Shim(tool) => shim::run(&tool),
    }
}

#[cfg(test)]
mod main_tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn main_identifies_windows_exe_variants_and_shims() {
        let check = |exe: Option<&str>, arg0: Option<&str>| identify(exe.map(Path::new), arg0.map(OsStr::new));

        // 各种下载与重命名形态的 codamend 本体都进管理入口。
        for exe in [
            r"C:\Users\Admin\Downloads\codamend.exe",
            r"C:\Users\Admin\Downloads\CODAMEND.EXE",
            r"C:\Users\Admin\Downloads\codamend-windows-x64.exe",
            r"C:\Users\Admin\Downloads\codamend (1).exe",
            r"C:\Users\Admin\Downloads\CODAMEND (1).EXE",
            r"C:\Users\Admin\.codamend\bin\codamendw.exe",
            r"C:\Users\Admin\Desktop\my-env-helper.exe",
        ] {
            assert_eq!(check(Some(exe), Some("NODE.EXE")), None, "{exe}");
            assert_eq!(check(Some(exe), None), None, "{exe}");
        }
        assert_eq!(check(None, Some("CODAMEND.EXE")), None);
        assert_eq!(check(None, Some("codamend (1).exe")), None);
        assert_eq!(check(None, None), None);

        // 运行时垫片硬链接不论大小写或 argv[0] 传什么，一律剥去 .exe 转小写进入垫片。
        let tools = [
            (r"C:\Program Files\codamend\shims\NODE.EXE", "CODAMEND", "node"),
            (r"C:\Users\Admin\.codamend\shims\npm.exe", "npm", "npm"),
            (r"C:\Users\Admin\.codamend\shims\PYTHON3.12.EXE", "-V", "python3.12"),
            (r"C:\Users\Admin\.codamend\shims\PIP3.12.EXE", "pip3.12", "pip3.12"),
            (r"C:\Users\Admin\.codamend\current\java\bin\JAVAC.EXE", "javac", "javac"),
            (r"C:\Users\Admin\.codamend\shims\GO.EXE", "go", "go"),
        ];
        for (exe, arg0, want) in tools {
            assert_eq!(check(Some(exe), Some(arg0)).as_deref(), Some(want), "{exe}");
        }
        assert_eq!(check(None, Some("NODE.EXE")).as_deref(), Some("node"));
        assert_eq!(check(None, Some("tsc.exe")).as_deref(), Some("tsc"));

        // 托管垫片目录里的全局包附加命令（如 tsc.exe）必须进垫片，不能误判成用户改名的本体。
        let dir = sys::temp_dir("run");
        let extra = dir.join(r".codamend\extras\TSC.EXE");
        assert_eq!(identify(Some(&extra), Some(OsStr::new("TSC"))).as_deref(), Some("tsc"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(windows)]
    #[test]
    fn main_double_click_routes_to_web_only_without_args() {
        let exe = Some(Path::new(r"C:\Users\Admin\Downloads\codamend (1).exe"));
        let arg0 = Some(OsStr::new("codamend (1).exe"));

        // 资源管理器无参双击：转入打开本地网页流程。
        assert_eq!(decide(exe, arg0, true, || true), Entry::DoubleClickOpen);
        // 已有终端或后台无窗口无参调用：保持打印终端总览，不弹浏览器。
        assert_eq!(decide(exe, arg0, true, || false), Entry::Cli);
        // 带子命令或参数启动时：绝不触发双击判定。
        assert_eq!(decide(exe, arg0, false, || panic!("带参数启动不应检查双击状态")), Entry::Cli);
        // 作为垫片无参启动（如 node REPL）时：直走垫片，绝不触发双击判定。
        let node = Some(Path::new(r"C:\Program Files\codamend\shims\NODE.EXE"));
        assert_eq!(
            decide(node, Some(OsStr::new("node")), true, || panic!("垫片启动不应检查双击状态")),
            Entry::Shim("node".into()),
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn main_unix_identifies_links_and_renamed_binaries() {
        let check = |exe: &str, arg0: &str| decide(Some(Path::new(exe)), Some(OsStr::new(arg0)));
        assert_eq!(check("/home/u/.codamend/bin/codamend", "codamend"), Entry::Cli);
        assert_eq!(check("/tmp/codamend-linux-x64", "./codamend-linux-x64"), Entry::Cli);
        assert_eq!(check("/tmp/my-helper", "./my-helper"), Entry::Cli);
        assert_eq!(check("/home/u/.codamend/bin/codamend", "/home/u/.codamend/shims/node"), Entry::Shim("node".into()));
        assert_eq!(check("/home/u/.codamend/bin/codamend", "/home/u/.codamend/extras/tsc"), Entry::Shim("tsc".into()));
    }
}
