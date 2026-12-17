# VmFerry 0.1.0-p2 验收记录

验收日期：2026-12-17（Asia/Shanghai）

本版本 `0.1.0-p2` 在 `0.1.0-p1` 直接桌面操控基础上补齐完整虚拟机控制能力：UI Automation 控件树与语义动作、PowerShell 命令执行（Job Object 进程树）、虚拟机剪贴板读写、多显示器虚拟桌面抓取、观察帧/窗口 token 滑动 TTL 持久控制会话；MCP 共 **20** 个工具（10 个下载/抓取/配置工具 + 10 个虚拟机控制工具）。同时完成对代码审查意见的修复：扫描截断不再误判完工、未配置进程监控拒绝完工、监听缓冲区溢出按活动处理、PNG 实际宽高校验、移除本机硬编码路径、请求结构严格拒绝未知字段、accept 错误退避、清理死代码，并加入可直接使用的 GitHub Actions 工作流模板（因当前 OAuth 凭据缺少 `workflow` 权限，尚未激活到 `.github/workflows/`）。不设应用/输入白名单，不做文件上传；虚拟机内动作无二次确认，宿主机风险动作保留确认与保护。协议版本为 `v2`（帧布局不变）。

## 1. 环境

| 项目 | 值 |
| --- | --- |
| 操作系统 | Windows 11 家庭版 中文版，`Microsoft Windows NT 10.0.26300.0`（x64） |
| Rust | `rustc 1.95.0 (59807616e 2026-04-14)` / `cargo 1.95.0` |
| 目标 | `x86_64-pc-windows-msvc`，`.cargo/config.toml` 启用 `+crt-static` |
| 链接器/库 | MSVC 14.44.35207 `link.exe`；Windows SDK 导入库（`kernel32.lib`、`ucrt.lib` 等；本机通过 `VMFERRY_WINDOWS_SDK_LIB_DIR` 指向实际 SDK `c` 目录） |
| 本地 OCR | 通过 `VMFERRY_OCR_PROGRAM` 指向本机实际 OCR；`tests/window_capture.rs` 与 Release QA 使用真实程序 |
| 测试隔离根 | `D:\codex\_tasks\VmFerry\20261217-vm-control-full\temp` |
| Release QA 目录 | `D:\codex\_tasks\VmFerry\20261217-vm-control-full\qa\run-20261217-144341`（运行结束后按任务临时材料清理） |
| 当前桌面 | 2560×1600 物理像素单显示器（控制测试使用 DPI 感知的 641×397 WinForms 无边框窗口） |

## 2. 测试结果

命令（`scripts\build.ps1` 内部同样执行全部测试）：

```powershell
$env:VMFERRY_TEST_ROOT = 'D:\codex\_tasks\VmFerry\20261217-vm-control-full\temp'
$env:VMFERRY_OCR_PROGRAM = '<本机真实 OCR.exe>'
cargo test --locked -- --test-threads=1
```

结果：**63 个测试全部通过，0 失败，0 忽略**；`scripts\build.ps1` 的 Release 构建零错误、零警告完成。

| 测试目标 | 通过数 | 重点 |
| --- | ---: | --- |
| 库单元测试（`src/lib.rs`） | 33 | 清洗、URL、配置、Noise 握手、帧上限、短 ID、九种控制动作与 UIA/Shell/剪贴板参数校验、MCP 20 个工具声明（含 5 个新工具 Schema/注解）、按键名、watcher 溢出时间记录等 |
| `tests/security_regression.rs` | 22 | 原有 20 项继续通过；新增/扩展覆盖：PNG IHDR 实际宽高与 `BlobBegin` 声明不一致返回 `integrity_failed`；伪造 UIA 未知动作、超长 Shell 输出、超长剪贴板文本、剪贴板写入字符数不一致全部返回 `protocol_error`；非法 UIA 节点/动作/缺失 value、Shell 空命令/相对工作目录/超时越界/命令超长、剪贴板超长在连接前返回 `invalid_argument`；未配置 `process_names` 阻止完工与拉取；目录扫描被条目上限截断时 `scan_truncated=true`、`scan_incomplete` 且拉取返回 `not_complete`；请求与响应结构拒绝未知字段（含 unit 变体改为空 struct 变体后 `{"op":"windows","extra":1}` 等被拒绝） |
| `tests/mcp_e2e.rs` | 2 | 真实 `vmferry-host.exe mcp` 子进程 + 真实 guest 服务：`tools/list` 20 个工具、控制默认关闭及 `vmferry_vm_info` 策略字段、原下载提交/完工/拉取/MOTW/收件箱/确认删除全流程、OCR 设置持久化与重启、stdin EOF 退出 |
| `tests/ocr_and_config.rs` | 3 | 本地 OCR 参数模板/输出清洗/失败清理、宿主配置原子写入与脱敏（含 `control` 字段默认值） |
| `tests/vm_control.rs` | 2 | 真实桌面端到端完整流程与虚拟机端单独关闭控制时的 `control_disabled` 反馈（见下） |
| `tests/window_capture.rs` | 1 | 真实 WinForms 下载器窗口 `PrintWindow`、MCP 图片块、真实本地 OCR（经 `VMFERRY_OCR_PROGRAM` 提供）、伪造 ID 拒绝 |

