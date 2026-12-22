use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{json, Value};

use crate::desktop_input;
use crate::device_actions;
use crate::device_bridge;
use crate::device_info;
use crate::fs_index;
use crate::fs_search;
use crate::fs_tools;
use crate::git_tools;
use crate::gui_agent;
use crate::media;
use crate::node_tools;
use crate::orchestrator;
use crate::policy::NodePolicy;
use crate::protocol::{ToolAnnotations, ToolDefinition};
use crate::shares;
use crate::shell_tools;
use crate::termux_api;
use crate::updater;
use crate::win_places;

pub fn list_tools() -> Vec<ToolDefinition> {
    let mut tools = vec![
        ToolDefinition {
            name: "list_dir",
            description: "List directory entries (defaults to workspace); sensitive credential/config paths are refused.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" }
                }
            }),
        },
        ToolDefinition {
            name: "read_file",
            description: "Read numbered UTF-8 text lines from a file; sensitive credential/config paths are refused.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "start_line": { "type": "integer", "minimum": 1 },
                    "end_line": { "type": "integer", "minimum": 1 },
                    "if_none_match": {
                        "type": "string",
                        "description": "ETag from a previous read; when it matches, returns not_modified: true without content."
                    }
                },
                "required": ["path"]
            }),
        },
        ToolDefinition {
            name: "write_file",
            description: "Atomically write file; refuses .git control paths (pointer, hooks, config, config.worktree, modules/worktrees metadata) and sensitive credential paths.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" },
                    "create_dirs": { "type": "boolean" },
                    "mode": {
                        "type": ["string", "integer"],
                        "description": "Unix permission bits, as an octal string (e.g. \"0644\") or integer."
                    },
                    "lease_id": {
                        "type": "string",
                        "description": "Optional scoped write lease ID issued via orchestrator_lease (required when enforcement_mode is 'lease')."
                    }
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "edit_file",
            description: "Replace exact substring (optional expected_sha256); refuses .git control paths and sensitive credential paths.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "old_string": { "type": "string" },
                    "new_string": { "type": "string" },
                    "expected_sha256": { "type": "string" },
                    "replace_all": { "type": "boolean" },
                    "lease_id": {
                        "type": "string",
                        "description": "Optional scoped write lease ID issued via orchestrator_lease (required when enforcement_mode is 'lease')."
                    }
                },
                "required": ["path", "old_string", "new_string"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "batch_read",
            description: "Run up to 16 read-only tool calls in one call.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "ops": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": { "type": "string" },
                                "tool": { "type": "string" },
                                "args": { "type": "object" }
                            },
                            "required": ["tool"]
                        }
                    },
                    "time_budget_ms": { "type": "integer" },
                    "max_total_chars": { "type": "integer" },
                    "concurrency": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 8,
                        "description": "Number of worker threads for the batch; defaults to 4."
                    }
                },
                "required": ["ops"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "batch_edit",
            description: "Apply up to 16 edit/write ops (supports dry_run); refuses .git control and sensitive credential paths.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "ops": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": { "type": "string" },
                                "op": { "type": "string", "enum": ["edit", "write"] },
                                "path": { "type": "string" },
                                "content": { "type": "string" },
                                "old_string": { "type": "string" },
                                "new_string": { "type": "string" },
                                "expected_sha256": { "type": "string" },
                                "replace_all": { "type": "boolean" },
                                "create_dirs": { "type": "boolean" }
                            },
                            "required": ["op", "path"]
                        }
                    },
                    "stop_on_error": { "type": "boolean" },
                    "dry_run": { "type": "boolean" },
                    "lease_id": {
                        "type": "string",
                        "description": "Optional scoped write lease ID issued via orchestrator_lease (required when enforcement_mode is 'lease')."
                    }
                },
                "required": ["ops"],
                "additionalProperties": false
            }),
        },
    ];
    tools.extend(shell_tools::shell_tool_definitions());
    if !cfg!(target_os = "android") || is_git_in_path() {
        tools.extend(git_tools::git_tool_definitions());
    }
    tools.extend(fs_search::search_tool_definitions());
    tools.extend(fs_index::fs_index_tool_definitions());
    tools.extend(node_tools::node_tool_definitions());
    tools.extend(win_places::win_places_tool_definitions());
    tools.extend(shares::share_tool_definitions());
    tools.extend(updater::updater_tool_definitions());
    if desktop_input::is_desktop_input_available() {
        tools.extend(desktop_input::desktop_input_tool_definitions());
        if gui_agent::is_enabled() {
            tools.extend(gui_agent::gui_agent_tool_definitions());
        }
    }
    if device_bridge::active_device_bridge().is_some() {
        tools.extend(device_bridge::device_bridge_tool_definitions());
    } else {
        tools.extend(device_info::device_info_tool_definitions());
        if termux_api::is_termux_env() {
            tools.extend(device_actions::device_action_tool_definitions());
        }
    }
    let has_display = media::has_graphical_display();
    for def in media::media_tool_definitions() {
        if def.name == "screen_capture" && !has_display {
            continue;
        }
        tools.push(def);
    }
    tools.push(orchestrator::orchestrator_config_tool_definition());
    if orchestrator::is_enabled() {
        tools.extend(orchestrator::orchestrator_tool_definitions());
        for tool in &mut tools {
            tool.description = orchestrator_tool_description(tool.name, tool.description, true);
        }
    }
    tools
}

/// Standard MCP tool annotations (`readOnlyHint`, `destructiveHint`,
/// `idempotentHint`, `openWorldHint`) for every tool exposed by `list_tools()`.
pub fn tool_annotations(name: &str) -> ToolAnnotations {
    match name {
        // Read-only, idempotent, closed-world tools
        "list_dir"
        | "read_file"
        | "batch_read"
        | "glob_find"
        | "grep_search"
        | "git_status"
        | "git_diff"
        | "job_list"
        | "job_output"
        | "mesh_status"
        | "system_info"
        | "system_vitals"
        | "device_info"
        | "win_places"
        | "share_list"
        | "read_media"
        | "orchestrator_status" => ToolAnnotations {
            read_only_hint: true,
            destructive_hint: false,
            idempotent_hint: true,
            open_world_hint: false,
        },
        // Read-only screen capture (non-idempotent because screen contents change)
        "screen_capture" => ToolAnnotations {
            read_only_hint: true,
            destructive_hint: false,
            idempotent_hint: false,
            open_world_hint: false,
        },
        // Local filesystem mutations
        "write_file" => ToolAnnotations {
            read_only_hint: false,
            destructive_hint: true,
            idempotent_hint: true,
            open_world_hint: false,
        },
        "edit_file" | "batch_edit" | "desktop_input" | "gui_agent" => ToolAnnotations {
            read_only_hint: false,
            destructive_hint: true,
            idempotent_hint: false,
            open_world_hint: false,
        },
        // Arbitrary shell / background execution
        "bash_exec" | "run_job" | "orchestrator_dispatch" => ToolAnnotations {
            read_only_hint: false,
            destructive_hint: true,
            idempotent_hint: false,
            open_world_hint: true,
        },
        "job_kill" => ToolAnnotations {
            read_only_hint: false,
            destructive_hint: true,
            idempotent_hint: true,
            open_world_hint: false,
        },
        // Local node & index state management
        "node_control" | "fs_index" | "unshare" | "orchestrator_config" => ToolAnnotations {
            read_only_hint: false,
            destructive_hint: false,
            idempotent_hint: true,
            open_world_hint: false,
        },
        "schedule" | "device_control" | "device_capture" | "orchestrator_jobs"
        | "orchestrator_lease" => ToolAnnotations {
            read_only_hint: false,
            destructive_hint: false,
            idempotent_hint: false,
            open_world_hint: false,
        },
        // Network / external sharing
        "share_file" | "serve_dir" | "share_gdrive" => ToolAnnotations {
            read_only_hint: false,
            destructive_hint: false,
            idempotent_hint: false,
            open_world_hint: true,
        },
        // Destructive external / self-update / messaging actions
        "mesh_update" | "device_messages" => ToolAnnotations {
            read_only_hint: false,
            destructive_hint: true,
            idempotent_hint: false,
            open_world_hint: true,
        },
        // Conservative MCP default for any unrecognized tool
        _ => ToolAnnotations {
            read_only_hint: false,
            destructive_hint: true,
            idempotent_hint: false,
            open_world_hint: true,
        },
    }
}

