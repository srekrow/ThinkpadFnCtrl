#requires -Version 5.1
<#
.SYNOPSIS
    安装 ThinkPad X12 Detachable Fn/Ctrl 互换驱动与托盘程序。

.DESCRIPTION
    需要管理员权限。把 ThinkpadFnCtrl.sys 复制到 System32\drivers，
    注册为内核服务（自动启动），复制并启动托盘程序 ThinkpadFnCtrlTray.exe。

    驱动必须已签名（见 SIGNING.md）；本脚本不修改签名设置、不自动开启测试模式。

.PARAMETER InstallDir
    托盘程序安装目录，默认 %ProgramFiles%\ThinkpadFnCtrl。

.PARAMETER NoStart
    只安装文件和注册服务，不立即启动托盘程序。

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File .\install.ps1
#>
[CmdletBinding()]
param(
    [string]$InstallDir = (Join-Path $env:ProgramFiles 'ThinkpadFnCtrl'),
    [switch]$NoStart
)

$ErrorActionPreference = 'Stop'

function Test-IsAdmin {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($identity)
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

if (-not (Test-IsAdmin)) {
    Write-Host '需要管理员权限。请右键「以管理员身份运行」PowerShell 后重新执行本脚本。' -ForegroundColor Red
    exit 1
}

$ServiceName = 'ThinkpadFnCtrl'
$SourceDir = $PSScriptRoot
$SourceSys = Join-Path $SourceDir 'ThinkpadFnCtrl.sys'
$SourceExe = Join-Path $SourceDir 'ThinkpadFnCtrlTray.exe'
$DriverPath = Join-Path $env:SystemRoot "System32\drivers\$ServiceName.sys"
$ParametersKey = "HKLM:\SYSTEM\CurrentControlSet\Services\$ServiceName\Parameters"
$RunKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Run'

foreach ($file in @($SourceSys, $SourceExe)) {
    if (-not (Test-Path -LiteralPath $file)) {
        Write-Host "缺少文件: $file" -ForegroundColor Red
        Write-Host '请在完整解压后的目录中运行本脚本（需要 ThinkpadFnCtrl.sys 与 ThinkpadFnCtrlTray.exe 位于脚本同目录）。'
        exit 1
    }
}

Write-Host '==> 停止已有托盘程序'
Get-Process -Name 'ThinkpadFnCtrlTray' -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 300

Write-Host '==> 复制驱动到 System32\drivers'
$existing = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
if ($existing -and $existing.Status -ne 'Stopped') {
    & sc.exe stop $ServiceName | Out-Null
    Start-Sleep -Seconds 1
}
New-Item -ItemType Directory -Force -Path (Split-Path -Parent $DriverPath) | Out-Null
Copy-Item -LiteralPath $SourceSys -Destination $DriverPath -Force

Write-Host '==> 安装托盘程序到安装目录'
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
$TargetExe = Join-Path $InstallDir 'ThinkpadFnCtrlTray.exe'
Get-Process -Name 'ThinkpadFnCtrlTray' -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 300
Copy-Item -LiteralPath $SourceExe -Destination $TargetExe -Force
foreach ($extra in @('README.md', 'SIGNING.md', 'uninstall.ps1')) {
    $src = Join-Path $SourceDir $extra
    if (Test-Path -LiteralPath $src) {
        Copy-Item -LiteralPath $src -Destination (Join-Path $InstallDir $extra) -Force
    }
}

Write-Host '==> 注册内核服务'
$service = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
$binPath = "System32\drivers\$ServiceName.sys"
if ($service) {
    & sc.exe config $ServiceName type= kernel start= auto binPath= $binPath DisplayName= 'ThinkPad X12 Fn/Ctrl Swap Driver' | Out-Null
} else {
    & sc.exe create $ServiceName type= kernel start= auto binPath= $binPath DisplayName= 'ThinkPad X12 Fn/Ctrl Swap Driver' | Out-Null
}
if ($LASTEXITCODE -ne 0) {
    Write-Host "注册服务失败（sc.exe 退出码 $LASTEXITCODE）。" -ForegroundColor Red
    exit 1
}

# 保留已有设置，仅在不存在时写入默认值。
if (-not (Test-Path -LiteralPath $ParametersKey)) {
    New-Item -Path $ParametersKey -Force | Out-Null
}
$current = Get-ItemProperty -LiteralPath $ParametersKey -Name 'SwapEnabled' -ErrorAction SilentlyContinue
if ($null -eq $current) {
    New-ItemProperty -LiteralPath $ParametersKey -Name 'SwapEnabled' -PropertyType DWord -Value 0 -Force | Out-Null
}
# 桌面程序需要能读取/写入 HKLM Run 与 Parameters 已由 SYSTEM 驱动完成；托盘不直接访问注册表。

Write-Host '==> 启动驱动服务'
$startOutput = & sc.exe start $ServiceName 2>&1
$startCode = $LASTEXITCODE
$startOutput | ForEach-Object { Write-Host "    $_" }
if ($startCode -ne 0) {
    Write-Host ''
    Write-Host "驱动启动失败（sc.exe 退出码 $startCode）。" -ForegroundColor Yellow
    Write-Host '最常见原因：ThinkpadFnCtrl.sys 尚未签名，或签名不受本机信任。' -ForegroundColor Yellow
    Write-Host '请先按 SIGNING.md 完成签名（个人测试机可用 testsigning），然后重新运行本脚本。' -ForegroundColor Yellow
    Write-Host '托盘程序仍会安装，但会显示「驱动未运行」，直到驱动成功启动。' -ForegroundColor Yellow
}

Write-Host '==> 注册托盘程序开机自启'
Set-ItemProperty -LiteralPath $RunKey -Name 'ThinkpadFnCtrlTray' -Value ('"' + $TargetExe + '"') -Force

if (-not $NoStart) {
    Write-Host '==> 启动托盘程序'
    Start-Process -FilePath $TargetExe | Out-Null
}

Write-Host ''
if ($startCode -eq 0) {
    Write-Host '安装完成：驱动已启动，托盘图标已运行。右键托盘图标可切换 Fn / Ctrl 互换。' -ForegroundColor Green
    exit 0
} else {
    Write-Host '文件和自启动已安装，但驱动未能启动，请看上方提示。' -ForegroundColor Yellow
    exit 1
}
