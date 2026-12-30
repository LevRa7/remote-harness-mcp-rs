//! Optional virtual HID peripheral input abstraction and Windows broker client.
//!
//! This module implements Phase 9.1 of `docs/HID_INPUT_DRIVER_PLAN.md`:
//!
//! * Runtime backend preference (`Auto`, `OsApiOnly`, `HidDriverOnly`) and
//!   explicit `allow_elevated_input` opt-in gate (disabled by default).
//! * Shared JSON-lines protocol (`HidBrokerCommand` / `HidBrokerResponse`)
//!   between `rhm-core` and `rhm-input-broker`.
//! * Virtual desktop pixel -> HID absolute coordinate (`0..=32767`) mapping and
//!   Windows Virtual-Key (`VK_*`) -> USB HID Usage Page `0x07` mapping.
//! * Windows Named Pipe client (`\\.\pipe\rhm-input-broker`) with a pluggable
//!   [`HidTransport`] trait for deterministic unit testing.
//! * Audit ring buffer for elevated-window input events allowed via HID.

use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::gui_safety::{IntegrityCheck, VirtualDesktopBounds};

/// Default Windows Named Pipe exposed by `rhm-input-broker`.
pub const DEFAULT_WIN_BROKER_PIPE: &str = r"\\.\pipe\rhm-input-broker";

/// Environment variable overriding backend selection (`auto`, `os_api`, `hid_driver`).
pub const ENV_INPUT_BACKEND: &str = "RHM_INPUT_BACKEND";

/// Environment variable enabling elevated-window input when HID is active (`1`/`true`).
pub const ENV_ALLOW_ELEVATED_INPUT: &str = "RHM_ALLOW_ELEVATED_INPUT";

/// Environment variable overriding the Windows Named Pipe path (useful in tests).
pub const ENV_BROKER_PIPE: &str = "RHM_INPUT_BROKER_PIPE";

/// Maximum entries retained in the in-memory elevated-input audit ring buffer.
const MAX_AUDIT_ENTRIES: usize = 200;

/// Maximum HID absolute coordinate value (15-bit signed/unsigned descriptor range).
pub const HID_ABS_MAX: u16 = 32_767;

/// Preference controlling whether `desktop_input` uses the OS API or HID driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputBackendPreference {
    /// Prefer the HID driver when installed and reachable; otherwise fall back
    /// to the native OS API (`SendInput` / `CGEvent` / `XTEST`).
    #[default]
    Auto,
    /// Always use the native OS API even if a HID driver is installed.
    OsApiOnly,
    /// Require the HID driver; return an error instead of falling back.
    HidDriverOnly,
}

impl InputBackendPreference {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::OsApiOnly => "os_api_only",
            Self::HidDriverOnly => "hid_driver_only",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" | "default" => Some(Self::Auto),
            "os_api" | "os_api_only" | "os" | "sendinput" => Some(Self::OsApiOnly),
            "hid" | "hid_driver" | "hid_driver_only" | "driver" => Some(Self::HidDriverOnly),
            _ => None,
        }
    }
}

/// Process-wide runtime configuration for the optional HID input driver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HidInputConfig {
    pub preference: InputBackendPreference,
    /// Must be explicitly enabled by the user before HID input is allowed to
    /// target elevated (higher-integrity / admin) windows.
    pub allow_elevated_input: bool,
    /// Optional Named Pipe / socket override; `None` uses the platform default.
    pub broker_endpoint: Option<String>,
}

impl Default for HidInputConfig {
    fn default() -> Self {
        Self {
            preference: InputBackendPreference::Auto,
            allow_elevated_input: false,
            broker_endpoint: None,
        }
    }
}

