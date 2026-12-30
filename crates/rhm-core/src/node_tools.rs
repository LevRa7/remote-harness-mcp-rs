//! Node utility tools: `node_control`, `mesh_status`, `system_info`,
//! `system_vitals` and `schedule`.
//!
//! The Python v0.7.6 standalone node keeps the node's own switches, telemetry
//! and timers in one place. This module mirrors that surface:
//!
//! * [`node_control`] mutates the active [`NodePolicy`] plus the process-wide
//!   runtime switches (pause, sandbox, remote-control lock);
//! * [`mesh_status`] proves the node is reachable and reports the *current*
//!   workspace, so a `cd` is visible immediately;
//! * [`system_info`] / [`system_vitals`] read the host through `sysinfo`;
//! * [`schedule`] is an in-memory timer store with uniquely identified
//!   continuations.
//!
//! The runtime state is intentionally small. It is not persisted: a restart
//! returns the node to its configured defaults, exactly like a fresh standalone
//! MCP server process.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sysinfo::{CpuRefreshKind, Disks, MemoryRefreshKind, RefreshKind, System};

use crate::policy::NodePolicy;
use crate::protocol::ToolDefinition;

const MIB: f64 = 1024.0 * 1024.0;
const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
const MAX_CONTINUATIONS: usize = 20;
/// Hard ceiling for the in-memory timer store.
pub const MAX_SCHEDULE_ITEMS: usize = 100;

const REMOTE_CONTROL_OFF: &str = "remote_control_disabled: remote control is \
switched off on this node, so settings cannot be changed over the network. Turn \
it back on at the machine: `rhm remote-control on` (or `r` in the rhm console menu).";

static SCHEDULE_COUNTER: AtomicU64 = AtomicU64::new(0);
static PROCESS_STARTED_AT: OnceLock<Instant> = OnceLock::new();

// ---------------------------------------------------------------------------
// Runtime state
// ---------------------------------------------------------------------------

/// The isolated workspace a node is currently restricted to.
#[derive(Debug, Clone)]
pub struct SandboxState {
    pub enabled: bool,
    pub workspace: Option<PathBuf>,
    pub runtime: String,
    pub container: String,
    pub network: bool,
}

/// One timer created by `schedule(action="set")`.
#[derive(Debug, Clone)]
pub struct ScheduleEntry {
    pub id: String,
    pub label: String,
    pub command: String,
    pub note: String,
    /// `after`, `every` or `at`.
    pub kind: String,
    /// Absolute UTC Unix timestamp (seconds, fractional) of the next firing.
    pub due_at: f64,
    /// Set for `every` timers.
    pub every_sec: f64,
    /// Set for `at` timers: a UTC `HH:MM` time or an RFC 3339 timestamp.
    pub at: String,
    /// `active`, `done` or `cancelled`.
    pub status: String,
    /// UTC Unix timestamp (seconds, fractional) when the timer was created.
    pub created_at: f64,
    pub created_by: String,
    pub fired_count: u64,
    pub last_fired_at: f64,
    pub last_job_id: String,
    pub last_result: String,
}

impl ScheduleEntry {
    fn next_due(&self, now: f64) -> Option<f64> {
        match self.kind.as_str() {
            "after" => (self.due_at > 0.0).then_some(self.due_at),
            "every" => {
                if self.every_sec <= 0.0 {
                    return None;
                }
                if self.due_at > now {
                    return Some(self.due_at);
                }
                let base = if self.due_at > 0.0 { self.due_at } else { now };
                let missed = ((now - base) / self.every_sec).floor() + 1.0;
                Some(base + missed * self.every_sec)
            }
            "at" => {
                if is_absolute_timestamp(&self.at) {
                    // An RFC 3339 `at` timer is a one-shot absolute deadline.
                    (self.due_at > 0.0).then_some(self.due_at)
                } else {
                    // A bare `HH:MM` timer repeats every UTC day.
                    next_at_due(&self.at, now)
                }
            }
            _ => None,
        }
    }
}

/// A fired timer the next chat turn should pick up.
#[derive(Debug, Clone)]
pub struct ScheduleContinuation {
    pub id: String,
    pub schedule_id: String,
    pub label: String,
    pub note: String,
    pub command: String,
    pub fired_at: f64,
    pub job_id: String,
    pub result: String,
}

/// In-memory schedule and continuation store.
#[derive(Debug, Default, Clone)]
pub struct ScheduleStore {
    pub items: Vec<ScheduleEntry>,
    pub continuations: Vec<ScheduleContinuation>,
}

/// Thread-safe node switches shared by every utility tool.
///
/// The workspace and read-only flag live in [`NodePolicy`] so the existing
/// filesystem/shell tools see a `cd` or `mode` change too. The remaining fields
/// are the switches that only the node utilities own.
#[derive(Debug)]
pub struct NodeRuntimeState {
    pub policy: NodePolicy,
    pub paused: bool,
    pub sandbox: Option<SandboxState>,
    pub remote_control: bool,
    pub remote_control_changed_at: String,
    pub remote_control_changed_by: String,
    pub schedules: ScheduleStore,
    /// A standalone node is always serving when it answers this call.
    pub standalone: bool,
}

impl Default for NodeRuntimeState {
    fn default() -> Self {
        Self {
            policy: NodePolicy::default(),
            paused: false,
            sandbox: None,
            remote_control: true,
            remote_control_changed_at: String::new(),
            remote_control_changed_by: String::new(),
            schedules: ScheduleStore::default(),
            standalone: true,
        }
    }
}

impl NodeRuntimeState {
    pub fn new(policy: NodePolicy) -> Self {
        Self {
            policy,
            ..Self::default()
        }
    }

    /// The `state` object returned by `node_control` and `mesh_status`.
    pub fn snapshot(&self) -> Value {
        let access_mode = if self.policy.read_only {
            "read_only"
        } else {
            "full"
        };
        let sandbox = match &self.sandbox {
            Some(sandbox) => json!({
                "available": true,
                "enabled": sandbox.enabled,
                "workspace": sandbox
                    .workspace
                    .as_deref()
                    .map(display_path),
                "runtime": sandbox.runtime,
                "container": sandbox.container,
                "network": sandbox.network,
            }),
            None => json!({
                "available": false,
                "enabled": false,
                "workspace": Value::Null,
                "container": "",
                "runtime": "",
                "network": false,
            }),
        };

        json!({
            "access_mode": access_mode,
            "read_only": self.policy.read_only,
            "paused": self.paused,
            "workspace": display_path(&self.policy.workspace),
            // v0.7.6: in standalone mode the request itself proves the node is
            // online, even when no agent heartbeat file exists.
            "online": true,
            "standalone": self.standalone,
            "remote_control": {
                "enabled": self.remote_control,
                "changed_at": self.remote_control_changed_at,
                "changed_by": self.remote_control_changed_by,
            },
            "sandbox": sandbox,
            "modes": ["read_only", "full"],
            "toolsets": "auto",
            "shell_enabled": self.policy.allow_shell,
            "server_name": self.policy.server_name,
        })
    }
}

static NODE_STATE: OnceLock<Mutex<NodeRuntimeState>> = OnceLock::new();

/// Process-wide node state. Initialising it is cheap and happens on first use.
pub fn node_state() -> &'static Mutex<NodeRuntimeState> {
    NODE_STATE.get_or_init(|| Mutex::new(NodeRuntimeState::new(NodePolicy::default())))
}

fn lock_node_state() -> MutexGuard<'static, NodeRuntimeState> {
    node_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock_policy(policy_lock: &Mutex<NodePolicy>) -> MutexGuard<'_, NodePolicy> {
    policy_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Replace the process-wide policy, e.g. when the server starts with
/// `--workspace` / `--read-only`.
pub fn initialize_node_state(policy: NodePolicy) {
    let _ = PROCESS_STARTED_AT.get_or_init(Instant::now);
    let mut state = lock_node_state();
    state.policy = policy;
}

/// The workspace every workspace-relative utility should report.
pub fn current_node_workspace() -> PathBuf {
    lock_node_state().policy.workspace.clone()
}

/// The current sandbox switch, whether it is enabled or not.
///
/// Tools use this to distinguish "no sandbox configured" from "sandbox
/// configured but currently off"; path guards should normally use
/// [`active_sandbox_root`] instead.
pub(crate) fn active_sandbox_state() -> Option<SandboxState> {
    #[cfg(test)]
    if cross_thread_test_sandbox_read() {
        return None;
    }
    lock_node_state().sandbox.clone()
}

/// The sandboxed workspace, but only while the sandbox is actually enabled.
///
/// Returns `Some(workspace)` only when a sandbox exists, is enabled, and has a
/// workspace root; every path guard treats `None` as "no sandbox".
pub(crate) fn active_sandbox_root() -> Option<PathBuf> {
    active_sandbox_state()
        .filter(|sandbox| sandbox.enabled)
        .and_then(|sandbox| sandbox.workspace)
}

// Sandbox tests temporarily flip process-wide state. Under `cfg(test)` the
// sandbox only applies to the thread that enabled it, so unrelated tests that
// run concurrently cannot observe (or fail because of) another test's sandbox.
// Production builds always enforce the process-wide sandbox.
#[cfg(test)]
static TEST_SANDBOX_OWNER: Mutex<Option<std::thread::ThreadId>> = Mutex::new(None);

#[cfg(test)]
fn set_test_sandbox_owner() {
    *TEST_SANDBOX_OWNER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(std::thread::current().id());
}

#[cfg(test)]
fn clear_test_sandbox_owner() {
    *TEST_SANDBOX_OWNER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

#[cfg(test)]
fn cross_thread_test_sandbox_read() -> bool {
    TEST_SANDBOX_OWNER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .is_some_and(|owner| owner != std::thread::current().id())
}

fn adopt_policy(state: &mut NodeRuntimeState, policy: &NodePolicy) {
    state.policy.workspace.clone_from(&policy.workspace);
    state.policy.read_only = policy.read_only;
    state.policy.server_name.clone_from(&policy.server_name);
    state.policy.allow_shell = policy.allow_shell;
}

// ---------------------------------------------------------------------------
// Tool definitions
// ---------------------------------------------------------------------------

/// MCP definitions for the five node utility tools.
pub fn node_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "node_control",
            description: "Read/change mode, pause, workspace (cd), sandbox, remote_control.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": [
                            "status", "mode", "pause", "resume", "cd",
                            "sandbox", "remote_control"
                        ]
                    },
                    "mode": { "type": "string", "enum": ["read_only", "full"] },
                    "path": { "type": "string" },
                    "workspace": { "type": "string" },
                    "enabled": { "type": "boolean" },
                    "network": { "type": "boolean" }
                },
                "required": ["action"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "mesh_status",
            description: "Node reachability, workspace, uptime and pending timers.",
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "system_info",
            description: "Host OS, CPU, RAM, disks, uptime and current workspace.",
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "system_vitals",
            description: "CPU, RAM and disk vitals for this host.",
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "schedule",
            description: "Set/list/cancel/ack node timers. Deadlines use UTC: `at` accepts \
a UTC time such as 09:30 or an RFC 3339 timestamp such as 2026-12-10T09:30:00Z.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["set", "list", "cancel", "ack"]
                    },
                    "id": { "type": "string" },
                    "label": { "type": "string" },
                    "command": { "type": "string" },
                    "note": { "type": "string" },
                    "after_sec": { "type": "integer" },
                    "every_sec": { "type": "integer" },
                    "at": {
                        "type": "string",
                        "description": "UTC time of day (HH:MM) or an RFC 3339 timestamp \
            with Z or a numeric UTC offset."
                    }
                },
                "required": ["action"],
                "additionalProperties": false
            }),
        },
    ]
}

// ---------------------------------------------------------------------------
// node_control
// ---------------------------------------------------------------------------

/// Reset the process-global paused flag (used by embedded hosts such as
/// `rhm-desktop` when starting, stopping, or restarting the node in-process).
pub fn reset_paused_state() {
    let mut state = lock_node_state();
    state.paused = false;
}

