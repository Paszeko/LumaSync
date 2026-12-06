# LumaSync — Architecture & Implementation Plan

## 1. Overview & Resource Budget
**LumaSync** is a native, ultra-lightweight Windows 10/11 x64 (MSVC) background utility running in the System Tray. It coordinates three pillars:
1. **Solar + Real-Outdoor-Lighting Theme Control:** Switches Windows Apps & Shell Dark/Light Mode (plus optional wallpaper) using offline NOAA solar elevation combined with **Open-Meteo** irradiance/cloud forecasts and **IMGW-PIB** live Polish synoptic observations, protected by Schmitt-trigger hysteresis and debouncing.
2. **Circadian Blue-Light Reduction:** Applies calibrated 16-bit per-monitor gamma LUTs (`SetDeviceGammaRamp`) multiplied against each display's captured original calibration curve, skipping active HDR displays (`DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO`), auto-pausing for fullscreen/D3D or excluded color-critical apps, and guaranteeing original LUT restoration on exit, session end, or panic.
3. **Crash-Proof Hardware Brightness (DDC/CI):** Controls supported monitors via native `dxva2.dll` VCP `0x10` (Luminance) on an isolated, coalescing `DdcWorker` thread with RAII handle guards, per-monitor profiles keyed by stable `DISPLAYCONFIG` device paths, and a debounced hot-plug/wake/input-switch reconfiguration pipeline.

### Non-Functional Targets
- **Idle RAM (Working Set):** < 8–12 MB
- **Idle CPU:** ~0.0% (100% event-driven Win32 message loop + OS timers + parked worker threads)
- **No Heavy Runtimes:** No Electron, Tauri, WebView2, Qt, or `tokio`
- **Release Profile:** `opt-level = "s"`, `lto = "fat"`, `codegen-units = 1`, `strip = true`, `panic = "unwind"` (required so `std::panic::set_hook` restores original monitor gamma LUTs)

---

## 2. Crate Selection & Rationale

| Crate | Version | Features | Rationale |
|---|---|---|---|
| `windows-sys` | `0.101` | Minimal Win32 subset (`Devices_Display`, `Foundation`, `Graphics_Gdi`, `Networking_WinHttp`, `System_LibraryLoader`, `System_Power`, `System_ProcessStatus`, `System_Registry`, `System_RemoteDesktop`, `System_Threading`, `UI_ColorSystem`, `UI_Shell`, `UI_WindowsAndMessaging`) | Zero-overhead raw Win32 FFI for GDI, ColorSystem, Display/DDC, Shell/Tray, Registry, Power, WTS, WinHTTP, and ToolHelp. |
| `serde` | `1.0` | `["derive"]` | Zero-cost serialization for `config.toml`, API JSON, and disk caches. |
| `serde_json` | `1.0` | default | Parsing Open-Meteo & IMGW-PIB JSON responses and cache files. |
| `toml` | `1.2` | default | Parsing and auto-generating `%APPDATA%\LumaSync\config.toml`. |
| `chrono` | `0.4` | `default-features = false`, `["clock", "std", "serde"]` | UTC/local timestamps, `NaiveTime` sleep/wake windows, ISO-8601 forecast matching. |
| `log` | `0.4` | default | Lightweight logging facade paired with a custom 2 × 1 MB rotating file logger. |

**HTTP Transport Choice:** Native Win32 `WinHTTP` (`Win32_Networking_WinHttp`) wrapped behind `trait HttpClient` instead of `ureq` + `rustls`. This eliminates external TLS/crypto/root-cert crates, cuts binary size and idle RAM, and automatically inherits Windows Schannel TLS 1.2/1.3, OS certificate stores, and system proxy settings.

---

## 3. Repository Layout & Trait Boundaries

