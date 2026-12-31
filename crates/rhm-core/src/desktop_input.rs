//! Cross-platform native desktop mouse/keyboard control (`desktop_input`).
//!
//! * **Windows** – direct Win32 `SendInput`/`SetCursorPos` plus a COM
//!   `IUIAutomation` tree walk. No PowerShell is spawned.
//! * **Linux** – pure-Rust `x11rb` XTEST events plus an X11 window-tree walk.
//!   This works on regular X11 desktops and on WSL2 Xvfb + openbox.
//! * **macOS** – direct `CoreGraphics` `CGEvent` input plus an
//!   `ApplicationServices` (`AXUIElement`) accessibility tree walk.
//! * **Everywhere else** – a clean [`Err`].
//!
//! The tool surface mirrors the Python `core/desktop_input.py` reference:
//! `get_cursor`, `get_tree`, `move`, `click`, `drag`, `scroll`, `type_text`,
//! `key_press`, `wait` and `sequence` (at most 25 steps).

use std::time::Duration;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
use std::time::Instant;

use serde_json::{json, Value};

use crate::policy::NodePolicy;
use crate::protocol::ToolDefinition;

/// Every action accepted by [`desktop_input`].
pub const DESKTOP_INPUT_ACTIONS: [&str; 10] = [
    "get_cursor",
    "get_tree",
    "move",
    "click",
    "drag",
    "scroll",
    "type_text",
    "key_press",
    "wait",
    "sequence",
];

/// Maximum number of nested steps in a `sequence`.
pub const MAX_SEQUENCE_STEPS: usize = 25;
/// Maximum `wait` duration in milliseconds.
pub const MAX_WAIT_MS: u64 = 15_000;
/// Maximum number of characters accepted by `type_text`.
pub const MAX_TEXT_CHARS: usize = 4096;
/// Default number of elements returned by `get_tree`.
pub const DEFAULT_MAX_TREE_ITEMS: usize = 120;
/// Hard cap for `get_tree`'s `max_items`.
pub const MAX_TREE_ITEMS: usize = 300;

const DEFAULT_WAIT_MS: u64 = 500;
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
const UNSUPPORTED_ERROR: &str = "desktop_input is supported on Windows, Linux X11, and macOS";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MouseButton {
    Left,
    Right,
    Middle,
}

impl MouseButton {
    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            "middle" => Some(Self::Middle),
            _ => None,
        }
    }

    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Middle => "middle",
        }
    }
}

/// MCP tool definition for `desktop_input`.
///
/// The schema matches the Python reference (`core/mcp_tools.py` and
/// `gateway.py`).
pub fn desktop_input_tool_definitions() -> Vec<ToolDefinition> {
    vec![ToolDefinition {
        name: "desktop_input",
        description: "Inspect desktop UI tree (get_tree), batch steps (sequence), and simulate mouse/keyboard input on Windows, Linux X11, and macOS.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": [
                        "get_cursor", "get_tree", "move", "click", "drag",
                        "scroll", "type_text", "key_press", "wait", "sequence"
                    ]
                },
                "x": { "type": "integer" },
                "y": { "type": "integer" },
                "to_x": { "type": "integer" },
                "to_y": { "type": "integer" },
                "button": { "type": "string", "enum": ["left", "right", "middle"] },
                "count": { "type": "integer" },
                "delta_y": { "type": "integer" },
                "delta_x": { "type": "integer" },
                "text": { "type": "string" },
                "key": { "type": "string" },
                "keys": { "type": "array", "items": { "type": "string" } },
                "ms": { "type": "integer" },
                "window": { "type": "string" },
                "query": { "type": "string" },
                "max_items": { "type": "integer" },
                "steps": { "type": "array", "items": { "type": "object" } },
                "background": {
                    "type": "boolean",
                    "description": "Execute without moving the cursor or stealing focus (UIA pattern -> CDP -> PostMessageW -> guarded brief focus)."
                },
                "allow_brief_focus": {
                    "type": "boolean",
                    "description": "Allow guarded brief focus (<200ms) when user is idle >= 350ms if background=true."
                },
                "cdp_port": {
                    "type": "integer",
                    "description": "Optional Chrome DevTools Protocol port on 127.0.0.1 for Electron/Chromium background automation."
                }
            },
            "required": ["action"],
            "additionalProperties": false
        }),
    }]
}

#[cfg(windows)]
pub fn is_desktop_input_available() -> bool {
    windows_backend::is_interactive_session()
}

#[cfg(target_os = "linux")]
pub fn is_desktop_input_available() -> bool {
    linux_backend::has_display()
}

#[cfg(target_os = "macos")]
pub fn is_desktop_input_available() -> bool {
    macos_backend::has_gui_session()
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn is_desktop_input_available() -> bool {
    false
}

/// Deterministic UI Automation control pattern operation (zero cursor movement).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiaPatternOp {
    /// Automatically pick the best UIA pattern for the target control type
    /// (`Toggle` for CheckBox, `Select` for TabItem/RadioButton/ListItem,
    /// `ExpandCollapse` for ComboBox/TreeItem, `Invoke` for Button/MenuItem/Hyperlink).
    AutoClick,
    Invoke,
    Toggle,
    Select,
    Expand,
    Collapse,
    SetValue(String),
}

/// Target descriptor for [`try_uia_pattern_action`].
#[derive(Clone, Debug)]
pub struct UiaPatternRequest<'a> {
    pub window: Option<&'a str>,
    pub name: Option<&'a str>,
    pub control_type: Option<&'a str>,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub op: UiaPatternOp,
}

/// Successful UIA pattern execution metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiaPatternResult {
    pub pattern: &'static str,
    pub element_name: String,
    pub control_type: String,
    pub elapsed_ms: u64,
}

/// Returns the ordered UIA pattern preference list for [`UiaPatternOp::AutoClick`].
pub fn auto_click_pattern_order(control_type: &str) -> &'static [&'static str] {
    match control_type {
        "CheckBox" => &["toggle", "invoke", "select"],
        "RadioButton" | "TabItem" | "ListItem" => &["select", "invoke", "toggle"],
        "ComboBox" | "TreeItem" => &["expand_collapse", "invoke", "select"],
        _ => &["invoke", "select", "toggle", "expand_collapse"],
    }
}

/// Attempt to execute an action directly via OS Accessibility / UIA Control Patterns
/// without moving the cursor or sending synthetic mouse/keyboard events.
///
/// Returns `Ok(Some(result))` when a pattern executed cleanly, `Ok(None)` when no
/// matching control or supported pattern was available (caller should fall back to
/// physical input), or `Err(...)` on hard platform/COM failure.
pub fn try_uia_pattern_action(
    req: &UiaPatternRequest<'_>,
) -> Result<Option<UiaPatternResult>, String> {
    #[cfg(windows)]
    {
        windows_backend::try_uia_pattern_action(req)
    }
    #[cfg(not(windows))]
    {
        let _ = req;
        Ok(None)
    }
}

/// Execute one `desktop_input` action.
///
/// Policy violations and malformed arguments are returned as `Err`; runtime
/// failures also return `Err`. A `sequence` that started successfully but hit a
/// failing step returns a structured `{"ok": false, ...}` result that retains
/// the completed step results, mirroring the Python implementation.
pub fn desktop_input(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    ensure_desktop_input_allowed(policy)?;

    let action = requested_action(args)?;
    if !DESKTOP_INPUT_ACTIONS.contains(&action.as_str()) {
        return Err(format!(
            "invalid action {action:?}; expected one of {}",
            DESKTOP_INPUT_ACTIONS.join(", ")
        ));
    }

    let background = args
        .get("background")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if background && matches!(action.as_str(), "click" | "type_text" | "key_press") {
        let window = args
            .get("window")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                "background=true requires a non-empty 'window' title substring".to_string()
            })?;
        let _win_lease = crate::gui_safety::acquire_window_lease(
            window,
            "desktop_input_background",
            Duration::from_secs(5),
        )?;
        let query_name = args
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let op = match action.as_str() {
            "click" => {
                if let Some(name) = query_name {
                    crate::background_input::BackgroundOp::ActivateElement {
                        name,
                        control_type: None,
                    }
                } else {
                    crate::background_input::BackgroundOp::Click {
                        x: required_i32(args, "x")?,
                        y: required_i32(args, "y")?,
                        button: args
                            .get("button")
                            .and_then(Value::as_str)
                            .unwrap_or("left")
                            .to_string(),
                        count: args.get("count").and_then(Value::as_u64).unwrap_or(1) as u32,
                    }
                }
            }
            "type_text" => {
                let text = args
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "type_text requires 'text'".to_string())?
                    .to_string();
                if let Some(name) = query_name {
                    crate::background_input::BackgroundOp::SetElementValue {
                        name,
                        control_type: None,
                        text,
                    }
                } else {
                    crate::background_input::BackgroundOp::TypeText { text }
                }
            }
            "key_press" => {
                let mut keys: Vec<String> = Vec::new();
                if let Some(arr) = args.get("keys").and_then(Value::as_array) {
                    for k in arr {
                        if let Some(s) = k.as_str() {
                            keys.push(s.to_string());
                        }
                    }
                } else if let Some(k) = args.get("key").and_then(Value::as_str) {
                    keys.push(k.to_string());
                }
                if keys.is_empty() {
                    return Err("key_press requires 'key' or 'keys'".to_string());
                }
                crate::background_input::BackgroundOp::KeyPress { keys }
            }
            _ => unreachable!(),
        };
        let req = crate::background_input::BackgroundActionRequest {
            window: window.to_string(),
            op,
            allow_brief_focus: args
                .get("allow_brief_focus")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            cdp_port: args
                .get("cdp_port")
                .and_then(Value::as_u64)
                .map(|v| v as u16),
        };
        let res = crate::background_input::execute_background_action(req)?;
        return serde_json::to_value(res)
            .map_err(|e| format!("failed to serialize background action result: {e}"));
    }

    let _lease = if matches!(action.as_str(), "get_cursor" | "get_tree" | "wait") {
        None
    } else {
        Some(crate::gui_safety::acquire_desktop_lease(
            "desktop_input",
            Duration::from_secs(5),
        )?)
    };

    dispatch_desktop_input_unlocked(policy, &action, args)
}

fn dispatch_desktop_input_unlocked(
    policy: &NodePolicy,
    action: &str,
    args: &Value,
) -> Result<Value, String> {
    match action {
        "wait" => handle_wait(args),
        "sequence" => handle_sequence_unlocked(policy, args),
        other => {
            // Validate the common arguments here so malformed requests are
            // rejected consistently on every platform (and before a backend
            // touches the live desktop).
            validate_action_args(other, args)?;
            execute_action(other, args)
        }
    }
}

fn validate_action_args(action: &str, args: &Value) -> Result<(), String> {
    match action {
        "move" => {
            required_i32(args, "x")?;
            required_i32(args, "y")?;
        }
        "click" => {
            required_i32(args, "x")?;
            required_i32(args, "y")?;
            mouse_button(args)?;
            click_count(args)?;
        }
        "drag" => {
            required_i32(args, "x")?;
            required_i32(args, "y")?;
            required_i32(args, "to_x")?;
            required_i32(args, "to_y")?;
            mouse_button(args)?;
        }
        "scroll" => {
            let delta_y = optional_i64(args, "delta_y")?.unwrap_or(0);
            let delta_x = optional_i64(args, "delta_x")?.unwrap_or(0);
            if delta_y == 0 && delta_x == 0 {
                return Err("scroll requires non-zero delta_y or delta_x".to_string());
            }
            optional_i32(args, "x")?;
            optional_i32(args, "y")?;
        }
        "type_text" => {
            required_text(args)?;
        }
        "key_press" => {
            split_key_names(args)?;
        }
        _ => {}
    }
    Ok(())
}

fn ensure_desktop_input_allowed(policy: &NodePolicy) -> Result<(), String> {
    let sandbox_active =
        crate::node_tools::active_sandbox_state().is_some_and(|sandbox| sandbox.enabled);
    ensure_desktop_input_allowed_with_sandbox(policy, sandbox_active)
}

fn ensure_desktop_input_allowed_with_sandbox(
    policy: &NodePolicy,
    sandbox_active: bool,
) -> Result<(), String> {
    if policy.read_only {
        return Err("server is in read-only mode".to_string());
    }
    if sandbox_active {
        return Err(
            "desktop_input_disabled: desktop input is unavailable while workspace sandbox \
             isolation is active"
                .to_string(),
        );
    }
    if !policy.allow_shell {
        return Err(
            "desktop_input_disabled: desktop input is disabled when shell execution is disabled \
             on this node"
                .to_string(),
        );
    }
    if !policy.allow_desktop_input {
        return Err("desktop_input_disabled: desktop input is disabled on this node".to_string());
    }
    if !desktop_input_env_enabled() {
        return Err(
            "desktop_input_disabled: desktop input is disabled on this node \
             (MESH_ENABLE_DESKTOP_INPUT=0)."
                .to_string(),
        );
    }
    Ok(())
}

fn desktop_input_env_enabled() -> bool {
    let Some(raw) = std::env::var_os("MESH_ENABLE_DESKTOP_INPUT") else {
        return true;
    };
    let raw = raw.to_string_lossy();
    let value = raw.trim().to_ascii_lowercase();
    value.is_empty() || !matches!(value.as_str(), "0" | "false" | "no" | "off")
}

fn requested_action(args: &Value) -> Result<String, String> {
    match args.get("action") {
        Some(Value::String(raw)) => {
            let action = raw.trim().to_ascii_lowercase();
            if !action.is_empty() {
                return Ok(action);
            }
        }
        Some(Value::Null) | None => {}
        Some(other) => {
            return Err(format!(
                "invalid action {other}; expected one of {}",
                DESKTOP_INPUT_ACTIONS.join(", ")
            ));
        }
    }

    if args.get("steps").and_then(Value::as_array).is_some() {
        return Ok("sequence".to_string());
    }
    Err(format!(
        "invalid action; expected one of {}",
        DESKTOP_INPUT_ACTIONS.join(", ")
    ))
}

fn handle_wait(args: &Value) -> Result<Value, String> {
    let ms = resolve_wait_ms(args)?;
    std::thread::sleep(Duration::from_millis(ms));
    Ok(json!({ "ok": true, "action": "wait", "ms": ms }))
}

fn resolve_wait_ms(args: &Value) -> Result<u64, String> {
    let raw = match args.get("ms") {
        None | Some(Value::Null) => DEFAULT_WAIT_MS as i64,
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64))
            .ok_or_else(|| "wait requires integer ms".to_string())?,
        Some(_) => return Err("wait requires integer ms".to_string()),
    };
    Ok(raw.clamp(0, MAX_WAIT_MS as i64) as u64)
}

fn sequence_steps(args: &Value) -> Result<&[Value], String> {
    let steps = args
        .get("steps")
        .and_then(Value::as_array)
        .ok_or_else(|| "sequence requires a non-empty list of steps".to_string())?;
    if steps.is_empty() {
        return Err("sequence requires a non-empty list of steps".to_string());
    }
    if steps.len() > MAX_SEQUENCE_STEPS {
        return Err(format!("sequence exceeds {MAX_SEQUENCE_STEPS} steps limit"));
    }

    for (index, step) in steps.iter().enumerate() {
        let object = step
            .as_object()
            .ok_or_else(|| format!("step {index} must be an object"))?;
        let action = object
            .get("action")
            .and_then(Value::as_str)
            .map(|value| value.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let looks_nested = action == "sequence"
            || (action.is_empty() && object.get("steps").and_then(Value::as_array).is_some());
        if looks_nested {
            return Err(format!(
                "nested sequence actions are not allowed (step {index})"
            ));
        }
        if action.is_empty() {
            return Err(format!("step {index} requires an action"));
        }
        if !DESKTOP_INPUT_ACTIONS.contains(&action.as_str()) {
            return Err(format!(
                "step {index} has invalid action {action:?}; expected one of {}",
                DESKTOP_INPUT_ACTIONS.join(", ")
            ));
        }
    }
    Ok(steps)
}

fn handle_sequence_unlocked(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    let steps = sequence_steps(args)?;
    let mut results = Vec::with_capacity(steps.len());

    for (index, step) in steps.iter().enumerate() {
        let step_action = requested_action(step)?;
        match dispatch_desktop_input_unlocked(policy, &step_action, step) {
            Ok(result) => results.push(result),
            Err(error) => {
                let completed = results.len();
                let halted_steps: Vec<Value> = ((index + 1)..steps.len())
                    .map(|skipped_idx| {
                        json!({
                            "step": skipped_idx,
                            "status": "halted",
                            "reason": "Not executed: an earlier action in this batch failed."
                        })
                    })
                    .collect();
                return Ok(json!({
                    "ok": false,
                    "action": "sequence",
                    "completed": completed,
                    "failed_step": index,
                    "error": error,
                    "halted_reason": "Not executed: an earlier action in this batch failed.",
                    "halted_steps": halted_steps,
                    "results": results
                }));
            }
        }
    }

    let completed = results.len();
    Ok(json!({
        "ok": true,
        "action": "sequence",
        "completed": completed,
        "results": results
    }))
}

#[cfg(windows)]
fn execute_action(action: &str, args: &Value) -> Result<Value, String> {
    windows_backend::execute(action, args)
}

#[cfg(target_os = "linux")]
fn execute_action(action: &str, args: &Value) -> Result<Value, String> {
    linux_backend::execute(action, args)
}

#[cfg(target_os = "macos")]
fn execute_action(action: &str, args: &Value) -> Result<Value, String> {
    macos_backend::execute(action, args)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn execute_action(_action: &str, _args: &Value) -> Result<Value, String> {
    Err(UNSUPPORTED_ERROR.to_string())
}

// ---------------------------------------------------------------------------
// Shared argument helpers
// ---------------------------------------------------------------------------

fn arg_string(args: &Value, key: &str) -> String {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string()
}

fn required_i32(args: &Value, key: &str) -> Result<i32, String> {
    let value = args
        .get(key)
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_f64().map(|number| number as i64))
        })
        .ok_or_else(|| format!("{key} is required and must be an integer"))?;
    i32::try_from(value).map_err(|_| format!("{key} is out of range"))
}

fn optional_i64(args: &Value, key: &str) -> Result<Option<i64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64))
            .map(Some)
            .ok_or_else(|| format!("{key} must be an integer")),
        Some(_) => Err(format!("{key} must be an integer")),
    }
}

fn optional_i32(args: &Value, key: &str) -> Result<Option<i32>, String> {
    match optional_i64(args, key)? {
        None => Ok(None),
        Some(value) => i32::try_from(value)
            .map(Some)
            .map_err(|_| format!("{key} is out of range")),
    }
}

fn mouse_button(args: &Value) -> Result<MouseButton, String> {
    let raw = arg_string(args, "button");
    MouseButton::parse(&raw)
        .ok_or_else(|| format!("invalid button {raw:?}; expected one of left, right, middle"))
}

fn click_count(args: &Value) -> Result<u32, String> {
    let count = optional_i64(args, "count")?.unwrap_or(1);
    Ok(count.clamp(1, 3) as u32)
}

#[cfg(any(windows, target_os = "linux", target_os = "macos", test))]
fn max_tree_items(args: &Value) -> usize {
    let raw = match args.get("max_items") {
        None | Some(Value::Null) => DEFAULT_MAX_TREE_ITEMS as i64,
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64))
            .unwrap_or(DEFAULT_MAX_TREE_ITEMS as i64),
        Some(_) => DEFAULT_MAX_TREE_ITEMS as i64,
    };
    raw.clamp(1, MAX_TREE_ITEMS as i64) as usize
}

fn required_text(args: &Value) -> Result<String, String> {
    let text = args
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| "type_text requires a non-empty text string".to_string())?;
    if text.is_empty() {
        return Err("type_text requires a non-empty text string".to_string());
    }
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err(format!("text exceeds {MAX_TEXT_CHARS} character limit"));
    }
    Ok(text.to_string())
}

fn split_key_names(args: &Value) -> Result<Vec<String>, String> {
    let mut names = Vec::new();

    match args.get("keys") {
        Some(Value::String(raw)) => {
            names.extend(
                raw.split('+')
                    .map(str::trim)
                    .filter(|part| !part.is_empty())
                    .map(str::to_string),
            );
        }
        Some(Value::Array(values)) => {
            for value in values {
                let text = match value {
                    Value::String(text) => text.trim().to_string(),
                    other => other.to_string(),
                };
                if !text.is_empty() {
                    names.push(text);
                }
            }
        }
        _ => {
            if let Some(raw) = args.get("key").and_then(Value::as_str) {
                names.extend(
                    raw.split('+')
                        .map(str::trim)
                        .filter(|part| !part.is_empty())
                        .map(str::to_string),
                );
            }
        }
    }

    if names.is_empty() {
        return Err(
            "key_press requires key (e.g. 'enter') or keys (e.g. ['ctrl', 'c'])".to_string(),
        );
    }
    Ok(names)
}

