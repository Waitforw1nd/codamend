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

fn main() -> ExitCode {
    sys::restore_sigpipe();
    let name = std::env::args_os().next().unwrap_or_default();
    let name = Path::new(&name).file_name().unwrap_or_default().to_string_lossy().into_owned();
    // 附加命令的垫片都是链接，指向名叫 codamend 的本体。程序文件自己叫别的名字，说明是用户改了名。
    let renamed = || std::env::current_exe().is_ok_and(|p| p.file_name() == Some(OsStr::new(&name)));
    // 下载来的文件可能叫 codamend-linux-x64，只看开头。
    let manage = name.starts_with("codamend") || name.is_empty() || (!shim::is_tool(&name) && renamed());
    if manage { cli::run() } else { shim::run(&name) }
}
