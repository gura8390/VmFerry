[CmdletBinding(SupportsShouldProcess = $true, ConfirmImpact = 'Medium')]
param(
    [string[]]$VmRemoteAddress = @('192.168.56.0/24'),
    [switch]$Remove
)

# VmFerry 宿主机 Windows 防火墙“单向阀”辅助脚本。
# 只新增/移除本脚本自己规则组内的入站阻止规则；不关闭防火墙、不改默认策略、
# 不改任何其他规则。宿主机 vmferry-host 自身不监听端口，本脚本是纵深防御。

$ErrorActionPreference = 'Stop'
$RuleGroup = 'VmFerry 单向阀（禁止虚拟机主动入站）'
$RuleName = 'VmFerry 单向阀：封锁来自虚拟机网段的主动入站连接'

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($identity)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw '请以管理员身份运行本脚本（仅用于修改 Windows 防火墙规则）。'
}

if ($Remove) {
    $existing = @(Get-NetFirewallRule -Group $RuleGroup -ErrorAction SilentlyContinue)
    if ($PSCmdlet.ShouldProcess($RuleGroup, '移除 VmFerry 防火墙规则组（不触碰其他规则）')) {
        if ($existing.Count -gt 0) {
            $existing | Remove-NetFirewallRule
            Write-Output "已移除 VmFerry 防火墙规则组，共 $($existing.Count) 条；Windows 防火墙与其他规则保持不变。"
        }
        else {
            Write-Output '未发现 VmFerry 防火墙规则，无需移除。'
        }
    }
    return
}

if (-not $VmRemoteAddress -or $VmRemoteAddress.Count -eq 0) {
    throw '必须至少提供一个 -VmRemoteAddress（虚拟机所在网段或单个 IP）。'
}

function ConvertTo-ValidatedFirewallAddress {
    param([Parameter(Mandatory = $true)][string]$Entry)
    $text = $Entry.Trim()
    if ($text.Length -eq 0 -or $text -match '[\*\s,;]') {
        throw "无效的虚拟机地址条目：$Entry。只接受明确的 IP 或非零前缀的 CIDR。"
    }
    $ipText = $text
    $prefix = $null
    if ($text.Contains('/')) {
        $parts = $text.Split('/')
        if ($parts.Count -ne 2 -or $parts[1] -notmatch '^\d{1,3}$') {
            throw "无效的 CIDR：$Entry"
        }
        $ipText = $parts[0]
        $prefix = [int]$parts[1]
    }
    $ip = $null
    if (-not [System.Net.IPAddress]::TryParse($ipText, [ref]$ip)) {
        throw "无效的 IP 地址：$Entry。不接受主机名、通配符或范围。"
    }
    if ($ip.AddressFamily -eq [System.Net.Sockets.AddressFamily]::InterNetwork) {
        if ($null -ne $prefix -and ($prefix -lt 1 -or $prefix -gt 32)) {
            throw "IPv4 CIDR 前缀必须在 1 到 32 之间：$Entry"
        }
    }
    elseif ($ip.AddressFamily -eq [System.Net.Sockets.AddressFamily]::InterNetworkV6) {
        if ($null -ne $prefix -and ($prefix -lt 1 -or $prefix -gt 128)) {
            throw "IPv6 CIDR 前缀必须在 1 到 128 之间：$Entry"
        }
    }
    else {
        throw "不支持的地址族：$Entry"
    }
    if ($null -ne $prefix) { return "$($ip.ToString())/$prefix" }
    return $ip.ToString()
}

$validated = @()
foreach ($entry in $VmRemoteAddress) {
    $validated += ConvertTo-ValidatedFirewallAddress -Entry $entry
}
$validated = @($validated | Select-Object -Unique)

if ($PSCmdlet.ShouldProcess($RuleName, "重建 VmFerry 入站阻止规则，RemoteAddress=$($validated -join ', ')")) {
    $existing = @(Get-NetFirewallRule -Group $RuleGroup -ErrorAction SilentlyContinue)
    if ($existing.Count -gt 0) {
        $existing | Remove-NetFirewallRule
    }
    New-NetFirewallRule `
        -DisplayName $RuleName `
        -Group $RuleGroup `
        -Description 'VmFerry 纵深防御：禁止虚拟机主动连接宿主机任何端口；宿主机发起的出站连接及其有状态回包不受影响。' `
        -Direction Inbound `
        -Action Block `
        -Protocol Any `
        -RemoteAddress $validated `
        -Profile Any `
        -EdgeTraversalPolicy Block `
        -Enabled True | Out-Null
    Write-Output "已创建 VmFerry 单向阀入站阻止规则：RemoteAddress=$($validated -join ', ')"
    Write-Output '提示：规则不改变 Windows 防火墙开关或默认策略；IPv6 若启用，请把虚拟机 IPv6 网段一并加入 -VmRemoteAddress。'
    Write-Output '提示：Windows 防火墙允许“宿主机主动发起连接”的有状态回包；若使用第三方防火墙或硬件 ACL，请另行配置。'
}
