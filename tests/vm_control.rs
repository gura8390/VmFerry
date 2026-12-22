//! 真实桌面上的虚拟机直接操控验收：无应用白名单的全窗口观察、鼠标/键盘/拖拽/滚轮/
//! 快捷键/Unicode 文本、窗口自动聚焦、桌面观察、OCR 路由、程序启动与失败边界。

mod common;

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use common::mcp::McpClient;
use common::*;
use serde_json::{json, Value};
use vmferry::config::OcrConfig;

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_ps_script(script: &Path, args: &[String]) -> ChildGuard {
    let mut command = Command::new(powershell_path());
    command.args(["-NoProfile", "-STA", "-ExecutionPolicy", "Bypass", "-File"]);
    command.arg(script);
    for arg in args {
        command.arg(arg);
    }
    ChildGuard(
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("启动 PowerShell WinForms 测试窗口失败"),
    )
}

fn write_control_fixture(dir: &Path) -> PathBuf {
    let script = dir.join("control-fixture.ps1");
    let content = r#"param(
    [string]$StateFile,
    [int]$X = 100,
    [int]$Y = 120,
    [int]$W = 641,
    [int]$H = 397
)
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class VmFerryFixtureDpi {
    [DllImport("user32.dll")]
    public static extern IntPtr SetProcessDpiAwarenessContext(IntPtr value);
}
"@
[void][VmFerryFixtureDpi]::SetProcessDpiAwarenessContext([IntPtr](-4))
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
[System.Windows.Forms.Application]::EnableVisualStyles()
$utf8 = New-Object System.Text.UTF8Encoding($false)
$script:count = 0
$script:right = 0
$script:scrollDelta = 0
$script:dragX = 0
$script:dragY = 0
$script:dragMoves = 0
$script:dragging = $false
$script:grabX = 0
$script:grabY = 0

$form = New-Object System.Windows.Forms.Form
$form.Text = 'VmFerry Control QA Fixture'
$form.AutoScaleMode = [System.Windows.Forms.AutoScaleMode]::None
$form.FormBorderStyle = [System.Windows.Forms.FormBorderStyle]::None
$form.StartPosition = 'Manual'
$form.Location = New-Object System.Drawing.Point($X, $Y)
$form.Size = New-Object System.Drawing.Size($W, $H)
$form.TopMost = $true
$form.BackColor = [System.Drawing.Color]::FromArgb(240, 244, 248)

$script:textBox = New-Object System.Windows.Forms.TextBox
$script:textBox.Location = New-Object System.Drawing.Point(20, 30)
$script:textBox.Size = New-Object System.Drawing.Size(360, 36)
$script:textBox.Font = New-Object System.Drawing.Font('Microsoft YaHei UI', 14)
$form.Controls.Add($script:textBox)

$script:button = New-Object System.Windows.Forms.Button
$script:button.Location = New-Object System.Drawing.Point(400, 30)
$script:button.Size = New-Object System.Drawing.Size(190, 42)
$script:button.Font = New-Object System.Drawing.Font('Microsoft YaHei UI', 14)
$script:button.Text = '提交并记录'
$form.Controls.Add($script:button)

$script:label = New-Object System.Windows.Forms.Label
$script:label.Location = New-Object System.Drawing.Point(20, 84)
$script:label.Size = New-Object System.Drawing.Size(600, 28)
$script:label.Font = New-Object System.Drawing.Font('Microsoft YaHei UI', 12)
$script:label.Text = '已提交：等待输入'
$form.Controls.Add($script:label)

$script:listBox = New-Object System.Windows.Forms.ListBox
$script:listBox.Location = New-Object System.Drawing.Point(360, 125)
$script:listBox.Size = New-Object System.Drawing.Size(240, 100)
$script:listBox.IntegralHeight = $false
for ($i = 0; $i -lt 40; $i++) { [void]$script:listBox.Items.Add("项目 $i") }
$form.Controls.Add($script:listBox)

$script:dragPanel = New-Object System.Windows.Forms.Panel
$script:dragPanel.Location = New-Object System.Drawing.Point(350, 250)
$script:dragPanel.Size = New-Object System.Drawing.Size(180, 80)
$script:dragPanel.BackColor = [System.Drawing.Color]::FromArgb(230, 150, 60)
$form.Controls.Add($script:dragPanel)

$script:mutateButton = New-Object System.Windows.Forms.Button
$script:mutateButton.Location = New-Object System.Drawing.Point(20, 300)
$script:mutateButton.Size = New-Object System.Drawing.Size(220, 42)
$script:mutateButton.Font = New-Object System.Drawing.Font('Microsoft YaHei UI', 12)
$script:mutateButton.Text = '移除文本框'
$form.Controls.Add($script:mutateButton)

function Save-State([string]$evt) {
    try {
        $text = "INIT=1`nEVENT=$evt`nCOUNT=$script:count`nTEXT=$($script:textBox.Text)`nRIGHT=$script:right`nSCROLL_DELTA=$script:scrollDelta`nDRAG_X=$script:dragX`nDRAG_Y=$script:dragY`nDRAG_MOVES=$script:dragMoves`n"
        [IO.File]::WriteAllText($StateFile, $text, $utf8)
    } catch {}
}

$script:mutateButton.Add_Click({
    $form.Controls.Remove($script:textBox)
    Save-State 'mutated'
})

$script:button.Add_Click({
    $script:count = $script:count + 1
    $script:label.Text = '已提交：' + $script:textBox.Text
    Save-State 'click'
})
$form.AcceptButton = $script:button

$form.Add_MouseDown({
    if ($_.Button -eq [System.Windows.Forms.MouseButtons]::Right) {
        $script:right = $script:right + 1
        Save-State 'right'
    }
})

$script:listBox.Add_MouseWheel({
    $script:scrollDelta = $script:scrollDelta + $_.Delta
    Save-State 'scroll'
})

