//! 虚拟机内 PowerShell 命令执行：Job Object 约束进程树、超时强杀、有界输出捕获。
//!
//! 进程通过 `CreateProcessW(CREATE_SUSPENDED)` 创建，先加入 Job Object 再恢复主线程，
//! 因此 PowerShell 及其子进程从第一条指令起就受 Job 约束，不存在“先启动、后加入”的逃逸窗口。

use std::ffi::{c_void, OsStr};
use std::fs::File;
use std::io::Read;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{FromRawHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use windows_sys::Win32::Foundation::{
    CloseHandle, SetHandleInformation, GENERIC_READ, HANDLE, HANDLE_FLAG_INHERIT,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess,
    InitializeProcThreadAttributeList, ResumeThread, TerminateProcess, UpdateProcThreadAttribute,
    WaitForSingleObject, CREATE_NO_WINDOW, CREATE_SUSPENDED, EXTENDED_STARTUPINFO_PRESENT,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    STARTF_USESHOWWINDOW, STARTF_USESTDHANDLES, STARTUPINFOEXW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

use crate::protocol::{
    validate_shell_args, ErrorCode, ShellOutput, DEFAULT_SHELL_TIMEOUT_MS, MAX_SHELL_OUTPUT_CHARS,
    MAX_SHELL_STREAM_BYTES,
};
use crate::sanitize::sanitize_untrusted_text;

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

/// 拥有一个内核句柄；转为 `File` 后由 `File` 负责关闭。
struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn new(handle: HANDLE) -> Option<Self> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(Self(handle))
        }
    }

    fn raw(&self) -> HANDLE {
        self.0
    }

    fn into_file(self) -> File {
        let handle = self.0;
        std::mem::forget(self);
        unsafe { File::from_raw_handle(handle as RawHandle) }
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

/// 进程/线程属性列表必须在 `DeleteProcThreadAttributeList` 中释放。
struct AttributeList(LPPROC_THREAD_ATTRIBUTE_LIST);

impl Drop for AttributeList {
    fn drop(&mut self) {
        unsafe {
            DeleteProcThreadAttributeList(self.0);
        }
    }
}

fn wide_null(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(std::iter::once(0)).collect()
}

/// 按 Windows 命令行解析规则转义并追加一个参数（含首尾引号）。
fn push_quoted_arg(command_line: &mut Vec<u16>, arg: &str) {
    if !command_line.is_empty() {
        command_line.push(b' ' as u16);
    }
    command_line.push(b'"' as u16);
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => {
                backslashes += 1;
                command_line.push(b'\\' as u16);
            }
            '"' => {
                // 引号前的反斜杠已经写入 backslashes 个；再补 n+1 个，总计 2n+1。
                for _ in 0..=backslashes {
                    command_line.push(b'\\' as u16);
                }
                command_line.push(b'"' as u16);
                backslashes = 0;
            }
            _ => {
                backslashes = 0;
                let mut units = [0u16; 2];
                for unit in ch.encode_utf16(&mut units).iter() {
                    command_line.push(*unit);
                }
            }
        }
    }
    // 结束引号前的尾随反斜杠必须翻倍。
    for _ in 0..backslashes {
        command_line.push(b'\\' as u16);
    }
    command_line.push(b'"' as u16);
}

fn create_inheritable_pipe(
    sa: &SECURITY_ATTRIBUTES,
) -> Result<(OwnedHandle, OwnedHandle), ErrorCode> {
    let mut read: HANDLE = std::ptr::null_mut();
    let mut write: HANDLE = std::ptr::null_mut();
    let ok = unsafe { CreatePipe(&mut read, &mut write, sa, 0) };
    if ok == 0 {
        return Err(ErrorCode::ShellFailed);
    }
    let read = OwnedHandle::new(read);
    let write = OwnedHandle::new(write);
    match (read, write) {
        (Some(read), Some(write)) => Ok((read, write)),
        _ => Err(ErrorCode::ShellFailed),
    }
}

