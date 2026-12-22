//! 桌面 GUI 内置本机 Streamable HTTP MCP 服务（仅绑定 127.0.0.1）。
//! 统一暴露 VmFerry 全部核心 MCP 工具与桌面 GUI 窗口/设置/退出控制工具。

use std::io::Read;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tiny_http::{Header, Method, Response, Server, StatusCode};

use crate::host::mcp::{handle_message, tool_definitions_for};
use crate::VERSION;

use super::settings::save_settings_atomic;
use super::startup;
use super::{GuiCommand, GuiTab, SharedGuiState, APP_NAME_ZH};

pub struct McpHttpHandle {
    pub port: u16,
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl McpHttpHandle {
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for McpHttpHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn gui_tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "vmferry_gui_status",
            "title": "查询桌面端运行状态",
            "description": "返回虚拟机摆渡车桌面端的窗口显示状态、当前页签、托盘注册状态、开机自启状态、已加载配置路径与本机 MCP 监听端口。",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        }),
        json!({
            "name": "vmferry_gui_window",
            "title": "控制桌面端窗口与页签",
            "description": "显示、隐藏到托盘、聚焦主窗口，或切换到指定功能页签（overview/downloads/inbox/vm/settings）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["show", "hide", "focus", "switch_tab"], "description": "窗口控制动作"},
                    "tab": {"type": "string", "enum": ["overview", "downloads", "inbox", "vm", "settings"], "description": "当 action=switch_tab 时指定目标页签"}
                },
                "required": ["action"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "vmferry_gui_settings",
            "title": "读写桌面端界面设置",
            "description": "读取或修改虚拟机摆渡车桌面端设置（主题、关闭到托盘、启动隐藏、开机自启动快捷方式、自动刷新秒数），修改后实时同步界面并持久化。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "theme": {"type": "string", "enum": ["light", "dark", "system"], "description": "可选：界面主题（浅色/深色/跟随系统）"},
                    "accent": {"type": "string", "enum": ["blue", "teal", "indigo", "amber"], "description": "可选：品牌强调色"},
                    "density": {"type": "string", "enum": ["standard", "compact"], "description": "可选：界面密度"},
                    "close_to_tray": {"type": "boolean", "description": "可选：关闭主窗时隐藏到系统托盘"},
                    "start_minimized": {"type": "boolean", "description": "可选：登录自启动时默认隐藏到托盘"},
                    "autostart": {"type": "boolean", "description": "可选：启用或移除 Windows 启动文件夹自启快捷方式"},
                    "auto_refresh_secs": {"type": "integer", "minimum": 0, "maximum": 300, "description": "可选：下载列表自动刷新间隔（0 表示关闭）"}
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "vmferry_gui_exit",
            "title": "安全退出桌面端",
            "description": "通知虚拟机摆渡车桌面端移除托盘图标并安全退出进程。",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        }),
    ]
}

pub fn start_mcp_http(shared: Arc<SharedGuiState>, port: u16) -> Result<McpHttpHandle, String> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let server = Server::http(addr)
        .map_err(|e| format!("无法在 127.0.0.1:{port} 启动本机 MCP HTTP 服务：{e}"))?;
    let actual_port = server.server_addr().to_ip().map(|a| a.port()).unwrap_or(port);
    if let Ok(mut guard) = shared.mcp_port.lock() {
        *guard = Some(actual_port);
    }
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let join = std::thread::Builder::new()
        .name("vmferry-gui-mcp".to_string())
        .spawn(move || {
            while !stop_thread.load(Ordering::SeqCst) {
                match server.recv_timeout(Duration::from_millis(200)) {
                    Ok(Some(mut req)) => {
                        let url = req.url().to_string();
                        let method = req.method().clone();
                        if method == Method::Get && url == "/health" {
                            let body = json!({
                                "ok": true,
                                "app": APP_NAME_ZH,
                                "version": VERSION,
                                "port": actual_port
                            })
                            .to_string();
                            let _ = req.respond(json_response(200, body));
                            continue;
                        }
                        if method == Method::Post && (url == "/mcp" || url == "/") {
                            let mut body = String::new();
                            let _ = req.as_reader().take(1024 * 1024).read_to_string(&mut body);
                            match dispatch_http_rpc(&shared, body.trim()) {
                                Some(resp_val) => {
                                    let _ = req.respond(json_response(200, resp_val.to_string()));
                                }
                                None => {
                                    let _ = req.respond(Response::empty(StatusCode(202)));
                                }
                            }
                            continue;
                        }
                        let _ = req.respond(json_response(
                            404,
                            json!({"error": "仅支持 POST /mcp 与 GET /health"}).to_string(),
                        ));
                    }
                    Ok(None) => {}
                    Err(_) => break,
                }
            }
        })
        .map_err(|e| format!("启动 MCP HTTP 线程失败：{e}"))?;
    Ok(McpHttpHandle {
        port: actual_port,
        stop,
        join: Some(join),
    })
}

