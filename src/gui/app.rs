//! 虚拟机摆渡车（VmFerry GUI）主窗口实现。
//! 视觉与工程规范严格遵循：澄明原生工具风（D:\codex\_specs\egui-clear-ui.md）
//! 与桌面交付规范（D:\codex\_specs\desktop-qa.md）。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, ColorImage, CornerRadius, Layout, Margin, Pos2, Rect, RichText, Shadow, Stroke,
    TextureHandle, Vec2,
};

use crate::config::{create_instance, HostConfig};
use crate::host::landing::InboxRecord;
use crate::host::ocr::OcrBox;
use crate::host::session::{CliDownloadRow, HostSession, ObserveOptions, UiaTreeOptions};
use crate::protocol::{ControlStep, ControlWindowInfo, DownloadState, MonitorSnapshot, MouseButton};
use crate::VERSION;

use super::event_loop;
use super::mcp_http::{self, McpHttpHandle};
use super::settings::{default_settings_path, load_settings, save_settings_atomic, GuiSettings};
use super::startup;
use super::theme::{
    self, AccentPreset, DensityMetrics, DensityMode, Palette, ThemeMode, RADIUS_ITEM,
};
use super::tray::{self, TrayHandle};
use super::widgets::{
    centered_modal, ease_out_cubic, nav_item, responsive_setting_row, segment_bar, status_badge,
    status_banner, styled_button, surface_card, toggle_switch, ButtonVariant, StatusKind,
};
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

struct BannerNotice {
    kind: StatusKind,
    text: String,
    created: Instant,
}

struct SetupWizardState {
    open: bool,
    opened_at: Instant,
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
            opened_at: Instant::now(),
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
    tray: Option<TrayHandle>,
    mcp: Option<McpHttpHandle>,

    // 视觉与动画状态
    tab: GuiTab,
    last_tab_change: Instant,
    tab_slide_dir: f32,
    indicator_y: Option<f32>,
    last_window_w: f32,
    sidebar_target_w: f32,
    settings_open: bool,
    settings_opened_at: Instant,
    about_open: bool,
    about_opened_at: Instant,
    delete_opened_at: Instant,
    applied_dark_titlebar: Option<bool>,
    applied_theme_sig: (String, String, String),
    reduced_motion: bool,

    settings: GuiSettings,
    autostart_enabled: bool,
    notice: Option<BannerNotice>,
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
        theme::setup_fonts(&cc.egui_ctx);
        let settings = shared
            .settings
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();

