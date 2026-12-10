//! Device action tools: `device_control`, `device_capture` and
//! `device_messages`.
//!
//! These are the Rust port of the Python v0.7.6 device branch. Every action is
//! executed as a bare `termux-*` argv list through [`crate::termux_api`]; no
//! shell is involved, and every argument is validated and clamped before the
//! command is built. Two operator switches gate the surface:
//!
//! * `MESH_DEVICE_ACTIONS` (default enabled) guards `device_control` (except
//!   `call`) and `device_capture`.
//! * `MESH_DEVICE_PIM` (default disabled) guards `device_messages` and the
//!   `call` control action, because SMS, contacts, the call log and phone calls
//!   are private data.
//!
//! A read-only [`NodePolicy`] further restricts both tools to the observation
//! actions. On a host that is not Termux/Android the tools answer
//! `{"available": false, ...}` rather than failing: a phone action on a laptop is
//! an explanation, not an error.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::policy::NodePolicy;
use crate::protocol::ToolDefinition;

// ---------------------------------------------------------------------------
// Action tables
// ---------------------------------------------------------------------------

const CONTROL_ACTIONS: &[&str] = &[
    "volume_get",
    "volume_set",
    "torch",
    "brightness",
    "vibrate",
    "toast",
    "notify",
    "notify_list",
    "notify_remove",
    "tts",
    "clipboard_get",
    "clipboard_set",
    "open_url",
    "open",
    "share",
    "media_player",
    "wifi_enable",
    "download",
    "infrared_frequencies",
    "infrared_transmit",
    "wake_lock",
    "wake_unlock",
    "fingerprint",
    "dialog",
    "usb_list",
    "call",
];

const CAPTURE_ACTIONS: &[&str] = &[
    "photo",
    "camera_list",
    "location",
    "mic_record",
    "mic_record_status",
    "mic_record_stop",
    "sensor",
];

const MESSAGE_ACTIONS: &[&str] = &["sms_list", "sms_send", "call_log", "contacts"];

/// Actions that only read state and are therefore permitted in read-only mode.
const READ_ONLY_ACTIONS: &[&str] = &[
    "volume_get",
    "notify_list",
    "clipboard_get",
    "usb_list",
    "infrared_frequencies",
    "camera_list",
    "mic_record_status",
    "sms_list",
    "call_log",
    "contacts",
];

const DEVICE_STREAMS: &[&str] = &["alarm", "call", "music", "notification", "ring", "system"];

const MEDIA_COMMANDS: &[&str] = &["play", "pause", "stop", "info"];
const LOCATION_PROVIDERS: &[&str] = &["gps", "network", "passive"];
const LOCATION_REQUESTS: &[&str] = &["once", "last", "updates"];
const SMS_TYPES: &[&str] = &["all", "inbox", "sent", "draft", "outbox"];

const DEFAULT_NOTIFICATION_TITLE: &str = "Remote Harness MCP";
const CAPTURE_DIR_NAME: &str = "rhm-captures";
const ACTIONS_DISABLED: &str = "device actions are disabled by MESH_DEVICE_ACTIONS";
const PIM_DISABLED: &str = "device messages are disabled: set MESH_DEVICE_PIM=1 to enable \
SMS, call log and contacts";
const CALL_PIM_DISABLED: &str = "phone calls are disabled: set MESH_DEVICE_PIM=1 to enable the \
call action";

static CAPTURE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// Tool definitions
// ---------------------------------------------------------------------------

/// MCP definitions for the three device action tools.
pub fn device_action_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "device_control",
            description:
                "Reversible device actions: volume, torch, notifications, clipboard, media.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": CONTROL_ACTIONS
                    },
                    "stream": { "type": "string", "enum": DEVICE_STREAMS },
                    "level": { "type": "integer" },
                    "on": { "type": "boolean" },
                    "duration_ms": { "type": "integer" },
                    "text": { "type": "string" },
                    "title": { "type": "string" },
                    "content": { "type": "string" },
                    "id": { "type": "string" },
                    "url": { "type": "string" },
                    "path": { "type": "string" },
                    "command": { "type": "string", "enum": MEDIA_COMMANDS },
                    "frequency": { "type": "integer" },
                    "pattern": { "type": "string" },
                    "number": { "type": "string" },
                    "timeout_sec": { "type": "integer" }
                },
                "required": ["action"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "device_capture",
            description: "Phone capture: camera, location, microphone, sensors.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": CAPTURE_ACTIONS
                    },
                    "camera_id": { "type": "integer" },
                    "path": { "type": "string" },
                    "provider": { "type": "string", "enum": LOCATION_PROVIDERS },
                    "request": { "type": "string", "enum": LOCATION_REQUESTS },
                    "duration_sec": { "type": "integer" },
                    "limit": { "type": "integer" },
                    "sensor": { "type": "string" },
                    "timeout_sec": { "type": "integer" }
                },
                "required": ["action"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "device_messages",
            description: "Phone PIM: SMS, call log and contacts (MESH_DEVICE_PIM=1).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": MESSAGE_ACTIONS
                    },
                    "limit": { "type": "integer" },
                    "offset": { "type": "integer" },
                    "type": { "type": "string" },
                    "number": { "type": "string" },
                    "text": { "type": "string" },
                    "query": { "type": "string" },
                    "timeout_sec": { "type": "integer" }
                },
                "required": ["action"],
                "additionalProperties": false
            }),
        },
    ]
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Execute one `device_control` action.
pub fn device_control(
    policy: &NodePolicy,
    args: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let action = require_action(args, "device_control", CONTROL_ACTIONS)?;
    // `call` dials a phone number, so it belongs to the private-data surface
    // (`MESH_DEVICE_PIM`) rather than the general device-actions switch.
    if action == "call" {
        if !device_pim_enabled() {
            return Err(CALL_PIM_DISABLED.to_string());
        }
    } else if !device_actions_enabled() {
        return Err(ACTIONS_DISABLED.to_string());
    }
    if policy.read_only && !READ_ONLY_ACTIONS.contains(&action.as_str()) {
        return Err(read_only_error(&action));
    }

    let prepared = build_control_command(policy, &action, args)?;
    if !crate::termux_api::is_termux_env() {
        return Ok(not_available(&action));
    }
    run_prepared(&action, prepared)
}

/// Execute one `device_capture` action.
pub fn device_capture(
    policy: &NodePolicy,
    args: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let action = require_action(args, "device_capture", CAPTURE_ACTIONS)?;
    if !device_actions_enabled() {
        return Err(ACTIONS_DISABLED.to_string());
    }
    if policy.read_only && !READ_ONLY_ACTIONS.contains(&action.as_str()) {
        return Err(read_only_error(&action));
    }

    let prepared = build_capture_command(policy, &action, args)?;
    if !crate::termux_api::is_termux_env() {
        return Ok(not_available(&action));
    }
    run_prepared(&action, prepared)
}

/// Execute one `device_messages` action.
pub fn device_messages(
    policy: &NodePolicy,
    args: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let action = require_action(args, "device_messages", MESSAGE_ACTIONS)?;
    if !device_pim_enabled() {
        return Err(PIM_DISABLED.to_string());
    }
    if policy.read_only && !READ_ONLY_ACTIONS.contains(&action.as_str()) {
        return Err(read_only_error(&action));
    }

    let prepared = build_message_command(&action, args)?;
    if !crate::termux_api::is_termux_env() {
        return Ok(not_available(&action));
    }
    run_prepared(&action, prepared)
}

// ---------------------------------------------------------------------------
// Operator switches and guards
// ---------------------------------------------------------------------------

/// `MESH_DEVICE_ACTIONS` is enabled unless it names an off value.
fn device_actions_enabled() -> bool {
    match std::env::var("MESH_DEVICE_ACTIONS") {
        Ok(value) => !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        Err(_) => true,
    }
}

/// `MESH_DEVICE_PIM` is disabled unless it names an on value.
fn device_pim_enabled() -> bool {
    match std::env::var("MESH_DEVICE_PIM") {
        Ok(value) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => false,
    }
}

fn require_action(args: &Value, tool: &str, known: &[&str]) -> Result<String, String> {
    let raw = args
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if raw.is_empty() {
        return Err(format!(
            "{tool}: action is required; use one of: {}",
            known.join(", ")
        ));
    }
    let action = raw.to_ascii_lowercase();
    if !known.contains(&action.as_str()) {
        return Err(format!(
            "{tool}: unknown action '{action}'; use one of: {}",
            known.join(", ")
        ));
    }
    Ok(action)
}

fn read_only_error(action: &str) -> String {
    format!("action '{action}' is blocked: the server is in read-only mode")
}

