//! OpenAI-compatible HTTP subagent runner supporting single-turn
//! `prompt_response` and bounded ReAct `tool_use` modes.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::blocking::{Client, ClientBuilder};
use reqwest::redirect::Policy;
use serde_json::{json, Value};

use crate::orchestrator::config::{
    now_unix_ms, resolve_and_validate_endpoint, validate_endpoint_url, validate_resolved_ips,
    ApiEndpointConfig,
};
use crate::orchestrator::discovery::redact_secret;
use crate::orchestrator::runner_cli::{
    brief_tool_args, format_wall_clock, human_subagent_tool_label, summarize_tool_result_text,
    truncate_single_line,
};
use crate::orchestrator::runs::{
    ActionCallback, OutputCallback, RunAction, RunStatus, MAX_ACTION_DETAIL_BYTES,
};
use crate::orchestrator::session_store::{
    self, SessionMeta, SessionStore, TranscriptEvent, DEFAULT_MAX_SESSIONS,
    DEFAULT_SESSION_TTL_DAYS,
};
use crate::policy::NodePolicy;

pub const DEFAULT_TOOL_USE_MAX_TURNS: usize = 24;
pub const MAX_TOOL_USE_TURNS: usize = 64;
const TOOL_RESULT_MAX_CHARS: usize = 32_768;
const MAX_TOOL_LOOP_CONTEXT_CHARS: usize = 256_000;
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HTTP_RETRIES: usize = 3;
const MAX_RETRY_AFTER_SECS: u64 = 120;
const RETRY_SLEEP_STEP: Duration = Duration::from_millis(200);
const THOUGHT_PREVIEW_MAX_CHARS: usize = 240;
const LAST_STEP_PROMPT: &str = "You have reached the maximum number of tool turns. Do not call any more tools. Provide a concise final summary of what you completed, what remains, and any blockers.";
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
    pub on_action: Option<ActionCallback>,
    pub run_id: Option<String>,
    pub resume_run_id: Option<String>,
    pub sessions_dir: Option<PathBuf>,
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

fn now_iso8601_utc() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let sod = secs % 86_400;
    let hour = sod / 3600;
    let minute = (sod % 3600) / 60;
    let second = sod % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if month <= 2 { 1 } else { 0 };

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn truncate_detail_bytes(val: Option<&Value>, max_bytes: usize) -> String {
    let Some(v) = val else {
        return String::new();
    };
    let raw = match v {
        Value::Null => return String::new(),
        Value::Object(map) if map.is_empty() => return String::new(),
        Value::String(s) => s.trim().to_string(),
        other => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
    };
    if raw.is_empty() || raw.len() <= max_bytes {
        return raw;
    }
    const SUFFIX: &str = "\n[...truncated]";
    let budget = max_bytes.saturating_sub(SUFFIX.len());
    let mut end = budget.min(raw.len());
    while end > 0 && !raw.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{SUFFIX}", &raw[..end])
}

fn canonicalize_json(val: &Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut sorted = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k.clone(), canonicalize_json(v));
            }
            let mut out = serde_json::Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonicalize_json).collect()),
        other => other.clone(),
    }
}

fn canonical_json_string(val: &Value) -> String {
    serde_json::to_string(&canonicalize_json(val)).unwrap_or_else(|_| val.to_string())
}

pub(crate) fn is_retryable_http_status(status: u16) -> bool {
    matches!(status, 429 | 500 | 502 | 503 | 504)
}

pub(crate) fn parse_retry_after_secs(header_val: Option<&str>) -> Option<u64> {
    let raw = header_val?.trim();
    let secs = raw.parse::<u64>().ok()?;
    Some(secs.min(MAX_RETRY_AFTER_SECS))
}

