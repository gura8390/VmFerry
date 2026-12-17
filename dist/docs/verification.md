# VmFerry 0.1.0-p1 验收记录

验收日期：2026-12-17（Asia/Shanghai）

本版本 `0.1.0-p1` 在 `0.1.0` 的下载监控/摆渡能力之上新增一期**虚拟机直接操控**：无应用/输入白名单的全窗口与主桌面观察、鼠标键盘/拖拽/滚轮/Unicode 文本/快捷键输入、窗口前台切换、按绝对路径启动任意程序；MCP 共 15 个工具；不做文件上传；虚拟机内动作不设二次确认，宿主风险动作保留确认与保护。协议版本为 `v2`（帧布局不变）。

## 1. 环境

| 项目 | 值 |
| --- | --- |
| 操作系统 | Windows 11 家庭版 中文版，`Microsoft Windows NT 10.0.26300.0`（x64） |
| Rust | `rustc 1.95.0 (59807616e 2026-04-14)` / `cargo 1.95.0` |
| 目标 | `x86_64-pc-windows-msvc`，`.cargo/config.toml` 启用 `+crt-static` |
| 链接器/库 | MSVC 14.44.35207 `link.exe`；Windows SDK 导入库（`kernel32.lib`、`ucrt.lib` 等） |
| 本地 OCR | `D:\codex\01-桌面工具\OCR\dist\OCR\OCR.exe`（Release QA 真实调用） |
| 测试隔离根 | `D:\codex\_tasks\VmFerry\20261217-vm-control\temp` |
| Release QA 目录 | `D:\codex\_tasks\VmFerry\20261217-vm-control\qa\run-134247`（运行结束后按任务临时材料清理） |
| 当前桌面 | 2560×1600 物理像素（控制测试使用 DPI 感知的 641×397 WinForms 无边框窗口） |

## 2. 测试结果

命令（`scripts\build.ps1` 内部同样执行全部测试）：

```powershell
$env:VMFERRY_TEST_ROOT = 'D:\codex\_tasks\VmFerry\20261217-vm-control\temp'
cargo test --locked -- --test-threads=1
```

结果：**59 个测试全部通过，0 失败，0 忽略**；`scripts\build.ps1` 的 Release 构建零错误、零警告完成。

| 测试目标 | 通过数 | 重点 |
| --- | ---: | --- |
| 库单元测试（`src/lib.rs`） | 31 | 原有 27 项，加 4 项：控制动作 schema/未知字段拒绝/步数/文本/拖拽/等待上限/越界参数、`launch` 参数校验、按键名解析、MCP 15 个工具声明（含控制工具 Schema 与注解）与 `vmferry_vm_*` 严格参数 |
| `tests/security_regression.rs` | 20 | 原有 17 项，加 3 项：恶意 guest 控制能力/重复窗口 ID/伪造观察元数据/不一致动作结果/无效 PID 全部返回 `protocol_error`；非法控制 ID、动作、文本与启动参数在连接前返回 `invalid_argument`；原有路径穿越、ADS、MOTW、禁止覆盖、哈希篡改、错误公钥、宿主机无监听代码断言等继续通过 |
| `tests/mcp_e2e.rs` | 2 | 真实 `vmferry-host.exe mcp` 子进程 + 真实 guest 服务：15 工具发现、控制默认关闭及 `vmferry_vm_info` 策略字段、原下载提交/完工/拉取/MOTW/收件箱/确认删除全流程、OCR 设置持久化与重启、stdin EOF 退出 |
| `tests/ocr_and_config.rs` | 3 | 本地 OCR 参数模板/输出清洗/失败清理、宿主配置原子写入与脱敏（含 `control` 字段默认值） |
| `tests/vm_control.rs` | 2 | 真实桌面控制端到端（见下）与虚拟机端单独关闭 `[control]` 时的 `control_disabled` 反馈 |
| `tests/window_capture.rs` | 1 | 原有真实 WinForms 下载器窗口 `PrintWindow`、MCP 图片块、真实本地 OCR、伪造 ID 拒绝继续通过 |

`tests/vm_control.rs` 的 `vm_control_full_desktop_flow_without_allowlist` 在真实交互式 Windows 桌面上启动 WinForms 夹具与第二个遮挡窗口，并保持 `process_names`/`downloaders` 为空（证明控制不依赖下载器/应用白名单）：

