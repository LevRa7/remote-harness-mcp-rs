//! Windows Input Broker service (`rhm-input-broker`) for Remote Harness MCP.
//!
//! Bridges `rhm-core`'s `desktop_input` HID client (`\\.\pipe\rhm-input-broker`)
//! to the optional `rhm-vhid` UMDF2 Virtual HID Framework driver (or an in-memory
//! mock sink in `--mock` mode for local/CI verification).

use std::collections::BTreeSet;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::sync::Arc;
use std::sync::Mutex;

use anyhow::Result;
use clap::Parser;
use rhm_core::hid_input::{
    HidBrokerCommand, HidBrokerResponse, HidMouseButton, DEFAULT_WIN_BROKER_PIPE,
};

/// Service name registered in the Windows Service Control Manager (SCM).
pub const SERVICE_NAME: &str = "RhmInputBroker";

/// Default symbolic link exposed by `drivers/rhm-vhid`.
pub const DEFAULT_VHID_DEVICE_PATH: &str = r"\\.\RhmVhid";

/// Custom IOCTL used to submit raw HID input reports to `rhm-vhid`.
/// CTL_CODE(FILE_DEVICE_UNKNOWN=0x22, 0x801, METHOD_BUFFERED=0, FILE_WRITE_DATA=2)
pub const IOCTL_RHM_VHID_SUBMIT_REPORT: u32 = (0x0022 << 16) | (2 << 14) | (0x801 << 2);

#[derive(Debug, Clone, Parser)]
#[command(
    name = "rhm-input-broker",
    version,
    about = "Privileged HID input broker service for Remote Harness MCP"
)]
struct Cli {
    /// Run in foreground console mode instead of registering with Windows SCM.
    #[arg(long)]
    console: bool,

    /// Use an in-memory mock HID sink (no kernel driver required; for testing).
    #[arg(long)]
    mock: bool,

    /// Override the Named Pipe path (default: \\.\pipe\rhm-input-broker).
    #[arg(long, default_value = DEFAULT_WIN_BROKER_PIPE)]
    pipe: String,

    /// Override the `rhm-vhid` device path (default: \\.\RhmVhid).
    #[arg(long, default_value = DEFAULT_VHID_DEVICE_PATH)]
    device: String,
}

/// Abstract HID output sink (real `rhm-vhid` device or mock).
pub trait HidSink: Send + Sync {
    fn mode(&self) -> &'static str;
    fn is_ready(&self) -> bool;
    fn apply(&self, cmd: &HidBrokerCommand) -> Result<(), String>;
    fn release_all(&self);
}

/// Compact 8-byte absolute mouse HID report (Report ID 1) matching `drivers/rhm-vhid`.
#[repr(C, packed)]
#[derive(Debug, Clone, Copy, Default)]
pub struct VhidMouseReport {
    pub report_id: u8,
    pub buttons: u8,
    pub x: u16,
    pub y: u16,
    pub wheel_v: i8,
    pub wheel_h: i8,
}

/// Compact 9-byte boot keyboard HID report (Report ID 2) matching `drivers/rhm-vhid`.
#[repr(C, packed)]
#[derive(Debug, Clone, Copy, Default)]
pub struct VhidKeyboardReport {
    pub report_id: u8,
    pub modifiers: u8,
    pub reserved: u8,
    pub keys: [u8; 6],
}

/// Tracks active HID state (pointer position, held buttons, held keys) so every
/// report sent to VHF is a complete, consistent HID snapshot.
#[derive(Debug, Default)]
pub struct HidStateTracker {
    pub x: u16,
    pub y: u16,
    pub buttons: u8,
    pub modifiers: u8,
    pub pressed_keys: BTreeSet<u8>,
}

impl HidStateTracker {
    fn button_bit(button: HidMouseButton) -> u8 {
        match button {
            HidMouseButton::Left => 0x01,
            HidMouseButton::Right => 0x02,
            HidMouseButton::Middle => 0x04,
        }
    }

    fn modifier_bit(usage: u8) -> Option<u8> {
        if (0xE0..=0xE7).contains(&usage) {
            Some(1u8 << (usage - 0xE0))
        } else {
            None
        }
    }

    pub fn build_mouse_report(&self, wheel_v: i8, wheel_h: i8) -> VhidMouseReport {
        VhidMouseReport {
            report_id: 1,
            buttons: self.buttons,
            x: self.x,
            y: self.y,
            wheel_v,
            wheel_h,
        }
    }