fn not_available(action: &str) -> Value {
    json!({
        "available": false,
        "action": action,
        "reason": "not running in Termux/Android"
    })
}

// ---------------------------------------------------------------------------
// Validation helpers
// ---------------------------------------------------------------------------

fn optional_string(args: &Value, key: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!("{key} must be a string")),
    }
}

fn required_non_empty_string(args: &Value, key: &str) -> Result<String, String> {
    let value = optional_string(args, key)?.ok_or_else(|| format!("{key} is required"))?;
    if value.trim().is_empty() {
        return Err(format!("{key} must not be empty"));
    }
    Ok(value)
}

fn optional_int(args: &Value, key: &str) -> Result<Option<i64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_i64()
            .map(Some)
            .ok_or_else(|| format!("{key} must be an integer")),
    }
}

fn required_int(args: &Value, key: &str) -> Result<i64, String> {
    optional_int(args, key)?.ok_or_else(|| format!("{key} is required and must be an integer"))
}

fn clamped_int(args: &Value, key: &str, min: i64, max: i64, default: i64) -> Result<i64, String> {
    Ok(optional_int(args, key)?.unwrap_or(default).clamp(min, max))
}

fn optional_bool(args: &Value, key: &str) -> Result<Option<bool>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(Value::String(value)) => match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Ok(Some(true)),
            "0" | "false" | "no" | "off" => Ok(Some(false)),
            _ => Err(format!("{key} must be a boolean")),
        },
        Some(Value::Number(value)) => match value.as_i64() {
            Some(0) => Ok(Some(false)),
            Some(1) => Ok(Some(true)),
            _ => Err(format!("{key} must be a boolean")),
        },
        Some(_) => Err(format!("{key} must be a boolean")),
    }
}

/// Optional `timeout_sec`, clamped to 1..=120 and converted to milliseconds.
fn command_timeout(args: &Value, default_ms: u64) -> Result<u64, String> {
    match optional_int(args, "timeout_sec")? {
        Some(seconds) => Ok((seconds.clamp(1, 120) as u64) * 1000),
        None => Ok(default_ms),
    }
}

/// Resolve a caller path against the workspace and reject unusable input.
///
/// A leading `-` is refused so a path can never be read as a `termux-*`
/// command-line option, including after leading whitespace.
fn resolved_path(policy: &NodePolicy, raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("path must not be empty".to_string());
    }
    if trimmed.starts_with('-') {
        return Err("path must not start with '-'".to_string());
    }
    if raw.contains('\0') {
        return Err("path must not contain NUL".to_string());
    }
    let target = policy.resolve_path_checked(raw)?;
    if target.to_string_lossy().starts_with('-') {
        return Err("path must not start with '-'".to_string());
    }
    Ok(target)
}

/// Canonicalize the deepest existing ancestor of `path` and re-append the
/// missing tail. Resolving the existing prefix is what makes symlinked parents
/// visible to the containment check, while the tail keeps targets that do not
/// exist yet (for example a capture not written yet) usable.
fn canonicalize_existing_ancestor(path: &Path) -> PathBuf {
    let normalized = crate::policy::normalize_lexically(path);
    if let Ok(canonical) = normalized.canonicalize() {
        return canonical;
    }

    let mut ancestor = normalized.clone();
    let mut missing: Vec<OsString> = Vec::new();
    while let Some(name) = ancestor.file_name() {
        missing.push(name.to_os_string());
        let Some(parent) = ancestor.parent() else {
            break;
        };
        if parent.as_os_str().is_empty() {
            break;
        }
        ancestor = parent.to_path_buf();
        if let Ok(canonical) = ancestor.canonicalize() {
            let mut resolved = canonical;
            for part in missing.iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
    }

    normalized
}

/// Roots a `share` / `open` / `media_player play` path may come from: the
/// workspace, every configured write root, and the app-owned capture directory.
fn contained_roots(policy: &NodePolicy) -> Vec<PathBuf> {
    let mut roots = Vec::with_capacity(policy.write_roots.len() + 2);
    roots.push(canonicalize_existing_ancestor(&policy.workspace));
    for root in &policy.write_roots {
        let resolved = if root.is_absolute() {
            root.clone()
        } else {
            policy.workspace.join(root)
        };
        roots.push(canonicalize_existing_ancestor(&resolved));
    }
    roots.push(canonicalize_existing_ancestor(
        &std::env::temp_dir().join(CAPTURE_DIR_NAME),
    ));
    roots
}

/// Reject a path that canonicalizes outside every allowed root. This catches
/// both `..` traversal and symlinks that point out of the workspace.
fn ensure_contained(policy: &NodePolicy, target: &Path) -> Result<(), String> {
    let candidate = canonicalize_existing_ancestor(target);
    if contained_roots(policy)
        .iter()
        .any(|root| path_contains(root, &candidate))
    {
        Ok(())
    } else {
        Err(format!(
            "path is outside allowed roots (workspace, write roots, capture directory): {}",
            target.display()
        ))
    }
}

/// Resolve a `share` / `open` / `media_player play` target and enforce the
/// allowed-root containment rule.
fn required_contained_path(policy: &NodePolicy, args: &Value) -> Result<PathBuf, String> {
    let raw = required_non_empty_string(args, "path")?;
    let target = resolved_path(policy, &raw)?;
    ensure_contained(policy, &target)?;
    Ok(target)
}

#[cfg(windows)]
fn path_contains(root: &Path, candidate: &Path) -> bool {
    let root: Vec<String> = root.components().map(windows_component_key).collect();
    let candidate: Vec<String> = candidate.components().map(windows_component_key).collect();
    candidate.len() >= root.len() && candidate[..root.len()] == root[..]
}

#[cfg(not(windows))]
fn path_contains(root: &Path, candidate: &Path) -> bool {
    candidate == root || candidate.starts_with(root)
}

/// Key used for component-wise Windows path containment.
///
/// Canonicalization returns `\\?\` verbatim paths while configured roots often
/// do not, and Windows filesystems are case-insensitive. Dropping the verbatim
/// prefix and lowercasing every component makes both sides comparable while
/// still keeping `C:\foo` distinct from `C:\foobar`.
#[cfg(windows)]
fn windows_component_key(component: std::path::Component<'_>) -> String {
    match component {
        std::path::Component::Prefix(prefix) => {
            let raw = prefix.as_os_str().to_string_lossy();
            let normalized = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
                format!(r"\\{rest}")
            } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
                rest.to_string()
            } else {
                raw.into_owned()
            };
            normalized.to_lowercase()
        }
        std::path::Component::RootDir => "\\".to_string(),
        std::path::Component::CurDir => ".".to_string(),
        std::path::Component::ParentDir => "..".to_string(),
        std::path::Component::Normal(part) => part.to_string_lossy().to_lowercase(),
    }
}

/// Resolve a capture destination and enforce the policy write guards.
fn capture_path(
    policy: &NodePolicy,
    args: &Value,
    kind: &str,
    extension: &str,
) -> Result<PathBuf, String> {
    match optional_string(args, "path")? {
        Some(raw) => {
            let target = resolved_path(policy, &raw)?;
            policy.check_write(&target, Some(&raw))?;
            Ok(target)
        }
        None => {
            let target = default_capture_path(kind, extension);
            policy.check_sandbox_path(&target)?;
            Ok(target)
        }
    }
}

fn default_capture_path(kind: &str, extension: &str) -> PathBuf {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let sequence = CAPTURE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(CAPTURE_DIR_NAME).join(format!(
        "{kind}-{timestamp}-{}-{sequence}.{extension}",
        std::process::id()
    ))
}

fn path_arg(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// A URL must be absolute HTTP(S), non-empty and free of whitespace/control
/// characters. It is never normalized: the exact caller value is passed on.
fn validate_url(raw: &str) -> Result<String, String> {
    if raw.trim().is_empty() {
        return Err("url must not be empty".to_string());
    }
    if raw.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
        return Err("url must not contain whitespace or control characters".to_string());
    }
    let lower = raw.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err("url must start with http:// or https://".to_string());
    }
    Ok(raw.to_string())
}

/// Accept the characters a phone number may reasonably contain, require at
/// least one digit, and refuse a leading `-` so the value can never be read as
/// a command-line option.
fn validate_phone(raw: &str) -> Result<String, String> {
    let number = raw.trim();
    if number.is_empty() {
        return Err("number must not be empty".to_string());
    }
    if number.starts_with('-') {
        return Err("number must not start with '-'".to_string());
    }
    let mut digits = 0usize;
    for ch in number.chars() {
        if ch.is_ascii_digit() {
            digits += 1;
        } else if !matches!(ch, '+' | '-' | '*' | '#' | ' ' | '(' | ')') {
            return Err(format!("number contains an unsupported character: {ch:?}"));
        }
    }
    if digits == 0 {
        return Err("number must contain at least one digit".to_string());
    }
    Ok(number.to_string())
}

