//! VmFerry 线协议：Noise 传输层之上的有类型明文帧。
//!
//! 每个加密帧的明文布局（大端）：
//! `version:u8 | kind:u8 | reserved:u16(=0) | request_id:u32 | seq:u32 | payload`

use serde::{Deserialize, Serialize};
use std::path::Path;

use crate::sanitize::FileCategory;

/// 协议 v2：在原有下载监控/拉取/删除操作之外新增虚拟机桌面控制操作与观察元数据。
pub const PROTOCOL_VERSION: u8 = 2;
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
pub const MAX_CONTROL_STEPS: usize = 24;
pub const MAX_CONTROL_SECONDS: u64 = 30;
pub const MAX_CONTROL_TEXT_BYTES: usize = 4096;
pub const MAX_CONTROL_ARG_COUNT: usize = 32;
pub const MAX_CONTROL_ARG_BYTES: usize = 1024;
pub const MAX_CONTROL_PROGRAM_BYTES: usize = 2048;
pub const MAX_CONTROL_WAIT_MS: u64 = 10_000;
pub const MAX_CONTROL_DRAG_MS: u64 = 5_000;
pub const MAX_CONTROL_FRAMES: usize = 64;
/// 宿主机会话内的持久控制帧滑动过期时间（每次成功 act 续期）。
pub const CONTROL_FRAME_TTL_SECS: u64 = 1800;
pub const MAX_CONTROL_WINDOW_TOKENS: usize = 1024;
pub const MAX_UIA_NODES: usize = 200;
pub const UIA_MAX_DEPTH: usize = 12;
pub const MAX_UIA_VALUE_BYTES: usize = 4096;
pub const UIA_NODE_TTL_SECS: u64 = 1800;
pub const MAX_UIA_NODES_REGISTRY: usize = 1024;
pub const MAX_SHELL_COMMAND_BYTES: usize = 8192;
pub const MIN_SHELL_TIMEOUT_MS: u32 = 100;
pub const MAX_SHELL_TIMEOUT_MS: u32 = 120_000;
pub const DEFAULT_SHELL_TIMEOUT_MS: u32 = 30_000;
/// Shell 命令结束后用于清理进程树、收集输出和发送响应的额外连接超时余量。
pub const SHELL_IO_GRACE_MS: u32 = 10_000;
pub const MAX_SHELL_OUTPUT_CHARS: usize = 2000;
pub const MAX_SHELL_STREAM_BYTES: usize = 65_536;
pub const MAX_CLIPBOARD_BYTES: usize = 16_384;
pub const MAX_CLIPBOARD_GET_CHARS: usize = 4096;

/// Shell 请求在宿主机与虚拟机两端必须保持的最小连接读写超时。
/// 默认 io_timeout_ms=30s 小于最大的 Shell 超时 120s，必须按单个请求动态放宽。
pub fn shell_wire_timeout_ms(timeout_ms: Option<u32>) -> u32 {
    timeout_ms
        .unwrap_or(DEFAULT_SHELL_TIMEOUT_MS)
        .saturating_add(SHELL_IO_GRACE_MS)
}

/// 动作批次在宿主机与虚拟机两端必须保持的最小连接读写超时。
pub fn act_wire_timeout_ms(steps: &[ControlStep]) -> u32 {
    let mut total_ms: u64 = 0;
    for step in steps {
        match step {
            ControlStep::Wait { ms } => total_ms = total_ms.saturating_add(*ms),
            ControlStep::Drag { duration_ms, .. } => total_ms = total_ms.saturating_add(*duration_ms),
            _ => total_ms = total_ms.saturating_add(200),
        }
    }
    total_ms
        .saturating_add(15_000)
        .min(u64::from(u32::MAX)) as u32
}