`tests/vm_control.rs` 的 `vm_control_full_desktop_flow_without_allowlist` 在真实交互式 Windows 桌面上启动 WinForms 夹具与第二个遮挡窗口，并保持 `process_names`/`downloaders` 为空（证明控制不依赖下载器/应用白名单）：

- 原有覆盖全部保留：窗口枚举/观察、光标坐标、鼠标点击与 Unicode 中文输入、快捷键/Enter 提交、右键、拖拽、滚轮、第二个 TopMost 窗口与 `LockSetForegroundWindow` 遮挡后自动切回前台、桌面观察与 OCR、程序启动、非法/过期 ID 与动作批次失败回滚。
- 新增 `vmferry_vm_info` 断言：`monitors` 非空且主屏标记唯一、虚拟桌面尺寸不小于主屏；单显示器环境下显示器矩形与虚拟桌面边界/主屏尺寸一致；`limits.frame_ttl_secs=1800`、`max_frames=64`、`max_uia_nodes=200`；`capabilities` 的 `uia`/`shell`/`clipboard`/`multi_monitor` 为真。
- 新增 UIA：`vmferry_vm_uia_tree`（`max_nodes=200`）找到支持 `set_value` 的文本框与“提交并记录”按钮；`set_value` 写入 `UIA 自动填值 88` 后 `invoke` 提交，夹具状态由 `COUNT=3` 增至 `4`、`TEXT` 一致；对文本框执行 `invoke` 返回 `uia_unsupported`；`invoke` 带 value、`set_value` 缺 value、未知动作、`max_nodes=201` 返回 `invalid_argument`；再次获取控件树后旧节点返回 `unknown_id`。
- 新增 Shell：中文 stdout、stderr、退出码 5 正确返回并标记输出不可信；`Start-Sleep` 300 ms 超时返回 `timed_out=true`、`exit_code=null`、耗时小于 3 秒且无后续输出；`working_dir` 生效（`[Environment]::CurrentDirectory` 返回指定目录）；相对工作目录、超时 50 ms、8193 字节命令返回 `invalid_argument`。
- 新增剪贴板：先读取原文本，写入 `VmFerry 剪贴板 42\n第二行` 后读回一致且 `truncated=false`、`content_is_untrusted=true`；空串清空后读回为空；恢复原文本成功；16385 字节文本与未知参数返回 `invalid_argument`。
- `vmferry_host_status` 断言 `control_uia_trees`、`control_uia_actions`、`control_shells=3`、`control_clipboard_gets/sets` 均按成功次数递增。

### 2.1 代码审查意见的落实

