# VmFerry 0.1.0-p3 验收记录

验收日期：2026-12-17（Asia/Shanghai）

本版本 `0.1.0-p3` 在 `0.1.0-p2` 的完整虚拟机控制能力（UI Automation 控件树与语义动作、PowerShell/Job Object 命令、虚拟机剪贴板、多显示器虚拟桌面、滑动 TTL 控制会话；MCP 共 **20** 个工具）之上，修复第三轮代码审查发现的三个问题：

1. Shell 超时与连接固定 30 秒超时冲突，导致长命令返回通信超时而不是 `ShellOutput`；
2. UIA 语义动作仅按子控件序号路径重新定位，控件树变化后可能误操作其它控件；
3. Shell 进程先启动再加入 Job Object，存在子进程逃逸窗口。

同时保留 `0.1.0-p2` 已完成的全部修复：扫描截断阻止完工/拉取/删除、未配置进程监控拒绝完工、监听缓冲区溢出按活动处理、PNG IHDR 实际宽高校验、移除本机硬编码路径、请求结构严格拒绝未知字段、accept 错误退避、死代码清理与 CI 工作流模板。不设应用/输入白名单，不做文件上传；虚拟机内动作无二次确认，宿主机风险动作保留确认与保护。协议版本仍为 `v2`（帧布局不变）。

## 1. 环境

| 项目 | 值 |
| --- | --- |
| 操作系统 | Windows 11 家庭版 中文版，`Microsoft Windows NT 10.0.26300.0`（x64） |
| Rust | `rustc 1.95.0 (59807616e 2026-04-14)` / `cargo 1.95.0` |
| 目标 | `x86_64-pc-windows-msvc`，`.cargo/config.toml` 启用 `+crt-static` |
| 链接器/库 | MSVC 14.44.35207 `link.exe`；Windows SDK 导入库（`kernel32.lib`、`ucrt.lib` 等；本机通过 `VMFERRY_WINDOWS_SDK_LIB_DIR` 指向实际 SDK `c` 目录） |
| 本地 OCR | 通过 `VMFERRY_OCR_PROGRAM` 指向本机实际 OCR；`tests/window_capture.rs` 使用真实程序 |
| 测试隔离根 | `D:\codex\_tasks\VmFerry\20261217-shell-uia-fixes\temp` |
| Release QA 目录 | `D:\codex\_tasks\VmFerry\20261217-shell-uia-fixes\qa\run-20261217-152642`（运行结束后按任务临时材料清理） |
| 当前桌面 | 2560×1600 物理像素单显示器（控制测试使用 DPI 感知的 641×397 WinForms 无边框窗口） |

## 2. 测试结果

命令（`scripts\build.ps1` 内部同样执行全部测试）：

```powershell
$env:VMFERRY_TEST_ROOT = 'D:\codex\_tasks\VmFerry\20261217-shell-uia-fixes\temp'
$env:VMFERRY_OCR_PROGRAM = '<本机真实 OCR.exe>'
cargo test --locked -- --test-threads=1
```

结果：**66 个测试全部通过，0 失败，0 忽略**；`scripts\build.ps1` 的 Release 构建零错误、零警告完成。

