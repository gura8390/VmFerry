//! Windows 原生系统托盘（NOTIFYICON_VERSION_4 + Win11 置顶右键菜单 + TaskbarCreated 重建）。
//! 遵循 D:\codex\_specs\egui-clear-ui.md 第 7 节规范：
//! - 宿主隐藏窗采用 WS_EX_TOOLWINDOW | WS_EX_TOPMOST
//! - 右键仅在 WM_CONTEXTMENU 弹出置顶菜单（非 v4 回退 WM_RBUTTONUP）
//! - TrackPopupMenuEx 返回后立即 DestroyMenu 并 PostMessageW(WM_NULL)（KB135788）
//! - 退出动作走非阻塞事件队列 + WindowsEventLoop 唤醒，不阻塞托盘线程

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{GetDpiForSystem, GetSystemMetricsForDpi};
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NIM_SETFOCUS, NIM_SETVERSION, NINF_KEY, NIN_SELECT, NOTIFYICONDATAW,
    NOTIFYICON_VERSION_4,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, LoadImageW, PostMessageW,
    PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, SetWindowPos,
    TrackPopupMenuEx, TranslateMessage, HWND_TOPMOST, IMAGE_ICON, MF_SEPARATOR, MF_STRING, MSG,
    SM_CXSMICON, SM_CYSMICON, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, TPM_BOTTOMALIGN,
    TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_CONTEXTMENU,
    WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WNDCLASSW, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};

use super::{GuiCommand, SharedGuiState, APP_NAME_ZH};

const TRAY_ICON_ID: u32 = 1;
const APP_ICON_RES_ID: usize = 1;
const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
const WM_TRAY_QUIT: u32 = WM_APP + 2;
pub const WM_TRAY_SHOW: u32 = WM_APP + 3;
pub const TRAY_WINDOW_CLASS: &str = "VmFerryTrayHiddenWindow";
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;

const CMD_OPEN: u32 = 1001;
const CMD_SETTINGS: u32 = 1002;
const CMD_TOGGLE_THEME: u32 = 1003;
const CMD_EXIT: u32 = 1004;

static TRAY_STATE: Mutex<Option<Arc<SharedGuiState>>> = Mutex::new(None);
static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
static TRAY_V4: AtomicBool = AtomicBool::new(false);

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

