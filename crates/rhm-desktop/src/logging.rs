//! Persistent rotating file logger and panic hook for `rhm-desktop`.
//!
//! Writes `tracing` output, controller lifecycle events, and unhandled panics
//! (with forced backtraces) to `%APPDATA%\RemoteHarnessMCP\logs\rhm-desktop.log`
//! (and `panic.log` on panic), with strict size-based rotation so logs cannot
//! exhaust disk space.

use std::backtrace::Backtrace;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use tracing_subscriber::fmt::MakeWriter;

use crate::config::DesktopConfig;

/// Maximum size of a single active log file before rotation (5 MiB).
pub const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;
/// Number of rotated archive files kept (`rhm-desktop.log.1` .. `.5`).
pub const MAX_ROTATED_FILES: usize = 5;
/// Maximum size of `panic.log` before rotation (1 MiB).
const MAX_PANIC_LOG_BYTES: u64 = 1024 * 1024;

static ACTIVE_LOGGER: OnceLock<RotatingFileLogger> = OnceLock::new();

/// Directory for persistent desktop logs (`%APPDATA%\RemoteHarnessMCP\logs` on Windows).
pub fn logs_dir() -> PathBuf {
    DesktopConfig::app_data_dir().join("logs")
}

/// Active log file path (`%APPDATA%\RemoteHarnessMCP\logs\rhm-desktop.log`).
pub fn main_log_path() -> PathBuf {
    logs_dir().join("rhm-desktop.log")
}

/// Dedicated panic log file path (`%APPDATA%\RemoteHarnessMCP\logs\panic.log`).
pub fn panic_log_path() -> PathBuf {
    logs_dir().join("panic.log")
}

struct RotatingState {
    base_path: PathBuf,
    max_bytes: u64,
    max_backups: usize,
    current_size: u64,
    file: Option<File>,
}

impl RotatingState {
    fn new(base_path: PathBuf, max_bytes: u64, max_backups: usize) -> Self {
        let mut state = Self {
            base_path,
            max_bytes: max_bytes.max(1024),
            max_backups,
            current_size: 0,
            file: None,
        };
        state.open_active();
        state
    }

    fn open_active(&mut self) {
        if let Some(parent) = self.base_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        match OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.base_path)
        {
            Ok(file) => {
                self.current_size = file.metadata().map(|m| m.len()).unwrap_or(0);
                self.file = Some(file);
            }
            Err(_) => {
                self.file = None;
                self.current_size = 0;
            }
        }
    }

    fn rotate(&mut self) {
        // Close current handle before renaming (required on Windows).
        if let Some(mut f) = self.file.take() {
            let _ = f.flush();
        }
        rotate_files(&self.base_path, self.max_backups);
        self.open_active();
    }

    fn write_bytes(&mut self, buf: &[u8]) {
        if buf.is_empty() {
            return;
        }
        if self.file.is_none() {
            self.open_active();
        }
        if self.current_size.saturating_add(buf.len() as u64) > self.max_bytes {
            self.rotate();
        }
        if let Some(ref mut f) = self.file {
            if f.write_all(buf).is_ok() {
                self.current_size = self.current_size.saturating_add(buf.len() as u64);
                let _ = f.flush();
            }
        }
    }
}

fn rotated_path(base_path: &Path, index: usize) -> PathBuf {
    let mut name = base_path.as_os_str().to_os_string();
    name.push(format!(".{index}"));
    PathBuf::from(name)
}

fn rotate_files(base_path: &Path, max_backups: usize) {
    if max_backups == 0 {
        let _ = fs::remove_file(base_path);
        return;
    }

    let oldest = rotated_path(base_path, max_backups);
    if oldest.exists() {
        let _ = fs::remove_file(&oldest);
    }

    for idx in (1..max_backups).rev() {
        let src = rotated_path(base_path, idx);
        let dst = rotated_path(base_path, idx + 1);
        if src.exists() {
            let _ = fs::remove_file(&dst);
            let _ = fs::rename(&src, &dst);
        }
    }

    if base_path.exists() {
        let first = rotated_path(base_path, 1);
        let _ = fs::remove_file(&first);
        let _ = fs::rename(base_path, &first);
    }
}

/// Thread-safe, cloneable rotating file logger compatible with `tracing_subscriber`.
#[derive(Clone)]
pub struct RotatingFileLogger {
    inner: Arc<Mutex<RotatingState>>,
    mirror_stderr: bool,
}

impl RotatingFileLogger {
    pub fn new(
        base_path: PathBuf,
        max_bytes: u64,
        max_backups: usize,
        mirror_stderr: bool,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(RotatingState::new(
                base_path,
                max_bytes,
                max_backups,
            ))),
            mirror_stderr,
        }
    }

    pub fn write_raw(&self, bytes: &[u8]) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.write_bytes(bytes);
        }
        if self.mirror_stderr {
            let _ = io::stderr().write_all(bytes);
        }
    }

    pub fn write_line(&self, line: &str) {
        let mut buf = String::with_capacity(line.len() + 1);
        buf.push_str(line);
        if !buf.ends_with('\n') {
            buf.push('\n');
        }
        self.write_raw(buf.as_bytes());
    }
}

pub struct LogWriterGuard {
    logger: RotatingFileLogger,
    buf: Vec<u8>,
}

impl Write for LogWriterGuard {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.buf.is_empty() {
            self.logger.write_raw(&self.buf);
            self.buf.clear();
        }
        Ok(())
    }
}

impl Drop for LogWriterGuard {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

impl<'a> MakeWriter<'a> for RotatingFileLogger {
    type Writer = LogWriterGuard;

