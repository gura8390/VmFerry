//! 虚拟机端 TCP 服务与请求处理。

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::config::{is_reparse_attrs, prepare_guest_root, GuestConfig};
use crate::crypto::{guest_handshake, SecureStream};
use crate::error::AppError;
use crate::protocol::{
    shell_wire_timeout_ms, BlobBegin, BlobEnd, ControlAction, DownloadState, ErrorCode,
    ErrorPayload, FileBegin, FileEnd, FrameKind, GuestRequest, GuestResponse, ObserveMeta,
    WindowInfo, MAX_CHUNK_PLAINTEXT, MAX_CONTROL_PLAINTEXT, MAX_REQUEST_JSON, PROTOCOL_VERSION,
};
use crate::sanitize::{
    is_valid_downloader_name, is_valid_short_id, random_short_id, truncate_chars, validate_link,
};
use crate::win::capture::{capture_png, list_allowed_windows};
use crate::win::watcher::start_directory_watcher;
use crate::{sanitize, VERSION};

use super::control::ControlEngine;
use super::monitor::MonitorTracker;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const IO_TIMEOUT: Duration = Duration::from_secs(30);
const CREATE_NO_WINDOW_FLAG: u32 = 0x0800_0000;

#[derive(Debug, Clone)]
struct WindowRef {
    hwnd: usize,
    pid: u32,
}

pub struct GuestState {
    cfg: GuestConfig,
    root: PathBuf,
    guest_private: [u8; 32],
    host_public: [u8; 32],
    allowed_processes: Vec<String>,
    monitor: Mutex<MonitorTracker>,
    window_index: Mutex<HashMap<String, WindowRef>>,
    control: ControlEngine,
}

pub struct GuestServer {
    state: Arc<GuestState>,
    listener: TcpListener,
    local_addr: SocketAddr,
    max_connections: usize,
}