/// Apply one node-control action against the supplied policy lock.
///
/// A caller that does not stamp `_origin` is treated as the remote MCP model,
/// the safer default: omitting the field must not bypass the restrictions that
/// apply to remote callers. Local helpers must pass `_origin="local"` (the
/// console/CLI may also use its own origin). The gateway stamps `_origin="mcp"`
/// for a model and `_origin="web"` for the cabinet. As in v0.7.6 the cabinet is
/// the logged-in owner, so it may lift read-only and resume the node; a model
/// may not. Both remote actors are denied re-enabling the remote-control lock.
pub fn node_control(policy_lock: &Mutex<NodePolicy>, args: &Value) -> Result<Value, String> {
    let action = action_arg(args, "status");
    let actor = actor_arg(args);
    let mut state = lock_node_state();
    let mut policy = lock_policy(policy_lock);
    adopt_policy(&mut state, &policy);

    let remote = is_remote(&actor);
    if remote && !state.remote_control {
        let idempotent_off = action == "remote_control"
            && args.get("enabled").and_then(Value::as_bool) == Some(false);
        if action != "status" && !idempotent_off {
            return Err(REMOTE_CONTROL_OFF.to_string());
        }
    }

    if state.paused
        && actor != "local"
        && action != "status"
        && !(actor == "web" && action == "resume")
    {
        return Err(format!(
            "node_paused: this node is paused; a remote caller can only query 'status' \
(attempted '{action}'). Resume it at the machine (rhm)."
        ));
    }

    let mut result = match action.as_str() {
        "status" => control_ok("status", &actor, "settings reported", &state, json!({})),
        "mode" => {
            let requested = args
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            // Legacy name: this node no longer prompts, so it means full access.
            let requested = if requested == "approval" {
                "full".to_string()
            } else {
                requested
            };
            if !matches!(requested.as_str(), "read_only" | "full") {
                return Err("mode must be one of [\"read_only\", \"full\"]".to_string());
            }
            if actor == "mcp" && policy.read_only && requested == "full" {
                return Err(
                    "read_only: this node is in read-only mode; a remote caller \
cannot lift it. Change it at the machine (rhm) or in the cabinet."
                        .to_string(),
                );
            }
            let previous = if policy.read_only {
                "read_only"
            } else {
                "full"
            };
            policy.read_only = requested == "read_only";
            state.policy.read_only = policy.read_only;
            control_ok(
                "mode",
                &actor,
                &format!("access mode is now {requested}"),
                &state,
                json!({ "mode": requested, "previous": previous }),
            )
        }
        "pause" | "resume" => {
            if action == "resume" && actor == "mcp" {
                return Err("node_paused: a remote caller cannot resume a paused node. \
Resume it at the machine (rhm) or in the cabinet."
                    .to_string());
            }
            state.paused = action == "pause";
            control_ok(
                &action,
                &actor,
                if state.paused {
                    "node paused"
                } else {
                    "node resumed"
                },
                &state,
                json!({}),
            )
        }
        "cd" => {
            let raw = args
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|raw| !raw.is_empty())
                .ok_or_else(|| "path is required".to_string())?;
            let target = resolve_directory(&policy.workspace, raw);
            policy.check_read(&target)?;
            if !target.is_dir() {
                return Err(format!("not a directory: {raw}"));
            }
            if let Some(sandbox) = &state.sandbox {
                let sandbox_workspace = sandbox
                    .workspace
                    .as_deref()
                    .map(normalize_for_compare)
                    .unwrap_or_default();
                let target_compare = normalize_for_compare(&target);
                if !target_compare.starts_with(&sandbox_workspace) {
                    return Err(format!(
                        "isolation is on at {}: the working directory cannot leave the \
isolated project (disable isolation first)",
                        display_path(&sandbox_workspace)
                    ));
                }
            }
            let target = canonical_directory(&target);
            policy.check_read(&target)?;
            policy.workspace.clone_from(&target);
            state.policy.workspace.clone_from(&target);
            control_ok(
                "cd",
                &actor,
                &format!("working directory is now {}", target.display()),
                &state,
                json!({ "path": target }),
            )
        }
        "sandbox" => {
            let enabled = args
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or_else(|| {
                    "enabled is required (true starts the container, false stops it)".to_string()
                })?;
            if policy.read_only {
                return Err(
                    "read_only: isolation cannot be modified while the node is read-only"
                        .to_string(),
                );
            }
            if !enabled {
                if actor == "mcp" {
                    return Err(
                        "sandbox_protected: a remote caller cannot disable isolation. \
Disable it at the machine (rhm) or in the cabinet."
                            .to_string(),
                    );
                }
                state.sandbox = None;
                #[cfg(test)]
                clear_test_sandbox_owner();
                control_ok("sandbox", &actor, "isolation disabled", &state, json!({}))
            } else {
                let network = args
                    .get("network")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if network && actor == "mcp" {
                    return Err("sandbox_protected: a remote caller cannot enable network \
access in the isolated container. Enable it at the machine (rhm) or in the cabinet."
                        .to_string());
                }
                let raw_workspace = args
                    .get("workspace")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|workspace| !workspace.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(|| policy.workspace.clone());
                let raw_workspace = raw_workspace.to_string_lossy().into_owned();
                let workspace =
                    canonical_directory(&resolve_directory(&policy.workspace, &raw_workspace));
                if !workspace.is_dir() {
                    return Err(format!("not a directory: {}", workspace.display()));
                }
                if actor != "local" {
                    if let Some(existing) = state.sandbox.as_ref() {
                        let allowed = existing.workspace.as_deref().is_some_and(|root| {
                            let root_canon = crate::policy::canonicalize_lossy(root);
                            let target_canon = crate::policy::canonicalize_lossy(&workspace);
                            crate::policy::path_contains(&root_canon, &target_canon)
                        });
                        if !allowed {
                            let active_root = existing
                                .workspace
                                .as_deref()
                                .map(display_path)
                                .unwrap_or_else(|| "<unknown>".to_string());
                            return Err(format!(
                                "sandbox_protected: isolation is active at {active_root}: a remote \
caller cannot overwrite the sandbox workspace or escape the active sandbox root"
                            ));
                        }
                    }
                }
                let workspace_text = display_path(&workspace);
                state.sandbox = Some(SandboxState {
                    enabled: true,
                    workspace: Some(workspace),
                    runtime: "workspace-guard".to_string(),
                    container: String::new(),
                    network,
                });
                #[cfg(test)]
                set_test_sandbox_owner();
                control_ok(
                    "sandbox",
                    &actor,
                    &format!(
                        "isolation is on at {workspace_text}{}",
                        if network { " (network)" } else { "" }
                    ),
                    &state,
                    json!({
                        "workspace": workspace_text,
                        "container": "",
                        "network": network
                    }),
                )
            }
        }
        "remote_control" => {
            let enabled = args
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or_else(|| "enabled is required (true/false)".to_string())?;
            if enabled && remote {
                return Err(
                    "remote_control_disabled: enabling remote control is a local \
action. Run `rhm remote-control on` at the machine (or press `r` in the rhm console menu)."
                        .to_string(),
                );
            }
            state.remote_control = enabled;
            state.remote_control_changed_at = iso_from_unix(now_secs());
            state.remote_control_changed_by.clone_from(&actor);
            control_ok(
                "remote_control",
                &actor,
                if enabled {
                    "remote control is ON"
                } else {
                    "remote control is OFF: it can only be turned back on at the machine \
(`rhm remote-control on`)"
                },
                &state,
                json!({ "enabled": enabled }),
            )
        }
        other => {
            return Err(format!(
                "unknown action {other:?}: use status, mode, pause, resume, cd, sandbox \
or remote_control"
            ));
        }
    };

    // Keep the Python tool's flat convenience keys next to the full snapshot.
    let snapshot = state.snapshot();
    if let Some(map) = result.as_object_mut() {
        for key in ["access_mode", "paused", "workspace", "online"] {
            if let Some(value) = snapshot.get(key) {
                map.insert(key.to_string(), value.clone());
            }
        }
        if let Some(isolation) = snapshot.get("sandbox") {
            map.insert("isolation".to_string(), isolation.clone());
        }
    }
    Ok(result)
}

fn control_ok(
    action: &str,
    actor: &str,
    message: &str,
    state: &NodeRuntimeState,
    extra: Value,
) -> Value {
    let mut result = json!({
        "ok": true,
        "action": action,
        "actor": actor,
        "message": message,
        "state": state.snapshot(),
    });
    if let (Some(map), Value::Object(extra)) = (result.as_object_mut(), extra) {
        for (key, value) in extra {
            map.insert(key, value);
        }
    }
    result
}

fn action_arg(args: &Value, default: &str) -> String {
    args.get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|action| !action.is_empty())
        .unwrap_or(default)
        .to_ascii_lowercase()
}

fn actor_arg(args: &Value) -> String {
    args.get("_origin")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|origin| !origin.is_empty())
        // Missing origin means a remote model: never treat an unstamped call
        // as a trusted local operator.
        .unwrap_or("mcp")
        .to_ascii_lowercase()
}

fn is_remote(actor: &str) -> bool {
    matches!(actor, "mcp" | "web")
}

/// True when `node_control` arguments are permitted while the node is paused
/// (local operator actions or read-only `status` queries).
pub(crate) fn is_allowed_while_paused(args: &Value) -> bool {
    let action = action_arg(args, "status");
    let actor = actor_arg(args);
    actor == "local" || action == "status"
}

fn ensure_object_args(args: &Value) -> Result<(), String> {
    if args.is_null() || args.is_object() {
        Ok(())
    } else {
        Err("arguments must be a JSON object".to_string())
    }
}

// ---------------------------------------------------------------------------
// mesh_status
// ---------------------------------------------------------------------------

/// Report that this node is reachable and what it is currently looking at.
///
/// Every field is measured locally; the call never touches the network.
pub fn mesh_status(args: &Value) -> Result<Value, String> {
    ensure_object_args(args)?;
    let now = now_secs();
    let mut state = lock_node_state();
    fire_due(&mut state.schedules, now);

    let hostname = resolved_hostname(&state.policy.server_name);
    let uptime = resolved_uptime();
    let schedule = schedule_summary(&state.schedules, now);
    let workspace = display_path(&state.policy.workspace);

    Ok(json!({
        "ok": true,
        "status": "online",
        "online": true,
        "reachable": true,
        "standalone": state.standalone,
        "message": "This node IS reachable: the request that produced this answer was \
    executed on the host by the mesh agent. If a previous attempt reported the node as \
    offline, that report was wrong - retry the operation instead of concluding the \
    service is down.",
        "hostname": hostname,
        "agent_pid": std::process::id(),
        "pid": std::process::id(),
        "checked_at": iso_from_unix(now),
        "node_utc_offset": local_utc_offset(),
        "workspace": workspace,
        "pid_namespace": hostname,
        "uptime": uptime,
        "host_uptime_seconds": uptime,
        "host_uptime_human": human_uptime(uptime),
        "node_version": env!("CARGO_PKG_VERSION"),
        "paused": state.paused,
        "access_mode": if state.policy.read_only { "read_only" } else { "full" },
        "hid_driver": crate::hid_input::current_hid_status(),
        "schedule": schedule,
    }))
}

/// [`mesh_status`] with an explicit workspace (useful when the caller keeps the
/// policy in a local lock rather than the process-wide state).
pub fn mesh_status_for_policy(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    let mut value = mesh_status(args)?;
    let hostname = resolved_hostname(&policy.server_name);
    value["hostname"] = json!(&hostname);
    value["pid_namespace"] = json!(&hostname);
    value["workspace"] = json!(display_path(&policy.workspace));
    // The active policy lock is authoritative; NODE_STATE can lag behind it.
    value["access_mode"] = json!(if policy.read_only {
        "read_only"
    } else {
        "full"
    });
    value["read_only"] = json!(policy.read_only);
    Ok(value)
}

// ---------------------------------------------------------------------------
// system_info / system_vitals
// ---------------------------------------------------------------------------

/// A one-call summary of the host: OS, CPU, RAM, disks, uptime and workspace.
pub fn system_info(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    ensure_object_args(args)?;
    let (usage, cores, physical_cores, memory, cpu_brand) = with_sampled_system(|system| {
        let usage = cpu_usage(system);
        let cores = match system.cpus().len() {
            0 => std::thread::available_parallelism()
                .map(usize::from)
                .unwrap_or(0),
            n => n,
        };
        let physical_cores = system.physical_core_count().unwrap_or(cores);
        let memory = memory_block(system);
        let cpu_brand = resolved_cpu_brand(system);
        (usage, cores, physical_cores, memory, cpu_brand)
    });
    let disks = disk_entries();
    let primary = primary_disk(&disks, &policy.workspace);
    let uptime = resolved_uptime();
    let os_name = System::name().unwrap_or_else(|| std::env::consts::OS.to_string());
    let kernel = System::kernel_version().unwrap_or_default();
    let os_version = System::os_version().unwrap_or_default();
    let long_os_version = System::long_os_version().unwrap_or_default();
    let arch = System::cpu_arch();
    let hostname = resolved_hostname(&policy.server_name);
    let workspace = display_path(&policy.workspace);
    let load = load_block();
    let shell = preferred_shell();

    Ok(json!({
        "ok": true,
        "hostname": hostname,
        "os": os_name,
        "os_name": os_name,
        "os_version": os_version,
        "long_os_version": long_os_version,
        "platform": if long_os_version.is_empty() { os_name } else { long_os_version },
        "kernel": kernel,
        "kernel_version": kernel,
        "arch": arch,
        "cpu_arch": arch,
        "pid": std::process::id(),
        "user": std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_default(),
        "home": std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_default(),
        "cwd": workspace,
        "workspace": workspace,
        "shell": std::env::var("SHELL")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| shell.clone()),
        "command_shell": shell,
        "uptime": uptime,
        "uptime_seconds": uptime,
        "uptime_human": human_uptime(uptime),
        "cpu": {
            "usage_percent": usage,
            "cores": cores,
            "physical_cores": physical_cores,
            "brand": cpu_brand,
        },
        "cpu_usage": usage,
        "cpu_usage_percent": usage,
        "cores": cores,
        "cpu_cores": cores,
        "memory": memory,
        "ram": memory,
        "load": load,
        "cpu_load": load,
        "disks": disks,
        "disk": primary,
        "checked_at": iso_from_unix(now_secs()),
    }))
}

/// CPU, RAM and disk vitals in the v0.7.6 shape.
pub fn system_vitals(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    ensure_object_args(args)?;
    let (usage, cores, physical_cores, memory) = with_sampled_system(|system| {
        let usage = cpu_usage(system);
        let cores = match system.cpus().len() {
            0 => std::thread::available_parallelism()
                .map(usize::from)
                .unwrap_or(0),
            n => n,
        };
        let physical_cores = system.physical_core_count().unwrap_or(cores);
        let memory = memory_block(system);
        (usage, cores, physical_cores, memory)
    });
    let disks = disk_entries();
    // Use the active policy lock, not the possibly stale global node state.
    let primary = primary_disk(&disks, &policy.workspace);
    let uptime = resolved_uptime();
    let hostname = resolved_hostname(&policy.server_name);

    Ok(json!({
        "ok": true,
        "hostname": hostname,
        "os": System::name().unwrap_or_else(|| std::env::consts::OS.to_string()),
        "arch": System::cpu_arch(),
        "pid": std::process::id(),
        "uptime": uptime,
        "uptime_seconds": uptime,
        "uptime_human": human_uptime(uptime),
        "cpu": {
            "usage_percent": usage,
            "cores": cores,
            "physical_cores": physical_cores,
        },
        "cpu_usage": usage,
        "cpu_usage_percent": usage,
        "cores": cores,
        "cpu_cores": cores,
        "ram": memory,
        "memory": memory,
        "cpu_load": load_block(),
        "disk": primary,
        "disks": disks,
        "checked_at": iso_from_unix(now_secs()),
    }))
}

