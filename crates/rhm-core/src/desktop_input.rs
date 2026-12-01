//! Cross-platform native desktop mouse/keyboard control (`desktop_input`).
//!
//! * **Windows** – direct Win32 `SendInput`/`SetCursorPos` plus a COM
//!   `IUIAutomation` tree walk. No PowerShell is spawned.
//! * **Linux** – pure-Rust `x11rb` XTEST events plus an X11 window-tree walk.
//!   This works on regular X11 desktops and on WSL2 Xvfb + openbox.
//! * **Everywhere else** – a clean [`Err`].
//!
//! The tool surface mirrors the Python `core/desktop_input.py` reference:
//! `get_cursor`, `get_tree`, `move`, `click`, `drag`, `scroll`, `type_text`,
//! `key_press`, `wait` and `sequence` (at most 25 steps).

use std::time::Duration;
#[cfg(any(windows, target_os = "linux"))]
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
#[cfg(not(any(windows, target_os = "linux")))]
const UNSUPPORTED_ERROR: &str = "desktop_input is supported on Windows and Linux X11";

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

    #[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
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
        description: "Inspect Windows UI tree (get_tree), batch steps (sequence), and simulate mouse/keyboard input on Windows desktop.",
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
                "steps": { "type": "array", "items": { "type": "object" } }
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

