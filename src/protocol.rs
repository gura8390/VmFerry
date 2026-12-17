//! VmFerry 线协议：Noise 传输层之上的有类型明文帧。
//!
//! 每个加密帧的明文布局（大端）：
//! `version:u8 | kind:u8 | reserved:u16(=0) | request_id:u32 | seq:u32 | payload`

use serde::{Deserialize, Serialize};

use crate::sanitize::FileCategory;

pub const PROTOCOL_VERSION: u8 = 1;
pub const NOISE_PARAMS: &str = "Noise_XX_25519_ChaChaPoly_SHA256";
pub const HANDSHAKE_PREFIX_LEN: usize = 2;
pub const MAX_HANDSHAKE_MSG: usize = 4096;
/// Noise 单条消息上限（密文，含 16 字节认证标签）。
pub const MAX_NOISE_MESSAGE: usize = 65535;
pub const FRAME_HEADER_LEN: usize = 12;
pub const MAX_FRAME_PLAINTEXT: usize = MAX_NOISE_MESSAGE - 16;
/// 大块数据分片负载上限，留出帧头空间。
pub const MAX_CHUNK_PLAINTEXT: usize = 60_000;
pub const MAX_CONTROL_PLAINTEXT: usize = 60_000;
pub const MAX_REQUEST_JSON: usize = 12_288;
pub const MAX_META_JSON: usize = 8192;
pub const MAX_ERROR_JSON: usize = 4096;
pub const MAX_SCREENSHOT_PIXELS_HARD_LIMIT: u64 = 40_000_000;
pub const MAX_SCREENSHOT_BYTES_HARD_LIMIT: u64 = 32 * 1024 * 1024;
pub const MAX_TRANSFER_BYTES_HARD_LIMIT: u64 = 1024 * 1024 * 1024 * 1024;
pub const MAX_LIST_ENTRIES_HARD_LIMIT: usize = 500;
pub const MAX_TASK_NAME_CHARS: usize = 96;
pub const DEFAULT_MAX_URL_BYTES: usize = 8192;

/// 由虚拟机端回传、宿主机按固定中文解释的结构化错误码。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    BadRequest,
    InvalidUrl,
    SchemeNotAllowed,
    DownloaderNotFound,
    NoDownloaderForScheme,
    LaunchFailed,
    NotFound,
    NotComplete,
    PathDenied,
    FileChanged,
    IoError,
    WindowNotFound,
    WindowUnavailable,
    TooLarge,
    UnsupportedProtocol,
    Internal,
}

