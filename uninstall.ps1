# LumaSync Windows 10/11 Uninstaller
# Usage:
#   irm https://raw.githubusercontent.com/Paszeko/LumaSync/main/uninstall.ps1 | iex

$ErrorActionPreference = "SilentlyContinue"

$installDir = Join-Path $env:LOCALAPPDATA "LumaSync"
$exePath = Join-Path $installDir "lumasync.exe"
$startMenuShortcut = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\LumaSync.lnk"
$runKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"

Write-Host "Stopping LumaSync..." -ForegroundColor Cyan
try {
    Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public class LumaSyncUninstCloser {
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    public static extern IntPtr FindWindow(string lpClassName, string lpWindowName);
    [DllImport("user32.dll")]
    public static extern bool PostMessage(IntPtr hWnd, uint Msg, IntPtr wParam, IntPtr lParam);
}
"@
    $hwnd = [LumaSyncUninstCloser]::FindWindow("LumaSyncEventWindowClass", "LumaSync")
    if ($hwnd -ne [IntPtr]::Zero) {
        [LumaSyncUninstCloser]::PostMessage($hwnd, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) | Out-Null
        Start-Sleep -Milliseconds 900
    }
} catch {}

Get-Process -Name "lumasync" | Stop-Process -Force
Start-Sleep -Milliseconds 250

Remove-ItemProperty -Path $runKey -Name "LumaSync"
if (Test-Path $startMenuShortcut) { Remove-Item -Path $startMenuShortcut -Force }
if (Test-Path $exePath) { Remove-Item -Path $exePath -Force }

Write-Host "LumaSync uninstalled (autostart and binary removed)." -ForegroundColor Green
Write-Host "Your config was preserved at: $env:APPDATA\LumaSync\config.toml"