```text
src/
├── main.rs                    # Entry point, single-instance mutex, panic hook, Win32 message loop
├── logging.rs                 # 2 × 1 MB rotating file logger (%LOCALAPPDATA%\LumaSync\lumasync.log)
├── config.rs                  # TOML config schema, %APPDATA% load/save, malformed-file recovery
├── solar.rs                   # Offline NOAA solar elevation, azimuth, sunrise, sunset, civil twilight
├── engine.rs                  # Pure state machine: theme hysteresis, Kelvin curve, DDC brightness curve
├── weather/
│   ├── mod.rs                 # WeatherProvider & HttpClient traits, 24–48h disk/RAM cache, lux estimator
│   ├── http.rs                # Win32 WinHTTP sync client (RAII handles, strict timeouts)
│   ├── open_meteo.rs          # Open-Meteo 48h hourly forecast client & parser + one-shot IP geolocation
│   └── imgw.rs                # IMGW-PIB Synop client, Haversine nearest-station matcher & cache
└── win32/
    ├── mod.rs                 # Shared Win32 helpers (UTF-16, LastError, WM_APP_* IDs)
    ├── theme.rs               # Registry Personalize writes, WM_SETTINGCHANGE broadcast, wallpaper
    ├── display_topology.rs    # EnumDisplayMonitors + QueryDisplayConfig, stable IDs, HDR check
    ├── gamma.rs               # Planckian Kelvin->RGB, 16-bit LUT multiply, SetDeviceGammaRamp, restore
    ├── ddc.rs                 # RAII PhysicalMonitor, raw VCP 0x10 probe/scale, coalescing DdcWorker
    ├── events.rs              # Hidden top-level HWND, hot-plug/power/WTS listeners, debounce timer, auto-pause
    ├── tray.rs                # Shell_NotifyIconW telemetry tooltip & context menu
    └── autostart.rs           # HKCU\...\Run registry toggle
```

Pure domain logic (`solar`, `weather` parsing/lux, `engine`, `config`) is 100% OS-independent and unit-tested via `HttpClient`, `WeatherProvider`, `GammaBackend`, and `BrightnessBackend` traits.

---

## 4. Mathematical Models

### 4.1 Solar Position (`src/solar.rs` — Offline NOAA)
- Julian Century $T = (\text{JD} - 2451545.0) / 36525.0$.
- Geometric mean longitude $L_0$, mean anomaly $M$, equation of center $C$, apparent longitude $\lambda_{\text{app}}$, obliquity $\varepsilon$, solar declination $\delta$, and Equation of Time ($\text{EoT}$).
- True Solar Time $\text{TST} = (\text{UTC\_min} + \text{EoT} + 4\lambda) \bmod 1440$, hour angle $H = \text{TST}/4 - 180^\circ$.
- Solar elevation $\sin\alpha_0 = \sin\phi\sin\delta + \cos\phi\cos\delta\cos H$ with NOAA atmospheric refraction adjustment for $\alpha_0 > -0.575^\circ$.
- Sunrise/sunset ($\alpha = -0.833^\circ$) and civil twilight ($\alpha = -6^\circ$) return `Option<DateTime<Utc>>` to represent polar day/night cleanly.

### 4.2 Outdoor Illuminance Estimator (`src/weather/mod.rs`)
$$E_{\text{lux}} = (G \times 115.0) \times k_{\text{low}} \times k_{\text{vis}} \times k_{\text{wmo}} \times k_{\text{imgw}}$$
- $G$: `shortwave_radiation` (GHI in $\text{W/m}^2$).
- $k_{\text{low}} = 1.0 - 0.25 \cdot \max(0, (\text{cloud\_cover\_low} - 70)/30)$.
- $k_{\text{vis}} = \text{clamp}(0.65 + 0.35 \cdot (\text{visibility}/2000), 0.65, 1.0)$.
- $k_{\text{wmo}}$: clear/partly cloudy `0..=3` → `1.0`; fog/drizzle `45..=57` → `0.85`; rain/snow `61..=77, 80..=86` → `0.72`; thunderstorm `95..=99` → `0.50`; other → `0.90`.
- $k_{\text{imgw}}$ (Poland bbox `49.0..=55.0N`, `14.0..=24.2E`): nearest synoptic station via Haversine distance; applies `0.65` attenuation when live observations indicate active heavy rain/storm while hourly forecast lags.
- Offline clear-sky fallback: $E_{\text{offline}}(\alpha) = 120000 \cdot (\sin\alpha)^{1.15}$ for $\alpha > 0^\circ$, else $0$.

### 4.3 Theme State Machine & Schmitt-Trigger Hysteresis (`src/engine.rs`)
- **Night (immediate):** $\alpha \le 0^\circ \implies$ **Dark Mode** (`Night`).
- **Daytime Dark Trigger (debounced):** In **Light Mode** with $\alpha > 0^\circ$: if $E_{\text{lux}} < 4500\text{ lx}$ continuously for `debounce_minutes` (10 min), switch to **Dark Mode** (`OvercastDark`). Any sample $\ge 4500\text{ lx}$ resets the debounce timer.
- **Daytime Light Recovery (hysteresis):** In **Dark Mode**, return to **Light Mode** (`Daylight`) only when $E_{\text{lux}} > 8000\text{ lx}$ **AND** $\alpha > 2^\circ$.
- Manual overrides (`ForceLight` / `ForceDark`) bypass transitions while keeping telemetry active.