#[allow(dead_code)]
pub(crate) fn is_context_overflow_error(status: u16, body: &str) -> bool {
    if !matches!(status, 400 | 413 | 422) {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    lower.contains("context length")
        || lower.contains("context_length")
        || lower.contains("maximum context")
        || lower.contains("token limit")
        || lower.contains("too many tokens")
        || lower.contains("context window")
        || lower.contains("prompt is too long")
        || lower.contains("input is too long")
}

fn is_retryable_reqwest_error(err: &reqwest::Error) -> bool {
    let lower = err.to_string().to_ascii_lowercase();
    if lower.contains("tls")
        || lower.contains("ssl")
        || lower.contains("certificate")
        || lower.contains("handshake")
    {
        return false;
    }
    err.is_timeout() || err.is_connect() || err.is_request() || err.is_body()
}

fn compute_retry_delay(attempt: usize, retry_after_secs: Option<u64>) -> Duration {
    if let Some(secs) = retry_after_secs {
        return Duration::from_secs(secs.min(MAX_RETRY_AFTER_SECS));
    }
    let base_secs = 1_u64 << attempt.min(3); // 1s, 2s, 4s, 8s
    let jitter_ms = now_unix_ms() % 250;
    Duration::from_secs(base_secs) + Duration::from_millis(jitter_ms)
}

enum SleepOutcome {
    Completed,
    Cancelled,
    TimedOut,
}

fn sleep_interruptible(
    duration: Duration,
    cancel: &AtomicBool,
    started: Instant,
    total_budget: Duration,
) -> SleepOutcome {
    let wait_until = Instant::now() + duration;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return SleepOutcome::Cancelled;
        }
        let Some(remaining_budget) = total_budget.checked_sub(started.elapsed()) else {
            return SleepOutcome::TimedOut;
        };
        if remaining_budget.is_zero() {
            return SleepOutcome::TimedOut;
        }
        let now = Instant::now();
        if now >= wait_until {
            return SleepOutcome::Completed;
        }
        let step = (wait_until - now)
            .min(remaining_budget)
            .min(RETRY_SLEEP_STEP);
        std::thread::sleep(step);
    }
}

enum ChatSendError {
    Cancelled,
    TimedOut(String),
    Failed(String),
}

#[allow(clippy::too_many_arguments)]
fn send_chat_request_with_retry(
    client: &Client,
    url: &str,
    api_key: Option<&str>,
    extra_headers: &BTreeMap<String, String>,
    request_headers: &[(String, String)],
    body: &mut Value,
    timeout_sec: u64,
    total_budget: Duration,
    started: Instant,
    cancel: &AtomicBool,
) -> Result<String, ChatSendError> {
    let mut attempt: usize = 0;
    let mut stripped_tool_choice = false;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(ChatSendError::Cancelled);
        }
        let Some(remaining) = total_budget.checked_sub(started.elapsed()) else {
            return Err(ChatSendError::TimedOut(format!(
                "HTTP subagent timed out after {timeout_sec}s"
            )));
        };
        if remaining.is_zero() {
            return Err(ChatSendError::TimedOut(format!(
                "HTTP subagent timed out after {timeout_sec}s"
            )));
        }

        let mut http_req = client.post(url).timeout(remaining).json(body);
        if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
            http_req = http_req.bearer_auth(key);
        }
        for (header_name, header_value) in request_headers {
            http_req = http_req.header(header_name.as_str(), header_value.as_str());
        }

        let resp = match http_req.send() {
            Ok(r) => r,
            Err(err) => {
                if attempt < MAX_HTTP_RETRIES && is_retryable_reqwest_error(&err) {
                    let delay = compute_retry_delay(attempt, None);
                    attempt += 1;
                    match sleep_interruptible(delay, cancel, started, total_budget) {
                        SleepOutcome::Completed => continue,
                        SleepOutcome::Cancelled => return Err(ChatSendError::Cancelled),
                        SleepOutcome::TimedOut => {
                            return Err(ChatSendError::TimedOut(format!(
                                "HTTP subagent timed out after {timeout_sec}s"
                            )));
                        }
                    }
                }
                let is_timeout = err.is_timeout();
                let msg = redact_all_secrets(
                    &format!("HTTP request failed: {err}"),
                    api_key,
                    extra_headers,
                );
                return if is_timeout {
                    Err(ChatSendError::TimedOut(msg))
                } else {
                    Err(ChatSendError::Failed(msg))
                };
            }
        };

        let status_code = resp.status();
        let retry_after = parse_retry_after_secs(
            resp.headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
        );
        let resp_text = match read_response_body_capped(resp, MAX_HTTP_RESPONSE_BYTES) {
            Ok(text) => text,
            Err(err) => return Err(ChatSendError::Failed(err)),
        };

        if status_code.is_success() {
            return Ok(resp_text);
        }

        let status_u16 = status_code.as_u16();

        // Compatibility fallback: some OpenAI-compatible gateways reject `tool_choice`.
        if status_u16 == 400
            && !stripped_tool_choice
            && body.get("tool_choice").is_some()
            && resp_text.to_ascii_lowercase().contains("tool_choice")
        {
            if let Some(obj) = body.as_object_mut() {
                obj.remove("tool_choice");
            }
            stripped_tool_choice = true;
            continue;
        }

        if attempt < MAX_HTTP_RETRIES && is_retryable_http_status(status_u16) {
            let delay = compute_retry_delay(attempt, retry_after);
            attempt += 1;
            match sleep_interruptible(delay, cancel, started, total_budget) {
                SleepOutcome::Completed => continue,
                SleepOutcome::Cancelled => return Err(ChatSendError::Cancelled),
                SleepOutcome::TimedOut => {
                    return Err(ChatSendError::TimedOut(format!(
                        "HTTP subagent timed out after {timeout_sec}s"
                    )));
                }
            }
        }

        let preview = error_response_preview(&resp_text);
        let msg = redact_all_secrets(
            &format!("endpoint returned HTTP {status_u16}: {preview}"),
            api_key,
            extra_headers,
        );
        return Err(ChatSendError::Failed(msg));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DoomLoopDecision {
    Allow,
    Warn(String),
    HardStop(String),
}

