//! 虚拟机桌面控制所需的 Windows 原生能力：
//! 全屏/任意窗口截图、可见窗口枚举、前台切换与 DPI 感知。

use std::ffi::c_void;
use std::time::Duration;

use windows_sys::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, EnumDisplayMonitors,
    GetDIBits, GetMonitorInfoW, GetWindowDC, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, CAPTUREBLT, DIB_RGB_COLORS, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW, SRCCOPY,
};
use windows_sys::Win32::Storage::Xps::PrintWindow;
use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    keybd_event, SetFocus, KEYEVENTF_KEYUP, VK_MENU,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, DrawIconEx, EnumWindows, GetCursorInfo, GetCursorPos, GetForegroundWindow,
    GetIconInfo, GetSystemMetrics, GetWindowRect, GetWindowTextLengthW, GetWindowThreadProcessId,
    IsIconic, IsWindowVisible, SetForegroundWindow, SetWindowPos, ShowWindow, SwitchToThisWindow,
    CURSORINFO, CURSOR_SHOWING, DI_NORMAL, HWND_TOP, ICONINFO, MONITORINFOF_PRIMARY, SM_CXSCREEN,
    SM_CXVIRTUALSCREEN, SM_CYSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOW,
};

use crate::protocol::ErrorCode;

const CAPTURE_FLAG_FULL_CONTENT: u32 = 2;
const CAPTURE_FLAG_DEFAULT: u32 = 0;
const MAX_CAPTURE_EDGE: i64 = 8192;
const MAX_SCREEN_CAPTURE_EDGE: i64 = 16_384;