    pub fn build_keyboard_report(&self) -> VhidKeyboardReport {
        let mut keys = [0u8; 6];
        for (slot, &usage) in keys.iter_mut().zip(self.pressed_keys.iter()) {
            *slot = usage;
        }
        VhidKeyboardReport {
            report_id: 2,
            modifiers: self.modifiers,
            reserved: 0,
            keys,
        }
    }

    pub fn apply(&mut self, cmd: &HidBrokerCommand) {
        match *cmd {
            HidBrokerCommand::Ping => {}
            HidBrokerCommand::MoveAbs { x, y } => {
                self.x = x;
                self.y = y;
            }
            HidBrokerCommand::MouseButton { button, down } => {
                let bit = Self::button_bit(button);
                if down {
                    self.buttons |= bit;
                } else {
                    self.buttons &= !bit;
                }
            }
            HidBrokerCommand::Wheel { .. } => {}
            HidBrokerCommand::Key { usage, down } => {
                if let Some(bit) = Self::modifier_bit(usage) {
                    if down {
                        self.modifiers |= bit;
                    } else {
                        self.modifiers &= !bit;
                    }
                } else if down {
                    if self.pressed_keys.len() < 6 {
                        self.pressed_keys.insert(usage);
                    }
                } else {
                    self.pressed_keys.remove(&usage);
                }
            }
            HidBrokerCommand::ReleaseAll => {
                self.buttons = 0;
                self.modifiers = 0;
                self.pressed_keys.clear();
            }
        }
    }
}

/// In-memory mock HID sink used by `--mock` and integration tests.
#[derive(Default)]
pub struct MockHidSink {
    pub state: Mutex<HidStateTracker>,
    pub log: Mutex<Vec<HidBrokerCommand>>,
}

impl HidSink for MockHidSink {
    fn mode(&self) -> &'static str {
        "mock"
    }

    fn is_ready(&self) -> bool {
        true
    }

    fn apply(&self, cmd: &HidBrokerCommand) -> Result<(), String> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.apply(cmd);
        let mut log = self.log.lock().unwrap_or_else(|e| e.into_inner());
        log.push(cmd.clone());
        Ok(())
    }

    fn release_all(&self) {
        let _ = self.apply(&HidBrokerCommand::ReleaseAll);
    }
}

/// Real Windows `rhm-vhid` UMDF2/VHF device sink.
#[cfg(windows)]
pub struct VhfDeviceSink {
    device_path: String,
    state: Mutex<HidStateTracker>,
}

#[cfg(windows)]
impl VhfDeviceSink {
    pub fn new(device_path: impl Into<String>) -> Self {
        Self {
            device_path: device_path.into(),
            state: Mutex::new(HidStateTracker::default()),
        }
    }

    fn send_ioctl(&self, bytes: &[u8]) -> Result<(), String> {
        use std::ffi::c_void;

        const GENERIC_WRITE: u32 = 0x4000_0000;
        const FILE_SHARE_READ: u32 = 0x0000_0001;
        const FILE_SHARE_WRITE: u32 = 0x0000_0002;
        const OPEN_EXISTING: u32 = 3;
        const INVALID_HANDLE_VALUE: *mut c_void = (-1isize) as *mut c_void;

        #[link(name = "kernel32")]
        extern "system" {
            fn CreateFileW(
                lp_file_name: *const u16,
                dw_desired_access: u32,
                dw_share_mode: u32,
                lp_security_attributes: *mut c_void,
                dw_creation_disposition: u32,
                dw_flags_and_attributes: u32,
                h_template_file: *mut c_void,
            ) -> *mut c_void;
            fn DeviceIoControl(
                h_device: *mut c_void,
                dw_io_control_code: u32,
                lp_in_buffer: *const c_void,
                n_in_buffer_size: u32,
                lp_out_buffer: *mut c_void,
                n_out_buffer_size: u32,
                lp_bytes_returned: *mut u32,
                lp_overlapped: *mut c_void,
            ) -> i32;
            fn CloseHandle(h_object: *mut c_void) -> i32;
            fn GetLastError() -> u32;
        }

        let wide: Vec<u16> = self
            .device_path
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        unsafe {
            let handle = CreateFileW(
                wide.as_ptr(),
                GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null_mut(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            );
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                let err = GetLastError();
                return Err(format!(
                    "rhm-vhid device '{}' unavailable (win32 error {err})",
                    self.device_path
                ));
            }
            let mut returned = 0u32;
            let ok = DeviceIoControl(
                handle,
                IOCTL_RHM_VHID_SUBMIT_REPORT,
                bytes.as_ptr().cast(),
                bytes.len() as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            );
            let err = if ok == 0 { GetLastError() } else { 0 };
            let _ = CloseHandle(handle);
            if ok == 0 {
                return Err(format!(
                    "DeviceIoControl(rhm-vhid) failed: win32 error {err}"
                ));
            }
        }
        Ok(())
    }
}

