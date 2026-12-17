[CmdletBinding(SupportsShouldProcess = $true, ConfirmImpact = 'Medium')]
param(
    [string]$ConfigPath = '',
    [string]$GuestExe = '',
    [switch]$Remove
)

# VmFerry 虚拟机端低权限自启脚本。
# 仅通过当前标准用户的“启动”文件夹快捷方式（.lnk）实现；不写注册表、不创建服务、
# 不申请管理员权限。请以专用低权限标准用户身份运行；脚本会拒绝管理员令牌。

$ErrorActionPreference = 'Stop'
$ShortcutName = 'VmFerry 虚拟机端.lnk'

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($identity)
if ($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw '拒绝在管理员令牌下安装自启。请切换到专用低权限标准用户（例如 VmFerry），再运行本脚本。'
}

$startupDir = [Environment]::GetFolderPath('Startup')
if ([string]::IsNullOrWhiteSpace($startupDir) -or -not (Test-Path -LiteralPath $startupDir -PathType Container)) {
    throw '无法定位当前用户的“启动”文件夹。'
}
$shortcutPath = Join-Path $startupDir $ShortcutName

if ($Remove) {
    if (Test-Path -LiteralPath $shortcutPath -PathType Leaf) {
        if ($PSCmdlet.ShouldProcess($shortcutPath, '删除 VmFerry 启动文件夹快捷方式')) {
            Remove-Item -LiteralPath $shortcutPath -Force
            Write-Output "已移除启动快捷方式：$shortcutPath"
        }
    }
    else {
        Write-Output "未发现 VmFerry 启动快捷方式，无需移除：$shortcutPath"
    }
    return
}

if ([string]::IsNullOrWhiteSpace($ConfigPath)) {
    throw '安装自启需要 -ConfigPath <低权限用户可读的 guest.toml 绝对路径>。'
}
if (-not (Test-Path -LiteralPath $ConfigPath -PathType Leaf)) {
    throw "找不到虚拟机端配置文件：$ConfigPath"
}
$ConfigPath = (Resolve-Path -LiteralPath $ConfigPath).Path

if ([string]::IsNullOrWhiteSpace($GuestExe)) {
    $candidates = @(
        (Join-Path (Split-Path -Parent $PSScriptRoot) 'vmferry-guest.exe'),
        (Join-Path (Split-Path -Parent $ConfigPath) 'vmferry-guest.exe'),
        (Join-Path (Get-Location).Path 'vmferry-guest.exe')
    )
    foreach ($candidate in $candidates) {
        if (Test-Path -LiteralPath $candidate -PathType Leaf) {
            $GuestExe = $candidate
            break
        }
    }
}
if ([string]::IsNullOrWhiteSpace($GuestExe) -or -not (Test-Path -LiteralPath $GuestExe -PathType Leaf)) {
    throw '找不到 vmferry-guest.exe；请用 -GuestExe 指定其绝对路径。'
}
$GuestExe = (Resolve-Path -LiteralPath $GuestExe).Path
if ($GuestExe.Contains('"') -or $ConfigPath.Contains('"')) {
    throw '路径不能包含双引号。'
}

# 以当前低权限用户实际执行一次只校验不监听的 --check，尽早发现权限或配置问题。
Write-Output "以当前低权限用户校验配置：$ConfigPath"
& $GuestExe --config $ConfigPath --check
if ($LASTEXITCODE -ne 0) {
    throw "vmferry-guest --check 失败（退出码 $LASTEXITCODE），未写入自启快捷方式。"
}

if ($PSCmdlet.ShouldProcess($shortcutPath, '写入当前用户启动文件夹快捷方式（最小化启动，不经管理员）')) {
    $shell = New-Object -ComObject WScript.Shell
    $shortcut = $shell.CreateShortcut($shortcutPath)
    $shortcut.TargetPath = $GuestExe
    $shortcut.Arguments = '--config "' + $ConfigPath + '"'
    $shortcut.WorkingDirectory = Split-Path -Parent $GuestExe
    $shortcut.WindowStyle = 7
    $shortcut.Description = 'VmFerry 虚拟机端（低权限用户登录自启）'
    $shortcut.IconLocation = "$GuestExe,0"
    $shortcut.Save()
    Write-Output "已写入低权限用户启动快捷方式：$shortcutPath"
    Write-Output '该快捷方式只会在当前标准用户登录时以最小化窗口启动；不会写入注册表 Run 项或创建系统服务。'
}
