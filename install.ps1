# LumaSync Windows 10/11 One-Click Installer
# Usage:
#   irm https://raw.githubusercontent.com/Paszeko/LumaSync/main/install.ps1 | iex
# Or run locally inside a cloned repository:
#   powershell -ExecutionPolicy Bypass -File .\install.ps1

$ErrorActionPreference = "Stop"

$repo = "Paszeko/LumaSync"
$installDir = Join-Path $env:LOCALAPPDATA "LumaSync"
$exePath = Join-Path $installDir "lumasync.exe"
$startMenuShortcut = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\LumaSync.lnk"
$runKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"

Write-Host "Installing LumaSync to $installDir ..." -ForegroundColor Cyan
New-Item -ItemType Directory -Force -Path $installDir | Out-Null

# Stage new binary into a temp file BEFORE closing the running instance so failed downloads
# never leave the user without a working executable.
$tmpExe = "$exePath.tmp"
if (Test-Path $tmpExe) {
    Remove-Item -Path $tmpExe -Force -ErrorAction SilentlyContinue
}
$localRelease = if ($PSScriptRoot) { Join-Path $PSScriptRoot "target\release\lumasync.exe" } else { "" }
if ($localRelease -and (Test-Path $localRelease)) {
    Write-Host "Using local build: $localRelease"
    Copy-Item -Path $localRelease -Destination $tmpExe -Force
} else {
    $downloadUrl = "https://github.com/$repo/releases/latest/download/lumasync.exe"
    Write-Host "Downloading latest release from $downloadUrl ..."
    Invoke-WebRequest -Uri $downloadUrl -OutFile $tmpExe -UseBasicParsing
}

if (-not ((Test-Path $tmpExe) -and ((Get-Item $tmpExe).Length -gt 100KB))) {
    if (Test-Path $tmpExe) {
        Remove-Item -Path $tmpExe -Force -ErrorAction SilentlyContinue
    }
    throw "Downloaded LumaSync binary is missing or invalid; existing installation was left untouched."
}

# Gracefully close any running instance so gamma LUTs restore cleanly
try {
    Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public class LumaSyncCloser {
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    public static extern IntPtr FindWindow(string lpClassName, string lpWindowName);
    [DllImport("user32.dll")]
    public static extern bool PostMessage(IntPtr hWnd, uint Msg, IntPtr wParam, IntPtr lParam);
}
"@ -ErrorAction SilentlyContinue
    $hwnd = [LumaSyncCloser]::FindWindow("LumaSyncEventWindowClass", "LumaSync")
    if ($hwnd -ne [IntPtr]::Zero) {
        [LumaSyncCloser]::PostMessage($hwnd, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) | Out-Null
        Start-Sleep -Milliseconds 900
    }
} catch {}

Get-Process -Name "lumasync" -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
Start-Sleep -Milliseconds 250

Move-Item -Path $tmpExe -Destination $exePath -Force

# Register per-user autostart (no admin required)
Set-ItemProperty -Path $runKey -Name "LumaSync" -Value "`"$exePath`""

# Create Start Menu shortcut
$wsh = New-Object -ComObject WScript.Shell
$sc = $wsh.CreateShortcut($startMenuShortcut)
$sc.TargetPath = $exePath
$sc.WorkingDirectory = $installDir
$sc.Description = "LumaSync - Solar/Weather Dark-Light Mode, Circadian Filter & DDC/CI Brightness"
$sc.Save()

Write-Host "Starting LumaSync..." -ForegroundColor Green
Start-Process -FilePath $exePath

Write-Host ""
Write-Host "LumaSync installed successfully!" -ForegroundColor Green
Write-Host "  Binary:    $exePath"
Write-Host "  Config:    $env:APPDATA\LumaSync\config.toml"
Write-Host "  Logs:      $env:LOCALAPPDATA\LumaSync\lumasync.log"
Write-Host "  Autostart: Enabled (HKCU Run)"
Write-Host ""
Write-Host "Tips:" -ForegroundColor Cyan
Write-Host "  - Click the tray icon -> Light Room Mode when working under a ceiling lamp (Warm / Neutral)."
Write-Host "  - For deep night (<3300K) on stock Windows, use Tray -> Blue Light -> Unlock Full Warm Range (Admin)..."