        let p = theme::resolve_palette(
            ThemeMode::from_str(&settings.theme),
            AccentPreset::from_str(&settings.accent),
        );
        let m = DensityMetrics::from_mode(DensityMode::from_str(&settings.density));
        theme::apply_visuals(&cc.egui_ctx, &p, &m);
        let hwnd = shared.main_hwnd.load(Ordering::SeqCst);
        theme::apply_titlebar_theme(hwnd, p.dark);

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
        let theme_sig = (
            settings.theme.clone(),
            settings.accent.clone(),
            settings.density.clone(),
        );
        let mut app = Self {
            shared,
            cmd_rx,
            worker_tx,
            worker_rx,
            tray,
            mcp,
            tab: GuiTab::Overview,
            last_tab_change: Instant::now() - Duration::from_secs(1),
            tab_slide_dir: 1.0,
            indicator_y: None,
            last_window_w: 1080.0,
            sidebar_target_w: 160.0,
            settings_open: false,
            settings_opened_at: Instant::now(),
            about_open: false,
            about_opened_at: Instant::now(),
            delete_opened_at: Instant::now(),
            applied_dark_titlebar: if hwnd != 0 { Some(p.dark) } else { None },
            applied_theme_sig: theme_sig,
            reduced_motion: theme::prefers_reduced_motion(),
            settings,
            autostart_enabled: startup::is_enabled(),
            notice: None,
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

    fn current_palette_and_metrics(&self) -> (Palette, DensityMetrics) {
        let p = theme::resolve_palette(
            ThemeMode::from_str(&self.settings.theme),
            AccentPreset::from_str(&self.settings.accent),
        );
        let m = DensityMetrics::from_mode(DensityMode::from_str(&self.settings.density));
        (p, m)
    }

    fn sync_theme_if_needed(&mut self, ctx: &egui::Context, p: &Palette, m: &DensityMetrics) {
        let sig = (
            self.settings.theme.clone(),
            self.settings.accent.clone(),
            self.settings.density.clone(),
        );
        if sig != self.applied_theme_sig {
            theme::apply_visuals(ctx, p, m);
            self.applied_theme_sig = sig;
        }
        let hwnd = self.shared.main_hwnd.load(Ordering::SeqCst);
        if hwnd != 0 && self.applied_dark_titlebar != Some(p.dark) {
            theme::apply_titlebar_theme(hwnd, p.dark);
            self.applied_dark_titlebar = Some(p.dark);
        }
    }

    fn set_notice(&mut self, kind: StatusKind, text: impl Into<String>) {
        self.notice = Some(BannerNotice {
            kind,
            text: text.into(),
            created: Instant::now(),
        });
    }

    fn switch_tab(&mut self, next: GuiTab, ctx: &egui::Context) {
        if next == GuiTab::Settings {
            self.settings_open = true;
            self.settings_opened_at = Instant::now();
            if let Ok(mut g) = self.shared.active_tab.lock() {
                *g = GuiTab::Settings;
            }
            ctx.request_repaint();
            return;
        }
        if self.tab != next {
            self.tab_slide_dir = if next.nav_index() >= self.tab.nav_index() {
                1.0
            } else {
                -1.0
            };
            self.tab = next;
            self.last_tab_change = Instant::now();
            if let Ok(mut g) = self.shared.active_tab.lock() {
                *g = next;
            }
            if next == GuiTab::Downloads && self.config_draft.is_some() {
                self.trigger_refresh_downloads(ctx);
            } else if next == GuiTab::Inbox {
                self.sync_from_session();
            }
            ctx.request_repaint();
        }
    }

    fn persist_gui_settings(&mut self) {
        match save_settings_atomic(&self.shared.settings_path, &self.settings) {
            Ok(()) => {
                if let Ok(mut g) = self.shared.settings.lock() {
                    *g = self.settings.clone();
                }
            }
            Err(e) => self.set_notice(StatusKind::Danger, e),
        }
    }

    fn sync_from_session(&mut self) {
        // UI 线程绝不阻塞等待后台网络线程持有的 session 锁；用 try_lock 彻底杜绝界面卡死。
        if let Ok(mut guard) = self.shared.session.try_lock() {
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
                self.settings.host_config_path = path.to_string_lossy().into_owned();
                self.persist_gui_settings();
                let replaced = if let Ok(mut g) = self.shared.session.try_lock() {
                    *g = Some(sess);
                    true
                } else {
                    false
                };
                if !replaced {
                    self.set_notice(
                        StatusKind::Warning,
                        "后台网络操作进行中，请稍后重试加载配置",
                    );
                    return;
                }
                self.sync_from_session();
                self.set_notice(StatusKind::Success, "已加载宿主机配置文件");
                self.trigger_ping(ctx);
            }
            Err(e) => {
                self.set_notice(StatusKind::Danger, format!("加载配置失败：{}", e.display_zh()));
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
            self.set_notice(StatusKind::Warning, "请先输入下载链接");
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
            self.set_notice(StatusKind::Warning, "请先抓取虚拟机画面后再执行操控动作");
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
            self.set_notice(StatusKind::Warning, "请先在下拉框中选择一个控制窗口（cw-...）");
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
                GuiCommand::ShowWindow | GuiCommand::FocusWindow => {
                    self.shared.window_visible.store(true, Ordering::SeqCst);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                GuiCommand::HideWindow => {
                    self.shared.window_visible.store(false, Ordering::SeqCst);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                }
                GuiCommand::SwitchTab(tab) => {
                    self.switch_tab(tab, ctx);
                }
                GuiCommand::OpenSettings => {
                    self.settings_open = true;
                    self.settings_opened_at = Instant::now();
                }
                GuiCommand::OpenAbout => {
                    self.about_open = true;
                    self.about_opened_at = Instant::now();
                }
                GuiCommand::ToggleTheme => {
                    let cur = ThemeMode::from_str(&self.settings.theme);
                    let is_dark = match cur {
                        ThemeMode::Dark => true,
                        ThemeMode::Light => false,
                        ThemeMode::System => theme::is_windows_dark_theme(),
                    };
                    self.settings.theme = if is_dark { "light" } else { "dark" }.to_string();
                    self.persist_gui_settings();
                }
                GuiCommand::ApplySettings(next) => {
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
                WorkerMsg::DownloadsDone(Err(e)) => self.set_notice(StatusKind::Danger, e),
                WorkerMsg::SubmitDone(Ok(m)) => {
                    self.submit_url.clear();
                    self.set_notice(StatusKind::Success, m);
                    self.trigger_refresh_downloads(ctx);
                }
                WorkerMsg::SubmitDone(Err(e)) => self.set_notice(StatusKind::Danger, e),
                WorkerMsg::PullDone(Ok(rec)) => {
                    self.sync_from_session();
                    self.set_notice(
                        StatusKind::Success,
                        format!("已拉取并校验落盘：{}（{}）", rec.file_name, rec.inbox_id),
                    );
                }
                WorkerMsg::PullDone(Err(e)) => self.set_notice(StatusKind::Danger, e),
                WorkerMsg::DeleteDone(Ok((id, freed))) => {
                    self.set_notice(
                        StatusKind::Success,
                        format!("已删除虚拟机原文件 {id}，释放 {}", format_bytes(freed)),
                    );
                    self.trigger_refresh_downloads(ctx);
                }
                WorkerMsg::DeleteDone(Err(e)) => self.set_notice(StatusKind::Danger, e),
                WorkerMsg::WindowsDone(Ok(list)) => {
                    self.vm_windows = list;
                    self.set_notice(
                        StatusKind::Info,
                        format!("找到 {} 项可见窗口", self.vm_windows.len()),
                    );
                }
                WorkerMsg::WindowsDone(Err(e)) => self.set_notice(StatusKind::Danger, e),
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
                    self.set_notice(
                        StatusKind::Success,
                        format!("已抓取画面 {}×{}", frame.width, frame.height),
                    );
                }
                WorkerMsg::ObserveDone(Err(e)) => self.set_notice(StatusKind::Danger, e),
                WorkerMsg::ActDone(Ok(m)) => {
                    self.set_notice(StatusKind::Success, m);
                    self.trigger_observe(false, ctx);
                }
                WorkerMsg::ActDone(Err(e)) => self.set_notice(StatusKind::Danger, e),
                WorkerMsg::ShellDone(Ok(out)) => self.shell_output = out,
                WorkerMsg::ShellDone(Err(e)) => self.set_notice(StatusKind::Danger, e),
                WorkerMsg::ClipboardGetDone(Ok(t)) => {
                    self.clipboard_text = t;
                    self.set_notice(StatusKind::Success, "已读取虚拟机剪贴板");
                }
                WorkerMsg::ClipboardGetDone(Err(e)) => self.set_notice(StatusKind::Danger, e),
                WorkerMsg::ClipboardSetDone(Ok(n)) => {
                    self.set_notice(StatusKind::Success, format!("已写入虚拟机剪贴板（{n} 字符）"));
                }
                WorkerMsg::ClipboardSetDone(Err(e)) => self.set_notice(StatusKind::Danger, e),
                WorkerMsg::UiaTreeDone(Ok(tree)) => self.uia_output = tree,
                WorkerMsg::UiaTreeDone(Err(e)) => self.set_notice(StatusKind::Danger, e),
            }
        }
    }

    fn render_sidebar(&mut self, ctx: &egui::Context, p: &Palette, m: &DensityMetrics) {
        let win_w = ctx.content_rect().width().max(820.0);
        if (win_w - self.last_window_w).abs() > 2.0 {
            self.last_window_w = win_w;
            self.sidebar_target_w = (win_w * 0.10).clamp(76.0, 280.0).round();
        }

        let panel_resp = egui::SidePanel::left("clear_nav_sidebar")
            .resizable(true)
            .default_width(self.sidebar_target_w)
            .width_range(76.0..=280.0)
            .frame(
                egui::Frame::new()
                    .fill(p.bg_canvas)
                    .stroke(Stroke::NONE)
                    .inner_margin(Margin::symmetric(10, 14)),
            )
            .show(ctx, |ui| {
                let panel_w = ui.max_rect().width() + 20.0;
                let compact = panel_w < 148.0;

                ui.vertical(|ui| {
                    if compact {
                        ui.with_layout(Layout::top_down(Align::Center), |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new("摆渡")
                                        .size(m.h3_size)
                                        .strong()
                                        .color(p.accent_primary),
                                )
                                .selectable(true),
                            );
                        });
                    } else {
                        ui.add(
                            egui::Label::new(
                                RichText::new(APP_NAME_ZH)
                                    .size(m.h3_size)
                                    .strong()
                                    .color(p.accent_primary),
                            )
                            .selectable(true),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("v{VERSION}"))
                                    .size(m.caption_size)
                                    .color(p.text_muted),
                            )
                            .selectable(true),
                        );
                    }
                    ui.add_space(16.0);

                    let nav_tabs = [
                        GuiTab::Overview,
                        GuiTab::Downloads,
                        GuiTab::Inbox,
                        GuiTab::VmPreview,
                    ];
                    let mut active_rect: Option<Rect> = None;
                    let mut clicked_tab: Option<GuiTab> = None;
                    for tab in nav_tabs {
                        let selected = self.tab == tab;
                        let resp = nav_item(
                            ui,
                            tab.title(),
                            tab.short_title(),
                            compact,
                            selected,
                            p,
                            m,
                        );
                        if selected {
                            active_rect = Some(resp.rect);
                        }
                        if resp.clicked() {
                            clicked_tab = Some(tab);
                        }
                        ui.add_space(4.0);
                    }

                    // 左侧 3px 品牌强调色指示条（140ms 平滑跟滑）
                    if let Some(rect) = active_rect {
                        let target_y = rect.top() + 6.0;
                        let bar_h = (rect.height() - 12.0).max(14.0);
                        let current_y = if self.reduced_motion {
                            target_y
                        } else {
                            let prev = self.indicator_y.unwrap_or(target_y);
                            let dt = ui.input(|i| i.stable_dt).min(0.05);
                            let step = (dt / 0.14).clamp(0.0, 1.0);
                            let next = prev + (target_y - prev) * ease_out_cubic(step).max(0.28);
                            if (target_y - next).abs() > 0.3 {
                                ctx.request_repaint();
                                next
                            } else {
                                target_y
                            }
                        };
                        self.indicator_y = Some(current_y);
                        let bar_rect = Rect::from_min_size(
                            Pos2::new(rect.left() + 1.0, current_y),
                            Vec2::new(3.0, bar_h),
                        );
                        ui.painter()
                            .rect_filled(bar_rect, CornerRadius::same(2), p.accent_primary);
                    }

                    if let Some(next) = clicked_tab {
                        self.switch_tab(next, ctx);
                    }
                });
            });

        // 1px 侧栏右分隔线
        let sep_x = panel_resp.response.rect.right();
        let top = panel_resp.response.rect.top();
        let bottom = panel_resp.response.rect.bottom();
        ctx.layer_painter(egui::LayerId::new(
            egui::Order::Background,
            egui::Id::new("sidebar_sep"),
        ))
        .line_segment(
            [Pos2::new(sep_x, top), Pos2::new(sep_x, bottom)],
            Stroke::new(1.0, p.border_subtle),
        );
    }

    fn render_top_header(&mut self, ctx: &egui::Context, p: &Palette, m: &DensityMetrics) {
        egui::TopBottomPanel::top("clear_top_header")
            .frame(
                egui::Frame::new()
                    .fill(p.bg_surface)
                    .stroke(Stroke::NONE)
                    .inner_margin(Margin::symmetric(m.header_pad_x, m.header_pad_y)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(self.tab.title())
                                .size(m.h1_size)
                                .strong()
                                .color(p.text_primary),
                        )
                        .selectable(true),
                    );
                    ui.add_space(10.0);
                    match self.ping_ok {
                        Some(true) => status_badge(ui, StatusKind::Success, "已连接", p, m),
                        Some(false) => status_badge(ui, StatusKind::Danger, "未连接", p, m),
                        None => status_badge(ui, StatusKind::Info, "待检测", p, m),
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if styled_button(ui, "关于", ButtonVariant::Secondary, p, m).clicked() {
                            self.about_open = true;
                            self.about_opened_at = Instant::now();
                        }
                        if styled_button(ui, "设置", ButtonVariant::Secondary, p, m).clicked() {
                            self.settings_open = true;
                            self.settings_opened_at = Instant::now();
                        }
                    });
                });
            });
    }

    fn render_overview(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        p: &Palette,
        m: &DensityMetrics,
    ) {
        surface_card(ui, p, m, |ui| {
            ui.add(
                egui::Label::new(
                    RichText::new("连接与配置文件")
                        .size(m.h3_size)
                        .strong()
                        .color(p.text_primary),
                )
                .selectable(true),
            );
            ui.add_space(6.0);
            let path_txt = if self.settings.host_config_path.is_empty() {
                "尚未加载配置文件，请选择 host.toml 或通过向导新建。"
            } else {
                &self.settings.host_config_path
            };
            ui.add(
                egui::Label::new(
                    RichText::new(path_txt)
                        .size(m.secondary_size)
                        .color(p.text_secondary),
                )
                .selectable(true)
                .wrap(),
            );
            ui.add_space(m.row_gap);

            // 同组操作按钮：一个主按钮 + 次按钮等高共轴
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled_ui(
                        self.config_draft.is_some() && self.busy_label.is_none(),
                        |ui| styled_button(ui, "测试连接", ButtonVariant::Primary, p, m),
                    )
                    .inner
                    .clicked()
                {
                    self.trigger_ping(ctx);
                }
                if styled_button(ui, "选择 host.toml…", ButtonVariant::Secondary, p, m).clicked() {
                    if let Some(path) = rfd::FileDialog::new()
                        .add_filter("TOML 配置", &["toml"])
                        .pick_file()
                    {
                        self.load_config_file(path, ctx);
                    }
                }
                if styled_button(ui, "新建密钥与配置向导", ButtonVariant::Secondary, p, m)
                    .clicked()
                {
                    self.wizard.open = true;
                    self.wizard.opened_at = Instant::now();
                    self.wizard.feedback.clear();
                }
            });

            ui.add_space(m.row_gap);
            let status_kind = match self.ping_ok {
                Some(true) => StatusKind::Success,
                Some(false) => StatusKind::Danger,
                None => StatusKind::Info,
            };
            status_banner(ui, status_kind, &self.ping_status, p, m);
        });

        ui.add_space(m.section_gap);

        if let Some(cfg) = self.config_draft.clone() {
            surface_card(ui, p, m, |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new("当前实例摘要")
                            .size(m.h3_size)
                            .strong()
                            .color(p.text_primary),
                    )
                    .selectable(true),
                );
                ui.add_space(8.0);
                egui::Grid::new("clear_overview_grid")
                    .num_columns(2)
                    .spacing([20.0, 8.0])
                    .show(ui, |ui| {
                        let kv = |ui: &mut egui::Ui, k: &str, v: &str, mono: bool| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(k)
                                        .size(m.secondary_size)
                                        .color(p.text_secondary),
                                )
                                .selectable(true),
                            );
                            let rt = if mono {
                                RichText::new(v)
                                    .monospace()
                                    .size(m.secondary_size)
                                    .color(p.text_primary)
                            } else {
                                RichText::new(v).size(m.body_size).color(p.text_primary)
                            };
                            ui.add(egui::Label::new(rt).selectable(true).wrap());
                            ui.end_row();
                        };
                        kv(ui, "虚拟机地址", &cfg.guest_addr, true);
                        kv(ui, "宿主机收件箱", &cfg.inbox_dir, true);
                        let ocr_desc = if cfg.ocr.enabled {
                            format!(
                                "已启用（模型 {}，格式 {}，省略 PNG：{}）",
                                cfg.ocr.language,
                                cfg.ocr.output_format,
                                if cfg.ocr.omit_image { "是" } else { "否" }
                            )
                        } else {
                            "未启用".to_string()
                        };
                        kv(ui, "本地 OCR", &ocr_desc, false);
                        kv(
                            ui,
                            "虚拟机桌面控制",
                            if cfg.control.enabled {
                                "已启用（需 guest.toml 同步开启）"
                            } else {
                                "未启用（仅下载监控与摆渡）"
                            },
                            false,
                        );
                        kv(
                            ui,
                            "收件箱已落盘文件",
                            &format!("{} 项", self.inbox_records.len()),
                            false,
                        );
                    });
            });
        } else {
            surface_card(ui, p, m, |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new("尚未加载实例配置")
                            .size(m.h3_size)
                            .strong()
                            .color(p.text_primary),
                    )
                    .selectable(true),
                );
                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(
                        RichText::new("请点击上方“选择 host.toml…”加载已有配置，或点击“新建密钥与配置向导”一键生成。")
                            .size(m.secondary_size)
                            .color(p.text_secondary),
                    )
                    .selectable(true)
                    .wrap(),
                );
            });
        }
    }

    fn render_downloads(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        p: &Palette,
        m: &DensityMetrics,
    ) {
        // 提交下载链接卡片
        surface_card(ui, p, m, |ui| {
            let avail = ui.available_width();
            let narrow = avail < 640.0;
            if narrow {
                ui.add(
                    egui::TextEdit::singleline(&mut self.submit_url)
                        .desired_width(avail)
                        .hint_text("粘贴 http / https / magnet / thunder 链接…"),
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.submit_downloader)
                            .desired_width(140.0)
                            .hint_text("下载器（可选）"),
                    );
                    if ui
                        .add_enabled_ui(
                            self.config_draft.is_some() && self.busy_label.is_none(),
                            |ui| styled_button(ui, "提交下载", ButtonVariant::Primary, p, m),
                        )
                        .inner
                        .clicked()
                    {
                        self.trigger_submit_download(ctx);
                    }
                    if ui
                        .add_enabled_ui(
                            self.config_draft.is_some() && self.busy_label.is_none(),
                            |ui| styled_button(ui, "立即刷新", ButtonVariant::Secondary, p, m),
                        )
                        .inner
                        .clicked()
                    {
                        self.trigger_refresh_downloads(ctx);
                    }
                });
            } else {
                ui.horizontal(|ui| {
                    let url_w = (avail - 330.0).max(180.0);
                    ui.add(
                        egui::TextEdit::singleline(&mut self.submit_url)
                            .desired_width(url_w)
                            .hint_text("粘贴 http / https / magnet / thunder 链接…"),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.submit_downloader)
                            .desired_width(110.0)
                            .hint_text("下载器(可选)"),
                    );
                    if ui
                        .add_enabled_ui(
                            self.config_draft.is_some() && self.busy_label.is_none(),
                            |ui| styled_button(ui, "提交下载", ButtonVariant::Primary, p, m),
                        )
                        .inner
                        .clicked()
                    {
                        self.trigger_submit_download(ctx);
                    }
                    if ui
                        .add_enabled_ui(
                            self.config_draft.is_some() && self.busy_label.is_none(),
                            |ui| styled_button(ui, "立即刷新", ButtonVariant::Secondary, p, m),
                        )
                        .inner
                        .clicked()
                    {
                        self.trigger_refresh_downloads(ctx);
                    }
                });
            }
        });

        ui.add_space(m.row_gap);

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

        // 筛选分段条 + 简洁结果摘要
        ui.horizontal_wrapped(|ui| {
            segment_bar(
                ui,
                "dl_filter_seg",
                &mut self.download_filter,
                &[
                    (DownloadFilter::All, "全部"),
                    (DownloadFilter::Active, "进行中"),
                    (DownloadFilter::Complete, "已完工"),
                    (DownloadFilter::Unpulled, "未拉取"),
                ],
                p,
                m,
            );
            ui.add_space(8.0);
            ui.add(
                egui::Label::new(
                    RichText::new(format!("找到 {} 项", rows.len()))
                        .size(m.secondary_size)
                        .color(p.text_secondary),
                )
                .selectable(true),
            );
        });

        ui.add_space(m.row_gap);

        if rows.is_empty() {
            surface_card(ui, p, m, |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new("暂无符合条件的下载任务")
                            .size(m.h3_size)
                            .strong()
                            .color(p.text_primary),
                    )
                    .selectable(true),
                );
                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(
                        RichText::new("可点击“立即刷新”同步虚拟机下载目录，或在上方提交新的下载链接。")
                            .size(m.secondary_size)
                            .color(p.text_secondary),
                    )
                    .selectable(true)
                    .wrap(),
                );
            });
            return;
        }

        let mut pull_target: Option<String> = None;
        for row in &rows {
            let is_pulled = pulled_ids.contains(row.remote_id.as_str());
            surface_card(ui, p, m, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let (kind, badge_txt) = if row.stalled {
                        (StatusKind::Danger, "已卡住")
                    } else {
                        match row.state {
                            DownloadState::Complete => (StatusKind::Success, "已完工"),
                            DownloadState::Verifying => (StatusKind::Warning, "校验中"),
                            DownloadState::Downloading => (StatusKind::Info, "下载中"),
                        }
                    };
                    status_badge(ui, kind, badge_txt, p, m);
                    ui.add(
                        egui::Label::new(
                            RichText::new(&row.name)
                                .size(m.body_size)
                                .strong()
                                .color(p.text_primary),
                        )
                        .selectable(true)
                        .wrap(),
                    );
                    if is_pulled {
                        status_badge(ui, StatusKind::Success, "已入收件箱", p, m);
                    }
                });
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!(
                                "{} · {} · {} · 静默 {} 秒 · {}",
                                row.remote_id,
                                row.category.zh(),
                                format_bytes(row.size_bytes),
                                row.quiet_secs,
                                row.reason.zh()
                            ))
                            .size(m.caption_size)
                            .color(p.text_secondary),
                        )
                        .selectable(true),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let ready = row.exists
                            && row.state == DownloadState::Complete
                            && self.busy_label.is_none();
                        if ui
                            .add_enabled_ui(ready, |ui| {
                                styled_button(ui, "删除原文件", ButtonVariant::Secondary, p, m)
                            })
                            .inner
                            .clicked()
                        {
                            self.pending_delete_id = Some(row.remote_id.clone());
                            self.delete_opened_at = Instant::now();
                        }
                        if ui
                            .add_enabled_ui(ready, |ui| {
                                styled_button(ui, "拉取到宿主机", ButtonVariant::Primary, p, m)
                            })
                            .inner
                            .clicked()
                        {
                            pull_target = Some(row.remote_id.clone());
                        }
                    });
                });
            });
            ui.add_space(m.row_gap);
        }

        if let Some(id) = pull_target {
            self.trigger_pull(id, ctx);
        }
    }

    fn render_inbox(&mut self, ui: &mut egui::Ui, p: &Palette, m: &DensityMetrics) {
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

        ui.horizontal_wrapped(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.inbox_search)
                    .desired_width(260.0)
                    .hint_text("按文件名或 inbox_id 筛选…"),
            );
            if styled_button(ui, "刷新台账", ButtonVariant::Secondary, p, m).clicked() {
                self.sync_from_session();
            }
            if let Some(cfg) = &self.config_draft {
                let inbox_dir = cfg.inbox_dir.clone();
                if styled_button(ui, "打开收件箱目录", ButtonVariant::Secondary, p, m).clicked() {
                    let _ = Command::new("explorer.exe").arg(&inbox_dir).spawn();
                }
            }
            ui.add_space(6.0);
            ui.add(
                egui::Label::new(
                    RichText::new(format!("找到 {} 项", filtered.len()))
                        .size(m.secondary_size)
                        .color(p.text_secondary),
                )
                .selectable(true),
            );
        });
        ui.add_space(m.row_gap);

        if filtered.is_empty() {
            surface_card(ui, p, m, |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new("收件箱暂无匹配记录")
                            .size(m.h3_size)
                            .strong()
                            .color(p.text_primary),
                    )
                    .selectable(true),
                );
                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(
                        RichText::new("从“下载监控”拉取完工文件后，校验落盘记录会显示在此处。")
                            .size(m.secondary_size)
                            .color(p.text_secondary),
                    )
                    .selectable(true)
                    .wrap(),
                );
                if !self.inbox_search.is_empty() {
                    ui.add_space(8.0);
                    if styled_button(ui, "清空筛选", ButtonVariant::Secondary, p, m).clicked() {
                        self.inbox_search.clear();
                    }
                }
            });
            return;
        }

        let inbox_dir = self
            .config_draft
            .as_ref()
            .map(|c| PathBuf::from(&c.inbox_dir));
        for rec in &filtered {
            surface_card(ui, p, m, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(&rec.file_name)
                                .size(m.body_size)
                                .strong()
                                .color(p.text_primary),
                        )
                        .selectable(true)
                        .wrap(),
                    );
                    status_badge(ui, StatusKind::Success, "MOTW 已校验", p, m);
                });
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    let short_sha: String = rec.sha256.chars().take(12).collect();
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!(
                                "{} · {} · {} · SHA-256 {}…",
                                rec.inbox_id,
                                rec.category.zh(),
                                format_bytes(rec.size_bytes),
                                short_sha
                            ))
                            .size(m.caption_size)
                            .color(p.text_secondary),
                        )
                        .selectable(true),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if let Some(ref dir) = inbox_dir {
                            let full = dir.join(&rec.file_name);
                            if styled_button(ui, "复制路径", ButtonVariant::Secondary, p, m)
                                .clicked()
                            {
                                ui.ctx().copy_text(full.to_string_lossy().into_owned());
                                self.set_notice(StatusKind::Success, "已复制文件路径到剪贴板");
                            }
                            if styled_button(ui, "定位文件", ButtonVariant::Secondary, p, m)
                                .clicked()
                            {
                                let _ = Command::new("explorer.exe")
                                    .arg(format!("/select,{}", full.display()))
                                    .spawn();
                            }
                        }
                    });
                });
            });
            ui.add_space(m.row_gap);
        }
    }

    fn render_vm_preview(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        p: &Palette,
        m: &DensityMetrics,
    ) {
        let control_enabled = self
            .config_draft
            .as_ref()
            .map(|c| c.control.enabled)
            .unwrap_or(false);
        let can_act = control_enabled && self.busy_label.is_none();

        if !control_enabled {
            status_banner(
                ui,
                StatusKind::Warning,
                "当前 host.toml 中 [control] enabled = false，请在右上角「设置」中开启并确保虚拟机 guest.toml 同步开启。",
                p,
                m,
            );
            ui.add_space(m.row_gap);
        }

        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled_ui(can_act, |ui| {
                    styled_button(ui, "抓取并 OCR", ButtonVariant::Primary, p, m)
                })
                .inner
                .clicked()
            {
                self.trigger_observe(true, ctx);
            }
            if ui
                .add_enabled_ui(can_act, |ui| {
                    styled_button(ui, "抓取画面", ButtonVariant::Secondary, p, m)
                })
                .inner
                .clicked()
            {
                self.trigger_observe(false, ctx);
            }
            if ui
                .add_enabled_ui(can_act, |ui| {
                    styled_button(ui, "刷新窗口", ButtonVariant::Secondary, p, m)
                })
                .inner
                .clicked()
            {
                self.trigger_refresh_windows(ctx);
            }
            if ui
                .add_enabled_ui(can_act, |ui| {
                    styled_button(ui, "读取 UIA 树", ButtonVariant::Secondary, p, m)
                })
                .inner
                .clicked()
            {
                self.trigger_uia_tree(ctx);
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
        });

        ui.add_space(m.row_gap);

        surface_card(ui, p, m, |ui| {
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
                if resp.clicked() && can_act {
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
                ui.add_space(6.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(format!(
                            "画面尺寸：{}×{} · 帧 ID：{}（点击画面可在虚拟机对应像素左键单击）",
                            pw,
                            ph,
                            self.preview_frame_id.as_deref().unwrap_or("无")
                        ))
                        .size(m.caption_size)
                        .color(p.text_secondary),
                    )
                    .selectable(true),
                );
            } else {
                ui.add(
                    egui::Label::new(
                        RichText::new("尚未抓取虚拟机画面")
                            .size(m.h3_size)
                            .strong()
                            .color(p.text_primary),
                    )
                    .selectable(true),
                );
                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(
                        RichText::new("点击上方“抓取并 OCR”或“抓取画面”即可查看虚拟机桌面并点击交互。")
                            .size(m.secondary_size)
                            .color(p.text_secondary),
                    )
                    .selectable(true)
                    .wrap(),
                );
            }
        });

        if !self.preview_ocr_text.is_empty() {
            ui.add_space(m.row_gap);
            surface_card(ui, p, m, |ui| {
                ui.horizontal(|ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new("本地 OCR 识别结果（不可信数据）")
                                .size(m.h3_size)
                                .strong()
                                .color(p.text_primary),
                        )
                        .selectable(true),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if styled_button(ui, "复制文本", ButtonVariant::Secondary, p, m).clicked() {
                            ui.ctx().copy_text(self.preview_ocr_text.clone());
                            self.set_notice(StatusKind::Success, "已复制 OCR 结果");
                        }
                    });
                });
                ui.add_space(6.0);
                ui.add(
                    egui::TextEdit::multiline(&mut self.preview_ocr_text)
                        .desired_rows(5)
                        .desired_width(ui.available_width()),
                );
            });
        }

        if control_enabled {
            ui.add_space(m.row_gap);
            surface_card(ui, p, m, |ui| {
                egui::CollapsingHeader::new("快捷操控：输入文本 / PowerShell / 剪贴板 / UIA")
                    .default_open(false)
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label("输入文本：");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.quick_type_text)
                                    .desired_width(240.0),
                            );
                            if styled_button(ui, "发送输入", ButtonVariant::Secondary, p, m)
                                .clicked()
                                && !self.quick_type_text.is_empty()
                            {
                                let t = self.quick_type_text.clone();
                                self.trigger_act(vec![ControlStep::Type { text: t }], ctx);
                            }
                            if styled_button(ui, "发送 Enter", ButtonVariant::Secondary, p, m)
                                .clicked()
                            {
                                self.trigger_act(
                                    vec![ControlStep::Key {
                                        key: "enter".to_string(),
                                    }],
                                    ctx,
                                );
                            }
                        });
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.label("PowerShell：");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.shell_cmd)
                                    .desired_width(280.0)
                                    .hint_text("在虚拟机内执行命令…"),
                            );
                            if styled_button(ui, "执行", ButtonVariant::Primary, p, m).clicked() {
                                self.trigger_shell(ctx);
                            }
                        });
                        if !self.shell_output.is_empty() {
                            ui.add_space(6.0);
                            ui.add(
                                egui::TextEdit::multiline(&mut self.shell_output)
                                    .desired_rows(4)
                                    .desired_width(ui.available_width()),
                            );
                        }
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.label("虚拟机剪贴板：");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.clipboard_text)
                                    .desired_width(220.0),
                            );
                            if styled_button(ui, "读取", ButtonVariant::Secondary, p, m).clicked() {
                                self.trigger_clipboard_get(ctx);
                            }
                            if styled_button(ui, "写入", ButtonVariant::Secondary, p, m).clicked() {
                                self.trigger_clipboard_set(ctx);
                            }
                        });
                        if !self.uia_output.is_empty() {
                            ui.add_space(6.0);
                            ui.label("UIA 紧凑控件树：");
                            ui.add(
                                egui::TextEdit::multiline(&mut self.uia_output)
                                    .desired_rows(6)
                                    .desired_width(ui.available_width()),
                            );
                        }
                    });
            });
        }
    }

    fn render_settings_modal(
        &mut self,
        ctx: &egui::Context,
        p: &Palette,
        m: &DensityMetrics,
    ) {
        if !self.settings_open {
            return;
        }
        let prog = if self.reduced_motion {
            1.0
        } else {
            let elapsed = self.settings_opened_at.elapsed().as_secs_f32() / 0.16;
            if elapsed < 1.0 {
                ctx.request_repaint();
            }
            elapsed.clamp(0.0, 1.0)
        };

        let mut open = self.settings_open;
        let mut gui_changed = false;
        let mut autostart_toggle: Option<bool> = None;
        let mut host_save_draft: Option<HostConfig> = None;
        let mut copy_mcp_port: Option<u16> = None;
        let reduced_motion = self.reduced_motion;

        centered_modal(
            ctx,
            "clear_settings_modal",
            "设置",
            Vec2::new(680.0, 560.0),
            &mut open,
            prog,
            p,
            m,
            |ui| {
                // 1. 外观设置
                ui.add(
                    egui::Label::new(
                        RichText::new("外观与主题")
                            .size(m.h3_size)
                            .strong()
                            .color(p.text_primary),
                    )
                    .selectable(true),
                );
                ui.add_space(8.0);

                let mut theme_mode = ThemeMode::from_str(&self.settings.theme);
                responsive_setting_row(
                    ui,
                    "界面主题",
                    "支持浅色、深色与跟随 Windows 系统自动切换（联动标题栏）",
                    240.0,
                    p,
                    m,
                    |ui| {
                        if segment_bar(
                            ui,
                            "set_theme_seg",
                            &mut theme_mode,
                            &[
                                (ThemeMode::Light, "浅色"),
                                (ThemeMode::Dark, "深色"),
                                (ThemeMode::System, "跟随系统"),
                            ],
                            p,
                            m,
                        ) {
                            self.settings.theme = theme_mode.as_str().to_string();
                            gui_changed = true;
                        }
                    },
                );
                ui.add_space(m.row_gap);

                let mut accent = AccentPreset::from_str(&self.settings.accent);
                responsive_setting_row(
                    ui,
                    "品牌强调色",
                    "用于主操作按钮、选中指示条与键盘焦点外描边",
                    280.0,
                    p,
                    m,
                    |ui| {
                        if segment_bar(
                            ui,
                            "set_accent_seg",
                            &mut accent,
                            &[
                                (AccentPreset::Blue, "澄明蓝"),
                                (AccentPreset::Teal, "青瓷绿"),
                                (AccentPreset::Indigo, "暮山紫"),
                                (AccentPreset::Amber, "琥珀金"),
                            ],
                            p,
                            m,
                        ) {
                            self.settings.accent = accent.as_str().to_string();
                            gui_changed = true;
                        }
                    },
                );
                ui.add_space(m.row_gap);

                let mut density = DensityMode::from_str(&self.settings.density);
                responsive_setting_row(
                    ui,
                    "界面密度",
                    "标准模式留白舒展，紧凑模式适合高密度列表",
                    160.0,
                    p,
                    m,
                    |ui| {
                        if segment_bar(
                            ui,
                            "set_density_seg",
                            &mut density,
                            &[
                                (DensityMode::Standard, "标准"),
                                (DensityMode::Compact, "紧凑"),
                            ],
                            p,
                            m,
                        ) {
                            self.settings.density = density.as_str().to_string();
                            gui_changed = true;
                        }
                    },
                );

                ui.add_space(m.section_gap);
                ui.add(
                    egui::Label::new(
                        RichText::new("托盘、开机自启与本机 MCP")
                            .size(m.h3_size)
                            .strong()
                            .color(p.text_primary),
                    )
                    .selectable(true),
                );
                ui.add_space(8.0);

                responsive_setting_row(
                    ui,
                    "关闭主窗口时隐藏到系统托盘",
                    "右键托盘图标选择「退出虚拟机摆渡车」或按 Ctrl+Q 可彻底退出",
                    64.0,
                    p,
                    m,
                    |ui| {
                        if toggle_switch(
                            ui,
                            "sw_close_tray",
                            &mut self.settings.close_to_tray,
                            reduced_motion,
                            p,
                        ) {
                            gui_changed = true;
                        }
                    },
                );
                ui.add_space(m.row_gap);

                let mut auto = self.autostart_enabled;
                responsive_setting_row(
                    ui,
                    "开机自启动",
                    "在 Windows 启动文件夹添加/移除「虚拟机摆渡车.lnk」（不写注册表）",
                    64.0,
                    p,
                    m,
                    |ui| {
                        if toggle_switch(ui, "sw_autostart", &mut auto, reduced_motion, p) {
                            autostart_toggle = Some(auto);
                        }
                    },
                );
                ui.add_space(m.row_gap);

                responsive_setting_row(
                    ui,
                    "开机自启动时默认隐藏到托盘",
                    "为启动文件夹快捷方式附加 --hide 参数",
                    64.0,
                    p,
                    m,
                    |ui| {
                        if toggle_switch(
                            ui,
                            "sw_start_min",
                            &mut self.settings.start_minimized,
                            reduced_motion,
                            p,
                        ) {
                            gui_changed = true;
                            if self.autostart_enabled {
                                let _ = startup::set_enabled(true, self.settings.start_minimized);
                            }
                        }
                    },
                );
                ui.add_space(m.row_gap);

                responsive_setting_row(
                    ui,
                    "下载列表自动刷新间隔（秒）",
                    "仅在虚拟机已连接时生效，设为 0 关闭自动刷新",
                    110.0,
                    p,
                    m,
                    |ui| {
                        if ui
                            .add(
                                egui::DragValue::new(&mut self.settings.auto_refresh_secs)
                                    .range(0..=300),
                            )
                            .changed()
                        {
                            gui_changed = true;
                        }
                    },
                );
                ui.add_space(m.row_gap);

                let port = self
                    .shared
                    .mcp_port
                    .lock()
                    .ok()
                    .and_then(|g| *g)
                    .unwrap_or(self.settings.mcp_port);
                responsive_setting_row(
                    ui,
                    "本机 Streamable HTTP MCP",
                    &format!("http://127.0.0.1:{port}/mcp（仅绑定本机回环）"),
                    150.0,
                    p,
                    m,
                    |ui| {
                        if styled_button(ui, "复制 MCP 配置", ButtonVariant::Secondary, p, m)
                            .clicked()
                        {
                            copy_mcp_port = Some(port);
                        }
                    },
                );

                // 2. host.toml 宿主机与 OCR 配置
                if let Some(mut draft) = self.config_draft.clone() {
                    ui.add_space(m.section_gap);
                    ui.add(
                        egui::Label::new(
                            RichText::new("宿主机与 OCR 配置（host.toml）")
                                .size(m.h3_size)
                                .strong()
                                .color(p.text_primary),
                        )
                        .selectable(true),
                    );
                    ui.add_space(8.0);

                    egui::Grid::new("modal_host_cfg_grid")
                        .num_columns(2)
                        .spacing([14.0, 8.0])
                        .show(ui, |ui| {
                            ui.label("虚拟机地址");
                            ui.add(
                                egui::TextEdit::singleline(&mut draft.guest_addr)
                                    .desired_width(300.0),
                            );
                            ui.end_row();

                            ui.label("宿主机收件箱");
                            ui.add(
                                egui::TextEdit::singleline(&mut draft.inbox_dir)
                                    .desired_width(300.0),
                            );
                            ui.end_row();

                            ui.label("本地 OCR");
                            ui.checkbox(&mut draft.ocr.enabled, "启用本地强制 OCR");
                            ui.end_row();

                            ui.label("OCR 程序路径");
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut draft.ocr.program)
                                        .desired_width(230.0),
                                );
                                if styled_button(ui, "浏览…", ButtonVariant::Secondary, p, m)
                                    .clicked()
                                {
                                    if let Some(path) = rfd::FileDialog::new()
                                        .add_filter("可执行文件", &["exe"])
                                        .pick_file()
                                    {
                                        draft.ocr.program = path.to_string_lossy().into_owned();
                                    }
                                }
                            });
                            ui.end_row();

                            ui.label("OCR 语言模型");
                            ui.add(
                                egui::TextEdit::singleline(&mut draft.ocr.language)
                                    .desired_width(140.0),
                            );
                            ui.end_row();

                            ui.label("Token 优化");
                            ui.vertical(|ui| {
                                ui.checkbox(
                                    &mut draft.ocr.omit_image,
                                    "执行 OCR 时默认省略 PNG（零图 Token）",
                                );
                                ui.checkbox(
                                    &mut draft.ocr.auto_on_observe,
                                    "observe / capture 自动执行本地 OCR",
                                );
                                ui.horizontal(|ui| {
                                    ui.label("输出格式：");
                                    let mut fmt_boxes = draft.ocr.output_format == "boxes";
                                    if segment_bar(
                                        ui,
                                        "ocr_fmt_seg",
                                        &mut fmt_boxes,
                                        &[(false, "纯文本"), (true, "带点击坐标")],
                                        p,
                                        m,
                                    ) {
                                        draft.ocr.output_format = if fmt_boxes {
                                            "boxes".to_string()
                                        } else {
                                            "text".to_string()
                                        };
                                    }
                                });
                            });
                            ui.end_row();

                            ui.label("虚拟机控制");
                            ui.checkbox(
                                &mut draft.control.enabled,
                                "允许桌面观察、鼠键、UIA、Shell 与剪贴板",
                            );
                            ui.end_row();
                        });
                    ui.add_space(10.0);
                    if styled_button(ui, "保存 host.toml 配置", ButtonVariant::Primary, p, m)
                        .clicked()
                    {
                        host_save_draft = Some(draft.clone());
                    }
                    self.config_draft = Some(draft);
                }
            },
        );

        self.settings_open = open;

        if let Some(port) = copy_mcp_port {
            let snippet = format!(
                "{{\n  \"mcpServers\": {{\n    \"vmferry-gui\": {{\n      \"url\": \"http://127.0.0.1:{port}/mcp\"\n    }}\n  }}\n}}"
            );
            ctx.copy_text(snippet);
            self.set_notice(StatusKind::Success, "已复制本机 MCP 配置 JSON");
        }
        if let Some(enable) = autostart_toggle {
            match startup::set_enabled(enable, self.settings.start_minimized) {
                Ok(()) => {
                    self.autostart_enabled = startup::is_enabled();
                    self.set_notice(
                        StatusKind::Success,
                        if self.autostart_enabled {
                            "已开启开机自启动（已写入启动文件夹快捷方式）"
                        } else {
                            "已关闭开机自启动（已移除启动文件夹快捷方式）"
                        },
                    );
                }
                Err(e) => self.set_notice(StatusKind::Danger, e),
            }
        }
        if gui_changed {
            self.persist_gui_settings();
        }
        if let Some(draft) = host_save_draft {
            let res = match self.shared.session.try_lock() {
                Ok(mut g) => match g.as_mut() {
                    Some(sess) => sess.save_full_config(draft).map_err(|e| e.display_zh()),
                    None => Err("会话未加载".to_string()),
                },
                Err(_) => Err("后台网络操作进行中，请稍后再保存配置".to_string()),
            };
            match res {
                Ok(()) => self.set_notice(StatusKind::Success, "已保存并应用 host.toml 配置"),
                Err(e) => self.set_notice(StatusKind::Danger, format!("保存配置失败：{e}")),
            }
        }
    }

    fn render_about_modal(&mut self, ctx: &egui::Context, p: &Palette, m: &DensityMetrics) {
        if !self.about_open {
            return;
        }
        let prog = if self.reduced_motion {
            1.0
        } else {
            let elapsed = self.about_opened_at.elapsed().as_secs_f32() / 0.16;
            if elapsed < 1.0 {
                ctx.request_repaint();
            }
            elapsed.clamp(0.0, 1.0)
        };
        let mut open = self.about_open;
        let dpi_pct = (ctx.pixels_per_point() * 100.0).round() as u32;
        let mcp_text = match self.shared.mcp_port.lock().ok().and_then(|g| *g) {
            Some(port) => format!("http://127.0.0.1:{port}/mcp"),
            None => "未启用".to_string(),
        };

        centered_modal(
            ctx,
            "clear_about_modal",
            &format!("关于 {APP_NAME_ZH}"),
            Vec2::new(480.0, 320.0),
            &mut open,
            prog,
            p,
            m,
            |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("{APP_NAME_ZH}（VmFerry）"))
                            .size(m.h3_size)
                            .strong()
                            .color(p.text_primary),
                    )
                    .selectable(true),
                );
                ui.add_space(6.0);
                ui.add(
                    egui::Label::new(
                        RichText::new("面向 Windows 宿主机与虚拟机之间的单向安全摆渡、下载完工监控、本地强制 OCR 识别与桌面控制工具。")
                            .size(m.body_size)
                            .color(p.text_secondary),
                    )
                    .selectable(true)
                    .wrap(),
                );
                ui.add_space(14.0);
                egui::Grid::new("about_info_grid")
                    .num_columns(2)
                    .spacing([16.0, 6.0])
                    .show(ui, |ui| {
                        let row = |ui: &mut egui::Ui, k: &str, v: &str| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(k)
                                        .size(m.secondary_size)
                                        .color(p.text_secondary),
                                )
                                .selectable(true),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(v)
                                        .monospace()
                                        .size(m.secondary_size)
                                        .color(p.text_primary),
                                )
                                .selectable(true),
                            );
                            ui.end_row();
                        };
                        row(ui, "版本", VERSION);
                        row(ui, "渲染后端", "Rust + egui / eframe (OpenGL glow)");
                        row(ui, "当前缩放 DPI", &format!("{dpi_pct}% (PerMonitorV2)"));
                        row(ui, "本机 MCP", &mcp_text);
                    });
            },
        );
        self.about_open = open;
    }

    fn render_action_modals(&mut self, ctx: &egui::Context, p: &Palette, m: &DensityMetrics) {
        // 1. 删除二次确认弹窗
        if let Some(target_id) = self.pending_delete_id.clone() {
            let prog = if self.reduced_motion {
                1.0
            } else {
                let elapsed = self.delete_opened_at.elapsed().as_secs_f32() / 0.16;
                if elapsed < 1.0 {
                    ctx.request_repaint();
                }
                elapsed.clamp(0.0, 1.0)
            };
            let mut open = true;
            let mut confirm = false;
            let mut cancel = false;
            centered_modal(
                ctx,
                "clear_delete_modal",
                "确认删除虚拟机原文件",
                Vec2::new(440.0, 220.0),
                &mut open,
                prog,
                p,
                m,
                |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("确定通知虚拟机删除已完工的原文件 {target_id} 吗？"))
                                .size(m.body_size)
                                .color(p.text_primary),
                        )
                        .selectable(true)
                        .wrap(),
                    );
                    ui.add_space(6.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new("此操作不可逆，但宿主机收件箱中的已拉取副本不受影响。")
                                .size(m.secondary_size)
                                .color(p.text_secondary),
                        )
                        .selectable(true)
                        .wrap(),
                    );
                    ui.add_space(16.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if styled_button(ui, "确认删除", ButtonVariant::Danger, p, m).clicked() {
                            confirm = true;
                        }
                        if styled_button(ui, "取消", ButtonVariant::Secondary, p, m).clicked() {
                            cancel = true;
                        }
                    });
                },
            );
            if confirm {
                self.pending_delete_id = None;
                self.trigger_delete(target_id, ctx);
            } else if cancel || !open {
                self.pending_delete_id = None;
            }
        }

        // 2. 新建配置向导弹窗
        if self.wizard.open {
            let prog = if self.reduced_motion {
                1.0
            } else {
                let elapsed = self.wizard.opened_at.elapsed().as_secs_f32() / 0.16;
                if elapsed < 1.0 {
                    ctx.request_repaint();
                }
                elapsed.clamp(0.0, 1.0)
            };
            let mut open = self.wizard.open;
            let mut created_host_toml: Option<PathBuf> = None;
            centered_modal(
                ctx,
                "clear_wizard_modal",
                "新建密钥与配置向导",
                Vec2::new(520.0, 340.0),
                &mut open,
                prog,
                p,
                m,
                |ui| {
                    egui::Grid::new("wizard_grid")
                        .num_columns(2)
                        .spacing([12.0, 8.0])
                        .show(ui, |ui| {
                            ui.label("输出目录");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.wizard.out_dir)
                                    .desired_width(300.0),
                            );
                            ui.end_row();
                            ui.label("虚拟机监听地址");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.wizard.guest_addr)
                                    .desired_width(300.0),
                            );
                            ui.end_row();
                            ui.label("虚拟机下载目录");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.wizard.guest_download_dir)
                                    .desired_width(300.0),
                            );
                            ui.end_row();
                            ui.label("宿主机 OCR 程序");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.wizard.ocr_program)
                                    .desired_width(300.0),
                            );
                            ui.end_row();
                        });
                    if !self.wizard.feedback.is_empty() {
                        ui.add_space(8.0);
                        status_banner(ui, StatusKind::Danger, &self.wizard.feedback, p, m);
                    }
                    ui.add_space(14.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if styled_button(ui, "生成并加载配置", ButtonVariant::Primary, p, m)
                            .clicked()
                        {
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
                                Ok(summary) => created_host_toml = Some(summary.host_config),
                                Err(e) => self.wizard.feedback = e.display_zh(),
                            }
                        }
                    });
                },
            );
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
        self.drain_commands(ctx);
        self.drain_worker(ctx);

        // Ctrl+Q 彻底退出（符合澄明规范唯一关闭入口原则）
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::Q)) {
            self.shared.exit_requested.store(true, Ordering::SeqCst);
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        // 拦截右上角关闭按钮：启用关闭到托盘且非明确退出时隐藏到托盘
        if ctx.input(|i| i.viewport().close_requested()) {
            let exiting = self.shared.exit_requested.load(Ordering::SeqCst);
            if !exiting && self.settings.close_to_tray && self.shared.is_tray_registered() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                self.shared.window_visible.store(false, Ordering::SeqCst);
            }
        }

        let (p, m) = self.current_palette_and_metrics();
        self.sync_theme_if_needed(ctx, &p, &m);

        // 下载页自动刷新（仅在虚拟机已连通且空闲时触发）
        if self.tab == GuiTab::Downloads
            && self.ping_ok == Some(true)
            && self.settings.auto_refresh_secs > 0
            && self.config_draft.is_some()
            && self.busy_label.is_none()
        {
            let interval = Duration::from_secs(u64::from(self.settings.auto_refresh_secs));
            let elapsed = self.last_auto_refresh.elapsed();
            if elapsed >= interval {
                self.last_auto_refresh = Instant::now();
                self.trigger_refresh_downloads(ctx);
            } else {
                ctx.request_repaint_after(interval - elapsed);
            }
        }

        self.render_sidebar(ctx, &p, &m);
        self.render_top_header(ctx, &p, &m);

        // 切页动画进度（150ms 纵向微滑 ±14pt + 淡入，减少动画时为 0ms）
        let page_t = if self.reduced_motion {
            1.0
        } else {
            let t = self.last_tab_change.elapsed().as_secs_f32() / 0.15;
            if t < 1.0 {
                ctx.request_repaint();
            }
            ease_out_cubic(t.clamp(0.0, 1.0))
        };
        let slide_y = (1.0 - page_t) * 14.0 * self.tab_slide_dir;

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(p.bg_canvas)
                    .stroke(Stroke::NONE)
                    .shadow(Shadow::NONE)
                    .inner_margin(Margin::same(m.page_pad)),
            )
            .show(ctx, |ui| {
                ui.multiply_opacity(page_t.clamp(0.05, 1.0));
                if slide_y.abs() > 0.2 {
                    ui.add_space(slide_y.max(0.0));
                }

                // 顶部单一反馈条（进行中优先，否则显示 6 秒内唯一语义通知）
                if let Some(busy) = &self.busy_label {
                    egui::Frame::new()
                        .fill(p.status_info_bg)
                        .stroke(Stroke::new(1.0, p.status_info_border))
                        .corner_radius(RADIUS_ITEM)
                        .inner_margin(Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(busy)
                                            .size(m.secondary_size)
                                            .color(p.status_info),
                                    )
                                    .selectable(true),
                                );
                            });
                        });
                    ui.add_space(m.row_gap);
                    ctx.request_repaint_after(Duration::from_millis(160));
                } else if let Some(notice) = &self.notice {
                    let elapsed = notice.created.elapsed();
                    let ttl = Duration::from_secs(6);
                    if elapsed < ttl {
                        status_banner(ui, notice.kind, &notice.text, &p, &m);
                        ui.add_space(m.row_gap);
                        ctx.request_repaint_after(ttl - elapsed);
                    }
                }

                egui::ScrollArea::vertical()
                    .id_salt(("main_page_scroll", self.tab.id()))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        match self.tab {
                            GuiTab::Overview | GuiTab::Settings => {
                                self.render_overview(ui, ctx, &p, &m);
                            }
                            GuiTab::Downloads => self.render_downloads(ui, ctx, &p, &m),
                            GuiTab::Inbox => self.render_inbox(ui, &p, &m),
                            GuiTab::VmPreview => self.render_vm_preview(ui, ctx, &p, &m),
                        }
                    });
            });

        self.render_settings_modal(ctx, &p, &m);
        self.render_about_modal(ctx, &p, &m);
        self.render_action_modals(ctx, &p, &m);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Some(mut mcp) = self.mcp.take() {
            mcp.shutdown();
        }
        if let Some(mut tray) = self.tray.take() {
            tray.shutdown();
        }
    }
}