#[cfg(windows)]
impl HidSink for VhfDeviceSink {
    fn mode(&self) -> &'static str {
        "vhid"
    }

    fn is_ready(&self) -> bool {
        std::path::Path::new(&self.device_path).exists()
    }

    fn apply(&self, cmd: &HidBrokerCommand) -> Result<(), String> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.apply(cmd);
        match *cmd {
            HidBrokerCommand::Ping => Ok(()),
            HidBrokerCommand::MoveAbs { .. } | HidBrokerCommand::MouseButton { .. } => {
                let report = state.build_mouse_report(0, 0);
                let bytes = unsafe {
                    std::slice::from_raw_parts(
                        (&report as *const VhidMouseReport).cast::<u8>(),
                        std::mem::size_of::<VhidMouseReport>(),
                    )
                };
                self.send_ioctl(bytes)
            }
            HidBrokerCommand::Wheel { delta_y, delta_x } => {
                let report = state.build_mouse_report(
                    delta_y.clamp(-127, 127) as i8,
                    delta_x.clamp(-127, 127) as i8,
                );
                let bytes = unsafe {
                    std::slice::from_raw_parts(
                        (&report as *const VhidMouseReport).cast::<u8>(),
                        std::mem::size_of::<VhidMouseReport>(),
                    )
                };
                self.send_ioctl(bytes)
            }
            HidBrokerCommand::Key { .. } => {
                let report = state.build_keyboard_report();
                let bytes = unsafe {
                    std::slice::from_raw_parts(
                        (&report as *const VhidKeyboardReport).cast::<u8>(),
                        std::mem::size_of::<VhidKeyboardReport>(),
                    )
                };
                self.send_ioctl(bytes)
            }
            HidBrokerCommand::ReleaseAll => {
                let mouse = state.build_mouse_report(0, 0);
                let mouse_bytes = unsafe {
                    std::slice::from_raw_parts(
                        (&mouse as *const VhidMouseReport).cast::<u8>(),
                        std::mem::size_of::<VhidMouseReport>(),
                    )
                };
                let _ = self.send_ioctl(mouse_bytes);
                let kbd = state.build_keyboard_report();
                let kbd_bytes = unsafe {
                    std::slice::from_raw_parts(
                        (&kbd as *const VhidKeyboardReport).cast::<u8>(),
                        std::mem::size_of::<VhidKeyboardReport>(),
                    )
                };
                self.send_ioctl(kbd_bytes)
            }
        }
    }

    fn release_all(&self) {
        let _ = self.apply(&HidBrokerCommand::ReleaseAll);
    }
}

/// Dispatch one parsed [`HidBrokerCommand`] against `sink`.
pub fn handle_command(sink: &dyn HidSink, cmd: &HidBrokerCommand) -> HidBrokerResponse {
    match cmd {
        HidBrokerCommand::Ping => HidBrokerResponse {
            ok: true,
            driver_ready: sink.is_ready(),
            version: Some(env!("CARGO_PKG_VERSION").to_string()),
            mode: Some(sink.mode().to_string()),
            error: if sink.is_ready() {
                None
            } else {
                Some("rhm-vhid driver device is not present".to_string())
            },
        },
        other => match sink.apply(other) {
            Ok(()) => HidBrokerResponse {
                ok: true,
                driver_ready: sink.is_ready(),
                version: None,
                mode: Some(sink.mode().to_string()),
                error: None,
            },
            Err(err) => HidBrokerResponse::err(err),
        },
    }
}

#[cfg(windows)]
mod win_pipe_server {
    use super::*;
    use std::ffi::c_void;
    use std::fs::File;
    use std::io::{BufRead, BufReader, Write};
    use std::os::windows::io::{AsRawHandle, FromRawHandle};

