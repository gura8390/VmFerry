//! 虚拟机摆渡车（VmFerry GUI）主窗口实现（Rust + egui / eframe + glow）。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, ColorImage, Margin, RichText, Stroke, TextureHandle, Vec2};

use crate::config::{create_instance, HostConfig};
use crate::host::landing::InboxRecord;
use crate::host::ocr::OcrBox;
use crate::host::session::{CliDownloadRow, HostSession, ObserveOptions, UiaTreeOptions};
use crate::protocol::{ControlStep, ControlWindowInfo, DownloadState, MonitorSnapshot, MouseButton};
use crate::VERSION;

use super::mcp_http::{self, McpHttpHandle};
use super::settings::{default_settings_path, load_settings, save_settings_atomic, GuiSettings};
use super::startup;
use super::tray::{self, TrayHandle};
use super::{GuiCommand, GuiTab, LaunchOptions, SharedGuiState, APP_ICON_ICO, APP_NAME_ZH};

fn load_window_icon() -> Option<egui::IconData> {
    let img = image::load_from_memory(APP_ICON_ICO).ok()?.to_rgba8();
    let (width, height) = img.dimensions();
    Some(egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    })
}

fn configure_chinese_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let candidates = [
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyh.ttf",
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\simsun.ttc",
    ];
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("zh_sans".to_owned(), egui::FontData::from_owned(bytes).into());
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "zh_sans".to_owned());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("zh_sans".to_owned());
            break;
        }
    }
    ctx.set_fonts(fonts);
}

