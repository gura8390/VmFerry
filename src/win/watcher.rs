//! 基于 ReadDirectoryChangesW 的事件驱动目录监听，不进行后台轮询。

use std::collections::HashMap;
use std::ffi::c_void;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, ReadDirectoryChangesW, FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY,
    FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_DIR_NAME,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};

const WATCH_BUFFER_BYTES: usize = 64 * 1024;
const MAX_EVENT_KEYS: usize = 4096;
const EVENT_KEY_TTL: Duration = Duration::from_secs(3600);

/// 将相对路径归一化为“反斜杠分隔、全小写、无前导分隔符”的键。
pub fn normalize_rel_key(raw: &str) -> String {
    raw.trim_start_matches(['\\', '/'])
        .replace('/', "\\")
        .to_ascii_lowercase()
}

#[derive(Default)]
struct ActivityInner {
    events: HashMap<String, Instant>,
}

/// 记录每个相对路径最近一次目录事件的单调时间。不保存文件内容或绝对路径。
#[derive(Default)]
pub struct ActivityLog {
    inner: Mutex<ActivityInner>,
}

impl ActivityLog {
    pub fn new() -> Self {
        Self::default()
    }

    fn record(&self, rel: &str) {
        let key = normalize_rel_key(rel);
        if key.is_empty() {
            return;
        }
        let now = Instant::now();
        if let Ok(mut guard) = self.inner.lock() {
            guard.events.insert(key, now);
            if guard.events.len() > MAX_EVENT_KEYS {
                guard.events.retain(|_, t| now.duration_since(*t) < EVENT_KEY_TTL);
            }
        }
    }

    pub fn event_time(&self, key: &str) -> Option<Instant> {
        self.inner
            .lock()
            .ok()
            .and_then(|guard| guard.events.get(key).copied())
    }
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// 启动阻塞式事件监听线程。若目录句柄打开或线程启动失败则返回错误。
pub fn start_directory_watcher(
    root: &Path,
) -> std::io::Result<(Arc<ActivityLog>, Arc<AtomicBool>)> {
    let canonical = fs::canonicalize(root)?;
    let wide_root = wide(&canonical);
    let handle = unsafe {
        CreateFileW(
            wide_root.as_ptr(),
            FILE_LIST_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        )
    };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    let log = Arc::new(ActivityLog::new());
    let active = Arc::new(AtomicBool::new(false));
    let thread_log = Arc::clone(&log);
    let thread_active = Arc::clone(&active);
    let handle_addr = handle as usize;
    let spawn_result = std::thread::Builder::new()
        .name("vmferry-watch".to_string())
        .stack_size(128 * 1024)
        .spawn(move || {
            let handle = handle_addr as HANDLE;
            thread_active.store(true, Ordering::SeqCst);
            watch_loop(handle, &thread_log);
            thread_active.store(false, Ordering::SeqCst);
            unsafe {
                CloseHandle(handle);
            }
        });
    match spawn_result {
        Ok(_) => Ok((log, active)),
        Err(e) => {
            unsafe {
                CloseHandle(handle);
            }
            Err(e)
        }
    }
}

fn watch_loop(handle: HANDLE, log: &ActivityLog) {
    // 用 u64 数组保证缓冲区至少 8 字节对齐，再按字节解析 FILE_NOTIFY_INFORMATION。
    let mut buffer = vec![0u64; WATCH_BUFFER_BYTES / 8];
    let filter = FILE_NOTIFY_CHANGE_FILE_NAME
        | FILE_NOTIFY_CHANGE_DIR_NAME
        | FILE_NOTIFY_CHANGE_LAST_WRITE
        | FILE_NOTIFY_CHANGE_SIZE
        | FILE_NOTIFY_CHANGE_CREATION
        | FILE_NOTIFY_CHANGE_ATTRIBUTES;
    loop {
        let mut bytes_returned: u32 = 0;
        let ok = unsafe {
            ReadDirectoryChangesW(
                handle,
                buffer.as_mut_ptr() as *mut c_void,
                WATCH_BUFFER_BYTES as u32,
                1,
                filter,
                &mut bytes_returned,
                std::ptr::null_mut(),
                None,
            )
        };
        if ok == 0 {
            break;
        }
        let total = (bytes_returned as usize).min(WATCH_BUFFER_BYTES);
        if total < 12 {
            continue;
        }
        let raw = unsafe {
            std::slice::from_raw_parts(buffer.as_ptr() as *const u8, total)
        };
        let mut offset = 0usize;
        loop {
            if offset + 12 > total {
                break;
            }
            let next = u32::from_ne_bytes(raw[offset..offset + 4].try_into().unwrap()) as usize;
            let name_len =
                u32::from_ne_bytes(raw[offset + 8..offset + 12].try_into().unwrap()) as usize;
            if name_len % 2 != 0 || offset + 12 + name_len > total {
                break;
            }
            let mut units = Vec::with_capacity(name_len / 2);
            for chunk in raw[offset + 12..offset + 12 + name_len].chunks_exact(2) {
                units.push(u16::from_ne_bytes([chunk[0], chunk[1]]));
            }
            let rel = String::from_utf16_lossy(&units);
            log.record(&rel);
            if next == 0 {
                break;
            }
            let Some(next_offset) = offset.checked_add(next) else {
                break;
            };
            if next_offset <= offset || next_offset >= total {
                break;
            }
            offset = next_offset;
        }
    }
}
