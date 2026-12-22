//! 本地 OCR 调度与配置持久化的隔离测试（OCR 程序用 PowerShell 脚本模拟）。

mod common;

use std::fs;

use common::*;
use vmferry::config::{load_host_config, save_host_config_atomic, OcrConfig};
use vmferry::host::ocr::run_ocr;

#[test]
fn ocr_runs_configured_program_sanitizes_text_and_cleans_temp_files() {
    let dir = test_dir("ocr-ok");
    let state = dir.join("State");
    fs::create_dir_all(&state).unwrap();
    let script = dir.join("mock-ocr.ps1");
    fs::write(
        &script,
        concat!(
            "\u{FEFF}",
            "param([string]$Image,[string]$Output,[string]$Language)\r\n",
            "$ErrorActionPreference='Stop'\r\n",
            "$b=[IO.File]::ReadAllBytes($Image)\r\n",
            "if ($b.Length -lt 8 -or $b[0] -ne 137 -or $b[1] -ne 80) { exit 3 }\r\n",
            "$t = \"下载进度 42%`n\" + [char]0x202E + \"文件校验中`n语言=\" + $Language\r\n",
            "[IO.File]::WriteAllText($Output, $t, [Text.UTF8Encoding]::new($false))\r\n"
        ),
    )
    .unwrap();
    let cfg = OcrConfig {
        enabled: true,
        program: powershell_path(),
        language: "v6_tiny".to_string(),
        args: vec![
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-ExecutionPolicy".into(),
            "Bypass".into(),
            "-File".into(),
            script.to_string_lossy().into_owned(),
            "{image}".into(),
            "{output}".into(),
            "{language}".into(),
        ],
        timeout_secs: 20,
        ..OcrConfig::default()
    };
    cfg.validate(true).unwrap();
    let png = b"\x89PNG\r\n\x1a\nFAKE-IMAGE";
    let text = run_ocr(&cfg, &state, png).unwrap();
    assert_eq!(text, "下载进度 42%\n文件校验中\n语言=v6_tiny");
    assert!(!text.contains('\u{202E}'));
    let tmp = state.join("tmp");
    let leftover = fs::read_dir(&tmp).map(|rd| rd.count()).unwrap_or(0);
    assert_eq!(leftover, 0, "OCR 临时图片与输出文件必须清理");
}

#[test]
fn ocr_failure_cleans_temp_files_and_disabled_is_rejected() {
    let dir = test_dir("ocr-fail");
    let state = dir.join("State");
    fs::create_dir_all(&state).unwrap();
    let script = dir.join("fail-ocr.ps1");
    fs::write(&script, "param([string]$Image,[string]$Output,[string]$Language)\r\nexit 5\r\n").unwrap();
    let mut cfg = OcrConfig {
        enabled: true,
        program: powershell_path(),
        language: "v6_tiny".to_string(),
        args: vec![
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-ExecutionPolicy".into(),
            "Bypass".into(),
            "-File".into(),
            script.to_string_lossy().into_owned(),
            "{image}".into(),
            "{output}".into(),
            "{language}".into(),
        ],
        timeout_secs: 20,
        ..OcrConfig::default()
    };
    let err = run_ocr(&cfg, &state, b"\x89PNG\r\n\x1a\nFAKE").unwrap_err();
    assert_eq!(err.code, "ocr_failed");
    let leftover = fs::read_dir(state.join("tmp")).map(|rd| rd.count()).unwrap_or(0);
    assert_eq!(leftover, 0);
    cfg.enabled = false;
    let err = run_ocr(&cfg, &state, b"\x89PNG\r\n\x1a\nFAKE").unwrap_err();
    assert_eq!(err.code, "ocr_disabled");
    let mut bad = cfg.clone();
    bad.enabled = true;
    bad.program = dir.join("missing-ocr.exe").to_string_lossy().into_owned();
    assert!(bad.validate(false).is_ok());
    assert!(bad.validate(true).is_err());
}

#[test]
fn host_config_atomic_save_roundtrips_and_redacts_secrets() {
    let dir = test_dir("config-roundtrip");
    let inbox = dir.join("Inbox");
    let state = dir.join("State");
    let keys = make_keys();
    let cfg = default_host_config("127.0.0.1:47820".parse().unwrap(), &inbox, &state, &keys);
    let path = dir.join("host.toml");
    save_host_config_atomic(&path, &cfg).unwrap();
    let loaded = load_host_config(&path).unwrap();
    assert_eq!(loaded.guest_addr, cfg.guest_addr);
    assert_eq!(loaded.guest_public_key, cfg.guest_public_key);
    assert_eq!(loaded.host_private_key, cfg.host_private_key);
    let on_disk = fs::read_to_string(&path).unwrap();
    assert!(on_disk.contains("host_private_key"));
    let redacted = loaded.redacted_json();
    assert_eq!(redacted["host_private_key"], "已配置（隐藏）");
    let serialized = serde_json::to_string(&redacted).unwrap();
    assert!(!serialized.contains(&keys.host_priv_hex));
    assert!(!serialized.contains(&keys.guest_pub_hex));
    let leftovers: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".vmferry-config-"))
        .collect();
    assert!(leftovers.is_empty());
}