- 枚举所有可见顶层窗口，定位 641×397 夹具（`cw-` 不透明 ID）；观察窗口返回 PNG、`v-` 帧 ID、原点与尺寸，MCP 响应不含窗口标题/脚本路径。
- `move` 后用下一次观察读回光标精确坐标 `(550, 370)`。
- `click` 文本框 + `type` 输入 `你好 VmFerry 42` + `click` 按钮；真实 WinForms 事件写入状态文件 `COUNT=1`、`TEXT=你好 VmFerry 42`。
- `click` 文本框 + `hotkey [ctrl, a]` 全选 + `type` 输入 `第二行 ASCII 42` + `key enter`（AcceptButton）提交；状态 `COUNT=2`、文本一致。
- `click button=right` 空白区触发右键事件；`drag` 600 ms 后橙色面板被拖动并收到 80 个以上鼠标移动事件；在 ListBox 聚焦后 `scroll delta=-3`，夹具收到 `-360` 原始滚轮增量。
- 第二个 TopMost 窗口通过 `focus` 动作成为前台并由 `LockSetForegroundWindow(1)` 锁定；对第一个窗口的后续动作仍成功自动切回前台、完成输入并确认状态 `COUNT=3`。
- 主显示器桌面观察（2560×1600）与桌面帧 `move` 到 `(20, 20)` 后观察读回光标坐标；桌面观察 `ocr=true` 走宿主机本地 OCR 路由并返回标记不可信的文本。
- `vmferry_vm_launch` 启动 `cmd.exe /c exit 0` 返回 PID，MCP 响应不含程序路径；非法相对路径/工作目录被宿主机拒绝；非法/过期 `window_id`、`frame_id`、空 `steps`、25 步、4097 字节文本、`count=4`、额外参数全部拒绝。
- 批次中途越界在 `step_failed` 中报告“第 2 步”和“此前 1 步已生效”，旧帧下一次使用返回 `unknown_id`；无效按键名同样返回 `step_failed`。
- `vmferry_vm_info` 报告 `host_enabled=true`、`guest_enabled=true`、策略字段（`input_allowlist=false`、`file_upload=false`、`vm_side_confirmation=false`、`host_side_confirmation=true`）；`vmferry_host_status` 计数增加。

## 3. Release 产物与静态链接

最终构建命令：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File D:\codex\VmFerry\scripts\build.ps1 `
  -TestRoot D:\codex\_tasks\VmFerry\20261217-vm-control\temp
```

产物（`dist/`，同时生成 `dist/SHA256SUMS.txt`）：

| 文件 | 大小（字节） | SHA-256 |
| --- | ---: | --- |
| `vmferry-host.exe` | 1,607,168 | `ec2ddd199a9676dd708fb0c36e5e881fc6ae6020503a44159aeeb66746005da5` |
| `vmferry-guest.exe` | 1,160,192 | `6bd179db0cd67243e2058c59b757b25da3393faa58a513ad7942f9951e8d9b1a` |

`dumpbin /dependents` 结果（仅 Windows 系统 DLL / API Set，无 `VCRUNTIME140.dll`、`MSVCP140.dll` 等 VC++ 运行库）：

- `vmferry-host.exe`：`api-ms-win-core-synch-l1-2-0.dll`、`bcryptprimitives.dll`、`kernel32.dll`、`bcrypt.dll`、`advapi32.dll`、`ntdll.dll`、`ws2_32.dll`。
- `vmferry-guest.exe`：上述 API Set 与 `user32.dll`、`gdi32.dll`（窗口枚举、抓图、`SendInput` 与桌面控制），同样无 VC++ 运行库。

完整交付文件（EXE、README、docs、scripts）哈希见 `dist/SHA256SUMS.txt`。

## 4. Release 版本端到端实测

使用 `dist/vmferry-host.exe` 与 `dist/vmferry-guest.exe`（非管理员会话），在隔离 QA 目录运行；QA 专用配置把 `guest.toml` 的 `listen_addr` 改为回环地址以避免首次监听 `0.0.0.0` 时触发 Windows 防火墙系统提示（该提示是本次 QA 中实际观察到的系统行为，已在 README 6.2 说明；系统安全提示不属于桌面控制范围）。

1. `vmferry-host.exe setup --out-dir <QA 目录> --guest-addr 127.0.0.1:54900` 生成 `host.toml`/`guest.toml`、两套 X25519 密钥、`Inbox`、`State`；生成的两份配置均含 `[control] enabled = false`。
2. 在 QA 配置中把两侧 `[control] enabled` 与宿主机 `[ocr] enabled` 改为 `true`，guest `listen_addr` 改为 `127.0.0.1:54900`；真实 `vmferry-guest.exe` 启动并监听回环端口。
3. 真实可见 WinForms 测试窗口（DPI 感知、641×397、无边框）标题为 `VmFerry Release QA Fixture`，包含文本框、按钮“提交并记录”和标签；测试状态写入独立文件。
4. Release CLI：
   - `control info --json`：`host_enabled=true`、`guest_enabled=true`、`control_enabled=true`、主屏 `2560x1600`、上限 `max_steps=24 / max_seconds=30 / max_text_bytes=4096`。
   - `control windows --json`：枚举到 10 个可见顶层窗口（含宿主环境其他应用），按不透明 `w-` ID 定位夹具，标签为“窗口 #1”，不返回标题/进程名。
   - `control observe --window-id <w-...> --ocr --out observe-window.png --json`：得到 `v-` 帧 ID、641×397 PNG（19,045 字节）；真实本地 OCR 输出 `提交并记录 | 等待输入`，`ocr_text_is_untrusted=true`。
   - `control act <v-...> steps-cli.json --json`（点击文本框 → 输入 `Release QA 你好 2026` → 点击按钮）：`completed=true`、`applied_steps=3/3`；夹具状态 `COUNT=1`、`TEXT=Release QA 你好 2026`。
   - `control observe --out observe-desktop.png --json`：主桌面帧，`origin=(0,0)`，尺寸 `2560x1600`。
   - `control launch C:\Windows\System32\cmd.exe --arg /c --arg exit --arg 0 --json`：`launched=true`、返回 PID。