| 测试目标 | 通过数 | 重点 |
| --- | ---: | --- |
| 库单元测试（`src/lib.rs`） | 35 | 清洗、URL、配置、Noise 握手、帧上限、短 ID、九种控制动作与 UIA/Shell/剪贴板参数校验、MCP 20 个工具声明、按键名、watcher 溢出时间、**UIA 身份匹配（RuntimeId 优先、类型/名称/AutomationId 回退）**、**Windows 命令行参数引号/反斜杠转义**、`shell_wire_timeout_ms` 计算 |
| `tests/security_regression.rs` | 23 | 在 p2 的 22 项基础上新增 **`shell_request_extends_connection_timeout_beyond_default_io`**：假 guest 延迟 6.2 秒响应，宿主测试配置 `io_timeout_ms=5000`，请求 `timeout_ms=12000` 时成功拿到 `ShellOutput`（修复前会在 5 秒处通信超时）；既有 PNG IHDR、UIA/Shell/剪贴板伪造响应、未知字段拒绝、未配置进程监控与扫描截断拒绝完工等测试继续通过 |
| `tests/mcp_e2e.rs` | 2 | 真实 `vmferry-host.exe mcp` 子进程 + 真实 guest 服务：`tools/list` 20 个工具、控制默认关闭及 `vmferry_vm_info` 策略字段、下载提交/完工/拉取/MOTW/收件箱/确认删除全流程、OCR 设置持久化与重启、stdin EOF 退出 |
| `tests/ocr_and_config.rs` | 3 | 本地 OCR 参数模板/输出清洗/失败清理、宿主配置原子写入与脱敏 |
| `tests/vm_control.rs` | 2 | 真实桌面端到端完整流程与虚拟机端关闭控制时的 `control_disabled` 反馈（见下） |
| `tests/window_capture.rs` | 1 | 真实 WinForms 下载器窗口 `PrintWindow`、MCP 图片块、真实本地 OCR（经 `VMFERRY_OCR_PROGRAM` 提供）、伪造 ID 拒绝 |

`tests/vm_control.rs` 的 `vm_control_full_desktop_flow_without_allowlist` 在真实交互式 Windows 桌面上启动 WinForms 夹具与第二个遮挡窗口，`process_names`/`downloaders` 保持为空；测试约 45 秒（包含一个 31 秒真实 Shell 命令及两个 3–4 秒后台子进程验证窗口）。在 p2 已覆盖的窗口枚举/观察、鼠标/键盘/Unicode/快捷键、右键、拖拽、滚轮、前台锁定与恢复、桌面观察、程序启动、参数拒绝基础上，p3 新增/保留以下验证：

- **UIA 身份校验**：控件树找到文本框与“提交并记录”按钮，`set_value` 写入 `UIA 自动填值 88` 后 `invoke` 提交，状态为 `COUNT=4`、`TEXT=UIA 自动填值 88`；随后通过新加入夹具的“移除文本框”按钮改变控件树，移除文本框后直接用旧文本框节点执行 `set_value`，虚拟机端按身份校验拒绝并返回 `uia_node_not_found`，没有把值写到因路径重排而占据旧位置的原提交按钮上。
- **Shell 超过连接默认超时**：`Start-Sleep -Milliseconds 31000; Write-Output 'long shell ok'` 配合 `timeout_ms=36000` 返回 `exit_code=0`、`timed_out=false`、stdout 含 `long shell ok`、`duration_ms>=31000`；该测试宿主配置 `io_timeout_ms=5000`、虚拟机端旧连接超时 30 秒，修复前会分别在 5 秒（宿主测试配置）或 30 秒（默认配置）处断开。
- **Shell 进程树（挂起加入 Job）**：超时用例中 PowerShell 用 `Start-Process cmd.exe` 启动“3 秒后写标记文件”的后台 cmd，`timeout_ms=1200` 返回 `timed_out=true`，再等待 3.8 秒后逃逸标记文件不存在；正常结束用例中 PowerShell 启动同样写标记的后台 cmd 并立即退出，Shell 返回 `exit_code=0`，等待 2.6 秒后标记文件不存在（`KILL_ON_JOB_CLOSE` 关闭 Job 清理后台子进程）。
- **保留的 p2 验证**：多显示器信息/虚拟桌面一致性、观察帧与窗口 TTL 上限、`working_dir` 生效、Shell 中文输出/stderr/退出码、剪贴板 Unicode 写入读回/清空/恢复、非法参数拒绝、状态计数等；`control_shells` 断言更新为 6（三个原有短命令 + 长命令 + 两个 Job 子进程用例）。

### 2.1 第三轮审查意见的核查与修复

