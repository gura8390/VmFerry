//! 按需抓取指定下载器进程的可见窗口画面（PrintWindow，不抢焦点、不移动窗口）。

use std::collections::HashSet;
use std::ffi::c_void;

use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetWindowDC,
    ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HDC,
};
use windows_sys::Win32::Storage::Xps::PrintWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowRect, GetWindowTextLengthW, GetWindowThreadProcessId, IsIconic,
    IsWindowVisible,
};

use crate::protocol::ErrorCode;
use crate::win::process::process_allowed;

const CAPTURE_FLAG_FULL_CONTENT: u32 = 2;
const CAPTURE_FLAG_DEFAULT: u32 = 0;
const MAX_WINDOW_EDGE: i64 = 8192;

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
    if width <= 0 || height <= 0 || width > MAX_WINDOW_EDGE || height > MAX_WINDOW_EDGE {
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
    if hwnd_addr == 0 || !(16_384..=crate::protocol::MAX_SCREENSHOT_PIXELS_HARD_LIMIT).contains(&max_pixels) {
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
    if unsafe { IsWindowVisible(hwnd) } == 0 {
        return Err(ErrorCode::WindowUnavailable);
    }
    if unsafe { IsIconic(hwnd) } != 0 {
        return Err(ErrorCode::WindowUnavailable);
    }
    let mut rect: RECT = unsafe { std::mem::zeroed() };
    if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
        return Err(ErrorCode::WindowNotFound);
    }
    let width_i = i64::from(rect.right) - i64::from(rect.left);
    let height_i = i64::from(rect.bottom) - i64::from(rect.top);
    if width_i <= 0 || height_i <= 0 || width_i > MAX_WINDOW_EDGE || height_i > MAX_WINDOW_EDGE {
        return Err(ErrorCode::WindowUnavailable);
    }
    let pixels = (width_i as u64)
        .checked_mul(height_i as u64)
        .ok_or(ErrorCode::TooLarge)?;
    if pixels > max_pixels {
        return Err(ErrorCode::TooLarge);
    }
    let width = width_i as u32;
    let height = height_i as u32;
    let pixel_bytes = pixels.checked_mul(4).ok_or(ErrorCode::TooLarge)?;
    if pixel_bytes > u64::from(u32::MAX) {
        return Err(ErrorCode::TooLarge);
    }

    let hdc_window: HDC = unsafe { GetWindowDC(hwnd) };
    if hdc_window.is_null() {
        return Err(ErrorCode::WindowUnavailable);
    }
    let mut hdc_mem: HDC = std::ptr::null_mut();
    let mut hbitmap = std::ptr::null_mut();
    let mut old_obj = std::ptr::null_mut();
    let mut selected = false;
    let outcome = (|| -> Result<(Vec<u8>, u32, u32), ErrorCode> {
        hdc_mem = unsafe { CreateCompatibleDC(hdc_window) };
        if hdc_mem.is_null() {
            return Err(ErrorCode::WindowUnavailable);
        }
        hbitmap = unsafe { CreateCompatibleBitmap(hdc_window, width as i32, height as i32) };
        if hbitmap.is_null() {
            return Err(ErrorCode::WindowUnavailable);
        }
        old_obj = unsafe { SelectObject(hdc_mem, hbitmap) };
        if old_obj.is_null() {
            return Err(ErrorCode::WindowUnavailable);
        }
        selected = true;
        let mut ok = unsafe { PrintWindow(hwnd, hdc_mem, CAPTURE_FLAG_FULL_CONTENT) };
        if ok == 0 {
            ok = unsafe { PrintWindow(hwnd, hdc_mem, CAPTURE_FLAG_DEFAULT) };
        }
        if ok == 0 {
            return Err(ErrorCode::WindowUnavailable);
        }
        let mut bmi: BITMAPINFO = unsafe { std::mem::zeroed() };
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: pixel_bytes as u32,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        };
        let mut rgba = vec![0u8; pixel_bytes as usize];
        let rows = unsafe {
            GetDIBits(
                hdc_mem,
                hbitmap,
                0,
                height,
                rgba.as_mut_ptr() as *mut c_void,
                &mut bmi,
                DIB_RGB_COLORS,
            )
        };
        if rows == 0 {
            return Err(ErrorCode::WindowUnavailable);
        }
        // GDI 输出为自顶向下的 BGRA；转成 RGBA 并强制 alpha 不透明。
        for px in rgba.chunks_exact_mut(4) {
            px.swap(0, 2);
            px[3] = 255;
        }
        let mut encoded = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut encoded, width, height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder
                .write_header()
                .map_err(|_| ErrorCode::Internal)?;
            writer
                .write_image_data(&rgba)
                .map_err(|_| ErrorCode::Internal)?;
        }
        if encoded.is_empty() {
            return Err(ErrorCode::Internal);
        }
        if encoded.len() as u64 > max_bytes {
            return Err(ErrorCode::TooLarge);
        }
        Ok((encoded, width, height))
    })();

    unsafe {
        if selected {
            SelectObject(hdc_mem, old_obj);
        }
        if !hbitmap.is_null() {
            DeleteObject(hbitmap);
        }
        if !hdc_mem.is_null() {
            DeleteDC(hdc_mem);
        }
        ReleaseDC(hwnd, hdc_window);
    }
    outcome
}
