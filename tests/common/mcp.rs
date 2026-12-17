//! 面向测试的 MCP stdio 客户端（真实子进程、换行分隔 JSON-RPC）。

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

pub const HOST_BIN: &str = env!("CARGO_BIN_EXE_vmferry-host");

pub struct McpClient {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    stderr: Option<std::process::ChildStderr>,
    next_id: u64,
}

impl McpClient {
    pub fn start(config: &Path) -> Self {
        let mut child = Command::new(HOST_BIN)
            .arg("--config")
            .arg(config)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("启动 vmferry-host mcp 失败");
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let stderr = child.stderr.take();
        Self {
            child,
            stdin,
            stdout,
            stderr,
            next_id: 0,
        }
    }

    pub fn send_value(&mut self, value: &Value) {
        let line = serde_json::to_string(value).unwrap();
        self.send_line(&line);
    }

    pub fn send_line(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("stdin 已关闭");
        stdin.write_all(line.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    }

    pub fn read_response(&mut self) -> Value {
        let mut line = String::new();
        let n = self.stdout.read_line(&mut line).expect("读取 MCP 响应失败");
        if n == 0 {
            let mut err = String::new();
            if let Some(mut e) = self.stderr.take() {
                let _ = e.read_to_string(&mut err);
            }
            panic!("MCP 进程提前退出；stderr：{err}");
        }
        serde_json::from_str(line.trim())
            .unwrap_or_else(|e| panic!("MCP 响应不是 JSON：{e}；原文：{line}"))
    }

    pub fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send_value(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let response = self.read_response();
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], id);
        response
    }

    pub fn initialize(&mut self, version: &str, client_name: &str) -> Value {
        let response = self.request(
            "initialize",
            json!({
                "protocolVersion": version,
                "capabilities": {},
                "clientInfo": {"name": client_name, "version": "0.1.0"}
            }),
        );
        self.notify("notifications/initialized", json!({}));
        response
    }

    pub fn notify(&mut self, method: &str, params: Value) {
        self.send_value(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    pub fn tool_result(&mut self, name: &str, args: Value) -> ToolResult {
        let response = self.request("tools/call", json!({"name": name, "arguments": args}));
        assert!(response.get("error").is_none(), "tools/call 返回 JSON-RPC 错误：{response}");
        let result = &response["result"];
        let is_error = result["isError"].as_bool().unwrap();
        let text = result["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|c| c["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let images = result["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["type"] == "image")
            .cloned()
            .collect::<Vec<_>>();
        let value = result["structuredContent"].clone();
        ToolResult {
            raw: response,
            value,
            text,
            images,
            is_error,
        }
    }

    pub fn tool(&mut self, name: &str, args: Value) -> ToolResult {
        let r = self.tool_result(name, args);
        assert!(!r.is_error, "工具 {name} 意外失败：{}", r.text);
        r
    }

    pub fn tool_err(&mut self, name: &str, args: Value) -> ToolResult {
        let r = self.tool_result(name, args);
        assert!(r.is_error, "工具 {name} 本应失败却成功：{}", r.text);
        r
    }

    pub fn finish(mut self) -> std::process::ExitStatus {
        self.stdin.take();
        self.child.wait().expect("等待 MCP 进程退出失败")
    }
}

impl Drop for McpClient {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

pub struct ToolResult {
    pub raw: Value,
    pub value: Value,
    pub text: String,
    pub images: Vec<Value>,
    pub is_error: bool,
}