pub struct TrayHandle {
    hwnd: Arc<AtomicUsize>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl TrayHandle {
    pub fn shutdown(&mut self) {
        let raw = self.hwnd.swap(0, Ordering::SeqCst);
        if raw != 0 {
            unsafe {
                PostMessageW(raw as HWND, WM_TRAY_QUIT, 0, 0);
            }
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        if let Ok(mut guard) = TRAY_STATE.lock() {
            *guard = None;
        }
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn start_tray(shared: Arc<SharedGuiState>) -> Option<TrayHandle> {
    if let Ok(mut guard) = TRAY_STATE.lock() {
        *guard = Some(Arc::clone(&shared));
    }
    let hwnd_holder = Arc::new(AtomicUsize::new(0));
    let hwnd_thread = Arc::clone(&hwnd_holder);
    let ready_tx_pair = std::sync::mpsc::channel::<bool>();
    let ready_tx = ready_tx_pair.0;
    let ready_rx = ready_tx_pair.1;

    let join = std::thread::Builder::new()
        .name("vmferry-tray".to_string())
        .spawn(move || unsafe {
            let hinst = GetModuleHandleW(null());
            let class_name = wide(TRAY_WINDOW_CLASS);
            let wc = WNDCLASSW {
                lpfnWndProc: Some(tray_wnd_proc),
                hInstance: hinst,
                lpszClassName: class_name.as_ptr(),
                ..std::mem::zeroed()
            };
            RegisterClassW(&wc);

            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                class_name.as_ptr(),
                class_name.as_ptr(),
                WS_POPUP,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                hinst,
                null(),
            );
            if hwnd.is_null() {
                let _ = ready_tx.send(false);
                return;
            }
            hwnd_thread.store(hwnd as usize, Ordering::SeqCst);

            let added = add_tray_icon(hwnd);
            shared.tray_registered.store(added, Ordering::SeqCst);

            let tb_msg = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());
            TASKBAR_CREATED_MSG.store(tb_msg, Ordering::Relaxed);

            let _ = ready_tx.send(added);

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            if shared.tray_registered.swap(false, Ordering::SeqCst) {
                remove_tray_icon(hwnd);
            }
            DestroyWindow(hwnd);
        })
        .ok()?;

    let _ = ready_rx.recv_timeout(std::time::Duration::from_secs(2));
    Some(TrayHandle {
        hwnd: hwnd_holder,
        join: Some(join),
    })
}

unsafe fn add_tray_icon(hwnd: HWND) -> bool {
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_ID;
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
    nid.uCallbackMessage = WM_TRAY_CALLBACK;

    let dpi = GetDpiForSystem();
    let hicon = LoadImageW(
        GetModuleHandleW(null()),
        APP_ICON_RES_ID as *const u16,
        IMAGE_ICON,
        GetSystemMetricsForDpi(SM_CXSMICON, dpi),
        GetSystemMetricsForDpi(SM_CYSMICON, dpi),
        0,
    );
    if !hicon.is_null() {
        nid.hIcon = hicon;
    }

    let tip = wide(APP_NAME_ZH);
    let copy_len = tip.len().min(nid.szTip.len());
    nid.szTip[..copy_len].copy_from_slice(&tip[..copy_len]);

    let added =
        Shell_NotifyIconW(NIM_ADD, &nid) != 0 || Shell_NotifyIconW(NIM_MODIFY, &nid) != 0;
    if added {
        let mut ver: NOTIFYICONDATAW = std::mem::zeroed();
        ver.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        ver.hWnd = hwnd;
        ver.uID = TRAY_ICON_ID;
        ver.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        let v4_ok = Shell_NotifyIconW(NIM_SETVERSION, &ver) != 0;
        TRAY_V4.store(v4_ok, Ordering::Relaxed);
    }
    if !hicon.is_null() {
        DestroyIcon(hicon);
    }
    added
}

unsafe fn remove_tray_icon(hwnd: HWND) {
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_ID;
    Shell_NotifyIconW(NIM_DELETE, &nid);
}

fn clone_shared() -> Option<Arc<SharedGuiState>> {
    TRAY_STATE.lock().ok().and_then(|g| g.as_ref().cloned())
}

unsafe fn show_context_menu(hwnd: HWND, anchor: Option<POINT>) {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    let open_txt = wide("打开主窗口");
    let set_txt = wide("打开设置");
    let theme_txt = wide("切换浅色 / 深色主题");
    let exit_txt = wide("退出虚拟机摆渡车");

    AppendMenuW(menu, MF_STRING, CMD_OPEN as usize, open_txt.as_ptr());
    AppendMenuW(menu, MF_STRING, CMD_SETTINGS as usize, set_txt.as_ptr());
    AppendMenuW(
        menu,
        MF_STRING,
        CMD_TOGGLE_THEME as usize,
        theme_txt.as_ptr(),
    );
    AppendMenuW(menu, MF_SEPARATOR, 0, null());
    AppendMenuW(menu, MF_STRING, CMD_EXIT as usize, exit_txt.as_ptr());

    let pt = anchor
        .filter(|p| p.x != -1 || p.y != -1)
        .unwrap_or_else(|| {
            let mut p = POINT { x: 0, y: 0 };
            GetCursorPos(&mut p);
            p
        });

    SetWindowPos(
        hwnd,
        HWND_TOPMOST,
        0,
        0,
        0,
        0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
    );
    SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenuEx(
        menu,
        TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
        pt.x,
        pt.y,
        hwnd,
        null(),
    ) as u32;
    DestroyMenu(menu);
    PostMessageW(hwnd, WM_NULL, 0, 0);

    match cmd {
        CMD_OPEN => {
            if let Some(shared) = clone_shared() {
                shared.send_cmd(GuiCommand::ShowWindow);
            }
        }
        CMD_SETTINGS => {
            if let Some(shared) = clone_shared() {
                shared.send_cmd(GuiCommand::ShowWindow);
                shared.send_cmd(GuiCommand::OpenSettings);
            }
        }
        CMD_TOGGLE_THEME => {
            if let Some(shared) = clone_shared() {
                shared.send_cmd(GuiCommand::ToggleTheme);
            }
        }
        CMD_EXIT => {
            if let Some(shared) = clone_shared() {
                shared.send_cmd(GuiCommand::RequestExit);
            }
        }
        _ => {
            let mut data: NOTIFYICONDATAW = std::mem::zeroed();
            data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            data.hWnd = hwnd;
            data.uID = TRAY_ICON_ID;
            Shell_NotifyIconW(NIM_SETFOCUS, &data);
        }
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_TRAY_QUIT => {
            PostQuitMessage(0);
            0
        }
        WM_TRAY_SHOW => {
            if let Some(shared) = clone_shared() {
                shared.send_cmd(GuiCommand::ShowWindow);
            }
            0
        }
        WM_TRAY_CALLBACK => {
            let v4 = TRAY_V4.load(Ordering::Relaxed);
            let event = (lparam as u32) & 0xFFFF;
            match event {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK if !v4 => {
                    if let Some(shared) = clone_shared() {
                        shared.send_cmd(GuiCommand::ShowWindow);
                    }
                }
                NIN_SELECT | NIN_KEYSELECT => {
                    if let Some(shared) = clone_shared() {
                        shared.send_cmd(GuiCommand::ShowWindow);
                    }
                }
                WM_RBUTTONUP | WM_CONTEXTMENU if !v4 => {
                    show_context_menu(hwnd, None);
                }
                WM_CONTEXTMENU => {
                    show_context_menu(
                        hwnd,
                        Some(POINT {
                            x: wparam as i16 as i32,
                            y: (wparam >> 16) as i16 as i32,
                        }),
                    );
                }
                _ => {}
            }
            0
        }
        other => {
            let tb_msg = TASKBAR_CREATED_MSG.load(Ordering::Relaxed);
            if tb_msg != 0 && other == tb_msg {
                let added = add_tray_icon(hwnd);
                if let Some(shared) = clone_shared() {
                    shared.tray_registered.store(added, Ordering::SeqCst);
                }
                return 0;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
    }
}
