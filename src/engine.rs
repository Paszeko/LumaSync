//! Pure OS-independent decision engine:
//! - Dark/Light mode state machine with Schmitt-trigger hysteresis and debouncing
//! - Circadian blue-light Kelvin curve (solar + DLMO sleep schedule)
//! - Hardware DDC/CI brightness curve with per-monitor profile clamping & deadband

use std::collections::HashMap;
use std::f64::consts::PI;

use chrono::{DateTime, Duration, NaiveTime, Timelike, Utc};

use crate::config::{Config, MonitorDdcOverride, RoomLightMode, RoomThemePolicy, ThemeMode};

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
    LightRoom,
    ForcedLight,
    ForcedDark,
}

impl ThemeReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::Daylight => "Daylight",
            Self::Night => "Night",
            Self::OvercastDark => "Overcast",
            Self::LightRoom => "Light Room",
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
    pub room_light_mode: RoomLightMode,
    pub target_kelvin: u32,
    pub should_apply_kelvin: bool,
    pub global_brightness_pct: u8,
    pub brightness_factor: f64,
    pub ddc_active: bool,
    pub blue_light_paused: bool,
    pub estimated_lux: f64,
    pub solar_elevation_deg: f64,
    pub base_kelvin: u32,
    pub base_brightness_factor: f64,
    pub user_blue_paused: bool,
    pub ddc_user_active: bool,
}

impl EngineDecision {
    /// Computes `(target_kelvin, ddc_active, brightness_factor)` for a specific monitor's
    /// pause state using the same rules as `DecisionEngine::evaluate`.
    pub fn profile_for_pause(&self, pause: AutoPauseKind, cfg: &Config) -> (u32, bool, f64) {
        let target_kelvin = if self.user_blue_paused || pause == AutoPauseKind::ExcludedApp {
            6500
        } else if pause == AutoPauseKind::GameOrFullscreen {
            let game_k = if self.room_light_mode == RoomLightMode::Neutral {
                cfg.pause.game_kelvin.max(6000)
            } else {
                cfg.pause.game_kelvin
            };
            self.base_kelvin.max(game_k)
        } else {
            self.base_kelvin
        };

        let (ddc_active, brightness_factor) = if pause == AutoPauseKind::GameOrFullscreen
            && cfg.pause.boost_ddc_on_pause
            && self.ddc_user_active
        {
            let game_f = match self.room_light_mode {
                RoomLightMode::Off => cfg.pause.game_brightness_factor,
                RoomLightMode::Warm => cfg.pause.game_brightness_factor.max(0.75),
                RoomLightMode::Neutral => cfg.pause.game_brightness_factor.max(0.85),
            };
            (true, self.base_brightness_factor.max(game_f))
        } else {
            let active =
                self.ddc_user_active && !(pause.is_paused() && cfg.pause.freeze_ddc_on_pause);
            (active, self.base_brightness_factor)
        };

        (target_kelvin, ddc_active, brightness_factor)
    }
}

