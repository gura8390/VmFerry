# VmFerry 0.1.0-p4 验收记录

验收日期：2026-12-18（Asia/Shanghai）；大文件拉取速度实测补充：2026-12-20（Asia/Shanghai）

本版本 `0.1.0-p4` 在 `0.1.0-p3` 的完整虚拟机控制能力（20 个 MCP 工具：下载/抓取/配置 + 窗口/桌面、UIA、Shell、剪贴板、启动程序等 10 个虚拟机控制工具）之上，修复真实 Windows 10 虚拟机部署时发现的关键稳定性问题：

- **UIA COM 释放顺序**：原 `with_automation` 先调用 `CoUninitialize()`、后释放 `IUIAutomation` 接口，在 Windows 10 上触发访问冲突并静默终止 guest。现改为先 `drop(automation)` 再 `CoUninitialize()`。
- **UIA 进程隔离**：每组 UIA 读取/动作由独立 `vmferry-guest.exe --uia-worker` 子进程执行，父进程使用单次 JSON 请求、20 秒超时、16 MiB 输出上限；worker 崩溃/超时/非法响应只返回 `uia_unavailable`，guest 保持在线；worker 开启独立 DPI 感知并禁止系统崩溃弹窗。
- **RuntimeId 安全读取**：SAFEARRAY 先校验 1 维与 `VT_I4` 类型再读取，未知类型直接忽略。
- 保留 p3 的 Shell 请求级连接超时放宽、挂起创建后先入 Job 再恢复、UIA 动作前身份校验，以及 p2 的全部安全修复。

不设应用/输入白名单，不做文件上传；虚拟机内动作无二次确认，宿主机风险动作保留确认与保护。协议版本为 `v2`（帧布局不变）。

## 1. 环境与部署

| 项目 | 值 |
| --- | --- |
| 宿主机 | Windows 11 家庭版 中文版，`Microsoft Windows NT 10.0.26300.0`（x64） |
| 虚拟机 | VMware Workstation 运行 Windows 10 x64（NAT），`Ethernet0` 地址 `192.168.136.128/24`，网关 `192.168.136.2` |
| Rust | `rustc 1.95.0 (59807616e 2026-04-14)` / `cargo 1.95.0`，目标 `x86_64-pc-windows-msvc` + 静态 CRT |
| 宿主机侧的 VMnet8 | 为使宿主机可达 NAT 网段，VMnet8 已配置为 `192.168.136.1/24`（`netsh` 加地址后原 `192.168.1.12` 不再存在）；宿主机可解析到虚拟机 ARP，guest 防火墙仅允许 `192.168.136.1` 访问 TCP 47820 |
| 宿主机配置 | `D:\VmFerrySetup\host.toml`（`[control] enabled=true`，`[ocr] enabled=true`，OCR 程序为显式配置的本机路径） |
| 虚拟机配置 | `C:\VmFerry\guest.toml`（`listen_addr=0.0.0.0:47820`，`[control] enabled=true`，`download_dir=C:\VmFerryDownloads`，`process_names=["Thunder.exe","BaiduNetdisk.exe","QuarkCloudDrive.exe"]`）；部署包位于宿主机 `D:\VmFerryDeploy`（通过 VMware 共享目录 `\\vmware-host\Shared Folders\D` 读取） |
| 虚拟机部署位置 | `C:\VmFerry\vmferry-guest.exe` + `guest.toml` + `scripts\guest-autostart.ps1`；`C:\VmFerryDownloads` 已创建并授予本机 Users 修改权限 |
| 虚拟机防火墙 | `New-NetFirewallRule` 入站规则 `VmFerry Guest TCP 47820`，仅允许源 `192.168.136.1` |
| 测试隔离根 | `D:\codex\_tasks\VmFerry\20261218-uia-worker\temp` |

首次部署时曾在虚拟机前台 PowerShell 启动 guest，随后 UIA 查询导致进程静默退出（详情见 2.1）。最终 p4 通过共享目录更新包以隐藏窗口启动 guest，并由 `start-guest-diagnostic.ps1` 将进程状态、netstat、stdout/stderr 与应用日志写入共享目录；实测 guest 进程存在、`0.0.0.0:47820 LISTENING`。

## 2. 测试结果

命令（`scripts\build.ps1` 内部同样执行全部测试）：

