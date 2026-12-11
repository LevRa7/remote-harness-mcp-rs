//! OpenAI-compatible HTTP subagent runner supporting single-turn
//! `prompt_response` and bounded ReAct `tool_use` modes.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use reqwest::blocking::{Client, ClientBuilder};
use reqwest::redirect::Policy;
use serde_json::{json, Value};

use crate::orchestrator::config::{
    now_unix_ms, resolve_and_validate_endpoint, validate_endpoint_url, validate_resolved_ips,
    ApiEndpointConfig,
};
use crate::orchestrator::discovery::redact_secret;
use crate::orchestrator::runs::{OutputCallback, RunStatus};
use crate::policy::NodePolicy;

pub const DEFAULT_TOOL_USE_MAX_TURNS: usize = 8;
pub const MAX_TOOL_USE_TURNS: usize = 16;
const TOOL_RESULT_MAX_CHARS: usize = 32_768;
const MAX_TOOL_LOOP_CONTEXT_CHARS: usize = 256_000;
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum number of upstream error-body characters included in an error.
const HTTP_ERROR_PREVIEW_MAX_CHARS: usize = 160;
/// Cap on HTTP response body bytes read from an upstream endpoint to prevent OOM.
const MAX_HTTP_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const USER_AGENT: &str = concat!("remote-harness-mcp/", env!("CARGO_PKG_VERSION"));

fn read_response_body_capped(
    resp: reqwest::blocking::Response,
    max_bytes: usize,
) -> Result<String, String> {
    use std::io::Read;
    let mut buf = Vec::new();
    resp.take(max_bytes as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed to read HTTP response body: {e}"))?;
    if buf.len() > max_bytes {
        return Err(format!(
            "upstream HTTP response exceeded {max_bytes} byte limit"
        ));
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Process-wide blocking HTTP client, reused across endpoint requests.
///
/// Redirects are never followed (SEC-07), and no global request timeout is
/// baked in: each `RequestBuilder` applies its own remaining run budget.
static HTTP_CLIENT: OnceLock<Result<Client, String>> = OnceLock::new();

/// SEC-07: reqwest DNS resolver that re-validates every answer at connect time.
///
/// [`resolve_and_validate_endpoint`] fails fast before a request is built, but
/// that check and the actual connection are separated by a DNS re-resolution.
/// A short-TTL rebinding answer could therefore swap in a private/link-local/
/// metadata target in between. Routing resolution through this type closes the
/// TOCTOU window: every address reqwest is about to dial must pass
/// [`validate_resolved_ips`], and an empty answer fails closed.
struct SsrfSafeDnsResolver;

impl reqwest::dns::Resolve for SsrfSafeDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let host = name.as_str().to_string();
            // Port 0 lets reqwest substitute the scheme/URL port afterwards.
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0_u16))
                .await
                .map_err(|err| format!("failed to resolve endpoint host '{host}': {err}"))?
                .collect();
            validate_resolved_ips(&host, addrs.iter().map(SocketAddr::ip))?;
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

fn http_client_builder() -> ClientBuilder {
    Client::builder()
        .redirect(Policy::none())
        .dns_resolver(Arc::new(SsrfSafeDnsResolver))
        .user_agent(USER_AGENT)
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
}

fn shared_http_client() -> Result<&'static Client, String> {
    match HTTP_CLIENT.get_or_init(|| {
        http_client_builder()
            .build()
            .map_err(|err| format!("failed to build HTTP client: {err}"))
    }) {
        Ok(client) => Ok(client),
        Err(err) => Err(err.clone()),
    }
}

/// Build the bounded preview shown for a non-success upstream response.
fn error_response_preview(body: &str) -> String {
    body.chars().take(HTTP_ERROR_PREVIEW_MAX_CHARS).collect()
}