| 审查意见 | 核查结果 | 修复与验证 |
| --- | --- | --- |
| Shell 超时（默认 30s、最长 120s）与两端固定 30s 连接读写超时冲突 | **属实**。`guest/server.rs` 握手后固定 `IO_TIMEOUT=30s`；`host/client.rs` 连接后固定使用 `io_timeout_ms`（默认 30s）；`control_shell` 没有请求级超时。默认 30 秒命令加 PowerShell 启动/清理时间或更长的 `timeout_ms` 会导致宿主先报通信超时 | 新增 `protocol::shell_wire_timeout_ms(timeout_ms) = timeout_ms.unwrap_or(30000) + 10000`。宿主机 `control_request` 识别 Shell 请求后把连接读写超时设为 `max(io_timeout_ms, shell_wire_timeout_ms)`；虚拟机端解析请求后在 dispatch 前把本连接读写超时设为 `max(IO_TIMEOUT, shell_wire_timeout_ms)`。真实测试与 Release QA 均验证默认 30 秒两端超时下运行 31 秒的命令正常返回；假 guest 测试验证宿主 5 秒默认超时下 6.2 秒响应仍成功 |
| UIA 仅按“第几个子控件”路径重新定位，不核对名称/类型/AutomationId | **属实**。`find_element` 只按 path 遍历子节点，树结构插入/删除/重排后旧路径可指向另一控件，且原实现不会报错 | `RawUiaNode` 与 `UiaTarget` 增加 `UiaIdentity`：UIA RuntimeId（SAFEARRAY，双方均存在时优先精确比较）以及清洗后的控件类型、名称、AutomationId。`perform_action` 按路径取到元素后必须通过 `identity_matches`，不匹配返回 `uia_node_not_found`；宿主机随之移除该节点映射。库单元测试覆盖 RuntimeId 不一致但属性相同、无 RuntimeId 时属性比较；真实桌面测试与 Release QA 均用“移除文本框”使旧路径指向原提交按钮并验证被拒绝 |
| Shell 先启动再加入 Job，子进程可能不受约束 | **属实**。原实现 `Command::spawn()`（进程立即可运行）后才 `AssignProcessToJobObject`；在这段窗口内 PowerShell 或脚本快速启动的子进程可逃逸 Job | `guest/shell.rs` 改为直接调用 `CreateProcessW`：`CREATE_SUSPENDED` 创建进程，用 `STARTUPINFOEXW` + `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` 只继承 stdin(NUL)/stdout/stderr 三个句柄，先 `AssignProcessToJobObject`，成功后才 `ResumeThread`；失败则 `TerminateProcess`/`TerminateJobObject`。进程等待/退出码改为 `WaitForSingleObject`/`GetExitCodeProcess`。新增 Windows 参数转义单元测试与真实 Shell 超时/正常结束两种后台 cmd 标记文件测试（自动化与 Release QA 均确认无标记文件） |

### 2.2 p2 已落实的审查意见（保留）

| 审查意见 | 修复与验证 |
| --- | --- |
| 目录扫描截断/子目录不可读仍可能误判完工，拉取/删除不检查截断 | 所有目录/条目不可读与深度/条目超限均置 `scan_truncated`；新增 `TaskReason::ScanIncomplete`，不完整扫描撤销所有 `complete`，`pull`/`delete` 显式拒绝；`monitor_blocks_completion_without_process_config_or_complete_scan` 覆盖 |
| 完工判定只看瞬时采样、空 `process_names` 不提示、监听 64 KiB 溢出未记为活动 | 未配置进程名时禁止完工（`ProcessMonitoringUnconfigured`）；采样到写入或 I/O 不可读重置未完工任务静默计时；`ERROR_NOTIFY_ENUM_DIR` 与零字节成功返回记录全局溢出并重置全部未完工任务；I/O 采用总写入计数保守上界，无目录事件的长间隔写入残余假设写入 README |
| 宿主机不校验 PNG 实际宽高 | 新增 PNG `IHDR` 实际宽高解析，必须与 `BlobBegin` 声明完全一致，否则 `integrity_failed`；伪造尺寸回归测试覆盖 |
| `config.rs`/`build.ps1` 硬编码本机路径 | `setup --ocr-program` 或 `VMFERRY_OCR_PROGRAM`；`build.ps1` 改为环境变量/标准 Windows Kits 发现，支持 `VMFERRY_VSDEVCMD`；测试读取环境变量，无本机路径 |
| accept 失败无等待、死代码、未知字段未拒绝 | accept 错误 100 ms 退避；清理未使用函数/字段/allow 属性；`GuestRequest`/`ControlAction`/`GuestResponse` 加 `deny_unknown_fields`，unit 变体改为空 struct 变体以堵住未知字段绕过 |
| 虚拟机端拉文件完整读两遍 | 有意的零信任设计：第一遍完整计算 SHA-256 并通过 `FileBegin` 先声明，再第二遍发送分片；保留并在 README 说明 |
| `dist/` 提交编译 EXE、仓库无 CI | `dist/` 为既有交付载荷并配 `SHA256SUMS.txt`；新增工作流模板 `ci/github-actions.yml`（覆盖 63 项非桌面测试），因当前 OAuth 凭据缺少 `workflow` scope 无法提交到 `.github/workflows/ci.yml`，以模板路径保留 |

