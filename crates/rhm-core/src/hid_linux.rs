//! Linux `/dev/uinput` virtual HID peripheral backend (Phase 9.6).
//!
//! Creates a virtual composite pointer + keyboard device through the built-in
//! Linux kernel `uinput` interface (`EV_ABS` 0..=32767 absolute pointer,
//! `EV_REL` scroll wheel, `EV_KEY` buttons and keyboard keys).
//!
//! No out-of-tree kernel module is required — users opt in by installing the
//! `99-rhm-uinput.rules` udev rule and joining the `rhm-input` group (via
//! `scripts/install-linux-hid.sh --install` or `./install.sh --install-hid-driver`).

use std::path::{Path, PathBuf};

use crate::hid_input::{
    HidBrokerCommand, HidDriverStatus, HidInputConfig, HidMouseButton, InputBackendPreference,
    HID_ABS_MAX,
};
#[cfg(target_os = "linux")]
use crate::hid_input::{HidBrokerResponse, HidTransport};

/// Default Linux uinput control device path.
pub const DEFAULT_UINPUT_PATH: &str = "/dev/uinput";

/// Environment variable overriding `/dev/uinput` path (useful in tests/containers).
pub const ENV_UINPUT_DEVICE: &str = "RHM_UINPUT_DEVICE";

// Linux input-event-codes.h constants
pub const EV_SYN: u16 = 0x00;
pub const EV_KEY: u16 = 0x01;
pub const EV_REL: u16 = 0x02;
pub const EV_ABS: u16 = 0x03;

pub const SYN_REPORT: u16 = 0x00;

pub const ABS_X: u16 = 0x00;
pub const ABS_Y: u16 = 0x01;

pub const REL_HWHEEL: u16 = 0x06;
pub const REL_WHEEL: u16 = 0x08;

pub const BTN_LEFT: u16 = 0x110;
pub const BTN_RIGHT: u16 = 0x111;
pub const BTN_MIDDLE: u16 = 0x112;