| 审查意见 | 核查结果 | 修复与验证 |
| --- | --- | --- |
| 目录扫描截断/子目录不可读仍可能误判完工，拉取/删除不检查 `truncated` | 属实。扫描结果 `ScanOutcome.truncated` 只用于列表标记与防陈旧删除，未参与单个任务的完工状态；`handle_pull`/`handle_delete` 只检查任务状态与 watcher。另发现根目录 `read_dir` 失败及条目读取/元数据错误此前未设置截断位 | 所有 `read_dir`/迭代/元数据错误与深度/条目超限均置扫描截断；新增 `MonitorSnapshot.scan_truncated` 与 `TaskReason::ScanIncomplete`；扫描不完整时所有任务（含此前已 `complete`）进入 `verifying/scan_incomplete`，`pull`/`delete` 显式拒绝；新增 `monitor_blocks_completion_without_process_config_or_complete_scan` 实测“目标文件已静默但未扫到 `.xltd`”不再被判完工 |
| 完工判定只看请求时瞬时 I/O 采样，`process_names` 为空不采样也不提示，监听 64 KiB 溢出未记为活动 | 部分属实。目录监听持续记录事件，`quiet` 并非只依赖瞬时采样；但空进程列表确实会让任务在没有进程监控的情况下完工，采样到写入/不可读也未重置静默计时，溢出处理不完整 | 至少配置一个进程名才允许完工，否则 `process_monitoring_configured=false` 与 `ProcessMonitoringUnconfigured`；采样到写入或 I/O 不可读时对未完工任务重置静默计时；`ERROR_NOTIFY_ENUM_DIR` 与零字节成功返回都记录全局溢出时间并重置所有未完工任务，watcher 继续工作；I/O 采用 `WriteTransferCount` 总写入（偏保守上界）并在 README 明确残余假设（无目录事件的写入间隔仍依赖 `settle_secs` 与 `process_names` 配置）；新增测试覆盖空进程列表、扫描截断、watcher 溢出记录 |
| 宿主机不校验截图实际宽高与声明值 | 属实。`read_png_blob` 只检查 PNG 魔数、长度、分片、SHA-256 与 `BlobBegin` 自身范围，未解析 PNG 实际宽高 | 新增 `png_ihdr_dimensions`：校验 PNG 签名、首个 `IHDR` 块长度/类型并读取实际宽高，必须与 `BlobBegin.image_width/height` 完全一致，否则返回 `integrity_failed`；新增脚本化 guest 伪造尺寸回归测试 |
| `config.rs` 写死本机 OCR 路径，`build.ps1` 写死本机 SDK 路径 | 属实 | 移除 `config.rs` 中 `D:\codex\01-桌面工具...` 路径：`setup` 只接受 `--ocr-program` 或环境变量 `VMFERRY_OCR_PROGRAM`（均为已存在绝对路径）否则留空；`build.ps1` 移除本机 SDK 硬编码，改为 `VMFERRY_WINDOWS_SDK_LIB_DIR` + 标准 Windows Kits 自动发现，VS 环境可用 `VMFERRY_VSDEVCMD` 指定；另发现 `tests/window_capture.rs` 有同源路径，改为只从环境变量读取；QA 验证显式路径写入、未提供时为空、无效路径被拒 |
| 虚拟机端拉文件完整读两遍 | 核查为有意设计，不是缺陷 | 第一遍从头计算 SHA-256 并确认字节数，先通过 `FileBegin` 向宿主机声明大小/摘要，再第二遍发送分片并由宿主机逐片校验；第二遍 EOF 时再次比对发送数/哈希以发现传输期间文件变化。单遍读取必须在发送前缓存整文件或无法预声明校验值，不适合大文件零信任拉取，故保留并在 README 说明 |
| accept 失败后无等待可能空转 | 属实。`TcpListener::accept` 返回错误时只打印并立即继续，持续错误会刷日志耗 CPU | 错误分支加入 100 ms 退避后再检查 shutdown 并重试，避免空转 |
| 存在死代码 | 属实 | 删除 monitor 中未使用的 `category_of`、`control.rs` 的 `_assert_send_sync`、`process.rs` 的 `_handle_is_pointer`、宿主 `ControlFrameBinding.window_id` 与不必要的 `#[allow(dead_code)]`；保留的 `#[allow(dead_code)]` 均有实际测试/编译期用途 |
| 请求结构未加 `deny_unknown_fields` | 属实 | `GuestRequest`、`ControlAction`、`GuestResponse` 均加 `deny_unknown_fields`；实测发现内部标签 enum 的 unit 变体会绕过未知字段拒绝，故将 `Ping`/`List`/`Windows`/`Capabilities`/`ClipboardGet` 改为空 struct 变体并更新协议测试，`{"op":"windows","extra":1}` 等现在被拒绝 |
| `dist/` 提交编译 EXE | 保留为有意交付，不是缺陷 | `dist/` 是既有交付载荷约定（双 EXE + 脚本 + 文档 + `SHA256SUMS.txt`），与本版本 Release 构建和验收记录一致；源码、锁定依赖 `Cargo.lock` 与构建脚本均在仓库中可复现。是否迁移到 GitHub Releases 属发布策略变更，不在本次缺陷修复中擅自移除 |
| 仓库没有 CI | 属实 | 新增工作流模板 `ci/github-actions.yml`：`cargo check --locked --all-targets` + 不依赖交互桌面的 60 项测试（`--lib`、`mcp_e2e`、`ocr_and_config`、`security_regression`）；GUI 测试（`window_capture`、`vm_control`）需交互式桌面，继续由本地 `build.ps1`/Release QA 执行。尝试把该文件提交为 `.github/workflows/ci.yml` 时 GitHub 以“refusing to allow an OAuth App to create or update workflow without workflow scope”拒绝，当前 `gh` 凭据仅有 `gist/read:org/repo` scope；因此仓库以模板路径保留，需使用具备 `workflow` 权限的凭据复制到 `.github/workflows/ci.yml` 激活 |

