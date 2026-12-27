//! 独立提权子进程接口（第三步实现）。
//!
//! 写 `HKCU` 必须留在未提权的原进程中执行（跨账户提权时管理员进程的 `HKCU` 不是当前用户的）；
//! 只有改 `HKLM` 系统环境变量或维护 `C:\Program Files\codamend\shims` 时才单独启动提权子进程，做完即退。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::win::registry::{RegRoot, RegValue};

/// 交给独立提权子进程执行的单一受控操作。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ElevatedTask {
    /// 部署受保护目录里的系统级垫片并更新系统 `Path`（带修改前原值核对）。
    InstallSystemShims { reg_root: RegRoot, shims_dir: PathBuf, expected_before: Option<RegValue>, after: RegValue },
    /// 更新或还原 `HKLM` 系统环境变量中的单个键值（带修改前原值核对）。
    WriteSystemEnv { reg_root: RegRoot, name: String, expected_before: Option<RegValue>, after: Option<RegValue> },
}

/// 提权调用结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElevateOutcome {
    /// 提权子进程已完成改动。
    Applied,
    /// 用户拒绝了 UAC 提权弹窗或组策略禁止提权，调用方应降级为仅用户级处理并给出说明。
    Declined,
}

/// 启动提权子进程执行受控任务；当前进程已提权时直接执行。
pub fn run_elevated(_task: &ElevatedTask) -> anyhow::Result<ElevateOutcome> {
    todo!("step3: ShellExecuteExW(runas) 启动最小权限子进程并校验执行结果")
}

/// 提权子进程内部受控入口。
pub fn worker_entry(_task_file: &Path) -> anyhow::Result<()> {
    todo!("step3: 提权子进程读取受控任务、核对前置状态、写入并广播后立即退出")
}
