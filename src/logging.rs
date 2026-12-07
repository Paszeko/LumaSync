//! Lightweight rotating file logger (`max 2 x 1 MiB`) writing to
//! `%LOCALAPPDATA%\LumaSync\lumasync.log`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use chrono::Local;
use log::{LevelFilter, Log, Metadata, Record};

/// Maximum size of a single log file before rotation (1 MiB).
pub const DEFAULT_MAX_LOG_BYTES: u64 = 1024 * 1024;

static LOGGER: OnceLock<RotatingLogger> = OnceLock::new();

/// A bounded, 2-file rotating writer (`<path>` and `<path>.1`).
pub struct RotatingWriter {
    path: PathBuf,
    backup_path: PathBuf,
    max_bytes: u64,
    current_size: u64,
    file: Option<File>,
}

impl RotatingWriter {
    /// Creates or opens the active log file, tracking its current byte size.
    pub fn new(path: PathBuf, max_bytes: u64) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let backup_path = backup_path_for(&path);
        let current_size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(Self {
            path,
            backup_path,
            max_bytes: max_bytes.max(64),
            current_size,
            file: Some(file),
        })
    }

    /// Writes a formatted line and rotates if the active file reaches `max_bytes`.
    pub fn write_line(&mut self, line: &str) -> io::Result<()> {
        let needed = line.len() as u64 + 1;
        if self.current_size > 0 && self.current_size.saturating_add(needed) > self.max_bytes {
            self.rotate()?;
        }

        if self.file.is_none() {
            self.file = Some(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.path)?,
            );
        }

        if let Some(file) = self.file.as_mut() {
            file.write_all(line.as_bytes())?;
            file.write_all(b"\n")?;
            file.flush()?;
            self.current_size = self.current_size.saturating_add(needed);
        }
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        // Close handle before renaming on Windows.
        self.file = None;
        if self.backup_path.exists() {
            let _ = fs::remove_file(&self.backup_path);
        }
        if self.path.exists() {
            fs::rename(&self.path, &self.backup_path)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.path)?;
        self.file = Some(file);
        self.current_size = 0;
        Ok(())
    }
}

fn backup_path_for(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".1");
    PathBuf::from(os)
}

struct RotatingLogger {
    writer: Mutex<Option<RotatingWriter>>,
}

impl Log for RotatingLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let ts = Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
        let line = format!(
            "[{}] {:<5} [{}] {}",
            ts,
            record.level(),
            record.target(),
            record.args()
        );

        if let Ok(mut guard) = self.writer.lock()
            && let Some(writer) = guard.as_mut()
        {
            let _ = writer.write_line(&line);
        }

        #[cfg(debug_assertions)]
        eprintln!("{line}");
    }

    fn flush(&self) {
        if let Ok(mut guard) = self.writer.lock()
            && let Some(writer) = guard.as_mut()
            && let Some(file) = writer.file.as_mut()
        {
            let _ = file.flush();
        }
    }
}

/// Returns the platform-appropriate rotating log path:
/// - Windows: `%LOCALAPPDATA%\LumaSync\lumasync.log`
/// - macOS: `~/Library/Logs/LumaSync/lumasync.log`
/// - Linux: `$XDG_STATE_HOME/lumasync/lumasync.log` (or `~/.local/state/lumasync/lumasync.log`)
pub fn default_log_path() -> PathBuf {
    #[cfg(windows)]
    {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        base.join("LumaSync").join("lumasync.log")
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        home.join("Library")
            .join("Logs")
            .join("LumaSync")
            .join("lumasync.log")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let base = std::env::var_os("XDG_STATE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(std::env::temp_dir)
                    .join(".local")
                    .join("state")
            });
        base.join("lumasync").join("lumasync.log")
    }
}

/// Initializes the global rotating file logger once. Safe to call multiple times.
pub fn init_logger(level: LevelFilter) {
    let log_path = default_log_path();
    let writer = RotatingWriter::new(log_path, DEFAULT_MAX_LOG_BYTES).ok();
    let logger = LOGGER.get_or_init(|| RotatingLogger {
        writer: Mutex::new(writer),
    });
    let _ = log::set_logger(logger);
    log::set_max_level(level);
}

/// Updates the active log level at runtime (e.g., on config reload).
pub fn set_log_level(level: LevelFilter) {
    log::set_max_level(level);
}

/// Parses a string log level safely, defaulting to `Info`.
pub fn parse_log_level(raw: &str) -> LevelFilter {
    match raw.trim().to_ascii_lowercase().as_str() {
        "error" => LevelFilter::Error,
        "warn" | "warning" => LevelFilter::Warn,
        "debug" => LevelFilter::Debug,
        "trace" => LevelFilter::Trace,
        _ => LevelFilter::Info,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_when_exceeding_max_bytes() {
        let dir = std::env::temp_dir().join(format!(
            "lumasync_log_test_{}_{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let log_path = dir.join("lumasync.log");
        let backup_path = dir.join("lumasync.log.1");

        let mut writer = RotatingWriter::new(log_path.clone(), 120).unwrap();
        for i in 0..8 {
            writer
                .write_line(&format!("entry-{i:02}-0123456789abcdef0123456789abcdef"))
                .unwrap();
        }
        drop(writer);

        assert!(log_path.exists());
        assert!(backup_path.exists());
        let active_len = fs::metadata(&log_path).unwrap().len();
        let backup_len = fs::metadata(&backup_path).unwrap().len();
        assert!(active_len <= 120);
        assert!(backup_len <= 120);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_log_levels_with_safe_fallback() {
        assert_eq!(parse_log_level("DEBUG"), LevelFilter::Debug);
        assert_eq!(parse_log_level("warn"), LevelFilter::Warn);
        assert_eq!(parse_log_level("error"), LevelFilter::Error);
        assert_eq!(parse_log_level("garbage"), LevelFilter::Info);
    }
}