/// Characters that would turn a sensor name into more than one argv token or
/// make it usable as a path/shell fragment.
const SENSOR_METACHARS: &[char] = &[
    '/', '\\', ';', '&', '|', '$', '`', '"', '\'', '<', '>', '(', ')', '*', '?', '!', '#', '~',
    '{', '}', '[', ']',
];

/// Validate and trim a `termux-sensor` name.
///
/// Sensor names are passed as one argv element, so shell quoting is not the
/// risk; the risk is a value interpreted as an option or as a path by the
/// Termux:API app. Only plain names are accepted.
pub(crate) fn validate_sensor_name(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("sensor must not be empty".to_string());
    }
    if name.starts_with('-') {
        return Err("sensor must not start with '-'".to_string());
    }
    for ch in name.chars() {
        if ch.is_control() || ch.is_whitespace() {
            return Err("sensor must not contain whitespace or control characters".to_string());
        }
        if SENSOR_METACHARS.contains(&ch) {
            return Err(format!("sensor contains an unsupported character: {ch:?}"));
        }
    }
    Ok(name.to_string())
}

/// Validate one infrared pulse pattern: comma-separated non-negative integers,
/// with whitespace allowed only around the separators.
fn validate_ir_pattern(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("pattern must not be empty".to_string());
    }
    let mut parts = Vec::new();
    for part in trimmed.split(',') {
        let part = part.trim();
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err("pattern must be comma-separated integers, e.g. 1000,2000".to_string());
        }
        parts.push(part);
    }
    Ok(parts.join(","))
}

fn validated_choice(
    args: &Value,
    key: &str,
    allowed: &[&str],
    default: &str,
) -> Result<String, String> {
    let value = match optional_string(args, key)? {
        Some(value) => value.trim().to_ascii_lowercase(),
        None => default.to_string(),
    };
    if !allowed.contains(&value.as_str()) {
        return Err(format!("{key} must be one of: {}", allowed.join(", ")));
    }
    Ok(value)
}

// ---------------------------------------------------------------------------
// Command planning
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum OutputMode {
    Json,
    Text,
}

#[derive(Debug)]
enum PostProcess {
    None,
    CaptureFile(PathBuf),
    Contacts { query: String, limit: usize },
}

#[derive(Debug)]
struct PreparedCommand {
    command: &'static str,
    argv: Vec<String>,
    /// Payload written to the child's stdin. Text actions use this instead of a
    /// positional argument so a leading `-` can never become an option.
    stdin: Option<String>,
    timeout_ms: u64,
    output: OutputMode,
    post: PostProcess,
}

impl PreparedCommand {
    fn json(command: &'static str, argv: Vec<String>, timeout_ms: u64) -> Self {
        Self {
            command,
            argv,
            stdin: None,
            timeout_ms,
            output: OutputMode::Json,
            post: PostProcess::None,
        }
    }

    fn text(command: &'static str, argv: Vec<String>, timeout_ms: u64) -> Self {
        Self {
            command,
            argv,
            stdin: None,
            timeout_ms,
            output: OutputMode::Text,
            post: PostProcess::None,
        }
    }

    fn with_stdin(mut self, stdin: String) -> Self {
        self.stdin = Some(stdin);
        self
    }

    fn with_post(mut self, post: PostProcess) -> Self {
        self.post = post;
        self
    }
}

fn build_control_command(
    policy: &NodePolicy,
    action: &str,
    args: &Value,
) -> Result<PreparedCommand, String> {
    match action {
        "volume_get" => Ok(PreparedCommand::json(
            "termux-volume",
            Vec::new(),
            command_timeout(args, 8_000)?,
        )),
        "volume_set" => {
            let stream = validated_choice(args, "stream", DEVICE_STREAMS, "music")?;
            let level = required_int(args, "level")?.clamp(0, 15);
            Ok(PreparedCommand::json(
                "termux-volume",
                vec!["-s".to_string(), stream, level.to_string()],
                command_timeout(args, 8_000)?,
            ))
        }
        "torch" => {
            let state = if optional_bool(args, "on")?.unwrap_or(false) {
                "on"
            } else {
                "off"
            };
            Ok(PreparedCommand::json(
                "termux-torch",
                vec![state.to_string()],
                command_timeout(args, 8_000)?,
            ))
        }
        "brightness" => {
            let level = required_int(args, "level")?.clamp(0, 255);
            Ok(PreparedCommand::json(
                "termux-brightness",
                vec![level.to_string()],
                command_timeout(args, 8_000)?,
            ))
        }
        "vibrate" => {
            let duration = clamped_int(args, "duration_ms", 1, 60_000, 500)?;
            Ok(PreparedCommand::json(
                "termux-vibrate",
                vec!["-d".to_string(), duration.to_string()],
                command_timeout(args, 8_000)?,
            ))
        }
        "toast" => {
            let text = required_non_empty_string(args, "text")?;
            Ok(
                PreparedCommand::json("termux-toast", Vec::new(), command_timeout(args, 15_000)?)
                    .with_stdin(text),
            )
        }
        "notify" => {
            let content = match optional_string(args, "content")? {
                Some(content) if !content.trim().is_empty() => content,
                _ => required_non_empty_string(args, "text")?,
            };
            let title = optional_string(args, "title")?
                .filter(|title| !title.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_NOTIFICATION_TITLE.to_string());
            let mut argv = vec![
                "--title".to_string(),
                title,
                "--content".to_string(),
                content,
            ];
            if let Some(id) = optional_string(args, "id")?.filter(|id| !id.trim().is_empty()) {
                argv.push("--id".to_string());
                argv.push(id);
            }
            Ok(PreparedCommand::json(
                "termux-notification",
                argv,
                command_timeout(args, 10_000)?,
            ))
        }
        "notify_list" => Ok(PreparedCommand::json(
            "termux-notification-list",
            Vec::new(),
            command_timeout(args, 10_000)?,
        )),
        "notify_remove" => {
            let id = required_non_empty_string(args, "id")?;
            if id.trim_start().starts_with('-') {
                return Err("id must not start with '-'".to_string());
            }
            Ok(PreparedCommand::json(
                "termux-notification-remove",
                vec![id],
                command_timeout(args, 8_000)?,
            ))
        }
        "tts" => {
            let text = required_non_empty_string(args, "text")?;
            Ok(PreparedCommand::json(
                "termux-tts-speak",
                Vec::new(),
                command_timeout(args, 15_000)?,
            )
            .with_stdin(text))
        }
        "clipboard_get" => Ok(PreparedCommand::text(
            "termux-clipboard-get",
            Vec::new(),
            command_timeout(args, 8_000)?,
        )),
        "clipboard_set" => {
            let text = required_non_empty_string(args, "text")?;
            Ok(PreparedCommand::text(
                "termux-clipboard-set",
                Vec::new(),
                command_timeout(args, 8_000)?,
            )
            .with_stdin(text))
        }
        "open_url" => {
            let url = required_non_empty_string(args, "url")?;
            let url = validate_url(&url)?;
            Ok(PreparedCommand::json(
                "termux-open-url",
                vec![url],
                command_timeout(args, 10_000)?,
            ))
        }
        "open" => {
            let target = required_contained_path(policy, args)?;
            Ok(PreparedCommand::json(
                "termux-open",
                vec![path_arg(&target)],
                command_timeout(args, 10_000)?,
            ))
        }
        "share" => {
            let target = required_contained_path(policy, args)?;
            Ok(PreparedCommand::json(
                "termux-share",
                vec![path_arg(&target)],
                command_timeout(args, 20_000)?,
            ))
        }
        "media_player" => {
            let command = validated_choice(args, "command", MEDIA_COMMANDS, "info")?;
            let mut argv = vec![command.clone()];
            if command == "play" {
                let target = required_contained_path(policy, args)?;
                argv.push(path_arg(&target));
            }
            Ok(PreparedCommand::json(
                "termux-media-player",
                argv,
                command_timeout(args, 10_000)?,
            ))
        }
        "wifi_enable" => {
            let state = if optional_bool(args, "on")?.unwrap_or(false) {
                "true"
            } else {
                "false"
            };
            Ok(PreparedCommand::json(
                "termux-wifi-enable",
                vec![state.to_string()],
                command_timeout(args, 8_000)?,
            ))
        }
        "download" => {
            let url = required_non_empty_string(args, "url")?;
            let url = validate_url(&url)?;
            Ok(PreparedCommand::json(
                "termux-download",
                vec![url],
                command_timeout(args, 15_000)?,
            ))
        }
        "infrared_frequencies" => Ok(PreparedCommand::json(
            "termux-infrared-frequencies",
            Vec::new(),
            command_timeout(args, 8_000)?,
        )),
        "infrared_transmit" => {
            let frequency = required_int(args, "frequency")?.clamp(1, 1_000_000);
            let pattern = required_non_empty_string(args, "pattern")?;
            let pattern = validate_ir_pattern(&pattern)?;
            Ok(PreparedCommand::json(
                "termux-infrared-transmit",
                vec!["-f".to_string(), frequency.to_string(), pattern],
                command_timeout(args, 10_000)?,
            ))
        }
        "wake_lock" => Ok(PreparedCommand::json(
            "termux-wake-lock",
            Vec::new(),
            command_timeout(args, 8_000)?,
        )),
        "wake_unlock" => Ok(PreparedCommand::json(
            "termux-wake-unlock",
            Vec::new(),
            command_timeout(args, 8_000)?,
        )),
        "fingerprint" => Ok(PreparedCommand::json(
            "termux-fingerprint",
            Vec::new(),
            command_timeout(args, 60_000)?,
        )),
        "dialog" => {
            let seconds = optional_int(args, "timeout_sec")?
                .unwrap_or(30)
                .clamp(5, 120);
            let title = optional_string(args, "title")?
                .filter(|title| !title.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_NOTIFICATION_TITLE.to_string());
            let text = optional_string(args, "text")?.unwrap_or_default();
            let argv = vec![
                "text".to_string(),
                "-t".to_string(),
                title,
                "-i".to_string(),
                text,
            ];
            Ok(PreparedCommand::json(
                "termux-dialog",
                argv,
                ((seconds + 5) as u64) * 1000,
            ))
        }
        "usb_list" => Ok(PreparedCommand::json(
            "termux-usb",
            vec!["-l".to_string()],
            command_timeout(args, 10_000)?,
        )),
        "call" => {
            let raw = required_non_empty_string(args, "number")?;
            let number = validate_phone(&raw)?;
            Ok(PreparedCommand::json(
                "termux-telephony-call",
                vec![number],
                command_timeout(args, 15_000)?,
            ))
        }
        _ => Err(format!("unknown device_control action: {action}")),
    }
}