#[cfg(not(any(windows, target_os = "linux")))]
pub fn is_desktop_input_available() -> bool {
    false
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

    match action.as_str() {
        "wait" => handle_wait(args),
        "sequence" => handle_sequence(policy, args),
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
    if policy.read_only {
        return Err("server is in read-only mode".to_string());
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

fn handle_sequence(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    let steps = sequence_steps(args)?;
    let mut results = Vec::with_capacity(steps.len());

    for (index, step) in steps.iter().enumerate() {
        match desktop_input(policy, step) {
            Ok(result) => results.push(result),
            Err(error) => {
                let completed = results.len();
                return Ok(json!({
                    "ok": false,
                    "action": "sequence",
                    "completed": completed,
                    "failed_step": index,
                    "error": error,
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

#[cfg(not(any(windows, target_os = "linux")))]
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

#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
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

#[cfg(windows)]
fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(windows)]
fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

// ---------------------------------------------------------------------------
// Windows backend
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod windows_backend {
    use super::*;

    use windows::core::IUnknown;
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, RPC_E_CHANGED_MODE};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED,
    };
    use windows::Win32::UI::Accessibility::{CUIAutomation, IUIAutomation, TreeScope_Descendants};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
        KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_HWHEEL,
        MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
        MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT,
        MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetCursorPos, GetForegroundWindow, GetSystemMetrics, GetWindowTextLengthW,
        GetWindowTextW, IsWindowVisible, SetCursorPos, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
        SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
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
        ensure_dpi_awareness();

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

    fn get_cursor() -> Result<Value, String> {
        let mut point = POINT::default();
        unsafe { GetCursorPos(&mut point) }
            .map_err(|error| format!("GetCursorPos failed: {error}"))?;
        let vx = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
        let vy = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
        let vw = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
        let vh = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
        Ok(json!({
            "ok": true,
            "action": "get_cursor",
            "x": point.x,
            "y": point.y,
            "virtual_screen": { "x": vx, "y": vy, "width": vw, "height": vh }
        }))
    }

    fn move_pointer(args: &Value) -> Result<Value, String> {
        let x = required_i32(args, "x")?;
        let y = required_i32(args, "y")?;
        unsafe { SetCursorPos(x, y) }
            .map_err(|error| format!("SetCursorPos({x}, {y}) failed: {error}"))?;
        Ok(json!({ "ok": true, "action": "move", "x": x, "y": y }))
    }

    fn click(args: &Value) -> Result<Value, String> {
        let x = required_i32(args, "x")?;
        let y = required_i32(args, "y")?;
        let button = mouse_button(args)?;
        let count = click_count(args)?;
        let (down, up) = button_flags(button);

        unsafe { SetCursorPos(x, y) }
            .map_err(|error| format!("SetCursorPos({x}, {y}) failed: {error}"))?;

        let mut events = Vec::with_capacity(count as usize * 2);
        for _ in 0..count {
            events.push(mouse_event(down, 0));
            events.push(mouse_event(up, 0));
        }
        send_inputs(&events)?;

        Ok(json!({
            "ok": true,
            "action": "click",
            "x": x,
            "y": y,
            "button": button.as_str(),
            "count": count
        }))
    }

    fn drag(args: &Value) -> Result<Value, String> {
        let x = required_i32(args, "x")?;
        let y = required_i32(args, "y")?;
        let to_x = required_i32(args, "to_x")?;
        let to_y = required_i32(args, "to_y")?;
        let button = mouse_button(args)?;
        let (down, up) = button_flags(button);

        unsafe { SetCursorPos(x, y) }
            .map_err(|error| format!("SetCursorPos({x}, {y}) failed: {error}"))?;
        send_inputs(&[mouse_event(down, 0)])?;
        std::thread::sleep(Duration::from_millis(50));

        if let Err(error) = unsafe { SetCursorPos(to_x, to_y) } {
            let _ = send_inputs(&[mouse_event(up, 0)]);
            return Err(format!("SetCursorPos({to_x}, {to_y}) failed: {error}"));
        }
        send_inputs(&[mouse_event(up, 0)])?;

        Ok(json!({
            "ok": true,
            "action": "drag",
            "x": x,
            "y": y,
            "to_x": to_x,
            "to_y": to_y,
            "button": button.as_str()
        }))
    }

    fn scroll(args: &Value) -> Result<Value, String> {
        let delta_y = optional_i64(args, "delta_y")?.unwrap_or(0);
        let delta_x = optional_i64(args, "delta_x")?.unwrap_or(0);
        if delta_y == 0 && delta_x == 0 {
            return Err("scroll requires non-zero delta_y or delta_x".to_string());
        }

        if let (Some(x), Some(y)) = (optional_i32(args, "x")?, optional_i32(args, "y")?) {
            unsafe { SetCursorPos(x, y) }
                .map_err(|error| format!("SetCursorPos({x}, {y}) failed: {error}"))?;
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

        Ok(json!({
            "ok": true,
            "action": "scroll",
            "delta_y": delta_y,
            "delta_x": delta_x
        }))
    }

    fn type_text(args: &Value) -> Result<Value, String> {
        let text = required_text(args)?;
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        let mut events = Vec::new();

        let mut segments = normalized.split('\n').peekable();
        while let Some(segment) = segments.next() {
            for unit in segment.encode_utf16() {
                events.push(key_event(0, unit, KEYEVENTF_UNICODE));
                events.push(key_event(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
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
            "chars": text.chars().count()
        }))
    }

    fn key_press(args: &Value) -> Result<Value, String> {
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

        Ok(json!({ "ok": true, "action": "key_press", "keys": names }))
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
        found: Option<HWND>,
    }

    unsafe extern "system" fn enum_window_callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if lparam.0 == 0 {
            return BOOL(0);
        }
        let search = &mut *(lparam.0 as *mut WindowSearch);
        if IsWindowVisible(hwnd).as_bool() {
            let title = window_title(hwnd);
            if !title.is_empty() && title.to_lowercase().contains(&search.needle) {
                search.found = Some(hwnd);
                return BOOL(0);
            }
        }
        BOOL(1)
    }

    fn find_window_by_title(needle: &str) -> Option<HWND> {
        let needle = needle.trim();
        if needle.is_empty() {
            return None;
        }
        let mut search = WindowSearch {
            needle: needle.to_lowercase(),
            found: None,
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
        let uia: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation, None::<&IUnknown>, CLSCTX_INPROC_SERVER) }
                .map_err(|error| format!("CoCreateInstance(CUIAutomation) failed: {error}"))?;

        let hwnd = find_window_by_title(&window_filter)
            .unwrap_or_else(|| unsafe { GetForegroundWindow() });
        if hwnd.is_invalid() {
            return Err("no active window found".to_string());
        }

        let mut selected = unsafe { uia.ElementFromHandle(hwnd) }.ok();
        if selected.is_none() {
            selected = unsafe { uia.GetFocusedElement() }.ok();
        }
        if selected.is_none() {
            selected = unsafe { uia.GetRootElement() }.ok();
        }
        let root_element = selected.ok_or_else(|| "no active window found".to_string())?;

        let window_name = unsafe { root_element.CurrentName() }
            .ok()
            .map(|name| name.to_string())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| window_title(hwnd));

        let condition = unsafe { uia.CreateTrueCondition() }
            .map_err(|error| format!("CreateTrueCondition failed: {error}"))?;
        let array = unsafe { root_element.FindAll(TreeScope_Descendants, &condition) }
            .map_err(|error| format!("UIA FindAll failed: {error}"))?;
        let length = unsafe { array.Length() }.unwrap_or(0).max(0);

        let mut elements = Vec::new();
        for index in 0..length {
            if elements.len() >= max_items {
                break;
            }
            let Ok(element) = (unsafe { array.GetElement(index) }) else {
                continue;
            };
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

    fn ensure_dpi_awareness() {
        use std::sync::Once;

        static ONCE: Once = Once::new();
        ONCE.call_once(|| unsafe {
            type SetDpiContext = unsafe extern "system" fn(isize) -> i32;
            type SetDpiAware = unsafe extern "system" fn() -> i32;

            // `windows` 0.58 with the features enabled for this crate does not
            // expose the HiDpi module, so resolve the DPI APIs dynamically.
            // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 == -4.
            let user32 = GetModuleHandleW(windows::core::w!("user32.dll").as_ptr());
            if user32.is_null() {
                return;
            }

            let set_context = GetProcAddress(
                user32,
                c"SetProcessDpiAwarenessContext".as_ptr().cast::<u8>(),
            );
            if !set_context.is_null() {
                let set_context: SetDpiContext = std::mem::transmute(set_context);
                if set_context(-4) != 0 {
                    return;
                }
            }

            let set_aware = GetProcAddress(user32, c"SetProcessDPIAware".as_ptr().cast::<u8>());
            if !set_aware.is_null() {
                let set_aware: SetDpiAware = std::mem::transmute(set_aware);
                let _ = set_aware();
            }
        });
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

    fn move_pointer_action(args: &Value) -> Result<Value, String> {
        let x = required_i32(args, "x")?;
        let y = required_i32(args, "y")?;
        let (conn, screen_num) = connect()?;
        let root = root_window(&conn, screen_num)?;
        move_pointer(&conn, root, x, y)?;
        Ok(json!({ "ok": true, "action": "move", "x": x, "y": y }))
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

        let (conn, screen_num) = connect()?;
        let root = root_window(&conn, screen_num)?;
        move_pointer(&conn, root, x, y)?;
        for _ in 0..count {
            button_event(&conn, root, button, true)?;
            button_event(&conn, root, button, false)?;
        }
        conn.sync()
            .map_err(|error| format!("X11 sync failed: {error}"))?;

        Ok(json!({
            "ok": true,
            "action": "click",
            "x": x,
            "y": y,
            "button": button.as_str(),
            "count": count
        }))
    }

    fn drag(args: &Value) -> Result<Value, String> {
        let x = required_i32(args, "x")?;
        let y = required_i32(args, "y")?;
        let to_x = required_i32(args, "to_x")?;
        let to_y = required_i32(args, "to_y")?;
        let button = mouse_button(args)?;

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

        Ok(json!({
            "ok": true,
            "action": "drag",
            "x": x,
            "y": y,
            "to_x": to_x,
            "to_y": to_y,
            "button": button.as_str()
        }))
    }

    fn scroll(args: &Value) -> Result<Value, String> {
        let delta_y = optional_i64(args, "delta_y")?.unwrap_or(0);
        let delta_x = optional_i64(args, "delta_x")?.unwrap_or(0);
        if delta_y == 0 && delta_x == 0 {
            return Err("scroll requires non-zero delta_y or delta_x".to_string());
        }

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

        Ok(json!({
            "ok": true,
            "action": "scroll",
            "delta_y": delta_y,
            "delta_x": delta_x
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
            "chars": text.chars().count()
        }))
    }

    fn key_press(args: &Value) -> Result<Value, String> {
        let names = split_key_names(args)?;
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

        Ok(json!({ "ok": true, "action": "key_press", "keys": names }))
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

    #[cfg(not(any(windows, target_os = "linux")))]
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
