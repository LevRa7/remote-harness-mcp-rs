use serde_json::{json, Value};

use crate::policy::NodePolicy;
use crate::protocol::ToolDefinition;

pub fn list_tools() -> Vec<ToolDefinition> {
    vec![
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
    ]
}

pub fn call_tool(policy: &NodePolicy, name: &str, args: &Value) -> Result<Value, String> {
    match name {
        "list_dir" => {
            let target = args
                .get("path")
                .and_then(Value::as_str)
                .map(|p| policy.resolve_path(p))
                .unwrap_or_else(|| policy.workspace.clone());

            let mut entries = Vec::new();
            let rd = std::fs::read_dir(&target).map_err(|e| format!("read_dir failed: {e}"))?;
            for item in rd.flatten() {
                let name = item.file_name().to_string_lossy().to_string();
                let is_dir = item.file_type().map(|t| t.is_dir()).unwrap_or(false);
                entries.push(if is_dir { format!("{name}/") } else { name });
            }
            entries.sort();
            Ok(json!({
                "content": [{ "type": "text", "text": entries.join("\n") }]
            }))
        }
        "read_file" => {
            let raw_path = args
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing required parameter: path".to_string())?;
            let path = policy.resolve_path(raw_path);
            let content =
                std::fs::read_to_string(&path).map_err(|e| format!("read_file failed: {e}"))?;

            let start = args
                .get("start_line")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .max(1) as usize;
            let end = args
                .get("end_line")
                .and_then(Value::as_u64)
                .map(|v| v as usize);

            let lines: Vec<String> = content
                .lines()
                .enumerate()
                .filter_map(|(idx, line)| {
                    let line_no = idx + 1;
                    if line_no < start {
                        return None;
                    }
                    if let Some(max_line) = end {
                        if line_no > max_line {
                            return None;
                        }
                    }
                    Some(format!("{line_no:>4} | {line}"))
                })
                .collect();

            Ok(json!({
                "content": [{ "type": "text", "text": lines.join("\n") }]
            }))
        }
        _ => Err(format!("unknown tool: {name}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_registered_tools() {
        let names: Vec<&str> = list_tools().into_iter().map(|t| t.name).collect();
        assert!(names.contains(&"list_dir"));
        assert!(names.contains(&"read_file"));
    }

    #[test]
    fn unknown_tool_returns_error() {
        let policy = NodePolicy::default();
        let err = call_tool(&policy, "nonexistent", &json!({})).unwrap_err();
        assert!(err.contains("unknown tool"));
    }
}
