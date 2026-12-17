# VmFerry 0.1.0 验收记录

验收日期：2026-12-17（Asia/Shanghai）

## 1. 环境

| 项目 | 值 |
| --- | --- |
| 操作系统 | Windows 11 家庭版 中文版，`Microsoft Windows NT 10.0.26300.0`（x64） |
| Rust | `rustc 1.95.0 (59807616e 2026-04-14)` / `cargo 1.95.0` |
| 目标 | `x86_64-pc-windows-msvc`，`.cargo/config.toml` 启用 `+crt-static` |
| 链接器/库 | MSVC 14.44.35207 `link.exe`；Windows SDK 导入库（`kernel32.lib`、`ucrt.lib` 等） |
| 本地 OCR | `D:\codex\01-桌面工具\OCR\dist\OCR\OCR.exe`（真实调用） |
| 测试隔离根 | `D:\codex\_tasks\VmFerry\20261217-endtoend\temp` |

## 2. 测试结果

命令：

```powershell
$env:VMFERRY_TEST_ROOT = 'D:\codex\_tasks\VmFerry\20261217-endtoend\temp'
cargo test --locked -- --test-threads=1
```

结果：**50 个测试全部通过，0 失败，0 忽略**；`cargo build --locked --release --target x86_64-pc-windows-msvc` 零错误完成。

| 测试目标 | 通过数 | 重点 |
| --- | ---: | --- |
| 库单元测试（`src/lib.rs`） | 27 | 文件名清洗/保留名/双向控制符/长度、URL 规则、配置校验与脱敏、`setup` 端口联动与普通路径、OCR 模板校验、Noise XX 双向认证与错误公钥、帧上限、短 ID、MCP 工具定义 |
| `tests/security_regression.rs` | 17 | 恶意虚拟机路径穿越/ADS/保留名落盘、禁止覆盖、哈希篡改、超大声明、超大分片、截断流、超大截图、错误控制 JSON、错误公钥、被篡改台账、MOTW、`.xltd` 阻断预分配误判、虚拟机端伪造 ID/任意路径拒绝、目录事件监听、进程 I/O 采样、宿主机无监听代码断言 |
| `tests/mcp_e2e.rs` | 2 | 真实 `vmferry-host.exe mcp` 子进程 + 真实 guest 服务：初始化、工具发现、资源读取、错误反馈、提交下载、完工监控、拉取落盘、MOTW、收件箱、确认删除、OCR 设置持久化与重启、stdin EOF 退出、缺失 OCR 程序时拒绝启用 |
| `tests/ocr_and_config.rs` | 3 | 本地 OCR 参数模板/输出清洗/临时文件清理、失败与禁用反馈、宿主配置原子写入与脱敏 |
| `tests/window_capture.rs` | 1 | 真实可见 WinForms 窗口：`PrintWindow` 抓取非纯色 PNG、MCP image 内容块、MCP OCR 调度、伪造窗口 ID 拒绝；同时用真实本地 OCR 识别截图并断言文本与临时文件清理 |

安全回归中与攻击直接相关的断言（均通过）：

- 恶意文件名 `..\..\..\outside\evil<U+202E>.mp4:Zone.Identifier` 只落在收件箱内，实际名称为 ASCII 化后的安全片段；收件箱外无文件；`Zone.Identifier` 回读包含 `[ZoneTransfer]` 与 `ZoneId=3`。
- 收件箱已有 `report.txt` 时，两次拉取分别得到 `report (1).txt`、`report (2).txt`，原文件内容保持 `ORIGINAL`。
- 内容被替换但声明摘要未变时返回 `integrity_failed`，收件箱无残留临时文件。
- 声明大小 4096 字节而宿主上限 1024 字节时，在创建临时文件前返回 `file_too_large`；8 字节声明却发送 60,000 字节分片时返回 `protocol_error` 且不落盘。
- 声明 100 字节只发送 10 字节后断开，返回传输/协议错误且临时文件被清理。
- 错误 guest 静态公钥时返回 `peer_auth_failed`，guest 侧未收到任何应用帧。
- 伪造 `file_id`（路径、`..\outside-secret.txt`、不存在的 `f-abcdefgh`）拉取/删除均被 guest 拒绝（`bad_request` / `not_found`），下载目录外文件保持不变。
- 预分配完整大小的 128 KiB 文件带 `预分配电影.mp4.xltd` 标记，等待超过静默期后仍为 `active_marker` 且拒绝拉取；移除标记后先回到非完工，经过完整 `settle_secs` 才完工并可拉取。
- 静态检查：`src/host/` 全部执行模块与 `src/bin/vmferry-host.rs` 不包含 `TcpListener`、`.listen(`、`fn bind`、`UdpSocket`、`UnixListener`；仅使用 `TcpStream::connect_timeout` 与 stdio。

## 3. Release 产物与静态链接

构建命令：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File D:\codex\VmFerry\scripts\build.ps1 `
  -TestRoot D:\codex\_tasks\VmFerry\20261217-endtoend\temp
```

产物（`dist/`）：

| 文件 | 大小（字节） | SHA-256 |
| --- | ---: | --- |
| `vmferry-host.exe` | 1,354,240 | `b0e7ad64f8851bf8a9772f87497442b8914f03712d7825fc900de7a5f1c524c1` |
| `vmferry-guest.exe` | 1,059,840 | `4d77e7a1c3ba518cfba57d5c8c815f64d5266529eb4a8d63861dd5965b65d67a` |

`dumpbin /dependents` 结果（仅 Windows 系统 DLL / API Set，无 `VCRUNTIME140.dll`、`MSVCP140.dll` 等 VC++ 运行库）：