#[cfg(any(windows, target_os = "macos"))]
fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(any(windows, target_os = "macos"))]
fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

// ---------------------------------------------------------------------------
// Windows backend
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod windows_backend {
    use super::*;

    use windows::core::{IUnknown, BSTR, PCWSTR};
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, RPC_E_CHANGED_MODE};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED,
    };
    use windows::Win32::UI::Accessibility::{
        CUIAutomation, CUIAutomation8, ExpandCollapseState_Expanded, IUIAutomation,
        IUIAutomationElement, IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern,
        IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern, IUIAutomationValuePattern,
        TreeScope_Descendants, UIA_ExpandCollapsePatternId, UIA_InvokePatternId,
        UIA_SelectionItemPatternId, UIA_TogglePatternId, UIA_ValuePatternId,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
        KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE,
        MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
        MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
        MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, FindWindowExW, GetCursorPos, GetForegroundWindow, GetWindowTextLengthW,
        GetWindowTextW, IsWindowVisible,
    };

    const WHEEL_DELTA: i64 = 120;
    const SHIFT_VK: u16 = 0x10;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcessId() -> u32;
        fn GetModuleHandleW(name: *const u16) -> *mut core::ffi::c_void;
        fn GetProcAddress(
            module: *mut core::ffi::c_void,
            name: *const u8,
        ) -> *mut core::ffi::c_void;
    }

    pub(super) fn is_interactive_session() -> bool {
        if let Some(name) = std::env::var_os("SESSIONNAME") {
            if name
                .to_string_lossy()
                .trim()
                .eq_ignore_ascii_case("services")
            {
                return false;
            }
        }

        // SESSIONNAME is not always present (for example in bare services), so
        // additionally consult the real session id.
        unsafe {
            type ProcessIdToSessionId = unsafe extern "system" fn(u32, *mut u32) -> i32;

            let kernel32 = GetModuleHandleW(windows::core::w!("kernel32.dll").as_ptr());
            if !kernel32.is_null() {
                let function =
                    GetProcAddress(kernel32, c"ProcessIdToSessionId".as_ptr().cast::<u8>());
                if !function.is_null() {
                    let process_id_to_session_id: ProcessIdToSessionId =
                        std::mem::transmute(function);
                    let mut session_id = 0u32;
                    if process_id_to_session_id(GetCurrentProcessId(), &mut session_id) != 0 {
                        return session_id != 0;
                    }
                }
            }
        }
        true
    }

    pub(super) fn execute(action: &str, args: &Value) -> Result<Value, String> {
        if !is_interactive_session() {
            return Err(
                "desktop_input is unavailable in Windows Session 0 (no interactive desktop)"
                    .to_string(),
            );
        }
        let _dpi_guard = crate::gui_safety::DpiAwarenessGuard::enter();

        match action {
            "get_cursor" => get_cursor(),
            "get_tree" => get_tree(args),
            "move" => move_pointer(args),
            "click" => click(args),
            "drag" => drag(args),
            "scroll" => scroll(args),
            "type_text" => type_text(args),
            "key_press" => key_press(args),
            other => Err(format!("unhandled action {other:?}")),
        }
    }

    fn enforce_uipi(
        action: &str,
        check: crate::gui_safety::IntegrityCheck,
        using_hid: bool,
    ) -> Result<(), String> {
        let allow_elevated = crate::hid_input::active_hid_config().allow_elevated_input;
        crate::hid_input::evaluate_uipi_gate(action, check, using_hid, allow_elevated)
    }

    fn active_hid_transport() -> Result<Option<crate::hid_input::WinNamedPipeTransport>, String> {
        let cfg = crate::hid_input::active_hid_config();
        let transport = crate::hid_input::WinNamedPipeTransport::new(cfg.resolved_pipe_name());
        match crate::hid_input::resolve_backend_with_transport(&cfg, &transport)? {
            crate::hid_input::ResolvedBackend::HidDriver => Ok(Some(transport)),
            crate::hid_input::ResolvedBackend::OsApi => Ok(None),
        }
    }

    fn hid_send(
        transport: &dyn crate::hid_input::HidTransport,
        cmd: &crate::hid_input::HidBrokerCommand,
    ) -> Result<(), String> {
        let resp = transport.send(cmd)?;
        if resp.ok {
            Ok(())
        } else {
            Err(resp
                .error
                .unwrap_or_else(|| "HID broker rejected command".to_string()))
        }
    }

    fn hid_mouse_button(button: MouseButton) -> crate::hid_input::HidMouseButton {
        match button {
            MouseButton::Left => crate::hid_input::HidMouseButton::Left,
            MouseButton::Right => crate::hid_input::HidMouseButton::Right,
            MouseButton::Middle => crate::hid_input::HidMouseButton::Middle,
        }
    }

    fn hid_move(
        transport: &dyn crate::hid_input::HidTransport,
        x: i32,
        y: i32,
    ) -> Result<(), String> {
        let bounds = crate::gui_safety::virtual_desktop_bounds();
        let (hx, hy) = crate::hid_input::pixel_to_hid_abs(x, y, bounds);
        hid_send(
            transport,
            &crate::hid_input::HidBrokerCommand::MoveAbs { x: hx, y: hy },
        )
    }

    fn move_mouse_event(x: i32, y: i32) -> INPUT {
        let bounds = crate::gui_safety::virtual_desktop_bounds();
        let (ax, ay) = crate::gui_safety::pixel_to_virtual_absolute(x, y, bounds);
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: ax,
                    dy: ay,
                    mouseData: 0,
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn get_cursor() -> Result<Value, String> {
        let (x, y) = if let Some((px, py)) = crate::gui_safety::physical_cursor_pos() {
            (px, py)
        } else {
            let mut point = POINT::default();
            unsafe { GetCursorPos(&mut point) }
                .map_err(|error| format!("GetCursorPos failed: {error}"))?;
            (point.x, point.y)
        };
        let bounds = crate::gui_safety::virtual_desktop_bounds();
        Ok(json!({
            "ok": true,
            "action": "get_cursor",
            "x": x,
            "y": y,
            "virtual_screen": {
                "x": bounds.left,
                "y": bounds.top,
                "width": bounds.width,
                "height": bounds.height
            }
        }))
    }

    fn move_pointer(args: &Value) -> Result<Value, String> {
        let x = required_i32(args, "x")?;
        let y = required_i32(args, "y")?;
        let hid = active_hid_transport()?;
        enforce_uipi(
            "move",
            crate::gui_safety::check_uipi_at_point(x, y),
            hid.is_some(),
        )?;
        let backend = if let Some(transport) = hid.as_ref() {
            hid_move(transport, x, y)?;
            "hid_driver"
        } else {
            send_inputs(&[move_mouse_event(x, y)])?;
            "os_api"
        };
        Ok(json!({ "ok": true, "action": "move", "x": x, "y": y, "backend": backend }))
    }

    fn click(args: &Value) -> Result<Value, String> {
        let x = required_i32(args, "x")?;
        let y = required_i32(args, "y")?;
        let button = mouse_button(args)?;
        let count = click_count(args)?;
        let (down, up) = button_flags(button);

        let hid = active_hid_transport()?;
        enforce_uipi(
            "click",
            crate::gui_safety::check_uipi_at_point(x, y),
            hid.is_some(),
        )?;

        let backend = if let Some(transport) = hid.as_ref() {
            let hbtn = hid_mouse_button(button);
            hid_move(transport, x, y)?;
            for _ in 0..count {
                hid_send(
                    transport,
                    &crate::hid_input::HidBrokerCommand::MouseButton {
                        button: hbtn,
                        down: true,
                    },
                )?;
                hid_send(
                    transport,
                    &crate::hid_input::HidBrokerCommand::MouseButton {
                        button: hbtn,
                        down: false,
                    },
                )?;
            }
            "hid_driver"
        } else {
            // Split MOVE -> DOWN -> UP with short dwell so Win32/WinForms/WPF/Electron
            // message loops process WM_MOUSEMOVE/WM_NCHITTEST and mouse capture reliably.
            send_inputs(&[move_mouse_event(x, y)])?;
            std::thread::sleep(std::time::Duration::from_millis(12));
            for idx in 0..count {
                send_inputs(&[mouse_event(down, 0)])?;
                std::thread::sleep(std::time::Duration::from_millis(12));
                send_inputs(&[mouse_event(up, 0)])?;
                if idx + 1 < count {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
            "os_api"
        };

        Ok(json!({
            "ok": true,
            "action": "click",
            "x": x,
            "y": y,
            "button": button.as_str(),
            "count": count,
            "backend": backend
        }))
    }

    fn drag(args: &Value) -> Result<Value, String> {
        let x = required_i32(args, "x")?;
        let y = required_i32(args, "y")?;
        let to_x = required_i32(args, "to_x")?;
        let to_y = required_i32(args, "to_y")?;
        let button = mouse_button(args)?;
        let (down, up) = button_flags(button);

        let hid = active_hid_transport()?;
        enforce_uipi(
            "drag",
            crate::gui_safety::check_uipi_at_point(x, y),
            hid.is_some(),
        )?;

        let backend = if let Some(transport) = hid.as_ref() {
            let hbtn = hid_mouse_button(button);
            hid_move(transport, x, y)?;
            hid_send(
                transport,
                &crate::hid_input::HidBrokerCommand::MouseButton {
                    button: hbtn,
                    down: true,
                },
            )?;
            std::thread::sleep(Duration::from_millis(50));
            if let Err(error) = hid_move(transport, to_x, to_y) {
                let _ = hid_send(
                    transport,
                    &crate::hid_input::HidBrokerCommand::MouseButton {
                        button: hbtn,
                        down: false,
                    },
                );
                return Err(format!("drag move({to_x}, {to_y}) failed: {error}"));
            }
            hid_send(
                transport,
                &crate::hid_input::HidBrokerCommand::MouseButton {
                    button: hbtn,
                    down: false,
                },
            )?;
            "hid_driver"
        } else {
            send_inputs(&[move_mouse_event(x, y), mouse_event(down, 0)])?;
            std::thread::sleep(Duration::from_millis(50));

            if let Err(error) = send_inputs(&[move_mouse_event(to_x, to_y)]) {
                let _ = send_inputs(&[mouse_event(up, 0)]);
                return Err(format!("drag move({to_x}, {to_y}) failed: {error}"));
            }
            send_inputs(&[mouse_event(up, 0)])?;
            "os_api"
        };

        Ok(json!({
            "ok": true,
            "action": "drag",
            "x": x,
            "y": y,
            "to_x": to_x,
            "to_y": to_y,
            "button": button.as_str(),
            "backend": backend
        }))
    }

    fn scroll(args: &Value) -> Result<Value, String> {
        let delta_y = optional_i64(args, "delta_y")?.unwrap_or(0);
        let delta_x = optional_i64(args, "delta_x")?.unwrap_or(0);
        if delta_y == 0 && delta_x == 0 {
            return Err("scroll requires non-zero delta_y or delta_x".to_string());
        }

        let hid = active_hid_transport()?;
        let target_point = match (optional_i32(args, "x")?, optional_i32(args, "y")?) {
            (Some(x), Some(y)) => {
                enforce_uipi(
                    "scroll",
                    crate::gui_safety::check_uipi_at_point(x, y),
                    hid.is_some(),
                )?;
                Some((x, y))
            }
            _ => {
                enforce_uipi(
                    "scroll",
                    crate::gui_safety::check_uipi_foreground(),
                    hid.is_some(),
                )?;
                None
            }
        };

        let backend = if let Some(transport) = hid.as_ref() {
            if let Some((x, y)) = target_point {
                hid_move(transport, x, y)?;
            }
            let dy = delta_y.clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16;
            let dx = delta_x.clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16;
            hid_send(
                transport,
                &crate::hid_input::HidBrokerCommand::Wheel {
                    delta_y: dy,
                    delta_x: dx,
                },
            )?;
            "hid_driver"
        } else {
            if let Some((x, y)) = target_point {
                send_inputs(&[move_mouse_event(x, y)])?;
            }
            let mut events = Vec::new();
            if delta_y != 0 {
                let data = delta_y.wrapping_mul(WHEEL_DELTA) as u32;
                events.push(mouse_event(MOUSEEVENTF_WHEEL, data));
            }
            if delta_x != 0 {
                let data = delta_x.wrapping_mul(WHEEL_DELTA) as u32;
                events.push(mouse_event(MOUSEEVENTF_HWHEEL, data));
            }
            send_inputs(&events)?;
            "os_api"
        };

        Ok(json!({
            "ok": true,
            "action": "scroll",
            "delta_y": delta_y,
            "delta_x": delta_x,
            "backend": backend
        }))
    }

    fn type_text(args: &Value) -> Result<Value, String> {
        let hid = active_hid_transport()?;
        enforce_uipi(
            "type_text",
            crate::gui_safety::check_uipi_foreground(),
            hid.is_some(),
        )?;
        let text = required_text(args)?;
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");

        if let Some(transport) = hid.as_ref() {
            if let Some(hid_steps) = map_text_to_hid_usages(&normalized) {
                for (usage, shift) in hid_steps {
                    if shift {
                        hid_send(
                            transport,
                            &crate::hid_input::HidBrokerCommand::Key {
                                usage: 0xE1,
                                down: true,
                            },
                        )?;
                    }
                    hid_send(
                        transport,
                        &crate::hid_input::HidBrokerCommand::Key { usage, down: true },
                    )?;
                    hid_send(
                        transport,
                        &crate::hid_input::HidBrokerCommand::Key { usage, down: false },
                    )?;
                    if shift {
                        hid_send(
                            transport,
                            &crate::hid_input::HidBrokerCommand::Key {
                                usage: 0xE1,
                                down: false,
                            },
                        )?;
                    }
                }
                return Ok(json!({
                    "ok": true,
                    "action": "type_text",
                    "chars": text.chars().count(),
                    "backend": "hid_driver"
                }));
            }
            // Non-ASCII / unmappable characters fall back to Unicode SendInput when allowed.
            if crate::hid_input::active_hid_config().preference
                == crate::hid_input::InputBackendPreference::HidDriverOnly
            {
                return Err(
                    "hid_driver_only: text contains characters not mappable to US HID scan codes"
                        .to_string(),
                );
            }
        }

        let mut events = Vec::new();

        let mut segments = normalized.split('\n').peekable();
        while let Some(segment) = segments.next() {
            let mut buf = [0u16; 2];
            for ch in segment.chars() {
                let encoded = ch.encode_utf16(&mut buf);
                if encoded.len() == 2 {
                    // Win32 SendInput expects surrogate pairs as [H_down, L_down, H_up, L_up].
                    events.push(key_event(0, encoded[0], KEYEVENTF_UNICODE));
                    events.push(key_event(0, encoded[1], KEYEVENTF_UNICODE));
                    events.push(key_event(
                        0,
                        encoded[0],
                        KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                    ));
                    events.push(key_event(
                        0,
                        encoded[1],
                        KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                    ));
                } else {
                    let unit = encoded[0];
                    events.push(key_event(0, unit, KEYEVENTF_UNICODE));
                    events.push(key_event(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
                }
            }
            if segments.peek().is_some() {
                events.push(key_event(0x0D, 0, KEYBD_EVENT_FLAGS(0)));
                events.push(key_event(0x0D, 0, KEYEVENTF_KEYUP));
            }
        }
        send_inputs(&events)?;

        Ok(json!({
            "ok": true,
            "action": "type_text",
            "chars": text.chars().count(),
            "backend": "os_api"
        }))
    }

    fn map_text_to_hid_usages(text: &str) -> Option<Vec<(u8, bool)>> {
        let mut out = Vec::with_capacity(text.len());
        for ch in text.chars() {
            let (vk, shift) = match ch {
                '\n' => (0x0D, false),
                '\t' => (0x09, false),
                ' ' => (0x20, false),
                c if c.is_ascii() => {
                    let mut buf = [0u8; 4];
                    let s = c.encode_utf8(&mut buf);
                    resolve_key_with_shift(s)?
                }
                _ => return None,
            };
            let usage = crate::hid_input::vk_to_hid_usage(vk)?;
            out.push((usage, shift));
        }
        Some(out)
    }

    fn key_press(args: &Value) -> Result<Value, String> {
        let hid = active_hid_transport()?;
        enforce_uipi(
            "key_press",
            crate::gui_safety::check_uipi_foreground(),
            hid.is_some(),
        )?;
        let names = split_key_names(args)?;
        let mut tokens = Vec::with_capacity(names.len());
        for name in &names {
            let (vk, shift) = resolve_key_with_shift(name)
                .ok_or_else(|| format!("unknown key name: {name:?}"))?;
            tokens.push(KeyToken {
                vk,
                needs_shift: shift,
                modifier: is_modifier_vk(vk),
            });
        }

        let explicit_shift = tokens
            .iter()
            .any(|token| matches!(token.vk, 0x10 | 0xA0 | 0xA1));

        let backend = if let Some(transport) = hid.as_ref() {
            let mut usages = Vec::with_capacity(tokens.len());
            for token in &tokens {
                let usage = crate::hid_input::vk_to_hid_usage(token.vk).ok_or_else(|| {
                    format!("key VK 0x{:02x} has no USB HID usage mapping", token.vk)
                })?;
                usages.push((usage, token.needs_shift, token.modifier));
            }
            for &(usage, _, _) in usages.iter().filter(|t| t.2) {
                hid_send(
                    transport,
                    &crate::hid_input::HidBrokerCommand::Key { usage, down: true },
                )?;
            }
            for &(usage, needs_shift, _) in usages.iter().filter(|t| !t.2) {
                let auto_shift = needs_shift && !explicit_shift;
                if auto_shift {
                    hid_send(
                        transport,
                        &crate::hid_input::HidBrokerCommand::Key {
                            usage: 0xE1,
                            down: true,
                        },
                    )?;
                }
                hid_send(
                    transport,
                    &crate::hid_input::HidBrokerCommand::Key { usage, down: true },
                )?;
                hid_send(
                    transport,
                    &crate::hid_input::HidBrokerCommand::Key { usage, down: false },
                )?;
                if auto_shift {
                    hid_send(
                        transport,
                        &crate::hid_input::HidBrokerCommand::Key {
                            usage: 0xE1,
                            down: false,
                        },
                    )?;
                }
            }
            for &(usage, _, _) in usages.iter().filter(|t| t.2).rev() {
                hid_send(
                    transport,
                    &crate::hid_input::HidBrokerCommand::Key { usage, down: false },
                )?;
            }
            "hid_driver"
        } else {
            let mut events = Vec::new();

            for token in tokens.iter().filter(|token| token.modifier) {
                events.push(key_event(token.vk, 0, extended_flags(token.vk)));
            }
            for token in tokens.iter().filter(|token| !token.modifier) {
                let auto_shift = token.needs_shift && !explicit_shift;
                if auto_shift {
                    events.push(key_event(SHIFT_VK, 0, extended_flags(SHIFT_VK)));
                }
                events.push(key_event(token.vk, 0, extended_flags(token.vk)));
                events.push(key_event(
                    token.vk,
                    0,
                    extended_flags(token.vk) | KEYEVENTF_KEYUP,
                ));
                if auto_shift {
                    events.push(key_event(
                        SHIFT_VK,
                        0,
                        extended_flags(SHIFT_VK) | KEYEVENTF_KEYUP,
                    ));
                }
            }
            for token in tokens.iter().filter(|token| token.modifier).rev() {
                events.push(key_event(
                    token.vk,
                    0,
                    extended_flags(token.vk) | KEYEVENTF_KEYUP,
                ));
            }
            send_inputs(&events)?;
            "os_api"
        };

        Ok(json!({ "ok": true, "action": "key_press", "keys": names, "backend": backend }))
    }

    struct KeyToken {
        vk: u16,
        needs_shift: bool,
        modifier: bool,
    }

    fn button_flags(button: MouseButton) -> (MOUSE_EVENT_FLAGS, MOUSE_EVENT_FLAGS) {
        match button {
            MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
            MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
            MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        }
    }

    fn mouse_event(flags: MOUSE_EVENT_FLAGS, data: u32) -> INPUT {
        INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn key_event(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    wScan: scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn send_inputs(events: &[INPUT]) -> Result<(), String> {
        if events.is_empty() {
            return Ok(());
        }
        let size = std::mem::size_of::<INPUT>() as i32;
        for chunk in events.chunks(256) {
            let sent = unsafe { SendInput(chunk, size) };
            if sent as usize != chunk.len() {
                return Err(format!(
                    "SendInput sent {sent}/{} events (desktop may be locked or a UAC prompt \
                     may be active)",
                    chunk.len()
                ));
            }
        }
        Ok(())
    }

    fn extended_flags(vk: u16) -> KEYBD_EVENT_FLAGS {
        if is_extended_vk(vk) {
            KEYEVENTF_EXTENDEDKEY
        } else {
            KEYBD_EVENT_FLAGS(0)
        }
    }

    fn is_extended_vk(vk: u16) -> bool {
        matches!(
            vk,
            0x21 | 0x22
                | 0x23
                | 0x24
                | 0x25
                | 0x26
                | 0x27
                | 0x28
                | 0x2C
                | 0x2D
                | 0x2E
                | 0x5B
                | 0x5C
                | 0x5D
                | 0xA3
                | 0xA5
        )
    }

    fn is_modifier_vk(vk: u16) -> bool {
        matches!(
            vk,
            0x10 | 0x11 | 0x12 | 0x5B | 0x5C | 0xA0 | 0xA1 | 0xA2 | 0xA3 | 0xA4 | 0xA5
        )
    }

    pub(super) fn resolve_vk(name: &str) -> Option<u16> {
        let token = name.trim().to_ascii_lowercase();
        if token.is_empty() {
            return None;
        }

        let vk = match token.as_str() {
            "backspace" => 0x08,
            "tab" => 0x09,
            "enter" | "return" => 0x0D,
            "shift" => 0x10,
            "ctrl" | "control" => 0x11,
            "alt" | "menu" => 0x12,
            "pause" => 0x13,
            "capslock" => 0x14,
            "esc" | "escape" => 0x1B,
            "space" => 0x20,
            "pageup" | "pgup" => 0x21,
            "pagedown" | "pgdn" => 0x22,
            "end" => 0x23,
            "home" => 0x24,
            "left" => 0x25,
            "up" => 0x26,
            "right" => 0x27,
            "down" => 0x28,
            "printscreen" | "prtsc" => 0x2C,
            "insert" | "ins" => 0x2D,
            "delete" | "del" => 0x2E,
            "win" | "lwin" | "super" => 0x5B,
            "rwin" => 0x5C,
            "apps" => 0x5D,
            "f1" => 0x70,
            "f2" => 0x71,
            "f3" => 0x72,
            "f4" => 0x73,
            "f5" => 0x74,
            "f6" => 0x75,
            "f7" => 0x76,
            "f8" => 0x77,
            "f9" => 0x78,
            "f10" => 0x79,
            "f11" => 0x7A,
            "f12" => 0x7B,
            "numlock" => 0x90,
            "scrolllock" => 0x91,
            "lshift" => 0xA0,
            "rshift" => 0xA1,
            "lctrl" => 0xA2,
            "rctrl" => 0xA3,
            "lalt" => 0xA4,
            "ralt" => 0xA5,
            ";" => 0xBA,
            "=" => 0xBB,
            "," => 0xBC,
            "-" => 0xBD,
            "." => 0xBE,
            "/" => 0xBF,
            "`" => 0xC0,
            "[" => 0xDB,
            "\\" => 0xDC,
            "]" => 0xDD,
            "'" => 0xDE,
            _ => {
                let mut chars = token.chars();
                let ch = chars.next()?;
                if chars.next().is_some() {
                    return None;
                }
                if ch.is_ascii_alphabetic() {
                    return Some(ch.to_ascii_uppercase() as u16);
                }
                if ch.is_ascii_digit() {
                    return Some(ch as u16);
                }
                return None;
            }
        };
        Some(vk)
    }

    pub(super) fn resolve_key_with_shift(name: &str) -> Option<(u16, bool)> {
        let trimmed = name.trim();
        let mut chars = trimmed.chars();
        let ch = chars.next()?;
        let single = chars.next().is_none();
        if single && ch.is_ascii_uppercase() {
            return Some((ch.to_ascii_uppercase() as u16, true));
        }
        if single {
            if let Some(base) = shifted_symbol_base(ch) {
                return Some((base, true));
            }
        }
        resolve_vk(trimmed).map(|vk| (vk, false))
    }

    fn shifted_symbol_base(ch: char) -> Option<u16> {
        Some(match ch {
            '!' => 0x31,
            '@' => 0x32,
            '#' => 0x33,
            '$' => 0x34,
            '%' => 0x35,
            '^' => 0x36,
            '&' => 0x37,
            '*' => 0x38,
            '(' => 0x39,
            ')' => 0x30,
            '_' => 0xBD,
            '+' => 0xBB,
            '{' => 0xDB,
            '}' => 0xDD,
            '|' => 0xDC,
            ':' => 0xBA,
            '"' => 0xDE,
            '<' => 0xBC,
            '>' => 0xBE,
            '?' => 0xBF,
            '~' => 0xC0,
            _ => return None,
        })
    }

    struct ComGuard {
        uninitialize: bool,
    }

    impl ComGuard {
        fn new() -> Result<Self, String> {
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if hr == RPC_E_CHANGED_MODE {
                // COM is already initialized on this thread with another
                // apartment model; use it without balancing the init count.
                Ok(Self {
                    uninitialize: false,
                })
            } else if hr.is_ok() {
                Ok(Self { uninitialize: true })
            } else {
                Err(format!("CoInitializeEx failed: {hr:?}"))
            }
        }
    }

    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.uninitialize {
                unsafe { CoUninitialize() };
            }
        }
    }

    struct WindowSearch {
        needle: String,
        found: Vec<HWND>,
    }

    unsafe extern "system" fn enum_window_callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if lparam.0 == 0 {
            return BOOL(0);
        }
        let search = &mut *(lparam.0 as *mut WindowSearch);
        if IsWindowVisible(hwnd).as_bool() {
            let title = window_title(hwnd);
            if !title.is_empty() && title.to_lowercase().contains(&search.needle) {
                search.found.push(hwnd);
            }
        }
        BOOL(1)
    }

    fn find_windows_by_title(needle: &str) -> Vec<HWND> {
        let needle = needle.trim();
        if needle.is_empty() {
            return Vec::new();
        }
        let mut search = WindowSearch {
            needle: needle.to_lowercase(),
            found: Vec::new(),
        };
        unsafe {
            let _ = EnumWindows(
                Some(enum_window_callback),
                LPARAM(&mut search as *mut WindowSearch as isize),
            );
        }
        search.found
    }

    fn window_title(hwnd: HWND) -> String {
        unsafe {
            let len = GetWindowTextLengthW(hwnd);
            if len <= 0 {
                return String::new();
            }
            let mut buffer = vec![0u16; len as usize + 1];
            let copied = GetWindowTextW(hwnd, &mut buffer);
            if copied <= 0 {
                return String::new();
            }
            String::from_utf16_lossy(&buffer[..copied as usize])
        }
    }

    fn get_tree(args: &Value) -> Result<Value, String> {
        let started = Instant::now();
        let max_items = max_tree_items(args);
        let query = arg_string(args, "query").to_lowercase();
        let window_filter = arg_string(args, "window");

        let _com = ComGuard::new()?;
        let uia: IUIAutomation = unsafe {
            CoCreateInstance(&CUIAutomation8, None::<&IUnknown>, CLSCTX_INPROC_SERVER).or_else(
                |_| CoCreateInstance(&CUIAutomation, None::<&IUnknown>, CLSCTX_INPROC_SERVER),
            )
        }
        .map_err(|error| {
            format!("CoCreateInstance(CUIAutomation8/CUIAutomation) failed: {error}")
        })?;

        let mut candidate_hwnds = find_windows_by_title(&window_filter);
        if candidate_hwnds.is_empty() {
            let fg = unsafe { GetForegroundWindow() };
            if !fg.is_invalid() {
                candidate_hwnds.push(fg);
            }
        }
        if candidate_hwnds.is_empty() {
            return Err("no active window found".to_string());
        }

        let condition = unsafe { uia.CreateTrueCondition() }
            .map_err(|error| format!("CreateTrueCondition failed: {error}"))?;

        let walker = unsafe { uia.ControlViewWalker() }.ok();

        let walk_descendants =
            |root: &windows::Win32::UI::Accessibility::IUIAutomationElement,
             limit: usize|
             -> Vec<windows::Win32::UI::Accessibility::IUIAutomationElement> {
                let mut out = Vec::new();
                if let Some(ref w) = walker {
                    let mut queue = std::collections::VecDeque::new();
                    queue.push_back(root.clone());
                    while let Some(curr) = queue.pop_front() {
                        let mut child = unsafe { w.GetFirstChildElement(&curr) }.ok();
                        while let Some(c) = child {
                            out.push(c.clone());
                            if out.len() >= limit {
                                return out;
                            }
                            queue.push_back(c.clone());
                            child = unsafe { w.GetNextSiblingElement(&c) }.ok();
                        }
                    }
                }
                if out.len() <= 1 {
                    if let Ok(arr) = unsafe { root.FindAll(TreeScope_Descendants, &condition) } {
                        let len = unsafe { arr.Length() }.unwrap_or(0).max(0) as usize;
                        if len > out.len() {
                            out.clear();
                            for idx in 0..len.min(limit) {
                                if let Ok(el) = unsafe { arr.GetElement(idx as i32) } {
                                    out.push(el);
                                }
                            }
                        }
                    }
                }
                out
            };

        // Expand UWP ApplicationFrameWindow candidates with their child
        // `Windows.UI.Core.CoreWindow` HWND so COM UIA can traverse XAML descendants
        // directly across the ApplicationFrameHost/AppContainer boundary.
        let core_class_wide: Vec<u16> = "Windows.UI.Core.CoreWindow\0".encode_utf16().collect();
        let mut expanded_hwnds: Vec<HWND> = Vec::with_capacity(candidate_hwnds.len() * 2);
        for cand in &candidate_hwnds {
            if cand.is_invalid() {
                continue;
            }
            expanded_hwnds.push(*cand);
            let core_hwnd = unsafe {
                FindWindowExW(
                    *cand,
                    HWND::default(),
                    PCWSTR(core_class_wide.as_ptr()),
                    PCWSTR::null(),
                )
            };
            if let Ok(ch) = core_hwnd {
                if !ch.is_invalid() {
                    expanded_hwnds.push(ch);
                }
            }
        }

        let scan_limit = (max_items * 6).clamp(256, 2000);
        let mut chosen: Option<(
            HWND,
            windows::Win32::UI::Accessibility::IUIAutomationElement,
            Vec<windows::Win32::UI::Accessibility::IUIAutomationElement>,
        )> = None;
        for cand in &expanded_hwnds {
            if cand.is_invalid() {
                continue;
            }
            let Ok(elem) = (unsafe { uia.ElementFromHandle(*cand) }) else {
                continue;
            };
            let nodes = walk_descendants(&elem, scan_limit);
            if nodes.len() > 1 {
                chosen = Some((*cand, elem, nodes));
                break;
            }
            if chosen.is_none() {
                chosen = Some((*cand, elem, nodes));
            }
        }

        let (hwnd, root_element, raw_nodes) = match chosen {
            Some(c) => c,
            None => {
                let fallback_hwnd = candidate_hwnds[0];
                let root = unsafe { uia.GetFocusedElement() }
                    .or_else(|_| unsafe { uia.GetRootElement() })
                    .map_err(|_| "no active window found".to_string())?;
                let nodes = walk_descendants(&root, scan_limit);
                (fallback_hwnd, root, nodes)
            }
        };

        let window_name = unsafe { root_element.CurrentName() }
            .ok()
            .map(|name| name.to_string())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| window_title(hwnd));

        let mut elements = Vec::new();
        for element in raw_nodes {
            if elements.len() >= max_items {
                break;
            }
            if unsafe { element.CurrentIsOffscreen() }
                .map(|value| value.as_bool())
                .unwrap_or(false)
            {
                continue;
            }

            let rect = match unsafe { element.CurrentBoundingRectangle() } {
                Ok(rect) => rect,
                Err(_) => continue,
            };
            let width = rect.right.saturating_sub(rect.left);
            let height = rect.bottom.saturating_sub(rect.top);
            if width <= 2 || height <= 2 {
                continue;
            }

            let name = match unsafe { element.CurrentName() } {
                Ok(name) => collapse_whitespace(&name.to_string()),
                Err(_) => continue,
            };
            if name.is_empty() {
                continue;
            }
            if !query.is_empty() && !name.to_lowercase().contains(&query) {
                continue;
            }

            let control_type = unsafe { element.CurrentControlType() }
                .map(|value| control_type_name(value.0))
                .unwrap_or("Unknown");
            let enabled = unsafe { element.CurrentIsEnabled() }
                .map(|value| value.as_bool())
                .unwrap_or(false);

            elements.push(json!({
                "name": truncate_chars(&name, 90),
                "control_type": control_type,
                "x": rect.left.saturating_add(width / 2),
                "y": rect.top.saturating_add(height / 2),
                "width": width,
                "height": height,
                "enabled": enabled
            }));
        }

        let count = elements.len();
        Ok(json!({
            "ok": true,
            "action": "get_tree",
            "elements": elements,
            "count": count,
            "window": window_name,
            "backend": "windows-uia",
            "elapsed_ms": started.elapsed().as_millis() as u64
        }))
    }

    fn control_type_name(id: i32) -> &'static str {
        match id {
            50000 => "Button",
            50001 => "Calendar",
            50002 => "CheckBox",
            50003 => "ComboBox",
            50004 => "Edit",
            50005 => "Hyperlink",
            50006 => "Image",
            50007 => "ListItem",
            50008 => "List",
            50009 => "Menu",
            50010 => "MenuBar",
            50011 => "MenuItem",
            50012 => "ProgressBar",
            50013 => "RadioButton",
            50014 => "ScrollBar",
            50015 => "Slider",
            50016 => "Spinner",
            50017 => "StatusBar",
            50018 => "Tab",
            50019 => "TabItem",
            50020 => "Text",
            50021 => "ToolBar",
            50022 => "ToolTip",
            50023 => "Tree",
            50024 => "TreeItem",
            50025 => "Custom",
            50026 => "Group",
            50027 => "Thumb",
            50028 => "DataGrid",
            50029 => "DataItem",
            50030 => "Document",
            50031 => "SplitButton",
            50032 => "Window",
            50033 => "Pane",
            50034 => "Header",
            50035 => "HeaderItem",
            50036 => "Table",
            50037 => "TitleBar",
            50038 => "Separator",
            _ => "Unknown",
        }
    }

    fn uia_element_matches(
        el: &IUIAutomationElement,
        want_name: Option<&str>,
        want_type: Option<&str>,
    ) -> (bool, String, &'static str) {
        let name = unsafe { el.CurrentName() }
            .ok()
            .map(|n| collapse_whitespace(&n.to_string()))
            .unwrap_or_default();
        let ctype = unsafe { el.CurrentControlType() }
            .map(|v| control_type_name(v.0))
            .unwrap_or("Unknown");
        if let Some(wt) = want_type.map(str::trim).filter(|s| !s.is_empty()) {
            if !ctype.eq_ignore_ascii_case(wt) {
                return (false, name, ctype);
            }
        }
        if let Some(wn) = want_name.map(str::trim).filter(|s| !s.is_empty()) {
            let nl = name.to_lowercase();
            let wl = wn.to_lowercase();
            if nl.is_empty() || (!nl.contains(&wl) && !wl.contains(&nl)) {
                return (false, name, ctype);
            }
        }
        (true, name, ctype)
    }

    fn exec_single_pattern(
        el: &IUIAutomationElement,
        pattern_name: &'static str,
    ) -> Option<&'static str> {
        match pattern_name {
            "invoke" => {
                let pat: IUIAutomationInvokePattern =
                    unsafe { el.GetCurrentPatternAs(UIA_InvokePatternId) }.ok()?;
                unsafe { pat.Invoke() }.ok()?;
                Some("InvokePattern")
            }
            "toggle" => {
                let pat: IUIAutomationTogglePattern =
                    unsafe { el.GetCurrentPatternAs(UIA_TogglePatternId) }.ok()?;
                unsafe { pat.Toggle() }.ok()?;
                Some("TogglePattern")
            }
            "select" => {
                let pat: IUIAutomationSelectionItemPattern =
                    unsafe { el.GetCurrentPatternAs(UIA_SelectionItemPatternId) }.ok()?;
                unsafe { pat.Select() }.ok()?;
                Some("SelectionItemPattern")
            }
            "expand_collapse" => {
                let pat: IUIAutomationExpandCollapsePattern =
                    unsafe { el.GetCurrentPatternAs(UIA_ExpandCollapsePatternId) }.ok()?;
                let state = unsafe { pat.CurrentExpandCollapseState() }.ok()?;
                if state == ExpandCollapseState_Expanded {
                    unsafe { pat.Collapse() }.ok()?;
                    Some("ExpandCollapsePattern.Collapse")
                } else {
                    unsafe { pat.Expand() }.ok()?;
                    Some("ExpandCollapsePattern.Expand")
                }
            }
            _ => None,
        }
    }

    fn run_pattern_on_element(
        el: &IUIAutomationElement,
        ctype: &str,
        op: &UiaPatternOp,
    ) -> Option<&'static str> {
        let enabled = unsafe { el.CurrentIsEnabled() }
            .map(|v| v.as_bool())
            .unwrap_or(false);
        if !enabled {
            return None;
        }
        match op {
            UiaPatternOp::SetValue(text) => {
                let pat: IUIAutomationValuePattern =
                    unsafe { el.GetCurrentPatternAs(UIA_ValuePatternId) }.ok()?;
                let read_only = unsafe { pat.CurrentIsReadOnly() }
                    .map(|v| v.as_bool())
                    .unwrap_or(false);
                if read_only {
                    return None;
                }
                let bstr = BSTR::from(text.as_str());
                unsafe { pat.SetValue(&bstr) }.ok()?;
                Some("ValuePattern.SetValue")
            }
            UiaPatternOp::Invoke => exec_single_pattern(el, "invoke"),
            UiaPatternOp::Toggle => exec_single_pattern(el, "toggle"),
            UiaPatternOp::Select => exec_single_pattern(el, "select"),
            UiaPatternOp::Expand => {
                let pat: IUIAutomationExpandCollapsePattern =
                    unsafe { el.GetCurrentPatternAs(UIA_ExpandCollapsePatternId) }.ok()?;
                unsafe { pat.Expand() }.ok()?;
                Some("ExpandCollapsePattern.Expand")
            }
            UiaPatternOp::Collapse => {
                let pat: IUIAutomationExpandCollapsePattern =
                    unsafe { el.GetCurrentPatternAs(UIA_ExpandCollapsePatternId) }.ok()?;
                unsafe { pat.Collapse() }.ok()?;
                Some("ExpandCollapsePattern.Collapse")
            }
            UiaPatternOp::AutoClick => {
                for &pat_name in auto_click_pattern_order(ctype) {
                    if let Some(used) = exec_single_pattern(el, pat_name) {
                        return Some(used);
                    }
                }
                None
            }
        }
    }

    pub(super) fn try_uia_pattern_action(
        req: &UiaPatternRequest<'_>,
    ) -> Result<Option<UiaPatternResult>, String> {
        if !is_interactive_session() {
            return Ok(None);
        }
        let started = Instant::now();
        let _dpi_guard = crate::gui_safety::DpiAwarenessGuard::enter();
        let _com = ComGuard::new()?;
        let uia: IUIAutomation = unsafe {
            CoCreateInstance(&CUIAutomation8, None::<&IUnknown>, CLSCTX_INPROC_SERVER).or_else(
                |_| CoCreateInstance(&CUIAutomation, None::<&IUnknown>, CLSCTX_INPROC_SERVER),
            )
        }
        .map_err(|error| {
            format!("CoCreateInstance(CUIAutomation8/CUIAutomation) failed: {error}")
        })?;

        let walker = unsafe { uia.ControlViewWalker() }.ok();

        // Fast O(1) hit-test path when coordinates are known (typically <2ms).
        if let (Some(x), Some(y)) = (req.x, req.y) {
            if let Ok(mut curr) = unsafe { uia.ElementFromPoint(POINT { x, y }) } {
                for _depth in 0..=3 {
                    let (matched, el_name, ctype) =
                        uia_element_matches(&curr, req.name, req.control_type);
                    if matched {
                        if let Some(pattern) = run_pattern_on_element(&curr, ctype, &req.op) {
                            return Ok(Some(UiaPatternResult {
                                pattern,
                                element_name: el_name,
                                control_type: ctype.to_string(),
                                elapsed_ms: started.elapsed().as_millis() as u64,
                            }));
                        }
                    }
                    let Some(ref w) = walker else {
                        break;
                    };
                    match unsafe { w.GetParentElement(&curr) } {
                        Ok(parent) => curr = parent,
                        Err(_) => break,
                    }
                }
            }
        }

        // Fallback: scoped window tree search when name is provided.
        let Some(want_name) = req.name.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        let window_filter = req.window.unwrap_or("");
        let mut candidate_hwnds = find_windows_by_title(window_filter);
        if candidate_hwnds.is_empty() {
            let fg = unsafe { GetForegroundWindow() };
            if !fg.is_invalid() {
                candidate_hwnds.push(fg);
            }
        }
        let Some(ref w) = walker else {
            return Ok(None);
        };

        for hwnd in candidate_hwnds.into_iter().take(2) {
            if hwnd.is_invalid() {
                continue;
            }
            let Ok(root) = (unsafe { uia.ElementFromHandle(hwnd) }) else {
                continue;
            };
            let mut queue = std::collections::VecDeque::new();
            queue.push_back(root);
            let mut visited = 0usize;
            while let Some(node) = queue.pop_front() {
                let mut child = unsafe { w.GetFirstChildElement(&node) }.ok();
                while let Some(c) = child {
                    visited += 1;
                    let offscreen = unsafe { c.CurrentIsOffscreen() }
                        .map(|v| v.as_bool())
                        .unwrap_or(false);
                    if !offscreen {
                        let (matched, el_name, ctype) =
                            uia_element_matches(&c, Some(want_name), req.control_type);
                        if matched {
                            if let Some(pattern) = run_pattern_on_element(&c, ctype, &req.op) {
                                return Ok(Some(UiaPatternResult {
                                    pattern,
                                    element_name: el_name,
                                    control_type: ctype.to_string(),
                                    elapsed_ms: started.elapsed().as_millis() as u64,
                                }));
                            }
                        }
                    }
                    if visited >= 350 {
                        return Ok(None);
                    }
                    queue.push_back(c.clone());
                    child = unsafe { w.GetNextSiblingElement(&c) }.ok();
                }
            }
        }

        Ok(None)
    }
}

