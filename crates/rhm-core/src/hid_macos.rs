//! macOS virtual HID peripheral backend (Phase 9.5 — Intel x86_64 + Apple Silicon ARM64).
//!
//! Connects to the optional local macOS HID driver broker over a Unix domain socket
//! (fast track: `Karabiner-DriverKit-VirtualHIDDevice` daemon / `rhm-input-broker` helper,
//! or a future Universal2 `HIDDriverKit` `.dext` client).
//!
//! Opt-in only: if the driver or socket is not installed/running, `desktop_input`
//! transparently falls back to CoreGraphics `CGEventPost` unless `InputBackendPreference::HidDriverOnly`
//! is configured.

use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
use crate::hid_input::{HidBrokerCommand, HidBrokerResponse};
use crate::hid_input::{HidDriverStatus, HidInputConfig, InputBackendPreference};

/// Default Unix domain socket path for the macOS HID input broker.
pub const DEFAULT_MACOS_HID_SOCKET: &str = "/var/run/rhm-input-broker.sock";

/// Environment variable overriding the macOS HID broker socket path.
pub const ENV_MACOS_HID_SOCKET: &str = "RHM_MACOS_HID_SOCKET";

/// Well-known Karabiner-DriverKit-VirtualHIDDevice installation marker on macOS.
pub const KARABINER_VHID_MANAGER_APP: &str =
    "/Applications/.Karabiner-VirtualHIDDevice-Manager.app";

/// Well-known Karabiner-DriverKit-VirtualHIDDevice daemon directory on macOS.
pub const KARABINER_VHID_SUPPORT_DIR: &str =
    "/Library/Application Support/org.pqrs/Karabiner-DriverKit-VirtualHIDDevice";

/// Maximum relative pointer delta per HID report when performing closed-loop
/// `CGEventGetLocation` cursor convergence on relative-only virtual pointing devices.
pub const MAX_RELATIVE_STEP: i16 = 127;

/// Maximum closed-loop convergence iterations before falling back or stopping.
pub const MAX_CLOSED_LOOP_STEPS: usize = 48;

/// Resolve the configured macOS HID broker Unix socket path.
pub fn resolve_macos_socket_path(config: &HidInputConfig) -> PathBuf {
    if let Ok(raw) = std::env::var(ENV_MACOS_HID_SOCKET) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Some(ep) = &config.broker_endpoint {
        let trimmed = ep.trim();
        if !trimmed.is_empty() && trimmed.starts_with('/') {
            return PathBuf::from(trimmed);
        }
    }
    PathBuf::from(DEFAULT_MACOS_HID_SOCKET)
}

/// Compute the next clamped relative `(dx, dy)` HID step from `(cur_x, cur_y)`
/// toward `(target_x, target_y)` for closed-loop `CGEventGetLocation` cursor
/// convergence on relative virtual pointing devices.
///
/// Returns `None` once the cursor is within `tolerance` pixels of the target.
pub fn closed_loop_relative_step(
    cur_x: i32,
    cur_y: i32,
    target_x: i32,
    target_y: i32,
    tolerance: i32,
) -> Option<(i16, i16)> {
    let dx = target_x.saturating_sub(cur_x);
    let dy = target_y.saturating_sub(cur_y);
    let tol = tolerance.max(0);
    if dx.abs() <= tol && dy.abs() <= tol {
        return None;
    }
    let limit = i32::from(MAX_RELATIVE_STEP);
    let step_x = dx.clamp(-limit, limit) as i16;
    let step_y = dy.clamp(-limit, limit) as i16;
    Some((step_x, step_y))
}

/// Classification of macOS virtual HID driver readiness for status reporting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MacOsHidProbe {
    Ready {
        mode: String,
        version: Option<String>,
    },
    DriverInstalledDaemonStopped(String),
    NotInstalled(String),
    PermissionDenied(String),
    Error(String),
}

