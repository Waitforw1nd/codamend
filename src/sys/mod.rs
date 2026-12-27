//! 平台原语。其余模块不直接碰系统调用，移植到新平台时先补齐这里。

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;

#[cfg(windows)]
pub mod windows;
#[cfg(windows)]
pub use windows::*;
