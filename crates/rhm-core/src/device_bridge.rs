//! Native platform device bridge abstraction.
//!
//! This module replaces the historical dependency on `termux-api` with a
//! process-wide, thread-safe bridge that a native host (Android Kotlin, iOS, or
//! a desktop integration) can register at startup. Tools dispatch through this
//! single registry, and hosts that do not provide a bridge receive an explicit
//! "unavailable" result rather than a command-not-found failure.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

use serde_json::{json, Value};

use crate::protocol::ToolDefinition;

/// A native platform bridge for device information and device actions.
pub trait DeviceBridge: Send + Sync {
    /// Return static or quasi-static information about the device.
    fn device_info(&self, args: &Value) -> Result<Value, String>;
    /// Perform a device control action (volume, notifications, clipboard, ...).
    fn device_control(&self, args: &Value) -> Result<Value, String>;
    /// Capture media or sensor data from the device.
    fn device_capture(&self, args: &Value) -> Result<Value, String>;
    /// Access personal information management (PIM) data such as messages.
    fn device_messages(&self, args: &Value) -> Result<Value, String>;
}

static DEVICE_BRIDGE: OnceLock<RwLock<Option<Arc<dyn DeviceBridge>>>> = OnceLock::new();
static DEVICE_BRIDGE_POLICY: OnceLock<RwLock<DeviceBridgePolicy>> = OnceLock::new();
static DEVICE_BRIDGE_REVISION: AtomicU64 = AtomicU64::new(1);

/// Monotonically increasing revision bumped whenever the bridge registration or
/// device bridge policy changes. Used by MCP `tools/list` caching.
pub fn revision() -> u64 {
    DEVICE_BRIDGE_REVISION.load(Ordering::Acquire)
}

fn bump_revision() {
    DEVICE_BRIDGE_REVISION.fetch_add(1, Ordering::AcqRel);
}

fn registry() -> &'static RwLock<Option<Arc<dyn DeviceBridge>>> {
    DEVICE_BRIDGE.get_or_init(|| RwLock::new(None))
}

fn policy_slot() -> &'static RwLock<DeviceBridgePolicy> {
    DEVICE_BRIDGE_POLICY.get_or_init(|| RwLock::new(DeviceBridgePolicy::default()))
}

/// Replace the process-wide native device tool policy.
pub fn set_device_bridge_policy(policy: DeviceBridgePolicy) {
    let mut active = policy_slot()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *active = policy;
    bump_revision();
}