fn build_capture_command(
    policy: &NodePolicy,
    action: &str,
    args: &Value,
) -> Result<PreparedCommand, String> {
    match action {
        "photo" => {
            let camera_id = clamped_int(args, "camera_id", 0, 9, 0)?;
            let target = capture_path(policy, args, "photo", "jpg")?;
            let argv = vec!["-c".to_string(), camera_id.to_string(), path_arg(&target)];
            Ok(
                PreparedCommand::json("termux-camera-photo", argv, command_timeout(args, 30_000)?)
                    .with_post(PostProcess::CaptureFile(target)),
            )
        }
        "camera_list" => Ok(PreparedCommand::json(
            "termux-camera-info",
            Vec::new(),
            command_timeout(args, 8_000)?,
        )),
        "location" => {
            let provider = validated_choice(args, "provider", LOCATION_PROVIDERS, "gps")?;
            let request = validated_choice(args, "request", LOCATION_REQUESTS, "once")?;
            Ok(PreparedCommand::json(
                "termux-location",
                vec!["-p".to_string(), provider, "-r".to_string(), request],
                command_timeout(args, 25_000)?,
            ))
        }
        "mic_record" => {
            let target = capture_path(policy, args, "recording", "m4a")?;
            let duration = clamped_int(args, "duration_sec", 1, 3600, 60)?;
            let argv = vec![
                "-f".to_string(),
                path_arg(&target),
                "-l".to_string(),
                duration.to_string(),
            ];
            Ok(PreparedCommand::json(
                "termux-microphone-record",
                argv,
                command_timeout(args, 15_000)?,
            )
            .with_post(PostProcess::CaptureFile(target)))
        }
        "mic_record_status" => Ok(PreparedCommand::json(
            "termux-microphone-record",
            vec!["-i".to_string()],
            command_timeout(args, 8_000)?,
        )),
        "mic_record_stop" => Ok(PreparedCommand::text(
            "termux-microphone-record",
            vec!["-q".to_string()],
            command_timeout(args, 8_000)?,
        )),
        "sensor" => {
            let limit = clamped_int(args, "limit", 1, 100, 1)?;
            let sensor = optional_string(args, "sensor")?
                .map(|sensor| validate_sensor_name(&sensor))
                .transpose()?;
            let argv = match sensor {
                Some(sensor) => vec![
                    "-s".to_string(),
                    sensor,
                    "-n".to_string(),
                    limit.to_string(),
                ],
                None => vec!["-l".to_string()],
            };
            Ok(PreparedCommand::json(
                "termux-sensor",
                argv,
                command_timeout(args, 15_000)?,
            ))
        }
        _ => Err(format!("unknown device_capture action: {action}")),
    }
}

fn build_message_command(action: &str, args: &Value) -> Result<PreparedCommand, String> {
    match action {
        "sms_list" => {
            let limit = clamped_int(args, "limit", 1, 50, 10)?;
            let mut argv = vec!["-l".to_string(), limit.to_string()];
            if optional_int(args, "offset")?.is_some() {
                let offset = clamped_int(args, "offset", 0, 10_000, 0)?;
                argv.push("-o".to_string());
                argv.push(offset.to_string());
            }
            if let Some(sms_type) = optional_string(args, "type")?
                .map(|sms_type| sms_type.trim().to_ascii_lowercase())
                .filter(|sms_type| !sms_type.is_empty())
            {
                if !SMS_TYPES.contains(&sms_type.as_str()) {
                    return Err(format!("type must be one of: {}", SMS_TYPES.join(", ")));
                }
                argv.push("-t".to_string());
                argv.push(sms_type);
            }
            Ok(PreparedCommand::json(
                "termux-sms-list",
                argv,
                command_timeout(args, 15_000)?,
            ))
        }
        "sms_send" => {
            let raw = required_non_empty_string(args, "number")?;
            let number = validate_phone(&raw)?;
            let text = required_non_empty_string(args, "text")?;
            Ok(PreparedCommand::json(
                "termux-sms-send",
                vec!["-n".to_string(), number],
                command_timeout(args, 20_000)?,
            )
            .with_stdin(text))
        }
        "call_log" => {
            let limit = clamped_int(args, "limit", 1, 50, 10)?;
            let mut argv = vec!["-l".to_string(), limit.to_string()];
            if optional_int(args, "offset")?.is_some() {
                let offset = clamped_int(args, "offset", 0, 10_000, 0)?;
                argv.push("-o".to_string());
                argv.push(offset.to_string());
            }
            Ok(PreparedCommand::json(
                "termux-call-log",
                argv,
                command_timeout(args, 15_000)?,
            ))
        }
        "contacts" => {
            let limit = clamped_int(args, "limit", 1, 50, 10)?;
            let query = optional_string(args, "query")?
                .map(|query| query.trim().to_lowercase())
                .unwrap_or_default();
            Ok(PreparedCommand::json(
                "termux-contact-list",
                Vec::new(),
                command_timeout(args, 20_000)?,
            )
            .with_post(PostProcess::Contacts {
                query,
                limit: limit as usize,
            }))
        }
        _ => Err(format!("unknown device_messages action: {action}")),
    }
}

// ---------------------------------------------------------------------------
// Execution and result shaping
// ---------------------------------------------------------------------------

fn run_prepared(action: &str, prepared: PreparedCommand) -> Result<Value, String> {
    let PreparedCommand {
        command,
        argv,
        stdin,
        timeout_ms,
        output,
        post,
    } = prepared;

    if let PostProcess::CaptureFile(path) = &post {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
    }

    let argv_refs: Vec<&str> = argv.iter().map(String::as_str).collect();
    let stdin_bytes = stdin.as_deref().map(str::as_bytes);
    let raw = match output {
        OutputMode::Json => crate::termux_api::run_termux_json_with_stdin(
            command,
            &argv_refs,
            stdin_bytes,
            timeout_ms,
        ),
        OutputMode::Text => crate::termux_api::run_termux_text_with_stdin(
            command,
            &argv_refs,
            stdin_bytes,
            timeout_ms,
        ),
    };

    let mut value = shape_result(action, command, &argv, raw);
    apply_post_process(&mut value, post);
    Ok(value)
}

