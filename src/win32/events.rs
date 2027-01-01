//! Main Win32 event loop, hot-plug/power/WTS listeners, debounced display
//! reconfiguration pipeline, `WeatherWorker`, and auto-pause monitoring.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use chrono::{DateTime, Duration as ChronoDuration, Local, Utc};
use windows_sys::Win32::Foundation::{
    CloseHandle, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Power::{
    HPOWERNOTIFY, POWERBROADCAST_SETTING, RegisterPowerSettingNotification,
    UnregisterPowerSettingNotification,
};
use windows_sys::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey};
use windows_sys::Win32::UI::Shell::{
    QUNS_BUSY, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DBT_DEVICEARRIVAL, DBT_DEVICEREMOVECOMPLETE, DBT_DEVTYP_DEVICEINTERFACE,
    DEV_BROADCAST_DEVICEINTERFACE_W, DEV_BROADCAST_HDR, DEVICE_NOTIFY_WINDOW_HANDLE,
    DefWindowProcW, DestroyWindow, DispatchMessageW, EVENT_SYSTEM_FOREGROUND, GA_ROOT, GWL_STYLE,
    GWLP_USERDATA, GetAncestor, GetClassNameW, GetForegroundWindow, GetMessageW, GetWindowLongPtrW,
    GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, HDEVNOTIFY, IsIconic, IsWindowVisible,
    KillTimer, MSG, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_POWERSETTINGCHANGE,
    PostMessageW, PostQuitMessage, RegisterClassExW, RegisterDeviceNotificationW,
    RegisterWindowMessageW, SetTimer, SetWindowLongPtrW, TranslateMessage,
    UnregisterDeviceNotification, WINEVENT_OUTOFCONTEXT, WM_APP, WM_CLOSE, WM_CREATE, WM_DESTROY,
    WM_DEVICECHANGE, WM_DISPLAYCHANGE, WM_ENDSESSION, WM_HOTKEY, WM_LBUTTONUP, WM_POWERBROADCAST,
    WM_QUERYENDSESSION, WM_RBUTTONUP, WM_TIMER, WM_WTSSESSION_CHANGE, WNDCLASSEXW, WS_CAPTION,
    WS_OVERLAPPED, WS_THICKFRAME, WTS_SESSION_UNLOCK, WindowFromPoint,
};
use windows_sys::core::GUID;

use crate::color::{GDI_SAFE_MIN_KELVIN, kelvin_to_rgb};
use crate::config::{
    Config, RoomLightMode, ThemeMode, default_cache_dir, default_config_path, load_or_create_at,
    parse_hotkey_spec, save_config_at,
};
use crate::engine::{AutoPauseKind, BlueLightMode, DdcMode, DecisionEngine, EvalInput};
use crate::logging::{default_log_path, parse_log_level, set_log_level};
use crate::solar::calculate_solar_position;
use crate::weather::http::WinHttpClient;
use crate::weather::imgw::{is_in_poland, nearest_station};
use crate::weather::open_meteo::{GeoCoordinates, detect_location_fresh};
use crate::weather::{
    CachedForecastPayload, CachedWeatherProvider, WeatherSample, WeatherSourceStatus, estimate_lux,
};

use super::autostart;
use super::ddc::{
    CalibrationKind, DdcCommand, DdcStatus, DdcWorkerHandle, Win32DdcBackend, WorkerOptions,
};
use super::display_topology::{DisplayInfo, enumerate_displays};
use super::gamma::{
    GammaApplyReport, RampState, apply_per_display_kelvin, compute_software_dim_scale,
    is_extended_gamma_range_enabled, is_windows_night_light_active, launch_unlock_gdi_gamma_uac,
    open_windows_night_light_settings, restore_all_original_ramps, restore_original_for_display,
};
use super::theme::{apply_windows_theme, read_current_windows_theme};
use super::tray::{
    CMD_BLUE_ACTIVE, CMD_BLUE_DISABLED, CMD_BLUE_PAUSE_1H, CMD_BLUE_PAUSE_DAWN,
    CMD_BLUE_UNLOCK_GDI, CMD_DDC_AUTO, CMD_DDC_CALIBRATE_CURRENT, CMD_DDC_CALIBRATE_NIGHT_MIN,
    CMD_DDC_DISABLED, CMD_DDC_PAUSE_1H, CMD_DDC_SOFTWARE_DIM, CMD_DETECT_LOCATION, CMD_EXIT,
    CMD_OPEN_CONFIG, CMD_OPEN_LOG, CMD_OPEN_NIGHT_LIGHT, CMD_REFRESH_ALL, CMD_RELOAD_CONFIG,
    CMD_ROOM_AUTO_RESET, CMD_ROOM_NEUTRAL, CMD_ROOM_OFF, CMD_ROOM_SCHEDULE, CMD_ROOM_TOGGLE,
    CMD_ROOM_WARM, CMD_THEME_AUTO, CMD_THEME_DARK, CMD_THEME_LIGHT, CMD_TOGGLE_AUTOSTART,
    MonitorTrayLine, TrayHandle, TrayMenuState, format_tray_tooltip, open_file_in_shell,
    show_context_menu, show_info_message,
};
use super::{
    WM_APP_DDC_CALIBRATED, WM_APP_DDC_STATUS, WM_APP_LOCATION_READY, WM_APP_TRAY,
    WM_APP_WEATHER_READY, to_wide_null,
};

const WM_APP_FOREGROUND: u32 = WM_APP + 4;

const TIMER_EVAL_ID: usize = 1;
const TIMER_WEATHER_ID: usize = 2;
const TIMER_TOPOLOGY_DEBOUNCE_ID: usize = 3;
const TIMER_GAMMA_RAMP_ID: usize = 4;
const TIMER_FG_DEBOUNCE_ID: usize = 5;
const TIMER_GAMMA_VERIFY_ID: usize = 6;
const TIMER_UNPAUSE_COOLDOWN_ID: usize = 7;
const TIMER_WEATHER_RETRY_ID: usize = 8;

const WEATHER_RETRY_BACKOFF_MS: [u32; 3] = [15_000, 60_000, 300_000];

const HOTKEY_ROOM_TOGGLE_ID: i32 = 1;

const FG_DEBOUNCE_MS: u32 = 200;
const GAMMA_VERIFY_INTERVAL_MS: u32 = 700;
const GAMMA_VERIFY_ROUNDS: u8 = 4;

const TOPOLOGY_DEBOUNCE_MS: u32 = 1800;
const GAMMA_RAMP_STEP_MS: u32 = 100;

/// `{E6F07B5F-EE97-4A90-B076-33F57BF4EAA7}` (`GUID_DEVINTERFACE_MONITOR`)
const GUID_DEVINTERFACE_MONITOR: GUID = GUID {
    data1: 0xE6F0_7B5F,
    data2: 0xEE97,
    data3: 0x4A90,
    data4: [0xB0, 0x76, 0x33, 0xF5, 0x7B, 0xF4, 0xEA, 0xA7],
};

/// `{6FE69556-704A-47A0-8F24-C28D936FDA47}` (`GUID_CONSOLE_DISPLAY_STATE`)
const GUID_CONSOLE_DISPLAY_STATE: GUID = GUID {
    data1: 0x6FE6_9556,
    data2: 0x704A,
    data3: 0x47A0,
    data4: [0x8F, 0x24, 0xC2, 0x8D, 0x93, 0x6F, 0xDA, 0x47],
};

fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

static EVENT_HWND: AtomicIsize = AtomicIsize::new(0);
static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);

#[derive(Debug, Clone, Copy)]
enum WeatherCommand {
    Fetch {
        lat: f64,
        lon: f64,
        solar_elev: f64,
        force: bool,
    },
    DetectLocation,
    Shutdown,
}

struct WeatherWorkerHandle {
    tx: Sender<WeatherCommand>,
    latest_payload: Arc<Mutex<Option<CachedForecastPayload>>>,
    detected_location: Arc<Mutex<Option<GeoCoordinates>>>,
    cfg_snapshot: Arc<Mutex<Config>>,
    last_fetch_ok: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl WeatherWorkerHandle {
    fn spawn(initial_cfg: Config, hwnd_raw: isize) -> Result<Self, std::io::Error> {
        let (tx, rx) = mpsc::channel();
        let latest_payload = Arc::new(Mutex::new(None));
        let detected_location = Arc::new(Mutex::new(None));
        let cfg_snapshot = Arc::new(Mutex::new(initial_cfg));
        let last_fetch_ok = Arc::new(AtomicBool::new(true));
        let done = Arc::new(AtomicBool::new(false));

        let payload_bg = Arc::clone(&latest_payload);
        let loc_bg = Arc::clone(&detected_location);
        let cfg_bg = Arc::clone(&cfg_snapshot);
        let fetch_ok_bg = Arc::clone(&last_fetch_ok);
        let done_bg = Arc::clone(&done);

        let join = thread::Builder::new()
            .name("weather-worker".to_string())
            .spawn(move || {
                let provider = CachedWeatherProvider::with_default_cache(WinHttpClient);
                let loc_cache = default_cache_dir().join("location_cache.json");
                while let Ok(cmd) = rx.recv() {
                    let mut latest_fetch: Option<(f64, f64, f64, bool)> = None;
                    let mut detect_loc = false;
                    let mut should_stop = false;

                    match cmd {
                        WeatherCommand::Shutdown => should_stop = true,
                        WeatherCommand::DetectLocation => detect_loc = true,
                        WeatherCommand::Fetch {
                            lat,
                            lon,
                            solar_elev,
                            force,
                        } => {
                            latest_fetch = Some((lat, lon, solar_elev, force));
                        }
                    }
                    while let Ok(next) = rx.try_recv() {
                        match next {
                            WeatherCommand::Shutdown => should_stop = true,
                            WeatherCommand::DetectLocation => detect_loc = true,
                            WeatherCommand::Fetch {
                                lat,
                                lon,
                                solar_elev,
                                force,
                            } => {
                                let prev_force = latest_fetch.map(|x| x.3).unwrap_or(false);
                                latest_fetch = Some((lat, lon, solar_elev, prev_force || force));
                            }
                        }
                    }
                    if should_stop {
                        break;
                    }

                    if detect_loc {
                        let detected = detect_location_fresh(&WinHttpClient, &loc_cache);
                        if let Ok(mut guard) = loc_bg.lock() {
                            *guard = detected;
                        }
                        // SAFETY: Posting WM_APP_LOCATION_READY to our live message HWND.
                        unsafe {
                            PostMessageW(hwnd_raw as HWND, WM_APP_LOCATION_READY, 0, 0);
                        }
                    }

                    if let Some((lat, lon, solar_elev, force)) = latest_fetch {
                        let cfg_copy = cfg_bg.lock().ok().map(|g| g.clone());
                        if let Some(cfg_val) = cfg_copy {
                            let (payload, network_ok) = provider.refresh_payload_with_solar(
                                lat,
                                lon,
                                Utc::now(),
                                solar_elev,
                                &cfg_val,
                                force,
                            );
                            fetch_ok_bg.store(network_ok, Ordering::SeqCst);
                            if let Some(new_payload) = payload
                                && let Ok(mut guard) = payload_bg.lock()
                            {
                                *guard = Some(new_payload);
                            }
                            // SAFETY: Posting WM_APP_WEATHER_READY to our live message HWND.
                            unsafe {
                                PostMessageW(hwnd_raw as HWND, WM_APP_WEATHER_READY, 0, 0);
                            }
                        }
                    }
                }
                done_bg.store(true, Ordering::SeqCst);
            })?;

        Ok(Self {
            tx,
            latest_payload,
            detected_location,
            cfg_snapshot,
            last_fetch_ok,
            done,
            join: Some(join),
        })
    }

    fn request_fetch(&self, lat: f64, lon: f64, solar_elev: f64, force: bool) {
        let _ = self.tx.send(WeatherCommand::Fetch {
            lat,
            lon,
            solar_elev,
            force,
        });
    }

    fn request_detect_location(&self) {
        let _ = self.tx.send(WeatherCommand::DetectLocation);
    }

    fn take_detected_location(&self) -> Option<GeoCoordinates> {
        self.detected_location
            .lock()
            .ok()
            .and_then(|mut g| g.take())
    }

    fn update_config(&self, cfg: &Config) {
        if let Ok(mut guard) = self.cfg_snapshot.lock() {
            *guard = cfg.clone();
        }
    }

    fn last_fetch_succeeded(&self) -> bool {
        self.last_fetch_ok.load(Ordering::SeqCst)
    }

    fn needs_imgw_refresh(&self, lat: f64, lon: f64, now: DateTime<Utc>, cfg: &Config) -> bool {
        self.latest_payload
            .lock()
            .ok()
            .and_then(|g| {
                g.as_ref().map(|p| {
                    p.matches_location(lat, lon) && p.needs_imgw_refresh(lat, lon, now, cfg)
                })
            })
            .unwrap_or(false)
    }

    fn source_status(
        &self,
        lat: f64,
        lon: f64,
        now: DateTime<Utc>,
        cfg: &Config,
    ) -> WeatherSourceStatus {
        if !cfg.weather.enabled {
            return WeatherSourceStatus::Offline;
        }
        let Ok(guard) = self.latest_payload.lock() else {
            return WeatherSourceStatus::Offline;
        };
        let Some(payload) = guard.as_ref() else {
            return WeatherSourceStatus::Offline;
        };
        if !payload.matches_location(lat, lon) {
            return WeatherSourceStatus::Offline;
        }
        if !payload.is_within_refresh_window(now, cfg) || !self.last_fetch_succeeded() {
            return WeatherSourceStatus::Cached;
        }
        if payload.has_fresh_imgw(now) {
            WeatherSourceStatus::OpenMeteoWithImgw
        } else {
            WeatherSourceStatus::OpenMeteoOnly
        }
    }

    /// Re-interpolates the cached 48h forecast bundle at live `now` in RAM (zero network I/O)
    /// and enforces the 75-minute IMGW TTL on every evaluation tick.
    fn live_sample(
        &self,
        lat: f64,
        lon: f64,
        now: DateTime<Utc>,
        weather_enabled: bool,
    ) -> Option<WeatherSample> {
        if !weather_enabled {
            return None;
        }
        self.latest_payload
            .lock()
            .ok()
            .and_then(|g| g.as_ref().and_then(|p| p.sample_at(lat, lon, now, true)))
    }

    fn seed_payload(&self, payload: Option<CachedForecastPayload>) {
        if let Ok(mut guard) = self.latest_payload.lock() {
            *guard = payload;
        }
    }

    fn shutdown(&mut self) {
        let _ = self.tx.send(WeatherCommand::Shutdown);
        if let Some(h) = self.join.take() {
            // Wait up to 50 ms for an idle worker to exit cleanly; detach if blocked in WinHTTP
            // so WM_ENDSESSION / installer upgrades are never stalled by an 8s network timeout.
            let deadline = Instant::now() + Duration::from_millis(50);
            while !self.done.load(Ordering::Relaxed) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if self.done.load(Ordering::Relaxed) {
                let _ = h.join();
            }
        }
    }
}

impl Drop for WeatherWorkerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct ProcessHandleGuard(HANDLE);

impl Drop for ProcessHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was opened via `OpenProcess`.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoPauseReason {
    None,
    D3dFullscreen(Option<String>),
    BorderlessFullscreen(String),
    GamePath(String),
    ExcludedProcess(String),
}

impl AutoPauseReason {
    pub fn kind(&self) -> AutoPauseKind {
        match self {
            Self::None => AutoPauseKind::None,
            Self::ExcludedProcess(_) => AutoPauseKind::ExcludedApp,
            Self::D3dFullscreen(_) | Self::BorderlessFullscreen(_) | Self::GamePath(_) => {
                AutoPauseKind::GameOrFullscreen
            }
        }
    }