pub fn call_tool(policy: &NodePolicy, name: &str, args: &Value) -> Result<Value, String> {
    let lock = Mutex::new(policy.clone());
    call_tool_with_policy_lock(&lock, name, args)
}

pub fn call_tool_with_policy_lock(
    policy_lock: &Mutex<NodePolicy>,
    name: &str,
    args: &Value,
) -> Result<Value, String> {
    call_tool_with_policy_lock_inner(policy_lock, name, args, true)
}

pub(crate) fn call_tool_for_dispatched_subagent(
    policy: &NodePolicy,
    name: &str,
    args: &Value,
) -> Result<Value, String> {
    let lock = Mutex::new(policy.clone());
    call_tool_with_policy_lock_inner(&lock, name, args, false)
}

fn call_tool_with_policy_lock_inner(
    policy_lock: &Mutex<NodePolicy>,
    name: &str,
    args: &Value,
    enforce_lease: bool,
) -> Result<Value, String> {
    // A paused node stays reachable for status (and local operator control)
    // only. Read the flag and drop the state lock before dispatching so
    // node_control cannot deadlock.
    let paused = node_tools::node_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .paused;
    if paused {
        if name == "node_control" {
            if !node_tools::is_allowed_while_paused(args) {
                return Err(
                    "node_paused: this node is paused; remote callers may only use \
node_control(action=\"status\") or mesh_status. Resume it at the machine (rhm)."
                        .to_string(),
                );
            }
        } else if name != "mesh_status" {
            return Err(format!(
                "node_paused: this node is paused; only node_control and mesh_status are \
available (attempted '{name}'). Resume it at the machine (rhm) or in the cabinet."
            ));
        }
    }

    if name == "node_control" {
        return tool_response(node_tools::node_control(policy_lock, args));
    }

    let policy = policy_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    if enforce_lease {
        enforce_write_lease_gate(&policy, name, args)?;
    }
    let result = match name {
        "list_dir" => tool_response(fs_tools::list_dir(&policy, args)),
        "read_file" => tool_response(fs_tools::read_file(&policy, args)),
        "write_file" => tool_response(fs_tools::write_file(&policy, args)),
        "edit_file" => tool_response(fs_tools::edit_file(&policy, args)),
        "batch_read" => tool_response(fs_tools::batch_read(&policy, args)),
        "batch_edit" => tool_response(fs_tools::batch_edit(&policy, args)),
        "bash_exec" => tool_response(shell_tools::bash_exec(&policy, args)),
        "run_job" => tool_response(shell_tools::run_job(&policy, args)),
        "job_list" => tool_response(shell_tools::job_list(args)),
        "job_output" => tool_response(shell_tools::job_output(args)),
        "job_kill" => tool_response(shell_tools::job_kill(&policy, args)),
        "git_status" => tool_response(git_tools::git_status(&policy, args)),
        "git_diff" => tool_response(git_tools::git_diff(&policy, args)),
        "glob_find" => tool_response(fs_search::glob_find(&policy, args)),
        "grep_search" => tool_response(fs_search::grep_search(&policy, args)),
        "fs_index" => tool_response(fs_index::fs_index(&policy, args)),
        "mesh_status" => tool_response(node_tools::mesh_status_for_policy(&policy, args)),
        "mesh_update" => tool_response(updater::mesh_update(&policy, args)),
        "system_info" => tool_response(node_tools::system_info(&policy, args)),
        "system_vitals" => tool_response(node_tools::system_vitals(&policy, args)),
        "schedule" => tool_response(node_tools::schedule(&policy, args)),
        "win_places" => tool_response(win_places::win_places(args)),
        "desktop_input" => tool_response(desktop_input::desktop_input(&policy, args)),
        "gui_agent" => tool_response(gui_agent::tool_gui_agent(&policy, args)),
        "screen_capture" => tool_response(media::screen_capture(&policy, args)),
        "read_media" => tool_response(media::read_media(&policy, args)),
        "share_file" => tool_response(shares::share_file(&policy, args)),
        "serve_dir" => tool_response(shares::serve_dir(&policy, args)),
        "share_list" => tool_response(shares::share_list()),
        "unshare" => tool_response(shares::unshare(&policy, args)),
        "share_gdrive" => tool_response(shares::share_gdrive(&policy, args)),
        "orchestrator_config" => {
            tool_response(orchestrator::tool_orchestrator_config(&policy, args))
        }
        "orchestrator_status" => {
            tool_response(orchestrator::tool_orchestrator_status(&policy, args))
        }
        "orchestrator_dispatch" => {
            tool_response(orchestrator::tool_orchestrator_dispatch(&policy, args))
        }
        "orchestrator_jobs" => tool_response(orchestrator::tool_orchestrator_jobs(&policy, args)),
        "orchestrator_lease" => tool_response(orchestrator::tool_orchestrator_lease(&policy, args)),
        "device_info" => {
            if device_bridge::active_device_bridge().is_some() {
                tool_response(
                    device_bridge::dispatch_device_tool(policy.read_only, name, args)
                        .unwrap_or_else(|| Err(format!("unknown tool: {name}"))),
                )
            } else {
                tool_response(device_info::device_info(&policy, args))
            }
        }
        "device_control" | "device_capture" | "device_messages" => {
            if device_bridge::active_device_bridge().is_some() {
                tool_response(
                    device_bridge::dispatch_device_tool(policy.read_only, name, args)
                        .unwrap_or_else(|| Err(format!("unknown tool: {name}"))),
                )
            } else if termux_api::is_termux_env() {
                let res = match name {
                    "device_control" => device_actions::device_control(&policy, args),
                    "device_capture" => device_actions::device_capture(&policy, args),
                    "device_messages" => device_actions::device_messages(&policy, args),
                    _ => unreachable!(),
                };
                tool_response(res)
            } else {
                tool_response(
                    device_bridge::dispatch_device_tool(policy.read_only, name, args)
                        .unwrap_or_else(|| Err(format!("unknown tool: {name}"))),
                )
            }
        }
        _ => Err(format!("unknown tool: {name}")),
    };
    result
}

/// Async entry point for `orchestrator_dispatch` so atomic `dispatch + wait_ms`
/// can await `tokio::sync::Notify` directly without occupying a blocking thread.
pub async fn call_orchestrator_dispatch_async(
    policy_lock: &Mutex<NodePolicy>,
    args: &Value,
) -> Result<Value, String> {
    let paused = node_tools::node_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .paused;
    if paused {
        return Err(
            "node_paused: this node is paused; only node_control and mesh_status are \
available (attempted 'orchestrator_dispatch'). Resume it at the machine (rhm) or in the cabinet."
                .to_string(),
        );
    }

    let policy = policy_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    tool_response(orchestrator::tool_orchestrator_dispatch_async(&policy, args).await)
}