/// Resolve the configured `/dev/uinput` path (checking `config.broker_endpoint`
/// and `RHM_UINPUT_DEVICE` before falling back to `/dev/uinput`).
pub fn resolve_uinput_path(config: &HidInputConfig) -> PathBuf {
    if let Ok(raw) = std::env::var(ENV_UINPUT_DEVICE) {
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
    PathBuf::from(DEFAULT_UINPUT_PATH)
}

/// Map a [`HidMouseButton`] to its Linux `BTN_*` event code.
pub fn mouse_button_to_linux_code(button: HidMouseButton) -> u16 {
    match button {
        HidMouseButton::Left => BTN_LEFT,
        HidMouseButton::Right => BTN_RIGHT,
        HidMouseButton::Middle => BTN_MIDDLE,
    }
}

/// Map a USB HID Usage Page `0x07` key usage ID to a Linux `input-event-codes.h`
/// `KEY_*` scancode.
pub fn hid_usage_to_linux_keycode(usage: u8) -> Option<u16> {
    let code = match usage {
        // Letters A..Z (0x04..=0x1D)
        0x04 => 30, // KEY_A
        0x05 => 48, // KEY_B
        0x06 => 46, // KEY_C
        0x07 => 32, // KEY_D
        0x08 => 18, // KEY_E
        0x09 => 33, // KEY_F
        0x0A => 34, // KEY_G
        0x0B => 35, // KEY_H
        0x0C => 23, // KEY_I
        0x0D => 36, // KEY_J
        0x0E => 37, // KEY_K
        0x0F => 38, // KEY_L
        0x10 => 50, // KEY_M
        0x11 => 49, // KEY_N
        0x12 => 24, // KEY_O
        0x13 => 25, // KEY_P
        0x14 => 16, // KEY_Q
        0x15 => 19, // KEY_R
        0x16 => 31, // KEY_S
        0x17 => 20, // KEY_T
        0x18 => 22, // KEY_U
        0x19 => 47, // KEY_V
        0x1A => 17, // KEY_W
        0x1B => 45, // KEY_X
        0x1C => 21, // KEY_Y
        0x1D => 44, // KEY_Z
        // Digits 1..=9, 0 (0x1E..=0x27)
        0x1E => 2,  // KEY_1
        0x1F => 3,  // KEY_2
        0x20 => 4,  // KEY_3
        0x21 => 5,  // KEY_4
        0x22 => 6,  // KEY_5
        0x23 => 7,  // KEY_6
        0x24 => 8,  // KEY_7
        0x25 => 9,  // KEY_8
        0x26 => 10, // KEY_9
        0x27 => 11, // KEY_0
        // Control & whitespace
        0x28 => 28, // KEY_ENTER
        0x29 => 1,  // KEY_ESC
        0x2A => 14, // KEY_BACKSPACE
        0x2B => 15, // KEY_TAB
        0x2C => 57, // KEY_SPACE
        // Punctuation (US layout)
        0x2D => 12, // KEY_MINUS
        0x2E => 13, // KEY_EQUAL
        0x2F => 26, // KEY_LEFTBRACE
        0x30 => 27, // KEY_RIGHTBRACE
        0x31 => 43, // KEY_BACKSLASH
        0x33 => 39, // KEY_SEMICOLON
        0x34 => 40, // KEY_APOSTROPHE
        0x35 => 41, // KEY_GRAVE
        0x36 => 51, // KEY_COMMA
        0x37 => 52, // KEY_DOT
        0x38 => 53, // KEY_SLASH
        0x39 => 58, // KEY_CAPSLOCK
        // Function keys F1..=F12
        0x3A => 59, // KEY_F1
        0x3B => 60, // KEY_F2
        0x3C => 61, // KEY_F3
        0x3D => 62, // KEY_F4
        0x3E => 63, // KEY_F5
        0x3F => 64, // KEY_F6
        0x40 => 65, // KEY_F7
        0x41 => 66, // KEY_F8
        0x42 => 67, // KEY_F9
        0x43 => 68, // KEY_F10
        0x44 => 87, // KEY_F11
        0x45 => 88, // KEY_F12
        // Navigation cluster
        0x46 => 99,  // KEY_SYSRQ (PrintScreen)
        0x47 => 70,  // KEY_SCROLLLOCK
        0x48 => 119, // KEY_PAUSE
        0x49 => 110, // KEY_INSERT
        0x4A => 102, // KEY_HOME
        0x4B => 104, // KEY_PAGEUP
        0x4C => 111, // KEY_DELETE
        0x4D => 107, // KEY_END
        0x4E => 109, // KEY_PAGEDOWN
        0x4F => 106, // KEY_RIGHT
        0x50 => 105, // KEY_LEFT
        0x51 => 108, // KEY_DOWN
        0x52 => 103, // KEY_UP
        0x53 => 69,  // KEY_NUMLOCK
        0x65 => 139, // KEY_MENU
        // Modifiers (0xE0..=0xE7)
        0xE0 => 29,  // KEY_LEFTCTRL
        0xE1 => 42,  // KEY_LEFTSHIFT
        0xE2 => 56,  // KEY_LEFTALT
        0xE3 => 125, // KEY_LEFTMETA
        0xE4 => 97,  // KEY_RIGHTCTRL
        0xE5 => 54,  // KEY_RIGHTSHIFT
        0xE6 => 100, // KEY_RIGHTALT
        0xE7 => 126, // KEY_RIGHTMETA
        _ => return None,
    };
    Some(code)
}

/// Map a printable ASCII character to `(usb_hid_usage, needs_shift)` using the
/// standard US QWERTY layout.
pub fn ascii_char_to_hid_usage(ch: char) -> Option<(u8, bool)> {
    let pair = match ch {
        'a'..='z' => ((ch as u8 - b'a') + 0x04, false),
        'A'..='Z' => ((ch as u8 - b'A') + 0x04, true),
        '1'..='9' => ((ch as u8 - b'1') + 0x1E, false),
        '0' => (0x27, false),
        '!' => (0x1E, true),
        '@' => (0x1F, true),
        '#' => (0x20, true),
        '$' => (0x21, true),
        '%' => (0x22, true),
        '^' => (0x23, true),
        '&' => (0x24, true),
        '*' => (0x25, true),
        '(' => (0x26, true),
        ')' => (0x27, true),
        '\n' | '\r' => (0x28, false),
        '\t' => (0x2B, false),
        ' ' => (0x2C, false),
        '-' => (0x2D, false),
        '_' => (0x2D, true),
        '=' => (0x2E, false),
        '+' => (0x2E, true),
        '[' => (0x2F, false),
        '{' => (0x2F, true),
        ']' => (0x30, false),
        '}' => (0x30, true),
        '\\' => (0x31, false),
        '|' => (0x31, true),
        ';' => (0x33, false),
        ':' => (0x33, true),
        '\'' => (0x34, false),
        '"' => (0x34, true),
        '`' => (0x35, false),
        '~' => (0x35, true),
        ',' => (0x36, false),
        '<' => (0x36, true),
        '.' => (0x37, false),
        '>' => (0x37, true),
        '/' => (0x38, false),
        '?' => (0x38, true),
        _ => return None,
    };
    Some(pair)
}

/// Map a canonical key name (as passed to `desktop_input` `key_press`) to a
/// USB HID Usage Page `0x07` code.
pub fn key_name_to_hid_usage(name: &str) -> Option<u8> {
    let lower = name.trim().to_ascii_lowercase();
    if lower.len() == 1 {
        let ch = lower.chars().next()?;
        return ascii_char_to_hid_usage(ch).map(|(u, _)| u);
    }
    let usage = match lower.as_str() {
        "enter" | "return" => 0x28,
        "esc" | "escape" => 0x29,
        "backspace" | "bksp" => 0x2A,
        "tab" => 0x2B,
        "space" | "spacebar" => 0x2C,
        "capslock" | "caps_lock" => 0x39,
        "f1" => 0x3A,
        "f2" => 0x3B,
        "f3" => 0x3C,
        "f4" => 0x3D,
        "f5" => 0x3E,
        "f6" => 0x3F,
        "f7" => 0x40,
        "f8" => 0x41,
        "f9" => 0x42,
        "f10" => 0x43,
        "f11" => 0x44,
        "f12" => 0x45,
        "printscreen" | "print_screen" | "prtsc" => 0x46,
        "scrolllock" | "scroll_lock" => 0x47,
        "pause" => 0x48,
        "insert" | "ins" => 0x49,
        "home" => 0x4A,
        "pageup" | "page_up" | "pgup" => 0x4B,
        "delete" | "del" => 0x4C,
        "end" => 0x4D,
        "pagedown" | "page_down" | "pgdn" => 0x4E,
        "right" | "arrowright" => 0x4F,
        "left" | "arrowleft" => 0x50,
        "down" | "arrowdown" => 0x51,
        "up" | "arrowup" => 0x52,
        "numlock" | "num_lock" => 0x53,
        "menu" | "apps" => 0x65,
        "ctrl" | "control" | "lctrl" | "leftctrl" | "control_l" => 0xE0,
        "shift" | "lshift" | "leftshift" | "shift_l" => 0xE1,
        "alt" | "lalt" | "leftalt" | "alt_l" => 0xE2,
        "win" | "super" | "meta" | "cmd" | "command" | "lwin" | "super_l" => 0xE3,
        "rctrl" | "rightctrl" | "control_r" => 0xE4,
        "rshift" | "rightshift" | "shift_r" => 0xE5,
        "ralt" | "rightalt" | "alt_r" | "altgr" => 0xE6,
        "rwin" | "rsuper" | "rmeta" | "super_r" => 0xE7,
        _ => return None,
    };
    Some(usage)
}

/// Platform-neutral representation of a single Linux `evdev` event (`type`, `code`, `value`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvdevEvent {
    pub event_type: u16,
    pub code: u16,
    pub value: i32,
}

