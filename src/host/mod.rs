//! 宿主机端：只主动发起 TCP 连接，不创建任何监听套接字。

pub mod cli;
pub mod client;
pub mod landing;
pub mod mcp;
pub mod ocr;
pub mod session;
