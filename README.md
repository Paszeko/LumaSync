# LumaSync

[![buycoffee.to](https://img.shields.io/badge/buycoffee.to-Postaw%20kaw%C4%99-00A862?style=flat-square&logo=buymeacoffee&logoColor=white)](https://buycoffee.to/paszeko)

**LumaSync** is a native, ultra-lightweight Windows 10/11 (x64) background utility written in Rust that synchronizes **Windows Dark/Light Mode**, **circadian blue-light reduction**, and **DDC/CI hardware monitor brightness** with real outdoor lighting and your sleep schedule.

---

## Highlights & Resource Budget
- **Tiny Single Binary:** `< 1 MB` self-contained `.exe` (no Electron, WebView2, Tauri, Qt, or `tokio`).
- **Minimal Footprint:** ~10 MB idle Working Set, ~0.0% idle CPU (100% event-driven Win32 message loop + kernel timers + parked worker threads).
- **Zero-Crash Design:** Network errors, monitor disconnects, HDR mode, or DDC/CI I2C timeouts never panic, stall the UI thread, or leak Win32 handles.

---

## 5 Core Pillars

1. **Offline-First Solar & Location Engine**
   - Full NOAA solar elevation, azimuth, sunrise, sunset, and civil twilight (`-6°`) calculator.
   - Configurable coordinates in `config.toml`, one-shot IP geolocation (`Detect Location (IP)` in the tray menu or `auto_detect = true`), and active location displayed directly in the tray menu.

2. **Real-Light Weather Modeling (Open-Meteo + IMGW-PIB)**
   - Uses **Open-Meteo** 48-hour irradiance & layered cloud forecasts (`shortwave_radiation`, `cloud_cover_low/mid/high`, `visibility`, WMO codes) cached for 48h on disk.
   - Automatically supplements with **IMGW-PIB** live Polish synoptic observations (nearest station matched via Haversine distance) to react quickly to sudden storms.
   - **Schmitt-Trigger Hysteresis:** Switches to Dark Mode if sun `<= 0°` OR daytime illuminance stays below `4,500 lx` for `10 min`; returns to Light Mode only above `8,000 lx` AND sun `> 2°`.

3. **Windows Theme & Wallpaper Control**
   - Writes `AppsUseLightTheme` and `SystemUsesLightTheme` in `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize` and broadcasts `WM_SETTINGCHANGE` (`"ImmersiveColorSet"`).
   - Optional Light/Dark desktop wallpaper switching via `SystemParametersInfoW`.

4. **Circadian Blue-Light Filter (16-bit Gamma LUT)**
   - Smooth cosine transitions across golden hour/twilight (`6500K -> 3600K`), pre-sleep DLMO (`3600K -> 2700K`), deep night (`2100K`), and dawn recovery (`6500K`), plus mild daytime warming (`5800K`) during weather-triggered Dark Mode.
   - Multiplies against each display's captured original calibration LUT (never blind linear overwrite), skips HDR displays (`DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO`), auto-pauses on fullscreen/D3D or excluded apps (e.g. `Photoshop.exe`), and restores original LUTs on exit, `WM_ENDSESSION`, or panic.

5. **Thread-Isolated Hardware Brightness (DDC/CI)**
   - Controls physical monitors via `dxva2.dll` VCP `0x10` on a dedicated coalescing `DdcWorker` thread with RAII `PHYSICAL_MONITOR` handle guards and `>= 50 ms` I2C spacing.
   - Supports **relative per-monitor brightness ranges** (`[min_brightness, max_brightness]` mapped as `0%–100%` of the daily curve) and one-click **`Use Current Brightness as Day Max (100%)`** calibration from the tray menu.
   - Handles `WM_DISPLAYCHANGE`, `WM_DEVICECHANGE` (`GUID_DEVINTERFACE_MONITOR`), `GUID_CONSOLE_DISPLAY_STATE` display wake, `WTS_SESSION_UNLOCK`, and `TaskbarCreated` (`explorer.exe` restart) via an 1800 ms debounced reconfiguration pipeline.

---

## Installation (Windows, macOS & Linux)

### Windows 10/11 (x64) — PowerShell
Installs `lumasync.exe` to `%LOCALAPPDATA%\LumaSync\`, adds a Start Menu shortcut, enables `Start with Windows`, and launches LumaSync:
```powershell
irm https://raw.githubusercontent.com/Paszeko/LumaSync/main/install.ps1 | iex
```
Uninstall:
```powershell
irm https://raw.githubusercontent.com/Paszeko/LumaSync/main/uninstall.ps1 | iex
```

### macOS (Apple Silicon & Intel) & Linux (x64) — Terminal
Installs `lumasync` to `~/.local/bin/lumasync`, configures autostart (`LaunchAgent` on macOS / `systemd --user` or XDG autostart on Linux), and starts LumaSync:
```bash
curl -fsSL https://raw.githubusercontent.com/Paszeko/LumaSync/main/install.sh | bash
```
Uninstall:
```bash
curl -fsSL https://raw.githubusercontent.com/Paszeko/LumaSync/main/uninstall.sh | bash
```

#### Platform Capabilities
| Feature | Windows 10/11 | macOS (arm64 / x64) | Linux (X11 / Wayland) |
|---|---|---|---|
| Dark / Light Theme | Native `HKCU` + `WM_SETTINGCHANGE` | Native AppleScript (`appearance preferences`) | GNOME (`gsettings`) & KDE (`plasma-apply-colorscheme`) |
| Circadian Blue Light | Native 16-bit GDI LUT + HDR bypass | Native `CoreGraphics` FFI (`CGSetDisplayTransferByFormula`) | Wayland (`hyprsunset` / `gammastep`) & X11 (`xrandr`) |
| Hardware Brightness | Native `dxva2.dll` VCP `0x10` | `m1ddc` / `ddcctl` / `brightness` (if installed) | `ddcutil` + `brightnessctl` / `/sys/class/backlight` |
| Autostart | `HKCU\...\Run` + System Tray UI | `LaunchAgent` (`com.paszeko.lumasync`) | `systemd --user` (`lumasync.service`) |

## Building from Source

Requires the Rust MSVC toolchain (`x86_64-pc-windows-msvc`):

```powershell
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

The standalone executable is output to `target\release\lumasync.exe`.

---

## Configuration & Calibration

On first launch, LumaSync generates `%APPDATA%\LumaSync\config.toml`. Malformed edits are preserved untouched while LumaSync falls back safely to defaults.

### Calibrating Monitor Brightness (`25%` as `100%` Day Max)
If your monitor is too bright at 85% (common on 250–400 nit IPS displays):
1. Set your preferred comfortable daytime brightness directly on the monitor OSD (e.g., `25%`).
2. Right-click the LumaSync tray icon → **`DDC/CI Brightness`** → **`Use Current Brightness as Day Max (100%)`**.
3. LumaSync saves a `[[ddc.monitors]]` profile keyed by your monitor's `DISPLAYCONFIG` ID and scales its daily curve proportionally between `min_brightness` (night) and `max_brightness` (sunny day).

### Files & Paths
- **Config:** `%APPDATA%\LumaSync\config.toml`
- **Weather / Location Caches:** `%LOCALAPPDATA%\LumaSync\weather_cache.json`, `imgw_station.json`, `location_cache.json`
- **Rotating Logs:** `%LOCALAPPDATA%\LumaSync\lumasync.log` (`max 2 × 1 MiB`)

---

## Troubleshooting
- **HDR Displays:** Active Windows HDR (`Advanced Color`) displays bypass `SetDeviceGammaRamp` and DDC brightness writes automatically (`HDR (DDC skipped)` in the tray menu).
- **Monitor shows `No DDC/CI`:** Enable **DDC/CI** in the monitor's OSD settings. Laptop internal `eDP` panels and some monitors/adapters do not expose VCP `0x10` and are skipped without error spam.

---

## Support / Wesprzyj projekt

If you find LumaSync useful, you can buy me a coffee:

<a href="https://buycoffee.to/paszeko" target="_blank">
  <img src="https://buycoffee.to/img/share-button-primary.png" alt="Postaw mi kawę na buycoffee.to" height="50">
</a>