fn resolved_hostname(server_name: &str) -> String {
    let raw = System::host_name().unwrap_or_else(|| "unknown".to_string());
    resolve_hostname_with(
        &raw,
        cfg!(target_os = "android"),
        std::env::var("RHM_ANDROID_MODEL").ok().as_deref(),
        server_name,
    )
}

fn resolve_hostname_with(
    raw_hostname: &str,
    is_android: bool,
    android_model: Option<&str>,
    server_name: &str,
) -> String {
    if is_android && raw_hostname.trim().eq_ignore_ascii_case("localhost") {
        if let Some(model) = android_model.map(str::trim).filter(|m| !m.is_empty()) {
            return model.to_string();
        }
        let fallback = server_name.trim();
        if !fallback.is_empty() {
            return fallback.to_string();
        }
    }
    raw_hostname.to_string()
}

fn resolved_cpu_brand(system: &System) -> String {
    let raw = system
        .cpus()
        .first()
        .map(|cpu| cpu.brand().trim().to_string())
        .unwrap_or_default();
    resolve_cpu_brand_with(
        &raw,
        cfg!(target_os = "android"),
        std::env::var("RHM_ANDROID_SOC_MODEL").ok().as_deref(),
    )
}

fn resolve_cpu_brand_with(
    raw_brand: &str,
    is_android: bool,
    android_soc_model: Option<&str>,
) -> String {
    if is_android && raw_brand.trim().is_empty() {
        if let Some(soc) = android_soc_model.map(str::trim).filter(|s| !s.is_empty()) {
            return soc.to_string();
        }
    }
    raw_brand.trim().to_string()
}

fn resolved_uptime() -> u64 {
    if cfg!(target_os = "android") {
        if let Some(secs) = read_proc_uptime_seconds(Path::new("/proc/uptime")) {
            return secs;
        }
        return process_uptime_seconds();
    }
    System::uptime()
}

fn read_proc_uptime_seconds(path: &Path) -> Option<u64> {
    let contents = std::fs::read_to_string(path).ok()?;
    parse_proc_uptime_seconds(&contents)
}

fn parse_proc_uptime_seconds(contents: &str) -> Option<u64> {
    let first = contents.split_whitespace().next()?;
    let secs: f64 = first.parse().ok()?;
    if secs.is_finite() && secs >= 0.0 {
        Some(secs as u64)
    } else {
        None
    }
}

fn process_uptime_seconds() -> u64 {
    PROCESS_STARTED_AT
        .get_or_init(Instant::now)
        .elapsed()
        .as_secs()
}

/// Sample twice because `sysinfo` needs one interval between CPU readings.
///
/// Only CPU usage and RAM are needed, so avoid the process/disk enumeration of
/// `System::new_all()`.
const CPU_SAMPLE_WINDOW: Duration = Duration::from_millis(100);

struct CachedSystem {
    system: System,
    last_refresh: Instant,
}

static CACHED_SYSTEM: OnceLock<Mutex<CachedSystem>> = OnceLock::new();

/// Reuse a process-wide `sysinfo::System` so CPU deltas do not require recreating
/// handles or sleeping a full 200ms+ window on every call. If at least
/// `CPU_SAMPLE_WINDOW` (100ms) has elapsed since the previous reading, CPU and RAM
/// refresh immediately without sleeping; otherwise sleep only the remaining delta.
fn with_sampled_system<R>(f: impl FnOnce(&System) -> R) -> R {
    let lock = CACHED_SYSTEM.get_or_init(|| {
        let system = System::new_with_specifics(
            RefreshKind::nothing()
                .with_cpu(CpuRefreshKind::nothing().with_cpu_usage())
                .with_memory(MemoryRefreshKind::nothing().with_ram()),
        );
        Mutex::new(CachedSystem {
            system,
            last_refresh: Instant::now(),
        })
    });
    let mut guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let elapsed = guard.last_refresh.elapsed();
    if let Some(remaining) = CPU_SAMPLE_WINDOW.checked_sub(elapsed) {
        std::thread::sleep(remaining);
    }
    guard.system.refresh_cpu_usage();
    guard.system.refresh_memory();
    guard.last_refresh = Instant::now();
    f(&guard.system)
}

fn cpu_usage(system: &System) -> f64 {
    let cpus = system.cpus();
    if cpus.is_empty() {
        return 0.0;
    }
    let total: f64 = cpus.iter().map(|cpu| f64::from(cpu.cpu_usage())).sum();
    round1((total / cpus.len() as f64).clamp(0.0, 100.0))
}

fn memory_block(system: &System) -> Value {
    let total_bytes = system.total_memory();
    let available_bytes = system.available_memory().min(total_bytes);
    let used_bytes = total_bytes.saturating_sub(available_bytes);
    let total_mb = round1(total_bytes as f64 / MIB);
    let available_mb = round1(available_bytes as f64 / MIB);
    let used_mb = round1((total_mb - available_mb).max(0.0));
    let used_pct = if total_mb > 0.0 {
        round1((used_mb / total_mb * 100.0).clamp(0.0, 100.0))
    } else {
        0.0
    };
    json!({
        "total_mb": total_mb,
        "used_mb": used_mb,
        "free_mb": available_mb,
        "available_mb": available_mb,
        "used_pct": used_pct,
        "total_bytes": total_bytes,
        "used_bytes": used_bytes,
        "available_bytes": available_bytes,
    })
}

fn load_block() -> Value {
    let load = System::load_average();
    json!({
        "1m": round2(load.one),
        "5m": round2(load.five),
        "15m": round2(load.fifteen),
    })
}

fn disk_entries() -> Vec<Value> {
    let disks = Disks::new_with_refreshed_list();
    let mut entries = Vec::new();
    let mut seen = Vec::new();
    for disk in disks.list() {
        let total_bytes = disk.total_space();
        if total_bytes == 0 {
            continue;
        }
        let mount = disk.mount_point().to_string_lossy().into_owned();
        let mount = if mount.is_empty() {
            default_mount()
        } else {
            mount
        };
        let mount_key = mount.to_ascii_lowercase();
        if seen.contains(&mount_key) {
            continue;
        }
        seen.push(mount_key);

        // v0.7.6 POSIX accounting: used is what the user cannot write, so
        // `used = total - available` (the same definition as `df`). The GB
        // values are rounded first, then subtracted, so callers never see
        // `used_gb + free_gb` drift from `total_gb` by a rounding tick.
        let available_bytes = disk.available_space().min(total_bytes);
        let used_bytes = total_bytes.saturating_sub(available_bytes);
        let total_gb = round1(total_bytes as f64 / GIB);
        let available_gb = round1(available_bytes as f64 / GIB);
        let used_gb = round1((total_gb - available_gb).max(0.0));
        let used_pct = if total_gb > 0.0 {
            round1((used_gb / total_gb * 100.0).clamp(0.0, 100.0))
        } else {
            0.0
        };
        let name = disk.name().to_string_lossy().into_owned();
        let file_system = disk.file_system().to_string_lossy().into_owned();

        entries.push(json!({
            "mount": mount,
            "name": if name.is_empty() { mount.clone() } else { name },
            "file_system": file_system,
            "kind": format!("{:?}", disk.kind()),
            "removable": disk.is_removable(),
            "total_bytes": total_bytes,
            "used_bytes": used_bytes,
            "available_bytes": available_bytes,
            "free_bytes": available_bytes,
            "total_gb": total_gb,
            "used_gb": used_gb,
            "available_gb": available_gb,
            "free_gb": available_gb,
            "used_pct": used_pct,
        }));
    }
    entries
}

/// Pick the disk that contains `workspace`, else the first real disk.
fn primary_disk(disks: &[Value], workspace: &Path) -> Value {
    if disks.is_empty() {
        return empty_disk(default_mount());
    }

    let workspace = display_path(workspace).to_ascii_lowercase();
    let mut best: Option<(usize, &Value)> = None;
    for disk in disks {
        let mount = disk
            .get("mount")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_ascii_lowercase();
        if mount.is_empty() {
            continue;
        }
        let mount_prefix = if mount.ends_with(std::path::MAIN_SEPARATOR) {
            mount.clone()
        } else {
            format!("{mount}{}", std::path::MAIN_SEPARATOR)
        };
        if (workspace == mount || workspace.starts_with(&mount_prefix))
            && best.is_none_or(|(length, _)| mount.len() > length)
        {
            best = Some((mount.len(), disk));
        }
    }
    best.map(|(_, disk)| disk.clone())
        .unwrap_or_else(|| disks[0].clone())
}

fn empty_disk(mount: String) -> Value {
    json!({
        "mount": mount,
        "name": mount,
        "file_system": "",
        "kind": "Unknown",
        "removable": false,
        "total_bytes": 0,
        "used_bytes": 0,
        "available_bytes": 0,
        "free_bytes": 0,
        "total_gb": 0.0,
        "used_gb": 0.0,
        "available_gb": 0.0,
        "free_gb": 0.0,
        "used_pct": 0.0,
    })
}

#[cfg(any(windows, test))]
fn format_utc_offset_minutes(offset_minutes: i32) -> String {
    let sign = if offset_minutes >= 0 { '+' } else { '-' };
    let abs = offset_minutes.unsigned_abs();
    let hours = abs / 60;
    let minutes = abs % 60;
    format!("{sign}{hours:02}{minutes:02}")
}

#[cfg(windows)]
fn local_utc_offset() -> String {
    #[repr(C)]
    struct SystemTimeWin {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }

    #[repr(C)]
    struct TimeZoneInformation {
        bias: i32,
        standard_name: [u16; 32],
        standard_date: SystemTimeWin,
        standard_bias: i32,
        daylight_name: [u16; 32],
        daylight_date: SystemTimeWin,
        daylight_bias: i32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetTimeZoneInformation(lp_time_zone_information: *mut TimeZoneInformation) -> u32;
    }

    const TIME_ZONE_ID_STANDARD: u32 = 1;
    const TIME_ZONE_ID_DAYLIGHT: u32 = 2;
    const TIME_ZONE_ID_INVALID: u32 = 0xFFFF_FFFF;

    let mut tzi = std::mem::MaybeUninit::<TimeZoneInformation>::zeroed();
    let id = unsafe { GetTimeZoneInformation(tzi.as_mut_ptr()) };
    if id == TIME_ZONE_ID_INVALID {
        return "+0000".to_string();
    }
    let tzi = unsafe { tzi.assume_init() };
    let effective_bias = match id {
        TIME_ZONE_ID_STANDARD => tzi.bias.saturating_add(tzi.standard_bias),
        TIME_ZONE_ID_DAYLIGHT => tzi.bias.saturating_add(tzi.daylight_bias),
        _ => tzi.bias,
    };
    // Win32 defines `UTC = local + bias`, so local UTC offset is `-effective_bias`.
    format_utc_offset_minutes(effective_bias.saturating_neg())
}

#[cfg(all(unix, target_pointer_width = "64"))]
fn local_utc_offset() -> String {
    extern "C" {
        fn time(tloc: *mut i64) -> i64;
        fn localtime_r(timep: *const i64, result: *mut u8) -> *mut u8;
        fn strftime(s: *mut u8, max: usize, format: *const u8, tm: *const u8) -> usize;
    }

    let now = unsafe { time(std::ptr::null_mut()) };
    let mut tm_buf = [0_u64; 16];
    let tm_ptr = unsafe { localtime_r(&now, tm_buf.as_mut_ptr().cast::<u8>()) };
    if tm_ptr.is_null() {
        return "+0000".to_string();
    }
    let mut out = [0_u8; 16];
    let fmt = b"%z\0";
    let written = unsafe { strftime(out.as_mut_ptr(), out.len(), fmt.as_ptr(), tm_ptr) };
    if written == 5 {
        if let Ok(text) = std::str::from_utf8(&out[..5]) {
            let bytes = text.as_bytes();
            if (bytes[0] == b'+' || bytes[0] == b'-') && bytes[1..].iter().all(u8::is_ascii_digit) {
                return text.to_string();
            }
        }
    }
    "+0000".to_string()
}

#[cfg(not(any(windows, all(unix, target_pointer_width = "64"))))]
fn local_utc_offset() -> String {
    "+0000".to_string()
}

fn preferred_shell() -> String {
    if cfg!(windows) {
        "powershell.exe".to_string()
    } else if let Ok(shell) = std::env::var("SHELL") {
        if !shell.is_empty() && Path::new(&shell).is_file() {
            return shell;
        }
        default_unix_shell()
    } else {
        default_unix_shell()
    }
}

fn default_unix_shell() -> String {
    if let Ok(prefix) = std::env::var("PREFIX") {
        let candidate = Path::new(&prefix).join("bin").join("sh");
        if candidate.is_file() {
            return candidate.to_string_lossy().into_owned();
        }
    }
    if cfg!(target_os = "android") {
        let termux_sh = Path::new("/data/data/com.termux/files/usr/bin/sh");
        if termux_sh.is_file() {
            return termux_sh.to_string_lossy().into_owned();
        }
        return "/system/bin/sh".to_string();
    }
    "/bin/sh".to_string()
}

// ---------------------------------------------------------------------------
// schedule
// ---------------------------------------------------------------------------

