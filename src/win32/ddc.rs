//! Crash-proof, thread-isolated DDC/CI brightness control via `dxva2.dll` VCP `0x10`.
//!
//! - All I2C operations execute on a dedicated `DdcWorker` thread parked on `mpsc`.
//! - `PHYSICAL_MONITOR` handles are wrapped in RAII `Drop` guards (`DestroyPhysicalMonitors`).
//! - Commands are coalesced per `DisplayId` and paced by `>= 50 ms` per display.
//! - Zero `unwrap()` / `expect()` in runtime code.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows_sys::Win32::Devices::Display::{
    DestroyPhysicalMonitors, GetNumberOfPhysicalMonitorsFromHMONITOR,
    GetPhysicalMonitorsFromHMONITOR, GetVCPFeatureAndVCPFeatureReply, PHYSICAL_MONITOR,
    SetVCPFeature,
};
use windows_sys::Win32::Graphics::Gdi::HMONITOR;

use super::display_topology::DisplayInfo;
use super::last_os_error;

/// VESA MCCS VCP code for Luminance (hardware backlight brightness).
pub const VCP_LUMINANCE: u8 = 0x10;

/// Win32 error code when a monitor handle became invalid or disconnected.
const ERROR_GRAPHICS_MONITOR_NOT_CONNECTED: u32 = 0xC026_2500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DdcStatus {
    Probing,
    Supported {
        current_vcp: u32,
        max_vcp: u32,
        last_percent: u8,
    },
    Unsupported,
    HdrLocked,
}

impl DdcStatus {
    pub fn short_label(self) -> String {
        match self {
            Self::Probing => "Probing...".to_string(),
            Self::Supported { last_percent, .. } => format!("DDC OK ({last_percent}%)"),
            Self::Unsupported => "No DDC/CI".to_string(),
            Self::HdrLocked => "HDR (DDC skipped)".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DdcError {
    EnumFailed(u32),
    VcpReadFailed(u32),
    VcpWriteFailed(u32),
    Disconnected,
    HdrLocked,
    InvalidRange,
}

impl fmt::Display for DdcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EnumFailed(c) => write!(f, "physical monitor enumeration failed (err {c:#x})"),
            Self::VcpReadFailed(c) => write!(f, "VCP 0x10 read failed (err {c:#x})"),
            Self::VcpWriteFailed(c) => write!(f, "VCP 0x10 write failed (err {c:#x})"),
            Self::Disconnected => write!(f, "display disconnected mid-transaction"),
            Self::HdrLocked => write!(f, "DDC locked while HDR active"),
            Self::InvalidRange => write!(f, "monitor reported max VCP luminance == 0"),
        }
    }
}

/// RAII guard guaranteeing `DestroyPhysicalMonitors` runs on every drop/error path.
struct PhysicalMonitorGuard {
    monitors: Vec<PHYSICAL_MONITOR>,
}

impl Drop for PhysicalMonitorGuard {
    fn drop(&mut self) {
        if !self.monitors.is_empty() {
            // SAFETY: `self.monitors` was populated by `GetPhysicalMonitorsFromHMONITOR`
            // and is destroyed exactly once when the guard drops.
            unsafe {
                DestroyPhysicalMonitors(self.monitors.len() as u32, self.monitors.as_ptr());
            }
            self.monitors.clear();
        }
    }
}

/// Scales a percentage (`0..=100`) to a monitor's reported VCP `0x10` `max_value`.
pub fn scale_percent_to_vcp(percent: u8, max_vcp: u32) -> u32 {
    if max_vcp == 0 {
        return 0;
    }
    let pct = f64::from(percent.min(100)) / 100.0;
    (pct * f64::from(max_vcp))
        .round()
        .clamp(0.0, f64::from(max_vcp)) as u32
}

/// Abstraction over DDC/CI hardware calls for offline unit testing of `DdcWorker`.
pub trait BrightnessBackend {
    fn probe_vcp_luminance(&mut self, display: &DisplayInfo) -> Result<(u32, u32), DdcError>;
    fn set_vcp_luminance(
        &mut self,
        display: &DisplayInfo,
        scaled_value: u32,
    ) -> Result<(), DdcError>;
    fn drop_display(&mut self, stable_id: &str);
}

/// Native `dxva2.dll` VCP `0x10` backend keeping RAII physical monitor handles per active display.
#[derive(Default)]
pub struct Win32DdcBackend {
    handles: HashMap<String, PhysicalMonitorGuard>,
}

impl Win32DdcBackend {
    fn ensure_handle(&mut self, display: &DisplayInfo) -> Result<&PhysicalMonitorGuard, DdcError> {
        if !self.handles.contains_key(&display.stable_id) {
            let hmon = display.hmonitor_raw as HMONITOR;
            if hmon.is_null() {
                return Err(DdcError::Disconnected);
            }
            let mut count: u32 = 0;
            // SAFETY: `hmon` is an active HMONITOR; `count` is a valid out pointer.
            let ok_cnt = unsafe { GetNumberOfPhysicalMonitorsFromHMONITOR(hmon, &mut count) };
            if ok_cnt == 0 || count == 0 {
                return Err(DdcError::EnumFailed(last_os_error()));
            }

            let mut list = vec![PHYSICAL_MONITOR::default(); count as usize];
            // SAFETY: `list` has `count` elements matching `GetNumberOfPhysicalMonitorsFromHMONITOR`.
            let ok_get = unsafe { GetPhysicalMonitorsFromHMONITOR(hmon, count, list.as_mut_ptr()) };
            if ok_get == 0 {
                return Err(DdcError::EnumFailed(last_os_error()));
            }
            self.handles.insert(
                display.stable_id.clone(),
                PhysicalMonitorGuard { monitors: list },
            );
        }

        self.handles
            .get(&display.stable_id)
            .ok_or(DdcError::Disconnected)
    }
}