impl ErrorCode {
    pub fn zh(self) -> &'static str {
        match self {
            Self::BadRequest => "虚拟机端拒绝了格式错误的请求",
            Self::InvalidUrl => "下载链接格式无效",
            Self::SchemeNotAllowed => "该链接协议不在虚拟机端允许列表中",
            Self::DownloaderNotFound => "虚拟机端没有配置该下载器",
            Self::NoDownloaderForScheme => "虚拟机端没有可处理该链接协议的下载器",
            Self::LaunchFailed => "虚拟机端无法启动下载器进程",
            Self::NotFound => "虚拟机端找不到该下载文件或任务，可能需要重新刷新列表",
            Self::NotComplete => "文件尚未确认下载完成或仍在变化，已拒绝拉取或删除",
            Self::PathDenied => "虚拟机端拒绝了越界路径访问",
            Self::FileChanged => "传输期间虚拟机端文件发生变化",
            Self::IoError => "虚拟机端文件读写失败",
            Self::WindowNotFound => "下载器窗口不存在或已刷新，请重新列出窗口",
            Self::WindowUnavailable => "该下载器窗口当前无法在不打扰用户的情况下抓取",
            Self::TooLarge => "请求或文件超过大小上限",
            Self::UnsupportedProtocol => "协议版本不受支持",
            Self::Internal => "虚拟机端内部错误",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameKind {
    ControlJson = 1,
    FileBegin = 2,
    FileChunk = 3,
    FileEnd = 4,
    BlobBegin = 5,
    BlobChunk = 6,
    BlobEnd = 7,
    Error = 8,
}

impl FrameKind {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Self::ControlJson,
            2 => Self::FileBegin,
            3 => Self::FileChunk,
            4 => Self::FileEnd,
            5 => Self::BlobBegin,
            6 => Self::BlobChunk,
            7 => Self::BlobEnd,
            8 => Self::Error,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone)]
pub struct Frame {
    pub kind: FrameKind,
    pub request_id: u32,
    pub seq: u32,
    pub payload: Vec<u8>,
}

fn payload_limit(kind: &FrameKind) -> usize {
    match kind {
        FrameKind::ControlJson => MAX_CONTROL_PLAINTEXT,
        FrameKind::FileChunk | FrameKind::BlobChunk => MAX_CHUNK_PLAINTEXT,
        FrameKind::FileBegin | FrameKind::FileEnd | FrameKind::BlobBegin | FrameKind::BlobEnd => {
            MAX_META_JSON
        }
        FrameKind::Error => MAX_ERROR_JSON,
    }
}

/// 生成待加密的帧明文，并在进入加密层之前做尺寸硬限制。
pub fn encode_frame_plaintext(
    kind: FrameKind,
    request_id: u32,
    seq: u32,
    payload: &[u8],
) -> Result<Vec<u8>, &'static str> {
    let limit = payload_limit(&kind);
    let total = FRAME_HEADER_LEN
        .checked_add(payload.len())
        .ok_or("帧长度溢出")?;
    if payload.len() > limit || total > MAX_FRAME_PLAINTEXT {
        return Err("帧负载超过协议上限");
    }
    if matches!(kind, FrameKind::FileChunk | FrameKind::BlobChunk) && payload.is_empty() {
        return Err("数据分片不能为空");
    }
    let mut out = Vec::with_capacity(total);
    out.push(PROTOCOL_VERSION);
    out.push(kind as u8);
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&request_id.to_be_bytes());
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