- `vmferry-host.exe`：`api-ms-win-core-synch-l1-2-0.dll`、`bcryptprimitives.dll`、`kernel32.dll`、`bcrypt.dll`、`advapi32.dll`、`ntdll.dll`、`ws2_32.dll`。
- `vmferry-guest.exe`：上述 DLL 之外另含 `user32.dll`、`gdi32.dll`（窗口枚举/截图）。

完整交付文件哈希见 `dist/SHA256SUMS.txt`。

## 4. Release 版本端到端实测

使用 `dist/vmferry-host.exe` 与 `dist/vmferry-guest.exe`，在隔离 QA 目录运行（非管理员会话）：

1. `vmferry-host.exe setup` 生成 `host.toml`/`guest.toml`、两套 X25519 密钥、`Inbox`、`State`；guest 配置默认 `listen_addr` 跟随 `--guest-addr` 端口。缺失 OCR 时 `setup` 保留空程序路径。
2. 修改 QA 专用 guest 配置（回环地址、`process_names=["powershell.exe"]`、`settle_secs=2`）后，`vmferry-guest.exe --check` 通过；真实 `vmferry-guest.exe` 启动并监听 `127.0.0.1:<临时端口>`。
3. 真实可见 WinForms 下载器测试窗口标题为“VmFerry Release QA 下载器窗口”，页面文字含“正在下载：示例影片.mp4 / 进度：42% / 速度：12.3 MB/s”。
4. `vmferry-host.exe --config <host.toml> mcp` 子进程启动；MCP `initialize` 协商 `2025-06-18`；`tools/list` 返回 10 个工具。
5. **无监听验证**：`Get-NetTCPConnection -OwningProcess <host-mcp-pid> -State Listen` 为 0 条；`netstat -ano` 中该 PID 的 `LISTENING` 行为 0 条。CLI `status` 报告 `listener_active=false`、`transport=stdio`。
6. `vmferry_config_update {ocr_enabled:true}` 成功；重启前后 `vmferry_config_get` 与磁盘 `host.toml` 均为 `enabled = true`。
7. `vmferry_windows_list` 发现窗口；`vmferry_window_capture {ocr:true}` 返回 676×399、42,445 字节 PNG 的 image 内容块，`ocr_text_is_untrusted=true`。真实本地 OCR 输出：

   ```text
   99VmFerry Release QA 下载器窗口 X
   正在下载：示例影片.mp4
   进度：42%
   速度：12.3 MB/s
   ```

8. 新建 524,288 字节下载文件 `QA 演示 视频.mp4`；`vmferry_downloads_list` 在静默期后报告 `task.state=complete`，MCP 原始响应不含真实文件名；`download_id=d-...`。
9. `vmferry_download_pull` 返回 `inbox_id=i-...`、`motw_verified=true`、`integrity_verified=true`；实际落盘文件 SHA-256 与返回摘要一致，`Zone.Identifier` 备用数据流包含 `ZoneId=3`；MCP 响应不含文件名或收件箱路径。
10. `vmferry_inbox_list` 返回 1 条记录且 `inbox_id` 一致，不含文件名/路径；`vmferry_remote_delete {confirm:true}` 返回 `freed_bytes=524288`，虚拟机原文件已删除、收件箱副本保留。
11. 关闭 MCP 子进程 stdin 后进程退出码 0；`vmferry-host.exe status` 正常读取配置。
12. 低权限自启脚本带 `-WhatIf` 运行退出码 0，预览输出写入启动文件夹的 `.lnk` 目标，实际快捷方式未创建（`SHORTCUT_CREATED=False`）。
13. 当前会话为非管理员，`host-firewall.ps1 -WhatIf` 按设计拒绝执行（退出码 1，提示需要管理员）；未改动任何防火墙规则。
14. QA 脚本最终输出 `QA_RESULT=PASS`。

### 4.1 空闲资源观测（Release，空闲 3 秒窗口）

| 进程 | 工作集 | 私有字节 | 线程数 | 3 秒 CPU 时间增量 |
| --- | ---: | ---: | ---: | ---: |
| 宿主机 MCP `vmferry-host.exe mcp`（等待 stdin） | 7.6 MB | 1.5 MB | 5 | 0.0 ms |
| 虚拟机端 `vmferry-guest.exe`（阻塞在 accept 与目录监听） | 8.3 MB | 1.7 MB | 6 | 0.0 ms |

虚拟机端无后台轮询线程：目录变化由阻塞式 `ReadDirectoryChangesW` 驱动，进程 I/O 仅在收到宿主机请求时做一次两点采样。

## 5. 尚未执行的真实环境环节

以下项目涉及外部虚拟化环境、真实第三方下载客户端或会改动当前机器系统状态，本次未在本机执行：

- 在独立虚拟机（VMware/Hyper-V）中经虚拟网卡完成宿主机→虚拟机的实网传输；本次真实双 EXE/真实 MCP/真实窗口/真实 OCR 验收使用回环地址。协议与加密层不感知虚拟化平台。
- 对真实迅雷、百度网盘、夸克网盘客户端进程做写入采样与窗口抓取；本次用真实 PowerShell 进程/真实 WinForms 窗口与模拟下载器验证机制，客户端路径、进程名与协议需按用户虚拟机实际安装情况填写 `guest.toml`。
- 以管理员身份实际创建 Windows 防火墙规则（会改动宿主机防火墙）；已通过 PowerShell AST 语法解析（0 错误）与非管理员拒绝行为验证，规则组逻辑未在本机下发。
- 在当前用户的启动文件夹实际写入 `.lnk` 并重新登录验证自启动（会改动当前用户系统状态）；已通过 `-WhatIf`、低权限校验、guest `--check` 与脚本 AST 解析验证，未实际创建快捷方式或写入注册表。
