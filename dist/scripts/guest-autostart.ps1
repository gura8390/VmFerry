[CmdletBinding(SupportsShouldProcess = $true, ConfirmImpact = 'Medium')]
param(
    [string]$ConfigPath = '',
    [string]$GuestExe = '',
    [switch]$Remove
)

# VmFerry 虚拟机端自启动脚本（当前用户注册表 Run 项）。
# 写入 HKCU\Software\Microsoft\Windows\CurrentVersion\Run 的 VmFerryGuest 字符串值；
# 仅对当前 Windows 用户的交互式登录生效，不创建服务、不写 HKLM、不需要管理员权限。
# 旧版脚本写入的启动文件夹快捷方式会在安装/卸载时一并清理，避免重复启动。

$ErrorActionPreference = 'Stop'
$RunKeyPath = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$ValueName = 'VmFerryGuest'
$LegacyShortcutName = 'VmFerry 虚拟机端.lnk'

$startupDir = [Environment]::GetFolderPath('Startup')
$legacyShortcut = if ([string]::IsNullOrWhiteSpace($startupDir)) { '' } else { Join-Path $startupDir $LegacyShortcutName }

if ($Remove) {
    $existing = Get-ItemProperty -Path $RunKeyPath -Name $ValueName -ErrorAction SilentlyContinue
    if ($null -ne $existing) {
        $target = "$RunKeyPath\$ValueName"
        if ($PSCmdlet.ShouldProcess($target, '删除 VmFerry 当前用户注册表自启项')) {
            Remove-ItemProperty -Path $RunKeyPath -Name $ValueName -Force
            Write-Output "已移除注册表自启项：$target"
        }
    }
    else {
        Write-Output "未发现注册表自启项，无需移除：$RunKeyPath\$ValueName"
    }
    if ($legacyShortcut -and (Test-Path -LiteralPath $legacyShortcut -PathType Leaf)) {
        if ($PSCmdlet.ShouldProcess($legacyShortcut, '删除旧版启动文件夹快捷方式')) {
            Remove-Item -LiteralPath $legacyShortcut -Force
            Write-Output "已移除旧版启动快捷方式：$legacyShortcut"
        }
    }
    return
}

if ([string]::IsNullOrWhiteSpace($ConfigPath)) {
    throw '安装自启需要 -ConfigPath <guest.toml 绝对路径>。'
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

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($identity)
if ($principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Output '提示：当前为管理员令牌；HKCU Run 只对当前用户登录生效，登录时由资源管理器启动（通常为非提升的普通令牌）。'
}

# 以当前用户实际执行一次只校验不监听的 --check，尽早发现权限或配置问题。
Write-Output "以当前用户校验配置：$ConfigPath"
& $GuestExe --config $ConfigPath --check
if ($LASTEXITCODE -ne 0) {
    throw "vmferry-guest --check 失败（退出码 $LASTEXITCODE），未写入注册表自启项。"
}

$command = '"' + $GuestExe + '" --config "' + $ConfigPath + '"'
$target = "$RunKeyPath\$ValueName"
if ($PSCmdlet.ShouldProcess($target, "写入 HKCU Run 注册表自启项：$command")) {
    if (-not (Test-Path -Path $RunKeyPath)) {
        New-Item -Path $RunKeyPath -Force | Out-Null
    }
    Set-ItemProperty -Path $RunKeyPath -Name $ValueName -Value $command -Type String
    $readBack = Get-ItemPropertyValue -Path $RunKeyPath -Name $ValueName -ErrorAction Stop
    if ($readBack -ne $command) {
        throw "写入后回读不一致：实际为 $readBack"
    }
    Write-Output "已写入注册表自启项：$target"
    Write-Output "值数据：$command"
    if ($legacyShortcut -and (Test-Path -LiteralPath $legacyShortcut -PathType Leaf)) {
        Remove-Item -LiteralPath $legacyShortcut -Force
        Write-Output "已清理旧版启动快捷方式，避免重复启动：$legacyShortcut"
    }
    Write-Output '该自启项在当前用户交互式登录时生效；系统启动但无人登录时不会运行。'
}