/// 下载阻塞等待请求的最小连接读写超时。
pub const MAX_WAIT_DOWNLOADS_SECS: u64 = 60;
pub fn wait_downloads_wire_timeout_ms(timeout_secs: u64) -> u32 {
    timeout_secs
        .min(MAX_WAIT_DOWNLOADS_SECS)
        .saturating_mul(1000)
        .saturating_add(15_000)
        .min(u64::from(u32::MAX)) as u32
}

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
    ControlDisabled,
    DesktopUnavailable,
    FrameExpired,
    FocusFailed,
    ForegroundChanged,
    InputFailed,
    InvalidKey,
    OutOfBounds,
    UiaUnavailable,
    UiaNodeNotFound,
    UiaUnsupported,
    UiaActionFailed,
    ShellFailed,
    ClipboardUnavailable,
    ClipboardBusy,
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
            Self::WindowNotFound => "窗口不存在或窗口 ID 已刷新/过期，请重新列出窗口",
            Self::WindowUnavailable => "该窗口当前无法抓取（可能已最小化、隐藏或不可见）",
            Self::ControlDisabled => "虚拟机端未启用桌面控制，请在 guest.toml 的 [control] 中设置 enabled=true",
            Self::DesktopUnavailable => "当前虚拟机桌面不可用（可能已锁屏、处于安全桌面或没有交互式桌面会话）",
            Self::FrameExpired => "画面帧已过期或窗口位置、大小已变化，请重新 observe",
            Self::FocusFailed => "无法把虚拟机中的目标窗口切换到前台，无法继续输入",
            Self::ForegroundChanged => "动作序列执行期间前台窗口发生变化，已中止后续输入；请重新 observe",
            Self::InputFailed => "虚拟机端注入鼠标或键盘输入失败",
            Self::InvalidKey => "按键名称无效或不支持",
            Self::OutOfBounds => "动作坐标超出当前观察画面的范围，请重新 observe",
            Self::UiaUnavailable => "虚拟机端 UI Automation 不可用或无法取得控件树",
            Self::UiaNodeNotFound => "UIA 控件节点不存在或控件树已刷新，请重新获取控件树",
            Self::UiaUnsupported => "该控件不支持所请求的 UIA 语义动作",
            Self::UiaActionFailed => "虚拟机端执行 UIA 语义动作失败",
            Self::ShellFailed => "虚拟机端无法启动或执行命令",
            Self::ClipboardUnavailable => "虚拟机端剪贴板不可用",
            Self::ClipboardBusy => "虚拟机端剪贴板正被其他程序占用，请稍后重试",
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

fn default_click_count() -> u8 {
    1
}

fn default_drag_ms() -> u64 {
    300
}

/// `vmferry_vm_act` 的单个动作。坐标一律相对于产生 `frame_id` 的观察画面。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ControlStep {
    Click {
        x: i32,
        y: i32,
        #[serde(default)]
        button: MouseButton,
        #[serde(default = "default_click_count")]
        count: u8,
    },
    Move {
        x: i32,
        y: i32,
    },
    Drag {
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
        #[serde(default)]
        button: MouseButton,
        #[serde(default = "default_drag_ms")]
        duration_ms: u64,
    },
    Scroll {
        /// 滚轮刻度数（正数向上/向左，负数向下/向右），绝对值 1 到 20。
        delta: i32,
        #[serde(default)]
        horizontal: bool,
        #[serde(default)]
        x: Option<i32>,
        #[serde(default)]
        y: Option<i32>,
    },
    Type {
        text: String,
    },
    Key {
        key: String,
    },
    Hotkey {
        keys: Vec<String>,
    },
    Wait {
        ms: u64,
    },
    /// 将当前帧对应的目标窗口切到前台并验证；桌面帧没有目标窗口。
    Focus,
}