/// Return the process-wide native device tool policy.
///
/// Defaults to the built-in policy when no host has configured it.
pub fn device_bridge_policy() -> DeviceBridgePolicy {
    *policy_slot()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
pub(crate) fn bridge_test_guard() -> std::sync::MutexGuard<'static, ()> {
    static BRIDGE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    BRIDGE_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Register the process-wide native device bridge, replacing any previous one.
pub fn register_device_bridge(bridge: Arc<dyn DeviceBridge>) {
    let mut active = registry()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *active = Some(bridge);
    bump_revision();
}

/// Remove the process-wide native device bridge, if any.
pub fn clear_device_bridge() {
    let mut active = registry()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *active = None;
    bump_revision();
}

/// Return true when a native device bridge is currently registered.
pub fn is_registered() -> bool {
    active_device_bridge().is_some()
}

/// Return the currently registered native device bridge, if any.
pub fn active_device_bridge() -> Option<Arc<dyn DeviceBridge>> {
    registry()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// Return true for the tool names handled by [`call_device_tool`].
fn is_device_tool(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "device_info" | "device_control" | "device_capture" | "device_messages"
    )
}

/// Dispatch a device tool call to the registered native bridge.
///
/// Unknown tool names return `None`. When no bridge is registered, the four
/// known device tools return an explicit `"available": false` result so callers
/// can distinguish an unsupported host from an actual device failure.
pub fn call_device_tool(tool_name: &str, args: &Value) -> Option<Result<Value, String>> {
    if !is_device_tool(tool_name) {
        return None;
    }

    let Some(bridge) = active_device_bridge() else {
        return Some(Ok(json!({
            "available": false,
            "tool": tool_name,
            "reason": "no native device bridge registered on this host"
        })));
    };

    let result = match tool_name {
        "device_info" => bridge.device_info(args),
        "device_control" => bridge.device_control(args),
        "device_capture" => bridge.device_capture(args),
        "device_messages" => bridge.device_messages(args),
        _ => return None,
    };
    Some(result)
}

/// MCP tool schemas for the native device bridge tools.
pub fn device_bridge_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "device_info",
            description: "Read native device information, optionally for one section.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "section": {
                        "type": "string",
                        "enum": [
                            "summary",
                            "all",
                            "device",
                            "battery",
                            "network",
                            "locale",
                            "time",
                            "storage",
                            "cameras",
                            "sensors"
                        ]
                    },
                    "quick": { "type": "boolean" },
                    "fresh": { "type": "boolean" }
                }
            }),
        },
        ToolDefinition {
            name: "device_control",
            description: "Control native device features such as torch, volume, \
                          notifications, text-to-speech, and clipboard.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": [
                            "torch",
                            "vibrate",
                            "volume",
                            "volume_get",
                            "brightness",
                            "tts_speak",
                            "toast",
                            "notify",
                            "notify_list",
                            "clipboard_get",
                            "clipboard_set"
                        ]
                    },
                    "on": { "type": "boolean" },
                    "value": { "type": ["string", "number", "boolean"] },
                    "stream": { "type": "string" },
                    "title": { "type": "string" },
                    "text": { "type": "string" },
                    "id": { "type": ["string", "integer"] }
                },
                "required": ["action"]
            }),
        },
        ToolDefinition {
            name: "device_capture",
            description: "Capture native device media, location, or microphone state.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": [
                            "camera_list",
                            "camera_photo",
                            "mic_record_start",
                            "mic_record_stop",
                            "mic_record_status",
                            "location"
                        ]
                    },
                    "camera_id": { "type": "string" },
                    "seconds": { "type": "integer", "minimum": 1 },
                    "provider": { "type": "string" }
                },
                "required": ["action"]
            }),
        },
        ToolDefinition {
            name: "device_messages",
            description: "Access PIM data such as SMS, call log, and contacts.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["sms_list", "sms_send", "call_log", "contacts", "call"]
                    },
                    "limit": { "type": "integer", "minimum": 1 },
                    "offset": { "type": "integer", "minimum": 0 },
                    "query": { "type": "string" },
                    "number": { "type": "string" },
                    "text": { "type": "string" },
                    "type": { "type": "string" }
                },
                "required": ["action"]
            }),
        },
    ]
}

/// Dispatch a device tool through policy checks and the registered bridge.
///
/// Returns `None` for non-device tool names. Permission failures are returned
/// as `Some(Err(_))` so the caller can surface them as tool-level errors.
pub fn dispatch_device_tool(
    read_only: bool,
    tool_name: &str,
    args: &Value,
) -> Option<Result<Value, String>> {
    if !is_device_tool(tool_name) {
        return None;
    }

    let action = args.get("action").and_then(Value::as_str);
    if let Err(message) =
        check_device_permission(tool_name, action, read_only, &device_bridge_policy())
    {
        return Some(Err(message));
    }

    call_device_tool(tool_name, args)
}

/// Permission settings for native device tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceBridgePolicy {
    /// Allow device control and capture actions.
    pub allow_device_actions: bool,
    /// Allow personal information management (messages, call log, contacts).
    pub allow_pim: bool,
}

impl Default for DeviceBridgePolicy {
    fn default() -> Self {
        Self {
            allow_device_actions: true,
            allow_pim: false,
        }
    }
}

/// Actions that may still run in read-only mode.
const READ_ONLY_DEVICE_ACTIONS: &[&str] = &[
    "volume_get",
    "notify_list",
    "clipboard_get",
    "camera_list",
    "usb_list",
    "mic_record_status",
    "infrared_frequencies",
];

/// PIM actions that change state and therefore require write access.
const MUTATING_PIM_ACTIONS: &[&str] = &["sms_send", "call"];

fn is_read_only_device_action(action: Option<&str>) -> bool {
    action.is_some_and(|action| READ_ONLY_DEVICE_ACTIONS.contains(&action))
}

fn is_mutating_pim_action(action: Option<&str>) -> bool {
    action.is_some_and(|action| MUTATING_PIM_ACTIONS.contains(&action))
}