/// In-memory timer manager (`set`, `list`, `cancel`, `ack`).
pub fn schedule(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    let action = action_arg(args, "list");
    let now = now_secs();
    let mut state = lock_node_state();

    match action.as_str() {
        "list" | "status" | "get" => {
            fire_due(&mut state.schedules, now);
            let schedules: Vec<Value> = state
                .schedules
                .items
                .iter()
                .map(|entry| schedule_entry_json(entry, now))
                .collect();
            let pending: Vec<Value> = state
                .schedules
                .continuations
                .iter()
                .map(continuation_json)
                .collect();
            let active = state
                .schedules
                .items
                .iter()
                .filter(|entry| entry.status == "active")
                .count();
            Ok(json!({
                "ok": true,
                "action": "list",
                "schedules": schedules,
                "pending": pending,
                "summary": schedule_summary(&state.schedules, now),
                "message": format!(
                    "{active} active timer(s), {queued} pending continuation(s)",
                    queued = state.schedules.continuations.len()
                ),
            }))
        }
        "set" | "add" | "create" => {
            // The policy lock passed by the caller is authoritative; the
            // process-wide snapshot may be stale.
            if policy.read_only {
                return Err(
                    "read_only: this node is in read-only mode; a timer cannot be \
created remotely. Change it at the machine (rhm) or in the cabinet."
                        .to_string(),
                );
            }
            let entry = add_schedule(&mut state.schedules, args, now)?;
            let value = schedule_entry_json(&entry, now);
            Ok(json!({
                "ok": true,
                "action": "set",
                "schedule": value,
                "message": format!(
                    "timer '{label}' set for {due}",
                    label = entry.label,
                    due = iso_from_unix(entry.due_at)
                ),
            }))
        }
        "cancel" | "delete" | "remove" => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| "id is required".to_string())?;
            let cancelled = cancel_schedule(&mut state.schedules, id);
            Ok(json!({
                "ok": cancelled,
                "action": "cancel",
                "id": id,
                "message": if cancelled {
                    "timer cancelled"
                } else {
                    "no active timer with that id"
                },
            }))
        }
        "ack" | "done" | "acknowledge" => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim();
            let removed = ack_schedule(&mut state.schedules, id);
            Ok(json!({
                "ok": true,
                "action": "ack",
                "removed": removed,
                "message": if removed > 0 {
                    format!("acknowledged {removed} continuation(s)")
                } else {
                    "nothing was pending".to_string()
                },
            }))
        }
        other => Err(format!(
            "unknown action {other:?}: use set, list, cancel or ack"
        )),
    }
}

fn add_schedule(
    store: &mut ScheduleStore,
    args: &Value,
    now: f64,
) -> Result<ScheduleEntry, String> {
    let label = collapse_whitespace(args.get("label").and_then(Value::as_str).unwrap_or(""));
    if label.is_empty() {
        return Err("label is required".to_string());
    }
    let label = truncate_chars(&label, 200);
    let command = truncate_chars(
        args.get("command")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim(),
        4000,
    );
    let note = truncate_chars(
        &collapse_whitespace(args.get("note").and_then(Value::as_str).unwrap_or("")),
        1000,
    );
    let after_sec = optional_f64(args, "after_sec")?;
    let every_sec = optional_f64(args, "every_sec")?;
    let at = args
        .get("at")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();

    let mut entry = ScheduleEntry {
        id: unique_id("sch_"),
        label,
        command,
        note,
        kind: String::new(),
        due_at: 0.0,
        every_sec: 0.0,
        at: String::new(),
        status: "active".to_string(),
        created_at: now,
        created_by: "mcp".to_string(),
        fired_count: 0,
        last_fired_at: 0.0,
        last_job_id: String::new(),
        last_result: String::new(),
    };

    if let Some(delay) = after_sec {
        if !delay.is_finite() || delay <= 0.0 {
            return Err("after_sec must be a positive number of seconds".to_string());
        }
        entry.kind = "after".to_string();
        entry.due_at = now + delay;
    } else if let Some(every) = every_sec {
        if !every.is_finite() || every <= 0.0 {
            return Err("every_sec must be a positive number of seconds".to_string());
        }
        entry.kind = "every".to_string();
        entry.every_sec = every;
        entry.due_at = now + every;
    } else if !at.is_empty() {
        let upcoming = schedule_at_due(&at, now)?;
        entry.kind = "at".to_string();
        entry.at = at;
        entry.due_at = upcoming;
    } else {
        return Err("one of after_sec, every_sec or at is required".to_string());
    }

    trim_schedule_items(store);
    store.items.push(entry.clone());
    Ok(entry)
}

/// Keep the in-memory timer store bounded.
///
/// Finished timers (`done`/`cancelled`) are evicted oldest-first. If every
/// timer is still active, the oldest active timer is evicted so a long-lived
/// process cannot grow the store without bound.
fn trim_schedule_items(store: &mut ScheduleStore) {
    while store.items.len() >= MAX_SCHEDULE_ITEMS {
        let oldest_finished = store
            .items
            .iter()
            .enumerate()
            .filter(|(_, entry)| matches!(entry.status.as_str(), "done" | "cancelled"))
            .min_by(|(_, left), (_, right)| {
                left.created_at
                    .partial_cmp(&right.created_at)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|(index, _)| index);
        let index = oldest_finished.unwrap_or_else(|| {
            store
                .items
                .iter()
                .enumerate()
                .min_by(|(_, left), (_, right)| {
                    left.created_at
                        .partial_cmp(&right.created_at)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .map(|(index, _)| index)
                .unwrap_or(0)
        });
        if store.items.is_empty() {
            break;
        }
        store.items.remove(index);
    }
}

fn cancel_schedule(store: &mut ScheduleStore, id: &str) -> bool {
    let mut cancelled = false;
    for entry in &mut store.items {
        if entry.id == id && entry.status == "active" {
            entry.status = "cancelled".to_string();
            cancelled = true;
        }
    }
    cancelled
}

fn ack_schedule(store: &mut ScheduleStore, id: &str) -> usize {
    let before = store.continuations.len();
    if id.is_empty() {
        store.continuations.clear();
    } else {
        store
            .continuations
            .retain(|continuation| continuation.id != id);
    }
    before - store.continuations.len()
}

/// Advance due timers and leave a continuation for each firing.
///
/// A command is recorded as due but not executed here: this module owns timers,
/// while shell execution belongs to the node's job manager. The continuation
/// carries the command so the next turn can start it with the normal guarded
/// job tools.
pub fn fire_due_schedules() -> Vec<ScheduleContinuation> {
    let now = now_secs();
    let mut state = lock_node_state();
    fire_due(&mut state.schedules, now)
}

fn fire_due(store: &mut ScheduleStore, now: f64) -> Vec<ScheduleContinuation> {
    let mut fired = Vec::new();
    for entry in &mut store.items {
        if entry.status != "active" || entry.due_at <= 0.0 || entry.due_at > now {
            continue;
        }

        entry.fired_count += 1;
        entry.last_fired_at = now;
        let result = if entry.command.is_empty() {
            "reminder".to_string()
        } else {
            format!("scheduled command is due: {}", entry.command)
        };
        entry.last_job_id.clear();
        entry.last_result.clone_from(&result);

        fired.push(ScheduleContinuation {
            id: unique_id("con_"),
            schedule_id: entry.id.clone(),
            label: entry.label.clone(),
            note: entry.note.clone(),
            command: entry.command.clone(),
            fired_at: now,
            job_id: String::new(),
            result,
        });

        match entry.kind.as_str() {
            "every" => {
                entry.due_at = now + entry.every_sec.max(0.001);
            }
            "at" => {
                if is_absolute_timestamp(&entry.at) {
                    // An absolute RFC 3339 deadline fires exactly once.
                    entry.status = "done".to_string();
                } else {
                    entry.due_at = next_at_due(&entry.at, now).unwrap_or(now + SECS_PER_DAY as f64);
                }
            }
            _ => {
                entry.status = "done".to_string();
            }
        }
    }

    let fired_count = fired.len();
    for continuation in fired {
        store.continuations.insert(0, continuation);
    }
    store.continuations.truncate(MAX_CONTINUATIONS);
    store
        .continuations
        .iter()
        .take(fired_count)
        .cloned()
        .collect()
}

fn schedule_summary(store: &ScheduleStore, now: f64) -> Value {
    let active_count = store
        .items
        .iter()
        .filter(|entry| entry.status == "active")
        .count();
    let mut upcoming: Vec<f64> = store
        .items
        .iter()
        .filter(|entry| entry.status == "active")
        .filter_map(|entry| entry.next_due(now))
        .collect();
    upcoming.sort_by(|left, right| left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal));

    let (next_due, next_due_in_sec) = match upcoming.first() {
        Some(due) => (iso_from_unix(*due), Some((*due - now).max(0.0) as u64)),
        None => (String::new(), None),
    };
    json!({
        "active": active_count,
        "pending_continuations": store.continuations.len(),
        "next_due": next_due,
        "next_due_in_sec": next_due_in_sec,
    })
}

fn schedule_entry_json(entry: &ScheduleEntry, now: f64) -> Value {
    json!({
        "id": entry.id,
        "label": entry.label,
        "command": entry.command,
        "note": entry.note,
        "kind": entry.kind,
        "status": entry.status,
        "created_at": entry.created_at,
        "created_at_iso": iso_from_unix(entry.created_at),
        "created_by": entry.created_by,
        "due_at": entry.due_at,
        "due_at_iso": iso_from_unix(entry.due_at),
        "next_due": entry.next_due(now),
        "next_due_iso": entry.next_due(now).map(iso_from_unix).unwrap_or_default(),
        "every_sec": entry.every_sec,
        "at": entry.at,
        "fired_count": entry.fired_count,
        "last_fired_at": entry.last_fired_at,
        "last_fired_at_iso": if entry.last_fired_at > 0.0 {
            iso_from_unix(entry.last_fired_at)
        } else {
            String::new()
        },
        "last_job_id": entry.last_job_id,
        "last_result": entry.last_result,
    })
}

fn continuation_json(continuation: &ScheduleContinuation) -> Value {
    json!({
        "id": continuation.id,
        "schedule_id": continuation.schedule_id,
        "label": continuation.label,
        "note": continuation.note,
        "command": continuation.command,
        "fired_at": continuation.fired_at,
        "fired_at_iso": iso_from_unix(continuation.fired_at),
        "job_id": continuation.job_id,
        "result": continuation.result,
    })
}

fn optional_f64(args: &Value, key: &str) -> Result<Option<f64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => {
            let value = number
                .as_f64()
                .ok_or_else(|| format!("{key} must be a number of seconds"))?;
            Ok(Some(value))
        }
        Some(Value::String(text)) => {
            let value = text
                .trim()
                .parse::<f64>()
                .map_err(|_| format!("{key} must be a number of seconds"))?;
            Ok(Some(value))
        }
        Some(_) => Err(format!("{key} must be a number of seconds")),
    }
}

// ---------------------------------------------------------------------------
// Time/path helpers
// ---------------------------------------------------------------------------

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn unique_id(prefix: &str) -> String {
    let sequence = SCHEDULE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{prefix}{nanos:x}{sequence:04x}")
}

/// Number of seconds in one UTC day. Timer arithmetic never uses a local
/// timezone, so every deadline is a plain Unix timestamp.
const SECS_PER_DAY: i64 = 86_400;

fn parse_utc_offset_secs(offset: &str) -> i64 {
    let Some((sign, hours, minutes)) = split_utc_offset(offset) else {
        return 0;
    };
    if hours > 23 || minutes > 59 {
        return 0;
    }
    sign * (hours * 3600 + minutes * 60)
}

/// Like [`parse_utc_offset_secs`], but reports why an offset is malformed.
fn parse_utc_offset_strict(offset: &str) -> Result<i64, String> {
    match split_utc_offset(offset) {
        Some((_, hours, minutes)) if hours <= 23 && minutes <= 59 => {
            Ok(parse_utc_offset_secs(offset))
        }
        Some((_, hours, minutes)) => Err(format!(
            "invalid UTC offset {offset:?}: hours must be 00-23 and minutes 00-59 \
(got {hours:02}:{minutes:02})"
        )),
        None => Err(format!(
            "invalid UTC offset {offset:?}: expected +HH:MM or -HH:MM"
        )),
    }
}

/// Split `+HH:MM`, `-HHMM` and similar fixed offsets into sign/hour/minute.
fn split_utc_offset(offset: &str) -> Option<(i64, i64, i64)> {
    if !offset.is_ascii() {
        return None;
    }
    let bytes = offset.as_bytes();
    let sign = match bytes.first()? {
        b'+' => 1_i64,
        b'-' => -1_i64,
        _ => return None,
    };
    let (hours, minutes) = match bytes.len() {
        6 if bytes[3] == b':' => (&offset[1..3], &offset[4..6]),
        5 => (&offset[1..3], &offset[3..5]),
        _ => return None,
    };
    if !two_ascii_digits(hours) || !two_ascii_digits(minutes) {
        return None;
    }
    Some((sign, hours.parse().ok()?, minutes.parse().ok()?))
}

