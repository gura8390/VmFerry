//! 宿主机会话层：MCP 的不透明短 ID 映射、操作计数、配置更新与 CLI 直连操作。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::config::{
    load_host_config, plain_path_string, prepare_host_dirs, save_host_config_atomic, HostConfig,
};
use crate::error::AppError;
use crate::protocol::{
    now_unix_ms, validate_clipboard_set, validate_control_steps, validate_launch_args,
    validate_shell_args, validate_uia_act, ActOutcome, ControlInfo, ControlStep,
    ControlWindowInfo, DownloadState, ErrorCode, MonitorSnapshot, RemoteTask, ShellOutput,
    TaskReason, UiaAction, UiaNodeInfo, MAX_CLIPBOARD_GET_CHARS, MAX_SHELL_OUTPUT_CHARS,
    MAX_UIA_NODES,
};
use crate::sanitize::{
    is_valid_short_id, random_short_id, sanitize_filename, sanitize_untrusted_text, FileCategory,
};
use crate::VERSION;

use super::client::{CaptureBlob, ControlObservation, HostClient};
use super::landing::{
    load_ledger, record_and_persist, resolve_record_path, InboxRecord, HOST_MAX_FILENAME_CHARS,
};
use super::ocr::{crop_png, filter_ocr_text, run_ocr, run_ocr_detailed, OcrBox};

#[derive(Debug, Clone)]
struct DownloadBinding {
    remote_id: String,
    state: DownloadState,
    exists: bool,
    /// 已清洗的文件名，仅 CLI 明确 --reveal 时使用；MCP 序列化路径不读取该字段。
    safe_name: String,
    category: FileCategory,
}

#[derive(Debug, Clone)]
struct WindowBinding {
    remote_id: String,
    ordinal: u32,
    width: u32,
    height: u32,
    minimized: bool,
}

#[derive(Debug, Clone)]
struct ControlWindowBinding {
    remote_id: String,
    ordinal: u32,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    pid: u32,
    minimized: bool,
    foreground: bool,
}

#[derive(Debug, Clone)]
struct ControlFrameBinding {
    remote_id: String,
    window_id: Option<String>,
    last_used: Instant,
}

#[derive(Debug, Clone)]
struct UiaNodeBinding {
    remote_id: String,
    window_id: String,
    last_used: Instant,
}

#[derive(Debug, Clone, Default)]
struct Counters {
    lists: u64,
    submits: u64,
    pulls: u64,
    deletes: u64,
    window_lists: u64,
    captures: u64,
    control_window_lists: u64,
    control_observes: u64,
    control_actions: u64,
    control_launches: u64,
    control_uia_trees: u64,
    control_uia_actions: u64,
    control_shells: u64,
    control_clipboard_gets: u64,
    control_clipboard_sets: u64,
    config_updates: u64,
    errors: u64,
}

#[derive(Debug, Clone)]
pub struct CaptureResult {
    pub value: Value,
    pub png: Vec<u8>,
    pub include_image: bool,
    pub ocr_boxes: Vec<OcrBox>,
}

#[derive(Debug, Clone, Default)]
pub struct ObserveOptions<'a> {
    pub ocr: Option<bool>,
    pub include_image: Option<bool>,
    pub ocr_boxes: Option<bool>,
    pub region: Option<(u32, u32, u32, u32)>,
    pub ocr_grep: Option<&'a str>,
    pub ocr_max_chars: Option<usize>,
    pub skip_image_if_unchanged: bool,
}

#[derive(Debug, Clone, Default)]
pub struct UiaTreeOptions<'a> {
    pub max_nodes: u32,
    pub interactive_only: bool,
    pub visible_only: bool,
    pub query: Option<&'a str>,
    pub control_type: Option<&'a str>,
}

#[derive(Debug, Clone)]
pub struct UiaTreeResult {
    pub value: Value,
    pub compact_tree: String,
}

#[derive(Debug, Clone)]
pub struct CliDownloadRow {
    pub remote_id: String,
    pub name: String,
    pub state: DownloadState,
    pub category: FileCategory,
    pub exists: bool,
    pub has_active_marker: bool,
    pub size_bytes: u64,
    pub quiet_secs: u64,
    pub stalled: bool,
    pub reason: TaskReason,
}

pub struct HostSession {
    config_path: PathBuf,
    config: HostConfig,
    inbox_dir: PathBuf,
    state_dir: PathBuf,
    client: HostClient,
    ledger: Vec<InboxRecord>,
    downloads: HashMap<String, DownloadBinding>,
    windows: HashMap<String, WindowBinding>,
    control_windows: HashMap<String, ControlWindowBinding>,
    control_frames: HashMap<String, ControlFrameBinding>,
    uia_nodes: HashMap<String, UiaNodeBinding>,
    last_frame_sha256: HashMap<String, String>,
    counters: Counters,
    last_error_code: Option<String>,
}

fn state_str(state: DownloadState) -> &'static str {
    match state {
        DownloadState::Downloading => "downloading",
        DownloadState::Verifying => "verifying",
        DownloadState::Complete => "complete",
    }
}

fn category_str(category: FileCategory) -> &'static str {
    match category {
        FileCategory::Video => "video",
        FileCategory::Audio => "audio",
        FileCategory::Image => "image",
        FileCategory::Archive => "archive",
        FileCategory::Document => "document",
        FileCategory::Program => "program",
        FileCategory::Other => "other",
    }
}

fn reason_str(reason: TaskReason) -> &'static str {
    match reason {
        TaskReason::ActiveMarker => "active_marker",
        TaskReason::RecentlyChanged => "recently_changed",
        TaskReason::DownloaderWriting => "downloader_writing",
        TaskReason::DownloaderIoUnknown => "downloader_io_unknown",
        TaskReason::WatcherUnavailable => "watcher_unavailable",
        TaskReason::ScanIncomplete => "scan_incomplete",
        TaskReason::ProcessMonitoringUnconfigured => "process_monitoring_unconfigured",
        TaskReason::Settled => "settled",
    }
}

fn control_step_failure(outcome: &ActOutcome) -> AppError {
    let failed = outcome.failed_step.unwrap_or(0);
    let code = outcome.error_code.unwrap_or(ErrorCode::Internal);
    AppError::new(
        "step_failed",
        format!(
            "动作序列第 {} 步失败：{}；此前 {} 步已生效。请重新 observe 后再继续。",
            failed + 1,
            code.zh(),
            outcome.applied_steps
        ),
    )
    .with_details(json!({
        "failed_step": failed,
        "applied_steps": outcome.applied_steps,
        "cause_code": crate::error::guest_error_code(code)
    }))
}

fn wrap_untrusted(text: &str) -> String {
    if text.is_empty() {
        String::new()
    } else {
        format!("<vm_untrusted>\n{text}\n</vm_untrusted>")
    }
}

impl HostSession {
    pub fn load(config_path: &Path) -> Result<Self, AppError> {
        let config = load_host_config(config_path)?;
        let dirs = prepare_host_dirs(&config)?;
        let ledger = load_ledger(&dirs.state_dir)?;
        let client = HostClient::new(config.clone())?;
        Ok(Self {
            config_path: config_path.to_path_buf(),
            config,
            inbox_dir: dirs.inbox_dir,
            state_dir: dirs.state_dir,
            client,
            ledger,
            downloads: HashMap::new(),
            windows: HashMap::new(),
            control_windows: HashMap::new(),
            control_frames: HashMap::new(),
            uia_nodes: HashMap::new(),
            last_frame_sha256: HashMap::new(),
            counters: Counters::default(),
            last_error_code: None,
        })
    }

    pub fn cli_ping(&self) -> Result<(String, u16), AppError> {
        self.client.ping()
    }

    pub fn reload_ledger(&mut self) -> Result<(), AppError> {
        self.ledger = load_ledger(&self.state_dir)?;
        Ok(())
    }

    pub fn save_full_config(&mut self, next: HostConfig) -> Result<(), AppError> {
        next.validate(false)?;
        let dirs = prepare_host_dirs(&next)?;
        save_host_config_atomic(&self.config_path, &next)?;
        let client = HostClient::new(next.clone())?;
        self.config = next;
        self.inbox_dir = dirs.inbox_dir;
        self.state_dir = dirs.state_dir;
        self.client = client;
        self.ledger = load_ledger(&self.state_dir)?;
        self.counters.config_updates = self.counters.config_updates.saturating_add(1);
        Ok(())
    }