    pub fn label(&self) -> Option<String> {
        match self {
            Self::None => None,
            Self::D3dFullscreen(Some(proc_name)) => Some(format!("Fullscreen ({proc_name})")),
            Self::D3dFullscreen(None) => Some("Fullscreen / D3D".to_string()),
            Self::BorderlessFullscreen(proc_name) => {
                Some(format!("Borderless Fullscreen ({proc_name})"))
            }
            Self::GamePath(proc_name) => Some(format!("Game ({proc_name})")),
            Self::ExcludedProcess(proc_name) => Some(format!("Excluded ({proc_name})")),
        }
    }
}

fn exe_basename(exe_path: &str) -> String {
    let trimmed = exe_path.trim();
    trimmed
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(trimmed)
        .to_string()
}

/// Checks whether a full executable path matches any configured excluded process name.
pub fn is_process_excluded(exe_path: &str, excluded: &[String]) -> bool {
    let trimmed = exe_path.trim();
    if trimmed.is_empty() {
        return false;
    }
    let basename = exe_basename(trimmed).to_ascii_lowercase();
    excluded
        .iter()
        .any(|pat| pat.trim().eq_ignore_ascii_case(&basename))
}

/// Checks whether a full executable path sits inside a known game library folder.
pub fn is_game_path(exe_path: &str, fragments: &[String]) -> bool {
    let normalized = exe_path.trim().replace('/', "\\").to_ascii_lowercase();
    if normalized.is_empty() {
        return false;
    }
    fragments.iter().any(|frag| {
        let f = frag.trim().replace('/', "\\").to_ascii_lowercase();
        !f.is_empty() && normalized.contains(&f)
    })
}

/// Checks whether a window covers the entire monitor rect (`rcMonitor`, within ±2 px),
/// distinguishing true fullscreen (including games covering the taskbar) from normal maximized desktop windows.
pub fn is_borderless_fullscreen_window(
    win_rect: (i32, i32, i32, i32),
    mon_rect: (i32, i32, i32, i32),
    work_rect: (i32, i32, i32, i32),
    style: u32,
) -> bool {
    let covers_monitor = win_rect.0 <= mon_rect.0 + 2
        && win_rect.1 <= mon_rect.1 + 2
        && win_rect.2 >= mon_rect.2 - 2
        && win_rect.3 >= mon_rect.3 - 2;
    if !covers_monitor {
        return false;
    }

    // If a taskbar reduces `rcWork`, covering the full `rcMonitor` (over the taskbar) is fullscreen.
    if work_rect != mon_rect {
        return true;
    }

    // When taskbar is auto-hidden (`work_rect == mon_rect`), require borderless window styles
    // so regular maximized desktop apps do not trigger auto-pause.
    (style & WS_CAPTION) != WS_CAPTION || (style & WS_THICKFRAME) == 0
}

fn is_shell_window_class(class_name: &str) -> bool {
    matches!(
        class_name,
        "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
    )
}

fn foreground_window_class(fg: HWND) -> String {
    let mut buf = [0u16; 128];
    // SAFETY: `fg` is valid HWND; `buf` holds up to 128 UTF-16 code units.
    let len = unsafe { GetClassNameW(fg, buf.as_mut_ptr(), buf.len() as i32) };
    if len > 0 {
        String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())])
    } else {
        String::new()
    }
}

fn is_window_borderless_fullscreen(fg: HWND) -> bool {
    if fg.is_null() {
        return false;
    }
    // SAFETY: Queries minimized state for `fg`.
    if unsafe { IsIconic(fg) } != 0 {
        return false;
    }
    let class_name = foreground_window_class(fg);
    if is_shell_window_class(&class_name) {
        return false;
    }

    let mut wr = RECT::default();
    // SAFETY: `wr` is a valid out pointer for `GetWindowRect`.
    if unsafe { GetWindowRect(fg, &mut wr) } == 0 {
        return false;
    }

    // SAFETY: Resolves the monitor hosting `fg`.
    let hmon = unsafe { MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST) };
    if hmon.is_null() {
        return false;
    }
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `mi.cbSize` is initialized properly.
    if unsafe { GetMonitorInfoW(hmon, &mut mi) } == 0 {
        return false;
    }

    // SAFETY: Reads window style bitmask for `fg`.
    let style = unsafe { GetWindowLongW(fg, GWL_STYLE) } as u32;
    let mon = mi.rcMonitor;
    let work = mi.rcWork;
    is_borderless_fullscreen_window(
        (wr.left, wr.top, wr.right, wr.bottom),
        (mon.left, mon.top, mon.right, mon.bottom),
        (work.left, work.top, work.right, work.bottom),
        style,
    )
}

fn foreground_process_path_for(fg: HWND) -> Option<String> {
    if fg.is_null() {
        return None;
    }
    let mut pid: u32 = 0;
    // SAFETY: `fg` is non-null; `pid` is valid out pointer.
    unsafe {
        GetWindowThreadProcessId(fg, &mut pid);
    }
    if pid == 0 {
        return None;
    }

    // SAFETY: Opening process with minimal `PROCESS_QUERY_LIMITED_INFORMATION` right.
    let hproc = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if hproc.is_null() {
        return None;
    }
    let guard = ProcessHandleGuard(hproc);

    let mut buf = [0u16; 512];
    let mut len = buf.len() as u32;
    // SAFETY: `guard.0` is valid and `buf` holds `len` UTF-16 code units.
    let ok = unsafe { QueryFullProcessImageNameW(guard.0, 0, buf.as_mut_ptr(), &mut len) };
    if ok != 0 && len > 0 {
        Some(String::from_utf16_lossy(
            &buf[..(len as usize).min(buf.len())],
        ))
    } else {
        None
    }
}

/// Resolves auto-pause strictly from the active foreground window so session-wide
/// `SHQueryUserNotificationState` (`QUNS_BUSY` / `QUNS_RUNNING_D3D_FULL_SCREEN`) never keeps
/// normal desktop windows (Chrome, Teams, Explorer, IDEs) stuck in fullscreen pause when a game
/// runs in the background or on another monitor.
pub fn resolve_auto_pause(
    path: Option<&str>,
    is_borderless_fullscreen: bool,
    quns_state: Option<i32>,
    cfg: &Config,
) -> AutoPauseReason {
    let basename = path.map(exe_basename);

    // 1. Color-critical excluded apps always take precedence (exact 6500K + frozen DDC).
    if let Some(p) = path
        && !cfg.pause.excluded_processes.is_empty()
        && is_process_excluded(p, &cfg.pause.excluded_processes)
    {
        return AutoPauseReason::ExcludedProcess(exe_basename(p));
    }

    // 2. Game library paths take precedence over fullscreen labels to avoid log flapping.
    if let Some(p) = path
        && cfg.pause.pause_on_game_paths
        && is_game_path(p, &cfg.pause.excluded_path_fragments)
    {
        return AutoPauseReason::GamePath(exe_basename(p));
    }

    // 3. Fullscreen pause requires the foreground window itself to cover its monitor
    //    (QUNS_RUNNING_D3D_FULL_SCREEN / QUNS_BUSY alone is session-wide and causes false positives).
    if cfg.pause.pause_on_fullscreen && is_borderless_fullscreen {
        if quns_state == Some(QUNS_RUNNING_D3D_FULL_SCREEN) || quns_state == Some(QUNS_BUSY) {
            return AutoPauseReason::D3dFullscreen(basename);
        }
        return AutoPauseReason::BorderlessFullscreen(
            basename.unwrap_or_else(|| "Fullscreen App".to_string()),
        );
    }

    AutoPauseReason::None
}

fn pause_priority(reason: &AutoPauseReason) -> u8 {
    match reason {
        AutoPauseReason::ExcludedProcess(_) => 3,
        AutoPauseReason::GamePath(_)
        | AutoPauseReason::D3dFullscreen(_)
        | AutoPauseReason::BorderlessFullscreen(_) => 2,
        AutoPauseReason::None => 0,
    }
}

/// Per-display auto-pause state with a cooldown deadline to absorb rapid focus flapping
/// (for example between a game launcher and normal desktop windows).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayPauseState {
    pub active_reason: AutoPauseReason,
    pub unpause_deadline: Option<Instant>,
}

impl Default for DisplayPauseState {
    fn default() -> Self {
        Self {
            active_reason: AutoPauseReason::None,
            unpause_deadline: None,
        }
    }
}

/// Updates a display's pause state with an optional unpause hold duration.
/// Returns `true` when `state.active_reason` actually changed.
pub fn update_pause_with_cooldown(
    state: &mut DisplayPauseState,
    detected: AutoPauseReason,
    now: Instant,
    hold: Duration,
) -> bool {
    if detected != AutoPauseReason::None {
        state.unpause_deadline = None;
        if state.active_reason != detected {
            state.active_reason = detected;
            return true;
        }
        return false;
    }

    if state.active_reason == AutoPauseReason::None {
        state.unpause_deadline = None;
        return false;
    }

    if hold.is_zero() {
        state.active_reason = AutoPauseReason::None;
        state.unpause_deadline = None;
        return true;
    }

    match state.unpause_deadline {
        Some(deadline) if now >= deadline => {
            state.active_reason = AutoPauseReason::None;
            state.unpause_deadline = None;
            true
        }
        Some(_) => false,
        None => {
            state.unpause_deadline = Some(now + hold);
            false
        }
    }
}