/// Async entry point for `orchestrator_jobs` so `wait` / `wait_all` / `wait_any`
/// can await `tokio::sync::Notify` directly without occupying a blocking thread.
pub async fn call_orchestrator_jobs_async(
    policy_lock: &Mutex<NodePolicy>,
    args: &Value,
) -> Result<Value, String> {
    let paused = node_tools::node_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .paused;
    if paused {
        return Err(
            "node_paused: this node is paused; only node_control and mesh_status are \
available (attempted 'orchestrator_jobs'). Resume it at the machine (rhm) or in the cabinet."
                .to_string(),
        );
    }

    let policy = policy_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    tool_response(orchestrator::tool_orchestrator_jobs_async(&policy, args).await)
}

fn is_git_in_path() -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    has_executable_in_path(&path_var, "git")
}

fn has_executable_in_path(path_var: &std::ffi::OsStr, binary: &str) -> bool {
    std::env::split_paths(path_var).any(|dir| {
        if dir.as_os_str().is_empty() {
            return false;
        }
        is_executable_file(&dir.join(binary))
    })
}

fn is_executable_file(path: &std::path::Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && (metadata.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}

/// Tool-level failures are data (`{"error": ...}`), not JSON-RPC errors, so the
/// MCP caller still receives a normal tool result it can display.
fn tool_response(result: Result<Value, String>) -> Result<Value, String> {
    match result {
        Ok(value) => Ok(value),
        Err(error) => Ok(json!({ "error": error })),
    }
}

macro_rules! with_orchestrator_prefix {
    ($base:literal) => {
        concat!(
            "[ORCHESTRATOR MODE ON: delegate coding/analysis via subagents (native-model subagents or orchestrator_dispatch); use directly only for quick checks, builds, or tiny fixes] ",
            $base
        )
    };
}

fn is_orchestrator_direct_tool(name: &str) -> bool {
    matches!(
        name,
        "write_file" | "edit_file" | "batch_edit" | "bash_exec" | "run_job"
    )
}

const ORCHESTRATOR_LEASE_GUIDANCE: &str = "This is an intentional Orchestrator Mode policy block, NOT a tool malfunction. \
    Do NOT try to bypass it with `bash_exec`, `run_job`, `write_file`, `edit_file`, or `batch_edit` \
    (all direct file and shell mutations are blocked without a valid `lease_id`). \
    Either delegate the task via `orchestrator_dispatch`, or mint a scoped lease via `orchestrator_lease` \
    and pass its `lease_id` to a native-model subagent.";

fn enforce_write_lease_gate(policy: &NodePolicy, name: &str, args: &Value) -> Result<(), String> {
    if !is_orchestrator_direct_tool(name) {
        return Ok(());
    }
    if !orchestrator::is_enabled()
        || orchestrator::enforcement_mode() != orchestrator::EnforcementMode::Lease
    {
        return Ok(());
    }

    let lease_id = args
        .get("lease_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!(
                "ORCHESTRATOR_LEASE_REQUIRED: Orchestrator Mode is in 'lease' enforcement mode; \
                 direct '{name}' calls require a valid 'lease_id'. {ORCHESTRATOR_LEASE_GUIDANCE}"
            )
        })?;

    let (target_paths, is_shell) = extract_lease_targets(policy, name, args)?;
    let lease = orchestrator::leases()
        .validate(lease_id, &target_paths, is_shell, &policy.workspace)
        .map_err(|err| {
            format!("ORCHESTRATOR_LEASE_REQUIRED: {err}. {ORCHESTRATOR_LEASE_GUIDANCE}")
        })?;
    if is_shell && !lease.scope_paths.is_empty() {
        if let Some(command) = args.get("command").and_then(Value::as_str) {
            let cwd = target_paths
                .first()
                .cloned()
                .unwrap_or_else(|| policy.workspace.clone());
            let command_paths = extract_shell_command_paths(&cwd, command);
            if !command_paths.is_empty() {
                orchestrator::leases()
                    .validate(lease_id, &command_paths, true, &policy.workspace)
                    .map_err(|err| {
                        format!("ORCHESTRATOR_LEASE_REQUIRED: {err}. {ORCHESTRATOR_LEASE_GUIDANCE}")
                    })?;
            }
        }
    }
    Ok(())
}

fn extract_shell_command_paths(cwd: &Path, command: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for raw_token in command.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                ';' | '&' | '|' | '(' | ')' | '<' | '>' | '`' | '"' | '\'' | ','
            )
    }) {
        let token = raw_token.trim();
        if token.is_empty() {
            continue;
        }
        collect_shell_candidate_paths(cwd, token, &mut paths);
        if let Some((_lhs, rhs)) = token.split_once('=') {
            let rhs = rhs.trim();
            if !rhs.is_empty() {
                collect_shell_candidate_paths(cwd, rhs, &mut paths);
            }
        }
    }
    paths
}

fn collect_shell_candidate_paths(cwd: &Path, raw: &str, out: &mut Vec<PathBuf>) {
    let candidate = if let Some(rest) = raw.strip_prefix("file://") {
        rest
    } else if raw.contains("://") || raw == "/dev/null" {
        return;
    } else {
        raw
    };
    if candidate.is_empty() {
        return;
    }

    if candidate == "~" || candidate.starts_with("~/") || candidate.starts_with("~\\") {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/__unexpanded_home__"));
        let rest = candidate
            .strip_prefix("~/")
            .or_else(|| candidate.strip_prefix("~\\"))
            .unwrap_or("");
        let joined = if rest.is_empty() {
            home
        } else {
            home.join(rest)
        };
        out.push(crate::policy::normalize_lexically(&joined));
        return;
    }
    let tilde_target = candidate
        .trim_start_matches(['<', '>'])
        .rsplit_once('=')
        .map(|(_, v)| v)
        .unwrap_or(candidate.trim_start_matches(['<', '>']));
    if tilde_target.starts_with('~') {
        out.push(PathBuf::from("/__unexpanded_home_user__"));
        return;
    }

    let upper = candidate.to_ascii_uppercase();
    if [
        "$HOME",
        "${HOME}",
        "$USERPROFILE",
        "${USERPROFILE}",
        "%USERPROFILE%",
        "$APPDATA",
        "${APPDATA}",
        "%APPDATA%",
        "$LOCALAPPDATA",
        "${LOCALAPPDATA}",
        "%LOCALAPPDATA%",
        "$TMPDIR",
        "${TMPDIR}",
        "%TEMP%",
        "%TMP%",
        "$OLDPWD",
        "${OLDPWD}",
        "$PWD",
        "${PWD}",
        "%CD%",
        "$CD",
        "${CD}",
        "$PSHOME",
        "$ENV:HOME",
        "$ENV:USERPROFILE",
        "$ENV:PWD",
        "$ENV:TEMP",
        "$ENV:TMP",
        "$ENV:APPDATA",
        "$ENV:LOCALAPPDATA",
        "$TMPDIR",
        "${TMPDIR",
        "$XDG_CONFIG_HOME",
        "${XDG_CONFIG_HOME",
        "$XDG_DATA_HOME",
        "${XDG_DATA_HOME",
        "$XDG_STATE_HOME",
        "${XDG_STATE_HOME",
        "${HOME",
        "${USERPROFILE",
        "${PWD",
        "${OLDPWD",
        "${CD",
    ]
    .iter()
    .any(|var| upper.contains(var))
    {
        out.push(PathBuf::from("/__shell_env_path_outside_scope__"));
        return;
    }

    let bytes = candidate.as_bytes();
    let has_drive_prefix = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if candidate.starts_with('/') || candidate.starts_with('\\') || has_drive_prefix {
        out.push(crate::policy::normalize_lexically(Path::new(candidate)));
        return;
    }

    let has_parent_ref = candidate.split(['/', '\\']).any(|seg| seg == "..");
    if has_parent_ref || candidate.contains('/') || candidate.contains('\\') {
        out.push(crate::policy::normalize_lexically(&cwd.join(candidate)));
    }
}

