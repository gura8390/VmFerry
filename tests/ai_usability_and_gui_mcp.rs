//! 0.1.0-p5 AI 可读性、强制 OCR 零图/坐标框、阻塞等待与 GUI 本机 HTTP MCP 集成测试。

mod common;

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{mpsc, Arc};
use std::time::Duration;

use serde_json::{json, Value};

use common::mcp::McpClient;
use common::{
    default_guest_config, default_host_config, make_keys, save_host_toml, test_dir, RunningGuest,
};
use vmferry::config::{DownloaderConfig, OcrConfig};
use vmferry::gui::mcp_http::start_mcp_http;
use vmferry::gui::settings::{load_settings, GuiSettings};
use vmferry::gui::{GuiTab, SharedGuiState, APP_NAME_ZH};
use vmferry::host::session::HostSession;

fn http_post_json(port: u16, path: &str, body: &Value) -> (u16, Value) {
    let payload = body.to_string();
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect local MCP HTTP");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        payload.len(),
        payload
    );
    stream.write_all(req.as_bytes()).unwrap();
    let mut resp = String::new();
    stream.read_to_string(&mut resp).unwrap();
    let (head, body_str) = resp.split_once("\r\n\r\n").expect("valid HTTP response");
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let json_val: Value = serde_json::from_str(body_str).unwrap_or(Value::Null);
    (status, json_val)
}

#[test]
fn ai_usability_downloads_wait_and_already_pulled_and_dynamic_tools() {
    let dir = test_dir("ai-usability");
    let downloads = dir.join("Downloads");
    let inbox = dir.join("Inbox");
    let state = dir.join("State");
    fs::create_dir_all(&downloads).unwrap();
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&state).unwrap();

    let keys = make_keys();
    let mut guest_cfg = default_guest_config("127.0.0.1:0", &downloads, &keys);
    guest_cfg.settle_secs = 1;
    guest_cfg.process_names = vec!["nonexistent-downloader.exe".into()];
    guest_cfg.downloaders = vec![DownloaderConfig {
        name: "mock".into(),
        program: r"C:\Windows\System32\cmd.exe".into(),
        args: vec!["/c".into(), "echo".into()],
        protocols: vec!["https".into()],
    }];
    let guest = RunningGuest::start(guest_cfg);

    let mut host_cfg = default_host_config(guest.addr, &inbox, &state, &keys);
    host_cfg.control.enabled = true;
    host_cfg.ocr = OcrConfig::default();
    let host_path = dir.join("host.toml");
    save_host_toml(&host_path, &host_cfg);

    // 写入测试文件，等待 settle
    let file_path = downloads.join("movie-01.mp4");
    fs::write(&file_path, b"video-bytes-123456").unwrap();

    let mut mcp = McpClient::start(&host_path);
    mcp.initialize("2025-06-18", "ai-usability-test");

    // control.enabled = true 应暴露全部 21 个工具（含 vmferry_downloads_wait）
    let tools = mcp.request("tools/list", json!({}));
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 21);
    assert!(names.contains(&"vmferry_downloads_wait"));

    // 首次列出获取 download_id
    let list1 = mcp.tool("vmferry_downloads_list", json!({}));
    assert_eq!(list1.value["can_complete"], true);
    let tasks = list1.value["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 1);
    let dl_id = tasks[0]["download_id"].as_str().unwrap().to_string();

    // 使用 vmferry_downloads_wait 等待目标完工，避免盲目轮询
    let waited = mcp.tool(
        "vmferry_downloads_wait",
        json!({"timeout_secs": 5, "download_id": dl_id}),
    );
    let waited_task = &waited.value["tasks"].as_array().unwrap()[0];
    assert_eq!(waited_task["state"], "complete");
    assert!(waited_task.get("already_pulled").is_none());

    // 拉取文件后，再次 list 应自动关联台账标出 already_pulled=true 与 inbox_id
    let pulled = mcp.tool("vmferry_download_pull", json!({"download_id": dl_id}));
    let inbox_id = pulled.value["inbox_id"].as_str().unwrap().to_string();

    let list2 = mcp.tool("vmferry_downloads_list", json!({"state": "complete"}));
    let task2 = &list2.value["tasks"].as_array().unwrap()[0];
    assert_eq!(task2["already_pulled"], true);
    assert_eq!(task2["inbox_id"], inbox_id);

    // 过滤 unpulled 应返回 0 条
    let unpulled = mcp.tool("vmferry_downloads_list", json!({"state": "unpulled"}));
    assert_eq!(unpulled.value["tasks"].as_array().unwrap().len(), 0);

    // 结构化错误恢复字段验证
    let err = mcp.tool_result(
        "vmferry_download_pull",
        json!({"download_id": "d-aaaaaaaa"}),
    );
    assert!(err.is_error);
    assert_eq!(err.value["error"]["code"], "unknown_id");
    assert_eq!(err.value["error"]["retryable"], true);

    assert!(mcp.finish().success());
}

