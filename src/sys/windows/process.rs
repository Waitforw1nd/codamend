//! Windows 进程生命周期、作业对象、Ctrl-C 拦截与正在运行程序的替换原语。

use std::{
    io,
    path::Path,
    process::Command,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetConsoleCtrlHandler(handler: Option<unsafe extern "system" fn(u32) -> i32>, add: i32) -> i32;
}

static HOLD_DEPTH: AtomicUsize = AtomicUsize::new(0);
static STOPPED: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn on_console_ctrl(ctrl_type: u32) -> i32 {
    // CTRL_C_EVENT(0)、CTRL_BREAK_EVENT(1)、CTRL_CLOSE_EVENT(2) 先记录中断请求，等当前收尾或回滚做完再退出。
    if ctrl_type <= 2 {
        STOPPED.store(true, Ordering::SeqCst);
        1
    } else {
        0
    }
}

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

/// 存续期间通过 `SetConsoleCtrlHandler` 拦截 Ctrl-C 与关闭窗口事件，保证网页服务收尾或记账步骤先回滚完。
pub struct Hold(());

pub fn hold() -> Hold {
    if HOLD_DEPTH.fetch_add(1, Ordering::SeqCst) == 0 {
        STOPPED.store(false, Ordering::SeqCst);
        // SAFETY: `on_console_ctrl` 满足 Windows `HandlerRoutine` 调用约定；无控制台句柄时 API 返回 0 安全降级。
        unsafe { _ = SetConsoleCtrlHandler(Some(on_console_ctrl), 1) };
    }
    Hold(())
}

impl Drop for Hold {
    fn drop(&mut self) {
        if HOLD_DEPTH.fetch_sub(1, Ordering::SeqCst) == 1 {
            // SAFETY: 卸载上面注册的同一个静态处理函数。
            unsafe { _ = SetConsoleCtrlHandler(Some(on_console_ctrl), 0) };
            STOPPED.store(false, Ordering::SeqCst);
        }
    }
}

/// `hold` 期间是否收到过中断或关闭控制台事件。
pub fn stopped() -> bool {
    STOPPED.load(Ordering::SeqCst)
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