#[derive(Debug, Default)]
pub(crate) struct DoomLoopTracker {
    last_signature: Option<(String, String)>,
    last_output: Option<String>,
    consecutive_count: usize,
}

impl DoomLoopTracker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn check_before_exec(
        &mut self,
        tool_name: &str,
        canonical_args: &str,
    ) -> DoomLoopDecision {
        if tool_name == "job_output" {
            return DoomLoopDecision::Allow;
        }
        let sig = (tool_name.to_string(), canonical_args.to_string());
        if self.last_signature.as_ref() == Some(&sig) && self.consecutive_count >= 3 {
            self.consecutive_count = self.consecutive_count.saturating_add(1);
            return DoomLoopDecision::HardStop(format!(
                "Doom-loop guard triggered: tool '{tool_name}' was called {} consecutive times with identical arguments without progress. Do NOT repeat this call; switch approach or summarize your findings.",
                self.consecutive_count
            ));
        }
        DoomLoopDecision::Allow
    }

    pub(crate) fn record_result(
        &mut self,
        tool_name: &str,
        canonical_args: &str,
        output: &str,
        is_error: bool,
    ) -> DoomLoopDecision {
        if tool_name == "job_output" {
            return DoomLoopDecision::Allow;
        }
        let sig = (tool_name.to_string(), canonical_args.to_string());
        let same_sig = self.last_signature.as_ref() == Some(&sig);
        let same_output = self.last_output.as_deref() == Some(output);

        if same_sig && (is_error || same_output) {
            self.consecutive_count = self.consecutive_count.saturating_add(1);
            self.last_output = Some(output.to_string());
        } else {
            self.last_signature = Some(sig);
            self.last_output = Some(output.to_string());
            self.consecutive_count = 1;
        }

        if self.consecutive_count == 3 {
            DoomLoopDecision::Warn(format!(
                "\n[Warning: tool '{tool_name}' has now produced the same result or error 3 times in a row with identical arguments. Change your strategy instead of repeating this call.]"
            ))
        } else if self.consecutive_count >= 4 {
            DoomLoopDecision::HardStop(format!(
                "Doom-loop guard triggered: tool '{tool_name}' was called {} consecutive times with identical arguments without progress. Do NOT repeat this call; switch approach or summarize your findings.",
                self.consecutive_count
            ))
        } else {
            DoomLoopDecision::Allow
        }
    }
}