/// 解析并严格校验已解密的帧明文。
pub fn decode_frame_plaintext(plaintext: &[u8]) -> Result<Frame, &'static str> {
    if plaintext.len() < FRAME_HEADER_LEN {
        return Err("帧短于固定帧头");
    }
    if plaintext[0] != PROTOCOL_VERSION {
        return Err("协议版本不匹配");
    }
    let kind = FrameKind::from_u8(plaintext[1]).ok_or("未知帧类型")?;
    if u16::from_be_bytes([plaintext[2], plaintext[3]]) != 0 {
        return Err("帧保留字段非零");
    }
    let request_id = u32::from_be_bytes([
        plaintext[4],
        plaintext[5],
        plaintext[6],
        plaintext[7],
    ]);
    let seq = u32::from_be_bytes([
        plaintext[8],
        plaintext[9],
        plaintext[10],
        plaintext[11],
    ]);
    let payload = &plaintext[FRAME_HEADER_LEN..];
    if payload.len() > payload_limit(&kind) {
        return Err("帧负载超过类型上限");
    }
    if matches!(kind, FrameKind::FileChunk | FrameKind::BlobChunk) && payload.is_empty() {
        return Err("数据分片不能为空");
    }
    Ok(Frame {
        kind,
        request_id,
        seq,
        payload: payload.to_vec(),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum GuestRequest {
    Ping,
    List,
    Submit {
        url: String,
        #[serde(default)]
        downloader: Option<String>,
    },
    Pull {
        file_id: String,
    },
    Delete {
        file_id: String,
    },
    Windows,
    Capture {
        window_id: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum GuestResponse {
    Pong {
        service_version: String,
        protocol_version: u16,
    },
    List {
        snapshot: MonitorSnapshot,
    },
    Submit {
        accepted: bool,
        downloader: String,
        link_sha256: String,
    },
    Delete {
        freed_bytes: u64,
    },
    Windows {
        windows: Vec<WindowInfo>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorPayload {
    pub code: ErrorCode,
    #[serde(default)]
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileBegin {
    pub name: String,
    pub size: u64,
    pub sha256: String,
    #[serde(default)]
    pub modified_unix_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEnd {
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlobBegin {
    pub mime: String,
    pub size: u64,
    pub sha256: String,
    pub image_width: u32,
    pub image_height: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlobEnd {
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadState {
    Downloading,
    Verifying,
    Complete,
}

impl DownloadState {
    pub fn zh(self) -> &'static str {
        match self {
            Self::Downloading => "下载中",
            Self::Verifying => "校验等待中",
            Self::Complete => "已完工",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskReason {
    ActiveMarker,
    RecentlyChanged,
    DownloaderWriting,
    DownloaderIoUnknown,
    WatcherUnavailable,
    Settled,
}

impl TaskReason {
    pub fn zh(self) -> &'static str {
        match self {
            Self::ActiveMarker => "存在下载器临时/占位标记",
            Self::RecentlyChanged => "目录刚刚发生变化，静默观察期未满",
            Self::DownloaderWriting => "下载器进程仍有显著磁盘写入",
            Self::DownloaderIoUnknown => "下载器进程存在但无法读取其磁盘计数",
            Self::WatcherUnavailable => "下载目录事件监听不可用，拒绝判定完工",
            Self::Settled => "无临时标记、连续静默且下载器无显著写入",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteTask {
    pub remote_id: String,
    /// 文件名属于不可信输入；宿主机 MCP 层绝不输出该字段，只有 CLI 明确要求时才清洗展示。
    pub name: String,
    pub state: DownloadState,
    pub exists: bool,
    pub has_active_marker: bool,
    pub size_bytes: u64,
    pub category: FileCategory,
    pub quiet_secs: u64,
    pub stalled: bool,
    pub reason: TaskReason,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessSample {
    pub pid: u32,
    pub write_bps: u64,
    pub read_bps: u64,
    pub io_accessible: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorSnapshot {
    pub scanned_at_unix_ms: u64,
    pub tasks: Vec<RemoteTask>,
    pub processes: Vec<ProcessSample>,
    pub downloader_write_bps: u64,
    pub downloader_read_bps: u64,
    pub io_unknown_processes: u32,
    pub watcher_active: bool,
    pub settle_secs: u64,
    pub total_tasks: u32,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowInfo {
    pub window_id: String,
    pub width: u32,
    pub height: u32,
    pub minimized: bool,
}

/// 窗口元数据的硬上限校验（宿主机不信任虚拟机端返回的尺寸）。
pub fn is_valid_window_geometry_ok(w: &WindowInfo) -> bool {
    (1..=16_384).contains(&w.width)
        && (1..=16_384).contains(&w.height)
        && u64::from(w.width) * u64::from(w.height) <= MAX_SCREENSHOT_PIXELS_HARD_LIMIT
}

/// 从当前系统时间生成毫秒时间戳（仅用于展示，不参与完工判定）。
pub fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip_and_limits() {
        let raw = encode_frame_plaintext(FrameKind::FileChunk, 7, 3, b"hello").unwrap();
        let f = decode_frame_plaintext(&raw).unwrap();
        assert_eq!(f.kind, FrameKind::FileChunk);
        assert_eq!(f.request_id, 7);
        assert_eq!(f.seq, 3);
        assert_eq!(f.payload, b"hello");
        assert!(encode_frame_plaintext(FrameKind::FileChunk, 1, 1, &[0u8; 100_000]).is_err());
        assert!(encode_frame_plaintext(FrameKind::FileChunk, 1, 1, &[]).is_err());
        assert!(encode_frame_plaintext(FrameKind::Error, 1, 0, &[0u8; 5000]).is_err());
        assert!(decode_frame_plaintext(&raw[..5]).is_err());
        let mut bad = raw.clone();
        bad[0] = 2;
        assert!(decode_frame_plaintext(&bad).is_err());
        let mut bad = raw;
        bad[1] = 99;
        assert!(decode_frame_plaintext(&bad).is_err());
    }

    #[test]
    fn request_unknown_fields_are_ignored_but_unknown_ops_rejected() {
        let req: GuestRequest =
            serde_json::from_str(r#"{"op":"pull","file_id":"f-abcdefgh"}"#).unwrap();
        assert!(matches!(req, GuestRequest::Pull { .. }));
        assert!(serde_json::from_str::<GuestRequest>(r#"{"op":"delete_all"}"#).is_err());
        assert!(serde_json::from_str::<GuestRequest>(r#"{"op":"pull"}"#).is_err());
    }
}