fn apply_theme(ctx: &egui::Context, theme: &str) {
    let mut visuals = if theme == "dark" {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    visuals.window_corner_radius = egui::CornerRadius::same(8);
    visuals.widgets.noninteractive.corner_radius = egui::CornerRadius::same(6);
    visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(6);
    visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(6);
    visuals.widgets.active.corner_radius = egui::CornerRadius::same(6);
    if theme != "dark" {
        visuals.panel_fill = Color32::from_rgb(246, 248, 250);
        visuals.extreme_bg_color = Color32::WHITE;
        visuals.selection.bg_fill = Color32::from_rgb(13, 115, 119);
    } else {
        visuals.panel_fill = Color32::from_rgb(22, 27, 34);
        visuals.selection.bg_fill = Color32::from_rgb(20, 145, 155);
    }
    ctx.set_visuals(visuals);
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn discover_default_config(cli_path: Option<PathBuf>, saved_path: &str) -> Option<PathBuf> {
    if let Some(p) = cli_path {
        return Some(p);
    }
    if !saved_path.trim().is_empty() {
        let p = PathBuf::from(saved_path.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join("host.toml");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

enum WorkerMsg {
    PingDone(Result<(String, u16, u64), String>),
    DownloadsDone(Result<(MonitorSnapshot, Vec<CliDownloadRow>), String>),
    SubmitDone(Result<String, String>),
    PullDone(Result<InboxRecord, String>),
    DeleteDone(Result<(String, u64), String>),
    WindowsDone(Result<Vec<ControlWindowInfo>, String>),
    ObserveDone(Result<ObservedFrame, String>),
    ActDone(Result<String, String>),
    ShellDone(Result<String, String>),
    ClipboardGetDone(Result<String, String>),
    ClipboardSetDone(Result<u32, String>),
    UiaTreeDone(Result<String, String>),
}

struct ObservedFrame {
    frame_id: Option<String>,
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    ocr_text: String,
    ocr_boxes: Vec<OcrBox>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DownloadFilter {
    All,
    Active,
    Complete,
    Unpulled,
}

struct Toast {
    text: String,
    is_error: bool,
    created: Instant,
}

struct SetupWizardState {
    open: bool,
    out_dir: String,
    guest_addr: String,
    guest_download_dir: String,
    ocr_program: String,
    feedback: String,
}

impl Default for SetupWizardState {
    fn default() -> Self {
        Self {
            open: false,
            out_dir: r"D:\VmFerrySetup".to_string(),
            guest_addr: "192.168.56.101:47820".to_string(),
            guest_download_dir: r"C:\Users\VmFerry\Downloads".to_string(),
            ocr_program: r"D:\codex\01-桌面工具\OCR\dist\OCR\OCR.exe".to_string(),
            feedback: String::new(),
        }
    }
}

struct VmFerryApp {
    shared: Arc<SharedGuiState>,
    cmd_rx: mpsc::Receiver<GuiCommand>,
    worker_tx: mpsc::Sender<WorkerMsg>,
    worker_rx: mpsc::Receiver<WorkerMsg>,
    _tray: Option<TrayHandle>,
    _mcp: Option<McpHttpHandle>,

    tab: GuiTab,
    settings: GuiSettings,
    autostart_enabled: bool,
    toast: Option<Toast>,
    busy_label: Option<String>,

    // 概览与连接状态
    ping_status: String,
    ping_ok: Option<bool>,
    last_snapshot: Option<MonitorSnapshot>,
    downloads: Vec<CliDownloadRow>,
    download_filter: DownloadFilter,
    submit_url: String,
    submit_downloader: String,
    pending_delete_id: Option<String>,
    last_auto_refresh: Instant,

    // 收件箱
    inbox_records: Vec<InboxRecord>,
    inbox_search: String,

    // 虚拟机预览与操控
    vm_windows: Vec<ControlWindowInfo>,
    selected_window_id: Option<String>,
    preview_texture: Option<TextureHandle>,
    preview_size: (u32, u32),
    preview_frame_id: Option<String>,
    preview_ocr_text: String,
    preview_ocr_boxes: Vec<OcrBox>,
    quick_type_text: String,
    shell_cmd: String,
    shell_output: String,
    clipboard_text: String,
    uia_output: String,

    // 配置编辑缓冲
    config_draft: Option<HostConfig>,
    wizard: SetupWizardState,
}

impl VmFerryApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        shared: Arc<SharedGuiState>,
        cmd_rx: mpsc::Receiver<GuiCommand>,
        tray: Option<TrayHandle>,
        mcp: Option<McpHttpHandle>,
    ) -> Self {
        configure_chinese_fonts(&cc.egui_ctx);
        let settings = shared
            .settings
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        apply_theme(&cc.egui_ctx, &settings.theme);
        if let Ok(mut g) = shared.egui_ctx.lock() {
            *g = Some(cc.egui_ctx.clone());
        }
        let (worker_tx, worker_rx) = mpsc::channel();
        let (inbox_records, config_draft) = shared
            .session
            .lock()
            .ok()
            .and_then(|g| {
                g.as_ref()
                    .map(|s| (s.ledger().to_vec(), Some(s.config().clone())))
            })
            .unwrap_or_else(|| (Vec::new(), None));
        let mut app = Self {
            shared,
            cmd_rx,
            worker_tx,
            worker_rx,
            _tray: tray,
            _mcp: mcp,
            tab: GuiTab::Overview,
            settings,
            autostart_enabled: startup::is_enabled(),
            toast: None,
            busy_label: None,
            ping_status: "尚未检测连接".to_string(),
            ping_ok: None,
            last_snapshot: None,
            downloads: Vec::new(),
            download_filter: DownloadFilter::All,
            submit_url: String::new(),
            submit_downloader: String::new(),
            pending_delete_id: None,
            last_auto_refresh: Instant::now(),
            inbox_records,
            inbox_search: String::new(),
            vm_windows: Vec::new(),
            selected_window_id: None,
            preview_texture: None,
            preview_size: (0, 0),
            preview_frame_id: None,
            preview_ocr_text: String::new(),
            preview_ocr_boxes: Vec::new(),
            quick_type_text: String::new(),
            shell_cmd: String::new(),
            shell_output: String::new(),
            clipboard_text: String::new(),
            uia_output: String::new(),
            config_draft,
            wizard: SetupWizardState::default(),
        };
        if app.config_draft.is_some() {
            app.trigger_ping(&cc.egui_ctx);
        }
        app
    }

    fn set_toast(&mut self, text: impl Into<String>, is_error: bool) {
        self.toast = Some(Toast {
            text: text.into(),
            is_error,
            created: Instant::now(),
        });
    }

    fn sync_from_session(&mut self) {
        if let Ok(mut guard) = self.shared.session.lock() {
            if let Some(sess) = guard.as_mut() {
                let _ = sess.reload_ledger();
                self.inbox_records = sess.ledger().to_vec();
                self.config_draft = Some(sess.config().clone());
            } else {
                self.inbox_records.clear();
                self.config_draft = None;
            }
        }
    }

    fn load_config_file(&mut self, path: PathBuf, ctx: &egui::Context) {
        match HostSession::load(&path) {
            Ok(sess) => {
                let path_str = path.to_string_lossy().into_owned();
                self.settings.host_config_path = path_str;
                let _ = save_settings_atomic(&self.shared.settings_path, &self.settings);
                if let Ok(mut g) = self.shared.settings.lock() {
                    *g = self.settings.clone();
                }
                if let Ok(mut g) = self.shared.session.lock() {
                    *g = Some(sess);
                }
                self.sync_from_session();
                self.set_toast("已加载宿主机配置文件", false);
                self.trigger_ping(ctx);
            }
            Err(e) => {
                self.set_toast(format!("加载配置失败：{}", e.display_zh()), true);
            }
        }
    }

    fn trigger_ping(&mut self, ctx: &egui::Context) {
        let shared = Arc::clone(&self.shared);
        let tx = self.worker_tx.clone();
        let ctx = ctx.clone();
        self.busy_label = Some("正在测试虚拟机连接…".to_string());
        std::thread::spawn(move || {
            let started = Instant::now();
            let res = match shared.session.lock() {
                Ok(guard) => match guard.as_ref() {
                    Some(sess) => sess
                        .cli_ping()
                        .map(|(ver, proto)| (ver, proto, started.elapsed().as_millis() as u64))
                        .map_err(|e| e.display_zh()),
                    None => Err("尚未加载 host.toml".to_string()),
                },
                Err(_) => Err("会话锁异常".to_string()),
            };
            let _ = tx.send(WorkerMsg::PingDone(res));
            ctx.request_repaint();
        });
    }

    fn trigger_refresh_downloads(&mut self, ctx: &egui::Context) {
        let shared = Arc::clone(&self.shared);
        let tx = self.worker_tx.clone();
        let ctx = ctx.clone();
        self.busy_label = Some("正在刷新下载任务…".to_string());
        std::thread::spawn(move || {
            let res = match shared.session.lock() {
                Ok(mut guard) => match guard.as_mut() {
                    Some(sess) => sess.cli_downloads().map_err(|e| e.display_zh()),
                    None => Err("尚未加载 host.toml".to_string()),
                },
                Err(_) => Err("会话锁异常".to_string()),
            };
            let _ = tx.send(WorkerMsg::DownloadsDone(res));
            ctx.request_repaint();
        });
    }

    fn trigger_submit_download(&mut self, ctx: &egui::Context) {
        let url = self.submit_url.trim().to_string();
        if url.is_empty() {
            self.set_toast("请先输入下载链接", true);
            return;
        }
        let dl = self.submit_downloader.trim().to_string();
        let dl_opt = if dl.is_empty() { None } else { Some(dl) };
        let shared = Arc::clone(&self.shared);
        let tx = self.worker_tx.clone();
        let ctx = ctx.clone();
        self.busy_label = Some("正在提交下载链接…".to_string());
        std::thread::spawn(move || {
            let res = match shared.session.lock() {
                Ok(mut guard) => match guard.as_mut() {
                    Some(sess) => sess
                        .op_download_submit(&url, dl_opt.as_deref())
                        .map(|v| {
                            format!(
                                "已提交给下载器 {}",
                                v["downloader"].as_str().unwrap_or("默认")
                            )
                        })
                        .map_err(|e| e.display_zh()),
                    None => Err("尚未加载 host.toml".to_string()),
                },
                Err(_) => Err("会话锁异常".to_string()),
            };
            let _ = tx.send(WorkerMsg::SubmitDone(res));
            ctx.request_repaint();
        });
    }

    fn trigger_pull(&mut self, remote_id: String, ctx: &egui::Context) {
        let shared = Arc::clone(&self.shared);
        let tx = self.worker_tx.clone();
        let ctx = ctx.clone();
        self.busy_label = Some(format!("正在流式拉取并校验 {remote_id}…"));
        std::thread::spawn(move || {
            let res = match shared.session.lock() {
                Ok(mut guard) => match guard.as_mut() {
                    Some(sess) => sess
                        .pull_remote_to_inbox(&remote_id)
                        .map_err(|e| e.display_zh()),
                    None => Err("尚未加载 host.toml".to_string()),
                },
                Err(_) => Err("会话锁异常".to_string()),
            };
            let _ = tx.send(WorkerMsg::PullDone(res));
            ctx.request_repaint();
        });
    }

    fn trigger_delete(&mut self, remote_id: String, ctx: &egui::Context) {
        let shared = Arc::clone(&self.shared);
        let tx = self.worker_tx.clone();
        let ctx = ctx.clone();
        self.busy_label = Some(format!("正在删除虚拟机原文件 {remote_id}…"));
        std::thread::spawn(move || {
            let res = match shared.session.lock() {
                Ok(mut guard) => match guard.as_mut() {
                    Some(sess) => sess
                        .delete_remote_direct(&remote_id)
                        .map(|freed| (remote_id, freed))
                        .map_err(|e| e.display_zh()),
                    None => Err("尚未加载 host.toml".to_string()),
                },
                Err(_) => Err("会话锁异常".to_string()),
            };
            let _ = tx.send(WorkerMsg::DeleteDone(res));
            ctx.request_repaint();
        });
    }

    fn trigger_refresh_windows(&mut self, ctx: &egui::Context) {
        let shared = Arc::clone(&self.shared);
        let tx = self.worker_tx.clone();
        let ctx = ctx.clone();
        self.busy_label = Some("正在枚举虚拟机窗口…".to_string());
        std::thread::spawn(move || {
            let res = match shared.session.lock() {
                Ok(mut guard) => match guard.as_mut() {
                    Some(sess) => {
                        // 同时刷新 MCP 会话映射以便观察/UIA 使用 cw-...
                        let _ = sess.op_vm_windows_list();
                        sess.cli_control_windows().map_err(|e| e.display_zh())
                    }
                    None => Err("尚未加载 host.toml".to_string()),
                },
                Err(_) => Err("会话锁异常".to_string()),
            };
            let _ = tx.send(WorkerMsg::WindowsDone(res));
            ctx.request_repaint();
        });
    }

    fn trigger_observe(&mut self, run_ocr: bool, ctx: &egui::Context) {
        let window_id = self.selected_window_id.clone();
        let shared = Arc::clone(&self.shared);
        let tx = self.worker_tx.clone();
        let ctx = ctx.clone();
        self.busy_label = Some(if run_ocr {
            "正在抓取画面并执行本地 OCR…".to_string()
        } else {
            "正在抓取虚拟机画面…".to_string()
        });
        std::thread::spawn(move || {
            let res = match shared.session.lock() {
                Ok(mut guard) => match guard.as_mut() {
                    Some(sess) => {
                        let out = if let Some(ref wid) = window_id {
                            if wid.starts_with("cw-") {
                                sess.op_vm_observe_ex(
                                    Some(wid.as_str()),
                                    ObserveOptions {
                                        ocr: Some(run_ocr),
                                        include_image: Some(true),
                                        ocr_boxes: Some(true),
                                        ..Default::default()
                                    },
                                )
                            } else {
                                sess.capture_remote(wid.as_str(), run_ocr)
                            }
                        } else {
                            sess.op_vm_observe_ex(
                                None,
                                ObserveOptions {
                                    ocr: Some(run_ocr),
                                    include_image: Some(true),
                                    ocr_boxes: Some(true),
                                    ..Default::default()
                                },
                            )
                        };
                        out.map_err(|e| e.display_zh()).and_then(|cap| {
                            let img = image::load_from_memory(&cap.png)
                                .map_err(|e| format!("解码 PNG 失败：{e}"))?
                                .to_rgba8();
                            let (w, h) = img.dimensions();
                            Ok(ObservedFrame {
                                frame_id: cap.value["frame_id"].as_str().map(|s| s.to_string()),
                                width: w,
                                height: h,
                                rgba: img.into_raw(),
                                ocr_text: cap.value["ocr_text"]
                                    .as_str()
                                    .unwrap_or("")
                                    .to_string(),
                                ocr_boxes: cap.ocr_boxes,
                            })
                        })
                    }
                    None => Err("尚未加载 host.toml".to_string()),
                },
                Err(_) => Err("会话锁异常".to_string()),
            };
            let _ = tx.send(WorkerMsg::ObserveDone(res));
            ctx.request_repaint();
        });
    }

    fn trigger_act(&mut self, steps: Vec<ControlStep>, ctx: &egui::Context) {
        let Some(frame_id) = self.preview_frame_id.clone() else {
            self.set_toast("请先抓取虚拟机画面后再执行操控动作", true);
            return;
        };
        let shared = Arc::clone(&self.shared);
        let tx = self.worker_tx.clone();
        let ctx = ctx.clone();
        self.busy_label = Some("正在向虚拟机发送操作…".to_string());
        std::thread::spawn(move || {
            let res = match shared.session.lock() {
                Ok(mut guard) => match guard.as_mut() {
                    Some(sess) => sess
                        .op_vm_act(&frame_id, steps)
                        .map(|_| "动作已执行完成".to_string())
                        .map_err(|e| e.display_zh()),
                    None => Err("尚未加载 host.toml".to_string()),
                },
                Err(_) => Err("会话锁异常".to_string()),
            };
            let _ = tx.send(WorkerMsg::ActDone(res));
            ctx.request_repaint();
        });
    }

    fn trigger_shell(&mut self, ctx: &egui::Context) {
        let cmd = self.shell_cmd.trim().to_string();
        if cmd.is_empty() {
            return;
        }
        let shared = Arc::clone(&self.shared);
        let tx = self.worker_tx.clone();
        let ctx = ctx.clone();
        self.busy_label = Some("正在虚拟机内执行 PowerShell…".to_string());
        std::thread::spawn(move || {
            let res = match shared.session.lock() {
                Ok(mut guard) => match guard.as_mut() {
                    Some(sess) => sess
                        .cli_control_shell(&cmd, None, Some(30_000))
                        .map(|o| {
                            format!(
                                "退出码：{:?} | 耗时：{}ms{}\n--- stdout ---\n{}\n--- stderr ---\n{}",
                                o.exit_code,
                                o.duration_ms,
                                if o.timed_out { "（已超时）" } else { "" },
                                o.stdout,
                                o.stderr
                            )
                        })
                        .map_err(|e| e.display_zh()),
                    None => Err("尚未加载 host.toml".to_string()),
                },
                Err(_) => Err("会话锁异常".to_string()),
            };
            let _ = tx.send(WorkerMsg::ShellDone(res));
            ctx.request_repaint();
        });
    }

    fn trigger_clipboard_get(&mut self, ctx: &egui::Context) {
        let shared = Arc::clone(&self.shared);
        let tx = self.worker_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let res = match shared.session.lock() {
                Ok(mut guard) => match guard.as_mut() {
                    Some(sess) => sess
                        .cli_control_clipboard_get()
                        .map(|(t, _)| t)
                        .map_err(|e| e.display_zh()),
                    None => Err("尚未加载 host.toml".to_string()),
                },
                Err(_) => Err("会话锁异常".to_string()),
            };
            let _ = tx.send(WorkerMsg::ClipboardGetDone(res));
            ctx.request_repaint();
        });
    }

    fn trigger_clipboard_set(&mut self, ctx: &egui::Context) {
        let text = self.clipboard_text.clone();
        let shared = Arc::clone(&self.shared);
        let tx = self.worker_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let res = match shared.session.lock() {
                Ok(mut guard) => match guard.as_mut() {
                    Some(sess) => sess
                        .cli_control_clipboard_set(&text)
                        .map_err(|e| e.display_zh()),
                    None => Err("尚未加载 host.toml".to_string()),
                },
                Err(_) => Err("会话锁异常".to_string()),
            };
            let _ = tx.send(WorkerMsg::ClipboardSetDone(res));
            ctx.request_repaint();
        });
    }

    fn trigger_uia_tree(&mut self, ctx: &egui::Context) {
        let Some(wid) = self
            .selected_window_id
            .clone()
            .filter(|id| id.starts_with("cw-"))
        else {
            self.set_toast("请先在下拉框中选择一个控制窗口（cw-...）", true);
            return;
        };
        let shared = Arc::clone(&self.shared);
        let tx = self.worker_tx.clone();
        let ctx = ctx.clone();
        self.busy_label = Some("正在读取 UIA 控件树…".to_string());
        std::thread::spawn(move || {
            let res = match shared.session.lock() {
                Ok(mut guard) => match guard.as_mut() {
                    Some(sess) => sess
                        .op_vm_uia_tree_ex(
                            &wid,
                            UiaTreeOptions {
                                max_nodes: 80,
                                interactive_only: true,
                                visible_only: true,
                                ..Default::default()
                            },
                        )
                        .map(|r| r.compact_tree)
                        .map_err(|e| e.display_zh()),
                    None => Err("尚未加载 host.toml".to_string()),
                },
                Err(_) => Err("会话锁异常".to_string()),
            };
            let _ = tx.send(WorkerMsg::UiaTreeDone(res));
            ctx.request_repaint();
        });
    }

    fn drain_commands(&mut self, ctx: &egui::Context) {
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            match cmd {
                GuiCommand::ShowWindow => {
                    self.shared.window_visible.store(true, Ordering::SeqCst);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                GuiCommand::HideWindow => {
                    self.shared.window_visible.store(false, Ordering::SeqCst);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                }
                GuiCommand::FocusWindow => {
                    self.shared.window_visible.store(true, Ordering::SeqCst);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                GuiCommand::SwitchTab(tab) => {
                    self.tab = tab;
                    if let Ok(mut g) = self.shared.active_tab.lock() {
                        *g = tab;
                    }
                }
                GuiCommand::ApplySettings(next) => {
                    apply_theme(ctx, &next.theme);
                    self.settings = next;
                    self.autostart_enabled = startup::is_enabled();
                }
                GuiCommand::ReloadSession => {
                    self.sync_from_session();
                }
                GuiCommand::RequestExit => {
                    self.shared.exit_requested.store(true, Ordering::SeqCst);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
    }

    fn drain_worker(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.worker_rx.try_recv() {
            self.busy_label = None;
            match msg {
                WorkerMsg::PingDone(Ok((ver, proto, ms))) => {
                    self.ping_ok = Some(true);
                    self.ping_status = format!("在线 · Guest v{ver}（协议 v{proto}，延迟 {ms}ms）");
                }
                WorkerMsg::PingDone(Err(e)) => {
                    self.ping_ok = Some(false);
                    self.ping_status = format!("连接失败：{e}");
                }
                WorkerMsg::DownloadsDone(Ok((snap, rows))) => {
                    self.last_snapshot = Some(snap);
                    self.downloads = rows;
                    self.sync_from_session();
                }
                WorkerMsg::DownloadsDone(Err(e)) => self.set_toast(e, true),
                WorkerMsg::SubmitDone(Ok(m)) => {
                    self.submit_url.clear();
                    self.set_toast(m, false);
                    self.trigger_refresh_downloads(ctx);
                }
                WorkerMsg::SubmitDone(Err(e)) => self.set_toast(e, true),
                WorkerMsg::PullDone(Ok(rec)) => {
                    self.sync_from_session();
                    self.set_toast(
                        format!("已拉取并校验落盘：{}（{}）", rec.file_name, rec.inbox_id),
                        false,
                    );
                }
                WorkerMsg::PullDone(Err(e)) => self.set_toast(e, true),
                WorkerMsg::DeleteDone(Ok((id, freed))) => {
                    self.set_toast(
                        format!("已删除虚拟机原文件 {id}，释放 {}", format_bytes(freed)),
                        false,
                    );
                    self.trigger_refresh_downloads(ctx);
                }
                WorkerMsg::DeleteDone(Err(e)) => self.set_toast(e, true),
                WorkerMsg::WindowsDone(Ok(list)) => {
                    self.vm_windows = list;
                    self.set_toast(format!("已发现 {} 个可见窗口", self.vm_windows.len()), false);
                }
                WorkerMsg::WindowsDone(Err(e)) => self.set_toast(e, true),
                WorkerMsg::ObserveDone(Ok(frame)) => {
                    let img = ColorImage::from_rgba_unmultiplied(
                        [frame.width as usize, frame.height as usize],
                        &frame.rgba,
                    );
                    let tex = ctx.load_texture("vm_preview", img, egui::TextureOptions::LINEAR);
                    self.preview_texture = Some(tex);
                    self.preview_size = (frame.width, frame.height);
                    self.preview_frame_id = frame.frame_id;
                    self.preview_ocr_text = frame.ocr_text;
                    self.preview_ocr_boxes = frame.ocr_boxes;
                    self.set_toast(
                        format!("已抓取画面 {}×{}", frame.width, frame.height),
                        false,
                    );
                }
                WorkerMsg::ObserveDone(Err(e)) => self.set_toast(e, true),
                WorkerMsg::ActDone(Ok(m)) => {
                    self.set_toast(m, false);
                    self.trigger_observe(false, ctx);
                }
                WorkerMsg::ActDone(Err(e)) => self.set_toast(e, true),
                WorkerMsg::ShellDone(Ok(out)) => self.shell_output = out,
                WorkerMsg::ShellDone(Err(e)) => self.set_toast(e, true),
                WorkerMsg::ClipboardGetDone(Ok(t)) => {
                    self.clipboard_text = t;
                    self.set_toast("已读取虚拟机剪贴板", false);
                }
                WorkerMsg::ClipboardGetDone(Err(e)) => self.set_toast(e, true),
                WorkerMsg::ClipboardSetDone(Ok(n)) => {
                    self.set_toast(format!("已写入虚拟机剪贴板（{n} 字符）"), false);
                }
                WorkerMsg::ClipboardSetDone(Err(e)) => self.set_toast(e, true),
                WorkerMsg::UiaTreeDone(Ok(tree)) => self.uia_output = tree,
                WorkerMsg::UiaTreeDone(Err(e)) => self.set_toast(e, true),
            }
        }
    }

    fn render_sidebar(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("nav_sidebar")
            .resizable(false)
            .exact_width(180.0)
            .frame(
                egui::Frame::side_top_panel(&ctx.style())
                    .inner_margin(Margin::symmetric(12, 14)),
            )
            .show(ctx, |ui| {
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new(APP_NAME_ZH)
                            .size(18.0)
                            .strong()
                            .color(Color32::from_rgb(13, 115, 119)),
                    );
                    ui.label(RichText::new(format!("VmFerry v{VERSION}")).small().weak());
                    ui.add_space(14.0);

                    for tab in [
                        GuiTab::Overview,
                        GuiTab::Downloads,
                        GuiTab::Inbox,
                        GuiTab::VmPreview,
                        GuiTab::Settings,
                    ] {
                        let selected = self.tab == tab;
                        let btn = egui::Button::new(
                            RichText::new(tab.title()).size(14.0).color(if selected {
                                Color32::WHITE
                            } else {
                                ui.visuals().text_color()
                            }),
                        )
                        .min_size(Vec2::new(152.0, 34.0))
                        .fill(if selected {
                            Color32::from_rgb(13, 115, 119)
                        } else {
                            Color32::TRANSPARENT
                        });
                        if ui.add(btn).clicked() {
                            self.tab = tab;
                            if let Ok(mut g) = self.shared.active_tab.lock() {
                                *g = tab;
                            }
                            if tab == GuiTab::Downloads && self.config_draft.is_some() {
                                self.trigger_refresh_downloads(ctx);
                            } else if tab == GuiTab::Inbox {
                                self.sync_from_session();
                            }
                        }
                        ui.add_space(4.0);
                    }

                    ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                        let mcp_text = match self.shared.mcp_port.lock().ok().and_then(|g| *g) {
                            Some(p) => format!("本机 MCP：127.0.0.1:{p}"),
                            None => "本机 MCP：未启动".to_string(),
                        };
                        ui.label(RichText::new(mcp_text).small().weak());
                        ui.add_space(2.0);
                        let dot_color = match self.ping_ok {
                            Some(true) => Color32::from_rgb(34, 154, 78),
                            Some(false) => Color32::from_rgb(209, 67, 67),
                            None => Color32::GRAY,
                        };
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("●").color(dot_color));
                            ui.label(
                                RichText::new(match self.ping_ok {
                                    Some(true) => "虚拟机已连接",
                                    Some(false) => "未连接",
                                    None => "待检测",
                                })
                                .small(),
                            );
                        });
                    });
                });
            });
    }

    fn render_overview(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.heading("概览与连接");
        ui.add_space(8.0);

        egui::Frame::group(ui.style())
            .inner_margin(Margin::same(14))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new("配置文件：").strong());
                    let path_txt = if self.settings.host_config_path.is_empty() {
                        "未加载（请选择 host.toml 或使用向导生成）"
                    } else {
                        &self.settings.host_config_path
                    };
                    ui.label(path_txt);
                });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("选择 host.toml…").clicked() {
                        if let Some(p) = rfd::FileDialog::new()
                            .add_filter("TOML 配置", &["toml"])
                            .pick_file()
                        {
                            self.load_config_file(p, ctx);
                        }
                    }
                    if ui.button("新建密钥与配置向导").clicked() {
                        self.wizard.open = true;
                        self.wizard.feedback.clear();
                    }
                    if ui
                        .add_enabled(self.config_draft.is_some(), egui::Button::new("测试连接"))
                        .clicked()
                    {
                        self.trigger_ping(ctx);
                    }
                });
                ui.add_space(8.0);
                ui.label(format!("连接状态：{}", self.ping_status));
            });

        ui.add_space(12.0);
        if let Some(cfg) = &self.config_draft {
            egui::Frame::group(ui.style())
                .inner_margin(Margin::same(14))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(RichText::new("当前实例摘要").strong().size(15.0));
                    ui.add_space(6.0);
                    egui::Grid::new("overview_grid")
                        .num_columns(2)
                        .spacing([18.0, 6.0])
                        .show(ui, |ui| {
                            ui.label("虚拟机地址");
                            ui.monospace(&cfg.guest_addr);
                            ui.end_row();
                            ui.label("宿主机收件箱");
                            ui.monospace(&cfg.inbox_dir);
                            ui.end_row();
                            ui.label("本地 OCR");
                            ui.label(if cfg.ocr.enabled {
                                format!(
                                    "已启用（语言：{}，格式：{}，省略 PNG：{}）",
                                    cfg.ocr.language,
                                    cfg.ocr.output_format,
                                    if cfg.ocr.omit_image { "是" } else { "否" }
                                )
                            } else {
                                "未启用".to_string()
                            });
                            ui.end_row();
                            ui.label("虚拟机桌面控制");
                            ui.label(if cfg.control.enabled {
                                "已启用（需 guest.toml 同步开启）"
                            } else {
                                "未启用（仅下载监控与摆渡）"
                            });
                            ui.end_row();
                            ui.label("收件箱已落盘文件");
                            ui.label(format!("{} 个文件", self.inbox_records.len()));
                            ui.end_row();
                        });
                });
        }
    }

    fn render_downloads(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            ui.heading("虚拟机下载监控与摆渡");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(self.config_draft.is_some(), egui::Button::new("立即刷新"))
                    .clicked()
                {
                    self.trigger_refresh_downloads(ctx);
                }
            });
        });
        ui.add_space(6.0);

        // 提交下载链接栏
        egui::Frame::group(ui.style())
            .inner_margin(Margin::same(10))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label("提交链接：");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.submit_url)
                            .desired_width(ui.available_width() - 240.0)
                            .hint_text("粘贴 http / https / magnet / thunder 链接…"),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.submit_downloader)
                            .desired_width(110.0)
                            .hint_text("下载器(可选)"),
                    );
                    if ui
                        .add_enabled(self.config_draft.is_some(), egui::Button::new("提交下载"))
                        .clicked()
                    {
                        self.trigger_submit_download(ctx);
                    }
                });
            });

        ui.add_space(6.0);
        // 筛选按钮
        ui.horizontal(|ui| {
            for (f, label) in [
                (DownloadFilter::All, "全部"),
                (DownloadFilter::Active, "进行中"),
                (DownloadFilter::Complete, "已完工"),
                (DownloadFilter::Unpulled, "未拉取"),
            ] {
                if ui
                    .selectable_label(self.download_filter == f, label)
                    .clicked()
                {
                    self.download_filter = f;
                }
            }
            if let Some(snap) = &self.last_snapshot {
                ui.separator();
                ui.label(
                    RichText::new(format!(
                        "监听：{} | 写入速率：{}/s | 进程监控：{}",
                        if snap.watcher_active { "正常" } else { "异常" },
                        format_bytes(snap.downloader_write_bps),
                        if snap.process_monitoring_configured {
                            "已配置"
                        } else {
                            "未配置"
                        }
                    ))
                    .small()
                    .weak(),
                );
            }
        });
        ui.add_space(6.0);

        let pulled_ids: std::collections::HashSet<&str> = self
            .inbox_records
            .iter()
            .filter(|r| !r.source_id.is_empty())
            .map(|r| r.source_id.as_str())
            .collect();

        let rows: Vec<CliDownloadRow> = self
            .downloads
            .iter()
            .filter(|r| match self.download_filter {
                DownloadFilter::All => true,
                DownloadFilter::Active => r.state != DownloadState::Complete,
                DownloadFilter::Complete => r.state == DownloadState::Complete,
                DownloadFilter::Unpulled => !pulled_ids.contains(r.remote_id.as_str()),
            })
            .cloned()
            .collect();

        if rows.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(
                    RichText::new("暂无下载任务；点击右上角“立即刷新”或提交新链接。")
                        .weak(),
                );
            });
            return;
        }

        let mut pull_target: Option<String> = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            for row in &rows {
                let is_pulled = pulled_ids.contains(row.remote_id.as_str());
                egui::Frame::group(ui.style())
                    .inner_margin(Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal(|ui| {
                            let (badge, color) = if row.stalled {
                                ("已卡住", Color32::from_rgb(209, 67, 67))
                            } else {
                                match row.state {
                                    DownloadState::Complete => {
                                        ("已完工", Color32::from_rgb(34, 154, 78))
                                    }
                                    DownloadState::Verifying => {
                                        ("校验中", Color32::from_rgb(212, 136, 6))
                                    }
                                    DownloadState::Downloading => {
                                        ("下载中", Color32::from_rgb(24, 119, 242))
                                    }
                                }
                            };
                            ui.label(RichText::new(format!("[{badge}]")).strong().color(color));
                            ui.label(RichText::new(&row.name).strong());
                            if is_pulled {
                                ui.label(
                                    RichText::new("✓ 已拉入收件箱")
                                        .small()
                                        .color(Color32::from_rgb(13, 115, 119)),
                                );
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "ID：{} | 分类：{} | 大小：{} | 静默：{}秒 | 原因：{}",
                                    row.remote_id,
                                    row.category.zh(),
                                    format_bytes(row.size_bytes),
                                    row.quiet_secs,
                                    row.reason.zh()
                                ))
                                .small()
                                .weak(),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let ready = row.exists && row.state == DownloadState::Complete;
                                    if ui
                                        .add_enabled(ready, egui::Button::new("删除原文件"))
                                        .clicked()
                                    {
                                        self.pending_delete_id = Some(row.remote_id.clone());
                                    }
                                    if ui
                                        .add_enabled(ready, egui::Button::new("拉取到宿主机"))
                                        .clicked()
                                    {
                                        pull_target = Some(row.remote_id.clone());
                                    }
                                },
                            );
                        });
                    });
                ui.add_space(4.0);
            }
        });
        if let Some(id) = pull_target {
            self.trigger_pull(id, ctx);
        }
    }

    fn render_inbox(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("宿主机收件箱");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("刷新台账").clicked() {
                    self.sync_from_session();
                }
                if let Some(cfg) = &self.config_draft {
                    let inbox_dir = cfg.inbox_dir.clone();
                    if ui.button("打开收件箱目录").clicked() {
                        let _ = Command::new("explorer.exe").arg(&inbox_dir).spawn();
                    }
                }
            });
        });
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label("搜索：");
            ui.add(
                egui::TextEdit::singleline(&mut self.inbox_search)
                    .desired_width(280.0)
                    .hint_text("按文件名或 inbox_id 过滤…"),
            );
        });
        ui.add_space(6.0);

        let needle = self.inbox_search.trim().to_ascii_lowercase();
        let filtered: Vec<InboxRecord> = self
            .inbox_records
            .iter()
            .rev()
            .filter(|r| {
                needle.is_empty()
                    || r.file_name.to_ascii_lowercase().contains(&needle)
                    || r.inbox_id.to_ascii_lowercase().contains(&needle)
            })
            .cloned()
            .collect();

        if filtered.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new("收件箱暂无匹配记录。").weak());
            });
            return;
        }

        let inbox_dir = self
            .config_draft
            .as_ref()
            .map(|c| PathBuf::from(&c.inbox_dir));
        egui::ScrollArea::vertical().show(ui, |ui| {
            for rec in &filtered {
                egui::Frame::group(ui.style())
                    .inner_margin(Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&rec.file_name).strong());
                            ui.label(
                                RichText::new("✓ MOTW 已校验")
                                    .small()
                                    .color(Color32::from_rgb(34, 154, 78)),
                            );
                        });
                        ui.horizontal(|ui| {
                            let short_sha: String = rec.sha256.chars().take(12).collect();
                            ui.label(
                                RichText::new(format!(
                                    "{} | {} | {} | SHA-256: {}…",
                                    rec.inbox_id,
                                    rec.category.zh(),
                                    format_bytes(rec.size_bytes),
                                    short_sha
                                ))
                                .small()
                                .weak(),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if let Some(ref dir) = inbox_dir {
                                        let full = dir.join(&rec.file_name);
                                        if ui.button("复制路径").clicked() {
                                            ui.ctx().copy_text(full.to_string_lossy().into_owned());
                                            self.set_toast("已复制文件路径到剪贴板", false);
                                        }
                                        if ui.button("定位文件").clicked() {
                                            let _ = Command::new("explorer.exe")
                                                .arg(format!("/select,{}", full.display()))
                                                .spawn();
                                        }
                                    }
                                },
                            );
                        });
                    });
                ui.add_space(4.0);
            }
        });
    }

    fn render_vm_preview(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.heading("虚拟机实时画面预览、OCR 与操控");
        ui.add_space(6.0);

        let control_enabled = self
            .config_draft
            .as_ref()
            .map(|c| c.control.enabled)
            .unwrap_or(false);

        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(control_enabled, egui::Button::new("刷新窗口列表"))
                .clicked()
            {
                self.trigger_refresh_windows(ctx);
            }
            let selected_label = match &self.selected_window_id {
                None => "完整虚拟桌面".to_string(),
                Some(id) => format!("窗口 {id}"),
            };
            egui::ComboBox::from_id_salt("vm_window_combo")
                .selected_text(selected_label)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.selected_window_id, None, "完整虚拟桌面");
                    for w in &self.vm_windows {
                        let label = format!(
                            "{} ({}×{} PID {}){}",
                            w.window_id,
                            w.width,
                            w.height,
                            w.pid,
                            if w.foreground { " [前台]" } else { "" }
                        );
                        ui.selectable_value(
                            &mut self.selected_window_id,
                            Some(w.window_id.clone()),
                            label,
                        );
                    }
                });
            if ui
                .add_enabled(control_enabled, egui::Button::new("抓取画面"))
                .clicked()
            {
                self.trigger_observe(false, ctx);
            }
            if ui
                .add_enabled(control_enabled, egui::Button::new("抓取并 OCR"))
                .clicked()
            {
                self.trigger_observe(true, ctx);
            }
            if ui
                .add_enabled(control_enabled, egui::Button::new("读取 UIA 树"))
                .clicked()
            {
                self.trigger_uia_tree(ctx);
            }
        });
        if !control_enabled {
            ui.add_space(4.0);
            ui.label(
                RichText::new("提示：当前 host.toml 中 [control] enabled = false，请在“设置与关于”中开启并确保虚拟机 guest.toml 同步开启。")
                    .color(Color32::from_rgb(212, 136, 6)),
            );
        }
        ui.add_space(6.0);

        egui::ScrollArea::vertical().show(ui, |ui| {
            // 实时画面预览（点击即操控）
            if let Some(tex) = &self.preview_texture {
                let avail_w = ui.available_width().max(320.0);
                let (pw, ph) = self.preview_size;
                let scale = if pw > 0 {
                    (avail_w / pw as f32).min(420.0 / ph.max(1) as f32).min(1.0)
                } else {
                    1.0
                };
                let display_size = Vec2::new(pw as f32 * scale, ph as f32 * scale);
                let resp = ui.add(
                    egui::Image::new((tex.id(), display_size)).sense(egui::Sense::click()),
                );
                if resp.clicked() && control_enabled {
                    if let Some(pos) = resp.interact_pointer_pos() {
                        let rel = pos - resp.rect.min;
                        let vx = (rel.x / scale).round() as i32;
                        let vy = (rel.y / scale).round() as i32;
                        self.trigger_act(
                            vec![ControlStep::Click {
                                x: vx,
                                y: vy,
                                button: MouseButton::Left,
                                count: 1,
                            }],
                            ctx,
                        );
                    }
                }
                ui.label(
                    RichText::new(format!(
                        "画面尺寸：{}×{} | 帧 ID：{}（直接点击画面可在虚拟机对应像素左键单击）",
                        pw,
                        ph,
                        self.preview_frame_id.as_deref().unwrap_or("无")
                    ))
                    .small()
                    .weak(),
                );
            } else {
                egui::Frame::group(ui.style())
                    .inner_margin(Margin::same(24))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.label(RichText::new("点击“抓取画面”或“抓取并 OCR”查看虚拟机实时桌面。").weak());
                    });
            }

            if !self.preview_ocr_text.is_empty() {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("本地 OCR 识别结果（不可信数据）").strong());
                    if ui.button("复制文本").clicked() {
                        ui.ctx().copy_text(self.preview_ocr_text.clone());
                        self.set_toast("已复制 OCR 结果", false);
                    }
                });
                ui.add(
                    egui::TextEdit::multiline(&mut self.preview_ocr_text)
                        .desired_rows(5)
                        .desired_width(ui.available_width()),
                );
            }

            if control_enabled {
                ui.add_space(8.0);
                egui::CollapsingHeader::new("快捷操控：输入文本 / PowerShell / 剪贴板 / UIA")
                    .default_open(false)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label("输入文本：");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.quick_type_text)
                                    .desired_width(260.0),
                            );
                            if ui.button("发送输入").clicked() && !self.quick_type_text.is_empty() {
                                let t = self.quick_type_text.clone();
                                self.trigger_act(vec![ControlStep::Type { text: t }], ctx);
                            }
                            if ui.button("发送 Enter").clicked() {
                                self.trigger_act(
                                    vec![ControlStep::Key {
                                        key: "enter".to_string(),
                                    }],
                                    ctx,
                                );
                            }
                        });
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label("PowerShell：");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.shell_cmd)
                                    .desired_width(300.0)
                                    .hint_text("在虚拟机内执行命令…"),
                            );
                            if ui.button("执行").clicked() {
                                self.trigger_shell(ctx);
                            }
                        });
                        if !self.shell_output.is_empty() {
                            ui.add(
                                egui::TextEdit::multiline(&mut self.shell_output)
                                    .desired_rows(4)
                                    .desired_width(ui.available_width()),
                            );
                        }
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label("虚拟机剪贴板：");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.clipboard_text)
                                    .desired_width(240.0),
                            );
                            if ui.button("读取").clicked() {
                                self.trigger_clipboard_get(ctx);
                            }
                            if ui.button("写入").clicked() {
                                self.trigger_clipboard_set(ctx);
                            }
                        });
                        if !self.uia_output.is_empty() {
                            ui.add_space(4.0);
                            ui.label("UIA 紧凑控件树：");
                            ui.add(
                                egui::TextEdit::multiline(&mut self.uia_output)
                                    .desired_rows(6)
                                    .desired_width(ui.available_width()),
                            );
                        }
                    });
            }
        });
    }

    fn render_settings(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.heading("设置与关于");
        ui.add_space(8.0);

        egui::ScrollArea::vertical().show(ui, |ui| {
            // 1. 桌面端与系统托盘设置
            egui::Frame::group(ui.style())
                .inner_margin(Margin::same(14))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(RichText::new("桌面端、托盘与开机自启动").strong().size(15.0));
                    ui.add_space(6.0);
                    let mut gui_changed = false;
                    ui.horizontal(|ui| {
                        ui.label("界面主题：");
                        if ui
                            .selectable_label(self.settings.theme == "light", "浅色")
                            .clicked()
                        {
                            self.settings.theme = "light".to_string();
                            apply_theme(ctx, "light");
                            gui_changed = true;
                        }
                        if ui
                            .selectable_label(self.settings.theme == "dark", "深色")
                            .clicked()
                        {
                            self.settings.theme = "dark".to_string();
                            apply_theme(ctx, "dark");
                            gui_changed = true;
                        }
                    });
                    if ui
                        .checkbox(&mut self.settings.close_to_tray, "关闭主窗口时隐藏到系统托盘")
                        .changed()
                    {
                        gui_changed = true;
                    }
                    if ui
                        .checkbox(
                            &mut self.settings.start_minimized,
                            "开机自启动时默认隐藏到托盘（传入 --hide）",
                        )
                        .changed()
                    {
                        gui_changed = true;
                        if self.autostart_enabled {
                            let _ = startup::set_enabled(true, self.settings.start_minimized);
                        }
                    }
                    let mut auto = self.autostart_enabled;
                    if ui
                        .checkbox(
                            &mut auto,
                            "开机自启动（在 Windows 启动文件夹添加/移除 虚拟机摆渡车.lnk，不写注册表）",
                        )
                        .changed()
                    {
                        match startup::set_enabled(auto, self.settings.start_minimized) {
                            Ok(()) => {
                                self.autostart_enabled = startup::is_enabled();
                                self.set_toast(
                                    if self.autostart_enabled {
                                        "已开启开机自启动（已写入启动文件夹快捷方式）"
                                    } else {
                                        "已关闭开机自启动（已移除启动文件夹快捷方式）"
                                    },
                                    false,
                                );
                            }
                            Err(e) => self.set_toast(e, true),
                        }
                    }
                    ui.horizontal(|ui| {
                        ui.label("下载列表自动刷新间隔（秒，0 为关闭）：");
                        if ui
                            .add(egui::DragValue::new(&mut self.settings.auto_refresh_secs).range(0..=300))
                            .changed()
                        {
                            gui_changed = true;
                        }
                    });
                    ui.horizontal(|ui| {
                        let port = self
                            .shared
                            .mcp_port
                            .lock()
                            .ok()
                            .and_then(|g| *g)
                            .unwrap_or(self.settings.mcp_port);
                        ui.label(format!("本机 Streamable HTTP MCP：http://127.0.0.1:{port}/mcp"));
                        if ui.button("复制 MCP 接入配置").clicked() {
                            let snippet = format!(
                                "{{\n  \"mcpServers\": {{\n    \"vmferry-gui\": {{\n      \"url\": \"http://127.0.0.1:{port}/mcp\"\n    }}\n  }}\n}}"
                            );
                            ui.ctx().copy_text(snippet);
                            self.set_toast("已复制本机 MCP 配置 JSON", false);
                        }
                    });
                    if gui_changed {
                        match save_settings_atomic(&self.shared.settings_path, &self.settings) {
                            Ok(()) => {
                                if let Ok(mut g) = self.shared.settings.lock() {
                                    *g = self.settings.clone();
                                }
                                self.set_toast("桌面端设置已保存", false);
                            }
                            Err(e) => self.set_toast(e, true),
                        }
                    }
                });

            ui.add_space(10.0);
            // 2. host.toml 宿主机与 OCR 设置
            if let Some(mut draft) = self.config_draft.clone() {
                let mut save_clicked = false;
                egui::Frame::group(ui.style())
                    .inner_margin(Margin::same(14))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.label(RichText::new("宿主机与 OCR 配置（host.toml）").strong().size(15.0));
                        ui.add_space(6.0);
                        egui::Grid::new("host_cfg_grid")
                            .num_columns(2)
                            .spacing([14.0, 6.0])
                            .show(ui, |ui| {
                                ui.label("虚拟机地址");
                                ui.add(egui::TextEdit::singleline(&mut draft.guest_addr).desired_width(300.0));
                                ui.end_row();
                                ui.label("宿主机收件箱");
                                ui.add(egui::TextEdit::singleline(&mut draft.inbox_dir).desired_width(300.0));
                                ui.end_row();
                                ui.label("本地 OCR 开关");
                                ui.checkbox(&mut draft.ocr.enabled, "启用本地 OCR");
                                ui.end_row();
                                ui.label("OCR 程序路径");
                                ui.horizontal(|ui| {
                                    ui.add(egui::TextEdit::singleline(&mut draft.ocr.program).desired_width(240.0));
                                    if ui.button("浏览…").clicked() {
                                        if let Some(p) = rfd::FileDialog::new()
                                            .add_filter("可执行文件", &["exe"])
                                            .pick_file()
                                        {
                                            draft.ocr.program = p.to_string_lossy().into_owned();
                                        }
                                    }
                                });
                                ui.end_row();
                                ui.label("OCR 语言模型");
                                ui.add(egui::TextEdit::singleline(&mut draft.ocr.language).desired_width(140.0));
                                ui.end_row();
                                ui.label("OCR Token 优化");
                                ui.vertical(|ui| {
                                    ui.checkbox(&mut draft.ocr.omit_image, "执行 OCR 时默认省略 PNG（零图 Token）");
                                    ui.checkbox(&mut draft.ocr.auto_on_observe, "observe / capture 自动执行本地 OCR");
                                    ui.horizontal(|ui| {
                                        ui.label("输出格式：");
                                        ui.selectable_value(&mut draft.ocr.output_format, "text".to_string(), "纯文本 (text)");
                                        ui.selectable_value(&mut draft.ocr.output_format, "boxes".to_string(), "带点击坐标 (boxes)");
                                    });
                                });
                                ui.end_row();
                                ui.label("虚拟机桌面控制");
                                ui.checkbox(&mut draft.control.enabled, "允许桌面观察、鼠键、UIA、Shell 与剪贴板");
                                ui.end_row();
                            });
                        ui.add_space(8.0);
                        if ui.button("保存 host.toml 配置").clicked() {
                            save_clicked = true;
                        }
                    });
                self.config_draft = Some(draft.clone());
                if save_clicked {
                    let res = match self.shared.session.lock() {
                        Ok(mut g) => match g.as_mut() {
                            Some(sess) => sess.save_full_config(draft).map_err(|e| e.display_zh()),
                            None => Err("会话未加载".to_string()),
                        },
                        Err(_) => Err("会话锁异常".to_string()),
                    };
                    match res {
                        Ok(()) => self.set_toast("已保存并应用 host.toml 配置", false),
                        Err(e) => self.set_toast(format!("保存配置失败：{e}"), true),
                    }
                }
            }

            ui.add_space(10.0);
            // 3. 关于
            egui::Frame::group(ui.style())
                .inner_margin(Margin::same(14))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(RichText::new(format!("关于 {APP_NAME_ZH}")).strong().size(15.0));
                    ui.label(format!("版本：{VERSION}（Rust + egui / eframe + OpenGL glow）"));
                    ui.label("面向 Windows 宿主机与虚拟机之间的单向安全摆渡、下载完工监控、本地强制 OCR 识别与桌面控制。");
                });
        });
    }

    fn render_modals(&mut self, ctx: &egui::Context) {
        // 删除确认弹窗
        if let Some(target_id) = self.pending_delete_id.clone() {
            egui::Window::new("确认删除虚拟机原文件")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.label(format!("确定通知虚拟机删除已完工的原文件 {target_id} 吗？"));
                    ui.label(RichText::new("此操作不可逆，但宿主机收件箱中的已拉取副本不受影响。").small().weak());
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.button("确认删除").clicked() {
                            self.pending_delete_id = None;
                            self.trigger_delete(target_id, ctx);
                        }
                        if ui.button("取消").clicked() {
                            self.pending_delete_id = None;
                        }
                    });
                });
        }

        // 新建配置向导弹窗
        if self.wizard.open {
            let mut open = self.wizard.open;
            let mut created_host_toml: Option<PathBuf> = None;
            egui::Window::new("新建密钥与配置向导")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    egui::Grid::new("wizard_grid")
                        .num_columns(2)
                        .spacing([12.0, 6.0])
                        .show(ui, |ui| {
                            ui.label("输出目录");
                            ui.add(egui::TextEdit::singleline(&mut self.wizard.out_dir).desired_width(280.0));
                            ui.end_row();
                            ui.label("虚拟机监听地址");
                            ui.add(egui::TextEdit::singleline(&mut self.wizard.guest_addr).desired_width(280.0));
                            ui.end_row();
                            ui.label("虚拟机下载目录");
                            ui.add(egui::TextEdit::singleline(&mut self.wizard.guest_download_dir).desired_width(280.0));
                            ui.end_row();
                            ui.label("宿主机 OCR 程序");
                            ui.add(egui::TextEdit::singleline(&mut self.wizard.ocr_program).desired_width(280.0));
                            ui.end_row();
                        });
                    if !self.wizard.feedback.is_empty() {
                        ui.add_space(6.0);
                        ui.label(RichText::new(&self.wizard.feedback).color(Color32::from_rgb(209, 67, 67)));
                    }
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.button("生成并加载配置").clicked() {
                            let out_dir = Path::new(self.wizard.out_dir.trim());
                            let ocr_opt = if self.wizard.ocr_program.trim().is_empty() {
                                None
                            } else {
                                Some(self.wizard.ocr_program.trim())
                            };
                            match create_instance(
                                out_dir,
                                self.wizard.guest_addr.trim(),
                                self.wizard.guest_download_dir.trim(),
                                ocr_opt,
                            ) {
                                Ok(summary) => {
                                    created_host_toml = Some(summary.host_config);
                                }
                                Err(e) => {
                                    self.wizard.feedback = e.display_zh();
                                }
                            }
                        }
                    });
                });
            self.wizard.open = open;
            if let Some(host_toml) = created_host_toml {
                self.wizard.open = false;
                self.load_config_file(host_toml, ctx);
            }
        }
    }
}

