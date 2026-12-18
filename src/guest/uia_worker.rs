//! 把 UIA 调用隔离到独立工作子进程，避免第三方 UIA 提供程序的访问冲突或卡死带走整个 guest。

use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::protocol::{ErrorCode, UiaAction};
use crate::win::uia::{self, RawUiaNode, UiaIdentity};

const WORKER_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_WORKER_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
const CREATE_NO_WINDOW_FLAG: u32 = 0x0800_0000;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum UiaWorkerRequest {
    Tree {
        window_hwnd: usize,
        max_nodes: usize,
    },
    Act {
        window_hwnd: usize,
        path: Vec<u32>,
        identity: UiaIdentity,
        action: UiaAction,
        value: Option<String>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
struct UiaWorkerResponse {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    nodes: Option<Vec<RawUiaNode>>,
    #[serde(default)]
    truncated: bool,
    #[serde(default)]
    code: Option<ErrorCode>,
}

impl UiaWorkerResponse {
    fn error(code: ErrorCode) -> Self {
        Self {
            ok: false,
            nodes: None,
            truncated: false,
            code: Some(code),
        }
    }
}

fn worker_executable() -> Option<PathBuf> {
    // 仅测试需要显式指定 guest 可执行文件；正常部署时使用当前 guest 自身。
    if let Some(path) = std::env::var_os("VMFERRY_UIA_WORKER_EXE") {
        let path = PathBuf::from(path);
        if !path.as_os_str().is_empty() {
            return Some(path);
        }
    }
    std::env::current_exe().ok()
}

fn run_worker_request(request: &UiaWorkerRequest) -> Result<UiaWorkerResponse, ErrorCode> {
    let exe = worker_executable().ok_or(ErrorCode::UiaUnavailable)?;
    let payload = serde_json::to_vec(request).map_err(|_| ErrorCode::Internal)?;
    let mut child = Command::new(exe)
        .arg("--uia-worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW_FLAG)
        .spawn()
        .map_err(|_| ErrorCode::UiaUnavailable)?;

    let write_result = (|| -> std::io::Result<()> {
        let stdin = child.stdin.as_mut().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "UIA worker stdin missing")
        })?;
        stdin.write_all(&payload)?;
        stdin.write_all(b"\n")?;
        stdin.flush()
    })();
    // 关闭请求管道；若写入失败仍需尝试读取/杀掉子进程。
    child.stdin.take();
    if write_result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
        return Err(ErrorCode::UiaUnavailable);
    }
    let stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ErrorCode::UiaUnavailable);
        }
    };
    let reader = std::thread::spawn(move || -> Result<Vec<u8>, ()> {
        let mut stdout = stdout;
        let mut data = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            match stdout.read(&mut buffer) {
                Ok(0) => return Ok(data),
                Ok(n) => {
                    if data.len().saturating_add(n) > MAX_WORKER_OUTPUT_BYTES {
                        return Err(());
                    }
                    data.extend_from_slice(&buffer[..n]);
                }
                Err(_) => return Err(()),
            }
        }
    });

    let deadline = Instant::now() + WORKER_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let data = reader.join().map_err(|_| ErrorCode::UiaUnavailable)?;
                let data = match data {
                    Ok(data) => data,
                    Err(_) => return Err(ErrorCode::UiaUnavailable),
                };
                if !status.success() {
                    // 工作子进程崩溃/非零退出：仅报告 UIA 不可用，guest 本身继续运行。
                    return Err(ErrorCode::UiaUnavailable);
                }
                let response: UiaWorkerResponse = serde_json::from_slice(&data)
                    .map_err(|_| ErrorCode::UiaUnavailable)?;
                return Ok(response);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return Err(ErrorCode::UiaUnavailable);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(ErrorCode::UiaUnavailable);
            }
        }
    }
}

fn check_response(response: UiaWorkerResponse) -> Result<UiaWorkerResponse, ErrorCode> {
    if response.ok {
        Ok(response)
    } else {
        Err(response.code.unwrap_or(ErrorCode::UiaUnavailable))
    }
}

