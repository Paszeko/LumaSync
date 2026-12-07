//! Pure OS-independent decision engine:
//! - Dark/Light mode state machine with Schmitt-trigger hysteresis and debouncing
//! - Circadian blue-light Kelvin curve (solar + DLMO sleep schedule)
//! - Hardware DDC/CI brightness curve with per-monitor profile clamping & deadband

use std::collections::HashMap;
use std::f64::consts::PI;

use chrono::{DateTime, Duration, NaiveTime, Timelike, Utc};

use crate::config::{Config, MonitorDdcOverride, ThemeMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Theme {
    Light,
    Dark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeReason {
    Daylight,
    Night,
    OvercastDark,
    ForcedLight,
    ForcedDark,
}

impl ThemeReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::Daylight => "Daylight",
            Self::Night => "Night",
            Self::OvercastDark => "Overcast",
            Self::ForcedLight => "Forced Light",
            Self::ForcedDark => "Forced Dark",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum BlueLightMode {
    Active,
    PausedUntil(DateTime<Utc>),
    PausedUntilDawn,
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum DdcMode {
    Auto,
    PausedUntil(DateTime<Utc>),
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoPauseKind {
    None,
    /// Fullscreen / borderless game: applies evidence-based `game_kelvin` & `game_brightness_factor`.
    GameOrFullscreen,
    /// Color-critical excluded app (e.g. Photoshop/Resolve): exact 6500K and frozen DDC.
    ExcludedApp,
}

impl AutoPauseKind {
    pub fn is_paused(self) -> bool {
        !matches!(self, Self::None)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct EvalInput {
    pub utc_now: DateTime<Utc>,
    pub local_time: NaiveTime,
    pub solar_elevation_deg: f64,
    pub estimated_lux: f64,
    pub auto_pause: AutoPauseKind,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EngineDecision {
    pub theme: Theme,
    pub theme_reason: ThemeReason,
    pub target_kelvin: u32,
    pub should_apply_kelvin: bool,
    pub global_brightness_pct: u8,
    pub brightness_factor: f64,
    pub ddc_active: bool,
    pub blue_light_paused: bool,
    pub estimated_lux: f64,
    pub solar_elevation_deg: f64,
}

/// Stateful pure-Rust decision engine.
pub struct DecisionEngine {
    pub theme: Theme,
    pub theme_reason: ThemeReason,
    pub theme_override: Option<ThemeMode>,
    pub blue_light_mode: BlueLightMode,
    pub ddc_mode: DdcMode,
    dark_condition_since: Option<DateTime<Utc>>,
    last_applied_kelvin: Option<u32>,
    last_monitor_brightness: HashMap<String, u8>,
    last_solar_elevation: f64,
}

impl Default for DecisionEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl DecisionEngine {
    pub fn new() -> Self {
        Self {
            theme: Theme::Light,
            theme_reason: ThemeReason::Daylight,
            theme_override: None,
            blue_light_mode: BlueLightMode::Active,
            ddc_mode: DdcMode::Auto,
            dark_condition_since: None,
            last_applied_kelvin: None,
            last_monitor_brightness: HashMap::new(),
            last_solar_elevation: 45.0,
        }
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn set_theme_override(&mut self, mode: ThemeMode) {
        self.theme_override = Some(mode);
        if mode == ThemeMode::Auto {
            self.dark_condition_since = None;
        }
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn set_blue_light_mode(&mut self, mode: BlueLightMode) {
        self.blue_light_mode = mode;
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn set_ddc_mode(&mut self, mode: DdcMode) {
        self.ddc_mode = mode;
    }

    pub fn clear_ddc_deadband_cache(&mut self) {
        self.last_monitor_brightness.clear();
    }

    pub fn mark_kelvin_applied(&mut self, kelvin: u32) {
        self.last_applied_kelvin = Some(kelvin);
    }

    /// Evaluates theme hysteresis, circadian Kelvin target, and global DDC brightness.
    pub fn evaluate(&mut self, input: &EvalInput, cfg: &Config) -> EngineDecision {
        // Expire timed pauses automatically.
        if let BlueLightMode::PausedUntil(until) = self.blue_light_mode
            && input.utc_now >= until
        {
            self.blue_light_mode = BlueLightMode::Active;
        }
        if let BlueLightMode::PausedUntilDawn = self.blue_light_mode
            && self.last_solar_elevation <= 0.0
            && input.solar_elevation_deg > 0.0
        {
            self.blue_light_mode = BlueLightMode::Active;
        }
        if let DdcMode::PausedUntil(until) = self.ddc_mode
            && input.utc_now >= until
        {
            self.ddc_mode = DdcMode::Auto;
        }
        self.last_solar_elevation = input.solar_elevation_deg;

        // 1. Theme state machine with Schmitt-trigger hysteresis
        let effective_mode = self.theme_override.unwrap_or(cfg.theme.mode);
        self.update_theme(
            effective_mode,
            input.utc_now,
            input.solar_elevation_deg,
            input.estimated_lux,
            cfg,
        );

        // 2. Circadian Kelvin curve
        let user_blue_paused =
            !cfg.circadian.enabled || !matches!(self.blue_light_mode, BlueLightMode::Active);
        let auto_paused = input.auto_pause.is_paused();
        let blue_light_paused = user_blue_paused || auto_paused;

        let scheduled_kelvin = compute_circadian_kelvin(
            input.solar_elevation_deg,
            input.local_time,
            self.theme_reason == ThemeReason::OvercastDark,
            cfg,
        );

        let target_kelvin = if user_blue_paused || input.auto_pause == AutoPauseKind::ExcludedApp {
            6500
        } else if input.auto_pause == AutoPauseKind::GameOrFullscreen {
            scheduled_kelvin.max(cfg.pause.game_kelvin)
        } else {
            scheduled_kelvin
        };

        let should_apply_kelvin = match self.last_applied_kelvin {
            None => true,
            Some(prev) => {
                prev.abs_diff(target_kelvin) >= cfg.circadian.min_kelvin_delta
                    || (blue_light_paused && prev != target_kelvin)
            }
        };

        // 3. Hardware DDC brightness curve
        let ddc_user_active = cfg.ddc.enabled && matches!(self.ddc_mode, DdcMode::Auto);
        let scheduled_factor =
            compute_brightness_factor(input.solar_elevation_deg, input.estimated_lux, cfg);
        let (ddc_active, brightness_factor, global_brightness_pct) = if input.auto_pause
            == AutoPauseKind::GameOrFullscreen
            && cfg.pause.boost_ddc_on_pause
            && ddc_user_active
        {
            let factor = scheduled_factor.max(cfg.pause.game_brightness_factor);
            let span = f64::from(
                cfg.ddc
                    .sunny_brightness
                    .saturating_sub(cfg.ddc.night_brightness),
            );
            let pct = (f64::from(cfg.ddc.night_brightness) + factor * span)
                .round()
                .clamp(0.0, 100.0) as u8;
            (true, factor, pct)
        } else {
            let active = ddc_user_active && !(auto_paused && cfg.pause.freeze_ddc_on_pause);
            let pct =
                compute_global_brightness(input.solar_elevation_deg, input.estimated_lux, cfg);
            (active, scheduled_factor, pct)
        };

        EngineDecision {
            theme: self.theme,
            theme_reason: self.theme_reason,
            target_kelvin,
            should_apply_kelvin,
            global_brightness_pct,
            brightness_factor,
            ddc_active,
            blue_light_paused,
            estimated_lux: input.estimated_lux,
            solar_elevation_deg: input.solar_elevation_deg,
        }
    }

    /// Computes per-monitor target brightness applying relative range scaling
    /// (`min_brightness..=max_brightness`), offset, and deadband.
    /// Returns `Some(pct)` if a DDC write should be dispatched, or `None` if skipped/deadbanded.
    pub fn target_for_monitor(
        &mut self,
        stable_id: &str,
        friendly_name: &str,
        global_pct: u8,
        brightness_factor: f64,
        cfg: &Config,
        force_sync: bool,
    ) -> Option<u8> {
        let ov = cfg.find_monitor_override(stable_id, friendly_name);
        let target = compute_monitor_brightness(global_pct, brightness_factor, ov)?;

        if !force_sync
            && let Some(&prev) = self.last_monitor_brightness.get(stable_id)
            && prev.abs_diff(target) < cfg.ddc.min_delta_percent
        {
            return None;
        }
        self.last_monitor_brightness
            .insert(stable_id.to_string(), target);
        Some(target)
    }

    fn update_theme(
        &mut self,
        mode: ThemeMode,
        now: DateTime<Utc>,
        elevation: f64,
        lux: f64,
        cfg: &Config,
    ) {
        match mode {
            ThemeMode::ForceLight => {
                self.theme = Theme::Light;
                self.theme_reason = ThemeReason::ForcedLight;
                self.dark_condition_since = None;
                return;
            }
            ThemeMode::ForceDark => {
                self.theme = Theme::Dark;
                self.theme_reason = ThemeReason::ForcedDark;
                self.dark_condition_since = None;
                return;
            }
            ThemeMode::Auto => {}
        }

        // Immediate night switch at or below horizon.
        if elevation <= 0.0 {
            self.theme = Theme::Dark;
            self.theme_reason = ThemeReason::Night;
            self.dark_condition_since = None;
            return;
        }

        match self.theme {
            Theme::Light => {
                if lux < cfg.weather.dark_threshold_lux {
                    let since = *self.dark_condition_since.get_or_insert(now);
                    let required = Duration::minutes(i64::from(cfg.weather.debounce_minutes));
                    if (now - since) >= required {
                        self.theme = Theme::Dark;
                        self.theme_reason = ThemeReason::OvercastDark;
                    }
                } else {
                    self.dark_condition_since = None;
                    if self.theme_reason == ThemeReason::ForcedLight {
                        self.theme_reason = ThemeReason::Daylight;
                    }
                }
            }
            Theme::Dark => {
                // Recovery requires BOTH strong daylight (> light_threshold) AND sun > 2 deg.
                if elevation > 2.0 && lux > cfg.weather.light_threshold_lux {
                    self.theme = Theme::Light;
                    self.theme_reason = ThemeReason::Daylight;
                    self.dark_condition_since = None;
                } else if self.theme_reason == ThemeReason::ForcedDark {
                    // Switching back from ForceDark to Auto re-evaluates immediately.
                    if elevation > 2.0 && lux >= cfg.weather.dark_threshold_lux {
                        self.theme = Theme::Light;
                        self.theme_reason = ThemeReason::Daylight;
                    } else {
                        self.theme_reason = ThemeReason::OvercastDark;
                    }
                }
            }
        }
    }
}

/// Smooth half-cosine interpolation in `[0.0, 1.0]`.
pub fn smooth_cosine(u: f64) -> f64 {
    let clamped = u.clamp(0.0, 1.0);
    0.5 * (1.0 - (PI * clamped).cos())
}

fn lerp_u32(a: u32, b: u32, t: f64) -> u32 {
    let fa = f64::from(a);
    let fb = f64::from(b);
    (fa + (fb - fa) * t.clamp(0.0, 1.0)).round() as u32
}

/// Computes target circadian color temperature in Kelvin (`1800..=6500`).
pub fn compute_circadian_kelvin(
    solar_elevation_deg: f64,
    local_time: NaiveTime,
    is_overcast_dark: bool,
    cfg: &Config,
) -> u32 {
    let c = &cfg.circadian;
    let day_base = if is_overcast_dark {
        c.overcast_day_kelvin
    } else {
        c.day_kelvin
    };

    let solar_k = if solar_elevation_deg >= 10.0 {
        day_base
    } else if solar_elevation_deg <= -6.0 {
        c.twilight_kelvin
    } else {
        let u = smooth_cosine((solar_elevation_deg - (-6.0)) / 16.0);
        lerp_u32(c.twilight_kelvin, day_base, u)
    };

    let sleep_min = time_to_minutes(cfg.sleep_naive_time());
    let wake_min = time_to_minutes(cfg.wake_naive_time());
    let now_min = time_to_minutes(local_time);

    // Express time relative to `wake_time` in `[0, 1440)` minutes so midnight crossings work uniformly.
    let wake_cycle_len = (sleep_min - wake_min).rem_euclid(1440.0).max(60.0);
    let sleep_cycle_len = (1440.0 - wake_cycle_len).max(60.0);
    let since_wake = (now_min - wake_min).rem_euclid(1440.0);

    // Windows in minutes:
    // - Dawn wake ramp: [wake - 60, wake + 30]
    // - Pre-sleep DLMO ramp: [sleep - 150, sleep]
    // - Post-sleep settle: [sleep, sleep + 30]
    // - Deep night: [sleep + 30, wake - 60]
    let dlmo_start = (wake_cycle_len - 150.0).max(30.0);
    let until_wake = (1440.0 - since_wake).rem_euclid(1440.0);

    if since_wake <= 30.0 {
        // Second part of dawn ramp: [wake, wake + 30] -> progress in [2/3, 1.0]
        let progress = (60.0 + since_wake) / 90.0;
        let u = smooth_cosine(progress);
        return lerp_u32(c.night_kelvin, solar_k, u);
    }

    if until_wake <= 60.0 {
        // First part of dawn ramp: [wake - 60, wake] -> progress in [0.0, 2/3]
        let progress = (60.0 - until_wake) / 90.0;
        let u = smooth_cosine(progress);
        return lerp_u32(c.night_kelvin, solar_k, u);
    }

    if since_wake < dlmo_start {
        // Daytime tracking: purely solar + overcast mild warming.
        solar_k
    } else if since_wake <= wake_cycle_len {
        // Pre-sleep DLMO window: 2.5h before sleep_time -> presleep_kelvin (2700K)
        let span = (wake_cycle_len - dlmo_start).max(1.0);
        let u = smooth_cosine((since_wake - dlmo_start) / span);
        let dlmo_k = lerp_u32(c.twilight_kelvin, c.presleep_kelvin, u);
        solar_k.min(dlmo_k)
    } else {
        // After sleep_time: settle over 30 min from presleep_kelvin -> night_kelvin
        let since_sleep = since_wake - wake_cycle_len;
        let settle_span = (sleep_cycle_len * 0.25).clamp(1.0, 30.0);
        if since_sleep < settle_span {
            let u = smooth_cosine(since_sleep / settle_span);
            lerp_u32(c.presleep_kelvin, c.night_kelvin, u).min(solar_k)
        } else {
            c.night_kelvin
        }
    }
}

fn time_to_minutes(t: NaiveTime) -> f64 {
    f64::from(t.hour()) * 60.0 + f64::from(t.minute()) + f64::from(t.second()) / 60.0
}

/// Normalized brightness factor in `[0.0, 1.0]` (`0.0` = deep night, `1.0` = bright sunny day).
pub fn compute_brightness_factor(solar_elevation_deg: f64, lux: f64, cfg: &Config) -> f64 {
    let d = &cfg.ddc;
    let span = f64::from(d.sunny_brightness.saturating_sub(d.night_brightness)).max(1.0);
    let overcast_ratio = (f64::from(d.overcast_brightness.saturating_sub(d.night_brightness))
        / span)
        .clamp(0.1, 0.9);

    if solar_elevation_deg <= -6.0 {
        0.0
    } else if solar_elevation_deg <= 0.0 {
        smooth_cosine((solar_elevation_deg + 6.0) / 6.0) * overcast_ratio
    } else {
        let denom = (35_000.0_f64 / 2_000.0).ln();
        let u = ((lux.max(500.0) / 2_000.0).ln() / denom).clamp(0.0, 1.0);
        overcast_ratio + u * (1.0 - overcast_ratio)
    }
}

/// Computes global hardware brightness target (`0..=100%`) from solar elevation & lux.
pub fn compute_global_brightness(solar_elevation_deg: f64, lux: f64, cfg: &Config) -> u8 {
    let d = &cfg.ddc;
    let factor = compute_brightness_factor(solar_elevation_deg, lux, cfg);
    let pct = f64::from(d.night_brightness)
        + factor * f64::from(d.sunny_brightness.saturating_sub(d.night_brightness));
    pct.round().clamp(0.0, 100.0) as u8
}

/// Maps `brightness_factor` (`0.0..=1.0`) proportionally into a monitor's configured
/// `[min_brightness, max_brightness]` range (treating `max_brightness` as 100% day max),
/// or falls back to `global_pct` when no per-monitor override is configured.
pub fn compute_monitor_brightness(
    global_pct: u8,
    brightness_factor: f64,
    ov: Option<&MonitorDdcOverride>,
) -> Option<u8> {
    let Some(ov) = ov else {
        return Some(global_pct);
    };
    if !ov.enabled {
        return None;
    }
    let min_b = f64::from(ov.min_brightness);
    let max_b = f64::from(ov.max_brightness.max(ov.min_brightness));
    let scaled = min_b + brightness_factor.clamp(0.0, 1.0) * (max_b - min_b);
    let shifted = scaled.round() as i16 + ov.offset;
    let clamped = shifted.clamp(i16::from(ov.min_brightness), i16::from(ov.max_brightness));
    Some(clamped.clamp(0, 100) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn utc(hh: u32, mm: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 6, 15, hh, mm, 0).unwrap()
    }

    fn local(hh: u32, mm: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(hh, mm, 0).unwrap()
    }

    #[test]
    fn schmitt_trigger_prevents_flapping_and_requires_debounce() {
        let mut engine = DecisionEngine::new();
        let cfg = Config::default();

        // Start in sunny daylight.
        let d0 = engine.evaluate(
            &EvalInput {
                utc_now: utc(12, 0),
                local_time: local(14, 0),
                solar_elevation_deg: 40.0,
                estimated_lux: 25_000.0,
                auto_pause: AutoPauseKind::None,
            },
            &cfg,
        );
        assert_eq!(d0.theme, Theme::Light);

        // Drop below 4,500 lx for 5 min -> stays Light (debounce = 10 min).
        let d1 = engine.evaluate(
            &EvalInput {
                utc_now: utc(12, 5),
                local_time: local(14, 5),
                solar_elevation_deg: 40.0,
                estimated_lux: 3_000.0,
                auto_pause: AutoPauseKind::None,
            },
            &cfg,
        );
        assert_eq!(d1.theme, Theme::Light);

        // Brief bright spike >= 4,500 lx resets debounce timer.
        let d2 = engine.evaluate(
            &EvalInput {
                utc_now: utc(12, 9),
                local_time: local(14, 9),
                solar_elevation_deg: 40.0,
                estimated_lux: 5_000.0,
                auto_pause: AutoPauseKind::None,
            },
            &cfg,
        );
        assert_eq!(d2.theme, Theme::Light);

        // Now drop below 4,500 lx continuously for 10 min -> switches to OvercastDark.
        let _ = engine.evaluate(
            &EvalInput {
                utc_now: utc(12, 10),
                local_time: local(14, 10),
                solar_elevation_deg: 40.0,
                estimated_lux: 2_800.0,
                auto_pause: AutoPauseKind::None,
            },
            &cfg,
        );
        let d3 = engine.evaluate(
            &EvalInput {
                utc_now: utc(12, 20),
                local_time: local(14, 20),
                solar_elevation_deg: 40.0,
                estimated_lux: 2_800.0,
                auto_pause: AutoPauseKind::None,
            },
            &cfg,
        );
        assert_eq!(d3.theme, Theme::Dark);
        assert_eq!(d3.theme_reason, ThemeReason::OvercastDark);

        // Oscillating in hysteresis deadband (6,000 lx, 7,500 lx) must NOT flap back to Light.
        for (mm, lux) in [(22, 6_000.0), (24, 7_500.0), (26, 4_000.0)] {
            let d = engine.evaluate(
                &EvalInput {
                    utc_now: utc(12, mm),
                    local_time: local(14, mm),
                    solar_elevation_deg: 40.0,
                    estimated_lux: lux,
                    auto_pause: AutoPauseKind::None,
                },
                &cfg,
            );
            assert_eq!(d.theme, Theme::Dark);
        }

        // Lux > 8,000 lx with low sun (<= 2 deg) must stay Dark.
        let low_sun = engine.evaluate(
            &EvalInput {
                utc_now: utc(12, 28),
                local_time: local(14, 28),
                solar_elevation_deg: 1.5,
                estimated_lux: 9_000.0,
                auto_pause: AutoPauseKind::None,
            },
            &cfg,
        );
        assert_eq!(low_sun.theme, Theme::Dark);

        // Both lux > 8,000 lx AND elevation > 2 deg restores Light Mode.
        let recovered = engine.evaluate(
            &EvalInput {
                utc_now: utc(12, 30),
                local_time: local(14, 30),
                solar_elevation_deg: 5.0,
                estimated_lux: 9_000.0,
                auto_pause: AutoPauseKind::None,
            },
            &cfg,
        );
        assert_eq!(recovered.theme, Theme::Light);
        assert_eq!(recovered.theme_reason, ThemeReason::Daylight);
    }

    #[test]
    fn circadian_curve_covers_24h_without_midday_orange() {
        let cfg = Config::default();

        // Sunny midday -> 6500K
        assert_eq!(
            compute_circadian_kelvin(45.0, local(13, 0), false, &cfg),
            6500
        );
        // Overcast dark midday -> 5800K (mild warming, never orange)
        assert_eq!(
            compute_circadian_kelvin(45.0, local(13, 0), true, &cfg),
            5800
        );

        // Golden hour / civil twilight monotonic reduction (10 deg -> -6 deg)
        let k_10 = compute_circadian_kelvin(10.0, local(18, 0), false, &cfg);
        let k_2 = compute_circadian_kelvin(2.0, local(19, 0), false, &cfg);
        let k_neg6 = compute_circadian_kelvin(-6.0, local(20, 0), false, &cfg);
        assert_eq!(k_10, 6500);
        assert!(k_2 < k_10 && k_2 > k_neg6);
        assert_eq!(k_neg6, 3600);

        // Pre-sleep DLMO window (20:30 -> 23:00): 3600K -> 2700K
        let k_dlmo_mid = compute_circadian_kelvin(-10.0, local(21, 45), false, &cfg);
        let k_sleep = compute_circadian_kelvin(-15.0, local(23, 0), false, &cfg);
        assert!(k_dlmo_mid < 3600 && k_dlmo_mid > 2700);
        assert_eq!(k_sleep, 2700);

        // Deep night (02:00) -> 2100K
        assert_eq!(
            compute_circadian_kelvin(-20.0, local(2, 0), false, &cfg),
            2100
        );

        // Dawn ramp (06:00 -> 07:30): rises smoothly from 2100K back toward 6500K
        let k_wake = compute_circadian_kelvin(12.0, local(7, 0), false, &cfg);
        assert!(k_wake > 3500 && k_wake < 6500);
        assert_eq!(
            compute_circadian_kelvin(15.0, local(7, 30), false, &cfg),
            6500
        );
    }

    #[test]
    fn auto_pause_restores_6500k_and_boosts_or_freezes_ddc() {
        let mut engine = DecisionEngine::new();
        let mut cfg = Config::default();

        let night = engine.evaluate(
            &EvalInput {
                utc_now: utc(1, 0),
                local_time: local(2, 0),
                solar_elevation_deg: -15.0,
                estimated_lux: 0.0,
                auto_pause: AutoPauseKind::None,
            },
            &cfg,
        );
        assert_eq!(night.target_kelvin, 2100);
        assert!(night.ddc_active);
        assert_eq!(night.brightness_factor, 0.0);

        // Default (game_kelvin = 5600, game_brightness_factor = 0.65):
        // evening gaming lifts Kelvin to 5600K and brightness factor to 0.65 (dark-room comfort)
        let game = engine.evaluate(
            &EvalInput {
                utc_now: utc(1, 5),
                local_time: local(2, 5),
                solar_elevation_deg: -15.0,
                estimated_lux: 0.0,
                auto_pause: AutoPauseKind::GameOrFullscreen,
            },
            &cfg,
        );
        assert_eq!(game.target_kelvin, 5600);
        assert!(game.ddc_active);
        assert!((game.brightness_factor - 0.65).abs() < 1e-6);
        assert!(game.blue_light_paused);

        // Color-critical app (e.g. Photoshop) always gets exact 6500K and frozen DDC
        let color_app = engine.evaluate(
            &EvalInput {
                utc_now: utc(1, 7),
                local_time: local(2, 7),
                solar_elevation_deg: -15.0,
                estimated_lux: 0.0,
                auto_pause: AutoPauseKind::ExcludedApp,
            },
            &cfg,
        );
        assert_eq!(color_app.target_kelvin, 6500);
        assert!(!color_app.ddc_active);

        // With boost disabled and freeze enabled: freezes DDC updates during games too
        cfg.pause.boost_ddc_on_pause = false;
        let frozen = engine.evaluate(
            &EvalInput {
                utc_now: utc(1, 10),
                local_time: local(2, 10),
                solar_elevation_deg: -15.0,
                estimated_lux: 0.0,
                auto_pause: AutoPauseKind::GameOrFullscreen,
            },
            &cfg,
        );
        assert_eq!(frozen.target_kelvin, 5600);
        assert!(!frozen.ddc_active);
        assert!(frozen.blue_light_paused);
    }

    #[test]
    fn ddc_brightness_curve_respects_offsets_clamps_and_deadband() {
        let mut engine = DecisionEngine::new();
        let mut cfg = Config::default();
        cfg.ddc.monitors.push(MonitorDdcOverride {
            id: "DELA1B2".to_string(),
            friendly_name: "Dell".to_string(),
            enabled: true,
            min_brightness: 25,
            max_brightness: 80,
            offset: -10,
        });
        cfg.ddc.monitors.push(MonitorDdcOverride {
            id: "DISABLED_PANEL".to_string(),
            friendly_name: "TV".to_string(),
            enabled: false,
            min_brightness: 0,
            max_brightness: 100,
            offset: 0,
        });

        assert_eq!(compute_global_brightness(-10.0, 0.0, &cfg), 20);
        assert_eq!(compute_global_brightness(25.0, 2_000.0, &cfg), 48);
        assert_eq!(compute_global_brightness(45.0, 40_000.0, &cfg), 85);

        // Dell: relative scaling between [25, 80] with offset -10:
        // at factor 1.0 -> 80 - 10 = 70 (clamped to [25, 80])
        assert_eq!(
            engine.target_for_monitor("\\\\?\\DISPLAY#DELA1B2", "Dell", 85, 1.0, &cfg, false),
            Some(70)
        );
        // 1% change is suppressed by min_delta_percent = 2
        assert_eq!(
            engine.target_for_monitor("\\\\?\\DISPLAY#DELA1B2", "Dell", 85, 0.98, &cfg, false),
            None
        );
        // force_sync bypasses deadband (e.g., on hot-plug)
        assert_eq!(
            engine.target_for_monitor("\\\\?\\DISPLAY#DELA1B2", "Dell", 85, 0.98, &cfg, true),
            Some(69)
        );
        // Disabled monitor returns None
        assert_eq!(
            engine.target_for_monitor("DISABLED_PANEL", "TV", 85, 1.0, &cfg, true),
            None
        );

        // User's 25%-as-100%-day-max scenario: min=5, max=25
        cfg.ddc.monitors.push(MonitorDdcOverride {
            id: "GSM7707".to_string(),
            friendly_name: "LG HDR 4K".to_string(),
            enabled: true,
            min_brightness: 5,
            max_brightness: 25,
            offset: 0,
        });
        assert_eq!(
            engine.target_for_monitor("DISPLAY#GSM7707", "LG HDR 4K", 85, 1.0, &cfg, true),
            Some(25)
        );
        let overcast_f = compute_brightness_factor(25.0, 2_000.0, &cfg);
        let overcast_lg = engine
            .target_for_monitor("DISPLAY#GSM7707", "LG HDR 4K", 48, overcast_f, &cfg, true)
            .unwrap();
        assert!((12..=15).contains(&overcast_lg), "got {overcast_lg}");
        assert_eq!(
            engine.target_for_monitor("DISPLAY#GSM7707", "LG HDR 4K", 20, 0.0, &cfg, true),
            Some(5)
        );
    }

    #[test]
    fn manual_override_to_auto_recovers_cleanly() {
        let mut engine = DecisionEngine::new();
        let cfg = Config::default();

        // ForceDark -> Auto on a bright day (6000 lx, > dark_threshold_lux) recovers to Light/Daylight
        engine.set_theme_override(ThemeMode::ForceDark);
        let forced_dark = engine.evaluate(
            &EvalInput {
                utc_now: utc(12, 0),
                local_time: local(14, 0),
                solar_elevation_deg: 30.0,
                estimated_lux: 6_000.0,
                auto_pause: AutoPauseKind::None,
            },
            &cfg,
        );
        assert_eq!(forced_dark.theme, Theme::Dark);
        assert_eq!(forced_dark.theme_reason, ThemeReason::ForcedDark);

        engine.set_theme_override(ThemeMode::Auto);
        let auto_after_dark = engine.evaluate(
            &EvalInput {
                utc_now: utc(12, 1),
                local_time: local(14, 1),
                solar_elevation_deg: 30.0,
                estimated_lux: 6_000.0,
                auto_pause: AutoPauseKind::None,
            },
            &cfg,
        );
        assert_eq!(auto_after_dark.theme, Theme::Light);
        assert_eq!(auto_after_dark.theme_reason, ThemeReason::Daylight);

        // ForceLight -> Auto on a bright day clears ForcedLight reason
        engine.set_theme_override(ThemeMode::ForceLight);
        let forced_light = engine.evaluate(
            &EvalInput {
                utc_now: utc(12, 2),
                local_time: local(14, 2),
                solar_elevation_deg: 30.0,
                estimated_lux: 15_000.0,
                auto_pause: AutoPauseKind::None,
            },
            &cfg,
        );
        assert_eq!(forced_light.theme_reason, ThemeReason::ForcedLight);

        engine.set_theme_override(ThemeMode::Auto);
        let auto_after_light = engine.evaluate(
            &EvalInput {
                utc_now: utc(12, 3),
                local_time: local(14, 3),
                solar_elevation_deg: 30.0,
                estimated_lux: 15_000.0,
                auto_pause: AutoPauseKind::None,
            },
            &cfg,
        );
        assert_eq!(auto_after_light.theme, Theme::Light);
        assert_eq!(auto_after_light.theme_reason, ThemeReason::Daylight);
    }
}
