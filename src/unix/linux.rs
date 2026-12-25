//! Native Linux backend:
//! - Dark/Light theme: GNOME (`gsettings`), KDE Plasma (`plasma-apply-colorscheme`)
//! - Circadian blue-light: Wayland (`hyprctl hyprsunset` / `gammastep`) or X11 (`xrandr --gamma`)
//! - Brightness: DDC/CI (`ddcutil`) for external monitors + `brightnessctl` / `/sys/class/backlight`
//! - Auto-pause: X11 active window (`_NET_WM_STATE_FULLSCREEN` + `/proc/<pid>/exe`) & Feral GameMode

use std::fs;
use std::path::Path;
use std::process::Command;

use crate::color::kelvin_to_rgb;
use crate::config::{Config, ThemeConfig};
use crate::engine::{AutoPauseKind, DecisionEngine, Theme};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GammaBackendKind {
    Hyprsunset,
    Gammastep,
    Sct,
    Redshift,
    Xrandr,
    None,
}

#[derive(Debug, Clone)]
struct DdcDisplay {
    bus_or_id: String,
    name: String,
}

pub struct LinuxPlatform {
    gamma_kind: GammaBackendKind,
    ddc_displays: Vec<DdcDisplay>,
    has_ddcutil: bool,
    has_brightnessctl: bool,
    has_gsettings: bool,
    has_plasma: bool,
    has_gamemoded: bool,
    has_xprop: bool,
}

fn command_exists(bin: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {bin} >/dev/null 2>&1")])
        .status()
        .is_ok_and(|s| s.success())
}

impl LinuxPlatform {
    pub fn new() -> Self {
        let is_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
        let is_x11 = std::env::var_os("DISPLAY").is_some();

        let gamma_kind = if is_wayland && command_exists("hyprctl") && command_exists("hyprsunset")
        {
            GammaBackendKind::Hyprsunset
        } else if is_wayland && command_exists("gammastep") {
            GammaBackendKind::Gammastep
        } else if is_x11 && command_exists("sct") {
            GammaBackendKind::Sct
        } else if is_x11 && command_exists("redshift") {
            GammaBackendKind::Redshift
        } else if is_x11 && command_exists("xrandr") {
            GammaBackendKind::Xrandr
        } else {
            GammaBackendKind::None
        };

        let has_ddcutil = command_exists("ddcutil");
        let ddc_displays = if has_ddcutil {
            probe_ddcutil_displays()
        } else {
            Vec::new()
        };

        log::info!(
            "Linux backend initialized (gamma={:?}, ddc_displays={}, wayland={})",
            gamma_kind,
            ddc_displays.len(),
            is_wayland
        );

        Self {
            gamma_kind,
            ddc_displays,
            has_ddcutil,
            has_brightnessctl: command_exists("brightnessctl"),
            has_gsettings: command_exists("gsettings"),
            has_plasma: command_exists("plasma-apply-colorscheme"),
            has_gamemoded: command_exists("gamemoded"),
            has_xprop: is_x11 && command_exists("xprop"),
        }
    }

    pub fn apply_theme(&self, theme: Theme, cfg: &ThemeConfig) {
        if !cfg.affect_apps && !cfg.affect_system {
            return;
        }
        if self.has_gsettings {
            let scheme = match theme {
                Theme::Dark => "prefer-dark",
                Theme::Light => "default",
            };
            let _ = Command::new("gsettings")
                .args(["set", "org.gnome.desktop.interface", "color-scheme", scheme])
                .status();

            let wp = match theme {
                Theme::Light => cfg.light_wallpaper.trim(),
                Theme::Dark => cfg.dark_wallpaper.trim(),
            };
            if !wp.is_empty() && Path::new(wp).exists() {
                let uri = format!("file://{wp}");
                let key = match theme {
                    Theme::Dark => "picture-uri-dark",
                    Theme::Light => "picture-uri",
                };
                let _ = Command::new("gsettings")
                    .args(["set", "org.gnome.desktop.background", key, &uri])
                    .status();
            }
        }
        if self.has_plasma {
            let scheme = match theme {
                Theme::Dark => "BreezeDark",
                Theme::Light => "BreezeLight",
            };
            let _ = Command::new("plasma-apply-colorscheme")
                .arg(scheme)
                .status();
        }
    }