fn extract_lease_targets(
    policy: &NodePolicy,
    name: &str,
    args: &Value,
) -> Result<(Vec<PathBuf>, bool), String> {
    match name {
        "write_file" | "edit_file" => {
            let paths = args
                .get("path")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(|raw| vec![policy.resolve_path(raw)])
                .unwrap_or_default();
            Ok((paths, false))
        }
        "batch_edit" => {
            let Some(ops) = args.get("ops").and_then(Value::as_array) else {
                return Ok((Vec::new(), false));
            };
            if ops.is_empty() {
                return Ok((Vec::new(), false));
            }
            let mut paths = Vec::with_capacity(ops.len());
            for item in ops {
                let raw = item
                    .get("path")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        "ORCHESTRATOR_LEASE_REQUIRED: every batch_edit op requires a non-empty 'path' \
                         for lease scope validation. Either delegate via `orchestrator_dispatch`, \
                         or mint a valid scoped lease via `orchestrator_lease` for a native-model subagent."
                            .to_string()
                    })?;
                paths.push(policy.resolve_path(raw));
            }
            Ok((paths, false))
        }
        "bash_exec" | "run_job" => {
            let cwd =
                match args.get("cwd") {
                    None | Some(Value::Null) => policy.workspace.clone(),
                    Some(Value::String(raw)) if !raw.trim().is_empty() => {
                        policy.resolve_path(raw.trim())
                    }
                    Some(Value::String(_)) => policy.workspace.clone(),
                    Some(_) => return Err(
                        "ORCHESTRATOR_LEASE_REQUIRED: cwd must be a string for lease validation"
                            .to_string(),
                    ),
                };
            Ok((vec![cwd], true))
        }
        _ => Ok((Vec::new(), false)),
    }
}