/// 进程级 DPI 感知：越早调用越好，使 GDI 截图、窗口矩形与输入坐标统一为物理像素。
pub fn set_dpi_awareness() {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

pub fn primary_screen_size() -> (u32, u32) {
    let width = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let height = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    if width > 0 && height > 0 {
        (width as u32, height as u32)
    } else {
        (0, 0)
    }
}

/// 完整虚拟桌面（所有显示器并集）在物理屏幕坐标系中的边界。
pub fn virtual_screen_bounds() -> (i32, i32, u32, u32) {
    unsafe {
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let width = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let height = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        if width > 0 && height > 0 {
            (x, y, width as u32, height as u32)
        } else {
            (0, 0, 0, 0)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

struct MonitorEnumCtx {
    out: Vec<MonitorRect>,
}

unsafe extern "system" fn monitor_enum_cb(
    monitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> windows_sys::Win32::Foundation::BOOL {
    let ctx = &mut *(lparam as *mut MonitorEnumCtx);
    if ctx.out.len() >= 16 {
        return 0;
    }
    let mut info: MONITORINFOEXW = std::mem::zeroed();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if GetMonitorInfoW(monitor, &mut info as *mut MONITORINFOEXW as *mut MONITORINFO) == 0 {
        return 1;
    }
    let r = info.monitorInfo.rcMonitor;
    let width = i64::from(r.right) - i64::from(r.left);
    let height = i64::from(r.bottom) - i64::from(r.top);
    if width <= 0
        || height <= 0
        || width > MAX_SCREEN_CAPTURE_EDGE
        || height > MAX_SCREEN_CAPTURE_EDGE
    {
        return 1;
    }
    ctx.out.push(MonitorRect {
        x: r.left,
        y: r.top,
        width: width as u32,
        height: height as u32,
        primary: (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
    });
    1
}

pub fn enumerate_monitors() -> Vec<MonitorRect> {
    let mut ctx = MonitorEnumCtx { out: Vec::new() };
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(monitor_enum_cb),
            (&mut ctx as *mut MonitorEnumCtx) as LPARAM,
        );
    }
    ctx.out.sort_by_key(|m| (!m.primary, m.x, m.y));
    ctx.out
}

#[derive(Debug, Clone)]
pub struct CaptureImage {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// 图像左上角在屏幕物理坐标系中的位置。
    pub origin_x: i32,
    pub origin_y: i32,
    /// 光标相对图像左上角的坐标；光标不在图像范围时为 None。
    pub cursor_x: Option<i32>,
    pub cursor_y: Option<i32>,
    pub cursor_visible: bool,
}

#[derive(Debug, Clone)]
pub struct RawControlWindow {
    pub hwnd: usize,
    pub pid: u32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub minimized: bool,
    pub foreground: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowGeometry {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub minimized: bool,
}

fn cursor_info() -> Option<CURSORINFO> {
    let mut info: CURSORINFO = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<CURSORINFO>() as u32;
    if unsafe { GetCursorInfo(&mut info) } == 0 {
        None
    } else {
        Some(info)
    }
}

fn cursor_relative(
    origin_x: i32,
    origin_y: i32,
    width: u32,
    height: u32,
) -> (Option<i32>, Option<i32>, bool) {
    let Some(info) = cursor_info() else {
        return (None, None, false);
    };
    let visible = (info.flags & CURSOR_SHOWING) != 0 && !info.hCursor.is_null();
    let rx = i64::from(info.ptScreenPos.x) - i64::from(origin_x);
    let ry = i64::from(info.ptScreenPos.y) - i64::from(origin_y);
    if rx >= 0 && ry >= 0 && rx < i64::from(width) && ry < i64::from(height) {
        (Some(rx as i32), Some(ry as i32), visible)
    } else {
        (None, None, visible)
    }
}

fn encode_rgba(width: u32, height: u32, rgba: &[u8], max_bytes: u64) -> Result<Vec<u8>, ErrorCode> {
    let mut encoded = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut encoded, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|_| ErrorCode::Internal)?;
        writer
            .write_image_data(rgba)
            .map_err(|_| ErrorCode::Internal)?;
    }
    if encoded.is_empty() {
        return Err(ErrorCode::Internal);
    }
    if encoded.len() as u64 > max_bytes {
        return Err(ErrorCode::TooLarge);
    }
    Ok(encoded)
}

/// 通用内存 DC 抓图：调用方提供源 DC 与绘制闭包（返回 false 表示失败）。
fn capture_hdc_to_png<F>(
    hdc_source: HDC,
    origin_x: i32,
    origin_y: i32,
    width: u32,
    height: u32,
    draw_cursor: bool,
    max_bytes: u64,
    draw: F,
) -> Result<CaptureImage, ErrorCode>
where
    F: FnOnce(HDC) -> bool,
{
    if width == 0 || height == 0 {
        return Err(ErrorCode::DesktopUnavailable);
    }
    let pixel_bytes = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|p| p.checked_mul(4))
        .ok_or(ErrorCode::TooLarge)?;
    if pixel_bytes > u64::from(u32::MAX) {
        return Err(ErrorCode::TooLarge);
    }
    let hdc_mem: HDC = unsafe { CreateCompatibleDC(hdc_source) };
    if hdc_mem.is_null() {
        return Err(ErrorCode::DesktopUnavailable);
    }
    let hbitmap = unsafe { CreateCompatibleBitmap(hdc_source, width as i32, height as i32) };
    if hbitmap.is_null() {
        unsafe {
            DeleteDC(hdc_mem);
        }
        return Err(ErrorCode::DesktopUnavailable);
    }
    let old_obj = unsafe { SelectObject(hdc_mem, hbitmap) };
    let mut selected = false;
    let outcome = (|| -> Result<CaptureImage, ErrorCode> {
        if old_obj.is_null() {
            return Err(ErrorCode::DesktopUnavailable);
        }
        selected = true;
        if !draw(hdc_mem) {
            return Err(ErrorCode::DesktopUnavailable);
        }
        if draw_cursor {
            let (cx, cy, _) = cursor_relative(origin_x, origin_y, width, height);
            if let (Some(cx), Some(cy)) = (cx, cy) {
                if let Some(info) = cursor_info() {
                    if (info.flags & CURSOR_SHOWING) != 0 && !info.hCursor.is_null() {
                        unsafe {
                            let mut icon_info: ICONINFO = std::mem::zeroed();
                            let (draw_x, draw_y) = if GetIconInfo(info.hCursor, &mut icon_info) != 0 {
                                if !icon_info.hbmMask.is_null() {
                                    DeleteObject(icon_info.hbmMask);
                                }
                                if !icon_info.hbmColor.is_null() {
                                    DeleteObject(icon_info.hbmColor);
                                }
                                (
                                    cx.saturating_sub(icon_info.xHotspot as i32),
                                    cy.saturating_sub(icon_info.yHotspot as i32),
                                )
                            } else {
                                (cx, cy)
                            };
                            DrawIconEx(
                                hdc_mem,
                                draw_x,
                                draw_y,
                                info.hCursor,
                                0,
                                0,
                                0,
                                std::ptr::null_mut(),
                                DI_NORMAL,
                            );
                        }
                    }
                }
            }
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
            return Err(ErrorCode::DesktopUnavailable);
        }
        // GDI 输出为自顶向下的 BGRA；转成 RGBA 并强制 alpha 不透明。
        for px in rgba.chunks_exact_mut(4) {
            px.swap(0, 2);
            px[3] = 255;
        }
        let png = encode_rgba(width, height, &rgba, max_bytes)?;
        let (cursor_x, cursor_y, cursor_visible) = cursor_relative(origin_x, origin_y, width, height);
        Ok(CaptureImage {
            png,
            width,
            height,
            origin_x,
            origin_y,
            cursor_x,
            cursor_y,
            cursor_visible,
        })
    })();
    unsafe {
        if selected {
            SelectObject(hdc_mem, old_obj);
        }
        DeleteObject(hbitmap);
        DeleteDC(hdc_mem);
    }
    outcome
}

/// 抓取完整虚拟桌面（所有显示器并集）为 PNG（物理像素，含可见桌面层，可选绘制光标）。
pub fn capture_virtual_screen_png(
    draw_cursor: bool,
    max_pixels: u64,
    max_bytes: u64,
) -> Result<CaptureImage, ErrorCode> {
    let (origin_x, origin_y, width, height) = virtual_screen_bounds();
    let w = i64::from(width);
    let h = i64::from(height);
    if w <= 0 || h <= 0 || w > MAX_SCREEN_CAPTURE_EDGE || h > MAX_SCREEN_CAPTURE_EDGE {
        return Err(ErrorCode::DesktopUnavailable);
    }
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or(ErrorCode::TooLarge)?;
    if pixels > max_pixels {
        return Err(ErrorCode::TooLarge);
    }
    let screen_dc = unsafe { windows_sys::Win32::Graphics::Gdi::GetDC(std::ptr::null_mut()) };
    if screen_dc.is_null() {
        return Err(ErrorCode::DesktopUnavailable);
    }
    let outcome = capture_hdc_to_png(
        screen_dc,
        origin_x,
        origin_y,
        width,
        height,
        draw_cursor,
        max_bytes,
        |hdc_mem| unsafe {
            BitBlt(
                hdc_mem,
                0,
                0,
                width as i32,
                height as i32,
                screen_dc,
                origin_x,
                origin_y,
                SRCCOPY | CAPTUREBLT,
            ) != 0
        },
    );
    unsafe {
        ReleaseDC(std::ptr::null_mut(), screen_dc);
    }
    outcome
}

/// 抓取任意可见、非最小化顶层窗口为 PNG；不检查进程白名单（调用方负责 ID/归属校验）。
pub fn capture_window_png_raw(
    hwnd_addr: usize,
    expected_pid: u32,
    draw_cursor: bool,
    max_pixels: u64,
    max_bytes: u64,
) -> Result<CaptureImage, ErrorCode> {
    if hwnd_addr == 0 {
        return Err(ErrorCode::WindowNotFound);
    }
    let hwnd = hwnd_addr as HWND;
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
    }
    if pid == 0 || pid != expected_pid {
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
    if width_i <= 0 || height_i <= 0 || width_i > MAX_CAPTURE_EDGE || height_i > MAX_CAPTURE_EDGE {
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
    let hdc_window: HDC = unsafe { GetWindowDC(hwnd) };
    if hdc_window.is_null() {
        return Err(ErrorCode::WindowUnavailable);
    }
    let outcome = capture_hdc_to_png(
        hdc_window,
        rect.left,
        rect.top,
        width,
        height,
        draw_cursor,
        max_bytes,
        |hdc_mem| unsafe {
            let mut ok = PrintWindow(hwnd, hdc_mem, CAPTURE_FLAG_FULL_CONTENT);
            if ok == 0 {
                ok = PrintWindow(hwnd, hdc_mem, CAPTURE_FLAG_DEFAULT);
            }
            ok != 0
        },
    );
    unsafe {
        ReleaseDC(hwnd, hdc_window);
    }
    outcome
}

/// 返回窗口当前屏幕位置、尺寸与最小化状态；窗口已销毁或 PID 不符时返回 None。
pub fn window_geometry(hwnd_addr: usize, expected_pid: u32) -> Option<WindowGeometry> {
    if hwnd_addr == 0 {
        return None;
    }
    let hwnd = hwnd_addr as HWND;
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
    }
    if pid == 0 || pid != expected_pid {
        return None;
    }
    if unsafe { IsWindowVisible(hwnd) } == 0 {
        return None;
    }
    let mut rect: RECT = unsafe { std::mem::zeroed() };
    if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
        return None;
    }
    let width = i64::from(rect.right) - i64::from(rect.left);
    let height = i64::from(rect.bottom) - i64::from(rect.top);
    if width <= 0 || height <= 0 || width > MAX_CAPTURE_EDGE || height > MAX_CAPTURE_EDGE {
        return None;
    }
    Some(WindowGeometry {
        x: rect.left,
        y: rect.top,
        width: width as u32,
        height: height as u32,
        minimized: unsafe { IsIconic(hwnd) } != 0,
    })
}

pub fn foreground_window() -> (usize, u32) {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_null() {
        return (0, 0);
    }
    let mut pid: u32 = 0;
    unsafe {
        GetWindowThreadProcessId(hwnd, &mut pid);
    }
    (hwnd as usize, pid)
}

pub fn is_foreground(hwnd_addr: usize) -> bool {
    let (fg_hwnd, _) = foreground_window();
    fg_hwnd != 0 && fg_hwnd == hwnd_addr
}

pub fn cursor_screen_position() -> Option<(i32, i32)> {
    let mut point: POINT = unsafe { std::mem::zeroed() };
    if unsafe { GetCursorPos(&mut point) } == 0 {
        None
    } else {
        Some((point.x, point.y))
    }
}

/// 把目标窗口切到前台并验证实际生效。仅用于桌面控制，不涉及进程白名单。
pub fn focus_window(hwnd_addr: usize) -> bool {
    if hwnd_addr == 0 {
        return false;
    }
    let hwnd = hwnd_addr as HWND;
    if unsafe { IsWindowVisible(hwnd) } == 0 {
        return false;
    }
    if is_foreground(hwnd_addr) {
        // 已是前台窗口时仍抬高到所属 z-order 带顶部，避免被其他顶层窗口遮挡后点击落空。
        unsafe {
            SetWindowPos(
                hwnd,
                HWND_TOP,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
        return true;
    }
    unsafe {
        let current_thread = GetCurrentThreadId();
        let fg_hwnd = GetForegroundWindow();
        let fg_thread = if fg_hwnd.is_null() {
            0
        } else {
            GetWindowThreadProcessId(fg_hwnd, std::ptr::null_mut())
        };
        let target_thread = GetWindowThreadProcessId(hwnd, std::ptr::null_mut());
        let mut attached_fg = false;
        let mut attached_target = false;
        if fg_thread != 0 && fg_thread != current_thread {
            attached_fg = AttachThreadInput(current_thread, fg_thread, 1) != 0;
        }
        if target_thread != 0 && target_thread != current_thread && target_thread != fg_thread {
            attached_target = AttachThreadInput(current_thread, target_thread, 1) != 0;
        }
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        // 常规 SetForegroundWindow 受前台锁定限制（例如前台是管理员进程或最近输入属于其他进程）。
        // 依次尝试系统切换、Alt 解锁与最小化恢复，均只在常规路径明确失败后执行。
        if GetForegroundWindow() != hwnd {
            SwitchToThisWindow(hwnd, 1);
            std::thread::sleep(Duration::from_millis(15));
        }
        let switched = GetForegroundWindow() == hwnd;
        if !switched {
            keybd_event(VK_MENU as u8, 0, 0, 0);
            keybd_event(VK_MENU as u8, 0, KEYEVENTF_KEYUP, 0);
            std::thread::sleep(Duration::from_millis(10));
            SetForegroundWindow(hwnd);
            std::thread::sleep(Duration::from_millis(15));
        }
        if GetForegroundWindow() != hwnd {
            ShowWindow(hwnd, SW_MINIMIZE);
            std::thread::sleep(Duration::from_millis(20));
            ShowWindow(hwnd, SW_RESTORE);
            std::thread::sleep(Duration::from_millis(30));
            SetForegroundWindow(hwnd);
            BringWindowToTop(hwnd);
        }
        let _ = SetFocus(hwnd);
        let _ = SetWindowPos(
            hwnd,
            HWND_TOP,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        if attached_target {
            AttachThreadInput(current_thread, target_thread, 0);
        }
        if attached_fg {
            AttachThreadInput(current_thread, fg_thread, 0);
        }
    }
    for _ in 0..10 {
        if is_foreground(hwnd_addr) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

struct AllEnumCtx {
    self_pid: u32,
    max: usize,
    foreground_hwnd: usize,
    out: Vec<RawControlWindow>,
}

unsafe extern "system" fn enum_all_cb(hwnd: HWND, lparam: LPARAM) -> i32 {
    let ctx = &mut *(lparam as *mut AllEnumCtx);
    if ctx.out.len() >= ctx.max {
        return 0;
    }
    if IsWindowVisible(hwnd) == 0 || GetWindowTextLengthW(hwnd) <= 0 {
        return 1;
    }
    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if pid == 0 || pid == ctx.self_pid {
        return 1;
    }
    let mut rect: RECT = std::mem::zeroed();
    if GetWindowRect(hwnd, &mut rect) == 0 {
        return 1;
    }
    let width = i64::from(rect.right) - i64::from(rect.left);
    let height = i64::from(rect.bottom) - i64::from(rect.top);
    if width <= 0 || height <= 0 || width > MAX_CAPTURE_EDGE || height > MAX_CAPTURE_EDGE {
        return 1;
    }
    ctx.out.push(RawControlWindow {
        hwnd: hwnd as usize,
        pid,
        x: rect.left,
        y: rect.top,
        width: width as u32,
        height: height as u32,
        minimized: IsIconic(hwnd) != 0,
        foreground: (hwnd as usize) == ctx.foreground_hwnd,
    });
    1
}

/// 枚举所有可见、有标题、尺寸合法的顶层窗口（排除 vmferry-guest 自己），不读取标题文本。
pub fn list_all_windows(max: usize, self_pid: u32) -> Vec<RawControlWindow> {
    if max == 0 {
        return Vec::new();
    }
    let (fg_hwnd, _) = foreground_window();
    let mut ctx = AllEnumCtx {
        self_pid,
        max,
        foreground_hwnd: fg_hwnd,
        out: Vec::new(),
    };
    unsafe {
        EnumWindows(
            Some(enum_all_cb),
            (&mut ctx as *mut AllEnumCtx) as LPARAM,
        );
    }
    ctx.out
}
