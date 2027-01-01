#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod color;
mod config;
mod engine;
mod logging;
mod solar;
#[cfg(unix)]
mod unix;
mod weather;
#[cfg(windows)]
mod win32;

#[cfg(windows)]
mod instance {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    pub struct MutexGuardHandle(HANDLE);

    impl Drop for MutexGuardHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is a valid mutex handle from `CreateMutexW`.
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    pub fn acquire_single_instance() -> Option<MutexGuardHandle> {
        let name = crate::win32::to_wide_null("Local\\LumaSync_SingleInstance_Mutex");
        // SAFETY: Null-terminated mutex name.
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle.is_null() {
            return None;
        }
        // SAFETY: Thread-local getter immediately after `CreateMutexW`.
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            // SAFETY: Close duplicate handle before exiting.
            unsafe {
                CloseHandle(handle);
            }
            return None;
        }
        Some(MutexGuardHandle(handle))
    }
}

fn main() {
    // 1. Single-instance guard.
    #[cfg(windows)]
    let Some(_instance_guard) = instance::acquire_single_instance() else {
        return;
    };
    #[cfg(unix)]
    let Some(_instance_guard) = unix::acquire_single_instance_lock() else {
        return;
    };

    // 2. Guaranteed LUT / gamma restoration on panic (requires `panic = "unwind"` in Cargo.toml).
    std::panic::set_hook(Box::new(|info| {
        log::error!("LumaSync panic detected ({info}); restoring monitor gamma LUTs");
        #[cfg(windows)]
        win32::gamma::restore_all_original_ramps();
        #[cfg(unix)]
        unix::restore_display_gamma();
    }));

    // 3. Load configuration and initialize rotating file logger.
    let (mut cfg, cfg_err) = config::load_or_create_at(&config::default_config_path());
    logging::init_logger(logging::parse_log_level(&cfg.general.log_level));

    if let Some(err) = cfg_err {
        log::warn!("{err}");
    }

    // 4. Optional one-shot IP geolocation: Windows reads only local cache here and defers
    //    network lookup to `WeatherWorker` so the tray icon appears immediately.
    #[cfg(windows)]
    let mut needs_async_loc_detect = false;
    if cfg.location.auto_detect {
        let loc_cache = config::default_cache_dir().join("location_cache.json");
        #[cfg(windows)]
        let coords = weather::open_meteo::load_cached_location_sync(&loc_cache);
        #[cfg(unix)]
        let coords = weather::open_meteo::detect_location_once(
            &weather::http::PlatformHttpClient::default(),
            &loc_cache,
        );
        if let Some(coords) = coords {
            cfg.location.latitude = coords.latitude;
            cfg.location.longitude = coords.longitude;
            if let Some(city) = coords.city {
                cfg.location.name = city;
            }
            cfg.sanitize();
            log::info!(
                "Using cached auto-detected location: {:.4}, {:.4}",
                cfg.location.latitude,
                cfg.location.longitude
            );
        } else {
            #[cfg(windows)]
            {
                needs_async_loc_detect = true;
            }
        }
    }

    log::info!(
        "Starting LumaSync v{} at {:.4}, {:.4}",
        env!("CARGO_PKG_VERSION"),
        cfg.location.latitude,
        cfg.location.longitude
    );

    #[cfg(windows)]
    if let Err(err) = win32::events::run_message_loop(cfg, needs_async_loc_detect) {
        log::error!("Fatal Win32 loop error: {err}");
        win32::gamma::restore_all_original_ramps();
    }

    #[cfg(unix)]
    unix::run_daemon(cfg);
}