pub fn tree(
    window_hwnd: usize,
    max_nodes: usize,
) -> Result<(Vec<RawUiaNode>, bool), ErrorCode> {
    let response = check_response(run_worker_request(&UiaWorkerRequest::Tree {
        window_hwnd,
        max_nodes,
    })?)?;
    let nodes = response.nodes.ok_or(ErrorCode::UiaUnavailable)?;
    if nodes.len() > max_nodes {
        return Err(ErrorCode::UiaUnavailable);
    }
    Ok((nodes, response.truncated))
}

pub fn perform_action(
    window_hwnd: usize,
    path: &[u32],
    identity: &UiaIdentity,
    action: UiaAction,
    value: Option<&str>,
) -> Result<(), ErrorCode> {
    let response = check_response(run_worker_request(&UiaWorkerRequest::Act {
        window_hwnd,
        path: path.to_vec(),
        identity: identity.clone(),
        action,
        value: value.map(|s| s.to_string()),
    })?)?;
    let _ = response;
    Ok(())
}

/// 独立的 UIA 工作模式入口：从 stdin 读一条请求，向 stdout 写一条响应。
/// 即使这里因第三方 UIA 提供程序发生原生崩溃，也只影响本子进程。
pub fn run_worker() -> i32 {
    // 工子进程有自己的 DPI 感知与错误模式；禁止崩溃时弹出系统错误框拖住父进程。
    crate::win::desktop::set_dpi_awareness();
    unsafe {
        windows_sys::Win32::System::Diagnostics::Debug::SetErrorMode(
            windows_sys::Win32::System::Diagnostics::Debug::SEM_FAILCRITICALERRORS
                | windows_sys::Win32::System::Diagnostics::Debug::SEM_NOGPFAULTERRORBOX,
        );
    }
    let mut input = String::new();
    if std::io::stdin().read_line(&mut input).is_err() {
        let response = UiaWorkerResponse::error(ErrorCode::BadRequest);
        let _ = writeln!(
            std::io::stdout(),
            "{}",
            serde_json::to_string(&response).unwrap_or_default()
        );
        return 2;
    }
    let response = match serde_json::from_str::<UiaWorkerRequest>(input.trim()) {
        Ok(request) => match request {
            UiaWorkerRequest::Tree {
                window_hwnd,
                max_nodes,
            } => match uia::tree(window_hwnd, max_nodes) {
                Ok((nodes, truncated)) => UiaWorkerResponse {
                    ok: true,
                    nodes: Some(nodes),
                    truncated,
                    code: None,
                },
                Err(code) => UiaWorkerResponse::error(code),
            },
            UiaWorkerRequest::Act {
                window_hwnd,
                path,
                identity,
                action,
                value,
            } => match uia::perform_action(
                window_hwnd,
                &path,
                &identity,
                action,
                value.as_deref(),
            ) {
                Ok(()) => UiaWorkerResponse {
                    ok: true,
                    nodes: None,
                    truncated: false,
                    code: None,
                },
                Err(code) => UiaWorkerResponse::error(code),
            },
        },
        Err(_) => UiaWorkerResponse::error(ErrorCode::BadRequest),
    };
    let line = serde_json::to_string(&response).unwrap_or_else(|_| "{\"ok\":false}".to_string());
    if writeln!(std::io::stdout(), "{line}").is_err() {
        return 3;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crashed_or_unusable_worker_maps_to_uia_unavailable() {
        let previous = std::env::var_os("VMFERRY_UIA_WORKER_EXE");
        // cmd.exe 不认识 --uia-worker，会立即以非零状态退出，模拟工作子进程崩溃。
        std::env::set_var("VMFERRY_UIA_WORKER_EXE", r"C:\Windows\System32\cmd.exe");
        let result = tree(1, 10);
        match previous {
            Some(value) => std::env::set_var("VMFERRY_UIA_WORKER_EXE", value),
            None => std::env::remove_var("VMFERRY_UIA_WORKER_EXE"),
        }
        assert_eq!(result.unwrap_err(), ErrorCode::UiaUnavailable);
    }
}