### 4.4 Circadian Kelvin Curve (`src/engine.rs`, `src/win32/gamma.rs`)
- Uses smooth half-cosine interpolation $S(u) = \frac{1 - \cos(\pi u)}{2}$:
  - Sunny day ($\alpha \ge 10^\circ$, Light Mode): `6500K`.
  - Overcast dark day ($\alpha \ge 10^\circ$, `OvercastDark`): `5800K` (mild warming; no midday orange tint).
  - Golden hour / Twilight ($10^\circ \to -6^\circ$): `6500K` → `3600K`.
  - Pre-sleep DLMO (`sleep_time - 2.5h` → `sleep_time`): `3600K` → `2700K`.
  - Deep night (`sleep_time` → `wake_time - 1h`): settles to `2100K`.
  - Dawn (`wake_time - 1h` → `wake_time + 0.5h`): `2100K` → `6500K`.
- **LUT Application:** Normalized Planckian RGB multipliers (`6500K == (1.0, 1.0, 1.0)`) multiplied against each monitor's captured original 16-bit LUT. Active HDR monitors (`DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO`) are skipped. Smooth 2–5s ramp on startup/toggle/resume; $\ge 30\text{K}$ deadband during tracking. Original LUTs restored on exit, `WM_ENDSESSION`, and `std::panic::set_hook`.

### 4.5 Hardware Brightness Curve (`src/engine.rs`, `src/win32/ddc.rs`)
- $\alpha \le -6^\circ$: `night_brightness` (`20%`).
- $-6^\circ < \alpha \le 0^\circ$: cosine blend `20%` → `48%`.
- $\alpha > 0^\circ$: log-lux blend from `48%` ($\le 2,000\text{ lx}$) to `85%` ($\ge 35,000\text{ lx}$).
- Per-monitor profile: `clamp(round(global) + offset, min_brightness, max_brightness)`, gated by `min_delta_percent >= 2%`, scaled to VCP `0x10` `max_value`.

---

## 5. Thread Model & Hot-Plug Pipeline

- **Main Thread (Win32 Message Loop):** Hidden top-level window (receives `WM_DISPLAYCHANGE`, `WM_POWERBROADCAST`, `WM_WTSSESSION_CHANGE`, `WM_ENDSESSION` which `HWND_MESSAGE` misses) blocked in `GetMessageW` (~0.0% idle CPU). Owns `TIMER_EVAL` (60s), `TIMER_WEATHER` (150m), `TIMER_TOPOLOGY_DEBOUNCE` (1800ms one-shot), `TIMER_GAMMA_RAMP` (33ms active only during ramps), `SetWinEventHook(EVENT_SYSTEM_FOREGROUND)`, Gamma controller, Theme writer, and System Tray.
- **`DdcWorker` Thread:** Parked on `mpsc::Receiver::recv()`. Coalesces queued targets per `DisplayId`, enforces $\ge 50\text{ ms}$ per-display I2C spacing, wraps `PHYSICAL_MONITOR` handles in RAII `Drop` guards (`DestroyPhysicalMonitors`), retries VCP `0x10` probe up to 2–3 times before marking `DdcStatus::Unsupported` until next hot-plug, and posts `WM_APP_DDC_STATUS` to Main.
- **`WeatherWorker` Thread:** Parked on `mpsc::Receiver::recv()`. Performs blocking WinHTTP Open-Meteo + IMGW-PIB fetches, updates disk cache, and posts `WM_APP_WEATHER_READY` to Main.
- **Debounced Hot-Plug / Wake / Unlock Pipeline:** Topology bursts reset `TIMER_TOPOLOGY_DEBOUNCE` (1800 ms). On timer fire: drop stale DDC handles, re-enumerate displays (`EnumDisplayMonitors` + `QueryDisplayConfig`), capture original LUT **only for newly seen monitors**, immediately apply current Kelvin LUT (non-HDR), and asynchronously probe + immediately sync target brightness on new/woken DDC displays.

---

## 6. Phased Milestones & Verification Gates
After every phase (1–6):
```powershell
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```
Phase 6 adds `--release` build verification, binary size & idle RAM/CPU check, full `unsafe`/FFI & zero-`unwrap()` audit, malformed `config.toml` recovery check, and `README.md`.
