# VmFerry `0.1.0-p5` 改进与交付验收记录

- **版本号**：`0.1.0-p5`
- **视觉规范**：澄明原生工具风（`D:\codex\_specs\egui-clear-ui.md`）
- **Release 产物位置**：
  - `dist/vmferry-host.exe`（纯 stdio MCP，无监听端口）
  - `dist/vmferry-guest.exe`（同步部署至 `D:\VmFerryDeploy\vmferry-guest.exe`）
  - `dist/vmferry-gui.exe`（中文产品名「虚拟机摆渡车」，Rust + egui/eframe + OpenGL glow，内嵌 `PerMonitorV2` 清单与多分辨率图标）

---

## 1. 已完成的核心修复与 AI 可读性优化

### 1.1 核心可靠性修复
- **`src/guest/shell.rs`**：修复 `push_quoted_arg` 反斜杠重复转义；stdout/stderr 改为 Head+Tail 保留（16 KiB 头 + 48 KiB 尾滚动窗口，最终文本严格守住 `<= 2000` 字符上限，保留命令末尾报错与摘要）。
- **`src/guest/monitor.rs`**：修复 `DownloaderWriting` / `DownloaderIoUnknown` 被 `quiet < settle_secs` 遮蔽的问题；同状态任务改为按最近活跃（`quiet_secs` 升序、`modified_nanos` 倒序）排序，防止旧文件占满截断配额。
- **`src/win/watcher.rs`**：修复 `ActivityLog::record` 超过 4096 键后无界增长与 O(N) 退化，超限时记录溢出并清空表。
- **`src/sanitize.rs` / `src/host/landing.rs`**：拦截 Windows 上标保留设备名（`COM¹²³`/`LPT¹²³`）；`candidate_name` 复用 `split_extension` 防止长非扩展名冲突重命名超长。
- **`src/win/input.rs` / `src/win/desktop.rs` / `src/crypto.rs` / `src/host/mcp.rs`**：
  - 修正 `MOUSEEVENTF_HWHEEL` 横向滚动方向并兼容常见按键别名（`+`/`-`/`/`/`.`/`cmd`/`spacebar` 等）；
  - `capture_hdc_to_png` 通过 `GetIconInfo` 扣除光标热点并释放 GDI 位图句柄；
  - `SecureStream` 复用加解密缓冲；
  - `act_wire_timeout_ms` 与 `wait_downloads_wire_timeout_ms` 动态放宽长批次/阻塞等待连接超时；
  - `handle_control` 对超 60 KiB 的 `UiaTree` 自动折半裁剪并标 `truncated=true`；
  - `serve_stdio` 改为按字节分界的 `read_bounded_line`，消除 1 MiB 跨 UTF-8 字符边界问题。

### 1.2 面向“纯文本 + 强制 OCR”AI Agent 的可读性与 Token 效率优化
- **强制 OCR 零图开销与可点击坐标框（`src/host/ocr.rs`, `src/config.rs`, `src/host/session.rs`）**：
  - `host.toml` 新增 `ocr.omit_image`、`ocr.auto_on_observe`、`ocr.output_format = "text" | "boxes"`（支持本地 `OCR.exe --json` 输出并解析每个文字框的中心点击坐标 `"立即下载" @(420,310)`）；
  - `vmferry_window_capture` / `vmferry_vm_observe` / `vmferry_vm_act(observe_after=true)` 支持 `include_image: false`、`ocr_boxes`、`region: {x,y,width,height}` 局部裁剪、`ocr_grep`、`ocr_max_chars` 及基于 `sha256` 的 `skip_image_if_unchanged` 去重（画面未变返回 `unchanged: true`，不重跑 `OCR.exe` 且不传 PNG）。
- **UIA 缩进紧凑文本树与过滤（`src/win/uia.rs`, `src/host/session.rs`, `src/host/mcp.rs`）**：
  - 改为 BFS 遍历并校验 `RangeValuePattern` `is_finite()`；
  - 支持 `interactive_only`、`visible_only`、`query`、`control_type` 过滤；
  - 返回 `window_origin`、`window_bounds` 与 `window_center`；`content[0].text` 输出缩进紧凑树 DSL（带 `<vm_untrusted>` 数据边界），JSON 省略默认值，单次节省 70%–80% Token。
- **消灭多轮空转与盲盒**：
  - 新增 `vmferry_downloads_wait`（1–60 秒等待目标完工/卡住或状态变化）；
  - `vmferry_downloads_list` 关联本地台账自动标出 `already_pulled` + `inbox_id`，顶层给出 `can_complete` + `blocking_reason`，支持 `state` 过滤（`active`/`complete`/`unpulled`）与稀疏输出；
  - `vmferry_vm_windows_list` 补齐 `x`、`y`、`pid`；
  - `vmferry_vm_act` 支持 `observe_after` + `settle_ms` + `ocr` 单回合操作核验；
  - `vmferry_vm_launch` 支持 `wait_window_ms` 自动等待窗口出现并直接返回 `cw-...` ID。
