//! 桌面 GUI 偏好设置与原子持久化。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::sanitize::random_hex;

use super::DEFAULT_MCP_PORT;

fn default_theme() -> String {
    "light".to_string()
}

fn default_accent() -> String {
    "blue".to_string()
}

fn default_density() -> String {
    "standard".to_string()
}

fn default_true() -> bool {
    true
}

fn default_auto_refresh() -> u32 {
    5
}

fn default_mcp_port() -> u16 {
    DEFAULT_MCP_PORT
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct GuiSettings {
    pub host_config_path: String,
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default = "default_accent")]
    pub accent: String,
    #[serde(default = "default_density")]
    pub density: String,
    #[serde(default = "default_true")]
    pub close_to_tray: bool,
    #[serde(default)]
    pub start_minimized: bool,
    #[serde(default = "default_auto_refresh")]
    pub auto_refresh_secs: u32,
    #[serde(default = "default_true")]
    pub mcp_enabled: bool,
    #[serde(default = "default_mcp_port")]
    pub mcp_port: u16,
}

impl Default for GuiSettings {
    fn default() -> Self {
        Self {
            host_config_path: String::new(),
            theme: default_theme(),
            accent: default_accent(),
            density: default_density(),
            close_to_tray: true,
            start_minimized: false,
            auto_refresh_secs: default_auto_refresh(),
            mcp_enabled: true,
            mcp_port: default_mcp_port(),
        }
    }
}

impl GuiSettings {
    pub fn validate(&self) -> Result<(), String> {
        if !matches!(self.theme.as_str(), "light" | "dark" | "system") {
            return Err("主题只允许 light（浅色）、dark（深色）或 system（跟随系统）".to_string());
        }
        if !matches!(self.accent.as_str(), "blue" | "teal" | "indigo" | "amber") {
            return Err("强调色只允许 blue / teal / indigo / amber".to_string());
        }
        if !matches!(self.density.as_str(), "standard" | "compact") {
            return Err("界面密度只允许 standard（标准）或 compact（紧凑）".to_string());
        }
        if self.auto_refresh_secs > 300 {
            return Err("自动刷新间隔须在 0 到 300 秒之间".to_string());
        }
        if self.mcp_port == 0 {
            return Err("MCP 端口不能为 0".to_string());
        }
        Ok(())
    }
}

pub fn default_settings_path() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("VmFerry")
        .join("gui_settings.json")
}

pub fn load_settings(path: &Path) -> Result<GuiSettings, String> {
    match fs::read_to_string(path) {
        Ok(text) => {
            let parsed: GuiSettings =
                serde_json::from_str(&text).map_err(|e| format!("读取界面设置失败：{e}"))?;
            parsed.validate()?;
            Ok(parsed)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(GuiSettings::default()),
        Err(e) => Err(format!("无法打开界面设置文件：{e}")),
    }
}

pub fn save_settings_atomic(path: &Path, settings: &GuiSettings) -> Result<(), String> {
    settings.validate()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("无法创建设置目录：{e}"))?;
    }
    let text =
        serde_json::to_string_pretty(settings).map_err(|e| format!("序列化设置失败：{e}"))?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(".gui_settings-{}.tmp", random_hex(8)));
    let res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = res {
        let _ = fs::remove_file(&tmp);
        return Err(format!("写入临时设置文件失败：{e}"));
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("保存设置文件失败：{e}"));
    }
    Ok(())
}
