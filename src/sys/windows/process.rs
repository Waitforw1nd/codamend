//! Windows 进程生命周期、作业对象、Ctrl-C 拦截与正在运行程序的替换原语（第三步实现）。

use std::{io, path::Path, process::Command};

/// Windows 没有 SIGPIPE，无需恢复信号处置。
pub fn restore_sigpipe() {}

/// Windows 没有 `exec` 原地替换进程：垫片在作业对象中启动目标程序、等待退出并以相同退出码结束自身。
pub fn replace_process(_cmd: &mut Command) -> io::Error {
    todo!("step3: 在作业对象中运行目标程序并透传退出码后退出当前进程")
}

/// 立刻结束父进程（仅用于 shell 交接探测）。
pub fn kill_parent() {
    todo!("step3: Windows 下结束探测父进程")
}

/// Windows 无需靠父进程初始环境区分 `nvm use` 是否手敲，按 `porting.md` 返回 `false`。
pub fn typed(_name: &str) -> bool {
    false
}

/// 存续期间通过 `SetConsoleCtrlHandler` 拦截 Ctrl-C 与关闭窗口事件，保证改到一半的步骤先回滚完。
pub struct Hold(());

pub fn hold() -> Hold {
    todo!("step3: SetConsoleCtrlHandler 注册中断延迟标志")
}

/// `hold` 期间是否收到过中断或关闭控制台事件。
pub fn stopped() -> bool {
    todo!("step3: 读取控制台中断原子标志")
}

/// 前台运行子进程并等待退出，把 Ctrl-C 交给子进程处理，返回退出码。
pub fn run_foreground(_cmd: &mut Command) -> io::Result<u8> {
    todo!("step3: 作业对象 + Ctrl-C 透传的前台子进程等待")
}

/// 在作业对象（`KILL_ON_JOB_CLOSE | SILENT_BREAKAWAY_OK`）中运行垫片目标程序并返回退出码。
pub fn spawn_in_job(_cmd: &mut Command) -> io::Result<u8> {
    todo!("step3: CreateJobObjectW + AssignProcessToJobObject 启动垫片子进程")
}

/// 接入伪终端（ConPTY）运行交互式 shell。
pub fn run_on_screen(_cmd: &mut Command, _input: &Path) -> Result<(), String> {
    todo!("step3: CreatePseudoConsole 运行终端探测")
}

/// 正在运行的 `.exe` 不能原地覆盖，但可以先改名挪开再写入新文件。
pub fn replace_running_exe(_new_bytes: &[u8], _target: &Path) -> io::Result<()> {
    todo!("step3: 先将占用中的目标 .exe 改名再原子放入新程序")
}
