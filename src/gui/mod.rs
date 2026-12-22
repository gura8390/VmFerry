//! VmFerry 桌面图形界面（虚拟机摆渡车）：
//! 基于 Rust + egui (eframe/glow)，提供人类可用的下载监控、一键摆渡、收件箱浏览、
//! 虚拟机实时画面预览/OCR/操控、原生托盘、启动文件夹自启及本机 Streamable HTTP MCP。

pub mod app;
pub mod mcp_http;
pub mod settings;
pub mod startup;
pub mod tray;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use crate::host::session::HostSession;

pub const APP_NAME_ZH: &str = "虚拟机摆渡车";
pub const DEFAULT_MCP_PORT: u16 = 47821;
pub const APP_ICON_ICO: &[u8] = include_bytes!("../../assets/vmferry.ico");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuiTab {
    Overview,
    Downloads,
    Inbox,
    VmPreview,
    Settings,
}

impl GuiTab {
    pub fn id(self) -> &'static str {
        match self {
            Self::Overview => "overview",
            Self::Downloads => "downloads",
            Self::Inbox => "inbox",
            Self::VmPreview => "vm",
            Self::Settings => "settings",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Overview => "概览与连接",
            Self::Downloads => "下载监控",
            Self::Inbox => "宿主机收件箱",
            Self::VmPreview => "虚拟机预览",
            Self::Settings => "设置与关于",
        }
    }

    pub fn from_id(s: &str) -> Option<Self> {
        match s {
            "overview" => Some(Self::Overview),
            "downloads" => Some(Self::Downloads),
            "inbox" => Some(Self::Inbox),
            "vm" | "preview" => Some(Self::VmPreview),
            "settings" => Some(Self::Settings),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum GuiCommand {
    ShowWindow,
    HideWindow,
    FocusWindow,
    SwitchTab(GuiTab),
    ApplySettings(settings::GuiSettings),
    ReloadSession,
    RequestExit,
}

pub struct SharedGuiState {
    pub settings_path: PathBuf,
    pub settings: Mutex<settings::GuiSettings>,
    pub session: Mutex<Option<HostSession>>,
    pub active_tab: Mutex<GuiTab>,
    pub window_visible: AtomicBool,
    pub main_hwnd: AtomicUsize,
    pub tray_registered: AtomicBool,
    pub mcp_port: Mutex<Option<u16>>,
    pub exit_requested: AtomicBool,
    pub cmd_tx: Mutex<mpsc::Sender<GuiCommand>>,
    pub egui_ctx: Mutex<Option<eframe::egui::Context>>,
}

impl SharedGuiState {
    pub fn new(
        settings_path: PathBuf,
        initial_settings: settings::GuiSettings,
        session: Option<HostSession>,
        cmd_tx: mpsc::Sender<GuiCommand>,
        initial_visible: bool,
        mcp_port: Option<u16>,
    ) -> Arc<Self> {
        Arc::new(Self {
            settings_path,
            settings: Mutex::new(initial_settings),
            session: Mutex::new(session),
            active_tab: Mutex::new(GuiTab::Overview),
            window_visible: AtomicBool::new(initial_visible),
            main_hwnd: AtomicUsize::new(0),
            tray_registered: AtomicBool::new(false),
            mcp_port: Mutex::new(mcp_port),
            exit_requested: AtomicBool::new(false),
            cmd_tx: Mutex::new(cmd_tx),
            egui_ctx: Mutex::new(None),
        })
    }

    pub fn send_cmd(&self, cmd: GuiCommand) {
        let hwnd = self.main_hwnd.load(Ordering::SeqCst);
        match &cmd {
            GuiCommand::ShowWindow | GuiCommand::FocusWindow => {
                self.window_visible.store(true, Ordering::SeqCst);
                if hwnd != 0 {
                    unsafe {
                        let h = hwnd as windows_sys::Win32::Foundation::HWND;
                        windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(
                            h,
                            windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOW,
                        );
                        windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(
                            h,
                            windows_sys::Win32::UI::WindowsAndMessaging::SW_RESTORE,
                        );
                        windows_sys::Win32::UI::WindowsAndMessaging::SetForegroundWindow(h);
                    }
                }
            }
            GuiCommand::HideWindow => {
                self.window_visible.store(false, Ordering::SeqCst);
                if hwnd != 0 {
                    unsafe {
                        let h = hwnd as windows_sys::Win32::Foundation::HWND;
                        windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(
                            h,
                            windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE,
                        );
                    }
                }
            }
            GuiCommand::RequestExit => {
                self.exit_requested.store(true, Ordering::SeqCst);
                if hwnd != 0 {
                    unsafe {
                        let h = hwnd as windows_sys::Win32::Foundation::HWND;
                        windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                            h,
                            windows_sys::Win32::UI::WindowsAndMessaging::WM_CLOSE,
                            0,
                            0,
                        );
                    }
                }
            }
            _ => {}
        }
        if let Ok(tx) = self.cmd_tx.lock() {
            let _ = tx.send(cmd);
        }
        if let Ok(ctx_guard) = self.egui_ctx.lock() {
            if let Some(ctx) = ctx_guard.as_ref() {
                ctx.request_repaint();
            }
        }
    }

    pub fn is_visible(&self) -> bool {
        self.window_visible.load(Ordering::SeqCst)
    }

    pub fn is_tray_registered(&self) -> bool {
        self.tray_registered.load(Ordering::SeqCst)
    }
}

pub struct LaunchOptions {
    pub config_path: Option<PathBuf>,
    pub settings_path: Option<PathBuf>,
    pub start_hidden: bool,
    pub mcp_port: Option<u16>,
    pub no_mcp: bool,
    pub no_tray: bool,
}

pub fn run(opts: LaunchOptions) -> Result<(), String> {
    app::run_app(opts)
}