/// Check whether a device tool call is permitted by `policy`.
///
/// PIM tools require the explicit `allow_pim` toggle. Device control and
/// capture require `allow_device_actions`, and read-only mode only permits the
/// known query actions. `device_info` is always allowed.
pub fn check_device_permission(
    tool_name: &str,
    action: Option<&str>,
    read_only: bool,
    policy: &DeviceBridgePolicy,
) -> Result<(), String> {
    match tool_name {
        "device_info" => Ok(()),
        "device_messages" => {
            if !policy.allow_pim {
                return Err(format!(
                    "{tool_name} requires PIM access; enable the PIM toggle \
                     (policy.allow_pim = true) to allow messages, call log, and contacts"
                ));
            }

            if read_only && is_mutating_pim_action(action) {
                return Err(format!(
                    "{tool_name} mutating PIM actions (sms_send, call) are not allowed in \
                     read-only mode"
                ));
            }

            Ok(())
        }
        "device_control" | "device_capture" => {
            if !policy.allow_device_actions {
                return Err(format!(
                    "{tool_name} requires native device actions; enable \
                     policy.allow_device_actions"
                ));
            }

            // Placing a call is PIM (contacts/call log) access even though it
            // is dispatched through device_control.
            if tool_name == "device_control" && action == Some("call") && !policy.allow_pim {
                return Err(format!(
                    "{tool_name} action 'call' requires PIM access; enable the PIM toggle \
                     (policy.allow_pim = true) to allow calls"
                ));
            }

            if read_only && !is_read_only_device_action(action) {
                return Err(match action {
                    Some(action) => {
                        format!("{tool_name} action '{action}' is not allowed in read-only mode")
                    }
                    None => format!(
                        "{tool_name} requires an explicit read-only action in read-only mode"
                    ),
                });
            }

            Ok(())
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::{json, Value};

    use super::{
        active_device_bridge, bridge_test_guard, call_device_tool, check_device_permission,
        clear_device_bridge, register_device_bridge, DeviceBridge, DeviceBridgePolicy,
    };

    struct RecordingBridge;

    impl DeviceBridge for RecordingBridge {
        fn device_info(&self, args: &Value) -> Result<Value, String> {
            Ok(json!({ "method": "device_info", "args": args }))
        }

        fn device_control(&self, args: &Value) -> Result<Value, String> {
            Ok(json!({ "method": "device_control", "args": args }))
        }

        fn device_capture(&self, args: &Value) -> Result<Value, String> {
            Ok(json!({ "method": "device_capture", "args": args }))
        }

        fn device_messages(&self, args: &Value) -> Result<Value, String> {
            Ok(json!({ "method": "device_messages", "args": args }))
        }
    }

    #[test]
    fn dispatch_uses_registered_bridge() {
        let _guard = bridge_test_guard();
        clear_device_bridge();

        let bridge: Arc<dyn DeviceBridge> = Arc::new(RecordingBridge);
        register_device_bridge(bridge);

        let args = json!({ "action": "volume_get" });
        for tool in [
            "device_info",
            "device_control",
            "device_capture",
            "device_messages",
        ] {
            let result = call_device_tool(tool, &args)
                .expect("known device tool should be dispatched")
                .expect("recording bridge should succeed");
            assert_eq!(result["method"].as_str(), Some(tool));
            assert_eq!(result["args"], args);
        }

        clear_device_bridge();
    }

    #[test]
    fn fallback_is_returned_when_no_bridge_is_registered() {
        let _guard = bridge_test_guard();
        clear_device_bridge();

        for tool in [
            "device_info",
            "device_control",
            "device_capture",
            "device_messages",
        ] {
            let value = call_device_tool(tool, &json!({}))
                .expect("known device tool should have a fallback")
                .expect("fallback should not be an error");
            assert_eq!(value["available"], json!(false));
            assert_eq!(value["tool"].as_str(), Some(tool));
            assert_eq!(
                value["reason"].as_str(),
                Some("no native device bridge registered on this host")
            );
        }

        assert!(call_device_tool("device_other", &json!({})).is_none());
    }

    #[test]
    fn register_and_clear_manage_the_active_bridge() {
        let _guard = bridge_test_guard();
        clear_device_bridge();
        assert!(active_device_bridge().is_none());

        let bridge: Arc<dyn DeviceBridge> = Arc::new(RecordingBridge);
        let expected = Arc::clone(&bridge);
        register_device_bridge(bridge);

        let active = active_device_bridge().expect("bridge should be registered");
        assert!(Arc::ptr_eq(&active, &expected));

        clear_device_bridge();
        assert!(active_device_bridge().is_none());
        assert!(call_device_tool("device_info", &json!({})).is_some());
    }

    #[test]
    fn policy_defaults_allow_device_actions_but_not_pim() {
        let policy = DeviceBridgePolicy::default();
        assert!(policy.allow_device_actions);
        assert!(!policy.allow_pim);
    }

    #[test]
    fn messages_require_the_pim_toggle() {
        let policy = DeviceBridgePolicy::default();
        let error = check_device_permission("device_messages", Some("sms_list"), false, &policy)
            .expect_err("PIM should be disabled by default");
        assert!(error.contains("PIM"));
        assert!(error.contains("allow_pim"));

        let allowed = DeviceBridgePolicy {
            allow_pim: true,
            ..DeviceBridgePolicy::default()
        };
        assert!(
            check_device_permission("device_messages", Some("sms_list"), false, &allowed).is_ok()
        );
    }

    #[test]
    fn device_control_call_requires_the_pim_toggle() {
        let policy = DeviceBridgePolicy::default();
        let error = check_device_permission("device_control", Some("call"), false, &policy)
            .expect_err("placing a call should require PIM access");
        assert!(error.contains("PIM"), "unexpected error: {error}");
        assert!(error.contains("allow_pim"), "unexpected error: {error}");

        let pim_enabled = DeviceBridgePolicy {
            allow_pim: true,
            ..DeviceBridgePolicy::default()
        };
        assert!(
            check_device_permission("device_control", Some("call"), false, &pim_enabled).is_ok()
        );
        let read_only = check_device_permission("device_control", Some("call"), true, &pim_enabled)
            .expect_err("read-only mode must still block calls");
        assert!(read_only.contains("read-only"), "{read_only}");
    }

    #[test]
    fn read_only_blocks_mutating_pim_actions() {
        let policy = DeviceBridgePolicy {
            allow_pim: true,
            ..DeviceBridgePolicy::default()
        };

        for action in ["sms_send", "call"] {
            let error = check_device_permission("device_messages", Some(action), true, &policy)
                .expect_err("mutating PIM action should be blocked");
            assert!(error.contains("read-only"), "unexpected error: {error}");
        }

        assert!(
            check_device_permission("device_messages", Some("sms_list"), true, &policy).is_ok()
        );
    }

    #[test]
    fn device_actions_toggle_is_required() {
        let policy = DeviceBridgePolicy {
            allow_device_actions: false,
            ..DeviceBridgePolicy::default()
        };

        for tool in ["device_control", "device_capture"] {
            let error = check_device_permission(tool, Some("volume_get"), false, &policy)
                .expect_err("device actions should be disabled");
            assert!(error.contains("allow_device_actions"));
        }

        assert!(
            check_device_permission("device_info", None, true, &policy).is_ok(),
            "device_info is always allowed"
        );
    }

    #[test]
    fn read_only_allows_query_actions() {
        let policy = DeviceBridgePolicy::default();
        let queries = [
            "volume_get",
            "notify_list",
            "clipboard_get",
            "camera_list",
            "usb_list",
            "mic_record_status",
            "infrared_frequencies",
        ];

        for tool in ["device_control", "device_capture"] {
            for action in queries {
                assert!(
                    check_device_permission(tool, Some(action), true, &policy).is_ok(),
                    "{tool} action {action} should be allowed in read-only mode"
                );
            }
        }
    }

    #[test]
    fn read_only_blocks_device_mutations_and_unknown_actions() {
        let policy = DeviceBridgePolicy::default();

        for tool in ["device_control", "device_capture"] {
            let error = check_device_permission(tool, Some("volume_set"), true, &policy)
                .expect_err("mutating action should be blocked");
            assert!(error.contains("read-only"), "unexpected error: {error}");

            let error = check_device_permission(tool, None, true, &policy)
                .expect_err("unspecified action should be blocked in read-only mode");
            assert!(error.contains("read-only"), "unexpected error: {error}");
        }
    }
}