/// 创建挂起的进程并先加入 Job，再恢复其主线程，最后返回进程句柄与 stdout/stderr 读端。
fn spawn_suspended_in_job(
    job: HANDLE,
    program: &Path,
    args: &[String],
    working_dir: Option<&str>,
) -> Result<(OwnedHandle, File, File), ErrorCode> {
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: 1,
    };

    let (stdout_read, stdout_write) = create_inheritable_pipe(&sa)?;
    let (stderr_read, stderr_write) = create_inheritable_pipe(&sa)?;
    for read_handle in [stdout_read.raw(), stderr_read.raw()] {
        if unsafe { SetHandleInformation(read_handle, HANDLE_FLAG_INHERIT, 0) } == 0 {
            return Err(ErrorCode::ShellFailed);
        }
    }
    let nul_name: Vec<u16> = "NUL\0".encode_utf16().collect();
    let stdin_raw = unsafe {
        CreateFileW(
            nul_name.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &sa,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    let stdin = OwnedHandle::new(stdin_raw).ok_or(ErrorCode::ShellFailed)?;

    let mut command_line: Vec<u16> = Vec::new();
    push_quoted_arg(&mut command_line, &program.to_string_lossy());
    for arg in args {
        push_quoted_arg(&mut command_line, arg);
    }
    command_line.push(0);
    let application_name = wide_null(program.as_os_str());
    let current_directory = working_dir.map(|dir| wide_null(OsStr::new(dir)));

    let mut attribute_size: usize = 0;
    unsafe {
        InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut attribute_size);
    }
    if attribute_size == 0 {
        return Err(ErrorCode::ShellFailed);
    }
    let mut attribute_buffer = vec![0u8; attribute_size];
    let attribute_list = attribute_buffer.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
    if unsafe { InitializeProcThreadAttributeList(attribute_list, 1, 0, &mut attribute_size) } == 0
    {
        return Err(ErrorCode::ShellFailed);
    }
    let attribute_guard = AttributeList(attribute_list);
    let mut inherited_handles: [HANDLE; 3] = [stdin.raw(), stdout_write.raw(), stderr_write.raw()];
    let updated = unsafe {
        UpdateProcThreadAttribute(
            attribute_guard.0,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            inherited_handles.as_mut_ptr() as *const c_void,
            std::mem::size_of_val(&inherited_handles),
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    };
    if updated == 0 {
        return Err(ErrorCode::ShellFailed);
    }

    let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    startup.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES | STARTF_USESHOWWINDOW;
    startup.StartupInfo.wShowWindow = SW_HIDE as u16;
    startup.StartupInfo.hStdInput = stdin.raw();
    startup.StartupInfo.hStdOutput = stdout_write.raw();
    startup.StartupInfo.hStdError = stderr_write.raw();
    startup.lpAttributeList = attribute_guard.0;

    let mut process_info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let created = unsafe {
        CreateProcessW(
            application_name.as_ptr(),
            command_line.as_mut_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            1,
            CREATE_NO_WINDOW | CREATE_SUSPENDED | EXTENDED_STARTUPINFO_PRESENT,
            std::ptr::null(),
            current_directory
                .as_ref()
                .map_or(std::ptr::null(), |dir| dir.as_ptr()),
            &startup.StartupInfo,
            &mut process_info,
        )
    };
    if created == 0 {
        return Err(ErrorCode::ShellFailed);
    }
    let process = OwnedHandle::new(process_info.hProcess);
    let thread = OwnedHandle::new(process_info.hThread);
    let (process, thread) = match (process, thread) {
        (Some(process), Some(thread)) => (process, thread),
        (process, thread) => {
            if let Some(thread) = thread {
                drop(thread);
            }
            if let Some(process) = process {
                unsafe {
                    TerminateProcess(process.raw(), 1);
                }
                drop(process);
            }
            return Err(ErrorCode::ShellFailed);
        }
    };

    // 子进程已继承自己的句柄；父进程立即关闭写端/NUL，避免管道 EOF 被延迟。
    drop(stdin);
    drop(stdout_write);
    drop(stderr_write);

    // 关键顺序：进程仍挂起时先加入 Job，只有成功后才允许执行第一条用户态指令。
    let assigned = unsafe { AssignProcessToJobObject(job, process.raw()) };
    if assigned == 0 {
        unsafe {
            TerminateProcess(process.raw(), 1);
        }
        return Err(ErrorCode::ShellFailed);
    }
    if unsafe { ResumeThread(thread.raw()) } == u32::MAX {
        unsafe {
            TerminateJobObject(job, 1);
        }
        return Err(ErrorCode::ShellFailed);
    }
    drop(thread);
    Ok((process, stdout_read.into_file(), stderr_read.into_file()))
}

const SHELL_HEAD_BYTES: usize = 16 * 1024;
const SHELL_TAIL_BYTES: usize = MAX_SHELL_STREAM_BYTES - SHELL_HEAD_BYTES;
const SHELL_HEAD_CHARS: usize = 600;
const SHELL_TAIL_CHARS: usize = 1350;

fn spawn_reader<R: Read + Send + 'static>(mut reader: R) -> JoinHandle<(Vec<u8>, bool)> {
    std::thread::spawn(move || {
        let mut head: Vec<u8> = Vec::new();
        let mut tail: std::collections::VecDeque<u8> = std::collections::VecDeque::new();
        let mut truncated = false;
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let mut slice = &buf[..n];
                    if head.len() < SHELL_HEAD_BYTES {
                        let take = (SHELL_HEAD_BYTES - head.len()).min(slice.len());
                        head.extend_from_slice(&slice[..take]);
                        slice = &slice[take..];
                    }
                    if !slice.is_empty() {
                        if slice.len() >= SHELL_TAIL_BYTES {
                            tail.clear();
                            tail.extend(&slice[slice.len() - SHELL_TAIL_BYTES..]);
                            truncated = true;
                        } else {
                            let overflow = (tail.len() + slice.len()).saturating_sub(SHELL_TAIL_BYTES);
                            if overflow > 0 {
                                tail.drain(..overflow);
                                truncated = true;
                            }
                            tail.extend(slice);
                        }
                    }
                }
                Err(_) => break,
            }
        }
        let mut stored = head;
        if truncated && !tail.is_empty() {
            stored.extend_from_slice(b"\n...[output truncated]...\n");
        }
        let (a, b) = tail.as_slices();
        stored.extend_from_slice(a);
        stored.extend_from_slice(b);
        (stored, truncated)
    })
}