fn persist_seeded_message(store: &SessionStore, msg: &Value, model: &str) {
    let ts = now_iso8601_utc();
    let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
    match role {
        "system" => {
            if let Some(content) = msg.get("content").and_then(Value::as_str) {
                let _ = store.append_event(&TranscriptEvent::SystemPrompt {
                    ts,
                    content: content.to_string(),
                });
            }
        }
        "user" => {
            if let Some(content) = msg.get("content").and_then(Value::as_str) {
                let _ = store.append_event(&TranscriptEvent::UserMessage {
                    ts,
                    content: content.to_string(),
                });
            }
        }
        "assistant" => {
            let content = msg
                .get("content")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let tool_calls = msg.get("tool_calls").and_then(Value::as_array).cloned();
            let _ = store.append_event(&TranscriptEvent::AssistantMessage {
                ts,
                content,
                tool_calls,
                model: Some(model.to_string()),
            });
        }
        "tool" => {
            let tool_call_id = msg
                .get("tool_call_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let content = msg
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let _ = store.append_event(&TranscriptEvent::ToolResult {
                ts,
                tool_call_id,
                tool_name: String::new(),
                content,
                is_error: false,
                duration_ms: 0,
            });
        }
        _ => {}
    }
}

fn finalize_session(
    session_store: Option<&SessionStore>,
    session_meta: &mut Option<SessionMeta>,
    status: &str,
    turns_used: usize,
    error: Option<&str>,
) {
    let Some(store) = session_store else {
        return;
    };
    if let Some(err_msg) = error {
        let _ = store.append_event(&TranscriptEvent::Error {
            ts: now_iso8601_utc(),
            message: err_msg.to_string(),
        });
    }
    if let Some(meta) = session_meta.as_mut() {
        meta.status = status.to_string();
        meta.turn_count = turns_used as u32;
        meta.updated_at = now_iso8601_utc();
        let _ = store.write_meta(meta);
    }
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

    let sessions_dir = req
        .sessions_dir
        .clone()
        .unwrap_or_else(session_store::default_sessions_dir);

    let session_store = if let Some(ref run_id) = req.run_id {
        let _ = session_store::gc_old_sessions(
            &sessions_dir,
            DEFAULT_SESSION_TTL_DAYS,
            DEFAULT_MAX_SESSIONS,
        );
        match SessionStore::open(sessions_dir.clone(), run_id) {
            Ok(store) => Some(store),
            Err(err) => {
                if let Some(cb) = &req.on_output {
                    cb(&format!(
                        "[session] warning: failed to open session store: {err}\n"
                    ));
                }
                None
            }
        }
    } else {
        None
    };

    let mut parent_run_id: Option<String> = None;
    let mut resume_attempts: u32 = 0;
    let mut messages: Vec<Value> = Vec::new();
    let mut context_chars: usize = 0;

    if let Some(ref prev_id) = req.resume_run_id {
        let continuation = if req.prompt.trim().is_empty() {
            None
        } else {
            Some(req.prompt.as_str())
        };
        match session_store::load_messages_for_resume(&sessions_dir, prev_id, continuation) {
            Ok(resume_ctx) => {
                parent_run_id = Some(prev_id.clone());
                resume_attempts = resume_ctx.next_resume_attempts;
                for msg in &resume_ctx.messages {
                    context_chars = context_chars.saturating_add(
                        serde_json::to_string(msg)
                            .map(|s| s.chars().count())
                            .unwrap_or(0),
                    );
                }
                messages = resume_ctx.messages;
            }
            Err(err) => {
                if let Some(ref store) = session_store {
                    let _ = store.append_event(&TranscriptEvent::Error {
                        ts: now_iso8601_utc(),
                        message: err.clone(),
                    });
                }
                return HttpRunOutcome {
                    status: RunStatus::Failed,
                    turns_used: 0,
                    output: String::new(),
                    truncated: false,
                    error: Some(err),
                };
            }
        }
    } else {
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
    }

    let mut session_meta = session_store.as_ref().map(|store| {
        let now_ts = now_iso8601_utc();
        let meta = SessionMeta {
            run_id: store.run_id().to_string(),
            parent_run_id: parent_run_id.clone(),
            endpoint_id: req.endpoint.id.clone(),
            model: req.model.clone(),
            cwd: req.policy.workspace.to_string_lossy().into_owned(),
            read_only: req.policy.read_only,
            allow_shell: req.policy.allow_shell,
            status: "running".to_string(),
            created_at: now_ts.clone(),
            updated_at: now_ts,
            turn_count: 0,
            resume_attempts,
        };
        let _ = store.write_meta(&meta);
        for msg in &messages {
            persist_seeded_message(store, msg, &req.model);
        }
        meta
    });

    let mut turns_used = 0usize;
    let mut last_text = String::new();
    let mut any_tool_calls_made = false;
    let mut doom_loop = DoomLoopTracker::new();

    for turn_idx in 0..max_turns {
        let turn = turn_idx + 1;
        if req.cancel.load(Ordering::Acquire) {
            let err = "run cancelled".to_string();
            finalize_session(
                session_store.as_ref(),
                &mut session_meta,
                "cancelled",
                turns_used,
                Some(&err),
            );
            return HttpRunOutcome {
                status: RunStatus::Cancelled,
                turns_used,
                output: last_text,
                truncated: false,
                error: Some(err),
            };
        }
        let Some(remaining) = total_budget.checked_sub(started.elapsed()) else {
            let err = format!("HTTP subagent timed out after {}s", req.timeout_sec);
            finalize_session(
                session_store.as_ref(),
                &mut session_meta,
                "timed_out",
                turns_used,
                Some(&err),
            );
            return HttpRunOutcome {
                status: RunStatus::TimedOut,
                turns_used,
                output: last_text,
                truncated: false,
                error: Some(err),
            };
        };
        if remaining.is_zero() {
            let err = format!("HTTP subagent timed out after {}s", req.timeout_sec);
            finalize_session(
                session_store.as_ref(),
                &mut session_meta,
                "timed_out",
                turns_used,
                Some(&err),
            );
            return HttpRunOutcome {
                status: RunStatus::TimedOut,
                turns_used,
                output: last_text,
                truncated: false,
                error: Some(err),
            };
        }

        let client = match shared_http_client() {
            Ok(c) => c,
            Err(err) => {
                let msg = redact_all_secrets(&err, api_key, &req.endpoint.extra_headers);
                finalize_session(
                    session_store.as_ref(),
                    &mut session_meta,
                    "failed",
                    turns_used,
                    Some(&msg),
                );
                return HttpRunOutcome {
                    status: RunStatus::Failed,
                    turns_used,
                    output: last_text,
                    truncated: false,
                    error: Some(msg),
                };
            }
        };

        let is_last_step = req.execution_mode == HttpExecutionMode::ToolUse
            && turn == max_turns
            && any_tool_calls_made;
        if is_last_step {
            messages.push(json!({ "role": "user", "content": LAST_STEP_PROMPT }));
            context_chars = context_chars.saturating_add(LAST_STEP_PROMPT.chars().count());
            if let Some(ref store) = session_store {
                let _ = store.append_event(&TranscriptEvent::UserMessage {
                    ts: now_iso8601_utc(),
                    content: LAST_STEP_PROMPT.to_string(),
                });
            }
        }

        let mut body = json!({
            "model": req.model,
            "messages": messages,
        });
        if !tools_payload.is_empty() && !is_last_step {
            body["tools"] = Value::Array(tools_payload.clone());
            body["tool_choice"] = Value::String("auto".to_string());
        }

        turns_used += 1;
        let resp_text = match send_chat_request_with_retry(
            client,
            &url,
            api_key,
            &req.endpoint.extra_headers,
            &request_headers,
            &mut body,
            req.timeout_sec,
            total_budget,
            started,
            &req.cancel,
        ) {
            Ok(text) => text,
            Err(ChatSendError::Cancelled) => {
                let err = "run cancelled".to_string();
                finalize_session(
                    session_store.as_ref(),
                    &mut session_meta,
                    "cancelled",
                    turns_used,
                    Some(&err),
                );
                return HttpRunOutcome {
                    status: RunStatus::Cancelled,
                    turns_used,
                    output: last_text,
                    truncated: false,
                    error: Some(err),
                };
            }
            Err(ChatSendError::TimedOut(msg)) => {
                finalize_session(
                    session_store.as_ref(),
                    &mut session_meta,
                    "timed_out",
                    turns_used,
                    Some(&msg),
                );
                return HttpRunOutcome {
                    status: RunStatus::TimedOut,
                    turns_used,
                    output: last_text,
                    truncated: false,
                    error: Some(msg),
                };
            }
            Err(ChatSendError::Failed(msg)) => {
                finalize_session(
                    session_store.as_ref(),
                    &mut session_meta,
                    "failed",
                    turns_used,
                    Some(&msg),
                );
                return HttpRunOutcome {
                    status: RunStatus::Failed,
                    turns_used,
                    output: last_text,
                    truncated: false,
                    error: Some(msg),
                };
            }
        };

        let parsed: Value = match serde_json::from_str(&resp_text) {
            Ok(v) => v,
            Err(err) => {
                let msg = redact_all_secrets(
                    &format!("invalid JSON response from endpoint: {err}"),
                    api_key,
                    &req.endpoint.extra_headers,
                );
                finalize_session(
                    session_store.as_ref(),
                    &mut session_meta,
                    "failed",
                    turns_used,
                    Some(&msg),
                );
                return HttpRunOutcome {
                    status: RunStatus::Failed,
                    turns_used,
                    output: last_text,
                    truncated: false,
                    error: Some(msg),
                };
            }
        };

        let Some(message) = parsed
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|choice| choice.get("message"))
        else {
            let msg = "endpoint response missing choices[0].message".to_string();
            finalize_session(
                session_store.as_ref(),
                &mut session_meta,
                "failed",
                turns_used,
                Some(&msg),
            );
            return HttpRunOutcome {
                status: RunStatus::Failed,
                turns_used,
                output: last_text,
                truncated: false,
                error: Some(msg),
            };
        };

        if let Some(reasoning) = message
            .get("reasoning_content")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some(cb) = &req.on_output {
                let preview = truncate_single_line(reasoning, THOUGHT_PREVIEW_MAX_CHARS);
                cb(&format!("[thought] {preview}\n"));
            }
        }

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

        if let Some(ref store) = session_store {
            let _ = store.append_event(&TranscriptEvent::AssistantMessage {
                ts: now_iso8601_utc(),
                content: if content.is_empty() {
                    None
                } else {
                    Some(content.clone())
                },
                tool_calls: tool_calls.cloned(),
                model: Some(req.model.clone()),
            });
        }

        if req.execution_mode == HttpExecutionMode::ToolUse && !is_last_step {
            if let Some(calls) = tool_calls {
                any_tool_calls_made = true;
                let assistant_msg_chars = serde_json::to_string(message)
                    .map(|s| s.chars().count())
                    .unwrap_or(0);
                context_chars = context_chars.saturating_add(assistant_msg_chars);
                if context_chars > MAX_TOOL_LOOP_CONTEXT_CHARS {
                    let err = format!(
                        "tool_use context limit exceeded ({MAX_TOOL_LOOP_CONTEXT_CHARS} chars)"
                    );
                    finalize_session(
                        session_store.as_ref(),
                        &mut session_meta,
                        "truncated",
                        turns_used,
                        Some(&err),
                    );
                    return HttpRunOutcome {
                        status: RunStatus::Succeeded,
                        turns_used,
                        output: last_text,
                        truncated: true,
                        error: Some(err),
                    };
                }
                messages.push(message.clone());
                for call in calls {
                    if req.cancel.load(Ordering::Acquire) {
                        let err = "run cancelled during tool execution".to_string();
                        finalize_session(
                            session_store.as_ref(),
                            &mut session_meta,
                            "cancelled",
                            turns_used,
                            Some(&err),
                        );
                        return HttpRunOutcome {
                            status: RunStatus::Cancelled,
                            turns_used,
                            output: last_text,
                            truncated: false,
                            error: Some(err),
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

                    let args_for_display = parsed_args.as_ref().ok().unwrap_or(raw_args);
                    let tool_label = human_subagent_tool_label(tool_name);
                    let args_summary = brief_tool_args(Some(args_for_display));
                    let args_full =
                        truncate_detail_bytes(Some(args_for_display), MAX_ACTION_DETAIL_BYTES);
                    let canonical_args = canonical_json_string(args_for_display);

                    let start_action = RunAction {
                        key: call_id.clone(),
                        timestamp: format_wall_clock(),
                        level: "RUN".to_string(),
                        tool_name: tool_name.to_string(),
                        tool_label: tool_label.to_string(),
                        args_summary: args_summary.clone(),
                        args_full: args_full.clone(),
                        result_summary: String::new(),
                        result_full: String::new(),
                        duration_ms: None,
                        running: true,
                    };
                    if let Some(cb) = &req.on_action {
                        cb(start_action.clone());
                    }
                    if let Some(ref store) = session_store {
                        let _ = store.append_action(&start_action);
                        let _ = store.append_event(&TranscriptEvent::ToolStart {
                            ts: now_iso8601_utc(),
                            tool_call_id: call_id.clone(),
                            tool_name: tool_name.to_string(),
                            args_summary: args_summary.clone(),
                        });
                    }
                    if let Some(cb) = &req.on_output {
                        if args_summary.is_empty() {
                            cb(&format!("▸ {tool_label}\n"));
                        } else {
                            cb(&format!("▸ {tool_label} {args_summary}\n"));
                        }
                    }

                    let tool_started = Instant::now();
                    let (tool_output, is_error, hard_stopped) = match doom_loop
                        .check_before_exec(tool_name, &canonical_args)
                    {
                        DoomLoopDecision::HardStop(stop_msg) => {
                            (json!({ "error": stop_msg }), true, true)
                        }
                        DoomLoopDecision::Allow | DoomLoopDecision::Warn(_) => {
                            if !is_subagent_tool_allowed(tool_name, &subagent_policy) {
                                (
                                    json!({
                                        "error": format!("tool '{tool_name}' is not permitted for subagents")
                                    }),
                                    true,
                                    false,
                                )
                            } else {
                                match parsed_args {
                                    Err(err) => (json!({ "error": err }), true, false),
                                    Ok(args_val) => {
                                        match crate::tools::call_tool_for_dispatched_subagent(
                                            &subagent_policy,
                                            tool_name,
                                            &args_val,
                                        ) {
                                            Ok(val) => (val, false, false),
                                            Err(err) => (json!({ "error": err }), true, false),
                                        }
                                    }
                                }
                            }
                        }
                    };
                    let elapsed_ms = tool_started.elapsed().as_millis() as u64;

                    let mut serialized =
                        serde_json::to_string(&tool_output).unwrap_or_else(|_| "{}".to_string());
                    if !hard_stopped {
                        if let DoomLoopDecision::Warn(warn_msg) = doom_loop.record_result(
                            tool_name,
                            &canonical_args,
                            &serialized,
                            is_error,
                        ) {
                            serialized.push_str(&warn_msg);
                        }
                    }
                    if serialized.chars().count() > TOOL_RESULT_MAX_CHARS {
                        serialized = serialized.chars().take(TOOL_RESULT_MAX_CHARS).collect();
                        serialized.push_str("...(truncated)");
                    }

                    let result_summary = summarize_tool_result_text(Some(&tool_output), is_error);
                    let result_full =
                        truncate_detail_bytes(Some(&tool_output), MAX_ACTION_DETAIL_BYTES);
                    let end_action = RunAction {
                        key: call_id.clone(),
                        timestamp: format_wall_clock(),
                        level: if is_error { "ERR" } else { "TOOL" }.to_string(),
                        tool_name: tool_name.to_string(),
                        tool_label: tool_label.to_string(),
                        args_summary: args_summary.clone(),
                        args_full,
                        result_summary: result_summary.clone(),
                        result_full,
                        duration_ms: Some(elapsed_ms),
                        running: false,
                    };
                    if let Some(cb) = &req.on_action {
                        cb(end_action.clone());
                    }
                    if let Some(ref store) = session_store {
                        let _ = store.append_action(&end_action);
                        let _ = store.append_event(&TranscriptEvent::ToolResult {
                            ts: now_iso8601_utc(),
                            tool_call_id: call_id.clone(),
                            tool_name: tool_name.to_string(),
                            content: serialized.clone(),
                            is_error,
                            duration_ms: elapsed_ms,
                        });
                    }
                    if let Some(cb) = &req.on_output {
                        let marker = if is_error { "✕" } else { "✓" };
                        cb(&format!(
                            "{marker} {tool_label} ({elapsed_ms}ms): {result_summary}\n"
                        ));
                    }

                    let remaining_budget =
                        MAX_TOOL_LOOP_CONTEXT_CHARS.saturating_sub(context_chars);
                    if remaining_budget == 0 {
                        let err = format!(
                            "tool_use context limit exceeded ({MAX_TOOL_LOOP_CONTEXT_CHARS} chars)"
                        );
                        finalize_session(
                            session_store.as_ref(),
                            &mut session_meta,
                            "truncated",
                            turns_used,
                            Some(&err),
                        );
                        return HttpRunOutcome {
                            status: RunStatus::Succeeded,
                            turns_used,
                            output: last_text,
                            truncated: true,
                            error: Some(err),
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
                        let err = format!(
                            "tool_use context limit exceeded ({MAX_TOOL_LOOP_CONTEXT_CHARS} chars)"
                        );
                        finalize_session(
                            session_store.as_ref(),
                            &mut session_meta,
                            "truncated",
                            turns_used,
                            Some(&err),
                        );
                        return HttpRunOutcome {
                            status: RunStatus::Succeeded,
                            turns_used,
                            output: last_text,
                            truncated: true,
                            error: Some(err),
                        };
                    }
                    context_chars = context_chars.saturating_add(added_chars);

                    messages.push(json!({
                        "role": "tool",
                        "tool_call_id": call_id,
                        "content": serialized,
                    }));
                }
                if let (Some(ref store), Some(ref mut meta)) = (&session_store, &mut session_meta) {
                    meta.turn_count = turns_used as u32;
                    meta.updated_at = now_iso8601_utc();
                    let _ = store.write_meta(meta);
                }
                continue;
            }
        }

        finalize_session(
            session_store.as_ref(),
            &mut session_meta,
            "succeeded",
            turns_used,
            None,
        );
        return HttpRunOutcome {
            status: RunStatus::Succeeded,
            turns_used,
            output: last_text,
            truncated: false,
            error: None,
        };
    }

    let err = format!("reached max_turns limit ({max_turns})");
    finalize_session(
        session_store.as_ref(),
        &mut session_meta,
        "truncated",
        turns_used,
        Some(&err),
    );
    HttpRunOutcome {
        status: RunStatus::Succeeded,
        turns_used,
        output: last_text,
        truncated: true,
        error: Some(err),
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
            default_execution_mode: None,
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
            on_action: None,
            run_id: None,
            resume_run_id: None,
            sessions_dir: None,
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

    #[test]
    fn test_is_retryable_status_and_retry_after_cap() {
        for status in [429, 500, 502, 503, 504] {
            assert!(
                is_retryable_http_status(status),
                "status {status} should be retryable"
            );
        }
        for status in [200, 400, 401, 403, 404, 413, 422] {
            assert!(
                !is_retryable_http_status(status),
                "status {status} should not be retryable"
            );
        }

        assert_eq!(parse_retry_after_secs(None), None);
        assert_eq!(parse_retry_after_secs(Some("not-a-number")), None);
        assert_eq!(parse_retry_after_secs(Some(" 15 ")), Some(15));
        assert_eq!(parse_retry_after_secs(Some("120")), Some(120));
        assert_eq!(parse_retry_after_secs(Some("999")), Some(120));
        assert_eq!(
            compute_retry_delay(0, Some(999)),
            Duration::from_secs(MAX_RETRY_AFTER_SECS)
        );
    }

    #[test]
    fn test_is_context_overflow_error() {
        assert!(is_context_overflow_error(
            400,
            "This model's maximum context length is 128000 tokens"
        ));
        assert!(is_context_overflow_error(
            413,
            "Payload rejected: too many tokens in prompt"
        ));
        assert!(is_context_overflow_error(
            422,
            "Request exceeded token limit for context window"
        ));
        assert!(!is_context_overflow_error(500, "maximum context length"));
        assert!(!is_context_overflow_error(400, "invalid api key"));
    }

    #[test]
    fn test_doom_loop_tracker_warn_hard_stop_and_job_output_exempt() {
        let mut tracker = DoomLoopTracker::new();
        let args = canonical_json_string(&json!({ "path": "src/lib.rs" }));

        // Calls 1 & 2 with identical error allow.
        assert_eq!(
            tracker.check_before_exec("read_file", &args),
            DoomLoopDecision::Allow
        );
        assert_eq!(
            tracker.record_result("read_file", &args, "err1", true),
            DoomLoopDecision::Allow
        );

        assert_eq!(
            tracker.check_before_exec("read_file", &args),
            DoomLoopDecision::Allow
        );
        assert_eq!(
            tracker.record_result("read_file", &args, "err2", true),
            DoomLoopDecision::Allow
        );

        // Call 3 warns.
        assert_eq!(
            tracker.check_before_exec("read_file", &args),
            DoomLoopDecision::Allow
        );
        assert!(matches!(
            tracker.record_result("read_file", &args, "err3", true),
            DoomLoopDecision::Warn(_)
        ));

        // Call 4 hard-stops BEFORE execution.
        assert!(matches!(
            tracker.check_before_exec("read_file", &args),
            DoomLoopDecision::HardStop(_)
        ));

        // Switching tool resets the streak.
        let other_args = canonical_json_string(&json!({ "path": "Cargo.toml" }));
        assert_eq!(
            tracker.check_before_exec("read_file", &other_args),
            DoomLoopDecision::Allow
        );
        assert_eq!(
            tracker.record_result("read_file", &other_args, "ok", false),
            DoomLoopDecision::Allow
        );

        // `job_output` is always exempt even when repeated identically.
        let job_args = canonical_json_string(&json!({ "job_id": "j1" }));
        for _ in 0..6 {
            assert_eq!(
                tracker.check_before_exec("job_output", &job_args),
                DoomLoopDecision::Allow
            );
            assert_eq!(
                tracker.record_result("job_output", &job_args, "still running", false),
                DoomLoopDecision::Allow
            );
        }
    }

    #[test]
    fn test_default_and_max_tool_turns_raised() {
        assert_eq!(DEFAULT_TOOL_USE_MAX_TURNS, 24);
        assert_eq!(MAX_TOOL_USE_TURNS, 64);
    }
}
