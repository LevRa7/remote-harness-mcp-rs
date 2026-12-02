use std::sync::Mutex;

use serde_json::{json, Value};

use crate::desktop_input;
use crate::device_actions;
use crate::device_info;
use crate::fs_index;
use crate::fs_search;
use crate::fs_tools;
use crate::git_tools;
use crate::media;
use crate::node_tools;
use crate::policy::NodePolicy;
use crate::protocol::ToolDefinition;
use crate::shares;
use crate::shell_tools;
use crate::termux_api;
use crate::win_places;

pub fn list_tools() -> Vec<ToolDefinition> {
    let mut tools = vec![
        ToolDefinition {
            name: "list_dir",
            description: "List directory entries (defaults to workspace).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" }
                }
            }),
        },
        ToolDefinition {
            name: "read_file",
            description: "Read numbered UTF-8 text lines from a file.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "start_line": { "type": "integer", "minimum": 1 },
                    "end_line": { "type": "integer", "minimum": 1 }
                },
                "required": ["path"]
            }),
        },
        ToolDefinition {
            name: "write_file",
            description: "Atomically write file (blocks .git/hooks & .git/config).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" },
                    "create_dirs": { "type": "boolean" },
                    "mode": {
                        "type": ["string", "integer"],
                        "description": "Unix permission bits, as an octal string (e.g. \"0644\") or integer."
                    }
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "edit_file",
            description: "Replace exact substring (optional expected_sha256).",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "old_string": { "type": "string" },
                    "new_string": { "type": "string" },
                    "expected_sha256": { "type": "string" },
                    "replace_all": { "type": "boolean" }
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
                    "max_total_chars": { "type": "integer" }
                },
                "required": ["ops"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "batch_edit",
            description: "Apply up to 16 edit/write ops (supports dry_run).",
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
                    "dry_run": { "type": "boolean" }
                },
                "required": ["ops"],
                "additionalProperties": false
            }),
        },
    ];
    tools.extend(shell_tools::shell_tool_definitions());
    tools.extend(git_tools::git_tool_definitions());
    tools.extend(fs_search::search_tool_definitions());
    tools.extend(fs_index::fs_index_tool_definitions());
    tools.extend(node_tools::node_tool_definitions());
    tools.extend(win_places::win_places_tool_definitions());
    tools.extend(shares::share_tool_definitions());
    tools.extend(device_info::device_info_tool_definitions());
    if termux_api::is_termux_env() {
        tools.extend(device_actions::device_action_tool_definitions());
    }
    if desktop_input::is_desktop_input_available() {
        tools.extend(desktop_input::desktop_input_tool_definitions());
    }
    let has_display = media::has_graphical_display();
    for def in media::media_tool_definitions() {
        if def.name == "screen_capture" && !has_display {
            continue;
        }
        tools.push(def);
    }
    tools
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
    if name == "node_control" {
        return tool_response(node_tools::node_control(policy_lock, args));
    }

    // A paused node stays reachable for control/status only. Read the flag and
    // drop the state lock before dispatching so node_control cannot deadlock.
    let paused = node_tools::node_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .paused;
    if paused && name != "mesh_status" {
        return Err(format!(
            "node_paused: this node is paused; only node_control and mesh_status are \
available (attempted '{name}'). Resume it at the machine (rhm) or in the cabinet."
        ));
    }

    let policy = policy_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    match name {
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
        "system_info" => tool_response(node_tools::system_info(&policy, args)),
        "system_vitals" => tool_response(node_tools::system_vitals(&policy, args)),
        "schedule" => tool_response(node_tools::schedule(&policy, args)),
        "win_places" => tool_response(win_places::win_places(args)),
        "desktop_input" => tool_response(desktop_input::desktop_input(&policy, args)),
        "screen_capture" => tool_response(media::screen_capture(&policy, args)),
        "read_media" => tool_response(media::read_media(&policy, args)),
        "share_file" => tool_response(shares::share_file(&policy, args)),
        "serve_dir" => tool_response(shares::serve_dir(&policy, args)),
        "share_list" => tool_response(shares::share_list()),
        "unshare" => tool_response(shares::unshare(&policy, args)),
        "share_gdrive" => tool_response(shares::share_gdrive(&policy, args)),
        "device_info" => tool_response(device_info::device_info(&policy, args)),
        "device_control" => tool_response(device_actions::device_control(&policy, args)),
        "device_capture" => tool_response(device_actions::device_capture(&policy, args)),
        "device_messages" => tool_response(device_actions::device_messages(&policy, args)),
        _ => Err(format!("unknown tool: {name}")),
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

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
    fn unknown_tool_returns_error() {
        let policy = NodePolicy::default();
        let err = call_tool(&policy, "nonexistent", &json!({})).unwrap_err();
        assert!(err.contains("unknown tool"));
    }

    #[test]
    fn tool_level_errors_are_returned_as_data() {
        let policy = NodePolicy::default();
        let result = call_tool(&policy, "write_file", &json!({})).unwrap();
        assert!(result["error"]
            .as_str()
            .is_some_and(|error| error.contains("path is required")));
    }

    #[test]
    fn call_tool_dispatches_all_filesystem_tools() {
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
        assert!(file["lines"].is_array());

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
}
