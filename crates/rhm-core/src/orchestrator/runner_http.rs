//! OpenAI-compatible HTTP subagent runner supporting single-turn
//! `prompt_response` and bounded ReAct `tool_use` modes.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use serde_json::{json, Value};

use crate::orchestrator::config::{validate_endpoint_url, ApiEndpointConfig};
use crate::orchestrator::discovery::redact_secret;
use crate::orchestrator::runs::{OutputCallback, RunStatus};
use crate::policy::NodePolicy;

pub const DEFAULT_TOOL_USE_MAX_TURNS: usize = 8;
pub const MAX_TOOL_USE_TURNS: usize = 16;
const TOOL_RESULT_MAX_CHARS: usize = 32_768;
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Execution mode for HTTP API subagent runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HttpExecutionMode {
    #[default]
    PromptResponse,
    ToolUse,
}

impl HttpExecutionMode {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "prompt_response" | "prompt" | "single" => Ok(Self::PromptResponse),
            "tool_use" | "tools" | "react" => Ok(Self::ToolUse),
            other => Err(format!(
                "invalid execution_mode '{other}'; expected 'prompt_response' or 'tool_use'"
            )),
        }
    }
}

/// Request parameters for an HTTP API subagent run.
pub struct HttpRunRequest {
    pub endpoint: ApiEndpointConfig,
    pub model: String,
    pub prompt: String,
    pub system_prompt: Option<String>,
    pub execution_mode: HttpExecutionMode,
    pub max_turns: usize,
    pub timeout_sec: u64,
    pub policy: NodePolicy,
    pub cancel: Arc<AtomicBool>,
    pub on_output: Option<OutputCallback>,
}

/// Outcome of an HTTP API subagent run.
#[derive(Debug, Clone)]
pub struct HttpRunOutcome {
    pub status: RunStatus,
    pub turns_used: usize,
    pub output: String,
    pub truncated: bool,
    pub error: Option<String>,
}

/// Return whether a tool name is permitted for HTTP `tool_use` subagents under `policy`.
///
/// Explicitly blocks `orchestrator_*`, `node_control`, `mesh_update`, `share_*`,
/// `serve_dir`, `unshare`, `desktop_input`, `schedule`, background jobs, and
/// device-control tools.
pub fn is_subagent_tool_allowed(name: &str, policy: &NodePolicy) -> bool {
    if name.starts_with("orchestrator_")
        || name.starts_with("share_")
        || name.starts_with("device_")
    {
        return false;
    }
    match name {
        // Read-only workspace inspection tools
        "list_dir" | "read_file" | "batch_read" | "glob_find" | "grep_search" | "git_status"
        | "git_diff" | "system_info" | "system_vitals" => true,
        // Workspace file editing tools (only when not read_only)
        "write_file" | "edit_file" | "batch_edit" => !policy.read_only,
        // Synchronous shell execution (only when not read_only and shell is allowed)
        "bash_exec" => !policy.read_only && policy.allow_shell,
        // Everything else is blocked (node_control, mesh_update, desktop_input, schedule, etc.)
        _ => false,
    }
}

/// Build OpenAI function-calling tool schemas for the curated subagent toolset.
pub fn curated_openai_tools(policy: &NodePolicy) -> Vec<Value> {
    crate::tools::list_tools()
        .into_iter()
        .filter(|def| is_subagent_tool_allowed(def.name, policy))
        .map(|def| {
            json!({
                "type": "function",
                "function": {
                    "name": def.name,
                    "description": def.description,
                    "parameters": def.input_schema,
                }
            })
        })
        .collect()
}