/// Stateful pure-Rust decision engine.
pub struct DecisionEngine {
    pub theme: Theme,
    pub theme_reason: ThemeReason,
    pub theme_override: Option<ThemeMode>,
    pub room_light_mode: RoomLightMode,
    pub last_active_room_preset: RoomLightMode,
    pub blue_light_mode: BlueLightMode,
    pub ddc_mode: DdcMode,
    dark_condition_since: Option<DateTime<Utc>>,
    last_applied_kelvin: Option<u32>,
    last_monitor_brightness: HashMap<String, u8>,
    last_solar_elevation: f64,
    last_in_room_schedule: Option<bool>,
    room_manual_override: bool,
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
            room_light_mode: RoomLightMode::Off,
            last_active_room_preset: RoomLightMode::Warm,
            blue_light_mode: BlueLightMode::Active,
            ddc_mode: DdcMode::Auto,
            dark_condition_since: None,
            last_applied_kelvin: None,
            last_monitor_brightness: HashMap::new(),
            last_solar_elevation: 45.0,
            last_in_room_schedule: None,
            room_manual_override: false,
        }
    }

    /// Seeds the initial theme state from the OS registry at startup so restarting
    /// during an overcast day does not briefly flash Light Mode while debouncing.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn seed_initial_theme(&mut self, theme: Theme) {
        self.theme = theme;
        self.theme_reason = match theme {
            Theme::Light => ThemeReason::Daylight,
            Theme::Dark => ThemeReason::OvercastDark,
        };
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn set_theme_override(&mut self, mode: ThemeMode) {
        self.theme_override = Some(mode);
        if mode == ThemeMode::Auto {
            self.dark_condition_since = None;
        }
    }

    /// Manual user change to Light Room Mode (overrides any active evening schedule
    /// until the next schedule boundary or dawn auto-reset).
    pub fn set_room_light_mode(&mut self, mode: RoomLightMode) {
        self.room_light_mode = mode;
        if mode.is_lit() {
            self.last_active_room_preset = mode;
        }
        self.room_manual_override = true;
        self.last_applied_kelvin = None;
    }

    /// Applies room-light configuration on startup or config reload without marking it as
    /// a manual override, so an enabled evening schedule can take effect immediately.
    pub fn set_room_light_mode_from_config(&mut self, mode: RoomLightMode) {
        self.room_light_mode = mode;
        if mode.is_lit() {
            self.last_active_room_preset = mode;
        }
        self.room_manual_override = false;
        self.last_in_room_schedule = None;
        self.last_applied_kelvin = None;
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn toggle_light_room(&mut self, fallback_preset: RoomLightMode) -> RoomLightMode {
        let next = if self.room_light_mode.is_lit() {
            RoomLightMode::Off
        } else if self.last_active_room_preset.is_lit() {
            self.last_active_room_preset
        } else if fallback_preset.is_lit() {
            fallback_preset
        } else {
            RoomLightMode::Warm
        };
        self.set_room_light_mode(next);
        next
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

    /// Clears the cached applied Kelvin so the next `evaluate()` always requests a fresh
    /// gamma LUT apply (e.g. after monitor reconnect / wake from sleep).
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn invalidate_applied_kelvin(&mut self) {
        self.last_applied_kelvin = None;
    }

    pub fn mark_kelvin_applied(&mut self, kelvin: u32) {
        self.last_applied_kelvin = Some(kelvin);
    }

    /// Evaluates theme hysteresis, circadian Kelvin target, room-lighting adjustments,
    /// and global DDC brightness.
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

        // Optional evening room-light schedule: automatically enters/exits Light Room Mode
        // at schedule boundaries while respecting manual toggles until the next boundary.
        if cfg.room_light.schedule_enabled {
            let in_window = cfg.is_in_room_schedule(input.local_time);
            match self.last_in_room_schedule {
                None => {
                    if in_window && !self.room_manual_override && !self.room_light_mode.is_lit() {
                        let preset = if self.last_active_room_preset.is_lit() {
                            self.last_active_room_preset
                        } else if cfg.room_light.default_preset.is_lit() {
                            cfg.room_light.default_preset
                        } else {
                            RoomLightMode::Warm
                        };
                        self.room_light_mode = preset;
                        self.last_applied_kelvin = None;
                    }
                }
                Some(prev) if prev != in_window => {
                    self.room_manual_override = false;
                    let target = if in_window {
                        if self.last_active_room_preset.is_lit() {
                            self.last_active_room_preset
                        } else if cfg.room_light.default_preset.is_lit() {
                            cfg.room_light.default_preset
                        } else {
                            RoomLightMode::Warm
                        }
                    } else {
                        RoomLightMode::Off
                    };
                    if self.room_light_mode != target {
                        self.room_light_mode = target;
                        self.last_applied_kelvin = None;
                    }
                }
                Some(_) => {}
            }
            self.last_in_room_schedule = Some(in_window);
        } else {
            self.last_in_room_schedule = None;
        }

        // Automatically reset Light Room Mode back to Dark Room after sunrise.
        if cfg.room_light.auto_reset_at_dawn
            && self.room_light_mode.is_lit()
            && self.last_solar_elevation <= 0.0
            && input.solar_elevation_deg > 0.0
        {
            self.room_light_mode = RoomLightMode::Off;
            self.room_manual_override = false;
            self.last_applied_kelvin = None;
        }
        self.last_solar_elevation = input.solar_elevation_deg;

        // 1. Theme state machine with Schmitt-trigger hysteresis + optional Room Light policy
        let effective_mode = self.theme_override.unwrap_or(cfg.theme.mode);
        self.update_theme(
            effective_mode,
            input.utc_now,
            input.solar_elevation_deg,
            input.estimated_lux,
            cfg,
        );

        // 2. Circadian Kelvin curve + Room Light Mode harmonization
        let user_blue_paused =
            !cfg.circadian.enabled || !matches!(self.blue_light_mode, BlueLightMode::Active);
        let auto_paused = input.auto_pause.is_paused();
        let blue_light_paused = user_blue_paused || auto_paused;

        let is_overcast_dark = self.theme_reason == ThemeReason::OvercastDark
            || (self.theme_reason == ThemeReason::LightRoom
                && input.solar_elevation_deg > 0.0
                && input.estimated_lux < cfg.weather.dark_threshold_lux);

        let scheduled_kelvin = compute_circadian_kelvin(
            input.solar_elevation_deg,
            input.local_time,
            is_overcast_dark,
            cfg,
        );
        let effective_scheduled_kelvin = apply_room_light_kelvin(
            scheduled_kelvin,
            input.solar_elevation_deg,
            input.local_time,
            input.estimated_lux,
            self.room_light_mode,
            cfg,
        );

        let base_kelvin = if user_blue_paused {
            6500
        } else {
            effective_scheduled_kelvin
        };

        // 3. Hardware DDC brightness curve + Room Light Mode floor compensation
        let ddc_user_active = cfg.ddc.enabled && matches!(self.ddc_mode, DdcMode::Auto);
        let scheduled_factor =
            compute_brightness_factor(input.solar_elevation_deg, input.estimated_lux, cfg);
        let effective_scheduled_factor = apply_room_light_brightness_factor(
            scheduled_factor,
            input.local_time,
            self.room_light_mode,
            cfg,
        );

        let mut decision = EngineDecision {
            theme: self.theme,
            theme_reason: self.theme_reason,
            room_light_mode: self.room_light_mode,
            target_kelvin: base_kelvin,
            should_apply_kelvin: false,
            global_brightness_pct: 0,
            brightness_factor: effective_scheduled_factor,
            ddc_active: ddc_user_active,
            blue_light_paused,
            estimated_lux: input.estimated_lux,
            solar_elevation_deg: input.solar_elevation_deg,
            base_kelvin,
            base_brightness_factor: effective_scheduled_factor,
            user_blue_paused,
            ddc_user_active,
        };

        let (target_kelvin, ddc_active, brightness_factor) =
            decision.profile_for_pause(input.auto_pause, cfg);

        let should_apply_kelvin = match self.last_applied_kelvin {
            None => true,
            Some(prev) => {
                prev.abs_diff(target_kelvin) >= cfg.circadian.min_kelvin_delta
                    || (blue_light_paused && prev != target_kelvin)
            }
        };

        let span = f64::from(
            cfg.ddc
                .sunny_brightness
                .saturating_sub(cfg.ddc.night_brightness),
        );
        let global_brightness_pct = (f64::from(cfg.ddc.night_brightness) + brightness_factor * span)
            .round()
            .clamp(0.0, 100.0) as u8;

        decision.target_kelvin = target_kelvin;
        decision.should_apply_kelvin = should_apply_kelvin;
        decision.global_brightness_pct = global_brightness_pct;
        decision.brightness_factor = brightness_factor;
        decision.ddc_active = ddc_active;
        decision
    }

    /// Computes per-monitor target brightness applying relative range scaling
    /// (`min_brightness..=max_brightness`), offset, and adaptive deadband.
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

        // For narrow calibrated ranges (e.g. 5..17% on bright HDR displays), use a 1% deadband
        // so DLMO evening brightness steps are not swallowed by the default 2% threshold.
        let effective_min_delta = match ov {
            Some(m) if m.max_brightness.saturating_sub(m.min_brightness) <= 30 => 1,
            _ => cfg.ddc.min_delta_percent,
        };

        if !force_sync
            && let Some(&prev) = self.last_monitor_brightness.get(stable_id)
            && prev.abs_diff(target) < effective_min_delta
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

        // First compute the natural solar + weather theme state.
        if elevation <= 0.0 {
            self.theme = Theme::Dark;
            self.theme_reason = ThemeReason::Night;
            self.dark_condition_since = None;
        } else {
            if self.theme_reason == ThemeReason::LightRoom {
                // Re-evaluate immediately against outdoor light if Light Room was just toggled off
                // or switched to a preset with KeepAuto/ForceDark.
                if lux < cfg.weather.dark_threshold_lux {
                    self.theme = Theme::Dark;
                    self.theme_reason = ThemeReason::OvercastDark;
                    self.dark_condition_since = None;
                } else {
                    self.theme = Theme::Light;
                    self.theme_reason = ThemeReason::Daylight;
                    self.dark_condition_since = None;
                }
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

        // Apply room-lighting theme policy when a room ceiling light preset is active.
        if self.room_light_mode.is_lit() {
            let policy = match self.room_light_mode {
                RoomLightMode::Warm => cfg.room_light.warm_theme,
                RoomLightMode::Neutral => cfg.room_light.neutral_theme,
                RoomLightMode::Off => RoomThemePolicy::KeepAuto,
            };
            match policy {
                RoomThemePolicy::ForceLight if self.theme == Theme::Dark => {
                    self.theme = Theme::Light;
                    self.theme_reason = ThemeReason::LightRoom;
                }
                RoomThemePolicy::ForceDark if self.theme == Theme::Light => {
                    self.theme = Theme::Dark;
                    self.theme_reason = ThemeReason::LightRoom;
                }
                _ => {}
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

struct SleepCycleMetrics {
    wake_cycle_len: f64,
    sleep_cycle_len: f64,
    since_wake: f64,
    until_wake: f64,
    dlmo_start: f64,
}

fn sleep_cycle_metrics(local_time: NaiveTime, cfg: &Config) -> SleepCycleMetrics {
    let sleep_min = time_to_minutes(cfg.sleep_naive_time());
    let wake_min = time_to_minutes(cfg.wake_naive_time());
    let now_min = time_to_minutes(local_time);

    // Express time relative to `wake_time` in `[0, 1440)` minutes so midnight crossings work uniformly.
    let wake_cycle_len = (sleep_min - wake_min).rem_euclid(1440.0).max(60.0);
    let sleep_cycle_len = (1440.0 - wake_cycle_len).max(60.0);
    let since_wake = (now_min - wake_min).rem_euclid(1440.0);
    let dlmo_lead =
        f64::from(cfg.circadian.dlmo_lead_minutes).min((wake_cycle_len - 30.0).max(1.0));
    let dlmo_start = (wake_cycle_len - dlmo_lead).max(30.0);
    let until_wake = (1440.0 - since_wake).rem_euclid(1440.0);

    SleepCycleMetrics {
        wake_cycle_len,
        sleep_cycle_len,
        since_wake,
        until_wake,
        dlmo_start,
    }
}

/// Smooth DLMO wind-down progress in `[0.0, 1.0]`:
/// `0.0` during daytime, ramping cosine `0.0 -> 1.0` over `dlmo_lead_minutes` before `sleep_time`,
/// `1.0` through the night, and ramping back `1.0 -> 0.0` over `[wake - 60 min, wake + 30 min]`.
pub fn compute_dlmo_progress(local_time: NaiveTime, cfg: &Config) -> f64 {
    let m = sleep_cycle_metrics(local_time, cfg);
    if m.since_wake <= 30.0 {
        return 1.0 - smooth_cosine((60.0 + m.since_wake) / 90.0);
    }
    if m.until_wake <= 60.0 {
        return 1.0 - smooth_cosine((60.0 - m.until_wake) / 90.0);
    }
    if m.since_wake < m.dlmo_start {
        0.0
    } else if m.since_wake <= m.wake_cycle_len {
        let span = (m.wake_cycle_len - m.dlmo_start).max(1.0);
        smooth_cosine((m.since_wake - m.dlmo_start) / span)
    } else {
        1.0
    }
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

    let golden_top = c.golden_hour_elevation_deg.max(2.0);
    let horizon_k = lerp_u32(c.twilight_kelvin, c.day_kelvin, 0.5).clamp(
        c.twilight_kelvin,
        c.overcast_day_kelvin.max(c.twilight_kelvin),
    );
    let solar_k = if solar_elevation_deg >= golden_top {
        day_base
    } else if solar_elevation_deg <= -6.0 {
        c.twilight_kelvin
    } else if solar_elevation_deg > 0.0 {
        lerp_u32(
            horizon_k,
            day_base,
            smooth_cosine(solar_elevation_deg / golden_top),
        )
    } else {
        lerp_u32(
            c.twilight_kelvin,
            horizon_k,
            smooth_cosine((solar_elevation_deg + 6.0) / 6.0),
        )
    };

    let m = sleep_cycle_metrics(local_time, cfg);

    // Windows in minutes:
    // - Dawn wake ramp: [wake - 60, wake + 30]
    // - Pre-sleep DLMO ramp: [sleep - dlmo_lead_minutes, sleep] (continuous from `solar_k`)
    // - Post-sleep settle: [sleep, sleep + 30]
    // - Deep night: [sleep + 30, wake - 60]
    if m.since_wake <= 30.0 {
        let progress = (60.0 + m.since_wake) / 90.0;
        let u = smooth_cosine(progress);
        return lerp_u32(c.night_kelvin, solar_k, u);
    }

    if m.until_wake <= 60.0 {
        let progress = (60.0 - m.until_wake) / 90.0;
        let u = smooth_cosine(progress);
        return lerp_u32(c.night_kelvin, solar_k, u);
    }

    if m.since_wake < m.dlmo_start {
        solar_k
    } else if m.since_wake <= m.wake_cycle_len {
        let span = (m.wake_cycle_len - m.dlmo_start).max(1.0);
        let u = smooth_cosine((m.since_wake - m.dlmo_start) / span);
        // Interpolate from the live `solar_k` down to `presleep_kelvin` to avoid any summer cliff jump.
        lerp_u32(solar_k, c.presleep_kelvin, u).min(solar_k)
    } else {
        let since_sleep = m.since_wake - m.wake_cycle_len;
        let settle_span = (m.sleep_cycle_len * 0.25).clamp(1.0, 30.0);
        if since_sleep < settle_span {
            let u = smooth_cosine(since_sleep / settle_span);
            lerp_u32(c.presleep_kelvin, c.night_kelvin, u).min(solar_k)
        } else {
            c.night_kelvin
        }
    }
}

/// Harmonizes color temperature with an active evening/night room ceiling light (`Light Room Mode`).
/// Smoothly blends across lux and solar elevation to avoid any cliff jump at sunset on overcast days.
pub fn apply_room_light_kelvin(
    scheduled_kelvin: u32,
    solar_elevation_deg: f64,
    local_time: NaiveTime,
    estimated_lux: f64,
    room_mode: RoomLightMode,
    cfg: &Config,
) -> u32 {
    let (evening_k, night_k, overcast_k) = match room_mode {
        RoomLightMode::Off => return scheduled_kelvin,
        RoomLightMode::Warm => (
            cfg.room_light.warm_evening_kelvin,
            cfg.room_light.warm_night_kelvin,
            cfg.room_light.warm_overcast_kelvin,
        ),
        RoomLightMode::Neutral => (
            cfg.room_light.neutral_evening_kelvin,
            cfg.room_light.neutral_night_kelvin,
            cfg.room_light.neutral_overcast_kelvin,
        ),
    };

    let p = compute_dlmo_progress(local_time, cfg);
    let room_k = lerp_u32(evening_k, night_k, p);
    let overcast_target = lerp_u32(overcast_k, room_k, p);
    let golden_top = cfg.circadian.golden_hour_elevation_deg.max(2.0);

    let lux_span = (cfg.weather.light_threshold_lux - cfg.weather.dark_threshold_lux).max(1.0);
    let lux_u = smooth_cosine(
        ((estimated_lux - cfg.weather.dark_threshold_lux) / lux_span).clamp(0.0, 1.0),
    );
    let elev_day_u = smooth_cosine((solar_elevation_deg / golden_top).clamp(0.0, 1.0));
    let sunny_weight = lux_u * elev_day_u;

    let twilight_w =
        smooth_cosine(((solar_elevation_deg + 6.0) / (golden_top + 6.0)).clamp(0.0, 1.0));
    let overcast_curve = lerp_u32(room_k, overcast_target, twilight_w);
    let sunny_curve = scheduled_kelvin.max(room_k);
    lerp_u32(overcast_curve, sunny_curve, sunny_weight)
}

/// Raises the minimum normalized DDC brightness factor (`0.0..=1.0`) when a room ceiling light is on,
/// compensating for LUT photopic transmittance loss and maintaining a balanced surround ratio (~3:1).
pub fn apply_room_light_brightness_factor(
    scheduled_factor: f64,
    local_time: NaiveTime,
    room_mode: RoomLightMode,
    cfg: &Config,
) -> f64 {
    let (evening_f, night_f) = match room_mode {
        RoomLightMode::Off => return scheduled_factor,
        RoomLightMode::Warm => (
            cfg.room_light.warm_brightness_factor,
            cfg.room_light.warm_night_brightness_factor,
        ),
        RoomLightMode::Neutral => (
            cfg.room_light.neutral_brightness_factor,
            cfg.room_light.neutral_night_brightness_factor,
        ),
    };

    let p = compute_dlmo_progress(local_time, cfg);
    let room_f = evening_f + (night_f - evening_f) * p;
    scheduled_factor.max(room_f).clamp(0.0, 1.0)
}

fn time_to_minutes(t: NaiveTime) -> f64 {
    f64::from(t.hour()) * 60.0 + f64::from(t.minute()) + f64::from(t.second()) / 60.0
}

/// Normalized brightness factor in `[0.0, 1.0]` (`0.0` = deep night, `1.0` = bright sunny day).
/// Smoothly continuous across `-6° .. 0° .. golden_hour_elevation_deg` with zero cliff at sunset,
/// and gently dims below `overcast_ratio` during severe daytime storms (`< 2,000 lx`).
pub fn compute_brightness_factor(solar_elevation_deg: f64, lux: f64, cfg: &Config) -> f64 {
    let d = &cfg.ddc;
    let span = f64::from(d.sunny_brightness.saturating_sub(d.night_brightness)).max(1.0);
    let overcast_ratio = (f64::from(d.overcast_brightness.saturating_sub(d.night_brightness))
        / span)
        .clamp(0.1, 0.9);

    if solar_elevation_deg <= -6.0 {
        return 0.0;
    }

    // Allow severe daytime storms / deep dusk (< 2,000 lx) to dim gently down to 65% of overcast_ratio,
    // while >= 2,000 lx gives exact 1.0 * overcast_ratio at the overcast baseline.
    let low_lux_scale = 0.65 + 0.35 * smooth_cosine(((lux - 200.0) / 1_800.0).clamp(0.0, 1.0));
    let overcast_base = overcast_ratio * low_lux_scale;

    if solar_elevation_deg <= 0.0 {
        smooth_cosine((solar_elevation_deg + 6.0) / 6.0) * overcast_base
    } else {
        let golden_top = cfg.circadian.golden_hour_elevation_deg.max(2.0);
        let horizon_weight = smooth_cosine((solar_elevation_deg / golden_top).clamp(0.0, 1.0));
        let denom = (35_000.0_f64 / 2_000.0).ln();
        let sunny_u = ((lux.max(2_000.0) / 2_000.0).ln() / denom).clamp(0.0, 1.0);
        overcast_base + horizon_weight * sunny_u * (1.0 - overcast_base)
    }
}

/// Computes global hardware brightness target (`0..=100%`) from solar elevation & lux.
#[cfg(test)]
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

        // Golden hour / civil twilight monotonic reduction (6 deg -> -6 deg)
        let k_6 = compute_circadian_kelvin(6.0, local(18, 0), false, &cfg);
        let k_0 = compute_circadian_kelvin(0.0, local(19, 0), false, &cfg);
        let k_neg6 = compute_circadian_kelvin(-6.0, local(19, 55), false, &cfg);
        assert_eq!(k_6, 6500);
        assert!(k_0 < k_6 && k_0 > k_neg6);
        assert_eq!(k_neg6, 3600);

        // Pre-sleep DLMO window (20:00 -> 23:00, 3h lead): 3600K -> 2700K
        let k_dlmo_mid = compute_circadian_kelvin(-10.0, local(21, 30), false, &cfg);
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

    #[test]
    fn warsaw_summer_and_winter_24h_curve_has_no_cliff_jumps() {
        let cfg = Config::default();

        for (month, day, tz_offset_h) in [(6, 21, 2), (12, 21, 1)] {
            let mut prev_k: Option<u32> = None;
            for mins in 0..1440 {
                let hh = (mins / 60) as u32;
                let mm = (mins % 60) as u32;
                let local_dt = NaiveTime::from_hms_opt(hh, mm, 0).unwrap();
                let utc_dt = Utc.with_ymd_and_hms(2026, month, day, hh, mm, 0).unwrap()
                    - Duration::hours(tz_offset_h);
                let elev =
                    crate::solar::calculate_solar_position(utc_dt, 52.2297, 21.0122).elevation_deg;
                let k = compute_circadian_kelvin(elev, local_dt, false, &cfg);
                if let Some(pk) = prev_k {
                    assert!(
                        pk.abs_diff(k) <= 120,
                        "cliff jump on {month:02}-{day:02} at {hh:02}:{mm:02} (elev {elev:.1}): {pk}K -> {k}K"
                    );
                }
                prev_k = Some(k);
            }
        }

        // Verify December Warsaw midday stays full 6500K across working core hours (09:00..=14:00 CET)
        for hh in 9..=14 {
            let utc_dt = Utc.with_ymd_and_hms(2026, 12, 21, hh, 0, 0).unwrap() - Duration::hours(1);
            let elev =
                crate::solar::calculate_solar_position(utc_dt, 52.2297, 21.0122).elevation_deg;
            let k = compute_circadian_kelvin(elev, local(hh, 0), false, &cfg);
            assert_eq!(k, 6500, "December {hh:02}:00 CET (elev {elev:.1}) got {k}K");
        }
    }

    #[test]
    fn light_room_warm_and_neutral_scenarios_work_end_to_end() {
        let mut engine = DecisionEngine::new();
        let cfg = Config::default();

        // Toggle uses Warm by default, remembers last selected active preset (Neutral)
        assert_eq!(
            engine.toggle_light_room(cfg.room_light.default_preset),
            RoomLightMode::Warm
        );
        let warm_eve = engine.evaluate(
            &EvalInput {
                utc_now: utc(18, 0),
                local_time: local(19, 0),
                solar_elevation_deg: -12.0,
                estimated_lux: 0.0,
                auto_pause: AutoPauseKind::None,
            },
            &cfg,
        );
        assert_eq!(warm_eve.room_light_mode, RoomLightMode::Warm);
        assert_eq!(warm_eve.theme, Theme::Dark); // warm_theme = keep_auto
        assert_eq!(warm_eve.target_kelvin, 3800);
        assert!((warm_eve.brightness_factor - 0.50).abs() < 1e-6);

        // Warm deep night settles to GDI-safe 3300K and 0.42 factor
        let warm_night = engine.evaluate(
            &EvalInput {
                utc_now: utc(23, 0),
                local_time: local(23, 45),
                solar_elevation_deg: -25.0,
                estimated_lux: 0.0,
                auto_pause: AutoPauseKind::None,
            },
            &cfg,
        );
        assert_eq!(warm_night.target_kelvin, 3300);
        assert!((warm_night.brightness_factor - 0.42).abs() < 1e-6);

        // Calibrated monitor [5, 25] scales Warm evening & night proportionally
        let ov = MonitorDdcOverride {
            id: "GSM7707".to_string(),
            friendly_name: "LG".to_string(),
            enabled: true,
            min_brightness: 5,
            max_brightness: 25,
            offset: 0,
        };
        assert_eq!(
            compute_monitor_brightness(warm_eve.global_brightness_pct, 0.50, Some(&ov)),
            Some(15)
        );
        assert_eq!(
            compute_monitor_brightness(warm_night.global_brightness_pct, 0.42, Some(&ov)),
            Some(13)
        );

        // Switch to Neutral (3500-4500K chandelier): switches theme to Light (LightRoom) and raises K/DDC
        engine.set_room_light_mode(RoomLightMode::Neutral);
        let neutral_eve = engine.evaluate(
            &EvalInput {
                utc_now: utc(18, 5),
                local_time: local(19, 5),
                solar_elevation_deg: -12.0,
                estimated_lux: 0.0,
                auto_pause: AutoPauseKind::None,
            },
            &cfg,
        );
        assert_eq!(neutral_eve.theme, Theme::Light);
        assert_eq!(neutral_eve.theme_reason, ThemeReason::LightRoom);
        assert_eq!(neutral_eve.target_kelvin, 4800);
        assert!((neutral_eve.brightness_factor - 0.65).abs() < 1e-6);

        let neutral_night = engine.evaluate(
            &EvalInput {
                utc_now: utc(23, 5),
                local_time: local(23, 50),
                solar_elevation_deg: -25.0,
                estimated_lux: 0.0,
                auto_pause: AutoPauseKind::None,
            },
            &cfg,
        );
        assert_eq!(neutral_night.target_kelvin, 4200);
        assert!((neutral_night.brightness_factor - 0.55).abs() < 1e-6);

        // Gaming in Neutral Light Room boosts to 6000K and 0.85 factor
        let neutral_game = engine.evaluate(
            &EvalInput {
                utc_now: utc(23, 10),
                local_time: local(23, 55),
                solar_elevation_deg: -25.0,
                estimated_lux: 0.0,
                auto_pause: AutoPauseKind::GameOrFullscreen,
            },
            &cfg,
        );
        assert_eq!(neutral_game.target_kelvin, 6000);
        assert!((neutral_game.brightness_factor - 0.85).abs() < 1e-6);

        // Manual ForceDark overrides Neutral Light Room theme policy
        engine.set_theme_override(ThemeMode::ForceDark);
        let forced = engine.evaluate(
            &EvalInput {
                utc_now: utc(23, 12),
                local_time: local(23, 57),
                solar_elevation_deg: -25.0,
                estimated_lux: 0.0,
                auto_pause: AutoPauseKind::None,
            },
            &cfg,
        );
        assert_eq!(forced.theme, Theme::Dark);
        assert_eq!(forced.theme_reason, ThemeReason::ForcedDark);
        engine.set_theme_override(ThemeMode::Auto);

        // Toggle off -> Dark Room, toggle back on -> remembers Neutral
        assert_eq!(
            engine.toggle_light_room(cfg.room_light.default_preset),
            RoomLightMode::Off
        );
        assert_eq!(
            engine.toggle_light_room(cfg.room_light.default_preset),
            RoomLightMode::Neutral
        );

        // Dawn crossing (<= 0 -> > 0) auto-resets Light Room back to Off;
        // Schmitt hysteresis holds Dark until elevation > 2.0 deg and lux > light_threshold_lux.
        let dawn_reset = engine.evaluate(
            &EvalInput {
                utc_now: utc(5, 0),
                local_time: local(7, 0),
                solar_elevation_deg: 1.5,
                estimated_lux: 12_000.0,
                auto_pause: AutoPauseKind::None,
            },
            &cfg,
        );
        assert_eq!(dawn_reset.room_light_mode, RoomLightMode::Off);
        assert_eq!(dawn_reset.theme, Theme::Dark);

        let dawn = engine.evaluate(
            &EvalInput {
                utc_now: utc(5, 15),
                local_time: local(7, 15),
                solar_elevation_deg: 3.0,
                estimated_lux: 12_000.0,
                auto_pause: AutoPauseKind::None,
            },
            &cfg,
        );
        assert_eq!(dawn.room_light_mode, RoomLightMode::Off);
        assert_eq!(dawn.theme, Theme::Light);
        assert_eq!(dawn.theme_reason, ThemeReason::Daylight);

        // Sunny day priority: even if Warm Room is manually turned on at noon, 6500K & sunny lux win
        engine.set_room_light_mode(RoomLightMode::Warm);
        let sunny = engine.evaluate(
            &EvalInput {
                utc_now: utc(12, 0),
                local_time: local(13, 0),
                solar_elevation_deg: 45.0,
                estimated_lux: 40_000.0,
                auto_pause: AutoPauseKind::None,
            },
            &cfg,
        );
        assert_eq!(sunny.target_kelvin, 6500);
        assert_eq!(sunny.global_brightness_pct, 85);

        // Dark overcast day with Warm chandelier harmonizes to warm_overcast_kelvin (4600K)
        let _ = engine.evaluate(
            &EvalInput {
                utc_now: utc(12, 5),
                local_time: local(13, 5),
                solar_elevation_deg: 15.0,
                estimated_lux: 1_500.0,
                auto_pause: AutoPauseKind::None,
            },
            &cfg,
        );
        let overcast_warm = engine.evaluate(
            &EvalInput {
                utc_now: utc(12, 20),
                local_time: local(13, 20),
                solar_elevation_deg: 15.0,
                estimated_lux: 1_500.0,
                auto_pause: AutoPauseKind::None,
            },
            &cfg,
        );
        assert_eq!(overcast_warm.theme_reason, ThemeReason::OvercastDark);
        assert_eq!(overcast_warm.target_kelvin, 4600);
        assert!((overcast_warm.brightness_factor - 0.50).abs() < 1e-6);
    }

    #[test]
    fn room_theme_force_dark_and_initial_theme_seed_and_schedule_work() {
        let mut cfg = Config::default();
        cfg.room_light.warm_theme = RoomThemePolicy::ForceDark;

        // 1. RoomThemePolicy::ForceDark forces Dark Mode even during bright twilight/daylight.
        let mut engine = DecisionEngine::new();
        engine.set_room_light_mode(RoomLightMode::Warm);
        let d = engine.evaluate(
            &EvalInput {
                utc_now: utc(14, 0),
                local_time: local(15, 0),
                solar_elevation_deg: 20.0,
                estimated_lux: 18_000.0,
                auto_pause: AutoPauseKind::None,
            },
            &cfg,
        );
        assert_eq!(d.theme, Theme::Dark);
        assert_eq!(d.theme_reason, ThemeReason::LightRoom);

        // 2. Seeding initial Dark theme prevents Light Mode flash on overcast restart.
        let mut seeded = DecisionEngine::new();
        seeded.seed_initial_theme(Theme::Dark);
        let overcast = seeded.evaluate(
            &EvalInput {
                utc_now: utc(10, 0),
                local_time: local(11, 0),
                solar_elevation_deg: 15.0,
                estimated_lux: 2_000.0,
                auto_pause: AutoPauseKind::None,
            },
            &Config::default(),
        );
        assert_eq!(overcast.theme, Theme::Dark);

        // 3. Optional evening schedule auto-engages at 17:00, respects manual Off until 23:00,
        //    and auto-resets at 23:00.
        let mut sched_cfg = Config::default();
        sched_cfg.room_light.schedule_enabled = true;
        sched_cfg.room_light.schedule_start = "17:00".to_string();
        sched_cfg.room_light.schedule_end = "23:00".to_string();
        sched_cfg.room_light.default_preset = RoomLightMode::Warm;

        let mut sched_engine = DecisionEngine::new();
        sched_engine.set_room_light_mode_from_config(RoomLightMode::Off);

        // Before 17:00 -> stays Off
        let before = sched_engine.evaluate(
            &EvalInput {
                utc_now: utc(15, 30),
                local_time: local(16, 30),
                solar_elevation_deg: 5.0,
                estimated_lux: 5_000.0,
                auto_pause: AutoPauseKind::None,
            },
            &sched_cfg,
        );
        assert_eq!(before.room_light_mode, RoomLightMode::Off);

        // Entering 17:00 -> auto-engages Warm
        let entered = sched_engine.evaluate(
            &EvalInput {
                utc_now: utc(16, 5),
                local_time: local(17, 5),
                solar_elevation_deg: -4.0,
                estimated_lux: 0.0,
                auto_pause: AutoPauseKind::None,
            },
            &sched_cfg,
        );
        assert_eq!(entered.room_light_mode, RoomLightMode::Warm);

        // Manual Off inside window is respected
        sched_engine.set_room_light_mode(RoomLightMode::Off);
        let manual_off = sched_engine.evaluate(
            &EvalInput {
                utc_now: utc(18, 0),
                local_time: local(19, 0),
                solar_elevation_deg: -15.0,
                estimated_lux: 0.0,
                auto_pause: AutoPauseKind::None,
            },
            &sched_cfg,
        );
        assert_eq!(manual_off.room_light_mode, RoomLightMode::Off);

        // Manually back to Neutral inside window -> auto-resets to Off when leaving 23:00
        sched_engine.set_room_light_mode(RoomLightMode::Neutral);
        let _ = sched_engine.evaluate(
            &EvalInput {
                utc_now: utc(21, 0),
                local_time: local(22, 0),
                solar_elevation_deg: -25.0,
                estimated_lux: 0.0,
                auto_pause: AutoPauseKind::None,
            },
            &sched_cfg,
        );
        let exited = sched_engine.evaluate(
            &EvalInput {
                utc_now: utc(22, 5),
                local_time: local(23, 5),
                solar_elevation_deg: -30.0,
                estimated_lux: 0.0,
                auto_pause: AutoPauseKind::None,
            },
            &sched_cfg,
        );
        assert_eq!(exited.room_light_mode, RoomLightMode::Off);
    }

    #[test]
    fn brightness_curve_is_continuous_across_sunset_and_dims_severe_storms() {
        let cfg = Config::default();

        // Sweep solar elevation across golden hour -> civil dusk with bright 12,000 lx sky:
        // verify zero cliff jump at 0.0 deg.
        let mut prev = compute_brightness_factor(10.0, 12_000.0, &cfg);
        let mut elev = 9.8;
        while elev >= -7.0 {
            let cur = compute_brightness_factor(elev, 12_000.0, &cfg);
            let step = (prev - cur).abs();
            assert!(
                step < 0.04,
                "cliff jump at elevation {elev:.1}: prev={prev:.4}, cur={cur:.4}, step={step:.4}"
            );
            prev = cur;
            elev -= 0.2;
        }

        // Exact anchors preserved:
        assert_eq!(compute_global_brightness(-10.0, 0.0, &cfg), 20);
        assert_eq!(compute_global_brightness(25.0, 2_000.0, &cfg), 48);
        assert_eq!(compute_global_brightness(45.0, 40_000.0, &cfg), 85);

        // Severe daytime storm (< 2,000 lx, e.g. 600 lx) dims gently below overcast baseline (48%).
        let storm_pct = compute_global_brightness(25.0, 600.0, &cfg);
        assert!(
            storm_pct < 48 && storm_pct > 25,
            "expected gentle sub-overcast storm dimming, got {storm_pct}%"
        );
    }

    #[test]
    fn adaptive_deadband_emits_1pct_dlmo_step_on_narrow_hdr_range() {
        let mut engine = DecisionEngine::new();
        let mut cfg = Config::default();
        cfg.ddc.min_delta_percent = 2;
        cfg.ddc.monitors.push(MonitorDdcOverride {
            id: "GSM7707".to_string(),
            friendly_name: "LG HDR 4K".to_string(),
            enabled: true,
            min_brightness: 5,
            max_brightness: 17, // span = 12 <= 30 -> adaptive deadband = 1%
            offset: 0,
        });

        // Factor 0.50 -> 5 + 0.50 * 12 = 11%
        assert_eq!(
            engine.target_for_monitor("GSM7707", "LG HDR 4K", 52, 0.50, &cfg, false),
            Some(11)
        );
        // Factor 0.42 -> 5 + 0.42 * 12 = 10.04 -> 10% (delta = 1%, emitted despite global 2%)
        assert_eq!(
            engine.target_for_monitor("GSM7707", "LG HDR 4K", 47, 0.42, &cfg, false),
            Some(10)
        );
        // Unchanged tick still suppressed
        assert_eq!(
            engine.target_for_monitor("GSM7707", "LG HDR 4K", 47, 0.42, &cfg, false),
            None
        );
    }

    #[test]
    fn overcast_sunset_has_zero_upward_kelvin_jump_across_room_modes() {
        let cfg = Config::default();

        for mode in [
            RoomLightMode::Off,
            RoomLightMode::Warm,
            RoomLightMode::Neutral,
        ] {
            let mut engine = DecisionEngine::new();
            engine.seed_initial_theme(Theme::Dark);
            engine.set_room_light_mode(mode);
            let mut prev_k: Option<u32> = None;

            for mins in (10 * 60)..(24 * 60) {
                let hh = (mins / 60) as u32;
                let mm = (mins % 60) as u32;
                let local_dt = NaiveTime::from_hms_opt(hh, mm, 0).unwrap();
                let utc_dt =
                    Utc.with_ymd_and_hms(2026, 12, 21, hh, mm, 0).unwrap() - Duration::hours(1);
                let elev =
                    crate::solar::calculate_solar_position(utc_dt, 52.2297, 21.0122).elevation_deg;
                let lux = if elev <= -6.0 {
                    0.0
                } else {
                    1_800.0 * ((elev + 6.0) / 20.0).clamp(0.0, 1.0)
                };
                let d = engine.evaluate(
                    &EvalInput {
                        utc_now: utc_dt,
                        local_time: local_dt,
                        solar_elevation_deg: elev,
                        estimated_lux: lux,
                        auto_pause: AutoPauseKind::None,
                    },
                    &cfg,
                );
                if mins >= 12 * 60
                    && let Some(pk) = prev_k
                {
                    assert!(
                        d.target_kelvin <= pk + 5,
                        "upward Kelvin spike for {mode:?} at {hh:02}:{mm:02} (elev {elev:.2}): {pk}K -> {}K",
                        d.target_kelvin
                    );
                    assert!(
                        pk.abs_diff(d.target_kelvin) <= 120,
                        "cliff jump for {mode:?} at {hh:02}:{mm:02} (elev {elev:.2}): {pk}K -> {}K",
                        d.target_kelvin
                    );
                }
                prev_k = Some(d.target_kelvin);
            }
        }
    }
}
