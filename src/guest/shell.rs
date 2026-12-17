//! 虚拟机内 PowerShell 命令执行：Job Object 约束进程树、超时强杀、有界输出捕获。

use std::ffi::c_void;
use std::io::Read;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{ChildStderr, ChildStdout, Command, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};

use crate::protocol::{
    validate_shell_args, ErrorCode, ShellOutput, DEFAULT_SHELL_TIMEOUT_MS, MAX_SHELL_OUTPUT_CHARS,
    MAX_SHELL_STREAM_BYTES,
};
use crate::sanitize::sanitize_untrusted_text;

const CREATE_NO_WINDOW_FLAG: u32 = 0x0800_0000;

struct JobHandle(HANDLE);

impl Drop for JobHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

fn spawn_reader<R: Read + Send + 'static>(mut reader: R) -> JoinHandle<(Vec<u8>, bool)> {
    std::thread::spawn(move || {
        let mut stored: Vec<u8> = Vec::new();
        let mut truncated = false;
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if stored.len() < MAX_SHELL_STREAM_BYTES {
                        let take = (MAX_SHELL_STREAM_BYTES - stored.len()).min(n);
                        stored.extend_from_slice(&buf[..take]);
                        if take < n {
                            truncated = true;
                        }
                    } else {
                        truncated = true;
                    }
                }
                Err(_) => break,
            }
        }
        (stored, truncated)
    })
}

fn clean_stream(bytes: &[u8], raw_truncated: bool) -> (String, bool) {
    let raw = String::from_utf8_lossy(bytes);
    let chars = raw.chars().count();
    let clean = sanitize_untrusted_text(&raw, MAX_SHELL_OUTPUT_CHARS);
    (clean, raw_truncated || chars > MAX_SHELL_OUTPUT_CHARS)
}

fn collect_reader(handle: JoinHandle<(Vec<u8>, bool)>) -> (Vec<u8>, bool) {
    handle.join().unwrap_or_else(|_| (Vec::new(), true))
}

pub fn run_shell(
    command: &str,
    working_dir: Option<&str>,
    timeout_ms: Option<u32>,
) -> Result<ShellOutput, ErrorCode> {
    validate_shell_args(command, working_dir, timeout_ms).map_err(|_| ErrorCode::BadRequest)?;
    let timeout_ms = timeout_ms.unwrap_or(DEFAULT_SHELL_TIMEOUT_MS);

    let root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let ps = root
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    let program = if ps.is_file() {
        ps
    } else {
        PathBuf::from("powershell.exe")
    };

    // 通过 UTF-16LE Base64 的 -EncodedCommand 传递脚本，避免 stdin 代码页或命令行引号注入。
    let script = format!(
        "$ProgressPreference='SilentlyContinue'; [Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); $OutputEncoding=[Text.UTF8Encoding]::new($false);\n{command}"
    );
    let utf16: Vec<u8> = script.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    let encoded = BASE64.encode(utf16);

    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return Err(ErrorCode::ShellFailed);
    }
    let job = JobHandle(job);
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let set_ok = unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            &limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION as *const c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if set_ok == 0 {
        return Err(ErrorCode::ShellFailed);
    }

    let mut cmd = Command::new(program);
    cmd.args([
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-EncodedCommand",
    ])
    .arg(&encoded)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .creation_flags(CREATE_NO_WINDOW_FLAG);
    if let Some(dir) = working_dir {
        cmd.current_dir(dir);
    }
    let started = Instant::now();
    let mut child = cmd.spawn().map_err(|_| ErrorCode::ShellFailed)?;
    let assigned = unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle() as HANDLE) };
    if assigned == 0 {
        let _ = child.kill();
        let _ = child.wait();
        return Err(ErrorCode::ShellFailed);
    }
    let stdout_pipe: ChildStdout = child.stdout.take().ok_or(ErrorCode::ShellFailed)?;
    let stderr_pipe: ChildStderr = child.stderr.take().ok_or(ErrorCode::ShellFailed)?;
    let stdout_reader = spawn_reader(stdout_pipe);
    let stderr_reader = spawn_reader(stderr_pipe);

    let timeout = Duration::from_millis(u64::from(timeout_ms));
    let mut timed_out = false;
    let mut wait_error = false;
    let mut exit_code: Option<i32> = None;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_code = status.code();
                break;
            }
            Ok(None) => {
                if started.elapsed() >= timeout {
                    timed_out = true;
                    unsafe {
                        TerminateJobObject(job.0, 1);
                    }
                    let _ = child.wait();
                    exit_code = None;
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => {
                wait_error = true;
                unsafe {
                    TerminateJobObject(job.0, 1);
                }
                let _ = child.wait();
                break;
            }
        }
    }
    // 关闭 Job 会终止仍持有输出管道的后台子进程，随后读取线程才能结束。
    drop(job);
    let (out_bytes, out_trunc) = collect_reader(stdout_reader);
    let (err_bytes, err_trunc) = collect_reader(stderr_reader);
    if wait_error {
        return Err(ErrorCode::ShellFailed);
    }
    let (stdout, stdout_trimmed) = clean_stream(&out_bytes, out_trunc);
    let (stderr, stderr_trimmed) = clean_stream(&err_bytes, err_trunc);
    Ok(ShellOutput {
        exit_code,
        stdout,
        stderr,
        timed_out,
        truncated: stdout_trimmed || stderr_trimmed,
        duration_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
    })
}