/// Preserve the adapter's failure shape, but add the action metadata and turn a
/// successful payload into `result` (the shape the Python tools return).
///
/// `run_termux_*_with_stdin` wraps parsed JSON in `{ok, data, parsed}`. Passing
/// that envelope through would hide the payload from post-processing (contacts
/// filtering in particular), so a parsed answer unwraps to `data`; text answers
/// expose `raw`/`value`/`result` and only fall back to the envelope itself.
fn shape_result(action: &str, command: &str, argv: &[String], raw: Value) -> Value {
    match raw.get("ok").and_then(Value::as_bool) {
        Some(true) => {
            let value = if raw.get("parsed").and_then(Value::as_bool) == Some(true) {
                raw.get("data").cloned().unwrap_or(Value::Null)
            } else {
                raw.get("raw")
                    .or_else(|| raw.get("value"))
                    .or_else(|| raw.get("result"))
                    .cloned()
                    .unwrap_or_else(|| raw.clone())
            };
            json!({
                "ok": true,
                "action": action,
                "command": command,
                "argv": argv,
                "result": value
            })
        }
        Some(false) => {
            let mut object = raw.as_object().cloned().unwrap_or_default();
            object.insert("action".to_string(), Value::String(action.to_string()));
            object.insert("command".to_string(), Value::String(command.to_string()));
            object.insert("argv".to_string(), json!(argv));
            Value::Object(object)
        }
        None => json!({
            "ok": true,
            "action": action,
            "command": command,
            "argv": argv,
            "result": raw
        }),
    }
}

fn apply_post_process(value: &mut Value, post: PostProcess) {
    match post {
        PostProcess::None => {}
        PostProcess::CaptureFile(path) => {
            let display = path_arg(&path);
            if let Some(object) = value.as_object_mut() {
                object.insert("path".to_string(), Value::String(display));
                if object.get("ok").and_then(Value::as_bool) == Some(true) {
                    if let Ok(metadata) = std::fs::metadata(&path) {
                        object.insert("bytes".to_string(), json!(metadata.len()));
                    }
                }
            }
        }
        PostProcess::Contacts { query, limit } => filter_contacts(value, &query, limit),
    }
}