## 3. Release 产物与静态链接

最终构建命令：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File D:\codex\VmFerry\scripts\build.ps1 `
  -TestRoot D:\codex\_tasks\VmFerry\20261217-vm-control-full\temp
```

产物（`dist/`，同时生成 `dist/SHA256SUMS.txt`）：

| 文件 | 大小（字节） | SHA-256 |
| --- | ---: | --- |
| `vmferry-host.exe` | 1,757,696 | `1a49f84ffd393f459f337b821ba00419cb8f664d0e01d152fb9e28257f388dec` |
| `vmferry-guest.exe` | 1,266,176 | `103cecfa7bc1cc435a03e7ff8f96842cd916d6434800f37da9defa6609e6a46c` |

`dumpbin /dependents` 结果（仅 Windows 系统 DLL / API Set，无 `VCRUNTIME140.dll`、`MSVCP140.dll` 等 VC++ 运行库）：

- `vmferry-host.exe`：`api-ms-win-core-synch-l1-2-0.dll`、`bcryptprimitives.dll`、`kernel32.dll`、`bcrypt.dll`、`advapi32.dll`、`ntdll.dll`、`ws2_32.dll`。
- `vmferry-guest.exe`：上述 API Set 与 `user32.dll`、`gdi32.dll`、`ole32.dll`、`oleaut32.dll`（UIA COM、剪贴板、窗口枚举、抓图、`SendInput` 与桌面控制），同样无 VC++ 运行库。

完整交付文件（EXE、README、docs、scripts）哈希见 `dist/SHA256SUMS.txt`。

## 4. Release 版本端到端实测

QA 脚本（`qa/qa-p2.ps1`，任务临时目录）使用 `dist/vmferry-host.exe` 与 `dist/vmferry-guest.exe`（非管理员会话），在隔离 QA 目录运行；QA 专用配置把 `guest.toml` 的 `listen_addr` 改为回环地址以避免首次监听 `0.0.0.0` 时触发 Windows 防火墙系统提示。**53 项检查全部通过，脚本输出 `QA_PASS checks=53`**。

1. **setup 与 OCR 路径**：`--ocr-program` 指向现有程序时写入配置并回读；未提供且未设置 `VMFERRY_OCR_PROGRAM` 时生成 `program = ""`，`host.toml` 中不含 `01-桌面工具` 等本机路径；不存在的 `--ocr-program` 返回非零错误。
2. **服务启动**：QA 配置打开两侧 `[control] enabled` 与宿主机 `[ocr] enabled`，`guest.listen_addr` 改为 `127.0.0.1:<端口>`；真实可见 WinForms 测试窗口（DPI 感知、641×397、无边框、标题 `VmFerry Release QA Fixture`，文本框/“提交并记录”按钮/标签）显示；真实 `vmferry-guest.exe` 监听回环端口。
3. **Release CLI**：
   - `control info --json`：`host_enabled=true`、`guest_enabled=true`、`control_enabled=true`；返回至少一个显示器与虚拟桌面边界；`capabilities` 的 `uia`/`shell`/`clipboard`/`multi_monitor` 全为真。
   - `control windows --json`：按不透明 `w-` ID 定位 641×397 夹具窗口。
   - `control observe --out desktop-cli.png --json`：桌面帧 `width/height/原点` 与 `info.virtual_screen` 完全一致，PNG 已保存。
   - `control uia-tree <w-...> --max-nodes 200 --json`：返回文本框与按钮等节点；`control uia-act <u-...> set_value --value 'CLI UIA 7'` 后 `invoke`，夹具状态更新为 `COUNT=1`、`TEXT=CLI UIA 7`。
   - `control shell "Write-Output 'CLI shell 你好'; exit 3" --json`：返回 `exit_code=3`、stdout 含中文、`timed_out=false`、`output_is_untrusted=true`；`Start-Sleep` + `--timeout-ms 300` 返回 `timed_out=true`、`exit_code=null`、无后续输出且耗时小于 3 秒。
   - `control clipboard set/get`：写入 `CLI 剪贴板 9` 后读回一致。
   - `control launch cmd.exe --arg /c --arg "exit 0"`：返回 PID。
