//! 虚拟机端：只被动接受宿主机连接，文件操作严格限定在配置的下载目录内。

pub mod control;
pub mod monitor;
pub mod server;
pub mod shell;
pub mod uia_worker;

pub use server::GuestServer;