pub(crate) fn redact_all_secrets(
    text: &str,
    api_key: Option<&str>,
    extra_headers: &BTreeMap<String, String>,
) -> String {
    let mut out = redact_secret(text, api_key);
    let mut secrets: Vec<&str> = extra_headers
        .values()
        .map(String::as_str)
        .map(str::trim)
        .filter(|v| v.len() >= 6)
        .collect();
    secrets.sort_unstable_by_key(|a| std::cmp::Reverse(a.len()));
    for secret in secrets {
        out = out.replace(secret, "<redacted>");
    }
    out
}

static SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_session_id() -> String {
    let seq = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("rhm-{}-{seq}", now_unix_ms())
}

fn is_opencode_url(base_url: &str) -> bool {
    let lower = base_url.trim().to_ascii_lowercase();
    let rest = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(&lower);
    let authority = rest.split('/').next().unwrap_or("");
    let host = if authority.starts_with('[') {
        authority
            .find(']')
            .map(|end| &authority[..=end])
            .unwrap_or(authority)
    } else {
        authority.split(':').next().unwrap_or(authority)
    };
    host == "opencode.ai" || host.ends_with(".opencode.ai")
}

/// Build the resolved outbound HTTP headers for an endpoint call.
///
/// - Always includes `User-Agent: remote-harness-mcp/<version>` unless overridden in `extra_headers`.
/// - Applies all `endpoint.extra_headers`, replacing `{{session_id}}` in values with `session_id`.
/// - Automatically attaches `x-opencode-session: <session_id>` for `opencode.ai` endpoints when
///   not already present in `extra_headers`.
pub(crate) fn build_request_headers(
    endpoint: &ApiEndpointConfig,
    session_id: &str,
) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    let mut has_user_agent = false;
    let mut has_opencode_session = false;

    for (raw_key, raw_val) in &endpoint.extra_headers {
        let key = raw_key.trim();
        if key.is_empty() {
            continue;
        }
        let lower = key.to_ascii_lowercase();
        if lower == "user-agent" {
            has_user_agent = true;
        }
        if lower == "x-opencode-session" {
            has_opencode_session = true;
        }
        let val = raw_val.replace("{{session_id}}", session_id);
        headers.push((key.to_string(), val));
    }

    if !has_user_agent {
        headers.insert(0, ("User-Agent".to_string(), USER_AGENT.to_string()));
    }

    if is_opencode_url(&endpoint.base_url) && !has_opencode_session {
        headers.push(("x-opencode-session".to_string(), session_id.to_string()));
    }

    headers
}

#[derive(Debug, PartialEq)]
pub(crate) enum DecisionRoute {
    ChatCompletions,
    Decisions(Value),
    InvalidDecisionPrompt(String),
}

fn is_decision_model_name(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    let leaf = lower.rsplit('/').next().unwrap_or(&lower);
    leaf.starts_with("jev-") || lower.contains("-decision")
}