    fn make_writer(&'a self) -> Self::Writer {
        LogWriterGuard {
            logger: self.clone(),
            buf: Vec::with_capacity(256),
        }
    }
}

/// Format current UTC wall-clock time as `YYYY-MM-DDTHH:MM:SS.mmmZ` without external crates.
pub fn format_utc_timestamp() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let total_secs = dur.as_secs();
    let millis = dur.subsec_millis();

    let days = (total_secs / 86_400) as i64;
    let rem = total_secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    // Howard Hinnant's civil_from_days algorithm (UTC).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Initialize global rotating file logging + `tracing_subscriber` + panic hook.
///
/// Safe to call once at startup in `rhm-desktop::main`.
pub fn init_desktop_logging() -> PathBuf {
    let log_path = main_log_path();
    let mirror_stderr = cfg!(debug_assertions) || !cfg!(windows);
    let logger = ACTIVE_LOGGER
        .get_or_init(|| {
            RotatingFileLogger::new(
                log_path.clone(),
                MAX_LOG_BYTES,
                MAX_ROTATED_FILES,
                mirror_stderr,
            )
        })
        .clone();

    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));

    let _ = tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_ansi(false)
        .with_target(true)
        .with_thread_ids(true)
        .with_writer(logger.clone())
        .try_init();

    install_panic_hook(panic_log_path());

    logger.write_line(&format!(
        "{} INFO [lifecycle] === rhm-desktop starting (pid={}, version={}) ===",
        format_utc_timestamp(),
        std::process::id(),
        env!("CARGO_PKG_VERSION"),
    ));

    log_path
}

/// Install a panic hook that appends full panic metadata + forced backtrace to
/// both `rhm-desktop.log` and `panic.log` before delegating to the previous hook.
pub fn install_panic_hook(dedicated_panic_log: PathBuf) {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let report = format_panic_report(info);
        write_panic_report(&dedicated_panic_log, &report);
        if let Some(logger) = ACTIVE_LOGGER.get() {
            logger.write_raw(report.as_bytes());
        }
        prev(info);
    }));
}

fn format_panic_report(info: &PanicHookInfo<'_>) -> String {
    let ts = format_utc_timestamp();
    let pid = std::process::id();
    let thread = std::thread::current();
    let thread_name = thread.name().unwrap_or("<unnamed>");
    let location = info
        .location()
        .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
        .unwrap_or_else(|| "<unknown>".to_string());
    let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic payload>".to_string()
    };
    let backtrace = Backtrace::force_capture();

    format!(
        "\n{ts} FATAL [panic] === UNHANDLED PANIC (pid={pid}, version={ver}, thread={thread_name}) ===\nlocation: {location}\nmessage: {payload}\nbacktrace:\n{backtrace}\n=== END PANIC ===\n",
        ver = env!("CARGO_PKG_VERSION"),
    )
}

fn write_panic_report(path: &Path, report: &str) {
    let logger = RotatingFileLogger::new(path.to_path_buf(), MAX_PANIC_LOG_BYTES, 2, false);
    logger.write_raw(report.as_bytes());
}

/// Persist a desktop controller log line to the rotating log file (when initialized).
pub fn log_controller_event(level: &str, message: &str, details: Option<&str>) {
    let Some(logger) = ACTIVE_LOGGER.get() else {
        return;
    };
    let ts = format_utc_timestamp();
    let line = match details.map(str::trim).filter(|d| !d.is_empty()) {
        Some(d) => {
            let compact: String = d.chars().take(1000).collect();
            format!("{ts} {level} [controller] {message} | {compact}")
        }
        None => format!("{ts} {level} [controller] {message}"),
    };
    logger.write_line(&line);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_test_dir(tag: &str) -> PathBuf {
        let name = format!(
            "rhm-desktop-logging-test-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let candidates = [
            std::env::temp_dir().join(&name),
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../target/tmp")
                .join(&name),
        ];
        for dir in candidates {
            if fs::create_dir_all(&dir).is_ok() {
                return dir;
            }
        }
        panic!("failed to create temporary test directory for {tag}");
    }

    #[test]
    fn rotating_logger_rotates_and_caps_backups() {
        let dir = temp_test_dir("rotate");
        let base = dir.join("rhm-desktop.log");
        let logger = RotatingFileLogger::new(base.clone(), 1024, 3, false);

        // Write ~4.5 KiB across lines so multiple rotations happen.
        let payload = "A".repeat(300);
        for idx in 0..16 {
            logger.write_line(&format!("entry-{idx:02}-{payload}"));
        }

        assert!(base.exists(), "active log must exist");
        assert!(rotated_path(&base, 1).exists(), ".1 backup must exist");
        assert!(rotated_path(&base, 2).exists(), ".2 backup must exist");
        assert!(rotated_path(&base, 3).exists(), ".3 backup must exist");
        assert!(
            !rotated_path(&base, 4).exists(),
            "backups beyond max_backups (3) must be pruned"
        );

        let active_len = fs::metadata(&base).unwrap().len();
        assert!(
            active_len <= 1024,
            "active log should stay within max_bytes"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_panic_report_persists_content() {
        let dir = temp_test_dir("panic");
        let panic_file = dir.join("panic.log");
        write_panic_report(&panic_file, "FATAL [panic] test crash report\n");

        let content = fs::read_to_string(&panic_file).unwrap();
        assert!(content.contains("test crash report"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn utc_timestamp_is_iso8601_shape() {
        let ts = format_utc_timestamp();
        assert_eq!(ts.len(), 24);
        assert!(ts.ends_with('Z'));
        assert_eq!(&ts[4..5], "-");
        assert_eq!(&ts[7..8], "-");
        assert_eq!(&ts[10..11], "T");
        assert_eq!(&ts[13..14], ":");
        assert_eq!(&ts[16..17], ":");
        assert_eq!(&ts[19..20], ".");
    }
}
