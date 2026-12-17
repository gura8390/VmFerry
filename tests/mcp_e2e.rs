//! 真实 MCP stdio 子进程端到端验收：
//! 启动 → initialize → tools/list → 提交下载 → 下载监控 → 拉取校验落盘 → 删除虚拟机原文件
//! → OCR 设置修改并重启持久化 → 错误反馈 → stdin 关闭后退出。

mod common;

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use common::*;
use common::mcp::McpClient;
use serde_json::{json, Value};
use vmferry::config::OcrConfig;
use vmferry::sanitize::sha256_hex;
use vmferry::win::motw::has_valid_motw;

fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(80));
    }
}

fn write_mock_downloader(dir: &Path, target: &Path, submit_log: &Path) -> std::path::PathBuf {
    let script = dir.join("mock-downloader.ps1");
    let content = format!(
        "param([string]$Link)\r\n\
         $ErrorActionPreference='Stop'\r\n\
         [IO.File]::WriteAllText('{}', $Link, [Text.UTF8Encoding]::new($false))\r\n\
         $n=96000\r\n\
         $b=New-Object byte[] $n\r\n\
         for($i=0;$i -lt $n;$i++){{ $b[$i]=[byte]($i % 251) }}\r\n\
         [IO.File]::WriteAllBytes('{}', $b)\r\n",
        ps_quote(submit_log),
        ps_quote(target)
    );
    // Windows PowerShell 5.1 对无 BOM 的 UTF-8 脚本按系统 ANSI 代码页解读；中文必须带 BOM。
    fs::write(&script, format!("\u{FEFF}{content}")).unwrap();
    script
}

fn write_mock_ocr(dir: &Path) -> std::path::PathBuf {
    let script = dir.join("mock-ocr.ps1");
    fs::write(
        &script,
        concat!(
            "\u{FEFF}param([string]$Image,[string]$Output,[string]$Language)\r\n",
            "$ErrorActionPreference='Stop'\r\n",
            "$b=[IO.File]::ReadAllBytes($Image)\r\n",
            "if ($b.Length -lt 8 -or $b[0] -ne 137 -or $b[1] -ne 80) { exit 3 }\r\n",
            "[IO.File]::WriteAllText($Output, \"下载进度 42%`n语言=$Language\", [Text.UTF8Encoding]::new($false))\r\n"
        ),
    )
    .unwrap();
    script
}

