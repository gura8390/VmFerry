//! 真实可见窗口的抓取与 MCP OCR 链路验收。
//!
//! 在交互式 Windows 桌面中启动一个 PowerShell WinForms 测试窗口，虚拟机端只允许
//! powershell.exe 进程，由宿主机通过 MCP 列出窗口、抓取 PNG 并调用本地 OCR 调度。
//! 若运行在无交互桌面的会话中，窗口不会出现，本测试会给出明确失败原因。

mod common;

use std::fs;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use common::mcp::McpClient;
use common::*;
use serde_json::json;
use vmferry::config::OcrConfig;

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn write_window_fixture(dir: &std::path::Path) -> std::path::PathBuf {
    let script = dir.join("fixture-window.ps1");
    let content = r#"Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
[System.Windows.Forms.Application]::EnableVisualStyles()
$form = New-Object System.Windows.Forms.Form
$form.Text = 'VmFerry 后台下载器测试窗口'
$form.ClientSize = New-Object System.Drawing.Size(660, 360)
$form.StartPosition = 'Manual'
$form.Location = New-Object System.Drawing.Point(80, 80)
$form.BackColor = [System.Drawing.Color]::FromArgb(250, 248, 240)
$label = New-Object System.Windows.Forms.Label
$label.Text = "正在下载：示例影片.mp4`r`n进度：42%`r`n速度：12.3 MB/s"
$label.Font = New-Object System.Drawing.Font('Microsoft YaHei UI', 20, [System.Drawing.FontStyle]::Bold)
$label.ForeColor = [System.Drawing.Color]::FromArgb(25, 35, 55)
$label.Dock = 'Fill'
$label.TextAlign = [System.Drawing.ContentAlignment]::MiddleCenter
$form.Controls.Add($label)
[System.Windows.Forms.Application]::Run($form)
"#;
    // PowerShell 5.1 需要 UTF-8 BOM 才能正确读取脚本中的中文。
    fs::write(&script, format!("\u{FEFF}{content}")).unwrap();
    script
}

fn decode_png_dimensions_and_uniformity(bytes: &[u8]) -> (u32, u32, bool) {
    let decoder = png::Decoder::new(bytes);
    let mut reader = decoder.read_info().expect("窗口截图不是有效 PNG");
    let info = reader.info().clone();
    let buffer_size = reader.output_buffer_size();
    let mut buf = vec![0u8; buffer_size];
    let frame = reader.next_frame(&mut buf).expect("PNG 解码失败");
    let data = &buf[..frame.buffer_size()];
    let first = data.first().copied().unwrap_or(0);
    let non_uniform = data.iter().any(|b| *b != first);
    (info.width, info.height, non_uniform)
}