// ---------------------------------------------------------------------------
// macOS (CoreGraphics + Accessibility) backend
// ---------------------------------------------------------------------------

#[cfg(target_os = "macos")]
mod macos_backend {
    use super::*;

    use std::collections::{HashSet, VecDeque};
    use std::ffi::{c_char, c_ulong, c_void, CStr};

    type CFTypeRef = *const c_void;
    type CFAllocatorRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFArrayRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFNumberRef = *const c_void;
    type CFBooleanRef = *const c_void;
    type AXUIElementRef = *const c_void;
    type AXValueRef = *const c_void;
    type CGEventRef = *mut c_void;
    type CGEventSourceRef = *const c_void;
    type CGDirectDisplayID = u32;
    type CGEventType = u32;
    type CGMouseButton = u32;
    type CGEventTapLocation = u32;
    type CGEventField = u32;
    type CGEventFlags = u64;
    type CGScrollEventUnit = u32;
    type CGKeyCode = u16;
    type CGWindowListOption = u32;
    type CGWindowID = u32;
    type CFIndex = isize;
    type CFTypeID = usize;
    type CFStringEncoding = u32;
    type CFNumberType = isize;
    type AXError = i32;
    type AXValueType = u32;
    type PidT = i32;

    const K_CG_HID_EVENT_TAP: CGEventTapLocation = 0;