impl eframe::App for VmFerryApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.shared.main_hwnd.load(Ordering::SeqCst) == 0 {
            if let Some(hwnd) = find_own_main_hwnd() {
                self.shared.main_hwnd.store(hwnd, Ordering::SeqCst);
            }
        }
        self.drain_commands(ctx);
        self.drain_worker(ctx);

        // 拦截关闭按钮：若启用关闭到托盘且非明确退出，隐藏窗口到托盘。
        if ctx.input(|i| i.viewport().close_requested()) {
            let exiting = self.shared.exit_requested.load(Ordering::SeqCst);
            if !exiting && self.settings.close_to_tray && self.shared.is_tray_registered() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                self.shared.window_visible.store(false, Ordering::SeqCst);
            }
        }

        // 下载页自动刷新
        if self.tab == GuiTab::Downloads
            && self.settings.auto_refresh_secs > 0
            && self.config_draft.is_some()
            && self.busy_label.is_none()
            && self.last_auto_refresh.elapsed()
                >= Duration::from_secs(u64::from(self.settings.auto_refresh_secs))
        {
            self.last_auto_refresh = Instant::now();
            self.trigger_refresh_downloads(ctx);
        }

        self.render_sidebar(ctx);

        egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(&ctx.style()).inner_margin(Margin::same(16)))
            .show(ctx, |ui| {
                // 顶部状态/提示条
                if let Some(busy) = &self.busy_label {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(RichText::new(busy).small());
                    });
                    ui.add_space(4.0);
                } else if let Some(toast) = &self.toast {
                    if toast.created.elapsed() < Duration::from_secs(6) {
                        let fill = if toast.is_error {
                            Color32::from_rgb(253, 236, 234)
                        } else {
                            Color32::from_rgb(232, 246, 243)
                        };
                        let stroke_color = if toast.is_error {
                            Color32::from_rgb(209, 67, 67)
                        } else {
                            Color32::from_rgb(13, 115, 119)
                        };
                        egui::Frame::new()
                            .fill(fill)
                            .stroke(Stroke::new(1.0, stroke_color))
                            .corner_radius(6.0)
                            .inner_margin(Margin::symmetric(10, 6))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.label(RichText::new(&toast.text).color(Color32::from_rgb(25, 30, 35)));
                            });
                        ui.add_space(6.0);
                    }
                }

                match self.tab {
                    GuiTab::Overview => self.render_overview(ui, ctx),
                    GuiTab::Downloads => self.render_downloads(ui, ctx),
                    GuiTab::Inbox => self.render_inbox(ui),
                    GuiTab::VmPreview => self.render_vm_preview(ui, ctx),
                    GuiTab::Settings => self.render_settings(ui, ctx),
                }
            });

        self.render_modals(ctx);
        ctx.request_repaint_after(Duration::from_millis(500));
    }
}