impl EvdevEvent {
    pub const fn new(event_type: u16, code: u16, value: i32) -> Self {
        Self {
            event_type,
            code,
            value,
        }
    }

    pub const fn syn_report() -> Self {
        Self::new(EV_SYN, SYN_REPORT, 0)
    }
}

/// Translate a [`HidBrokerCommand`] into the sequence of Linux `evdev` events
/// to emit (ending with `SYN_REPORT`).
pub fn command_to_evdev_events(command: &HidBrokerCommand) -> Result<Vec<EvdevEvent>, String> {
    match command {
        HidBrokerCommand::Ping => Ok(Vec::new()),
        HidBrokerCommand::MoveAbs { x, y } => {
            let cx = (*x).min(HID_ABS_MAX) as i32;
            let cy = (*y).min(HID_ABS_MAX) as i32;
            Ok(vec![
                EvdevEvent::new(EV_ABS, ABS_X, cx),
                EvdevEvent::new(EV_ABS, ABS_Y, cy),
                EvdevEvent::syn_report(),
            ])
        }
        HidBrokerCommand::MouseButton { button, down } => Ok(vec![
            EvdevEvent::new(
                EV_KEY,
                mouse_button_to_linux_code(*button),
                if *down { 1 } else { 0 },
            ),
            EvdevEvent::syn_report(),
        ]),
        HidBrokerCommand::Wheel { delta_y, delta_x } => {
            let mut events = Vec::with_capacity(3);
            if *delta_y != 0 {
                events.push(EvdevEvent::new(EV_REL, REL_WHEEL, i32::from(*delta_y)));
            }
            if *delta_x != 0 {
                events.push(EvdevEvent::new(EV_REL, REL_HWHEEL, i32::from(*delta_x)));
            }
            if !events.is_empty() {
                events.push(EvdevEvent::syn_report());
            }
            Ok(events)
        }
        HidBrokerCommand::Key { usage, down } => {
            let code = hid_usage_to_linux_keycode(*usage).ok_or_else(|| {
                format!("unsupported USB HID usage 0x{usage:02x} for Linux uinput")
            })?;
            Ok(vec![
                EvdevEvent::new(EV_KEY, code, if *down { 1 } else { 0 }),
                EvdevEvent::syn_report(),
            ])
        }
        HidBrokerCommand::ReleaseAll => Ok(Vec::new()),
    }
}