/// 宿主机与虚拟机端共同执行的动作批次硬约束。
pub fn validate_control_steps(steps: &[ControlStep]) -> Result<(), &'static str> {
    if steps.is_empty() || steps.len() > MAX_CONTROL_STEPS {
        return Err("动作步数必须在 1 到 24 之间");
    }
    let mut text_bytes = 0usize;
    let mut elapsed_ms = 0u64;
    for step in steps {
        match step {
            ControlStep::Click { count, .. } => {
                if !(1..=3).contains(count) {
                    return Err("click.count 必须在 1 到 3 之间");
                }
            }
            ControlStep::Move { .. } => {}
            ControlStep::Drag { duration_ms, .. } => {
                if *duration_ms > MAX_CONTROL_DRAG_MS {
                    return Err("drag.duration_ms 不能超过 5000");
                }
                elapsed_ms = elapsed_ms.saturating_add(*duration_ms);
            }
            ControlStep::Scroll { delta, x, y, .. } => {
                if !(-20..=20).contains(delta) || *delta == 0 {
                    return Err("scroll.delta 必须是 -20 到 20 之间的非零整数");
                }
                if x.is_some() != y.is_some() {
                    return Err("scroll 的 x 与 y 必须同时提供或同时省略");
                }
            }
            ControlStep::Type { text } => {
                if text.is_empty() {
                    return Err("type.text 不能为空");
                }
                text_bytes = text_bytes.saturating_add(text.len());
                if text_bytes > MAX_CONTROL_TEXT_BYTES {
                    return Err("单次动作序列中的输入文本超过 4096 字节上限");
                }
                if text
                    .chars()
                    .any(|c| c == '\0' || (c.is_control() && !matches!(c, '\n' | '\r' | '\t')))
                {
                    return Err("type.text 不允许 NUL 或除换行、回车、制表符外的控制字符");
                }
            }
            ControlStep::Key { key } => {
                if key.is_empty()
                    || key.len() > 24
                    || key.chars().any(|c| c.is_control() || c.is_whitespace())
                {
                    return Err("key.key 无效（应为 1 到 24 字节的按键名）");
                }
            }
            ControlStep::Hotkey { keys } => {
                if !(2..=4).contains(&keys.len()) {
                    return Err("hotkey.keys 必须包含 2 到 4 个按键名（修饰键 + 主键）");
                }
                if keys
                    .iter()
                    .any(|k| k.is_empty() || k.len() > 24 || k.chars().any(|c| c.is_control() || c.is_whitespace()))
                {
                    return Err("hotkey.keys 含无效按键名");
                }
            }
            ControlStep::Wait { ms } => {
                if *ms > MAX_CONTROL_WAIT_MS {
                    return Err("wait.ms 不能超过 10000");
                }
                elapsed_ms = elapsed_ms.saturating_add(*ms);
            }
            ControlStep::Focus => {}
        }
        if elapsed_ms > MAX_CONTROL_SECONDS * 1000 {
            return Err("动作序列累计等待与拖拽时长不能超过 30 秒");
        }
    }
    Ok(())
}