fn find_own_main_hwnd() -> Option<usize> {
    use windows_sys::Win32::Foundation::{BOOL, HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
    };

    struct Ctx {
        pid: u32,
        found: usize,
    }
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam as *mut Ctx);
        if IsWindowVisible(hwnd) == 0 {
            return 1;
        }
        let mut p: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut p);
        if p != ctx.pid {
            return 1;
        }
        let mut buf = [0u16; 128];
        let len = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if len > 0 {
            let title = String::from_utf16_lossy(&buf[..len as usize]);
            if title == APP_NAME_ZH {
                ctx.found = hwnd as usize;
                return 0;
            }
        }
        1
    }
    let mut ctx = Ctx {
        pid: std::process::id(),
        found: 0,
    };
    unsafe {
        EnumWindows(Some(cb), &mut ctx as *mut Ctx as LPARAM);
    }
    if ctx.found != 0 {
        Some(ctx.found)
    } else {
        None
    }
}

pub fn run_app(opts: LaunchOptions) -> Result<(), String> {
    let settings_path = opts.settings_path.unwrap_or_else(default_settings_path);
    let mut settings = load_settings(&settings_path).unwrap_or_default();
    if let Some(port) = opts.mcp_port {
        settings.mcp_port = port;
    }

    let config_path = discover_default_config(opts.config_path, &settings.host_config_path);
    let session = if let Some(ref p) = config_path {
        settings.host_config_path = p.to_string_lossy().into_owned();
        HostSession::load(p).ok()
    } else {
        None
    };

    let (cmd_tx, cmd_rx) = mpsc::channel();
    let initial_visible = !opts.start_hidden;
    let shared = SharedGuiState::new(
        settings_path,
        settings.clone(),
        session,
        cmd_tx,
        initial_visible,
        None,
    );

    let tray_handle = if opts.no_tray {
        None
    } else {
        tray::start_tray(Arc::clone(&shared))
    };

    let mcp_handle = if opts.no_mcp || !settings.mcp_enabled {
        None
    } else {
        match mcp_http::start_mcp_http(Arc::clone(&shared), settings.mcp_port) {
            Ok(h) => Some(h),
            Err(e) => {
                eprintln!("[vmferry-gui] {e}");
                None
            }
        }
    };

    let mut viewport = egui::ViewportBuilder::default()
        .with_title(APP_NAME_ZH)
        .with_inner_size([1020.0, 680.0])
        .with_min_inner_size([820.0, 540.0])
        .with_visible(initial_visible);
    if let Some(icon) = load_window_icon() {
        viewport = viewport.with_icon(Arc::new(icon));
    }

    let native_options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        APP_NAME_ZH,
        native_options,
        Box::new(move |cc| Ok(Box::new(VmFerryApp::new(cc, shared, cmd_rx, tray_handle, mcp_handle)))),
    )
    .map_err(|e| format!("启动桌面界面失败：{e}"))
}