/// Resolves auto-pause for an unfocused monitor probed via `WindowFromPoint`:
/// preserves color-critical excluded apps and fullscreen windows/games while ignoring
/// small idle launcher windows sitting in the background on a secondary display.
pub fn resolve_unfocused_monitor_pause(
    path: Option<&str>,
    is_borderless_fullscreen: bool,
    quns_state: Option<i32>,
    cfg: &Config,
) -> AutoPauseReason {
    let reason = resolve_auto_pause(path, is_borderless_fullscreen, quns_state, cfg);
    match reason {
        AutoPauseReason::ExcludedProcess(_)
        | AutoPauseReason::D3dFullscreen(_)
        | AutoPauseReason::BorderlessFullscreen(_) => reason,
        AutoPauseReason::GamePath(_) if is_borderless_fullscreen => reason,
        AutoPauseReason::GamePath(_) | AutoPauseReason::None => AutoPauseReason::None,
    }
}

fn query_quns_state() -> Option<i32> {
    let mut state: i32 = 0;
    // SAFETY: `state` is a valid QUERY_USER_NOTIFICATION_STATE out pointer.
    let hr = unsafe { SHQueryUserNotificationState(&mut state) };
    (hr >= 0).then_some(state)
}

fn probe_monitor_points(
    d: &DisplayInfo,
    cfg: &Config,
    get_quns: &mut dyn FnMut() -> Option<i32>,
) -> AutoPauseReason {
    let (left, top, right, bottom) = d.monitor_rect;
    let w = right - left;
    let h = bottom - top;
    if w <= 0 || h <= 0 {
        return AutoPauseReason::None;
    }

    let points = [
        (left + w / 2, top + h / 2),
        (left + w / 5, top + h / 5),
        (left + (w * 4) / 5, top + (h * 4) / 5),
    ];

    let mut checked_roots: [isize; 3] = [0; 3];
    let mut checked_len = 0usize;
    let mut best = AutoPauseReason::None;

    for (x, y) in points {
        // SAFETY: Pure read-only hit test at the sampled monitor coordinates.
        let hit = unsafe { WindowFromPoint(POINT { x, y }) };
        if hit.is_null() {
            continue;
        }
        // SAFETY: `hit` is non-null.
        let root = unsafe { GetAncestor(hit, GA_ROOT) };
        if root.is_null() {
            continue;
        }
        let root_raw = root as isize;
        if checked_roots[..checked_len].contains(&root_raw) {
            continue;
        }
        if checked_len < checked_roots.len() {
            checked_roots[checked_len] = root_raw;
            checked_len += 1;
        }
        // SAFETY: Read-only visibility and minimized checks on valid root HWND.
        if unsafe { IsWindowVisible(root) } == 0 || unsafe { IsIconic(root) } != 0 {
            continue;
        }
        let class_name = foreground_window_class(root);
        if is_shell_window_class(&class_name) {
            continue;
        }
        // SAFETY: Confirm the root window actually belongs to this display.
        if (unsafe { MonitorFromWindow(root, MONITOR_DEFAULTTONEAREST) } as isize) != d.hmonitor_raw
        {
            continue;
        }
        let path = foreground_process_path_for(root);
        let is_fs = (cfg.pause.pause_on_fullscreen || cfg.pause.pause_on_game_paths)
            && is_window_borderless_fullscreen(root);
        let quns_state = if is_fs && cfg.pause.pause_on_fullscreen {
            get_quns()
        } else {
            None
        };
        let reason = resolve_unfocused_monitor_pause(path.as_deref(), is_fs, quns_state, cfg);
        if pause_priority(&reason) > pause_priority(&best) {
            best = reason;
        }
    }

    best
}

fn detect_display_raw_pauses(
    displays: &[DisplayInfo],
    cfg: &Config,
) -> HashMap<String, AutoPauseReason> {
    let mut out: HashMap<String, AutoPauseReason> = displays
        .iter()
        .map(|d| (d.stable_id.clone(), AutoPauseReason::None))
        .collect();

    if !cfg.pause.pause_on_fullscreen
        && !cfg.pause.pause_on_game_paths
        && cfg.pause.excluded_processes.is_empty()
    {
        return out;
    }

    let mut quns_cache: Option<Option<i32>> = None;
    let mut get_quns = || -> Option<i32> {
        if let Some(cached) = quns_cache {
            cached
        } else {
            let val = query_quns_state();
            quns_cache = Some(val);
            val
        }
    };

    // SAFETY: Queries current foreground window once.
    let fg = unsafe { GetForegroundWindow() };
    let mut fg_hmon_raw: isize = 0;
    if !fg.is_null() {
        // SAFETY: `fg` is non-null.
        fg_hmon_raw = unsafe { MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST) } as isize;
        let path = foreground_process_path_for(fg);
        let is_fullscreen = if cfg.pause.pause_on_fullscreen {
            is_window_borderless_fullscreen(fg)
        } else {
            false
        };
        let quns_state = if is_fullscreen { get_quns() } else { None };
        let fg_reason = resolve_auto_pause(path.as_deref(), is_fullscreen, quns_state, cfg);

        if !cfg.pause.per_monitor {
            for val in out.values_mut() {
                *val = fg_reason.clone();
            }
            return out;
        }

        if let Some(d) = displays.iter().find(|d| d.hmonitor_raw == fg_hmon_raw) {
            let resolved = if fg_reason == AutoPauseReason::None {
                probe_monitor_points(d, cfg, &mut get_quns)
            } else {
                fg_reason
            };
            out.insert(d.stable_id.clone(), resolved);
        }
    }

    if !cfg.pause.per_monitor {
        return out;
    }

    for d in displays {
        if d.hmonitor_raw == fg_hmon_raw {
            continue;
        }
        let reason = probe_monitor_points(d, cfg, &mut get_quns);
        out.insert(d.stable_id.clone(), reason);
    }

    out
}

struct AppController {
    hwnd: HWND,
    cfg: Config,
    engine: DecisionEngine,
    ramps: HashMap<String, RampState>,
    displays: Vec<DisplayInfo>,
    known_display_ids: HashSet<String>,
    prev_hdr_ids: HashSet<String>,
    tray: TrayHandle,
    ddc_worker: DdcWorkerHandle,
    weather_worker: WeatherWorkerHandle,
    last_weather_utc: Option<DateTime<Utc>>,
    last_imgw_attempt_utc: Option<DateTime<Utc>>,
    weather_retry_attempt: u8,
    display_pauses: HashMap<String, DisplayPauseState>,
    last_combined_pause: AutoPauseReason,
    last_theme: Option<crate::engine::Theme>,
    force_wallpaper_apply: bool,
    last_gamma_report: GammaApplyReport,
    last_target_kelvin: u32,
    last_raw_targets: HashMap<String, u32>,
    last_dim_scales: HashMap<String, f64>,
    gdi_extended_range: bool,
    force_gamma_apply: bool,
    night_light_warned: bool,
    last_tooltip: String,
    last_tray_room_mode: RoomLightMode,
    verify_rounds_left: u8,
    dev_notify: HDEVNOTIFY,
    power_notify: HPOWERNOTIFY,
    win_event_hook: HWINEVENTHOOK,
    wts_registered: bool,
    hotkey_registered: bool,
    shutting_down: bool,
}

impl AppController {
    fn new(hwnd: HWND, cfg: Config, needs_async_loc_detect: bool) -> Result<Self, String> {
        let displays = enumerate_displays();
        let known_display_ids: HashSet<String> =
            displays.iter().map(|d| d.stable_id.clone()).collect();
        let prev_hdr_ids: HashSet<String> = displays
            .iter()
            .filter(|d| d.is_hdr)
            .map(|d| d.stable_id.clone())
            .collect();

        let hwnd_raw_status = hwnd as isize;
        let hwnd_raw_cal = hwnd as isize;
        let spacing = Duration::from_millis(u64::from(cfg.ddc.min_command_spacing_ms));
        let ddc_worker = DdcWorkerHandle::spawn(
            Win32DdcBackend::default,
            WorkerOptions {
                min_command_spacing: spacing,
                ..WorkerOptions::default()
            },
            Box::new(move || {
                // SAFETY: Posting WM_APP_DDC_STATUS to our live window handle.
                unsafe {
                    PostMessageW(hwnd_raw_status as HWND, WM_APP_DDC_STATUS, 0, 0);
                }
            }),
            Box::new(move || {
                // SAFETY: Posting WM_APP_DDC_CALIBRATED to our live window handle.
                unsafe {
                    PostMessageW(hwnd_raw_cal as HWND, WM_APP_DDC_CALIBRATED, 0, 0);
                }
            }),
        )
        .map_err(|e| format!("Failed to spawn DdcWorker: {e}"))?;

        let weather_worker = WeatherWorkerHandle::spawn(cfg.clone(), hwnd as isize)
            .map_err(|e| format!("Failed to spawn WeatherWorker: {e}"))?;

        // Prime cached 48h weather payload synchronously from disk (<1 ms, zero network I/O)
        // so overcast startups do not briefly flash Light Mode and every tick interpolates live.
        if cfg.weather.enabled {
            let sync_provider = CachedWeatherProvider::with_default_cache(WinHttpClient);
            let cached = sync_provider.load_cached_payload_sync(
                cfg.location.latitude,
                cfg.location.longitude,
                &cfg,
            );
            if cached.is_some() {
                weather_worker.seed_payload(cached);
            }
        }

        let mut engine = DecisionEngine::new();
        let initial_os_theme = read_current_windows_theme(&cfg.theme);
        if let Some(theme) = initial_os_theme {
            engine.seed_initial_theme(theme);
        }
        engine.last_active_room_preset = cfg.room_light.default_preset;
        engine.set_room_light_mode_from_config(cfg.room_light.mode);

        let tray = TrayHandle::new(hwnd);

        let mut app = Self {
            hwnd,
            cfg,
            engine,
            ramps: HashMap::new(),
            displays,
            known_display_ids,
            prev_hdr_ids,
            tray,
            ddc_worker,
            weather_worker,
            last_weather_utc: None,
            last_imgw_attempt_utc: None,
            weather_retry_attempt: 0,
            display_pauses: HashMap::new(),
            last_combined_pause: AutoPauseReason::None,
            last_theme: initial_os_theme,
            force_wallpaper_apply: false,
            last_gamma_report: GammaApplyReport::default(),
            last_target_kelvin: 6500,
            last_raw_targets: HashMap::new(),
            last_dim_scales: HashMap::new(),
            gdi_extended_range: is_extended_gamma_range_enabled(),
            force_gamma_apply: true,
            night_light_warned: false,
            last_tooltip: String::new(),
            last_tray_room_mode: RoomLightMode::Off,
            verify_rounds_left: 0,
            dev_notify: std::ptr::null_mut(),
            power_notify: 0,
            win_event_hook: std::ptr::null_mut(),
            wts_registered: false,
            hotkey_registered: false,
            shutting_down: false,
        };

        app.register_os_listeners();
        app.start_timers();
        app.initial_sync(needs_async_loc_detect);

        Ok(app)
    }

    fn register_os_listeners(&mut self) {
        let filter = DEV_BROADCAST_DEVICEINTERFACE_W {
            dbcc_size: std::mem::size_of::<DEV_BROADCAST_DEVICEINTERFACE_W>() as u32,
            dbcc_devicetype: DBT_DEVTYP_DEVICEINTERFACE,
            dbcc_reserved: 0,
            dbcc_classguid: GUID_DEVINTERFACE_MONITOR,
            dbcc_name: [0],
        };
        // SAFETY: `self.hwnd` is valid and `filter` matches DEV_BROADCAST_DEVICEINTERFACE_W.
        self.dev_notify = unsafe {
            RegisterDeviceNotificationW(
                self.hwnd as HANDLE,
                (&filter as *const DEV_BROADCAST_DEVICEINTERFACE_W).cast::<c_void>(),
                DEVICE_NOTIFY_WINDOW_HANDLE,
            )
        };

        // SAFETY: `self.hwnd` is valid; registers GUID_CONSOLE_DISPLAY_STATE notifications.
        self.power_notify = unsafe {
            RegisterPowerSettingNotification(
                self.hwnd as HANDLE,
                &GUID_CONSOLE_DISPLAY_STATE,
                DEVICE_NOTIFY_WINDOW_HANDLE,
            )
        };

        // SAFETY: Registers WTS session lock/unlock notifications for current session.
        self.wts_registered =
            unsafe { WTSRegisterSessionNotification(self.hwnd, NOTIFY_FOR_THIS_SESSION) != 0 };

        EVENT_HWND.store(self.hwnd as isize, Ordering::SeqCst);
        // SAFETY: Out-of-context WinEvent hook delivers foreground changes on this message loop thread.
        self.win_event_hook = unsafe {
            SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                std::ptr::null_mut(),
                Some(win_event_proc),
                0,
                0,
                WINEVENT_OUTOFCONTEXT,
            )
        };