impl BrightnessBackend for Win32DdcBackend {
    fn probe_vcp_luminance(&mut self, display: &DisplayInfo) -> Result<(u32, u32), DdcError> {
        let guard = self.ensure_handle(display)?;
        let Some(pm) = guard.monitors.first() else {
            return Err(DdcError::Disconnected);
        };
        let mut current: u32 = 0;
        let mut max_val: u32 = 0;
        // SAFETY: `pm.hPhysicalMonitor` is owned by `guard`; out pointers are valid u32s.
        let ok = unsafe {
            GetVCPFeatureAndVCPFeatureReply(
                pm.hPhysicalMonitor,
                VCP_LUMINANCE,
                std::ptr::null_mut(),
                &mut current,
                &mut max_val,
            )
        };
        if ok == 0 {
            let code = last_os_error();
            self.handles.remove(&display.stable_id);
            if code == ERROR_GRAPHICS_MONITOR_NOT_CONNECTED {
                return Err(DdcError::Disconnected);
            }
            return Err(DdcError::VcpReadFailed(code));
        }
        if max_val == 0 {
            return Err(DdcError::InvalidRange);
        }
        Ok((current, max_val))
    }

    fn set_vcp_luminance(
        &mut self,
        display: &DisplayInfo,
        scaled_value: u32,
    ) -> Result<(), DdcError> {
        let guard = self.ensure_handle(display)?;
        let Some(pm) = guard.monitors.first() else {
            return Err(DdcError::Disconnected);
        };
        // SAFETY: `pm.hPhysicalMonitor` is owned by `guard`.
        let ok = unsafe { SetVCPFeature(pm.hPhysicalMonitor, VCP_LUMINANCE, scaled_value) };
        if ok == 0 {
            let code = last_os_error();
            if display.is_hdr {
                return Err(DdcError::HdrLocked);
            }
            self.handles.remove(&display.stable_id);
            if code == ERROR_GRAPHICS_MONITOR_NOT_CONNECTED {
                return Err(DdcError::Disconnected);
            }
            return Err(DdcError::VcpWriteFailed(code));
        }
        Ok(())
    }

    fn drop_display(&mut self, stable_id: &str) {
        self.handles.remove(stable_id);
    }
}

/// Target profile boundary being calibrated from the monitor's current hardware brightness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalibrationKind {
    DayMax,
    NightMin,
}

#[derive(Debug, Clone)]
pub enum DdcCommand {
    /// Topology changed, monitor woke, or manual re-detect requested.
    Reconfigure {
        displays: Vec<DisplayInfo>,
        targets_pct: HashMap<String, u8>,
    },
    /// Coalesced brightness target updates keyed by `stable_id`.
    SetTargets(HashMap<String, u8>),
    /// Retries any supported display whose last requested target failed transiently.
    RetryPending,
    /// Re-reads current VCP 0x10 brightness from all supported displays for calibration.
    ReadCurrentBrightness(CalibrationKind),
    Shutdown,
}

#[derive(Debug, Clone)]
pub struct DisplayDdcSnapshot {
    pub friendly_name: String,
    pub status: DdcStatus,
}

#[derive(Debug, Clone, Copy)]
pub struct WorkerOptions {
    pub probe_retries: u8,
    pub retry_delay: Duration,
    pub write_retries: u8,
    pub write_retry_delay: Duration,
    pub min_command_spacing: Duration,
}

impl Default for WorkerOptions {
    fn default() -> Self {
        Self {
            probe_retries: 2,
            retry_delay: Duration::from_millis(1000),
            write_retries: 2,
            write_retry_delay: Duration::from_millis(150),
            min_command_spacing: Duration::from_millis(60),
        }
    }
}

/// Number of consecutive completely failed write cycles before downgrading a supported monitor
/// to `DdcStatus::Unsupported` (prevents a single transient I2C/OSD `err 0x1f` from disabling DDC).
const MAX_CONSECUTIVE_WRITE_FAILURES: u8 = 3;

struct DisplayRuntime {
    info: DisplayInfo,
    status: DdcStatus,
    last_io: Option<Instant>,
    consecutive_write_failures: u8,
    desired_percent: Option<u8>,
}

type CalibratedBatch = (CalibrationKind, Vec<(String, String, u8)>);

/// Handle to the isolated `DdcWorker` thread.
pub struct DdcWorkerHandle {
    tx: Sender<DdcCommand>,
    stop_flag: Arc<AtomicBool>,
    pending_retries: Arc<AtomicBool>,
    statuses: Arc<Mutex<HashMap<String, DisplayDdcSnapshot>>>,
    calibrated_readings: Arc<Mutex<Option<CalibratedBatch>>>,
    join: Option<JoinHandle<()>>,
}

