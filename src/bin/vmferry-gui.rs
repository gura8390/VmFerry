#![windows_subsystem = "windows"]

use std::path::PathBuf;

use vmferry::gui::{self, LaunchOptions};

fn main() {
    let mut opts = LaunchOptions {
        config_path: None,
        settings_path: None,
        start_hidden: false,
        mcp_port: None,
        no_mcp: false,
        no_tray: false,
    };

    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        let s = arg.to_string_lossy();
        match s.as_ref() {
            "--config" => {
                if let Some(p) = args.next() {
                    opts.config_path = Some(PathBuf::from(p));
                }
            }
            "--settings" => {
                if let Some(p) = args.next() {
                    opts.settings_path = Some(PathBuf::from(p));
                }
            }
            "--hide" | "--minimized" => opts.start_hidden = true,
            "--mcp-port" => {
                if let Some(p) = args.next() {
                    if let Ok(port) = p.to_string_lossy().parse::<u16>() {
                        opts.mcp_port = Some(port);
                    }
                }
            }
            "--no-mcp" => opts.no_mcp = true,
            "--no-tray" => opts.no_tray = true,
            _ => {}
        }
    }

    if let Err(err) = gui::run(opts) {
        let title: Vec<u16> = format!("{}\0", gui::APP_NAME_ZH).encode_utf16().collect();
        let body: Vec<u16> = format!("{err}\0").encode_utf16().collect();
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW(
                std::ptr::null_mut(),
                body.as_ptr(),
                title.as_ptr(),
                0x10,
            );
        }
        std::process::exit(1);
    }
}
