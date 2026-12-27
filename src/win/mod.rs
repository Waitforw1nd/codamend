//! Windows 专属模块：注册表抽象、环境变量纯逻辑分析与独立提权子进程接口。
#![allow(dead_code)]

pub mod elevate;
#[cfg(windows)]
pub mod orphans;
pub mod registry;
pub mod vars;