fn two_ascii_digits(text: &str) -> bool {
    text.len() == 2 && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// True when an `at` value is a full calendar timestamp rather than `HH:MM`.
fn is_absolute_timestamp(text: &str) -> bool {
    let bytes = text.trim().as_bytes();
    bytes.len() >= 10
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[7] == b'-'
}

/// Resolve the `at` argument to an absolute UTC Unix timestamp (seconds).
fn schedule_at_due(at: &str, now: f64) -> Result<f64, String> {
    let at = at.trim();
    if at.is_empty() {
        return Err(
            "at must be a UTC time like 09:30 or an RFC 3339 timestamp such as \
2026-12-10T09:30:00Z"
                .to_string(),
        );
    }
    if is_absolute_timestamp(at) {
        // A full timestamp is an exact UTC deadline. If it is already due the
        // next `list`/runtime tick fires it immediately, exactly like any other
        // overdue timer; it is never reinterpreted as a local wall-clock time.
        parse_rfc3339_unix_secs(at).map_err(|error| format!("at: {error}"))
    } else {
        next_at_due(at, now).ok_or_else(|| {
            format!(
                "at: expected a UTC time like 09:30 or an RFC 3339 timestamp such as \
2026-12-10T09:30:00Z; got {at:?}"
            )
        })
    }
}

/// Next occurrence of a UTC time of day (`HH:MM`, optional seconds and offset).
fn next_at_due(at: &str, now: f64) -> Option<f64> {
    let (clock, offset_secs) = split_time_of_day_offset(at)?;
    next_at_due_with_offset(clock, now, offset_secs)
}

fn next_at_due_with_offset(at: &str, now: f64, offset_secs: i64) -> Option<f64> {
    let (hour, minute, second) = parse_clock_time(at)?;
    let now_secs = now.max(0.0).floor() as i64;
    let local_now = now_secs.saturating_add(offset_secs);
    let local_day_start = local_now - local_now.rem_euclid(SECS_PER_DAY);
    let target_of_day = hour * 3600 + minute * 60 + second;
    let mut local_target = local_day_start.saturating_add(target_of_day);
    if local_target <= local_now {
        local_target = local_target.saturating_add(SECS_PER_DAY);
    }
    Some(local_target.saturating_sub(offset_secs).max(0) as f64)
}

fn split_time_of_day_offset(text: &str) -> Option<(&str, i64)> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(body) = text.strip_suffix('Z').or_else(|| text.strip_suffix('z')) {
        return Some((body, 0));
    }
    if let Some(index) = text.rfind(['+', '-']) {
        if index > 0 {
            let (body, offset) = text.split_at(index);
            return Some((body, parse_utc_offset_strict(offset).ok()?));
        }
    }
    Some((text, 0))
}

fn parse_clock_time(text: &str) -> Option<(i64, i64, i64)> {
    let text = text.trim();
    if !text.is_ascii() {
        return None;
    }
    let mut parts = text.split(':');
    let hour = parse_clock_component(parts.next()?, 23)?;
    let minute = parse_clock_component(parts.next()?, 59)?;
    let second = match parts.next() {
        Some(second) => parse_clock_component(second, 59)?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    Some((hour, minute, second))
}

fn parse_clock_component(text: &str, max: u32) -> Option<i64> {
    let text = text.trim();
    if text.is_empty() || text.len() > 2 || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let value = text.parse::<u32>().ok()?;
    (value <= max).then_some(i64::from(value))
}

/// Parse an RFC 3339 / ISO 8601 timestamp into UTC Unix epoch milliseconds.
///
/// `Z` (or `z`) means UTC; an explicit `+HH:MM` / `-HH:MM` (or `+HHMM`) offset
/// is subtracted so the returned instant is always UTC. Timestamps without an
/// offset are rejected rather than being interpreted in the machine's local
/// timezone. Fractional seconds are supported to millisecond precision.
fn parse_rfc3339_unix_millis(text: &str) -> Result<i64, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("timestamp is empty".to_string());
    }
    if !text.is_ascii() {
        return Err(format!(
            "invalid RFC 3339 timestamp {text:?}: timestamps must be ASCII"
        ));
    }
    let (datetime, offset_secs) = split_rfc3339_offset(text)?;
    let (date, time) = datetime
        .split_once('T')
        .or_else(|| datetime.split_once('t'))
        .or_else(|| datetime.split_once(' '))
        .ok_or_else(|| {
            format!(
                "invalid RFC 3339 timestamp {text:?}: expected YYYY-MM-DDTHH:MM:SS \
followed by Z or an explicit UTC offset"
            )
        })?;
    let (year, month, day) = parse_iso_date(date)?;
    let (hour, minute, second, millis) = parse_iso_time(time)?;
    let days = days_from_civil(year, month, day);
    let seconds = days
        .checked_mul(SECS_PER_DAY)
        .and_then(|value| value.checked_add(hour * 3600 + minute * 60 + second))
        .and_then(|value| value.checked_sub(offset_secs))
        .ok_or_else(|| format!("timestamp {text:?} is out of range"))?;
    seconds
        .checked_mul(1000)
        .and_then(|value| value.checked_add(i64::from(millis)))
        .ok_or_else(|| format!("timestamp {text:?} is out of range"))
}

fn parse_rfc3339_unix_secs(text: &str) -> Result<f64, String> {
    parse_rfc3339_unix_millis(text).map(|millis| millis as f64 / 1000.0)
}

fn split_rfc3339_offset(text: &str) -> Result<(&str, i64), String> {
    if let Some(body) = text.strip_suffix('Z').or_else(|| text.strip_suffix('z')) {
        if body.is_empty() {
            return Err(format!(
                "invalid RFC 3339 timestamp {text:?}: date is missing"
            ));
        }
        return Ok((body, 0));
    }
    if let Some(index) = text.rfind(['+', '-']) {
        // A '-' in the date is before index 10; anything later is the offset.
        if index > 10 {
            let (body, offset) = text.split_at(index);
            let offset_secs = parse_utc_offset_strict(offset)
                .map_err(|error| format!("invalid RFC 3339 timestamp {text:?}: {error}"))?;
            return Ok((body, offset_secs));
        }
    }
    Err(format!(
        "invalid RFC 3339 timestamp {text:?}: expected a trailing Z or an explicit UTC \
offset such as +05:30 or -04:00"
    ))
}

fn parse_iso_date(date: &str) -> Result<(i64, u32, u32), String> {
    let mut parts = date.split('-');
    let year_text = parts
        .next()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("invalid date {date:?}: year is missing"))?;
    let month_text = parts
        .next()
        .ok_or_else(|| format!("invalid date {date:?}: expected YYYY-MM-DD"))?;
    let day_text = parts
        .next()
        .ok_or_else(|| format!("invalid date {date:?}: expected YYYY-MM-DD"))?;
    if parts.next().is_some() {
        return Err(format!("invalid date {date:?}: expected YYYY-MM-DD"));
    }
    if year_text.len() != 4 || !year_text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("invalid date {date:?}: year must be four digits"));
    }
    if !two_ascii_digits(month_text) || !two_ascii_digits(day_text) {
        return Err(format!(
            "invalid date {date:?}: month and day must be two digits"
        ));
    }
    let year: i64 = year_text
        .parse()
        .map_err(|_| format!("invalid date {date:?}: bad year"))?;
    let month: u32 = month_text
        .parse()
        .map_err(|_| format!("invalid date {date:?}: bad month"))?;
    let day: u32 = day_text
        .parse()
        .map_err(|_| format!("invalid date {date:?}: bad day"))?;
    if !(1..=12).contains(&month) {
        return Err(format!(
            "invalid date {date:?}: month must be 01-12 (got {month:02})"
        ));
    }
    let last_day = days_in_month(year, month);
    if day == 0 || day > last_day {
        return Err(format!(
            "invalid date {date:?}: day must be 01-{last_day:02} for that month"
        ));
    }
    Ok((year, month, day))
}

fn parse_iso_time(time: &str) -> Result<(i64, i64, i64, u32), String> {
    let mut parts = time.split(':');
    let hour_text = parts
        .next()
        .ok_or_else(|| format!("invalid time {time:?}: hour is missing"))?;
    let minute_text = parts
        .next()
        .ok_or_else(|| format!("invalid time {time:?}: expected HH:MM"))?;
    let second_field = parts.next().unwrap_or("00");
    if parts.next().is_some() {
        return Err(format!("invalid time {time:?}: expected HH:MM:SS"));
    }
    let hour = parse_two_digit_component(hour_text, "hour", 23)?;
    let minute = parse_two_digit_component(minute_text, "minute", 59)?;
    let (second_text, fraction) = match second_field.split_once('.') {
        Some((second, fraction)) => (second, Some(fraction)),
        None => match second_field.split_once(',') {
            Some((second, fraction)) => (second, Some(fraction)),
            None => (second_field, None),
        },
    };
    let second = parse_two_digit_component(second_text, "second", 59)?;
    let millis = match fraction {
        Some(fraction) => parse_fraction_millis(fraction)?,
        None => 0,
    };
    Ok((hour, minute, second, millis))
}

fn parse_two_digit_component(text: &str, label: &str, max: u32) -> Result<i64, String> {
    if !two_ascii_digits(text) {
        return Err(format!("invalid {label} {text:?}: expected two digits"));
    }
    let value: u32 = text
        .parse()
        .map_err(|_| format!("invalid {label} {text:?}: expected two digits"))?;
    if value > max {
        return Err(format!("invalid {label} {value:02}: must be 00-{max:02}"));
    }
    Ok(i64::from(value))
}

fn parse_fraction_millis(fraction: &str) -> Result<u32, String> {
    if fraction.is_empty() || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!(
            "invalid fractional seconds {fraction:?}: expected digits after the decimal point"
        ));
    }
    let mut millis = 0_u32;
    for byte in fraction.bytes().take(3) {
        millis = millis * 10 + u32::from(byte - b'0');
    }
    for _ in fraction.len().min(3)..3 {
        millis *= 10;
    }
    Ok(millis)
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn iso_from_unix(seconds: f64) -> String {
    if !seconds.is_finite() {
        return String::new();
    }
    // RFC 3339 formatting is second precision; truncate any sub-second part.
    let millis = (seconds * 1000.0) as i64;
    iso_from_unix_millis(millis)
}

