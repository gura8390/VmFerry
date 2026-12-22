//! 宿主机与虚拟机配置、校验、密钥初始化及持久化。

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::crypto::{generate_keypair, key_fingerprint, parse_key_hex};
use crate::error::AppError;
use crate::protocol::{
    MAX_LIST_ENTRIES_HARD_LIMIT, MAX_SCREENSHOT_BYTES_HARD_LIMIT, MAX_SCREENSHOT_PIXELS_HARD_LIMIT,
    MAX_TRANSFER_BYTES_HARD_LIMIT,
};
use crate::sanitize::{
    is_valid_downloader_name, is_valid_scheme, random_hex,
};

pub const DEFAULT_MAX_TRANSFER_BYTES: u64 = 64 * 1024 * 1024 * 1024;
pub const DEFAULT_MAX_SCREENSHOT_BYTES: u64 = 8 * 1024 * 1024;
pub const DEFAULT_MAX_CONNECT_TIMEOUT_MS: u64 = 3000;
pub const DEFAULT_IO_TIMEOUT_MS: u64 = 30_000;
pub const DEFAULT_MAX_LIST_ENTRIES: usize = 200;
pub const DEFAULT_OCR_TIMEOUT_SECS: u64 = 30;
pub const DEFAULT_SETTLE_SECS: u64 = 12;
pub const DEFAULT_STALL_SECS: u64 = 120;
pub const DEFAULT_WRITE_THRESHOLD_BPS: u64 = 64 * 1024;
pub const DEFAULT_SAMPLE_INTERVAL_MS: u64 = 250;
pub const DEFAULT_GUEST_MAX_SCAN_ENTRIES: usize = 5000;
pub const DEFAULT_GUEST_MAX_SCAN_DEPTH: usize = 8;
pub const DEFAULT_GUEST_MAX_CONNECTIONS: usize = 4;
pub const DEFAULT_GUEST_MAX_WINDOWS: usize = 32;

fn default_allowed_schemes() -> Vec<String> {
    ["http", "https", "thunder", "magnet", "ed2k", "baiduyun", "quark", "qqdl"]
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

fn default_ocr_language() -> String {
    "v6_tiny".to_string()
}

fn default_ocr_args() -> Vec<String> {
    ["--path", "{image}", "--language", "{language}", "--output", "{output}"]
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

fn default_ocr_timeout() -> u64 {
    DEFAULT_OCR_TIMEOUT_SECS
}

fn default_ocr_output_format() -> String {
    "text".to_string()
}

fn default_connect_timeout() -> u64 {
    DEFAULT_MAX_CONNECT_TIMEOUT_MS
}

fn default_io_timeout() -> u64 {
    DEFAULT_IO_TIMEOUT_MS
}

fn default_max_transfer() -> u64 {
    DEFAULT_MAX_TRANSFER_BYTES
}

fn default_max_list() -> usize {
    DEFAULT_MAX_LIST_ENTRIES
}

fn default_max_screenshot() -> u64 {
    DEFAULT_MAX_SCREENSHOT_BYTES
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OcrConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub program: String,
    #[serde(default = "default_ocr_language")]
    pub language: String,
    #[serde(default = "default_ocr_args")]
    pub args: Vec<String>,
    #[serde(default = "default_ocr_timeout")]
    pub timeout_secs: u64,
    /// OCR 启用且执行识别时，默认省略 MCP 响应中的 Base64 PNG（纯文本 + 强制 OCR 工作流省图 Token）。
    #[serde(default)]
    pub omit_image: bool,
    /// 调 observe / capture 未显式传 ocr 参数时，是否自动执行本地 OCR。
    #[serde(default)]
    pub auto_on_observe: bool,
    /// OCR 输出格式："text"（纯文本）或 "boxes"（调用 --json 并解析文字框中心点击坐标 @(x,y)）。
    #[serde(default = "default_ocr_output_format")]
    pub output_format: String,
}

impl Default for OcrConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            program: String::new(),
            language: default_ocr_language(),
            args: default_ocr_args(),
            timeout_secs: default_ocr_timeout(),
            omit_image: false,
            auto_on_observe: false,
            output_format: default_ocr_output_format(),
        }
    }
}

