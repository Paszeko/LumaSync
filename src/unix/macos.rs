//! Native macOS backend:
//! - Dark/Light theme: AppleScript (`System Events` -> `appearance preferences`)
//! - Circadian blue-light: Direct `CoreGraphics.framework` FFI (`CGSetDisplayTransferByFormula`)
//!   with guaranteed `CGDisplayRestoreColorSyncSettings()` on exit/signal/panic
//! - Brightness: `m1ddc` / `ddcctl` (external DDC/CI) or `brightness` CLI (built-in)
//! - Auto-pause: frontmost app detection via `osascript`

use std::process::Command;

use crate::color::kelvin_to_rgb;
use crate::config::{Config, ThemeConfig};
use crate::engine::{AutoPauseKind, DecisionEngine, Theme};

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGGetActiveDisplayList(
        max_displays: u32,
        active_displays: *mut u32,
        display_count: *mut u32,
    ) -> i32;
    fn CGSetDisplayTransferByFormula(
        display: u32,
        red_min: f32,
        red_max: f32,
        red_gamma: f32,
        green_min: f32,
        green_max: f32,
        green_gamma: f32,
        blue_min: f32,
        blue_max: f32,
        blue_gamma: f32,
    ) -> i32;
    fn CGDisplayRestoreColorSyncSettings();
}

pub struct MacOsPlatform {
    has_m1ddc: bool,
    has_ddcctl: bool,
    has_brightness: bool,
}

fn command_exists(bin: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {bin} >/dev/null 2>&1")])
        .status()
        .is_ok_and(|s| s.success())
}

impl MacOsPlatform {
    pub fn new() -> Self {
        let has_m1ddc = command_exists("m1ddc");
        let has_ddcctl = command_exists("ddcctl");
        let has_brightness = command_exists("brightness");
        log::info!(
            "macOS backend initialized (CoreGraphics gamma=native, m1ddc={}, ddcctl={}, brightness={})",
            has_m1ddc,
            has_ddcctl,
            has_brightness
        );
        Self {
            has_m1ddc,
            has_ddcctl,
            has_brightness,
        }
    }

    pub fn apply_theme(&self, theme: Theme, cfg: &ThemeConfig) {
        if !cfg.affect_apps && !cfg.affect_system {
            return;
        }
        let flag = match theme {
            Theme::Dark => "true",
            Theme::Light => "false",
        };
        let script = format!(
            "tell application \"System Events\" to tell appearance preferences to set dark mode to {flag}"
        );
        let _ = Command::new("osascript").args(["-e", &script]).status();
    }

    pub fn apply_kelvin(&self, kelvin: u32) {
        let (r, g, b) = kelvin_to_rgb(kelvin);
        let mut displays = [0u32; 16];
        let mut count: u32 = 0;
        // SAFETY: `displays` has capacity 16 and `count` is a valid out pointer.
        let err = unsafe { CGGetActiveDisplayList(16, displays.as_mut_ptr(), &mut count) };
        if err != 0 || count == 0 {
            return;
        }

        let n = (count as usize).min(displays.len());
        for &display_id in &displays[..n] {
            // SAFETY: Valid active `CGDirectDisplayID` returned by `CGGetActiveDisplayList`.
            unsafe {
                CGSetDisplayTransferByFormula(
                    display_id, 0.0, r as f32, 1.0, 0.0, g as f32, 1.0, 0.0, b as f32, 1.0,
                );
            }
        }
    }

    pub fn apply_brightness(
        &self,
        engine: &mut DecisionEngine,
        global_pct: u8,
        brightness_factor: f64,
        cfg: &Config,
    ) {
        let Some(target) = engine.target_for_monitor(
            "macos-primary",
            "macOS Display",
            global_pct,
            brightness_factor,
            cfg,
            false,
        ) else {
            return;
        };

        if self.has_m1ddc {
            let _ = Command::new("m1ddc")
                .args(["set", "luminance", &target.to_string()])
                .status();
        } else if self.has_ddcctl {
            let _ = Command::new("ddcctl")
                .args(["-d", "1", "-b", &target.to_string()])
                .status();
        }

        if self.has_brightness {
            let norm = format!("{:.2}", f64::from(target.min(100)) / 100.0);
            let _ = Command::new("brightness").arg(norm).status();
        }
    }

    pub fn detect_auto_pause(&self, cfg: &Config) -> AutoPauseKind {
        let Ok(out) = Command::new("osascript")
            .args([
                "-e",
                "tell application \"System Events\" to get name of first application process whose frontmost is true",
            ])
            .output()
        else {
            return AutoPauseKind::None;
        };
        if !out.status.success() {
            return AutoPauseKind::None;
        }
        let app_name = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if app_name.is_empty() {
            return AutoPauseKind::None;
        }
        let app_lower = app_name.to_ascii_lowercase();
        if cfg.pause.excluded_processes.iter().any(|p| {
            let stem = p.trim().trim_end_matches(".exe").to_ascii_lowercase();
            !stem.is_empty() && (app_lower == stem || app_lower.contains(&stem))
        }) {
            return AutoPauseKind::ExcludedApp;
        }
        AutoPauseKind::None
    }
}

pub fn restore_gamma() {
    // SAFETY: CoreGraphics resets all displays to their ColorSync calibration tables.
    unsafe {
        CGDisplayRestoreColorSyncSettings();
    }
}