/// `termux-contact-list` has no filter of its own, so apply the optional query
/// here and only return the requested page.
fn filter_contacts(value: &mut Value, query: &str, limit: usize) {
    let total = if let Some(Value::Array(contacts)) = value.get_mut("result") {
        let filtered: Vec<Value> = contacts
            .iter()
            .filter(|contact| {
                query.is_empty()
                    || serde_json::to_string(contact)
                        .map(|text| text.to_lowercase().contains(query))
                        .unwrap_or(false)
            })
            .cloned()
            .collect();
        let total = filtered.len();
        *contacts = filtered.into_iter().take(limit).collect();
        Some(total)
    } else {
        None
    };

    if let Some(total) = total {
        if let Some(object) = value.as_object_mut() {
            object.insert("total_matches".to_string(), json!(total));
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, MutexGuard};
    use std::time::{SystemTime, UNIX_EPOCH};

    use serde_json::{json, Value};

    use crate::policy::NodePolicy;
    use crate::protocol::ToolDefinition;

    use super::*;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Serializes every test that touches process-wide environment variables and
    /// restores the previous values no matter how the test ends.
    struct EnvGuard {
        _lock: MutexGuard<'static, ()>,
        actions: Option<OsString>,
        pim: Option<OsString>,
    }

    impl EnvGuard {
        fn new() -> Self {
            let lock = ENV_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            Self {
                _lock: lock,
                actions: std::env::var_os("MESH_DEVICE_ACTIONS"),
                pim: std::env::var_os("MESH_DEVICE_PIM"),
            }
        }

        fn set_actions(&self, value: Option<&str>) {
            set_env("MESH_DEVICE_ACTIONS", value);
        }

        fn set_pim(&self, value: Option<&str>) {
            set_env("MESH_DEVICE_PIM", value);
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            restore_env("MESH_DEVICE_ACTIONS", &self.actions);
            restore_env("MESH_DEVICE_PIM", &self.pim);
        }
    }

    fn set_env(key: &str, value: Option<&str>) {
        match value {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
    }

    fn restore_env(key: &str, previous: &Option<OsString>) {
        match previous {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
    }

    fn policy() -> NodePolicy {
        NodePolicy {
            workspace: std::env::temp_dir().join("rhm-device-actions-tests"),
            ..NodePolicy::default()
        }
    }

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        std::env::temp_dir().join(format!(
            "rhm-device-actions-{tag}-{}-{stamp}",
            std::process::id()
        ))
    }

    #[cfg(any(unix, windows))]
    fn create_file_symlink(src: &Path, dst: &Path) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(src, dst)
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_file(src, dst)
        }
    }

    fn enum_values(definition: &ToolDefinition) -> Vec<String> {
        definition.input_schema["properties"]["action"]["enum"]
            .as_array()
            .expect("action enum")
            .iter()
            .map(|value| value.as_str().expect("string enum value").to_string())
            .collect()
    }

    fn assert_action_set(actual: &[String], expected: &[&str]) {
        for action in expected {
            assert!(
                actual.iter().any(|value| value == action),
                "missing action {action}"
            );
        }
        assert_eq!(actual.len(), expected.len());
    }

    fn control(action: &str, args: Value) -> PreparedCommand {
        build_control_command(&policy(), action, &args).expect("control command")
    }

    fn capture(action: &str, args: Value) -> PreparedCommand {
        build_capture_command(&policy(), action, &args).expect("capture command")
    }

    fn message(action: &str, args: Value) -> PreparedCommand {
        build_message_command(action, &args).expect("message command")
    }

    // -- tool definitions ---------------------------------------------------

    #[test]
    fn definitions_expose_all_three_tools_and_actions() {
        let definitions = device_action_tool_definitions();
        let names: Vec<&str> = definitions
            .iter()
            .map(|definition| definition.name)
            .collect();
        assert_eq!(
            names,
            vec!["device_control", "device_capture", "device_messages"]
        );

        for definition in &definitions {
            let required = definition.input_schema["required"]
                .as_array()
                .expect("required array");
            assert_eq!(required.len(), 1, "{} required", definition.name);
            assert_eq!(required[0], json!("action"));
            assert_eq!(
                definition.input_schema["properties"]["action"]["type"],
                json!("string")
            );
        }

        assert_action_set(&enum_values(&definitions[0]), CONTROL_ACTIONS);
        assert_action_set(&enum_values(&definitions[1]), CAPTURE_ACTIONS);
        assert_action_set(&enum_values(&definitions[2]), MESSAGE_ACTIONS);

        let control_properties = &definitions[0].input_schema["properties"];
        for property in [
            "stream",
            "level",
            "on",
            "duration_ms",
            "text",
            "title",
            "content",
            "id",
            "url",
            "path",
            "command",
            "frequency",
            "pattern",
            "number",
            "timeout_sec",
        ] {
            assert!(
                control_properties.get(property).is_some(),
                "missing control property {property}"
            );
        }

        let capture_properties = &definitions[1].input_schema["properties"];
        for property in [
            "camera_id",
            "path",
            "provider",
            "request",
            "duration_sec",
            "limit",
            "sensor",
            "timeout_sec",
        ] {
            assert!(
                capture_properties.get(property).is_some(),
                "missing capture property {property}"
            );
        }

        let message_properties = &definitions[2].input_schema["properties"];
        for property in [
            "limit",
            "offset",
            "type",
            "number",
            "text",
            "timeout_sec",
            "query",
        ] {
            assert!(
                message_properties.get(property).is_some(),
                "missing message property {property}"
            );
        }
    }

    // -- action / environment guards ---------------------------------------

    #[test]
    fn missing_or_unknown_actions_are_errors() {
        let target = policy();
        for (tool, call) in [
            (
                "device_control",
                device_control as fn(&NodePolicy, &Value) -> Result<Value, String>,
            ),
            (
                "device_capture",
                device_capture as fn(&NodePolicy, &Value) -> Result<Value, String>,
            ),
            (
                "device_messages",
                device_messages as fn(&NodePolicy, &Value) -> Result<Value, String>,
            ),
        ] {
            assert!(call(&target, &json!({})).is_err(), "{tool} missing");
            assert!(
                call(&target, &json!({"action": "does_not_exist"})).is_err(),
                "{tool} unknown"
            );
        }
    }

    #[test]
    fn actions_env_is_enabled_by_default_and_understood() {
        let guard = EnvGuard::new();
        let target = policy();
        let args = json!({"action": "volume_set"});

        guard.set_actions(None);
        let error = device_control(&target, &args).unwrap_err();
        assert!(!error.contains("MESH_DEVICE_ACTIONS"), "{error}");

        for off in ["0", "false", "no", "off", " OFF ", "False"] {
            guard.set_actions(Some(off));
            let error = device_control(&target, &args).unwrap_err();
            assert_eq!(error, ACTIONS_DISABLED, "off value {off:?}");
            let error = device_capture(&target, &json!({"action": "camera_list"})).unwrap_err();
            assert_eq!(error, ACTIONS_DISABLED, "capture off value {off:?}");
        }

        guard.set_actions(Some("1"));
        let error = device_control(&target, &args).unwrap_err();
        assert!(!error.contains("MESH_DEVICE_ACTIONS"), "{error}");
    }

    #[test]
    fn pim_env_is_disabled_by_default_and_opt_in() {
        let guard = EnvGuard::new();
        let target = policy();
        let args = json!({"action": "sms_send"});

        guard.set_pim(None);
        let error = device_messages(&target, &args).unwrap_err();
        assert!(error.contains("MESH_DEVICE_PIM=1"), "{error}");

        for off in ["0", "false", "no", "off", "", "maybe"] {
            guard.set_pim(Some(off));
            let error = device_messages(&target, &args).unwrap_err();
            assert!(error.contains("MESH_DEVICE_PIM=1"), "off value {off:?}");
        }

        for on in ["1", "true", "yes", "on", " TRUE "] {
            guard.set_pim(Some(on));
            let error = device_messages(&target, &args).unwrap_err();
            assert!(
                !error.contains("MESH_DEVICE_PIM"),
                "on value {on:?} was still blocked: {error}"
            );
        }
    }

    #[test]
    fn read_only_allows_observation_and_blocks_mutation() {
        if crate::termux_api::is_termux_env() {
            return;
        }

        let guard = EnvGuard::new();
        guard.set_actions(Some("1"));
        guard.set_pim(Some("1"));
        let target = NodePolicy {
            read_only: true,
            ..policy()
        };

        for action in [
            "volume_get",
            "notify_list",
            "clipboard_get",
            "usb_list",
            "infrared_frequencies",
        ] {
            let result = device_control(&target, &json!({"action": action}))
                .unwrap_or_else(|error| panic!("{action}: {error}"));
            assert_eq!(result["available"], json!(false), "{action}");
            assert_eq!(result["action"], json!(action), "{action}");
        }

        for action in ["camera_list", "mic_record_status"] {
            let result = device_capture(&target, &json!({"action": action}))
                .unwrap_or_else(|error| panic!("{action}: {error}"));
            assert_eq!(result["available"], json!(false), "{action}");
        }

        for action in ["sms_list", "call_log", "contacts"] {
            let result = device_messages(&target, &json!({"action": action}))
                .unwrap_or_else(|error| panic!("{action}: {error}"));
            assert_eq!(result["available"], json!(false), "{action}");
        }

        for action in [
            "volume_set",
            "torch",
            "brightness",
            "vibrate",
            "toast",
            "notify",
            "notify_remove",
            "tts",
            "clipboard_set",
            "open_url",
            "open",
            "share",
            "media_player",
            "wifi_enable",
            "download",
            "infrared_transmit",
            "wake_lock",
            "wake_unlock",
            "fingerprint",
            "dialog",
            "call",
        ] {
            let error = device_control(&target, &json!({"action": action}))
                .expect_err(&format!("{action} must be blocked"));
            assert!(error.contains("read-only"), "{action}: {error}");
        }

        for action in [
            "photo",
            "location",
            "mic_record",
            "mic_record_stop",
            "sensor",
        ] {
            let error = device_capture(&target, &json!({"action": action}))
                .expect_err(&format!("{action} must be blocked"));
            assert!(error.contains("read-only"), "{action}: {error}");
        }

        let error = device_messages(&target, &json!({"action": "sms_send"}))
            .expect_err("sms_send must be blocked");
        assert!(error.contains("read-only"));
    }

    // -- URL validation -----------------------------------------------------

    #[test]
    fn urls_must_be_http_or_https() {
        for url in [
            "http://example.com/a",
            "https://example.com/b?q=1",
            "HTTPS://Example.COM/Path",
        ] {
            assert!(validate_url(url).is_ok(), "{url} should be accepted");
        }

        for url in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "intent://example",
            "",
            "   ",
            "http://exa mple.com",
            "http://example.com\n",
            "\thttps://example.com",
            "ftp://example.com",
        ] {
            assert!(validate_url(url).is_err(), "{url:?} should be rejected");
        }
    }

    #[test]
    fn open_url_and_download_validate_schemes_before_running() {
        let target = policy();
        for action in ["open_url", "download"] {
            for url in ["file:///tmp/x", "javascript:alert(1)", "intent://x"] {
                let error = build_control_command(&target, action, &json!({"url": url}))
                    .expect_err("bad scheme");
                assert!(error.contains("http://"), "{action}: {error}");
            }
            assert!(build_control_command(
                &target,
                action,
                &json!({"url": "https://example.com/file"})
            )
            .is_ok());
        }
    }

    // -- argument validation and argv --------------------------------------

    #[test]
    fn volume_set_validates_stream_and_clamps_level() {
        assert_eq!(
            control("volume_set", json!({"level": 7})).argv,
            vec!["-s", "music", "7"]
        );
        assert_eq!(
            control("volume_set", json!({"stream": " Alarm ", "level": 99})).argv,
            vec!["-s", "alarm", "15"]
        );
        assert_eq!(
            control("volume_set", json!({"level": -4})).argv,
            vec!["-s", "music", "0"]
        );
        assert!(build_control_command(&policy(), "volume_set", &json!({"level": 1})).is_ok());
        assert!(build_control_command(
            &policy(),
            "volume_set",
            &json!({"stream": "speaker", "level": 1})
        )
        .is_err());
        assert!(build_control_command(&policy(), "volume_set", &json!({})).is_err());
    }

    #[test]
    fn simple_control_argv_is_clamped() {
        assert_eq!(control("torch", json!({})).argv, vec!["off"]);
        assert_eq!(control("torch", json!({"on": true})).argv, vec!["on"]);
        assert_eq!(control("vibrate", json!({})).argv, vec!["-d", "500"]);
        assert_eq!(
            control("vibrate", json!({"duration_ms": 0})).argv,
            vec!["-d", "1"]
        );
        assert_eq!(
            control("vibrate", json!({"duration_ms": 999_999})).argv,
            vec!["-d", "60000"]
        );
        assert_eq!(
            control("brightness", json!({"level": 300})).argv,
            vec!["255"]
        );
        assert_eq!(control("brightness", json!({"level": -8})).argv, vec!["0"]);
        assert!(build_control_command(&policy(), "brightness", &json!({})).is_err());
        assert_eq!(
            control("wifi_enable", json!({"on": true})).argv,
            vec!["true"]
        );
        assert_eq!(
            control("wifi_enable", json!({"on": false})).argv,
            vec!["false"]
        );
    }

    #[test]
    fn notification_and_dialog_arguments_are_built() {
        assert_eq!(
            control("notify_list", json!({})).command,
            "termux-notification-list"
        );
        assert_eq!(
            control(
                "notify",
                json!({"content": "body", "title": "T", "id": "7"})
            )
            .argv,
            vec!["--title", "T", "--content", "body", "--id", "7"]
        );
        assert_eq!(
            control("notify", json!({"text": "fallback"})).argv,
            vec![
                "--title",
                DEFAULT_NOTIFICATION_TITLE,
                "--content",
                "fallback"
            ]
        );
        assert!(build_control_command(&policy(), "notify", &json!({})).is_err());
        assert!(build_control_command(&policy(), "notify_remove", &json!({})).is_err());

        let dialog = control("dialog", json!({"timeout_sec": 1, "text": "hi"}));
        assert_eq!(
            dialog.argv,
            vec!["text", "-t", DEFAULT_NOTIFICATION_TITLE, "-i", "hi"]
        );
        assert_eq!(dialog.timeout_ms, 10_000);

        let dialog = control("dialog", json!({"timeout_sec": 999}));
        assert_eq!(dialog.timeout_ms, 125_000);
    }

    #[test]
    fn text_payloads_use_stdin_instead_of_positional_argv() {
        let toast = control("toast", json!({"text": "--help"}));
        assert_eq!(toast.command, "termux-toast");
        assert!(toast.argv.is_empty());
        assert_eq!(toast.stdin.as_deref(), Some("--help"));

        let tts = control("tts", json!({"text": "hello"}));
        assert_eq!(tts.command, "termux-tts-speak");
        assert!(tts.argv.is_empty());
        assert_eq!(tts.stdin.as_deref(), Some("hello"));

        let clipboard = control("clipboard_set", json!({"text": "--version"}));
        assert_eq!(clipboard.command, "termux-clipboard-set");
        assert!(clipboard.argv.is_empty());
        assert_eq!(clipboard.stdin.as_deref(), Some("--version"));
        assert!(matches!(clipboard.output, OutputMode::Text));

        let sms = message("sms_send", json!({"number": "+15550100", "text": "--help"}));
        assert_eq!(sms.command, "termux-sms-send");
        assert_eq!(sms.argv, vec!["-n", "+15550100"]);
        assert_eq!(sms.stdin.as_deref(), Some("--help"));
    }

    #[test]
    fn flag_injection_is_rejected_for_ids_paths_and_sensors() {
        for id in ["--help", "-1", " -x"] {
            assert!(
                build_control_command(&policy(), "notify_remove", &json!({"id": id})).is_err(),
                "id {id:?} must be rejected"
            );
        }
        assert!(build_control_command(&policy(), "notify_remove", &json!({"id": "42"})).is_ok());

        for action in ["open", "share"] {
            for path in ["--help", "-x", " -rst"] {
                assert!(
                    build_control_command(&policy(), action, &json!({"path": path})).is_err(),
                    "{action} path {path:?} must be rejected"
                );
            }
        }
        assert!(build_control_command(
            &policy(),
            "media_player",
            &json!({"command": "play", "path": "--help"})
        )
        .is_err());

        assert_eq!(
            validate_sensor_name(" accelerometer ").unwrap(),
            "accelerometer"
        );
        for bad in [
            "", "   ", "--help", "a/b", "a\\b", "a;b", "a&b", "a|b", "a$b", "a`b", "a\"b", "a'b",
            "a<b", "a>b", "a(b)", "a*b", "a?b", "a!b", "a#b", "a~b", "a{b}", "a[b]", "a b", "a\tb",
        ] {
            assert!(
                validate_sensor_name(bad).is_err(),
                "sensor {bad:?} must be rejected"
            );
        }
        assert!(build_capture_command(&policy(), "sensor", &json!({"sensor": "a/b"})).is_err());
    }

    #[test]
    fn infrared_pattern_and_frequency_are_validated() {
        let command = control(
            "infrared_transmit",
            json!({"frequency": 2_000_000, "pattern": " 1000, 2000 "}),
        );
        assert_eq!(command.argv, vec!["-f", "1000000", "1000,2000"]);

        assert_eq!(
            control(
                "infrared_transmit",
                json!({"frequency": -4, "pattern": "0,0"})
            )
            .argv,
            vec!["-f", "1", "0,0"]
        );

        for pattern in ["", "1000 2000", "1000,,2000", "abc", "10,", ",10"] {
            assert!(
                build_control_command(
                    &policy(),
                    "infrared_transmit",
                    &json!({"frequency": 38_000, "pattern": pattern})
                )
                .is_err(),
                "pattern {pattern:?} should be rejected"
            );
        }
        assert!(
            build_control_command(&policy(), "infrared_transmit", &json!({"pattern": "1000"}))
                .is_err()
        );
    }

    #[test]
    fn media_open_and_share_paths_are_resolved() {
        let target = policy();
        assert_eq!(control("media_player", json!({})).argv, vec!["info"]);
        let play = build_control_command(
            &target,
            "media_player",
            &json!({"command": "play", "path": "song.mp3"}),
        )
        .expect("play");
        assert_eq!(
            play.argv,
            vec!["play", &path_arg(&target.resolve_path("song.mp3"))]
        );

        assert!(
            build_control_command(&target, "media_player", &json!({"command": "play"})).is_err()
        );
        assert!(
            build_control_command(&target, "media_player", &json!({"command": "rewind"})).is_err()
        );

        let open = control("open", json!({"path": "notes.txt"}));
        assert_eq!(open.command, "termux-open");
        assert_eq!(open.argv, vec![path_arg(&target.resolve_path("notes.txt"))]);
        assert!(build_control_command(&target, "open", &json!({"path": "a\0b"})).is_err());
        assert!(build_control_command(&target, "share", &json!({"path": "  "})).is_err());
    }

    #[test]
    fn share_open_and_media_play_are_contained_in_allowed_roots() {
        let base = unique_temp_dir("containment");
        let workspace = base.join("workspace");
        let relative_write_root = base.join("relative-write-root");
        let absolute_write_root = base.join("absolute-write-root");
        let outside = base.join("outside");
        for directory in [
            &workspace,
            &relative_write_root,
            &absolute_write_root,
            &outside,
        ] {
            std::fs::create_dir_all(directory).expect("create test directory");
        }
        let inside_file = workspace.join("inside.txt");
        let relative_write_file = relative_write_root.join("relative.txt");
        let absolute_write_file = absolute_write_root.join("absolute.txt");
        let outside_file = outside.join("secret.txt");
        for file in [
            &inside_file,
            &relative_write_file,
            &absolute_write_file,
            &outside_file,
        ] {
            std::fs::write(file, "x").expect("write test file");
        }

        let target = NodePolicy {
            workspace: workspace.clone(),
            // The relative root lives outside the workspace, so only write-root
            // resolution can make its files reachable.
            write_roots: vec![PathBuf::from("../relative-write-root"), absolute_write_root],
            ..NodePolicy::default()
        };

        let paths = |path: &Path| json!({"path": path.to_string_lossy()});
        for action in ["open", "share"] {
            assert!(
                build_control_command(&target, action, &paths(&inside_file)).is_ok(),
                "{action}: workspace path should be allowed"
            );
            assert!(
                build_control_command(&target, action, &paths(&relative_write_file)).is_ok(),
                "{action}: relative write root should be allowed"
            );
            assert!(
                build_control_command(&target, action, &paths(&absolute_write_file)).is_ok(),
                "{action}: absolute write root should be allowed"
            );
            let error = build_control_command(&target, action, &paths(&outside_file))
                .expect_err("outside path must be rejected");
            assert!(error.contains("outside"), "{action}: {error}");
            let escape = workspace.join("..").join("outside").join("secret.txt");
            assert!(
                build_control_command(&target, action, &paths(&escape)).is_err(),
                "{action}: '..' escape must be rejected"
            );
        }

        let play = |path: &Path| json!({"command": "play", "path": path.to_string_lossy()});
        assert!(
            build_control_command(&target, "media_player", &play(&inside_file)).is_ok(),
            "media_player: workspace path should be allowed"
        );
        assert!(build_control_command(&target, "media_player", &play(&outside_file)).is_err());
        let escape = workspace.join("..").join("outside").join("secret.txt");
        assert!(build_control_command(&target, "media_player", &play(&escape)).is_err());

        let capture_dir = std::env::temp_dir().join(CAPTURE_DIR_NAME);
        std::fs::create_dir_all(&capture_dir).expect("create capture directory");
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let capture_file =
            capture_dir.join(format!("containment-{}-{stamp}.txt", std::process::id()));
        std::fs::write(&capture_file, "x").expect("write capture file");
        assert!(build_control_command(&target, "share", &paths(&capture_file)).is_ok());
        assert!(build_control_command(&target, "media_player", &play(&capture_file)).is_ok());

        let _ = std::fs::remove_file(&capture_file);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn symlink_escaping_the_workspace_is_rejected() {
        let base = unique_temp_dir("symlink-escape");
        let workspace = base.join("workspace");
        let outside = base.join("outside");
        std::fs::create_dir_all(&workspace).expect("create workspace");
        std::fs::create_dir_all(&outside).expect("create outside directory");
        let outside_file = outside.join("secret.txt");
        std::fs::write(&outside_file, "x").expect("write outside file");

        let link = workspace.join("link.txt");
        if create_file_symlink(&outside_file, &link).is_err() {
            // Windows may require Developer Mode. The lexical containment cases
            // still cover the rest of the contract when symlinks are unavailable.
            let _ = std::fs::remove_dir_all(&base);
            return;
        }

        let target = NodePolicy {
            workspace,
            ..NodePolicy::default()
        };
        for action in ["open", "share"] {
            let error = build_control_command(&target, action, &json!({"path": "link.txt"}))
                .expect_err("symlink escape must be rejected");
            assert!(error.contains("outside"), "{action}: {error}");
        }
        assert!(build_control_command(
            &target,
            "media_player",
            &json!({"command": "play", "path": "link.txt"})
        )
        .is_err());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn phone_numbers_are_validated() {
        assert_eq!(
            validate_phone(" +1 (555) 010-9999 ").unwrap(),
            "+1 (555) 010-9999"
        );
        assert!(validate_phone("-1-555").is_err());
        assert!(validate_phone("not-a-number").is_err());
        assert!(validate_phone("---").is_err());
        assert!(validate_phone("").is_err());

        assert!(build_control_command(&policy(), "call", &json!({"number": "911"})).is_ok());
        assert!(build_control_command(&policy(), "call", &json!({"number": "-911"})).is_err());
        assert!(build_control_command(&policy(), "call", &json!({})).is_err());
    }

    #[test]
    fn call_is_gated_by_pim_not_device_actions() {
        if crate::termux_api::is_termux_env() {
            return;
        }

        let guard = EnvGuard::new();
        let target = policy();
        let call = json!({"action": "call", "number": "911"});

        // MESH_DEVICE_ACTIONS alone must not unlock dialling.
        guard.set_actions(Some("1"));
        guard.set_pim(None);
        let error = device_control(&target, &call).unwrap_err();
        assert!(error.contains("MESH_DEVICE_PIM"), "{error}");

        for off in ["0", "false", "no", "off", "", "maybe"] {
            guard.set_pim(Some(off));
            let error = device_control(&target, &call).unwrap_err();
            assert!(
                error.contains("MESH_DEVICE_PIM"),
                "off value {off:?}: {error}"
            );
        }

        // PIM is the only switch for `call`; the actions switch keeps gating
        // every other control action.
        guard.set_actions(Some("1"));
        guard.set_pim(Some("1"));
        let result = device_control(&target, &call).expect("call allowed with PIM enabled");
        assert_eq!(result["available"], json!(false));

        guard.set_actions(Some("0"));
        guard.set_pim(Some("1"));
        let result = device_control(&target, &call).expect("PIM enabled alone allows call");
        assert_eq!(result["available"], json!(false));
        let error = device_control(&target, &json!({"action": "volume_get"})).unwrap_err();
        assert_eq!(error, ACTIONS_DISABLED);
    }

    #[test]
    fn message_argv_is_clamped_and_filtered() {
        assert_eq!(message("sms_list", json!({})).argv, vec!["-l", "10"]);
        assert_eq!(
            message(
                "sms_list",
                json!({"limit": 500, "offset": -3, "type": " INBOX "})
            )
            .argv,
            vec!["-l", "50", "-o", "0", "-t", "inbox"]
        );
        assert!(build_message_command("sms_list", &json!({"type": "spam"})).is_err());

        assert_eq!(message("call_log", json!({})).argv, vec!["-l", "10"]);
        assert_eq!(
            message("call_log", json!({"limit": 0, "offset": 99_999})).argv,
            vec!["-l", "1", "-o", "10000"]
        );

        let sms = message("sms_send", json!({"number": "+15550100", "text": "hi"}));
        assert_eq!(sms.argv, vec!["-n", "+15550100"]);
        assert_eq!(sms.stdin.as_deref(), Some("hi"));
        assert!(build_message_command("sms_send", &json!({"number": "+1555"})).is_err());
        assert!(
            build_message_command("sms_send", &json!({"number": "+1555", "text": "  "})).is_err()
        );
    }

    #[test]
    fn contacts_carry_query_and_limit_post_processing() {
        let plan = message("contacts", json!({"limit": 999, "query": " Alice "}));
        assert_eq!(plan.argv, Vec::<String>::new());
        match plan.post {
            PostProcess::Contacts { query, limit } => {
                assert_eq!(query, "alice");
                assert_eq!(limit, 50);
            }
            other => panic!("unexpected post process: {other:?}"),
        }

        let mut value = json!({
            "ok": true,
            "result": [
                {"name": "Alice Smith", "number": "1"},
                {"name": "Bob", "number": "2"},
                {"name": "ALICE Jones", "number": "3"}
            ]
        });
        filter_contacts(&mut value, "alice", 1);
        assert_eq!(value["total_matches"], json!(2));
        assert_eq!(value["result"].as_array().unwrap().len(), 1);
        assert_eq!(value["result"][0]["name"], json!("Alice Smith"));
    }

    #[test]
    fn parsed_contacts_flow_through_shape_result_and_post_processing() {
        let raw = crate::termux_api::parse_termux_json_output(
            "termux-contact-list",
            r#"[{"name":"Alice Smith","number":"1"},{"name":"Bob","number":"2"},{"name":"ALICE Jones","number":"3"}]"#,
        );
        let mut value = shape_result("contacts", "termux-contact-list", &[], raw);
        apply_post_process(
            &mut value,
            PostProcess::Contacts {
                query: "alice".to_string(),
                limit: 1,
            },
        );

        assert_eq!(value["ok"], json!(true));
        assert_eq!(value["action"], json!("contacts"));
        assert_eq!(value["result"].as_array().unwrap().len(), 1);
        assert_eq!(value["result"][0]["name"], json!("Alice Smith"));
        assert_eq!(value["total_matches"], json!(2));
    }

    #[test]
    fn capture_argv_is_clamped() {
        let photo = capture("photo", json!({"camera_id": 42}));
        assert_eq!(photo.command, "termux-camera-photo");
        assert_eq!(photo.argv[0], "-c");
        assert_eq!(photo.argv[1], "9");
        match photo.post {
            PostProcess::CaptureFile(path) => {
                assert!(path.starts_with(std::env::temp_dir().join(CAPTURE_DIR_NAME)));
                assert_eq!(photo.argv[2], path_arg(&path));
            }
            other => panic!("unexpected post process: {other:?}"),
        }

        let recording = capture("mic_record", json!({"duration_sec": 0}));
        assert_eq!(recording.command, "termux-microphone-record");
        assert_eq!(recording.argv[0], "-f");
        assert_eq!(recording.argv[2], "-l");
        assert_eq!(recording.argv[3], "1");
        assert_eq!(
            capture("mic_record", json!({"duration_sec": 9_999})).argv[3],
            "3600"
        );

        assert_eq!(
            capture("location", json!({})).argv,
            vec!["-p", "gps", "-r", "once"]
        );
        assert_eq!(
            capture(
                "location",
                json!({"provider": " Network ", "request": "updates"})
            )
            .argv,
            vec!["-p", "network", "-r", "updates"]
        );
        assert!(
            build_capture_command(&policy(), "location", &json!({"provider": "cell"})).is_err()
        );

        assert_eq!(capture("sensor", json!({})).argv, vec!["-l"]);
        assert_eq!(
            capture("sensor", json!({"sensor": "accelerometer", "limit": 500})).argv,
            vec!["-s", "accelerometer", "-n", "100"]
        );
        assert!(build_capture_command(&policy(), "sensor", &json!({"sensor": "--help"})).is_err());
    }

    #[test]
    fn capture_paths_are_resolved_and_write_roots_are_enforced() {
        let base = unique_temp_dir("capture-roots");
        let allowed = base.join("allowed");
        std::fs::create_dir_all(&allowed).expect("create allowed root");
        let target = NodePolicy {
            workspace: base.clone(),
            write_roots: vec![allowed.clone()],
            ..NodePolicy::default()
        };

        let inside = base.join("allowed").join("photo.jpg");
        assert!(build_capture_command(
            &target,
            "photo",
            &json!({"path": inside.to_string_lossy()})
        )
        .is_ok());

        let outside = base.join("outside.jpg");
        let error = build_capture_command(
            &target,
            "photo",
            &json!({"path": outside.to_string_lossy()}),
        )
        .expect_err("outside write root");
        assert!(error.contains("outside allowed write roots"), "{error}");

        let error = build_capture_command(
            &target,
            "mic_record",
            &json!({"path": outside.to_string_lossy()}),
        )
        .expect_err("outside write root");
        assert!(error.contains("outside allowed write roots"), "{error}");

        // A generated capture path is app-owned and bypasses write roots.
        assert!(build_capture_command(&target, "photo", &json!({})).is_ok());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn timeouts_are_clamped_to_a_sane_range() {
        assert_eq!(
            control("toast", json!({"text": "hi", "timeout_sec": 0})).timeout_ms,
            1_000
        );
        assert_eq!(
            control("toast", json!({"text": "hi", "timeout_sec": 500})).timeout_ms,
            120_000
        );
        assert_eq!(control("toast", json!({"text": "hi"})).timeout_ms, 15_000);
        assert!(build_control_command(
            &policy(),
            "toast",
            &json!({"text": "hi", "timeout_sec": "soon"})
        )
        .is_err());
    }
}