#[test]
fn mcp_stdio_full_workflow_and_persistence() {
    let dir = test_dir("mcp-e2e");
    let downloads = dir.join("Downloads");
    let inbox = dir.join("Inbox");
    let state = dir.join("State");
    let scripts = dir.join("scripts");
    for d in [&downloads, &inbox, &state, &scripts] {
        fs::create_dir_all(d).unwrap();
    }
    let keys = make_keys();
    let target = downloads.join("演示 文档 [final].mp4");
    let submit_log = dir.join("submitted-url.txt");
    let downloader_script = write_mock_downloader(&scripts, &target, &submit_log);
    let ocr_script = write_mock_ocr(&scripts);
    let powershell = powershell_path();

    let mut guest_cfg = default_guest_config("127.0.0.1:0", &downloads, &keys);
    guest_cfg.downloaders = vec![make_downloader(
        "mock",
        &["http", "https"],
        &powershell,
        vec![
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-ExecutionPolicy".into(),
            "Bypass".into(),
            "-File".into(),
            downloader_script.to_string_lossy().into_owned(),
        ],
    )];
    guest_cfg.default_downloader = Some("mock".into());
    let guest = RunningGuest::start(guest_cfg);

    let mut host_cfg = default_host_config(guest.addr, &inbox, &state, &keys);
    host_cfg.ocr = OcrConfig {
        enabled: false,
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
    };
    let host_path = dir.join("host.toml");
    save_host_toml(&host_path, &host_cfg);

    let mut mcp = McpClient::start(&host_path);
    let init = mcp.request(
        "initialize",
        json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "vmferry-e2e-test", "version": "0.1.0"}
        }),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(init["result"]["serverInfo"]["name"], "vmferry-host");
    assert_eq!(init["result"]["capabilities"]["tools"]["listChanged"], false);
    assert!(init["result"]["instructions"].as_str().unwrap().contains("不可信"));
    assert!(init["result"]["instructions"]
        .as_str()
        .unwrap()
        .contains("不需要二次确认"));
    mcp.notify("notifications/initialized", json!({}));

    let tools = mcp.request("tools/list", json!({}));
    let tools = tools["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names.len(), 20);
    for required in [
        "vmferry_downloads_list",
        "vmferry_download_submit",
        "vmferry_download_pull",
        "vmferry_remote_delete",
        "vmferry_windows_list",
        "vmferry_window_capture",
        "vmferry_config_get",
        "vmferry_config_update",
        "vmferry_vm_info",
        "vmferry_vm_windows_list",
        "vmferry_vm_observe",
        "vmferry_vm_act",
        "vmferry_vm_launch",
        "vmferry_vm_uia_tree",
        "vmferry_vm_uia_act",
        "vmferry_vm_shell",
        "vmferry_vm_clipboard_get",
        "vmferry_vm_clipboard_set",
    ] {
        assert!(names.contains(&required), "MCP 缺少工具 {required}");
    }

    let resources = mcp.request("resources/list", json!({}));
    assert_eq!(resources["result"]["resources"].as_array().unwrap().len(), 2);
    let config_resource = mcp.request("resources/read", json!({"uri": "vmferry://config"}));
    let resource_text = config_resource["result"]["contents"][0]["text"].as_str().unwrap();
    assert!(!resource_text.contains(&keys.host_priv_hex));
    let resource_json: Value = serde_json::from_str(resource_text).unwrap();
    assert_eq!(resource_json["config"]["host_private_key"], "已配置（隐藏）");
    assert_eq!(resource_json["config"]["control"]["enabled"], false);

    let status = mcp.tool("vmferry_host_status", json!({}));
    assert_eq!(status.value["listener_active"], false);
    assert_eq!(status.value["transport"], "stdio");
    assert_eq!(status.value["ok"], true);
    assert_eq!(status.value["control_enabled"], false);

    // 控制默认关闭：info 告知开关状态，其他控制工具被宿主机端拒绝。
    let vm_info = mcp.tool("vmferry_vm_info", json!({}));
    assert_eq!(vm_info.value["ok"], true);
    assert_eq!(vm_info.value["host_enabled"], false);
    assert_eq!(vm_info.value["control_enabled"], false);
    assert_eq!(vm_info.value["policy"]["input_allowlist"], false);
    assert_eq!(vm_info.value["policy"]["file_upload"], false);
    assert_eq!(vm_info.value["policy"]["vm_side_confirmation"], false);
    for (tool, args) in [
        ("vmferry_vm_windows_list", json!({})),
        ("vmferry_vm_observe", json!({})),
        ("vmferry_vm_launch", json!({"program": r"C:\Windows\System32\notepad.exe"})),
    ] {
        let err = mcp.tool_err(tool, args);
        assert_eq!(err.value["error"]["code"], "control_disabled", "{tool}");
    }
    let err = mcp.tool_err("vmferry_vm_act", json!({"frame_id": "v-abcdefgh", "steps": [{"type": "click", "y": 1}]}));
    assert_eq!(err.value["error"]["code"], "invalid_argument");
    let err = mcp.tool_err("vmferry_vm_act", json!({"frame_id": "v-abcdefgh", "steps": [{"type": "unsupported"}]}));
    assert_eq!(err.value["error"]["code"], "invalid_argument");

    // 错误参数与协议错误反馈。
    let err = mcp.tool_err("vmferry_download_submit", json!({"url": "https://example.com/a b"}));
    assert_eq!(err.value["error"]["code"], "invalid_argument");
    let err = mcp.tool_err("vmferry_download_submit", json!({"url": "javascript:alert(1)"}));
    assert_eq!(err.value["error"]["code"], "scheme_not_allowed");
    let err = mcp.tool_err(
        "vmferry_download_submit",
        json!({"url": "https://example.com/a", "extra": 1}),
    );
    assert_eq!(err.value["error"]["code"], "invalid_argument");
    let err = mcp.tool_err(
        "vmferry_remote_delete",
        json!({"download_id": "d-abcdefgh", "confirm": false}),
    );
    assert_eq!(err.value["error"]["code"], "invalid_argument");
    let unknown_tool = mcp.request("tools/call", json!({"name": "no_such_tool", "arguments": {}}));
    assert_eq!(unknown_tool["error"]["code"], -32602);
    let unknown_method = mcp.request("does/not/exist", json!({}));
    assert_eq!(unknown_method["error"]["code"], -32601);

    mcp.send_line("{not valid json");
    let parse_error = mcp.read_response();
    assert_eq!(parse_error["error"]["code"], -32700);

    let empty = mcp.tool("vmferry_downloads_list", json!({}));
    assert_eq!(empty.value["virtual_machine"]["watcher_active"], true);
    assert_eq!(empty.value["tasks"].as_array().unwrap().len(), 0);

    // 提交任务：真实启动 PowerShell 模拟下载器写入目标文件。
    let url = "https://example.com/files/demo%20archive.mp4?token=secret";
    let submit = mcp.tool("vmferry_download_submit", json!({"url": url}));
    assert_eq!(submit.value["accepted"], true);
    assert_eq!(submit.value["downloader"], "mock");
    assert_eq!(submit.value["link_sha256"], sha256_hex(url.as_bytes()));
    let submit_raw = serde_json::to_string(&submit.raw).unwrap();
    assert!(!submit_raw.contains("example.com"));
    assert!(!submit_raw.contains("token=secret"));
    assert!(
        wait_until(Duration::from_secs(8), || {
            fs::read_to_string(&submit_log).map(|s| s == url).unwrap_or(false)
        }),
        "模拟下载器未收到链接"
    );
    assert!(wait_until(Duration::from_secs(10), || target.is_file() && fs::metadata(&target).unwrap().len() == 96_000));

    // 轮询下载列表，直到真实完工；MCP 响应中不得出现真实文件名。
    let deadline = Instant::now() + Duration::from_secs(20);
    let download_id = loop {
        let listed = mcp.tool("vmferry_downloads_list", json!({}));
        let raw_text = format!("{} {}", listed.text, serde_json::to_string(&listed.raw).unwrap());
        assert!(!raw_text.contains("演示 文档 [final].mp4"), "MCP 泄露了真实文件名");
        if let Some(task) = listed.value["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["state"] == "complete")
        {
            assert_eq!(task["progress_percent"], 100);
            assert_eq!(task["category"], "video");
            assert!(task.get("name").is_none(), "MCP 任务对象不得包含 name 字段");
            assert_eq!(task["size_bytes"], 96_000);
            break task["download_id"].as_str().unwrap().to_string();
        }
        assert!(
            Instant::now() < deadline,
            "等待下载完工超时；最后一次列表：{}",
            serde_json::to_string_pretty(&listed.value).unwrap()
        );
        std::thread::sleep(Duration::from_millis(150));
    };
    assert!(download_id.starts_with("d-") && download_id.len() == 10);

    // 拉取并零信任落盘。
    let pulled = mcp.tool("vmferry_download_pull", json!({"download_id": download_id}));
    let inbox_id = pulled.value["inbox_id"].as_str().unwrap().to_string();
    assert!(inbox_id.starts_with("i-") && inbox_id.len() == 10);
    let expected: Vec<u8> = (0..96_000u32).map(|i| (i % 251) as u8).collect();
    let expected_hash = sha256_hex(&expected);
    assert_eq!(pulled.value["sha256"], expected_hash);
    assert_eq!(pulled.value["motw_verified"], true);
    assert_eq!(pulled.value["integrity_verified"], true);
    assert_eq!(pulled.value["size_bytes"], 96_000);
    let pull_raw = format!("{} {}", pulled.text, serde_json::to_string(&pulled.raw).unwrap());
    assert!(!pull_raw.contains("演示 文档 [final].mp4"));
    assert!(!pull_raw.contains(&inbox.to_string_lossy().to_string()));
    let landed_name = "演示 文档 [final].mp4";
    let landed_path = inbox.join(landed_name);
    assert!(landed_path.is_file());
    assert_eq!(fs::read(&landed_path).unwrap(), expected);
    assert!(has_valid_motw(&landed_path));
    let ads = fs::read_to_string(format!("{}:Zone.Identifier", landed_path.display())).unwrap();
    assert!(ads.contains("ZoneId=3"));

    let inbox_list = mcp.tool("vmferry_inbox_list", json!({}));
    assert_eq!(inbox_list.value["count"], 1);
    assert_eq!(inbox_list.value["entries"][0]["inbox_id"], inbox_id);
    assert_eq!(inbox_list.value["entries"][0]["motw_verified"], true);
    let inbox_raw = format!("{} {}", inbox_list.text, serde_json::to_string(&inbox_list.raw).unwrap());
    assert!(!inbox_raw.contains(landed_name));
    assert!(!inbox_raw.contains(&inbox.to_string_lossy().to_string()));

    // 删除虚拟机原文件：必须显式确认；未确认与错误的 ID 都不得删除。
    let err = mcp.tool_err(
        "vmferry_remote_delete",
        json!({"download_id": download_id, "confirm": false}),
    );
    assert_eq!(err.value["error"]["code"], "invalid_argument");
    assert!(target.is_file());
    let deleted = mcp.tool(
        "vmferry_remote_delete",
        json!({"download_id": download_id, "confirm": true}),
    );
    assert_eq!(deleted.value["freed_bytes"], 96_000);
    assert_eq!(deleted.value["confirmed"], true);
    assert!(!target.exists(), "虚拟机端应已删除原文件");
    assert!(landed_path.is_file(), "宿主机收件箱副本必须保留");
    let deleted_raw = serde_json::to_string(&deleted.raw).unwrap();
    assert!(!deleted_raw.contains("演示 文档"));
    let stale = mcp.tool_err(
        "vmferry_download_pull",
        json!({"download_id": download_id}),
    );
    assert_eq!(stale.value["error"]["code"], "unknown_id");

    // MCP 修改并持久化运行设置。
    let updated = mcp.tool("vmferry_config_update", json!({"ocr_enabled": true}));
    assert_eq!(updated.value["updated"], true);
    assert_eq!(updated.value["persisted"], true);
    assert_eq!(updated.value["config"]["ocr"]["enabled"], true);
    let disk = fs::read_to_string(&host_path).unwrap();
    assert!(disk.contains("enabled = true"));
    let status_before = mcp.tool("vmferry_host_status", json!({}));
    assert_eq!(status_before.value["counters"]["config_updates"], 1);

    let exit = mcp.finish();
    assert!(exit.success(), "关闭 stdin 后 MCP 应正常退出");

    // 重启后复核设置持久化，并验证协议版本协商。
    let mut mcp2 = McpClient::start(&host_path);
    let init2 = mcp2.request(
        "initialize",
        json!({"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "restart-test", "version": "1"}}),
    );
    assert_eq!(init2["result"]["protocolVersion"], "2025-03-26");
    mcp2.notify("notifications/initialized", json!({}));
    let cfg = mcp2.tool("vmferry_config_get", json!({}));
    assert_eq!(cfg.value["config"]["ocr"]["enabled"], true);
    assert_eq!(cfg.value["config"]["host_private_key"], "已配置（隐藏）");
    let st = mcp2.tool("vmferry_host_status", json!({}));
    assert_eq!(st.value["inbox_record_count"], 1);
    assert_eq!(st.value["ocr_enabled"], true);
    assert_eq!(st.value["counters"]["config_updates"], 0);
    // 新进程重新发现收件箱台账且不泄露文件名。
    let inbox2 = mcp2.tool("vmferry_inbox_list", json!({}));
    assert_eq!(inbox2.value["count"], 1);
    assert_eq!(inbox2.value["entries"][0]["inbox_id"], inbox_id);
    assert!(!inbox2.text.contains(landed_name));
    let exit2 = mcp2.finish();
    assert!(exit2.success());
    drop(guest);
}

#[test]
fn mcp_rejects_enabling_ocr_when_program_is_missing() {
    let dir = test_dir("mcp-ocr-missing");
    let inbox = dir.join("Inbox");
    let state = dir.join("State");
    let keys = make_keys();
    let mut cfg = default_host_config("127.0.0.1:47820".parse().unwrap(), &inbox, &state, &keys);
    cfg.ocr.enabled = false;
    cfg.ocr.program = dir.join("missing-ocr.exe").to_string_lossy().into_owned();
    let host_path = dir.join("host.toml");
    save_host_toml(&host_path, &cfg);
    // 配置本身可加载（OCR 未启用），但启用操作必须失败且不得改盘。
    let mut mcp = McpClient::start(&host_path);
    mcp.request(
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}),
    );
    mcp.notify("notifications/initialized", json!({}));
    let err = mcp.tool_err("vmferry_config_update", json!({"ocr_enabled": true}));
    assert_eq!(err.value["error"]["code"], "config_error");
    let cfg_now = mcp.tool("vmferry_config_get", json!({}));
    assert_eq!(cfg_now.value["config"]["ocr"]["enabled"], false);
    assert!(fs::read_to_string(&host_path).unwrap().contains("enabled = false"));
    assert!(mcp.finish().success());
}
