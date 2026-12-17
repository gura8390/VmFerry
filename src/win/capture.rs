//! 下载器专属窗口列表与抓图：只允许配置的下载器进程；底层抓图复用通用窗口抓图。

use std::collections::HashSet;

use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowRect, GetWindowTextLengthW, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible,
};

use crate::protocol::ErrorCode;
use crate::win::desktop::capture_window_png_raw;
use crate::win::process::process_allowed;

#[derive(Debug, Clone)]
pub struct RawWindow {
    pub hwnd: usize,
    pub pid: u32,
    pub width: u32,
    pub height: u32,
    pub minimized: bool,
}

struct EnumCtx<'a> {
    allowed: &'a HashSet<String>,
    max: usize,
    out: Vec<RawWindow>,
}

unsafe extern "system" fn enum_windows_cb(hwnd: HWND, lparam: LPARAM) -> i32 {
    let ctx = &mut *(lparam as *mut EnumCtx<'_>);
    if ctx.out.len() >= ctx.max {
        return 0;
    }
    if IsWindowVisible(hwnd) == 0 || GetWindowTextLengthW(hwnd) <= 0 {
        return 1;
    }
    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if pid == 0 || !process_allowed(pid, ctx.allowed) {
        return 1;
    }
    let mut rect: RECT = std::mem::zeroed();
    if GetWindowRect(hwnd, &mut rect) == 0 {
        return 1;
    }
    let width = i64::from(rect.right) - i64::from(rect.left);
    let height = i64::from(rect.bottom) - i64::from(rect.top);
    if width <= 0 || height <= 0 || width > 8192 || height > 8192 {
        return 1;
    }
    ctx.out.push(RawWindow {
        hwnd: hwnd as usize,
        pid,
        width: width as u32,
        height: height as u32,
        minimized: IsIconic(hwnd) != 0,
    });
    1
}

/// 只枚举“可见、有标题、属于允许进程”的顶层窗口；不读取窗口标题文本。
pub fn list_allowed_windows(allowed_names: &[String], max: usize) -> Vec<RawWindow> {
    if max == 0 || allowed_names.is_empty() {
        return Vec::new();
    }
    let allowed: HashSet<String> = allowed_names.iter().map(|s| s.to_ascii_lowercase()).collect();
    let mut ctx = EnumCtx {
        allowed: &allowed,
        max,
        out: Vec::new(),
    };
    unsafe {
        EnumWindows(
            Some(enum_windows_cb),
            (&mut ctx as *mut EnumCtx<'_>) as LPARAM,
        );
    }
    ctx.out
}

pub fn capture_png(
    hwnd_addr: usize,
    expected_pid: u32,
    allowed_names: &[String],
    max_pixels: u64,
    max_bytes: u64,
) -> Result<(Vec<u8>, u32, u32), ErrorCode> {
    if hwnd_addr == 0
        || !(16_384..=crate::protocol::MAX_SCREENSHOT_PIXELS_HARD_LIMIT).contains(&max_pixels)
    {
        return Err(ErrorCode::WindowNotFound);
    }
    let hwnd = hwnd_addr as HWND;
    let allowed: HashSet<String> = allowed_names.iter().map(|s| s.to_ascii_lowercase()).collect();
    if allowed.is_empty() {
        return Err(ErrorCode::WindowNotFound);
    }
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
    }
    if pid == 0 || pid != expected_pid || !process_allowed(pid, &allowed) {
        return Err(ErrorCode::WindowNotFound);
    }
    let image = capture_window_png_raw(hwnd_addr, expected_pid, false, max_pixels, max_bytes)?;
    Ok((image.png, image.width, image.height))
}