/// Detect whether the request targets a System One / Decision model (`/decisions`)
/// and build the JSON payload preserving any extra top-level fields (such as `assets`).
pub(crate) fn prepare_decision_request(model: &str, prompt: &str) -> DecisionRoute {
    let trimmed = prompt.trim();
    if let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(trimmed) {
        if obj.contains_key("state") && obj.contains_key("questions") {
            obj.insert("model".to_string(), Value::String(model.to_string()));
            return DecisionRoute::Decisions(Value::Object(obj));
        }
    }
    if is_decision_model_name(model) {
        return DecisionRoute::InvalidDecisionPrompt(format!(
            "decision model '{model}' requires a JSON object prompt with \"state\" and \"questions\" keys"
        ));
    }
    DecisionRoute::ChatCompletions
}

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

    // SEC-07: resolve the endpoint host and reject private/link-local/metadata
    // destinations before opening any connection.
    if let Err(err) = resolve_and_validate_endpoint(&base_url) {
        return HttpRunOutcome {
            status: RunStatus::Failed,
            turns_used: 0,
            output: String::new(),
            truncated: false,
            error: Some(redact_all_secrets(
                &err,
                api_key,
                &req.endpoint.extra_headers,
            )),
        };
    }

    let session_id = next_session_id();
    let request_headers = build_request_headers(&req.endpoint, &session_id);
    let started = Instant::now();
    let total_budget = Duration::from_secs(if req.timeout_sec == 0 {
        crate::orchestrator::config::MAX_TIMEOUT_SEC_CAP
    } else {
        req.timeout_sec
    });

    match prepare_decision_request(&req.model, &req.prompt) {
        DecisionRoute::Decisions(decision_body) => {
            return run_decisions_request(
                &base_url,
                api_key,
                &req.endpoint.extra_headers,
                &request_headers,
                &decision_body,
                req.timeout_sec,
                total_budget,
                started,
                &req.cancel,
                req.on_output.as_ref(),
            );
        }
        DecisionRoute::InvalidDecisionPrompt(err) => {
            return HttpRunOutcome {
                status: RunStatus::Failed,
                turns_used: 0,
                output: String::new(),
                truncated: false,
                error: Some(err),
            };
        }
        DecisionRoute::ChatCompletions => {}
    }

    let url = format!("{base_url}/chat/completions");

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
    let mut context_chars = 0usize;
    if let Some(sys) = req
        .system_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        context_chars = context_chars.saturating_add(sys.chars().count());
        messages.push(json!({ "role": "system", "content": sys }));
    }
    context_chars = context_chars.saturating_add(req.prompt.chars().count());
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

        let client = match shared_http_client() {
            Ok(c) => c,
            Err(err) => {
                return HttpRunOutcome {
                    status: RunStatus::Failed,
                    turns_used,
                    output: last_text,
                    truncated: false,
                    error: Some(redact_all_secrets(
                        &err,
                        api_key,
                        &req.endpoint.extra_headers,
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

        let mut http_req = client.post(&url).timeout(remaining).json(&body);
        if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
            http_req = http_req.bearer_auth(key);
        }
        for (header_name, header_value) in &request_headers {
            http_req = http_req.header(header_name.as_str(), header_value.as_str());
        }

        turns_used += 1;
        let resp = match http_req.send() {
            Ok(r) => r,
            Err(err) => {
                let is_timeout = err.is_timeout();
                let msg = redact_all_secrets(
                    &format!("HTTP request failed: {err}"),
                    api_key,
                    &req.endpoint.extra_headers,
                );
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
        let resp_text = match read_response_body_capped(resp, MAX_HTTP_RESPONSE_BYTES) {
            Ok(text) => text,
            Err(err) => {
                return HttpRunOutcome {
                    status: RunStatus::Failed,
                    turns_used,
                    output: last_text,
                    truncated: false,
                    error: Some(err),
                };
            }
        };
        if !status_code.is_success() {
            let preview = error_response_preview(&resp_text);
            let msg = redact_all_secrets(
                &format!("endpoint returned HTTP {}: {preview}", status_code.as_u16()),
                api_key,
                &req.endpoint.extra_headers,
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
                    error: Some(redact_all_secrets(
                        &format!("invalid JSON response from endpoint: {err}"),
                        api_key,
                        &req.endpoint.extra_headers,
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
                let assistant_msg_chars = serde_json::to_string(message)
                    .map(|s| s.chars().count())
                    .unwrap_or(0);
                context_chars = context_chars.saturating_add(assistant_msg_chars);
                if context_chars > MAX_TOOL_LOOP_CONTEXT_CHARS {
                    return HttpRunOutcome {
                        status: RunStatus::Succeeded,
                        turns_used,
                        output: last_text,
                        truncated: true,
                        error: Some(format!(
                            "tool_use context limit exceeded ({MAX_TOOL_LOOP_CONTEXT_CHARS} chars)"
                        )),
                    };
                }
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
                    let parsed_args: Result<Value, String> = match raw_args {
                        Value::String(s) if s.trim().is_empty() => Ok(json!({})),
                        Value::String(s) => serde_json::from_str::<Value>(s).map_err(|e| {
                            format!("invalid JSON arguments for tool '{tool_name}': {e}")
                        }),
                        Value::Object(_) => Ok(raw_args.clone()),
                        Value::Null => Ok(json!({})),
                        _ => Err(format!(
                            "invalid arguments type for tool '{tool_name}': expected JSON object or string"
                        )),
                    };

                    let tool_output = if !is_subagent_tool_allowed(tool_name, &subagent_policy) {
                        json!({
                            "error": format!("tool '{tool_name}' is not permitted for subagents")
                        })
                    } else {
                        match parsed_args {
                            Err(err) => json!({ "error": err }),
                            Ok(args_val) => match crate::tools::call_tool_for_dispatched_subagent(
                                &subagent_policy,
                                tool_name,
                                &args_val,
                            ) {
                                Ok(val) => val,
                                Err(err) => json!({ "error": err }),
                            },
                        }
                    };

                    let mut serialized =
                        serde_json::to_string(&tool_output).unwrap_or_else(|_| "{}".to_string());
                    if serialized.chars().count() > TOOL_RESULT_MAX_CHARS {
                        serialized = serialized.chars().take(TOOL_RESULT_MAX_CHARS).collect();
                        serialized.push_str("...(truncated)");
                    }

                    let remaining_budget =
                        MAX_TOOL_LOOP_CONTEXT_CHARS.saturating_sub(context_chars);
                    if remaining_budget == 0 {
                        return HttpRunOutcome {
                            status: RunStatus::Succeeded,
                            turns_used,
                            output: last_text,
                            truncated: true,
                            error: Some(format!(
                                "tool_use context limit exceeded ({MAX_TOOL_LOOP_CONTEXT_CHARS} chars)"
                            )),
                        };
                    }
                    let added_chars = serialized.chars().count();
                    if added_chars > remaining_budget {
                        serialized = serialized.chars().take(remaining_budget).collect();
                        serialized.push_str("...(truncated)");
                        messages.push(json!({
                            "role": "tool",
                            "tool_call_id": call_id,
                            "content": serialized,
                        }));
                        return HttpRunOutcome {
                            status: RunStatus::Succeeded,
                            turns_used,
                            output: last_text,
                            truncated: true,
                            error: Some(format!(
                                "tool_use context limit exceeded ({MAX_TOOL_LOOP_CONTEXT_CHARS} chars)"
                            )),
                        };
                    }
                    context_chars = context_chars.saturating_add(added_chars);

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

#[allow(clippy::too_many_arguments)]
fn run_decisions_request(
    base_url: &str,
    api_key: Option<&str>,
    extra_headers: &BTreeMap<String, String>,
    request_headers: &[(String, String)],
    decision_body: &Value,
    timeout_sec: u64,
    total_budget: Duration,
    started: Instant,
    cancel: &AtomicBool,
    on_output: Option<&OutputCallback>,
) -> HttpRunOutcome {
    if cancel.load(Ordering::Acquire) {
        return HttpRunOutcome {
            status: RunStatus::Cancelled,
            turns_used: 0,
            output: String::new(),
            truncated: false,
            error: Some("run cancelled".to_string()),
        };
    }

    let Some(remaining) = total_budget.checked_sub(started.elapsed()) else {
        return HttpRunOutcome {
            status: RunStatus::TimedOut,
            turns_used: 0,
            output: String::new(),
            truncated: false,
            error: Some(format!("HTTP subagent timed out after {timeout_sec}s")),
        };
    };
    if remaining.is_zero() {
        return HttpRunOutcome {
            status: RunStatus::TimedOut,
            turns_used: 0,
            output: String::new(),
            truncated: false,
            error: Some(format!("HTTP subagent timed out after {timeout_sec}s")),
        };
    }

    let client = match shared_http_client() {
        Ok(c) => c,
        Err(err) => {
            return HttpRunOutcome {
                status: RunStatus::Failed,
                turns_used: 0,
                output: String::new(),
                truncated: false,
                error: Some(redact_all_secrets(&err, api_key, extra_headers)),
            };
        }
    };

    let decision_path =
        if is_opencode_url(base_url) || base_url.to_ascii_lowercase().contains("typesafe.ai") {
            "/systemone"
        } else {
            "/decisions"
        };
    let url = format!("{base_url}{decision_path}");
    let mut http_req = client.post(&url).timeout(remaining).json(decision_body);
    if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        http_req = http_req.bearer_auth(key);
    }
    for (header_name, header_value) in request_headers {
        http_req = http_req.header(header_name.as_str(), header_value.as_str());
    }

    let resp = match http_req.send() {
        Ok(r) => r,
        Err(err) => {
            let is_timeout = err.is_timeout();
            let msg = redact_all_secrets(
                &format!("HTTP request failed: {err}"),
                api_key,
                extra_headers,
            );
            return HttpRunOutcome {
                status: if is_timeout {
                    RunStatus::TimedOut
                } else {
                    RunStatus::Failed
                },
                turns_used: 1,
                output: String::new(),
                truncated: false,
                error: Some(msg),
            };
        }
    };

    let status_code = resp.status();
    let resp_text = match read_response_body_capped(resp, MAX_HTTP_RESPONSE_BYTES) {
        Ok(text) => text,
        Err(err) => {
            return HttpRunOutcome {
                status: RunStatus::Failed,
                turns_used: 1,
                output: String::new(),
                truncated: false,
                error: Some(err),
            };
        }
    };
    if !status_code.is_success() {
        let preview = error_response_preview(&resp_text);
        let msg = redact_all_secrets(
            &format!("endpoint returned HTTP {}: {preview}", status_code.as_u16()),
            api_key,
            extra_headers,
        );
        return HttpRunOutcome {
            status: RunStatus::Failed,
            turns_used: 1,
            output: String::new(),
            truncated: false,
            error: Some(msg),
        };
    }

    let parsed: Value = match serde_json::from_str(&resp_text) {
        Ok(v) => v,
        Err(err) => {
            return HttpRunOutcome {
                status: RunStatus::Failed,
                turns_used: 1,
                output: String::new(),
                truncated: false,
                error: Some(redact_all_secrets(
                    &format!("invalid JSON response from endpoint: {err}"),
                    api_key,
                    extra_headers,
                )),
            };
        }
    };

    let pretty = serde_json::to_string_pretty(&parsed).unwrap_or(resp_text);
    if let Some(cb) = on_output {
        cb(&pretty);
    }

    HttpRunOutcome {
        status: RunStatus::Succeeded,
        turns_used: 1,
        output: pretty,
        truncated: false,
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::orchestrator::config::{sanitize_extra_headers, AgentRole};

    fn sample_endpoint(
        base_url: &str,
        extra_headers: BTreeMap<String, String>,
    ) -> ApiEndpointConfig {
        ApiEndpointConfig {
            id: "test-ep".to_string(),
            name: "Test Endpoint".to_string(),
            base_url: base_url.to_string(),
            api_key: Some("sk-test-1234567890".to_string()),
            extra_headers,
            enabled: true,
            discovered_models: Vec::new(),
            allowed_models: Vec::new(),
            default_model: None,
            role: AgentRole::Coding,
            last_test_ok: None,
            last_test_latency_ms: None,
            last_error: None,
        }
    }

    #[test]
    fn extra_headers_and_session_id_interpolation() {
        let mut extra = BTreeMap::new();
        extra.insert(
            "X-Trace-Session".to_string(),
            "trace-{{session_id}}".to_string(),
        );
        extra.insert("X-App-Name".to_string(), "rhm-test".to_string());
        extra.insert("X-Custom-Token".to_string(), "super-secret-val".to_string());

        let ep = sample_endpoint("https://api.example.com/v1", extra);
        let headers = build_request_headers(&ep, "rhm-1700000000000-42");

        assert!(headers
            .iter()
            .any(|(k, v)| k == "User-Agent" && v == USER_AGENT));
        assert!(headers
            .iter()
            .any(|(k, v)| k == "X-Trace-Session" && v == "trace-rhm-1700000000000-42"));
        assert!(headers
            .iter()
            .any(|(k, v)| k == "X-App-Name" && v == "rhm-test"));
        assert!(!headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("x-opencode-session")));

        let sanitized = sanitize_extra_headers(&ep.extra_headers);
        assert_eq!(
            sanitized.get("X-Custom-Token").map(String::as_str),
            Some("<redacted>")
        );
        assert_eq!(
            sanitized.get("X-App-Name").map(String::as_str),
            Some("rhm-test")
        );
    }

    #[test]
    fn opencode_session_header_auto_attached_for_opencode_ai() {
        let ep = sample_endpoint("https://OPENCODE.AI/zen/go/v1", BTreeMap::new());
        let headers = build_request_headers(&ep, "rhm-1700000000000-7");
        assert!(headers
            .iter()
            .any(|(k, v)| k == "x-opencode-session" && v == "rhm-1700000000000-7"));

        // Subdomain match should also attach automatically.
        let sub_ep = sample_endpoint("https://api.opencode.ai/v1", BTreeMap::new());
        let sub_headers = build_request_headers(&sub_ep, "rhm-1700000000000-8");
        assert!(sub_headers
            .iter()
            .any(|(k, v)| k == "x-opencode-session" && v == "rhm-1700000000000-8"));

        // Explicit x-opencode-session in extra_headers must be preserved without duplication.
        let mut custom = BTreeMap::new();
        custom.insert(
            "X-OpenCode-Session".to_string(),
            "custom-{{session_id}}".to_string(),
        );
        let custom_ep = sample_endpoint("https://opencode.ai/zen/go/v1", custom);
        let custom_headers = build_request_headers(&custom_ep, "rhm-1700000000000-9");
        let matching: Vec<_> = custom_headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("x-opencode-session"))
            .collect();
        assert_eq!(matching.len(), 1);
        assert_eq!(matching[0].1, "custom-rhm-1700000000000-9");
    }

    #[test]
    fn decision_model_detection_and_payload_building() {
        let prompt = serde_json::to_string(&json!({
            "state": { "budget": 500, "risk": "low" },
            "questions": [
                { "id": "q1", "text": "Approve deployment?" }
            ],
            "assets": [
                { "name": "diff.patch", "mime": "text/plain" }
            ]
        }))
        .unwrap();

        let route = prepare_decision_request("jev-1.14", &prompt);
        match route {
            DecisionRoute::Decisions(payload) => {
                assert_eq!(payload["model"], json!("jev-1.14"));
                assert_eq!(payload["state"]["budget"], json!(500));
                assert_eq!(payload["questions"][0]["id"], json!("q1"));
                assert_eq!(payload["assets"][0]["name"], json!("diff.patch"));
            }
            other => panic!("expected DecisionRoute::Decisions, got {other:?}"),
        }

        // Named decision model (`*-decision*`) with state + questions routes to /decisions.
        let gemini_route = prepare_decision_request("gemini-decision-1", &prompt);
        assert!(
            matches!(gemini_route, DecisionRoute::Decisions(ref v) if v["model"] == "gemini-decision-1")
        );

        // Any model with state + questions JSON prompt routes to /decisions.
        let generic_route = prepare_decision_request("custom-model", &prompt);
        assert!(
            matches!(generic_route, DecisionRoute::Decisions(ref v) if v["model"] == "custom-model")
        );

        // Decision model without state + questions JSON yields an explicit error.
        let bad_route = prepare_decision_request("jev-1.14", "plain text prompt");
        assert!(matches!(bad_route, DecisionRoute::InvalidDecisionPrompt(_)));

        // Standard chat model with normal prompt stays on /chat/completions.
        let chat_route = prepare_decision_request("gpt-4o", "Summarize README.md");
        assert_eq!(chat_route, DecisionRoute::ChatCompletions);
    }

    #[test]
    fn redact_all_secrets_redacts_api_key_and_extra_header_values() {
        let mut extra = BTreeMap::new();
        extra.insert(
            "X-Custom-Token".to_string(),
            "tok_secret_987654".to_string(),
        );
        extra.insert("X-Short".to_string(), "short".to_string());
        extra.insert("X-Empty".to_string(), "   ".to_string());

        let msg =
            "HTTP 401 for key sk-live-abcdef123456 with header tok_secret_987654 and tag short";
        let redacted = redact_all_secrets(msg, Some("sk-live-abcdef123456"), &extra);

        assert!(!redacted.contains("sk-live-abcdef123456"));
        assert!(!redacted.contains("tok_secret_987654"));
        assert!(redacted.contains("short"));
        assert_eq!(
            redacted,
            "HTTP 401 for key <redacted> with header <redacted> and tag short"
        );
    }

    #[test]
    fn error_response_preview_is_truncated_to_160_chars() {
        let ascii = "x".repeat(10_000);
        let preview = error_response_preview(&ascii);
        assert_eq!(preview.chars().count(), 160);
        assert_eq!(preview.len(), 160);

        // Truncation is char-based so multibyte bodies cannot split a codepoint.
        let unicode = "участок".repeat(1_000);
        let preview = error_response_preview(&unicode);
        assert_eq!(preview.chars().count(), 160);
        assert!(unicode.starts_with(&preview));

        assert_eq!(error_response_preview("short body"), "short body");
    }

    #[test]
    fn shared_client_builder_blocks_redirect_following() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
        let addr = listener.local_addr().expect("listener addr");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let mut buf = [0_u8; 1024];
            let _ = stream.read(&mut buf);
            let response = b"HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(response);
        });

        let client = http_client_builder()
            .no_proxy()
            .build()
            .expect("build redirect-blocking client");
        let resp = client
            .get(format!("http://{addr}/redirect"))
            .timeout(Duration::from_secs(5))
            .send()
            .expect("send request");
        assert_eq!(resp.status(), reqwest::StatusCode::FOUND);
        assert!(resp.headers().contains_key("location"));
        server.join().expect("join test server");
    }

    #[test]
    fn ssrf_safe_dns_resolver_and_client_builder_enforce_ssrf_validation() {
        use reqwest::dns::{Name, Resolve as _};
        use std::str::FromStr;

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build tokio runtime");
        let resolver = SsrfSafeDnsResolver;

        // The resolver, not just the up-front URL check, must reject a blocked
        // answer at connection time (SEC-07 TOCTOU defense).
        let blocked = match Name::from_str("169.254.169.254") {
            Ok(name) => name,
            Err(_) => panic!("IP literal should be a valid DNS name"),
        };
        let err = runtime
            .block_on(resolver.resolve(blocked))
            .err()
            .expect("resolver must reject the metadata IP");
        let msg = err.to_string();
        assert!(
            msg.contains("blocked SSRF target"),
            "unexpected resolver error: {msg}"
        );

        // Loopback stays permitted for explicitly configured local endpoints.
        let loopback = match Name::from_str("127.0.0.1") {
            Ok(name) => name,
            Err(_) => panic!("IP literal should be a valid DNS name"),
        };
        let addrs: Vec<SocketAddr> = runtime
            .block_on(resolver.resolve(loopback))
            .expect("loopback resolution should be allowed")
            .collect();
        assert!(!addrs.is_empty(), "loopback lookup should return an addr");
        assert!(addrs.iter().all(|addr| addr.ip().is_loopback()));

        // The shared builder must accept and wire in the hardened resolver.
        http_client_builder()
            .no_proxy()
            .build()
            .expect("build SSRF-safe HTTP client");
    }

    #[test]
    fn run_http_rejects_metadata_ssrf_target_before_connecting() {
        let req = HttpRunRequest {
            endpoint: sample_endpoint("https://169.254.169.254/latest/meta-data/", BTreeMap::new()),
            model: "gpt-4o".to_string(),
            prompt: "hello".to_string(),
            system_prompt: None,
            execution_mode: HttpExecutionMode::PromptResponse,
            max_turns: 1,
            timeout_sec: 5,
            policy: NodePolicy::default(),
            cancel: Arc::new(AtomicBool::new(false)),
            on_output: None,
        };

        let outcome = run_http(req);
        assert_eq!(outcome.status, RunStatus::Failed);
        assert_eq!(outcome.turns_used, 0);
        let err = outcome.error.expect("SSRF error");
        assert!(
            err.contains("blocked SSRF target"),
            "unexpected error: {err}"
        );
    }
}