/// Classification of `/dev/uinput` readiness for status reporting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UinputProbe {
    Ready,
    PermissionDenied(String),
    Missing(String),
    Error(String),
}

/// Build a [`HidDriverStatus`] from a [`UinputProbe`] outcome and active config.
pub fn status_from_uinput_probe(config: &HidInputConfig, probe: UinputProbe) -> HidDriverStatus {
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
            broker_mode: Some("uinput".to_string()),
            detail: Some("HID backend disabled by preference (os_api_only)".to_string()),
        };
    }

    match probe {
        UinputProbe::Ready => HidDriverStatus {
            platform,
            preference,
            installed: true,
            broker_reachable: true,
            driver_ready: true,
            active_backend: "hid_driver".to_string(),
            elevated_input_allowed: config.allow_elevated_input,
            broker_version: Some(env!("CARGO_PKG_VERSION").to_string()),
            broker_mode: Some("uinput".to_string()),
            detail: None,
        },
        UinputProbe::PermissionDenied(msg) => HidDriverStatus {
            platform,
            preference,
            installed: true,
            broker_reachable: false,
            driver_ready: false,
            active_backend: if config.preference == InputBackendPreference::HidDriverOnly {
                "unavailable".to_string()
            } else {
                "os_api".to_string()
            },
            elevated_input_allowed: false,
            broker_version: None,
            broker_mode: Some("uinput".to_string()),
            detail: Some(msg),
        },
        UinputProbe::Missing(msg) | UinputProbe::Error(msg) => HidDriverStatus {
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
            broker_mode: Some("uinput".to_string()),
            detail: Some(msg),
        },
    }
}

/// Probe `/dev/uinput` availability on Linux (or return a clear status on other OSes).
pub fn probe_linux_uinput_status(config: &HidInputConfig) -> HidDriverStatus {
    let path = resolve_uinput_path(config);
    let probe = probe_uinput_path(&path);
    status_from_uinput_probe(config, probe)
}

