# VmFerry `0.1.0-p5` 改进与交付验收记录

- **版本号**：`0.1.0-p5`
- **隔离分支**：`feat/ai-usability-and-gui`（未改动 `main` 分支，未覆盖正在使用的 `dist/` 产物）
- **Release 产物位置**：
  - `target/release/vmferry-host.exe`（2.03 MB，纯 stdio MCP，无监听端口）
  - `target/release/vmferry-guest.exe`（1.42 MB）
  - `target/release/vmferry-gui.exe`（6.24 MB，中文产品名「虚拟机摆渡车」，Rust + egui/eframe + OpenGL glow）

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

## 2. 桌面图形界面「虚拟机摆渡车」（`vmferry-gui.exe`）

- **统一中文名称与嵌入图标**：窗口标题、托盘提示、关于页与开机自启快捷方式统一为 `虚拟机摆渡车`，`build.rs` 内嵌多分辨率 `assets/vmferry.ico`（16/32/48/256px）。
- **五大人类可用功能页**：
  1. **概览与连接**：选择/加载 `host.toml`、新建密钥与配置向导、一键测试虚拟机连接与延迟、实例配置摘要。
  2. **下载监控**：提交下载链接、状态筛选（全部/进行中/已完工/未拉取）、定时自动刷新、一键后台流式拉取（校验 + MOTW）、带二次确认弹窗的删除虚拟机原文件。
  3. **宿主机收件箱**：展示清洗后的可读文件名、大小、分类、MOTW 校验徽章、搜索过滤、一键在资源管理器定位文件与复制路径。
  4. **虚拟机预览**：选择桌面或任意窗口抓取实时画面（支持直接点击预览图向虚拟机发点击）、一键本地 OCR 识别与复制、快捷输入文本 / PowerShell / 虚拟机剪贴板 / UIA 控件树。
  5. **设置与关于**：浅色/深色主题切换、关闭到托盘、Windows 启动文件夹自启快捷方式（`%APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup\虚拟机摆渡车.lnk`，不写注册表）、`host.toml` 全项编辑保存与本机 MCP 接入配置一键复制。
- **本机 Streamable HTTP MCP 接入说明**：
  - 仅绑定 `127.0.0.1`（默认端口 `47821`，支持 `--mcp-port` 与 `--no-mcp`），端点 `POST http://127.0.0.1:47821/mcp`、`GET http://127.0.0.1:47821/health`。
  - 暴露 4 个桌面控制工具（`vmferry_gui_status`、`vmferry_gui_window`、`vmferry_gui_settings`、`vmferry_gui_exit`）及全部已加载会话的 VmFerry 核心工具，修改设置/拉取文件与 UI 实时同步。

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
| Release `vmferry-gui.exe` 实机生命周期 QA | **通过** | 隔离配置启动，HTTP MCP 实测 `initialize`、`tools/list`（25 工具）、`vmferry_downloads_wait`、`vmferry_download_pull`（MOTW+SHA-256）、`switch_tab`、`theme` 持久化、`hide`（窗口不可见）、`show`（窗口恢复可见）及 `vmferry_gui_exit`（进程干净退出） |
| 交互式桌面视觉截图 & `tests/vm_control.rs` | **待解锁桌面复核** | 执行期间宿主机处于锁屏状态，GDI `CopyFromScreen`/`SetForegroundWindow` 与 `Shell_NotifyIconW` 受 Windows 安全桌面限制；解锁桌面后直接运行 `target/release/vmferry-gui.exe` 即可直观验收界面与托盘图标 |