struct SingleInstanceGuard(windows_sys::Win32::Foundation::HANDLE);

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

fn acquire_single_instance_or_activate() -> Option<SingleInstanceGuard> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{FindWindowW, PostMessageW};

    let base = std::env::var("VMFERRY_GUI_MUTEX_NAME")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "VmFerryGuiSingleInstance".to_string());
    let mutex_name: Vec<u16> = std::ffi::OsStr::new(&format!("Local\\{base}"))
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let handle = CreateMutexW(std::ptr::null(), 1, mutex_name.as_ptr());
        if handle.is_null() {
            return Some(SingleInstanceGuard(std::ptr::null_mut()));
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let class_name: Vec<u16> = std::ffi::OsStr::new(tray::TRAY_WINDOW_CLASS)
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let existing = FindWindowW(class_name.as_ptr(), class_name.as_ptr());
            if !existing.is_null() {
                PostMessageW(existing, tray::WM_TRAY_SHOW, 0, 0);
            }
            windows_sys::Win32::Foundation::CloseHandle(handle);
            return None;
        }
        Some(SingleInstanceGuard(handle))
    }
}

pub fn run_app(opts: LaunchOptions) -> Result<(), String> {
    let _single_instance = if !opts.no_tray && opts.settings_path.is_none() {
        match acquire_single_instance_or_activate() {
            Some(guard) => Some(guard),
            None => return Ok(()),
        }
    } else {
        None
    };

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
        .with_inner_size([1080.0, 700.0])
        .with_min_inner_size([820.0, 540.0])
        .with_visible(initial_visible);
    if let Some(icon) = load_window_icon() {
        viewport = viewport.with_icon(Arc::new(icon));
    }

    let native_options = eframe::NativeOptions {
        renderer: eframe::Renderer::Glow,
        viewport,
        ..Default::default()
    };

    let shared_for_loop = Arc::clone(&shared);
    event_loop::run(
        APP_NAME_ZH,
        native_options,
        shared_for_loop,
        Box::new(move |cc| {
            Ok(Box::new(VmFerryApp::new(
                cc,
                shared,
                cmd_rx,
                tray_handle,
                mcp_handle,
            )))
        }),
    )
    .map_err(|e| format!("启动桌面界面失败：{e}"))
}