fn json_response(status: u16, body: String) -> Response<std::io::Cursor<Vec<u8>>> {
    let header = Header::from_bytes("Content-Type", "application/json; charset=utf-8").unwrap();
    Response::from_string(body)
        .with_status_code(StatusCode(status))
        .with_header(header)
}

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn rpc_err(id: Value, code: i64, msg: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": msg}})
}

fn gui_tool_ok(value: Value) -> Value {
    let text = serde_json::to_string(&value).unwrap_or_else(|_| "{\"ok\":true}".to_string());
    json!({
        "content": [{"type": "text", "text": text}],
        "structuredContent": value,
        "isError": false
    })
}

fn gui_tool_err(code: &str, msg: &str) -> Value {
    json!({
        "content": [{"type": "text", "text": format!("错误 [{code}]：{msg}")}],
        "structuredContent": {"ok": false, "error": {"code": code, "message": msg}},
        "isError": true
    })
}

fn dispatch_http_rpc(shared: &Arc<SharedGuiState>, line: &str) -> Option<Value> {
    let msg: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(_) => return Some(rpc_err(Value::Null, -32700, "JSON 解析失败")),
    };
    let obj = msg.as_object()?;
    let id_present = obj.contains_key("id");
    let id = obj.get("id").cloned().unwrap_or(Value::Null);
    if !id_present {
        return None;
    }
    let method = obj.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));

    match method {
        "initialize" => {
            let requested = params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("2025-06-18");
            let negotiated = if matches!(requested, "2025-06-18" | "2025-03-26" | "2024-11-05") {
                requested
            } else {
                "2025-06-18"
            };
            Some(rpc_ok(
                id,
                json!({
                    "protocolVersion": negotiated,
                    "capabilities": {
                        "tools": {"listChanged": false},
                        "resources": {"subscribe": false, "listChanged": false}
                    },
                    "serverInfo": {
                        "name": "vmferry-gui",
                        "title": APP_NAME_ZH,
                        "version": VERSION
                    },
                    "instructions": "虚拟机摆渡车桌面端内置本机 Streamable HTTP MCP（127.0.0.1），同时提供桌面窗口/设置/退出控制与 VmFerry 核心虚拟机摆渡能力。"
                }),
            ))
        }
        "ping" => Some(rpc_ok(id, json!({}))),
        "tools/list" => {
            let mut tools = gui_tool_definitions();
            if let Ok(guard) = shared.session.lock() {
                if let Some(sess) = guard.as_ref() {
                    tools.extend(tool_definitions_for(sess.config().control.enabled));
                }
            }
            Some(rpc_ok(id, json!({"tools": tools})))
        }
        "tools/call" => {
            let name = match params.get("name").and_then(|v| v.as_str()) {
                Some(n) => n,
                None => return Some(rpc_err(id, -32602, "缺少工具名 name")),
            };
            let args = match params.get("arguments") {
                None | Some(Value::Null) => json!({}),
                Some(v) => v.clone(),
            };
            if name.starts_with("vmferry_gui_") {
                let res = handle_gui_tool(shared, name, &args);
                return Some(rpc_ok(id, res));
            }
            let mut guard = match shared.session.lock() {
                Ok(g) => g,
                Err(_) => return Some(rpc_err(id, -32603, "会话锁异常")),
            };
            let Some(sess) = guard.as_mut() else {
                return Some(rpc_ok(
                    id,
                    gui_tool_err(
                        "config_not_loaded",
                        "桌面端尚未加载 host.toml，请先在界面中选择或生成宿主机配置文件",
                    ),
                ));
            };
            let resp = handle_message(sess, line);
            // 核心工具修改配置或拉取文件后通知 UI 刷新
            if matches!(
                name,
                "vmferry_config_update" | "vmferry_download_pull" | "vmferry_remote_delete"
            ) {
                shared.send_cmd(GuiCommand::ReloadSession);
            }
            resp
        }
        "resources/list" | "resources/read" | "resources/templates/list" => {
            let mut guard = match shared.session.lock() {
                Ok(g) => g,
                Err(_) => return Some(rpc_err(id, -32603, "会话锁异常")),
            };
            if let Some(sess) = guard.as_mut() {
                handle_message(sess, line)
            } else {
                Some(rpc_ok(id, json!({"resources": []})))
            }
        }
        _ => Some(rpc_err(id, -32601, "不支持的 JSON-RPC 方法")),
    }
}