    const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
    const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
    const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
    const PIPE_WAIT: u32 = 0x0000_0000;
    const PIPE_REJECT_REMOTE_CLIENTS: u32 = 0x0000_0008;
    const PIPE_UNLIMITED_INSTANCES: u32 = 255;
    const ERROR_PIPE_CONNECTED: u32 = 535;
    const SDDL_REVISION_1: u32 = 1;
    const INVALID_HANDLE_VALUE: *mut c_void = (-1isize) as *mut c_void;

    /// SDDL permitting SYSTEM, Built-in Administrators, and Interactive Users
    /// (excluding network logons and anonymous callers).
    const PIPE_SDDL: &str = "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)";

    #[repr(C)]
    struct SecurityAttributes {
        n_length: u32,
        lp_security_descriptor: *mut c_void,
        b_inherit_handle: i32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateNamedPipeW(
            lp_name: *const u16,
            dw_open_mode: u32,
            dw_pipe_mode: u32,
            n_max_instances: u32,
            n_out_buffer_size: u32,
            n_in_buffer_size: u32,
            n_default_time_out: u32,
            lp_security_attributes: *mut SecurityAttributes,
        ) -> *mut c_void;
        fn ConnectNamedPipe(h_named_pipe: *mut c_void, lp_overlapped: *mut c_void) -> i32;
        fn DisconnectNamedPipe(h_named_pipe: *mut c_void) -> i32;
        fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
        fn GetLastError() -> u32;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
            string_security_descriptor: *const u16,
            string_sd_revision: u32,
            security_descriptor: *mut *mut c_void,
            security_descriptor_size: *mut u32,
        ) -> i32;
    }

    fn wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn serve_pipe_loop(
        pipe_name: &str,
        sink: Arc<dyn HidSink>,
        stop: Arc<AtomicBool>,
    ) -> Result<()> {
        let pipe_w = wide_null(pipe_name);
        let sddl_w = wide_null(PIPE_SDDL);

        while !stop.load(Ordering::Relaxed) {
            let mut sd: *mut c_void = std::ptr::null_mut();
            let sd_ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl_w.as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd,
                    std::ptr::null_mut(),
                )
            };
            let mut sa = SecurityAttributes {
                n_length: std::mem::size_of::<SecurityAttributes>() as u32,
                lp_security_descriptor: if sd_ok != 0 { sd } else { std::ptr::null_mut() },
                b_inherit_handle: 0,
            };

            let handle = unsafe {
                CreateNamedPipeW(
                    pipe_w.as_ptr(),
                    PIPE_ACCESS_DUPLEX,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    PIPE_UNLIMITED_INSTANCES,
                    4096,
                    4096,
                    500,
                    if sd_ok != 0 {
                        &mut sa as *mut SecurityAttributes
                    } else {
                        std::ptr::null_mut()
                    },
                )
            };

            if !sd.is_null() {
                unsafe {
                    let _ = LocalFree(sd);
                }
            }

            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                let err = unsafe { GetLastError() };
                anyhow::bail!("CreateNamedPipeW('{pipe_name}') failed with win32 error {err}");
            }

            let connected = unsafe { ConnectNamedPipe(handle, std::ptr::null_mut()) };
            if connected == 0 && unsafe { GetLastError() } != ERROR_PIPE_CONNECTED {
                let _file = unsafe { File::from_raw_handle(handle.cast()) };
                continue;
            }

            if stop.load(Ordering::Relaxed) {
                unsafe {
                    let _ = DisconnectNamedPipe(handle);
                }
                let _file = unsafe { File::from_raw_handle(handle.cast()) };
                break;
            }

            let sink_clone = Arc::clone(&sink);
            let file = unsafe { File::from_raw_handle(handle.cast()) };
            std::thread::spawn(move || {
                let raw_handle = file.as_raw_handle().cast::<c_void>();
                let Ok(mut writer) = file.try_clone() else {
                    return;
                };
                let mut reader = BufReader::new(file);
                let mut line = String::new();
                let mut touched_input = false;

                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let trimmed = line.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            let resp = match serde_json::from_str::<HidBrokerCommand>(trimmed) {
                                Ok(cmd) => {
                                    if !matches!(cmd, HidBrokerCommand::Ping) {
                                        touched_input = true;
                                    }
                                    handle_command(sink_clone.as_ref(), &cmd)
                                }
                                Err(err) => {
                                    HidBrokerResponse::err(format!("invalid command: {err}"))
                                }
                            };
                            if let Ok(mut out) = serde_json::to_string(&resp) {
                                out.push('\n');
                                if writer.write_all(out.as_bytes()).is_err()
                                    || writer.flush().is_err()
                                {
                                    break;
                                }
                            }
                        }
                    }
                }

                // Fail-safe watchdog: never leave keys/buttons stuck if a client disconnects.
                if touched_input {
                    sink_clone.release_all();
                }
                unsafe {
                    let _ = DisconnectNamedPipe(raw_handle);
                }
            });
        }
        Ok(())
    }
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let cli = Cli::parse();

    #[cfg(windows)]
    {
        let sink: Arc<dyn HidSink> = if cli.mock {
            Arc::new(MockHidSink::default())
        } else {
            Arc::new(VhfDeviceSink::new(&cli.device))
        };
        let stop = Arc::new(AtomicBool::new(false));
        tracing::info!(
            pipe = %cli.pipe,
            mode = sink.mode(),
            ready = sink.is_ready(),
            console = cli.console,
            "rhm-input-broker starting"
        );
        win_pipe_server::serve_pipe_loop(&cli.pipe, sink, stop)
    }

    #[cfg(not(windows))]
    {
        let _ = cli;
        anyhow::bail!("rhm-input-broker is a Windows-only service")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracker_updates_mouse_keyboard_and_releases_all() {
        let mut tracker = HidStateTracker::default();
        tracker.apply(&HidBrokerCommand::MoveAbs { x: 1000, y: 2000 });
        tracker.apply(&HidBrokerCommand::MouseButton {
            button: HidMouseButton::Left,
            down: true,
        });
        tracker.apply(&HidBrokerCommand::Key {
            usage: 0xE1, // Left Shift
            down: true,
        });
        tracker.apply(&HidBrokerCommand::Key {
            usage: 0x04, // 'a'
            down: true,
        });

        let m = tracker.build_mouse_report(0, 0);
        assert_eq!(m.report_id, 1);
        assert_eq!(m.buttons, 0x01);
        assert_eq!({ m.x }, 1000);
        assert_eq!({ m.y }, 2000);

        let k = tracker.build_keyboard_report();
        assert_eq!(k.report_id, 2);
        assert_eq!(k.modifiers, 0x02);
        assert_eq!(k.keys[0], 0x04);

        tracker.apply(&HidBrokerCommand::ReleaseAll);
        assert_eq!(tracker.buttons, 0);
        assert_eq!(tracker.modifiers, 0);
        assert!(tracker.pressed_keys.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn named_pipe_end_to_end_with_rhm_core_client() {
        use rhm_core::hid_input::{HidTransport, WinNamedPipeTransport};

        let pipe_name = format!(r"\\.\pipe\rhm-input-broker-test-{}", std::process::id());
        let sink = Arc::new(MockHidSink::default());
        let stop = Arc::new(AtomicBool::new(false));

        let pipe_clone = pipe_name.clone();
        let sink_clone: Arc<dyn HidSink> = sink.clone();
        let stop_clone = Arc::clone(&stop);
        let server_thread = std::thread::spawn(move || {
            let _ = win_pipe_server::serve_pipe_loop(&pipe_clone, sink_clone, stop_clone);
        });

        // Give server a brief moment to create the pipe.
        std::thread::sleep(std::time::Duration::from_millis(80));

        let client = WinNamedPipeTransport::new(&pipe_name);
        let ping = client.send(&HidBrokerCommand::Ping).expect("ping failed");
        assert!(ping.ok);
        assert!(ping.driver_ready);
        assert_eq!(ping.mode.as_deref(), Some("mock"));

        let mv = client
            .send(&HidBrokerCommand::MoveAbs { x: 16384, y: 8192 })
            .expect("move failed");
        assert!(mv.ok);

        let key_down = client
            .send(&HidBrokerCommand::Key {
                usage: 0x28,
                down: true,
            })
            .expect("key failed");
        assert!(key_down.ok);

        stop.store(true, Ordering::SeqCst);
        // Send one final ping to unblock ConnectNamedPipe cleanly.
        let _ = client.send(&HidBrokerCommand::Ping);
        let _ = server_thread.join();

        let log = sink.log.lock().unwrap();
        assert!(log
            .iter()
            .any(|c| matches!(c, HidBrokerCommand::MoveAbs { x: 16384, y: 8192 })));
        assert!(log.iter().any(|c| matches!(
            c,
            HidBrokerCommand::Key {
                usage: 0x28,
                down: true
            }
        )));
    }
}
