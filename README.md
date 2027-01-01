# LumaSync

[![buycoffee.to](https://img.shields.io/badge/buycoffee.to-Postaw%20kaw%C4%99-00A862?style=flat-square&logo=buymeacoffee&logoColor=white)](https://buycoffee.to/paszeko)

**LumaSync** is a native, ultra-lightweight Windows 10/11 (x64) background utility written in Rust that synchronizes **Windows Dark/Light Mode**, **circadian blue-light reduction**, and **DDC/CI hardware monitor brightness** with real outdoor lighting and your sleep schedule.

---

## Highlights & Resource Budget
- **Tiny Single Binary:** `< 1 MB` self-contained `.exe` (no Electron, WebView2, Tauri, Qt, or `tokio`).
- **Minimal Footprint:** ~10 MB idle Working Set, ~0.0% idle CPU (100% event-driven Win32 message loop + kernel timers + parked worker threads).
- **Zero-Crash Design:** Network errors, monitor disconnects, HDR mode, or DDC/CI I2C timeouts never panic, stall the UI thread, or leak Win32 handles.

---

## 6 Core Pillars

1. **Offline-First Solar & Location Engine**
   - Full NOAA solar elevation, azimuth, sunrise, sunset, and civil twilight (`-6°`) calculator.
   - Configurable coordinates in `config.toml`, non-blocking startup geolocation (`load_cached_location_sync` + background `Detect Location (IP)` via `auto_detect = true`), and active location + weather source status displayed directly in the tray menu.

2. **Real-Light Weather Modeling (Open-Meteo + IMGW-PIB)**
   - Uses **Open-Meteo** 48-hour irradiance & layered cloud forecasts (`shortwave_radiation_instant` eliminating the 30-min backward-average lag, `cloud_cover_low`, `visibility`, WMO codes; falls back to legacy `shortwave_radiation` if needed) cached for 48h on disk and **re-interpolated live on every tick** in RAM without extra network traffic.
   - Automatically supplements with **IMGW-PIB** live Polish synoptic observations (nearest station matched via Haversine distance, 75-min TTL + humidity guard), refreshed every **60 minutes during daylight** (`solar > -6°`) with wake-resilient UTC tracking and exponential retry backoff (`15s / 60s / 300s`).
   - **Schmitt-Trigger Hysteresis:** Switches to Dark Mode if sun `<= 0°` OR daytime illuminance stays below `4,500 lx` for `10 min`; returns to Light Mode only above `8,000 lx` AND sun `> 2°`.

3. **Windows Theme & Wallpaper Control**
   - Writes `AppsUseLightTheme` and `SystemUsesLightTheme` in `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize` and broadcasts `WM_SETTINGCHANGE` (`"ImmersiveColorSet"`).
   - Optional Light/Dark desktop wallpaper switching via `SystemParametersInfoW` (including re-applying immediately on `Reload config.toml`).

4. **Circadian Blue-Light Filter (16-bit Gamma LUT)**
   - Smooth cosine transitions across golden hour/twilight (`6° -> -6°`, `6500K -> 3600K`) with sunset-continuous overcast and Light Room curves (zero upward Kelvin jumps), continuous **3-hour pre-sleep DLMO ramp** (Brown et al. 2022 / CIE TN 015:2023) to `2700K`, deep night (`2100K`), and dawn recovery (`6500K`), plus mild daytime warming (`5800K`) during weather-triggered Dark Mode.
   - Runs **Per-Monitor DPI Awareness V2** with an anti-aliased native-`SM_CXSMICON` tray icon, per-monitor live telemetry rows, **Windows Night Light conflict warning** (1-click link to disable), multiplies against each display's captured original calibration LUT keyed by `stable_id`, skips HDR displays (`DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO` — restoring original LUTs on `SDR -> HDR`), pre-clamps to a Planckian-preserving `3300K` fallback on stock Windows GDI, supports **multi-point per-monitor auto-pause** (`per_monitor = true`, center + 20% + 80% probing with focused-monitor fallback and `unpause_delay_secs = 8` cooldown), and restores original LUTs immediately on exit, `WM_ENDSESSION`, or panic.

5. **Thread-Isolated Hardware Brightness (DDC/CI) & Opt-In Software Dimming**
   - Controls physical monitors via `dxva2.dll` VCP `0x10` on a dedicated coalescing `DdcWorker` thread with RAII `PHYSICAL_MONITOR` handle guards, automatic retry on transient I2C/OSD glitches (e.g. `err 0x1f`) plus background self-healing `RetryPending` ticks, and `>= 50 ms` I2C spacing.
   - Uses a **$C^1$-continuous sunset brightness curve** with gentle severe-storm dimming (`< 2,000 lx`), **relative per-monitor brightness ranges** (`[min_brightness, max_brightness]` mapped as `0%–100%` of the daily curve), an **adaptive `1%` deadband** for narrow calibrated ranges (`<= 30%` span, e.g. bright HDR monitors), and one-click **`Use Current Brightness as Day Max (100%)`** and **`Use Current Brightness as Night Min (0%)`** calibration from the tray menu.
   - Optional **`Software Dimming for Non-DDC Monitors`** (`ddc.software_dim_unsupported`, default `false`) applies safe GDI LUT dimming (`software_dim_min = 0.60`, respecting stock GDI channel floors) to monitors without DDC/CI.
   - Handles `WM_DISPLAYCHANGE`, `WM_DEVICECHANGE` (`GUID_DEVINTERFACE_MONITOR`), `GUID_CONSOLE_DISPLAY_STATE` display wake, `WTS_SESSION_UNLOCK`, and `TaskbarCreated` (`explorer.exe` restart) via an 1800 ms debounced reconfiguration pipeline.

6. **Light Room Mode (Evening/Night Ceiling Light Switch)**
   - Toggle instantly via the **tray icon** (which switches dynamically to a glowing lamp indicator when lit) or the configurable global hotkey (**`Ctrl+Alt+L`** by default, set `hotkey = ""` to disable):
     - **`Dark Room (Off)`**: Default dark-room circadian schedule (`3600K -> 2700K -> 2100K`, low DDC).
     - **`Warm Light (2700–3000K)`**: Harmonizes screen to **`3800K -> 3300K`** (100% stock GDI-safe, ~56–68% melanopic reduction) and lifts DDC brightness factor (`0.50 -> 0.42`) to compensate for LUT luminance loss and avoid dim-screen eye strain (~3:1 surround ratio, ISO 9241-303). Keeps Dark Mode by default (configurable via `warm_theme`).
     - **`Neutral Light (3500–4500K)`**: Harmonizes screen to **`4800K -> 4200K`** (~35–48% melanopic reduction) with DDC factor `0.65 -> 0.55` and Light Mode (`neutral_theme = "force_light"`, Piepenbrock et al. 2014).
   - Optional automatic **Evening Schedule** (`schedule_enabled = false`, `schedule_start = "17:00"`, `schedule_end = "23:00"` — toggleable from `Room Lighting` submenu; manual clicks always take priority until the next boundary), auto-reset at dawn (`auto_reset_at_dawn = true`), and sunny-day priority.

---

## Installation (Windows, macOS & Linux)

### Windows 10/11 (x64) — PowerShell
Atomically downloads and verifies `lumasync.exe` before updating `%LOCALAPPDATA%\LumaSync\`, adds a Start Menu shortcut, enables `Start with Windows`, and launches LumaSync:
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
| Circadian Blue Light | Native 16-bit GDI LUT + HDR bypass | Native `CoreGraphics` FFI (`CGSetDisplayTransferByFormula`) | Wayland (`hyprsunset` / `gammastep`) & X11 (`sct` / `redshift` / `xrandr`) |
| Hardware Brightness | Native `dxva2.dll` VCP `0x10` | `m1ddc` / `ddcctl` / `brightness` (if installed) | `ddcutil` + `brightnessctl` / `/sys/class/backlight` |
| Light Room Mode | Tray toggle + `Ctrl+Alt+L` + schedule | `config.toml` (`[room_light]`) + `SIGHUP` | `config.toml` (`[room_light]`) + `SIGHUP` |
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

### Calibrating Monitor Brightness (`Day Max` & `Night Min`)
If your monitor is too bright at 85% (common on 250–400 nit IPS displays):
1. Set your preferred comfortable daytime brightness directly on the monitor OSD (e.g., `25%`) and click Tray → **`DDC/CI Brightness`** → **`Use Current Brightness as Day Max (100%)`**.
2. Optionally, at night set your preferred minimum night brightness on the OSD (e.g., `5%`) and click **`Use Current Brightness as Night Min (0%)`**.
3. LumaSync atomically saves your `[[ddc.monitors]]` profile keyed by your monitor's `DISPLAYCONFIG` ID (preserving the companion bound and `offset`) and scales its daily curve proportionally between `min_brightness` and `max_brightness`.

### Files & Paths
- **Config:** `%APPDATA%\LumaSync\config.toml` (also reachable via Tray → **`Open config.toml`**)
- **Weather / Location Caches:** `%LOCALAPPDATA%\LumaSync\weather_cache.json`, `imgw_station.json`, `location_cache.json`
- **Rotating Logs:** `%LOCALAPPDATA%\LumaSync\lumasync.log` (`max 2 × 1 MiB`, reachable via Tray → **`Open lumasync.log`**)

---

## Troubleshooting
- **Tray shows `(cap 3300K)` at night:** Stock Windows `SetDeviceGammaRamp` rejects LUT channels `< 0.50`, so LumaSync safely stays at `3300K` on the Planckian curve (avoiding a pink cast). To unlock deep `2100K–2700K` in dark rooms, use Tray → **`Blue Light`** → **`Unlock Full Warm Range (<3300K, Admin)...`** (sets `HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\ICM\GdiICMGammaRange = 256`), then sign out and back in.
- **HDR Displays:** Active Windows HDR (`Advanced Color`) displays bypass `SetDeviceGammaRamp` (original LUTs restored on transition) and DDC brightness writes automatically (`HDR (DDC skipped)` in the tray menu).
- **Monitor shows `No DDC/CI`:** Enable **DDC/CI** in the monitor's OSD settings. Laptop internal `eDP` panels and some monitors/adapters do not expose VCP `0x10` and are skipped without error spam.

---

## Support / Wesprzyj projekt

If you find LumaSync useful, you can buy me a coffee:

<a href="https://buycoffee.to/paszeko" target="_blank">
  <img src="https://buycoffee.to/img/share-button-primary.png" alt="Postaw mi kawę na buycoffee.to" height="50">
</a>
