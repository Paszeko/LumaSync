//! Display enumeration, stable `DISPLAYCONFIG` monitor identity, and per-monitor HDR detection.

use std::collections::HashMap;

use windows_sys::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
    DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo,
    GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, LPARAM, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
};
use windows_sys::core::BOOL;

use super::from_wide_null;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayInfo {
    /// Stable monitor device path (`DISPLAYCONFIG_TARGET_DEVICE_NAME.monitorDevicePath`),
    /// falling back to `gdi_device_name` if DisplayConfig query is unavailable.
    pub stable_id: String,
    /// Human-friendly monitor name (e.g., `DELL U2723QE`).
    pub friendly_name: String,
    /// GDI device name (`\\.\DISPLAY1`) used by `CreateDCW` for `SetDeviceGammaRamp`.
    pub gdi_device_name: String,
    /// Transient `HMONITOR` handle stored as `isize` for thread-safe passing to `DdcWorker`.
    pub hmonitor_raw: isize,
    /// Virtual desktop monitor rectangle `(left, top, right, bottom)`.
    pub monitor_rect: (i32, i32, i32, i32),
    /// Virtual desktop work-area rectangle `(left, top, right, bottom)`.
    pub work_rect: (i32, i32, i32, i32),
    /// True if Windows HDR (Advanced Color) is currently active on this display.
    pub is_hdr: bool,
}

#[derive(Debug, Clone)]
struct PathMetadata {
    stable_id: String,
    friendly_name: String,
    is_hdr: bool,
}

type RawMonitorEntry = (isize, String, (i32, i32, i32, i32), (i32, i32, i32, i32));

/// Enumerates all active monitors, enriching them with stable `DISPLAYCONFIG` IDs and HDR status.
pub fn enumerate_displays() -> Vec<DisplayInfo> {
    let mut raw_monitors: Vec<RawMonitorEntry> = Vec::new();
    let ptr = (&mut raw_monitors as *mut Vec<RawMonitorEntry>) as LPARAM;

    // SAFETY: `enum_monitor_proc` treats `lparam` strictly as `&mut Vec<RawMonitorEntry>`
    // for the synchronous duration of `EnumDisplayMonitors`.
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(enum_monitor_proc),
            ptr,
        );
    }

    let path_map = query_display_config_map();

    raw_monitors
        .into_iter()
        .map(|(hmonitor_raw, gdi_device_name, monitor_rect, work_rect)| {
            if let Some(meta) = path_map.get(&gdi_device_name) {
                DisplayInfo {
                    stable_id: meta.stable_id.clone(),
                    friendly_name: if meta.friendly_name.is_empty() {
                        gdi_device_name.clone()
                    } else {
                        meta.friendly_name.clone()
                    },
                    gdi_device_name,
                    hmonitor_raw,
                    monitor_rect,
                    work_rect,
                    is_hdr: meta.is_hdr,
                }
            } else {
                DisplayInfo {
                    stable_id: gdi_device_name.clone(),
                    friendly_name: gdi_device_name.clone(),
                    gdi_device_name,
                    hmonitor_raw,
                    monitor_rect,
                    work_rect,
                    is_hdr: false,
                }
            }
        })
        .collect()
}

unsafe extern "system" fn enum_monitor_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    if lparam == 0 {
        return 1;
    }
    let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;

    // SAFETY: `info` has valid `cbSize`; `hmonitor` was provided by `EnumDisplayMonitors`.
    let ok = unsafe { GetMonitorInfoW(hmonitor, (&mut info as *mut MONITORINFOEXW).cast()) };
    if ok != 0 {
        let gdi_name = from_wide_null(&info.szDevice);
        let mon = info.monitorInfo.rcMonitor;
        let work = info.monitorInfo.rcWork;
        // SAFETY: `lparam` points to `raw_monitors` in `enumerate_displays`.
        let list = unsafe { &mut *(lparam as *mut Vec<RawMonitorEntry>) };
        list.push((
            hmonitor as isize,
            gdi_name,
            (mon.left, mon.top, mon.right, mon.bottom),
            (work.left, work.top, work.right, work.bottom),
        ));
    }
    1
}

fn query_display_config_map() -> HashMap<String, PathMetadata> {
    let mut map = HashMap::new();
    let mut num_paths: u32 = 0;
    let mut num_modes: u32 = 0;

    // Retry up to 3 times in case topology changes between GetDisplayConfigBufferSizes & QueryDisplayConfig.
    let mut paths: Vec<DISPLAYCONFIG_PATH_INFO> = Vec::new();
    for _ in 0..3 {
        // SAFETY: Valid mutable pointers for buffer sizes.
        let err = unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut num_paths, &mut num_modes)
        };
        if err != ERROR_SUCCESS || num_paths == 0 {
            return map;
        }
        paths = vec![unsafe { std::mem::zeroed() }; num_paths as usize];
        let mut modes: Vec<DISPLAYCONFIG_MODE_INFO> =
            vec![unsafe { std::mem::zeroed() }; num_modes as usize];

        // SAFETY: Buffers are sized to `num_paths` and `num_modes`.
        let q_err = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut num_paths,
                paths.as_mut_ptr(),
                &mut num_modes,
                modes.as_mut_ptr(),
                std::ptr::null_mut(),
            )
        };
        if q_err == ERROR_SUCCESS {
            paths.truncate(num_paths as usize);
            break;
        }
        if q_err != ERROR_INSUFFICIENT_BUFFER {
            return map;
        }
        paths.clear();
    }

    for path in &paths {
        let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            ..Default::default()
        };
        // SAFETY: `header.size` and `header.type` match `DISPLAYCONFIG_SOURCE_DEVICE_NAME`.
        if unsafe { DisplayConfigGetDeviceInfo(&mut src_name.header) } != ERROR_SUCCESS as i32 {
            continue;
        }
        let gdi_name = from_wide_null(&src_name.viewGdiDeviceName);
        if gdi_name.is_empty() {
            continue;
        }

        let mut tgt_name = DISPLAYCONFIG_TARGET_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                size: std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            },
            ..Default::default()
        };
        let (stable_id, friendly_name) =
            // SAFETY: `header.size` and `header.type` match `DISPLAYCONFIG_TARGET_DEVICE_NAME`.
            if unsafe { DisplayConfigGetDeviceInfo(&mut tgt_name.header) } == ERROR_SUCCESS as i32 {
                let path_id = from_wide_null(&tgt_name.monitorDevicePath);
                let friendly = from_wide_null(&tgt_name.monitorFriendlyDeviceName);
                let id = if path_id.is_empty() {
                    gdi_name.clone()
                } else {
                    path_id
                };
                (id, friendly)
            } else {
                (gdi_name.clone(), gdi_name.clone())
            };

        let mut adv = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
                size: std::mem::size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>() as u32,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            },
            ..Default::default()
        };
        let is_hdr =
            // SAFETY: `header.size` and `header.type` match `DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO`.
            if unsafe { DisplayConfigGetDeviceInfo(&mut adv.header) } == ERROR_SUCCESS as i32 {
                // Bit 1 (`0x2`) in `DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO_0` is `advancedColorEnabled`.
                // SAFETY: Reading the u32 representation of the bitfield union.
                (unsafe { adv.Anonymous.value } & 0x2) != 0
            } else {
                false
            };

        map.entry(gdi_name).or_insert(PathMetadata {
            stable_id,
            friendly_name,
            is_hdr,
        });
    }

    map
}