fn probe_uinput_path(path: &Path) -> UinputProbe {
    if !path.exists() {
        return UinputProbe::Missing(format!(
            "{} not found (load kernel module: sudo modprobe uinput, or run ./install.sh --install-hid-driver)",
            path.display()
        ));
    }
    match std::fs::OpenOptions::new().read(true).write(true).open(path) {
        Ok(_) => UinputProbe::Ready,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => UinputProbe::PermissionDenied(
            format!(
                "permission denied opening {} (run sudo /usr/share/remote-harness-mcp/hid/install-linux-hid.sh --install or ./install.sh --install-hid-driver and re-login to join the rhm-input group)",
                path.display()
            ),
        ),
        Err(e) => UinputProbe::Error(format!("cannot open {}: {e}", path.display())),
    }
}

// ---------------------------------------------------------------------------
// Linux /dev/uinput native transport
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod native {
    use super::*;
    use std::collections::HashSet;
    use std::ffi::{c_int, c_long, c_ulong};
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::sync::{Mutex, OnceLock};

    const BUS_USB: u16 = 0x03;

    // Linux uinput ioctl numbers (identical on x86_64 and aarch64).
    const UI_DEV_CREATE: c_ulong = 0x5501;
    const UI_DEV_DESTROY: c_ulong = 0x5502;
    const UI_DEV_SETUP: c_ulong = 0x405c_5503;
    const UI_ABS_SETUP: c_ulong = 0x401c_5504;
    const UI_SET_EVBIT: c_ulong = 0x4004_5564;
    const UI_SET_KEYBIT: c_ulong = 0x4004_5565;
    const UI_SET_RELBIT: c_ulong = 0x4004_5566;
    const UI_SET_ABSBIT: c_ulong = 0x4004_5567;

    #[repr(C)]
    struct InputId {
        bustype: u16,
        vendor: u16,
        product: u16,
        version: u16,
    }

    #[repr(C)]
    struct UinputSetup {
        id: InputId,
        name: [u8; 80],
        ff_effects_max: u32,
    }

    #[repr(C)]
    struct InputAbsinfo {
        value: i32,
        minimum: i32,
        maximum: i32,
        fuzz: i32,
        flat: i32,
        resolution: i32,
    }

    #[repr(C)]
    struct UinputAbsSetup {
        code: u16,
        _pad: u16,
        absinfo: InputAbsinfo,
    }

    #[repr(C)]
    struct RawInputEvent {
        tv_sec: c_long,
        tv_usec: c_long,
        type_: u16,
        code: u16,
        value: i32,
    }

    const _: () = assert!(std::mem::size_of::<UinputSetup>() == 92);
    const _: () = assert!(std::mem::size_of::<UinputAbsSetup>() == 28);

    extern "C" {
        fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    }

    fn ioctl_int(fd: c_int, req: c_ulong, val: c_int) -> Result<(), String> {
        let rc = unsafe { ioctl(fd, req, val) };
        if rc < 0 {
            Err(format!(
                "uinput ioctl 0x{req:x}({val}) failed: {}",
                std::io::Error::last_os_error()
            ))
        } else {
            Ok(())
        }
    }

    struct UinputDevice {
        file: File,
        pressed_keys: HashSet<u16>,
    }

    impl UinputDevice {
        fn create(path: &Path) -> Result<Self, String> {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .map_err(|e| format!("failed to open {}: {e}", path.display()))?;
            let fd = file.as_raw_fd();

            // Enable event types: SYN, KEY, REL, ABS
            ioctl_int(fd, UI_SET_EVBIT, i32::from(EV_SYN))?;
            ioctl_int(fd, UI_SET_EVBIT, i32::from(EV_KEY))?;
            ioctl_int(fd, UI_SET_EVBIT, i32::from(EV_REL))?;
            ioctl_int(fd, UI_SET_EVBIT, i32::from(EV_ABS))?;

            // Mouse buttons
            ioctl_int(fd, UI_SET_KEYBIT, i32::from(BTN_LEFT))?;
            ioctl_int(fd, UI_SET_KEYBIT, i32::from(BTN_RIGHT))?;
            ioctl_int(fd, UI_SET_KEYBIT, i32::from(BTN_MIDDLE))?;

            // Keyboard keys (register every key we can map from USB HID Page 0x07)
            for usage in 0x04u8..=0xE7u8 {
                if let Some(code) = hid_usage_to_linux_keycode(usage) {
                    ioctl_int(fd, UI_SET_KEYBIT, i32::from(code))?;
                }
            }

            // Relative wheels
            ioctl_int(fd, UI_SET_RELBIT, i32::from(REL_WHEEL))?;
            ioctl_int(fd, UI_SET_RELBIT, i32::from(REL_HWHEEL))?;

            // Absolute axes 0..=32767
            ioctl_int(fd, UI_SET_ABSBIT, i32::from(ABS_X))?;
            ioctl_int(fd, UI_SET_ABSBIT, i32::from(ABS_Y))?;
            for axis in [ABS_X, ABS_Y] {
                let abs_setup = UinputAbsSetup {
                    code: axis,
                    _pad: 0,
                    absinfo: InputAbsinfo {
                        value: 0,
                        minimum: 0,
                        maximum: i32::from(HID_ABS_MAX),
                        fuzz: 0,
                        flat: 0,
                        resolution: 0,
                    },
                };
                let rc = unsafe { ioctl(fd, UI_ABS_SETUP, &abs_setup as *const UinputAbsSetup) };
                if rc < 0 {
                    return Err(format!(
                        "UI_ABS_SETUP({axis}) failed: {}",
                        std::io::Error::last_os_error()
                    ));
                }
            }

            let mut name = [0u8; 80];
            let label = b"Remote Harness MCP Virtual HID";
            name[..label.len()].copy_from_slice(label);
            let setup = UinputSetup {
                id: InputId {
                    bustype: BUS_USB,
                    vendor: 0x1D6B, // Linux Foundation virtual device range
                    product: 0x5248,
                    version: 1,
                },
                name,
                ff_effects_max: 0,
            };
            let rc = unsafe { ioctl(fd, UI_DEV_SETUP, &setup as *const UinputSetup) };
            if rc < 0 {
                return Err(format!(
                    "UI_DEV_SETUP failed: {}",
                    std::io::Error::last_os_error()
                ));
            }

            let rc = unsafe { ioctl(fd, UI_DEV_CREATE) };
            if rc < 0 {
                return Err(format!(
                    "UI_DEV_CREATE failed: {}",
                    std::io::Error::last_os_error()
                ));
            }

            // Brief settle pause so udev/Xorg/Wayland attaches the new input node.
            std::thread::sleep(std::time::Duration::from_millis(80));

            Ok(Self {
                file,
                pressed_keys: HashSet::new(),
            })
        }

        fn emit(&mut self, events: &[EvdevEvent]) -> Result<(), String> {
            for ev in events {
                let raw = RawInputEvent {
                    tv_sec: 0,
                    tv_usec: 0,
                    type_: ev.event_type,
                    code: ev.code,
                    value: ev.value,
                };
                let bytes = unsafe {
                    std::slice::from_raw_parts(
                        (&raw as *const RawInputEvent).cast::<u8>(),
                        std::mem::size_of::<RawInputEvent>(),
                    )
                };
                self.file
                    .write_all(bytes)
                    .map_err(|e| format!("uinput write failed: {e}"))?;
            }
            Ok(())
        }

        fn release_all(&mut self) -> Result<(), String> {
            if self.pressed_keys.is_empty() {
                return Ok(());
            }
            let held: Vec<u16> = self.pressed_keys.drain().collect();
            let mut events: Vec<EvdevEvent> = held
                .into_iter()
                .map(|code| EvdevEvent::new(EV_KEY, code, 0))
                .collect();
            events.push(EvdevEvent::syn_report());
            self.emit(&events)
        }
    }

    impl Drop for UinputDevice {
        fn drop(&mut self) {
            let _ = self.release_all();
            let _ = unsafe { ioctl(self.file.as_raw_fd(), UI_DEV_DESTROY) };
        }
    }

    struct SharedUinputState {
        path: PathBuf,
        device: Option<UinputDevice>,
    }

    static SHARED_UINPUT: OnceLock<Mutex<SharedUinputState>> = OnceLock::new();

    fn shared_state(path: &Path) -> &'static Mutex<SharedUinputState> {
        SHARED_UINPUT.get_or_init(|| {
            Mutex::new(SharedUinputState {
                path: path.to_path_buf(),
                device: None,
            })
        })
    }

    /// Persistent Linux `/dev/uinput` transport implementing [`HidTransport`].
    pub struct LinuxUinputTransport {
        path: PathBuf,
    }

    impl LinuxUinputTransport {
        pub fn new(path: impl Into<PathBuf>) -> Self {
            Self { path: path.into() }
        }

        pub fn from_active_config() -> Self {
            let cfg = crate::hid_input::active_hid_config();
            Self::new(resolve_uinput_path(&cfg))
        }
    }

    impl HidTransport for LinuxUinputTransport {
        fn send(&self, command: &HidBrokerCommand) -> Result<HidBrokerResponse, String> {
            if matches!(command, HidBrokerCommand::Ping) {
                return match probe_uinput_path(&self.path) {
                    UinputProbe::Ready => Ok(HidBrokerResponse {
                        ok: true,
                        driver_ready: true,
                        version: Some(env!("CARGO_PKG_VERSION").to_string()),
                        mode: Some("uinput".to_string()),
                        error: None,
                    }),
                    UinputProbe::PermissionDenied(msg)
                    | UinputProbe::Missing(msg)
                    | UinputProbe::Error(msg) => Err(msg),
                };
            }

            let mutex = shared_state(&self.path);
            let mut guard = mutex.lock().unwrap_or_else(|e| e.into_inner());

            if matches!(command, HidBrokerCommand::ReleaseAll) {
                if let Some(dev) = guard.device.as_mut() {
                    dev.release_all()?;
                }
                return Ok(HidBrokerResponse::ok_ack());
            }

            if guard.path != self.path {
                guard.device = None;
                guard.path = self.path.clone();
            }
            if guard.device.is_none() {
                guard.device = Some(UinputDevice::create(&self.path)?);
            }

            let events = command_to_evdev_events(command)?;
            let dev = guard.device.as_mut().expect("uinput device initialized");
            dev.emit(&events)?;

            match command {
                HidBrokerCommand::MouseButton { button, down } => {
                    let code = mouse_button_to_linux_code(*button);
                    if *down {
                        dev.pressed_keys.insert(code);
                    } else {
                        dev.pressed_keys.remove(&code);
                    }
                }
                HidBrokerCommand::Key { usage, down } => {
                    if let Some(code) = hid_usage_to_linux_keycode(*usage) {
                        if *down {
                            dev.pressed_keys.insert(code);
                        } else {
                            dev.pressed_keys.remove(&code);
                        }
                    }
                }
                _ => {}
            }

            Ok(HidBrokerResponse::ok_ack())
        }
    }
}