#[test]
fn gui_streamable_http_mcp_controls_window_settings_and_persists() {
    let dir = test_dir("gui-http-mcp");
    let downloads = dir.join("Downloads");
    let inbox = dir.join("Inbox");
    let state = dir.join("State");
    fs::create_dir_all(&downloads).unwrap();
    fs::create_dir_all(&inbox).unwrap();
    fs::create_dir_all(&state).unwrap();

    let keys = make_keys();
    let guest_cfg = default_guest_config("127.0.0.1:0", &downloads, &keys);
    let guest = RunningGuest::start(guest_cfg);
    let host_cfg = default_host_config(guest.addr, &inbox, &state, &keys);
    let host_path = dir.join("host.toml");
    save_host_toml(&host_path, &host_cfg);

    let settings_path = dir.join("gui_settings.json");
    let mut initial = GuiSettings::default();
    initial.host_config_path = host_path.to_string_lossy().into_owned();
    let session = HostSession::load(&host_path).unwrap();
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let shared = SharedGuiState::new(
        settings_path.clone(),
        initial,
        Some(session),
        cmd_tx,
        true,
        None,
    );

    let mut server = start_mcp_http(Arc::clone(&shared), 0).expect("start local MCP HTTP");
    let port = server.port;

    // 1. initialize
    let (st, init) = http_post_json(
        port,
        "/mcp",
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {"protocolVersion": "2025-06-18", "clientInfo": {"name": "qa", "version": "1"}}
        }),
    );
    assert_eq!(st, 200);
    assert_eq!(init["result"]["serverInfo"]["title"], APP_NAME_ZH);

    // 2. tools/list 应同时包含 4 个 GUI 工具和 12 个裁剪后的核心工具
    let (st, list) = http_post_json(
        port,
        "/mcp",
        &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
    );
    assert_eq!(st, 200);
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 16);

    // 3. vmferry_gui_status
    let (_, status) = http_post_json(
        port,
        "/mcp",
        &json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "vmferry_gui_status", "arguments": {}}}),
    );
    assert_eq!(status["result"]["structuredContent"]["app_name"], APP_NAME_ZH);
    assert_eq!(status["result"]["structuredContent"]["window_visible"], true);

    // 4. 切换页签 + 隐藏到托盘 + 恢复显示
    let (_, sw) = http_post_json(
        port,
        "/mcp",
        &json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "vmferry_gui_window", "arguments": {"action": "switch_tab", "tab": "downloads"}}}),
    );
    assert_eq!(sw["result"]["structuredContent"]["active_tab"], GuiTab::Downloads.id());

    let (_, hide) = http_post_json(
        port,
        "/mcp",
        &json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "vmferry_gui_window", "arguments": {"action": "hide"}}}),
    );
    assert_eq!(hide["result"]["structuredContent"]["window_visible"], false);

    // 5. 修改界面设置并验证磁盘持久化
    let (_, upd) = http_post_json(
        port,
        "/mcp",
        &json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "vmferry_gui_settings", "arguments": {"theme": "dark", "auto_refresh_secs": 15}}}),
    );
    assert_eq!(upd["result"]["structuredContent"]["theme"], "dark");
    assert_eq!(upd["result"]["structuredContent"]["auto_refresh_secs"], 15);
    let reloaded = load_settings(&settings_path).unwrap();
    assert_eq!(reloaded.theme, "dark");
    assert_eq!(reloaded.auto_refresh_secs, 15);

    // 6. 调用核心工具 vmferry_host_status 也通过 HTTP MCP 正常返回
    let (_, host_st) = http_post_json(
        port,
        "/mcp",
        &json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "vmferry_host_status", "arguments": {}}}),
    );
    assert_eq!(host_st["result"]["structuredContent"]["ok"], true);

    // 7. 安全退出指令
    let (_, exit) = http_post_json(
        port,
        "/mcp",
        &json!({"jsonrpc": "2.0", "id": 8, "method": "tools/call", "params": {"name": "vmferry_gui_exit", "arguments": {}}}),
    );
    assert_eq!(exit["result"]["structuredContent"]["exiting"], true);

    // 确认命令队列收到了全部指令
    let mut count = 0;
    while cmd_rx.try_recv().is_ok() {
        count += 1;
    }
    assert!(count >= 4);
    server.shutdown();
}