        self.register_room_hotkey();
    }

    fn register_room_hotkey(&mut self) {
        self.unregister_room_hotkey();
        let spec = self.cfg.room_light.hotkey.trim();
        if spec.is_empty() {
            return;
        }
        let Some((mods, vk)) = parse_hotkey_spec(spec) else {
            log::warn!(
                "Invalid room_light.hotkey '{}'; global hotkey disabled",
                spec
            );
            return;
        };
        // SAFETY: `self.hwnd` is valid and belongs to this thread.
        let ok = unsafe { RegisterHotKey(self.hwnd, HOTKEY_ROOM_TOGGLE_ID, mods, vk) };
        if ok != 0 {
            self.hotkey_registered = true;
            log::info!("Registered global Light Room Mode hotkey: {spec}");
        } else {
            log::warn!(
                "Could not register global hotkey '{}' (already in use? err {})",
                spec,
                super::last_os_error()
            );
        }
    }

    fn unregister_room_hotkey(&mut self) {
        if self.hotkey_registered {
            // SAFETY: Unregisters hotkey owned by `self.hwnd`.
            unsafe {
                UnregisterHotKey(self.hwnd, HOTKEY_ROOM_TOGGLE_ID);
            }
            self.hotkey_registered = false;
        }
    }

    fn start_timers(&self) {
        let eval_ms = self
            .cfg
            .general
            .evaluation_interval_secs
            .saturating_mul(1000);
        let weather_ms = self
            .cfg
            .weather
            .refresh_interval_minutes
            .saturating_mul(60_000);
        // SAFETY: Valid window handle and positive timer intervals.
        unsafe {
            SetTimer(self.hwnd, TIMER_EVAL_ID, eval_ms, None);
            SetTimer(self.hwnd, TIMER_WEATHER_ID, weather_ms, None);
        }
    }

    fn current_solar_elevation(&self) -> f64 {
        calculate_solar_position(
            Utc::now(),
            self.cfg.location.latitude,
            self.cfg.location.longitude,
        )
        .elevation_deg
    }

    fn initial_sync(&mut self, needs_async_loc_detect: bool) {
        if is_windows_night_light_active() {
            log::warn!(
                "Windows Night Light is active; it may stack with LumaSync's color temperature filter"
            );
            self.night_light_warned = true;
        }
        let decision = self.evaluate_now(true);
        let targets = self.collect_ddc_targets(&decision, true);
        self.ddc_worker.send(DdcCommand::Reconfigure {
            displays: self.displays.clone(),
            targets_pct: targets,
        });
        if needs_async_loc_detect {
            log::info!("Requesting non-blocking startup IP location detection");
            self.weather_worker.request_detect_location();
        }
        if self.cfg.weather.enabled {
            let elev = self.current_solar_elevation();
            self.weather_worker.request_fetch(
                self.cfg.location.latitude,
                self.cfg.location.longitude,
                elev,
                false,
            );
        }
    }

    fn any_ramp_active(&self) -> bool {
        self.ramps.values().any(|r| r.active)
    }

    fn active_pause_kind_for(&self, stable_id: &str) -> AutoPauseKind {
        self.display_pauses
            .get(stable_id)
            .map(|s| s.active_reason.kind())
            .unwrap_or(AutoPauseKind::None)
    }

    fn effective_kelvin(&self, raw_kelvin: u32) -> u32 {
        if !self.gdi_extended_range && raw_kelvin < GDI_SAFE_MIN_KELVIN {
            GDI_SAFE_MIN_KELVIN
        } else {
            raw_kelvin
        }
    }

    fn update_unpause_cooldown_timer(&self, now: Instant) {
        let earliest = self
            .display_pauses
            .values()
            .filter_map(|s| s.unpause_deadline)
            .min();
        if let Some(deadline) = earliest {
            let remaining_ms = deadline
                .saturating_duration_since(now)
                .as_millis()
                .min(u32::MAX as u128) as u32;
            let wait_ms = remaining_ms.saturating_add(20).max(50);
            // SAFETY: Arms one-shot cooldown timer on valid HWND to exit pause on time.
            unsafe {
                SetTimer(self.hwnd, TIMER_UNPAUSE_COOLDOWN_ID, wait_ms, None);
            }
        } else {
            // SAFETY: Stops cooldown timer when no display is waiting to unpause.
            unsafe {
                KillTimer(self.hwnd, TIMER_UNPAUSE_COOLDOWN_ID);
            }
        }
    }

    fn update_pauses(&mut self) -> (AutoPauseReason, HashMap<String, AutoPauseKind>) {
        let now = Instant::now();
        let hold = Duration::from_secs(u64::from(self.cfg.pause.unpause_delay_secs));
        let mut raw_pauses = detect_display_raw_pauses(&self.displays, &self.cfg);

        if !self.cfg.pause.per_monitor {
            let global_raw = raw_pauses
                .values()
                .max_by_key(|r| pause_priority(r))
                .cloned()
                .unwrap_or(AutoPauseReason::None);
            for val in raw_pauses.values_mut() {
                *val = global_raw.clone();
            }
        }

        let mut prev_kinds = HashMap::with_capacity(self.displays.len());
        let mut combined = AutoPauseReason::None;

        for d in &self.displays {
            let detected = raw_pauses
                .remove(&d.stable_id)
                .unwrap_or(AutoPauseReason::None);
            let state = self.display_pauses.entry(d.stable_id.clone()).or_default();
            prev_kinds.insert(d.stable_id.clone(), state.active_reason.kind());

            let changed = update_pause_with_cooldown(state, detected, now, hold);
            if changed && self.cfg.pause.per_monitor {
                match state.active_reason.label() {
                    Some(ref label) => {
                        log::info!("Auto-pause engaged on {}: {label}", d.friendly_name);
                    }
                    None => {
                        log::info!(
                            "Auto-pause disengaged on {}; resuming schedule",
                            d.friendly_name
                        );
                    }
                }
            }
            if pause_priority(&state.active_reason) > pause_priority(&combined) {
                combined = state.active_reason.clone();
            }
        }

        if combined != self.last_combined_pause {
            if !self.cfg.pause.per_monitor {
                match combined.label() {
                    Some(ref label) => log::info!("Auto-pause engaged: {label}"),
                    None => log::info!("Auto-pause disengaged; resuming schedule"),
                }
            }
            self.last_combined_pause = combined.clone();
        }

        self.update_unpause_cooldown_timer(now);
        (combined, prev_kinds)
    }

    fn evaluate_now(&mut self, start_smooth_ramp: bool) -> crate::engine::EngineDecision {
        let utc_now = Utc::now();
        let local_time = Local::now().time();

        let solar = calculate_solar_position(
            utc_now,
            self.cfg.location.latitude,
            self.cfg.location.longitude,
        );
        let weather_sample = self.weather_worker.live_sample(
            self.cfg.location.latitude,
            self.cfg.location.longitude,
            utc_now,
            self.cfg.weather.enabled,
        );
        let lux_est = estimate_lux(weather_sample.as_ref(), solar.elevation_deg);
        let (combined_pause, prev_kinds) = self.update_pauses();
        let auto_pause = combined_pause.kind();

        let decision = self.engine.evaluate(
            &EvalInput {
                utc_now,
                local_time,
                solar_elevation_deg: solar.elevation_deg,
                estimated_lux: lux_est.lux,
                auto_pause,
            },
            &self.cfg,
        );

        if self.last_theme != Some(decision.theme) || self.force_wallpaper_apply {
            if let Err(err) =
                apply_windows_theme(decision.theme, &self.cfg.theme, self.force_wallpaper_apply)
            {
                log::warn!("Theme apply error: {err}");
            } else {
                self.last_theme = Some(decision.theme);
                self.force_wallpaper_apply = false;
            }
        }

        if decision.should_apply_kelvin {
            self.engine.mark_kelvin_applied(decision.target_kelvin);
        }

        let statuses = self.ddc_worker.snapshot_statuses();
        let status_by_id: HashMap<&str, DdcStatus> = statuses
            .iter()
            .map(|(id, snap)| (id.as_str(), snap.status))
            .collect();

        let mut raw_targets = HashMap::with_capacity(self.displays.len());
        let mut dim_scales = HashMap::with_capacity(self.displays.len());
        let mut any_needs_apply = self.force_gamma_apply;
        let mut any_snapped = self.force_gamma_apply;

        for d in &self.displays {
            if d.is_hdr {
                continue;
            }
            let disp_pause_kind = self.active_pause_kind_for(&d.stable_id);
            let (target_k, ddc_active, factor) =
                decision.profile_for_pause(disp_pause_kind, &self.cfg);
            raw_targets.insert(d.stable_id.clone(), target_k);

            let is_ddc_unsupported =
                status_by_id.get(d.stable_id.as_str()).copied() == Some(DdcStatus::Unsupported);
            let dim_scale =
                if self.cfg.ddc.software_dim_unsupported && is_ddc_unsupported && ddc_active {
                    let min_s = self.cfg.ddc.software_dim_min;
                    (min_s + factor.clamp(0.0, 1.0) * (1.0 - min_s)).clamp(0.45, 1.0)
                } else {
                    1.0
                };
            dim_scales.insert(d.stable_id.clone(), dim_scale);
            let prev_dim = self
                .last_dim_scales
                .get(&d.stable_id)
                .copied()
                .unwrap_or(1.0);
            let dim_changed = (prev_dim - dim_scale).abs() >= 0.015;

            let eff_k = self.effective_kelvin(target_k);
            let was_paused = prev_kinds.get(&d.stable_id).is_some_and(|k| k.is_paused());

            let ramp = self.ramps.entry(d.stable_id.clone()).or_default();
            let pause_kind_changed = prev_kinds.get(&d.stable_id).copied() != Some(disp_pause_kind);
            let disp_needs_update = self.force_gamma_apply
                || start_smooth_ramp
                || pause_kind_changed
                || dim_changed
                || (decision.blue_light_paused && ramp.target_kelvin != eff_k)
                || ramp.target_kelvin.abs_diff(eff_k) >= self.cfg.circadian.min_kelvin_delta
                || (!ramp.active && ramp.current_kelvin != ramp.target_kelvin);

            if disp_needs_update {
                any_needs_apply = true;
                let should_ramp = disp_pause_kind == AutoPauseKind::None
                    && (start_smooth_ramp
                        || (!self.force_gamma_apply
                            && (was_paused || ramp.current_kelvin.abs_diff(eff_k) >= 150)));
                if should_ramp {
                    ramp.start(eff_k, self.cfg.circadian.ramp_duration_ms);
                    if !ramp.active {
                        any_snapped = true;
                    }
                } else {
                    ramp.current_kelvin = eff_k;
                    ramp.target_kelvin = eff_k;
                    ramp.active = false;
                    any_snapped = true;
                }
            }
        }

        self.last_target_kelvin = raw_targets
            .values()
            .copied()
            .min()
            .unwrap_or(decision.target_kelvin);
        self.last_raw_targets = raw_targets.clone();
        self.last_dim_scales = dim_scales;

        if self.any_ramp_active() {
            // SAFETY: Starts smooth ramp timer only while at least one display is transitioning.
            unsafe {
                SetTimer(self.hwnd, TIMER_GAMMA_RAMP_ID, GAMMA_RAMP_STEP_MS, None);
            }
            if any_snapped {
                let mut immediate = HashMap::with_capacity(raw_targets.len());
                for (id, &raw_k) in &raw_targets {
                    if let Some(ramp) = self.ramps.get(id)
                        && ramp.active
                    {
                        immediate.insert(id.clone(), ramp.current_kelvin);
                    } else {
                        immediate.insert(id.clone(), raw_k);
                    }
                }
                self.last_gamma_report = apply_per_display_kelvin(
                    &self.displays,
                    &immediate,
                    &self.last_dim_scales,
                    self.last_target_kelvin,
                    self.gdi_extended_range,
                );
            }
        } else {
            // SAFETY: Stop any active ramp timer when all displays are at target.
            unsafe {
                KillTimer(self.hwnd, TIMER_GAMMA_RAMP_ID);
            }
            if any_needs_apply {
                self.last_gamma_report = apply_per_display_kelvin(
                    &self.displays,
                    &raw_targets,
                    &self.last_dim_scales,
                    self.last_target_kelvin,
                    self.gdi_extended_range,
                );
            }
        }
        self.force_gamma_apply = false;

        let partial_pause = self.partial_pause_tooltip(&decision);
        let tooltip = format_tray_tooltip(
            &decision,
            &statuses,
            self.gdi_clamped_kelvin(),
            partial_pause,
        );
        if tooltip != self.last_tooltip || decision.room_light_mode != self.last_tray_room_mode {
            self.tray
                .update_tooltip_and_icon(&tooltip, decision.room_light_mode);
            self.last_tooltip = tooltip;
            self.last_tray_room_mode = decision.room_light_mode;
        }

        decision
    }

    fn partial_pause_tooltip(
        &self,
        decision: &crate::engine::EngineDecision,
    ) -> Option<(u32, usize, bool)> {
        let mut total_sdr = 0usize;
        let mut paused_sdr = 0usize;
        let mut any_ddc_active = false;
        for d in &self.displays {
            if d.is_hdr {
                continue;
            }
            total_sdr += 1;
            let kind = self.active_pause_kind_for(&d.stable_id);
            if kind.is_paused() {
                paused_sdr += 1;
            }
            let (_, ddc_active, _) = decision.profile_for_pause(kind, &self.cfg);
            if ddc_active {
                any_ddc_active = true;
            }
        }
        if paused_sdr > 0 && paused_sdr < total_sdr {
            Some((decision.base_kelvin, paused_sdr, any_ddc_active))
        } else {
            None
        }
    }

    fn gdi_clamped_kelvin(&self) -> Option<u32> {
        if !self.gdi_extended_range && self.last_target_kelvin < GDI_SAFE_MIN_KELVIN {
            Some(GDI_SAFE_MIN_KELVIN)
        } else if self.last_gamma_report.gdi_clamped
            && self.last_gamma_report.applied_kelvin > self.last_target_kelvin
        {
            Some(self.last_gamma_report.applied_kelvin)
        } else {
            None
        }
    }

    fn apply_room_light_change(&mut self, mode: RoomLightMode, update_default_preset: bool) {
        self.engine.set_room_light_mode(mode);
        if update_default_preset && mode.is_lit() && self.cfg.room_light.default_preset != mode {
            self.cfg.room_light.default_preset = mode;
            if let Err(err) = save_config_at(&default_config_path(), &self.cfg) {
                log::warn!("Failed saving room_light.default_preset: {err}");
            }
        }
        let decision = self.evaluate_now(true);
        let targets = self.collect_ddc_targets(&decision, true);
        if !targets.is_empty() {
            self.ddc_worker.send(DdcCommand::SetTargets(targets));
        }
        log::info!(
            "Room lighting mode -> {} (target {}K, DDC factor {:.2})",
            mode.short_label(),
            decision.target_kelvin,
            decision.brightness_factor
        );
    }

    fn dispatch_ddc_updates(&mut self, force_sync: bool) -> bool {
        let decision = self.evaluate_now(false);
        let targets = self.collect_ddc_targets(&decision, force_sync);
        if targets.is_empty() {
            false
        } else {
            self.ddc_worker.send(DdcCommand::SetTargets(targets));
            true
        }
    }

    fn collect_ddc_targets(
        &mut self,
        decision: &crate::engine::EngineDecision,
        force_sync: bool,
    ) -> HashMap<String, u8> {
        self.collect_ddc_targets_matching(decision, force_sync, |_| true)
    }

    fn collect_ddc_targets_matching<F>(
        &mut self,
        decision: &crate::engine::EngineDecision,
        force_sync: bool,
        mut include: F,
    ) -> HashMap<String, u8>
    where
        F: FnMut(&str) -> bool,
    {
        let mut map = HashMap::new();
        let span = f64::from(
            self.cfg
                .ddc
                .sunny_brightness
                .saturating_sub(self.cfg.ddc.night_brightness),
        );
        for d in &self.displays {
            if d.is_hdr || !include(&d.stable_id) {
                continue;
            }
            let pause_kind = self.active_pause_kind_for(&d.stable_id);
            let (_, ddc_active, factor) = decision.profile_for_pause(pause_kind, &self.cfg);
            if !ddc_active {
                continue;
            }
            let global_pct = (f64::from(self.cfg.ddc.night_brightness) + factor * span)
                .round()
                .clamp(0.0, 100.0) as u8;
            if let Some(target) = self.engine.target_for_monitor(
                &d.stable_id,
                &d.friendly_name,
                global_pct,
                factor,
                &self.cfg,
                force_sync,
            ) {
                map.insert(d.stable_id.clone(), target);
            }
        }
        map
    }

    fn location_label(&self) -> String {
        let lat = self.cfg.location.latitude;
        let lon = self.cfg.location.longitude;
        let name = self.cfg.location.name.trim();
        let city = if !name.is_empty() {
            Some(name.to_string())
        } else if is_in_poland(lat, lon) {
            Some(nearest_station(lat, lon).name.to_string())
        } else {
            None
        };
        let suffix = if self.cfg.location.auto_detect {
            " [Auto]"
        } else {
            ""
        };
        match city {
            Some(c) => format!("{c} ({lat:.2}°, {lon:.2}°){suffix}"),
            None => format!("{lat:.2}°, {lon:.2}°{suffix}"),
        }
    }

    fn arm_topology_debounce(&self) {
        // SAFETY: Resets 1800ms one-shot debounce timer on each topology burst event.
        unsafe {
            SetTimer(
                self.hwnd,
                TIMER_TOPOLOGY_DEBOUNCE_ID,
                TOPOLOGY_DEBOUNCE_MS,
                None,
            );
        }
    }

    fn handle_topology_debounce_fired(&mut self) {
        // SAFETY: One-shot timer cleanup.
        unsafe {
            KillTimer(self.hwnd, TIMER_TOPOLOGY_DEBOUNCE_ID);
        }

        let new_displays = enumerate_displays();
        let new_ids: HashSet<String> = new_displays.iter().map(|d| d.stable_id.clone()).collect();
        let added: Vec<String> = new_ids
            .difference(&self.known_display_ids)
            .cloned()
            .collect();

        // Restore original LUTs for any monitor transitioning from SDR -> HDR so warm LUT never sticks.
        let mut new_hdr_ids = HashSet::new();
        for d in &new_displays {
            if d.is_hdr {
                if !self.prev_hdr_ids.contains(&d.stable_id) {
                    restore_original_for_display(d);
                }
                new_hdr_ids.insert(d.stable_id.clone());
            }
        }
        self.prev_hdr_ids = new_hdr_ids;

        log::info!(
            "Display topology reconfigured: {} active displays ({} new)",
            new_displays.len(),
            added.len()
        );

        self.display_pauses.retain(|id, _| new_ids.contains(id));
        self.ramps.retain(|id, _| new_ids.contains(id));
        self.last_raw_targets.retain(|id, _| new_ids.contains(id));
        self.last_dim_scales.retain(|id, _| new_ids.contains(id));
        self.displays = new_displays;
        self.known_display_ids = new_ids;

        // Force a single clean gamma LUT sync across all active non-HDR displays and keep
        // `last_gamma_report` + tooltip consistent.
        self.force_gamma_apply = true;
        self.engine.invalidate_applied_kelvin();
        let decision = self.evaluate_now(false);

        // Immediately sync all monitors (including newly connected/woken ones) on DdcWorker.
        self.engine.clear_ddc_deadband_cache();
        let targets = self.collect_ddc_targets(&decision, true);
        self.ddc_worker.send(DdcCommand::Reconfigure {
            displays: self.displays.clone(),
            targets_pct: targets,
        });

        // If waking from > 30 min sleep (wall-clock UTC survives S3/hibernation), refresh weather.
        if self.cfg.weather.enabled
            && self
                .last_weather_utc
                .is_none_or(|t| (Utc::now() - t) >= ChronoDuration::minutes(30))
        {
            let elev = self.current_solar_elevation();
            self.weather_worker.request_fetch(
                self.cfg.location.latitude,
                self.cfg.location.longitude,
                elev,
                false,
            );
        }
    }

    /// Runs once the foreground has been stable for `FG_DEBOUNCE_MS`: evaluates per-monitor pause
    /// state and unpause cooldown timers, switching changed displays immediately without a ramp
    /// when entering pause (or smoothly when exiting after cooldown).
    fn handle_foreground_settled(&mut self) {
        // SAFETY: one-shot debounce timer cleanup.
        unsafe {
            KillTimer(self.hwnd, TIMER_FG_DEBOUNCE_ID);
        }
        let prev_reasons: HashMap<String, AutoPauseReason> = self
            .displays
            .iter()
            .map(|d| {
                let reason = self
                    .display_pauses
                    .get(&d.stable_id)
                    .map(|s| s.active_reason.clone())
                    .unwrap_or(AutoPauseReason::None);
                (d.stable_id.clone(), reason)
            })
            .collect();
        let prev_kinds: HashMap<String, AutoPauseKind> = self
            .displays
            .iter()
            .map(|d| {
                (
                    d.stable_id.clone(),
                    self.active_pause_kind_for(&d.stable_id),
                )
            })
            .collect();

        let decision = self.evaluate_now(false);

        let mut any_reason_changed = false;
        let mut changed_kind_ids = HashSet::new();
        let mut any_game_active = false;
        for d in &self.displays {
            let new_reason = self
                .display_pauses
                .get(&d.stable_id)
                .map(|s| &s.active_reason)
                .unwrap_or(&AutoPauseReason::None);
            if prev_reasons.get(&d.stable_id) != Some(new_reason) {
                any_reason_changed = true;
            }
            let new_kind = new_reason.kind();
            if prev_kinds.get(&d.stable_id).copied() != Some(new_kind) {
                changed_kind_ids.insert(d.stable_id.clone());
            }
            if new_kind == AutoPauseKind::GameOrFullscreen {
                any_game_active = true;
            }
        }

        if !changed_kind_ids.is_empty() {
            let targets = self
                .collect_ddc_targets_matching(&decision, true, |id| changed_kind_ids.contains(id));
            if !targets.is_empty() {
                self.ddc_worker.send(DdcCommand::SetTargets(targets));
            }
        }

        // Only run the short gamma drift check on pause transitions or while a game/fullscreen
        // window is active (avoids polling GetDeviceGammaRamp on ordinary desktop alt-tabs).
        if any_reason_changed || any_game_active {
            self.verify_rounds_left = GAMMA_VERIFY_ROUNDS;
            // SAFETY: valid HWND and positive interval.
            unsafe {
                SetTimer(
                    self.hwnd,
                    TIMER_GAMMA_VERIFY_ID,
                    GAMMA_VERIFY_INTERVAL_MS,
                    None,
                );
            }
        }
    }

    fn handle_gamma_verify_tick(&mut self) {
        if !self.any_ramp_active() {
            super::gamma::reapply_if_drifted(&self.displays);
        }
        self.verify_rounds_left = self.verify_rounds_left.saturating_sub(1);
        if self.verify_rounds_left == 0 {
            // SAFETY: stop the short-lived verify timer; idle CPU stays at zero.
            unsafe {
                KillTimer(self.hwnd, TIMER_GAMMA_VERIFY_ID);
            }
        }
    }

    fn handle_gamma_ramp_tick(&mut self) {
        let mut targets = HashMap::with_capacity(self.displays.len());
        for d in &self.displays {
            if d.is_hdr {
                continue;
            }
            let raw_k = self
                .last_raw_targets
                .get(&d.stable_id)
                .copied()
                .unwrap_or(self.last_target_kelvin);
            if let Some(ramp) = self.ramps.get_mut(&d.stable_id) {
                if ramp.active {
                    let (step_k, done) = ramp.step(GAMMA_RAMP_STEP_MS);
                    // Pass raw target Kelvin on the final tick so `gdi_clamped` stays exact.
                    targets.insert(d.stable_id.clone(), if done { raw_k } else { step_k });
                } else {
                    targets.insert(d.stable_id.clone(), raw_k);
                }
            } else {
                targets.insert(d.stable_id.clone(), raw_k);
            }
        }
        self.last_gamma_report = apply_per_display_kelvin(
            &self.displays,
            &targets,
            &self.last_dim_scales,
            self.last_target_kelvin,
            self.gdi_extended_range,
        );
        if !self.any_ramp_active() {
            // SAFETY: Kill high-frequency timer immediately once all smooth ramps finish.
            unsafe {
                KillTimer(self.hwnd, TIMER_GAMMA_RAMP_ID);
            }
            let _ = self.evaluate_now(false);
        }
    }

    fn handle_tray_command(&mut self, cmd: u32) {
        match cmd {
            CMD_ROOM_TOGGLE => {
                let next = self
                    .engine
                    .toggle_light_room(self.cfg.room_light.default_preset);
                self.apply_room_light_change(next, false);
            }
            CMD_ROOM_OFF => self.apply_room_light_change(RoomLightMode::Off, false),
            CMD_ROOM_WARM => self.apply_room_light_change(RoomLightMode::Warm, true),
            CMD_ROOM_NEUTRAL => self.apply_room_light_change(RoomLightMode::Neutral, true),
            CMD_ROOM_AUTO_RESET => {
                self.cfg.room_light.auto_reset_at_dawn = !self.cfg.room_light.auto_reset_at_dawn;
                if let Err(err) = save_config_at(&default_config_path(), &self.cfg) {
                    log::warn!("Failed saving auto_reset_at_dawn setting: {err}");
                }
                log::info!(
                    "Room light auto-reset at dawn -> {}",
                    self.cfg.room_light.auto_reset_at_dawn
                );
            }
            CMD_ROOM_SCHEDULE => {
                self.cfg.room_light.schedule_enabled = !self.cfg.room_light.schedule_enabled;
                if let Err(err) = save_config_at(&default_config_path(), &self.cfg) {
                    log::warn!("Failed saving room_light.schedule_enabled: {err}");
                }
                self.engine
                    .set_room_light_mode_from_config(self.engine.room_light_mode);
                let decision = self.evaluate_now(true);
                let targets = self.collect_ddc_targets(&decision, true);
                if !targets.is_empty() {
                    self.ddc_worker.send(DdcCommand::SetTargets(targets));
                }
                log::info!(
                    "Room light evening schedule ({}–{}) -> {}",
                    self.cfg.room_light.schedule_start,
                    self.cfg.room_light.schedule_end,
                    self.cfg.room_light.schedule_enabled
                );
            }
            CMD_THEME_AUTO => {
                self.engine.set_theme_override(ThemeMode::Auto);
                self.dispatch_ddc_updates(false);
            }
            CMD_THEME_LIGHT => {
                self.engine.set_theme_override(ThemeMode::ForceLight);
                self.dispatch_ddc_updates(false);
            }
            CMD_THEME_DARK => {
                self.engine.set_theme_override(ThemeMode::ForceDark);
                self.dispatch_ddc_updates(false);
            }
            CMD_BLUE_ACTIVE => {
                self.engine.set_blue_light_mode(BlueLightMode::Active);
                let _ = self.evaluate_now(true);
            }
            CMD_BLUE_PAUSE_1H => {
                self.engine.set_blue_light_mode(BlueLightMode::PausedUntil(
                    Utc::now() + ChronoDuration::hours(1),
                ));
                let _ = self.evaluate_now(true);
            }
            CMD_BLUE_PAUSE_DAWN => {
                self.engine
                    .set_blue_light_mode(BlueLightMode::PausedUntilDawn);
                let _ = self.evaluate_now(true);
            }
            CMD_BLUE_DISABLED => {
                self.engine.set_blue_light_mode(BlueLightMode::Disabled);
                let _ = self.evaluate_now(true);
            }
            CMD_BLUE_UNLOCK_GDI => {
                if launch_unlock_gdi_gamma_uac() {
                    log::info!(
                        "Launched UAC prompt to set GdiICMGammaRange=256; sign out and back in for full <3300K range"
                    );
                    show_info_message(
                        self.hwnd,
                        "LumaSync — Full Warm Range",
                        "GdiICMGammaRange=256 has been requested.\nPlease sign out and back in (or reboot) for Windows to unlock temperatures below 3300K.",
                    );
                } else {
                    log::warn!("GdiICMGammaRange UAC elevation was canceled or failed");
                }
            }
            CMD_DDC_AUTO => {
                self.engine.set_ddc_mode(DdcMode::Auto);
                self.dispatch_ddc_updates(true);
            }
            CMD_DDC_PAUSE_1H => {
                self.engine
                    .set_ddc_mode(DdcMode::PausedUntil(Utc::now() + ChronoDuration::hours(1)));
                let _ = self.evaluate_now(false);
            }
            CMD_DDC_DISABLED => {
                self.engine.set_ddc_mode(DdcMode::Disabled);
                let _ = self.evaluate_now(false);
            }
            CMD_DDC_SOFTWARE_DIM => {
                self.cfg.ddc.software_dim_unsupported = !self.cfg.ddc.software_dim_unsupported;
                if let Err(err) = save_config_at(&default_config_path(), &self.cfg) {
                    log::warn!("Failed saving ddc.software_dim_unsupported: {err}");
                }
                self.force_gamma_apply = true;
                let _ = self.evaluate_now(true);
                log::info!(
                    "Software dimming for non-DDC monitors -> {}",
                    self.cfg.ddc.software_dim_unsupported
                );
            }
            CMD_OPEN_NIGHT_LIGHT => {
                open_windows_night_light_settings();
            }
            CMD_DDC_CALIBRATE_CURRENT => {
                log::info!("Reading current monitor brightness to calibrate Day Max (100%)");
                self.ddc_worker
                    .send(DdcCommand::ReadCurrentBrightness(CalibrationKind::DayMax));
            }
            CMD_DDC_CALIBRATE_NIGHT_MIN => {
                log::info!("Reading current monitor brightness to calibrate Night Min (0%)");
                self.ddc_worker
                    .send(DdcCommand::ReadCurrentBrightness(CalibrationKind::NightMin));
            }
            CMD_REFRESH_ALL => {
                if self.cfg.weather.enabled {
                    let elev = self.current_solar_elevation();
                    self.last_imgw_attempt_utc = None;
                    self.weather_retry_attempt = 0;
                    self.weather_worker.request_fetch(
                        self.cfg.location.latitude,
                        self.cfg.location.longitude,
                        elev,
                        true,
                    );
                }
                self.handle_topology_debounce_fired();
            }
            CMD_DETECT_LOCATION => {
                log::info!("Requesting one-shot IP location detection");
                self.weather_worker.request_detect_location();
            }
            CMD_OPEN_CONFIG => {
                open_file_in_shell(&default_config_path());
            }
            CMD_OPEN_LOG => {
                open_file_in_shell(&default_log_path());
            }
            CMD_RELOAD_CONFIG => {
                let (new_cfg, err) = load_or_create_at(&default_config_path());
                if let Some(msg) = err {
                    log::warn!("Config reload error: {msg}");
                } else {
                    let coords_changed = (new_cfg.location.latitude - self.cfg.location.latitude)
                        .abs()
                        > 0.01
                        || (new_cfg.location.longitude - self.cfg.location.longitude).abs() > 0.01;
                    let weather_newly_enabled =
                        !self.cfg.weather.enabled && new_cfg.weather.enabled;
                    set_log_level(parse_log_level(&new_cfg.general.log_level));
                    self.engine.last_active_room_preset = new_cfg.room_light.default_preset;
                    self.engine
                        .set_room_light_mode_from_config(new_cfg.room_light.mode);
                    self.cfg = new_cfg;
                    self.gdi_extended_range = is_extended_gamma_range_enabled();
                    self.force_gamma_apply = true;
                    self.force_wallpaper_apply = true;
                    self.last_theme = None;
                    self.weather_worker.update_config(&self.cfg);
                    self.register_room_hotkey();
                    self.start_timers();
                    self.engine.clear_ddc_deadband_cache();
                    if coords_changed || weather_newly_enabled {
                        self.last_weather_utc = None;
                        self.last_imgw_attempt_utc = None;
                        self.weather_retry_attempt = 0;
                        if self.cfg.weather.enabled {
                            let elev = self.current_solar_elevation();
                            self.weather_worker.request_fetch(
                                self.cfg.location.latitude,
                                self.cfg.location.longitude,
                                elev,
                                true,
                            );
                        }
                    }
                    let decision = self.evaluate_now(true);
                    let targets = self.collect_ddc_targets(&decision, true);
                    if !targets.is_empty() {
                        self.ddc_worker.send(DdcCommand::SetTargets(targets));
                    }
                    log::info!("Reloaded config.toml");
                }
            }
            CMD_TOGGLE_AUTOSTART => {
                let target = !autostart::is_enabled();
                if let Err(err) = autostart::set_enabled(target) {
                    log::warn!("Failed toggling Windows autostart: {err}");
                }
            }
            CMD_EXIT => {
                self.shutdown_cleanly();
                // SAFETY: Posts WM_QUIT to exit GetMessageW loop.
                unsafe {
                    PostQuitMessage(0);
                }
            }
            _ => {}
        }
    }

    fn shutdown_cleanly(&mut self) {
        if self.shutting_down {
            return;
        }
        self.shutting_down = true;
        log::info!("Shutting down LumaSync; restoring original gamma LUTs");

        EVENT_HWND.store(0, Ordering::SeqCst);
        // SAFETY: Cancels timers first so no ramp/verify tick can overwrite restored LUTs.
        unsafe {
            KillTimer(self.hwnd, TIMER_EVAL_ID);
            KillTimer(self.hwnd, TIMER_WEATHER_ID);
            KillTimer(self.hwnd, TIMER_WEATHER_RETRY_ID);
            KillTimer(self.hwnd, TIMER_TOPOLOGY_DEBOUNCE_ID);
            KillTimer(self.hwnd, TIMER_GAMMA_RAMP_ID);
            KillTimer(self.hwnd, TIMER_FG_DEBOUNCE_ID);
            KillTimer(self.hwnd, TIMER_GAMMA_VERIFY_ID);
            KillTimer(self.hwnd, TIMER_UNPAUSE_COOLDOWN_ID);
        }

        // Restore original gamma LUTs IMMEDIATELY (< 2 ms) before waiting on background threads
        // so WM_ENDSESSION or installer upgrades never terminate the process with tinted screens.
        restore_all_original_ramps();

        self.unregister_room_hotkey();
        // SAFETY: Unregisters all Win32 hooks/listeners owned by `self.hwnd`.
        unsafe {
            if !self.win_event_hook.is_null() {
                UnhookWinEvent(self.win_event_hook);
                self.win_event_hook = std::ptr::null_mut();
            }
            if !self.dev_notify.is_null() {
                UnregisterDeviceNotification(self.dev_notify);
                self.dev_notify = std::ptr::null_mut();
            }
            if self.power_notify != 0 {
                UnregisterPowerSettingNotification(self.power_notify);
                self.power_notify = 0;
            }
            if self.wts_registered {
                WTSUnRegisterSessionNotification(self.hwnd);
                self.wts_registered = false;
            }
        }

        self.tray.remove();
        self.ddc_worker.shutdown();
        self.weather_worker.shutdown();
    }
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    _hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    if event == EVENT_SYSTEM_FOREGROUND {
        let target = EVENT_HWND.load(Ordering::Relaxed);
        if target != 0 {
            // SAFETY: `target` is valid while message loop runs (cleared before shutdown).
            unsafe {
                PostMessageW(target as HWND, WM_APP_FOREGROUND, 0, 0);
            }
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CREATE {
        return 0;
    }

    // SAFETY: GWLP_USERDATA stores `*mut AppController` for the window's lifetime.
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut AppController;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let app = unsafe { &mut *ptr };

    match msg {
        WM_TIMER => {
            match wparam {
                TIMER_EVAL_ID => {
                    let sent = app.dispatch_ddc_updates(false);
                    if !sent && app.ddc_worker.has_pending_retries() {
                        app.ddc_worker.send(DdcCommand::RetryPending);
                    }
                    if !app.any_ramp_active() {
                        super::gamma::reapply_if_drifted(&app.displays);
                    }
                    if app.cfg.weather.enabled {
                        let now_utc = Utc::now();
                        let elev = app.current_solar_elevation();
                        if elev > -6.0
                            && app.weather_retry_attempt == 0
                            && app
                                .last_imgw_attempt_utc
                                .is_none_or(|t| (now_utc - t) >= ChronoDuration::minutes(15))
                            && app.weather_worker.needs_imgw_refresh(
                                app.cfg.location.latitude,
                                app.cfg.location.longitude,
                                now_utc,
                                &app.cfg,
                            )
                        {
                            app.last_imgw_attempt_utc = Some(now_utc);
                            app.weather_worker.request_fetch(
                                app.cfg.location.latitude,
                                app.cfg.location.longitude,
                                elev,
                                false,
                            );
                        }
                    }
                }
                TIMER_FG_DEBOUNCE_ID => app.handle_foreground_settled(),
                TIMER_UNPAUSE_COOLDOWN_ID => {
                    // SAFETY: one-shot cooldown timer cleanup.
                    unsafe {
                        KillTimer(hwnd, TIMER_UNPAUSE_COOLDOWN_ID);
                    }
                    app.handle_foreground_settled();
                }
                TIMER_GAMMA_VERIFY_ID => app.handle_gamma_verify_tick(),
                TIMER_WEATHER_ID => {
                    if app.cfg.weather.enabled {
                        app.weather_retry_attempt = 0;
                        app.last_imgw_attempt_utc = None;
                        let elev = app.current_solar_elevation();
                        app.weather_worker.request_fetch(
                            app.cfg.location.latitude,
                            app.cfg.location.longitude,
                            elev,
                            false,
                        );
                    }
                }
                TIMER_WEATHER_RETRY_ID => {
                    // SAFETY: one-shot backoff retry timer cleanup.
                    unsafe {
                        KillTimer(hwnd, TIMER_WEATHER_RETRY_ID);
                    }
                    if app.cfg.weather.enabled {
                        let elev = app.current_solar_elevation();
                        app.weather_worker.request_fetch(
                            app.cfg.location.latitude,
                            app.cfg.location.longitude,
                            elev,
                            false,
                        );
                    }
                }
                TIMER_TOPOLOGY_DEBOUNCE_ID => app.handle_topology_debounce_fired(),
                TIMER_GAMMA_RAMP_ID => app.handle_gamma_ramp_tick(),
                _ => {}
            }
            0
        }
        WM_DISPLAYCHANGE => {
            log::debug!("WM_DISPLAYCHANGE received");
            app.arm_topology_debounce();
            0
        }
        WM_DEVICECHANGE => {
            let ev = wparam as u32;
            if (ev == DBT_DEVICEARRIVAL || ev == DBT_DEVICEREMOVECOMPLETE) && lparam != 0 {
                // SAFETY: `lparam` points to DEV_BROADCAST_HDR when device arrival/removal fires.
                let hdr = unsafe { &*(lparam as *const DEV_BROADCAST_HDR) };
                if hdr.dbch_devicetype == DBT_DEVTYP_DEVICEINTERFACE {
                    log::debug!("WM_DEVICECHANGE monitor interface event ({ev:#x})");
                    app.arm_topology_debounce();
                }
            }
            0
        }
        WM_POWERBROADCAST => {
            let pbt = wparam as u32;
            if pbt == PBT_APMRESUMEAUTOMATIC || pbt == PBT_APMRESUMESUSPEND {
                log::info!(
                    "System resume detected (PBT {pbt}); scheduling topology & weather sync"
                );
                app.arm_topology_debounce();
            } else if pbt == PBT_POWERSETTINGCHANGE && lparam != 0 {
                // SAFETY: `lparam` points to `POWERBROADCAST_SETTING`.
                let pbs = unsafe { &*(lparam as *const POWERBROADCAST_SETTING) };
                if guid_eq(&pbs.PowerSetting, &GUID_CONSOLE_DISPLAY_STATE) && pbs.DataLength >= 4 {
                    // SAFETY: Data has at least 4 bytes representing DWORD display state (0=Off, 1=On, 2=Dimmed).
                    let state = unsafe { *(pbs.Data.as_ptr().cast::<u32>()) };
                    if state == 1 {
                        log::info!("Console display woke ON; scheduling topology re-sync");
                        app.arm_topology_debounce();
                    }
                }
            }
            1
        }
        WM_WTSSESSION_CHANGE => {
            if wparam as u32 == WTS_SESSION_UNLOCK {
                log::info!("Session unlocked; re-syncing gamma LUT & displays");
                app.arm_topology_debounce();
            }
            0
        }
        WM_APP_WEATHER_READY => {
            if app.weather_worker.last_fetch_succeeded() {
                app.last_weather_utc = Some(Utc::now());
                app.last_imgw_attempt_utc = None;
                app.weather_retry_attempt = 0;
                // SAFETY: cancel pending backoff timer once fetch succeeds.
                unsafe {
                    KillTimer(hwnd, TIMER_WEATHER_RETRY_ID);
                }
            } else {
                let idx = app.weather_retry_attempt as usize;
                if let Some(&delay_ms) = WEATHER_RETRY_BACKOFF_MS.get(idx) {
                    app.weather_retry_attempt = app.weather_retry_attempt.saturating_add(1);
                    log::info!(
                        "Weather fetch failed; scheduling retry #{} in {}s",
                        app.weather_retry_attempt,
                        delay_ms / 1000
                    );
                    // SAFETY: arm one-shot retry timer on live HWND.
                    unsafe {
                        SetTimer(hwnd, TIMER_WEATHER_RETRY_ID, delay_ms, None);
                    }
                }
            }
            app.dispatch_ddc_updates(false);
            0
        }
        WM_APP_DDC_STATUS => {
            let _ = app.evaluate_now(false);
            0
        }
        WM_APP_LOCATION_READY => {
            if let Some(coords) = app.weather_worker.take_detected_location() {
                app.cfg.location.latitude = coords.latitude;
                app.cfg.location.longitude = coords.longitude;
                if let Some(city) = coords.city {
                    app.cfg.location.name = city;
                }
                app.cfg.sanitize();
                app.weather_worker.update_config(&app.cfg);
                if let Err(err) = save_config_at(&default_config_path(), &app.cfg) {
                    log::warn!("Failed saving detected location to config.toml: {err}");
                }
                log::info!("Updated location to {}", app.location_label());
                app.last_weather_utc = None;
                app.last_imgw_attempt_utc = None;
                app.weather_retry_attempt = 0;
                if app.cfg.weather.enabled {
                    let elev = app.current_solar_elevation();
                    app.weather_worker.request_fetch(
                        app.cfg.location.latitude,
                        app.cfg.location.longitude,
                        elev,
                        true,
                    );
                }
                app.dispatch_ddc_updates(false);
            } else {
                log::warn!("IP location detection failed; keeping current coordinates");
            }
            0
        }
        WM_APP_DDC_CALIBRATED => {
            if let Some((kind, readings)) = app.ddc_worker.take_calibrated_readings()
                && !readings.is_empty()
            {
                for (id, friendly_name, current_pct) in readings {
                    match kind {
                        CalibrationKind::DayMax => {
                            log::info!(
                                "Calibrated Day Max for {} ({}) -> day_max={}%",
                                friendly_name,
                                id,
                                current_pct.clamp(10, 100)
                            );
                            app.cfg
                                .calibrate_monitor_day_max(id, friendly_name, current_pct);
                        }
                        CalibrationKind::NightMin => {
                            log::info!(
                                "Calibrated Night Min for {} ({}) -> night_min={}%",
                                friendly_name,
                                id,
                                current_pct.min(95)
                            );
                            app.cfg
                                .calibrate_monitor_night_min(id, friendly_name, current_pct);
                        }
                    }
                }
                app.cfg.sanitize();
                if let Err(err) = save_config_at(&default_config_path(), &app.cfg) {
                    log::warn!("Failed saving calibrated monitor profiles: {err}");
                }
                app.engine.clear_ddc_deadband_cache();
                app.dispatch_ddc_updates(true);
            }
            0
        }
        WM_HOTKEY => {
            if wparam as i32 == HOTKEY_ROOM_TOGGLE_ID {
                app.handle_tray_command(CMD_ROOM_TOGGLE);
            }
            0
        }
        WM_APP_FOREGROUND => {
            // Debounce rapid alt-tab bursts: restart a short one-shot timer; real work happens once.
            // SAFETY: valid HWND and positive interval.
            unsafe {
                SetTimer(hwnd, TIMER_FG_DEBOUNCE_ID, FG_DEBOUNCE_MS, None);
            }
            0
        }
        WM_APP_TRAY => {
            let ev = (lparam & 0xFFFF) as u32;
            if ev == WM_RBUTTONUP || ev == WM_LBUTTONUP {
                let decision = app.evaluate_now(false);
                let statuses = app.ddc_worker.snapshot_statuses();
                let status_by_id: HashMap<&str, DdcStatus> = statuses
                    .iter()
                    .map(|(id, snap)| (id.as_str(), snap.status))
                    .collect();
                let monitor_lines: Vec<MonitorTrayLine> = app
                    .displays
                    .iter()
                    .map(|d| {
                        let status = status_by_id
                            .get(d.stable_id.as_str())
                            .copied()
                            .unwrap_or(DdcStatus::Probing);
                        if d.is_hdr {
                            let ddc_label = if status == DdcStatus::Probing {
                                "HDR (DDC skipped)".to_string()
                            } else {
                                status.short_label()
                            };
                            return MonitorTrayLine {
                                friendly_name: d.friendly_name.clone(),
                                kelvin_label: "Bypassed (HDR)".to_string(),
                                ddc_label,
                            };
                        }
                        let raw_k = app
                            .last_raw_targets
                            .get(&d.stable_id)
                            .copied()
                            .unwrap_or(decision.target_kelvin);
                        let mut kelvin_label =
                            if !app.gdi_extended_range && raw_k < GDI_SAFE_MIN_KELVIN {
                                format!("{raw_k}K (cap {GDI_SAFE_MIN_KELVIN}K)")
                            } else {
                                format!("{raw_k}K")
                            };
                        if let Some(pause_state) = app.display_pauses.get(&d.stable_id) {
                            match pause_state.active_reason {
                                AutoPauseReason::ExcludedProcess(_) => {
                                    kelvin_label.push_str(" [Excluded]")
                                }
                                AutoPauseReason::GamePath(_) => kelvin_label.push_str(" [Game]"),
                                AutoPauseReason::D3dFullscreen(_)
                                | AutoPauseReason::BorderlessFullscreen(_) => {
                                    kelvin_label.push_str(" [Fullscreen]")
                                }
                                AutoPauseReason::None => {}
                            }
                        }
                        let ddc_label = if app.cfg.ddc.software_dim_unsupported
                            && status == DdcStatus::Unsupported
                        {
                            let requested_dim = app
                                .last_dim_scales
                                .get(&d.stable_id)
                                .copied()
                                .unwrap_or(1.0);
                            let eff_k = app.effective_kelvin(raw_k);
                            let eff_dim = compute_software_dim_scale(
                                requested_dim,
                                kelvin_to_rgb(eff_k),
                                app.gdi_extended_range,
                            );
                            format!("Soft Dim {}%", (eff_dim * 100.0).round() as u32)
                        } else {
                            status.short_label()
                        };
                        MonitorTrayLine {
                            friendly_name: d.friendly_name.clone(),
                            kelvin_label,
                            ddc_label,
                        }
                    })
                    .collect();

                let windows_night_light_active = is_windows_night_light_active();
                if windows_night_light_active && !app.night_light_warned {
                    log::warn!(
                        "Windows Night Light is active; it may stack with LumaSync's color temperature filter"
                    );
                    app.night_light_warned = true;
                } else if !windows_night_light_active {
                    app.night_light_warned = false;
                }

                let weather_status_label = app
                    .weather_worker
                    .source_status(
                        app.cfg.location.latitude,
                        app.cfg.location.longitude,
                        Utc::now(),
                        &app.cfg,
                    )
                    .label();
                let theme_mode = app.engine.theme_override.unwrap_or(app.cfg.theme.mode);
                let loc_label = app.location_label();
                let pause_label = app.last_combined_pause.label();
                let toggle_preset = if app.engine.last_active_room_preset.is_lit() {
                    app.engine.last_active_room_preset
                } else {
                    app.cfg.room_light.default_preset
                };
                let schedule_label = format!(
                    "{}–{}",
                    app.cfg.room_light.schedule_start.trim(),
                    app.cfg.room_light.schedule_end.trim()
                );
                let hotkey_label = app
                    .hotkey_registered
                    .then_some(app.cfg.room_light.hotkey.trim())
                    .filter(|s| !s.is_empty());
                let menu_state = TrayMenuState {
                    decision: &decision,
                    location_label: &loc_label,
                    weather_status_label,
                    pause_reason: pause_label.as_deref(),
                    theme_mode,
                    room_mode: app.engine.room_light_mode,
                    toggle_preset,
                    room_auto_reset: app.cfg.room_light.auto_reset_at_dawn,
                    room_schedule_enabled: app.cfg.room_light.schedule_enabled,
                    room_schedule_label: &schedule_label,
                    room_hotkey_label: hotkey_label,
                    blue_mode: app.engine.blue_light_mode,
                    ddc_mode: app.engine.ddc_mode,
                    software_dim_unsupported: app.cfg.ddc.software_dim_unsupported,
                    windows_night_light_active,
                    monitor_lines: &monitor_lines,
                    autostart_enabled: autostart::is_enabled(),
                    gdi_clamped_kelvin: app.gdi_clamped_kelvin(),
                    gdi_extended_range: is_extended_gamma_range_enabled(),
                };
                if let Some(cmd) = show_context_menu(hwnd, &menu_state) {
                    app.handle_tray_command(cmd);
                }
            }
            0
        }
        WM_QUERYENDSESSION => 1,
        WM_ENDSESSION => {
            if wparam != 0 {
                app.shutdown_cleanly();
            }
            0
        }
        WM_CLOSE => {
            app.shutdown_cleanly();
            unsafe {
                DestroyWindow(hwnd);
            }
            0
        }
        WM_DESTROY => {
            app.shutdown_cleanly();
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                PostQuitMessage(0);
            }
            0
        }
        other => {
            let tb_msg = TASKBAR_CREATED_MSG.load(Ordering::Relaxed);
            if tb_msg != 0 && other == tb_msg {
                log::info!("TaskbarCreated received; re-registering System Tray icon");
                let decision = app.evaluate_now(false);
                let statuses = app.ddc_worker.snapshot_statuses();
                let partial_pause = app.partial_pause_tooltip(&decision);
                app.tray.readd_after_explorer_restart(
                    &format_tray_tooltip(
                        &decision,
                        &statuses,
                        app.gdi_clamped_kelvin(),
                        partial_pause,
                    ),
                    decision.room_light_mode,
                );
                app.last_tray_room_mode = decision.room_light_mode;
                0
            } else {
                unsafe { DefWindowProcW(hwnd, other, wparam, lparam) }
            }
        }
    }
}