```powershell
$env:VMFERRY_TEST_ROOT = 'D:\codex\_tasks\VmFerry\20261218-uia-worker\temp'
$env:VMFERRY_OCR_PROGRAM = '<本机真实 OCR.exe>'
cargo test --locked -- --test-threads=1
```

结果：**67 个测试全部通过，0 失败，0 忽略**；`scripts\build.ps1` 的 Release 构建零错误、零警告完成。

| 测试目标 | 通过数 | 重点 |
| --- | ---: | --- |
| 库单元测试（`src/lib.rs`） | 36 | 清洗、URL、配置、Noise 握手、帧上限、短 ID、动作/UIA/Shell/剪贴板参数校验、MCP 20 个工具、按键名、watcher 溢出、UIA 身份匹配、Windows 参数引号、`shell_wire_timeout_ms`、**UIA worker 崩溃映射（cmd.exe 假 worker 非零退出 → `uia_unavailable`）** |
| `tests/security_regression.rs` | 23 | 既有路径穿越/ADS/覆盖/哈希/PNG IHDR/伪造 UIA/Shell/剪贴板/未知字段/监控判定/Shell 超时放宽等回归继续通过 |
| `tests/mcp_e2e.rs` | 2 | 真实 host MCP 子进程 + 真实 guest：20 工具发现、下载全流程、设置持久化、stdin EOF 退出 |
| `tests/ocr_and_config.rs` | 3 | OCR 参数模板/输出清洗/失败清理、配置原子写入与脱敏 |
| `tests/vm_control.rs` | 2 | 真实桌面完整流程（约 45 秒）：45 秒内含 31 秒长 Shell、Shell 后台子进程 Job 约束（超时与正常退出均无标记文件）、UIA 树/语义动作/树变化后旧节点拒绝、工作目录、多显示器信息与既有 p1/p2 全部控制项；UIA 调用在测试环境中通过 `VMFERRY_UIA_WORKER_EXE` 指向真实 `vmferry-guest.exe` 子进程执行 |
| `tests/window_capture.rs` | 1 | 真实 WinForms 下载器窗口抓图、MCP 图片块、真实本地 OCR、伪造 ID 拒绝 |

### 2.1 真机问题定位与复核

1. 部署后在宿主机执行 `control info`、`downloads`、`shell` 均成功；执行 `control uia-tree` 时返回 `connection_reset`，随后 47820 端口关闭，虚拟机前台 PowerShell 回到提示符且无 panic 文本。
2. 先用 `start-guest-diagnostic.ps1` 在共享目录记录进程状态与日志，确认 guest 隐藏启动可正常监听；再通过宿主机 `control shell` 在虚拟机内运行诊断脚本，发现 `vmferry-guest.exe --uia-worker` 退出码为 `-1073741819`（`0xC0000005` 访问冲突）。
3. 在虚拟机的 WinForms 诊断窗口上，分别禁用 RuntimeId 路径、使用调试日志定位：崩溃发生在 `body` 返回之后，根因是 `CoUninitialize()` 先于 `IUIAutomation` COM 对象释放。修复为先 `drop(automation)` 再 `CoUninitialize()` 后，同一虚拟机内 worker 对 WinForms 诊断窗口返回 `ok=true` 及按钮/标题栏/菜单栏等 7 个节点（含 RuntimeId）。
4. 将最终 p4 推送到共享目录并通过虚拟机的 `control launch` 在 guest 内自动替换 exe、隐藏重启；随后宿主机验证：
   - `control info`：`control_enabled=true`，2100×1242 单显示器，`uia/shell/clipboard/multi_monitor` 能力齐全；
   - `control shell`：退出码 0、输出正常；
   - `downloads`：`watcher_active=true`、15 个匹配进程的 I/O 可读、无任务；
   - `control windows`：枚举顶层窗口（最终复测 6 个），取得前台窗口 `w-uxb6qkd4`（2122×1204）；
   - `control uia-tree w-uxb6qkd4 --max-nodes 30`：**成功返回 12 个真实控件节点**（滚动条/上一行/缩略图/向下翻页等，含 `set_value`/`invoke` 动作与边界）；
   - UIA 查询之后再次 `control shell`：guest 仍在线并正常返回 `still alive after fixed uia`；
   - 另有一次 `control launch` 在虚拟机内启动真实 `powershell.exe` 完成 guest 升级脚本，确认程序启动路径正常。
   - 真实应用测试：通过虚拟机内开始菜单快捷方式解析出 `BaiduNetdisk.exe` 路径 `C:\Users\哈老四\AppData\Roaming\baidu\BaiduNetdisk\BaiduNetdisk.exe`，经 `control launch` 启动成功（PID 3376）；前台窗口 `w-4tivk2ac`（1290×1032）切换到百度网盘窗口，`control uia-tree w-4tivk2ac --max-nodes 20` 返回 6 个节点（文档/窗格等，退出码 0），验证了真实第三方窗口的 UIA 与窗口激活路径。
   - 注册表自启：`scripts\guest-autostart.ps1` 已改为写入当前用户 `HKCU:\Software\Microsoft\Windows\CurrentVersion\Run` 的 `VmFerryGuest` 字符串值；在虚拟机中执行脚本后回读为 `"C:\VmFerry\vmferry-guest.exe" --config "C:\VmFerry\guest.toml"`，写入前 `--check` 成功；`-Remove` 会删除该值并清理旧版启动文件夹快捷方式，`-WhatIf` 只预览。
   - **C 盘独立部署核验**：虚拟机 `C:\VmFerry` 下仅保留 `vmferry-guest.exe`（0.1.0-p4，1,364,480 字节）、`guest.toml`、`scripts\guest-autostart.ps1` 与运行日志；运行中的 `vmferry-guest.exe` 路径为 `C:\VmFerry\vmferry-guest.exe`。扫描 `C:\VmFerry` 全部文件未发现 `vmware-host` 或 `Shared Folders` 引用；`C:\VmFerry` 与 `guest.toml` 对 Users 可读/执行，`C:\VmFerryDownloads` 对 Users 可修改。UIA worker 使用同一 `C:\VmFerry\vmferry-guest.exe`，注册表 Run 值也只指向 C 盘路径；因此关闭 VMware 共享文件夹不影响运行、UIA 或下次登录自启。