fn clean_stream(bytes: &[u8], raw_truncated: bool) -> (String, bool) {
    let raw = String::from_utf8_lossy(bytes);
    let clean_full = sanitize_untrusted_text(&raw, usize::MAX);
    let total_chars = clean_full.chars().count();
    if total_chars <= MAX_SHELL_OUTPUT_CHARS {
        return (clean_full, raw_truncated);
    }
    let head: String = clean_full.chars().take(SHELL_HEAD_CHARS).collect();
    let omitted = total_chars.saturating_sub(SHELL_HEAD_CHARS + SHELL_TAIL_CHARS);
    let marker = format!("\n...[已省略 {omitted} 字符]...\n");
    let tail_budget = MAX_SHELL_OUTPUT_CHARS
        .saturating_sub(SHELL_HEAD_CHARS)
        .saturating_sub(marker.chars().count());
    let tail: String = clean_full
        .chars()
        .skip(total_chars.saturating_sub(tail_budget))
        .collect();
    let merged = format!("{head}{marker}{tail}");
    (merged, true)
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
    let args: Vec<String> = vec![
        "-NoProfile".into(),
        "-NonInteractive".into(),
        "-ExecutionPolicy".into(),
        "Bypass".into(),
        "-EncodedCommand".into(),
        encoded,
    ];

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

    let started = Instant::now();
    let (process, stdout_file, stderr_file) =
        spawn_suspended_in_job(job.0, &program, &args, working_dir)?;
    let stdout_reader = spawn_reader(stdout_file);
    let stderr_reader = spawn_reader(stderr_file);

    let timeout = Duration::from_millis(u64::from(timeout_ms));
    let mut timed_out = false;
    let mut wait_error = false;
    let mut exit_code: Option<i32> = None;
    loop {
        match unsafe { WaitForSingleObject(process.raw(), 0) } {
            WAIT_OBJECT_0 => {
                let mut code: u32 = 0;
                if unsafe { GetExitCodeProcess(process.raw(), &mut code) } == 0 {
                    wait_error = true;
                } else {
                    exit_code = Some(code as i32);
                }
                break;
            }
            WAIT_TIMEOUT => {
                if started.elapsed() >= timeout {
                    timed_out = true;
                    unsafe {
                        TerminateJobObject(job.0, 1);
                    }
                    let _ = unsafe { WaitForSingleObject(process.raw(), 5000) };
                    exit_code = None;
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            _ => {
                wait_error = true;
                unsafe {
                    TerminateJobObject(job.0, 1);
                }
                let _ = unsafe { WaitForSingleObject(process.raw(), 5000) };
                break;
            }
        }
    }
    // 关闭 Job 会终止仍持有输出管道的后台子进程，随后读取线程才能结束。
    drop(job);
    drop(process);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn quoted(arg: &str) -> String {
        let mut units = Vec::new();
        push_quoted_arg(&mut units, arg);
        String::from_utf16(&units).unwrap()
    }

    #[test]
    fn windows_argument_quoting_handles_quotes_and_backslashes() {
        assert_eq!(quoted("plain"), "\"plain\"");
        assert_eq!(quoted("a b"), "\"a b\"");
        assert_eq!(quoted("a\"b"), "\"a\\\"b\"");
        assert_eq!(quoted("a\\\"b"), "\"a\\\\\\\"b\"");
        assert_eq!(quoted("trail\\"), "\"trail\\\\\"");
        let mut line = Vec::new();
        push_quoted_arg(&mut line, "one");
        push_quoted_arg(&mut line, "two");
        assert_eq!(String::from_utf16(&line).unwrap(), "\"one\" \"two\"");
    }
}
