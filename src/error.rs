//! 宿主机端统一错误：错误码稳定可断言，错误消息全部由宿主机常量或本地可信配置生成。

use std::fmt;

use crate::protocol::ErrorCode;

#[derive(Debug, Clone)]
pub struct AppError {
    pub code: &'static str,
    pub message: String,
    pub details: Option<serde_json::Value>,
}

impl AppError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: None,
        }
    }

    pub fn with_details(mut self, details: serde_json::Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new("invalid_argument", message)
    }

    pub fn config(message: impl Into<String>) -> Self {
        Self::new("config_error", message)
    }

    pub fn io(context: &'static str, error: &std::io::Error) -> Self {
        // 不把可能带有不可信文件名的原始 OS 文本交给 MCP；诊断写 stderr。
        eprintln!("[vmferry-host] IO 失败（{context}）：{:?}", error.kind());
        Self::new("io_error", format!("{context}失败"))
    }

    pub fn from_guest(code: ErrorCode) -> Self {
        Self::new(guest_error_code(code), code.zh())
    }

    pub fn retryable(&self) -> bool {
        matches!(
            self.code,
            "timeout"
                | "connection_failed"
                | "clipboard_busy"
                | "file_changed"
                | "not_complete"
                | "frame_expired"
                | "foreground_changed"
                | "window_not_found"
                | "uia_node_not_found"
                | "step_failed"
                | "unknown_id"
        )
    }

    pub fn suggested_next_tool(&self) -> Option<&'static str> {
        match self.code {
            "frame_expired" | "foreground_changed" | "out_of_bounds" | "step_failed" => {
                Some("vmferry_vm_observe")
            }
            "window_not_found" | "window_unavailable" => Some("vmferry_vm_windows_list"),
            "uia_node_not_found" => Some("vmferry_vm_uia_tree"),
            "not_complete" | "not_found" | "file_changed" => Some("vmferry_downloads_list"),
            "control_disabled" => Some("vmferry_vm_info"),
            "ocr_disabled" => Some("vmferry_config_update"),
            _ => None,
        }
    }

    pub fn to_json(&self) -> serde_json::Value {
        let mut err = serde_json::Map::new();
        err.insert("code".into(), serde_json::json!(self.code));
        err.insert("message".into(), serde_json::json!(self.message));
        err.insert("retryable".into(), serde_json::json!(self.retryable()));
        if let Some(next) = self.suggested_next_tool() {
            err.insert("suggested_next_tool".into(), serde_json::json!(next));
        }
        if let Some(details) = &self.details {
            err.insert("details".into(), details.clone());
        }
        serde_json::json!({
            "ok": false,
            "error": serde_json::Value::Object(err)
        })
    }

    pub fn display_zh(&self) -> String {
        format!("错误 [{}]：{}", self.code, self.message)
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.code, self.message)
    }
}

impl std::error::Error for AppError {}

pub fn guest_error_code(code: ErrorCode) -> &'static str {
    match code {
        ErrorCode::BadRequest => "bad_request",
        ErrorCode::InvalidUrl => "invalid_url",
        ErrorCode::SchemeNotAllowed => "scheme_not_allowed",
        ErrorCode::DownloaderNotFound => "downloader_not_found",
        ErrorCode::NoDownloaderForScheme => "no_downloader_for_scheme",
        ErrorCode::LaunchFailed => "launch_failed",
        ErrorCode::NotFound => "not_found",
        ErrorCode::NotComplete => "not_complete",
        ErrorCode::PathDenied => "path_denied",
        ErrorCode::FileChanged => "file_changed",
        ErrorCode::IoError => "guest_io_error",
        ErrorCode::WindowNotFound => "window_not_found",
        ErrorCode::WindowUnavailable => "window_unavailable",
        ErrorCode::ControlDisabled => "control_disabled",
        ErrorCode::DesktopUnavailable => "desktop_unavailable",
        ErrorCode::FrameExpired => "frame_expired",
        ErrorCode::FocusFailed => "focus_failed",
        ErrorCode::ForegroundChanged => "foreground_changed",
        ErrorCode::InputFailed => "input_failed",
        ErrorCode::InvalidKey => "invalid_key",
        ErrorCode::OutOfBounds => "out_of_bounds",
        ErrorCode::UiaUnavailable => "uia_unavailable",
        ErrorCode::UiaNodeNotFound => "uia_node_not_found",
        ErrorCode::UiaUnsupported => "uia_unsupported",
        ErrorCode::UiaActionFailed => "uia_action_failed",
        ErrorCode::ShellFailed => "shell_failed",
        ErrorCode::ClipboardUnavailable => "clipboard_unavailable",
        ErrorCode::ClipboardBusy => "clipboard_busy",
        ErrorCode::TooLarge => "too_large",
        ErrorCode::UnsupportedProtocol => "unsupported_protocol",
        ErrorCode::Internal => "guest_internal_error",
    }
}