    const K_CG_EVENT_LEFT_MOUSE_DOWN: CGEventType = 1;
    const K_CG_EVENT_LEFT_MOUSE_UP: CGEventType = 2;
    const K_CG_EVENT_RIGHT_MOUSE_DOWN: CGEventType = 3;
    const K_CG_EVENT_RIGHT_MOUSE_UP: CGEventType = 4;
    const K_CG_EVENT_MOUSE_MOVED: CGEventType = 5;
    const K_CG_EVENT_LEFT_MOUSE_DRAGGED: CGEventType = 6;
    const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: CGEventType = 7;
    const K_CG_EVENT_OTHER_MOUSE_DOWN: CGEventType = 25;
    const K_CG_EVENT_OTHER_MOUSE_UP: CGEventType = 26;
    const K_CG_EVENT_OTHER_MOUSE_DRAGGED: CGEventType = 27;

    const K_CG_MOUSE_BUTTON_LEFT: CGMouseButton = 0;
    const K_CG_MOUSE_BUTTON_RIGHT: CGMouseButton = 1;
    const K_CG_MOUSE_BUTTON_CENTER: CGMouseButton = 2;

    const K_CG_MOUSE_EVENT_CLICK_STATE: CGEventField = 1;
    const K_CG_SCROLL_EVENT_UNIT_LINE: CGScrollEventUnit = 1;

    pub(super) const K_CG_EVENT_FLAG_MASK_SHIFT: CGEventFlags = 0x0002_0000;
    pub(super) const K_CG_EVENT_FLAG_MASK_CONTROL: CGEventFlags = 0x0004_0000;
    pub(super) const K_CG_EVENT_FLAG_MASK_ALTERNATE: CGEventFlags = 0x0008_0000;
    pub(super) const K_CG_EVENT_FLAG_MASK_COMMAND: CGEventFlags = 0x0010_0000;

    const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: CGWindowListOption = 1 << 0;
    const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: CGWindowListOption = 1 << 4;
    const K_CG_NULL_WINDOW_ID: CGWindowID = 0;

    const K_CF_STRING_ENCODING_UTF8: CFStringEncoding = 0x0800_0100;
    const K_CF_NUMBER_SINT32_TYPE: CFNumberType = 3;
    const K_AX_ERROR_SUCCESS: AXError = 0;
    const K_AX_VALUE_TYPE_CGPOINT: AXValueType = 1;
    const K_AX_VALUE_TYPE_CGSIZE: AXValueType = 2;

    const K_VK_RETURN: CGKeyCode = 0x24;
    const K_VK_TAB: CGKeyCode = 0x30;

    const MAX_UNICODE_CHUNK_UNITS: usize = 20;
    const MAX_AX_DEPTH: usize = 32;
    const MAX_AX_VISITS: usize = 3000;

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    struct CGSize {
        width: f64,
        height: f64,
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        static kCGWindowLayer: CFStringRef;
        static kCGWindowOwnerPID: CFStringRef;
        static kCGWindowOwnerName: CFStringRef;
        static kCGWindowName: CFStringRef;

        fn CGMainDisplayID() -> CGDirectDisplayID;
        fn CGDisplayPixelsWide(display: CGDirectDisplayID) -> usize;
        fn CGDisplayPixelsHigh(display: CGDirectDisplayID) -> usize;
        fn CGPreflightPostEventAccess() -> bool;

        fn CGEventCreate(source: CGEventSourceRef) -> CGEventRef;
        fn CGEventCreateMouseEvent(
            source: CGEventSourceRef,
            mouse_type: CGEventType,
            mouse_cursor_position: CGPoint,
            mouse_button: CGMouseButton,
        ) -> CGEventRef;
        fn CGEventCreateKeyboardEvent(
            source: CGEventSourceRef,
            virtual_key: CGKeyCode,
            key_down: bool,
        ) -> CGEventRef;
        fn CGEventCreateScrollWheelEvent2(
            source: CGEventSourceRef,
            units: CGScrollEventUnit,
            wheel_count: u32,
            wheel1: i32,
            wheel2: i32,
            wheel3: i32,
        ) -> CGEventRef;

        fn CGEventGetLocation(event: CGEventRef) -> CGPoint;
        fn CGEventSetIntegerValueField(event: CGEventRef, field: CGEventField, value: i64);
        fn CGEventSetFlags(event: CGEventRef, flags: CGEventFlags);
        fn CGEventKeyboardSetUnicodeString(
            event: CGEventRef,
            string_length: c_ulong,
            unicode_string: *const u16,
        );
        fn CGEventPost(tap: CGEventTapLocation, event: CGEventRef);

        fn CGWindowListCopyWindowInfo(
            option: CGWindowListOption,
            relative_to_window: CGWindowID,
        ) -> CFArrayRef;
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrusted() -> bool;
        fn AXUIElementGetTypeID() -> CFTypeID;
        fn AXUIElementCreateSystemWide() -> AXUIElementRef;
        fn AXUIElementCreateApplication(pid: PidT) -> AXUIElementRef;
        fn AXUIElementCopyAttributeValue(
            element: AXUIElementRef,
            attribute: CFStringRef,
            value: *mut CFTypeRef,
        ) -> AXError;
        fn AXValueGetTypeID() -> CFTypeID;
        fn AXValueGetValue(
            value: AXValueRef,
            the_type: AXValueType,
            value_ptr: *mut c_void,
        ) -> bool;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFRelease(cf: CFTypeRef);
        fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
        fn CFGetTypeID(cf: CFTypeRef) -> CFTypeID;

        fn CFStringGetTypeID() -> CFTypeID;
        fn CFStringCreateWithBytes(
            alloc: CFAllocatorRef,
            bytes: *const u8,
            num_bytes: CFIndex,
            encoding: CFStringEncoding,
            is_external_representation: u8,
        ) -> CFStringRef;
        fn CFStringGetLength(the_string: CFStringRef) -> CFIndex;
        fn CFStringGetMaximumSizeForEncoding(
            length: CFIndex,
            encoding: CFStringEncoding,
        ) -> CFIndex;
        fn CFStringGetCString(
            the_string: CFStringRef,
            buffer: *mut c_char,
            buffer_size: CFIndex,
            encoding: CFStringEncoding,
        ) -> u8;

        fn CFArrayGetTypeID() -> CFTypeID;
        fn CFArrayGetCount(the_array: CFArrayRef) -> CFIndex;
        fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: CFIndex) -> *const c_void;

        fn CFDictionaryGetTypeID() -> CFTypeID;
        fn CFDictionaryGetValue(the_dict: CFDictionaryRef, key: *const c_void) -> *const c_void;

        fn CFNumberGetTypeID() -> CFTypeID;
        fn CFNumberGetValue(
            number: CFNumberRef,
            the_type: CFNumberType,
            value_ptr: *mut c_void,
        ) -> u8;