impl HidInputConfig {
    /// Resolve effective settings by applying environment variable overrides
    /// when present on top of the stored runtime config.
    pub fn effective(&self) -> Self {
        let mut out = self.clone();
        if let Ok(raw) = std::env::var(ENV_INPUT_BACKEND) {
            if let Some(pref) = InputBackendPreference::parse(&raw) {
                out.preference = pref;
            }
        }
        if let Ok(raw) = std::env::var(ENV_ALLOW_ELEVATED_INPUT) {
            let trimmed = raw.trim().to_ascii_lowercase();
            if matches!(trimmed.as_str(), "1" | "true" | "yes" | "on") {
                out.allow_elevated_input = true;
            } else if matches!(trimmed.as_str(), "0" | "false" | "no" | "off") {
                out.allow_elevated_input = false;
            }
        }
        if let Ok(raw) = std::env::var(ENV_BROKER_PIPE) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                out.broker_endpoint = Some(trimmed.to_string());
            }
        }
        out
    }

    pub fn resolved_pipe_name(&self) -> String {
        self.broker_endpoint
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_WIN_BROKER_PIPE.to_string())
    }
}

static HID_CONFIG: OnceLock<Mutex<HidInputConfig>> = OnceLock::new();
static AUDIT_LOG: OnceLock<Mutex<VecDeque<ElevatedInputAuditEntry>>> = OnceLock::new();

fn config_lock() -> &'static Mutex<HidInputConfig> {
    HID_CONFIG.get_or_init(|| Mutex::new(HidInputConfig::default()))
}

fn audit_lock() -> &'static Mutex<VecDeque<ElevatedInputAuditEntry>> {
    AUDIT_LOG.get_or_init(|| Mutex::new(VecDeque::with_capacity(MAX_AUDIT_ENTRIES)))
}

/// Return the effective HID input configuration (runtime state + env overrides).
pub fn active_hid_config() -> HidInputConfig {
    let guard = config_lock().lock().unwrap_or_else(|e| e.into_inner());
    guard.effective()
}

/// Update the process-wide HID input configuration (for `rhm-desktop` / CLI / tests).
pub fn set_hid_config(config: HidInputConfig) {
    let mut guard = config_lock().lock().unwrap_or_else(|e| e.into_inner());
    *guard = config;
}

/// Set only the `allow_elevated_input` runtime flag.
pub fn set_allow_elevated_input(allow: bool) {
    let mut guard = config_lock().lock().unwrap_or_else(|e| e.into_inner());
    guard.allow_elevated_input = allow;
}

/// Set only the backend preference (`Auto` / `OsApiOnly` / `HidDriverOnly`).
pub fn set_input_backend_preference(preference: InputBackendPreference) {
    let mut guard = config_lock().lock().unwrap_or_else(|e| e.into_inner());
    guard.preference = preference;
}

// ---------------------------------------------------------------------------
// Elevated-window audit trail
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElevatedInputAuditEntry {
    pub timestamp_unix: u64,
    pub action: String,
    pub backend: String,
    pub target_pid: u32,
    pub target_title: String,
    pub target_rid: u32,
    pub self_rid: u32,
}

fn record_elevated_audit(
    action: &str,
    backend: &str,
    target_pid: u32,
    target_title: &str,
    target_rid: u32,
    self_rid: u32,
) {
    let timestamp_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let entry = ElevatedInputAuditEntry {
        timestamp_unix,
        action: action.to_string(),
        backend: backend.to_string(),
        target_pid,
        target_title: target_title.to_string(),
        target_rid,
        self_rid,
    };
    let mut guard = audit_lock().lock().unwrap_or_else(|e| e.into_inner());
    if guard.len() >= MAX_AUDIT_ENTRIES {
        guard.pop_front();
    }
    guard.push_back(entry);
}

/// Snapshot recent elevated-window HID input audit entries (newest last).
pub fn recent_elevated_audit_entries(limit: usize) -> Vec<ElevatedInputAuditEntry> {
    let guard = audit_lock().lock().unwrap_or_else(|e| e.into_inner());
    let skip = guard.len().saturating_sub(limit);
    guard.iter().skip(skip).cloned().collect()
}