    pub fn apply_kelvin(&self, kelvin: u32) {
        match self.gamma_kind {
            GammaBackendKind::Hyprsunset => {
                let _ = Command::new("hyprctl")
                    .args(["hyprsunset", "temperature", &kelvin.to_string()])
                    .status();
            }
            GammaBackendKind::Gammastep => {
                let _ = Command::new("gammastep")
                    .args(["-P", "-O", &kelvin.to_string()])
                    .status();
            }
            GammaBackendKind::Sct => {
                let _ = Command::new("sct").arg(kelvin.to_string()).status();
            }
            GammaBackendKind::Redshift => {
                let _ = Command::new("redshift")
                    .args(["-P", "-O", &kelvin.to_string()])
                    .status();
            }
            GammaBackendKind::Xrandr => {
                let (r, g, b) = kelvin_to_rgb(kelvin);
                let gamma_arg = format!("{r:.3}:{g:.3}:{b:.3}");
                for output in list_xrandr_outputs() {
                    let _ = Command::new("xrandr")
                        .args(["--output", &output, "--gamma", &gamma_arg])
                        .status();
                }
            }
            GammaBackendKind::None => {}
        }
    }

    pub fn apply_brightness(
        &self,
        engine: &mut DecisionEngine,
        global_pct: u8,
        brightness_factor: f64,
        cfg: &Config,
    ) {
        // 1. External monitors via ddcutil (VCP 0x10)
        if self.has_ddcutil {
            for d in &self.ddc_displays {
                if let Some(target) = engine.target_for_monitor(
                    &d.bus_or_id,
                    &d.name,
                    global_pct,
                    brightness_factor,
                    cfg,
                    false,
                ) {
                    let _ = Command::new("ddcutil")
                        .args([
                            "--display",
                            &d.bus_or_id,
                            "setvcp",
                            "10",
                            &target.to_string(),
                        ])
                        .status();
                }
            }
        }

        // 2. Laptop internal backlight via brightnessctl or /sys/class/backlight
        if let Some(target) = engine.target_for_monitor(
            "internal-backlight",
            "Built-in Display",
            global_pct,
            brightness_factor,
            cfg,
            false,
        ) {
            if self.has_brightnessctl {
                let _ = Command::new("brightnessctl")
                    .args(["-q", "set", &format!("{target}%")])
                    .status();
            } else {
                write_sysfs_backlight(target);
            }
        }
    }

    pub fn detect_auto_pause(&self, cfg: &Config) -> AutoPauseKind {
        // Feral GameMode active check (works on both Wayland and X11)
        if cfg.pause.pause_on_game_paths
            && self.has_gamemoded
            && let Ok(out) = Command::new("gamemoded").arg("-s").output()
            && String::from_utf8_lossy(&out.stdout).contains("is active")
        {
            return AutoPauseKind::GameOrFullscreen;
        }

        // X11 active window /proc/<pid>/exe + fullscreen check.
        // Prioritize color-critical excluded apps over fullscreen so fullscreen Photoshop/Resolve/GIMP
        // gets exact 6500K + frozen DDC instead of the game profile.
        if self.has_xprop
            && let Some(win_id) = active_x11_window_id()
        {
            if let Some(exe) = x11_window_exe_path(&win_id) {
                let base = exe.rsplit('/').next().unwrap_or(&exe);
                if cfg
                    .pause
                    .excluded_processes
                    .iter()
                    .any(|p| p.trim().eq_ignore_ascii_case(base))
                {
                    return AutoPauseKind::ExcludedApp;
                }
                if cfg.pause.pause_on_game_paths
                    && path_matches_game_linux(&exe, &cfg.pause.excluded_path_fragments)
                {
                    return AutoPauseKind::GameOrFullscreen;
                }
            }
            if cfg.pause.pause_on_fullscreen && x11_window_is_fullscreen(&win_id) {
                return AutoPauseKind::GameOrFullscreen;
            }
        }

        AutoPauseKind::None
    }
}