impl OcrConfig {
    pub fn validate(&self, check_program_exists: bool) -> Result<(), AppError> {
        if self.language.is_empty()
            || self.language.len() > 32
            || !self
                .language
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        {
            return Err(AppError::config("ocr.language 只能包含 1 到 32 位字母、数字、点、下划线或连字符"));
        }
        if self.timeout_secs == 0 || self.timeout_secs > 300 {
            return Err(AppError::config("ocr.timeout_secs 必须在 1 到 300 之间"));
        }
        if !matches!(self.output_format.as_str(), "text" | "boxes") {
            return Err(AppError::config("ocr.output_format 只允许 \"text\" 或 \"boxes\""));
        }
        if self.args.len() > 32 {
            return Err(AppError::config("ocr.args 最多 32 项"));
        }
        let mut has_image = false;
        let mut has_output = false;
        for arg in &self.args {
            if arg.len() > 1024 || arg.contains('\0') {
                return Err(AppError::config("ocr.args 单项过长或包含 NUL"));
            }
            has_image |= arg.contains("{image}");
            has_output |= arg.contains("{output}");
            let mut remainder = arg
                .replace("{image}", "")
                .replace("{language}", "")
                .replace("{output}", "");
            if remainder.contains('{') || remainder.contains('}') {
                return Err(AppError::config("ocr.args 只允许 {image}、{language}、{output} 三种占位符"));
            }
            remainder.clear();
        }
        if self.enabled || !self.program.is_empty() || !self.args.is_empty() {
            if !has_image || !has_output {
                return Err(AppError::config("ocr.args 必须同时包含 {image} 与 {output} 占位符"));
            }
        }
        if !self.program.is_empty() {
            let p = Path::new(&self.program);
            if !p.is_absolute() {
                return Err(AppError::config("ocr.program 必须是绝对路径"));
            }
        }
        if self.enabled {
            if self.program.is_empty() {
                return Err(AppError::config("启用 OCR 前必须配置 ocr.program"));
            }
            if check_program_exists && !Path::new(&self.program).is_file() {
                return Err(AppError::config("ocr.program 指向的文件不存在"));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub struct HostControlConfig {
    /// 是否允许宿主机 MCP/CLI 发起虚拟机桌面控制请求。只能本地修改，MCP 不提供写入口。
    #[serde(default)]
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub struct GuestControlConfig {
    /// 是否允许被动执行宿主机发来的桌面控制请求。
    #[serde(default)]
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostConfig {
    pub guest_addr: String,
    pub host_private_key: String,
    pub guest_public_key: String,
    pub inbox_dir: String,
    pub state_dir: String,
    #[serde(default = "default_connect_timeout")]
    pub connect_timeout_ms: u64,
    #[serde(default = "default_io_timeout")]
    pub io_timeout_ms: u64,
    #[serde(default = "default_max_transfer")]
    pub max_transfer_bytes: u64,
    #[serde(default = "default_max_list")]
    pub max_list_entries: usize,
    #[serde(default = "default_max_screenshot")]
    pub max_screenshot_bytes: u64,
    #[serde(default = "default_allowed_schemes")]
    pub allowed_schemes: Vec<String>,
    #[serde(default)]
    pub blocked_extensions: Vec<String>,
    #[serde(default)]
    pub ocr: OcrConfig,
    #[serde(default)]
    pub control: HostControlConfig,
}

impl HostConfig {
    pub fn guest_socket_addr(&self) -> Result<SocketAddr, AppError> {
        self.guest_addr
            .parse::<SocketAddr>()
            .map_err(|_| AppError::config("guest_addr 必须是“IP:端口”形式，例如 192.168.56.101:47820"))
    }

    pub fn host_private_bytes(&self) -> Result<[u8; 32], AppError> {
        parse_key_hex(&self.host_private_key)
            .map_err(|e| AppError::config(format!("host_private_key 无效：{e}")))
    }

    pub fn guest_public_bytes(&self) -> Result<[u8; 32], AppError> {
        parse_key_hex(&self.guest_public_key)
            .map_err(|e| AppError::config(format!("guest_public_key 无效：{e}")))
    }

    pub fn validate(&self, check_ocr_program: bool) -> Result<(), AppError> {
        let addr = self.guest_socket_addr()?;
        if addr.port() == 0 {
            return Err(AppError::config("guest_addr 的端口不能为 0"));
        }
        self.host_private_bytes()?;
        self.guest_public_bytes()?;
        for (label, raw) in [("inbox_dir", &self.inbox_dir), ("state_dir", &self.state_dir)] {
            let p = Path::new(raw);
            if raw.is_empty() || !p.is_absolute() {
                return Err(AppError::config(format!("{label} 必须是绝对路径")));
            }
        }
        if Path::new(&self.inbox_dir) == Path::new(&self.state_dir) {
            return Err(AppError::config("inbox_dir 与 state_dir 不能是同一个目录"));
        }
        if !(200..=60_000).contains(&self.connect_timeout_ms) {
            return Err(AppError::config("connect_timeout_ms 必须在 200 到 60000 之间"));
        }
        if !(1000..=600_000).contains(&self.io_timeout_ms) {
            return Err(AppError::config("io_timeout_ms 必须在 1000 到 600000 之间"));
        }
        if self.max_transfer_bytes == 0 || self.max_transfer_bytes > MAX_TRANSFER_BYTES_HARD_LIMIT {
            return Err(AppError::config("max_transfer_bytes 超出允许范围（1 字节到 1 TiB）"));
        }
        if !(1..=MAX_LIST_ENTRIES_HARD_LIMIT).contains(&self.max_list_entries) {
            return Err(AppError::config("max_list_entries 必须在 1 到 500 之间"));
        }
        if !(65_536..=MAX_SCREENSHOT_BYTES_HARD_LIMIT).contains(&self.max_screenshot_bytes) {
            return Err(AppError::config("max_screenshot_bytes 必须在 64 KiB 到 32 MiB 之间"));
        }
        if self.allowed_schemes.is_empty() || self.allowed_schemes.len() > 32 {
            return Err(AppError::config("allowed_schemes 必须包含 1 到 32 个协议"));
        }
        let mut seen = HashSet::new();
        for scheme in &self.allowed_schemes {
            if !is_valid_scheme(scheme) || scheme != &scheme.to_ascii_lowercase() {
                return Err(AppError::config(format!("allowed_schemes 包含无效协议：{scheme}")));
            }
            if !seen.insert(scheme.as_str()) {
                return Err(AppError::config(format!("allowed_schemes 存在重复协议：{scheme}")));
            }
        }
        if self.blocked_extensions.len() > 64 {
            return Err(AppError::config("blocked_extensions 最多 64 项"));
        }
        for ext in &self.blocked_extensions {
            if ext.len() < 2
                || ext.len() > 17
                || !ext.starts_with('.')
                || !ext[1..].bytes().all(|b| b.is_ascii_alphanumeric())
            {
                return Err(AppError::config(format!("blocked_extensions 含无效扩展名：{ext}")));
            }
        }
        self.ocr.validate(check_ocr_program)?;
        Ok(())
    }

    pub fn redacted_json(&self) -> serde_json::Value {
        let (guest_fp, ocr_program_present) = {
            let fp = self
                .guest_public_bytes()
                .map(|k| key_fingerprint(&k))
                .unwrap_or_else(|_| "无效".to_string());
            (fp, Path::new(&self.ocr.program).is_file())
        };
        serde_json::json!({
            "guest_addr": self.guest_addr,
            "host_private_key": "已配置（隐藏）",
            "guest_public_key_fingerprint": guest_fp,
            "inbox_dir": self.inbox_dir,
            "state_dir": self.state_dir,
            "connect_timeout_ms": self.connect_timeout_ms,
            "io_timeout_ms": self.io_timeout_ms,
            "max_transfer_bytes": self.max_transfer_bytes,
            "max_list_entries": self.max_list_entries,
            "max_screenshot_bytes": self.max_screenshot_bytes,
            "allowed_schemes": self.allowed_schemes,
            "blocked_extensions": self.blocked_extensions,
            "ocr": {
                "enabled": self.ocr.enabled,
                "program": self.ocr.program,
                "program_exists": ocr_program_present,
                "language": self.ocr.language,
                "timeout_secs": self.ocr.timeout_secs,
                "args": self.ocr.args,
            },
            "mutable_settings": ["ocr.enabled"],
            "control": { "enabled": self.control.enabled }
        })
    }
}

pub fn load_host_config(path: &Path) -> Result<HostConfig, AppError> {
    let text = fs::read_to_string(path)
        .map_err(|e| AppError::config(format!("无法读取宿主机配置 {}：{}", path.display(), e)))?;
    let cfg: HostConfig = toml::from_str(&text)
        .map_err(|e| AppError::config(format!("宿主机配置格式错误：{e}")))?;
    cfg.validate(true)?;
    Ok(cfg)
}

pub fn save_host_config_atomic(path: &Path, cfg: &HostConfig) -> Result<(), AppError> {
    cfg.validate(true)?;
    let text = toml::to_string_pretty(cfg)
        .map_err(|e| AppError::config(format!("无法序列化宿主机配置：{e}")))?;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let tmp = parent.join(format!(".vmferry-config-{}.tmp", random_hex(8)));
    let write_result = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(AppError::io("写入临时配置文件", &e));
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(AppError::io("替换宿主机配置文件", &e));
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct PreparedHostDirs {
    pub inbox_dir: PathBuf,
    pub state_dir: PathBuf,
}

pub fn prepare_host_dirs(cfg: &HostConfig) -> Result<PreparedHostDirs, AppError> {
    let inbox = prepare_dir(&cfg.inbox_dir, "收件箱目录")?;
    let state = prepare_dir(&cfg.state_dir, "状态目录")?;
    if inbox == state {
        return Err(AppError::config("inbox_dir 与 state_dir 解析后指向同一目录"));
    }
    Ok(PreparedHostDirs {
        inbox_dir: inbox,
        state_dir: state,
    })
}

fn prepare_dir(raw: &str, label: &str) -> Result<PathBuf, AppError> {
    let p = PathBuf::from(raw);
    fs::create_dir_all(&p)
        .map_err(|e| AppError::config(format!("无法创建{label} {}：{}", p.display(), e)))?;
    let canonical = fs::canonicalize(&p)
        .map_err(|e| AppError::config(format!("无法解析{label} {}：{}", p.display(), e)))?;
    let meta = fs::metadata(&canonical)
        .map_err(|e| AppError::config(format!("无法读取{label}属性：{e}")))?;
    if !meta.is_dir() {
        return Err(AppError::config(format!("{label}不是目录")));
    }
    Ok(canonical)
}

// ---------------------------------------------------------------------------
// 虚拟机端配置
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DownloaderConfig {
    pub name: String,
    pub protocols: Vec<String>,
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuestConfig {
    pub listen_addr: String,
    pub download_dir: String,
    pub guest_private_key: String,
    pub host_public_key: String,
    #[serde(default)]
    pub process_names: Vec<String>,
    #[serde(default)]
    pub downloaders: Vec<DownloaderConfig>,
    #[serde(default = "default_settle_secs")]
    pub settle_secs: u64,
    #[serde(default = "default_stall_secs")]
    pub stall_secs: u64,
    #[serde(default = "default_write_threshold")]
    pub write_threshold_bps: u64,
    #[serde(default = "default_sample_interval")]
    pub sample_interval_ms: u64,
    #[serde(default = "default_max_list")]
    pub max_list_entries: usize,
    #[serde(default = "default_guest_scan_entries")]
    pub max_scan_entries: usize,
    #[serde(default = "default_guest_scan_depth")]
    pub max_scan_depth: usize,
    #[serde(default = "default_guest_max_connections")]
    pub max_connections: usize,
    #[serde(default = "default_max_url_bytes")]
    pub max_url_bytes: usize,
    #[serde(default = "default_max_screenshot")]
    pub max_screenshot_bytes: u64,
    #[serde(default = "default_guest_max_pixels")]
    pub max_screenshot_pixels: u64,
    #[serde(default = "default_guest_max_windows")]
    pub max_windows: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_downloader: Option<String>,
    #[serde(default)]
    pub control: GuestControlConfig,
}

fn default_settle_secs() -> u64 {
    DEFAULT_SETTLE_SECS
}
fn default_stall_secs() -> u64 {
    DEFAULT_STALL_SECS
}
fn default_write_threshold() -> u64 {
    DEFAULT_WRITE_THRESHOLD_BPS
}
fn default_sample_interval() -> u64 {
    DEFAULT_SAMPLE_INTERVAL_MS
}
fn default_guest_scan_entries() -> usize {
    DEFAULT_GUEST_MAX_SCAN_ENTRIES
}
fn default_guest_scan_depth() -> usize {
    DEFAULT_GUEST_MAX_SCAN_DEPTH
}
fn default_guest_max_connections() -> usize {
    DEFAULT_GUEST_MAX_CONNECTIONS
}
fn default_max_url_bytes() -> usize {
    crate::protocol::DEFAULT_MAX_URL_BYTES
}
fn default_guest_max_pixels() -> u64 {
    MAX_SCREENSHOT_PIXELS_HARD_LIMIT
}
fn default_guest_max_windows() -> usize {
    DEFAULT_GUEST_MAX_WINDOWS
}

impl GuestConfig {
    pub fn listen_socket_addr(&self) -> Result<SocketAddr, AppError> {
        self.listen_addr
            .parse::<SocketAddr>()
            .map_err(|_| AppError::config("listen_addr 必须是“IP:端口”形式，例如 0.0.0.0:47820"))
    }

    pub fn guest_private_bytes(&self) -> Result<[u8; 32], AppError> {
        parse_key_hex(&self.guest_private_key)
            .map_err(|e| AppError::config(format!("guest_private_key 无效：{e}")))
    }

    pub fn host_public_bytes(&self) -> Result<[u8; 32], AppError> {
        parse_key_hex(&self.host_public_key)
            .map_err(|e| AppError::config(format!("host_public_key 无效：{e}")))
    }

    pub fn validate(&self, check_program_files: bool) -> Result<(), AppError> {
        self.listen_socket_addr()?;
        self.guest_private_bytes()?;
        self.host_public_bytes()?;
        let dl = Path::new(&self.download_dir);
        if self.download_dir.is_empty() || !dl.is_absolute() {
            return Err(AppError::config("download_dir 必须是绝对路径"));
        }
        if !(1..=3600).contains(&self.settle_secs) {
            return Err(AppError::config("settle_secs 必须在 1 到 3600 之间"));
        }
        if !(self.settle_secs..=86_400).contains(&self.stall_secs) {
            return Err(AppError::config("stall_secs 必须在 settle_secs 到 86400 之间"));
        }
        if self.write_threshold_bps > 1024 * 1024 * 1024 {
            return Err(AppError::config("write_threshold_bps 不能超过 1 GiB/s"));
        }
        if !(50..=2000).contains(&self.sample_interval_ms) {
            return Err(AppError::config("sample_interval_ms 必须在 50 到 2000 之间"));
        }
        if !(1..=MAX_LIST_ENTRIES_HARD_LIMIT).contains(&self.max_list_entries) {
            return Err(AppError::config("max_list_entries 必须在 1 到 500 之间"));
        }
        if !(1..=20_000).contains(&self.max_scan_entries) {
            return Err(AppError::config("max_scan_entries 必须在 1 到 20000 之间"));
        }
        if !(1..=32).contains(&self.max_scan_depth) {
            return Err(AppError::config("max_scan_depth 必须在 1 到 32 之间"));
        }
        if !(1..=32).contains(&self.max_connections) {
            return Err(AppError::config("max_connections 必须在 1 到 32 之间"));
        }
        if !(64..=8192).contains(&self.max_url_bytes) {
            return Err(AppError::config("max_url_bytes 必须在 64 到 8192 之间"));
        }
        if !(65_536..=MAX_SCREENSHOT_BYTES_HARD_LIMIT).contains(&self.max_screenshot_bytes) {
            return Err(AppError::config("max_screenshot_bytes 必须在 64 KiB 到 32 MiB 之间"));
        }
        if !(16_384..=MAX_SCREENSHOT_PIXELS_HARD_LIMIT).contains(&self.max_screenshot_pixels) {
            return Err(AppError::config("max_screenshot_pixels 超出允许范围"));
        }
        if !(1..=128).contains(&self.max_windows) {
            return Err(AppError::config("max_windows 必须在 1 到 128 之间"));
        }
        if self.process_names.len() > 32 {
            return Err(AppError::config("process_names 最多 32 项"));
        }
        for name in &self.process_names {
            validate_process_name(name)?;
        }
        if self.downloaders.len() > 16 {
            return Err(AppError::config("downloaders 最多 16 项"));
        }
        let mut names = HashSet::new();
        for d in &self.downloaders {
            if !is_valid_downloader_name(&d.name) {
                return Err(AppError::config(
                    "下载器 name 只能由 1 到 32 位小写字母、数字、下划线或连字符组成",
                ));
            }
            if !names.insert(d.name.as_str()) {
                return Err(AppError::config("downloaders 中存在重复的 name"));
            }
            if d.protocols.is_empty() || d.protocols.len() > 32 {
                return Err(AppError::config("下载器 protocols 必须包含 1 到 32 个协议"));
            }
            for p in &d.protocols {
                if !is_valid_scheme(p) || p != &p.to_ascii_lowercase() {
                    return Err(AppError::config("下载器 protocols 含无效或非小写协议"));
                }
            }
            let prog = Path::new(&d.program);
            if d.program.contains('\0') || !prog.is_absolute() {
                return Err(AppError::config("下载器 program 必须是绝对路径"));
            }
            if check_program_files && !prog.is_file() {
                return Err(AppError::config(format!(
                    "下载器 {} 的 program 指向的文件不存在",
                    d.name
                )));
            }
            if d.args.len() > 32 {
                return Err(AppError::config("下载器 args 最多 32 项"));
            }
            for a in &d.args {
                if a.len() > 1024 || a.contains('\0') {
                    return Err(AppError::config("下载器 args 单项过长或包含 NUL"));
                }
            }
        }
        if let Some(default) = &self.default_downloader {
            if !names.contains(default.as_str()) {
                return Err(AppError::config("default_downloader 未在 downloaders 中定义"));
            }
        }
        Ok(())
    }

    /// 允许抓取窗口的进程名集合（小写）：显式 process_names 与已配置下载器程序名的并集。
    pub fn allowed_process_names(&self) -> Vec<String> {
        let mut out = Vec::new();
        for n in &self.process_names {
            let lower = n.to_ascii_lowercase();
            if !out.contains(&lower) {
                out.push(lower);
            }
        }
        for d in &self.downloaders {
            if let Some(name) = Path::new(&d.program).file_name().and_then(|s| s.to_str()) {
                let lower = name.to_ascii_lowercase();
                if !out.contains(&lower) {
                    out.push(lower);
                }
            }
        }
        out
    }
}

fn validate_process_name(name: &str) -> Result<(), AppError> {
    if name.is_empty()
        || name.len() > 64
        || name == "."
        || name == ".."
        || name.contains(['/', '\\', '\0'])
        || name.chars().any(|c| c.is_control())
    {
        return Err(AppError::config("process_names 含无效进程名（只能是可执行文件名）"));
    }
    Ok(())
}

pub fn load_guest_config(path: &Path, check_program_files: bool) -> Result<GuestConfig, AppError> {
    let text = fs::read_to_string(path)
        .map_err(|e| AppError::config(format!("无法读取虚拟机端配置 {}：{}", path.display(), e)))?;
    let cfg: GuestConfig = toml::from_str(&text)
        .map_err(|e| AppError::config(format!("虚拟机端配置格式错误：{e}")))?;
    cfg.validate(check_program_files)?;
    Ok(cfg)
}

/// 创建并规范化下载根目录；根目录自身若是符号链接/目录联接则拒绝启动。
pub fn prepare_guest_root(cfg: &GuestConfig) -> Result<PathBuf, AppError> {
    let raw = PathBuf::from(&cfg.download_dir);
    fs::create_dir_all(&raw)
        .map_err(|e| AppError::config(format!("无法创建下载目录 {}：{}", raw.display(), e)))?;
    let meta = fs::symlink_metadata(&raw)
        .map_err(|e| AppError::config(format!("无法读取下载目录属性：{e}")))?;
    if !meta.is_dir() {
        return Err(AppError::config("download_dir 不是目录"));
    }
    if meta.file_type().is_symlink() || is_reparse_attrs(&meta) {
        return Err(AppError::config("download_dir 自身不能是符号链接、目录联接或其他重解析点"));
    }
    fs::canonicalize(&raw)
        .map_err(|e| AppError::config(format!("无法规范化 download_dir：{e}")))
}

pub fn is_reparse_attrs(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

/// 将 Windows 规范路径的 `\\?\` 前缀去掉，得到适合展示和写入配置的普通绝对路径。
pub fn plain_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.as_os_str().to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            let bytes = rest.as_bytes();
            if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
                return PathBuf::from(rest);
            }
        }
    }
    path.to_path_buf()
}

pub fn plain_path_string(path: &Path) -> String {
    plain_path(path).to_string_lossy().into_owned()
}

#[derive(Debug, Clone)]
pub struct SetupSummary {
    pub host_config: PathBuf,
    pub guest_config: PathBuf,
    pub inbox_dir: PathBuf,
    pub state_dir: PathBuf,
    pub guest_public_fingerprint: String,
}

fn default_ocr_program_if_present() -> String {
    // 不在源码中写死个人/工作区路径：由调用方显式 --ocr-program 或环境变量提供。
    match std::env::var("VMFERRY_OCR_PROGRAM") {
        Ok(candidate) if !candidate.trim().is_empty() => {
            let path = Path::new(&candidate);
            if path.is_absolute() && path.is_file() {
                candidate
            } else {
                String::new()
            }
        }
        _ => String::new(),
    }
}

/// 生成一套全新的宿主机/虚拟机配置与密钥。绝不覆盖已有配置文件。
pub fn create_instance(
    out_dir: &Path,
    guest_addr: &str,
    guest_download_dir: &str,
    ocr_program: Option<&str>,
) -> Result<SetupSummary, AppError> {
    let selected_ocr_program = match ocr_program {
        Some(raw) if !raw.trim().is_empty() => {
            let path = Path::new(raw);
            if path.is_absolute() && path.is_file() {
                raw.to_string()
            } else {
                return Err(AppError::config(
                    "--ocr-program 必须是存在的 OCR 可执行文件绝对路径",
                ));
            }
        }
        Some(_) => String::new(),
        None => default_ocr_program_if_present(),
    };
    let addr = guest_addr
        .parse::<SocketAddr>()
        .map_err(|_| AppError::config("guest_addr 必须是“IP:端口”形式"))?;
    if addr.port() == 0 {
        return Err(AppError::config("guest_addr 端口不能为 0"));
    }
    let out = out_dir.to_path_buf();
    fs::create_dir_all(&out)
        .map_err(|e| AppError::config(format!("无法创建输出目录 {}：{e}", out.display())))?;
    let out = plain_path(
        &fs::canonicalize(&out)
            .map_err(|e| AppError::config(format!("无法解析输出目录：{e}")))?,
    );
    let host_path = out.join("host.toml");
    let guest_path = out.join("guest.toml");
    if host_path.exists() || guest_path.exists() {
        return Err(AppError::config("输出目录已存在 host.toml 或 guest.toml，拒绝覆盖"));
    }
    let inbox_dir = out.join("Inbox");
    let state_dir = out.join("State");
    fs::create_dir_all(&inbox_dir)
        .map_err(|e| AppError::config(format!("无法创建收件箱目录：{e}")))?;
    fs::create_dir_all(&state_dir)
        .map_err(|e| AppError::config(format!("无法创建状态目录：{e}")))?;
    let (host_priv, host_pub) = generate_keypair()
        .map_err(|e| AppError::new("internal_error", format!("生成宿主机密钥失败：{e}")))?;
    let (guest_priv, guest_pub) = generate_keypair()
        .map_err(|e| AppError::new("internal_error", format!("生成虚拟机密钥失败：{e}")))?;
    let host_cfg = HostConfig {
        guest_addr: addr.to_string(),
        host_private_key: hex::encode(host_priv),
        guest_public_key: hex::encode(guest_pub),
        inbox_dir: inbox_dir.to_string_lossy().into_owned(),
        state_dir: state_dir.to_string_lossy().into_owned(),
        connect_timeout_ms: DEFAULT_MAX_CONNECT_TIMEOUT_MS,
        io_timeout_ms: DEFAULT_IO_TIMEOUT_MS,
        max_transfer_bytes: DEFAULT_MAX_TRANSFER_BYTES,
        max_list_entries: DEFAULT_MAX_LIST_ENTRIES,
        max_screenshot_bytes: DEFAULT_MAX_SCREENSHOT_BYTES,
        allowed_schemes: default_allowed_schemes(),
        blocked_extensions: Vec::new(),
        ocr: OcrConfig {
            enabled: false,
            program: selected_ocr_program,
            ..OcrConfig::default()
        },
        control: HostControlConfig::default(),
    };
    host_cfg.validate(false)?;
    let guest_cfg = GuestConfig {
        // 与宿主机 guest_addr 使用同一端口；监听所有虚拟机网卡，由虚拟机防火墙限制来源。
        listen_addr: format!("0.0.0.0:{}", addr.port()),
        download_dir: guest_download_dir.to_string(),
        guest_private_key: hex::encode(guest_priv),
        host_public_key: hex::encode(host_pub),
        process_names: Vec::new(),
        downloaders: Vec::new(),
        settle_secs: DEFAULT_SETTLE_SECS,
        stall_secs: DEFAULT_STALL_SECS,
        write_threshold_bps: DEFAULT_WRITE_THRESHOLD_BPS,
        sample_interval_ms: DEFAULT_SAMPLE_INTERVAL_MS,
        max_list_entries: DEFAULT_MAX_LIST_ENTRIES,
        max_scan_entries: DEFAULT_GUEST_MAX_SCAN_ENTRIES,
        max_scan_depth: DEFAULT_GUEST_MAX_SCAN_DEPTH,
        max_connections: DEFAULT_GUEST_MAX_CONNECTIONS,
        max_url_bytes: crate::protocol::DEFAULT_MAX_URL_BYTES,
        max_screenshot_bytes: DEFAULT_MAX_SCREENSHOT_BYTES,
        max_screenshot_pixels: MAX_SCREENSHOT_PIXELS_HARD_LIMIT,
        max_windows: DEFAULT_GUEST_MAX_WINDOWS,
        default_downloader: None,
        control: GuestControlConfig::default(),
    };
    guest_cfg.validate(false)?;
    let host_text = toml::to_string_pretty(&host_cfg)
        .map_err(|e| AppError::config(format!("无法序列化宿主机配置：{e}")))?;
    let guest_text = toml::to_string_pretty(&guest_cfg)
        .map_err(|e| AppError::config(format!("无法序列化虚拟机端配置：{e}")))?;
    write_new_file(&host_path, host_text.as_bytes())?;
    if let Err(e) = write_new_file(&guest_path, guest_text.as_bytes()) {
        let _ = fs::remove_file(&host_path);
        return Err(e);
    }
    Ok(SetupSummary {
        host_config: host_path,
        guest_config: guest_path,
        inbox_dir,
        state_dir,
        guest_public_fingerprint: key_fingerprint(&guest_pub),
    })
}

fn write_new_file(path: &Path, data: &[u8]) -> Result<(), AppError> {
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| AppError::config(format!("无法新建 {}：{e}", path.display())))?;
    f.write_all(data)
        .and_then(|_| f.sync_all())
        .map_err(|e| AppError::config(format!("写入 {} 失败：{e}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_host_config() -> HostConfig {
        let (hp, _) = generate_keypair().unwrap();
        let (_, gpub) = generate_keypair().unwrap();
        HostConfig {
            guest_addr: "192.168.56.101:47820".to_string(),
            host_private_key: hex::encode(hp),
            guest_public_key: hex::encode(gpub),
            inbox_dir: r"C:\VmFerryInbox".to_string(),
            state_dir: r"C:\VmFerryState".to_string(),
            connect_timeout_ms: 3000,
            io_timeout_ms: 30000,
            max_transfer_bytes: DEFAULT_MAX_TRANSFER_BYTES,
            max_list_entries: 200,
            max_screenshot_bytes: DEFAULT_MAX_SCREENSHOT_BYTES,
            allowed_schemes: default_allowed_schemes(),
            blocked_extensions: vec![],
            ocr: OcrConfig::default(),
            control: HostControlConfig::default(),
        }
    }

    #[test]
    fn valid_host_config_passes_and_redacts_private_key() {
        let cfg = sample_host_config();
        cfg.validate(false).unwrap();
        let v = cfg.redacted_json();
        assert_ne!(v["host_private_key"], cfg.host_private_key);
        assert!(v["host_private_key"].as_str().unwrap().contains("隐藏"));
        assert!(v["guest_public_key_fingerprint"]
            .as_str()
            .unwrap()
            .starts_with("sha256:"));
    }

    #[test]
    fn rejects_invalid_host_limits_and_schemes() {
        let mut cfg = sample_host_config();
        cfg.guest_addr = "not-an-address".into();
        assert!(cfg.validate(false).is_err());
        let mut cfg = sample_host_config();
        cfg.allowed_schemes.push("https".into());
        assert!(cfg.validate(false).is_err());
        let mut cfg = sample_host_config();
        cfg.allowed_schemes = vec!["https://bad".into()];
        assert!(cfg.validate(false).is_err());
        let mut cfg = sample_host_config();
        cfg.max_list_entries = 0;
        assert!(cfg.validate(false).is_err());
        let mut cfg = sample_host_config();
        cfg.blocked_extensions = vec!["exe".into()];
        assert!(cfg.validate(false).is_err());
        let mut cfg = sample_host_config();
        cfg.ocr.enabled = true;
        assert!(cfg.validate(false).is_err());
    }

    #[test]
    fn ocr_validation_checks_placeholders_and_language() {
        let mut ocr = OcrConfig {
            enabled: false,
            program: r"C:\ocr.exe".into(),
            language: "v6_tiny".into(),
            args: vec!["--path".into(), "{image}".into(), "--output".into(), "{output}".into()],
            timeout_secs: 30,
            ..OcrConfig::default()
        };
        ocr.validate(false).unwrap();
        ocr.args = vec!["{image}".into(), "{unknown}".into(), "{output}".into()];
        assert!(ocr.validate(false).is_err());
        let mut ocr = OcrConfig::default();
        ocr.language = "v6;evil".into();
        assert!(ocr.validate(false).is_err());
        assert!(OcrConfig::default().validate(false).is_ok());
    }

    #[test]
    fn guest_config_validation_and_process_name_union() {
        let (gp, _) = generate_keypair().unwrap();
        let (_, hpub) = generate_keypair().unwrap();
        let mut cfg = GuestConfig {
            listen_addr: "0.0.0.0:47820".into(),
            download_dir: r"C:\VmFerryDownloads".into(),
            guest_private_key: hex::encode(gp),
            host_public_key: hex::encode(hpub),
            process_names: vec!["Thunder.exe".into()],
            downloaders: vec![DownloaderConfig {
                name: "thunder".into(),
                protocols: vec!["http".into(), "https".into(), "thunder".into()],
                program: r"C:\Program Files\Thunder\Thunder.exe".into(),
                args: vec![],
            }],
            settle_secs: 12,
            stall_secs: 120,
            write_threshold_bps: DEFAULT_WRITE_THRESHOLD_BPS,
            sample_interval_ms: DEFAULT_SAMPLE_INTERVAL_MS,
            max_list_entries: 200,
            max_scan_entries: 5000,
            max_scan_depth: 8,
            max_connections: 4,
            max_url_bytes: 8192,
            max_screenshot_bytes: DEFAULT_MAX_SCREENSHOT_BYTES,
            max_screenshot_pixels: MAX_SCREENSHOT_PIXELS_HARD_LIMIT,
            max_windows: DEFAULT_GUEST_MAX_WINDOWS,
            default_downloader: Some("thunder".into()),
            control: GuestControlConfig::default(),
        };
        cfg.validate(false).unwrap();
        assert_eq!(cfg.allowed_process_names(), vec!["thunder.exe"]);
        cfg.default_downloader = Some("missing".into());
        assert!(cfg.validate(false).is_err());
        cfg.default_downloader = None;
        cfg.downloaders[0].name = "Bad Name".into();
        assert!(cfg.validate(false).is_err());
        cfg.downloaders.clear();
        cfg.process_names = vec!["..\\evil.exe".into()];
        assert!(cfg.validate(false).is_err());
        cfg.process_names.clear();
        cfg.settle_secs = 10;
        cfg.stall_secs = 5;
        assert!(cfg.validate(false).is_err());
    }

    #[test]
    fn create_instance_writes_new_pair_without_overwrite() {
        let dir = std::env::temp_dir().join(format!("vmferry-setup-test-{}", random_hex(6)));
        let summary =
            create_instance(&dir, "127.0.0.1:51789", r"C:\VmFerryDownloads", None).unwrap();
        let host = load_host_config(&summary.host_config).unwrap();
        assert_eq!(host.guest_addr, "127.0.0.1:51789");
        let guest = load_guest_config(&summary.guest_config, false).unwrap();
        // 虚拟机端监听端口必须跟随 --guest-addr 的端口，不能在非默认端口时错配。
        assert_eq!(guest.listen_addr, "0.0.0.0:51789");
        assert!(!host.inbox_dir.starts_with(r"\\?\"));
        assert!(!host.state_dir.starts_with(r"\\?\"));
        assert!(!summary.host_config.to_string_lossy().starts_with(r"\\?\"));
        assert!(
            create_instance(&dir, "127.0.0.1:51789", r"C:\VmFerryDownloads", None).is_err()
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
