#![allow(dead_code)]

pub mod mcp;

use std::fs;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use vmferry::config::{
    DownloaderConfig, GuestConfig, HostConfig, OcrConfig, DEFAULT_GUEST_MAX_CONNECTIONS,
    DEFAULT_GUEST_MAX_SCAN_DEPTH, DEFAULT_GUEST_MAX_SCAN_ENTRIES, DEFAULT_GUEST_MAX_WINDOWS,
    DEFAULT_MAX_SCREENSHOT_BYTES, DEFAULT_MAX_TRANSFER_BYTES, DEFAULT_WRITE_THRESHOLD_BPS,
};
use vmferry::crypto::generate_keypair;
use vmferry::guest::GuestServer;
use vmferry::protocol::MAX_SCREENSHOT_PIXELS_HARD_LIMIT;
use vmferry::sanitize::random_hex;

#[derive(Debug, Clone)]
pub struct Keys {
    pub host_priv_hex: String,
    pub host_pub_hex: String,
    pub host_priv: [u8; 32],
    pub host_pub: [u8; 32],
    pub guest_priv_hex: String,
    pub guest_pub_hex: String,
    pub guest_priv: [u8; 32],
    pub guest_pub: [u8; 32],
}

pub fn make_keys() -> Keys {
    let (host_priv, host_pub) = generate_keypair().unwrap();
    let (guest_priv, guest_pub) = generate_keypair().unwrap();
    Keys {
        host_priv_hex: hex::encode(host_priv),
        host_pub_hex: hex::encode(host_pub),
        host_priv,
        host_pub,
        guest_priv_hex: hex::encode(guest_priv),
        guest_pub_hex: hex::encode(guest_pub),
        guest_priv,
        guest_pub,
    }
}

pub fn base_dir() -> PathBuf {
    match std::env::var_os("VMFERRY_TEST_ROOT") {
        Some(v) => PathBuf::from(v),
        None => std::env::temp_dir().join("vmferry-tests"),
    }
}

pub fn test_dir(name: &str) -> PathBuf {
    let dir = base_dir().join(format!("{name}-{}", random_hex(6)));
    fs::create_dir_all(&dir).unwrap();
    dir
}

pub fn powershell_path() -> String {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
    let p = PathBuf::from(root)
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    assert!(p.is_file(), "找不到 Windows PowerShell：{}", p.display());
    p.to_string_lossy().into_owned()
}

pub fn ps_quote(path: &Path) -> String {
    path.to_string_lossy().replace('\'', "''")
}

pub fn default_guest_config(
    listen_addr: &str,
    download_dir: &Path,
    keys: &Keys,
) -> GuestConfig {
    GuestConfig {
        listen_addr: listen_addr.to_string(),
        download_dir: download_dir.to_string_lossy().into_owned(),
        guest_private_key: keys.guest_priv_hex.clone(),
        host_public_key: keys.host_pub_hex.clone(),
        process_names: Vec::new(),
        downloaders: Vec::new(),
        settle_secs: 1,
        stall_secs: 4,
        write_threshold_bps: DEFAULT_WRITE_THRESHOLD_BPS,
        sample_interval_ms: 50,
        max_list_entries: 200,
        max_scan_entries: DEFAULT_GUEST_MAX_SCAN_ENTRIES,
        max_scan_depth: DEFAULT_GUEST_MAX_SCAN_DEPTH,
        max_connections: DEFAULT_GUEST_MAX_CONNECTIONS,
        max_url_bytes: 8192,
        max_screenshot_bytes: DEFAULT_MAX_SCREENSHOT_BYTES,
        max_screenshot_pixels: MAX_SCREENSHOT_PIXELS_HARD_LIMIT,
        max_windows: DEFAULT_GUEST_MAX_WINDOWS,
        default_downloader: None,
        control: Default::default(),
    }
}

pub fn default_host_config(
    guest_addr: SocketAddr,
    inbox_dir: &Path,
    state_dir: &Path,
    keys: &Keys,
) -> HostConfig {
    HostConfig {
        guest_addr: guest_addr.to_string(),
        host_private_key: keys.host_priv_hex.clone(),
        guest_public_key: keys.guest_pub_hex.clone(),
        inbox_dir: inbox_dir.to_string_lossy().into_owned(),
        state_dir: state_dir.to_string_lossy().into_owned(),
        connect_timeout_ms: 3000,
        io_timeout_ms: 5000,
        max_transfer_bytes: DEFAULT_MAX_TRANSFER_BYTES,
        max_list_entries: 200,
        max_screenshot_bytes: 4 * 1024 * 1024,
        allowed_schemes: vec!["http".into(), "https".into(), "thunder".into(), "magnet".into()],
        blocked_extensions: Vec::new(),
        ocr: OcrConfig::default(),
        control: Default::default(),
    }
}

pub fn save_host_toml(path: &Path, cfg: &HostConfig) {
    fs::write(path, toml::to_string_pretty(cfg).unwrap()).unwrap();
}

pub struct RunningGuest {
    pub addr: SocketAddr,
    pub download_dir: PathBuf,
    shutdown: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl RunningGuest {
    pub fn start(cfg: GuestConfig) -> Self {
        let download_dir = PathBuf::from(&cfg.download_dir);
        if std::env::var_os("VMFERRY_UIA_WORKER_EXE").is_none() {
            // 集成测试里的 guest 服务运行在测试进程内，UIA 隔离工作进程必须显式指向 guest 可执行文件。
            std::env::set_var(
                "VMFERRY_UIA_WORKER_EXE",
                env!("CARGO_BIN_EXE_vmferry-guest"),
            );
        }
        let server = GuestServer::bind(cfg).expect("绑定测试虚拟机端失败");
        let addr = server.local_addr();
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_shutdown = Arc::clone(&shutdown);
        let join = std::thread::spawn(move || server.serve(Some(thread_shutdown)));
        // 等待 accept 循环真正开始（连接一个随即关闭的探测连接）。
        let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(500));
        Self {
            addr,
            download_dir,
            shutdown,
            join: Some(join),
        }
    }
}

impl Drop for RunningGuest {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(500));
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

pub fn make_downloader(
    name: &str,
    protocols: &[&str],
    program: &str,
    args: Vec<String>,
) -> DownloaderConfig {
    DownloaderConfig {
        name: name.to_string(),
        protocols: protocols.iter().map(|s| (*s).to_string()).collect(),
        program: program.to_string(),
        args,
    }
}