/// Evaluate a UIPI [`IntegrityCheck`] with awareness of the active input backend.
///
/// * If `check` is `Allowed`, always returns `Ok(())`.
/// * If `using_hid` is `true` **and** `allow_elevated_input` is `true`, permits
///   the action and appends an entry to the audit log.
/// * Otherwise returns the standard `ELEVATED_WINDOW_BLOCKED` error (with a
///   helpful hint when the HID driver is active but `allow_elevated_input` is off).
pub fn evaluate_uipi_gate(
    action: &str,
    check: IntegrityCheck,
    using_hid: bool,
    allow_elevated_input: bool,
) -> Result<(), String> {
    match check {
        IntegrityCheck::Allowed => Ok(()),
        IntegrityCheck::ElevatedWindowBlocked {
            target_pid,
            target_title,
            target_rid,
            self_rid,
        } => {
            if using_hid && allow_elevated_input {
                record_elevated_audit(
                    action,
                    "hid_driver",
                    target_pid,
                    &target_title,
                    target_rid,
                    self_rid,
                );
                Ok(())
            } else if using_hid {
                Err(format!(
                    "ELEVATED_WINDOW_BLOCKED: target window '{target_title}' (pid={target_pid}, \
                     rid=0x{target_rid:x}) runs at higher integrity than rhm-node \
                     (rid=0x{self_rid:x}); HID driver is active, enable 'Allow elevated window \
                     input' locally to permit"
                ))
            } else {
                Err(format!(
                    "ELEVATED_WINDOW_BLOCKED: target window '{target_title}' (pid={target_pid}, \
                     rid=0x{target_rid:x}) runs at higher integrity than rhm-node \
                     (rid=0x{self_rid:x})"
                ))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Shared Broker IPC Protocol (JSON lines)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HidMouseButton {
    Left,
    Right,
    Middle,
}

/// Request sent from `rhm-core` to `rhm-input-broker` (one JSON object per line).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum HidBrokerCommand {
    Ping,
    MoveAbs {
        /// Normalized virtual desktop X in `0..=32767`.
        x: u16,
        /// Normalized virtual desktop Y in `0..=32767`.
        y: u16,
    },
    MouseButton {
        button: HidMouseButton,
        down: bool,
    },
    Wheel {
        /// Vertical scroll notches (positive = up, negative = down).
        delta_y: i16,
        /// Horizontal scroll notches (positive = right, negative = left).
        delta_x: i16,
    },
    Key {
        /// USB HID Usage Page `0x07` key usage ID (e.g. `0x04` = 'a', `0x28` = Enter).
        usage: u8,
        down: bool,
    },
    ReleaseAll,
}

/// Response returned by `rhm-input-broker` (one JSON object per line).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HidBrokerResponse {
    pub ok: bool,
    #[serde(default)]
    pub driver_ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl HidBrokerResponse {
    pub fn ok_ack() -> Self {
        Self {
            ok: true,
            driver_ready: true,
            version: None,
            mode: None,
            error: None,
        }
    }

    pub fn err(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            driver_ready: false,
            version: None,
            mode: None,
            error: Some(message.into()),
        }
    }
}

/// Status summary surfaced in `mesh_status` and desktop UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HidDriverStatus {
    pub platform: String,
    pub preference: String,
    pub installed: bool,
    pub broker_reachable: bool,
    pub driver_ready: bool,
    pub active_backend: String,
    pub elevated_input_allowed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broker_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub broker_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Transport boundary for sending commands to the HID broker.
pub trait HidTransport {
    fn send(&self, command: &HidBrokerCommand) -> Result<HidBrokerResponse, String>;
}

/// Probe the configured HID broker and compute the effective [`HidDriverStatus`].
pub fn probe_status_with_transport(
    config: &HidInputConfig,
    transport: &dyn HidTransport,
) -> HidDriverStatus {
    let platform = std::env::consts::OS.to_string();
    let preference = config.preference.as_str().to_string();

    if config.preference == InputBackendPreference::OsApiOnly {
        return HidDriverStatus {
            platform,
            preference,
            installed: false,
            broker_reachable: false,
            driver_ready: false,
            active_backend: "os_api".to_string(),
            elevated_input_allowed: false,
            broker_version: None,
            broker_mode: None,
            detail: Some("HID backend disabled by preference (os_api_only)".to_string()),
        };
    }

    match transport.send(&HidBrokerCommand::Ping) {
        Ok(resp) if resp.ok => {
            let active = if resp.driver_ready {
                "hid_driver"
            } else if config.preference == InputBackendPreference::HidDriverOnly {
                "unavailable"
            } else {
                "os_api"
            };
            HidDriverStatus {
                platform,
                preference,
                installed: resp.driver_ready,
                broker_reachable: true,
                driver_ready: resp.driver_ready,
                active_backend: active.to_string(),
                elevated_input_allowed: resp.driver_ready && config.allow_elevated_input,
                broker_version: resp.version,
                broker_mode: resp.mode,
                detail: resp.error,
            }
        }
        Ok(resp) => HidDriverStatus {
            platform,
            preference,
            installed: false,
            broker_reachable: true,
            driver_ready: false,
            active_backend: if config.preference == InputBackendPreference::HidDriverOnly {
                "unavailable".to_string()
            } else {
                "os_api".to_string()
            },
            elevated_input_allowed: false,
            broker_version: resp.version,
            broker_mode: resp.mode,
            detail: resp
                .error
                .or_else(|| Some("broker returned ok=false".to_string())),
        },
        Err(err) => HidDriverStatus {
            platform,
            preference,
            installed: false,
            broker_reachable: false,
            driver_ready: false,
            active_backend: if config.preference == InputBackendPreference::HidDriverOnly {
                "unavailable".to_string()
            } else {
                "os_api".to_string()
            },
            elevated_input_allowed: false,
            broker_version: None,
            broker_mode: None,
            detail: Some(err),
        },
    }
}

/// Probe the live platform HID driver status using the active runtime config.
pub fn current_hid_status() -> HidDriverStatus {
    let config = active_hid_config();
    #[cfg(windows)]
    {
        let client = WinNamedPipeTransport::new(config.resolved_pipe_name());
        probe_status_with_transport(&config, &client)
    }
    #[cfg(target_os = "linux")]
    {
        crate::hid_linux::probe_linux_uinput_status(&config)
    }
    #[cfg(target_os = "macos")]
    {
        crate::hid_macos::probe_macos_hid_status(&config)
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let client = UnsupportedTransport;
        probe_status_with_transport(&config, &client)
    }
}

/// Best-effort `ReleaseAll` broadcast to the HID broker (called by kill-switch).
pub fn try_release_all() {
    #[cfg(windows)]
    {
        let config = active_hid_config();
        if config.preference == InputBackendPreference::OsApiOnly {
            return;
        }
        let client = WinNamedPipeTransport::new(config.resolved_pipe_name());
        let _ = client.send(&HidBrokerCommand::ReleaseAll);
    }
    #[cfg(target_os = "linux")]
    {
        let config = active_hid_config();
        if config.preference == InputBackendPreference::OsApiOnly {
            return;
        }
        let client = crate::hid_linux::LinuxUinputTransport::from_active_config();
        let _ = client.send(&HidBrokerCommand::ReleaseAll);
    }
    #[cfg(target_os = "macos")]
    {
        let config = active_hid_config();
        if config.preference == InputBackendPreference::OsApiOnly {
            return;
        }
        let client = crate::hid_macos::MacOsHidTransport::from_active_config();
        let _ = client.send(&HidBrokerCommand::ReleaseAll);
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
struct UnsupportedTransport;

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
impl HidTransport for UnsupportedTransport {
    fn send(&self, _command: &HidBrokerCommand) -> Result<HidBrokerResponse, String> {
        Err("HID broker driver is not yet enabled on this platform".to_string())
    }
}

// ---------------------------------------------------------------------------
// Coordinate & Keycode Mapping Helpers
// ---------------------------------------------------------------------------

/// Convert virtual desktop pixel coordinates into HID absolute mouse range `0..=32767`.
pub fn pixel_to_hid_abs(x: i32, y: i32, bounds: VirtualDesktopBounds) -> (u16, u16) {
    let width = bounds.width.max(1);
    let height = bounds.height.max(1);
    let rel_x = (i64::from(x) - i64::from(bounds.left)).clamp(0, i64::from(width - 1));
    let rel_y = (i64::from(y) - i64::from(bounds.top)).clamp(0, i64::from(height - 1));

    let norm_x = if width <= 1 {
        0
    } else {
        ((rel_x * i64::from(HID_ABS_MAX)) / i64::from(width - 1)).clamp(0, i64::from(HID_ABS_MAX))
    };
    let norm_y = if height <= 1 {
        0
    } else {
        ((rel_y * i64::from(HID_ABS_MAX)) / i64::from(height - 1)).clamp(0, i64::from(HID_ABS_MAX))
    };
    (norm_x as u16, norm_y as u16)
}

/// Map a Windows Virtual-Key (`VK_*`) code to its USB HID Usage Page `0x07` code.
pub fn vk_to_hid_usage(vk: u16) -> Option<u8> {
    let usage = match vk {
        // Letters A..=Z -> 0x04..=0x1D
        0x41..=0x5A => (vk - 0x41 + 0x04) as u8,
        // Digits 1..=9 -> 0x1E..=0x26, 0 -> 0x27
        0x31..=0x39 => (vk - 0x31 + 0x1E) as u8,
        0x30 => 0x27,
        // Control & whitespace keys
        0x0D => 0x28, // Enter
        0x1B => 0x29, // Escape
        0x08 => 0x2A, // Backspace
        0x09 => 0x2B, // Tab
        0x20 => 0x2C, // Space
        // OEM punctuation (US layout base positions)
        0xBD => 0x2D, // - _
        0xBB => 0x2E, // = +
        0xDB => 0x2F, // [ {
        0xDD => 0x30, // ] }
        0xDC => 0x31, // \ |
        0xBA => 0x33, // ; :
        0xDE => 0x34, // ' "
        0xC0 => 0x35, // ` ~
        0xBC => 0x36, // , <
        0xBE => 0x37, // . >
        0xBF => 0x38, // / ?
        0x14 => 0x39, // Caps Lock
        // Function keys F1..=F12 -> 0x3A..=0x45
        0x70..=0x7B => (vk - 0x70 + 0x3A) as u8,
        // Navigation cluster
        0x2C => 0x46, // PrintScreen
        0x91 => 0x47, // ScrollLock
        0x13 => 0x48, // Pause
        0x2D => 0x49, // Insert
        0x24 => 0x4A, // Home
        0x21 => 0x4B, // PageUp
        0x2E => 0x4C, // Delete
        0x23 => 0x4D, // End
        0x22 => 0x4E, // PageDown
        0x27 => 0x4F, // Right Arrow
        0x25 => 0x50, // Left Arrow
        0x28 => 0x51, // Down Arrow
        0x26 => 0x52, // Up Arrow
        0x90 => 0x53, // NumLock
        0x5D => 0x65, // Application / Menu
        // Modifiers (generic + left/right)
        0x11 | 0xA2 => 0xE0, // Left Ctrl
        0x10 | 0xA0 => 0xE1, // Left Shift
        0x12 | 0xA4 => 0xE2, // Left Alt
        0x5B => 0xE3,        // Left GUI / Win
        0xA3 => 0xE4,        // Right Ctrl
        0xA1 => 0xE5,        // Right Shift
        0xA5 => 0xE6,        // Right Alt
        0x5C => 0xE7,        // Right GUI / Win
        _ => return None,
    };
    Some(usage)
}

// ---------------------------------------------------------------------------
// Windows Named Pipe Transport
// ---------------------------------------------------------------------------

#[cfg(windows)]
pub struct WinNamedPipeTransport {
    pipe_name: String,
}

#[cfg(windows)]
impl WinNamedPipeTransport {
    pub fn new(pipe_name: impl Into<String>) -> Self {
        Self {
            pipe_name: pipe_name.into(),
        }
    }

    pub fn from_active_config() -> Self {
        let cfg = active_hid_config();
        Self::new(cfg.resolved_pipe_name())
    }
}

#[cfg(windows)]
impl HidTransport for WinNamedPipeTransport {
    fn send(&self, command: &HidBrokerCommand) -> Result<HidBrokerResponse, String> {
        use std::fs::OpenOptions;
        use std::io::{BufRead, BufReader, Write};

        #[link(name = "kernel32")]
        extern "system" {
            fn WaitNamedPipeW(lp_named_pipe_name: *const u16, n_time_out: u32) -> i32;
        }

        let wide: Vec<u16> = self
            .pipe_name
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // Quick availability check (150ms) so missing broker falls back immediately.
        let ready = unsafe { WaitNamedPipeW(wide.as_ptr(), 150) };
        if ready == 0 {
            return Err(format!(
                "HID broker pipe '{}' is not available (service not running or driver not installed)",
                self.pipe_name
            ));
        }

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.pipe_name)
            .map_err(|e| format!("failed to open HID broker pipe '{}': {e}", self.pipe_name))?;

        let mut payload = serde_json::to_string(command)
            .map_err(|e| format!("failed to serialize HID command: {e}"))?;
        payload.push('\n');
        file.write_all(payload.as_bytes())
            .and_then(|_| file.flush())
            .map_err(|e| format!("failed to write HID command to broker: {e}"))?;

        let mut reader = BufReader::new(file);
        let mut line = String::new();
        let bytes = reader
            .read_line(&mut line)
            .map_err(|e| format!("failed to read HID broker response: {e}"))?;
        if bytes == 0 {
            return Err("HID broker closed connection without response".to_string());
        }
        serde_json::from_str::<HidBrokerResponse>(line.trim())
            .map_err(|e| format!("invalid HID broker response JSON: {e}"))
    }
}

/// Decision returned by [`resolve_win_backend`] before executing an input action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedBackend {
    OsApi,
    HidDriver,
}

/// Determine which backend should execute a `desktop_input` action given the
/// config and a transport probe.
pub fn resolve_backend_with_transport(
    config: &HidInputConfig,
    transport: &dyn HidTransport,
) -> Result<ResolvedBackend, String> {
    match config.preference {
        InputBackendPreference::OsApiOnly => Ok(ResolvedBackend::OsApi),
        InputBackendPreference::Auto => {
            let status = probe_status_with_transport(config, transport);
            if status.driver_ready {
                Ok(ResolvedBackend::HidDriver)
            } else {
                Ok(ResolvedBackend::OsApi)
            }
        }
        InputBackendPreference::HidDriverOnly => {
            let status = probe_status_with_transport(config, transport);
            if status.driver_ready {
                Ok(ResolvedBackend::HidDriver)
            } else {
                Err(format!(
                    "hid_driver_unavailable: input backend is set to hid_driver_only, \
                     but the HID broker/driver is not ready ({})",
                    status.detail.unwrap_or_else(|| "not installed".to_string())
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct MockTransport {
        responses: RefCell<VecDeque<Result<HidBrokerResponse, String>>>,
        sent: RefCell<Vec<HidBrokerCommand>>,
    }

    impl MockTransport {
        fn ready() -> Self {
            Self::with_responses(vec![Ok(HidBrokerResponse {
                ok: true,
                driver_ready: true,
                version: Some("0.4.1".to_string()),
                mode: Some("mock".to_string()),
                error: None,
            })])
        }

        fn unreachable() -> Self {
            Self::with_responses(vec![Err("pipe not found".to_string())])
        }

        fn with_responses(items: Vec<Result<HidBrokerResponse, String>>) -> Self {
            Self {
                responses: RefCell::new(items.into()),
                sent: RefCell::new(Vec::new()),
            }
        }
    }

    impl HidTransport for MockTransport {
        fn send(&self, command: &HidBrokerCommand) -> Result<HidBrokerResponse, String> {
            self.sent.borrow_mut().push(command.clone());
            self.responses
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Ok(HidBrokerResponse::ok_ack()))
        }
    }

    #[test]
    fn preference_parsing_handles_aliases() {
        assert_eq!(
            InputBackendPreference::parse("auto"),
            Some(InputBackendPreference::Auto)
        );
        assert_eq!(
            InputBackendPreference::parse("os_api"),
            Some(InputBackendPreference::OsApiOnly)
        );
        assert_eq!(
            InputBackendPreference::parse("hid_driver"),
            Some(InputBackendPreference::HidDriverOnly)
        );
        assert_eq!(InputBackendPreference::parse("bogus"), None);
    }

    #[test]
    fn auto_falls_back_to_os_api_when_broker_absent() {
        let cfg = HidInputConfig::default();
        let transport = MockTransport::unreachable();
        assert_eq!(
            resolve_backend_with_transport(&cfg, &transport).unwrap(),
            ResolvedBackend::OsApi
        );
    }

    #[test]
    fn auto_selects_hid_driver_when_ready() {
        let cfg = HidInputConfig::default();
        let transport = MockTransport::ready();
        assert_eq!(
            resolve_backend_with_transport(&cfg, &transport).unwrap(),
            ResolvedBackend::HidDriver
        );
    }

    #[test]
    fn hid_driver_only_errors_when_broker_absent() {
        let cfg = HidInputConfig {
            preference: InputBackendPreference::HidDriverOnly,
            ..Default::default()
        };
        let transport = MockTransport::unreachable();
        let err = resolve_backend_with_transport(&cfg, &transport).unwrap_err();
        assert!(err.contains("hid_driver_unavailable"), "{err}");
    }

    #[test]
    fn os_api_only_never_pings_broker() {
        let cfg = HidInputConfig {
            preference: InputBackendPreference::OsApiOnly,
            ..Default::default()
        };
        let transport = MockTransport::ready();
        assert_eq!(
            resolve_backend_with_transport(&cfg, &transport).unwrap(),
            ResolvedBackend::OsApi
        );
        assert!(transport.sent.borrow().is_empty());
    }

    #[test]
    fn uipi_gate_requires_both_hid_and_explicit_opt_in() {
        let blocked = IntegrityCheck::ElevatedWindowBlocked {
            target_pid: 4242,
            target_title: "Administrator: PowerShell".to_string(),
            target_rid: 0x3000,
            self_rid: 0x2000,
        };

        // OS API always blocked even if allow_elevated_input is true.
        assert!(evaluate_uipi_gate("click", blocked.clone(), false, true).is_err());

        // HID active but allow_elevated_input is false -> blocked with hint.
        let err = evaluate_uipi_gate("click", blocked.clone(), true, false).unwrap_err();
        assert!(err.contains("ELEVATED_WINDOW_BLOCKED"), "{err}");
        assert!(err.contains("Allow elevated window input"), "{err}");

        // HID active AND allow_elevated_input is true -> allowed and audited.
        assert!(evaluate_uipi_gate("click", blocked, true, true).is_ok());
        let entries = recent_elevated_audit_entries(5);
        assert!(
            entries
                .iter()
                .any(|e| e.target_pid == 4242 && e.action == "click" && e.backend == "hid_driver"),
            "expected audit entry in {entries:?}"
        );
    }

    #[test]
    fn pixel_to_hid_abs_handles_multimonitor_negative_origin() {
        let bounds = VirtualDesktopBounds {
            left: -1920,
            top: 0,
            width: 3840,
            height: 1080,
        };
        assert_eq!(pixel_to_hid_abs(-1920, 0, bounds), (0, 0));
        assert_eq!(
            pixel_to_hid_abs(1919, 1079, bounds),
            (HID_ABS_MAX, HID_ABS_MAX)
        );
        let (mid_x, mid_y) = pixel_to_hid_abs(0, 540, bounds);
        assert!((mid_x as i32 - 16_384).abs() <= 16, "mid_x={mid_x}");
        assert!((mid_y as i32 - 16_384).abs() <= 32, "mid_y={mid_y}");
    }

    #[test]
    fn vk_to_hid_usage_maps_common_keys() {
        assert_eq!(vk_to_hid_usage(0x41), Some(0x04)); // A
        assert_eq!(vk_to_hid_usage(0x5A), Some(0x1D)); // Z
        assert_eq!(vk_to_hid_usage(0x31), Some(0x1E)); // 1
        assert_eq!(vk_to_hid_usage(0x30), Some(0x27)); // 0
        assert_eq!(vk_to_hid_usage(0x0D), Some(0x28)); // Enter
        assert_eq!(vk_to_hid_usage(0x1B), Some(0x29)); // Esc
        assert_eq!(vk_to_hid_usage(0x70), Some(0x3A)); // F1
        assert_eq!(vk_to_hid_usage(0x11), Some(0xE0)); // Ctrl
        assert_eq!(vk_to_hid_usage(0x5B), Some(0xE3)); // Win
        assert_eq!(vk_to_hid_usage(0xFFFF), None);
    }

    #[test]
    fn broker_command_roundtrips_json() {
        let cmd = HidBrokerCommand::MoveAbs { x: 12345, y: 23456 };
        let json = serde_json::to_string(&cmd).unwrap();
        assert!(json.contains("\"op\":\"move_abs\""), "{json}");
        let parsed: HidBrokerCommand = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, cmd);
    }
}
