[CmdletBinding()]
param(
    [switch]$SkipTests,
    [string]$TestRoot = $env:VMFERRY_TEST_ROOT
)

# VmFerry 构建脚本：初始化 MSVC/Windows SDK 环境，运行测试，生成静态 Release 双 EXE，
# 复制 README、脚本与文档到 dist，并写出 SHA256SUMS.txt。

$ErrorActionPreference = 'Stop'
$projectRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))

$cargo = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'
if (-not (Test-Path -LiteralPath $cargo -PathType Leaf)) {
    $cargoCommand = Get-Command cargo.exe -ErrorAction SilentlyContinue
    if (-not $cargoCommand) { throw '未找到 Rust Cargo。请安装 Rust 工具链（MSVC 目标）。' }
    $cargo = $cargoCommand.Source
}
$env:PATH = "$(Split-Path -Parent $cargo);$env:PATH"

function Test-MsvcLibraries {
    if (-not $env:LIB) { return $false }
    $hasKernel32 = $false
    $hasUcrt = $false
    foreach ($dir in ($env:LIB -split ';')) {
        if (-not $dir) { continue }
        if (Test-Path -LiteralPath (Join-Path $dir 'kernel32.lib') -PathType Leaf) { $hasKernel32 = $true }
        if (Test-Path -LiteralPath (Join-Path $dir 'ucrt.lib') -PathType Leaf) { $hasUcrt = $true }
    }
    return ($hasKernel32 -and $hasUcrt -and [bool](Get-Command link.exe -ErrorAction SilentlyContinue))
}

if (-not (Test-MsvcLibraries)) {
    $vsDevCmdCandidates = @()
    if ($env:VMFERRY_VSDEVCMD) { $vsDevCmdCandidates += $env:VMFERRY_VSDEVCMD }
    $vsDevCmdCandidates += 'C:\BuildTools\Common7\Tools\VsDevCmd.bat'
    foreach ($base in @('C:\Program Files\Microsoft Visual Studio', 'C:\Program Files (x86)\Microsoft Visual Studio')) {
        if (Test-Path -LiteralPath $base -PathType Container) {
            $vsDevCmdCandidates += @(Get-ChildItem -LiteralPath $base -Filter 'VsDevCmd.bat' -Recurse -ErrorAction SilentlyContinue | Select-Object -First 1 -ExpandProperty FullName)
        }
    }
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (Test-Path -LiteralPath $vswhere -PathType Leaf) {
        $installPath = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath 2>$null
        if ($installPath) {
            $vsDevCmdCandidates += (Join-Path $installPath.Trim() 'Common7\Tools\VsDevCmd.bat')
        }
    }
    $vsDevCmd = $vsDevCmdCandidates | Where-Object { $_ -and (Test-Path -LiteralPath $_ -PathType Leaf) } | Select-Object -First 1
    if ($vsDevCmd) {
        $lines = & $env:ComSpec /d /s /c "`"`"$vsDevCmd`" -no_logo -arch=x64 -host_arch=x64 >nul && set`""
        if ($LASTEXITCODE -ne 0) { throw '初始化 Visual Studio 开发环境失败。' }
        foreach ($line in $lines) {
            $eq = $line.IndexOf('=')
            if ($eq -gt 0) {
                [Environment]::SetEnvironmentVariable($line.Substring(0, $eq), $line.Substring($eq + 1), 'Process')
            }
        }
    }
}

