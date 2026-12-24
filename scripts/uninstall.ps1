#requires -Version 5.1
<#
.SYNOPSIS
    卸载 ThinkPad X12 Fn/Ctrl 互换驱动与托盘程序。
.DESCRIPTION
    需要管理员权限。停止并删除内核服务，移除驱动文件、托盘程序、开机自启项与安装目录。
#>
[CmdletBinding()]
param(
    [string]$InstallDir = (Join-Path $env:ProgramFiles 'ThinkpadFnCtrl')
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
$DriverPath = Join-Path $env:SystemRoot "System32\drivers\$ServiceName.sys"
$RunKey = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Run'

Write-Host '==> 退出托盘程序'
Get-Process -Name 'ThinkpadFnCtrlTray' -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 300

Write-Host '==> 移除开机自启'
if (Test-Path -LiteralPath $RunKey) {
    Remove-ItemProperty -LiteralPath $RunKey -Name 'ThinkpadFnCtrlTray' -ErrorAction SilentlyContinue
}

Write-Host '==> 停止并删除驱动服务'
$service = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
if ($service) {
    if ($service.Status -ne 'Stopped') {
        & sc.exe stop $ServiceName | Out-Null
        Start-Sleep -Seconds 1
    }
    & sc.exe delete $ServiceName | Out-Null
    Start-Sleep -Milliseconds 500
}

Write-Host '==> 删除驱动文件'
if (Test-Path -LiteralPath $DriverPath) {
    Remove-Item -LiteralPath $DriverPath -Force
}

Write-Host '==> 删除托盘程序目录'
if (Test-Path -LiteralPath $InstallDir) {
    # 只删除本程序自己的目录；若用户把安装目录指向别处且非空，也仅删除已知文件。
    $known = @('ThinkpadFnCtrlTray.exe', 'README.md', 'SIGNING.md', 'install.ps1', 'uninstall.ps1')
    foreach ($name in $known) {
        $p = Join-Path $InstallDir $name
        if (Test-Path -LiteralPath $p) {
            Remove-Item -LiteralPath $p -Force -ErrorAction SilentlyContinue
        }
    }
    $remaining = Get-ChildItem -LiteralPath $InstallDir -Force -ErrorAction SilentlyContinue
    if (-not $remaining) {
        Remove-Item -LiteralPath $InstallDir -Force -ErrorAction SilentlyContinue
    }
}

Write-Host '卸载完成。若曾开启 testsigning，可自行执行: bcdedit /set testsigning off 并重启。' -ForegroundColor Green
