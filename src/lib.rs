//! VmFerry：Windows 宿主机与虚拟机之间的单向安全摆渡与下载监控核心库。

pub mod config;
pub mod crypto;
pub mod error;
pub mod guest;
pub mod gui;
pub mod host;
pub mod protocol;
pub mod sanitize;
pub mod win;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