/// 校验直接启动应用请求：程序路径必须为绝对路径，参数数量与长度受限，不经过 shell。
pub fn validate_launch_args(
    program: &str,
    args: &[String],
    working_dir: Option<&str>,
) -> Result<(), &'static str> {
    if program.is_empty()
        || program.len() > MAX_CONTROL_PROGRAM_BYTES
        || program.chars().any(char::is_control)
        || !Path::new(program).is_absolute()
    {
        return Err("program 必须是不含控制字符的绝对路径（最长 2048 字节）");
    }
    if args.len() > MAX_CONTROL_ARG_COUNT {
        return Err("args 最多 32 项");
    }
    for arg in args {
        if arg.len() > MAX_CONTROL_ARG_BYTES || arg.contains('\0') {
            return Err("args 单项不能超过 1024 字节或包含 NUL");
        }
    }
    if let Some(dir) = working_dir {
        if dir.is_empty()
            || dir.len() > MAX_CONTROL_PROGRAM_BYTES
            || dir.chars().any(char::is_control)
            || !Path::new(dir).is_absolute()
        {
            return Err("working_dir 必须是不含控制字符的绝对路径（最长 2048 字节）");
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum ControlAction {
    Capabilities {},
    Windows {},
    Observe {
        #[serde(default)]
        window_id: Option<String>,
    },
    Act {
        frame_id: String,
        steps: Vec<ControlStep>,
    },
    Launch {
        program: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        working_dir: Option<String>,
    },
    UiaTree {
        window_id: String,
        #[serde(default)]
        max_nodes: Option<u32>,
    },
    UiaAct {
        node_id: String,
        operation: UiaAction,
        #[serde(default)]
        value: Option<String>,
    },
    Shell {
        command: String,
        #[serde(default)]
        working_dir: Option<String>,
        #[serde(default)]
        timeout_ms: Option<u32>,
    },
    ClipboardGet {},
    ClipboardSet {
        text: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum GuestRequest {
    Ping {},
    List {},
    WaitDownloads {
        timeout_secs: u64,
        #[serde(default)]
        target_file_id: Option<String>,
    },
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
    Windows {},
    Capture {
        window_id: String,
    },
    Control {
        action: ControlAction,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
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
    ControlInfo {
        info: ControlInfo,
    },
    ControlWindows {
        windows: Vec<ControlWindowInfo>,
    },
    ControlAct {
        outcome: ActOutcome,
    },
    ControlLaunched {
        pid: u32,
    },
    ControlUiaTree {
        nodes: Vec<UiaNodeInfo>,
        truncated: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_origin: Option<[i32; 2]>,
    },
    ControlUiaAct {
        operation: UiaAction,
    },
    ControlShell {
        output: ShellOutput,
    },
    ControlClipboard {
        text: String,
        truncated: bool,
    },
    ControlClipboardSet {
        chars: u32,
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
    /// 仅桌面控制的 observe 响应携带；普通下载器窗口截图省略此字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<ObserveMeta>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlInfo {
    pub enabled: bool,
    pub screen_width: u32,
    pub screen_height: u32,
    pub max_steps: u32,
    pub max_seconds: u64,
    pub max_text_bytes: u32,
    #[serde(default)]
    pub monitors: Vec<MonitorInfo>,
    #[serde(default)]
    pub virtual_screen_x: i32,
    #[serde(default)]
    pub virtual_screen_y: i32,
    #[serde(default)]
    pub virtual_screen_width: u32,
    #[serde(default)]
    pub virtual_screen_height: u32,
    #[serde(default)]
    pub frame_ttl_secs: u64,
    #[serde(default)]
    pub max_frames: u32,
    #[serde(default)]
    pub max_uia_nodes: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UiaAction {
    Invoke,
    SetValue,
    Toggle,
    Select,
    Expand,
    Collapse,
    Focus,
    ScrollIntoView,
}

impl UiaAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Invoke => "invoke",
            Self::SetValue => "set_value",
            Self::Toggle => "toggle",
            Self::Select => "select",
            Self::Expand => "expand",
            Self::Collapse => "collapse",
            Self::Focus => "focus",
            Self::ScrollIntoView => "scroll_into_view",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiaRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiaNodeInfo {
    pub node_id: String,
    pub depth: u32,
    pub control_type: String,
    pub name: String,
    #[serde(default)]
    pub automation_id: String,
    #[serde(default)]
    pub value: Option<String>,
    pub enabled: bool,
    pub offscreen: bool,
    pub focused: bool,
    pub focusable: bool,
    pub bounds: UiaRect,
    pub actions: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellOutput {
    #[serde(default)]
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub truncated: bool,
    pub duration_ms: u64,
}

/// 校验 UIA 语义动作的参数：仅 set_value 允许且必须提供不超过 4096 字节的值。
pub fn validate_uia_act(action: UiaAction, value: Option<&str>) -> Result<(), &'static str> {
    match (action, value) {
        (UiaAction::SetValue, Some(v)) => {
            if v.len() > MAX_UIA_VALUE_BYTES {
                return Err("value 超过 4096 字节上限");
            }
            if v.contains('\0') {
                return Err("value 不允许 NUL 字符");
            }
            Ok(())
        }
        (UiaAction::SetValue, None) => Err("set_value 动作必须提供 value"),
        (_, Some(_)) => Err("只有 set_value 动作可以携带 value"),
        (_, None) => Ok(()),
    }
}

/// 校验虚拟机内 shell 请求；命令以独立参数通过 PowerShell 编码执行，不拼接 shell 命令行。
pub fn validate_shell_args(
    command: &str,
    working_dir: Option<&str>,
    timeout_ms: Option<u32>,
) -> Result<(), &'static str> {
    if command.trim().is_empty() || command.len() > MAX_SHELL_COMMAND_BYTES || command.contains('\0') {
        return Err("command 不能为空、不能含 NUL 且不能超过 8192 字节");
    }
    if let Some(ms) = timeout_ms {
        if !(MIN_SHELL_TIMEOUT_MS..=MAX_SHELL_TIMEOUT_MS).contains(&ms) {
            return Err("timeout_ms 必须在 100 到 120000 之间");
        }
    }
    if let Some(dir) = working_dir {
        if dir.is_empty()
            || dir.len() > MAX_CONTROL_PROGRAM_BYTES
            || dir.chars().any(char::is_control)
            || !Path::new(dir).is_absolute()
        {
            return Err("working_dir 必须是不含控制字符的绝对路径（最长 2048 字节）");
        }
    }
    Ok(())
}

pub fn validate_clipboard_set(text: &str) -> Result<(), &'static str> {
    if text.len() > MAX_CLIPBOARD_BYTES {
        return Err("剪贴板文本不能超过 16384 字节（UTF-8）");
    }
    if text.contains('\0') {
        return Err("剪贴板文本不允许 NUL 字符");
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlWindowInfo {
    pub window_id: String,
    #[serde(default)]
    pub x: i32,
    #[serde(default)]
    pub y: i32,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub pid: u32,
    pub minimized: bool,
    pub foreground: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObserveMeta {
    pub frame_id: String,
    #[serde(default)]
    pub window_id: Option<String>,
    pub origin_x: i32,
    pub origin_y: i32,
    pub screen_width: u32,
    pub screen_height: u32,
    #[serde(default)]
    pub cursor_x: Option<i32>,
    #[serde(default)]
    pub cursor_y: Option<i32>,
    pub cursor_visible: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActOutcome {
    pub completed: bool,
    pub applied_steps: u32,
    pub total_steps: u32,
    #[serde(default)]
    pub failed_step: Option<u32>,
    #[serde(default)]
    pub error_code: Option<ErrorCode>,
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
    ScanIncomplete,
    ProcessMonitoringUnconfigured,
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
            Self::ScanIncomplete => "下载目录扫描不完整（条目/深度超限或目录不可读），无法确认无临时标记",
            Self::ProcessMonitoringUnconfigured => "未配置下载器进程名，无法进行进程 I/O 监控，拒绝判定完工",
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
    /// 目录扫描是否因条目/深度上限或不可读目录而不完整（独立于任务列表截断）。
    #[serde(default)]
    pub scan_truncated: bool,
    /// 是否配置了至少一个下载器/进程名用于进程 I/O 监控。
    #[serde(default)]
    pub process_monitoring_configured: bool,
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
        bad[0] = 3;
        assert!(decode_frame_plaintext(&bad).is_err());
        let mut bad = raw;
        bad[1] = 99;
        assert!(decode_frame_plaintext(&bad).is_err());
    }

    #[test]
    fn request_unknown_fields_and_unknown_ops_are_rejected() {
        let req: GuestRequest =
            serde_json::from_str(r#"{"op":"pull","file_id":"f-abcdefgh"}"#).unwrap();
        assert!(matches!(req, GuestRequest::Pull { .. }));
        assert!(
            serde_json::from_str::<GuestRequest>(
                r#"{"op":"pull","file_id":"f-abcdefgh","extra":1}"#
            )
            .is_err(),
            "请求结构必须拒绝未知字段"
        );
        let req: GuestRequest = serde_json::from_str(
            r#"{"op":"control","action":{"action":"observe","window_id":null}}"#,
        )
        .unwrap_or_else(|_| panic!("observe 允许显式 null window_id"));
        assert!(matches!(req, GuestRequest::Control { .. }));
        assert!(
            serde_json::from_str::<GuestRequest>(
                r#"{"op":"control","action":{"action":"observe","extra":1}}"#
            )
            .is_err(),
            "控制动作结构必须拒绝未知字段"
        );
        assert!(
            serde_json::from_str::<GuestRequest>(
                r#"{"op":"control","action":{"action":"windows","extra":1}}"#
            )
            .is_err()
        );
        assert!(serde_json::from_str::<GuestRequest>(r#"{"op":"windows","extra":1}"#).is_err());
        assert!(serde_json::from_str::<GuestRequest>(r#"{"op":"ping","extra":1}"#).is_err());
        assert!(serde_json::from_str::<GuestRequest>(r#"{"op":"windows"}"#).is_ok());
        assert!(serde_json::from_str::<GuestRequest>(r#"{"op":"delete_all"}"#).is_err());
        assert!(serde_json::from_str::<GuestRequest>(r#"{"op":"pull"}"#).is_err());
    }

    #[test]
    fn control_steps_validate_and_roundtrip() {
        let steps: Vec<ControlStep> = serde_json::from_str(
            r#"[
                {"type":"click","x":10,"y":20,"button":"right","count":2},
                {"type":"move","x":5,"y":6},
                {"type":"drag","from_x":1,"from_y":2,"to_x":30,"to_y":40,"duration_ms":500},
                {"type":"scroll","delta":-3,"horizontal":true,"x":2,"y":3},
                {"type":"type","text":"你好 VmFerry\r\n"},
                {"type":"key","key":"enter"},
                {"type":"hotkey","keys":["ctrl","shift","s"]},
                {"type":"wait","ms":100},
                {"type":"focus"}
            ]"#,
        )
        .unwrap();
        validate_control_steps(&steps).unwrap();
        let encoded = serde_json::to_string(&steps).unwrap();
        let decoded: Vec<ControlStep> = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.len(), 9);
        assert!(
            serde_json::from_str::<Vec<ControlStep>>(
                r#"[{"type":"click","x":1,"y":2,"buton":"right"}]"#
            )
            .is_err(),
            "动作中的未知字段（例如拼错的 button）必须拒绝，不能静默按默认值执行"
        );
        let bad: Vec<ControlStep> =
            serde_json::from_str(r#"[{"type":"click","x":1,"y":2,"count":4}]"#).unwrap();
        assert!(validate_control_steps(&bad).is_err());
        let bad: Vec<ControlStep> =
            serde_json::from_str(r#"[{"type":"scroll","delta":0}]"#).unwrap();
        assert!(validate_control_steps(&bad).is_err());
        let bad: Vec<ControlStep> =
            serde_json::from_str(r#"[{"type":"scroll","delta":1,"x":1}]"#).unwrap();
        assert!(validate_control_steps(&bad).is_err());
        let bad: Vec<ControlStep> =
            serde_json::from_str(r#"[{"type":"hotkey","keys":["ctrl"]}]"#).unwrap();
        assert!(validate_control_steps(&bad).is_err());
        let bad: Vec<ControlStep> =
            serde_json::from_str(r#"[{"type":"wait","ms":10001}]"#).unwrap();
        assert!(validate_control_steps(&bad).is_err());
        let bad: Vec<ControlStep> =
            serde_json::from_str(r#"[{"type":"drag","from_x":0,"from_y":0,"to_x":1,"to_y":1,"duration_ms":5000},{"type":"drag","from_x":0,"from_y":0,"to_x":1,"to_y":1,"duration_ms":5000},{"type":"drag","from_x":0,"from_y":0,"to_x":1,"to_y":1,"duration_ms":5000},{"type":"drag","from_x":0,"from_y":0,"to_x":1,"to_y":1,"duration_ms":5000},{"type":"drag","from_x":0,"from_y":0,"to_x":1,"to_y":1,"duration_ms":5000},{"type":"drag","from_x":0,"from_y":0,"to_x":1,"to_y":1,"duration_ms":5000},{"type":"drag","from_x":0,"from_y":0,"to_x":1,"to_y":1,"duration_ms":5000}]"#).unwrap();
        assert!(validate_control_steps(&bad).is_err());
        let bad: Vec<ControlStep> =
            serde_json::from_str(r#"[{"type":"type","text":"ok"},{"type":"type","text":"bad\u0000"}]"#).unwrap();
        assert!(validate_control_steps(&bad).is_err());
        let mut many = Vec::new();
        for _ in 0..=MAX_CONTROL_STEPS {
            many.push(ControlStep::Wait { ms: 0 });
        }
        assert!(validate_control_steps(&many).is_err());
        let big = vec![ControlStep::Type {
            text: "a".repeat(MAX_CONTROL_TEXT_BYTES + 1),
        }];
        assert!(validate_control_steps(&big).is_err());
        let _: GuestRequest =
            serde_json::from_str(r#"{"op":"control","action":{"action":"observe"}}"#).unwrap();
    }

    #[test]
    fn launch_args_validation_rejects_relative_program_and_oversized_args() {
        validate_launch_args(r"C:\Windows\System32\notepad.exe", &[], None).unwrap();
        assert!(validate_launch_args("notepad.exe", &[], None).is_err());
        assert!(validate_launch_args("", &[], None).is_err());
        assert!(validate_launch_args(
            "C:\\Windows\\System32\\notepad.exe",
            &["a".repeat(MAX_CONTROL_ARG_BYTES + 1)],
            None
        )
        .is_err());
        let too_many = vec!["x".to_string(); MAX_CONTROL_ARG_COUNT + 1];
        assert!(validate_launch_args("C:\\Windows\\System32\\cmd.exe", &too_many, None).is_err());
        assert!(validate_launch_args("C:\\Windows\\System32\\cmd.exe", &[], Some("relative")).is_err());
    }

    #[test]
    fn uia_shell_and_clipboard_requests_are_validated_and_roundtrip() {
        assert!(validate_uia_act(UiaAction::Invoke, None).is_ok());
        assert!(validate_uia_act(UiaAction::Invoke, Some("x")).is_err());
        assert!(validate_uia_act(UiaAction::SetValue, None).is_err());
        assert!(validate_uia_act(UiaAction::SetValue, Some("")).is_ok());
        assert!(validate_uia_act(UiaAction::SetValue, Some("x\0y")).is_err());
        assert!(validate_uia_act(
            UiaAction::SetValue,
            Some(&"a".repeat(MAX_UIA_VALUE_BYTES + 1))
        )
        .is_err());
        let req: GuestRequest = serde_json::from_str(
            r#"{"op":"control","action":{"action":"uia_act","node_id":"u-abcdefgh","operation":"invoke"}}"#,
        )
        .unwrap();
        assert!(matches!(req, GuestRequest::Control { .. }));

        validate_shell_args("Write-Output hello", None, None).unwrap();
        validate_shell_args("Write-Output hello", Some(r"C:\Windows"), Some(100)).unwrap();
        assert!(validate_shell_args("", None, None).is_err());
        assert!(validate_shell_args("   ", None, None).is_err());
        assert!(validate_shell_args("x\0y", None, None).is_err());
        assert!(validate_shell_args(&"a".repeat(MAX_SHELL_COMMAND_BYTES + 1), None, None).is_err());
        assert!(validate_shell_args("x", None, Some(99)).is_err());
        assert!(validate_shell_args("x", None, Some(MAX_SHELL_TIMEOUT_MS + 1)).is_err());
        assert!(validate_shell_args("x", Some("relative"), None).is_err());
        assert_eq!(shell_wire_timeout_ms(None), 40_000);
        assert_eq!(shell_wire_timeout_ms(Some(100)), 10_100);
        assert_eq!(shell_wire_timeout_ms(Some(120_000)), 130_000);
        let _: GuestRequest = serde_json::from_str(
            r#"{"op":"control","action":{"action":"shell","command":"echo hi","timeout_ms":1000}}"#,
        )
        .unwrap();

        validate_clipboard_set("").unwrap();
        validate_clipboard_set("你好 clipboard").unwrap();
        assert!(validate_clipboard_set(&"a".repeat(MAX_CLIPBOARD_BYTES + 1)).is_err());
        assert!(validate_clipboard_set("a\0b").is_err());
        let _: GuestRequest = serde_json::from_str(
            r#"{"op":"control","action":{"action":"clipboard_set","text":"hello"}}"#,
        )
        .unwrap();
        let _: GuestRequest =
            serde_json::from_str(r#"{"op":"control","action":{"action":"clipboard_get"}}"#).unwrap();
    }
}