fn orchestrator_tool_description(
    name: &str,
    base: &'static str,
    orchestrator_enabled: bool,
) -> &'static str {
    if !orchestrator_enabled {
        return base;
    }
    match name {
        "write_file" => {
            with_orchestrator_prefix!(
                "Atomically write file; refuses .git control paths (pointer, hooks, config, config.worktree, modules/worktrees metadata) and sensitive credential paths."
            )
        }
        "edit_file" => {
            with_orchestrator_prefix!(
                "Replace exact substring (optional expected_sha256); refuses .git control paths and sensitive credential paths."
            )
        }
        "batch_edit" => {
            with_orchestrator_prefix!(
                "Apply up to 16 edit/write ops (supports dry_run); refuses .git control and sensitive credential paths."
            )
        }
        "bash_exec" => {
            with_orchestrator_prefix!("Run a host shell command with timeout and paginated output.")
        }
        "run_job" => with_orchestrator_prefix!("Start a background command; returns a job id."),
        _ => base,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::device_bridge::{DeviceBridge, DeviceBridgePolicy};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "rhm-tools-{}-{}",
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

    fn registered_names() -> Vec<&'static str> {
        list_tools().into_iter().map(|tool| tool.name).collect()
    }

    struct TestDeviceBridge;

    impl DeviceBridge for TestDeviceBridge {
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

    /// Serialize device bridge tests and restore the process-wide state on exit.
    struct DeviceBridgeTestGuard {
        _node_state_lock: std::sync::MutexGuard<'static, ()>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl DeviceBridgeTestGuard {
        fn new() -> Self {
            let node_state_lock = node_tools::test_state_guard();
            let lock = device_bridge::bridge_test_guard();
            device_bridge::clear_device_bridge();
            device_bridge::set_device_bridge_policy(DeviceBridgePolicy::default());
            Self {
                _node_state_lock: node_state_lock,
                _lock: lock,
            }
        }
    }

    impl Drop for DeviceBridgeTestGuard {
        fn drop(&mut self) {
            device_bridge::clear_device_bridge();
            device_bridge::set_device_bridge_policy(DeviceBridgePolicy::default());
        }
    }

    #[test]
    fn device_tools_are_advertised_and_dispatched_when_bridge_registered() {
        let _guard = DeviceBridgeTestGuard::new();
        device_bridge::register_device_bridge(std::sync::Arc::new(TestDeviceBridge));

        let names = registered_names();
        for expected in [
            "device_info",
            "device_control",
            "device_capture",
            "device_messages",
        ] {
            assert!(names.contains(&expected), "missing device tool: {expected}");
        }

        let policy = NodePolicy::default();
        let info = call_tool(&policy, "device_info", &json!({ "section": "battery" })).unwrap();
        assert_eq!(info["method"], "device_info");
        assert_eq!(info["args"]["section"], "battery");

        let blocked =
            call_tool(&policy, "device_messages", &json!({ "action": "sms_list" })).unwrap();
        assert!(blocked["error"]
            .as_str()
            .is_some_and(|error| error.contains("PIM")));
    }

    #[test]
    fn device_tools_are_hidden_without_a_registered_bridge() {
        let _guard = DeviceBridgeTestGuard::new();

        let names = registered_names();
        assert!(
            names.contains(&"device_info"),
            "cross-platform device_info should be advertised without a native bridge"
        );
        if !termux_api::is_termux_env() {
            for hidden in ["device_control", "device_capture", "device_messages"] {
                assert!(
                    !names.contains(&hidden),
                    "device action tool should be hidden without a bridge: {hidden}"
                );
            }

            // Direct dispatch still resolves a known device action tool to the explicit
            // "unavailable" fallback rather than an unknown-tool error.
            let fallback = call_tool(
                &NodePolicy::default(),
                "device_control",
                &json!({ "action": "volume_get" }),
            )
            .unwrap();
            assert_eq!(fallback["available"], false);
            assert_eq!(fallback["tool"], "device_control");
        }
    }

    #[test]
    fn lists_registered_tools() {
        let names = registered_names();
        for expected in [
            "list_dir",
            "read_file",
            "write_file",
            "edit_file",
            "batch_read",
            "batch_edit",
            "mesh_update",
        ] {
            assert!(names.contains(&expected), "missing tool: {expected}");
        }
    }

    #[test]
    fn new_tool_schemas_require_their_core_arguments() {
        let tools = list_tools();
        let schema = |name: &str| {
            tools
                .iter()
                .find(|tool| tool.name == name)
                .map(|tool| &tool.input_schema)
                .expect("tool registered")
        };

        assert_eq!(schema("write_file")["required"], json!(["path", "content"]));
        assert_eq!(
            schema("write_file")["properties"]["mode"]["type"],
            json!(["string", "integer"])
        );
        let write_required = schema("write_file")["required"].as_array().unwrap();
        assert!(!write_required.contains(&json!("mode")));
        assert_eq!(
            schema("edit_file")["required"],
            json!(["path", "old_string", "new_string"])
        );
        assert_eq!(schema("batch_read")["required"], json!(["ops"]));
        assert_eq!(schema("batch_edit")["required"], json!(["ops"]));
        assert_eq!(
            schema("batch_edit")["properties"]["ops"]["items"]["properties"]["op"]["enum"],
            json!(["edit", "write"])
        );
    }

    #[test]
    fn read_file_and_batch_read_expose_conditional_and_concurrency_options() {
        let tools = list_tools();
        let schema = |name: &str| {
            tools
                .iter()
                .find(|tool| tool.name == name)
                .map(|tool| &tool.input_schema)
                .expect("tool registered")
        };

        let read_file = schema("read_file");
        assert_eq!(
            read_file["properties"]["if_none_match"]["type"],
            json!("string")
        );
        assert!(
            read_file["properties"]["if_none_match"]["description"]
                .as_str()
                .is_some_and(|description| description.contains("not_modified")),
            "if_none_match must document the conditional read response"
        );

        let concurrency = &schema("batch_read")["properties"]["concurrency"];
        assert_eq!(concurrency["type"], json!("integer"));
        assert_eq!(concurrency["minimum"], json!(1));
        assert_eq!(concurrency["maximum"], json!(8));
        assert_eq!(schema("batch_read")["additionalProperties"], json!(false));
    }

    #[test]
    fn unknown_tool_returns_error() {
        let _state_guard = node_tools::test_state_guard();
        let policy = NodePolicy::default();
        let err = call_tool(&policy, "nonexistent", &json!({})).unwrap_err();
        assert!(err.contains("unknown tool"));
    }

    #[test]
    fn tool_level_errors_are_returned_as_data() {
        let _guard = OrchestratorLeaseTestGuard::acquire();
        let policy = NodePolicy::default();
        let result = call_tool(&policy, "write_file", &json!({})).unwrap();
        assert!(result["error"]
            .as_str()
            .is_some_and(|error| error.contains("path is required")));
    }

    #[test]
    fn call_tool_dispatches_all_filesystem_tools() {
        let _guard = OrchestratorLeaseTestGuard::acquire();
        let dir = TestDir::new();
        let policy = NodePolicy {
            workspace: dir.path.clone(),
            ..NodePolicy::default()
        };
        let target = dir.path.join("routed.txt");
        let target_text = target.to_string_lossy().to_string();

        let written = call_tool(
            &policy,
            "write_file",
            &json!({ "path": target_text, "content": "hello" }),
        )
        .unwrap();
        assert_eq!(written["ok"], true);
        assert_eq!(written["bytes"], 5);

        let edited = call_tool(
            &policy,
            "edit_file",
            &json!({
                "path": target_text,
                "old_string": "hello",
                "new_string": "world"
            }),
        )
        .unwrap();
        assert_eq!(edited["ok"], true);
        assert_eq!(edited["replacements"], 1);
        assert_eq!(fs::read_to_string(&target).unwrap(), "world");

        let listing = call_tool(&policy, "list_dir", &json!({})).unwrap();
        let entries = listing["entries"].as_array().unwrap();
        assert!(entries
            .iter()
            .any(|entry| entry.as_str() == Some("routed.txt")));
        assert!(listing["content"].is_string());

        let file = call_tool(&policy, "read_file", &json!({ "path": target_text })).unwrap();
        assert!(file["content"].as_str().unwrap().contains("world"));
        assert!(file["lines"].is_null());

        let read = call_tool(
            &policy,
            "batch_read",
            &json!({
                "ops": [{ "id": "read", "tool": "read_file", "args": { "path": target_text } }]
            }),
        )
        .unwrap();
        assert_eq!(read["completed"], 1);
        assert_eq!(read["truncated"], false);

        let dry_run = call_tool(
            &policy,
            "batch_edit",
            &json!({
                "dry_run": true,
                "ops": [{ "id": "write", "op": "write", "path": target_text, "content": "x" }]
            }),
        )
        .unwrap();
        assert_eq!(dry_run["dry_run"], true);
        assert_eq!(dry_run["completed"], 1);
        assert_eq!(fs::read_to_string(&target).unwrap(), "world");
    }

    #[test]
    fn detects_git_binary_in_path() {
        let dir = TestDir::new();
        let empty_path = std::env::join_paths([&dir.path]).unwrap();
        assert!(!has_executable_in_path(&empty_path, "git"));

        let fake_git = dir.path.join("git");
        fs::write(&fake_git, b"#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&fake_git).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&fake_git, perms).unwrap();
        }
        assert!(has_executable_in_path(&empty_path, "git"));
    }

    #[test]
    fn all_tools_expose_mcp_annotations() {
        let tools = list_tools();
        assert!(!tools.is_empty());

        for tool in &tools {
            let serialized = serde_json::to_value(tool).expect("serialize tool definition");
            let annotations = serialized
                .get("annotations")
                .and_then(Value::as_object)
                .unwrap_or_else(|| panic!("missing annotations for tool {}", tool.name));
            for key in [
                "readOnlyHint",
                "destructiveHint",
                "idempotentHint",
                "openWorldHint",
            ] {
                assert!(
                    annotations.get(key).and_then(Value::as_bool).is_some(),
                    "tool {} missing boolean annotation {key}",
                    tool.name
                );
            }
        }

        for name in [
            "list_dir",
            "read_file",
            "batch_read",
            "glob_find",
            "grep_search",
            "git_status",
            "git_diff",
            "job_list",
            "job_output",
            "mesh_status",
            "system_info",
            "system_vitals",
            "device_info",
            "win_places",
            "share_list",
            "read_media",
        ] {
            let ann = tool_annotations(name);
            assert!(ann.read_only_hint, "{name} should be readOnlyHint=true");
            assert!(
                !ann.destructive_hint,
                "{name} should be destructiveHint=false"
            );
            assert!(ann.idempotent_hint, "{name} should be idempotentHint=true");
            assert!(!ann.open_world_hint, "{name} should be openWorldHint=false");
        }

        let sc = tool_annotations("screen_capture");
        assert!(sc.read_only_hint);
        assert!(!sc.destructive_hint);
        assert!(!sc.idempotent_hint);
        assert!(!sc.open_world_hint);

        for name in [
            "write_file",
            "edit_file",
            "batch_edit",
            "bash_exec",
            "run_job",
            "job_kill",
            "node_control",
            "orchestrator_config",
            "schedule",
            "fs_index",
            "share_file",
            "serve_dir",
            "unshare",
            "share_gdrive",
            "mesh_update",
            "desktop_input",
            "device_control",
            "device_capture",
            "device_messages",
        ] {
            let ann = tool_annotations(name);
            assert!(!ann.read_only_hint, "{name} should be readOnlyHint=false");
        }

        assert!(tool_annotations("bash_exec").destructive_hint);
        assert!(tool_annotations("bash_exec").open_world_hint);
        assert!(tool_annotations("share_file").open_world_hint);
        assert!(tool_annotations("mesh_update").destructive_hint);
        assert!(tool_annotations("mesh_update").open_world_hint);
    }

    #[test]
    fn orchestrator_tool_description_annotates_only_direct_write_and_shell_tools() {
        let prefix = "[ORCHESTRATOR MODE ON: delegate coding/analysis via subagents (native-model subagents or orchestrator_dispatch); use directly only for quick checks, builds, or tiny fixes] ";
        let direct_tools = [
            (
                "write_file",
                "Atomically write file; refuses .git control paths (pointer, hooks, config, config.worktree, modules/worktrees metadata) and sensitive credential paths.",
            ),
            (
                "edit_file",
                "Replace exact substring (optional expected_sha256); refuses .git control paths and sensitive credential paths.",
            ),
            (
                "batch_edit",
                "Apply up to 16 edit/write ops (supports dry_run); refuses .git control and sensitive credential paths.",
            ),
            (
                "bash_exec",
                "Run a host shell command with timeout and paginated output.",
            ),
            ("run_job", "Start a background command; returns a job id."),
        ];

        for (name, base) in direct_tools {
            assert_eq!(orchestrator_tool_description(name, base, false), base);
            assert_eq!(
                orchestrator_tool_description(name, base, true),
                format!("{prefix}{base}")
            );
        }

        for (name, base) in [
            (
                "list_dir",
                "List directory entries (defaults to workspace); sensitive credential/config paths are refused.",
            ),
            (
                "read_file",
                "Read numbered UTF-8 text lines from a file; sensitive credential/config paths are refused.",
            ),
            (
                "batch_read",
                "Run up to 16 read-only tool calls in one call.",
            ),
            ("orchestrator_dispatch", "Dispatch subagent tasks."),
        ] {
            assert_eq!(orchestrator_tool_description(name, base, false), base);
            assert_eq!(orchestrator_tool_description(name, base, true), base);
        }
    }

    struct OrchestratorLeaseTestGuard {
        _state_lock: std::sync::MutexGuard<'static, ()>,
        prev_enabled: bool,
        prev_mode: orchestrator::EnforcementMode,
    }

    impl OrchestratorLeaseTestGuard {
        fn acquire() -> Self {
            let state_lock = node_tools::test_state_guard();
            let prev_enabled = orchestrator::is_enabled();
            let prev_mode = orchestrator::enforcement_mode();
            orchestrator::leases().revoke_all();
            Self {
                _state_lock: state_lock,
                prev_enabled,
                prev_mode,
            }
        }
    }

    impl Drop for OrchestratorLeaseTestGuard {
        fn drop(&mut self) {
            orchestrator::leases().revoke_all();
            let _ = orchestrator::update_settings(None, None, None, None, Some(self.prev_mode));
            let _ = orchestrator::set_enabled(self.prev_enabled);
        }
    }

    #[test]
    fn lease_schemas_expose_optional_lease_id_and_orchestrator_lease_tool() {
        let _guard = OrchestratorLeaseTestGuard::acquire();
        orchestrator::set_enabled(true).unwrap();

        let tools = list_tools();
        let config_tool = tools
            .iter()
            .find(|t| t.name == "orchestrator_config")
            .expect("orchestrator_config should always be listed");
        assert_eq!(
            config_tool.input_schema["properties"]["enforcement_mode"]["enum"],
            json!(["lease", "advisory"])
        );

        let lease_tool = tools
            .iter()
            .find(|t| t.name == "orchestrator_lease")
            .expect("orchestrator_lease should be listed when orchestrator is enabled");
        assert_eq!(lease_tool.input_schema["required"], json!(["action"]));
        assert_eq!(
            lease_tool.input_schema["properties"]["action"]["enum"],
            json!(["create", "list", "revoke", "revoke_all"])
        );

        for name in [
            "write_file",
            "edit_file",
            "batch_edit",
            "bash_exec",
            "run_job",
        ] {
            let def = tools
                .iter()
                .find(|t| t.name == name)
                .unwrap_or_else(|| panic!("missing tool {name}"));
            assert_eq!(
                def.input_schema["properties"]["lease_id"]["type"],
                json!("string"),
                "{name} schema should expose optional string lease_id"
            );
            let required = def.input_schema["required"].as_array().unwrap();
            assert!(!required.contains(&json!("lease_id")));
        }

        let ann = tool_annotations("orchestrator_lease");
        assert!(!ann.read_only_hint);
        assert!(!ann.destructive_hint);
    }

    #[test]
    fn advisory_mode_allows_direct_mutating_tools_without_lease() {
        let _guard = OrchestratorLeaseTestGuard::acquire();
        let dir = TestDir::new();
        let policy = NodePolicy {
            workspace: dir.path.clone(),
            ..NodePolicy::default()
        };

        orchestrator::set_enabled(true).unwrap();
        orchestrator::update_settings(
            None,
            None,
            None,
            None,
            Some(orchestrator::EnforcementMode::Advisory),
        )
        .unwrap();

        let written = call_tool(
            &policy,
            "write_file",
            &json!({ "path": "advisory.txt", "content": "ok" }),
        )
        .unwrap();
        assert_eq!(written["ok"], true);
        assert_eq!(
            fs::read_to_string(dir.path.join("advisory.txt")).unwrap(),
            "ok"
        );
    }

    #[test]
    fn lease_mode_blocks_mutating_tools_without_lease_and_allows_reads() {
        let _guard = OrchestratorLeaseTestGuard::acquire();
        let dir = TestDir::new();
        fs::create_dir_all(dir.path.join("allowed")).unwrap();
        fs::write(dir.path.join("allowed/note.txt"), "hello world").unwrap();
        let policy = NodePolicy {
            workspace: dir.path.clone(),
            ..NodePolicy::default()
        };

        orchestrator::set_enabled(true).unwrap();
        orchestrator::update_settings(
            None,
            None,
            None,
            None,
            Some(orchestrator::EnforcementMode::Lease),
        )
        .unwrap();

        for (tool, args) in [
            (
                "write_file",
                json!({ "path": "allowed/new.txt", "content": "hi" }),
            ),
            (
                "edit_file",
                json!({ "path": "allowed/note.txt", "old_string": "hello", "new_string": "bye" }),
            ),
            (
                "batch_edit",
                json!({ "ops": [{ "op": "write", "path": "allowed/b.txt", "content": "x" }] }),
            ),
            ("bash_exec", json!({ "command": "echo hi" })),
            ("run_job", json!({ "command": "echo hi" })),
        ] {
            let err = call_tool(&policy, tool, &args).unwrap_err();
            assert!(
                err.starts_with("ORCHESTRATOR_LEASE_REQUIRED:"),
                "{tool} expected ORCHESTRATOR_LEASE_REQUIRED, got: {err}"
            );
            assert!(err.contains("orchestrator_dispatch"));
            assert!(err.contains("orchestrator_lease"));
            assert!(err.contains("NOT a tool malfunction"));
            assert!(err.contains("Do NOT try to bypass"));
        }

        // Neither write_file nor edit_file touched disk.
        assert!(!dir.path.join("allowed/new.txt").exists());
        assert_eq!(
            fs::read_to_string(dir.path.join("allowed/note.txt")).unwrap(),
            "hello world"
        );

        // Read-only tools remain unblocked in lease mode.
        let read = call_tool(&policy, "read_file", &json!({ "path": "allowed/note.txt" })).unwrap();
        assert!(read["content"].as_str().unwrap().contains("hello world"));
        assert!(call_tool(&policy, "list_dir", &json!({})).unwrap()["entries"].is_array());
        assert!(call_tool(&policy, "glob_find", &json!({ "pattern": "**/*.txt" })).is_ok());
        assert!(call_tool(
            &policy,
            "batch_read",
            &json!({ "ops": [{ "tool": "read_file", "args": { "path": "allowed/note.txt" } }] })
        )
        .is_ok());
        assert!(call_tool(&policy, "system_info", &json!({})).is_ok());
    }

    #[test]
    fn lease_mode_enforces_scope_paths_batch_atomicity_shell_and_revocation() {
        let _guard = OrchestratorLeaseTestGuard::acquire();
        let dir = TestDir::new();
        fs::create_dir_all(dir.path.join("allowed")).unwrap();
        fs::create_dir_all(dir.path.join("outside")).unwrap();
        fs::write(dir.path.join("allowed/a.txt"), "alpha").unwrap();
        let policy = NodePolicy {
            workspace: dir.path.clone(),
            ..NodePolicy::default()
        };

        orchestrator::set_enabled(true).unwrap();
        orchestrator::update_settings(
            None,
            None,
            None,
            None,
            Some(orchestrator::EnforcementMode::Lease),
        )
        .unwrap();

        // Mint a scoped lease without shell permission.
        let created = call_tool(
            &policy,
            "orchestrator_lease",
            &json!({
                "action": "create",
                "label": "native-subagent",
                "scope_paths": ["allowed"],
                "allow_shell": false,
                "ttl_sec": 120
            }),
        )
        .unwrap();
        let lease_id = created["lease"]["lease_id"].as_str().unwrap().to_string();

        // In-scope write & edit succeed.
        let w = call_tool(
            &policy,
            "write_file",
            &json!({ "path": "allowed/created.txt", "content": "v1", "lease_id": lease_id }),
        )
        .unwrap();
        assert_eq!(w["ok"], true);
        let e = call_tool(
            &policy,
            "edit_file",
            &json!({
                "path": "allowed/a.txt",
                "old_string": "alpha",
                "new_string": "beta",
                "lease_id": lease_id
            }),
        )
        .unwrap();
        assert_eq!(e["ok"], true);

        // Out-of-scope and traversal writes fail with ORCHESTRATOR_LEASE_REQUIRED.
        for bad_path in ["outside/x.txt", "allowed/../outside/x.txt", "../escape.txt"] {
            let err = call_tool(
                &policy,
                "write_file",
                &json!({ "path": bad_path, "content": "nope", "lease_id": lease_id }),
            )
            .unwrap_err();
            assert!(err.starts_with("ORCHESTRATOR_LEASE_REQUIRED:"), "{err}");
            assert!(err.contains("NOT a tool malfunction"));
            assert!(err.contains("Do NOT try to bypass"));
        }
        assert!(!dir.path.join("outside/x.txt").exists());

        // batch_edit validates ALL ops before executing ANY op.
        let batch_err = call_tool(
            &policy,
            "batch_edit",
            &json!({
                "lease_id": lease_id,
                "ops": [
                    { "op": "write", "path": "allowed/should_not_exist.txt", "content": "bad" },
                    { "op": "write", "path": "allowed/../outside/bad.txt", "content": "bad" }
                ]
            }),
        )
        .unwrap_err();
        assert!(batch_err.starts_with("ORCHESTRATOR_LEASE_REQUIRED:"));
        assert!(!dir.path.join("allowed/should_not_exist.txt").exists());

        // Shell is blocked under allow_shell=false lease.
        let shell_err = call_tool(
            &policy,
            "bash_exec",
            &json!({ "command": "echo hi", "cwd": "allowed", "lease_id": lease_id }),
        )
        .unwrap_err();
        assert!(shell_err.contains("allow_shell=false"));

        // Shell-enabled lease scoped to `allowed` allows `cwd="allowed"`, rejects workspace root cwd.
        let shell_created = call_tool(
            &policy,
            "orchestrator_lease",
            &json!({
                "action": "create",
                "label": "shell-subagent",
                "scope_paths": ["allowed"],
                "allow_shell": true
            }),
        )
        .unwrap();
        let shell_lease_id = shell_created["lease"]["lease_id"]
            .as_str()
            .unwrap()
            .to_string();

        let root_cwd_err = call_tool(
            &policy,
            "bash_exec",
            &json!({ "command": "echo hi", "lease_id": shell_lease_id }),
        )
        .unwrap_err();
        assert!(root_cwd_err.starts_with("ORCHESTRATOR_LEASE_REQUIRED:"));

        let ok_shell = call_tool(
            &policy,
            "bash_exec",
            &json!({ "command": "echo ok", "cwd": "allowed", "lease_id": shell_lease_id }),
        )
        .unwrap();
        assert_eq!(ok_shell["exit_code"], 0);

        // Revoking the lease immediately blocks further use.
        call_tool(
            &policy,
            "orchestrator_lease",
            &json!({ "action": "revoke", "lease_id": lease_id, "_origin": "local" }),
        )
        .unwrap();
        let revoked_err = call_tool(
            &policy,
            "write_file",
            &json!({ "path": "allowed/created.txt", "content": "v2", "lease_id": lease_id }),
        )
        .unwrap_err();
        assert!(revoked_err.starts_with("ORCHESTRATOR_LEASE_REQUIRED:"));

        // Disabling orchestrator mode revokes remaining active leases and lifts the gate.
        assert_eq!(orchestrator::leases().active_count(), 1);
        orchestrator::set_enabled(false).unwrap();
        assert_eq!(orchestrator::leases().active_count(), 0);
        let after_disable = call_tool(
            &policy,
            "write_file",
            &json!({ "path": "outside/unblocked.txt", "content": "ok" }),
        )
        .unwrap();
        assert_eq!(after_disable["ok"], true);
    }

    #[test]
    fn lease_mode_rejects_leading_whitespace_path_bypass() {
        let _guard = OrchestratorLeaseTestGuard::acquire();
        let dir = TestDir::new();
        fs::create_dir_all(dir.path.join("allowed")).unwrap();
        let policy = NodePolicy {
            workspace: dir.path.clone(),
            ..NodePolicy::default()
        };

        orchestrator::set_enabled(true).unwrap();
        orchestrator::update_settings(
            None,
            None,
            None,
            None,
            Some(orchestrator::EnforcementMode::Lease),
        )
        .unwrap();

        let created = call_tool(
            &policy,
            "orchestrator_lease",
            &json!({
                "action": "create",
                "label": "whitespace-test",
                "scope_paths": ["allowed"],
                "allow_shell": false
            }),
        )
        .unwrap();
        let lease_id = created["lease"]["lease_id"].as_str().unwrap().to_string();

        let write_err = call_tool(
            &policy,
            "write_file",
            &json!({ "path": " allowed/escape.txt", "content": "nope", "lease_id": lease_id }),
        )
        .unwrap_err();
        assert!(
            write_err.starts_with("ORCHESTRATOR_LEASE_REQUIRED:"),
            "{write_err}"
        );

        let batch_err = call_tool(
            &policy,
            "batch_edit",
            &json!({
                "lease_id": lease_id,
                "ops": [
                    { "op": "write", "path": " allowed/escape.txt", "content": "nope" }
                ]
            }),
        )
        .unwrap_err();
        assert!(
            batch_err.starts_with("ORCHESTRATOR_LEASE_REQUIRED:"),
            "{batch_err}"
        );
        assert!(!dir.path.join(" allowed/escape.txt").exists());
    }

    #[test]
    fn orchestrator_config_update_settings_switches_enforcement_mode_via_mcp_dispatch() {
        let _guard = OrchestratorLeaseTestGuard::acquire();
        let dir = TestDir::new();
        let policy = NodePolicy {
            workspace: dir.path.clone(),
            ..NodePolicy::default()
        };

        let enabled = call_tool(
            &policy,
            "orchestrator_config",
            &json!({ "action": "set_enabled", "enabled": true, "_origin": "local" }),
        )
        .unwrap();
        assert_eq!(enabled["enabled"], true);

        // Start from Lease mode, mint a lease, and verify direct write without lease fails.
        let lease_res = call_tool(
            &policy,
            "orchestrator_config",
            &json!({ "action": "update_settings", "enforcement_mode": "lease", "_origin": "local" }),
        )
        .unwrap();
        assert_eq!(lease_res["enforcement_mode"], "lease");
        let rev_lease = lease_res["state_revision"].as_u64().unwrap();

        call_tool(
            &policy,
            "orchestrator_lease",
            &json!({ "action": "create", "label": "mcp-dispatch-lease", "_origin": "local" }),
        )
        .unwrap();
        assert_eq!(orchestrator::leases().active_count(), 1);

        let blocked = call_tool(
            &policy,
            "write_file",
            &json!({ "path": "blocked.txt", "content": "nope" }),
        )
        .unwrap_err();
        assert!(
            blocked.starts_with("ORCHESTRATOR_LEASE_REQUIRED:"),
            "{blocked}"
        );

        // Switch Lease -> Advisory via MCP orchestrator_config tool dispatch:
        // bumps state_revision, revokes all active leases, returns enforcement_mode='advisory',
        // and unblocks direct mutating tools without a lease.
        let adv_res = call_tool(
            &policy,
            "orchestrator_config",
            &json!({ "action": "update_settings", "enforcement_mode": "advisory", "_origin": "local" }),
        )
        .unwrap();
        assert_eq!(adv_res["enforcement_mode"], "advisory");
        let rev_adv = adv_res["state_revision"].as_u64().unwrap();
        assert!(rev_adv > rev_lease);
        assert_eq!(orchestrator::leases().active_count(), 0);

        let allowed = call_tool(
            &policy,
            "write_file",
            &json!({ "path": "advisory_mcp.txt", "content": "ok" }),
        )
        .unwrap();
        assert_eq!(allowed["ok"], true);

        // Switch Advisory -> Lease via MCP orchestrator_config tool dispatch:
        // bumps state_revision, returns enforcement_mode='lease', and re-enforces lease gate.
        let back_to_lease = call_tool(
            &policy,
            "orchestrator_config",
            &json!({ "action": "update_settings", "enforcement_mode": "lease", "_origin": "local" }),
        )
        .unwrap();
        assert_eq!(back_to_lease["enforcement_mode"], "lease");
        assert!(back_to_lease["state_revision"].as_u64().unwrap() > rev_adv);

        let reblocked = call_tool(
            &policy,
            "write_file",
            &json!({ "path": "reblocked.txt", "content": "nope" }),
        )
        .unwrap_err();
        assert!(
            reblocked.starts_with("ORCHESTRATOR_LEASE_REQUIRED:"),
            "{reblocked}"
        );
    }

    #[test]
    fn call_tool_while_paused_rejects_remote_node_control_mutations_and_allows_status_and_local() {
        struct PauseGuard;
        impl Drop for PauseGuard {
            fn drop(&mut self) {
                let mut state = node_tools::node_state()
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state.paused = false;
            }
        }

        let _state_lock = node_tools::test_state_guard();
        let _pause_guard = PauseGuard;
        let dir = TestDir::new();
        let sub = dir.path.join("sub");
        fs::create_dir_all(&sub).unwrap();
        let policy = NodePolicy {
            workspace: dir.path.clone(),
            ..NodePolicy::default()
        };
        let policy_lock = Mutex::new(policy.clone());

        call_tool_with_policy_lock(
            &policy_lock,
            "node_control",
            &json!({ "action": "pause", "_origin": "local" }),
        )
        .unwrap();

        let status = call_tool_with_policy_lock(
            &policy_lock,
            "node_control",
            &json!({ "action": "status" }),
        )
        .unwrap();
        assert_eq!(status["paused"], true);
        assert!(call_tool_with_policy_lock(&policy_lock, "mesh_status", &json!({})).is_ok());

        for mutating in [
            json!({ "action": "cd", "path": sub.to_string_lossy() }),
            json!({ "action": "mode", "mode": "read_only", "_origin": "web" }),
            json!({ "action": "sandbox", "enabled": true, "workspace": sub.to_string_lossy(), "_origin": "mcp" }),
            json!({ "action": "resume", "_origin": "mcp" }),
        ] {
            let err = call_tool_with_policy_lock(&policy_lock, "node_control", &mutating)
                .expect_err("paused node must reject remote node_control mutations");
            assert!(err.contains("node_paused"), "unexpected error: {err}");
        }

        let resumed = call_tool_with_policy_lock(
            &policy_lock,
            "node_control",
            &json!({ "action": "resume", "_origin": "local" }),
        )
        .unwrap();
        assert_eq!(resumed["paused"], false);
    }

    #[test]
    fn lease_mode_enforces_scope_paths_on_allow_shell_commands_and_cwd() {
        let _guard = OrchestratorLeaseTestGuard::acquire();
        let dir = TestDir::new();
        fs::create_dir_all(dir.path.join("allowed/sub")).unwrap();
        fs::create_dir_all(dir.path.join("outside")).unwrap();
        fs::write(dir.path.join("allowed/sub/inside.txt"), "inside").unwrap();
        fs::write(dir.path.join("outside/secret.txt"), "secret").unwrap();
        let policy = NodePolicy {
            workspace: dir.path.clone(),
            allow_shell: true,
            ..NodePolicy::default()
        };

        orchestrator::set_enabled(true).unwrap();
        orchestrator::update_settings(
            None,
            None,
            None,
            None,
            Some(orchestrator::EnforcementMode::Lease),
        )
        .unwrap();

        let created = call_tool(
            &policy,
            "orchestrator_lease",
            &json!({
                "action": "create",
                "label": "remote-shell",
                "scope_paths": ["allowed"],
                "allow_shell": true
            }),
        )
        .unwrap();
        let lease_id = created["lease"]["lease_id"].as_str().unwrap().to_string();

        // Out-of-scope cwd is rejected for both bash_exec and run_job.
        for tool in ["bash_exec", "run_job"] {
            let err = call_tool(
                &policy,
                tool,
                &json!({ "command": "echo hi", "cwd": "outside", "lease_id": lease_id }),
            )
            .unwrap_err();
            assert!(
                err.starts_with("ORCHESTRATOR_LEASE_REQUIRED:"),
                "{tool}: {err}"
            );
        }

        // Out-of-scope paths inside `command` are rejected even when `cwd` is in-scope.
        for bad_cmd in [
            "cat ../outside/secret.txt",
            "cd .. && ls",
            "type ..\\outside\\secret.txt",
            "cat /etc/passwd",
            "cat ~/.ssh/id_rsa",
            "cargo test --manifest-path=../outside/Cargo.toml",
            "cat $HOME/.ssh/id_rsa",
        ] {
            for tool in ["bash_exec", "run_job"] {
                let err = call_tool(
                    &policy,
                    tool,
                    &json!({ "command": bad_cmd, "cwd": "allowed", "lease_id": lease_id }),
                )
                .unwrap_err();
                assert!(
                    err.starts_with("ORCHESTRATOR_LEASE_REQUIRED:"),
                    "{tool} with `{bad_cmd}`: {err}"
                );
            }
        }

        // In-scope commands and relative paths under `cwd` succeed.
        let null_redirect_cmd = if cfg!(windows) {
            "echo ok 2>$null"
        } else {
            "echo ok 2>/dev/null"
        };
        for good_cmd in ["echo ok", "echo sub/inside.txt", null_redirect_cmd] {
            let res = call_tool(
                &policy,
                "bash_exec",
                &json!({ "command": good_cmd, "cwd": "allowed", "lease_id": lease_id }),
            )
            .unwrap();
            assert_eq!(res["exit_code"], 0, "command `{good_cmd}` failed: {res}");
        }
        // `/dev/null` is explicitly exempted from lease path checks on all platforms.
        assert!(call_tool(
            &policy,
            "bash_exec",
            &json!({ "command": "echo ok 2>/dev/null", "cwd": "allowed", "lease_id": lease_id }),
        )
        .is_ok());

        let job_res = call_tool(
            &policy,
            "run_job",
            &json!({ "command": "echo job-ok", "cwd": "allowed", "lease_id": lease_id }),
        )
        .unwrap();
        assert!(job_res["job_id"].is_string(), "{job_res}");
    }
}