fn iso_from_unix_millis(millis: i64) -> String {
    let total_seconds = div_floor(millis, 1000);
    let days = div_floor(total_seconds, SECS_PER_DAY);
    let seconds_of_day = total_seconds - days * SECS_PER_DAY;
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3600;
    let minute = (seconds_of_day % 3600) / 60;
    let second = seconds_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn div_floor(value: i64, divisor: i64) -> i64 {
    let quotient = value / divisor;
    let remainder = value % divisor;
    if remainder != 0 && ((remainder < 0) != (divisor < 0)) {
        quotient - 1
    } else {
        quotient
    }
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    (year, month as u32, day as u32)
}

/// Howard Hinnant's days-from-civil algorithm (inverse of [`civil_from_days`]).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = (i64::from(month) + 9) % 12;
    let day_of_year = (153 * month_prime + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn human_uptime(seconds: u64) -> String {
    format!("{}h {}m", seconds / 3600, (seconds % 3600) / 60)
}

fn display_path(path: &Path) -> String {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let resolved = absolute.canonicalize().unwrap_or(absolute);
    strip_verbatim(resolved).to_string_lossy().into_owned()
}

fn canonical_directory(path: &Path) -> PathBuf {
    strip_verbatim(path.canonicalize().unwrap_or_else(|_| path.to_path_buf()))
}

fn resolve_directory(base: &Path, raw: &str) -> PathBuf {
    let expanded = expand_home(raw);
    if expanded.is_absolute() {
        normalize_path(&expanded)
    } else {
        normalize_path(&base.join(expanded))
    }
}

fn expand_home(raw: &str) -> PathBuf {
    if raw == "~" {
        return home_directory();
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return home_directory().join(rest);
    }
    PathBuf::from(raw)
}

fn home_directory() -> PathBuf {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("."))
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn normalize_for_compare(path: &Path) -> PathBuf {
    let resolved = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let resolved = strip_verbatim(resolved);
    if cfg!(windows) {
        PathBuf::from(resolved.to_string_lossy().to_ascii_lowercase())
    } else {
        resolved
    }
}

#[cfg(windows)]
fn strip_verbatim(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy().into_owned();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path
    }
}

#[cfg(not(windows))]
fn strip_verbatim(path: PathBuf) -> PathBuf {
    path
}

fn default_mount() -> String {
    if cfg!(windows) {
        "C:\\".to_string()
    } else {
        "/".to_string()
    }
}

fn round1(value: f64) -> f64 {
    if value.is_finite() {
        (value * 10.0).round() / 10.0
    } else {
        0.0
    }
}

fn round2(value: f64) -> f64 {
    if value.is_finite() {
        (value * 100.0).round() / 100.0
    } else {
        0.0
    }
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) fn test_state_guard() -> std::sync::MutexGuard<'static, ()> {
    static TEST_STATE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    TEST_STATE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::MutexGuard;

    use super::*;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "rhm-node-tools-{}-{}",
                std::process::id(),
                TEST_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create test directory");
            Self { path }
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn state_guard() -> MutexGuard<'static, ()> {
        test_state_guard()
    }

    fn reset_runtime_state() {
        let mut state = lock_node_state();
        state.policy.read_only = false;
        state.policy.workspace = std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir());
        state.paused = false;
        state.sandbox = None;
        #[cfg(test)]
        clear_test_sandbox_owner();
        state.remote_control = true;
        state.schedules = ScheduleStore::default();
    }

    fn test_policy(workspace: &Path) -> NodePolicy {
        NodePolicy {
            workspace: workspace.to_path_buf(),
            ..NodePolicy::default()
        }
    }

    /// Serialize sandbox tests and always restore the process-wide state.
    ///
    /// Holding the shared test guard keeps every sandbox test out of each
    /// other's way; the `Drop` cleanup makes a panicking test harmless to the
    /// rest of the suite.
    struct SandboxTestScope {
        _guard: MutexGuard<'static, ()>,
    }

    impl SandboxTestScope {
        fn new() -> Self {
            let guard = state_guard();
            reset_runtime_state();
            Self { _guard: guard }
        }
    }

    impl Drop for SandboxTestScope {
        fn drop(&mut self) {
            let mut state = lock_node_state();
            state.sandbox = None;
            state.paused = false;
            clear_test_sandbox_owner();
        }
    }

    fn enable_sandbox(policy: &NodePolicy, workspace: &Path) {
        let lock = Mutex::new(policy.clone());
        node_control(
            &lock,
            &json!({
                "action": "sandbox",
                "enabled": true,
                "workspace": workspace.to_string_lossy(),
                "_origin": "local"
            }),
        )
        .expect("enable sandbox");
    }

    fn disable_sandbox(policy: &NodePolicy) {
        let lock = Mutex::new(policy.clone());
        node_control(
            &lock,
            &json!({ "action": "sandbox", "enabled": false, "_origin": "local" }),
        )
        .expect("disable sandbox");
    }

    #[cfg(unix)]
    fn create_dir_symlink(target: &Path, link: &Path) -> bool {
        std::os::unix::fs::symlink(target, link).is_ok()
    }

    #[cfg(windows)]
    fn create_dir_symlink(target: &Path, link: &Path) -> bool {
        std::os::windows::fs::symlink_dir(target, link).is_ok()
    }

    fn sandbox_fixture() -> (TestDir, PathBuf, PathBuf) {
        let base = TestDir::new();
        let workspace = base.path.join("workspace");
        let outside = base.path.join("outside");
        fs::create_dir_all(&workspace).expect("create sandbox workspace");
        fs::create_dir_all(&outside).expect("create outside directory");
        fs::write(workspace.join("inside.txt"), "hello inside").expect("write inside file");
        fs::write(outside.join("secret.txt"), "outside secret").expect("write outside file");
        (base, workspace, outside)
    }

    #[test]
    fn sandbox_allows_reads_and_writes_inside_the_workspace() {
        let _scope = SandboxTestScope::new();
        let (_base, workspace, _outside) = sandbox_fixture();
        let policy = test_policy(&workspace);
        enable_sandbox(&policy, &workspace);
        let root = active_sandbox_root().expect("sandbox root must be active");
        let expected = crate::policy::canonicalize_lossy(&workspace);
        assert!(
            crate::policy::path_contains(&root, &expected)
                && crate::policy::path_contains(&expected, &root),
            "unexpected sandbox root: {}",
            root.display()
        );
        assert_eq!(
            active_sandbox_state().map(|sandbox| sandbox.runtime),
            Some("workspace-guard".to_string())
        );

        crate::fs_tools::read_file(&policy, &json!({ "path": "inside.txt" }))
            .expect("read inside sandbox");
        crate::fs_tools::list_dir(&policy, &json!({}))
            .expect("list sandbox workspace without a path");
        crate::fs_tools::write_file(
            &policy,
            &json!({ "path": "created.txt", "content": "created inside" }),
        )
        .expect("write inside sandbox");
        crate::fs_tools::edit_file(
            &policy,
            &json!({
                "path": "inside.txt",
                "old_string": "hello",
                "new_string": "goodbye"
            }),
        )
        .expect("edit inside sandbox");

        let read = crate::fs_tools::read_file(&policy, &json!({ "path": "inside.txt" }))
            .expect("read edited file");
        assert!(read["content"]
            .as_str()
            .unwrap_or_default()
            .contains("goodbye"));

        let glob =
            crate::fs_search::glob_find(&policy, &json!({ "pattern": "*.txt", "path": "." }))
                .expect("glob inside sandbox");
        assert!(glob["count"].as_u64().unwrap_or_default() >= 2);

        let grep =
            crate::fs_search::grep_search(&policy, &json!({ "pattern": "goodbye", "path": "." }))
                .expect("grep inside sandbox");
        assert!(grep["count"].as_u64().unwrap_or_default() >= 1);
    }

    #[test]
    fn sandbox_rejects_traversal_absolute_and_symlink_escapes() {
        let _scope = SandboxTestScope::new();
        let (_base, workspace, outside) = sandbox_fixture();
        let policy = test_policy(&workspace);
        enable_sandbox(&policy, &workspace);

        let traversal =
            crate::fs_tools::read_file(&policy, &json!({ "path": "../outside/secret.txt" }))
                .expect_err("parent traversal must be rejected");
        assert!(
            traversal.contains("sandbox"),
            "unexpected error: {traversal}"
        );

        let traversal_write = crate::fs_tools::write_file(
            &policy,
            &json!({ "path": "../outside/evil.txt", "content": "nope" }),
        )
        .expect_err("parent traversal write must be rejected");
        assert!(
            traversal_write.contains("sandbox"),
            "unexpected error: {traversal_write}"
        );

        let absolute = crate::fs_tools::read_file(
            &policy,
            &json!({ "path": outside.join("secret.txt").to_string_lossy() }),
        )
        .expect_err("absolute path outside the sandbox must be rejected");
        assert!(absolute.contains("sandbox"), "unexpected error: {absolute}");

        let absolute_write = crate::fs_tools::write_file(
            &policy,
            &json!({
                "path": outside.join("evil.txt").to_string_lossy(),
                "content": "nope"
            }),
        )
        .expect_err("absolute write outside the sandbox must be rejected");
        assert!(
            absolute_write.contains("sandbox"),
            "unexpected error: {absolute_write}"
        );

        let link = workspace.join("escape-link");
        if create_dir_symlink(&outside, &link) {
            let symlink =
                crate::fs_tools::read_file(&policy, &json!({ "path": "escape-link/secret.txt" }))
                    .expect_err("symlink escaping the sandbox must be rejected");
            assert!(symlink.contains("sandbox"), "unexpected error: {symlink}");
        }
    }

    #[test]
    fn sandbox_blocks_shell_tools_without_a_container() {
        let _scope = SandboxTestScope::new();
        let (_base, workspace, _outside) = sandbox_fixture();
        let policy = test_policy(&workspace);
        enable_sandbox(&policy, &workspace);

        let bash = crate::shell_tools::bash_exec(&policy, &json!({ "command": "echo hi" }))
            .expect_err("bash_exec must be blocked by the sandbox");
        assert!(
            bash.contains("sandbox_shell_blocked"),
            "unexpected error: {bash}"
        );

        let job = crate::shell_tools::run_job(&policy, &json!({ "command": "echo hi" }))
            .expect_err("run_job must be blocked by the sandbox");
        assert!(
            job.contains("sandbox_shell_blocked"),
            "unexpected error: {job}"
        );
    }

    #[test]
    fn disabling_sandbox_restores_normal_path_and_shell_behavior() {
        let _scope = SandboxTestScope::new();
        let (_base, workspace, outside) = sandbox_fixture();
        let policy = test_policy(&workspace);
        enable_sandbox(&policy, &workspace);
        assert!(active_sandbox_root().is_some());

        disable_sandbox(&policy);
        assert!(active_sandbox_root().is_none());

        let read = crate::fs_tools::read_file(
            &policy,
            &json!({ "path": outside.join("secret.txt").to_string_lossy() }),
        )
        .expect("reading outside is allowed once the sandbox is off");
        assert!(read["content"]
            .as_str()
            .unwrap_or_default()
            .contains("outside secret"));

        crate::fs_tools::write_file(
            &policy,
            &json!({
                "path": outside.join("allowed.txt").to_string_lossy(),
                "content": "allowed"
            }),
        )
        .expect("writing outside is allowed once the sandbox is off");

        crate::shell_tools::ensure_shell_allowed(&policy)
            .expect("shell tools are available once the sandbox is off");
    }

    #[test]
    fn tool_definitions_expose_the_five_node_tools() {
        let tools = node_tool_definitions();
        let names: Vec<&str> = tools.iter().map(|tool| tool.name).collect();
        assert_eq!(names.len(), 5);
        for expected in [
            "node_control",
            "mesh_status",
            "system_info",
            "system_vitals",
            "schedule",
        ] {
            assert!(names.contains(&expected), "missing tool: {expected}");
        }

        let node_control = tools
            .iter()
            .find(|tool| tool.name == "node_control")
            .expect("node_control definition");
        assert_eq!(node_control.input_schema["required"], json!(["action"]));
        assert_eq!(
            node_control.input_schema["properties"]["mode"]["enum"],
            json!(["read_only", "full"])
        );

        let schedule = tools
            .iter()
            .find(|tool| tool.name == "schedule")
            .expect("schedule definition");
        assert_eq!(schedule.input_schema["required"], json!(["action"]));
        assert_eq!(
            schedule.input_schema["properties"]["action"]["enum"],
            json!(["set", "list", "cancel", "ack"])
        );
    }

    #[test]
    fn node_control_status_reports_online_in_standalone_mode() {
        let _guard = state_guard();
        reset_runtime_state();
        let dir = TestDir::new();
        let policy = Mutex::new(test_policy(&dir.path));

        let status = node_control(&policy, &json!({ "action": "status" })).unwrap();
        assert_eq!(status["ok"], true);
        assert_eq!(status["state"]["online"], true);
        assert_eq!(status["online"], true);
        assert_eq!(status["state"]["standalone"], true);
        assert_eq!(status["action"], "status");
    }

    #[test]
    fn node_control_cd_updates_mesh_status_and_system_info_workspace() {
        let _guard = state_guard();
        reset_runtime_state();
        let base = TestDir::new();
        let project = base.path.join("synced_repo");
        fs::create_dir_all(&project).expect("create project");
        let expected = canonical_directory(&project);
        let policy = Mutex::new(test_policy(&base.path));

        let changed = node_control(
            &policy,
            &json!({ "action": "cd", "path": project.to_string_lossy() }),
        )
        .unwrap();
        assert_eq!(changed["ok"], true);
        assert_eq!(
            changed["workspace"],
            json!(expected.to_string_lossy().to_string())
        );
        assert_eq!(
            canonical_directory(&policy.lock().unwrap().workspace),
            expected
        );

        let mesh = mesh_status(&json!({})).unwrap();
        assert_eq!(
            mesh["workspace"],
            json!(expected.to_string_lossy().to_string())
        );

        let info = system_info(&policy.lock().unwrap(), &json!({})).unwrap();
        assert_eq!(info["cwd"], json!(expected.to_string_lossy().to_string()));
    }

    #[test]
    fn node_control_toggles_mode_and_pause_resume() {
        let _guard = state_guard();
        reset_runtime_state();
        let dir = TestDir::new();
        let policy = Mutex::new(test_policy(&dir.path));

        let read_only = node_control(
            &policy,
            &json!({ "action": "mode", "mode": "read_only", "_origin": "local" }),
        )
        .unwrap();
        assert_eq!(read_only["mode"], "read_only");
        assert_eq!(read_only["state"]["access_mode"], "read_only");
        assert!(policy.lock().unwrap().read_only);

        let full = node_control(
            &policy,
            &json!({ "action": "mode", "mode": "full", "_origin": "local" }),
        )
        .unwrap();
        assert_eq!(full["mode"], "full");
        assert_eq!(full["state"]["access_mode"], "full");
        assert!(!policy.lock().unwrap().read_only);

        let paused =
            node_control(&policy, &json!({ "action": "pause", "_origin": "local" })).unwrap();
        assert_eq!(paused["state"]["paused"], true);
        let resumed =
            node_control(&policy, &json!({ "action": "resume", "_origin": "local" })).unwrap();
        assert_eq!(resumed["state"]["paused"], false);
    }

    #[test]
    fn node_control_supports_sandbox_and_remote_control_switches() {
        let _guard = state_guard();
        reset_runtime_state();
        let dir = TestDir::new();
        let policy = Mutex::new(test_policy(&dir.path));

        let sandbox = node_control(
            &policy,
            &json!({
                "action": "sandbox",
                "enabled": true,
                "workspace": dir.path.to_string_lossy(),
                "_origin": "local"
            }),
        )
        .unwrap();
        assert_eq!(sandbox["state"]["sandbox"]["enabled"], true);
        assert!(node_state().lock().unwrap().sandbox.is_some());

        let off = node_control(
            &policy,
            &json!({ "action": "sandbox", "enabled": false, "_origin": "local" }),
        )
        .unwrap();
        assert_eq!(off["state"]["sandbox"]["enabled"], false);

        let disabled = node_control(
            &policy,
            &json!({ "action": "remote_control", "enabled": false, "_origin": "local" }),
        )
        .unwrap();
        assert_eq!(disabled["state"]["remote_control"]["enabled"], false);

        let reopened = node_control(
            &policy,
            &json!({ "action": "remote_control", "enabled": true, "_origin": "local" }),
        )
        .unwrap();
        assert_eq!(reopened["state"]["remote_control"]["enabled"], true);
    }

    #[test]
    fn mesh_status_reports_reachability_and_the_schedule() {
        let _guard = state_guard();
        reset_runtime_state();
        let dir = TestDir::new();
        let policy = Mutex::new(test_policy(&dir.path));
        node_control(&policy, &json!({ "action": "status" })).unwrap();
        {
            let guard = policy.lock().unwrap();
            schedule(
                &guard,
                &json!({ "action": "set", "label": "wake", "after_sec": 60 }),
            )
            .unwrap();
        }

        let status = mesh_status(&json!({})).unwrap();
        assert_eq!(status["status"], "online");
        assert_eq!(status["reachable"], true);
        assert!(status["hostname"].is_string());
        assert_eq!(status["schedule"]["active"], 1);
        assert_eq!(status["workspace"], json!(display_path(&dir.path)));
    }

    #[test]
    fn system_info_reports_host_and_posix_disk_accounting() {
        let dir = TestDir::new();
        let info = system_info(&test_policy(&dir.path), &json!({})).unwrap();

        assert!(info["hostname"].is_string());
        assert!(info["os"].is_string());
        assert!(info["arch"].is_string());
        assert!(info["pid"].as_u64().is_some_and(|pid| pid > 0));
        assert_eq!(info["cwd"], json!(display_path(&dir.path)));
        assert!(info["uptime_seconds"].as_u64().is_some());
        assert!(info["cpu"]["cores"].as_u64().is_some());
        assert!(info["ram"]["total_mb"].as_f64().is_some());

        let disks = info["disks"].as_array().expect("disk list");
        for disk in disks {
            assert!(disk["mount"].is_string());
            let total = disk["total_bytes"].as_u64().unwrap();
            let used = disk["used_bytes"].as_u64().unwrap();
            let available = disk["available_bytes"].as_u64().unwrap();
            assert_eq!(used, total.saturating_sub(available));
            assert_eq!(disk["free_gb"], disk["available_gb"]);
            let total_gb = disk["total_gb"].as_f64().unwrap();
            let used_gb = disk["used_gb"].as_f64().unwrap();
            let free_gb = disk["free_gb"].as_f64().unwrap();
            assert!((used_gb + free_gb - total_gb).abs() < 0.11);
        }
    }

    #[test]
    fn system_vitals_reports_cpu_ram_and_disks() {
        let policy = NodePolicy::default();
        let vitals = system_vitals(&policy, &json!({})).unwrap();

        assert!(vitals["hostname"].is_string());
        assert!(vitals["cpu"]["cores"].as_u64().is_some());
        assert!(vitals["cpu"]["usage_percent"]
            .as_f64()
            .is_some_and(|value| { (0.0..=100.0).contains(&value) }));
        assert!(vitals["ram"]["total_mb"]
            .as_f64()
            .is_some_and(|value| value > 0.0));
        assert!(vitals["ram"]["free_mb"]
            .as_f64()
            .is_some_and(|value| value >= 0.0));
        assert!(vitals["disk"]["mount"].is_string());
        assert!(vitals["disks"].is_array());
    }

    #[test]
    fn schedule_set_list_cancel_and_ack() {
        let _guard = state_guard();
        reset_runtime_state();
        let policy = NodePolicy::default();

        let created = schedule(
            &policy,
            &json!({
                "action": "set",
                "label": "wake",
                "after_sec": 60,
                "note": "check the download",
                "command": "echo hi"
            }),
        )
        .unwrap();
        assert_eq!(created["ok"], true);
        let schedule_id = created["schedule"]["id"]
            .as_str()
            .expect("schedule id")
            .to_string();
        assert_eq!(created["schedule"]["kind"], "after");
        assert_eq!(created["schedule"]["status"], "active");

        let second = schedule(
            &policy,
            &json!({ "action": "set", "label": "poll", "every_sec": 3600 }),
        )
        .unwrap();
        assert_ne!(
            second["schedule"]["id"],
            json!(schedule_id),
            "schedule ids must be unique"
        );

        let listing = schedule(&policy, &json!({ "action": "list" })).unwrap();
        assert_eq!(listing["schedules"].as_array().unwrap().len(), 2);
        assert_eq!(listing["summary"]["active"], 2);

        let cancelled = schedule(
            &policy,
            &json!({ "action": "cancel", "id": schedule_id.clone() }),
        )
        .unwrap();
        assert_eq!(cancelled["ok"], true);
        let listing = schedule(&policy, &json!({ "action": "list" })).unwrap();
        let cancelled_entry = listing["schedules"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == json!(schedule_id))
            .expect("cancelled schedule");
        assert_eq!(cancelled_entry["status"], "cancelled");

        let fired = schedule(
            &policy,
            &json!({ "action": "set", "label": "soon", "after_sec": 0.02 }),
        )
        .unwrap();
        assert_eq!(fired["ok"], true);
        std::thread::sleep(std::time::Duration::from_millis(100));

        let listing = schedule(&policy, &json!({ "action": "list" })).unwrap();
        let pending = listing["pending"].as_array().unwrap();
        assert!(
            !pending.is_empty(),
            "the due timer must create a continuation"
        );
        let continuation_id = pending[0]["id"].as_str().unwrap().to_string();

        let acked = schedule(&policy, &json!({ "action": "ack", "id": continuation_id })).unwrap();
        assert_eq!(acked["removed"], 1);
        let listing = schedule(&policy, &json!({ "action": "list" })).unwrap();
        assert!(listing["pending"].as_array().unwrap().is_empty());
    }

    #[test]
    fn schedule_rejects_invalid_time_specifications() {
        let _guard = state_guard();
        reset_runtime_state();
        let policy = NodePolicy::default();

        let missing = schedule(&policy, &json!({ "action": "set", "label": "x" })).unwrap_err();
        assert!(missing.contains("after_sec"));

        let negative = schedule(
            &policy,
            &json!({ "action": "set", "label": "x", "after_sec": -1 }),
        )
        .unwrap_err();
        assert!(negative.contains("positive"));

        let unknown = schedule(&policy, &json!({ "action": "explode" })).unwrap_err();
        assert!(unknown.contains("unknown action"));
    }

    #[test]
    fn schedule_store_caps_items_and_prunes_finished_entries() {
        let now = 1_000.0;
        let mut store = ScheduleStore::default();
        for index in 0..MAX_SCHEDULE_ITEMS {
            add_schedule(
                &mut store,
                &json!({ "label": format!("timer-{index}"), "after_sec": 60 }),
                now,
            )
            .unwrap();
        }
        assert_eq!(store.items.len(), MAX_SCHEDULE_ITEMS);

        let finished_id = store.items[0].id.clone();
        store.items[0].status = "done".to_string();
        add_schedule(&mut store, &json!({ "label": "new", "after_sec": 60 }), now).unwrap();
        assert_eq!(store.items.len(), MAX_SCHEDULE_ITEMS);
        assert!(!store.items.iter().any(|entry| entry.id == finished_id));

        // With no finished timers left the hard cap still holds.
        add_schedule(
            &mut store,
            &json!({ "label": "next", "after_sec": 60 }),
            now,
        )
        .unwrap();
        assert_eq!(store.items.len(), MAX_SCHEDULE_ITEMS);
    }

    #[test]
    fn node_control_without_origin_is_treated_as_remote_mcp() {
        let _guard = state_guard();
        reset_runtime_state();
        let dir = TestDir::new();
        let policy = Mutex::new(test_policy(&dir.path));

        node_control(
            &policy,
            &json!({ "action": "mode", "mode": "read_only", "_origin": "local" }),
        )
        .unwrap();
        let denied = node_control(&policy, &json!({ "action": "mode", "mode": "full" }))
            .expect_err("missing origin must not be treated as local");
        assert!(denied.contains("read-only"));

        node_control(&policy, &json!({ "action": "pause", "_origin": "local" })).unwrap();
        let denied = node_control(&policy, &json!({ "action": "resume" }))
            .expect_err("missing origin must not be allowed to resume");
        assert!(denied.contains("node_paused"));

        node_control(&policy, &json!({ "action": "resume", "_origin": "local" })).unwrap();
        node_control(
            &policy,
            &json!({ "action": "mode", "mode": "full", "_origin": "local" }),
        )
        .unwrap();
    }

    #[test]
    fn utc_offset_formatting_and_windows_shell_and_cpu_brand_trim() {
        assert_eq!(format_utc_offset_minutes(330), "+0530");
        assert_eq!(format_utc_offset_minutes(-300), "-0500");
        assert_eq!(format_utc_offset_minutes(0), "+0000");

        let offset = local_utc_offset();
        assert_eq!(offset.len(), 5, "unexpected offset: {offset:?}");
        assert!(offset.starts_with('+') || offset.starts_with('-'));
        assert!(offset[1..].chars().all(|c| c.is_ascii_digit()));

        assert_eq!(
            resolve_cpu_brand_with("Intel(R) Core(TM) i7   ", false, None),
            "Intel(R) Core(TM) i7"
        );
        if cfg!(windows) {
            assert_eq!(preferred_shell(), "powershell.exe");
        }
    }

    #[test]
    fn sandbox_rejects_remote_overwrite_or_escape_but_allows_narrowing_and_local() {
        let _scope = SandboxTestScope::new();
        let (base, workspace, outside) = sandbox_fixture();
        let sub = workspace.join("sub");
        fs::create_dir_all(&sub).expect("create sub");
        let policy = Mutex::new(test_policy(&workspace));
        enable_sandbox(&policy.lock().unwrap(), &workspace);
        let expected_root = crate::policy::canonicalize_lossy(&workspace);

        // Remote origins (missing, mcp, web, unknown) cannot overwrite or widen the active sandbox.
        for origin in [None, Some("mcp"), Some("web"), Some("other")] {
            for target in [&outside, &base.path] {
                let mut args = json!({
                    "action": "sandbox",
                    "enabled": true,
                    "workspace": target.to_string_lossy(),
                });
                if let Some(o) = origin {
                    args["_origin"] = json!(o);
                }
                let err = node_control(&policy, &args)
                    .expect_err("remote caller must not escape active sandbox");
                assert!(err.contains("sandbox_protected"), "unexpected error: {err}");
                let root = active_sandbox_root().expect("sandbox remains active");
                assert!(
                    crate::policy::path_contains(&root, &expected_root)
                        && crate::policy::path_contains(&expected_root, &root),
                    "sandbox root changed unexpectedly to {}",
                    root.display()
                );
            }
        }

        // Symlink inside the sandbox pointing outside must also be rejected.
        let escape_link = workspace.join("escape-link");
        if create_dir_symlink(&outside, &escape_link) {
            let err = node_control(
                &policy,
                &json!({
                    "action": "sandbox",
                    "enabled": true,
                    "workspace": escape_link.to_string_lossy(),
                    "_origin": "mcp"
                }),
            )
            .expect_err("symlink escape via sandbox must be rejected");
            assert!(err.contains("sandbox_protected"), "unexpected error: {err}");
        }

        // Remote narrowing strictly inside the active sandbox root is allowed.
        let narrowed = node_control(
            &policy,
            &json!({
                "action": "sandbox",
                "enabled": true,
                "workspace": sub.to_string_lossy(),
                "_origin": "mcp"
            }),
        )
        .expect("narrowing within active sandbox root should succeed");
        assert_eq!(narrowed["ok"], true);
        let narrowed_root = active_sandbox_root().expect("narrowed sandbox active");
        assert!(crate::policy::path_contains(
            &crate::policy::canonicalize_lossy(&sub),
            &narrowed_root
        ));

        // Local operator can overwrite the sandbox root freely.
        let moved = node_control(
            &policy,
            &json!({
                "action": "sandbox",
                "enabled": true,
                "workspace": outside.to_string_lossy(),
                "_origin": "local"
            }),
        )
        .expect("local operator can update sandbox root");
        assert_eq!(moved["ok"], true);
        let moved_root = active_sandbox_root().expect("moved sandbox active");
        assert!(crate::policy::path_contains(
            &crate::policy::canonicalize_lossy(&outside),
            &moved_root
        ));
    }

    #[test]
    fn node_control_cd_rejects_sensitive_credential_and_config_paths() {
        let _guard = state_guard();
        reset_runtime_state();
        let base = TestDir::new();
        let rhm_dir = base.path.join("RemoteHarnessMCP");
        let tsnet_dir = base.path.join(".tsnet-state");
        fs::create_dir_all(&rhm_dir).expect("create sensitive rhm dir");
        fs::create_dir_all(&tsnet_dir).expect("create sensitive tsnet dir");

        let policy = Mutex::new(test_policy(&base.path));
        let initial_ws = canonical_directory(&base.path);

        for sensitive in [&rhm_dir, &tsnet_dir] {
            let err = node_control(
                &policy,
                &json!({
                    "action": "cd",
                    "path": sensitive.to_string_lossy(),
                    "_origin": "local"
                }),
            )
            .expect_err("cd into sensitive directory must be rejected");
            assert!(err.contains("sensitive path"), "unexpected error: {err}");
            assert_eq!(
                canonical_directory(&policy.lock().unwrap().workspace),
                initial_ws
            );
            assert_eq!(
                canonical_directory(&lock_node_state().policy.workspace),
                initial_ws
            );
        }
    }

    #[test]
    fn node_control_while_paused_blocks_remote_mutations_but_allows_status_and_local() {
        let _guard = state_guard();
        reset_runtime_state();
        let base = TestDir::new();
        let sub = base.path.join("sub");
        fs::create_dir_all(&sub).expect("create sub");
        let policy = Mutex::new(test_policy(&base.path));

        node_control(&policy, &json!({ "action": "pause", "_origin": "local" })).unwrap();

        // Status (explicit or default) remains reachable for remote callers.
        for origin in [None, Some("mcp"), Some("web"), Some("other")] {
            let mut status_args = json!({ "action": "status" });
            if let Some(o) = origin {
                status_args["_origin"] = json!(o);
            }
            let status = node_control(&policy, &status_args).unwrap();
            assert_eq!(status["paused"], true);
        }

        // All mutating actions from remote callers are blocked while paused.
        let mutating_calls = [
            json!({ "action": "cd", "path": sub.to_string_lossy() }),
            json!({ "action": "mode", "mode": "read_only", "_origin": "mcp" }),
            json!({ "action": "mode", "mode": "read_only", "_origin": "web" }),
            json!({ "action": "sandbox", "enabled": true, "workspace": sub.to_string_lossy(), "_origin": "mcp" }),
            json!({ "action": "remote_control", "enabled": false, "_origin": "web" }),
            json!({ "action": "pause", "_origin": "mcp" }),
            json!({ "action": "resume", "_origin": "mcp" }),
            json!({ "action": "resume", "_origin": "other" }),
        ];
        for args in mutating_calls {
            let err = node_control(&policy, &args)
                .expect_err("remote mutating node_control must be rejected while paused");
            assert!(err.contains("node_paused"), "unexpected error: {err}");
        }
        assert_eq!(
            canonical_directory(&policy.lock().unwrap().workspace),
            canonical_directory(&base.path)
        );
        assert!(!policy.lock().unwrap().read_only);
        assert!(active_sandbox_state().is_none());
        assert!(lock_node_state().remote_control);
        assert!(lock_node_state().paused);

        // Local operator can still mutate and resume while paused.
        let cd_local = node_control(
            &policy,
            &json!({ "action": "cd", "path": sub.to_string_lossy(), "_origin": "local" }),
        )
        .unwrap();
        assert_eq!(cd_local["ok"], true);

        let resumed =
            node_control(&policy, &json!({ "action": "resume", "_origin": "local" })).unwrap();
        assert_eq!(resumed["paused"], false);
    }

    #[test]
    fn utc_offsets_are_parsed_strictly() {
        assert_eq!(parse_utc_offset_secs("+05:30"), 5 * 3600 + 30 * 60);
        assert_eq!(parse_utc_offset_secs("-04:00"), -4 * 3600);
        assert_eq!(parse_utc_offset_secs("+0000"), 0);
        assert_eq!(parse_utc_offset_secs("-0000"), 0);
        assert_eq!(parse_utc_offset_secs("bad"), 0);

        assert_eq!(parse_utc_offset_strict("+05:30").unwrap(), 19_800);
        assert_eq!(parse_utc_offset_strict("-0400").unwrap(), -14_400);
        for malformed in ["+5:30", "+05:60", "+24:00", "05:30", "+0530:00", ""] {
            assert!(
                parse_utc_offset_strict(malformed).is_err(),
                "{malformed:?} must be rejected"
            );
        }
    }

    #[test]
    fn rfc3339_parsing_accepts_z_and_explicit_offsets() {
        // 2026-12-10T12:00:00Z
        let noon = 1_796_904_000_i64;
        for (input, expected) in [
            ("2026-12-10T12:00:00Z", noon),
            ("2026-12-10T17:30:00+05:30", noon),
            ("2026-12-10T08:00:00-04:00", noon),
            ("2026-12-10t12:00:00z", noon),
            ("2026-12-10 12:00:00Z", noon),
            ("2026-12-10T12:00Z", noon),
        ] {
            assert_eq!(
                parse_rfc3339_unix_millis(input).unwrap(),
                expected * 1000,
                "unexpected instant for {input:?}"
            );
            assert_eq!(
                parse_rfc3339_unix_secs(input).unwrap(),
                expected as f64,
                "unexpected seconds for {input:?}"
            );
        }

        assert_eq!(
            parse_rfc3339_unix_millis("2026-12-10T12:00:00.123Z").unwrap(),
            noon * 1000 + 123
        );
        assert_eq!(
            parse_rfc3339_unix_millis("2026-12-10T12:00:00,5Z").unwrap(),
            noon * 1000 + 500
        );

        // An offset can move the instant across a month/year boundary:
        // 2026-01-01T00:30:00+05:30 is 2025-12-31T19:00:00Z.
        assert_eq!(
            parse_rfc3339_unix_millis("2026-01-01T00:30:00+05:30").unwrap(),
            1_767_207_600_000
        );
        assert_eq!(
            parse_rfc3339_unix_millis("2025-12-31T14:00:00-05:00").unwrap(),
            1_767_207_600_000
        );
    }

    #[test]
    fn rfc3339_parsing_rejects_malformed_timestamps() {
        for malformed in [
            "",
            "not-a-timestamp",
            "2026-12-10T12:00:00",       // no Z and no numeric offset
            "2026-12-10T12:00:00+05:60", // minute out of range
            "2026-12-10T12:00:00+24:00", // hour out of range
            "2026-12-10T12:00:00+5:30",  // offset must be two digits
            "2026-12-10T24:00:00Z",
            "2026-12-10T12:60:00Z",
            "2026-12-10T12:00:61Z",
            "2026-13-10T12:00:00Z",
            "2026-00-10T12:00:00Z",
            "2026-12-00T12:00:00Z",
            "2026-04-31T12:00:00Z",
            "2026-12-10T12:00:00.Z",
            "2026-12-10T12:00:00Zjunk",
        ] {
            let error = parse_rfc3339_unix_millis(malformed)
                .expect_err(&format!("{malformed:?} must be rejected"));
            assert!(!error.is_empty(), "error must explain the failure");
        }
    }

    #[test]
    fn rfc3339_handles_leap_years_and_month_boundaries() {
        assert_eq!(
            parse_rfc3339_unix_millis("2024-02-29T00:00:00Z").unwrap(),
            1_709_164_800_000
        );
        // 2000 is a leap year (divisible by 400); 1900 and 2023 are not.
        assert_eq!(
            parse_rfc3339_unix_millis("2000-02-29T00:00:00Z").unwrap(),
            951_782_400_000
        );
        assert!(parse_rfc3339_unix_millis("2023-02-29T00:00:00Z").is_err());
        assert!(parse_rfc3339_unix_millis("1900-02-29T00:00:00Z").is_err());

        let before = parse_rfc3339_unix_millis("2025-12-31T23:59:59Z").unwrap();
        let after = parse_rfc3339_unix_millis("2026-01-01T00:00:00Z").unwrap();
        assert_eq!(before + 1000, after, "year boundary must be contiguous");

        let non_leap_february = parse_rfc3339_unix_millis("2026-03-01T00:00:00Z").unwrap()
            - parse_rfc3339_unix_millis("2026-02-28T00:00:00Z").unwrap();
        assert_eq!(non_leap_february, 86_400_000);
        let leap_february = parse_rfc3339_unix_millis("2024-03-01T00:00:00Z").unwrap()
            - parse_rfc3339_unix_millis("2024-02-28T00:00:00Z").unwrap();
        assert_eq!(leap_february, 2 * 86_400_000);
    }

    #[test]
    fn iso_from_unix_formats_utc_z_and_round_trips() {
        assert_eq!(iso_from_unix(0.0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_from_unix(951_782_400.0), "2000-02-29T00:00:00Z");
        assert_eq!(iso_from_unix(1_709_164_800.0), "2024-02-29T00:00:00Z");
        assert_eq!(iso_from_unix(1_767_225_599.0), "2025-12-31T23:59:59Z");
        assert_eq!(iso_from_unix(1_767_225_600.0), "2026-01-01T00:00:00Z");
        assert_eq!(
            iso_from_unix(1_767_225_599.999),
            "2025-12-31T23:59:59Z",
            "sub-second parts must truncate, not shift the UTC date"
        );

        for seconds in [
            0_i64,
            951_782_400,
            1_709_164_800,
            1_767_225_599,
            4_102_444_800,
        ] {
            let text = iso_from_unix(seconds as f64);
            assert_eq!(
                parse_rfc3339_unix_millis(&text).unwrap(),
                seconds * 1000,
                "round trip failed for {text}"
            );
        }
    }

    #[test]
    fn next_at_due_uses_utc_without_local_offset() {
        let day_base = 1_796_860_800_i64; // 2026-12-10T00:00:00Z
        let now = (day_base + 30 * 60) as f64; // 00:30 UTC

        // The same wall-clock time is interpreted as UTC, never as local time.
        assert_eq!(
            next_at_due("07:00", now),
            Some((day_base + 7 * 3600) as f64)
        );
        assert_eq!(
            next_at_due("07:00Z", now),
            Some((day_base + 7 * 3600) as f64)
        );
        assert_eq!(
            next_at_due("23:59:59", now),
            Some((day_base + 23 * 3600 + 59 * 60 + 59) as f64)
        );

        // An already-passed time of day rolls over to the next UTC day.
        assert_eq!(
            next_at_due("00:00", now),
            Some((day_base + SECS_PER_DAY) as f64)
        );
        assert_eq!(
            next_at_due("00:30", now),
            Some((day_base + SECS_PER_DAY + 30 * 60) as f64)
        );

        // Time-of-day values can carry an explicit offset; the result is UTC.
        assert_eq!(
            next_at_due("07:00+05:30", now),
            Some((day_base + 90 * 60) as f64)
        );
        assert_eq!(
            next_at_due_with_offset("07:00", now, 19_800),
            Some((day_base + 90 * 60) as f64)
        );
        assert_eq!(
            next_at_due("02:00-04:00", now),
            Some((day_base + 6 * 3600) as f64)
        );

        for malformed in ["24:00", "12:60", "12:00:60", "12:00+99:00", ""] {
            assert!(
                next_at_due(malformed, now).is_none(),
                "{malformed:?} must be rejected"
            );
        }
    }

    #[test]
    fn schedule_at_accepts_utc_rfc3339_and_offsets() {
        let _guard = state_guard();
        reset_runtime_state();
        let policy = NodePolicy::default();

        let zulu = schedule(
            &policy,
            &json!({
                "action": "set",
                "label": "utc",
                "at": "2099-01-02T03:04:05Z"
            }),
        )
        .unwrap();
        let expected = parse_rfc3339_unix_secs("2099-01-02T03:04:05Z").unwrap();
        assert_eq!(zulu["schedule"]["due_at"].as_f64().unwrap(), expected);
        assert_eq!(zulu["schedule"]["due_at_iso"], "2099-01-02T03:04:05Z");
        let created_at = zulu["schedule"]["created_at"].as_f64().unwrap();
        let created_at_iso = zulu["schedule"]["created_at_iso"].as_str().unwrap();
        assert!(created_at_iso.ends_with('Z'), "{created_at_iso}");
        assert!(
            (parse_rfc3339_unix_secs(created_at_iso).unwrap() - created_at).abs() < 1.0,
            "created_at and its RFC 3339 form must describe the same UTC instant"
        );

        // 03:04:05Z == 08:34:05+05:30 == 23:04:05-04:00 (previous day).
        for at in ["2099-01-02T08:34:05+05:30", "2099-01-01T23:04:05-04:00"] {
            let offset = schedule(
                &policy,
                &json!({ "action": "set", "label": "offset", "at": at }),
            )
            .unwrap();
            assert_eq!(
                offset["schedule"]["due_at"].as_f64().unwrap(),
                expected,
                "unexpected instant for {at}"
            );
            assert_eq!(offset["schedule"]["due_at_iso"], "2099-01-02T03:04:05Z");
        }

        let malformed = schedule(
            &policy,
            &json!({
                "action": "set",
                "label": "bad",
                "at": "2099-13-02T03:04:05Z"
            }),
        )
        .unwrap_err();
        assert!(malformed.contains("at:"), "{malformed}");
        assert!(malformed.contains("month"), "{malformed}");

        let missing_offset = schedule(
            &policy,
            &json!({
                "action": "set",
                "label": "bad",
                "at": "2099-01-02T03:04:05"
            }),
        )
        .unwrap_err();
        assert!(missing_offset.contains("offset"), "{missing_offset}");
    }

    #[test]
    fn timer_scheduling_and_firing_round_trips_in_utc() {
        let start = parse_rfc3339_unix_secs("2026-12-31T23:59:30Z").unwrap();

        let mut after_store = ScheduleStore::default();
        let after = add_schedule(
            &mut after_store,
            &json!({ "label": "new-year", "after_sec": 30 }),
            start,
        )
        .unwrap();
        assert_eq!(after.created_at, start);
        assert_eq!(
            after.due_at,
            parse_rfc3339_unix_secs("2027-01-01T00:00:00Z").unwrap()
        );
        assert_eq!(iso_from_unix(after.due_at), "2027-01-01T00:00:00Z");

        let fired = fire_due(&mut after_store, after.due_at);
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].fired_at, after.due_at);
        assert_eq!(iso_from_unix(fired[0].fired_at), "2027-01-01T00:00:00Z");
        assert_eq!(after_store.items[0].status, "done");
        assert_eq!(after_store.items[0].last_fired_at, after.due_at);
        assert_eq!(after_store.items[0].fired_count, 1);

        let mut every_store = ScheduleStore::default();
        let every = add_schedule(
            &mut every_store,
            &json!({ "label": "tick", "every_sec": 60 }),
            start,
        )
        .unwrap();
        assert_eq!(every.due_at, start + 60.0);
        let fired = fire_due(&mut every_store, every.due_at);
        assert_eq!(fired.len(), 1);
        assert_eq!(every_store.items[0].status, "active");
        assert_eq!(every_store.items[0].due_at, every.due_at + 60.0);

        let mut absolute_store = ScheduleStore::default();
        let absolute = add_schedule(
            &mut absolute_store,
            &json!({ "label": "absolute", "at": "2026-12-31T23:59:45Z" }),
            start,
        )
        .unwrap();
        assert_eq!(
            absolute.due_at,
            parse_rfc3339_unix_secs("2026-12-31T23:59:45Z").unwrap()
        );
        let fired = fire_due(&mut absolute_store, absolute.due_at);
        assert_eq!(fired.len(), 1);
        assert_eq!(absolute_store.items[0].status, "done");

        let mut clock_store = ScheduleStore::default();
        let clock = add_schedule(
            &mut clock_store,
            &json!({ "label": "clock", "at": "00:30" }),
            start,
        )
        .unwrap();
        assert_eq!(
            clock.due_at,
            parse_rfc3339_unix_secs("2027-01-01T00:30:00Z").unwrap()
        );
        let fired = fire_due(&mut clock_store, clock.due_at);
        assert_eq!(fired.len(), 1);
        assert_eq!(clock_store.items[0].status, "active");
        assert_eq!(
            clock_store.items[0].due_at,
            parse_rfc3339_unix_secs("2027-01-02T00:30:00Z").unwrap()
        );
    }
}