## 3. Release 产物与静态链接

最终构建命令：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File D:\codex\VmFerry\scripts\build.ps1 `
  -TestRoot D:\codex\_tasks\VmFerry\20261217-shell-uia-fixes\temp
```

产物（`dist/`，同时生成 `dist/SHA256SUMS.txt`）：

| 文件 | 大小（字节） | SHA-256 |
| --- | ---: | --- |
| `vmferry-host.exe` | 1,759,232 | `b2861ae0e73ad5e2fd8a674eb6664fa237b24a7255ed47d53f1f4ae93dd5ac91` |
| `vmferry-guest.exe` | 1,273,344 | `4880e02361b234fc5eb3893bffcfebb01a2611faeb7fa4544a38b4d148b1666a` |

`dumpbin /dependents` 结果（仅 Windows 系统 DLL / API Set，无 `VCRUNTIME140.dll`、`MSVCP140.dll` 等 VC++ 运行库）：

- `vmferry-host.exe`：`api-ms-win-core-synch-l1-2-0.dll`、`bcryptprimitives.dll`、`kernel32.dll`、`bcrypt.dll`、`advapi32.dll`、`ntdll.dll`、`ws2_32.dll`。
- `vmferry-guest.exe`：上述 API Set 与 `user32.dll`、`gdi32.dll`、`ole32.dll`、`oleaut32.dll`（UIA COM、剪贴板、窗口枚举、抓图、`SendInput` 与桌面控制；Job/管道/进程创建使用 kernel32），同样无 VC++ 运行库。

完整交付文件（EXE、README、docs、scripts）哈希见 `dist/SHA256SUMS.txt`。

## 4. Release 版本端到端实测

### 4.1 p3 回归 QA（当前产物，23 项检查全部通过）

脚本（`qa/qa-regression.ps1`，任务临时目录）使用最终 `dist/vmferry-host.exe` 与 `dist/vmferry-guest.exe`（非管理员会话）在隔离 QA 目录运行，`guest.listen_addr` 改为回环地址以避免首次监听 `0.0.0.0` 触发 Windows 防火墙提示；**脚本输出 `QA_PASS checks=23 run_dir=...\run-20261217-152642`**：

1. `setup` 生成配置，`host.toml` 保留默认 `io_timeout_ms = 30000`；真实 WinForms 夹具窗口（641×397 无边框，文本框/“提交并记录”/“移除文本框”）显示，真实 Release guest 监听回环端口。
2. Release MCP `initialize` 返回 `serverInfo.version=0.1.0-p3`；`tools/list` 返回 20 个工具；`vmferry_vm_info` 报告控制启用及 `shell`/`uia` 能力；`vmferry_vm_windows_list` 定位夹具 `cw-` 窗口；窗口观察返回 641×397 与 `v-` 帧。
3. UIA 身份校验：控件树含支持 `set_value` 的文本框与“移除文本框”按钮；`invoke` 移除按钮后控件树变化；用旧文本框节点 `set_value` 返回 **`uia_node_not_found`**。
4. Shell 通信超时：在宿主/虚拟机端默认 30 秒连接超时配置下，`Start-Sleep -Milliseconds 31000; Write-Output 'QA long shell ok'` 配合 `timeout_ms=36000` 返回 `exit_code=0`、`timed_out=false`、stdout 含 `QA long shell ok`、耗时 ≥31 秒；`timeout_ms=50` 仍返回 `invalid_argument`。
5. Shell Job 约束：超时用例（启动 3 秒后写标记文件的后台 cmd，`timeout_ms=1200`）后等待 3.8 秒标记文件不存在；正常结束用例（启动 2 秒后写标记的后台 cmd）后等待 2.6 秒标记文件不存在。
6. Shell 短命令退出码 3/stdout 正常；虚拟机剪贴板写入后读回 `QA clipboard 42`，再恢复 QA 前文本；`vmferry_host_status` 显示 `control_uia_trees>=1`、`control_uia_actions>=1`、`control_shells>=4`、`control_clipboard_gets>=2`、`control_clipboard_sets>=2`。
7. MCP 宿主进程 `Get-NetTCPConnection -State Listen` 返回 0 项；关闭 stdin 后进程退出码 0。
8. QA 运行目录：`D:\codex\_tasks\VmFerry\20261217-shell-uia-fixes\qa\run-20261217-152642`（含 `qa-summary.json`、各进程日志与夹具脚本；任务结束后按规范清理）。