    pub fn config(&self) -> &HostConfig {
        &self.config
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    pub fn ledger(&self) -> &[InboxRecord] {
        &self.ledger
    }

    fn fail(&mut self, error: AppError) -> AppError {
        self.counters.errors = self.counters.errors.saturating_add(1);
        self.last_error_code = Some(error.code.to_string());
        error
    }

    pub fn counters_json(&self) -> Value {
        json!({
            "lists": self.counters.lists,
            "submits": self.counters.submits,
            "pulls": self.counters.pulls,
            "deletes": self.counters.deletes,
            "window_lists": self.counters.window_lists,
            "captures": self.counters.captures,
            "control_window_lists": self.counters.control_window_lists,
            "control_observes": self.counters.control_observes,
            "control_actions": self.counters.control_actions,
            "control_launches": self.counters.control_launches,
            "control_uia_trees": self.counters.control_uia_trees,
            "control_uia_actions": self.counters.control_uia_actions,
            "control_shells": self.counters.control_shells,
            "control_clipboard_gets": self.counters.control_clipboard_gets,
            "control_clipboard_sets": self.counters.control_clipboard_sets,
            "config_updates": self.counters.config_updates,
            "errors": self.counters.errors
        })
    }

    pub fn last_error_code(&self) -> Option<&str> {
        self.last_error_code.as_deref()
    }

    // ------------------------------------------------------------------
    // 状态与配置
    // ------------------------------------------------------------------

    pub fn op_status(&self) -> Value {
        json!({
            "ok": true,
            "service": "VmFerry 虚拟机单向摆渡",
            "version": VERSION,
            "transport": "stdio",
            "listener_active": false,
            "network_posture": "宿主机端不监听任何网络端口；仅主动出站连接虚拟机",
            "guest_addr": self.config.guest_addr,
            "inbox_dir": plain_path_string(&self.inbox_dir),
            "state_dir": plain_path_string(&self.state_dir),
            "ocr_enabled": self.config.ocr.enabled,
            "control_enabled": self.config.control.enabled,
            "cached_download_count": self.downloads.len(),
            "inbox_record_count": self.ledger.len(),
            "counters": self.counters_json(),
            "last_error_code": self.last_error_code
        })
    }

    pub fn op_config_get(&self) -> Value {
        json!({
            "ok": true,
            "config_path": self.config_path.to_string_lossy(),
            "config": self.config.redacted_json(),
            "mutable_settings": ["ocr.enabled", "ocr.omit_image", "ocr.auto_on_observe", "ocr.output_format"]
        })
    }

    pub fn op_config_update(&mut self, ocr_enabled: bool) -> Result<Value, AppError> {
        self.op_config_update_ex(Some(ocr_enabled), None, None, None)
    }

    pub fn op_config_update_ex(
        &mut self,
        ocr_enabled: Option<bool>,
        ocr_omit_image: Option<bool>,
        ocr_auto_on_observe: Option<bool>,
        ocr_output_format: Option<&str>,
    ) -> Result<Value, AppError> {
        let mut next = self.config.clone();
        if let Some(v) = ocr_enabled {
            next.ocr.enabled = v;
        }
        if let Some(v) = ocr_omit_image {
            next.ocr.omit_image = v;
        }
        if let Some(v) = ocr_auto_on_observe {
            next.ocr.auto_on_observe = v;
        }
        if let Some(fmt) = ocr_output_format {
            next.ocr.output_format = fmt.to_string();
        }
        if let Err(e) = next.validate(true) {
            return Err(self.fail(e));
        }
        if let Err(e) = save_host_config_atomic(&self.config_path, &next) {
            return Err(self.fail(e));
        }
        self.config = next.clone();
        match HostClient::new(next) {
            Ok(client) => self.client = client,
            Err(e) => return Err(self.fail(e)),
        }
        self.counters.config_updates = self.counters.config_updates.saturating_add(1);
        self.last_error_code = None;
        let mut value = self.op_config_get();
        value["updated"] = json!(true);
        value["persisted"] = json!(true);
        Ok(value)
    }

    // ------------------------------------------------------------------
    // 远程下载监控与任务提交
    // ------------------------------------------------------------------

    fn format_downloads_snapshot(
        &mut self,
        snapshot: MonitorSnapshot,
        state_filter: Option<&str>,
    ) -> Value {
        let old = std::mem::take(&mut self.downloads);
        let mut old_by_remote: HashMap<String, (String, String, FileCategory)> = old
            .into_iter()
            .map(|(id, b)| (b.remote_id.clone(), (id, b.safe_name, b.category)))
            .collect();
        let mut used_ids: HashSet<String> =
            old_by_remote.values().map(|(id, _, _)| id.clone()).collect();
        let mut new_map: HashMap<String, DownloadBinding> = HashMap::new();
        let pulled_by_source: HashMap<&str, &str> = self
            .ledger
            .iter()
            .filter(|r| !r.source_id.is_empty())
            .map(|r| (r.source_id.as_str(), r.inbox_id.as_str()))
            .collect();

        let mut task_values = Vec::with_capacity(snapshot.tasks.len());
        let mut state_counts = (0u64, 0u64, 0u64, 0u64); // downloading, verifying, complete, stalled

        for task in &snapshot.tasks {
            let reused = old_by_remote.remove(&task.remote_id);
            let (download_id, safe_name, category) = match reused {
                Some((id, name, _)) => (id, name, task.category),
                None => {
                    let id = loop {
                        let candidate = random_short_id("d");
                        if used_ids.insert(candidate.clone()) {
                            break candidate;
                        }
                    };
                    (
                        id,
                        sanitize_filename(&task.name, HOST_MAX_FILENAME_CHARS),
                        task.category,
                    )
                }
            };
            match task.state {
                DownloadState::Downloading => state_counts.0 += 1,
                DownloadState::Verifying => state_counts.1 += 1,
                DownloadState::Complete => state_counts.2 += 1,
            }
            if task.stalled {
                state_counts.3 += 1;
            }
            let pulled_inbox = pulled_by_source.get(task.remote_id.as_str()).copied();
            let include = match state_filter {
                Some("active") => task.state != DownloadState::Complete,
                Some("complete") => task.state == DownloadState::Complete,
                Some("unpulled") => pulled_inbox.is_none(),
                _ => true,
            };
            if include {
                let mut item = serde_json::Map::new();
                item.insert("download_id".into(), json!(download_id));
                item.insert("state".into(), json!(state_str(task.state)));
                item.insert("category".into(), json!(category_str(task.category)));
                item.insert("size_bytes".into(), json!(task.size_bytes));
                item.insert("quiet_secs".into(), json!(task.quiet_secs));
                item.insert("reason".into(), json!(reason_str(task.reason)));
                if !task.exists {
                    item.insert("exists".into(), json!(false));
                }
                if task.has_active_marker {
                    item.insert("has_active_marker".into(), json!(true));
                }
                if task.stalled {
                    item.insert("stalled".into(), json!(true));
                }
                if task.state == DownloadState::Complete {
                    item.insert("progress_percent".into(), json!(100u8));
                }
                if let Some(inbox_id) = pulled_inbox {
                    item.insert("already_pulled".into(), json!(true));
                    item.insert("inbox_id".into(), json!(inbox_id));
                }
                task_values.push(Value::Object(item));
            }
            new_map.insert(
                download_id,
                DownloadBinding {
                    remote_id: task.remote_id.clone(),
                    state: task.state,
                    exists: task.exists,
                    safe_name,
                    category,
                },
            );
        }
        let process_count = snapshot.processes.len();
        self.downloads = new_map;
        let returned = task_values.len();

        let blocking_reason = if !snapshot.watcher_active {
            Some("watcher_unavailable")
        } else if snapshot.scan_truncated {
            Some("scan_incomplete")
        } else if !snapshot.process_monitoring_configured {
            Some("process_monitoring_unconfigured")
        } else if snapshot.io_unknown_processes > 0 {
            Some("downloader_io_unknown")
        } else {
            None
        };
        let can_complete = blocking_reason.is_none();

        let mut root = serde_json::Map::new();
        root.insert("ok".into(), json!(true));
        root.insert("can_complete".into(), json!(can_complete));
        if let Some(reason) = blocking_reason {
            root.insert("blocking_reason".into(), json!(reason));
        }
        root.insert(
            "virtual_machine".into(),
            json!({
                "watcher_active": snapshot.watcher_active,
                "io_unknown_processes": snapshot.io_unknown_processes,
                "process_count": process_count,
                "downloader_write_bps": snapshot.downloader_write_bps,
                "downloader_read_bps": snapshot.downloader_read_bps,
                "settle_secs": snapshot.settle_secs,
                "total_tasks": snapshot.total_tasks,
                "truncated": snapshot.truncated,
                "scan_truncated": snapshot.scan_truncated,
                "process_monitoring_configured": snapshot.process_monitoring_configured
            }),
        );
        root.insert(
            "summary".into(),
            json!({
                "returned": returned,
                "downloading": state_counts.0,
                "verifying": state_counts.1,
                "complete": state_counts.2,
                "stalled": state_counts.3
            }),
        );
        root.insert("tasks".into(), Value::Array(task_values));
        root.insert("untrusted_metadata_exposed".into(), json!(false));
        Value::Object(root)
    }

    pub fn op_downloads_list(&mut self) -> Result<Value, AppError> {
        self.op_downloads_list_filtered(None)
    }

    pub fn op_downloads_list_filtered(
        &mut self,
        state_filter: Option<&str>,
    ) -> Result<Value, AppError> {
        if let Some(f) = state_filter {
            if !matches!(f, "active" | "complete" | "unpulled") {
                let e = AppError::invalid("state 只允许 active、complete 或 unpulled");
                return Err(self.fail(e));
            }
        }
        let snapshot = match self.client.list() {
            Ok(s) => s,
            Err(e) => return Err(self.fail(e)),
        };
        self.counters.lists = self.counters.lists.saturating_add(1);
        self.last_error_code = None;
        Ok(self.format_downloads_snapshot(snapshot, state_filter))
    }

    pub fn op_downloads_wait(
        &mut self,
        timeout_secs: u64,
        download_id: Option<&str>,
    ) -> Result<Value, AppError> {
        let remote_id = match download_id {
            Some(id) => {
                if !is_valid_short_id(id, "d") {
                    let e = AppError::invalid(
                        "download_id 必须来自最近一次 vmferry_downloads_list 返回的短 ID",
                    );
                    return Err(self.fail(e));
                }
                let Some(binding) = self.downloads.get(id).cloned() else {
                    let e = AppError::new(
                        "unknown_id",
                        "未知或已过期的 download_id，请先重新调用 vmferry_downloads_list",
                    );
                    return Err(self.fail(e));
                };
                Some(binding.remote_id)
            }
            None => None,
        };
        let snapshot = match self
            .client
            .wait_downloads(timeout_secs, remote_id.as_deref())
        {
            Ok(s) => s,
            Err(e) => return Err(self.fail(e)),
        };
        self.counters.lists = self.counters.lists.saturating_add(1);
        self.last_error_code = None;
        Ok(self.format_downloads_snapshot(snapshot, None))
    }

    pub fn op_download_submit(
        &mut self,
        url: &str,
        downloader: Option<&str>,
    ) -> Result<Value, AppError> {
        let result = self.client.submit(url, downloader);
        match result {
            Ok((downloader_name, link_sha256)) => {
                self.counters.submits = self.counters.submits.saturating_add(1);
                self.last_error_code = None;
                Ok(json!({
                    "ok": true,
                    "accepted": true,
                    "downloader": downloader_name,
                    "link_sha256": link_sha256,
                    "note": "虚拟机端已接受并尝试启动下载器；是否真正开始下载请用 vmferry_downloads_list 核验。"
                }))
            }
            Err(e) => Err(self.fail(e)),
        }
    }

    fn finish_pull(
        &mut self,
        remote_id: &str,
        published: super::landing::PublishedFile,
    ) -> Result<InboxRecord, AppError> {
        let result = record_and_persist(&self.state_dir, &mut self.ledger, &published, remote_id);
        match result {
            Ok(record) => {
                self.counters.pulls = self.counters.pulls.saturating_add(1);
                self.last_error_code = None;
                Ok(record)
            }
            Err(e) => Err(self.fail(e)),
        }
    }

    /// MCP 拉取：要求本会话最近一次列表显示该任务已完工，虚拟机端还会独立复核。
    pub fn op_download_pull(&mut self, download_id: &str) -> Result<Value, AppError> {
        if !is_valid_short_id(download_id, "d") {
            let e = AppError::invalid("download_id 必须来自最近一次 vmferry_downloads_list 返回的短 ID");
            return Err(self.fail(e));
        }
        let Some(binding) = self.downloads.get(download_id).cloned() else {
            let e = AppError::new("unknown_id", "未知或已过期的 download_id，请先重新调用 vmferry_downloads_list");
            return Err(self.fail(e));
        };
        if !binding.exists || binding.state != DownloadState::Complete {
            let e = AppError::new(
                "not_ready",
                "该任务尚未确认完工，拒绝拉取；请等待状态变为 complete 后重试",
            );
            return Err(self.fail(e));
        }
        let pull_result = self.client.pull(&binding.remote_id, &self.inbox_dir);
        let published = match pull_result {
            Ok(p) => p,
            Err(e) => {
                self.downloads.remove(download_id);
                return Err(self.fail(e));
            }
        };
        let record = match self.finish_pull(&binding.remote_id, published) {
            Ok(r) => r,
            Err(e) => {
                self.downloads.remove(download_id);
                return Err(e);
            }
        };
        Ok(json!({
            "ok": true,
            "inbox_id": record.inbox_id,
            "download_id": download_id,
            "size_bytes": record.size_bytes,
            "sha256": record.sha256,
            "integrity_verified": true,
            "motw_verified": record.motw_verified,
            "category": category_str(record.category),
            "note": "文件已清洗文件名并禁止覆盖地落入收件箱；MCP 不返回真实文件名或路径。"
        }))
    }

    /// CLI 直连拉取：按虚拟机短 ID 拉取，完工条件仍由虚拟机端独立复核。
    pub fn pull_remote_to_inbox(&mut self, remote_id: &str) -> Result<InboxRecord, AppError> {
        if !is_valid_short_id(remote_id, "f") {
            let e = AppError::invalid("remote_id 不是有效的虚拟机文件短 ID（f-xxxxxxxx）");
            return Err(self.fail(e));
        }
        let published = match self.client.pull(remote_id, &self.inbox_dir) {
            Ok(p) => p,
            Err(e) => return Err(self.fail(e)),
        };
        self.finish_pull(remote_id, published)
    }

    pub fn op_remote_delete(&mut self, download_id: &str, confirm: bool) -> Result<Value, AppError> {
        if !is_valid_short_id(download_id, "d") {
            let e = AppError::invalid("download_id 必须来自最近一次 vmferry_downloads_list 返回的短 ID");
            return Err(self.fail(e));
        }
        if !confirm {
            let e = AppError::invalid("删除虚拟机原文件是不可逆操作，必须显式传入 confirm=true");
            return Err(self.fail(e));
        }
        let Some(binding) = self.downloads.get(download_id).cloned() else {
            let e = AppError::new("unknown_id", "未知或已过期的 download_id，请先重新调用 vmferry_downloads_list");
            return Err(self.fail(e));
        };
        if !binding.exists || binding.state != DownloadState::Complete {
            let e = AppError::new("not_ready", "只有已确认完工的文件才允许通知虚拟机删除");
            return Err(self.fail(e));
        }
        match self.client.delete(&binding.remote_id) {
            Ok(freed_bytes) => {
                self.downloads.remove(download_id);
                self.counters.deletes = self.counters.deletes.saturating_add(1);
                self.last_error_code = None;
                Ok(json!({
                    "ok": true,
                    "download_id": download_id,
                    "freed_bytes": freed_bytes,
                    "confirmed": true,
                    "note": "虚拟机端仅在下载目录内按不透明短 ID 删除了已确认完工的原文件。"
                }))
            }
            Err(e) => {
                if e.code == "not_found" || e.code == "not_complete" {
                    self.downloads.remove(download_id);
                }
                Err(self.fail(e))
            }
        }
    }

    pub fn delete_remote_direct(&mut self, remote_id: &str) -> Result<u64, AppError> {
        if !is_valid_short_id(remote_id, "f") {
            let e = AppError::invalid("remote_id 不是有效的虚拟机文件短 ID（f-xxxxxxxx）");
            return Err(self.fail(e));
        }
        match self.client.delete(remote_id) {
            Ok(freed) => {
                self.counters.deletes = self.counters.deletes.saturating_add(1);
                self.last_error_code = None;
                Ok(freed)
            }
            Err(e) => Err(self.fail(e)),
        }
    }

    // ------------------------------------------------------------------
    // 下载器窗口与 OCR
    // ------------------------------------------------------------------

    pub fn op_windows_list(&mut self) -> Result<Value, AppError> {
        let windows = match self.client.windows() {
            Ok(w) => w,
            Err(e) => return Err(self.fail(e)),
        };
        self.counters.window_lists = self.counters.window_lists.saturating_add(1);
        self.last_error_code = None;
        self.windows.clear();
        let mut out = Vec::with_capacity(windows.len());
        for (idx, w) in windows.into_iter().enumerate() {
            let id = loop {
                let candidate = random_short_id("w");
                if !self.windows.contains_key(&candidate) {
                    break candidate;
                }
            };
            let ordinal = (idx + 1) as u32;
            out.push(json!({
                "window_id": id,
                "label": format!("下载器窗口 #{ordinal}"),
                "width": w.width,
                "height": w.height,
                "minimized": w.minimized
            }));
            self.windows.insert(
                id,
                WindowBinding {
                    remote_id: w.window_id,
                    ordinal,
                    width: w.width,
                    height: w.height,
                    minimized: w.minimized,
                },
            );
        }
        Ok(json!({
            "ok": true,
            "windows": out,
            "count": self.windows.len(),
            "notes": [
                "仅枚举配置中允许的下载器进程的可见顶层窗口；不读取、不返回窗口标题。",
                "最小化窗口通常无法在不打扰用户的情况下抓取；可先在虚拟机中恢复后重新列出。"
            ]
        }))
    }

    fn do_capture_ex(
        &mut self,
        remote_id: &str,
        dedup_key: &str,
        opts: ObserveOptions<'_>,
    ) -> Result<CaptureResult, AppError> {
        let ocr_requested = opts
            .ocr
            .unwrap_or(self.config.ocr.auto_on_observe && self.config.ocr.enabled);
        let blob: CaptureBlob = match self.client.capture(remote_id) {
            Ok(b) => b,
            Err(e) => return Err(self.fail(e)),
        };
        let unchanged = opts.skip_image_if_unchanged
            && self
                .last_frame_sha256
                .get(dedup_key)
                .map(|prev| prev == &blob.sha256)
                .unwrap_or(false);
        self.last_frame_sha256
            .insert(dedup_key.to_string(), blob.sha256.clone());

        let (effective_png, eff_w, eff_h, offset) = match opts.region {
            Some((rx, ry, rw, rh)) => {
                let (cropped, cw, ch) = crop_png(&blob.png, rx, ry, rw, rh)?;
                (cropped, cw, ch, (rx as i32, ry as i32))
            }
            None => (blob.png, blob.width, blob.height, (0, 0)),
        };

        let want_boxes = opts
            .ocr_boxes
            .unwrap_or(self.config.ocr.output_format == "boxes");
        let (ocr_text, ocr_boxes) = if ocr_requested && !unchanged {
            match run_ocr_detailed(
                &self.config.ocr,
                &self.state_dir,
                &effective_png,
                want_boxes,
                offset,
            ) {
                Ok(outcome) => {
                    let filtered =
                        filter_ocr_text(&outcome.text, opts.ocr_grep, opts.ocr_max_chars);
                    (Some(filtered), outcome.boxes)
                }
                Err(e) => return Err(self.fail(e)),
            }
        } else {
            (None, Vec::new())
        };
        let include_image = if unchanged {
            false
        } else {
            opts.include_image
                .unwrap_or(!(ocr_requested && self.config.ocr.omit_image))
        };
        self.counters.captures = self.counters.captures.saturating_add(1);
        self.last_error_code = None;
        let mut obj = serde_json::Map::new();
        obj.insert("ok".into(), json!(true));
        obj.insert("width".into(), json!(eff_w));
        obj.insert("height".into(), json!(eff_h));
        obj.insert("mime".into(), json!("image/png"));
        obj.insert("bytes".into(), json!(effective_png.len()));
        obj.insert("sha256".into(), json!(blob.sha256));
        obj.insert("image_omitted".into(), json!(!include_image));
        if unchanged {
            obj.insert("unchanged".into(), json!(true));
        }
        obj.insert("ocr_requested".into(), json!(ocr_requested));
        if let Some(text) = ocr_text {
            obj.insert("ocr_text".into(), json!(text));
            obj.insert("ocr_text_is_untrusted".into(), json!(true));
        }
        if !ocr_boxes.is_empty() {
            obj.insert("ocr_box_count".into(), json!(ocr_boxes.len()));
        }
        Ok(CaptureResult {
            value: Value::Object(obj),
            png: effective_png,
            include_image,
            ocr_boxes,
        })
    }

    pub fn op_window_capture(
        &mut self,
        window_id: &str,
        ocr: bool,
    ) -> Result<CaptureResult, AppError> {
        self.op_window_capture_ex(
            window_id,
            ObserveOptions {
                ocr: Some(ocr),
                include_image: Some(true),
                ..Default::default()
            },
        )
    }

    pub fn op_window_capture_ex(
        &mut self,
        window_id: &str,
        opts: ObserveOptions<'_>,
    ) -> Result<CaptureResult, AppError> {
        if !is_valid_short_id(window_id, "w") {
            let e = AppError::invalid("window_id 必须来自最近一次 vmferry_windows_list 返回的短 ID");
            return Err(self.fail(e));
        }
        let Some(binding) = self.windows.get(window_id).cloned() else {
            let e = AppError::new("unknown_id", "未知或已过期的 window_id，请重新调用 vmferry_windows_list");
            return Err(self.fail(e));
        };
        let mut result = self.do_capture_ex(&binding.remote_id, window_id, opts)?;
        result.value["window_id"] = json!(window_id);
        let _ = (binding.ordinal, binding.width, binding.height, binding.minimized);
        Ok(result)
    }

    /// CLI：直接按虚拟机返回的窗口短 ID 抓取。
    pub fn capture_remote(&mut self, remote_window_id: &str, ocr: bool) -> Result<CaptureResult, AppError> {
        if !is_valid_short_id(remote_window_id, "w") {
            let e = AppError::invalid("window_id 不是有效的窗口短 ID（w-xxxxxxxx）");
            return Err(self.fail(e));
        }
        let mut result = self.do_capture_ex(
            remote_window_id,
            remote_window_id,
            ObserveOptions {
                ocr: Some(ocr),
                include_image: Some(true),
                ..Default::default()
            },
        )?;
        result.value["window_id"] = json!(remote_window_id);
        Ok(result)
    }

    // ------------------------------------------------------------------
    // 虚拟机桌面控制（不设应用/输入白名单；虚拟机内动作不需要确认）
    // ------------------------------------------------------------------

    fn ensure_host_control_enabled(&mut self) -> Result<(), AppError> {
        if self.config.control.enabled {
            return Ok(());
        }
        let e = AppError::new(
            "control_disabled",
            "宿主机端未启用虚拟机控制：请在 host.toml 的 [control] 中设置 enabled=true 并重新启动宿主机端；MCP 不能开启控制能力",
        );
        Err(self.fail(e))
    }

    fn next_control_frame(&mut self, remote_id: String, window_id: Option<String>) -> String {
        let now = Instant::now();
        self.control_frames
            .retain(|_, b| {
                now.saturating_duration_since(b.last_used)
                    < Duration::from_secs(crate::protocol::CONTROL_FRAME_TTL_SECS)
            });
        while self.control_frames.len() >= crate::protocol::MAX_CONTROL_FRAMES {
            let oldest = self
                .control_frames
                .iter()
                .min_by_key(|(_, b)| b.last_used)
                .map(|(id, _)| id.clone());
            match oldest {
                Some(id) => {
                    self.control_frames.remove(&id);
                }
                None => break,
            }
        }
        let id = loop {
            let candidate = random_short_id("v");
            if !self.control_frames.contains_key(&candidate) {
                break candidate;
            }
        };
        self.control_frames.insert(
            id.clone(),
            ControlFrameBinding {
                remote_id,
                window_id,
                last_used: now,
            },
        );
        id
    }

    pub fn op_vm_info(&mut self) -> Result<Value, AppError> {
        if !self.config.control.enabled {
            return Ok(json!({
                "ok": true,
                "host_enabled": false,
                "guest_enabled": null,
                "control_enabled": false,
                "policy": {
                    "input_allowlist": false,
                    "file_upload": false,
                    "vm_side_confirmation": false,
                    "host_side_confirmation": true
                },
                "note": "宿主机端未启用虚拟机控制。请本地编辑 host.toml，在 [control] 中设置 enabled=true 并重启宿主机端；MCP 不能修改该开关。"
            }));
        }
        let info = match self.client.control_capabilities() {
            Ok(info) => info,
            Err(e) => return Err(self.fail(e)),
        };
        self.last_error_code = None;
        let enabled = info.enabled;
        Ok(json!({
            "ok": true,
            "host_enabled": true,
            "guest_enabled": enabled,
            "control_enabled": enabled,
            "screen_width": info.screen_width,
            "screen_height": info.screen_height,
            "limits": {
                "max_steps": info.max_steps,
                "max_seconds": info.max_seconds,
                "max_text_bytes": info.max_text_bytes,
                "max_frames": info.max_frames,
                "frame_ttl_secs": info.frame_ttl_secs,
                "max_uia_nodes": info.max_uia_nodes
            },
            "monitors": info.monitors,
            "virtual_screen": {
                "x": info.virtual_screen_x,
                "y": info.virtual_screen_y,
                "width": info.virtual_screen_width,
                "height": info.virtual_screen_height
            },
            "capabilities": {
                "uia": true,
                "shell": true,
                "clipboard": true,
                "multi_monitor": true
            },
            "policy": {
                "input_allowlist": false,
                "file_upload": false,
                "vm_side_confirmation": false,
                "host_side_confirmation": true
            },
            "note": if enabled {
                "虚拟机控制已启用：任意可见窗口与完整虚拟桌面（所有显示器）均可观察；支持鼠标键盘、UIA 控件树与语义动作、PowerShell 命令执行、剪贴板与直接启动程序；不设应用/输入白名单，虚拟机内动作不需要二次确认。"
            } else {
                "宿主机端已启用，但虚拟机端尚未启用：请在 guest.toml 的 [control] 中设置 enabled=true 后重启虚拟机端服务。"
            }
        }))
    }

    pub fn op_vm_windows_list(&mut self) -> Result<Value, AppError> {
        self.ensure_host_control_enabled()?;
        let remote = match self.client.control_windows() {
            Ok(w) => w,
            Err(e) => return Err(self.fail(e)),
        };
        self.counters.control_window_lists =
            self.counters.control_window_lists.saturating_add(1);
        self.last_error_code = None;
        let old = std::mem::take(&mut self.control_windows);
        let mut old_by_remote: HashMap<String, (String, ControlWindowBinding)> = old
            .into_iter()
            .map(|(id, binding)| (binding.remote_id.clone(), (id, binding)))
            .collect();
        let mut used_ids: HashSet<String> =
            old_by_remote.values().map(|(id, _)| id.clone()).collect();
        let mut new_map: HashMap<String, ControlWindowBinding> = HashMap::new();
        let mut out = Vec::with_capacity(remote.len());
        for (idx, w) in remote.into_iter().enumerate() {
            let ordinal = (idx + 1) as u32;
            let (id, mut binding) = match old_by_remote.remove(&w.window_id) {
                Some((id, binding)) => (id, binding),
                None => {
                    let id = loop {
                        let candidate = random_short_id("cw");
                        if used_ids.insert(candidate.clone()) {
                            break candidate;
                        }
                    };
                    (
                        id,
                        ControlWindowBinding {
                            remote_id: w.window_id.clone(),
                            ordinal,
                            x: w.x,
                            y: w.y,
                            width: w.width,
                            height: w.height,
                            pid: w.pid,
                            minimized: w.minimized,
                            foreground: w.foreground,
                        },
                    )
                }
            };
            binding.ordinal = ordinal;
            binding.x = w.x;
            binding.y = w.y;
            binding.width = w.width;
            binding.height = w.height;
            binding.pid = w.pid;
            binding.minimized = w.minimized;
            binding.foreground = w.foreground;
            let mut item = serde_json::Map::new();
            item.insert("window_id".into(), json!(id));
            item.insert("x".into(), json!(w.x));
            item.insert("y".into(), json!(w.y));
            item.insert("width".into(), json!(w.width));
            item.insert("height".into(), json!(w.height));
            if w.pid != 0 {
                item.insert("pid".into(), json!(w.pid));
            }
            if w.minimized {
                item.insert("minimized".into(), json!(true));
            }
            if w.foreground {
                item.insert("foreground".into(), json!(true));
            }
            out.push(Value::Object(item));
            new_map.insert(id, binding);
        }
        self.control_windows = new_map;
        Ok(json!({
            "ok": true,
            "windows": out,
            "count": self.control_windows.len()
        }))
    }

    pub fn op_vm_observe(
        &mut self,
        window_id: Option<&str>,
        ocr: bool,
    ) -> Result<CaptureResult, AppError> {
        self.op_vm_observe_ex(
            window_id,
            ObserveOptions {
                ocr: Some(ocr),
                include_image: Some(true),
                ..Default::default()
            },
        )
    }

    pub fn op_vm_observe_ex(
        &mut self,
        window_id: Option<&str>,
        opts: ObserveOptions<'_>,
    ) -> Result<CaptureResult, AppError> {
        self.ensure_host_control_enabled()?;
        let (remote_window, host_window) = match window_id {
            Some(id) => {
                if !is_valid_short_id(id, "cw") {
                    let e = AppError::invalid(if is_valid_short_id(id, "w") {
                        "传入的是下载器窗口 ID（w-...）；vmferry_vm_observe 请使用 vmferry_vm_windows_list 返回的 cw-... ID"
                    } else {
                        "window_id 必须来自最近一次 vmferry_vm_windows_list 返回的短 ID（cw-...）"
                    });
                    return Err(self.fail(e));
                }
                let Some(binding) = self.control_windows.get(id).cloned() else {
                    let e = AppError::new("unknown_id", "未知或已过期的 window_id，请重新调用 vmferry_vm_windows_list");
                    return Err(self.fail(e));
                };
                (Some(binding.remote_id), Some(id.to_string()))
            }
            None => (None, None),
        };
        let ocr = opts
            .ocr
            .unwrap_or(self.config.ocr.auto_on_observe && self.config.ocr.enabled);
        if ocr && !self.config.ocr.enabled {
            let e = AppError::new(
                "ocr_disabled",
                "OCR 未启用；请先通过本地配置或 vmferry_config_update 将 ocr.enabled 设为 true",
            );
            return Err(self.fail(e));
        }
        let observation = match self
            .client
            .control_observe(remote_window.as_deref())
        {
            Ok(o) => o,
            Err(e) => return Err(self.fail(e)),
        };
        let ControlObservation { blob, meta } = observation;
        let host_frame_id = self.next_control_frame(meta.frame_id.clone(), host_window.clone());

        let dedup_key = host_window
            .as_deref()
            .unwrap_or("desktop")
            .to_string();
        let unchanged = opts.skip_image_if_unchanged
            && self
                .last_frame_sha256
                .get(&dedup_key)
                .map(|prev| prev == &blob.sha256)
                .unwrap_or(false);
        self.last_frame_sha256
            .insert(dedup_key, blob.sha256.clone());

        let (effective_png, eff_w, eff_h, offset) = match opts.region {
            Some((rx, ry, rw, rh)) => {
                let (cropped, cw, ch) = crop_png(&blob.png, rx, ry, rw, rh)?;
                (cropped, cw, ch, (rx as i32, ry as i32))
            }
            None => (blob.png, blob.width, blob.height, (0, 0)),
        };

        let want_boxes = opts
            .ocr_boxes
            .unwrap_or(self.config.ocr.output_format == "boxes");
        let (ocr_text, ocr_boxes) = if ocr && !unchanged {
            match run_ocr_detailed(
                &self.config.ocr,
                &self.state_dir,
                &effective_png,
                want_boxes,
                offset,
            ) {
                Ok(outcome) => {
                    let filtered =
                        filter_ocr_text(&outcome.text, opts.ocr_grep, opts.ocr_max_chars);
                    (Some(filtered), outcome.boxes)
                }
                Err(e) => return Err(self.fail(e)),
            }
        } else {
            (None, Vec::new())
        };
        let include_image = if unchanged {
            false
        } else {
            opts.include_image
                .unwrap_or(!(ocr && self.config.ocr.omit_image))
        };
        self.counters.control_observes = self.counters.control_observes.saturating_add(1);
        self.last_error_code = None;
        let target = if host_window.is_some() { "window" } else { "desktop" };
        let mut obj = serde_json::Map::new();
        obj.insert("ok".into(), json!(true));
        obj.insert("frame_id".into(), json!(host_frame_id));
        obj.insert("target".into(), json!(target));
        if let Some(wid) = host_window {
            obj.insert("window_id".into(), json!(wid));
        }
        obj.insert("width".into(), json!(eff_w));
        obj.insert("height".into(), json!(eff_h));
        obj.insert("origin_x".into(), json!(meta.origin_x));
        obj.insert("origin_y".into(), json!(meta.origin_y));
        obj.insert("screen_width".into(), json!(meta.screen_width));
        obj.insert("screen_height".into(), json!(meta.screen_height));
        obj.insert(
            "cursor".into(),
            json!({
                "x": meta.cursor_x,
                "y": meta.cursor_y,
                "in_frame": meta.cursor_x.is_some(),
                "visible": meta.cursor_visible
            }),
        );
        obj.insert("mime".into(), json!("image/png"));
        obj.insert("bytes".into(), json!(effective_png.len()));
        obj.insert("sha256".into(), json!(blob.sha256));
        obj.insert("image_omitted".into(), json!(!include_image));
        if unchanged {
            obj.insert("unchanged".into(), json!(true));
        }
        if let Some((rx, ry, rw, rh)) = opts.region {
            obj.insert(
                "region".into(),
                json!({"x": rx, "y": ry, "width": rw, "height": rh}),
            );
        }
        obj.insert("ocr_requested".into(), json!(ocr));
        if let Some(text) = ocr_text {
            obj.insert("ocr_text".into(), json!(text));
            obj.insert("ocr_text_is_untrusted".into(), json!(true));
        }
        if !ocr_boxes.is_empty() {
            obj.insert("ocr_box_count".into(), json!(ocr_boxes.len()));
        }
        Ok(CaptureResult {
            value: Value::Object(obj),
            png: effective_png,
            include_image,
            ocr_boxes,
        })
    }

    pub fn op_vm_act(
        &mut self,
        frame_id: &str,
        steps: Vec<ControlStep>,
    ) -> Result<Value, AppError> {
        let res = self.op_vm_act_ex(frame_id, steps, false, None, ObserveOptions::default())?;
        Ok(res.value)
    }

    pub fn op_vm_act_ex(
        &mut self,
        frame_id: &str,
        steps: Vec<ControlStep>,
        observe_after: bool,
        settle_ms: Option<u64>,
        observe_opts: ObserveOptions<'_>,
    ) -> Result<CaptureResult, AppError> {
        self.ensure_host_control_enabled()?;
        if let Err(message) = validate_control_steps(&steps) {
            let e = AppError::invalid(message);
            return Err(self.fail(e));
        }
        if !is_valid_short_id(frame_id, "v") {
            let e = AppError::invalid("frame_id 必须来自最近一次 vmferry_vm_observe 返回的短 ID（v-...）");
            return Err(self.fail(e));
        }
        let Some(binding) = self.control_frames.get(frame_id).cloned() else {
            let e = AppError::new("unknown_id", "未知或已过期的 frame_id，请重新调用 vmferry_vm_observe");
            return Err(self.fail(e));
        };
        let outcome = match self.client.control_act(&binding.remote_id, &steps) {
            Ok(outcome) => outcome,
            Err(e) => {
                self.control_frames.remove(frame_id);
                return Err(self.fail(e));
            }
        };
        if !outcome.completed {
            self.control_frames.remove(frame_id);
            return Err(self.fail(control_step_failure(&outcome)));
        }
        if let Some(entry) = self.control_frames.get_mut(frame_id) {
            entry.last_used = Instant::now();
        }
        self.counters.control_actions = self.counters.control_actions.saturating_add(1);
        self.last_error_code = None;
        let mut base = json!({
            "ok": true,
            "completed": true,
            "frame_id": frame_id,
            "applied_steps": outcome.applied_steps,
            "total_steps": outcome.total_steps
        });
        if observe_after {
            let delay = settle_ms.unwrap_or(250).min(5_000);
            if delay > 0 {
                std::thread::sleep(Duration::from_millis(delay));
            }
            let obs = self.op_vm_observe_ex(binding.window_id.as_deref(), observe_opts)?;
            if let Some(new_fid) = obs.value.get("frame_id").cloned() {
                base["new_frame_id"] = new_fid;
            }
            base["observation"] = obs.value;
            return Ok(CaptureResult {
                value: base,
                png: obs.png,
                include_image: obs.include_image,
                ocr_boxes: obs.ocr_boxes,
            });
        }
        Ok(CaptureResult {
            value: base,
            png: Vec::new(),
            include_image: false,
            ocr_boxes: Vec::new(),
        })
    }

    pub fn op_vm_launch(
        &mut self,
        program: &str,
        args: &[String],
        working_dir: Option<&str>,
    ) -> Result<Value, AppError> {
        self.op_vm_launch_ex(program, args, working_dir, None)
    }

    pub fn op_vm_launch_ex(
        &mut self,
        program: &str,
        args: &[String],
        working_dir: Option<&str>,
        wait_window_ms: Option<u64>,
    ) -> Result<Value, AppError> {
        self.ensure_host_control_enabled()?;
        if let Err(message) = validate_launch_args(program, args, working_dir) {
            let e = AppError::invalid(message);
            return Err(self.fail(e));
        }
        let pid = match self.client.control_launch(program, args, working_dir) {
            Ok(pid) => pid,
            Err(e) => return Err(self.fail(e)),
        };
        self.counters.control_launches = self.counters.control_launches.saturating_add(1);
        self.last_error_code = None;
        let mut found_window_id: Option<String> = None;
        if let Some(wait_ms) = wait_window_ms.filter(|&ms| ms > 0) {
            let deadline = Instant::now() + Duration::from_millis(wait_ms.min(10_000));
            while Instant::now() < deadline {
                if self.op_vm_windows_list().is_ok() {
                    if let Some((wid, _)) = self
                        .control_windows
                        .iter()
                        .find(|(_, b)| b.pid == pid && !b.minimized)
                        .or_else(|| self.control_windows.iter().find(|(_, b)| b.pid == pid))
                    {
                        found_window_id = Some(wid.clone());
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }
        let mut obj = serde_json::Map::new();
        obj.insert("ok".into(), json!(true));
        obj.insert("launched".into(), json!(true));
        obj.insert("pid".into(), json!(pid));
        if let Some(wid) = found_window_id {
            obj.insert("window_id".into(), json!(wid));
        }
        Ok(Value::Object(obj))
    }

    fn remote_control_window(&mut self, window_id: &str) -> Result<String, AppError> {
        if !is_valid_short_id(window_id, "cw") {
            let e = AppError::invalid(
                "window_id 必须来自最近一次 vmferry_vm_windows_list 返回的短 ID（cw-...）",
            );
            return Err(self.fail(e));
        }
        match self.control_windows.get(window_id) {
            Some(binding) => Ok(binding.remote_id.clone()),
            None => {
                let e = AppError::new(
                    "unknown_id",
                    "未知或已过期的 window_id，请重新调用 vmferry_vm_windows_list",
                );
                Err(self.fail(e))
            }
        }
    }

    pub fn op_vm_uia_tree(
        &mut self,
        window_id: &str,
        max_nodes: u32,
    ) -> Result<Value, AppError> {
        let res = self.op_vm_uia_tree_ex(
            window_id,
            UiaTreeOptions {
                max_nodes,
                ..Default::default()
            },
        )?;
        Ok(res.value)
    }

    pub fn op_vm_uia_tree_ex(
        &mut self,
        window_id: &str,
        opts: UiaTreeOptions<'_>,
    ) -> Result<UiaTreeResult, AppError> {
        self.ensure_host_control_enabled()?;
        let max_nodes = if opts.max_nodes == 0 {
            80
        } else {
            opts.max_nodes
        };
        if !(1..=MAX_UIA_NODES as u32).contains(&max_nodes) {
            let e = AppError::invalid("max_nodes 必须在 1 到 200 之间");
            return Err(self.fail(e));
        }
        let remote_window = self.remote_control_window(window_id)?;
        let (nodes, truncated, window_origin) =
            match self.client.control_uia_tree(&remote_window, max_nodes) {
                Ok(result) => result,
                Err(e) => return Err(self.fail(e)),
            };
        let origin = window_origin.or_else(|| {
            self.control_windows
                .get(window_id)
                .map(|b| [b.x, b.y])
        });
        let query_lower = opts
            .query
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(|q| q.to_ascii_lowercase());
        let type_lower = opts
            .control_type
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(|t| t.to_ascii_lowercase());

        self.uia_nodes.clear();
        let mut out = Vec::with_capacity(nodes.len());
        let mut lines = Vec::with_capacity(nodes.len() + 2);
        if let Some([ox, oy]) = origin {
            lines.push(format!("window {window_id} (origin: {ox},{oy})"));
        } else {
            lines.push(format!("window {window_id}"));
        }

        for node in nodes {
            if opts.interactive_only && node.actions.is_empty() && !node.focusable {
                continue;
            }
            if opts.visible_only && node.offscreen {
                continue;
            }
            if let Some(ref ct) = type_lower {
                if !node.control_type.to_ascii_lowercase().contains(ct) {
                    continue;
                }
            }
            if let Some(ref q) = query_lower {
                let in_name = node.name.to_ascii_lowercase().contains(q);
                let in_aid = node.automation_id.to_ascii_lowercase().contains(q);
                let in_val = node
                    .value
                    .as_deref()
                    .map(|v| v.to_ascii_lowercase().contains(q))
                    .unwrap_or(false);
                if !in_name && !in_aid && !in_val {
                    continue;
                }
            }
            let host_id = loop {
                let candidate = random_short_id("u");
                if !self.uia_nodes.contains_key(&candidate) {
                    break candidate;
                }
            };
            let (wx, wy) = match origin {
                Some([ox, oy]) => (
                    node.bounds.x.saturating_sub(ox),
                    node.bounds.y.saturating_sub(oy),
                ),
                None => (node.bounds.x, node.bounds.y),
            };
            let cx = wx.saturating_add((node.bounds.width / 2) as i32);
            let cy = wy.saturating_add((node.bounds.height / 2) as i32);

            let mut item = serde_json::Map::new();
            item.insert("node_id".into(), json!(host_id));
            item.insert("depth".into(), json!(node.depth));
            item.insert("control_type".into(), json!(node.control_type));
            if !node.name.is_empty() {
                item.insert("name".into(), json!(node.name));
            }
            if !node.automation_id.is_empty() {
                item.insert("automation_id".into(), json!(node.automation_id));
            }
            if let Some(ref v) = node.value {
                item.insert("value".into(), json!(v));
            }
            if !node.enabled {
                item.insert("enabled".into(), json!(false));
            }
            if node.offscreen {
                item.insert("offscreen".into(), json!(true));
            }
            if node.focused {
                item.insert("focused".into(), json!(true));
            }
            item.insert(
                "window_bounds".into(),
                json!([wx, wy, node.bounds.width, node.bounds.height]),
            );
            item.insert("window_center".into(), json!([cx, cy]));
            if !node.actions.is_empty() {
                item.insert("actions".into(), json!(node.actions));
            }

            let indent = "  ".repeat((node.depth as usize).min(10));
            let mut line = format!("{indent}- [{host_id}] {}", node.control_type);
            if !node.name.is_empty() {
                line.push_str(&format!(" \"{}\"", node.name.replace('\n', " ")));
            }
            if let Some(ref v) = node.value {
                line.push_str(&format!(" val=\"{}\"", v.replace('\n', " ")));
            }
            if !node.enabled {
                line.push_str(" disabled");
            }
            if node.focused {
                line.push_str(" focused");
            }
            if node.offscreen {
                line.push_str(" offscreen");
            }
            line.push_str(&format!(" @({cx},{cy})"));
            if !node.actions.is_empty() {
                line.push_str(&format!(" [{}]", node.actions.join(",")));
            }
            lines.push(line);

            out.push(Value::Object(item));
            self.uia_nodes.insert(
                host_id,
                UiaNodeBinding {
                    remote_id: node.node_id,
                    window_id: window_id.to_string(),
                    last_used: Instant::now(),
                },
            );
        }
        self.counters.control_uia_trees = self.counters.control_uia_trees.saturating_add(1);
        self.last_error_code = None;
        let compact_tree = wrap_untrusted(&lines.join("\n"));
        let mut root = serde_json::Map::new();
        root.insert("ok".into(), json!(true));
        root.insert("window_id".into(), json!(window_id));
        if let Some([ox, oy]) = origin {
            root.insert("window_origin".into(), json!([ox, oy]));
        }
        root.insert("nodes".into(), Value::Array(out));
        root.insert("count".into(), json!(self.uia_nodes.len()));
        root.insert("truncated".into(), json!(truncated));
        root.insert("content_is_untrusted".into(), json!(true));
        Ok(UiaTreeResult {
            value: Value::Object(root),
            compact_tree,
        })
    }

    pub fn op_vm_uia_act(
        &mut self,
        node_id: &str,
        operation: UiaAction,
        value: Option<&str>,
    ) -> Result<Value, AppError> {
        self.ensure_host_control_enabled()?;
        if !is_valid_short_id(node_id, "u") {
            let e = AppError::invalid(
                "node_id 必须来自最近一次 vmferry_vm_uia_tree 返回的短 ID（u-...）",
            );
            return Err(self.fail(e));
        }
        if let Err(message) = validate_uia_act(operation, value) {
            let e = AppError::invalid(message);
            return Err(self.fail(e));
        }
        let Some(binding) = self.uia_nodes.get(node_id).cloned() else {
            let e = AppError::new(
                "unknown_id",
                "未知或已过期的 node_id，请重新调用 vmferry_vm_uia_tree",
            );
            return Err(self.fail(e));
        };
        if let Err(e) = self.client.control_uia_act(&binding.remote_id, operation, value) {
            if matches!(
                e.code,
                "uia_node_not_found" | "window_not_found" | "window_unavailable"
            ) {
                self.uia_nodes.remove(node_id);
            }
            return Err(self.fail(e));
        }
        if let Some(entry) = self.uia_nodes.get_mut(node_id) {
            entry.last_used = Instant::now();
        }
        self.counters.control_uia_actions = self.counters.control_uia_actions.saturating_add(1);
        self.last_error_code = None;
        Ok(json!({
            "ok": true,
            "node_id": node_id,
            "action": operation.as_str(),
            "window_id": binding.window_id
        }))
    }

    pub fn op_vm_shell(
        &mut self,
        command: &str,
        working_dir: Option<&str>,
        timeout_ms: Option<u32>,
    ) -> Result<Value, AppError> {
        self.ensure_host_control_enabled()?;
        if let Err(message) = validate_shell_args(command, working_dir, timeout_ms) {
            let e = AppError::invalid(message);
            return Err(self.fail(e));
        }
        let output = match self.client.control_shell(command, working_dir, timeout_ms) {
            Ok(output) => output,
            Err(e) => return Err(self.fail(e)),
        };
        let stdout = sanitize_untrusted_text(&output.stdout, MAX_SHELL_OUTPUT_CHARS);
        let stderr = sanitize_untrusted_text(&output.stderr, MAX_SHELL_OUTPUT_CHARS);
        self.counters.control_shells = self.counters.control_shells.saturating_add(1);
        self.last_error_code = None;
        Ok(json!({
            "ok": true,
            "exit_code": output.exit_code,
            "timed_out": output.timed_out,
            "truncated": output.truncated,
            "duration_ms": output.duration_ms,
            "stdout": stdout,
            "stderr": stderr,
            "output_is_untrusted": true
        }))
    }

    pub fn op_vm_clipboard_get(&mut self) -> Result<Value, AppError> {
        self.ensure_host_control_enabled()?;
        let (raw, truncated) = match self.client.control_clipboard_get() {
            Ok(result) => result,
            Err(e) => return Err(self.fail(e)),
        };
        let text = sanitize_untrusted_text(&raw, MAX_CLIPBOARD_GET_CHARS);
        let changed = text != raw;
        self.counters.control_clipboard_gets = self.counters.control_clipboard_gets.saturating_add(1);
        self.last_error_code = None;
        Ok(json!({
            "ok": true,
            "text": text,
            "truncated": truncated || changed,
            "content_is_untrusted": true
        }))
    }

    pub fn op_vm_clipboard_set(&mut self, text: &str) -> Result<Value, AppError> {
        self.ensure_host_control_enabled()?;
        if let Err(message) = validate_clipboard_set(text) {
            let e = AppError::invalid(message);
            return Err(self.fail(e));
        }
        let chars = match self.client.control_clipboard_set(text) {
            Ok(chars) => chars,
            Err(e) => return Err(self.fail(e)),
        };
        self.counters.control_clipboard_sets = self.counters.control_clipboard_sets.saturating_add(1);
        self.last_error_code = None;
        Ok(json!({
            "ok": true,
            "set": true,
            "chars": chars
        }))
    }

    pub fn cli_control_uia_tree(
        &mut self,
        remote_window_id: &str,
        max_nodes: u32,
    ) -> Result<(Vec<UiaNodeInfo>, bool), AppError> {
        self.ensure_host_control_enabled()?;
        match self.client.control_uia_tree(remote_window_id, max_nodes) {
            Ok((nodes, truncated, _origin)) => {
                self.counters.control_uia_trees =
                    self.counters.control_uia_trees.saturating_add(1);
                self.last_error_code = None;
                Ok((nodes, truncated))
            }
            Err(e) => Err(self.fail(e)),
        }
    }

    pub fn cli_control_uia_act(
        &mut self,
        remote_node_id: &str,
        operation: UiaAction,
        value: Option<&str>,
    ) -> Result<(), AppError> {
        self.ensure_host_control_enabled()?;
        match self
            .client
            .control_uia_act(remote_node_id, operation, value)
        {
            Ok(()) => {
                self.counters.control_uia_actions =
                    self.counters.control_uia_actions.saturating_add(1);
                self.last_error_code = None;
                Ok(())
            }
            Err(e) => Err(self.fail(e)),
        }
    }

    pub fn cli_control_shell(
        &mut self,
        command: &str,
        working_dir: Option<&str>,
        timeout_ms: Option<u32>,
    ) -> Result<ShellOutput, AppError> {
        self.ensure_host_control_enabled()?;
        match self.client.control_shell(command, working_dir, timeout_ms) {
            Ok(output) => {
                self.counters.control_shells = self.counters.control_shells.saturating_add(1);
                self.last_error_code = None;
                Ok(output)
            }
            Err(e) => Err(self.fail(e)),
        }
    }

    pub fn cli_control_clipboard_get(&mut self) -> Result<(String, bool), AppError> {
        self.ensure_host_control_enabled()?;
        match self.client.control_clipboard_get() {
            Ok(result) => {
                self.counters.control_clipboard_gets =
                    self.counters.control_clipboard_gets.saturating_add(1);
                self.last_error_code = None;
                Ok(result)
            }
            Err(e) => Err(self.fail(e)),
        }
    }

    pub fn cli_control_clipboard_set(&mut self, text: &str) -> Result<u32, AppError> {
        self.ensure_host_control_enabled()?;
        match self.client.control_clipboard_set(text) {
            Ok(chars) => {
                self.counters.control_clipboard_sets =
                    self.counters.control_clipboard_sets.saturating_add(1);
                self.last_error_code = None;
                Ok(chars)
            }
            Err(e) => Err(self.fail(e)),
        }
    }

    pub fn cli_control_info(&mut self) -> Result<ControlInfo, AppError> {
        self.ensure_host_control_enabled()?;
        match self.client.control_capabilities() {
            Ok(info) => {
                self.last_error_code = None;
                Ok(info)
            }
            Err(e) => Err(self.fail(e)),
        }
    }

    pub fn cli_control_windows(&mut self) -> Result<Vec<ControlWindowInfo>, AppError> {
        self.ensure_host_control_enabled()?;
        match self.client.control_windows() {
            Ok(w) => {
                self.counters.control_window_lists =
                    self.counters.control_window_lists.saturating_add(1);
                self.last_error_code = None;
                Ok(w)
            }
            Err(e) => Err(self.fail(e)),
        }
    }

    pub fn cli_control_observe(
        &mut self,
        remote_window_id: Option<&str>,
        ocr: bool,
    ) -> Result<(ControlObservation, Option<String>), AppError> {
        self.ensure_host_control_enabled()?;
        if ocr && !self.config.ocr.enabled {
            let e = AppError::new("ocr_disabled", "OCR 未启用；请先启用 ocr.enabled");
            return Err(self.fail(e));
        }
        let observation = match self.client.control_observe(remote_window_id) {
            Ok(o) => o,
            Err(e) => return Err(self.fail(e)),
        };
        let ocr_text = if ocr {
            match run_ocr(&self.config.ocr, &self.state_dir, &observation.blob.png) {
                Ok(text) => Some(text),
                Err(e) => return Err(self.fail(e)),
            }
        } else {
            None
        };
        self.counters.control_observes = self.counters.control_observes.saturating_add(1);
        self.last_error_code = None;
        Ok((observation, ocr_text))
    }

    pub fn cli_control_act(
        &mut self,
        remote_frame_id: &str,
        steps: &[ControlStep],
    ) -> Result<ActOutcome, AppError> {
        self.ensure_host_control_enabled()?;
        if let Err(message) = validate_control_steps(steps) {
            let e = AppError::invalid(message);
            return Err(self.fail(e));
        }
        let outcome = match self.client.control_act(remote_frame_id, steps) {
            Ok(outcome) => outcome,
            Err(e) => return Err(self.fail(e)),
        };
        if !outcome.completed {
            return Err(self.fail(control_step_failure(&outcome)));
        }
        self.counters.control_actions = self.counters.control_actions.saturating_add(1);
        self.last_error_code = None;
        Ok(outcome)
    }

    pub fn cli_control_launch(
        &mut self,
        program: &str,
        args: &[String],
        working_dir: Option<&str>,
    ) -> Result<u32, AppError> {
        self.ensure_host_control_enabled()?;
        if let Err(message) = validate_launch_args(program, args, working_dir) {
            let e = AppError::invalid(message);
            return Err(self.fail(e));
        }
        match self.client.control_launch(program, args, working_dir) {
            Ok(pid) => {
                self.counters.control_launches =
                    self.counters.control_launches.saturating_add(1);
                self.last_error_code = None;
                Ok(pid)
            }
            Err(e) => Err(self.fail(e)),
        }
    }

    // ------------------------------------------------------------------
    // 收件箱与 CLI 辅助
    // ------------------------------------------------------------------

    pub fn op_inbox_list(&self) -> Value {
        let entries: Vec<Value> = self
            .ledger
            .iter()
            .map(|r| {
                json!({
                    "inbox_id": r.inbox_id,
                    "size_bytes": r.size_bytes,
                    "sha256": r.sha256,
                    "motw_verified": r.motw_verified,
                    "category": category_str(r.category),
                    "created_unix_ms": r.created_unix_ms
                })
            })
            .collect();
        json!({
            "ok": true,
            "count": entries.len(),
            "entries": entries,
            "note": "收件箱条目只以不透明 inbox_id 暴露；物理文件名与路径只能由操作者在本地 CLI 用 --reveal 查看。"
        })
    }

    pub fn inbox_path_for_cli(&self, inbox_id: &str) -> Result<PathBuf, AppError> {
        if !is_valid_short_id(inbox_id, "i") {
            return Err(AppError::invalid("inbox_id 格式无效（应为 i-xxxxxxxx）"));
        }
        let record = self
            .ledger
            .iter()
            .find(|r| r.inbox_id == inbox_id)
            .ok_or_else(|| AppError::new("unknown_id", "本地台账中不存在该 inbox_id"))?;
        Ok(resolve_record_path(&self.inbox_dir, record)?)
    }

    /// CLI 列举原始任务：使用虚拟机短 ID，可按 --reveal 显示清洗后的名称。
    pub fn cli_downloads(&mut self) -> Result<(MonitorSnapshot, Vec<CliDownloadRow>), AppError> {
        let snapshot = match self.client.list() {
            Ok(s) => s,
            Err(e) => return Err(self.fail(e)),
        };
        self.counters.lists = self.counters.lists.saturating_add(1);
        self.last_error_code = None;
        let rows = snapshot
            .tasks
            .iter()
            .map(|t: &RemoteTask| CliDownloadRow {
                remote_id: t.remote_id.clone(),
                name: sanitize_filename(&t.name, HOST_MAX_FILENAME_CHARS),
                state: t.state,
                category: t.category,
                exists: t.exists,
                has_active_marker: t.has_active_marker,
                size_bytes: t.size_bytes,
                quiet_secs: t.quiet_secs,
                stalled: t.stalled,
                reason: t.reason,
            })
            .collect();
        Ok((snapshot, rows))
    }

    pub fn cli_windows(&mut self) -> Result<Vec<crate::protocol::WindowInfo>, AppError> {
        match self.client.windows() {
            Ok(w) => {
                self.counters.window_lists = self.counters.window_lists.saturating_add(1);
                self.last_error_code = None;
                Ok(w)
            }
            Err(e) => Err(self.fail(e)),
        }
    }

    pub fn cli_inbox_records(&self) -> &[InboxRecord] {
        &self.ledger
    }

    pub fn cli_inbox_path(&self, record: &InboxRecord) -> Result<PathBuf, AppError> {
        resolve_record_path(&self.inbox_dir, record)
    }

    pub fn inbox_dir(&self) -> &Path {
        &self.inbox_dir
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn now_unix_ms() -> u64 {
        now_unix_ms()
    }
}