impl DdcWorkerHandle {
    pub fn spawn<B, F>(
        backend_factory: F,
        opts: WorkerOptions,
        on_status_change: Box<dyn Fn() + Send>,
        on_calibrated: Box<dyn Fn() + Send>,
    ) -> Result<Self, std::io::Error>
    where
        B: BrightnessBackend,
        F: FnOnce() -> B + Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let pending_retries = Arc::new(AtomicBool::new(false));
        let statuses = Arc::new(Mutex::new(HashMap::new()));
        let calibrated_readings = Arc::new(Mutex::new(None));
        let stop_bg = Arc::clone(&stop_flag);
        let pending_bg = Arc::clone(&pending_retries);
        let statuses_bg = Arc::clone(&statuses);
        let cal_bg = Arc::clone(&calibrated_readings);

        let join = thread::Builder::new()
            .name("ddc-worker".to_string())
            .spawn(move || {
                let backend = backend_factory();
                run_worker_loop(
                    backend,
                    rx,
                    stop_bg,
                    pending_bg,
                    statuses_bg,
                    cal_bg,
                    opts,
                    on_status_change,
                    on_calibrated,
                );
            })?;

        Ok(Self {
            tx,
            stop_flag,
            pending_retries,
            statuses,
            calibrated_readings,
            join: Some(join),
        })
    }

    pub fn send(&self, cmd: DdcCommand) {
        let _ = self.tx.send(cmd);
    }

    pub fn has_pending_retries(&self) -> bool {
        self.pending_retries.load(Ordering::Relaxed)
    }

    pub fn snapshot_statuses(&self) -> Vec<(String, DisplayDdcSnapshot)> {
        let Ok(guard) = self.statuses.lock() else {
            return Vec::new();
        };
        let mut items: Vec<(String, DisplayDdcSnapshot)> =
            guard.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        items.sort_by(|a, b| a.1.friendly_name.cmp(&b.1.friendly_name));
        items
    }

    pub fn take_calibrated_readings(&self) -> Option<CalibratedBatch> {
        let Ok(mut guard) = self.calibrated_readings.lock() else {
            return None;
        };
        guard.take()
    }

    pub fn shutdown(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        let _ = self.tx.send(DdcCommand::Shutdown);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for DdcWorkerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Sleeps up to `duration` in short slices so shutdown signals interrupt probe/retry waits promptly.
/// Returns `true` if interrupted by `stop_flag`.
fn interruptible_sleep(duration: Duration, stop_flag: &AtomicBool) -> bool {
    if duration.is_zero() {
        return stop_flag.load(Ordering::Relaxed);
    }
    let deadline = Instant::now() + duration;
    let slice = Duration::from_millis(50);
    loop {
        if stop_flag.load(Ordering::Relaxed) {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        thread::sleep((deadline - now).min(slice));
    }
}

fn collect_pending_retries(displays: &HashMap<String, DisplayRuntime>) -> HashMap<String, u8> {
    let mut map = HashMap::new();
    for (id, rt) in displays {
        if let (DdcStatus::Supported { last_percent, .. }, Some(desired)) =
            (rt.status, rt.desired_percent)
            && desired != last_percent
        {
            map.insert(id.clone(), desired);
        }
    }
    map
}

fn update_pending_flag(displays: &HashMap<String, DisplayRuntime>, pending_flag: &AtomicBool) {
    let has_any = displays
        .values()
        .any(|rt| matches!(rt.status, DdcStatus::Supported { .. }) && rt.desired_percent.is_some());
    pending_flag.store(has_any, Ordering::Release);
}

#[allow(clippy::too_many_arguments)]
fn run_worker_loop<B: BrightnessBackend>(
    mut backend: B,
    rx: Receiver<DdcCommand>,
    stop_flag: Arc<AtomicBool>,
    pending_flag: Arc<AtomicBool>,
    shared_statuses: Arc<Mutex<HashMap<String, DisplayDdcSnapshot>>>,
    shared_calibrated: Arc<Mutex<Option<CalibratedBatch>>>,
    opts: WorkerOptions,
    on_status_change: Box<dyn Fn() + Send>,
    on_calibrated: Box<dyn Fn() + Send>,
) {
    let mut displays: HashMap<String, DisplayRuntime> = HashMap::new();
    let spacing = opts.min_command_spacing.max(Duration::from_millis(50));

    while let Ok(first) = rx.recv() {
        if stop_flag.load(Ordering::Relaxed) {
            break;
        }
        // Coalesce queued messages so stale brightness targets are superseded immediately.
        let mut pending_reconfig: Option<(Vec<DisplayInfo>, HashMap<String, u8>)> = None;
        let mut pending_targets: HashMap<String, u8> = HashMap::new();
        let mut retry_pending = false;
        let mut read_calibration: Option<CalibrationKind> = None;
        let mut should_shutdown = false;

        let mut ingest = |cmd: DdcCommand| match cmd {
            DdcCommand::Shutdown => should_shutdown = true,
            DdcCommand::ReadCurrentBrightness(kind) => read_calibration = Some(kind),
            DdcCommand::RetryPending => retry_pending = true,
            DdcCommand::Reconfigure {
                displays: new_list,
                targets_pct,
            } => {
                pending_reconfig = Some((new_list, targets_pct));
                pending_targets.clear();
            }
            DdcCommand::SetTargets(map) => {
                if let Some((_, ref mut reconfig_targets)) = pending_reconfig {
                    reconfig_targets.extend(map);
                } else {
                    pending_targets.extend(map);
                }
            }
        };

        ingest(first);
        while let Ok(next) = rx.try_recv() {
            ingest(next);
        }

        if should_shutdown || stop_flag.load(Ordering::Relaxed) {
            break;
        }

        if let Some((new_list, targets_pct)) = pending_reconfig {
            handle_reconfigure(
                &mut backend,
                &mut displays,
                new_list,
                &targets_pct,
                opts,
                spacing,
                &stop_flag,
            );
            if stop_flag.load(Ordering::Relaxed) {
                break;
            }
            update_pending_flag(&displays, &pending_flag);
            sync_shared_statuses(&displays, &shared_statuses);
            on_status_change();
            continue;
        }

        if let Some(kind) = read_calibration {
            let readings = read_all_current(&mut backend, &mut displays, spacing, &stop_flag);
            if stop_flag.load(Ordering::Relaxed) {
                break;
            }
            if let Ok(mut guard) = shared_calibrated.lock() {
                *guard = Some((kind, readings));
            }
            update_pending_flag(&displays, &pending_flag);
            sync_shared_statuses(&displays, &shared_statuses);
            on_calibrated();
            continue;
        }

        if retry_pending {
            for (id, desired) in collect_pending_retries(&displays) {
                pending_targets.entry(id).or_insert(desired);
            }
        }

        if !pending_targets.is_empty() {
            let changed = apply_targets(
                &mut backend,
                &mut displays,
                &pending_targets,
                opts,
                spacing,
                &stop_flag,
            );
            if stop_flag.load(Ordering::Relaxed) {
                break;
            }
            update_pending_flag(&displays, &pending_flag);
            if changed {
                sync_shared_statuses(&displays, &shared_statuses);
                on_status_change();
            }
        } else {
            update_pending_flag(&displays, &pending_flag);
        }
    }

    let ids: Vec<String> = displays.keys().cloned().collect();
    for id in ids {
        backend.drop_display(&id);
    }
}

fn read_all_current<B: BrightnessBackend>(
    backend: &mut B,
    displays: &mut HashMap<String, DisplayRuntime>,
    spacing: Duration,
    stop_flag: &AtomicBool,
) -> Vec<(String, String, u8)> {
    let mut out = Vec::new();
    for (id, rt) in displays.iter_mut() {
        if stop_flag.load(Ordering::Relaxed) {
            break;
        }
        if !matches!(rt.status, DdcStatus::Supported { .. }) {
            continue;
        }
        if enforce_spacing(rt.last_io, spacing, stop_flag) {
            break;
        }
        match backend.probe_vcp_luminance(&rt.info) {
            Ok((current_vcp, max_vcp)) if max_vcp > 0 => {
                rt.last_io = Some(Instant::now());
                let pct = ((f64::from(current_vcp) / f64::from(max_vcp)) * 100.0)
                    .round()
                    .clamp(0.0, 100.0) as u8;
                rt.status = DdcStatus::Supported {
                    current_vcp,
                    max_vcp,
                    last_percent: pct,
                };
                out.push((id.clone(), rt.info.friendly_name.clone(), pct));
            }
            Ok(_) => {}
            Err(err) => {
                log::warn!(
                    "Failed reading current brightness for {}: {}",
                    rt.info.friendly_name,
                    err
                );
            }
        }
    }
    out
}

/// Attempts `set_vcp_luminance`, dropping the cached handle and retrying up to `write_retries`
/// times on transient I2C/OSD errors (e.g. `err 0x1f` / `ERROR_GEN_FAILURE`).
fn write_luminance_with_retry<B: BrightnessBackend>(
    backend: &mut B,
    info: &DisplayInfo,
    scaled: u32,
    write_retries: u8,
    write_retry_delay: Duration,
    stop_flag: &AtomicBool,
) -> Result<(), DdcError> {
    let attempts = usize::from(write_retries) + 1;
    let mut last_err = DdcError::VcpWriteFailed(0);
    for attempt in 0..attempts {
        if stop_flag.load(Ordering::Relaxed) {
            return Err(last_err);
        }
        if attempt > 0 && interruptible_sleep(write_retry_delay, stop_flag) {
            return Err(last_err);
        }
        match backend.set_vcp_luminance(info, scaled) {
            Ok(()) => return Ok(()),
            Err(DdcError::HdrLocked) => return Err(DdcError::HdrLocked),
            Err(DdcError::Disconnected) => return Err(DdcError::Disconnected),
            Err(err) => {
                // Drop handle so the next attempt opens a fresh PHYSICAL_MONITOR handle.
                backend.drop_display(&info.stable_id);
                last_err = err;
                if attempt + 1 < attempts {
                    log::debug!(
                        "Transient DDC write error for {} (attempt {}/{}): {}; retrying",
                        info.friendly_name,
                        attempt + 1,
                        attempts,
                        last_err
                    );
                }
            }
        }
    }
    Err(last_err)
}

fn handle_reconfigure<B: BrightnessBackend>(
    backend: &mut B,
    displays: &mut HashMap<String, DisplayRuntime>,
    new_list: Vec<DisplayInfo>,
    targets_pct: &HashMap<String, u8>,
    opts: WorkerOptions,
    spacing: Duration,
    stop_flag: &AtomicBool,
) {
    let active_ids: HashSet<String> = new_list.iter().map(|d| d.stable_id.clone()).collect();
    let stale_ids: Vec<String> = displays
        .keys()
        .filter(|id| !active_ids.contains(*id))
        .cloned()
        .collect();
    for id in stale_ids {
        backend.drop_display(&id);
        displays.remove(&id);
    }

    for info in new_list {
        if stop_flag.load(Ordering::Relaxed) {
            break;
        }
        let id = info.stable_id.clone();
        let entry = displays
            .entry(id.clone())
            .or_insert_with(|| DisplayRuntime {
                info: info.clone(),
                status: DdcStatus::Probing,
                last_io: None,
                consecutive_write_failures: 0,
                desired_percent: None,
            });
        entry.info = info.clone();
        entry.consecutive_write_failures = 0;
        entry.desired_percent = None;

        // Always re-drop and re-probe on Reconfigure (e.g., wake from sleep or input switch).
        backend.drop_display(&id);
        if info.is_hdr {
            entry.status = DdcStatus::HdrLocked;
            continue;
        }

        let mut probed: Option<(u32, u32)> = None;
        let attempts = usize::from(opts.probe_retries) + 1;
        for attempt in 0..attempts {
            if stop_flag.load(Ordering::Relaxed) {
                return;
            }
            if attempt > 0 && interruptible_sleep(opts.retry_delay, stop_flag) {
                return;
            }
            match backend.probe_vcp_luminance(&info) {
                Ok(vals) => {
                    probed = Some(vals);
                    break;
                }
                Err(DdcError::Disconnected) => {
                    log::warn!(
                        "Display {} disconnected during DDC probe",
                        info.friendly_name
                    );
                    break;
                }
                Err(err) => {
                    log::debug!(
                        "DDC probe attempt {}/{} failed for {}: {}",
                        attempt + 1,
                        attempts,
                        info.friendly_name,
                        err
                    );
                }
            }
        }

        match probed {
            Some((current_vcp, max_vcp)) => {
                let mut last_percent = ((f64::from(current_vcp) / f64::from(max_vcp)) * 100.0)
                    .round()
                    .clamp(0.0, 100.0) as u8;
                entry.last_io = Some(Instant::now());

                if let Some(&target_pct) = targets_pct.get(&id) {
                    entry.desired_percent = Some(target_pct);
                    if enforce_spacing(entry.last_io, spacing, stop_flag) {
                        return;
                    }
                    let scaled = scale_percent_to_vcp(target_pct, max_vcp);
                    match write_luminance_with_retry(
                        backend,
                        &info,
                        scaled,
                        opts.write_retries,
                        opts.write_retry_delay,
                        stop_flag,
                    ) {
                        Ok(()) => {
                            last_percent = target_pct;
                            entry.last_io = Some(Instant::now());
                            entry.consecutive_write_failures = 0;
                            entry.desired_percent = None;
                            entry.status = DdcStatus::Supported {
                                current_vcp: scaled,
                                max_vcp,
                                last_percent,
                            };
                        }
                        Err(DdcError::HdrLocked) => {
                            entry.desired_percent = None;
                            entry.status = DdcStatus::HdrLocked;
                        }
                        Err(DdcError::Disconnected) => {
                            entry.desired_percent = None;
                            backend.drop_display(&id);
                            entry.status = DdcStatus::Unsupported;
                        }
                        Err(err) => {
                            // Probe succeeded, so keep Supported and retry on next schedule tick.
                            entry.consecutive_write_failures = 1;
                            entry.status = DdcStatus::Supported {
                                current_vcp,
                                max_vcp,
                                last_percent,
                            };
                            log::warn!(
                                "Initial DDC sync failed transiently for {} ({}); keeping DDC active for next update",
                                info.friendly_name,
                                err
                            );
                        }
                    }
                } else {
                    entry.status = DdcStatus::Supported {
                        current_vcp,
                        max_vcp,
                        last_percent,
                    };
                }
            }
            None => {
                backend.drop_display(&id);
                entry.status = DdcStatus::Unsupported;
                log::info!(
                    "DDC/CI unsupported or unavailable on {}; skipping until next topology event",
                    info.friendly_name
                );
            }
        }
    }
}

fn apply_targets<B: BrightnessBackend>(
    backend: &mut B,
    displays: &mut HashMap<String, DisplayRuntime>,
    targets_pct: &HashMap<String, u8>,
    opts: WorkerOptions,
    spacing: Duration,
    stop_flag: &AtomicBool,
) -> bool {
    let mut any_status_changed = false;

    for (id, &pct) in targets_pct {
        if stop_flag.load(Ordering::Relaxed) {
            break;
        }
        let Some(rt) = displays.get_mut(id) else {
            continue;
        };
        let DdcStatus::Supported { max_vcp, .. } = rt.status else {
            rt.desired_percent = None;
            // Permanently skip Unsupported / HdrLocked until next Reconfigure.
            continue;
        };

        rt.desired_percent = Some(pct);
        if enforce_spacing(rt.last_io, spacing, stop_flag) {
            break;
        }
        let scaled = scale_percent_to_vcp(pct, max_vcp);
        match write_luminance_with_retry(
            backend,
            &rt.info,
            scaled,
            opts.write_retries,
            opts.write_retry_delay,
            stop_flag,
        ) {
            Ok(()) => {
                rt.last_io = Some(Instant::now());
                rt.consecutive_write_failures = 0;
                rt.desired_percent = None;
                rt.status = DdcStatus::Supported {
                    current_vcp: scaled,
                    max_vcp,
                    last_percent: pct,
                };
                any_status_changed = true;
            }
            Err(DdcError::HdrLocked) => {
                rt.desired_percent = None;
                rt.status = DdcStatus::HdrLocked;
                any_status_changed = true;
            }
            Err(DdcError::Disconnected) => {
                log::warn!(
                    "Monitor {} disconnected during DDC write; dropping handle",
                    rt.info.friendly_name
                );
                rt.desired_percent = None;
                backend.drop_display(id);
                rt.status = DdcStatus::Unsupported;
                any_status_changed = true;
            }
            Err(err) => {
                rt.last_io = Some(Instant::now());
                rt.consecutive_write_failures = rt.consecutive_write_failures.saturating_add(1);
                if rt.consecutive_write_failures >= MAX_CONSECUTIVE_WRITE_FAILURES {
                    log::warn!(
                        "DDC write failed for {} after {} consecutive cycles ({}); skipping until next topology event",
                        rt.info.friendly_name,
                        rt.consecutive_write_failures,
                        err
                    );
                    rt.desired_percent = None;
                    backend.drop_display(id);
                    rt.status = DdcStatus::Unsupported;
                    any_status_changed = true;
                } else {
                    log::warn!(
                        "Transient DDC write glitch for {} ({}/{}, {}); will retry on next brightness update",
                        rt.info.friendly_name,
                        rt.consecutive_write_failures,
                        MAX_CONSECUTIVE_WRITE_FAILURES,
                        err
                    );
                }
            }
        }
    }

    any_status_changed
}

fn enforce_spacing(last_io: Option<Instant>, spacing: Duration, stop_flag: &AtomicBool) -> bool {
    if let Some(prev) = last_io {
        let elapsed = prev.elapsed();
        if elapsed < spacing {
            return interruptible_sleep(spacing - elapsed, stop_flag);
        }
    }
    stop_flag.load(Ordering::Relaxed)
}

fn sync_shared_statuses(
    displays: &HashMap<String, DisplayRuntime>,
    shared: &Arc<Mutex<HashMap<String, DisplayDdcSnapshot>>>,
) {
    if let Ok(mut guard) = shared.lock() {
        guard.clear();
        for (id, rt) in displays {
            guard.insert(
                id.clone(),
                DisplayDdcSnapshot {
                    friendly_name: rt.info.friendly_name.clone(),
                    status: rt.status,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct MockState {
        max_vcp: HashMap<String, u32>,
        fail_probe_remaining: HashMap<String, u8>,
        fail_write_remaining: HashMap<String, u8>,
        disconnect_on_write: HashSet<String>,
        written: Vec<(String, u32)>,
        dropped: Vec<String>,
    }

    struct MockBrightnessBackend {
        state: Arc<Mutex<MockState>>,
    }

    impl BrightnessBackend for MockBrightnessBackend {
        fn probe_vcp_luminance(&mut self, display: &DisplayInfo) -> Result<(u32, u32), DdcError> {
            let mut st = self.state.lock().unwrap();
            if let Some(rem) = st.fail_probe_remaining.get_mut(&display.stable_id)
                && *rem > 0
            {
                *rem -= 1;
                return Err(DdcError::VcpReadFailed(121));
            }
            match st.max_vcp.get(&display.stable_id).copied() {
                Some(max) => Ok((max / 2, max)),
                None => Err(DdcError::VcpReadFailed(1)),
            }
        }

        fn set_vcp_luminance(
            &mut self,
            display: &DisplayInfo,
            scaled_value: u32,
        ) -> Result<(), DdcError> {
            let mut st = self.state.lock().unwrap();
            if st.disconnect_on_write.contains(&display.stable_id) {
                return Err(DdcError::Disconnected);
            }
            if let Some(rem) = st.fail_write_remaining.get_mut(&display.stable_id)
                && *rem > 0
            {
                *rem -= 1;
                return Err(DdcError::VcpWriteFailed(0x1f));
            }
            st.written.push((display.stable_id.clone(), scaled_value));
            Ok(())
        }

        fn drop_display(&mut self, stable_id: &str) {
            let mut st = self.state.lock().unwrap();
            st.dropped.push(stable_id.to_string());
        }
    }

    fn disp(id: &str, name: &str, is_hdr: bool) -> DisplayInfo {
        DisplayInfo {
            stable_id: id.to_string(),
            friendly_name: name.to_string(),
            gdi_device_name: format!("\\\\.\\{id}"),
            hmonitor_raw: 1,
            monitor_rect: (0, 0, 1920, 1080),
            work_rect: (0, 0, 1920, 1040),
            is_hdr,
        }
    }

    fn fast_opts() -> WorkerOptions {
        WorkerOptions {
            probe_retries: 2,
            retry_delay: Duration::from_millis(1),
            write_retries: 2,
            write_retry_delay: Duration::from_millis(1),
            min_command_spacing: Duration::from_millis(50),
        }
    }

    #[test]
    fn vcp_scaling_handles_64_100_and_255_ranges() {
        assert_eq!(scale_percent_to_vcp(50, 100), 50);
        assert_eq!(scale_percent_to_vcp(50, 64), 32);
        assert_eq!(scale_percent_to_vcp(100, 255), 255);
        assert_eq!(scale_percent_to_vcp(0, 255), 0);
        assert_eq!(scale_percent_to_vcp(50, 0), 0);
    }

    #[test]
    fn worker_skips_unsupported_retries_transient_timeout_and_survives_disconnect() {
        let state = Arc::new(Mutex::new(MockState::default()));
        {
            let mut st = state.lock().unwrap();
            st.max_vcp.insert("mon-retry".to_string(), 255);
            // Fails first 2 probes, succeeds on 3rd attempt
            st.fail_probe_remaining.insert("mon-retry".to_string(), 2);
            st.max_vcp.insert("mon-drop".to_string(), 100);
            st.disconnect_on_write.insert("mon-drop".to_string());
            // "mon-edp" absent from max_vcp -> permanently Unsupported
        }

        let notify_count = Arc::new(AtomicUsize::new(0));
        let nc = Arc::clone(&notify_count);
        let state_for_worker = Arc::clone(&state);
        let mut worker = DdcWorkerHandle::spawn(
            move || MockBrightnessBackend {
                state: state_for_worker,
            },
            fast_opts(),
            Box::new(move || {
                nc.fetch_add(1, Ordering::SeqCst);
            }),
            Box::new(|| {}),
        )
        .unwrap();

        let mut initial_targets = HashMap::new();
        initial_targets.insert("mon-retry".to_string(), 50);
        initial_targets.insert("mon-edp".to_string(), 50);
        initial_targets.insert("mon-hdr".to_string(), 50);

        worker.send(DdcCommand::Reconfigure {
            displays: vec![
                disp("mon-retry", "Dell", false),
                disp("mon-edp", "Laptop eDP", false),
                disp("mon-hdr", "OLED HDR", true),
                disp("mon-drop", "HDMI", false),
            ],
            targets_pct: initial_targets,
        });

        thread::sleep(Duration::from_millis(200));

        // Now send targets to all; mon-drop disconnects cleanly without stopping mon-retry
        let mut targets = HashMap::new();
        targets.insert("mon-retry".to_string(), 80);
        targets.insert("mon-edp".to_string(), 80);
        targets.insert("mon-drop".to_string(), 80);
        worker.send(DdcCommand::SetTargets(targets));

        thread::sleep(Duration::from_millis(160));

        // Send another target to mon-edp -> must not trigger any writes
        let mut edp_only = HashMap::new();
        edp_only.insert("mon-edp".to_string(), 30);
        worker.send(DdcCommand::SetTargets(edp_only));

        thread::sleep(Duration::from_millis(50));
        worker.shutdown();

        let st = state.lock().unwrap();
        // mon-retry: 50% of 255 = 128, then 80% of 255 = 204
        assert_eq!(
            st.written,
            vec![
                ("mon-retry".to_string(), 128),
                ("mon-retry".to_string(), 204),
            ]
        );
        assert!(st.dropped.contains(&"mon-drop".to_string()));

        let snap: HashMap<String, DisplayDdcSnapshot> =
            worker.snapshot_statuses().into_iter().collect();
        assert_eq!(snap["mon-edp"].status, DdcStatus::Unsupported);
        assert_eq!(snap["mon-hdr"].status, DdcStatus::HdrLocked);
        assert_eq!(snap["mon-drop"].status, DdcStatus::Unsupported);
        assert!(matches!(
            snap["mon-retry"].status,
            DdcStatus::Supported {
                last_percent: 80,
                max_vcp: 255,
                ..
            }
        ));
        assert!(notify_count.load(Ordering::SeqCst) >= 2);
    }

    #[test]
    fn worker_coalesces_burst_commands_and_syncs_hotplugged_monitor() {
        let state = Arc::new(Mutex::new(MockState::default()));
        {
            let mut st = state.lock().unwrap();
            st.max_vcp.insert("mon-1".to_string(), 100);
            st.max_vcp.insert("mon-new".to_string(), 64);
        }

        let state_for_worker = Arc::clone(&state);
        let mut worker = DdcWorkerHandle::spawn(
            move || MockBrightnessBackend {
                state: state_for_worker,
            },
            fast_opts(),
            Box::new(|| {}),
            Box::new(|| {}),
        )
        .unwrap();

        worker.send(DdcCommand::Reconfigure {
            displays: vec![disp("mon-1", "Main", false)],
            targets_pct: HashMap::new(),
        });
        thread::sleep(Duration::from_millis(40));

        // Burst of 15 queued updates: worker must coalesce to final value (92)
        for pct in 10..=24 {
            let mut m = HashMap::new();
            m.insert("mon-1".to_string(), pct);
            worker.send(DdcCommand::SetTargets(m));
        }
        let mut final_m = HashMap::new();
        final_m.insert("mon-1".to_string(), 92);
        worker.send(DdcCommand::SetTargets(final_m));

        thread::sleep(Duration::from_millis(120));

        // Hot-plug arrival of mon-new immediately syncs to target 50% -> 32/64
        let mut hotplug_targets = HashMap::new();
        hotplug_targets.insert("mon-1".to_string(), 92);
        hotplug_targets.insert("mon-new".to_string(), 50);
        worker.send(DdcCommand::Reconfigure {
            displays: vec![disp("mon-1", "Main", false), disp("mon-new", "New", false)],
            targets_pct: hotplug_targets,
        });

        thread::sleep(Duration::from_millis(200));
        worker.shutdown();

        let st = state.lock().unwrap();
        assert!(
            st.written.len() <= 4,
            "burst was not coalesced: {:?}",
            st.written
        );
        assert!(st.written.contains(&("mon-1".to_string(), 92)));
        assert!(st.written.contains(&("mon-new".to_string(), 32)));
    }

    #[test]
    fn transient_write_glitch_recovers_and_only_drops_after_consecutive_failures() {
        let state = Arc::new(Mutex::new(MockState::default()));
        {
            let mut st = state.lock().unwrap();
            st.max_vcp.insert("mon-glitch".to_string(), 100);
            st.max_vcp.insert("mon-dead".to_string(), 100);
        }

        let state_for_worker = Arc::clone(&state);
        let mut worker = DdcWorkerHandle::spawn(
            move || MockBrightnessBackend {
                state: state_for_worker,
            },
            fast_opts(),
            Box::new(|| {}),
            Box::new(|| {}),
        )
        .unwrap();

        worker.send(DdcCommand::Reconfigure {
            displays: vec![
                disp("mon-glitch", "LG HDR 4K", false),
                disp("mon-dead", "Dead DDC", false),
            ],
            targets_pct: HashMap::new(),
        });
        thread::sleep(Duration::from_millis(80));

        // Inject 2 transient 0x1f errors on mon-glitch (within write_retries=2 -> recovers on 3rd attempt)
        // and permanent 0x1f errors on mon-dead (fails all 3 cycles -> downgraded after 3rd cycle).
        {
            let mut st = state.lock().unwrap();
            st.fail_write_remaining.insert("mon-glitch".to_string(), 2);
            st.fail_write_remaining.insert("mon-dead".to_string(), 50);
        }

        // Cycle 1: mon-glitch recovers to 15%, mon-dead fails cycle 1/3 (stays Supported)
        let mut m1 = HashMap::new();
        m1.insert("mon-glitch".to_string(), 15);
        m1.insert("mon-dead".to_string(), 15);
        worker.send(DdcCommand::SetTargets(m1));
        thread::sleep(Duration::from_millis(120));

        let snap1: HashMap<String, DisplayDdcSnapshot> =
            worker.snapshot_statuses().into_iter().collect();
        assert!(matches!(
            snap1["mon-glitch"].status,
            DdcStatus::Supported {
                last_percent: 15,
                ..
            }
        ));
        assert!(matches!(
            snap1["mon-dead"].status,
            DdcStatus::Supported { .. }
        ));

        // Cycle 2: mon-dead fails cycle 2/3 (still Supported)
        let mut m2 = HashMap::new();
        m2.insert("mon-dead".to_string(), 20);
        worker.send(DdcCommand::SetTargets(m2));
        thread::sleep(Duration::from_millis(120));
        let snap2: HashMap<String, DisplayDdcSnapshot> =
            worker.snapshot_statuses().into_iter().collect();
        assert!(matches!(
            snap2["mon-dead"].status,
            DdcStatus::Supported { .. }
        ));

        // Cycle 3: mon-dead fails cycle 3/3 -> now downgraded to Unsupported
        let mut m3 = HashMap::new();
        m3.insert("mon-dead".to_string(), 25);
        worker.send(DdcCommand::SetTargets(m3));
        thread::sleep(Duration::from_millis(120));
        worker.shutdown();

        let snap3: HashMap<String, DisplayDdcSnapshot> =
            worker.snapshot_statuses().into_iter().collect();
        assert_eq!(snap3["mon-dead"].status, DdcStatus::Unsupported);
        let st = state.lock().unwrap();
        assert!(st.written.contains(&("mon-glitch".to_string(), 15)));
    }

    #[test]
    fn retry_pending_recovers_failed_target_without_new_value() {
        let state = Arc::new(Mutex::new(MockState::default()));
        {
            let mut st = state.lock().unwrap();
            st.max_vcp.insert("mon-retry-later".to_string(), 100);
        }

        let state_for_worker = Arc::clone(&state);
        let mut worker = DdcWorkerHandle::spawn(
            move || MockBrightnessBackend {
                state: state_for_worker,
            },
            fast_opts(),
            Box::new(|| {}),
            Box::new(|| {}),
        )
        .unwrap();

        worker.send(DdcCommand::Reconfigure {
            displays: vec![disp("mon-retry-later", "LG HDR 4K", false)],
            targets_pct: HashMap::new(),
        });
        thread::sleep(Duration::from_millis(80));

        // Fail all 3 attempts in Cycle 1 (write_retries = 2 -> 3 attempts).
        {
            let mut st = state.lock().unwrap();
            st.fail_write_remaining
                .insert("mon-retry-later".to_string(), 3);
        }

        let mut target = HashMap::new();
        target.insert("mon-retry-later".to_string(), 15);
        worker.send(DdcCommand::SetTargets(target));
        thread::sleep(Duration::from_millis(120));

        assert!(worker.has_pending_retries());

        // Now send RetryPending without resending 15%: worker must finish writing 15% and clear flag.
        worker.send(DdcCommand::RetryPending);
        thread::sleep(Duration::from_millis(120));

        assert!(!worker.has_pending_retries());
        let snap: HashMap<String, DisplayDdcSnapshot> =
            worker.snapshot_statuses().into_iter().collect();
        assert!(matches!(
            snap["mon-retry-later"].status,
            DdcStatus::Supported {
                last_percent: 15,
                ..
            }
        ));

        worker.shutdown();
        let st = state.lock().unwrap();
        assert!(st.written.contains(&("mon-retry-later".to_string(), 15)));
    }
}