5. Release MCP 子进程（`--config <host.toml> mcp`，stdio）：
   - `initialize` 协商版本 `2025-06-18`，`serverInfo.version=0.1.0-p1`；`tools/list` 返回 **15** 个工具，`vmferry_vm_act` 注解 `destructiveHint=false`。
   - `vmferry_vm_info` 确认 `control_enabled=true`；`vmferry_vm_windows_list` 返回夹具 `cw-...`；`vmferry_vm_observe` 返回 `v-...` 与 `image/png` 内容块（约 51.8 KB base64 数据）。
   - `vmferry_vm_act`（点击文本框 → Ctrl+A → 输入 `MCP Release 完成` → Enter）：`completed=true`、`applied_steps=4/4`；夹具状态 `COUNT=2`、`TEXT=MCP Release 完成`。
   - `vmferry_vm_launch` 启动 `cmd.exe /c exit 0` 成功返回 PID；关闭 stdin 后 MCP 退出码 0。
   - **无监听验证**：`netstat -ano -p TCP` 中该 MCP 进程 PID 的 `LISTENING` 行数为 **0**；宿主机端/CLI 代码路径仍只有 `TcpStream::connect_timeout`，静态回归测试继续通过。
6. 夹具状态文件最终记录 `INIT=1`、`COUNT=2`、`TEXT=MCP Release 完成`；QA 脚本完成并输出 `ok=true`。
7. 辅助脚本验证（未改动系统状态）：
   - `scripts\guest-autostart.ps1 -WhatIf -ConfigPath <QA guest.toml> -GuestExe dist\vmferry-guest.exe` 退出码 0；预览目标为当前用户启动文件夹 `VmFerry 虚拟机端.lnk`，实际 `shortcut_exists=False`。
   - 非管理员运行 `scripts\host-firewall.ps1 -WhatIf` 按设计拒绝（退出码 1，提示需要管理员）；未创建或修改任何防火墙规则。

### 4.1 空闲资源观测（Release，空闲 3 秒窗口）

| 进程 | 工作集 | 私有字节 | 线程数 | 3 秒 CPU 时间增量 |
| --- | ---: | ---: | ---: | ---: |
| 宿主机 MCP `vmferry-host.exe mcp`（等待 stdin） | 6,090,752 字节（约 5.8 MiB） | 1,073,152 字节（约 1.0 MiB） | 4 | 0 ms |
| 虚拟机端 `vmferry-guest.exe`（阻塞在 accept 与目录监听，控制启用但空闲） | 7,585,792 字节（约 7.2 MiB） | 1,486,848 字节（约 1.4 MiB） | 6 | 0 ms |

虚拟机端无后台轮询线程：目录变化由阻塞式 `ReadDirectoryChangesW` 驱动，进程 I/O 仅在收到宿主机请求时做一次两点采样；桌面控制引擎只有互斥锁、内存登记表与按需执行的请求，没有后台截图/定时采样线程。

## 5. 尚未执行的真实环境环节

以下项目涉及外部虚拟化环境、真实第三方下载客户端或会改动当前机器系统状态，本次未在本机执行（工程与当前桌面回环实测已完成）：

- 在独立 VMware/Hyper-V 虚拟机中经虚拟网卡完成宿主机→虚拟机的实网传输与桌面控制；本次真实双 EXE/真实 MCP/真实窗口/真实 OCR/Release 控制验收使用回环地址。协议与加密层不感知虚拟化平台。
- 对真实迅雷、百度网盘、夸克网盘客户端进程做写入采样与窗口抓取；本次用真实 PowerShell 进程/真实 WinForms 窗口与模拟下载器验证机制，客户端路径、进程名与协议需按用户虚拟机实际安装情况填写 `guest.toml`。
- 以管理员身份实际创建 Windows 防火墙规则（会改动宿主机防火墙）；本轮非管理员拒绝行为已验证，规则组逻辑未在本机下发。
- 在当前用户的启动文件夹实际写入 `.lnk` 并重新登录验证自启动（会改动当前用户系统状态）；本轮仅做 `-WhatIf` 预览并核对未创建快捷方式。
- 在真实虚拟机内对第三方桌面应用（浏览器、Office 等）、多显示器拼接桌面、UAC 提权窗口、锁屏/安全桌面、无交互会话执行控制；本轮自动化与 Release QA 覆盖了真实 WinForms 窗口、窗口遮挡与前台锁定、桌面观察及 `cmd.exe` 启动。高完整性窗口受 UIPI 限制、锁屏返回 `desktop_unavailable` 等按代码设计处理。
- 文件上传按用户决定不在本版实现；宿主风险写操作（访问宿主文件、上传、剪贴板互通等）也未加入，只有策略说明与工具注解检查，没有可执行入口需要确认。
