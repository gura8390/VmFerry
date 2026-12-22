//! 宿主机端出站客户端：发起 TCP、完成 Noise 握手、发送单一请求并严格校验响应。
//!
//! 本模块只使用 `TcpStream::connect_timeout`，不包含任何 `bind` / `listen`。

use std::collections::HashSet;
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::time::Duration;

use rand::rngs::OsRng;
use rand::RngCore;
use sha2::{Digest, Sha256};

use crate::config::HostConfig;
use crate::crypto::{host_handshake, SecureStream, TransportError};
use crate::error::AppError;
use crate::protocol::{
    is_valid_window_geometry_ok, shell_wire_timeout_ms, validate_clipboard_set, validate_control_steps,
    validate_launch_args, validate_shell_args, validate_uia_act, ActOutcome, BlobBegin, BlobEnd,
    ControlAction, ControlInfo, ControlStep, ControlWindowInfo, ErrorPayload, FileBegin, FileEnd,
    Frame, FrameKind, GuestRequest, GuestResponse, MonitorSnapshot, ObserveMeta, ShellOutput,
    UiaAction, UiaNodeInfo, WindowInfo, MAX_CLIPBOARD_GET_CHARS, MAX_CONTROL_FRAMES,
    MAX_CONTROL_PLAINTEXT, MAX_CONTROL_SECONDS, MAX_CONTROL_STEPS, MAX_CONTROL_TEXT_BYTES,
    MAX_ERROR_JSON, MAX_LIST_ENTRIES_HARD_LIMIT, MAX_META_JSON, MAX_REQUEST_JSON,
    MAX_SCREENSHOT_BYTES_HARD_LIMIT, MAX_SHELL_OUTPUT_CHARS, MAX_UIA_NODES, UIA_MAX_DEPTH,
};
use crate::sanitize::{
    constant_time_eq, is_sha256_hex, is_valid_downloader_name, is_valid_short_id,
    sanitize_filename, sha256_hex, validate_link,
};