# 某些精简构建环境没有注册标准 Windows SDK 库；仅在 LIB 缺少 kernel32.lib/ucrt.lib 时，
# 依次使用环境变量 VMFERRY_WINDOWS_SDK_LIB_DIR 或标准 Windows Kits 安装目录（不写死本机路径）。
if (-not (Test-MsvcLibraries)) {
    $sdkRoots = @()
    if ($env:VMFERRY_WINDOWS_SDK_LIB_DIR) { $sdkRoots += $env:VMFERRY_WINDOWS_SDK_LIB_DIR }
    $kitsLibRoots = @()
    if (${env:ProgramFiles(x86)}) { $kitsLibRoots += (Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\Lib') }
    if ($env:ProgramFiles) { $kitsLibRoots += (Join-Path $env:ProgramFiles 'Windows Kits\10\Lib') }
    foreach ($kitsLibRoot in $kitsLibRoots) {
        if (Test-Path -LiteralPath $kitsLibRoot -PathType Container) {
            $sdkRoots += @(Get-ChildItem -LiteralPath $kitsLibRoot -Directory -ErrorAction SilentlyContinue | Sort-Object Name -Descending | Select-Object -ExpandProperty FullName)
        }
    }
    foreach ($sdkRoot in $sdkRoots) {
        if (-not $sdkRoot) { continue }
        $um = Join-Path $sdkRoot 'um\x64'
        $ucrt = Join-Path $sdkRoot 'ucrt\x64'
        if ((Test-Path -LiteralPath (Join-Path $um 'kernel32.lib') -PathType Leaf) -and
            (Test-Path -LiteralPath (Join-Path $ucrt 'ucrt.lib') -PathType Leaf)) {
            $env:LIB = "$env:LIB;$um;$ucrt"
            break
        }
    }
}

if (-not (Test-MsvcLibraries)) {
    throw 'MSVC 链接环境不完整：需要 link.exe、kernel32.lib 与 ucrt.lib。请安装 Visual Studio Build Tools 与 Windows SDK，或设置 VMFERRY_WINDOWS_SDK_LIB_DIR 指向包含 um\x64 与 ucrt\x64 的 SDK c 目录。'
}

Push-Location -LiteralPath $projectRoot
try {
    if ($TestRoot) {
        [void][IO.Directory]::CreateDirectory($TestRoot)
        $env:VMFERRY_TEST_ROOT = $TestRoot
    }
    if (-not $SkipTests) {
        & $cargo test --locked -- --test-threads=1
        if ($LASTEXITCODE -ne 0) { throw 'Cargo 测试失败，未生成分发产物。' }
    }
    & $cargo build --locked --release --target x86_64-pc-windows-msvc
    if ($LASTEXITCODE -ne 0) { throw 'Release 构建失败。' }

    $releaseDir = Join-Path $projectRoot 'target\x86_64-pc-windows-msvc\release'
    $dist = Join-Path $projectRoot 'dist'
    [void][IO.Directory]::CreateDirectory($dist)
    $copies = @(
        @{ Source = (Join-Path $releaseDir 'vmferry-host.exe'); Relative = 'vmferry-host.exe' },
        @{ Source = (Join-Path $releaseDir 'vmferry-guest.exe'); Relative = 'vmferry-guest.exe' },
        @{ Source = (Join-Path $releaseDir 'vmferry-gui.exe'); Relative = 'vmferry-gui.exe' },
        @{ Source = (Join-Path $projectRoot 'README.md'); Relative = 'README.md' }
    )
    foreach ($script in @('build.ps1', 'host-firewall.ps1', 'guest-autostart.ps1')) {
        $copies += @{ Source = (Join-Path $projectRoot "scripts\$script"); Relative = "scripts\$script" }
    }
    $docsDir = Join-Path $projectRoot 'docs'
    if (Test-Path -LiteralPath $docsDir -PathType Container) {
        foreach ($doc in @(Get-ChildItem -LiteralPath $docsDir -File)) {
            $copies += @{ Source = $doc.FullName; Relative = "docs\$($doc.Name)" }
        }
    }
    foreach ($item in $copies) {
        if (-not (Test-Path -LiteralPath $item.Source -PathType Leaf)) {
            throw "打包所需文件缺失：$($item.Source)"
        }
        $target = Join-Path $dist $item.Relative
        [void][IO.Directory]::CreateDirectory((Split-Path -Parent $target))
        Copy-Item -LiteralPath $item.Source -Destination $target -Force
    }

    $hostVersion = & (Join-Path $dist 'vmferry-host.exe') --version
    if ($LASTEXITCODE -ne 0 -or $hostVersion -notmatch '^vmferry-host \d') { throw 'vmferry-host.exe 版本自检失败。' }
    $guestVersion = & (Join-Path $dist 'vmferry-guest.exe') --version
    if ($LASTEXITCODE -ne 0 -or $guestVersion -notmatch '^vmferry-guest \d') { throw 'vmferry-guest.exe 版本自检失败。' }

    $hashPath = Join-Path $dist 'SHA256SUMS.txt'
    if (Test-Path -LiteralPath $hashPath -PathType Leaf) { Remove-Item -LiteralPath $hashPath -Force }
    $files = @(Get-ChildItem -LiteralPath $dist -File -Recurse | Where-Object { $_.FullName -ne $hashPath } | Sort-Object FullName)
    $lines = foreach ($file in $files) {
        $relative = $file.FullName.Substring($dist.Length + 1).Replace('\', '/')
        $hash = (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
        "$hash  $relative"
    }
    [IO.File]::WriteAllText($hashPath, ($lines -join "`n") + "`n", [Text.UTF8Encoding]::new($false))
    Write-Output "分发目录：$dist"
    Get-ChildItem -LiteralPath $dist -File | Select-Object Name, Length | Format-Table -AutoSize | Out-String | Write-Output
    Write-Output 'SHA256SUMS.txt 已生成。'
}
finally {
    Pop-Location
}
