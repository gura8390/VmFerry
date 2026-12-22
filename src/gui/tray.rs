//! 原生 Windows 系统托盘图标与中文右键菜单（Shell_NotifyIconW）。

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE,
    NIM_MODIFY, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, LoadIconW, LoadImageW,
    PostMessageW, PostQuitMessage, RegisterClassW, SetForegroundWindow, TrackPopupMenu,
    TranslateMessage, IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTSIZE, LR_SHARED, MF_SEPARATOR,
    MF_STRING, MSG, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTBUTTON, WM_APP, WM_COMMAND,
    WM_DESTROY, WM_LBUTTONDBLCLK, WM_RBUTTONUP, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
};

use super::{GuiCommand, GuiTab, SharedGuiState, APP_NAME_ZH};

const WM_TRAY_ICON: u32 = WM_APP + 1;
const WM_TRAY_QUIT: u32 = WM_APP + 2;
const CMD_OPEN: usize = 1001;
const CMD_SETTINGS: usize = 1002;
const CMD_EXIT: usize = 1003;
const TRAY_UID: u32 = 1;

fn wide_null(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

pub struct TrayHandle {
    hwnd: usize,
    join: Option<std::thread::JoinHandle<()>>,
}

impl TrayHandle {
    pub fn shutdown(&mut self) {
        if self.hwnd != 0 {
            unsafe {
                PostMessageW(self.hwnd as HWND, WM_TRAY_QUIT, 0, 0);
            }
            self.hwnd = 0;
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

static TRAY_STATE: std::sync::Mutex<Option<Arc<SharedGuiState>>> = std::sync::Mutex::new(None);

pub fn start_tray(shared: Arc<SharedGuiState>) -> Option<TrayHandle> {
    if let Ok(mut guard) = TRAY_STATE.lock() {
        *guard = Some(Arc::clone(&shared));
    }
    let (tx, rx) = std::sync::mpsc::channel::<usize>();
    let shared_thread = Arc::clone(&shared);
    let join = std::thread::Builder::new()
        .name("vmferry-tray".to_string())
        .spawn(move || unsafe {
            let hinstance = GetModuleHandleW(std::ptr::null());
            let class_name = wide_null("VmFerryTrayWindowClass");
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(tray_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class_name.as_ptr(),
            };
            RegisterClassW(&wc);

            let title = wide_null(APP_NAME_ZH);
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                0,
                0,
                0,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                hinstance,
                std::ptr::null(),
            );
            if hwnd.is_null() {
                let _ = tx.send(0);
                return;
            }
            let mut hicon = LoadImageW(
                hinstance,
                1usize as *const u16,
                IMAGE_ICON,
                16,
                16,
                0,
            );
            let mut owns_icon = !hicon.is_null();
            if hicon.is_null() {
                hicon = LoadImageW(
                    hinstance,
                    1usize as *const u16,
                    IMAGE_ICON,
                    0,
                    0,
                    LR_DEFAULTSIZE | LR_SHARED,
                );
                owns_icon = false;
            }
            if hicon.is_null() {
                hicon = LoadIconW(std::ptr::null_mut(), IDI_APPLICATION);
                owns_icon = false;
            }
            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = TRAY_UID;
            nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
            nid.uCallbackMessage = WM_TRAY_ICON;
            nid.hIcon = hicon;
            let tip_utf16: Vec<u16> = APP_NAME_ZH.encode_utf16().collect();
            for (i, &ch) in tip_utf16.iter().take(nid.szTip.len() - 1).enumerate() {
                nid.szTip[i] = ch;
            }
            let mut added = Shell_NotifyIconW(NIM_ADD, &nid) != 0
                || Shell_NotifyIconW(NIM_MODIFY, &nid) != 0;
            if !added {
                nid.hIcon = LoadIconW(std::ptr::null_mut(), IDI_APPLICATION);
                added = Shell_NotifyIconW(NIM_ADD, &nid) != 0
                    || Shell_NotifyIconW(NIM_MODIFY, &nid) != 0;
            }
            shared_thread.tray_registered.store(added, Ordering::SeqCst);
            let _ = tx.send(hwnd as usize);

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            shared_thread.tray_registered.store(false, Ordering::SeqCst);
            if owns_icon && !hicon.is_null() {
                DestroyIcon(hicon);
            }
            let _ = DestroyWindow(hwnd);
            if let Ok(mut guard) = TRAY_STATE.lock() {
                *guard = None;
            }
        })
        .ok()?;
    let hwnd = rx.recv().ok()?;
    if hwnd == 0 {
        let _ = join.join();
        return None;
    }
    Some(TrayHandle {
        hwnd,
        join: Some(join),
    })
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
        WM_TRAY_ICON => {
            let event = (lparam as u32) & 0xFFFF;
            if event == WM_LBUTTONDBLCLK {
                if let Ok(guard) = TRAY_STATE.lock() {
                    if let Some(shared) = guard.as_ref() {
                        shared.send_cmd(GuiCommand::ShowWindow);
                    }
                }
            } else if event == WM_RBUTTONUP {
                show_context_menu(hwnd);
            }
            0
        }
        WM_COMMAND => {
            let id = wparam & 0xFFFF;
            if let Ok(guard) = TRAY_STATE.lock() {
                if let Some(shared) = guard.as_ref() {
                    match id {
                        CMD_OPEN => shared.send_cmd(GuiCommand::ShowWindow),
                        CMD_SETTINGS => {
                            shared.send_cmd(GuiCommand::ShowWindow);
                            shared.send_cmd(GuiCommand::SwitchTab(GuiTab::Settings));
                        }
                        CMD_EXIT => shared.send_cmd(GuiCommand::RequestExit),
                        _ => {}
                    }
                }
            }
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn show_context_menu(hwnd: HWND) {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    let open_label = wide_null("打开主窗口");
    let settings_label = wide_null("打开设置");
    let exit_label = wide_null("退出虚拟机摆渡车");
    AppendMenuW(menu, MF_STRING, CMD_OPEN, open_label.as_ptr());
    AppendMenuW(menu, MF_STRING, CMD_SETTINGS, settings_label.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    AppendMenuW(menu, MF_STRING, CMD_EXIT, exit_label.as_ptr());

    let mut pt: POINT = std::mem::zeroed();
    GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd);
    TrackPopupMenu(
        menu,
        TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
        pt.x,
        pt.y,
        0,
        hwnd,
        std::ptr::null() as *const c_void as *const _,
    );
    DestroyMenu(menu);
}