pub fn restore_gamma() {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        if command_exists("hyprctl") && command_exists("hyprsunset") {
            let _ = Command::new("hyprctl")
                .args(["hyprsunset", "identity"])
                .status();
            return;
        }
        if command_exists("gammastep") {
            let _ = Command::new("gammastep").arg("-x").status();
            return;
        }
    }
    if std::env::var_os("DISPLAY").is_some() {
        if command_exists("sct") {
            let _ = Command::new("sct").status();
            return;
        }
        if command_exists("redshift") {
            let _ = Command::new("redshift").arg("-x").status();
            return;
        }
        if command_exists("xrandr") {
            for output in list_xrandr_outputs() {
                let _ = Command::new("xrandr")
                    .args(["--output", &output, "--gamma", "1.0:1.0:1.0"])
                    .status();
            }
        }
    }
}

fn list_xrandr_outputs() -> Vec<String> {
    let Ok(out) = Command::new("xrandr").arg("--query").output() else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let name = parts.next()?;
            let status = parts.next()?;
            (status == "connected").then(|| name.to_string())
        })
        .collect()
}

fn probe_ddcutil_displays() -> Vec<DdcDisplay> {
    let Ok(out) = Command::new("ddcutil").args(["detect", "--brief"]).output() else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut displays = Vec::new();
    let mut current_id: Option<String> = None;

    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Display ") {
            current_id = rest.split_whitespace().next().map(|s| s.to_string());
        } else if let Some(id) = current_id.as_ref()
            && let Some(model) = trimmed.strip_prefix("Monitor:")
        {
            displays.push(DdcDisplay {
                bus_or_id: id.clone(),
                name: model.trim().to_string(),
            });
            current_id = None;
        }
    }
    displays
}

fn write_sysfs_backlight(percent: u8) {
    let Ok(entries) = fs::read_dir("/sys/class/backlight") else {
        return;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        let Ok(max_raw) = fs::read_to_string(dir.join("max_brightness")) else {
            continue;
        };
        let Ok(max_val) = max_raw.trim().parse::<u64>() else {
            continue;
        };
        if max_val == 0 {
            continue;
        }
        let target = ((f64::from(percent.min(100)) / 100.0) * max_val as f64)
            .round()
            .clamp(1.0, max_val as f64) as u64;
        let _ = fs::write(dir.join("brightness"), target.to_string());
    }
}

fn active_x11_window_id() -> Option<String> {
    let out = Command::new("xprop")
        .args(["-root", "_NET_ACTIVE_WINDOW"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let hex = text.rsplit_once('#')?.1.trim();
    if hex == "0x0" || hex.is_empty() {
        None
    } else {
        Some(hex.to_string())
    }
}

fn x11_window_is_fullscreen(win_id: &str) -> bool {
    Command::new("xprop")
        .args(["-id", win_id, "_NET_WM_STATE"])
        .output()
        .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains("_NET_WM_STATE_FULLSCREEN"))
}

fn x11_window_exe_path(win_id: &str) -> Option<String> {
    let out = Command::new("xprop")
        .args(["-id", win_id, "_NET_WM_PID"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let pid = text.rsplit_once('=')?.1.trim();
    fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .map(|p| p.to_string_lossy().to_string())
}

fn path_matches_game_linux(exe_path: &str, fragments: &[String]) -> bool {
    let normalized = exe_path.replace('\\', "/").to_ascii_lowercase();
    fragments.iter().any(|frag| {
        let f = frag.trim().replace('\\', "/").to_ascii_lowercase();
        !f.is_empty() && normalized.contains(&f)
    })
}