/// Build a [`HidDriverStatus`] from a [`MacOsHidProbe`] outcome and active config.
pub fn status_from_macos_probe(config: &HidInputConfig, probe: MacOsHidProbe) -> HidDriverStatus {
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
            broker_mode: Some("macos_driverkit".to_string()),
            detail: Some("HID backend disabled by preference (os_api_only)".to_string()),
        };
    }

    let fallback_backend = if config.preference == InputBackendPreference::HidDriverOnly {
        "unavailable"
    } else {
        "os_api"
    };

    match probe {
        MacOsHidProbe::Ready { mode, version } => HidDriverStatus {
            platform,
            preference,
            installed: true,
            broker_reachable: true,
            driver_ready: true,
            active_backend: "hid_driver".to_string(),
            elevated_input_allowed: config.allow_elevated_input,
            broker_version: version,
            broker_mode: Some(mode),
            detail: None,
        },
        MacOsHidProbe::DriverInstalledDaemonStopped(msg) => HidDriverStatus {
            platform,
            preference,
            installed: true,
            broker_reachable: false,
            driver_ready: false,
            active_backend: fallback_backend.to_string(),
            elevated_input_allowed: false,
            broker_version: None,
            broker_mode: Some("macos_driverkit".to_string()),
            detail: Some(msg),
        },
        MacOsHidProbe::PermissionDenied(msg) => HidDriverStatus {
            platform,
            preference,
            installed: true,
            broker_reachable: false,
            driver_ready: false,
            active_backend: fallback_backend.to_string(),
            elevated_input_allowed: false,
            broker_version: None,
            broker_mode: Some("macos_driverkit".to_string()),
            detail: Some(msg),
        },
        MacOsHidProbe::NotInstalled(msg) | MacOsHidProbe::Error(msg) => HidDriverStatus {
            platform,
            preference,
            installed: false,
            broker_reachable: false,
            driver_ready: false,
            active_backend: fallback_backend.to_string(),
            elevated_input_allowed: false,
            broker_version: None,
            broker_mode: Some("macos_driverkit".to_string()),
            detail: Some(msg),
        },
    }
}

/// Check whether Karabiner-DriverKit-VirtualHIDDevice appears installed on disk.
pub fn is_karabiner_vhid_present() -> bool {
    Path::new(KARABINER_VHID_MANAGER_APP).exists() || Path::new(KARABINER_VHID_SUPPORT_DIR).exists()
}

/// Probe macOS HID driver status using the active runtime config.
pub fn probe_macos_hid_status(config: &HidInputConfig) -> HidDriverStatus {
    #[cfg(target_os = "macos")]
    {
        if config.preference == InputBackendPreference::OsApiOnly {
            return status_from_macos_probe(config, MacOsHidProbe::NotInstalled(String::new()));
        }
        let socket_path = resolve_macos_socket_path(config);
        let probe = native::probe_socket(&socket_path);
        status_from_macos_probe(config, probe)
    }
    #[cfg(not(target_os = "macos"))]
    {
        status_from_macos_probe(
            config,
            MacOsHidProbe::NotInstalled(
                "macOS DriverKit HID backend is only available on macOS".to_string(),
            ),
        )
    }
}

// ---------------------------------------------------------------------------
// macOS Unix Domain Socket Transport
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod native {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    use crate::hid_input::HidTransport;

    const SOCKET_IO_TIMEOUT: Duration = Duration::from_millis(250);

    pub(super) fn probe_socket(socket_path: &Path) -> MacOsHidProbe {
        let transport = MacOsHidTransport::new(socket_path);
        match transport.send(&HidBrokerCommand::Ping) {
            Ok(resp) if resp.ok && resp.driver_ready => MacOsHidProbe::Ready {
                mode: resp.mode.unwrap_or_else(|| "macos_driverkit".to_string()),
                version: resp.version,
            },
            Ok(resp) => {
                MacOsHidProbe::DriverInstalledDaemonStopped(resp.error.unwrap_or_else(|| {
                    "macOS HID broker reachable, but DriverKit virtual HID device is not activated"
                        .to_string()
                }))
            }
            Err(err) => {
                if err.contains("Permission denied") || err.contains("EACCES") {
                    MacOsHidProbe::PermissionDenied(err)
                } else if is_karabiner_vhid_present() {
                    MacOsHidProbe::DriverInstalledDaemonStopped(format!(
                        "Karabiner VirtualHIDDevice is installed, but HID broker socket '{}' is not reachable ({err}); run scripts/install-macos-hid.sh --status",
                        socket_path.display()
                    ))
                } else {
                    MacOsHidProbe::NotInstalled(format!(
                        "macOS virtual HID driver not installed (run scripts/install-macos-hid.sh --install to enable opt-in DriverKit HID): {err}"
                    ))
                }
            }
        }
    }

    /// Unix domain socket client for the macOS HID broker (`rhm-input-broker` / Karabiner bridge).
    pub struct MacOsHidTransport {
        socket_path: PathBuf,
    }

    impl MacOsHidTransport {
        pub fn new(socket_path: impl Into<PathBuf>) -> Self {
            Self {
                socket_path: socket_path.into(),
            }
        }

        pub fn from_active_config() -> Self {
            let cfg = crate::hid_input::active_hid_config();
            Self::new(resolve_macos_socket_path(&cfg))
        }
    }

    impl HidTransport for MacOsHidTransport {
        fn send(&self, command: &HidBrokerCommand) -> Result<HidBrokerResponse, String> {
            if !self.socket_path.exists() {
                return Err(format!(
                    "HID broker socket '{}' not found",
                    self.socket_path.display()
                ));
            }
            let mut stream = UnixStream::connect(&self.socket_path).map_err(|e| {
                format!(
                    "failed to connect to macOS HID broker socket '{}': {e}",
                    self.socket_path.display()
                )
            })?;
            let _ = stream.set_read_timeout(Some(SOCKET_IO_TIMEOUT));
            let _ = stream.set_write_timeout(Some(SOCKET_IO_TIMEOUT));

            let mut payload = serde_json::to_string(command)
                .map_err(|e| format!("failed to serialize HID command: {e}"))?;
            payload.push('\n');
            stream
                .write_all(payload.as_bytes())
                .and_then(|_| stream.flush())
                .map_err(|e| format!("failed to write HID command to macOS broker: {e}"))?;

            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            let bytes = reader
                .read_line(&mut line)
                .map_err(|e| format!("failed to read macOS HID broker response: {e}"))?;
            if bytes == 0 {
                return Err("macOS HID broker closed connection without response".to_string());
            }
            serde_json::from_str::<HidBrokerResponse>(line.trim())
                .map_err(|e| format!("invalid macOS HID broker response JSON: {e}"))
        }
    }
}