/// Run an OpenAI-compatible `/chat/completions` subagent (single turn or ReAct loop).
pub fn run_http(req: HttpRunRequest) -> HttpRunOutcome {
    let api_key = req.endpoint.api_key.as_deref();
    if req.cancel.load(Ordering::Acquire) {
        return HttpRunOutcome {
            status: RunStatus::Cancelled,
            turns_used: 0,
            output: String::new(),
            truncated: false,
            error: Some("cancelled before start".to_string()),
        };
    }

    let base_url = match validate_endpoint_url(&req.endpoint.base_url) {
        Ok(url) => url,
        Err(err) => {
            return HttpRunOutcome {
                status: RunStatus::Failed,
                turns_used: 0,
                output: String::new(),
                truncated: false,
                error: Some(err),
            };
        }
    };

    let url = format!("{base_url}/chat/completions");
    let started = Instant::now();
    let total_budget = Duration::from_secs(req.timeout_sec.max(1));

    let max_turns = match req.execution_mode {
        HttpExecutionMode::PromptResponse => 1,
        HttpExecutionMode::ToolUse => req.max_turns.clamp(1, MAX_TOOL_USE_TURNS),
    };

    let mut subagent_policy = req.policy.clone();
    subagent_policy.allow_desktop_input = false;

    let tools_payload = match req.execution_mode {
        HttpExecutionMode::PromptResponse => Vec::new(),
        HttpExecutionMode::ToolUse => curated_openai_tools(&subagent_policy),
    };

    let mut messages = Vec::new();
    if let Some(sys) = req
        .system_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        messages.push(json!({ "role": "system", "content": sys }));
    }
    messages.push(json!({ "role": "user", "content": req.prompt }));

    let mut turns_used = 0usize;
    let mut last_text = String::new();

    for _turn in 0..max_turns {
        if req.cancel.load(Ordering::Acquire) {
            return HttpRunOutcome {
                status: RunStatus::Cancelled,
                turns_used,
                output: last_text,
                truncated: false,
                error: Some("run cancelled".to_string()),
            };
        }
        let Some(remaining) = total_budget.checked_sub(started.elapsed()) else {
            return HttpRunOutcome {
                status: RunStatus::TimedOut,
                turns_used,
                output: last_text,
                truncated: false,
                error: Some(format!(
                    "HTTP subagent timed out after {}s",
                    req.timeout_sec
                )),
            };
        };
        if remaining.is_zero() {
            return HttpRunOutcome {
                status: RunStatus::TimedOut,
                turns_used,
                output: last_text,
                truncated: false,
                error: Some(format!(
                    "HTTP subagent timed out after {}s",
                    req.timeout_sec
                )),
            };
        }

        let client = match Client::builder()
            .redirect(Policy::none())
            .connect_timeout(HTTP_CONNECT_TIMEOUT.min(remaining))
            .timeout(remaining)
            .build()
        {
            Ok(c) => c,
            Err(err) => {
                return HttpRunOutcome {
                    status: RunStatus::Failed,
                    turns_used,
                    output: last_text,
                    truncated: false,
                    error: Some(redact_secret(
                        &format!("failed to build HTTP client: {err}"),
                        api_key,
                    )),
                };
            }
        };

        let mut body = json!({
            "model": req.model,
            "messages": messages,
        });
        if !tools_payload.is_empty() {
            body["tools"] = Value::Array(tools_payload.clone());
            body["tool_choice"] = Value::String("auto".to_string());
        }

        let mut http_req = client.post(&url).json(&body);
        if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
            http_req = http_req.bearer_auth(key);
        }

        turns_used += 1;
        let resp = match http_req.send() {
            Ok(r) => r,
            Err(err) => {
                let is_timeout = err.is_timeout();
                let msg = redact_secret(&format!("HTTP request failed: {err}"), api_key);
                return HttpRunOutcome {
                    status: if is_timeout {
                        RunStatus::TimedOut
                    } else {
                        RunStatus::Failed
                    },
                    turns_used,
                    output: last_text,
                    truncated: false,
                    error: Some(msg),
                };
            }
        };

        let status_code = resp.status();
        let resp_text = resp.text().unwrap_or_default();
        if !status_code.is_success() {
            let preview: String = resp_text.chars().take(400).collect();
            let msg = redact_secret(
                &format!("endpoint returned HTTP {}: {preview}", status_code.as_u16()),
                api_key,
            );
            return HttpRunOutcome {
                status: RunStatus::Failed,
                turns_used,
                output: last_text,
                truncated: false,
                error: Some(msg),
            };
        }

        let parsed: Value = match serde_json::from_str(&resp_text) {
            Ok(v) => v,
            Err(err) => {
                return HttpRunOutcome {
                    status: RunStatus::Failed,
                    turns_used,
                    output: last_text,
                    truncated: false,
                    error: Some(redact_secret(
                        &format!("invalid JSON response from endpoint: {err}"),
                        api_key,
                    )),
                };
            }
        };

        let Some(message) = parsed
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|choice| choice.get("message"))
        else {
            return HttpRunOutcome {
                status: RunStatus::Failed,
                turns_used,
                output: last_text,
                truncated: false,
                error: Some("endpoint response missing choices[0].message".to_string()),
            };
        };

        let content = extract_message_text(message);
        if !content.is_empty() {
            last_text = content.clone();
            if let Some(cb) = &req.on_output {
                cb(&content);
            }
        }

        let tool_calls = message
            .get("tool_calls")
            .and_then(Value::as_array)
            .filter(|calls| !calls.is_empty());

        if req.execution_mode == HttpExecutionMode::ToolUse {
            if let Some(calls) = tool_calls {
                messages.push(message.clone());
                for call in calls {
                    if req.cancel.load(Ordering::Acquire) {
                        return HttpRunOutcome {
                            status: RunStatus::Cancelled,
                            turns_used,
                            output: last_text,
                            truncated: false,
                            error: Some("run cancelled during tool execution".to_string()),
                        };
                    }
                    let call_id = call
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("call_0")
                        .to_string();
                    let func = call.get("function").unwrap_or(&Value::Null);
                    let tool_name = func.get("name").and_then(Value::as_str).unwrap_or("");
                    let raw_args = func.get("arguments").unwrap_or(&Value::Null);
                    let parsed_args = match raw_args {
                        Value::String(s) if s.trim().is_empty() => json!({}),
                        Value::String(s) => {
                            serde_json::from_str::<Value>(s).unwrap_or_else(|_| json!({}))
                        }
                        Value::Object(_) => raw_args.clone(),
                        _ => json!({}),
                    };

                    let tool_output = if !is_subagent_tool_allowed(tool_name, &subagent_policy) {
                        json!({
                            "error": format!("tool '{tool_name}' is not permitted for subagents")
                        })
                    } else {
                        match crate::tools::call_tool(&subagent_policy, tool_name, &parsed_args) {
                            Ok(val) => val,
                            Err(err) => json!({ "error": err }),
                        }
                    };

                    let mut serialized =
                        serde_json::to_string(&tool_output).unwrap_or_else(|_| "{}".to_string());
                    if serialized.chars().count() > TOOL_RESULT_MAX_CHARS {
                        serialized = serialized.chars().take(TOOL_RESULT_MAX_CHARS).collect();
                        serialized.push_str("...(truncated)");
                    }

                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": call_id,
                        "content": serialized,
                    }));
                }
                continue;
            }
        }

        return HttpRunOutcome {
            status: RunStatus::Succeeded,
            turns_used,
            output: last_text,
            truncated: false,
            error: None,
        };
    }

    HttpRunOutcome {
        status: RunStatus::Succeeded,
        turns_used,
        output: last_text,
        truncated: true,
        error: Some(format!("reached max_turns limit ({max_turns})")),
    }
}

fn extract_message_text(message: &Value) -> String {
    if let Some(s) = message.get("content").and_then(Value::as_str) {
        if !s.trim().is_empty() {
            return s.trim().to_string();
        }
    }
    if let Some(parts) = message.get("content").and_then(Value::as_array) {
        let joined: String = parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        if !joined.trim().is_empty() {
            return joined.trim().to_string();
        }
    }
    if let Some(reasoning) = message.get("reasoning_content").and_then(Value::as_str) {
        if !reasoning.trim().is_empty() {
            return reasoning.trim().to_string();
        }
    }
    String::new()
}