$script:dragPanel.Add_MouseDown({
    if ($_.Button -eq [System.Windows.Forms.MouseButtons]::Left) {
        $script:dragging = $true
        $script:grabX = $_.X
        $script:grabY = $_.Y
    }
})
$script:dragPanel.Add_MouseMove({
    if ($script:dragging) {
        $p = [System.Windows.Forms.Cursor]::Position
        $script:dragPanel.Location = New-Object System.Drawing.Point(($p.X - $form.Left - $script:grabX), ($p.Y - $form.Top - $script:grabY))
        $script:dragMoves = $script:dragMoves + 1
    }
})
$script:dragPanel.Add_MouseUp({
    if ($_.Button -eq [System.Windows.Forms.MouseButtons]::Left -and $script:dragging) {
        $script:dragging = $false
        $script:dragX = $script:dragPanel.Left
        $script:dragY = $script:dragPanel.Top
        Save-State 'drag'
    }
})

$form.Add_Shown({
    $form.Activate()
    $script:textBox.Focus()
    Save-State 'shown'
})
Save-State 'init'
[System.Windows.Forms.Application]::Run($form)
"#;
    fs::write(&script, format!("\u{FEFF}{content}")).unwrap();
    script
}

fn write_splash_fixture(dir: &Path) -> PathBuf {
    let script = dir.join("control-splash.ps1");
    let content = r#"param([string]$LockFile)
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class VmFerrySplashDpi {
    [DllImport("user32.dll")]
    public static extern IntPtr SetProcessDpiAwarenessContext(IntPtr value);
    [DllImport("user32.dll")]
    public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll")]
    public static extern bool LockSetForegroundWindow(uint uLockCode);
}
"@
[void][VmFerrySplashDpi]::SetProcessDpiAwarenessContext([IntPtr](-4))
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
[System.Windows.Forms.Application]::EnableVisualStyles()
$form = New-Object System.Windows.Forms.Form
$form.Text = 'VmFerry Foreground Cover'
$form.AutoScaleMode = [System.Windows.Forms.AutoScaleMode]::None
$form.FormBorderStyle = [System.Windows.Forms.FormBorderStyle]::None
$form.StartPosition = 'Manual'
$form.Location = New-Object System.Drawing.Point(260, 220)
$form.Size = New-Object System.Drawing.Size(301, 201)
$form.TopMost = $true
$form.BackColor = [System.Drawing.Color]::FromArgb(30, 40, 70)
$label = New-Object System.Windows.Forms.Label
$label.Text = 'FOREGROUND COVER'
$label.Dock = 'Fill'
$label.TextAlign = [System.Drawing.ContentAlignment]::MiddleCenter
$label.ForeColor = [System.Drawing.Color]::White
$label.Font = New-Object System.Drawing.Font('Microsoft YaHei UI', 16, [System.Drawing.FontStyle]::Bold)
$form.Controls.Add($label)
$script:locked = $false
$timer = New-Object System.Windows.Forms.Timer
$timer.Interval = 50
$timer.Add_Tick({
    if (-not $script:locked -and [VmFerrySplashDpi]::GetForegroundWindow() -eq $form.Handle) {
        [void][VmFerrySplashDpi]::LockSetForegroundWindow(1)
        $script:locked = $true
        if ($LockFile) { [IO.File]::WriteAllText($LockFile, 'LOCKED') }
    }
})
$form.Add_Shown({
    $form.Activate()
    $form.Focus()
    $timer.Start()
})
[System.Windows.Forms.Application]::Run($form)
"#;
    fs::write(&script, format!("\u{FEFF}{content}")).unwrap();
    script
}

fn write_mock_ocr(dir: &Path) -> PathBuf {
    let script = dir.join("mock-ocr.ps1");
    fs::write(
        &script,
        "\u{FEFF}param([string]$Image,[string]$Output,[string]$Language)\r\n\
         $ErrorActionPreference='Stop'\r\n\
         $b=[IO.File]::ReadAllBytes($Image)\r\n\
         if ($b.Length -lt 8 -or $b[0] -ne 137 -or $b[1] -ne 80) { exit 3 }\r\n\
         [IO.File]::WriteAllText($Output, \"控制观察 OCR 测试`n语言=$Language\", [Text.UTF8Encoding]::new($false))\r\n",
    )
    .unwrap();
    script
}

fn decode_png_dimensions_and_uniformity(bytes: &[u8]) -> (u32, u32, bool) {
    let decoder = png::Decoder::new(bytes);
    let mut reader = decoder.read_info().expect("控制截图不是有效 PNG");
    let info = reader.info().clone();
    let buffer_size = reader.output_buffer_size();
    let mut buf = vec![0u8; buffer_size];
    let frame = reader.next_frame(&mut buf).expect("PNG 解码失败");
    let data = &buf[..frame.buffer_size()];
    let first = data.first().copied().unwrap_or(0);
    let non_uniform = data.iter().any(|b| *b != first);
    (info.width, info.height, non_uniform)
}

fn decode_image(result: &common::mcp::ToolResult) -> Vec<u8> {
    assert_eq!(result.images.len(), 1, "期望一个 PNG 图像块");
    assert_eq!(result.images[0]["mimeType"], "image/png");
    BASE64.decode(result.images[0]["data"].as_str().unwrap()).unwrap()
}

fn read_state(path: &Path) -> HashMap<String, String> {
    fs::read_to_string(path)
        .ok()
        .map(|text| {
            text.trim_start_matches('\u{FEFF}')
                .lines()
                .filter_map(|line| line.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

fn wait_state<F: Fn(&HashMap<String, String>) -> bool>(
    path: &Path,
    timeout: Duration,
    predicate: F,
) -> HashMap<String, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let state = read_state(path);
        if predicate(&state) {
            return state;
        }
        if Instant::now() >= deadline {
            panic!("等待测试窗口状态超时；最后状态：{state:?}");
        }
        std::thread::sleep(Duration::from_millis(80));
    }
}

fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut predicate: F) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if predicate() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(80));
    }
}

fn is_host_short_id(value: &Value, prefix: &str) -> bool {
    let Some(id) = value.as_str() else {
        return false;
    };
    id.starts_with(&format!("{prefix}-"))
        && id.len() == prefix.len() + 9
        && id[prefix.len() + 1..]
            .bytes()
            .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b))
}