#[test]
fn visible_downloader_window_capture_and_mcp_ocr_flow() {
    let dir = test_dir("window-capture");
    let downloads = dir.join("Downloads");
    let inbox = dir.join("Inbox");
    let state = dir.join("State");
    let scripts = dir.join("scripts");
    for d in [&downloads, &inbox, &state, &scripts] {
        fs::create_dir_all(d).unwrap();
    }
    let fixture_script = write_window_fixture(&scripts);
    let _fixture = ChildGuard(
        Command::new(powershell_path())
            .args(["-NoProfile", "-STA", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&fixture_script)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("启动 WinForms 测试窗口失败"),
    );

    let ocr_script = scripts.join("mock-ocr.ps1");
    fs::write(
        &ocr_script,
        "\u{FEFF}param([string]$Image,[string]$Output,[string]$Language)\r\n\
         $ErrorActionPreference='Stop'\r\n\
         $b=[IO.File]::ReadAllBytes($Image)\r\n\
         if ($b.Length -lt 8 -or $b[0] -ne 137 -or $b[1] -ne 80) { exit 3 }\r\n\
         [IO.File]::WriteAllText($Output, \"下载进度 42%`n语言=$Language\", [Text.UTF8Encoding]::new($false))\r\n",
    )
    .unwrap();

    let keys = make_keys();
    let powershell = powershell_path();
    let mut guest_cfg = default_guest_config("127.0.0.1:0", &downloads, &keys);
    guest_cfg.process_names = vec!["powershell.exe".to_string()];
    let guest = RunningGuest::start(guest_cfg);

    let mut host_cfg = default_host_config(guest.addr, &inbox, &state, &keys);
    host_cfg.ocr = OcrConfig {
        enabled: true,
        program: powershell.clone(),
        language: "v6_tiny".into(),
        args: vec![
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-ExecutionPolicy".into(),
            "Bypass".into(),
            "-File".into(),
            ocr_script.to_string_lossy().into_owned(),
            "{image}".into(),
            "{output}".into(),
            "{language}".into(),
        ],
        timeout_secs: 20,
        ..OcrConfig::default()
    };
    let host_path = dir.join("host.toml");
    save_host_toml(&host_path, &host_cfg);

    let mut mcp = McpClient::start(&host_path);
    mcp.initialize("2025-06-18", "window-capture-test");

    let deadline = Instant::now() + Duration::from_secs(12);
    let window_id = loop {
        let listed = mcp.tool("vmferry_windows_list", json!({}));
        if let Some(first) = listed.value["windows"].as_array().unwrap().first() {
            break first["window_id"].as_str().unwrap().to_string();
        }
        assert!(
            Instant::now() < deadline,
            "未发现测试窗口：请确认当前会话有交互式桌面且可见窗口可被 PrintWindow 抓取"
        );
        std::thread::sleep(Duration::from_millis(200));
    };
    assert!(window_id.starts_with("w-") && window_id.len() == 10);

    // 不带 OCR：结构化字段 ocr_text 为 null，仍应返回 PNG image 内容块。
    let plain = mcp.tool("vmferry_window_capture", json!({"window_id": window_id}));
    assert_eq!(plain.images.len(), 1);
    assert_eq!(plain.images[0]["mimeType"], "image/png");
    assert_eq!(plain.value["ocr_text"], serde_json::Value::Null);
    assert_eq!(plain.value["ocr_requested"], false);
    let png = BASE64.decode(plain.images[0]["data"].as_str().unwrap()).unwrap();
    assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    let (w, h, non_uniform) = decode_png_dimensions_and_uniformity(&png);
    assert!(w >= 600 && h >= 300, "截图尺寸异常：{w}x{h}");
    assert_eq!(plain.value["width"], w);
    assert_eq!(plain.value["height"], h);
    assert!(non_uniform, "截图不应是纯色空白，PrintWindow 可能没有抓取到窗口内容");
    let plain_raw = serde_json::to_string(&plain.raw).unwrap();
    assert!(!plain_raw.contains("VmFerry 后台下载器测试窗口"));

    // 如环境变量提供了真实本地 OCR 程序，再用它验证真实 OCR 参数模板（不依赖 PowerShell 模拟）。
    let real_ocr = std::env::var_os("VMFERRY_OCR_PROGRAM").map(std::path::PathBuf::from);
    if let Some(real_ocr) = real_ocr.filter(|path| path.is_file()) {
        let real_cfg = OcrConfig {
            enabled: true,
            program: real_ocr.to_string_lossy().into_owned(),
            ..OcrConfig::default()
        };
        real_cfg.validate(true).unwrap();
        let real_state = dir.join("real-ocr-state");
        fs::create_dir_all(&real_state).unwrap();
        let text = vmferry::host::ocr::run_ocr(&real_cfg, &real_state, &png)
            .expect("真实本地 OCR 调用失败");
        eprintln!("真实本地 OCR 结果：{text}");
        assert!(!text.trim().is_empty(), "真实 OCR 未识别出任何文字");
        assert!(
            text.contains("42") || text.contains("下载") || text.contains("进度"),
            "真实 OCR 结果未包含预期界面文字：{text}"
        );
        let leftover = fs::read_dir(real_state.join("tmp"))
            .map(|rd| rd.count())
            .unwrap_or(0);
        assert_eq!(leftover, 0, "真实 OCR 临时文件必须清理");
    }

    // 带 OCR：宿主机在本地用配置的程序处理截图并返回标记为不可信的文本。
    let with_ocr = mcp.tool(
        "vmferry_window_capture",
        json!({"window_id": window_id, "ocr": true}),
    );
    assert_eq!(with_ocr.images.len(), 1);
    assert_eq!(with_ocr.value["ocr_requested"], true);
    assert_eq!(with_ocr.value["ocr_text_is_untrusted"], true);
    assert_eq!(with_ocr.value["ocr_text"], "下载进度 42%\n语言=v6_tiny");
    assert!(with_ocr.text.contains("下载进度 42%"));
    let png2 = BASE64.decode(with_ocr.images[0]["data"].as_str().unwrap()).unwrap();
    let (w2, h2, non_uniform2) = decode_png_dimensions_and_uniformity(&png2);
    assert_eq!((w2, h2), (w, h));
    assert!(non_uniform2);
    let ocr_raw = serde_json::to_string(&with_ocr.raw).unwrap();
    assert!(!ocr_raw.contains("VmFerry 后台下载器测试窗口"));

    // 过期/伪造窗口 ID 必须被拒绝。
    let err = mcp.tool_result(
        "vmferry_window_capture",
        json!({"window_id": "w-abcdefgh", "ocr": false}),
    );
    assert!(err.is_error);
    assert_eq!(err.value["error"]["code"], "unknown_id");
    assert!(mcp.finish().success());
}