        fn CFBooleanGetTypeID() -> CFTypeID;
        fn CFBooleanGetValue(boolean: CFBooleanRef) -> u8;
    }

    /// RAII guard for owned CoreFoundation (`CFTypeRef`) references.
    struct OwnedCF(CFTypeRef);

    impl OwnedCF {
        unsafe fn from_raw(ptr: CFTypeRef) -> Option<Self> {
            if ptr.is_null() {
                None
            } else {
                Some(Self(ptr))
            }
        }

        fn as_ptr(&self) -> CFTypeRef {
            self.0
        }
    }

    impl Drop for OwnedCF {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CFRelease(self.0) };
            }
        }
    }

    /// Return `true` when macOS reports a valid main display for the session.
    pub(super) fn has_gui_session() -> bool {
        unsafe { CGMainDisplayID() != 0 }
    }

    /// Execute one `desktop_input` action via macOS CoreGraphics / Accessibility.
    pub(super) fn execute(action: &str, args: &Value) -> Result<Value, String> {
        match action {
            "get_cursor" => get_cursor(),
            "get_tree" => get_tree(args),
            "move" => move_pointer(args),
            "click" => click(args),
            "drag" => drag(args),
            "scroll" => scroll(args),
            "type_text" => type_text(args),
            "key_press" => key_press(args),
            other => Err(format!("unhandled action {other:?}")),
        }
    }

    fn ensure_gui_session() -> Result<CGDirectDisplayID, String> {
        let display_id = unsafe { CGMainDisplayID() };
        if display_id == 0 {
            return Err("no active macOS GUI display session".to_string());
        }
        Ok(display_id)
    }

    fn ensure_post_event_access() -> Result<(), String> {
        ensure_gui_session()?;
        if !unsafe { CGPreflightPostEventAccess() || AXIsProcessTrusted() } {
            return Err(
                "macOS Accessibility permission is required for desktop_input. \
                 Grant Accessibility access to this application in \
                 System Settings -> Privacy & Security -> Accessibility."
                    .to_string(),
            );
        }
        Ok(())
    }

    fn ensure_accessibility_trusted() -> Result<(), String> {
        ensure_gui_session()?;
        if !unsafe { AXIsProcessTrusted() } {
            return Err(
                "macOS Accessibility permission is required for desktop_input get_tree. \
                 Grant Accessibility access to this application in \
                 System Settings -> Privacy & Security -> Accessibility."
                    .to_string(),
            );
        }
        Ok(())
    }

    fn get_cursor() -> Result<Value, String> {
        let display_id = ensure_gui_session()?;
        let event =
            unsafe { OwnedCF::from_raw(CGEventCreate(std::ptr::null())) }.ok_or_else(|| {
                "CGEventCreate returned null (no active macOS GUI session)".to_string()
            })?;
        let location = unsafe { CGEventGetLocation(event.as_ptr() as CGEventRef) };
        let width = unsafe { CGDisplayPixelsWide(display_id) };
        let height = unsafe { CGDisplayPixelsHigh(display_id) };

        Ok(json!({
            "ok": true,
            "action": "get_cursor",
            "x": location.x.round() as i64,
            "y": location.y.round() as i64,
            "screen": {
                "width": width,
                "height": height
            }
        }))
    }

    fn active_hid_transport() -> Result<Option<crate::hid_macos::MacOsHidTransport>, String> {
        let cfg = crate::hid_input::active_hid_config();
        let transport = crate::hid_macos::MacOsHidTransport::new(
            crate::hid_macos::resolve_macos_socket_path(&cfg),
        );
        match crate::hid_input::resolve_backend_with_transport(&cfg, &transport)? {
            crate::hid_input::ResolvedBackend::HidDriver => Ok(Some(transport)),
            crate::hid_input::ResolvedBackend::OsApi => Ok(None),
        }
    }

    fn hid_send(
        transport: &dyn crate::hid_input::HidTransport,
        cmd: &crate::hid_input::HidBrokerCommand,
    ) -> Result<(), String> {
        let resp = transport.send(cmd)?;
        if resp.ok {
            Ok(())
        } else {
            Err(resp
                .error
                .unwrap_or_else(|| "macOS HID broker rejected command".to_string()))
        }
    }

    fn hid_mouse_button(button: MouseButton) -> crate::hid_input::HidMouseButton {
        match button {
            MouseButton::Left => crate::hid_input::HidMouseButton::Left,
            MouseButton::Right => crate::hid_input::HidMouseButton::Right,
            MouseButton::Middle => crate::hid_input::HidMouseButton::Middle,
        }
    }

    fn hid_move(
        transport: &dyn crate::hid_input::HidTransport,
        x: i32,
        y: i32,
    ) -> Result<(), String> {
        let display_id = ensure_gui_session()?;
        let width = unsafe { CGDisplayPixelsWide(display_id) }.max(1) as i32;
        let height = unsafe { CGDisplayPixelsHigh(display_id) }.max(1) as i32;
        let bounds = crate::gui_safety::VirtualDesktopBounds {
            left: 0,
            top: 0,
            width,
            height,
        };
        let (hx, hy) = crate::hid_input::pixel_to_hid_abs(x, y, bounds);
        hid_send(
            transport,
            &crate::hid_input::HidBrokerCommand::MoveAbs { x: hx, y: hy },
        )
    }

    fn move_pointer(args: &Value) -> Result<Value, String> {
        let x = required_i32(args, "x")?;
        let y = required_i32(args, "y")?;
        let hid = active_hid_transport()?;
        let backend = if let Some(transport) = hid.as_ref() {
            hid_move(transport, x, y)?;
            "hid_driver"
        } else {
            ensure_post_event_access()?;
            post_mouse_event(
                K_CG_EVENT_MOUSE_MOVED,
                CGPoint {
                    x: f64::from(x),
                    y: f64::from(y),
                },
                K_CG_MOUSE_BUTTON_LEFT,
                None,
            )?;
            "os_api"
        };
        Ok(json!({ "ok": true, "action": "move", "x": x, "y": y, "backend": backend }))
    }

    fn click(args: &Value) -> Result<Value, String> {
        let x = required_i32(args, "x")?;
        let y = required_i32(args, "y")?;
        let button = mouse_button(args)?;
        let count = click_count(args)?;
        let hid = active_hid_transport()?;

        let backend = if let Some(transport) = hid.as_ref() {
            let hbtn = hid_mouse_button(button);
            hid_move(transport, x, y)?;
            for _ in 0..count {
                hid_send(
                    transport,
                    &crate::hid_input::HidBrokerCommand::MouseButton {
                        button: hbtn,
                        down: true,
                    },
                )?;
                hid_send(
                    transport,
                    &crate::hid_input::HidBrokerCommand::MouseButton {
                        button: hbtn,
                        down: false,
                    },
                )?;
            }
            "hid_driver"
        } else {
            ensure_post_event_access()?;
            let point = CGPoint {
                x: f64::from(x),
                y: f64::from(y),
            };
            let (down_type, up_type, _, cg_button) = mouse_button_mapping(button);

            post_mouse_event(K_CG_EVENT_MOUSE_MOVED, point, K_CG_MOUSE_BUTTON_LEFT, None)?;
            for click_num in 1..=count {
                let click_state = Some(i64::from(click_num));
                post_mouse_event(down_type, point, cg_button, click_state)?;
                post_mouse_event(up_type, point, cg_button, click_state)?;
            }
            "os_api"
        };

        Ok(json!({
            "ok": true,
            "action": "click",
            "x": x,
            "y": y,
            "button": button.as_str(),
            "count": count,
            "backend": backend
        }))
    }

    fn drag(args: &Value) -> Result<Value, String> {
        let x = required_i32(args, "x")?;
        let y = required_i32(args, "y")?;
        let to_x = required_i32(args, "to_x")?;
        let to_y = required_i32(args, "to_y")?;
        let button = mouse_button(args)?;
        let hid = active_hid_transport()?;

        let backend = if let Some(transport) = hid.as_ref() {
            let hbtn = hid_mouse_button(button);
            hid_move(transport, x, y)?;
            hid_send(
                transport,
                &crate::hid_input::HidBrokerCommand::MouseButton {
                    button: hbtn,
                    down: true,
                },
            )?;
            std::thread::sleep(Duration::from_millis(50));
            if let Err(error) = hid_move(transport, to_x, to_y) {
                let _ = hid_send(
                    transport,
                    &crate::hid_input::HidBrokerCommand::MouseButton {
                        button: hbtn,
                        down: false,
                    },
                );
                return Err(error);
            }
            hid_send(
                transport,
                &crate::hid_input::HidBrokerCommand::MouseButton {
                    button: hbtn,
                    down: false,
                },
            )?;
            "hid_driver"
        } else {
            ensure_post_event_access()?;
            let start = CGPoint {
                x: f64::from(x),
                y: f64::from(y),
            };
            let end = CGPoint {
                x: f64::from(to_x),
                y: f64::from(to_y),
            };
            let (down_type, up_type, drag_type, cg_button) = mouse_button_mapping(button);

            post_mouse_event(K_CG_EVENT_MOUSE_MOVED, start, K_CG_MOUSE_BUTTON_LEFT, None)?;
            post_mouse_event(down_type, start, cg_button, Some(1))?;
            std::thread::sleep(Duration::from_millis(50));

            if let Err(error) = post_mouse_event(drag_type, end, cg_button, Some(1)) {
                let _ = post_mouse_event(up_type, end, cg_button, Some(1));
                return Err(error);
            }
            post_mouse_event(up_type, end, cg_button, Some(1))?;
            "os_api"
        };

        Ok(json!({
            "ok": true,
            "action": "drag",
            "x": x,
            "y": y,
            "to_x": to_x,
            "to_y": to_y,
            "button": button.as_str(),
            "backend": backend
        }))
    }

    fn scroll(args: &Value) -> Result<Value, String> {
        let delta_y = optional_i64(args, "delta_y")?.unwrap_or(0);
        let delta_x = optional_i64(args, "delta_x")?.unwrap_or(0);
        if delta_y == 0 && delta_x == 0 {
            return Err("scroll requires non-zero delta_y or delta_x".to_string());
        }
        let hid = active_hid_transport()?;

        let backend = if let Some(transport) = hid.as_ref() {
            if let (Some(x), Some(y)) = (optional_i32(args, "x")?, optional_i32(args, "y")?) {
                hid_move(transport, x, y)?;
            }
            let dy = delta_y.clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16;
            let dx = delta_x.clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16;
            hid_send(
                transport,
                &crate::hid_input::HidBrokerCommand::Wheel {
                    delta_y: dy,
                    delta_x: dx,
                },
            )?;
            "hid_driver"
        } else {
            ensure_post_event_access()?;
            if let (Some(x), Some(y)) = (optional_i32(args, "x")?, optional_i32(args, "y")?) {
                post_mouse_event(
                    K_CG_EVENT_MOUSE_MOVED,
                    CGPoint {
                        x: f64::from(x),
                        y: f64::from(y),
                    },
                    K_CG_MOUSE_BUTTON_LEFT,
                    None,
                )?;
            }

            let (wheel_y, wheel_x) = scroll_wheel_axes(delta_y, delta_x);

            let event = unsafe {
                OwnedCF::from_raw(CGEventCreateScrollWheelEvent2(
                    std::ptr::null(),
                    K_CG_SCROLL_EVENT_UNIT_LINE,
                    2,
                    wheel_y,
                    wheel_x,
                    0,
                ) as CFTypeRef)
            }
            .ok_or_else(|| "CGEventCreateScrollWheelEvent2 returned null".to_string())?;
            unsafe { CGEventPost(K_CG_HID_EVENT_TAP, event.as_ptr() as CGEventRef) };
            "os_api"
        };

        Ok(json!({
            "ok": true,
            "action": "scroll",
            "delta_y": delta_y,
            "delta_x": delta_x,
            "backend": backend
        }))
    }

    /// Convert cross-platform scroll deltas into CoreGraphics `(wheel1, wheel2)`
    /// line-scroll axes.
    ///
    /// CoreGraphics uses `wheel1 > 0` for scrolling up (matching Windows
    /// `MOUSEEVENTF_WHEEL` and X11 button 4) and `wheel2 < 0` for scrolling
    /// right (opposite to Windows `MOUSEEVENTF_HWHEEL` / X11 button 7, so
    /// `delta_x` is negated).
    pub(super) fn scroll_wheel_axes(delta_y: i64, delta_x: i64) -> (i32, i32) {
        let wheel_y = delta_y.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        let wheel_x = delta_x
            .saturating_neg()
            .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        (wheel_y, wheel_x)
    }

    #[derive(Debug, PartialEq, Eq)]
    pub(super) enum TypeSegment {
        Unicode(Vec<u16>),
        KeyTap(CGKeyCode),
    }

    /// Split normalized text into Return/Tab key taps and UTF-16 chunks of at
    /// most `MAX_UNICODE_CHUNK_UNITS` code units without splitting surrogate pairs.
    pub(super) fn build_type_segments(text: &str) -> Vec<TypeSegment> {
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        let mut segments = Vec::new();
        let mut chunk = Vec::with_capacity(MAX_UNICODE_CHUNK_UNITS);
        let mut unit_buf = [0u16; 2];

        for ch in normalized.chars() {
            match ch {
                '\n' => {
                    if !chunk.is_empty() {
                        segments.push(TypeSegment::Unicode(std::mem::take(&mut chunk)));
                    }
                    segments.push(TypeSegment::KeyTap(K_VK_RETURN));
                }
                '\t' => {
                    if !chunk.is_empty() {
                        segments.push(TypeSegment::Unicode(std::mem::take(&mut chunk)));
                    }
                    segments.push(TypeSegment::KeyTap(K_VK_TAB));
                }
                _ => {
                    let encoded = ch.encode_utf16(&mut unit_buf);
                    if chunk.len() + encoded.len() > MAX_UNICODE_CHUNK_UNITS {
                        segments.push(TypeSegment::Unicode(std::mem::take(&mut chunk)));
                    }
                    chunk.extend_from_slice(encoded);
                }
            }
        }
        if !chunk.is_empty() {
            segments.push(TypeSegment::Unicode(chunk));
        }
        segments
    }

    fn type_text(args: &Value) -> Result<Value, String> {
        let text = required_text(args)?;
        let hid = active_hid_transport()?;

        if let Some(transport) = hid.as_ref() {
            let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
            let mapped: Option<Vec<(u8, bool)>> = normalized
                .chars()
                .map(crate::hid_linux::ascii_char_to_hid_usage)
                .collect();
            if let Some(steps) = mapped {
                for (usage, shift) in steps {
                    if shift {
                        hid_send(
                            transport,
                            &crate::hid_input::HidBrokerCommand::Key {
                                usage: 0xE1,
                                down: true,
                            },
                        )?;
                    }
                    hid_send(
                        transport,
                        &crate::hid_input::HidBrokerCommand::Key { usage, down: true },
                    )?;
                    hid_send(
                        transport,
                        &crate::hid_input::HidBrokerCommand::Key { usage, down: false },
                    )?;
                    if shift {
                        hid_send(
                            transport,
                            &crate::hid_input::HidBrokerCommand::Key {
                                usage: 0xE1,
                                down: false,
                            },
                        )?;
                    }
                }
                return Ok(json!({
                    "ok": true,
                    "action": "type_text",
                    "chars": text.chars().count(),
                    "backend": "hid_driver"
                }));
            }
            if crate::hid_input::active_hid_config().preference
                == crate::hid_input::InputBackendPreference::HidDriverOnly
            {
                return Err(
                    "hid_driver_only: text contains characters not mappable to US HID scan codes"
                        .to_string(),
                );
            }
        }

        ensure_post_event_access()?;
        for segment in build_type_segments(&text) {
            match segment {
                TypeSegment::Unicode(chunk) => post_unicode_chunk(&chunk)?,
                TypeSegment::KeyTap(keycode) => post_key_tap(keycode, 0)?,
            }
        }

        Ok(json!({
            "ok": true,
            "action": "type_text",
            "chars": text.chars().count(),
            "backend": "os_api"
        }))
    }

    fn post_unicode_chunk(chunk: &[u16]) -> Result<(), String> {
        if chunk.is_empty() {
            return Ok(());
        }
        for key_down in [true, false] {
            let event = unsafe {
                OwnedCF::from_raw(
                    CGEventCreateKeyboardEvent(std::ptr::null(), 0, key_down) as CFTypeRef
                )
            }
            .ok_or_else(|| "CGEventCreateKeyboardEvent returned null".to_string())?;
            let ev_ref = event.as_ptr() as CGEventRef;
            unsafe {
                CGEventSetFlags(ev_ref, 0);
                CGEventKeyboardSetUnicodeString(ev_ref, chunk.len() as c_ulong, chunk.as_ptr());
                CGEventPost(K_CG_HID_EVENT_TAP, ev_ref);
            }
        }
        Ok(())
    }

    fn key_press(args: &Value) -> Result<Value, String> {
        let names = split_key_names(args)?;
        let hid = active_hid_transport()?;

        if let Some(transport) = hid.as_ref() {
            let mut mods = Vec::new();
            let mut keys = Vec::new();
            for name in &names {
                let usage = crate::hid_linux::key_name_to_hid_usage(name)
                    .ok_or_else(|| format!("unknown key name for HID: {name:?}"))?;
                if (0xE0..=0xE7).contains(&usage) {
                    mods.push(usage);
                } else {
                    keys.push(usage);
                }
            }
            for &m in &mods {
                hid_send(
                    transport,
                    &crate::hid_input::HidBrokerCommand::Key {
                        usage: m,
                        down: true,
                    },
                )?;
            }
            for &k in &keys {
                hid_send(
                    transport,
                    &crate::hid_input::HidBrokerCommand::Key {
                        usage: k,
                        down: true,
                    },
                )?;
                hid_send(
                    transport,
                    &crate::hid_input::HidBrokerCommand::Key {
                        usage: k,
                        down: false,
                    },
                )?;
            }
            for &m in mods.iter().rev() {
                hid_send(
                    transport,
                    &crate::hid_input::HidBrokerCommand::Key {
                        usage: m,
                        down: false,
                    },
                )?;
            }
            return Ok(json!({
                "ok": true,
                "action": "key_press",
                "keys": names,
                "backend": "hid_driver"
            }));
        }

        ensure_post_event_access()?;

        let mut modifiers = Vec::new();
        let mut keys = Vec::new();
        for name in &names {
            let (keycode, flag) = key_name_to_macos_keycode_and_flag(name)
                .ok_or_else(|| format!("unknown key name: {name:?}"))?;
            if is_modifier_keycode(keycode) {
                modifiers.push((keycode, flag));
            } else {
                keys.push((keycode, flag));
            }
        }

        let mut active_flags: CGEventFlags = 0;
        for &(mod_keycode, mod_flag) in &modifiers {
            active_flags |= mod_flag;
            post_key_event(mod_keycode, true, active_flags)?;
        }

        for &(keycode, extra_flag) in &keys {
            post_key_tap(keycode, active_flags | extra_flag)?;
        }

        for (index, &(mod_keycode, _)) in modifiers.iter().enumerate().rev() {
            let remaining_flags = modifiers[..index]
                .iter()
                .fold(0u64, |acc, &(_, flag)| acc | flag);
            post_key_event(mod_keycode, false, remaining_flags)?;
        }

        Ok(json!({ "ok": true, "action": "key_press", "keys": names, "backend": "os_api" }))
    }

    fn mouse_button_mapping(
        button: MouseButton,
    ) -> (CGEventType, CGEventType, CGEventType, CGMouseButton) {
        match button {
            MouseButton::Left => (
                K_CG_EVENT_LEFT_MOUSE_DOWN,
                K_CG_EVENT_LEFT_MOUSE_UP,
                K_CG_EVENT_LEFT_MOUSE_DRAGGED,
                K_CG_MOUSE_BUTTON_LEFT,
            ),
            MouseButton::Right => (
                K_CG_EVENT_RIGHT_MOUSE_DOWN,
                K_CG_EVENT_RIGHT_MOUSE_UP,
                K_CG_EVENT_RIGHT_MOUSE_DRAGGED,
                K_CG_MOUSE_BUTTON_RIGHT,
            ),
            MouseButton::Middle => (
                K_CG_EVENT_OTHER_MOUSE_DOWN,
                K_CG_EVENT_OTHER_MOUSE_UP,
                K_CG_EVENT_OTHER_MOUSE_DRAGGED,
                K_CG_MOUSE_BUTTON_CENTER,
            ),
        }
    }

    fn post_mouse_event(
        mouse_type: CGEventType,
        point: CGPoint,
        button: CGMouseButton,
        click_state: Option<i64>,
    ) -> Result<(), String> {
        let event = unsafe {
            OwnedCF::from_raw(
                CGEventCreateMouseEvent(std::ptr::null(), mouse_type, point, button) as CFTypeRef,
            )
        }
        .ok_or_else(|| "CGEventCreateMouseEvent returned null".to_string())?;
        let ev_ref = event.as_ptr() as CGEventRef;
        unsafe {
            if let Some(state) = click_state {
                CGEventSetIntegerValueField(ev_ref, K_CG_MOUSE_EVENT_CLICK_STATE, state);
            }
            CGEventPost(K_CG_HID_EVENT_TAP, ev_ref);
        }
        Ok(())
    }

    fn post_key_event(
        keycode: CGKeyCode,
        key_down: bool,
        flags: CGEventFlags,
    ) -> Result<(), String> {
        let event = unsafe {
            OwnedCF::from_raw(
                CGEventCreateKeyboardEvent(std::ptr::null(), keycode, key_down) as CFTypeRef,
            )
        }
        .ok_or_else(|| "CGEventCreateKeyboardEvent returned null".to_string())?;
        let ev_ref = event.as_ptr() as CGEventRef;
        unsafe {
            CGEventSetFlags(ev_ref, flags);
            CGEventPost(K_CG_HID_EVENT_TAP, ev_ref);
        }
        Ok(())
    }

    fn post_key_tap(keycode: CGKeyCode, flags: CGEventFlags) -> Result<(), String> {
        post_key_event(keycode, true, flags)?;
        post_key_event(keycode, false, flags)
    }

    pub(super) fn is_modifier_keycode(keycode: CGKeyCode) -> bool {
        matches!(
            keycode,
            0x36 | 0x37 | 0x38 | 0x3A | 0x3B | 0x3C | 0x3D | 0x3E
        )
    }

    /// Map a cross-platform key name (or single ASCII character) to a macOS
    /// virtual keycode and optional `CGEventFlags` mask.
    pub(super) fn key_name_to_macos_keycode_and_flag(name: &str) -> Option<(u16, u64)> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return None;
        }
        let token = trimmed.to_ascii_lowercase();

        let mapped = match token.as_str() {
            // Modifiers (left variants as default)
            "shift" | "lshift" => (0x38, K_CG_EVENT_FLAG_MASK_SHIFT),
            "rshift" => (0x3C, K_CG_EVENT_FLAG_MASK_SHIFT),
            "ctrl" | "control" | "lctrl" | "lcontrol" => (0x3B, K_CG_EVENT_FLAG_MASK_CONTROL),
            "rctrl" | "rcontrol" => (0x3E, K_CG_EVENT_FLAG_MASK_CONTROL),
            "alt" | "option" | "menu" | "lalt" | "loption" => {
                (0x3A, K_CG_EVENT_FLAG_MASK_ALTERNATE)
            }
            "ralt" | "roption" => (0x3D, K_CG_EVENT_FLAG_MASK_ALTERNATE),
            "cmd" | "command" | "win" | "lwin" | "super" | "meta" | "lcmd" | "lcommand"
            | "lmeta" | "lsuper" => (0x37, K_CG_EVENT_FLAG_MASK_COMMAND),
            "rcmd" | "rcommand" | "rwin" | "rsuper" | "rmeta" => {
                (0x36, K_CG_EVENT_FLAG_MASK_COMMAND)
            }

            // Editing & navigation
            "enter" | "return" => (K_VK_RETURN, 0),
            "tab" => (K_VK_TAB, 0),
            "space" => (0x31, 0),
            "backspace" => (0x33, 0),
            "delete" | "del" => (0x75, 0),
            "esc" | "escape" => (0x35, 0),
            "capslock" => (0x39, 0),
            "home" => (0x73, 0),
            "end" => (0x77, 0),
            "pageup" | "pgup" => (0x74, 0),
            "pagedown" | "pgdn" => (0x79, 0),
            "left" => (0x7B, 0),
            "right" => (0x7C, 0),
            "down" => (0x7D, 0),
            "up" => (0x7E, 0),

            // Function keys
            "f1" => (0x7A, 0),
            "f2" => (0x78, 0),
            "f3" => (0x63, 0),
            "f4" => (0x76, 0),
            "f5" => (0x60, 0),
            "f6" => (0x61, 0),
            "f7" => (0x62, 0),
            "f8" => (0x64, 0),
            "f9" => (0x65, 0),
            "f10" => (0x6D, 0),
            "f11" => (0x67, 0),
            "f12" => (0x6F, 0),

            // Named punctuation
            "minus" => (0x1B, 0),
            "equal" => (0x18, 0),
            "plus" => (0x18, K_CG_EVENT_FLAG_MASK_SHIFT),
            "bracketleft" => (0x21, 0),
            "bracketright" => (0x1E, 0),
            "backslash" => (0x2A, 0),
            "semicolon" => (0x29, 0),
            "apostrophe" | "quote" => (0x27, 0),
            "comma" => (0x2B, 0),
            "period" | "dot" => (0x2F, 0),
            "slash" => (0x2C, 0),
            "grave" | "backtick" => (0x32, 0),

            _ => {
                let mut chars = trimmed.chars();
                let ch = chars.next()?;
                if chars.next().is_some() {
                    return None;
                }
                return char_to_macos_keycode_and_flag(ch);
            }
        };
        Some(mapped)
    }

    fn char_to_macos_keycode_and_flag(ch: char) -> Option<(u16, u64)> {
        if ch.is_ascii_uppercase() {
            return ascii_base_keycode(ch.to_ascii_lowercase())
                .map(|kc| (kc, K_CG_EVENT_FLAG_MASK_SHIFT));
        }
        if let Some(kc) = ascii_base_keycode(ch) {
            return Some((kc, 0));
        }
        shifted_ascii_base(ch)
            .and_then(ascii_base_keycode)
            .map(|kc| (kc, K_CG_EVENT_FLAG_MASK_SHIFT))
    }

    fn ascii_base_keycode(ch: char) -> Option<u16> {
        Some(match ch {
            'a' => 0x00,
            's' => 0x01,
            'd' => 0x02,
            'f' => 0x03,
            'h' => 0x04,
            'g' => 0x05,
            'z' => 0x06,
            'x' => 0x07,
            'c' => 0x08,
            'v' => 0x09,
            'b' => 0x0B,
            'q' => 0x0C,
            'w' => 0x0D,
            'e' => 0x0E,
            'r' => 0x0F,
            'y' => 0x10,
            't' => 0x11,
            '1' => 0x12,
            '2' => 0x13,
            '3' => 0x14,
            '4' => 0x15,
            '6' => 0x16,
            '5' => 0x17,
            '=' => 0x18,
            '9' => 0x19,
            '7' => 0x1A,
            '-' => 0x1B,
            '8' => 0x1C,
            '0' => 0x1D,
            ']' => 0x1E,
            'o' => 0x1F,
            'u' => 0x20,
            '[' => 0x21,
            'i' => 0x22,
            'p' => 0x23,
            'l' => 0x25,
            'j' => 0x26,
            '\'' => 0x27,
            'k' => 0x28,
            ';' => 0x29,
            '\\' => 0x2A,
            ',' => 0x2B,
            '/' => 0x2C,
            'n' => 0x2D,
            'm' => 0x2E,
            '.' => 0x2F,
            '`' => 0x32,
            ' ' => 0x31,
            _ => return None,
        })
    }

    fn shifted_ascii_base(ch: char) -> Option<char> {
        Some(match ch {
            '!' => '1',
            '@' => '2',
            '#' => '3',
            '$' => '4',
            '%' => '5',
            '^' => '6',
            '&' => '7',
            '*' => '8',
            '(' => '9',
            ')' => '0',
            '_' => '-',
            '+' => '=',
            '{' => '[',
            '}' => ']',
            '|' => '\\',
            ':' => ';',
            '"' => '\'',
            '<' => ',',
            '>' => '.',
            '?' => '/',
            '~' => '`',
            _ => return None,
        })
    }

    struct WindowCandidate {
        pid: PidT,
        owner_name: String,
        window_name: String,
    }

    struct AxAttrStrings {
        role: OwnedCF,
        title: OwnedCF,
        description: OwnedCF,
        value: OwnedCF,
        position: OwnedCF,
        size: OwnedCF,
        children: OwnedCF,
        enabled: OwnedCF,
        windows: OwnedCF,
        focused_app: OwnedCF,
        focused_window: OwnedCF,
    }

    impl AxAttrStrings {
        fn new() -> Option<Self> {
            Some(Self {
                role: cfstring_from_str("AXRole")?,
                title: cfstring_from_str("AXTitle")?,
                description: cfstring_from_str("AXDescription")?,
                value: cfstring_from_str("AXValue")?,
                position: cfstring_from_str("AXPosition")?,
                size: cfstring_from_str("AXSize")?,
                children: cfstring_from_str("AXChildren")?,
                enabled: cfstring_from_str("AXEnabled")?,
                windows: cfstring_from_str("AXWindows")?,
                focused_app: cfstring_from_str("AXFocusedApplication")?,
                focused_window: cfstring_from_str("AXFocusedWindow")?,
            })
        }
    }

    fn cfstring_from_str(text: &str) -> Option<OwnedCF> {
        unsafe {
            OwnedCF::from_raw(CFStringCreateWithBytes(
                std::ptr::null(),
                text.as_ptr(),
                text.len() as CFIndex,
                K_CF_STRING_ENCODING_UTF8,
                0,
            ))
        }
    }

    unsafe fn cfstring_to_string(cf_str: CFTypeRef) -> Option<String> {
        if cf_str.is_null() || CFGetTypeID(cf_str) != CFStringGetTypeID() {
            return None;
        }
        let len = CFStringGetLength(cf_str);
        if len < 0 {
            return None;
        }
        let max_size = CFStringGetMaximumSizeForEncoding(len, K_CF_STRING_ENCODING_UTF8) + 1;
        if max_size <= 0 {
            return Some(String::new());
        }
        let mut buf = vec![0u8; max_size as usize];
        if CFStringGetCString(
            cf_str,
            buf.as_mut_ptr().cast::<c_char>(),
            max_size,
            K_CF_STRING_ENCODING_UTF8,
        ) == 0
        {
            return None;
        }
        Some(
            CStr::from_ptr(buf.as_ptr().cast::<c_char>())
                .to_string_lossy()
                .into_owned(),
        )
    }

    unsafe fn cfnumber_to_i32(cf_num: CFTypeRef) -> Option<i32> {
        if cf_num.is_null() || CFGetTypeID(cf_num) != CFNumberGetTypeID() {
            return None;
        }
        let mut out: i32 = 0;
        if CFNumberGetValue(
            cf_num,
            K_CF_NUMBER_SINT32_TYPE,
            (&mut out as *mut i32).cast::<c_void>(),
        ) != 0
        {
            Some(out)
        } else {
            None
        }
    }

    unsafe fn ax_copy_attr(element: AXUIElementRef, attr: &OwnedCF) -> Option<OwnedCF> {
        let mut value: CFTypeRef = std::ptr::null();
        let err = AXUIElementCopyAttributeValue(element, attr.as_ptr(), &mut value);
        if err == K_AX_ERROR_SUCCESS {
            OwnedCF::from_raw(value)
        } else {
            if !value.is_null() {
                CFRelease(value);
            }
            None
        }
    }

    unsafe fn ax_string_attr(element: AXUIElementRef, attr: &OwnedCF) -> Option<String> {
        let value = ax_copy_attr(element, attr)?;
        cfstring_to_string(value.as_ptr())
    }

    unsafe fn ax_enabled_attr(element: AXUIElementRef, attr: &OwnedCF) -> bool {
        let Some(value) = ax_copy_attr(element, attr) else {
            return true;
        };
        if CFGetTypeID(value.as_ptr()) == CFBooleanGetTypeID() {
            CFBooleanGetValue(value.as_ptr()) != 0
        } else {
            true
        }
    }

    unsafe fn ax_frame(
        element: AXUIElementRef,
        pos_attr: &OwnedCF,
        size_attr: &OwnedCF,
    ) -> Option<(CGPoint, CGSize)> {
        let pos_val = ax_copy_attr(element, pos_attr)?;
        let size_val = ax_copy_attr(element, size_attr)?;
        let ax_value_type = AXValueGetTypeID();
        if CFGetTypeID(pos_val.as_ptr()) != ax_value_type
            || CFGetTypeID(size_val.as_ptr()) != ax_value_type
        {
            return None;
        }
        let mut point = CGPoint::default();
        let mut size = CGSize::default();
        if !AXValueGetValue(
            pos_val.as_ptr(),
            K_AX_VALUE_TYPE_CGPOINT,
            (&mut point as *mut CGPoint).cast::<c_void>(),
        ) {
            return None;
        }
        if !AXValueGetValue(
            size_val.as_ptr(),
            K_AX_VALUE_TYPE_CGSIZE,
            (&mut size as *mut CGSize).cast::<c_void>(),
        ) {
            return None;
        }
        Some((point, size))
    }

    unsafe fn ax_children(element: AXUIElementRef, attr: &OwnedCF) -> Vec<OwnedCF> {
        let Some(array) = ax_copy_attr(element, attr) else {
            return Vec::new();
        };
        if CFGetTypeID(array.as_ptr()) != CFArrayGetTypeID() {
            return Vec::new();
        }
        let ax_elem_type = AXUIElementGetTypeID();
        let count = CFArrayGetCount(array.as_ptr());
        let mut children = Vec::with_capacity(count.max(0) as usize);
        for index in 0..count {
            let item = CFArrayGetValueAtIndex(array.as_ptr(), index);
            if !item.is_null() && CFGetTypeID(item) == ax_elem_type {
                let retained = CFRetain(item);
                if let Some(owned) = OwnedCF::from_raw(retained) {
                    children.push(owned);
                }
            }
        }
        children
    }

    fn enumerate_onscreen_windows() -> Vec<WindowCandidate> {
        let Some(list) = (unsafe {
            OwnedCF::from_raw(CGWindowListCopyWindowInfo(
                K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
                K_CG_NULL_WINDOW_ID,
            ))
        }) else {
            return Vec::new();
        };

        let mut windows = Vec::new();
        unsafe {
            if CFGetTypeID(list.as_ptr()) != CFArrayGetTypeID() {
                return windows;
            }
            let dict_type = CFDictionaryGetTypeID();
            let count = CFArrayGetCount(list.as_ptr());
            for index in 0..count {
                let item = CFArrayGetValueAtIndex(list.as_ptr(), index);
                if item.is_null() || CFGetTypeID(item) != dict_type {
                    continue;
                }
                let layer =
                    cfnumber_to_i32(CFDictionaryGetValue(item, kCGWindowLayer)).unwrap_or(-1);
                if layer != 0 {
                    continue;
                }
                let Some(pid) = cfnumber_to_i32(CFDictionaryGetValue(item, kCGWindowOwnerPID))
                else {
                    continue;
                };
                if pid <= 0 {
                    continue;
                }
                let owner_name = cfstring_to_string(CFDictionaryGetValue(item, kCGWindowOwnerName))
                    .unwrap_or_default();
                let window_name = cfstring_to_string(CFDictionaryGetValue(item, kCGWindowName))
                    .unwrap_or_default();
                windows.push(WindowCandidate {
                    pid,
                    owner_name,
                    window_name,
                });
            }
        }
        windows
    }

    fn get_tree(args: &Value) -> Result<Value, String> {
        let started = Instant::now();
        ensure_accessibility_trusted()?;

        let max_items = max_tree_items(args);
        let window_filter = arg_string(args, "window").to_lowercase();
        let query = arg_string(args, "query").to_lowercase();
        let attrs = AxAttrStrings::new()
            .ok_or_else(|| "failed to allocate CoreFoundation AX attribute strings".to_string())?;

        let candidates = enumerate_onscreen_windows();
        let mut root_windows: Vec<OwnedCF> = Vec::new();
        let mut window_label = String::new();

        if window_filter.is_empty() {
            if let Some(system_wide) = unsafe { OwnedCF::from_raw(AXUIElementCreateSystemWide()) } {
                if let Some(focused_app) =
                    unsafe { ax_copy_attr(system_wide.as_ptr(), &attrs.focused_app) }
                {
                    if let Some(focused_win) =
                        unsafe { ax_copy_attr(focused_app.as_ptr(), &attrs.focused_window) }
                    {
                        window_label =
                            unsafe { ax_string_attr(focused_win.as_ptr(), &attrs.title) }
                                .unwrap_or_default();
                        root_windows.push(focused_win);
                    }
                    let app_windows = unsafe { ax_children(focused_app.as_ptr(), &attrs.windows) };
                    root_windows.extend(app_windows);
                }
            }
        }

        let mut seen_pids = HashSet::new();
        for candidate in &candidates {
            if !window_filter.is_empty() {
                let owner_matches = candidate.owner_name.to_lowercase().contains(&window_filter);
                let title_matches = candidate
                    .window_name
                    .to_lowercase()
                    .contains(&window_filter);
                if !owner_matches && !title_matches {
                    continue;
                }
            }

            if window_label.is_empty() {
                window_label = if !candidate.window_name.is_empty() {
                    candidate.window_name.clone()
                } else {
                    candidate.owner_name.clone()
                };
            }

            if !seen_pids.insert(candidate.pid) {
                continue;
            }

            let Some(app_el) =
                (unsafe { OwnedCF::from_raw(AXUIElementCreateApplication(candidate.pid)) })
            else {
                continue;
            };

            let app_windows = unsafe { ax_children(app_el.as_ptr(), &attrs.windows) };
            let owner_matches = !window_filter.is_empty()
                && candidate.owner_name.to_lowercase().contains(&window_filter);

            if app_windows.is_empty() {
                root_windows.push(app_el);
            } else {
                for win in app_windows {
                    if !window_filter.is_empty() && !owner_matches {
                        let title = unsafe { ax_string_attr(win.as_ptr(), &attrs.title) }
                            .unwrap_or_default();
                        if !title.to_lowercase().contains(&window_filter) {
                            continue;
                        }
                    }
                    root_windows.push(win);
                }
            }

            // When no explicit window filter is provided, avoid walking every
            // background application once we already have windows queued.
            if window_filter.is_empty() && !root_windows.is_empty() && query.is_empty() {
                break;
            }
        }

        let mut elements = Vec::new();
        let mut queue: VecDeque<(OwnedCF, usize)> =
            root_windows.into_iter().map(|win| (win, 0)).collect();
        let mut visits = 0usize;

        while let Some((element, depth)) = queue.pop_front() {
            if elements.len() >= max_items || visits >= MAX_AX_VISITS {
                break;
            }
            visits += 1;

            let name = unsafe {
                ax_string_attr(element.as_ptr(), &attrs.title)
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        ax_string_attr(element.as_ptr(), &attrs.description)
                            .filter(|s| !s.trim().is_empty())
                    })
                    .or_else(|| {
                        ax_string_attr(element.as_ptr(), &attrs.value)
                            .filter(|s| !s.trim().is_empty())
                    })
                    .map(|s| collapse_whitespace(&s))
                    .unwrap_or_default()
            };

            if !name.is_empty() && (query.is_empty() || name.to_lowercase().contains(&query)) {
                if let Some((pos, size)) =
                    unsafe { ax_frame(element.as_ptr(), &attrs.position, &attrs.size) }
                {
                    let width = size.width.round() as i64;
                    let height = size.height.round() as i64;
                    if width > 2 && height > 2 {
                        let role = unsafe { ax_string_attr(element.as_ptr(), &attrs.role) }
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or_else(|| "AXUnknown".to_string());
                        let enabled = unsafe { ax_enabled_attr(element.as_ptr(), &attrs.enabled) };

                        elements.push(json!({
                            "name": truncate_chars(&name, 90),
                            "control_type": role,
                            "x": (pos.x + size.width / 2.0).round() as i64,
                            "y": (pos.y + size.height / 2.0).round() as i64,
                            "width": width,
                            "height": height,
                            "enabled": enabled
                        }));
                    }
                }
            }

            if elements.len() >= max_items {
                break;
            }

            if depth < MAX_AX_DEPTH {
                let children = unsafe { ax_children(element.as_ptr(), &attrs.children) };
                for child in children {
                    queue.push_back((child, depth + 1));
                }
            }
        }

        let count = elements.len();
        Ok(json!({
            "ok": true,
            "action": "get_tree",
            "elements": elements,
            "count": count,
            "window": window_label,
            "backend": "macos-ax",
            "elapsed_ms": started.elapsed().as_millis() as u64
        }))
    }
}