4. **Release MCP 子进程（`--config <host.toml> mcp`，stdio）**：
   - `initialize` 返回 `serverInfo.version=0.1.0-p2`；`tools/list` 返回 **20** 个工具并包含 `vmferry_vm_uia_tree`、`vmferry_vm_uia_act`、`vmferry_vm_shell`、`vmferry_vm_clipboard_get`、`vmferry_vm_clipboard_set`。
   - `vmferry_vm_info` 返回显示器/虚拟桌面与能力；`vmferry_vm_windows_list` 找到夹具 `cw-` 窗口；`vmferry_vm_observe` 桌面模式返回 `image/png` 内容块且尺寸/原点等于虚拟桌面，窗口模式返回 641×397 与 `v-` 帧。
   - `vmferry_vm_act`（点击文本框 → Ctrl+A → 输入 `MCP QA 你好` → 点击按钮 → wait 200 ms）：`completed=true`、`applied_steps=5/5`；夹具状态 `COUNT=2`、`TEXT=MCP QA 你好`。
   - `vmferry_vm_uia_tree`：`content_is_untrusted=true`，找到文本框/按钮；`vmferry_vm_uia_act` 依次 `set_value='MCP UIA 88'`、`invoke` 后夹具状态 `COUNT=3`、`TEXT=MCP UIA 88`；`set_value` 缺 value、未知动作返回 `invalid_argument`。
   - `vmferry_vm_shell`：中文 stdout、stderr `mcp err 5`、退出码 4、`output_is_untrusted=true`；`Start-Sleep` 300 ms 超时强杀并返回 `timed_out=true`；`timeout_ms=50` 返回 `invalid_argument`。
   - `vmferry_vm_clipboard_get/set`：读取 QA 前文本，写入 `MCP 剪贴板 42\n第二行` 后读回一致且 `content_is_untrusted=true`；空串清空后 `chars=0` 且读回为空；恢复 QA 前文本并核对；QA 结束后再次在 finally 中恢复剪贴板。
   - `vmferry_vm_launch` 启动 `cmd.exe /c exit 0` 返回 PID。
   - `vmferry_host_status`：`control_enabled=true`，`control_uia_trees>=1`、`control_uia_actions>=2`、`control_shells>=2`、`control_clipboard_gets>=3`、`control_clipboard_sets>=3`、`control_launches>=1`、`control_actions>=1`。
   - **无监听验证**：`Get-NetTCPConnection -OwningProcess <MCP PID> -State Listen` 返回 0 项；关闭 stdin 后 MCP 进程在 5 秒内退出且退出码 0。
   - QA 运行目录：`D:\codex\_tasks\VmFerry\20261217-vm-control-full\qa\run-20261217-144341`（含 `qa-summary.json`、CLI/MCP 日志、截图与夹具状态；任务结束后按规范清理）。
5. **辅助脚本验证（未改动系统状态）**：
   - `scripts\guest-autostart.ps1 -WhatIf -ConfigPath <QA guest.toml> -GuestExe dist\vmferry-guest.exe` 退出码 0；只预览当前用户启动文件夹快捷方式 `VmFerry 虚拟机端.lnk`，未实际创建。
   - 非管理员运行 `scripts\host-firewall.ps1 -WhatIf` 退出码 1，按设计提示需要管理员；未修改防火墙规则。

## 5. 尚未执行的真实环境环节

以下项目涉及外部虚拟化环境、真实第三方客户端或会改动当前机器系统状态，本轮未执行（代码与当前单机回环/真实桌面实测已完成）：

- 在独立 VMware/Hyper-V 虚拟机中经虚拟网卡完成宿主机→虚拟机的实网传输与全部控制能力；本轮 Release QA 使用回环地址。协议与加密层不感知虚拟化平台。
- 对真实迅雷、百度网盘、夸克网盘客户端进程做写入采样与窗口抓取；本轮用真实 PowerShell 进程、真实 WinForms 窗口与模拟流程验证机制。
- 多显示器物理环境下的完整虚拟桌面抓取与坐标映射；本轮只有单显示器，已通过显示器枚举/虚拟桌面一致性与真实桌面 PNG 验证单屏路径。
- 以管理员身份实际创建 Windows 防火墙规则、在当前用户启动文件夹实际写入 `.lnk` 并重新登录验证自启动；本轮只验证拒绝/`-WhatIf` 行为。
- 在真实虚拟机内对第三方桌面应用（浏览器、Office 等）、UAC 高完整性窗口、锁屏/安全桌面、无交互会话执行坐标/UIA/Shell/剪贴板操作；UIA 对自绘或无控件界面的覆盖限制见 README。
- 文件上传按用户决定不在本版实现；宿主风险写操作（访问宿主文件、上传、宿主剪贴板互通等）没有可执行入口。
- GitHub Actions CI 工作流模板已加入 `ci/github-actions.yml`，但尚未激活到 `.github/workflows/`（远端拒绝原因见 2.1 表格）；其覆盖的 60 项（33+2+3+22）测试已在本地同一命令集通过，远端 CI 实际运行属启用后的待执行项。
