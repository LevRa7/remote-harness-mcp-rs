//! Shared JSON-lines HID broker protocol types between `rhm-core` and `rhm-input-broker`.

use serde::{Deserialize, Serialize};

/// Default Windows Named Pipe exposed by `rhm-input-broker`.
pub const DEFAULT_WIN_BROKER_PIPE: &str = r"\\.\pipe\rhm-input-broker";

/// Mouse button identifier used in HID broker commands.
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
