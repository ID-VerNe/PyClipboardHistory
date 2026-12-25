#requires -Version 7.0
<#
.SYNOPSIS
    构建 PyClipboardHistory 的 portable 可执行文件。

.DESCRIPTION
    在 rust/ 目录下执行 cargo release 构建，把 pyclip-app.exe 复制为
    dist/PyClipboardHistory.exe，并附带 app/assets/icon.png 与校验信息。

    - 产物目录每次执行都会重建，脚本可重复执行（幂等）；
    - 默认使用静态 CRT（-C target-feature=+crt-static），使 exe 不依赖
      VC++ 2015-2022 Redistributable，便于单文件分发；
    - 版本号默认取当前 UTC+8 时间戳（yyyy.MMdd.HHmmss），可用
      PYCLIP_RELEASE_VERSION 覆盖；自动发布由 .github/workflows/release.yml 完成；
    - Windows 图标与版本资源由 rust/app/build.rs 在编译期嵌入。

.EXAMPLE
    pwsh -File rust/scripts/package.ps1
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$rustRoot = Split-Path -Parent $PSScriptRoot
$distDir = Join-Path $rustRoot 'dist'
$exeSource = Join-Path $rustRoot 'target\release\pyclip-app.exe'
$exeDest = Join-Path $distDir 'PyClipboardHistory.exe'
$iconSource = Join-Path $rustRoot 'app\assets\icon.png'
$iconDest = Join-Path $distDir 'icon.png'

Write-Host "==> 清理产物目录: $distDir"
if (Test-Path -LiteralPath $distDir) {
    Remove-Item -LiteralPath $distDir -Recurse -Force
}
New-Item -ItemType Directory -Path $distDir | Out-Null

# 静态 CRT：不依赖目标机的 vcruntime140.dll。
$crtFlag = '-C target-feature=+crt-static'
$existing = $env:RUSTFLAGS
if ([string]::IsNullOrWhiteSpace($existing)) {
    $env:RUSTFLAGS = $crtFlag
}
elseif ($existing -notmatch 'crt-static') {
    $env:RUSTFLAGS = "$existing $crtFlag"
}
Write-Host "==> RUSTFLAGS=$env:RUSTFLAGS"

# 时间戳版本（yyyy.MMdd.HHmmss，中国标准时间 UTC+8）；可通过 PYCLIP_RELEASE_VERSION 覆盖以复现同一版本。
$buildVersion = if ([string]::IsNullOrWhiteSpace($env:PYCLIP_RELEASE_VERSION)) {
    [DateTime]::UtcNow.AddHours(8).ToString('yyyy.MMdd.HHmmss')
}
else {
    $env:PYCLIP_RELEASE_VERSION.Trim()
}
$env:PYCLIP_RELEASE_VERSION = $buildVersion
Write-Host "==> 版本: $buildVersion"

Write-Host '==> cargo clean -p pyclip-app（确保版本资源重新嵌入）'
Push-Location $rustRoot
try {
    cargo clean -p pyclip-app
}
finally {
    Pop-Location
}

Write-Host '==> cargo build --release -p pyclip-app'
Push-Location $rustRoot
try {
    cargo build --release -p pyclip-app
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build 失败，退出码 $LASTEXITCODE"
    }
}
finally {
    Pop-Location
}

if (-not (Test-Path -LiteralPath $exeSource)) {
    throw "未找到构建产物: $exeSource"
}

Copy-Item -LiteralPath $exeSource -Destination $exeDest -Force
if (Test-Path -LiteralPath $iconSource) {
    Copy-Item -LiteralPath $iconSource -Destination $iconDest -Force
}
else {
    Write-Warning "未找到图标文件 $iconSource，dist 中不附带 icon.png"
}

$item = Get-Item -LiteralPath $exeDest
$hash = (Get-FileHash -LiteralPath $exeDest -Algorithm SHA256).Hash
$sizeMb = [math]::Round($item.Length / 1MB, 2)

Write-Host ''
Write-Host "版本: $buildVersion"
Write-Host "打包完成: $exeDest"
Write-Host ("大小: {0:N0} 字节 ({1} MB)" -f $item.Length, $sizeMb)
Write-Host "SHA256: $hash"