#[cfg(target_os = "macos")]
pub use native::MacOsHidTransport;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_loop_relative_step_clamps_and_converges() {
        // Large positive delta is clamped to MAX_RELATIVE_STEP (127).
        assert_eq!(
            closed_loop_relative_step(100, 200, 600, -100, 1),
            Some((127, -127))
        );
        // Small delta is exact.
        assert_eq!(
            closed_loop_relative_step(100, 200, 115, 192, 1),
            Some((15, -8))
        );
        // Within tolerance returns None (converged).
        assert_eq!(closed_loop_relative_step(100, 200, 101, 199, 1), None);
        assert_eq!(closed_loop_relative_step(100, 200, 100, 200, 0), None);
    }

    #[test]
    fn resolve_macos_socket_path_uses_config_override_or_default() {
        let mut cfg = HidInputConfig::default();
        assert_eq!(
            resolve_macos_socket_path(&cfg),
            PathBuf::from(DEFAULT_MACOS_HID_SOCKET)
        );
        cfg.broker_endpoint = Some("/tmp/custom-rhm-hid.sock".to_string());
        assert_eq!(
            resolve_macos_socket_path(&cfg),
            PathBuf::from("/tmp/custom-rhm-hid.sock")
        );
        // Windows pipe paths are ignored on macOS.
        cfg.broker_endpoint = Some(r"\\.\pipe\rhm-input-broker".to_string());
        assert_eq!(
            resolve_macos_socket_path(&cfg),
            PathBuf::from(DEFAULT_MACOS_HID_SOCKET)
        );
    }

    #[test]
    fn status_from_macos_probe_respects_preferences() {
        let auto = HidInputConfig::default();
        let ready = status_from_macos_probe(
            &auto,
            MacOsHidProbe::Ready {
                mode: "karabiner_driverkit".to_string(),
                version: Some("0.4.1".to_string()),
            },
        );
        assert!(ready.installed);
        assert!(ready.driver_ready);
        assert_eq!(ready.active_backend, "hid_driver");
        assert!(!ready.elevated_input_allowed);

        let stopped = status_from_macos_probe(
            &auto,
            MacOsHidProbe::DriverInstalledDaemonStopped("daemon stopped".to_string()),
        );
        assert!(stopped.installed);
        assert!(!stopped.driver_ready);
        assert_eq!(stopped.active_backend, "os_api");

        let strict = HidInputConfig {
            preference: InputBackendPreference::HidDriverOnly,
            allow_elevated_input: true,
            broker_endpoint: None,
        };
        let strict_missing = status_from_macos_probe(
            &strict,
            MacOsHidProbe::NotInstalled("not installed".to_string()),
        );
        assert_eq!(strict_missing.active_backend, "unavailable");

        let os_only = HidInputConfig {
            preference: InputBackendPreference::OsApiOnly,
            allow_elevated_input: true,
            broker_endpoint: None,
        };
        let disabled = status_from_macos_probe(
            &os_only,
            MacOsHidProbe::Ready {
                mode: "karabiner_driverkit".to_string(),
                version: None,
            },
        );
        assert!(!disabled.driver_ready);
        assert_eq!(disabled.active_backend, "os_api");
    }
}