### 4.2 p2 全量基线 QA（在提交 b461b5e 上，53 项检查全部通过）

在 p2 提交上曾执行完整 53 项 Release QA，覆盖：`setup --ocr-program`（含无效路径拒绝、未提供时留空且无硬编码路径）、CLI 与 MCP 的 `control info/windows/observe`、完整虚拟桌面观察与 PNG 保存、CLI/MCP UIA 树与语义动作、CLI/MCP Shell（中文输出/退出码/超时）、CLI/MCP 剪贴板读写清空恢复、CLI/MCP 程序启动、MCP 20 个工具与无 LISTENING 端口、stdin 关闭退出码 0。p3 的 66 项自动化测试仍全部包含这些功能路径并通过，p3 回归 QA 额外覆盖上述三个新修复。

辅助脚本验证（未改动系统状态）：

- `scripts\guest-autostart.ps1 -WhatIf -ConfigPath <QA guest.toml> -GuestExe dist\vmferry-guest.exe` 退出码 0；仅预览当前用户启动文件夹快捷方式，未实际创建。
- 非管理员运行 `scripts\host-firewall.ps1 -WhatIf` 退出码 1，按设计提示需要管理员；未修改防火墙规则。

## 5. 尚未执行的真实环境环节

以下项目涉及外部虚拟化环境、真实第三方客户端或会改动当前机器系统状态，本轮未执行（代码与当前单机回环/真实桌面实测已完成）：

- 在独立 VMware/Hyper-V 虚拟机中经虚拟网卡完成宿主机→虚拟机的实网传输与全部控制能力；本轮 Release QA 使用回环地址。协议与加密层不感知虚拟化平台。
- 对真实迅雷、百度网盘、夸克网盘客户端进程做写入采样与窗口抓取；本轮用真实 PowerShell 进程、真实 WinForms 窗口与模拟流程验证机制。
- 多显示器物理环境下的完整虚拟桌面抓取与坐标映射；本轮只有单显示器，已通过显示器枚举/虚拟桌面一致性与真实桌面 PNG 验证单屏路径。
- 以管理员身份实际创建 Windows 防火墙规则、在当前用户启动文件夹实际写入 `.lnk` 并重新登录验证自启动；本轮只验证拒绝/`-WhatIf` 行为。
- 在真实虚拟机内对第三方桌面应用（浏览器、Office 等）、UAC 高完整性窗口、锁屏/安全桌面、无交互会话执行坐标/UIA/Shell/剪贴板操作；UIA 对自绘或无控件界面的覆盖限制见 README。
- 文件上传按用户决定不在本版实现；宿主风险写操作（访问宿主文件、上传、宿主剪贴板互通等）没有可执行入口。
- GitHub Actions CI 工作流模板已加入 `ci/github-actions.yml`，但尚未激活到 `.github/workflows/`（当前 OAuth 凭据缺少 `workflow` scope）；其覆盖的 63 项（35+2+3+23）测试已在本地同一命令集通过，远端 CI 实际运行属启用后的待执行项。