#[cfg(target_os = "linux")]
pub use native::LinuxUinputTransport;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hid_usage_maps_letters_digits_modifiers_and_nav() {
        assert_eq!(hid_usage_to_linux_keycode(0x04), Some(30)); // A
        assert_eq!(hid_usage_to_linux_keycode(0x1D), Some(44)); // Z
        assert_eq!(hid_usage_to_linux_keycode(0x1E), Some(2)); // 1
        assert_eq!(hid_usage_to_linux_keycode(0x27), Some(11)); // 0
        assert_eq!(hid_usage_to_linux_keycode(0x28), Some(28)); // Enter
        assert_eq!(hid_usage_to_linux_keycode(0x29), Some(1)); // Esc
        assert_eq!(hid_usage_to_linux_keycode(0x3A), Some(59)); // F1
        assert_eq!(hid_usage_to_linux_keycode(0x45), Some(88)); // F12
        assert_eq!(hid_usage_to_linux_keycode(0xE0), Some(29)); // LCtrl
        assert_eq!(hid_usage_to_linux_keycode(0xE1), Some(42)); // LShift
        assert_eq!(hid_usage_to_linux_keycode(0xE3), Some(125)); // LMeta
        assert_eq!(hid_usage_to_linux_keycode(0xFF), None);
    }

    #[test]
    fn ascii_and_key_names_map_cleanly() {
        assert_eq!(ascii_char_to_hid_usage('a'), Some((0x04, false)));
        assert_eq!(ascii_char_to_hid_usage('A'), Some((0x04, true)));
        assert_eq!(ascii_char_to_hid_usage('!'), Some((0x1E, true)));
        assert_eq!(ascii_char_to_hid_usage(' '), Some((0x2C, false)));
        assert_eq!(key_name_to_hid_usage("Enter"), Some(0x28));
        assert_eq!(key_name_to_hid_usage("ctrl"), Some(0xE0));
        assert_eq!(key_name_to_hid_usage("Super"), Some(0xE3));
        assert_eq!(key_name_to_hid_usage("unknown_key_xyz"), None);
    }

    #[test]
    fn command_to_evdev_events_encodes_abs_button_wheel_and_key() {
        let mv = command_to_evdev_events(&HidBrokerCommand::MoveAbs { x: 40_000, y: 1234 })
            .expect("move_abs");
        assert_eq!(
            mv,
            vec![
                EvdevEvent::new(EV_ABS, ABS_X, i32::from(HID_ABS_MAX)),
                EvdevEvent::new(EV_ABS, ABS_Y, 1234),
                EvdevEvent::syn_report(),
            ]
        );

        let btn = command_to_evdev_events(&HidBrokerCommand::MouseButton {
            button: HidMouseButton::Right,
            down: true,
        })
        .expect("mouse_btn");
        assert_eq!(
            btn,
            vec![
                EvdevEvent::new(EV_KEY, BTN_RIGHT, 1),
                EvdevEvent::syn_report(),
            ]
        );

        let wh = command_to_evdev_events(&HidBrokerCommand::Wheel {
            delta_y: -3,
            delta_x: 1,
        })
        .expect("wheel");
        assert_eq!(
            wh,
            vec![
                EvdevEvent::new(EV_REL, REL_WHEEL, -3),
                EvdevEvent::new(EV_REL, REL_HWHEEL, 1),
                EvdevEvent::syn_report(),
            ]
        );

        let key = command_to_evdev_events(&HidBrokerCommand::Key {
            usage: 0x28,
            down: true,
        })
        .expect("key");
        assert_eq!(
            key,
            vec![EvdevEvent::new(EV_KEY, 28, 1), EvdevEvent::syn_report()]
        );
    }

    #[test]
    fn status_from_uinput_probe_respects_preferences() {
        let auto = HidInputConfig::default();
        let ready = status_from_uinput_probe(&auto, UinputProbe::Ready);
        assert!(ready.driver_ready);
        assert_eq!(ready.active_backend, "hid_driver");
        assert!(!ready.elevated_input_allowed);

        let denied =
            status_from_uinput_probe(&auto, UinputProbe::PermissionDenied("no perms".to_string()));
        assert!(denied.installed);
        assert!(!denied.driver_ready);
        assert_eq!(denied.active_backend, "os_api");

        let strict = HidInputConfig {
            preference: InputBackendPreference::HidDriverOnly,
            allow_elevated_input: true,
            broker_endpoint: None,
        };
        let strict_missing =
            status_from_uinput_probe(&strict, UinputProbe::Missing("missing".to_string()));
        assert_eq!(strict_missing.active_backend, "unavailable");

        let os_only = HidInputConfig {
            preference: InputBackendPreference::OsApiOnly,
            allow_elevated_input: true,
            broker_endpoint: None,
        };
        let disabled = status_from_uinput_probe(&os_only, UinputProbe::Ready);
        assert!(!disabled.driver_ready);
        assert_eq!(disabled.active_backend, "os_api");
    }
}