5. 结论：真机中的 UIA 故障已闭环，最终 guest 在虚拟机上由修复后的隐藏进程提供服务；注册表自启项已实际写入并回读确认。

### 2.2 真实大文件拉取速度实测（2026-12-20）

测试对象是虚拟机内 Thunder 正在下载并最终完成的 RAR5 文件（`邪恶岛v0.8.6.1.rar`，位置 `C:\Users\哈老四\Downloads\X-邪恶岛v0.8.6.1`）；虚拟机为 Windows 10 x64、VMware NAT 地址 `192.168.136.128`，宿主机 VMnet8 为 `192.168.136.1/24`，共享文件夹已关闭，使用 VmFerry `0.1.0-p4` 宿主机/虚拟机端。

| 项目 | 实测值 |
| --- | --- |
| VmFerry 任务 | `f-5nw4puw7`，检测到 `.xltd/.xltd.cfg` 活跃标记，完工后 `state=complete`、`reason=settled`、`quiet_secs=15` |
| 文件大小 | 9,518,097,831 字节（约 8.86 GiB） |
| 文件 SHA-256 | `3d63676e8c01c194850d2a0229926b0d596f4592d8429b824a1d740d24d37c8e` |
| 拉取结果 | `integrity_verified=true`、`motw_verified=true`，落地到 `D:\VmFerrySetup\Inbox\邪恶岛v0.8.6.1.rar` |
| 端到端耗时 | 208.6 秒（20:22:21 → 20:25:49.575） |
| 端到端速度 | **43.52 MiB/s**（约 45.6 MB/s，约 365 Mbit/s） |
| 纯数据流阶段 | 约 179.6 秒（收件箱临时 `.part` 于 20:22:50 创建 → 20:25:49.575 发布） |
| 数据流速度 | 约 **50.5 MiB/s**（约 53.0 MB/s，约 424 Mbit/s） |

测试方法：先将 guest 的 `download_dir` 临时指向 Thunder 的实际下载目录并重启 guest；VmFerry 监控到活跃 `.xltd` 标记，待 Thunder 完成改名后进入 `complete`。首次使用默认 `io_timeout_ms=30000` 拉取时，guest 在发送前计算 9.5 GB 文件 SHA-256 的耗时超过 30 秒读取超时，返回 `timeout`；把宿主机 `io_timeout_ms` 临时放宽到 `600000` 后重试成功。计时来自宿主机进程启动时间、临时文件创建时间和收件箱台账记录的 `created_unix_ms`，属实际环境采样（并发 Thunder 进程仍有其他磁盘 I/O），不是受控存储基准测试。