// ---------------------------------------------------------------------------
// Linux (X11 + XTEST) backend
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod linux_backend {
    use super::*;

    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{self, AtomEnum, ConnectionExt, MapState, Window};
    use x11rb::protocol::xtest;
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;

    const SHIFT_L: u32 = 0xFFE1;
    const SHIFT_R: u32 = 0xFFE2;
    const CONTROL_L: u32 = 0xFFE3;
    const CONTROL_R: u32 = 0xFFE4;
    const ALT_L: u32 = 0xFFE9;
    const ALT_R: u32 = 0xFFEA;
    const META_L: u32 = 0xFFE7;
    const META_R: u32 = 0xFFE8;
    const SUPER_L: u32 = 0xFFEB;
    const SUPER_R: u32 = 0xFFEC;

    pub(super) fn has_display() -> bool {
        std::env::var_os("DISPLAY")
            .map(|value| !value.is_empty())
            .unwrap_or(false)
    }

    pub(super) fn execute(action: &str, args: &Value) -> Result<Value, String> {
        match action {
            "get_cursor" => get_cursor(),
            "get_tree" => get_tree(args),
            "move" => move_pointer_action(args),
            "click" => click(args),
            "drag" => drag(args),
            "scroll" => scroll(args),
            "type_text" => type_text(args),
            "key_press" => key_press(args),
            other => Err(format!("unhandled action {other:?}")),
        }
    }

    fn connect() -> Result<(RustConnection, usize), String> {
        x11rb::connect(None).map_err(|error| {
            format!("failed to connect to the X11 display (is DISPLAY set?): {error}")
        })
    }

    fn root_window(conn: &RustConnection, screen_num: usize) -> Result<Window, String> {
        conn.setup()
            .roots
            .get(screen_num)
            .map(|screen| screen.root)
            .ok_or_else(|| "X11 server reported no matching screen".to_string())
    }

    fn get_cursor() -> Result<Value, String> {
        let (conn, screen_num) = connect()?;
        let screen = &conn.setup().roots[screen_num];
        let reply = conn
            .query_pointer(screen.root)
            .map_err(|error| format!("query_pointer failed: {error}"))?
            .reply()
            .map_err(|error| format!("query_pointer reply failed: {error}"))?;

        Ok(json!({
            "ok": true,
            "action": "get_cursor",
            "x": reply.root_x,
            "y": reply.root_y,
            "screen": {
                "width": screen.width_in_pixels,
                "height": screen.height_in_pixels
            }
        }))
    }

    fn active_hid_transport() -> Result<Option<crate::hid_linux::LinuxUinputTransport>, String> {
        let cfg = crate::hid_input::active_hid_config();
        let transport = crate::hid_linux::LinuxUinputTransport::new(
            crate::hid_linux::resolve_uinput_path(&cfg),
        );
        match crate::hid_input::resolve_backend_with_transport(&cfg, &transport)? {
            crate::hid_input::ResolvedBackend::HidDriver => Ok(Some(transport)),
            crate::hid_input::ResolvedBackend::OsApi => Ok(None),
        }
    }

    fn hid_send(
        transport: &dyn crate::hid_input::HidTransport,
        cmd: &crate::hid_input::HidBrokerCommand,
    ) -> Result<(), String> {
        let resp = transport.send(cmd)?;
        if resp.ok {
            Ok(())
        } else {
            Err(resp
                .error
                .unwrap_or_else(|| "Linux uinput HID backend rejected command".to_string()))
        }
    }

    fn hid_mouse_button(button: MouseButton) -> crate::hid_input::HidMouseButton {
        match button {
            MouseButton::Left => crate::hid_input::HidMouseButton::Left,
            MouseButton::Right => crate::hid_input::HidMouseButton::Right,
            MouseButton::Middle => crate::hid_input::HidMouseButton::Middle,
        }
    }

    fn hid_move(
        transport: &dyn crate::hid_input::HidTransport,
        x: i32,
        y: i32,
    ) -> Result<(), String> {
        let (width, height) = connect()
            .ok()
            .and_then(|(conn, screen_num)| {
                conn.setup().roots.get(screen_num).map(|s| {
                    (
                        i32::from(s.width_in_pixels).max(1),
                        i32::from(s.height_in_pixels).max(1),
                    )
                })
            })
            .unwrap_or((1920, 1080));
        let bounds = crate::gui_safety::VirtualDesktopBounds {
            left: 0,
            top: 0,
            width,
            height,
        };
        let (hx, hy) = crate::hid_input::pixel_to_hid_abs(x, y, bounds);
        hid_send(
            transport,
            &crate::hid_input::HidBrokerCommand::MoveAbs { x: hx, y: hy },
        )
    }

    fn move_pointer_action(args: &Value) -> Result<Value, String> {
        let x = required_i32(args, "x")?;
        let y = required_i32(args, "y")?;
        let hid = active_hid_transport()?;
        let backend = if let Some(transport) = hid.as_ref() {
            hid_move(transport, x, y)?;
            "hid_driver"
        } else {
            let (conn, screen_num) = connect()?;
            let root = root_window(&conn, screen_num)?;
            move_pointer(&conn, root, x, y)?;
            "os_api"
        };
        Ok(json!({ "ok": true, "action": "move", "x": x, "y": y, "backend": backend }))
    }

    fn move_pointer(conn: &RustConnection, root: Window, x: i32, y: i32) -> Result<(), String> {
        let rx = i16::try_from(x).map_err(|_| format!("x is out of range: {x}"))?;
        let ry = i16::try_from(y).map_err(|_| format!("y is out of range: {y}"))?;

        xtest::fake_input(
            conn,
            xproto::MOTION_NOTIFY_EVENT,
            0,
            x11rb::CURRENT_TIME,
            root,
            rx,
            ry,
            0,
        )
        .map_err(|error| format!("XTEST motion failed: {error}"))?;

        conn.warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, rx, ry)
            .map_err(|error| format!("warp_pointer failed: {error}"))?;
        conn.sync()
            .map_err(|error| format!("X11 sync failed: {error}"))
    }

    fn click(args: &Value) -> Result<Value, String> {
        let x = required_i32(args, "x")?;
        let y = required_i32(args, "y")?;
        let button = mouse_button(args)?;
        let count = click_count(args)?;

        let hid = active_hid_transport()?;
        let backend = if let Some(transport) = hid.as_ref() {
            let hbtn = hid_mouse_button(button);
            hid_move(transport, x, y)?;
            for _ in 0..count {
                hid_send(
                    transport,
                    &crate::hid_input::HidBrokerCommand::MouseButton {
                        button: hbtn,
                        down: true,
                    },
                )?;
                hid_send(
                    transport,
                    &crate::hid_input::HidBrokerCommand::MouseButton {
                        button: hbtn,
                        down: false,
                    },
                )?;
            }
            "hid_driver"
        } else {
            let (conn, screen_num) = connect()?;
            let root = root_window(&conn, screen_num)?;
            move_pointer(&conn, root, x, y)?;
            for _ in 0..count {
                button_event(&conn, root, button, true)?;
                button_event(&conn, root, button, false)?;
            }
            conn.sync()
                .map_err(|error| format!("X11 sync failed: {error}"))?;
            "os_api"
        };

        Ok(json!({
            "ok": true,
            "action": "click",
            "x": x,
            "y": y,
            "button": button.as_str(),
            "count": count,
            "backend": backend
        }))
    }

    fn drag(args: &Value) -> Result<Value, String> {
        let x = required_i32(args, "x")?;
        let y = required_i32(args, "y")?;
        let to_x = required_i32(args, "to_x")?;
        let to_y = required_i32(args, "to_y")?;
        let button = mouse_button(args)?;

        let hid = active_hid_transport()?;
        let backend = if let Some(transport) = hid.as_ref() {
            let hbtn = hid_mouse_button(button);
            hid_move(transport, x, y)?;
            hid_send(
                transport,
                &crate::hid_input::HidBrokerCommand::MouseButton {
                    button: hbtn,
                    down: true,
                },
            )?;
            std::thread::sleep(Duration::from_millis(50));
            if let Err(error) = hid_move(transport, to_x, to_y) {
                let _ = hid_send(
                    transport,
                    &crate::hid_input::HidBrokerCommand::MouseButton {
                        button: hbtn,
                        down: false,
                    },
                );
                return Err(error);
            }
            hid_send(
                transport,
                &crate::hid_input::HidBrokerCommand::MouseButton {
                    button: hbtn,
                    down: false,
                },
            )?;
            "hid_driver"
        } else {
            let (conn, screen_num) = connect()?;
            let root = root_window(&conn, screen_num)?;
            move_pointer(&conn, root, x, y)?;
            button_event(&conn, root, button, true)?;
            conn.sync()
                .map_err(|error| format!("X11 sync failed: {error}"))?;
            std::thread::sleep(Duration::from_millis(50));

            if let Err(error) = move_pointer(&conn, root, to_x, to_y) {
                let _ = button_event(&conn, root, button, false);
                let _ = conn.flush();
                return Err(error);
            }
            button_event(&conn, root, button, false)?;
            conn.sync()
                .map_err(|error| format!("X11 sync failed: {error}"))?;
            "os_api"
        };

        Ok(json!({
            "ok": true,
            "action": "drag",
            "x": x,
            "y": y,
            "to_x": to_x,
            "to_y": to_y,
            "button": button.as_str(),
            "backend": backend
        }))
    }

    fn scroll(args: &Value) -> Result<Value, String> {
        let delta_y = optional_i64(args, "delta_y")?.unwrap_or(0);
        let delta_x = optional_i64(args, "delta_x")?.unwrap_or(0);
        if delta_y == 0 && delta_x == 0 {
            return Err("scroll requires non-zero delta_y or delta_x".to_string());
        }

        let hid = active_hid_transport()?;
        let backend = if let Some(transport) = hid.as_ref() {
            if let (Some(x), Some(y)) = (optional_i32(args, "x")?, optional_i32(args, "y")?) {
                hid_move(transport, x, y)?;
            }
            let dy = delta_y.clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16;
            let dx = delta_x.clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16;
            hid_send(
                transport,
                &crate::hid_input::HidBrokerCommand::Wheel {
                    delta_y: dy,
                    delta_x: dx,
                },
            )?;
            "hid_driver"
        } else {
            let (conn, screen_num) = connect()?;
            let root = root_window(&conn, screen_num)?;
            if let (Some(x), Some(y)) = (optional_i32(args, "x")?, optional_i32(args, "y")?) {
                move_pointer(&conn, root, x, y)?;
            }

            // X11 wheel buttons: 4/5 vertical, 6/7 horizontal.
            let vertical_button: u8 = if delta_y > 0 { 4 } else { 5 };
            let horizontal_button: u8 = if delta_x > 0 { 7 } else { 6 };
            for _ in 0..delta_y.unsigned_abs().min(1000) {
                fake_button(&conn, root, vertical_button, true)?;
                fake_button(&conn, root, vertical_button, false)?;
            }
            for _ in 0..delta_x.unsigned_abs().min(1000) {
                fake_button(&conn, root, horizontal_button, true)?;
                fake_button(&conn, root, horizontal_button, false)?;
            }
            conn.sync()
                .map_err(|error| format!("X11 sync failed: {error}"))?;
            "os_api"
        };

        Ok(json!({
            "ok": true,
            "action": "scroll",
            "delta_y": delta_y,
            "delta_x": delta_x,
            "backend": backend
        }))
    }

    fn button_event(
        conn: &RustConnection,
        root: Window,
        button: MouseButton,
        press: bool,
    ) -> Result<(), String> {
        let number: u8 = match button {
            MouseButton::Left => 1,
            MouseButton::Middle => 2,
            MouseButton::Right => 3,
        };
        fake_button(conn, root, number, press)
    }

    fn fake_button(
        conn: &RustConnection,
        root: Window,
        button: u8,
        press: bool,
    ) -> Result<(), String> {
        let event_type = if press {
            xproto::BUTTON_PRESS_EVENT
        } else {
            xproto::BUTTON_RELEASE_EVENT
        };
        xtest::fake_input(conn, event_type, button, x11rb::CURRENT_TIME, root, 0, 0, 0)
            .map_err(|error| format!("XTEST button event failed: {error}"))?;
        Ok(())
    }

    fn type_text(args: &Value) -> Result<Value, String> {
        let text = required_text(args)?;
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        let hid = active_hid_transport()?;

        if let Some(transport) = hid.as_ref() {
            let mapped: Option<Vec<(u8, bool)>> = normalized
                .chars()
                .map(crate::hid_linux::ascii_char_to_hid_usage)
                .collect();
            if let Some(steps) = mapped {
                for (usage, shift) in steps {
                    if shift {
                        hid_send(
                            transport,
                            &crate::hid_input::HidBrokerCommand::Key {
                                usage: 0xE1,
                                down: true,
                            },
                        )?;
                    }
                    hid_send(
                        transport,
                        &crate::hid_input::HidBrokerCommand::Key { usage, down: true },
                    )?;
                    hid_send(
                        transport,
                        &crate::hid_input::HidBrokerCommand::Key { usage, down: false },
                    )?;
                    if shift {
                        hid_send(
                            transport,
                            &crate::hid_input::HidBrokerCommand::Key {
                                usage: 0xE1,
                                down: false,
                            },
                        )?;
                    }
                }
                return Ok(json!({
                    "ok": true,
                    "action": "type_text",
                    "chars": text.chars().count(),
                    "backend": "hid_driver"
                }));
            }
            if crate::hid_input::active_hid_config().preference
                == crate::hid_input::InputBackendPreference::HidDriverOnly
            {
                return Err(
                    "hid_driver_only: text contains characters not mappable to US HID scan codes"
                        .to_string(),
                );
            }
        }

        let (conn, screen_num) = connect()?;
        let root = root_window(&conn, screen_num)?;
        let keyboard = KeyboardMap::load(&conn)?;
        let shift_keycode = keyboard.lookup(SHIFT_L).map(|(keycode, _)| keycode);

        // Resolve everything before emitting events so a partially typable
        // string never leaves the desktop in a half-typed state.
        let mut strokes = Vec::with_capacity(normalized.chars().count());
        for ch in normalized.chars() {
            if ch == '\n' {
                let (keycode, shift) = keyboard.lookup(0xFF0D).ok_or_else(|| {
                    "Return key is missing from the X11 keyboard mapping".to_string()
                })?;
                strokes.push((keycode, shift));
                continue;
            }
            if ch == '\t' {
                let (keycode, shift) = keyboard.lookup(0xFF09).ok_or_else(|| {
                    "Tab key is missing from the X11 keyboard mapping".to_string()
                })?;
                strokes.push((keycode, shift));
                continue;
            }
            let (keycode, shift) = keyboard.lookup_char(ch).ok_or_else(|| {
                format!("cannot type {ch:?}: no matching key in the X11 keyboard mapping")
            })?;
            strokes.push((keycode, shift));
        }

        if shift_keycode.is_none() && strokes.iter().any(|(_, shift)| *shift) {
            return Err("Shift key is missing from the X11 keyboard mapping".to_string());
        }

        for (keycode, shift) in strokes {
            tap_key(&conn, root, keycode, shift, shift_keycode)?;
        }
        conn.sync()
            .map_err(|error| format!("X11 sync failed: {error}"))?;

        Ok(json!({
            "ok": true,
            "action": "type_text",
            "chars": text.chars().count(),
            "backend": "os_api"
        }))
    }

    fn key_press(args: &Value) -> Result<Value, String> {
        let names = split_key_names(args)?;
        let hid = active_hid_transport()?;

        if let Some(transport) = hid.as_ref() {
            let mut mods = Vec::new();
            let mut keys = Vec::new();
            for name in &names {
                let usage = crate::hid_linux::key_name_to_hid_usage(name)
                    .ok_or_else(|| format!("unknown key name for HID: {name:?}"))?;
                if (0xE0..=0xE7).contains(&usage) {
                    mods.push(usage);
                } else {
                    keys.push(usage);
                }
            }
            for &m in &mods {
                hid_send(
                    transport,
                    &crate::hid_input::HidBrokerCommand::Key {
                        usage: m,
                        down: true,
                    },
                )?;
            }
            for &k in &keys {
                hid_send(
                    transport,
                    &crate::hid_input::HidBrokerCommand::Key {
                        usage: k,
                        down: true,
                    },
                )?;
                hid_send(
                    transport,
                    &crate::hid_input::HidBrokerCommand::Key {
                        usage: k,
                        down: false,
                    },
                )?;
            }
            for &m in mods.iter().rev() {
                hid_send(
                    transport,
                    &crate::hid_input::HidBrokerCommand::Key {
                        usage: m,
                        down: false,
                    },
                )?;
            }
            return Ok(json!({
                "ok": true,
                "action": "key_press",
                "keys": names,
                "backend": "hid_driver"
            }));
        }

        let (conn, screen_num) = connect()?;
        let root = root_window(&conn, screen_num)?;
        let keyboard = KeyboardMap::load(&conn)?;

        let mut tokens = Vec::with_capacity(names.len());
        for name in &names {
            let keysym =
                key_name_to_keysym(name).ok_or_else(|| format!("unknown key name: {name:?}"))?;
            // Single printable characters are resolved through `lookup_char`
            // so shifted forms ("A", "!") still work when column 1 is omitted.
            let trimmed = name.trim();
            let mut chars = trimmed.chars();
            let resolved = match (chars.next(), chars.next()) {
                (Some(character), None) if !character.is_control() => {
                    keyboard.lookup_char(character)
                }
                _ => keyboard.lookup(keysym),
            };
            let (keycode, needs_shift) = resolved.ok_or_else(|| {
                format!("key {name:?} is not present in the X11 keyboard mapping")
            })?;
            tokens.push(KeyToken {
                keycode,
                needs_shift,
                modifier: is_modifier_keysym(keysym),
                shift: matches!(keysym, SHIFT_L | SHIFT_R),
            });
        }

        let explicit_shift = tokens.iter().any(|token| token.shift);
        let shift_keycode = if tokens
            .iter()
            .any(|token| !token.modifier && token.needs_shift && !explicit_shift)
        {
            Some(
                keyboard
                    .lookup(SHIFT_L)
                    .map(|(keycode, _)| keycode)
                    .ok_or_else(|| {
                        "Shift key is missing from the X11 keyboard mapping".to_string()
                    })?,
            )
        } else {
            None
        };

        for token in tokens.iter().filter(|token| token.modifier) {
            fake_key(&conn, root, token.keycode, true)?;
        }
        for token in tokens.iter().filter(|token| !token.modifier) {
            if let Some(shift_keycode) = shift_keycode {
                if token.needs_shift && !explicit_shift {
                    fake_key(&conn, root, shift_keycode, true)?;
                }
            }
            fake_key(&conn, root, token.keycode, true)?;
            fake_key(&conn, root, token.keycode, false)?;
            if let Some(shift_keycode) = shift_keycode {
                if token.needs_shift && !explicit_shift {
                    fake_key(&conn, root, shift_keycode, false)?;
                }
            }
        }
        for token in tokens.iter().filter(|token| token.modifier).rev() {
            fake_key(&conn, root, token.keycode, false)?;
        }
        conn.sync()
            .map_err(|error| format!("X11 sync failed: {error}"))?;

        Ok(json!({ "ok": true, "action": "key_press", "keys": names, "backend": "os_api" }))
    }

    struct KeyToken {
        keycode: u8,
        needs_shift: bool,
        modifier: bool,
        shift: bool,
    }

    fn tap_key(
        conn: &RustConnection,
        root: Window,
        keycode: u8,
        needs_shift: bool,
        shift_keycode: Option<u8>,
    ) -> Result<(), String> {
        if needs_shift {
            let shift_keycode = shift_keycode
                .ok_or_else(|| "Shift key is missing from the X11 keyboard mapping".to_string())?;
            fake_key(conn, root, shift_keycode, true)?;
            fake_key(conn, root, keycode, true)?;
            fake_key(conn, root, keycode, false)?;
            fake_key(conn, root, shift_keycode, false)?;
        } else {
            fake_key(conn, root, keycode, true)?;
            fake_key(conn, root, keycode, false)?;
        }
        Ok(())
    }

    fn fake_key(
        conn: &RustConnection,
        root: Window,
        keycode: u8,
        press: bool,
    ) -> Result<(), String> {
        let event_type = if press {
            xproto::KEY_PRESS_EVENT
        } else {
            xproto::KEY_RELEASE_EVENT
        };
        xtest::fake_input(
            conn,
            event_type,
            keycode,
            x11rb::CURRENT_TIME,
            root,
            0,
            0,
            0,
        )
        .map_err(|error| format!("XTEST key event failed: {error}"))?;
        Ok(())
    }

    struct KeyboardMap {
        keysyms: Vec<u32>,
        per_keycode: usize,
        min_keycode: u8,
        max_keycode: u8,
    }

    impl KeyboardMap {
        fn load(conn: &RustConnection) -> Result<Self, String> {
            let min_keycode = conn.setup().min_keycode;
            let max_keycode = conn.setup().max_keycode;
            if max_keycode < min_keycode {
                return Err("X11 server reported an invalid keycode range".to_string());
            }
            let count = ((max_keycode as u16 - min_keycode as u16) + 1).min(255) as u8;
            let reply = conn
                .get_keyboard_mapping(min_keycode, count)
                .map_err(|error| format!("get_keyboard_mapping failed: {error}"))?
                .reply()
                .map_err(|error| format!("get_keyboard_mapping reply failed: {error}"))?;
            if reply.keysyms_per_keycode == 0 {
                return Err("X11 server returned an empty keyboard mapping".to_string());
            }
            Ok(Self {
                keysyms: reply.keysyms,
                per_keycode: reply.keysyms_per_keycode as usize,
                min_keycode,
                max_keycode,
            })
        }

        fn lookup(&self, keysym: u32) -> Option<(u8, bool)> {
            let keycodes = self.max_keycode as usize - self.min_keycode as usize + 1;
            for offset in 0..keycodes {
                let base = offset * self.per_keycode;
                // Only Group 1 is relevant here: columns 0/1 are unshifted and
                // shifted. Higher columns (AltGr/Group 2+) must never be
                // mistaken for an unshifted key.
                for column in 0..self.per_keycode.min(2) {
                    if self.keysyms.get(base + column) == Some(&keysym) {
                        let keycode = self.min_keycode + offset as u8;
                        return Some((keycode, column % 2 == 1));
                    }
                }
            }
            None
        }

        fn lookup_char(&self, ch: char) -> Option<(u8, bool)> {
            let keysym = char_keysym(ch);
            if let Some(hit) = self.lookup(keysym) {
                return Some(hit);
            }
            if ch.is_ascii_uppercase() {
                return self
                    .lookup(char_keysym(ch.to_ascii_lowercase()))
                    .map(|(keycode, _)| (keycode, true));
            }
            if let Some(base) = shifted_symbol_base(ch) {
                return self
                    .lookup(char_keysym(base))
                    .map(|(keycode, _)| (keycode, true));
            }
            None
        }
    }

    fn char_keysym(ch: char) -> u32 {
        let codepoint = ch as u32;
        if codepoint <= 0xFF {
            codepoint
        } else {
            0x0100_0000 | codepoint
        }
    }

    fn shifted_symbol_base(ch: char) -> Option<char> {
        Some(match ch {
            '!' => '1',
            '@' => '2',
            '#' => '3',
            '$' => '4',
            '%' => '5',
            '^' => '6',
            '&' => '7',
            '*' => '8',
            '(' => '9',
            ')' => '0',
            '_' => '-',
            '+' => '=',
            '{' => '[',
            '}' => ']',
            '|' => '\\',
            ':' => ';',
            '"' => '\'',
            '<' => ',',
            '>' => '.',
            '?' => '/',
            '~' => '`',
            _ => return None,
        })
    }

    fn is_modifier_keysym(keysym: u32) -> bool {
        matches!(
            keysym,
            SHIFT_L
                | SHIFT_R
                | CONTROL_L
                | CONTROL_R
                | ALT_L
                | ALT_R
                | META_L
                | META_R
                | SUPER_L
                | SUPER_R
        )
    }

    pub(super) fn key_name_to_keysym(name: &str) -> Option<u32> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return None;
        }
        let token = trimmed.to_ascii_lowercase();

        let keysym = match token.as_str() {
            "backspace" => 0xFF08,
            "tab" => 0xFF09,
            "enter" | "return" => 0xFF0D,
            "shift" => SHIFT_L,
            "ctrl" | "control" => CONTROL_L,
            "alt" | "menu" => ALT_L,
            "pause" => 0xFF13,
            "capslock" => 0xFFE5,
            "esc" | "escape" => 0xFF1B,
            "space" => 0x20,
            "pageup" | "pgup" => 0xFF55,
            "pagedown" | "pgdn" => 0xFF56,
            "end" => 0xFF57,
            "home" => 0xFF50,
            "left" => 0xFF51,
            "up" => 0xFF52,
            "right" => 0xFF53,
            "down" => 0xFF54,
            "printscreen" | "prtsc" | "print" => 0xFF61,
            "insert" | "ins" => 0xFF63,
            "delete" | "del" => 0xFFFF,
            "win" | "lwin" | "super" | "meta" => SUPER_L,
            "rwin" | "rsuper" => SUPER_R,
            "apps" => 0xFF67,
            "f1" => 0xFFBE,
            "f2" => 0xFFBF,
            "f3" => 0xFFC0,
            "f4" => 0xFFC1,
            "f5" => 0xFFC2,
            "f6" => 0xFFC3,
            "f7" => 0xFFC4,
            "f8" => 0xFFC5,
            "f9" => 0xFFC6,
            "f10" => 0xFFC7,
            "f11" => 0xFFC8,
            "f12" => 0xFFC9,
            "numlock" => 0xFF7F,
            "scrolllock" => 0xFF14,
            "lshift" => SHIFT_L,
            "rshift" => SHIFT_R,
            "lctrl" | "lcontrol" => CONTROL_L,
            "rctrl" | "rcontrol" => CONTROL_R,
            "lalt" => ALT_L,
            "ralt" => ALT_R,
            "lmeta" => META_L,
            "rmeta" => META_R,
            "minus" => 0x2D,
            "equal" => 0x3D,
            "plus" => 0x2B,
            "comma" => 0x2C,
            "period" | "dot" => 0x2E,
            "slash" => 0x2F,
            "backslash" => 0x5C,
            "semicolon" => 0x3B,
            "apostrophe" | "quote" => 0x27,
            "grave" | "backtick" => 0x60,
            "bracketleft" => 0x5B,
            "bracketright" => 0x5D,
            _ => {
                let mut chars = trimmed.chars();
                let ch = chars.next()?;
                if chars.next().is_some() {
                    return None;
                }
                return Some(char_keysym(ch));
            }
        };
        Some(keysym)
    }

    fn intern_atom(conn: &RustConnection, name: &[u8]) -> Result<u32, String> {
        conn.intern_atom(false, name)
            .map_err(|error| format!("intern_atom failed: {error}"))?
            .reply()
            .map(|reply| reply.atom)
            .map_err(|error| format!("intern_atom reply failed: {error}"))
    }

    fn property_bytes(conn: &RustConnection, window: Window, property: u32) -> Vec<u8> {
        if property == x11rb::NONE {
            return Vec::new();
        }
        conn.get_property(false, window, property, AtomEnum::ANY, 0, 1024)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.value)
            .unwrap_or_default()
    }

    fn property_u32(conn: &RustConnection, window: Window, property: u32) -> Vec<u32> {
        if property == x11rb::NONE {
            return Vec::new();
        }
        conn.get_property(false, window, property, AtomEnum::ANY, 0, 1024)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .and_then(|reply| reply.value32().map(|values| values.collect::<Vec<u32>>()))
            .unwrap_or_default()
    }

    fn decode_text(bytes: &[u8]) -> String {
        let mut value = bytes;
        while value.last() == Some(&0) {
            value = &value[..value.len() - 1];
        }
        match std::str::from_utf8(value) {
            Ok(text) => text.to_string(),
            Err(_) => value.iter().map(|byte| *byte as char).collect(),
        }
    }

    fn window_name(conn: &RustConnection, window: Window, net_wm_name: u32) -> String {
        let value = property_bytes(conn, window, net_wm_name);
        if !value.is_empty() {
            return decode_text(&value).trim().to_string();
        }
        let value = property_bytes(conn, window, AtomEnum::WM_NAME.into());
        decode_text(&value).trim().to_string()
    }

    fn window_class(conn: &RustConnection, window: Window) -> String {
        let value = property_bytes(conn, window, AtomEnum::WM_CLASS.into());
        let mut parts = value
            .split(|byte| *byte == 0)
            .filter(|part| !part.is_empty());
        let instance = parts.next();
        let class = parts.next().or(instance);
        class.map(decode_text).unwrap_or_default()
    }

    fn window_visible(conn: &RustConnection, window: Window) -> bool {
        conn.get_window_attributes(window)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.map_state == MapState::VIEWABLE)
            .unwrap_or(false)
    }

    fn get_tree(args: &Value) -> Result<Value, String> {
        let started = Instant::now();
        let max_items = max_tree_items(args);
        let window_filter = arg_string(args, "window").to_lowercase();
        let query = arg_string(args, "query").to_lowercase();

        let (conn, screen_num) = connect()?;
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;

        let net_client_list = intern_atom(&conn, b"_NET_CLIENT_LIST")?;
        let net_wm_name = intern_atom(&conn, b"_NET_WM_NAME")?;
        let net_active_window = intern_atom(&conn, b"_NET_ACTIVE_WINDOW")?;

        let mut windows = property_u32(&conn, root, net_client_list);
        if windows.is_empty() {
            windows = conn
                .query_tree(root)
                .map_err(|error| format!("query_tree failed: {error}"))?
                .reply()
                .map(|reply| reply.children)
                .map_err(|error| format!("query_tree reply failed: {error}"))?;
        }

        let active = property_u32(&conn, root, net_active_window)
            .first()
            .copied()
            .filter(|window| *window != x11rb::NONE);
        let mut elements = Vec::new();
        let mut window_label = active
            .map(|window| window_name(&conn, window, net_wm_name))
            .unwrap_or_default();

        for window in windows {
            if window == x11rb::NONE {
                continue;
            }
            if elements.len() >= max_items {
                break;
            }

            let name = window_name(&conn, window, net_wm_name);
            let class = window_class(&conn, window);

            if !window_filter.is_empty() {
                let matches = name.to_lowercase().contains(&window_filter)
                    || class.to_lowercase().contains(&window_filter);
                if !matches {
                    continue;
                }
            }
            if !query.is_empty() && !name.to_lowercase().contains(&query) {
                continue;
            }

            let geometry = match conn.get_geometry(window) {
                Ok(cookie) => match cookie.reply() {
                    Ok(reply) => reply,
                    Err(_) => continue,
                },
                Err(_) => continue,
            };
            let (x, y) = match conn.translate_coordinates(window, root, 0, 0) {
                Ok(cookie) => match cookie.reply() {
                    Ok(reply) => (reply.dst_x as i32, reply.dst_y as i32),
                    Err(_) => (geometry.x as i32, geometry.y as i32),
                },
                Err(_) => (geometry.x as i32, geometry.y as i32),
            };
            let visible = window_visible(&conn, window);

            if window_label.is_empty() && !name.is_empty() {
                window_label = name.clone();
            }

            elements.push(json!({
                "id": window,
                "name": name,
                "class": class,
                "x": x,
                "y": y,
                "width": geometry.width,
                "height": geometry.height,
                "visible": visible
            }));
        }

        let count = elements.len();
        Ok(json!({
            "ok": true,
            "action": "get_tree",
            "elements": elements,
            "count": count,
            "window": window_label,
            "backend": "linux-x11",
            "screen": {
                "width": screen.width_in_pixels,
                "height": screen.height_in_pixels
            },
            "elapsed_ms": started.elapsed().as_millis() as u64
        }))
    }

    #[cfg(test)]
    mod tests {
        use super::KeyboardMap;

        fn keyboard_map(keysyms: Vec<u32>, per_keycode: usize, min_keycode: u8) -> KeyboardMap {
            let max_keycode = min_keycode + (keysyms.len() / per_keycode) as u8 - 1;
            KeyboardMap {
                keysyms,
                per_keycode,
                min_keycode,
                max_keycode,
            }
        }

        #[test]
        fn lookup_only_considers_group_one_columns() {
            let keyboard = keyboard_map(
                vec![
                    'a' as u32,
                    'A' as u32,
                    'ą' as u32,
                    'Ą' as u32,
                    '1' as u32,
                    '!' as u32,
                    0,
                    0,
                ],
                4,
                8,
            );

            assert_eq!(keyboard.lookup('a' as u32), Some((8, false)));
            assert_eq!(keyboard.lookup('A' as u32), Some((8, true)));
            assert_eq!(keyboard.lookup('!' as u32), Some((9, true)));
            // Group 2 columns must never be reported as unshifted Group 1 keys.
            assert_eq!(keyboard.lookup('ą' as u32), None);
            assert_eq!(keyboard.lookup('Ą' as u32), None);
        }

        #[test]
        fn lookup_char_falls_back_when_column_one_is_omitted() {
            let keyboard = keyboard_map(vec!['a' as u32, '1' as u32], 1, 8);

            assert_eq!(keyboard.lookup_char('a'), Some((8, false)));
            assert_eq!(keyboard.lookup_char('A'), Some((8, true)));
            assert_eq!(keyboard.lookup_char('!'), Some((9, true)));
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn enabled_policy() -> NodePolicy {
        NodePolicy {
            read_only: false,
            allow_shell: true,
            allow_desktop_input: true,
            ..NodePolicy::default()
        }
    }

    #[test]
    fn tool_definition_matches_the_reference_schema() {
        let tools = desktop_input_tool_definitions();
        assert_eq!(tools.len(), 1);
        let tool = &tools[0];
        assert_eq!(tool.name, "desktop_input");
        assert_eq!(tool.input_schema["type"], "object");
        assert_eq!(tool.input_schema["required"], json!(["action"]));
        assert_eq!(tool.input_schema["additionalProperties"], false);

        let actions = tool.input_schema["properties"]["action"]["enum"]
            .as_array()
            .expect("action enum");
        let names: Vec<&str> = actions.iter().filter_map(Value::as_str).collect();
        assert_eq!(names, DESKTOP_INPUT_ACTIONS.to_vec());
        assert_eq!(
            tool.input_schema["properties"]["button"]["enum"],
            json!(["left", "right", "middle"])
        );
        assert_eq!(
            tool.input_schema["properties"]["keys"]["items"]["type"],
            "string"
        );
    }

    #[test]
    fn policy_guards_block_read_only_missing_shell_and_disabled_input() {
        let args = json!({ "action": "get_cursor" });

        let mut policy = enabled_policy();
        policy.read_only = true;
        let error = desktop_input(&policy, &args).unwrap_err();
        assert!(error.contains("read-only"), "unexpected error: {error}");

        let mut policy = enabled_policy();
        policy.allow_shell = false;
        let error = desktop_input(&policy, &args).unwrap_err();
        assert!(error.contains("shell"), "unexpected error: {error}");
        assert!(error.contains("disabled"), "unexpected error: {error}");

        let mut policy = enabled_policy();
        policy.allow_desktop_input = false;
        let error = desktop_input(&policy, &args).unwrap_err();
        assert!(
            error.contains("desktop_input") && error.contains("disabled"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn sandbox_isolation_blocks_desktop_input() {
        let policy = enabled_policy();
        let error = ensure_desktop_input_allowed_with_sandbox(&policy, true)
            .expect_err("sandbox isolation must block desktop input");
        assert!(error.contains("sandbox"), "unexpected error: {error}");
        assert!(error.contains("desktop_input_disabled"), "{error}");

        if desktop_input_env_enabled() {
            assert!(ensure_desktop_input_allowed_with_sandbox(&policy, false).is_ok());
        }
    }

    #[test]
    fn action_validation_rejects_unknown_and_missing_actions() {
        if !desktop_input_env_enabled() {
            return;
        }
        let policy = enabled_policy();
        let error = desktop_input(&policy, &json!({ "action": "bogus" })).unwrap_err();
        assert!(error.contains("invalid action"));
        assert!(error.contains("get_cursor"));

        let error = desktop_input(&policy, &json!({})).unwrap_err();
        assert!(error.contains("invalid action"));
    }

    #[test]
    fn auto_click_pattern_order_matches_control_types() {
        assert_eq!(auto_click_pattern_order("CheckBox")[0], "toggle");
        assert_eq!(auto_click_pattern_order("RadioButton")[0], "select");
        assert_eq!(auto_click_pattern_order("TabItem")[0], "select");
        assert_eq!(auto_click_pattern_order("ListItem")[0], "select");
        assert_eq!(auto_click_pattern_order("ComboBox")[0], "expand_collapse");
        assert_eq!(auto_click_pattern_order("TreeItem")[0], "expand_collapse");
        assert_eq!(auto_click_pattern_order("Button")[0], "invoke");
        assert_eq!(auto_click_pattern_order("MenuItem")[0], "invoke");
    }

    #[test]
    fn sequence_enforces_the_maximum_step_count() {
        let steps: Vec<Value> = (0..=MAX_SEQUENCE_STEPS)
            .map(|_| json!({ "action": "wait", "ms": 0 }))
            .collect();
        let error = sequence_steps(&json!({
            "action": "sequence",
            "steps": steps
        }))
        .unwrap_err();
        assert!(error.contains("25"), "unexpected error: {error}");

        let steps: Vec<Value> = (0..MAX_SEQUENCE_STEPS)
            .map(|_| json!({ "action": "wait", "ms": 0 }))
            .collect();
        assert!(sequence_steps(&json!({ "steps": steps })).is_ok());
    }

    #[test]
    fn sequence_rejects_nested_sequences() {
        let error = sequence_steps(&json!({
            "action": "sequence",
            "steps": [
                { "action": "wait", "ms": 0 },
                { "action": "sequence", "steps": [{ "action": "wait", "ms": 0 }] }
            ]
        }))
        .unwrap_err();
        assert!(
            error.to_lowercase().contains("nested"),
            "unexpected error: {error}"
        );

        let error = sequence_steps(&json!({
            "steps": [{ "steps": [{ "action": "wait", "ms": 0 }] }]
        }))
        .unwrap_err();
        assert!(error.to_lowercase().contains("nested"));
    }

    #[test]
    fn sequence_rejects_empty_and_malformed_steps() {
        let error = sequence_steps(&json!({ "steps": [] })).unwrap_err();
        assert!(error.contains("non-empty"));
        let error = sequence_steps(&json!({ "steps": [42] })).unwrap_err();
        assert!(error.contains("object"));
        let error = sequence_steps(&json!({ "steps": [{}] })).unwrap_err();
        assert!(error.contains("requires an action"));
        let error = sequence_steps(&json!({ "steps": [{ "action": "bogus" }] })).unwrap_err();
        assert!(error.contains("invalid action"));
    }

    #[test]
    fn wait_is_defaulted_and_clamped() {
        assert_eq!(resolve_wait_ms(&json!({})).unwrap(), 500);
        assert_eq!(resolve_wait_ms(&json!({ "ms": null })).unwrap(), 500);
        assert_eq!(resolve_wait_ms(&json!({ "ms": -100 })).unwrap(), 0);
        assert_eq!(
            resolve_wait_ms(&json!({ "ms": MAX_WAIT_MS + 1 })).unwrap(),
            MAX_WAIT_MS
        );
        assert_eq!(resolve_wait_ms(&json!({ "ms": 250 })).unwrap(), 250);
        assert!(resolve_wait_ms(&json!({ "ms": "soon" })).is_err());
    }

    #[test]
    fn tree_items_are_clamped() {
        assert_eq!(max_tree_items(&json!({})), DEFAULT_MAX_TREE_ITEMS);
        assert_eq!(max_tree_items(&json!({ "max_items": 0 })), 1);
        assert_eq!(
            max_tree_items(&json!({ "max_items": 9999 })),
            MAX_TREE_ITEMS
        );
        assert_eq!(max_tree_items(&json!({ "max_items": 42 })), 42);
    }

    #[test]
    fn argument_validation_covers_click_drag_scroll_and_text() {
        let policy = enabled_policy();
        if !desktop_input_env_enabled() {
            return;
        }

        let error = desktop_input(&policy, &json!({ "action": "click", "x": 1 })).unwrap_err();
        assert!(error.contains("y is required"));

        let error = desktop_input(
            &policy,
            &json!({
                "action": "drag",
                "x": 1,
                "y": 2,
                "to_x": 3
            }),
        )
        .unwrap_err();
        assert!(error.contains("to_y"));

        let error = desktop_input(&policy, &json!({ "action": "scroll" })).unwrap_err();
        assert!(error.contains("non-zero"));

        let error =
            desktop_input(&policy, &json!({ "action": "type_text", "text": "" })).unwrap_err();
        assert!(error.contains("non-empty"));

        let error = desktop_input(&policy, &json!({ "action": "key_press" })).unwrap_err();
        assert!(error.contains("key_press requires"));
    }

    #[test]
    fn key_split_supports_strings_and_lists() {
        assert_eq!(
            split_key_names(&json!({ "keys": "ctrl+c" })).unwrap(),
            vec!["ctrl".to_string(), "c".to_string()]
        );
        assert_eq!(
            split_key_names(&json!({ "key": "Enter" })).unwrap(),
            vec!["Enter".to_string()]
        );
        assert_eq!(
            split_key_names(&json!({ "keys": ["ctrl", "alt", "delete"] })).unwrap(),
            vec!["ctrl".to_string(), "alt".to_string(), "delete".to_string()]
        );
        assert!(split_key_names(&json!({ "keys": [] })).is_err());
    }

    #[test]
    fn sequence_executes_cross_platform_wait_steps() {
        if !desktop_input_env_enabled() {
            return;
        }
        let policy = enabled_policy();
        let result = desktop_input(
            &policy,
            &json!({
                "action": "sequence",
                "steps": [
                    { "action": "wait", "ms": 0 },
                    { "action": "wait", "ms": 1 }
                ]
            }),
        )
        .unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(result["completed"], 2);
        assert_eq!(result["results"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn sequence_returns_structured_failure_for_a_bad_step() {
        if !desktop_input_env_enabled() {
            return;
        }
        let policy = enabled_policy();
        let result = desktop_input(
            &policy,
            &json!({
                "action": "sequence",
                "steps": [
                    { "action": "wait", "ms": 0 },
                    { "action": "click", "x": 1 }
                ]
            }),
        )
        .unwrap();
        assert_eq!(result["ok"], false);
        assert_eq!(result["completed"], 1);
        assert_eq!(result["failed_step"], 1);
        assert!(result["error"]
            .as_str()
            .is_some_and(|error| error.contains("y")));
        assert_eq!(result["results"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn wait_action_returns_the_clamped_duration() {
        if !desktop_input_env_enabled() {
            return;
        }
        let policy = enabled_policy();
        let result = desktop_input(&policy, &json!({ "action": "wait", "ms": 0 })).unwrap();
        assert_eq!(result, json!({ "ok": true, "action": "wait", "ms": 0 }));
    }

    #[cfg(windows)]
    #[test]
    fn key_names_resolve_to_windows_virtual_keys() {
        use super::windows_backend::resolve_vk;

        assert_eq!(resolve_vk("ctrl"), Some(0x11));
        assert_eq!(resolve_vk("Control"), Some(0x11));
        assert_eq!(resolve_vk("Enter"), Some(0x0D));
        assert_eq!(resolve_vk("esc"), Some(0x1B));
        assert_eq!(resolve_vk("a"), Some(0x41));
        assert_eq!(resolve_vk("A"), Some(0x41));
        assert_eq!(resolve_vk("5"), Some(0x35));
        assert_eq!(resolve_vk("f12"), Some(0x7B));
        assert_eq!(resolve_vk(";"), Some(0xBA));
        assert_eq!(resolve_vk("not_a_real_key"), None);
    }

    #[cfg(windows)]
    #[test]
    fn shifted_symbols_resolve_to_a_base_vk_plus_shift() {
        use super::windows_backend::resolve_key_with_shift;

        assert_eq!(resolve_key_with_shift("!"), Some((0x31, true)));
        assert_eq!(resolve_key_with_shift("A"), Some((0x41, true)));
        assert_eq!(resolve_key_with_shift("a"), Some((0x41, false)));
        assert_eq!(resolve_key_with_shift("/"), Some((0xBF, false)));
        assert_eq!(resolve_key_with_shift("nope"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn availability_tracks_the_display_environment() {
        let expected = std::env::var_os("DISPLAY")
            .map(|value| !value.is_empty())
            .unwrap_or(false);
        assert_eq!(is_desktop_input_available(), expected);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn key_names_resolve_to_x11_keysyms() {
        use super::linux_backend::key_name_to_keysym;

        assert_eq!(key_name_to_keysym("ctrl"), Some(0xFFE3));
        assert_eq!(key_name_to_keysym("Control"), Some(0xFFE3));
        assert_eq!(key_name_to_keysym("Enter"), Some(0xFF0D));
        assert_eq!(key_name_to_keysym("esc"), Some(0xFF1B));
        assert_eq!(key_name_to_keysym("a"), Some(0x61));
        assert_eq!(key_name_to_keysym("A"), Some(0x41));
        assert_eq!(key_name_to_keysym("5"), Some(0x35));
        assert_eq!(key_name_to_keysym("f12"), Some(0xFFC9));
        assert_eq!(key_name_to_keysym(";"), Some(0x3B));
        assert_eq!(key_name_to_keysym("not_a_real_key"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_x11_live_smoke_test() {
        if !is_desktop_input_available() || !desktop_input_env_enabled() {
            return;
        }

        let policy = enabled_policy();

        let cursor = desktop_input(&policy, &json!({ "action": "get_cursor" }))
            .expect("get_cursor should work when DISPLAY is set");
        assert_eq!(cursor["ok"], true);
        assert!(cursor["x"].as_i64().is_some());
        assert!(cursor["y"].as_i64().is_some());

        let width = cursor["screen"]["width"]
            .as_i64()
            .expect("screen width")
            .max(1);
        let height = cursor["screen"]["height"]
            .as_i64()
            .expect("screen height")
            .max(1);
        let target_x = (width - 1).min(50);
        let target_y = (height - 1).min(50);

        let moved = desktop_input(
            &policy,
            &json!({ "action": "move", "x": target_x, "y": target_y }),
        )
        .expect("move should work when DISPLAY is set");
        assert_eq!(moved["ok"], true);

        let after = desktop_input(&policy, &json!({ "action": "get_cursor" }))
            .expect("get_cursor after move");
        assert_eq!(after["x"].as_i64(), Some(target_x));
        assert_eq!(after["y"].as_i64(), Some(target_y));

        let tree = desktop_input(&policy, &json!({ "action": "get_tree" }))
            .expect("get_tree should work when DISPLAY is set");
        assert_eq!(tree["backend"], "linux-x11");
        assert_eq!(tree["ok"], true);
        assert!(tree["elements"].is_array());
        assert_eq!(
            tree["count"].as_u64().unwrap(),
            tree["elements"].as_array().unwrap().len() as u64
        );
        assert!(tree["elapsed_ms"].as_u64().is_some());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn key_names_resolve_to_macos_keycodes_and_flags() {
        use super::macos_backend::{
            is_modifier_keycode, key_name_to_macos_keycode_and_flag,
            K_CG_EVENT_FLAG_MASK_ALTERNATE, K_CG_EVENT_FLAG_MASK_COMMAND,
            K_CG_EVENT_FLAG_MASK_CONTROL, K_CG_EVENT_FLAG_MASK_SHIFT,
        };

        assert_eq!(
            key_name_to_macos_keycode_and_flag("shift"),
            Some((0x38, K_CG_EVENT_FLAG_MASK_SHIFT))
        );
        assert_eq!(
            key_name_to_macos_keycode_and_flag("ctrl"),
            Some((0x3B, K_CG_EVENT_FLAG_MASK_CONTROL))
        );
        assert_eq!(
            key_name_to_macos_keycode_and_flag("Control"),
            Some((0x3B, K_CG_EVENT_FLAG_MASK_CONTROL))
        );
        assert_eq!(
            key_name_to_macos_keycode_and_flag("alt"),
            Some((0x3A, K_CG_EVENT_FLAG_MASK_ALTERNATE))
        );
        assert_eq!(
            key_name_to_macos_keycode_and_flag("option"),
            Some((0x3A, K_CG_EVENT_FLAG_MASK_ALTERNATE))
        );
        assert_eq!(
            key_name_to_macos_keycode_and_flag("cmd"),
            Some((0x37, K_CG_EVENT_FLAG_MASK_COMMAND))
        );
        assert_eq!(
            key_name_to_macos_keycode_and_flag("command"),
            Some((0x37, K_CG_EVENT_FLAG_MASK_COMMAND))
        );
        assert_eq!(
            key_name_to_macos_keycode_and_flag("super"),
            Some((0x37, K_CG_EVENT_FLAG_MASK_COMMAND))
        );

        assert!(is_modifier_keycode(0x37));
        assert!(is_modifier_keycode(0x38));
        assert!(is_modifier_keycode(0x3A));
        assert!(is_modifier_keycode(0x3B));
        assert!(!is_modifier_keycode(0x00));

        assert_eq!(key_name_to_macos_keycode_and_flag("Enter"), Some((0x24, 0)));
        assert_eq!(key_name_to_macos_keycode_and_flag("tab"), Some((0x30, 0)));
        assert_eq!(key_name_to_macos_keycode_and_flag("space"), Some((0x31, 0)));
        assert_eq!(
            key_name_to_macos_keycode_and_flag("backspace"),
            Some((0x33, 0))
        );
        assert_eq!(
            key_name_to_macos_keycode_and_flag("delete"),
            Some((0x75, 0))
        );
        assert_eq!(key_name_to_macos_keycode_and_flag("esc"), Some((0x35, 0)));
        assert_eq!(key_name_to_macos_keycode_and_flag("left"), Some((0x7B, 0)));
        assert_eq!(key_name_to_macos_keycode_and_flag("right"), Some((0x7C, 0)));
        assert_eq!(key_name_to_macos_keycode_and_flag("down"), Some((0x7D, 0)));
        assert_eq!(key_name_to_macos_keycode_and_flag("up"), Some((0x7E, 0)));
        assert_eq!(key_name_to_macos_keycode_and_flag("home"), Some((0x73, 0)));
        assert_eq!(key_name_to_macos_keycode_and_flag("end"), Some((0x77, 0)));
        assert_eq!(key_name_to_macos_keycode_and_flag("pgup"), Some((0x74, 0)));
        assert_eq!(key_name_to_macos_keycode_and_flag("pgdn"), Some((0x79, 0)));
        assert_eq!(key_name_to_macos_keycode_and_flag("f1"), Some((0x7A, 0)));
        assert_eq!(key_name_to_macos_keycode_and_flag("f12"), Some((0x6F, 0)));
        assert_eq!(key_name_to_macos_keycode_and_flag("a"), Some((0x00, 0)));
        assert_eq!(
            key_name_to_macos_keycode_and_flag("A"),
            Some((0x00, K_CG_EVENT_FLAG_MASK_SHIFT))
        );
        assert_eq!(key_name_to_macos_keycode_and_flag("5"), Some((0x17, 0)));
        assert_eq!(key_name_to_macos_keycode_and_flag(";"), Some((0x29, 0)));
        assert_eq!(
            key_name_to_macos_keycode_and_flag("!"),
            Some((0x12, K_CG_EVENT_FLAG_MASK_SHIFT))
        );
        assert_eq!(key_name_to_macos_keycode_and_flag("not_a_real_key"), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_scroll_axes_and_type_segments_preserve_conventions() {
        use super::macos_backend::{build_type_segments, scroll_wheel_axes, TypeSegment};

        assert_eq!(scroll_wheel_axes(3, 0), (3, 0));
        assert_eq!(scroll_wheel_axes(-5, 2), (-5, -2));
        assert_eq!(scroll_wheel_axes(i64::MAX, i64::MIN), (i32::MAX, i32::MAX));

        let segments = build_type_segments("ab\r\nc\td\r");
        assert_eq!(
            segments,
            vec![
                TypeSegment::Unicode("ab".encode_utf16().collect()),
                TypeSegment::KeyTap(0x24),
                TypeSegment::Unicode("c".encode_utf16().collect()),
                TypeSegment::KeyTap(0x30),
                TypeSegment::Unicode("d".encode_utf16().collect()),
                TypeSegment::KeyTap(0x24),
            ]
        );

        // Ensure 20-code-unit chunking never splits a 2-unit surrogate pair.
        let text = format!("{}🚀x", "a".repeat(19));
        let chunked = build_type_segments(&text);
        assert_eq!(
            chunked,
            vec![
                TypeSegment::Unicode("a".repeat(19).encode_utf16().collect()),
                TypeSegment::Unicode("🚀x".encode_utf16().collect()),
            ]
        );
    }

    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    #[test]
    fn unsupported_platform_returns_a_clean_error() {
        let policy = enabled_policy();
        if !desktop_input_env_enabled() {
            return;
        }
        let error = desktop_input(&policy, &json!({ "action": "get_cursor" })).unwrap_err();
        assert_eq!(error, UNSUPPORTED_ERROR);
        assert!(!is_desktop_input_available());
    }
}