- **静态 Schema 裁剪与结构化错误恢复**：
  - `tools/list` 按 `control.enabled` 动态裁剪（`false` 时仅暴露 12 个工具，省约 50% Schema Token；`true` 时暴露全部 21 个工具）；
  - `AppError::to_json()` 自动附带 `retryable`、`suggested_next_tool` 与 `details`；
  - 可选参数统一容忍 `null`，`content[0].text` 改为紧凑 JSON。

---

## 2. 桌面图形界面「虚拟机摆渡车」（`vmferry-gui.exe` · 澄明原生工具风）

- **视觉规范落地（`egui-clear-ui.md`）**：
  - 语义化色板驱动浅色 / 深色 / 跟随 Windows 系统三态切换（联动 DWM 深色标题栏 `DwmSetWindowAttribute`），内置 4 组品牌强调色（澄明蓝 / 青瓷绿 / 暮山紫 / 琥珀金）与双密度（标准 / 紧凑），全局零阴影 + 1px 细边框分层。
  - `1:9` 可拖动左侧导航分栏（`< 148pt` 自动收缩为居中简称并保留悬停提示，含 3px 品牌强调色平滑跟滑指示条）；右上角固定「设置」「关于」居中模态弹窗（0.88 → 1.0 缓出缩放 + 淡入 160ms，尊重系统「减少动画」）；窗口本体唯一关闭键 + 无底部低信息状态栏。
  - 全部交互控件完整实现 Default / Hover / Pressed / Disabled / Keyboard Focused 五态闭环且禁拖选，所有非交互展示文本默认可选复制。
- **Windows 桌面工程健壮性修复**：
  - **隐藏窗口事件循环（`src/gui/event_loop.rs`）**：自定义 `WindowsEventLoop` 包装 `winit::event_loop::EventLoop`，解决窗口隐藏到托盘后 Win32 不派发 `WM_PAINT` 导致托盘「退出」与恢复无响应的问题，且静止时零轮询 CPU 占用。
  - **Windows 11 置顶原生托盘（`src/gui/tray.rs`）**：采用 `WS_EX_TOOLWINDOW | WS_EX_TOPMOST` + `NOTIFYICON_VERSION_4` + `SetWindowPos(HWND_TOPMOST)` + `TrackPopupMenuEx(TPM_RETURNCMD | TPM_NONOTIFY)` + `WM_NULL`（KB135788）与 `TaskbarCreated` 自动重建。
  - **单实例排他与防卡死（`src/gui/app.rs`）**：命名 Win32 `CreateMutexW("Local\\VmFerryGuiSingleInstance")` 杜绝多托盘图标，重复启动自动唤回已有窗口；UI 线程对 `session` 全程采用非阻塞 `try_lock()`，彻底消除后台网络请求导致的窗口卡死。
- **核心功能与本机 MCP**：
  - 覆盖「概览与连接」「下载监控」「收件箱」「虚拟机预览」四大主页面与「设置」「关于」「确认删除」「配置向导」四大居中模态弹窗。
  - 开机自启动严格通过 Windows 启动文件夹快捷方式（`%APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup\虚拟机摆渡车.lnk`）实现，不写注册表。
  - 本机 Streamable HTTP MCP 仅绑定 `127.0.0.1`（默认端口 `47821`，`POST /mcp`、`GET /health`），暴露 4 个桌面控制工具与全部已加载会话的 VmFerry 核心工具。

```json
{
  "mcpServers": {
    "vmferry-gui": {
      "url": "http://127.0.0.1:47821/mcp"
    }
  }
}
```

---

## 3. 验收与测试结果

| 测试项 | 结果 | 说明 |
| --- | --- | --- |
| `cargo check --all-targets` & `cargo build --release` | **通过（0 错误 0 警告）** | 生成 `vmferry-host.exe`、`vmferry-guest.exe`、`vmferry-gui.exe` |
| 单元测试 (`vmferry` lib) | **39/39 通过** | 含 OCR JSON 坐标框解析、关键词过滤、启动文件夹 `.lnk` 幂等创建与移除、MCP 动态裁剪 |
| `tests/mcp_e2e.rs` | **2/2 通过** | 真实 stdio MCP 完整下载、拉取、MOTW、删除与设置持久化 |
| `tests/ocr_and_config.rs` | **3/3 通过** | 配置原子保存、密钥脱敏、OCR 清洗与临时文件清理 |
| `tests/security_regression.rs` | **23/23 通过** | 含 `host_execution_path_has_no_listening_socket_code` 单向阀静态断言 |
| `tests/window_capture.rs` | **1/1 通过** | 实调本机 `D:\codex\01-桌面工具\OCR\dist\OCR\OCR.exe` 成功识别窗口文字 |
| `tests/ai_usability_and_gui_mcp.rs` | **2/2 通过** | 验证 12/21 动态工具裁剪、`vmferry_downloads_wait`、`already_pulled`、错误恢复及 GUI HTTP MCP 全流程 |
| Release `vmferry-gui.exe` 真实桌面验收 | **通过** | 在真实交互桌面实测启动 `vmferry-gui.exe`：`tray_registered=true`、`GetProcessDpiAwareness=2`（PerMonitorV2）、浅色/深色主题（含 DWM 深色标题栏联动）截图核验零截断零重叠、隐藏到托盘后重复启动单实例排他（进程数严格为 1）、隐藏态退出（进程残留为 0） |