fn handle_gui_tool(shared: &Arc<SharedGuiState>, name: &str, args: &Value) -> Value {
    match name {
        "vmferry_gui_status" => {
            let settings = shared
                .settings
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default();
            let active_tab = shared
                .active_tab
                .lock()
                .map(|g| g.id())
                .unwrap_or("overview");
            let session_loaded = shared
                .session
                .lock()
                .map(|g| g.is_some())
                .unwrap_or(false);
            let mcp_port = shared.mcp_port.lock().ok().and_then(|g| *g);
            gui_tool_ok(json!({
                "ok": true,
                "app_name": APP_NAME_ZH,
                "version": VERSION,
                "window_visible": shared.is_visible(),
                "active_tab": active_tab,
                "tray_registered": shared.is_tray_registered(),
                "autostart_enabled": startup::is_enabled(),
                "session_loaded": session_loaded,
                "host_config_path": settings.host_config_path,
                "theme": settings.theme,
                "accent": settings.accent,
                "density": settings.density,
                "close_to_tray": settings.close_to_tray,
                "start_minimized": settings.start_minimized,
                "auto_refresh_secs": settings.auto_refresh_secs,
                "mcp_port": mcp_port
            }))
        }
        "vmferry_gui_window" => {
            let Some(action) = args.get("action").and_then(|v| v.as_str()) else {
                return gui_tool_err("invalid_argument", "缺少 action 参数");
            };
            match action {
                "show" => {
                    shared.window_visible.store(true, Ordering::SeqCst);
                    shared.send_cmd(GuiCommand::ShowWindow);
                    gui_tool_ok(json!({"ok": true, "action": "show", "window_visible": true}))
                }
                "hide" => {
                    shared.window_visible.store(false, Ordering::SeqCst);
                    shared.send_cmd(GuiCommand::HideWindow);
                    gui_tool_ok(json!({"ok": true, "action": "hide", "window_visible": false}))
                }
                "focus" => {
                    shared.window_visible.store(true, Ordering::SeqCst);
                    shared.send_cmd(GuiCommand::FocusWindow);
                    gui_tool_ok(json!({"ok": true, "action": "focus", "window_visible": true}))
                }
                "switch_tab" => {
                    let Some(tab_id) = args.get("tab").and_then(|v| v.as_str()) else {
                        return gui_tool_err("invalid_argument", "switch_tab 需要提供 tab 参数");
                    };
                    let Some(tab) = GuiTab::from_id(tab_id) else {
                        return gui_tool_err("invalid_argument", "未知的 tab 标识");
                    };
                    if let Ok(mut g) = shared.active_tab.lock() {
                        *g = tab;
                    }
                    shared.send_cmd(GuiCommand::SwitchTab(tab));
                    gui_tool_ok(json!({"ok": true, "action": "switch_tab", "active_tab": tab.id()}))
                }
                _ => gui_tool_err("invalid_argument", "不支持的窗口动作"),
            }
        }
        "vmferry_gui_settings" => {
            let mut next = match shared.settings.lock() {
                Ok(g) => g.clone(),
                Err(_) => return gui_tool_err("internal_error", "无法读取界面设置"),
            };
            let mut changed = false;
            if let Some(theme) = args.get("theme").and_then(|v| v.as_str()) {
                next.theme = theme.to_string();
                changed = true;
            }
            if let Some(accent) = args.get("accent").and_then(|v| v.as_str()) {
                next.accent = accent.to_string();
                changed = true;
            }
            if let Some(density) = args.get("density").and_then(|v| v.as_str()) {
                next.density = density.to_string();
                changed = true;
            }
            if let Some(v) = args.get("close_to_tray").and_then(|v| v.as_bool()) {
                next.close_to_tray = v;
                changed = true;
            }
            if let Some(v) = args.get("start_minimized").and_then(|v| v.as_bool()) {
                next.start_minimized = v;
                changed = true;
            }
            if let Some(v) = args.get("auto_refresh_secs").and_then(|v| v.as_u64()) {
                next.auto_refresh_secs = v.min(300) as u32;
                changed = true;
            }
            if let Some(auto) = args.get("autostart").and_then(|v| v.as_bool()) {
                if let Err(e) = startup::set_enabled(auto, next.start_minimized) {
                    return gui_tool_err("startup_error", &e);
                }
                changed = true;
            }
            if changed {
                if let Err(e) = save_settings_atomic(&shared.settings_path, &next) {
                    return gui_tool_err("settings_error", &e);
                }
                if let Ok(mut g) = shared.settings.lock() {
                    *g = next.clone();
                }
                shared.send_cmd(GuiCommand::ApplySettings(next.clone()));
            }
            gui_tool_ok(json!({
                "ok": true,
                "updated": changed,
                "theme": next.theme,
                "accent": next.accent,
                "density": next.density,
                "close_to_tray": next.close_to_tray,
                "start_minimized": next.start_minimized,
                "auto_refresh_secs": next.auto_refresh_secs,
                "autostart_enabled": startup::is_enabled(),
                "mcp_port": next.mcp_port
            }))
        }
        "vmferry_gui_exit" => {
            shared.exit_requested.store(true, Ordering::SeqCst);
            shared.send_cmd(GuiCommand::RequestExit);
            gui_tool_ok(json!({"ok": true, "exiting": true}))
        }
        _ => gui_tool_err("unknown_tool", "未知的桌面控制工具"),
    }
}