速度测试后已用 7-Zip 21.07 验证解压：RAR5、未加密，48 个文件夹、62 个文件全部解出（退出码 0，`Everything is Ok`，解压后 10,244,811,660 字节），位于 `D:\VmFerrySetup\Extracted\邪恶岛v0.8.6.1`。测试完成后 guest 的 `download_dir` 已恢复为 `C:\VmFerryDownloads` 并重启；虚拟机内 Thunder 下载的原文件已删除（宿主收件箱与解压目录保留）。宿主机当前保留 `io_timeout_ms=600000`、原配置备份为 `D:\VmFerrySetup\host.toml.pre-large-pull.bak`。

## 3. Release 产物与静态链接

最终构建命令：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File D:\codex\VmFerry\scripts\build.ps1 `
  -TestRoot D:\codex\_tasks\VmFerry\20261218-uia-worker\temp
```

产物（`dist/`，同时生成 `dist/SHA256SUMS.txt`）：

| 文件 | 大小（字节） | SHA-256 |
| --- | ---: | --- |
| `vmferry-host.exe` | 1,759,232 | `2e06c8624d90ea3c4771b2ba9bf6c8b512ed73b460aaa0876f23efc02a1e7db7` |
| `vmferry-guest.exe` | 1,364,480 | `49d4aa62e432274431d84f912658833a839078d0004b30ff88c2f019bb46140c` |

`dumpbin /dependents` 结果（仅 Windows 系统 DLL / API Set，无 VC++ 运行库）：

- `vmferry-host.exe`：`api-ms-win-core-synch-l1-2-0.dll`、`bcryptprimitives.dll`、`kernel32.dll`、`bcrypt.dll`、`advapi32.dll`、`ntdll.dll`、`ws2_32.dll`。
- `vmferry-guest.exe`：上述 API Set 与 `user32.dll`、`gdi32.dll`、`ole32.dll`、`oleaut32.dll`（UIA COM、剪贴板、窗口操作；进程/Job/管道使用 kernel32）。

完整交付文件（EXE、README、docs、scripts）哈希见 `dist/SHA256SUMS.txt`。

## 4. 回归基线与真实环境

- p3 的自动化（66 项）与 Release 回归 QA（23 项）已覆盖：Shell 31 秒超时放宽、Job 子进程逃逸标记、UIA 结构变化身份拒绝、UIA worker 崩溃隔离、端口/剪贴板/程序启动、MCP 无 LISTENING、stdin 退出等；p4 在此基础上增加 COM 释放顺序修复与真实 VM 部署验证。
- p2 的全量 Release QA（53 项）已覆盖下载监控/拉取/删除、OCR、CLI/MCP 全部控制工具、防火墙脚本的 `-WhatIf` 与非管理员拒绝；当时自启动脚本使用旧版启动文件夹快捷方式（现已改为当前用户 HKCU Run，实际写入与回读见 2.1）。
- 尚未执行的真实环境项：独立 VMware/Hyper-V 实网环境（本轮为 VMware NAT 至同一宿主机的实际 Windows 10 VM）、真实迅雷/百度网盘/夸克客户端下载完成判定、物理多显示器布局、管理员实际下发宿主机防火墙规则、启动快捷方式实际创建并重登、UAC 高完整性窗口/锁屏/安全桌面、GitHub Actions 远端实际运行（工作流模板位于 `ci/github-actions.yml`，当前凭据缺少 `workflow` scope，覆盖 64 项本地非桌面测试）。

## 5. 已知边界

- UIA 隔离 worker 若遇到第三方提供程序崩溃会返回 `uia_unavailable`（guest 不再退出）；该窗口的控件树此时不可用，需改用窗口帧/桌面帧坐标操作。
- RuntimeId 在双方均可用时用于精确定位，缺失时回退到控件类型、名称、AutomationId 比对；同层这些属性完全相同且无 RuntimeId 的控件仍可能无法区分，动作前需要重新获取控件树并核验窗口状态。
- Shell 是单次 PowerShell 进程并受 Job 约束；需要长期驻留的进程使用 `vmferry_vm_launch`。
