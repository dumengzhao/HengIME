//! 设置逻辑：配置补丁、词库包、运行时命令。
//!
//! 不依赖任何 GUI：输入法进程（core）与设置助手（settings-app）共用。

pub mod config;
pub mod dispatch;
pub mod profile;

pub use dispatch::{dispatch, ipc_reply};