use super::landing::{LandingTxn, PublishedFile, HOST_MAX_FILENAME_CHARS};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// 从 PNG 首个 IHDR 块读取实际宽高；不完整、非 PNG 或 IHDR 异常时返回 None。
fn png_ihdr_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    if data.len() < 33 || &data[..8] != PNG_MAGIC {
        return None;
    }
    let chunk_len = u32::from_be_bytes(data[8..12].try_into().ok()?);
    if chunk_len != 13 || &data[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(data[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(data[20..24].try_into().ok()?);
    if width == 0 || height == 0 {
        None
    } else {
        Some((width, height))
    }
}

fn protocol_error(message: &'static str) -> AppError {
    AppError::new("protocol_error", message)
}

pub fn map_transport_error(error: TransportError) -> AppError {
    let timeout = error.is_timeout();
    let result = match error {
        TransportError::PeerKeyMismatch => AppError::new(
            "peer_auth_failed",
            "虚拟机端公钥认证失败：对端静态公钥与宿主机配置不一致",
        ),
        _ if timeout => AppError::new("timeout", "与虚拟机通信超时"),
        TransportError::Io(_) => AppError::new(
            "network_error",
            "与虚拟机通信失败：连接被拒绝、不可达或中途断开",
        ),
        TransportError::Noise(_) | TransportError::Frame(_) | TransportError::Crypto(_) => {
            AppError::new(
                "protocol_error",
                "协议校验失败：收到的数据不符合 VmFerry 帧规范或认证标签无效",
            )
        }
    };
    if !matches!(error, TransportError::PeerKeyMismatch) {
        eprintln!("[vmferry-host] 传输层错误：{:?}", error_kind_label(&error));
    }
    result
}

fn error_kind_label(error: &TransportError) -> &'static str {
    match error {
        TransportError::Io(e) => match e.kind() {
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => "timeout",
            std::io::ErrorKind::UnexpectedEof => "unexpected_eof",
            std::io::ErrorKind::ConnectionRefused => "connection_refused",
            std::io::ErrorKind::ConnectionReset => "connection_reset",
            _ => "io",
        },
        TransportError::Noise(_) => "noise",
        TransportError::PeerKeyMismatch => "peer_key",
        TransportError::Frame(_) => "frame",
        TransportError::Crypto(_) => "crypto",
    }
}

#[derive(Debug, Clone)]
pub struct CaptureBlob {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub sha256: String,
}

#[derive(Debug, Clone)]
pub struct ControlObservation {
    pub blob: CaptureBlob,
    pub meta: ObserveMeta,
}

#[derive(Debug, Clone)]
pub struct HostClient {
    cfg: HostConfig,
    addr: SocketAddr,
    host_private: [u8; 32],
    guest_public: [u8; 32],
}

impl HostClient {
    pub fn new(cfg: HostConfig) -> Result<Self, AppError> {
        let addr = cfg.guest_socket_addr()?;
        let host_private = cfg.host_private_bytes()?;
        let guest_public = cfg.guest_public_bytes()?;
        Ok(Self {
            cfg,
            addr,
            host_private,
            guest_public,
        })
    }

    fn connect(&self) -> Result<SecureStream, AppError> {
        let stream = TcpStream::connect_timeout(
            &self.addr,
            Duration::from_millis(self.cfg.connect_timeout_ms),
        )
        .map_err(|e| {
            let err = if matches!(
                e.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) {
                AppError::new("timeout", "连接虚拟机超时：请检查虚拟机地址、监听端口与网络")
            } else {
                AppError::new("network_error", "无法连接虚拟机：连接被拒绝或网络不可达")
            };
            eprintln!("[vmferry-host] TCP 连接失败：{:?}", e.kind());
            err
        })?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
        let _ = stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT));
        let secure = host_handshake(stream, &self.host_private, &self.guest_public)
            .map_err(map_transport_error)?;
        let io = Duration::from_millis(self.cfg.io_timeout_ms);
        secure
            .set_timeouts(Some(io), Some(io))
            .map_err(|e| AppError::io("设置通信超时", &e))?;
        Ok(secure)
    }

    fn new_request_id() -> u32 {
        loop {
            let n = OsRng.next_u32();
            if n != 0 {
                return n;
            }
        }
    }

    fn open_request(&self, request: &GuestRequest) -> Result<(SecureStream, u32), AppError> {
        let payload = serde_json::to_vec(request)
            .map_err(|_| AppError::new("internal_error", "无法序列化请求"))?;
        if payload.len() > MAX_REQUEST_JSON {
            return Err(AppError::invalid("请求内容超过协议允许的大小"));
        }
        let mut stream = self.connect()?;
        let req_id = Self::new_request_id();
        stream
            .send_frame(FrameKind::ControlJson, req_id, 0, &payload)
            .map_err(map_transport_error)?;
        Ok((stream, req_id))
    }

    fn recv_frame(stream: &mut SecureStream) -> Result<Frame, AppError> {
        stream.recv_frame().map_err(map_transport_error)
    }

    fn check_frame_id(frame: &Frame, req_id: u32) -> Result<(), AppError> {
        if frame.request_id != req_id {
            return Err(protocol_error("响应帧的请求编号与当前请求不一致"));
        }
        Ok(())
    }

    fn parse_guest_error(payload: &[u8]) -> AppError {
        if payload.len() > MAX_ERROR_JSON {
            return protocol_error("虚拟机端错误帧超过大小上限");
        }
        match serde_json::from_slice::<ErrorPayload>(payload) {
            Ok(e) => AppError::from_guest(e.code),
            Err(_) => protocol_error("虚拟机端错误帧格式无效"),
        }
    }

    fn read_control(&self, stream: &mut SecureStream, req_id: u32) -> Result<GuestResponse, AppError> {
        let frame = Self::recv_frame(stream)?;
        Self::check_frame_id(&frame, req_id)?;
        match frame.kind {
            FrameKind::Error => Err(Self::parse_guest_error(&frame.payload)),
            FrameKind::ControlJson => {
                if frame.seq != 0 || frame.payload.len() > MAX_CONTROL_PLAINTEXT {
                    return Err(protocol_error("控制响应帧头或长度非法"));
                }
                serde_json::from_slice::<GuestResponse>(&frame.payload)
                    .map_err(|_| protocol_error("虚拟机端控制响应 JSON 格式无效"))
            }
            _ => Err(protocol_error("期望控制响应帧，但收到其他帧类型")),
        }
    }

    pub fn ping(&self) -> Result<(String, u16), AppError> {
        let (mut stream, req_id) = self.open_request(&GuestRequest::Ping {})?;
        match self.read_control(&mut stream, req_id)? {
            GuestResponse::Pong {
                service_version,
                protocol_version,
            } => Ok((service_version, protocol_version)),
            _ => Err(protocol_error("Ping 响应类型不匹配")),
        }
    }

    fn sanitize_snapshot(&self, mut snapshot: MonitorSnapshot) -> Result<MonitorSnapshot, AppError> {
        if snapshot.tasks.len() > MAX_LIST_ENTRIES_HARD_LIMIT
            || snapshot.processes.len() > 128
            || snapshot.settle_secs > 86_400
        {
            return Err(protocol_error("虚拟机端快照的条目数或字段超出硬上限"));
        }
        if snapshot.io_unknown_processes as usize > snapshot.processes.len().max(1) {
            return Err(protocol_error("虚拟机端快照的进程 I/O 状态不一致"));
        }
        if snapshot.scan_truncated {
            snapshot.truncated = true;
        }
        let mut seen = HashSet::new();
        let mut tasks = Vec::with_capacity(snapshot.tasks.len().min(self.cfg.max_list_entries));
        for mut task in snapshot.tasks.drain(..) {
            if !is_valid_short_id(&task.remote_id, "f") || !seen.insert(task.remote_id.clone()) {
                continue;
            }
            // 立即清洗文件名；宿主机内部只保留安全展示名供 CLI 显式揭示，MCP 永不输出。
            task.name = sanitize_filename(&task.name, HOST_MAX_FILENAME_CHARS);
            if tasks.len() < self.cfg.max_list_entries {
                tasks.push(task);
            } else {
                snapshot.truncated = true;
            }
        }
        snapshot.tasks = tasks;
        Ok(snapshot)
    }

    pub fn list(&self) -> Result<MonitorSnapshot, AppError> {
        let (mut stream, req_id) = self.open_request(&GuestRequest::List {})?;
        match self.read_control(&mut stream, req_id)? {
            GuestResponse::List { snapshot } => self.sanitize_snapshot(snapshot),
            _ => Err(protocol_error("列表响应类型不匹配")),
        }
    }

    pub fn wait_downloads(
        &self,
        timeout_secs: u64,
        target_file_id: Option<&str>,
    ) -> Result<MonitorSnapshot, AppError> {
        if let Some(id) = target_file_id {
            if !is_valid_short_id(id, "f") {
                return Err(AppError::invalid("target_file_id 不是有效的虚拟机文件短 ID"));
            }
        }
        let capped = timeout_secs.clamp(1, crate::protocol::MAX_WAIT_DOWNLOADS_SECS);
        let (mut stream, req_id) = self.open_request(&GuestRequest::WaitDownloads {
            timeout_secs: capped,
            target_file_id: target_file_id.map(|s| s.to_string()),
        })?;
        let min_ms = u64::from(crate::protocol::wait_downloads_wire_timeout_ms(capped));
        let io = Duration::from_millis(self.cfg.io_timeout_ms.max(min_ms));
        stream
            .set_timeouts(Some(io), Some(io))
            .map_err(|e| AppError::io("设置下载等待通信超时", &e))?;
        match self.read_control(&mut stream, req_id)? {
            GuestResponse::List { snapshot } => self.sanitize_snapshot(snapshot),
            _ => Err(protocol_error("下载等待响应类型不匹配")),
        }
    }

    pub fn submit(
        &self,
        url: &str,
        downloader: Option<&str>,
    ) -> Result<(String, String), AppError> {
        let scheme = validate_link(url, 8192).map_err(AppError::invalid)?;
        if !self.cfg.allowed_schemes.iter().any(|s| s == &scheme) {
            return Err(AppError::new(
                "scheme_not_allowed",
                "该链接协议不在宿主机 allowed_schemes 允许列表中",
            ));
        }
        if let Some(name) = downloader {
            if !is_valid_downloader_name(name) {
                return Err(AppError::invalid(
                    "downloader 只能由 1 到 32 位小写字母、数字、下划线或连字符组成",
                ));
            }
        }
        let (mut stream, req_id) = self.open_request(&GuestRequest::Submit {
            url: url.to_string(),
            downloader: downloader.map(|s| s.to_string()),
        })?;
        match self.read_control(&mut stream, req_id)? {
            GuestResponse::Submit {
                accepted,
                downloader,
                link_sha256,
            } => {
                if !accepted
                    || !is_valid_downloader_name(&downloader)
                    || !is_sha256_hex(&link_sha256)
                    || !constant_time_eq(
                        link_sha256.to_ascii_lowercase().as_bytes(),
                        sha256_hex(url.as_bytes()).as_bytes(),
                    )
                {
                    return Err(protocol_error("提交任务的确认响应与请求不一致"));
                }
                Ok((downloader, link_sha256.to_ascii_lowercase()))
            }
            _ => Err(protocol_error("提交任务响应类型不匹配")),
        }
    }

    pub fn delete(&self, file_id: &str) -> Result<u64, AppError> {
        if !is_valid_short_id(file_id, "f") {
            return Err(AppError::invalid("file_id 不是有效的虚拟机文件短 ID"));
        }
        let (mut stream, req_id) = self.open_request(&GuestRequest::Delete {
            file_id: file_id.to_string(),
        })?;
        match self.read_control(&mut stream, req_id)? {
            GuestResponse::Delete { freed_bytes } => Ok(freed_bytes),
            _ => Err(protocol_error("删除响应类型不匹配")),
        }
    }

    pub fn windows(&self) -> Result<Vec<WindowInfo>, AppError> {
        let (mut stream, req_id) = self.open_request(&GuestRequest::Windows {})?;
        let windows = match self.read_control(&mut stream, req_id)? {
            GuestResponse::Windows { windows } => windows,
            _ => return Err(protocol_error("窗口列表响应类型不匹配")),
        };
        if windows.len() > 128 {
            return Err(protocol_error("虚拟机端返回的窗口数量超过硬上限"));
        }
        let mut seen = HashSet::new();
        let mut out = Vec::with_capacity(windows.len());
        for w in windows {
            if !is_valid_short_id(&w.window_id, "w") || !seen.insert(w.window_id.clone()) {
                return Err(protocol_error("窗口列表包含无效或重复的窗口短 ID"));
            }
            if !is_valid_window_geometry_ok(&w) {
                return Err(protocol_error("窗口尺寸字段非法"));
            }
            out.push(w);
        }
        Ok(out)
    }

    /// 读取 BlobBegin/BlobChunk/BlobEnd 图片流；返回已验证的 PNG 数据与可选的桌面观察元数据。
    fn read_png_blob(
        &self,
        stream: &mut SecureStream,
        req_id: u32,
    ) -> Result<(CaptureBlob, Option<ObserveMeta>), AppError> {
        let first = Self::recv_frame(stream)?;
        Self::check_frame_id(&first, req_id)?;
        if first.kind == FrameKind::Error {
            return Err(Self::parse_guest_error(&first.payload));
        }
        if first.kind != FrameKind::BlobBegin || first.seq != 0 || first.payload.len() > MAX_META_JSON {
            return Err(protocol_error("期望图片开始帧，但收到其他帧"));
        }
        let begin: BlobBegin = serde_json::from_slice(&first.payload)
            .map_err(|_| protocol_error("图片开始帧 JSON 无效"))?;
        let max_bytes = self.cfg.max_screenshot_bytes.min(MAX_SCREENSHOT_BYTES_HARD_LIMIT);
        if begin.mime != "image/png"
            || begin.size == 0
            || begin.size > max_bytes
            || !is_sha256_hex(&begin.sha256)
            || begin.image_width == 0
            || begin.image_height == 0
            || begin.image_width > 16_384
            || begin.image_height > 16_384
            || u64::from(begin.image_width) * u64::from(begin.image_height)
                > crate::protocol::MAX_SCREENSHOT_PIXELS_HARD_LIMIT
        {
            return Err(protocol_error("图片开始帧的元数据不合法或超过上限"));
        }
        let declared_hash = begin.sha256.to_ascii_lowercase();
        let control = begin.control.clone();
        let mut data: Vec<u8> = Vec::with_capacity((begin.size as usize).min(1024 * 1024));
        let mut hasher = Sha256::new();
        let mut expected_seq: u32 = 1;
        loop {
            let frame = Self::recv_frame(stream)?;
            Self::check_frame_id(&frame, req_id)?;
            match frame.kind {
                FrameKind::BlobChunk => {
                    if frame.seq != expected_seq {
                        return Err(protocol_error("图片分片序号不连续"));
                    }
                    let next = (data.len() as u64)
                        .checked_add(frame.payload.len() as u64)
                        .ok_or_else(|| protocol_error("图片长度溢出"))?;
                    if next > begin.size {
                        return Err(protocol_error("图片分片总长度超过开始帧声明"));
                    }
                    hasher.update(&frame.payload);
                    data.extend_from_slice(&frame.payload);
                    expected_seq = expected_seq
                        .checked_add(1)
                        .ok_or_else(|| protocol_error("图片分片计数溢出"))?;
                }
                FrameKind::BlobEnd => {
                    if frame.seq != expected_seq {
                        return Err(protocol_error("图片结束帧序号不连续"));
                    }
                    let end: BlobEnd = serde_json::from_slice(&frame.payload)
                        .map_err(|_| protocol_error("图片结束帧 JSON 无效"))?;
                    let computed = hex::encode(hasher.clone().finalize());
                    let end_hash = end.sha256.to_ascii_lowercase();
                    if end.size != begin.size
                        || data.len() as u64 != begin.size
                        || !constant_time_eq(end_hash.as_bytes(), declared_hash.as_bytes())
                        || !constant_time_eq(computed.as_bytes(), declared_hash.as_bytes())
                        || !data.starts_with(PNG_MAGIC)
                    {
                        return Err(AppError::new(
                            "integrity_failed",
                            "窗口截图数据校验失败或不是有效 PNG，已丢弃",
                        ));
                    }
                    if png_ihdr_dimensions(&data)
                        != Some((begin.image_width, begin.image_height))
                    {
                        return Err(AppError::new(
                            "integrity_failed",
                            "PNG 实际宽高与开始帧声明不一致，已丢弃",
                        ));
                    }
                    return Ok((
                        CaptureBlob {
                            png: data,
                            width: begin.image_width,
                            height: begin.image_height,
                            sha256: computed,
                        },
                        control,
                    ));
                }
                FrameKind::Error => return Err(Self::parse_guest_error(&frame.payload)),
                _ => return Err(protocol_error("图片流中出现意外帧类型")),
            }
        }
    }

    pub fn capture(&self, remote_window_id: &str) -> Result<CaptureBlob, AppError> {
        if !is_valid_short_id(remote_window_id, "w") {
            return Err(AppError::invalid("window_id 不是有效的窗口短 ID"));
        }
        let (mut stream, req_id) = self.open_request(&GuestRequest::Capture {
            window_id: remote_window_id.to_string(),
        })?;
        let (blob, control) = self.read_png_blob(&mut stream, req_id)?;
        if control.is_some() {
            return Err(protocol_error("下载器窗口截图响应不应携带桌面控制元数据"));
        }
        Ok(blob)
    }

    fn control_request(
        &self,
        action: ControlAction,
    ) -> Result<(SecureStream, u32), AppError> {
        let extra_timeout = match &action {
            ControlAction::Shell { timeout_ms, .. } => Some(shell_wire_timeout_ms(*timeout_ms)),
            ControlAction::Act { steps, .. } => Some(crate::protocol::act_wire_timeout_ms(steps)),
            _ => None,
        };
        let (stream, req_id) = self.open_request(&GuestRequest::Control { action })?;
        if let Some(ms) = extra_timeout {
            let io = Duration::from_millis(self.cfg.io_timeout_ms.max(u64::from(ms)));
            stream
                .set_timeouts(Some(io), Some(io))
                .map_err(|e| AppError::io("设置控制通信超时", &e))?;
        }
        Ok((stream, req_id))
    }

    pub fn control_capabilities(&self) -> Result<ControlInfo, AppError> {
        let (mut stream, req_id) = self.control_request(ControlAction::Capabilities {})?;
        let info = match self.read_control(&mut stream, req_id)? {
            GuestResponse::ControlInfo { info } => info,
            _ => return Err(protocol_error("控制能力响应类型不匹配")),
        };
        if info.max_steps as usize > MAX_CONTROL_STEPS
            || info.max_seconds > MAX_CONTROL_SECONDS
            || info.max_text_bytes as usize > MAX_CONTROL_TEXT_BYTES
            || info.screen_width > 16_384
            || info.screen_height > 16_384
            || info.monitors.len() > 16
            || info.virtual_screen_width > 16_384
            || info.virtual_screen_height > 16_384
            || info.virtual_screen_x.unsigned_abs() > 1_000_000
            || info.virtual_screen_y.unsigned_abs() > 1_000_000
            || info.frame_ttl_secs == 0
            || info.frame_ttl_secs > 86_400
            || info.max_frames as usize > MAX_CONTROL_FRAMES
            || info.max_uia_nodes as usize > MAX_UIA_NODES
        {
            return Err(protocol_error("虚拟机端返回的控制能力上限不合法"));
        }
        if info.enabled
            && (info.monitors.is_empty()
                || info.max_frames == 0
                || info.max_uia_nodes == 0
                || info.virtual_screen_width == 0
                || info.virtual_screen_height == 0)
        {
            return Err(protocol_error("虚拟机端启用的控制能力缺少屏幕或帧上限"));
        }
        let mut primary_count = 0usize;
        for monitor in &info.monitors {
            if monitor.width == 0
                || monitor.height == 0
                || monitor.width > 16_384
                || monitor.height > 16_384
                || monitor.x.unsigned_abs() > 1_000_000
                || monitor.y.unsigned_abs() > 1_000_000
            {
                return Err(protocol_error("虚拟机端返回的显示器几何非法"));
            }
            if monitor.primary {
                primary_count += 1;
            }
        }
        if info.enabled && primary_count != 1 {
            return Err(protocol_error("虚拟机端返回的显示器主屏标记非法"));
        }
        Ok(info)
    }

    pub fn control_windows(&self) -> Result<Vec<ControlWindowInfo>, AppError> {
        let (mut stream, req_id) = self.control_request(ControlAction::Windows {})?;
        let windows = match self.read_control(&mut stream, req_id)? {
            GuestResponse::ControlWindows { windows } => windows,
            _ => return Err(protocol_error("控制窗口列表响应类型不匹配")),
        };
        if windows.len() > 128 {
            return Err(protocol_error("虚拟机端返回的控制窗口数量超过硬上限"));
        }
        let mut seen = HashSet::new();
        for w in &windows {
            if !is_valid_short_id(&w.window_id, "w") || !seen.insert(w.window_id.clone()) {
                return Err(protocol_error("控制窗口列表包含无效或重复的窗口短 ID"));
            }
            if w.width == 0
                || w.height == 0
                || w.width > 16_384
                || w.height > 16_384
                || u64::from(w.width) * u64::from(w.height)
                    > crate::protocol::MAX_SCREENSHOT_PIXELS_HARD_LIMIT
            {
                return Err(protocol_error("控制窗口尺寸字段非法"));
            }
        }
        Ok(windows)
    }

    pub fn control_observe(
        &self,
        remote_window_id: Option<&str>,
    ) -> Result<ControlObservation, AppError> {
        if let Some(id) = remote_window_id {
            if !is_valid_short_id(id, "w") {
                return Err(AppError::invalid("window_id 不是有效的虚拟机窗口短 ID"));
            }
        }
        let (mut stream, req_id) = self.control_request(ControlAction::Observe {
            window_id: remote_window_id.map(|s| s.to_string()),
        })?;
        let (blob, control) = self.read_png_blob(&mut stream, req_id)?;
        let meta = control.ok_or_else(|| protocol_error("桌面观察响应缺少控制元数据"))?;
        if !is_valid_short_id(&meta.frame_id, "v") {
            return Err(protocol_error("桌面观察响应的 frame_id 格式无效"));
        }
        if meta.window_id.as_deref() != remote_window_id {
            return Err(protocol_error("桌面观察响应的目标窗口与请求不一致"));
        }
        if meta.screen_width == 0
            || meta.screen_height == 0
            || meta.screen_width > 16_384
            || meta.screen_height > 16_384
        {
            return Err(protocol_error("桌面观察响应的屏幕尺寸字段非法"));
        }
        if remote_window_id.is_none()
            && (meta.screen_width != blob.width || meta.screen_height != blob.height)
        {
            return Err(protocol_error("桌面观察响应的尺寸与图像不一致"));
        }
        if meta.origin_x.unsigned_abs() > 1_000_000 || meta.origin_y.unsigned_abs() > 1_000_000 {
            return Err(protocol_error("桌面观察响应的图像原点超出合理范围"));
        }
        match (meta.cursor_x, meta.cursor_y) {
            (Some(x), Some(y)) => {
                if x < 0 || y < 0 || x >= blob.width as i32 || y >= blob.height as i32 {
                    return Err(protocol_error("桌面观察响应的光标坐标超出图像范围"));
                }
            }
            (None, None) => {}
            _ => return Err(protocol_error("桌面观察响应的光标坐标字段不完整")),
        }
        Ok(ControlObservation { blob, meta })
    }

    pub fn control_act(
        &self,
        remote_frame_id: &str,
        steps: &[ControlStep],
    ) -> Result<ActOutcome, AppError> {
        if !is_valid_short_id(remote_frame_id, "v") {
            return Err(AppError::invalid("frame_id 不是有效的观察帧短 ID"));
        }
        validate_control_steps(steps).map_err(AppError::invalid)?;
        let (mut stream, req_id) = self.control_request(ControlAction::Act {
            frame_id: remote_frame_id.to_string(),
            steps: steps.to_vec(),
        })?;
        let outcome = match self.read_control(&mut stream, req_id)? {
            GuestResponse::ControlAct { outcome } => outcome,
            _ => return Err(protocol_error("控制动作响应类型不匹配")),
        };
        let total = steps.len() as u32;
        if outcome.total_steps != total || outcome.applied_steps > total {
            return Err(protocol_error("控制动作响应的步数与请求不一致"));
        }
        if outcome.completed {
            if outcome.applied_steps != total
                || outcome.failed_step.is_some()
                || outcome.error_code.is_some()
            {
                return Err(protocol_error("控制动作成功响应的字段不一致"));
            }
        } else {
            let failed = outcome
                .failed_step
                .ok_or_else(|| protocol_error("控制动作失败响应缺少 failed_step"))?;
            if failed >= total
                || outcome.applied_steps > failed
                || outcome.error_code.is_none()
            {
                return Err(protocol_error("控制动作失败响应的字段不一致"));
            }
        }
        Ok(outcome)
    }

    pub fn control_launch(
        &self,
        program: &str,
        args: &[String],
        working_dir: Option<&str>,
    ) -> Result<u32, AppError> {
        validate_launch_args(program, args, working_dir).map_err(AppError::invalid)?;
        let (mut stream, req_id) = self.control_request(ControlAction::Launch {
            program: program.to_string(),
            args: args.to_vec(),
            working_dir: working_dir.map(|s| s.to_string()),
        })?;
        match self.read_control(&mut stream, req_id)? {
            GuestResponse::ControlLaunched { pid } => {
                if pid == 0 {
                    return Err(protocol_error("控制启动响应返回了无效 PID"));
                }
                Ok(pid)
            }
            _ => Err(protocol_error("控制启动响应类型不匹配")),
        }
    }

    pub fn control_uia_tree(
        &self,
        remote_window_id: &str,
        max_nodes: u32,
    ) -> Result<(Vec<UiaNodeInfo>, bool, Option<[i32; 2]>), AppError> {
        if !is_valid_short_id(remote_window_id, "w") {
            return Err(AppError::invalid("window_id 不是有效的虚拟机窗口短 ID"));
        }
        if !(1..=MAX_UIA_NODES as u32).contains(&max_nodes) {
            return Err(AppError::invalid("max_nodes 必须在 1 到 200 之间"));
        }
        let (mut stream, req_id) = self.control_request(ControlAction::UiaTree {
            window_id: remote_window_id.to_string(),
            max_nodes: Some(max_nodes),
        })?;
        let (nodes, truncated, window_origin) = match self.read_control(&mut stream, req_id)? {
            GuestResponse::ControlUiaTree {
                nodes,
                truncated,
                window_origin,
            } => (nodes, truncated, window_origin),
            _ => return Err(protocol_error("UIA 控件树响应类型不匹配")),
        };
        if nodes.len() > max_nodes as usize {
            return Err(protocol_error("UIA 控件树返回的节点数量超过请求上限"));
        }
        let mut seen = HashSet::new();
        for node in &nodes {
            if !is_valid_short_id(&node.node_id, "u") || !seen.insert(node.node_id.clone()) {
                return Err(protocol_error("UIA 控件树包含无效或重复的节点 ID"));
            }
            if node.depth as usize >= UIA_MAX_DEPTH
                || node.control_type.chars().count() > 64
                || node.name.chars().count() > 200
                || node.automation_id.chars().count() > 128
                || node
                    .value
                    .as_deref()
                    .map(|v| v.chars().count() > 512)
                    .unwrap_or(false)
                || node.bounds.width > 16_384
                || node.bounds.height > 16_384
                || node.bounds.x.unsigned_abs() > 1_000_000
                || node.bounds.y.unsigned_abs() > 1_000_000
                || node.actions.len() > 10
            {
                return Err(protocol_error("UIA 控件树节点字段超出协议上限"));
            }
            let mut action_seen = HashSet::new();
            for action in &node.actions {
                let known = matches!(
                    action.as_str(),
                    "invoke"
                        | "set_value"
                        | "toggle"
                        | "select"
                        | "expand"
                        | "collapse"
                        | "focus"
                        | "scroll_into_view"
                );
                if !known || !action_seen.insert(action.clone()) {
                    return Err(protocol_error("UIA 控件树节点包含未知或重复的动作"));
                }
            }
        }
        Ok((nodes, truncated, window_origin))
    }

    pub fn control_uia_act(
        &self,
        remote_node_id: &str,
        operation: UiaAction,
        value: Option<&str>,
    ) -> Result<(), AppError> {
        if !is_valid_short_id(remote_node_id, "u") {
            return Err(AppError::invalid("node_id 不是有效的 UIA 节点短 ID"));
        }
        validate_uia_act(operation, value).map_err(AppError::invalid)?;
        let (mut stream, req_id) = self.control_request(ControlAction::UiaAct {
            node_id: remote_node_id.to_string(),
            operation,
            value: value.map(|s| s.to_string()),
        })?;
        match self.read_control(&mut stream, req_id)? {
            GuestResponse::ControlUiaAct { operation: got } if got == operation => Ok(()),
            GuestResponse::ControlUiaAct { .. } => {
                Err(protocol_error("UIA 动作响应与请求的动作不一致"))
            }
            _ => Err(protocol_error("UIA 动作响应类型不匹配")),
        }
    }

    pub fn control_shell(
        &self,
        command: &str,
        working_dir: Option<&str>,
        timeout_ms: Option<u32>,
    ) -> Result<ShellOutput, AppError> {
        validate_shell_args(command, working_dir, timeout_ms).map_err(AppError::invalid)?;
        let (mut stream, req_id) = self.control_request(ControlAction::Shell {
            command: command.to_string(),
            working_dir: working_dir.map(|s| s.to_string()),
            timeout_ms,
        })?;
        let output = match self.read_control(&mut stream, req_id)? {
            GuestResponse::ControlShell { output } => output,
            _ => return Err(protocol_error("Shell 响应类型不匹配")),
        };
        if output.stdout.chars().count() > MAX_SHELL_OUTPUT_CHARS
            || output.stderr.chars().count() > MAX_SHELL_OUTPUT_CHARS
            || output.stdout.len() > MAX_SHELL_OUTPUT_CHARS * 4
            || output.stderr.len() > MAX_SHELL_OUTPUT_CHARS * 4
            || (output.timed_out && output.exit_code.is_some())
        {
            return Err(protocol_error("Shell 响应字段超出协议上限或自相矛盾"));
        }
        Ok(output)
    }

    pub fn control_clipboard_get(&self) -> Result<(String, bool), AppError> {
        let (mut stream, req_id) = self.control_request(ControlAction::ClipboardGet {})?;
        match self.read_control(&mut stream, req_id)? {
            GuestResponse::ControlClipboard { text, truncated } => {
                if text.chars().count() > MAX_CLIPBOARD_GET_CHARS
                    || text.len() > MAX_CLIPBOARD_GET_CHARS * 4
                {
                    return Err(protocol_error("剪贴板响应文本超过协议上限"));
                }
                Ok((text, truncated))
            }
            _ => Err(protocol_error("剪贴板读取响应类型不匹配")),
        }
    }

    pub fn control_clipboard_set(&self, text: &str) -> Result<u32, AppError> {
        validate_clipboard_set(text).map_err(AppError::invalid)?;
        let (mut stream, req_id) = self.control_request(ControlAction::ClipboardSet {
            text: text.to_string(),
        })?;
        match self.read_control(&mut stream, req_id)? {
            GuestResponse::ControlClipboardSet { chars } => {
                if chars != text.chars().count() as u32 {
                    return Err(protocol_error("剪贴板写入响应字符数与请求不一致"));
                }
                Ok(chars)
            }
            _ => Err(protocol_error("剪贴板写入响应类型不匹配")),
        }
    }

    /// 拉取文件并零信任落盘。调用方负责把返回的 PublishedFile 记入台账。
    pub fn pull(
        &self,
        remote_file_id: &str,
        inbox_dir: &Path,
    ) -> Result<PublishedFile, AppError> {
        if !is_valid_short_id(remote_file_id, "f") {
            return Err(AppError::invalid("download_id 对应的远端文件短 ID 无效"));
        }
        let (mut stream, req_id) = self.open_request(&GuestRequest::Pull {
            file_id: remote_file_id.to_string(),
        })?;
        let first = Self::recv_frame(&mut stream)?;
        Self::check_frame_id(&first, req_id)?;
        if first.kind == FrameKind::Error {
            return Err(Self::parse_guest_error(&first.payload));
        }
        if first.kind != FrameKind::FileBegin || first.seq != 0 || first.payload.len() > MAX_META_JSON {
            return Err(protocol_error("期望文件开始帧，但收到其他帧"));
        }
        let begin: FileBegin = serde_json::from_slice(&first.payload)
            .map_err(|_| protocol_error("文件开始帧 JSON 无效"))?;
        if begin.name.len() > 4096
            || !is_sha256_hex(&begin.sha256)
            || begin.size > self.cfg.max_transfer_bytes
        {
            return Err(if begin.size > self.cfg.max_transfer_bytes {
                AppError::new("file_too_large", "虚拟机端声明的文件大小超过宿主机允许上限")
            } else {
                protocol_error("文件开始帧的元数据不合法")
            });
        }
        let mut txn = LandingTxn::begin(
            inbox_dir,
            self.cfg.max_transfer_bytes,
            &begin.name,
            begin.size,
            &begin.sha256,
            &self.cfg.blocked_extensions,
        )?;
        let mut expected_seq: u32 = 1;
        loop {
            let frame = Self::recv_frame(&mut stream)?;
            Self::check_frame_id(&frame, req_id)?;
            match frame.kind {
                FrameKind::FileChunk => {
                    if frame.seq != expected_seq {
                        return Err(protocol_error("文件分片序号不连续"));
                    }
                    txn.write_chunk(&frame.payload)?;
                    expected_seq = expected_seq
                        .checked_add(1)
                        .ok_or_else(|| protocol_error("文件分片计数溢出"))?;
                }
                FrameKind::FileEnd => {
                    if frame.seq != expected_seq || frame.payload.len() > MAX_META_JSON {
                        return Err(protocol_error("文件结束帧序号或长度非法"));
                    }
                    let end: FileEnd = serde_json::from_slice(&frame.payload)
                        .map_err(|_| protocol_error("文件结束帧 JSON 无效"))?;
                    return txn.finish(&end);
                }
                FrameKind::Error => return Err(Self::parse_guest_error(&frame.payload)),
                _ => return Err(protocol_error("文件流中出现意外帧类型")),
            }
        }
    }
}