struct WindowGuard(HWND);

impl Drop for WindowGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an HWND created by `CreateWindowExW` on this thread.
            unsafe {
                SetWindowLongPtrW(self.0, GWLP_USERDATA, 0);
                DestroyWindow(self.0);
            }
        }
    }
}

/// Runs the blocking, zero-CPU-idle Win32 message loop until exit.
pub fn run_message_loop(cfg: Config, needs_async_loc_detect: bool) -> Result<(), String> {
    // SAFETY: Called before creating any window or querying display/monitor metrics so
    // mixed-DPI setups (e.g. 4K + 1080p) report exact physical pixel rects and crisp tray icons.
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let class_name = to_wide_null("LumaSyncEventWindowClass");
    let title = to_wide_null("LumaSync");
    // SAFETY: Null pointer returns handle of the current executable module.
    let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };

    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinstance,
        lpszClassName: class_name.as_ptr(),
        ..Default::default()
    };

    // SAFETY: Valid `WNDCLASSEXW` structure with static `wnd_proc` and NUL-terminated class name.
    let atom = unsafe { RegisterClassExW(&wc) };
    if atom == 0 {
        return Err(format!(
            "RegisterClassExW failed: {}",
            super::last_os_error()
        ));
    }

    // Hidden top-level window (NOT HWND_MESSAGE) so OS broadcasts like
    // WM_DISPLAYCHANGE, WM_POWERBROADCAST, and WM_ENDSESSION are delivered.
    // SAFETY: Valid registered class name and module instance.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        return Err(format!(
            "CreateWindowExW failed: {}",
            super::last_os_error()
        ));
    }
    let _hwnd_guard = WindowGuard(hwnd);

    let tb_name = to_wide_null("TaskbarCreated");
    // SAFETY: Null-terminated window message name.
    TASKBAR_CREATED_MSG.store(
        unsafe { RegisterWindowMessageW(tb_name.as_ptr()) },
        Ordering::Relaxed,
    );

    let mut controller = Box::new(AppController::new(hwnd, cfg, needs_async_loc_detect)?);
    let raw_ptr = (&mut *controller as *mut AppController) as isize;
    // SAFETY: Associates `controller` with `hwnd` for the duration of the message loop.
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw_ptr);
    }

    let mut msg = MSG::default();
    loop {
        // SAFETY: `GetMessageW` blocks in kernel wait (0.0% idle CPU) until a message arrives.
        let res = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
        if res <= 0 {
            break;
        }
        // SAFETY: Valid `MSG` from `GetMessageW`.
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Ensure controller drops and restores LUTs cleanly even if loop exited unexpectedly.
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
    }
    controller.shutdown_cleanly();
    drop(controller);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excluded_process_matches_full_paths_case_insensitively() {
        let excluded = vec![
            "Photoshop.exe".to_string(),
            "Lightroom.exe".to_string(),
            "Resolve.exe".to_string(),
        ];
        assert!(is_process_excluded(
            r"C:\Program Files\Adobe\Adobe Photoshop 2025\photoshop.exe",
            &excluded
        ));
        assert!(is_process_excluded("Resolve.exe", &excluded));
        assert!(!is_process_excluded(
            r"C:\Windows\System32\notepad.exe",
            &excluded
        ));
        assert!(!is_process_excluded("", &excluded));
    }

    #[test]
    fn borderless_fullscreen_and_game_path_detection_work() {
        // 1920x1080 borderless popup covering full monitor -> true
        assert!(is_borderless_fullscreen_window(
            (0, 0, 1920, 1080),
            (0, 0, 1920, 1080),
            (0, 0, 1920, 1080),
            0x9000_0000 // WS_POPUP | WS_VISIBLE (no WS_CAPTION, no WS_THICKFRAME)
        ));
        // Game covering taskbar (`work_rect` shorter than `mon_rect`) even with caption/frame bits -> true
        assert!(is_borderless_fullscreen_window(
            (0, 0, 1920, 1080),
            (0, 0, 1920, 1080),
            (0, 0, 1920, 1032),
            WS_CAPTION | WS_THICKFRAME
        ));
        // Normal maximized app stopping above taskbar (`0..1032`) -> false
        assert!(!is_borderless_fullscreen_window(
            (0, 0, 1920, 1032),
            (0, 0, 1920, 1080),
            (0, 0, 1920, 1032),
            WS_CAPTION | WS_THICKFRAME
        ));
        // Standard maximized desktop app with auto-hide taskbar (`work_rect == mon_rect`) -> false
        assert!(!is_borderless_fullscreen_window(
            (0, 0, 1920, 1080),
            (0, 0, 1920, 1080),
            (0, 0, 1920, 1080),
            WS_CAPTION | WS_THICKFRAME
        ));
        // Windowed borderless app smaller than monitor -> false
        assert!(!is_borderless_fullscreen_window(
            (100, 100, 1380, 820),
            (0, 0, 1920, 1080),
            (0, 0, 1920, 1032),
            0x9000_0000
        ));

        let frags = crate::config::PauseConfig::default().excluded_path_fragments;
        assert!(is_game_path(
            r"D:\Games\Age of Empires II - Definitive Edition\AoE2DE_s.exe",
            &frags
        ));
        assert!(is_game_path(
            r"D:\SteamLibrary\steamapps\common\Counter-Strike Global Offensive\game\bin\win64\cs2.exe",
            &frags
        ));
        assert!(is_game_path(
            r"C:\Program Files\Epic Games\Fortnite\FortniteGame\Binaries\Win64\FortniteClient.exe",
            &frags
        ));
        assert!(!is_game_path(
            r"C:\Program Files\Mozilla Firefox\firefox.exe",
            &frags
        ));
    }

    #[test]
    fn resolve_auto_pause_prevents_false_quns_pauses_and_prioritizes_excluded() {
        let cfg = Config::default();

        // Non-fullscreen desktop apps must NOT trigger auto-pause even when QUNS_BUSY / D3D is set
        // globally by a game running in the background or on another monitor.
        assert_eq!(
            resolve_auto_pause(
                Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
                false,
                Some(QUNS_BUSY),
                &cfg,
            ),
            AutoPauseReason::None
        );
        assert_eq!(
            resolve_auto_pause(
                Some(r"C:\Windows\explorer.exe"),
                false,
                Some(QUNS_RUNNING_D3D_FULL_SCREEN),
                &cfg,
            ),
            AutoPauseReason::None
        );

        // Color-critical excluded app wins over fullscreen & QUNS_BUSY (exact 6500K + frozen DDC).
        assert_eq!(
            resolve_auto_pause(
                Some(r"C:\Program Files\Adobe\Photoshop.exe"),
                true,
                Some(QUNS_BUSY),
                &cfg,
            ),
            AutoPauseReason::ExcludedProcess("Photoshop.exe".to_string())
        );

        // Game inside a known library path stays consistently classified as GamePath (no log flap).
        assert_eq!(
            resolve_auto_pause(
                Some(r"D:\Games\Vodka\vodka.exe"),
                true,
                Some(QUNS_RUNNING_D3D_FULL_SCREEN),
                &cfg,
            ),
            AutoPauseReason::GamePath("vodka.exe".to_string())
        );

        // True fullscreen non-game app triggers D3dFullscreen / BorderlessFullscreen.
        assert_eq!(
            resolve_auto_pause(
                Some(r"C:\Apps\Cinema.exe"),
                true,
                Some(QUNS_RUNNING_D3D_FULL_SCREEN),
                &cfg,
            ),
            AutoPauseReason::D3dFullscreen(Some("Cinema.exe".to_string()))
        );
        assert_eq!(
            resolve_auto_pause(Some(r"C:\Apps\Cinema.exe"), true, None, &cfg),
            AutoPauseReason::BorderlessFullscreen("Cinema.exe".to_string())
        );
    }

    #[test]
    fn unpause_cooldown_prevents_flapping_and_expires_cleanly() {
        let mut state = DisplayPauseState::default();
        let t0 = Instant::now();
        let hold = Duration::from_secs(8);
        let launcher = AutoPauseReason::GamePath("vodka-launcher.exe".to_string());

        // Entering pause takes effect immediately with no deadline.
        assert!(update_pause_with_cooldown(
            &mut state,
            launcher.clone(),
            t0,
            hold
        ));
        assert_eq!(state.active_reason, launcher);
        assert_eq!(state.unpause_deadline, None);

        // Losing focus starts the 8s cooldown without flapping active_reason.
        assert!(!update_pause_with_cooldown(
            &mut state,
            AutoPauseReason::None,
            t0 + Duration::from_secs(2),
            hold
        ));
        assert_eq!(state.active_reason, launcher);
        assert_eq!(state.unpause_deadline, Some(t0 + Duration::from_secs(10)));

        // Still held at t+5s.
        assert!(!update_pause_with_cooldown(
            &mut state,
            AutoPauseReason::None,
            t0 + Duration::from_secs(5),
            hold
        ));
        assert_eq!(state.active_reason, launcher);

        // Re-focusing cancels the pending cooldown deadline.
        assert!(!update_pause_with_cooldown(
            &mut state,
            launcher.clone(),
            t0 + Duration::from_secs(6),
            hold
        ));
        assert_eq!(state.unpause_deadline, None);

        // Losing focus again sets a fresh deadline from t+6s -> t+14s.
        assert!(!update_pause_with_cooldown(
            &mut state,
            AutoPauseReason::None,
            t0 + Duration::from_secs(6),
            hold
        ));
        assert_eq!(state.unpause_deadline, Some(t0 + Duration::from_secs(14)));

        // Expiring once now >= deadline disengages cleanly.
        assert!(update_pause_with_cooldown(
            &mut state,
            AutoPauseReason::None,
            t0 + Duration::from_secs(14),
            hold
        ));
        assert_eq!(state.active_reason, AutoPauseReason::None);
        assert_eq!(state.unpause_deadline, None);

        // Zero hold disengages immediately.
        assert!(update_pause_with_cooldown(
            &mut state,
            launcher,
            t0 + Duration::from_secs(20),
            Duration::ZERO
        ));
        assert!(update_pause_with_cooldown(
            &mut state,
            AutoPauseReason::None,
            t0 + Duration::from_secs(21),
            Duration::ZERO
        ));
        assert_eq!(state.active_reason, AutoPauseReason::None);
    }

    #[test]
    fn unfocused_monitor_pause_keeps_fullscreen_and_excluded_only() {
        let cfg = Config::default();

        // Color-critical excluded app stays paused even when windowed on an unfocused monitor.
        assert_eq!(
            resolve_unfocused_monitor_pause(
                Some(r"C:\Program Files\Adobe\Photoshop.exe"),
                false,
                None,
                &cfg,
            ),
            AutoPauseReason::ExcludedProcess("Photoshop.exe".to_string())
        );

        // Fullscreen game stays paused on an unfocused monitor.
        assert_eq!(
            resolve_unfocused_monitor_pause(
                Some(r"D:\Games\Vodka\vodka.exe"),
                true,
                Some(QUNS_RUNNING_D3D_FULL_SCREEN),
                &cfg,
            ),
            AutoPauseReason::GamePath("vodka.exe".to_string())
        );

        // Fullscreen non-game app stays paused on an unfocused monitor.
        assert_eq!(
            resolve_unfocused_monitor_pause(
                Some(r"C:\Apps\Cinema.exe"),
                true,
                Some(QUNS_RUNNING_D3D_FULL_SCREEN),
                &cfg,
            ),
            AutoPauseReason::D3dFullscreen(Some("Cinema.exe".to_string()))
        );

        // Small non-fullscreen game launcher sitting on a secondary monitor must NOT hold pause.
        assert_eq!(
            resolve_unfocused_monitor_pause(
                Some(r"D:\Games\Vodka\vodka-launcher.exe"),
                false,
                Some(QUNS_BUSY),
                &cfg,
            ),
            AutoPauseReason::None
        );
    }
}
