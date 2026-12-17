//! 下载器进程枚举与磁盘读写速率按需采样。

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    GetProcessIoCounters, OpenProcess, QueryFullProcessImageNameW, IO_COUNTERS,
    PROCESS_QUERY_LIMITED_INFORMATION,
};

use crate::protocol::ProcessSample;

#[derive(Debug, Clone)]
pub struct ProcessSampleSet {
    pub processes: Vec<ProcessSample>,
    pub downloader_write_bps: u64,
    pub downloader_read_bps: u64,
    pub io_unknown_processes: u32,
}

impl ProcessSampleSet {
    pub fn unavailable() -> Self {
        Self {
            processes: Vec::new(),
            downloader_write_bps: 0,
            downloader_read_bps: 0,
            io_unknown_processes: 1,
        }
    }
}

#[derive(Debug, Clone)]
struct RawProcIo {
    pid: u32,
    write_bytes: u64,
    read_bytes: u64,
    accessible: bool,
}

fn lower_set(names: &[String]) -> HashSet<String> {
    names.iter().map(|s| s.to_ascii_lowercase()).collect()
}

/// 从 Toolhelp 快照中取出当前进程名（小写）。回调路径不做任何日志输出。
pub fn process_basename(pid: u32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(handle);
        if ok == 0 || len == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        path.rsplit(['\\', '/'])
            .next()
            .map(|s| s.to_ascii_lowercase())
    }
}

pub fn process_allowed(pid: u32, allowed_lower: &HashSet<String>) -> bool {
    match process_basename(pid) {
        Some(name) => allowed_lower.contains(&name),
        None => false,
    }
}

fn snapshot_processes(allowed_lower: &HashSet<String>) -> Result<Vec<RawProcIo>, ()> {
    if allowed_lower.is_empty() {
        return Ok(Vec::new());
    }
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() || snap == (-1isize as HANDLE) {
            return Err(());
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut out = Vec::new();
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let name_len = entry
                    .szExeFile
                    .iter()
                    .position(|c| *c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..name_len]).to_ascii_lowercase();
                if allowed_lower.contains(&name) {
                    let pid = entry.th32ProcessID;
                    let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
                    if handle.is_null() {
                        out.push(RawProcIo {
                            pid,
                            write_bytes: 0,
                            read_bytes: 0,
                            accessible: false,
                        });
                    } else {
                        let mut counters: IO_COUNTERS = std::mem::zeroed();
                        let ok = GetProcessIoCounters(handle, &mut counters);
                        CloseHandle(handle);
                        if ok == 0 {
                            out.push(RawProcIo {
                                pid,
                                write_bytes: 0,
                                read_bytes: 0,
                                accessible: false,
                            });
                        } else {
                            out.push(RawProcIo {
                                pid,
                                write_bytes: counters.WriteTransferCount,
                                read_bytes: counters.ReadTransferCount,
                                accessible: true,
                            });
                        }
                    }
                }
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
        Ok(out)
    }
}

/// 按需采样：连续读取两次进程 I/O 计数，按实际间隔计算每个匹配进程的瞬时字节速率。
/// 不启动后台轮询线程；仅在虚拟机端处理列表/拉取/删除请求时调用。
pub fn sample_process_io(allowed_names: &[String], interval: Duration) -> ProcessSampleSet {
    let allowed = lower_set(allowed_names);
    if allowed.is_empty() {
        return ProcessSampleSet {
            processes: Vec::new(),
            downloader_write_bps: 0,
            downloader_read_bps: 0,
            io_unknown_processes: 0,
        };
    }
    let Ok(first) = snapshot_processes(&allowed) else {
        return ProcessSampleSet::unavailable();
    };
    let started = Instant::now();
    std::thread::sleep(interval);
    let Ok(second) = snapshot_processes(&allowed) else {
        return ProcessSampleSet::unavailable();
    };
    let elapsed_ms = started.elapsed().as_millis().max(1) as u128;
    let first_map: HashMap<u32, &RawProcIo> = first.iter().map(|p| (p.pid, p)).collect();
    let mut processes = Vec::with_capacity(second.len());
    let mut total_write = 0u64;
    let mut total_read = 0u64;
    let mut unknown = 0u32;
    for p in &second {
        let computed = first_map
            .get(&p.pid)
            .filter(|prev| prev.accessible && p.accessible)
            .map(|prev| {
                (
                    p.write_bytes.saturating_sub(prev.write_bytes),
                    p.read_bytes.saturating_sub(prev.read_bytes),
                )
            });
        match computed {
            Some((write_delta, read_delta)) => {
                let write_bps = (u128::from(write_delta) * 1000 / elapsed_ms).min(u128::from(u64::MAX)) as u64;
                let read_bps = (u128::from(read_delta) * 1000 / elapsed_ms).min(u128::from(u64::MAX)) as u64;
                total_write = total_write.saturating_add(write_bps);
                total_read = total_read.saturating_add(read_bps);
                processes.push(ProcessSample {
                    pid: p.pid,
                    write_bps,
                    read_bps,
                    io_accessible: true,
                });
            }
            None => {
                unknown = unknown.saturating_add(1);
                processes.push(ProcessSample {
                    pid: p.pid,
                    write_bps: 0,
                    read_bps: 0,
                    io_accessible: false,
                });
            }
        }
    }
    if processes.len() > 128 {
        processes.truncate(128);
    }
    ProcessSampleSet {
        processes,
        downloader_write_bps: total_write,
        downloader_read_bps: total_read,
        io_unknown_processes: unknown,
    }
}

/// 该符号仅用于在编译期固定 Windows 句柄类型，避免误把裸指针当整数处理。
#[allow(dead_code)]
fn _handle_is_pointer(_: *mut c_void) {}