impl GuestServer {
    /// 校验配置、规范化下载根目录、启动目录监听并绑定 TCP 地址。
    pub fn bind(cfg: GuestConfig) -> Result<Self, AppError> {
        // 统一物理像素坐标：GDI 截图、窗口矩形与 SendInput 绝对坐标。
        crate::win::desktop::set_dpi_awareness();
        cfg.validate(true)?;
        let root = prepare_guest_root(&cfg)?;
        let guest_private = cfg.guest_private_bytes()?;
        let host_public = cfg.host_public_bytes()?;
        let allowed_processes = cfg.allowed_process_names();
        let (activity, watcher_active) = match start_directory_watcher(&root) {
            Ok(pair) => pair,
            Err(e) => {
                return Err(AppError::config(format!(
                    "无法启动下载目录事件监听：{}",
                    e.kind()
                )))
            }
        };
        // 等待监听线程真正就绪；若线程启动即失败则拒绝提供“可完工”的假象。
        let ready_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !watcher_active.load(Ordering::SeqCst) {
            if std::time::Instant::now() >= ready_deadline {
                return Err(AppError::config("下载目录事件监听线程未能在限定时间内就绪"));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let monitor = MonitorTracker::new(
            root.clone(),
            &cfg,
            activity,
            Arc::clone(&watcher_active),
        );
        let addr = cfg.listen_socket_addr()?;
        let listener = TcpListener::bind(addr)
            .map_err(|e| AppError::config(format!("无法监听 {addr}：{}", e.kind())))?;
        let local_addr = listener
            .local_addr()
            .map_err(|e| AppError::config(format!("无法读取监听地址：{}", e.kind())))?;
        let max_connections = cfg.max_connections;
        let control = ControlEngine::new(&cfg);
        let state = Arc::new(GuestState {
            cfg,
            root,
            guest_private,
            host_public,
            allowed_processes,
            monitor: Mutex::new(monitor),
            window_index: Mutex::new(HashMap::new()),
            control,
        });
        Ok(Self {
            state,
            listener,
            local_addr,
            max_connections,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// 阻塞运行。`shutdown` 仅用于测试：置位后连接一次监听端口即可让循环退出。
    pub fn serve(self, shutdown: Option<Arc<AtomicBool>>) {
        let active = Arc::new(AtomicUsize::new(0));
        eprintln!(
            "[vmferry-guest] 已启动，监听 {}，下载目录受限于配置的下载根目录",
            self.local_addr
        );
        loop {
            if shutdown
                .as_ref()
                .map(|s| s.load(Ordering::SeqCst))
                .unwrap_or(false)
            {
                break;
            }
            match self.listener.accept() {
                Ok((stream, _peer)) => {
                    let prev = active.fetch_add(1, Ordering::SeqCst);
                    if prev >= self.max_connections {
                        active.fetch_sub(1, Ordering::SeqCst);
                        eprintln!("[vmferry-guest] 并发连接数达到上限，已拒绝新连接");
                        drop(stream);
                        continue;
                    }
                    let state = Arc::clone(&self.state);
                    let active_thread = Arc::clone(&active);
                    let spawn = std::thread::Builder::new()
                        .name("vmferry-conn".to_string())
                        .stack_size(512 * 1024)
                        .spawn(move || {
                            handle_connection(&state, stream);
                            active_thread.fetch_sub(1, Ordering::SeqCst);
                        });
                    if spawn.is_err() {
                        active.fetch_sub(1, Ordering::SeqCst);
                        eprintln!("[vmferry-guest] 无法创建工作线程");
                    }
                }
                Err(e) => {
                    if shutdown
                        .as_ref()
                        .map(|s| s.load(Ordering::SeqCst))
                        .unwrap_or(false)
                    {
                        break;
                    }
                    eprintln!("[vmferry-guest] 接受连接失败：{}", e.kind());
                    // 避免监听套接字持续出错（如句柄/资源耗尽）时无间隔空转刷日志。
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }
}

fn handle_connection(state: &GuestState, stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));
    let mut secure = match guest_handshake(stream, &state.guest_private, &state.host_public) {
        Ok(s) => s,
        Err(_) => {
            // 未通过双向认证的连接不留任何应用层信息。
            return;
        }
    };
    let _ = secure.set_timeouts(Some(IO_TIMEOUT), Some(IO_TIMEOUT));
    let frame = match secure.recv_frame() {
        Ok(f) => f,
        Err(_) => return,
    };
    let req_id = frame.request_id;
    if frame.kind != FrameKind::ControlJson
        || req_id == 0
        || frame.seq != 0
        || frame.payload.len() > MAX_REQUEST_JSON
    {
        let _ = send_error(&mut secure, req_id, ErrorCode::BadRequest);
        return;
    }
    let request: GuestRequest = match serde_json::from_slice(&frame.payload) {
        Ok(r) => r,
        Err(_) => {
            let _ = send_error(&mut secure, req_id, ErrorCode::BadRequest);
            return;
        }
    };
    // Shell / Act / WaitDownloads 超时可能超过通用连接读写超时，按请求动态放宽。
    match &request {
        GuestRequest::Control {
            action: ControlAction::Shell { timeout_ms, .. },
        } => {
            let io = Duration::from_millis(u64::from(shell_wire_timeout_ms(*timeout_ms)))
                .max(IO_TIMEOUT);
            let _ = secure.set_timeouts(Some(io), Some(io));
        }
        GuestRequest::Control {
            action: ControlAction::Act { steps, .. },
        } => {
            let io = Duration::from_millis(u64::from(
                crate::protocol::act_wire_timeout_ms(steps),
            ))
            .max(IO_TIMEOUT);
            let _ = secure.set_timeouts(Some(io), Some(io));
        }
        GuestRequest::WaitDownloads { timeout_secs, .. } => {
            let io = Duration::from_millis(u64::from(
                crate::protocol::wait_downloads_wire_timeout_ms(*timeout_secs),
            ))
            .max(IO_TIMEOUT);
            let _ = secure.set_timeouts(Some(io), Some(io));
        }
        _ => {}
    }
    let result = dispatch(state, &mut secure, req_id, request);
    if let Err(code) = result {
        let _ = send_error(&mut secure, req_id, code);
    }
}

fn dispatch(
    state: &GuestState,
    secure: &mut SecureStream,
    req_id: u32,
    request: GuestRequest,
) -> Result<(), ErrorCode> {
    match request {
        GuestRequest::Ping {} => {
            let response = GuestResponse::Pong {
                service_version: VERSION.to_string(),
                protocol_version: u16::from(PROTOCOL_VERSION),
            };
            send_control(secure, req_id, &response)
        }
        GuestRequest::List {} => handle_list(state, secure, req_id),
        GuestRequest::WaitDownloads {
            timeout_secs,
            target_file_id,
        } => handle_wait_downloads(state, secure, req_id, timeout_secs, target_file_id.as_deref()),
        GuestRequest::Submit { url, downloader } => {
            handle_submit(state, secure, req_id, &url, downloader.as_deref())
        }
        GuestRequest::Pull { file_id } => handle_pull(state, secure, req_id, &file_id),
        GuestRequest::Delete { file_id } => handle_delete(state, secure, req_id, &file_id),
        GuestRequest::Windows {} => handle_windows(state, secure, req_id),
        GuestRequest::Capture { window_id } => handle_capture(state, secure, req_id, &window_id),
        GuestRequest::Control { action } => handle_control(state, secure, req_id, action),
    }
}

fn handle_control(
    state: &GuestState,
    secure: &mut SecureStream,
    req_id: u32,
    action: ControlAction,
) -> Result<(), ErrorCode> {
    match action {
        ControlAction::Capabilities {} => send_control(
            secure,
            req_id,
            &GuestResponse::ControlInfo {
                info: state.control.info(),
            },
        ),
        ControlAction::Windows {} => {
            let windows = state.control.windows()?;
            send_control(secure, req_id, &GuestResponse::ControlWindows { windows })
        }
        ControlAction::Observe { window_id } => {
            let observation = state.control.observe(window_id.as_deref())?;
            send_png_blob(
                secure,
                req_id,
                &observation.png,
                observation.width,
                observation.height,
                Some(observation.meta),
            )
        }
        ControlAction::Act { frame_id, steps } => {
            let outcome = state.control.act(&frame_id, &steps)?;
            send_control(secure, req_id, &GuestResponse::ControlAct { outcome })
        }
        ControlAction::Launch {
            program,
            args,
            working_dir,
        } => {
            let pid = state
                .control
                .launch(&program, &args, working_dir.as_deref())?;
            send_control(secure, req_id, &GuestResponse::ControlLaunched { pid })
        }
        ControlAction::UiaTree {
            window_id,
            max_nodes,
        } => {
            let (mut nodes, mut truncated, window_origin) =
                state.control.uia_tree(&window_id, max_nodes)?;
            loop {
                let response = GuestResponse::ControlUiaTree {
                    nodes: nodes.clone(),
                    truncated,
                    window_origin: Some(window_origin),
                };
                let bytes = serde_json::to_vec(&response).map_err(|_| ErrorCode::Internal)?;
                if bytes.len() <= MAX_CONTROL_PLAINTEXT {
                    return send_raw_control(secure, req_id, &bytes);
                }
                if nodes.is_empty() {
                    return Err(ErrorCode::TooLarge);
                }
                let new_len = nodes.len() / 2;
                nodes.truncate(new_len);
                truncated = true;
            }
        }
        ControlAction::UiaAct {
            node_id,
            operation,
            value,
        } => {
            state
                .control
                .uia_act(&node_id, operation, value.as_deref())?;
            send_control(
                secure,
                req_id,
                &GuestResponse::ControlUiaAct { operation },
            )
        }
        ControlAction::Shell {
            command,
            working_dir,
            timeout_ms,
        } => {
            let output = state
                .control
                .shell(&command, working_dir.as_deref(), timeout_ms)?;
            send_control(secure, req_id, &GuestResponse::ControlShell { output })
        }
        ControlAction::ClipboardGet {} => {
            let (text, truncated) = state.control.clipboard_get()?;
            send_control(
                secure,
                req_id,
                &GuestResponse::ControlClipboard { text, truncated },
            )
        }
        ControlAction::ClipboardSet { text } => {
            let chars = state.control.clipboard_set(&text)?;
            send_control(secure, req_id, &GuestResponse::ControlClipboardSet { chars })
        }
    }
}

fn send_control(
    secure: &mut SecureStream,
    req_id: u32,
    response: &GuestResponse,
) -> Result<(), ErrorCode> {
    let bytes = serde_json::to_vec(response).map_err(|_| ErrorCode::Internal)?;
    if bytes.len() > MAX_CONTROL_PLAINTEXT {
        return Err(ErrorCode::TooLarge);
    }
    secure
        .send_frame(FrameKind::ControlJson, req_id, 0, &bytes)
        .map_err(|_| ErrorCode::IoError)
}

fn send_raw_control(secure: &mut SecureStream, req_id: u32, bytes: &[u8]) -> Result<(), ErrorCode> {
    if bytes.len() > MAX_CONTROL_PLAINTEXT {
        return Err(ErrorCode::TooLarge);
    }
    secure
        .send_frame(FrameKind::ControlJson, req_id, 0, bytes)
        .map_err(|_| ErrorCode::IoError)
}

fn send_error(secure: &mut SecureStream, req_id: u32, code: ErrorCode) -> Result<(), ErrorCode> {
    let payload = ErrorPayload {
        code,
        detail: String::new(),
    };
    let bytes = serde_json::to_vec(&payload).map_err(|_| ErrorCode::Internal)?;
    secure
        .send_frame(FrameKind::Error, req_id, 0, &bytes)
        .map_err(|_| ErrorCode::IoError)
}

fn handle_list(
    state: &GuestState,
    secure: &mut SecureStream,
    req_id: u32,
) -> Result<(), ErrorCode> {
    let computed = {
        let mut monitor = state.monitor.lock().map_err(|_| ErrorCode::Internal)?;
        monitor.compute(None)
    };
    send_snapshot_truncated(secure, req_id, computed.snapshot)
}

fn send_snapshot_truncated(
    secure: &mut SecureStream,
    req_id: u32,
    mut snapshot: crate::protocol::MonitorSnapshot,
) -> Result<(), ErrorCode> {
    loop {
        let response = GuestResponse::List {
            snapshot: snapshot.clone(),
        };
        let bytes = serde_json::to_vec(&response).map_err(|_| ErrorCode::Internal)?;
        if bytes.len() <= MAX_CONTROL_PLAINTEXT {
            return send_raw_control(secure, req_id, &bytes);
        }
        if snapshot.tasks.is_empty() {
            return Err(ErrorCode::TooLarge);
        }
        let new_len = snapshot.tasks.len() / 2;
        snapshot.tasks.truncate(new_len);
        snapshot.truncated = true;
    }
}

fn handle_wait_downloads(
    state: &GuestState,
    secure: &mut SecureStream,
    req_id: u32,
    timeout_secs: u64,
    target_file_id: Option<&str>,
) -> Result<(), ErrorCode> {
    if let Some(id) = target_file_id {
        if !is_valid_short_id(id, "f") {
            return Err(ErrorCode::BadRequest);
        }
    }
    let capped_secs = timeout_secs.clamp(1, crate::protocol::MAX_WAIT_DOWNLOADS_SECS);
    let deadline = std::time::Instant::now() + Duration::from_secs(capped_secs);
    let initial = {
        let mut monitor = state.monitor.lock().map_err(|_| ErrorCode::Internal)?;
        monitor.compute(None).snapshot
    };
    // 环境硬阻断或目标已完工/已卡住时立即返回，不白等。
    let env_blocked =
        !initial.watcher_active || initial.scan_truncated || !initial.process_monitoring_configured;
    if env_blocked {
        return send_snapshot_truncated(secure, req_id, initial);
    }
    if let Some(target) = target_file_id {
        if let Some(t) = initial.tasks.iter().find(|t| t.remote_id == target) {
            if t.state == crate::protocol::DownloadState::Complete || t.stalled {
                return send_snapshot_truncated(secure, req_id, initial);
            }
        } else {
            return send_snapshot_truncated(secure, req_id, initial);
        }
    }
    let baseline: Vec<(String, crate::protocol::DownloadState, bool)> = initial
        .tasks
        .iter()
        .map(|t| (t.remote_id.clone(), t.state, t.stalled))
        .collect();

    let mut latest = initial;
    while std::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        std::thread::sleep(remaining.min(Duration::from_millis(500)));
        latest = {
            let mut monitor = state.monitor.lock().map_err(|_| ErrorCode::Internal)?;
            monitor.compute(None).snapshot
        };
        if !latest.watcher_active || latest.scan_truncated || !latest.process_monitoring_configured {
            break;
        }
        if let Some(target) = target_file_id {
            match latest.tasks.iter().find(|t| t.remote_id == target) {
                Some(t) if t.state == crate::protocol::DownloadState::Complete || t.stalled => {
                    break;
                }
                None => break,
                _ => {}
            }
        } else {
            let current: Vec<(String, crate::protocol::DownloadState, bool)> = latest
                .tasks
                .iter()
                .map(|t| (t.remote_id.clone(), t.state, t.stalled))
                .collect();
            if current != baseline {
                break;
            }
        }
    }
    send_snapshot_truncated(secure, req_id, latest)
}

fn handle_submit(
    state: &GuestState,
    secure: &mut SecureStream,
    req_id: u32,
    url: &str,
    requested: Option<&str>,
) -> Result<(), ErrorCode> {
    let scheme = validate_link(url, state.cfg.max_url_bytes).map_err(|_| ErrorCode::InvalidUrl)?;
    let selected = if let Some(name) = requested {
        if !is_valid_downloader_name(name) {
            return Err(ErrorCode::BadRequest);
        }
        let d = state
            .cfg
            .downloaders
            .iter()
            .find(|d| d.name == name)
            .ok_or(ErrorCode::DownloaderNotFound)?;
        if !d.protocols.iter().any(|p| p == &scheme) {
            return Err(ErrorCode::SchemeNotAllowed);
        }
        d
    } else {
        let default_match = state
            .cfg
            .default_downloader
            .as_ref()
            .and_then(|name| state.cfg.downloaders.iter().find(|d| &d.name == name))
            .filter(|d| d.protocols.iter().any(|p| p == &scheme));
        match default_match {
            Some(d) => d,
            None => state
                .cfg
                .downloaders
                .iter()
                .find(|d| d.protocols.iter().any(|p| p == &scheme))
                .ok_or(ErrorCode::NoDownloaderForScheme)?,
        }
    };
    // 不经过 shell；链接作为单独一个参数传递，固定参数来自本地可信配置。
    let _child = Command::new(&selected.program)
        .args(&selected.args)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW_FLAG)
        .spawn()
        .map_err(|_| ErrorCode::LaunchFailed)?;
    let link_hash = sanitize::sha256_hex(url.as_bytes());
    send_control(
        secure,
        req_id,
        &GuestResponse::Submit {
            accepted: true,
            downloader: selected.name.clone(),
            link_sha256: link_hash,
        },
    )
}

fn resolve_confined(root: &Path, rel: &Path) -> Result<PathBuf, ErrorCode> {
    if rel.as_os_str().is_empty()
        || rel.is_absolute()
        || rel
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(ErrorCode::PathDenied);
    }
    let joined = root.join(rel);
    let meta = fs::symlink_metadata(&joined).map_err(|_| ErrorCode::NotFound)?;
    if !meta.is_file() || meta.file_type().is_symlink() || is_reparse_attrs(&meta) {
        return Err(ErrorCode::PathDenied);
    }
    let canonical = fs::canonicalize(&joined).map_err(|_| ErrorCode::NotFound)?;
    if !canonical.starts_with(root) {
        return Err(ErrorCode::PathDenied);
    }
    let meta2 = fs::symlink_metadata(&canonical).map_err(|_| ErrorCode::NotFound)?;
    if !meta2.is_file() || meta2.file_type().is_symlink() || is_reparse_attrs(&meta2) {
        return Err(ErrorCode::PathDenied);
    }
    Ok(canonical)
}

fn handle_pull(
    state: &GuestState,
    secure: &mut SecureStream,
    req_id: u32,
    file_id: &str,
) -> Result<(), ErrorCode> {
    if !is_valid_short_id(file_id, "f") {
        return Err(ErrorCode::BadRequest);
    }
    let (computed, rel_path) = {
        let mut monitor = state.monitor.lock().map_err(|_| ErrorCode::Internal)?;
        let mut computed = monitor.compute(None);
        let task = computed
            .snapshot
            .tasks
            .iter()
            .find(|t| t.remote_id == file_id)
            .ok_or(ErrorCode::NotFound)?;
        if !computed.snapshot.watcher_active
            || computed.snapshot.scan_truncated
            || task.state != DownloadState::Complete
            || !task.exists
            || task.has_active_marker
        {
            return Err(ErrorCode::NotComplete);
        }
        let rel = computed
            .paths_by_id
            .remove(file_id)
            .ok_or(ErrorCode::NotFound)?;
        (computed, rel)
    };
    let _ = computed;
    let canonical = resolve_confined(&state.root, &rel_path)?;
    let mut file = File::open(&canonical).map_err(|_| ErrorCode::IoError)?;
    let meta = file.metadata().map_err(|_| ErrorCode::IoError)?;
    if !meta.is_file() {
        return Err(ErrorCode::PathDenied);
    }
    let total = meta.len();
    let modified_unix_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0);
    let mut hasher = Sha256::new();
    // 读取缓冲区不得超过单个 FileChunk 帧的明文负载上限。
    let mut buf = vec![0u8; MAX_CHUNK_PLAINTEXT];
    let mut hashed = 0u64;
    loop {
        let n = file.read(&mut buf).map_err(|_| ErrorCode::IoError)?;
        if n == 0 {
            break;
        }
        hashed = hashed.saturating_add(n as u64);
        hasher.update(&buf[..n]);
    }
    let digest = hex::encode(hasher.finalize());
    file.seek(SeekFrom::Start(0))
        .map_err(|_| ErrorCode::IoError)?;

    let display_name = canonical
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let begin = FileBegin {
        name: truncate_chars(&display_name, 512),
        size: total,
        sha256: digest.clone(),
        modified_unix_ms,
    };
    let begin_bytes = serde_json::to_vec(&begin).map_err(|_| ErrorCode::Internal)?;
    if begin_bytes.len() > crate::protocol::MAX_META_JSON {
        return Err(ErrorCode::BadRequest);
    }
    secure
        .send_frame(FrameKind::FileBegin, req_id, 0, &begin_bytes)
        .map_err(|_| ErrorCode::IoError)?;

    let mut seq: u32 = 1;
    let mut sent = 0u64;
    loop {
        let n = file.read(&mut buf).map_err(|_| ErrorCode::IoError)?;
        if n == 0 {
            break;
        }
        sent = sent.saturating_add(n as u64);
        if sent > total || sent > hashed {
            return Err(ErrorCode::FileChanged);
        }
        secure
            .send_frame(FrameKind::FileChunk, req_id, seq, &buf[..n])
            .map_err(|_| ErrorCode::IoError)?;
        seq = seq.checked_add(1).ok_or(ErrorCode::TooLarge)?;
    }
    if sent != total || sent != hashed {
        return Err(ErrorCode::FileChanged);
    }
    let end = FileEnd {
        size: sent,
        sha256: digest,
    };
    let end_bytes = serde_json::to_vec(&end).map_err(|_| ErrorCode::Internal)?;
    secure
        .send_frame(FrameKind::FileEnd, req_id, seq, &end_bytes)
        .map_err(|_| ErrorCode::IoError)?;
    Ok(())
}

fn handle_delete(
    state: &GuestState,
    secure: &mut SecureStream,
    req_id: u32,
    file_id: &str,
) -> Result<(), ErrorCode> {
    if !is_valid_short_id(file_id, "f") {
        return Err(ErrorCode::BadRequest);
    }
    let freed_bytes = {
        let mut monitor = state.monitor.lock().map_err(|_| ErrorCode::Internal)?;
        let mut computed = monitor.compute(None);
        let task = computed
            .snapshot
            .tasks
            .iter()
            .find(|t| t.remote_id == file_id)
            .ok_or(ErrorCode::NotFound)?;
        if !computed.snapshot.watcher_active
            || computed.snapshot.scan_truncated
            || task.state != DownloadState::Complete
            || !task.exists
            || task.has_active_marker
        {
            return Err(ErrorCode::NotComplete);
        }
        let rel = computed
            .paths_by_id
            .remove(file_id)
            .ok_or(ErrorCode::NotFound)?;
        let canonical = resolve_confined(&state.root, &rel)?;
        let len = fs::symlink_metadata(&canonical)
            .map_err(|_| ErrorCode::NotFound)?
            .len();
        fs::remove_file(&canonical).map_err(|_| ErrorCode::IoError)?;
        len
    };
    send_control(
        secure,
        req_id,
        &GuestResponse::Delete { freed_bytes },
    )
}

fn handle_windows(
    state: &GuestState,
    secure: &mut SecureStream,
    req_id: u32,
) -> Result<(), ErrorCode> {
    let raw = list_allowed_windows(&state.allowed_processes, state.cfg.max_windows);
    let mut index = HashMap::new();
    let mut windows = Vec::with_capacity(raw.len());
    for w in raw {
        let token = loop {
            let candidate = random_short_id("w");
            if !index.contains_key(&candidate) {
                break candidate;
            }
        };
        index.insert(
            token.clone(),
            WindowRef {
                hwnd: w.hwnd,
                pid: w.pid,
            },
        );
        windows.push(WindowInfo {
            window_id: token,
            width: w.width,
            height: w.height,
            minimized: w.minimized,
        });
    }
    *state.window_index.lock().map_err(|_| ErrorCode::Internal)? = index;
    send_control(secure, req_id, &GuestResponse::Windows { windows })
}

fn handle_capture(
    state: &GuestState,
    secure: &mut SecureStream,
    req_id: u32,
    window_id: &str,
) -> Result<(), ErrorCode> {
    if !is_valid_short_id(window_id, "w") {
        return Err(ErrorCode::BadRequest);
    }
    let target = state
        .window_index
        .lock()
        .map_err(|_| ErrorCode::Internal)?
        .get(window_id)
        .cloned()
        .ok_or(ErrorCode::WindowNotFound)?;
    let (png, width, height) = capture_png(
        target.hwnd,
        target.pid,
        &state.allowed_processes,
        state.cfg.max_screenshot_pixels,
        state.cfg.max_screenshot_bytes,
    )?;
    send_png_blob(secure, req_id, &png, width, height, None)
}

fn send_png_blob(
    secure: &mut SecureStream,
    req_id: u32,
    png: &[u8],
    width: u32,
    height: u32,
    control: Option<ObserveMeta>,
) -> Result<(), ErrorCode> {
    if png.is_empty() {
        return Err(ErrorCode::Internal);
    }
    let digest = sanitize::sha256_hex(&png);
    let begin = BlobBegin {
        mime: "image/png".to_string(),
        size: png.len() as u64,
        sha256: digest.clone(),
        image_width: width,
        image_height: height,
        control,
    };
    let begin_bytes = serde_json::to_vec(&begin).map_err(|_| ErrorCode::Internal)?;
    secure
        .send_frame(FrameKind::BlobBegin, req_id, 0, &begin_bytes)
        .map_err(|_| ErrorCode::IoError)?;
    let mut seq: u32 = 1;
    for chunk in png.chunks(MAX_CHUNK_PLAINTEXT) {
        secure
            .send_frame(FrameKind::BlobChunk, req_id, seq, chunk)
            .map_err(|_| ErrorCode::IoError)?;
        seq = seq.checked_add(1).ok_or(ErrorCode::TooLarge)?;
    }
    let end = BlobEnd {
        size: png.len() as u64,
        sha256: digest,
    };
    let end_bytes = serde_json::to_vec(&end).map_err(|_| ErrorCode::Internal)?;
    secure
        .send_frame(FrameKind::BlobEnd, req_id, seq, &end_bytes)
        .map_err(|_| ErrorCode::IoError)?;
    Ok(())
}
