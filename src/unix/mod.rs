//! Native Unix (Linux & macOS) daemon loop, single-instance lockfile,
//! POSIX signal handling (`SIGINT`, `SIGTERM`, `SIGHUP`), and platform dispatch.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{Local, Utc};

use crate::config::{Config, default_config_path, load_or_create_at};
use crate::engine::{AutoPauseKind, DecisionEngine, EvalInput, Theme};
use crate::logging::{parse_log_level, set_log_level};
use crate::solar::calculate_solar_position;
use crate::weather::http::PlatformHttpClient;
use crate::weather::{CachedWeatherProvider, estimate_lux};

const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;
const SIGHUP: i32 = 1;

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
static RELOAD_REQUESTED: AtomicBool = AtomicBool::new(false);

unsafe extern "C" {
    fn signal(sig: i32, handler: usize) -> usize;
    fn kill(pid: i32, sig: i32) -> i32;
}

extern "C" fn handle_stop_signal(_sig: i32) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

extern "C" fn handle_reload_signal(_sig: i32) {
    RELOAD_REQUESTED.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    // SAFETY: Signal handlers only perform lock-free atomic stores.
    unsafe {
        signal(SIGINT, handle_stop_signal as *const () as usize);
        signal(SIGTERM, handle_stop_signal as *const () as usize);
        signal(SIGHUP, handle_reload_signal as *const () as usize);
    }
}

/// Single-instance PID lockfile guard (removed cleanly on `Drop`).
pub struct InstanceLock {
    path: PathBuf,
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn lockfile_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    dir.join("lumasync.lock")
}

fn pid_is_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: `kill(pid, 0)` checks process existence without sending a signal.
    unsafe { kill(pid, 0) == 0 }
}

/// Acquires a single-instance PID lockfile, cleaning up stale locks from crashed runs.
pub fn acquire_single_instance_lock() -> Option<InstanceLock> {
    let path = lockfile_path();
    if let Ok(raw) = fs::read_to_string(&path)
        && let Ok(old_pid) = raw.trim().parse::<i32>()
        && pid_is_alive(old_pid)
    {
        return None;
    }
    let _ = fs::remove_file(&path);
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&path)
        .ok()?;
    let _ = writeln!(file, "{}", std::process::id());
    Some(InstanceLock { path })
}

/// Restores default display color temperature (called on exit and panic hook).
pub fn restore_display_gamma() {
    #[cfg(target_os = "macos")]
    macos::restore_gamma();
    #[cfg(target_os = "linux")]
    linux::restore_gamma();
}

/// Runs the low-footprint, signal-aware Unix background loop until `SIGINT`/`SIGTERM`.
pub fn run_daemon(mut cfg: Config) {
    install_signal_handlers();

    let provider = CachedWeatherProvider::with_default_cache(PlatformHttpClient::default());
    let mut engine = DecisionEngine::new();
    engine.last_active_room_preset = cfg.room_light.default_preset;
    engine.set_room_light_mode_from_config(cfg.room_light.mode);
    let mut last_theme: Option<Theme> = None;
    let mut last_pause = AutoPauseKind::None;
    let mut last_weather_fetch = Instant::now()
        .checked_sub(Duration::from_secs(24 * 3600))
        .unwrap_or_else(Instant::now);
    let mut cached_payload =
        provider.load_cached_payload_sync(cfg.location.latitude, cfg.location.longitude, &cfg);

    #[cfg(target_os = "linux")]
    let platform = linux::LinuxPlatform::new();
    #[cfg(target_os = "macos")]
    let platform = macos::MacOsPlatform::new();

    log::info!(
        "LumaSync daemon active ({:.4}, {:.4}, room={}); send SIGHUP to reload config",
        cfg.location.latitude,
        cfg.location.longitude,
        cfg.room_light.mode.short_label()
    );

    while !STOP_REQUESTED.load(Ordering::Relaxed) {
        if RELOAD_REQUESTED.swap(false, Ordering::SeqCst) {
            let (new_cfg, err) = load_or_create_at(&default_config_path());
            if let Some(msg) = err {
                log::warn!("Config reload error: {msg}");
            } else {
                set_log_level(parse_log_level(&new_cfg.general.log_level));
                engine.last_active_room_preset = new_cfg.room_light.default_preset;
                engine.set_room_light_mode_from_config(new_cfg.room_light.mode);
                cfg = new_cfg;
                last_theme = None;
                engine.clear_ddc_deadband_cache();
                log::info!(
                    "Reloaded config.toml via SIGHUP (room={})",
                    cfg.room_light.mode.short_label()
                );
            }
        }

        let utc_now = Utc::now();
        let local_time = Local::now().time();

        let refresh_every =
            Duration::from_secs(u64::from(cfg.weather.refresh_interval_minutes) * 60);
        if cfg.weather.enabled && last_weather_fetch.elapsed() >= refresh_every {
            cached_payload = provider
                .refresh_payload(
                    cfg.location.latitude,
                    cfg.location.longitude,
                    utc_now,
                    &cfg,
                    false,
                )
                .map(|(payload, _)| payload);
            last_weather_fetch = Instant::now();
        }

        let solar =
            calculate_solar_position(utc_now, cfg.location.latitude, cfg.location.longitude);
        let live_sample = if cfg.weather.enabled {
            cached_payload.as_ref().and_then(|p| {
                p.sample_at(cfg.location.latitude, cfg.location.longitude, utc_now, true)
            })
        } else {
            None
        };
        let lux_est = estimate_lux(live_sample.as_ref(), solar.elevation_deg);
        let auto_pause = platform.detect_auto_pause(&cfg);
        if auto_pause != last_pause {
            log::info!(
                "Auto-pause state changed: {:?} -> {:?}",
                last_pause,
                auto_pause
            );
            last_pause = auto_pause;
        }

        let decision = engine.evaluate(
            &EvalInput {
                utc_now,
                local_time,
                solar_elevation_deg: solar.elevation_deg,
                estimated_lux: lux_est.lux,
                auto_pause,
            },
            &cfg,
        );

        if last_theme != Some(decision.theme) {
            platform.apply_theme(decision.theme, &cfg.theme);
            last_theme = Some(decision.theme);
            log::info!(
                "Theme -> {:?} ({}, room={}, ~{:.0} lx, sun {:.1}°)",
                decision.theme,
                decision.theme_reason.label(),
                decision.room_light_mode.short_label(),
                decision.estimated_lux,
                decision.solar_elevation_deg
            );
        }

        if decision.should_apply_kelvin {
            platform.apply_kelvin(decision.target_kelvin);
            engine.mark_kelvin_applied(decision.target_kelvin);
        }

        if decision.ddc_active {
            platform.apply_brightness(
                &mut engine,
                decision.global_brightness_pct,
                decision.brightness_factor,
                &cfg,
            );
        }

        // Interruptible sleep in 1s chunks so SIGTERM/SIGHUP exits/reloads promptly at ~0% CPU.
        let total_secs = u64::from(cfg.general.evaluation_interval_secs.clamp(5, 300));
        for _ in 0..total_secs {
            if STOP_REQUESTED.load(Ordering::Relaxed) || RELOAD_REQUESTED.load(Ordering::Relaxed) {
                break;
            }
            thread::sleep(Duration::from_secs(1));
        }
    }

    log::info!("Shutting down LumaSync; restoring display gamma");
    restore_display_gamma();
}