fn find_fixture_window(mcp: &mut McpClient) -> String {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let listed = mcp.tool("vmferry_vm_windows_list", json!({}));
        let windows = listed.value["windows"].as_array().unwrap();
        if let Some(w) = windows.iter().find(|w| {
            w["width"] == 641
                && w["height"] == 397
                && !w["minimized"].as_bool().unwrap_or(false)
        }) {
            return w["window_id"].as_str().unwrap().to_string();
        }
        assert!(
            Instant::now() < deadline,
            "未发现 641x397 测试窗口；当前窗口：{}",
            serde_json::to_string_pretty(&listed.value).unwrap()
        );
        std::thread::sleep(Duration::from_millis(150));
    }
}

#[test]
fn vm_control_full_desktop_flow_without_allowlist() {
    let dir = test_dir("vm-control");
    let downloads = dir.join("Downloads");
    let inbox = dir.join("Inbox");
    let state_dir = dir.join("State");
    let scripts = dir.join("scripts");
    for d in [&downloads, &inbox, &state_dir, &scripts] {
        fs::create_dir_all(d).unwrap();
    }
    let state_file = dir.join("fixture-state.txt");
    let fixture = write_control_fixture(&scripts);
    let splash_script = write_splash_fixture(&scripts);
    let _fixture = spawn_ps_script(
        &fixture,
        &[
            "-StateFile".into(),
            state_file.to_string_lossy().into_owned(),
            "-X".into(),
            "100".into(),
            "-Y".into(),
            "120".into(),
            "-W".into(),
            "641".into(),
            "-H".into(),
            "397".into(),
        ],
    );
    wait_state(&state_file, Duration::from_secs(10), |s| {
        s.get("INIT").map(|v| v == "1").unwrap_or(false)
    });

    let ocr_script = write_mock_ocr(&scripts);
    let keys = make_keys();
    let powershell = powershell_path();
    // 关键：process_names / downloaders 保持为空，控制仍可操作任意窗口（不设应用白名单）。
    let mut guest_cfg = default_guest_config("127.0.0.1:0", &downloads, &keys);
    guest_cfg.control.enabled = true;
    guest_cfg.max_screenshot_bytes = 16 * 1024 * 1024;
    let guest = RunningGuest::start(guest_cfg);

    let mut host_cfg = default_host_config(guest.addr, &inbox, &state_dir, &keys);
    host_cfg.control.enabled = true;
    host_cfg.max_screenshot_bytes = 16 * 1024 * 1024;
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
    mcp.initialize("2025-06-18", "vm-control-test");
    let tools = mcp.request("tools/list", json!({}));
    let names: Vec<String> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    for required in [
        "vmferry_vm_info",
        "vmferry_vm_windows_list",
        "vmferry_vm_observe",
        "vmferry_vm_act",
        "vmferry_vm_launch",
    ] {
        assert!(names.contains(&required.to_string()), "缺少 {required}");
    }

    let info = mcp.tool("vmferry_vm_info", json!({}));
    assert_eq!(info.value["host_enabled"], true);
    assert_eq!(info.value["guest_enabled"], true);
    assert_eq!(info.value["control_enabled"], true);
    let screen_width = info.value["screen_width"].as_u64().unwrap() as u32;
    let screen_height = info.value["screen_height"].as_u64().unwrap() as u32;
    assert!(screen_width >= 800 && screen_height >= 600);
    assert_eq!(info.value["limits"]["max_steps"], 24);
    assert_eq!(info.value["limits"]["max_seconds"], 30);
    assert_eq!(info.value["limits"]["max_text_bytes"], 4096);
    assert_eq!(info.value["limits"]["max_frames"], 64);
    assert_eq!(info.value["limits"]["max_uia_nodes"], 200);
    assert!(info.value["limits"]["frame_ttl_secs"].as_u64().unwrap() >= 1800);
    let monitors = info.value["monitors"].as_array().unwrap();
    assert!(!monitors.is_empty(), "info 应返回至少一个显示器");
    assert_eq!(
        monitors.iter().filter(|m| m["primary"] == true).count(),
        1
    );
    assert_eq!(info.value["capabilities"]["uia"], true);
    assert_eq!(info.value["capabilities"]["shell"], true);
    assert_eq!(info.value["capabilities"]["clipboard"], true);
    assert_eq!(info.value["capabilities"]["multi_monitor"], true);
    let virtual_screen = &info.value["virtual_screen"];
    assert!(virtual_screen["width"].as_u64().unwrap() >= u64::from(screen_width));
    assert!(virtual_screen["height"].as_u64().unwrap() >= u64::from(screen_height));
    if monitors.len() == 1 {
        assert_eq!(monitors[0]["width"], screen_width);
        assert_eq!(monitors[0]["height"], screen_height);
        assert_eq!(monitors[0]["x"], virtual_screen["x"]);
        assert_eq!(monitors[0]["y"], virtual_screen["y"]);
    }
    assert_eq!(info.value["policy"]["input_allowlist"], false);
    assert_eq!(info.value["policy"]["file_upload"], false);
    assert_eq!(info.value["policy"]["vm_side_confirmation"], false);
    assert_eq!(info.value["policy"]["host_side_confirmation"], true);

    let main_id = find_fixture_window(&mut mcp);
    assert!(is_host_short_id(&json!(main_id), "cw"));

    // 窗口观察：只返回不透明 ID、几何与 PNG；不含真实窗口标题。
    let observed = mcp.tool("vmferry_vm_observe", json!({"window_id": main_id}));
    assert_eq!(observed.value["target"], "window");
    assert_eq!(observed.value["window_id"], main_id);
    assert_eq!(observed.value["width"], 641);
    assert_eq!(observed.value["height"], 397);
    let frame_id = observed.value["frame_id"].as_str().unwrap().to_string();
    assert!(is_host_short_id(&json!(frame_id), "v"));
    let raw = format!("{} {}", observed.text, serde_json::to_string(&observed.raw).unwrap());
    assert!(!raw.contains("VmFerry Control QA Fixture"), "MCP 响应泄露了窗口标题");
    assert!(!raw.contains("control-fixture.ps1"));
    let png = decode_image(&observed);
    let (w, h, non_uniform) = decode_png_dimensions_and_uniformity(&png);
    assert_eq!((w, h), (641, 397));
    assert!(non_uniform, "窗口截图不应是纯色");
    assert!(observed.value["cursor"]["in_frame"].is_boolean());
    assert!(observed.value["cursor"]["visible"].is_boolean());
    assert_eq!(observed.value["ocr_text"], Value::Null);

    // move：用下一次观察读回光标坐标。
    let moved = mcp.tool(
        "vmferry_vm_act",
        json!({"frame_id": frame_id, "steps": [{"type": "move", "x": 550, "y": 370}, {"type": "wait", "ms": 80}]}),
    );
    assert_eq!(moved.value["completed"], true);
    assert_eq!(moved.value["applied_steps"], 2);
    assert_eq!(moved.value["total_steps"], 2);
    let after_move = mcp.tool("vmferry_vm_observe", json!({"window_id": main_id}));
    assert_eq!(after_move.value["cursor"]["x"], 550);
    assert_eq!(after_move.value["cursor"]["y"], 370);
    let frame_id = after_move.value["frame_id"].as_str().unwrap().to_string();

    // 点击文本框 + Unicode 文本 + 点击按钮。
    let first = mcp.tool(
        "vmferry_vm_act",
        json!({"frame_id": frame_id, "steps": [
            {"type": "click", "x": 120, "y": 48},
            {"type": "type", "text": "你好 VmFerry 42"},
            {"type": "click", "x": 470, "y": 49}
        ]}),
    );
    assert_eq!(first.value["completed"], true);
    assert_eq!(first.value["applied_steps"], 3);
    let state = wait_state(&state_file, Duration::from_secs(6), |s| {
        s.get("COUNT").map(|v| v == "1").unwrap_or(false)
    });
    assert_eq!(state.get("TEXT").map(String::as_str), Some("你好 VmFerry 42"));
    assert_eq!(state.get("EVENT").map(String::as_str), Some("click"));

    // 点击文本框 + Ctrl+A 全选 + 替换中文/ASCII 文本 + Enter（AcceptButton）提交。
    let second = mcp.tool(
        "vmferry_vm_act",
        json!({"frame_id": frame_id, "steps": [
            {"type": "click", "x": 120, "y": 48},
            {"type": "hotkey", "keys": ["ctrl", "a"]},
            {"type": "type", "text": "第二行 ASCII 42"},
            {"type": "key", "key": "enter"}
        ]}),
    );
    assert_eq!(second.value["completed"], true);
    assert_eq!(second.value["applied_steps"], 4);
    let state = wait_state(&state_file, Duration::from_secs(6), |s| {
        s.get("COUNT").map(|v| v == "2").unwrap_or(false)
    });
    assert_eq!(state.get("TEXT").map(String::as_str), Some("第二行 ASCII 42"));

    // 右键点击窗体空白区。
    let frame_id = mcp
        .tool("vmferry_vm_observe", json!({"window_id": main_id}))
        .value["frame_id"]
        .as_str()
        .unwrap()
        .to_string();
    let right = mcp.tool(
        "vmferry_vm_act",
        json!({"frame_id": frame_id, "steps": [
            {"type": "click", "x": 610, "y": 370, "button": "right"}
        ]}),
    );
    assert_eq!(right.value["completed"], true);
    let state = wait_state(&state_file, Duration::from_secs(6), |s| {
        s.get("RIGHT").map(|v| v == "1").unwrap_or(false)
    });
    assert_eq!(state.get("RIGHT").map(String::as_str), Some("1"));

    // 左键拖拽面板：从 (410,270) 拖到 (530,310)，面板应随光标移动约 (+120,+40)。
    let drag = mcp.tool(
        "vmferry_vm_act",
        json!({"frame_id": frame_id, "steps": [
            {"type": "move", "x": 410, "y": 270},
            {"type": "drag", "from_x": 410, "from_y": 270, "to_x": 530, "to_y": 310, "duration_ms": 600},
            {"type": "wait", "ms": 120}
        ]}),
    );
    assert_eq!(drag.value["completed"], true);
    let state = wait_state(&state_file, Duration::from_secs(6), |s| {
        s.get("EVENT").map(|v| v == "drag").unwrap_or(false)
    });
    let drag_x: i32 = state["DRAG_X"].parse().unwrap();
    let drag_y: i32 = state["DRAG_Y"].parse().unwrap();
    let drag_moves: u32 = state["DRAG_MOVES"].parse().unwrap();
    assert!(
        (460..=500).contains(&drag_x) && (265..=295).contains(&drag_y),
        "拖拽终点异常：DRAG_X={drag_x} DRAG_Y={drag_y} moves={drag_moves}"
    );
    assert!(drag_moves >= 2, "拖拽未产生足够鼠标移动事件：{drag_moves}");

    // 点击 ListBox 聚焦后滚动 3 格（-360 原始 wheel delta）。
    let scroll = mcp.tool(
        "vmferry_vm_act",
        json!({"frame_id": frame_id, "steps": [
            {"type": "click", "x": 420, "y": 150},
            {"type": "scroll", "x": 420, "y": 150, "delta": -3},
            {"type": "wait", "ms": 120}
        ]}),
    );
    assert_eq!(scroll.value["completed"], true);
    let state = wait_state(&state_file, Duration::from_secs(6), |s| {
        s.get("EVENT").map(|v| v == "scroll").unwrap_or(false)
    });
    assert_eq!(state.get("SCROLL_DELTA").map(String::as_str), Some("-360"));

    // 启动第二个前台遮挡窗口，确认窗口帧输入前会自动把目标窗口切回前台并验证。
    let lock_file = dir.join("foreground.lock");
    let _splash = spawn_ps_script(
        &splash_script,
        &[
            "-LockFile".into(),
            lock_file.to_string_lossy().into_owned(),
        ],
    );
    let mut splash_id: Option<String> = None;
    let splash_found = wait_until(Duration::from_secs(8), || {
        let listed = mcp.tool("vmferry_vm_windows_list", json!({}));
        let found = listed.value["windows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["width"] == 301 && w["height"] == 201 && w["minimized"] == false)
            .map(|w| w["window_id"].as_str().unwrap().to_string());
        splash_id = found;
        splash_id.is_some()
    });
    assert!(splash_found, "前景遮挡窗口未出现");
    let splash_id = splash_id.unwrap();
    let splash_observed = mcp.tool("vmferry_vm_observe", json!({"window_id": splash_id}));
    assert_eq!(splash_observed.value["width"], 301);
    assert_eq!(splash_observed.value["height"], 201);
    let splash_frame = splash_observed.value["frame_id"].as_str().unwrap().to_string();
    let focus = mcp.tool(
        "vmferry_vm_act",
        json!({"frame_id": splash_frame, "steps": [{"type": "focus"}]}),
    );
    assert_eq!(focus.value["completed"], true);
    let splash_foreground = wait_until(Duration::from_secs(4), || {
        let listed = mcp.tool("vmferry_vm_windows_list", json!({}));
        listed.value["windows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["window_id"] == splash_id.as_str() && w["foreground"] == true)
    });
    assert!(splash_foreground, "focus 动作后遮挡窗口未成为前台窗口");
    let lock_deadline = Instant::now() + Duration::from_secs(4);
    while !lock_file.is_file() {
        assert!(
            Instant::now() < lock_deadline,
            "前台测试窗口未写入 LockSetForegroundWindow 锁定标记"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let foreground_observed = mcp.tool("vmferry_vm_observe", json!({"window_id": main_id}));
    assert_eq!(foreground_observed.value["target"], "window");
    let frame_id = foreground_observed.value["frame_id"].as_str().unwrap().to_string();
    let refocus = mcp.tool(
        "vmferry_vm_act",
        json!({"frame_id": frame_id, "steps": [
            {"type": "click", "x": 120, "y": 48},
            {"type": "hotkey", "keys": ["ctrl", "a"]},
            {"type": "type", "text": "前台恢复 77"},
            {"type": "key", "key": "enter"}
        ]}),
    );
    assert_eq!(refocus.value["completed"], true);
    let state = wait_state(&state_file, Duration::from_secs(6), |s| {
        s.get("COUNT").map(|v| v == "3").unwrap_or(false)
    });
    assert_eq!(state.get("TEXT").map(String::as_str), Some("前台恢复 77"));
    let foreground_ok = wait_until(Duration::from_secs(4), || {
        let listed = mcp.tool("vmferry_vm_windows_list", json!({}));
        listed.value["windows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["window_id"] == main_id.as_str() && w["foreground"] == true)
    });
    assert!(foreground_ok, "动作完成后主测试窗口未处于前台");

    // 主显示器桌面观察与桌面帧输入（不设前台窗口要求）。
    let desktop = mcp.tool("vmferry_vm_observe", json!({}));
    assert_eq!(desktop.value["target"], "desktop");
    assert_eq!(desktop.value["window_id"], Value::Null);
    assert_eq!(desktop.value["width"], screen_width);
    assert_eq!(desktop.value["height"], screen_height);
    assert_eq!(desktop.value["origin_x"], 0);
    assert_eq!(desktop.value["origin_y"], 0);
    assert_eq!(desktop.value["screen_width"], screen_width);
    assert_eq!(desktop.value["screen_height"], screen_height);
    let desktop_frame = desktop.value["frame_id"].as_str().unwrap().to_string();
    let desktop_png = decode_image(&desktop);
    let (dw, dh, desktop_non_uniform) = decode_png_dimensions_and_uniformity(&desktop_png);
    assert_eq!((dw, dh), (screen_width, screen_height));
    assert!(desktop_non_uniform);
    let desktop_move = mcp.tool(
        "vmferry_vm_act",
        json!({"frame_id": desktop_frame, "steps": [{"type": "move", "x": 20, "y": 20}, {"type": "wait", "ms": 80}]}),
    );
    assert_eq!(desktop_move.value["completed"], true);
    let desktop_after = mcp.tool("vmferry_vm_observe", json!({}));
    assert_eq!(desktop_after.value["cursor"]["x"], 20);
    assert_eq!(desktop_after.value["cursor"]["y"], 20);

    // 桌面观察的 OCR 路由（宿主机本地 OCR，文本标记不可信）。
    let desktop_ocr = mcp.tool("vmferry_vm_observe", json!({"ocr": true}));
    assert_eq!(desktop_ocr.images.len(), 1);
    assert_eq!(desktop_ocr.value["ocr_requested"], true);
    assert_eq!(desktop_ocr.value["ocr_text_is_untrusted"], true);
    assert_eq!(
        desktop_ocr.value["ocr_text"],
        "控制观察 OCR 测试\n语言=v6_tiny"
    );

    // 任意程序启动：返回 PID，不返回程序路径，不捕获输出。
    let launch = mcp.tool(
        "vmferry_vm_launch",
        json!({"program": r"C:\Windows\System32\cmd.exe", "args": ["/c", "exit", "0"]}),
    );
    assert_eq!(launch.value["launched"], true);
    assert!(launch.value["pid"].as_u64().unwrap() > 0);
    let launch_raw = format!("{} {}", launch.text, serde_json::to_string(&launch.raw).unwrap());
    assert!(!launch_raw.contains("cmd.exe") && !launch_raw.contains("System32"));

    // 参数与边界错误在宿主机端拒绝（不发送到虚拟机）。
    let err = mcp.tool_err(
        "vmferry_vm_launch",
        json!({"program": "notepad.exe"}),
    );
    assert_eq!(err.value["error"]["code"], "invalid_argument");
    let err = mcp.tool_err(
        "vmferry_vm_launch",
        json!({"program": r"C:\Windows\System32\cmd.exe", "working_dir": "relative-dir"}),
    );
    assert_eq!(err.value["error"]["code"], "invalid_argument");
    let err = mcp.tool_err(
        "vmferry_vm_observe",
        json!({"window_id": "w-abcdefgh"}),
    );
    assert_eq!(err.value["error"]["code"], "invalid_argument");
    let err = mcp.tool_err(
        "vmferry_vm_observe",
        json!({"window_id": "cw-abcdefgh"}),
    );
    assert_eq!(err.value["error"]["code"], "unknown_id");
    let err = mcp.tool_err(
        "vmferry_vm_act",
        json!({"frame_id": "v-abcdefgh", "steps": [{"type": "wait", "ms": 1}]}),
    );
    assert_eq!(err.value["error"]["code"], "unknown_id");
    let err = mcp.tool_err("vmferry_vm_act", json!({"frame_id": frame_id, "steps": []}));
    assert_eq!(err.value["error"]["code"], "invalid_argument");
    let too_many: Vec<Value> = (0..25).map(|_| json!({"type": "wait", "ms": 0})).collect();
    let err = mcp.tool_err(
        "vmferry_vm_act",
        json!({"frame_id": desktop_frame, "steps": too_many}),
    );
    assert_eq!(err.value["error"]["code"], "invalid_argument");
    let err = mcp.tool_err(
        "vmferry_vm_act",
        json!({"frame_id": desktop_frame, "steps": [{"type": "type", "text": "a".repeat(4097)}]}),
    );
    assert_eq!(err.value["error"]["code"], "invalid_argument");
    let err = mcp.tool_err(
        "vmferry_vm_act",
        json!({"frame_id": desktop_frame, "steps": [{"type": "click", "x": 1, "y": 2, "count": 4}]}),
    );
    assert_eq!(err.value["error"]["code"], "invalid_argument");
    let err = mcp.tool_err(
        "vmferry_vm_act",
        json!({"frame_id": desktop_frame, "steps": [{"type": "click", "x": 1, "y": 2}], "confirm": true}),
    );
    assert_eq!(err.value["error"]["code"], "invalid_argument");

    // 动作批次中途失败：报告已生效步数并使旧 frame_id 失效，避免在旧画面上继续盲操作。
    let fresh = mcp.tool("vmferry_vm_observe", json!({"window_id": main_id}));
    let fresh_frame = fresh.value["frame_id"].as_str().unwrap().to_string();
    let err = mcp.tool_err(
        "vmferry_vm_act",
        json!({"frame_id": fresh_frame, "steps": [
            {"type": "wait", "ms": 10},
            {"type": "click", "x": 9999, "y": 9999},
            {"type": "type", "text": "不会执行"}
        ]}),
    );
    assert_eq!(err.value["error"]["code"], "step_failed");
    let message = err.value["error"]["message"].as_str().unwrap();
    assert!(message.contains("第 2 步"), "错误消息缺少失败步骤：{message}");
    assert!(message.contains("此前 1 步已生效"), "错误消息缺少已生效步数：{message}");
    let err = mcp.tool_err(
        "vmferry_vm_act",
        json!({"frame_id": fresh_frame, "steps": [{"type": "wait", "ms": 1}]}),
    );
    assert_eq!(err.value["error"]["code"], "unknown_id");

    // 无效按键是虚拟机端返回的步骤失败，不污染后续输入。
    let fresh = mcp.tool("vmferry_vm_observe", json!({"window_id": main_id}));
    let fresh_frame = fresh.value["frame_id"].as_str().unwrap().to_string();
    let err = mcp.tool_err(
        "vmferry_vm_act",
        json!({"frame_id": fresh_frame, "steps": [{"type": "key", "key": "notakey"}]}),
    );
    assert_eq!(err.value["error"]["code"], "step_failed");
    assert!(
        err.value["error"]["message"].as_str().unwrap().contains("按键名称无效"),
        "错误消息未说明按键无效：{}",
        err.value["error"]["message"]
    );

    // UIA 控件树与语义动作：读取按钮/文本框，ValuePattern 填值后用 InvokePattern 提交。
    let tree = mcp.tool(
        "vmferry_vm_uia_tree",
        json!({"window_id": main_id, "max_nodes": 200}),
    );
    assert_eq!(tree.value["content_is_untrusted"], true);
    let nodes = tree.value["nodes"].as_array().unwrap();
    assert!(!nodes.is_empty(), "UIA 控件树为空");
    let textbox_node = nodes
        .iter()
        .find(|n| {
            n["actions"]
                .as_array()
                .map(|a| a.iter().any(|v| v == "set_value"))
                .unwrap_or(false)
        })
        .expect("UIA 控件树未发现支持 set_value 的文本框")
        .clone();
    let textbox_node_id = textbox_node["node_id"].as_str().unwrap().to_string();
    let button_node = nodes
        .iter()
        .find(|n| {
            n["name"] == "提交并记录"
                && n["actions"]
                    .as_array()
                    .map(|a| a.iter().any(|v| v == "invoke"))
                    .unwrap_or(false)
        })
        .expect("UIA 控件树未发现“提交并记录”按钮或 invoke 动作")
        .clone();
    let button_node_id = button_node["node_id"].as_str().unwrap().to_string();
    assert!(is_host_short_id(&json!(textbox_node_id), "u"));
    assert!(is_host_short_id(&json!(button_node_id), "u"));
    let uia_set = mcp.tool(
        "vmferry_vm_uia_act",
        json!({"node_id": textbox_node_id, "action": "set_value", "value": "UIA 自动填值 88"}),
    );
    assert_eq!(uia_set.value["action"], "set_value");
    let uia_invoke = mcp.tool(
        "vmferry_vm_uia_act",
        json!({"node_id": button_node_id, "action": "invoke"}),
    );
    assert_eq!(uia_invoke.value["action"], "invoke");
    let state = wait_state(&state_file, Duration::from_secs(6), |s| {
        s.get("COUNT").map(|v| v == "4").unwrap_or(false)
    });
    assert_eq!(state.get("TEXT").map(String::as_str), Some("UIA 自动填值 88"));

    // 文本框不支持 invoke：虚拟机端返回 uia_unsupported，宿主机会话移除该节点映射。
    let err = mcp.tool_err(
        "vmferry_vm_uia_act",
        json!({"node_id": textbox_node_id, "action": "invoke"}),
    );
    assert_eq!(err.value["error"]["code"], "uia_unsupported");
    let err = mcp.tool_err(
        "vmferry_vm_uia_act",
        json!({"node_id": button_node_id, "action": "invoke", "value": "x"}),
    );
    assert_eq!(err.value["error"]["code"], "invalid_argument");
    let err = mcp.tool_err(
        "vmferry_vm_uia_act",
        json!({"node_id": button_node_id, "action": "set_value"}),
    );
    assert_eq!(err.value["error"]["code"], "invalid_argument");
    let err = mcp.tool_err(
        "vmferry_vm_uia_act",
        json!({"node_id": button_node_id, "action": "not_an_action"}),
    );
    assert_eq!(err.value["error"]["code"], "invalid_argument");
    let err = mcp.tool_err(
        "vmferry_vm_uia_tree",
        json!({"window_id": main_id, "max_nodes": 201}),
    );
    assert_eq!(err.value["error"]["code"], "invalid_argument");
    let tree2 = mcp.tool("vmferry_vm_uia_tree", json!({"window_id": main_id}));
    assert!(tree2.value["count"].as_u64().unwrap() >= 1);
    let err = mcp.tool_err(
        "vmferry_vm_uia_act",
        json!({"node_id": button_node_id, "action": "invoke"}),
    );
    assert_eq!(err.value["error"]["code"], "unknown_id");

    // 树结构变化后的路径复用必须被身份校验拒绝：移除文本框使旧路径指向另一个控件。
    let tree3 = mcp.tool(
        "vmferry_vm_uia_tree",
        json!({"window_id": main_id, "max_nodes": 200}),
    );
    let nodes3 = tree3.value["nodes"].as_array().unwrap();
    let stale_textbox_id = nodes3
        .iter()
        .find(|n| {
            n["actions"]
                .as_array()
                .map(|a| a.iter().any(|v| v == "set_value"))
                .unwrap_or(false)
        })
        .expect("重排前仍有支持 set_value 的文本框")["node_id"]
        .as_str()
        .unwrap()
        .to_string();
    let mutate_node = nodes3
        .iter()
        .find(|n| {
            n["name"] == "移除文本框"
                && n["actions"]
                    .as_array()
                    .map(|a| a.iter().any(|v| v == "invoke"))
                    .unwrap_or(false)
        })
        .expect("UIA 控件树缺少移除文本框按钮");
    let mutate_result = mcp.tool(
        "vmferry_vm_uia_act",
        json!({"node_id": mutate_node["node_id"], "action": "invoke"}),
    );
    assert_eq!(mutate_result.value["action"], "invoke");
    let mutated = wait_state(&state_file, Duration::from_secs(6), |s| {
        s.get("EVENT").map(|v| v == "mutated").unwrap_or(false)
    });
    assert_eq!(mutated.get("COUNT").map(String::as_str), Some("4"));
    assert_eq!(
        mutated.get("TEXT").map(String::as_str),
        Some("UIA 自动填值 88")
    );
    let err = mcp.tool_err(
        "vmferry_vm_uia_act",
        json!({"node_id": stale_textbox_id, "action": "set_value", "value": "must not apply"}),
    );
    assert_eq!(
        err.value["error"]["code"], "uia_node_not_found",
        "控件树结构变化后旧路径不得施加到其它控件"
    );

    // Shell：编码命令、UTF-8 输出、退出码、stderr 与超时强杀。
    let shell = mcp.tool(
        "vmferry_vm_shell",
        json!({"command": "Write-Output 'Shell 你好 42'; [Console]::Error.WriteLine('err 7'); exit 5"}),
    );
    assert_eq!(shell.value["exit_code"], 5);
    assert_eq!(shell.value["timed_out"], false);
    assert_eq!(shell.value["truncated"], false);
    assert_eq!(shell.value["output_is_untrusted"], true);
    assert!(
        shell.value["stdout"].as_str().unwrap().contains("Shell 你好 42"),
        "Shell stdout 异常：{}",
        shell.value["stdout"]
    );
    assert!(
        shell.value["stderr"].as_str().unwrap().contains("err 7"),
        "Shell stderr 异常：{}",
        shell.value["stderr"]
    );
    let timed = mcp.tool(
        "vmferry_vm_shell",
        json!({"command": "Start-Sleep -Seconds 5; Write-Output 'never'", "timeout_ms": 300}),
    );
    assert_eq!(timed.value["timed_out"], true);
    assert_eq!(timed.value["exit_code"], Value::Null);
    assert!(!timed.value["stdout"].as_str().unwrap().contains("never"));
    assert!(
        timed.value["duration_ms"].as_u64().unwrap() < 3000,
        "超时命令未及时终止：{} ms",
        timed.value["duration_ms"]
    );
    let workdir_str = dir.to_string_lossy().into_owned();
    let wd = mcp.tool(
        "vmferry_vm_shell",
        json!({"command": "[Environment]::CurrentDirectory", "working_dir": workdir_str}),
    );
    assert_eq!(wd.value["exit_code"], 0);
    assert_eq!(
        wd.value["stdout"].as_str().unwrap().trim().to_ascii_lowercase(),
        workdir_str.to_ascii_lowercase()
    );
    let err = mcp.tool_err(
        "vmferry_vm_shell",
        json!({"command": "Write-Output x", "working_dir": "relative-dir"}),
    );
    assert_eq!(err.value["error"]["code"], "invalid_argument");
    let err = mcp.tool_err(
        "vmferry_vm_shell",
        json!({"command": "Write-Output x", "timeout_ms": 50}),
    );
    assert_eq!(err.value["error"]["code"], "invalid_argument");
    let err = mcp.tool_err(
        "vmferry_vm_shell",
        json!({"command": "a".repeat(8193)}),
    );
    assert_eq!(err.value["error"]["code"], "invalid_argument");

    // 命令执行时间必须超过默认连接 I/O 30 秒（本测试宿主 io_timeout_ms=5s），
    // 两端应按该请求的 Shell 超时放宽连接超时，返回正常结果而不是通信超时。
    let long_shell = mcp.tool(
        "vmferry_vm_shell",
        json!({
            "command": "Start-Sleep -Milliseconds 31000; Write-Output 'long shell ok'",
            "timeout_ms": 36000
        }),
    );
    assert_eq!(long_shell.value["exit_code"], 0);
    assert_eq!(long_shell.value["timed_out"], false);
    assert!(long_shell.value["stdout"]
        .as_str()
        .unwrap()
        .contains("long shell ok"));
    assert!(long_shell.value["duration_ms"].as_u64().unwrap() >= 31_000);

    // 子进程必须在挂起状态加入 Job 后再恢复；超时与正常结束都应终止后台进程树。
    let escaped_timeout_marker = dir.join("escaped-timeout-marker.txt");
    let escaped_timeout = escaped_timeout_marker
        .to_string_lossy()
        .replace('\'', "''");
    let command = format!(
        "Start-Process -FilePath cmd.exe -ArgumentList '/c ping -n 4 127.0.0.1 > nul & echo escaped > \"{escaped_timeout}\"' -WindowStyle Hidden; Start-Sleep -Seconds 5"
    );
    let job_timeout = mcp.tool(
        "vmferry_vm_shell",
        json!({"command": command, "timeout_ms": 1200}),
    );
    assert_eq!(job_timeout.value["timed_out"], true);
    std::thread::sleep(Duration::from_millis(3800));
    assert!(
        !escaped_timeout_marker.exists(),
        "Shell 超时后后台子进程逃逸出 Job 对象"
    );

    let escaped_close_marker = dir.join("escaped-close-marker.txt");
    let escaped_close = escaped_close_marker
        .to_string_lossy()
        .replace('\'', "''");
    let command = format!(
        "Start-Process -FilePath cmd.exe -ArgumentList '/c ping -n 3 127.0.0.1 > nul & echo escaped > \"{escaped_close}\"' -WindowStyle Hidden"
    );
    let job_close = mcp.tool(
        "vmferry_vm_shell",
        json!({"command": command, "timeout_ms": 10000}),
    );
    assert_eq!(job_close.value["exit_code"], 0);
    assert_eq!(job_close.value["timed_out"], false);
    std::thread::sleep(Duration::from_millis(2600));
    assert!(
        !escaped_close_marker.exists(),
        "Shell 正常结束后后台子进程未被 Job 关闭清理"
    );

    // 虚拟机剪贴板：读取旧文本，写入 Unicode 文本、读回、清空并恢复。
    let previous = mcp.tool("vmferry_vm_clipboard_get", json!({}));
    let previous_text = previous.value["text"].as_str().unwrap().to_string();
    let new_clip = "VmFerry 剪贴板 42\n第二行";
    let clip_set = mcp.tool("vmferry_vm_clipboard_set", json!({"text": new_clip}));
    assert_eq!(clip_set.value["set"], true);
    assert_eq!(
        clip_set.value["chars"].as_u64().unwrap(),
        new_clip.chars().count() as u64
    );
    let clip_get = mcp.tool("vmferry_vm_clipboard_get", json!({}));
    assert_eq!(clip_get.value["text"], new_clip);
    assert_eq!(clip_get.value["truncated"], false);
    assert_eq!(clip_get.value["content_is_untrusted"], true);
    let clip_clear = mcp.tool("vmferry_vm_clipboard_set", json!({"text": ""}));
    assert_eq!(clip_clear.value["chars"], 0);
    let clip_empty = mcp.tool("vmferry_vm_clipboard_get", json!({}));
    assert_eq!(clip_empty.value["text"], "");
    mcp.tool("vmferry_vm_clipboard_set", json!({"text": previous_text}));
    let err = mcp.tool_err(
        "vmferry_vm_clipboard_set",
        json!({"text": "a".repeat(16385)}),
    );
    assert_eq!(err.value["error"]["code"], "invalid_argument");
    let err = mcp.tool_err(
        "vmferry_vm_clipboard_set",
        json!({"text": "ok", "extra": 1}),
    );
    assert_eq!(err.value["error"]["code"], "invalid_argument");

    let status = mcp.tool("vmferry_host_status", json!({}));
    assert_eq!(status.value["control_enabled"], true);
    assert!(status.value["counters"]["control_observes"].as_u64().unwrap() >= 6);
    assert!(status.value["counters"]["control_actions"].as_u64().unwrap() >= 6);
    assert_eq!(status.value["counters"]["control_launches"], 1);
    assert!(status.value["counters"]["control_window_lists"].as_u64().unwrap() >= 2);
    assert!(status.value["counters"]["control_uia_trees"].as_u64().unwrap() >= 2);
    assert!(status.value["counters"]["control_uia_actions"].as_u64().unwrap() >= 2);
    assert_eq!(status.value["counters"]["control_shells"], 6);
    assert!(status.value["counters"]["control_clipboard_gets"].as_u64().unwrap() >= 3);
    assert!(status.value["counters"]["control_clipboard_sets"].as_u64().unwrap() >= 3);
    assert_eq!(mcp.finish().success(), true);
}

#[test]
fn vm_control_reports_guest_side_disabled() {
    let dir = test_dir("vm-control-disabled");
    let downloads = dir.join("Downloads");
    let inbox = dir.join("Inbox");
    let state_dir = dir.join("State");
    for d in [&downloads, &inbox, &state_dir] {
        fs::create_dir_all(d).unwrap();
    }
    let keys = make_keys();
    // 虚拟机端保持默认 enabled=false；宿主机端显式开启。
    let guest_cfg = default_guest_config("127.0.0.1:0", &downloads, &keys);
    assert_eq!(guest_cfg.control.enabled, false);
    let guest = RunningGuest::start(guest_cfg);
    let mut host_cfg = default_host_config(guest.addr, &inbox, &state_dir, &keys);
    host_cfg.control.enabled = true;
    let host_path = dir.join("host.toml");
    save_host_toml(&host_path, &host_cfg);

    let mut mcp = McpClient::start(&host_path);
    mcp.initialize("2025-06-18", "vm-control-disabled-test");
    let info = mcp.tool("vmferry_vm_info", json!({}));
    assert_eq!(info.value["host_enabled"], true);
    assert_eq!(info.value["guest_enabled"], false);
    assert_eq!(info.value["control_enabled"], false);
    for (tool, args) in [
        ("vmferry_vm_windows_list", json!({})),
        ("vmferry_vm_observe", json!({})),
        ("vmferry_vm_observe", json!({"window_id": "cw-abcdefgh"})),
        ("vmferry_vm_launch", json!({"program": r"C:\Windows\System32\cmd.exe"})),
        ("vmferry_vm_act", json!({"frame_id": "v-abcdefgh", "steps": [{"type": "wait", "ms": 1}]})),
    ] {
        let result = if tool == "vmferry_vm_observe" && args.get("window_id").is_some() {
            // 不存在于宿主机窗口映射表的 ID 在发往虚拟机前就被拒绝。
            let e = mcp.tool_err(tool, args);
            assert_eq!(e.value["error"]["code"], "unknown_id", "{tool}");
            continue;
        } else if tool == "vmferry_vm_act" {
            let e = mcp.tool_err(tool, args);
            assert_eq!(e.value["error"]["code"], "unknown_id", "{tool}");
            continue;
        } else {
            mcp.tool_err(tool, args)
        };
        assert_eq!(result.value["error"]["code"], "control_disabled", "{tool}");
    }
    assert_eq!(mcp.finish().success(), true);
}
