//! JSON-RPC / MCP request dispatch, wait-progress heartbeats, and log redaction.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use rhm_core::orchestrator::AgentState;
use rhm_core::protocol::{JsonRpcRequest, JsonRpcResponse};
use rhm_core::tools;
use serde_json::{json, Value};
use tokio::task::JoinHandle;

use super::sse::{
    accepts_event_stream, ensure_session, forward_to_session, last_event_id_from,
    replay_sse_response, session_id_from, session_is_streaming, streamable_rpc_sse_response,
    STREAMABLE_HTTP_KEEP_ALIVE_INTERVAL,
};
use super::{
    emit_event, lock_policy, lock_recent_logs, next_tool_call_id, AppState, NodeEvent,
    MAX_RECENT_LOGS, MCP_SESSION_HEADER, PROTOCOL_VERSION,
};

/// Cadence of the MCP `notifications/progress` heartbeats emitted while an
/// `orchestrator_jobs` wait blocks its `tools/call` response. The frames keep
/// MCP clients' idle-timeout watchdogs fed on long waits.
const WAIT_PROGRESS_INTERVAL: Duration = Duration::from_secs(10);
/// Run-snapshot width used to build heartbeat status lines: the orchestrator's
/// full run-ring capacity, so a heartbeat always sees every tracked run.
const WAIT_PROGRESS_RUN_LIMIT: usize = rhm_core::orchestrator::runs::MAX_RUNS;

pub(super) const MAX_FULL_LOG_CHARS: usize = 16_000;
const REDACT_BOUNDARY_SLACK_CHARS: usize = 128;

pub(super) struct RpcOutcome {
    pub response: Option<JsonRpcResponse>,
    pub session_id: Option<String>,
}

/// Build the arguments for a remote MCP `tools/call`.
///
/// The transport is the trust boundary: `_origin` is always overwritten with
/// `"mcp"` so an HTTP caller can never impersonate a local operator and lift
/// the restrictions enforced by `node_control`.
pub(super) fn remote_tool_arguments(params: &Value) -> Value {
    let mut arguments = match params.get("arguments") {
        Some(Value::Object(object)) => Value::Object(object.clone()),
        _ => json!({}),
    };
    if let Some(object) = arguments.as_object_mut() {
        object.insert("_origin".to_string(), json!("mcp"));
    }
    arguments
}

fn cached_tools_list_payload() -> Value {
    type ToolsListCache = Mutex<Option<((u64, u64, u64, u64), Value)>>;
    static CACHED_TOOLS_LIST: std::sync::OnceLock<ToolsListCache> = std::sync::OnceLock::new();
    let cache = CACHED_TOOLS_LIST.get_or_init(|| Mutex::new(None));
    let rev = (
        rhm_core::orchestrator::state_revision(),
        rhm_core::device_bridge::revision(),
        rhm_core::tools_hub::state_revision(),
        rhm_core::gui_agent::state_revision(),
    );
    let mut guard = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((cached_rev, ref payload)) = *guard {
        if cached_rev == rev {
            return payload.clone();
        }
    }
    let payload = json!({ "tools": tools::list_tools() });
    *guard = Some((rev, payload.clone()));
    payload
}

#[allow(clippy::too_many_arguments)]
fn finish_tool_call(
    state: &AppState,
    id: Option<Value>,
    call_id: u64,
    name: &str,
    args_summary: String,
    args_full: String,
    started: Instant,
    result: Result<Value, String>,
) -> JsonRpcResponse {
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let (ok, result_summary) = summarize_tool_result(name, &result);
    let result_full = format_tool_result_full(&result);
    // Redact once and reuse the same values for the in-memory log, tracing,
    // and the emitted event so no sink can leak a credential-shaped token.
    let args_summary = redact_secret_patterns(&args_summary);
    let result_summary = redact_secret_patterns(&result_summary);
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    {
        let mut logs = lock_recent_logs(&state.recent_logs);
        while logs.len() >= MAX_RECENT_LOGS {
            logs.pop_front();
        }
        logs.push_back(json!({
            "call_id": call_id,
            "tool": name,
            "args_summary": &args_summary,
            "args_full": &args_full,
            "result_summary": &result_summary,
            "result_full": &result_full,
            "ok": ok,
            "elapsed_ms": elapsed_ms,
            "ts_ms": ts_ms,
        }));
    }
    tracing::info!(
        call_id,
        tool = %name,
        args = %args_summary,
        ok,
        elapsed_ms,
        result = %result_summary,
        "mcp tools/call"
    );
    if state.on_event.is_some() {
        emit_event(
            state.on_event.as_ref(),
            NodeEvent::ToolCall {
                call_id,
                tool: name.to_string(),
                args_summary,
                args_full,
                result_summary,
                result_full,
                ok,
                elapsed_ms,
            },
        );
    }
    JsonRpcResponse::ok(id, mcp_call_tool_result_for(name, result))
}

/// Start tracking a tool invocation forwarded outside the main `/mcp` dispatch
/// loop (e.g. a standalone `/mcp/<slug>` proxy call). Increments `tool_calls`,
/// allocates a shared `call_id`, and emits `NodeEvent::ToolCallStarted`.
pub(super) fn begin_external_tool_call(
    state: &AppState,
    name: &str,
    arguments: &Value,
) -> (u64, String, String, Instant) {
    state.tool_calls.fetch_add(1, Ordering::Relaxed);
    let call_id = next_tool_call_id();
    let args_summary = summarize_tool_args(arguments);
    let args_full = format_tool_args_full(arguments);
    if state.on_event.is_some() {
        emit_event(
            state.on_event.as_ref(),
            NodeEvent::ToolCallStarted {
                call_id,
                tool: name.to_string(),
                args_summary: redact_secret_patterns(&args_summary),
                args_full: args_full.clone(),
            },
        );
    }
    (call_id, args_summary, args_full, Instant::now())
}

/// Record a completed external/proxied tool invocation into `recent_logs`,
/// `tracing`, and `NodeEvent::ToolCall` so it appears in `rhm logs`, Desktop
/// Logs, and Web Dashboard Logs identically to native `/mcp` calls.
#[allow(clippy::too_many_arguments)]
pub(super) fn record_external_tool_call(
    state: &AppState,
    call_id: u64,
    name: &str,
    args_summary: String,
    args_full: String,
    started: Instant,
    result: Result<Value, String>,
    source: &str,
) {
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let (ok, result_summary) = summarize_tool_result(name, &result);
    let result_full = format_tool_result_full(&result);
    let args_summary = redact_secret_patterns(&args_summary);
    let result_summary = redact_secret_patterns(&result_summary);
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    {
        let mut logs = lock_recent_logs(&state.recent_logs);
        while logs.len() >= MAX_RECENT_LOGS {
            logs.pop_front();
        }
        logs.push_back(json!({
            "call_id": call_id,
            "tool": name,
            "source": source,
            "args_summary": &args_summary,
            "args_full": &args_full,
            "result_summary": &result_summary,
            "result_full": &result_full,
            "ok": ok,
            "elapsed_ms": elapsed_ms,
            "ts_ms": ts_ms,
        }));
    }
    tracing::info!(
        call_id,
        tool = %name,
        source = %source,
        args = %args_summary,
        ok,
        elapsed_ms,
        result = %result_summary,
        "mcp tools/call"
    );
    if state.on_event.is_some() {
        emit_event(
            state.on_event.as_ref(),
            NodeEvent::ToolCall {
                call_id,
                tool: name.to_string(),
                args_summary,
                args_full,
                result_summary,
                result_full,
                ok,
                elapsed_ms,
            },
        );
    }
}

pub(super) fn dispatch_rpc(
    state: &AppState,
    request: JsonRpcRequest,
    requested_session: Option<String>,
) -> RpcOutcome {
    let JsonRpcRequest {
        id, method, params, ..
    } = request;

    // JSON-RPC notifications (including MCP `notifications/initialized`) never
    // carry a response body.
    if id.is_none() || method.starts_with("notifications/") {
        return RpcOutcome {
            response: None,
            session_id: None,
        };
    }

    let mut session_id = None;
    let response = match method.as_str() {
        "initialize" => {
            let session = ensure_session(state, requested_session);
            let policy = lock_policy(&state.policy).clone();
            let server_name = policy.server_name.clone();
            let mut instruction_parts = Vec::new();
            if let Some(orch_instr) = rhm_core::orchestrator::build_initialize_instructions(&policy)
            {
                instruction_parts.push(orch_instr);
            }
            if let Some(hub_instr) = rhm_core::tools_hub::build_tools_hub_instructions() {
                instruction_parts.push(hub_instr);
            }
            if let Some(gui_instr) = rhm_core::gui_agent::build_initialize_instructions() {
                instruction_parts.push(gui_instr);
            }
            let instructions = if instruction_parts.is_empty() {
                None
            } else {
                Some(instruction_parts.join("\n\n"))
            };
            session_id = Some(session);
            let mut result = json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": { "tools": { "listChanged": true } },
                "serverInfo": {
                    "name": server_name,
                    "version": env!("CARGO_PKG_VERSION"),
                }
            });
            if let (Some(instructions), Some(obj)) = (instructions, result.as_object_mut()) {
                obj.insert("instructions".to_string(), Value::String(instructions));
            }
            JsonRpcResponse::ok(id, result)
        }
        "ping" => JsonRpcResponse::ok(id, json!({})),
        "tools/list" => JsonRpcResponse::ok(id, cached_tools_list_payload()),
        "tools/call" => {
            state.tool_calls.fetch_add(1, Ordering::Relaxed);
            let call_id = next_tool_call_id();
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let arguments = remote_tool_arguments(&params);
            let args_summary = summarize_tool_args(&arguments);
            let args_full = format_tool_args_full(&arguments);
            // Avoid cloning the (potentially large) argument snapshots when no
            // event callback is registered.
            if state.on_event.is_some() {
                emit_event(
                    state.on_event.as_ref(),
                    NodeEvent::ToolCallStarted {
                        call_id,
                        tool: name.to_string(),
                        args_summary: redact_secret_patterns(&args_summary),
                        args_full: args_full.clone(),
                    },
                );
            }
            let started = Instant::now();
            let gui_rev_before = rhm_core::gui_agent::state_revision();
            let result = tools::call_tool_with_policy_lock(state.policy.as_ref(), name, &arguments);
            if rhm_core::gui_agent::state_revision() != gui_rev_before {
                state.notify_tools_list_changed();
            }
            finish_tool_call(
                state,
                id,
                call_id,
                name,
                args_summary,
                args_full,
                started,
                result,
            )
        }
        other => JsonRpcResponse::err(id, -32601, format!("method not found: {other}")),
    };

    RpcOutcome {
        response: Some(response),
        session_id,
    }
}

// ---------------------------------------------------------------------------
// MCP progress notifications for blocking `orchestrator_jobs` waits
// ---------------------------------------------------------------------------

/// The runs an `orchestrator_jobs` wait action blocks on: either explicit
/// run/job ids, or every run in a batch.
#[derive(Debug, Clone)]
pub(super) struct OrchestratorWaitTarget {
    /// Explicit `run_id` / `job_ids` entries. Empty when the wait targets a
    /// whole batch (or the arguments are malformed, in which case the tool
    /// call itself fails immediately and no heartbeat is ever emitted).
    pub run_ids: Vec<String>,
    /// Batch filter used when the caller passed `batch_id`.
    pub batch_id: Option<String>,
}

/// Everything the heartbeat task needs to emit progress for one `tools/call`.
#[derive(Debug, Clone)]
pub(super) struct WaitProgressPlan {
    pub progress_token: Value,
    pub session_id: String,
    pub action: String,
    pub target: OrchestratorWaitTarget,
}

/// Extract `_meta.progressToken` from a `tools/call` request.
///
/// Per the MCP spec the token is either a string or a number; anything else is
/// treated as absent so a malformed request can never opt itself into
/// progress reporting.
pub(super) fn extract_progress_token(params: &Value) -> Option<Value> {
    let token = params.get("_meta")?.get("progressToken")?;
    match token {
        Value::String(_) | Value::Number(_) => Some(token.clone()),
        _ => None,
    }
}

/// `orchestrator_jobs` actions that block on remote runs. These (and only
/// these) earn a `notifications/progress` heartbeat.
fn is_orchestrator_wait_action(action: &str) -> bool {
    matches!(
        action.trim().to_ascii_lowercase().as_str(),
        "wait" | "wait_all" | "wait_any"
    )
}

/// Mirror how `orchestrator_jobs` resolves its wait target, so heartbeat
/// status lines describe exactly the runs the tool is blocking on.
fn orchestrator_wait_target(arguments: &Value) -> OrchestratorWaitTarget {
    let batch_id = arguments
        .get("batch_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string);

    let mut run_ids: Vec<String> = arguments
        .get("job_ids")
        .and_then(Value::as_array)
        .map(|ids| {
            ids.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if run_ids.is_empty() {
        if let Some(run_id) = arguments
            .get("run_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            run_ids.push(run_id.to_string());
        }
    }

    OrchestratorWaitTarget { run_ids, batch_id }
}

/// Decide whether a `tools/call` should emit periodic `notifications/progress`
/// frames while it blocks.
///
/// A plan is produced only when ALL of the following hold, keeping every
/// other request on the exact pre-progress code path:
/// * the tool is `orchestrator_jobs` with a `wait` / `wait_all` / `wait_any`
///   action,
/// * the request carries `_meta.progressToken` (string or number), and
/// * the caller attached a session id backed by a live SSE stream.
pub(super) fn plan_wait_progress(
    state: &AppState,
    tool: &str,
    params: &Value,
    requested_session: Option<&str>,
) -> Option<WaitProgressPlan> {
    if tool != "orchestrator_jobs" {
        return None;
    }
    let empty = Value::Null;
    let arguments = params.get("arguments").unwrap_or(&empty);
    let action = arguments
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if !is_orchestrator_wait_action(&action) {
        return None;
    }
    let progress_token = extract_progress_token(params)?;
    let session_id = requested_session?.to_string();
    // Without a live SSE stream there is nowhere to deliver progress frames;
    // fall back to the exact pre-progress behavior.
    if !session_is_streaming(&state.sessions, &session_id) {
        return None;
    }
    Some(WaitProgressPlan {
        progress_token,
        session_id,
        action,
        target: orchestrator_wait_target(arguments),
    })
}

/// Build one MCP `notifications/progress` frame (a JSON-RPC 2.0 notification).
pub(super) fn build_progress_notification(
    progress_token: &Value,
    progress: u64,
    message: &str,
) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": {
            "progressToken": progress_token,
            "progress": progress,
            "message": message,
        }
    })
}

/// Best-effort delivery of one heartbeat frame to the caller's SSE session.
///
/// Missing sessions, detached (non-streaming) entries and closed channels are
/// silent no-ops: a progress heartbeat must never fail the tool call it
/// decorates.
pub(super) fn send_progress_notification(
    state: &AppState,
    session_id: &str,
    progress_token: &Value,
    progress: u64,
    message: &str,
) {
    let notification = build_progress_notification(progress_token, progress, message);
    let Ok(body) = serde_json::to_string(&notification) else {
        return;
    };
    forward_to_session(state, session_id, &body);
}

/// Live one-line status of the runs a wait is blocking on, for the heartbeat
/// `message` field.
///
/// Reads the orchestrator through the read-only `list_runs` snapshot, which
/// never mutates state and holds no lock across the wait, so a heartbeat can
/// neither perturb nor deadlock with the wait it reports on. Returns `None`
/// when nothing about the target is currently known.
fn wait_progress_status_summary(target: &OrchestratorWaitTarget) -> Option<String> {
    let snapshots =
        rhm_core::orchestrator::list_runs(WAIT_PROGRESS_RUN_LIMIT, target.batch_id.as_deref());
    let relevant: Vec<_> = snapshots
        .into_iter()
        .filter(|snap| {
            target.run_ids.is_empty()
                || target
                    .run_ids
                    .iter()
                    .any(|id| id.as_str() == snap.run_id.as_str())
        })
        .collect();
    if relevant.is_empty() {
        return None;
    }
    if relevant.len() == 1 {
        let single = &relevant[0];
        return Some(format!(
            "run {}: {}",
            single.run_id,
            single.agent_state.as_str()
        ));
    }
    let active = relevant
        .iter()
        .filter(|snap| matches!(snap.agent_state, AgentState::Queued | AgentState::Working))
        .count();
    let done = relevant
        .iter()
        .filter(|snap| matches!(snap.agent_state, AgentState::Done | AgentState::Idle))
        .count();
    let failed = relevant
        .iter()
        .filter(|snap| snap.agent_state == AgentState::Failed)
        .count();
    let mut summary = format!("{active} active, {done} done, {failed} failed");
    let blocked = relevant
        .iter()
        .filter(|snap| snap.agent_state == AgentState::Blocked)
        .count();
    if blocked > 0 {
        summary.push_str(&format!(", {blocked} blocked"));
    }
    Some(summary)
}

/// Assemble the heartbeat `message` line: what we are waiting on, for how
/// long, and where the runs stand right now.
fn wait_progress_message(
    action: &str,
    elapsed_secs: u64,
    target: &OrchestratorWaitTarget,
) -> String {
    let mut message = format!("orchestrator_jobs waiting ({action}, {elapsed_secs}s elapsed");
    if let Some(status) = wait_progress_status_summary(target) {
        message.push_str(", ");
        message.push_str(&status);
    }
    message.push(')');
    message
}

/// Spawn the heartbeat task for one blocking wait.
///
/// The task wakes every `interval`, builds a `notifications/progress` frame
/// carrying the elapsed seconds and a live status line, and pushes it to the
/// caller's session through the same forwarder as the eventual tool result. It
/// loops until [`WaitProgressGuard`] aborts it when the decorated `tools/call`
/// finishes. Sending is best-effort: a missing session or a closed channel
/// simply drops that frame.
pub(super) fn spawn_wait_progress_heartbeat(
    state: &AppState,
    plan: WaitProgressPlan,
    started: Instant,
    interval: Duration,
) -> JoinHandle<()> {
    // Cheap: every `AppState` field is an Arc (or a small scalar), so the
    // heartbeat shares the exact session registry and delivery path of the
    // request it decorates instead of holding a borrowed reference to it.
    let state = state.clone();
    tokio::spawn(async move {
        let WaitProgressPlan {
            progress_token,
            session_id,
            action,
            target,
        } = plan;
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // A fresh tokio interval fires immediately; consume that opening tick
        // so the first heartbeat lands a full interval into the wait instead
        // of announcing "0s elapsed" before anything has happened.
        ticker.tick().await;
        loop {
            ticker.tick().await;
            let elapsed_secs = started.elapsed().as_secs();
            let message = wait_progress_message(&action, elapsed_secs, &target);
            send_progress_notification(
                &state,
                &session_id,
                &progress_token,
                elapsed_secs,
                &message,
            );
        }
    })
}

/// Aborts a wait heartbeat the moment the `tools/call` it decorates returns,
/// so no progress frame can ever reach the session after the tool result.
pub(super) struct WaitProgressGuard(Option<JoinHandle<()>>);

impl WaitProgressGuard {
    pub(super) fn new(handle: JoinHandle<()>) -> Self {
        Self(Some(handle))
    }
}

impl Drop for WaitProgressGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

async fn dispatch_local_mcp_meta_or_namespaced(
    state: &AppState,
    name: &str,
    arguments: &Value,
) -> Option<Result<Value, String>> {
    use rhm_core::tools_hub;

    let find_enabled = |query: &str| -> Result<tools_hub::LocalMcpServer, String> {
        let q = query.trim();
        let cfg = tools_hub::load_config();
        let srv = tools_hub::effective_mcp_servers(&cfg)
            .into_iter()
            .find(|s| s.id.eq_ignore_ascii_case(q) || s.name.eq_ignore_ascii_case(q))
            .ok_or_else(|| format!("local MCP server '{q}' not found"))?;
        if !srv.enabled {
            return Err(format!("local MCP server '{}' is disabled", srv.id));
        }
        Ok(srv)
    };

    if name == "list_local_mcps" {
        let public_base = {
            let pub_url = state
                .public_url
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            pub_url.unwrap_or_else(|| {
                let port = state.bound_port.load(Ordering::Relaxed);
                format!("http://127.0.0.1:{port}")
            })
        };
        let cfg = tools_hub::load_config();
        let snap = tools_hub::build_snapshot(
            &cfg,
            Some(&public_base),
            &state.mcp_proxy.running_slugs(),
            &state.mcp_proxy.errors_snapshot(),
        );
        let servers: Vec<Value> = snap
            .mcp_servers
            .into_iter()
            .filter(|s| s.enabled)
            .map(|s| {
                json!({
                    "id": s.id,
                    "name": s.name,
                    "transport": s.transport,
                    "expose_mode": s.expose_mode,
                    "status": s.status,
                    "tool_prefix": super::mcp_proxy::namespaced_tool_name(&s.id, ""),
                    "endpoint_url": s.endpoint_url,
                    "last_error": s.last_error,
                })
            })
            .collect();
        return Some(Ok(json!({
            "count": servers.len(),
            "mcp_servers": servers,
        })));
    }

    if name == "list_mcp_tools" {
        let server_q = match arguments.get("server").and_then(Value::as_str) {
            Some(s) if !s.trim().is_empty() => s,
            _ => return Some(Err("missing required parameter 'server'".to_string())),
        };
        let detail = arguments
            .get("detail")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "auto".to_string());
        if !matches!(detail.as_str(), "auto" | "compact" | "full") {
            return Some(Err(format!(
                "invalid 'detail' value '{detail}'; expected 'auto', 'compact', or 'full'"
            )));
        }
        let filter_tools: Option<Vec<String>> = match arguments.get("tools") {
            Some(Value::Array(arr)) => {
                let mut names = Vec::with_capacity(arr.len());
                for item in arr {
                    if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        names.push(s.to_string());
                    }
                }
                if names.len() > 20 {
                    return Some(Err(
                        "parameter 'tools' accepts at most 20 tool names per call".to_string(),
                    ));
                }
                if names.is_empty() {
                    None
                } else {
                    Some(names)
                }
            }
            Some(Value::Null) | None => None,
            _ => {
                return Some(Err(
                    "parameter 'tools' must be an array of strings".to_string()
                ))
            }
        };
        let refresh = arguments
            .get("refresh")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let srv = match find_enabled(server_q) {
            Ok(s) => s,
            Err(e) => return Some(Err(e)),
        };
        let res = state
            .mcp_proxy
            .list_server_tools(&srv, refresh)
            .await
            .map(|tools| {
                format_list_mcp_tools_response(
                    &srv.id,
                    &srv.name,
                    &tools,
                    &detail,
                    filter_tools.as_deref(),
                )
            });
        return Some(res);
    }

    if name == "call_mcp_tool" {
        let server_q = match arguments.get("server").and_then(Value::as_str) {
            Some(s) if !s.trim().is_empty() => s,
            _ => return Some(Err("missing required parameter 'server'".to_string())),
        };
        let raw_tool_name = match arguments.get("tool").and_then(Value::as_str) {
            Some(t) if !t.trim().is_empty() => t.trim(),
            _ => return Some(Err("missing required parameter 'tool'".to_string())),
        };
        let forwarded_args = arguments
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let srv = match find_enabled(server_q) {
            Ok(s) => s,
            Err(e) => return Some(Err(e)),
        };
        let tool_name = normalize_remote_tool_name(&srv.id, raw_tool_name);

        // Pre-flight validation against cached tool catalog (non-fatal if upstream listing fails).
        let mut matched_schema: Option<Value> = None;
        if let Ok(catalog) = state.mcp_proxy.list_server_tools(&srv, false).await {
            if let Some(preflight_err) =
                validate_mcp_tool_call(&srv.id, &tool_name, &forwarded_args, &catalog)
            {
                return Some(Ok(preflight_err));
            }
            matched_schema = catalog
                .iter()
                .find(|t| t.get("name").and_then(Value::as_str) == Some(tool_name.as_str()))
                .and_then(|t| t.get("inputSchema").cloned());
        }

        let res = state
            .mcp_proxy
            .call_server_tool(&srv, &tool_name, forwarded_args)
            .await;
        return Some(match res {
            Ok(val) => Ok(val),
            Err(err_msg) => {
                if let Some(schema) = matched_schema {
                    Ok(json!({
                        "error": "upstream_tool_error",
                        "message": err_msg,
                        "server": srv.id,
                        "tool": tool_name,
                        "inputSchema": schema,
                    }))
                } else {
                    Err(err_msg)
                }
            }
        });
    }

    if name == "manage_local_mcp" {
        return Some(handle_manage_local_mcp(state, arguments).await);
    }

    if name == "manage_skills" {
        return Some(handle_manage_skills(state, arguments).await);
    }

    if name == "manage_harness_imports" {
        return Some(handle_manage_harness_imports(state, arguments).await);
    }

    if let Some((slug, remote_tool)) = super::mcp_proxy::parse_namespaced_tool_name(name) {
        let srv = match find_enabled(&slug) {
            Ok(s) => s,
            Err(e) => return Some(Err(e)),
        };
        let mut forwarded = arguments.clone();
        if let Some(obj) = forwarded.as_object_mut() {
            obj.remove("_origin");
        }
        return Some(
            state
                .mcp_proxy
                .call_server_tool(&srv, &remote_tool, forwarded)
                .await,
        );
    }

    None
}

async fn handle_manage_harness_imports(
    state: &AppState,
    arguments: &Value,
) -> Result<Value, String> {
    use rhm_core::tools_hub;

    let action = arguments
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_ascii_lowercase();

    match action.as_str() {
        "list" => {
            let cfg = tools_hub::load_config();
            let harnesses = tools_hub::build_harness_import_summaries(&cfg);
            let installed_count = harnesses.iter().filter(|h| h.installed).count();
            let enabled_count = harnesses.iter().filter(|h| h.import_enabled).count();
            Ok(json!({
                "installed_count": installed_count,
                "enabled_count": enabled_count,
                "harnesses": harnesses,
            }))
        }
        "toggle" => {
            require_tools_hub_writable(state)?;
            let harness = arguments
                .get("harness")
                .or_else(|| arguments.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "missing required parameter 'harness'".to_string())?;
            let enabled = arguments
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or_else(|| "missing required parameter 'enabled'".to_string())?;
            let summary = tools_hub::set_harness_import_enabled(harness, enabled)?;
            if !enabled {
                for m in &summary.mcp_servers {
                    state.mcp_proxy.stop_server(&m.id).await;
                }
            }
            state.notify_tools_list_changed();
            Ok(json!({
                "harness": summary,
                "enabled": enabled,
            }))
        }
        other => Err(format!(
            "unsupported manage_harness_imports action '{other}'; expected 'list' or 'toggle'"
        )),
    }
}

fn require_tools_hub_writable(state: &AppState) -> Result<(), String> {
    let paused = rhm_core::node_tools::node_state()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .paused;
    if paused {
        return Err("server is paused; tools/skills mutations are blocked".to_string());
    }
    if lock_policy(&state.policy).read_only {
        return Err("server is in read-only mode; tools/skills mutations are blocked".to_string());
    }
    Ok(())
}

fn validate_http_url(raw: &str, label: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("'{label}' cannot be empty"));
    }
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return Err(format!("'{label}' must start with http:// or https://"));
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!(
            "'{label}' must not contain whitespace or control characters"
        ));
    }
    Ok(trimmed.to_string())
}

fn slug_from_url(url: &str) -> String {
    let clean = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .trim_end_matches('/');
    let last = clean.rsplit('/').next().unwrap_or("");
    let stem = last
        .strip_suffix(".git")
        .or_else(|| last.strip_suffix(".md"))
        .or_else(|| last.strip_suffix(".MD"))
        .unwrap_or(last);
    if stem.eq_ignore_ascii_case("SKILL") || stem.eq_ignore_ascii_case("README") {
        let mut parts = clean.rsplit('/');
        let _ = parts.next();
        if let Some(parent) = parts.next() {
            let s = rhm_core::tools_hub::sanitize_slug(parent);
            if !s.is_empty() {
                return s;
            }
        }
    }
    rhm_core::tools_hub::sanitize_slug(stem)
}

async fn run_install_command(
    program: &str,
    args: &[&str],
    cwd: &std::path::Path,
    timeout_secs: u64,
) -> Result<String, String> {
    let mut cmd = if cfg!(windows) && matches!(program, "npm" | "npx" | "pnpm" | "yarn") {
        let mut c = tokio::process::Command::new("cmd");
        c.arg("/C").arg(program).args(args);
        c
    } else {
        let mut c = tokio::process::Command::new(program);
        c.args(args);
        c
    };
    cmd.current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = tokio::time::timeout(Duration::from_secs(timeout_secs), cmd.output())
        .await
        .map_err(|_| format!("command `{program}` timed out after {timeout_secs}s"))?
        .map_err(|e| format!("failed to run `{program}`: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        Err(format!(
            "`{program} {}` exited with {}: {}",
            args.join(" "),
            out.status,
            detail.chars().take(400).collect::<String>()
        ))
    }
}

async fn handle_manage_local_mcp(state: &AppState, arguments: &Value) -> Result<Value, String> {
    use rhm_core::tools_hub;
    use std::collections::BTreeMap;

    let action = arguments
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_ascii_lowercase();

    match action.as_str() {
        "list" => {
            let public_base = {
                let pub_url = state
                    .public_url
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                pub_url.unwrap_or_else(|| {
                    let port = state.bound_port.load(Ordering::Relaxed);
                    format!("http://127.0.0.1:{port}")
                })
            };
            let cfg = tools_hub::load_config();
            let snap = tools_hub::build_snapshot(
                &cfg,
                Some(&public_base),
                &state.mcp_proxy.running_slugs(),
                &state.mcp_proxy.errors_snapshot(),
            );
            let servers: Vec<Value> = snap
                .mcp_servers
                .into_iter()
                .map(|s| {
                    json!({
                        "id": s.id,
                        "name": s.name,
                        "transport": s.transport,
                        "enabled": s.enabled,
                        "expose_mode": s.expose_mode,
                        "status": s.status,
                        "tool_prefix": super::mcp_proxy::namespaced_tool_name(&s.id, ""),
                        "endpoint_url": s.endpoint_url,
                        "command": s.command,
                        "args": s.args,
                        "url": s.url,
                        "last_error": s.last_error,
                    })
                })
                .collect();
            Ok(json!({
                "count": servers.len(),
                "mcp_servers": servers,
            }))
        }
        "toggle" => {
            require_tools_hub_writable(state)?;
            let id = arguments
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "missing required parameter 'id'".to_string())?;
            let enabled_opt = arguments.get("enabled").and_then(Value::as_bool);
            let expose_mode_opt = match arguments.get("expose_mode").and_then(Value::as_str) {
                Some(raw) => Some(tools_hub::McpExposeMode::parse_str(raw)?),
                None => None,
            };
            if enabled_opt.is_none() && expose_mode_opt.is_none() {
                return Err(
                    "toggle requires at least one of boolean 'enabled' or string 'expose_mode'"
                        .to_string(),
                );
            }
            let mut updated = if let Some(enabled) = enabled_opt {
                let u = tools_hub::set_mcp_enabled(id, enabled)?;
                if !enabled {
                    state.mcp_proxy.stop_server(&u.id).await;
                }
                u
            } else {
                let mode = expose_mode_opt.unwrap();
                tools_hub::set_mcp_expose_mode(id, mode)?
            };
            if let (Some(_), Some(mode)) = (enabled_opt, expose_mode_opt) {
                updated = tools_hub::set_mcp_expose_mode(&updated.id, mode)?;
            }
            state.notify_tools_list_changed();
            Ok(json!({
                "ok": true,
                "id": updated.id,
                "name": updated.name,
                "enabled": updated.enabled,
                "expose_mode": updated.expose_mode,
            }))
        }
        "delete" => {
            require_tools_hub_writable(state)?;
            let id = arguments
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "missing required parameter 'id'".to_string())?;
            tools_hub::delete_mcp_server(id)?;
            state.mcp_proxy.stop_server(id).await;
            state.notify_tools_list_changed();
            Ok(json!({ "ok": true, "deleted": id }))
        }
        "install" | "upsert" => {
            require_tools_hub_writable(state)?;

            let mut install_notes: Vec<String> = Vec::new();
            let mut detected: Option<tools_hub::LocalMcpServer> = None;

            if let Some(repo_url_raw) = arguments
                .get("repo_url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let repo_url = validate_http_url(repo_url_raw, "repo_url")?;
                let raw_slug = arguments
                    .get("id")
                    .or_else(|| arguments.get("name"))
                    .and_then(Value::as_str)
                    .map(tools_hub::sanitize_slug)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| slug_from_url(&repo_url));
                if raw_slug.is_empty() {
                    return Err("could not derive server slug from repo_url; pass 'id' or 'name'".to_string());
                }
                let base_dir = tools_hub::default_mcp_servers_dir();
                std::fs::create_dir_all(&base_dir)
                    .map_err(|e| format!("failed to create {}: {e}", base_dir.display()))?;
                let repo_dir = base_dir.join(&raw_slug);
                if repo_dir.join(".git").exists() {
                    match run_install_command("git", &["pull", "--ff-only"], &repo_dir, 60).await {
                        Ok(_) => install_notes.push(format!("updated existing repo at {}", repo_dir.display())),
                        Err(e) => install_notes.push(format!("reused existing repo (pull skipped: {e})")),
                    }
                } else {
                    if repo_dir.exists() {
                        let _ = std::fs::remove_dir_all(&repo_dir);
                    }
                    let target_str = repo_dir.to_string_lossy().to_string();
                    run_install_command(
                        "git",
                        &["clone", "--depth", "1", "--", &repo_url, &target_str],
                        &base_dir,
                        120,
                    )
                    .await?;
                    install_notes.push(format!("cloned {repo_url} into {}", repo_dir.display()));
                }

                let work_dir = if let Some(sub) = arguments
                    .get("subdir")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if sub.contains("..") || std::path::Path::new(sub).is_absolute() {
                        return Err("invalid 'subdir' path".to_string());
                    }
                    repo_dir.join(sub)
                } else {
                    repo_dir.clone()
                };

                let install_deps = arguments
                    .get("install_deps")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                if install_deps {
                    if work_dir.join("package.json").is_file() {
                        if !work_dir.join("node_modules").exists() {
                            match run_install_command(
                                "npm",
                                &["install", "--no-audit", "--no-fund"],
                                &work_dir,
                                180,
                            )
                            .await
                            {
                                Ok(_) => install_notes.push("npm install completed".to_string()),
                                Err(e) => install_notes.push(format!("npm install warning: {e}")),
                            }
                        }
                        if let Ok(pkg_raw) = std::fs::read_to_string(work_dir.join("package.json")) {
                            if let Ok(pkg) = serde_json::from_str::<Value>(&pkg_raw) {
                                let has_build = pkg
                                    .get("scripts")
                                    .and_then(|s| s.get("build"))
                                    .and_then(Value::as_str)
                                    .is_some();
                                if has_build
                                    && !work_dir.join("dist").exists()
                                    && !work_dir.join("build").exists()
                                {
                                    match run_install_command("npm", &["run", "build"], &work_dir, 180)
                                        .await
                                    {
                                        Ok(_) => install_notes.push("npm run build completed".to_string()),
                                        Err(e) => install_notes.push(format!("npm run build warning: {e}")),
                                    }
                                }
                            }
                        }
                    } else if work_dir.join("pyproject.toml").is_file() {
                        match run_install_command("uv", &["sync"], &work_dir, 180).await {
                            Ok(_) => install_notes.push("uv sync completed".to_string()),
                            Err(_) => {
                                match run_install_command("pip", &["install", "-e", "."], &work_dir, 180)
                                    .await
                                {
                                    Ok(_) => install_notes.push("pip install -e . completed".to_string()),
                                    Err(e) => install_notes.push(format!("python deps warning: {e}")),
                                }
                            }
                        }
                    } else if work_dir.join("requirements.txt").is_file() {
                        match run_install_command(
                            "pip",
                            &["install", "-r", "requirements.txt"],
                            &work_dir,
                            180,
                        )
                        .await
                        {
                            Ok(_) => install_notes.push("pip install -r requirements.txt completed".to_string()),
                            Err(e) => install_notes.push(format!("pip install warning: {e}")),
                        }
                    }
                }

                match tools_hub::detect_mcp_from_folder(&work_dir) {
                    Ok(d) => detected = Some(d),
                    Err(e) => install_notes.push(format!("auto-detect note: {e}")),
                }
            } else if let Some(folder) = arguments
                .get("folder")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let p = std::path::Path::new(folder);
                if !p.is_dir() {
                    return Err(format!("folder '{}' does not exist", folder));
                }
                detected = Some(tools_hub::detect_mcp_from_folder(p)?);
            }

            let url_opt = arguments
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|u| validate_http_url(u, "url"))
                .transpose()?;

            let transport = match arguments
                .get("transport")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .as_deref()
            {
                Some("http") | Some("sse") => tools_hub::McpTransport::Http,
                Some("stdio") => tools_hub::McpTransport::Stdio,
                _ => {
                    if url_opt.is_some() {
                        tools_hub::McpTransport::Http
                    } else {
                        tools_hub::McpTransport::Stdio
                    }
                }
            };

            let command = arguments
                .get("command")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| detected.as_ref().map(|d| d.command.clone()))
                .unwrap_or_default();

            let args: Vec<String> = if let Some(arr) = arguments.get("args").and_then(Value::as_array) {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            } else {
                detected.as_ref().map(|d| d.args.clone()).unwrap_or_default()
            };

            let cwd = arguments
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    detected
                        .as_ref()
                        .and_then(|d| d.cwd.clone())
                        .filter(|s| !s.is_empty())
                });

            let env: BTreeMap<String, String> = arguments
                .get("env")
                .and_then(Value::as_object)
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                        .collect()
                })
                .unwrap_or_default();

            let headers: BTreeMap<String, String> = arguments
                .get("headers")
                .and_then(Value::as_object)
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                        .collect()
                })
                .unwrap_or_default();

            let name = arguments
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| detected.as_ref().map(|d| d.name.clone()).filter(|s| !s.is_empty()))
                .or_else(|| {
                    arguments
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
                .or_else(|| url_opt.as_deref().map(slug_from_url).filter(|s| !s.is_empty()))
                .unwrap_or_else(|| command.clone());

            let id = arguments
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| detected.as_ref().map(|d| d.id.clone()).filter(|s| !s.is_empty()))
                .unwrap_or_else(|| tools_hub::sanitize_slug(&name));

            let enabled = arguments
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let expose_mode = match arguments.get("expose_mode").and_then(Value::as_str) {
                Some(raw) => tools_hub::McpExposeMode::parse_str(raw)?,
                None => tools_hub::McpExposeMode::default(),
            };

            let saved = tools_hub::upsert_mcp_server(tools_hub::LocalMcpServer {
                id,
                name,
                transport,
                enabled,
                expose_mode,
                command,
                args,
                env,
                cwd,
                url: url_opt,
                headers,
                api_key: String::new(),
                source: None,
            })?;

            state.mcp_proxy.stop_server(&saved.id).await;
            state.notify_tools_list_changed();

            let (discovered_tools, probe_warning) = if saved.enabled {
                match state.mcp_proxy.list_server_tools(&saved, true).await {
                    Ok(tools) => {
                        let names: Vec<String> = tools
                            .iter()
                            .filter_map(|t| t.get("name").and_then(Value::as_str))
                            .map(|t| match saved.expose_mode {
                                tools_hub::McpExposeMode::Inline => {
                                    super::mcp_proxy::namespaced_tool_name(&saved.id, t)
                                }
                                tools_hub::McpExposeMode::OnDemand => t.to_string(),
                            })
                            .collect();
                        (names, None)
                    }
                    Err(e) => (Vec::new(), Some(e)),
                }
            } else {
                (Vec::new(), None)
            };

            Ok(json!({
                "ok": true,
                "id": saved.id,
                "name": saved.name,
                "transport": saved.transport,
                "enabled": saved.enabled,
                "expose_mode": saved.expose_mode,
                "command": saved.command,
                "args": saved.args,
                "cwd": saved.cwd,
                "url": saved.url,
                "tool_prefix": super::mcp_proxy::namespaced_tool_name(&saved.id, ""),
                "standalone_path": format!("/mcp/{}", saved.id),
                "discovered_tools": discovered_tools,
                "probe_warning": probe_warning,
                "install_notes": install_notes,
            }))
        }
        other => Err(format!(
            "unknown manage_local_mcp action '{other}'; expected list, install, upsert, toggle, or delete"
        )),
    }
}

async fn fetch_url_text(url: &str) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent("remote-harness-mcp")
        .build()
        .map_err(|e| format!("http client error: {e}"))?;
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("failed to fetch {url}: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {} fetching {url}", resp.status()));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("failed reading response body from {url}: {e}"))?;
    if bytes.len() > 2 * 1024 * 1024 {
        return Err("downloaded skill exceeds 2 MiB limit".to_string());
    }
    String::from_utf8(bytes.to_vec())
        .map_err(|_| "downloaded skill is not valid UTF-8 text".to_string())
}

fn copy_dir_recursive_no_git(src: &std::path::Path, dst: &std::path::Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| format!("failed to create {}: {e}", dst.display()))?;
    let entries =
        std::fs::read_dir(src).map_err(|e| format!("failed to read {}: {e}", src.display()))?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name == ".git" {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        if from.is_dir() {
            copy_dir_recursive_no_git(&from, &to)?;
        } else if from.is_file() {
            std::fs::copy(&from, &to).map_err(|e| {
                format!("failed to copy {} -> {}: {e}", from.display(), to.display())
            })?;
        }
    }
    Ok(())
}

async fn handle_manage_skills(state: &AppState, arguments: &Value) -> Result<Value, String> {
    use rhm_core::tools_hub;

    let action = arguments
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_ascii_lowercase();

    match action.as_str() {
        "list" => {
            let cfg = tools_hub::load_config();
            let eff = tools_hub::effective_skills_dir(&cfg);
            let skills = tools_hub::effective_skills(&cfg);
            Ok(json!({
                "skills_dir": eff.to_string_lossy(),
                "count": skills.len(),
                "skills": skills,
            }))
        }
        "toggle" => {
            require_tools_hub_writable(state)?;
            let id = arguments
                .get("id")
                .or_else(|| arguments.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "missing required parameter 'id'".to_string())?;
            let enabled = arguments
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or_else(|| "missing required boolean parameter 'enabled'".to_string())?;
            tools_hub::set_skill_enabled(id, enabled)?;
            state.notify_tools_list_changed();
            Ok(json!({ "ok": true, "id": id, "enabled": enabled }))
        }
        "delete" => {
            require_tools_hub_writable(state)?;
            let id = arguments
                .get("id")
                .or_else(|| arguments.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "missing required parameter 'id'".to_string())?;
            tools_hub::delete_skill(id)?;
            state.notify_tools_list_changed();
            Ok(json!({ "ok": true, "deleted": id }))
        }
        "install" => {
            require_tools_hub_writable(state)?;

            let explicit_name = arguments
                .get("id")
                .or_else(|| arguments.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);

            let installed = if let Some(content) = arguments
                .get("content")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                let name = explicit_name.ok_or_else(|| {
                    "missing required 'id' or 'name' when installing skill from 'content'"
                        .to_string()
                })?;
                tools_hub::install_skill_content(&name, content)?
            } else if let Some(raw_url) = arguments
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let url = validate_http_url(raw_url, "url")?;
                let normalized = tools_hub::normalize_github_raw_url(&url);
                let slug = explicit_name
                    .as_deref()
                    .map(tools_hub::sanitize_slug)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| slug_from_url(&normalized));
                if slug.is_empty() {
                    return Err(
                        "could not derive skill slug from url; pass 'id' or 'name'".to_string()
                    );
                }

                let is_direct_md = normalized.to_ascii_lowercase().ends_with(".md")
                    || normalized.contains("raw.githubusercontent.com");
                if is_direct_md {
                    let body = fetch_url_text(&normalized).await?;
                    tools_hub::install_skill_content(&slug, &body)?
                } else if let Some(rest) = normalized
                    .strip_prefix("https://github.com/")
                    .or_else(|| normalized.strip_prefix("http://github.com/"))
                {
                    let parts: Vec<&str> = rest.trim_end_matches('/').split('/').collect();
                    if parts.len() < 2 {
                        return Err("invalid GitHub URL".to_string());
                    }
                    let owner = parts[0];
                    let repo = parts[1].strip_suffix(".git").unwrap_or(parts[1]);
                    let (branches, subdir): (Vec<&str>, String) =
                        if parts.len() >= 4 && parts[2] == "tree" {
                            (vec![parts[3]], parts[4..].join("/"))
                        } else {
                            (vec!["main", "master"], String::new())
                        };
                    let mut fetched = None;
                    for br in branches {
                        let candidate = if subdir.is_empty() {
                            format!(
                                "https://raw.githubusercontent.com/{owner}/{repo}/{br}/SKILL.md"
                            )
                        } else {
                            format!(
                                "https://raw.githubusercontent.com/{owner}/{repo}/{br}/{subdir}/SKILL.md"
                            )
                        };
                        if let Ok(text) = fetch_url_text(&candidate).await {
                            fetched = Some(text);
                            break;
                        }
                    }
                    let body = fetched.ok_or_else(|| {
                        format!("could not find SKILL.md in GitHub repository '{url}'; pass a direct link to SKILL.md")
                    })?;
                    tools_hub::install_skill_content(&slug, &body)?
                } else {
                    let body = fetch_url_text(&normalized).await?;
                    tools_hub::install_skill_content(&slug, &body)?
                }
            } else if let Some(source_path) = arguments
                .get("source_path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let src = std::path::Path::new(source_path);
                if src.is_file() {
                    let content = std::fs::read_to_string(src)
                        .map_err(|e| format!("failed to read {}: {e}", src.display()))?;
                    let fallback = src.file_stem().and_then(|s| s.to_str()).unwrap_or("skill");
                    let name = explicit_name.as_deref().unwrap_or(fallback);
                    tools_hub::install_skill_content(name, &content)?
                } else if src.is_dir() {
                    let fallback = src.file_name().and_then(|s| s.to_str()).unwrap_or("skill");
                    let slug =
                        tools_hub::sanitize_slug(explicit_name.as_deref().unwrap_or(fallback));
                    if slug.is_empty() {
                        return Err("invalid skill slug".to_string());
                    }
                    let cfg = tools_hub::load_config();
                    let eff = tools_hub::effective_skills_dir(&cfg);
                    let dst = eff.join(&slug);
                    copy_dir_recursive_no_git(src, &dst)?;
                    tools_hub::set_skill_enabled(&slug, true)?;
                    tools_hub::scan_skills_in_dir(&eff, &tools_hub::load_config().disabled_skills)
                        .into_iter()
                        .find(|s| s.id == slug)
                        .ok_or_else(|| {
                            format!("copied skill folder '{slug}' does not contain SKILL.md")
                        })?
                } else {
                    return Err(format!("source_path '{}' does not exist", source_path));
                }
            } else {
                return Err(
                    "action='install' requires one of 'url', 'content', or 'source_path'"
                        .to_string(),
                );
            };

            state.notify_tools_list_changed();
            Ok(json!({
                "ok": true,
                "id": installed.id,
                "name": installed.name,
                "description": installed.description,
                "path": installed.path,
                "enabled": installed.enabled,
            }))
        }
        other => Err(format!(
            "unknown manage_skills action '{other}'; expected list, install, toggle, or delete"
        )),
    }
}

async fn dispatch_rpc_async(
    state: &AppState,
    request: JsonRpcRequest,
    requested_session: Option<String>,
) -> RpcOutcome {
    if request.id.is_some() && request.method == "tools/list" {
        let mut payload = cached_tools_list_payload();
        let dynamic = state.mcp_proxy.dynamic_tool_entries().await;
        if !dynamic.is_empty() {
            if let Some(arr) = payload.get_mut("tools").and_then(Value::as_array_mut) {
                arr.extend(dynamic);
            }
        }
        return RpcOutcome {
            response: Some(JsonRpcResponse::ok(request.id, payload)),
            session_id: None,
        };
    }

    // Every request-bearing `tools/call` is offloaded: tools such as
    // `bash_exec`, `grep_search`, `fs_index` and `glob_find` block for a long
    // time and must never occupy a Tokio async worker thread.
    let is_tool_call = request.id.is_some() && request.method == "tools/call";

    if !is_tool_call {
        return dispatch_rpc(state, request, requested_session);
    }

    let JsonRpcRequest { id, params, .. } = request;
    state.tool_calls.fetch_add(1, Ordering::Relaxed);
    let call_id = next_tool_call_id();
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let arguments = remote_tool_arguments(&params);
    let args_summary = summarize_tool_args(&arguments);
    let args_full = format_tool_args_full(&arguments);
    // Only clone the argument snapshots when an event callback will consume
    // them; the no-callback path keeps ownership for `finish_tool_call`.
    if state.on_event.is_some() {
        emit_event(
            state.on_event.as_ref(),
            NodeEvent::ToolCallStarted {
                call_id,
                tool: name.clone(),
                args_summary: redact_secret_patterns(&args_summary),
                args_full: args_full.clone(),
            },
        );
    }
    let started = Instant::now();
    let rev_before = rhm_core::orchestrator::state_revision();
    let policy = Arc::clone(&state.policy);
    let name_for_task = name.clone();
    // MCP progress reporting: only an `orchestrator_jobs` wait that carries a
    // `_meta.progressToken` and is attached to a live SSE session earns a
    // heartbeat; every other request takes the exact pre-progress path.
    let wait_progress =
        plan_wait_progress(state, &name_for_task, &params, requested_session.as_deref()).map(
            |plan| {
                WaitProgressGuard::new(spawn_wait_progress_heartbeat(
                    state,
                    plan,
                    started,
                    WAIT_PROGRESS_INTERVAL,
                ))
            },
        );
    let result = if let Some(mcp_res) =
        dispatch_local_mcp_meta_or_namespaced(state, &name_for_task, &arguments).await
    {
        mcp_res
    } else if name_for_task == "orchestrator_jobs" {
        tools::call_orchestrator_jobs_async(policy.as_ref(), &arguments).await
    } else if name_for_task == "orchestrator_dispatch" {
        tools::call_orchestrator_dispatch_async(policy.as_ref(), &arguments).await
    } else {
        tokio::task::spawn_blocking(move || {
            tools::call_tool_with_policy_lock(policy.as_ref(), &name_for_task, &arguments)
        })
        .await
        .unwrap_or_else(|err| Err(format!("tool task failed: {err}")))
    };
    // The blocking wait (if any) is over: stop the heartbeat before building
    // the response so no progress frame lands on the session after the result.
    drop(wait_progress);
    if rhm_core::orchestrator::state_revision() != rev_before {
        state.notify_tools_list_changed();
    }

    RpcOutcome {
        response: Some(finish_tool_call(
            state,
            id,
            call_id,
            &name,
            args_summary,
            args_full,
            started,
            result,
        )),
        session_id: None,
    }
}

pub(super) async fn mcp_rpc(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let requested_session = session_id_from(&headers, &params);
    if let Some(last_event_id) = last_event_id_from(&headers) {
        return replay_sse_response(
            &state,
            requested_session.as_deref(),
            &last_event_id,
            STREAMABLE_HTTP_KEEP_ALIVE_INTERVAL,
        );
    }

    let request: JsonRpcRequest = match serde_json::from_slice(&body) {
        Ok(req) => req,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": format!("invalid JSON-RPC request: {err}") })),
            )
                .into_response();
        }
    };

    let upgrade_to_sse =
        request.id.is_some() && request.method == "tools/call" && accepts_event_stream(&headers);
    if upgrade_to_sse {
        let request_id = request.id.clone();
        let state_for_task = state.clone();
        let session_for_task = requested_session.clone();
        return streamable_rpc_sse_response(
            Arc::clone(&state.streamable_sse_buffer),
            Some(Arc::clone(&state.active_sse_streams)),
            request_id,
            requested_session.as_deref(),
            STREAMABLE_HTTP_KEEP_ALIVE_INTERVAL,
            async move {
                let outcome =
                    dispatch_rpc_async(&state_for_task, request, session_for_task.clone()).await;
                let response = outcome.response?;
                let body = match serde_json::to_string(&response) {
                    Ok(body) => body,
                    Err(err) => {
                        let fallback = JsonRpcResponse::err(
                            response.id,
                            -32603,
                            format!("failed to serialize MCP response: {err}"),
                        );
                        serde_json::to_string(&fallback).ok()?
                    }
                };
                if let Some(session_id) = session_for_task.as_deref() {
                    forward_to_session(&state_for_task, session_id, &body);
                }
                Some(body)
            },
        );
    }

    let outcome = dispatch_rpc_async(&state, request, requested_session.clone()).await;

    let Some(response) = outcome.response else {
        return StatusCode::ACCEPTED.into_response();
    };

    // Serialize exactly once: the same body feeds the SSE forwarder and the
    // HTTP response, instead of serializing via `to_string` and then again via
    // `Json(response)`.
    let body = match serde_json::to_string(&response) {
        Ok(body) => body,
        // Serialization of our own response type cannot realistically fail;
        // fall back to axum's Json so the error semantics stay unchanged.
        Err(_) => return Json(response).into_response(),
    };

    if let Some(session_id) = requested_session.as_deref() {
        forward_to_session(&state, session_id, &body);
    }

    let mut http_response = (StatusCode::OK, body).into_response();
    http_response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    let session_header = outcome
        .session_id
        .and_then(|session_id| HeaderValue::from_str(session_id.as_str()).ok());
    if let Some(value) = session_header {
        http_response
            .headers_mut()
            .insert(HeaderName::from_static(MCP_SESSION_HEADER), value);
    }
    http_response
}

// ---------------------------------------------------------------------------
// Log redaction, summarization, and CallToolResult formatting
// ---------------------------------------------------------------------------

fn truncate_for_log(raw: &str, max_chars: usize) -> String {
    let clean: String = raw
        .chars()
        .map(|c| {
            if c == '\n' || c == '\r' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .collect();
    let trimmed = clean.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let head: String = trimmed.chars().take(max_chars).collect();
        format!("{head}…")
    }
}

pub(super) fn is_sensitive_arg_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.contains("token")
        || lower.contains("password")
        || lower.contains("passwd")
        || lower.contains("secret")
        || lower.contains("auth_key")
        || lower.contains("api_key")
        || lower.contains("api-key")
        || lower.contains("authorization")
        || lower.contains("bearer")
        || lower.contains("extra_headers")
        || lower.contains("private_key")
        || lower.contains("credentials")
        || lower.contains("cookie")
}

/// Prefixes of well-known credential formats that can appear inside free-form
/// text (command output, error messages, log lines).
const SECRET_PREFIXES: &[&str] = &["sk-", "ghp_", "oc_", "glpat-", "xoxb-"];

/// Mask credential-shaped tokens embedded in arbitrary text.
///
/// A prefix only counts at a token boundary (start of string or after a
/// non-alphanumeric character) and only when at least 12 token characters
/// follow it. Matching is done on char boundaries so multi-byte UTF-8 text is
/// preserved intact.
pub(super) fn redact_secret_patterns(s: &str) -> String {
    if SECRET_PREFIXES.iter().all(|prefix| !s.contains(prefix)) {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut copied_until = 0usize;
    let mut idx = 0usize;
    let mut prev: Option<char> = None;

    while idx < s.len() {
        let ch = s[idx..].chars().next().expect("index is a char boundary");
        let at_boundary = prev.is_none_or(|prev| !prev.is_ascii_alphanumeric());
        let mut matched = None;

        if at_boundary {
            for prefix in SECRET_PREFIXES {
                if !s[idx..].starts_with(prefix) {
                    continue;
                }
                let token_start = idx + prefix.len();
                let token_len: usize = s[token_start..]
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
                    .map(char::len_utf8)
                    .sum();
                if token_len >= 12 {
                    matched = Some((*prefix, token_start + token_len));
                    break;
                }
            }
        }

        if let Some((prefix, token_end)) = matched {
            out.push_str(&s[copied_until..idx]);
            out.push_str(prefix);
            out.push_str("...[REDACTED]");
            copied_until = token_end;
            idx = token_end;
            prev = s[..idx].chars().next_back();
            continue;
        }

        idx += ch.len_utf8();
        prev = Some(ch);
    }

    out.push_str(&s[copied_until..]);
    out
}

fn slice_prefix_chars(s: &str, max_chars: usize) -> (&str, bool) {
    if s.len() <= max_chars {
        return (s, false);
    }
    match s.char_indices().nth(max_chars) {
        None => (s, false),
        Some((byte_idx, _)) => (&s[..byte_idx], true),
    }
}

fn redact_sensitive_json_capped(val: &Value, remaining: &mut usize, truncated: &mut bool) -> Value {
    match val {
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len().min(64));
            for (k, v) in map {
                if *remaining == 0 {
                    *truncated = true;
                    break;
                }
                *remaining = remaining.saturating_sub(k.len().min(64) + 4);
                if is_sensitive_arg_key(k) {
                    out.insert(k.clone(), Value::String("[REDACTED]".to_string()));
                } else {
                    out.insert(
                        k.clone(),
                        redact_sensitive_json_capped(v, remaining, truncated),
                    );
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len().min(64));
            for item in arr {
                if *remaining == 0 {
                    *truncated = true;
                    break;
                }
                *remaining = remaining.saturating_sub(2);
                out.push(redact_sensitive_json_capped(item, remaining, truncated));
            }
            Value::Array(out)
        }
        Value::String(s) => {
            if *remaining == 0 {
                *truncated = true;
                return Value::String(String::new());
            }
            let scan_limit = remaining.saturating_add(REDACT_BOUNDARY_SLACK_CHARS);
            let (prefix, cut) = slice_prefix_chars(s, scan_limit);
            let redacted = redact_secret_patterns(prefix);
            let consumed = if cut {
                *truncated = true;
                *remaining
            } else {
                redacted.len().min(*remaining)
            };
            *remaining = remaining.saturating_sub(consumed);
            Value::String(redacted)
        }
        other => {
            *remaining = remaining.saturating_sub(4);
            other.clone()
        }
    }
}

#[cfg(test)]
pub(super) fn redact_sensitive_json(val: &Value) -> Value {
    let mut remaining = usize::MAX;
    let mut truncated = false;
    redact_sensitive_json_capped(val, &mut remaining, &mut truncated)
}

fn cap_full_log_text(raw: String, force_truncated: bool) -> String {
    if raw.len() <= MAX_FULL_LOG_CHARS {
        return if force_truncated {
            format!("{raw}\n[...truncated at 16KB]")
        } else {
            raw
        };
    }
    match raw.char_indices().nth(MAX_FULL_LOG_CHARS) {
        None => {
            if force_truncated {
                format!("{raw}\n[...truncated at 16KB]")
            } else {
                raw
            }
        }
        Some((byte_idx, _)) => format!("{}\n[...truncated at 16KB]", &raw[..byte_idx]),
    }
}

pub(super) fn format_tool_args_full(args: &Value) -> String {
    match args {
        Value::Null => String::new(),
        Value::Object(map) if map.is_empty() => String::new(),
        _ => {
            let mut remaining = MAX_FULL_LOG_CHARS;
            let mut truncated = false;
            let redacted = redact_sensitive_json_capped(args, &mut remaining, &mut truncated);
            let formatted =
                serde_json::to_string_pretty(&redacted).unwrap_or_else(|_| redacted.to_string());
            cap_full_log_text(formatted, truncated)
        }
    }
}

pub(super) fn format_tool_result_full(result: &Result<Value, String>) -> String {
    match result {
        Err(e) => {
            let (prefix, cut) =
                slice_prefix_chars(e, MAX_FULL_LOG_CHARS + REDACT_BOUNDARY_SLACK_CHARS);
            cap_full_log_text(redact_secret_patterns(prefix), cut)
        }
        Ok(v) => {
            let mut remaining = MAX_FULL_LOG_CHARS;
            let mut truncated = false;
            let redacted = redact_sensitive_json_capped(v, &mut remaining, &mut truncated);
            let formatted =
                serde_json::to_string_pretty(&redacted).unwrap_or_else(|_| redacted.to_string());
            cap_full_log_text(formatted, truncated)
        }
    }
}

fn format_log_value(val: &Value, max_chars: usize) -> String {
    match val {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => format!("\"{}\"", truncate_for_log(s, max_chars)),
        Value::Array(arr) => format!("[{} items]", arr.len()),
        Value::Object(map) => format!("{{{} keys}}", map.len()),
    }
}

pub(super) fn summarize_tool_args(args: &Value) -> String {
    let Some(map) = args.as_object() else {
        return String::new();
    };
    const PRIORITY_KEYS: &[&str] = &[
        "action",
        "section",
        "path",
        "paths",
        "command",
        "pattern",
        "query",
        "url",
        "name",
        "id",
        "job_id",
        "run_id",
        "lease_id",
        "target_id",
        "harness",
        "endpoint",
        "model",
        "number",
        "stream",
        "on",
        "value",
        "mode",
        "dry_run",
        "ops",
    ];
    let mut parts: Vec<String> = Vec::new();
    for key in PRIORITY_KEYS {
        if let Some(val) = map.get(*key) {
            if *key == "ops" {
                if let Some(arr) = val.as_array() {
                    let op_paths: Vec<String> = arr
                        .iter()
                        .take(3)
                        .map(|item| {
                            let op_name = item
                                .get("tool")
                                .or_else(|| item.get("op"))
                                .and_then(Value::as_str)
                                .unwrap_or("op");
                            let p = item
                                .get("path")
                                .or_else(|| item.get("args").and_then(|a| a.get("path")))
                                .and_then(Value::as_str);
                            match p {
                                Some(path) => format!("{op_name}:{}", truncate_for_log(path, 36)),
                                None => op_name.to_string(),
                            }
                        })
                        .collect();
                    let suffix = if arr.len() > 3 { ", …" } else { "" };
                    parts.push(format!(
                        "ops={} [{}{suffix}]",
                        arr.len(),
                        op_paths.join(", ")
                    ));
                }
            } else if *key == "paths" {
                if let Some(arr) = val.as_array() {
                    let preview: Vec<String> = arr
                        .iter()
                        .take(2)
                        .filter_map(Value::as_str)
                        .map(|s| truncate_for_log(s, 36))
                        .collect();
                    parts.push(format!("paths={} [{}]", arr.len(), preview.join(", ")));
                }
            } else {
                parts.push(format!("{key}={}", format_log_value(val, 64)));
            }
        }
    }
    if let Some(content) = map.get("content").and_then(Value::as_str) {
        parts.push(format!("content={}B", content.len()));
    }
    if let Some(text) = map.get("text").and_then(Value::as_str) {
        parts.push(format!("text=\"{}\"", truncate_for_log(text, 48)));
    }
    if map.contains_key("old_string") || map.contains_key("new_string") {
        let old_len = map
            .get("old_string")
            .and_then(Value::as_str)
            .map_or(0, str::len);
        let new_len = map
            .get("new_string")
            .and_then(Value::as_str)
            .map_or(0, str::len);
        parts.push(format!("diff={old_len}B->{new_len}B"));
    }
    if parts.is_empty() {
        for (k, v) in map {
            if k.starts_with('_') || is_sensitive_arg_key(k) {
                continue;
            }
            parts.push(format!("{k}={}", format_log_value(v, 48)));
            if parts.len() >= 4 {
                break;
            }
        }
    }
    truncate_for_log(&parts.join(", "), 220)
}

fn is_structured_job_payload(tool_name: &str, value: &Value) -> bool {
    (tool_name == "job_output" || tool_name == "orchestrator_jobs")
        && (value.get("status").is_some()
            || value.get("run").is_some()
            || value.get("runs").is_some()
            || value.get("jobs").is_some())
}

fn summarize_tool_result(tool_name: &str, result: &Result<Value, String>) -> (bool, String) {
    let (value, is_error) = match result {
        Ok(value) => {
            let is_job_output = is_structured_job_payload(tool_name, value);
            let is_error = (value.get("error").is_some() && !is_job_output)
                || value.get("ok").and_then(Value::as_bool) == Some(false)
                || value.get("isError").and_then(Value::as_bool) == Some(true);
            (value, is_error)
        }
        Err(message) => return (false, format!("error: {}", truncate_for_log(message, 160))),
    };

    if let Some(arr) = value.as_array() {
        return (!is_error, format!("{} item(s)", arr.len()));
    }
    let Some(map) = value.as_object() else {
        return (!is_error, format_log_value(value, 140));
    };

    if let Some(err) = map.get("error").and_then(Value::as_str) {
        return (false, format!("error: {}", truncate_for_log(err, 160)));
    }
    if map.get("available").and_then(Value::as_bool) == Some(false) {
        let reason = map
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("unavailable");
        return (
            false,
            format!("unavailable: {}", truncate_for_log(reason, 140)),
        );
    }

    let mut parts: Vec<String> = Vec::new();
    for key in [
        "path",
        "bytes",
        "replacements",
        "total_lines",
        "count",
        "completed",
        "failed",
        "exit_code",
        "status",
        "job_id",
        "url",
        "local_url",
        "name",
        "action",
        "message",
    ] {
        if let Some(val) = map.get(key) {
            if !val.is_null() {
                parts.push(format!("{key}={}", format_log_value(val, 64)));
            }
        }
    }
    if let Some(stdout) = map.get("stdout").and_then(Value::as_str) {
        let s = truncate_for_log(stdout, 96);
        if !s.is_empty() {
            parts.push(format!("out=\"{s}\""));
        }
    }
    if let Some(stderr) = map.get("stderr").and_then(Value::as_str) {
        let s = truncate_for_log(stderr, 80);
        if !s.is_empty() {
            parts.push(format!("err=\"{s}\""));
        }
    }
    if parts.is_empty() {
        if let Some(items) = map.get("content").and_then(Value::as_array) {
            if let Some(text) = items
                .iter()
                .find_map(|item| item.get("text").and_then(Value::as_str))
            {
                let snippet = truncate_for_log(text, 120);
                if !snippet.is_empty() {
                    parts.push(format!("\"{snippet}\""));
                }
            }
        }
    }
    if parts.is_empty() {
        for (k, v) in map {
            if k == "content" || k == "lines" || k == "data" || is_sensitive_arg_key(k) {
                continue;
            }
            parts.push(format!("{k}={}", format_log_value(v, 48)));
            if parts.len() >= 4 {
                break;
            }
        }
    }
    let summary = if parts.is_empty() {
        "ok".to_string()
    } else {
        truncate_for_log(&parts.join(", "), 220)
    };
    (!is_error, summary)
}

/// Wrap a tool result in the MCP `CallToolResult` envelope.
///
/// Tool implementations return raw structured JSON; the transport is the single
/// place that turns it into the spec-mandated content block. A tool-level
const MCP_TOOLS_AUTO_MAX_COUNT: usize = 15;
const MCP_TOOLS_AUTO_MAX_BYTES: usize = 24_576;
const COMPACT_SUMMARY_MAX_CHARS: usize = 140;
const COMPACT_PARAMS_MAX_ITEMS: usize = 8;

/// Strip an accidental `mcp_<slug>__` prefix if the caller passed a namespaced tool name
/// to `list_mcp_tools(tools=[...])` or `call_mcp_tool(tool=...)`.
fn normalize_remote_tool_name(server_id: &str, raw_tool: &str) -> String {
    let trimmed = raw_tool.trim();
    let expected_prefix = super::mcp_proxy::namespaced_tool_name(server_id, "");
    if let Some(stripped) = trimmed.strip_prefix(&expected_prefix) {
        if !stripped.is_empty() {
            return stripped.to_string();
        }
    }
    trimmed.to_string()
}

fn summarize_tool_description(desc: &str) -> String {
    let first_para = desc
        .split("\n\n")
        .map(str::trim)
        .find(|p| !p.is_empty())
        .unwrap_or("");
    let first_line = first_para
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let collapsed = first_line.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= COMPACT_SUMMARY_MAX_CHARS {
        return collapsed;
    }
    let mut cut = String::new();
    let mut last_space_len = 0usize;
    for (idx, ch) in collapsed.chars().enumerate() {
        if idx >= COMPACT_SUMMARY_MAX_CHARS.saturating_sub(3) {
            break;
        }
        if ch.is_whitespace() {
            last_space_len = cut.len();
        }
        cut.push(ch);
    }
    if last_space_len > 0 && last_space_len >= cut.len() / 2 {
        cut.truncate(last_space_len);
    }
    format!("{}...", cut.trim_end())
}

fn compact_tool_params(tool: &Value) -> Vec<String> {
    let Some(schema) = tool.get("inputSchema").and_then(Value::as_object) else {
        return Vec::new();
    };
    let required_set: std::collections::BTreeSet<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut req_names: Vec<String> = Vec::new();
    let mut opt_names: Vec<String> = Vec::new();
    if let Some(props) = schema.get("properties").and_then(Value::as_object) {
        let mut keys: Vec<&str> = props.keys().map(String::as_str).collect();
        keys.sort_unstable();
        for key in keys {
            if required_set.contains(key) {
                req_names.push(format!("{key}*"));
            } else {
                opt_names.push(key.to_string());
            }
        }
    } else {
        for key in &required_set {
            req_names.push(format!("{key}*"));
        }
    }
    let mut combined = req_names;
    combined.extend(opt_names);
    if combined.len() > COMPACT_PARAMS_MAX_ITEMS {
        let remaining = combined.len() - COMPACT_PARAMS_MAX_ITEMS;
        combined.truncate(COMPACT_PARAMS_MAX_ITEMS);
        combined.push(format!("+{remaining} more"));
    }
    combined
}

fn format_list_mcp_tools_response(
    server_id: &str,
    server_name: &str,
    tools: &[Value],
    detail: &str,
    filter_tools: Option<&[String]>,
) -> Value {
    let total_count = tools.len();
    if let Some(requested) = filter_tools {
        let mut matched = Vec::new();
        let mut not_found = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for raw_req in requested {
            let norm = normalize_remote_tool_name(server_id, raw_req);
            if !seen.insert(norm.clone()) {
                continue;
            }
            if let Some(tool) = tools
                .iter()
                .find(|t| t.get("name").and_then(Value::as_str) == Some(norm.as_str()))
            {
                matched.push(tool.clone());
            } else {
                not_found.push(raw_req.clone());
            }
        }
        return json!({
            "server": server_id,
            "name": server_name,
            "mode": "full",
            "total_count": total_count,
            "returned_count": matched.len(),
            "not_found": not_found,
            "tools": matched,
        });
    }

    let use_full = match detail {
        "full" => true,
        "compact" => false,
        _ => {
            if tools.len() > MCP_TOOLS_AUTO_MAX_COUNT {
                false
            } else {
                serde_json::to_vec(tools)
                    .map(|bytes| bytes.len() <= MCP_TOOLS_AUTO_MAX_BYTES)
                    .unwrap_or(false)
            }
        }
    };

    if use_full {
        return json!({
            "server": server_id,
            "name": server_name,
            "mode": "full",
            "total_count": total_count,
            "returned_count": total_count,
            "tools": tools,
        });
    }

    let compact_tools: Vec<Value> = tools
        .iter()
        .map(|tool| {
            let name = tool.get("name").and_then(Value::as_str).unwrap_or_default();
            let desc = tool
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or_default();
            json!({
                "name": name,
                "params": compact_tool_params(tool),
                "summary": summarize_tool_description(desc),
            })
        })
        .collect();

    json!({
        "server": server_id,
        "name": server_name,
        "mode": "compact",
        "total_count": total_count,
        "hint": format!(
            "Call list_mcp_tools(server='{server_id}', tools=['...']) to load full input schemas for 1-5 tools before calling call_mcp_tool."
        ),
        "tools": compact_tools,
    })
}

fn levenshtein_distance(a: &str, b: &str) -> usize {
    let b_chars: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b_chars.len()).collect();
    let mut curr = vec![0usize; b_chars.len() + 1];
    for (i, ac) in a.chars().enumerate() {
        curr[0] = i + 1;
        for (j, &bc) in b_chars.iter().enumerate() {
            let cost = usize::from(ac != bc);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b_chars.len()]
}

fn suggest_similar_tools(query: &str, catalog: &[Value], max_suggestions: usize) -> Vec<String> {
    let q_lower = query.to_ascii_lowercase();
    let q_tokens: Vec<&str> = q_lower
        .split(['_', '-', ' '])
        .filter(|t| t.len() >= 2)
        .collect();

    let mut scored: Vec<(usize, usize, String)> = catalog
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str))
        .map(|name| {
            let lower = name.to_ascii_lowercase();
            let substr_bonus = if lower.contains(&q_lower) || q_lower.contains(&lower) {
                0
            } else if !q_tokens.is_empty() && q_tokens.iter().any(|tok| lower.contains(tok)) {
                1
            } else {
                2
            };
            let dist = levenshtein_distance(&q_lower, &lower);
            (substr_bonus, dist, name.to_string())
        })
        .collect();

    scored.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    scored
        .into_iter()
        .take(max_suggestions)
        .map(|(_, _, name)| name)
        .collect()
}

fn validate_mcp_tool_call(
    server_id: &str,
    tool_name: &str,
    arguments: &Value,
    catalog: &[Value],
) -> Option<Value> {
    let Some(tool_def) = catalog
        .iter()
        .find(|t| t.get("name").and_then(Value::as_str) == Some(tool_name))
    else {
        let suggestions = suggest_similar_tools(tool_name, catalog, 5);
        return Some(json!({
            "error": "tool_not_found",
            "message": format!("Tool '{tool_name}' not found on server '{server_id}'"),
            "server": server_id,
            "tool": tool_name,
            "did_you_mean": suggestions,
        }));
    };

    if let Some(required) = tool_def
        .get("inputSchema")
        .and_then(|s| s.get("required"))
        .and_then(Value::as_array)
    {
        let args_obj = arguments.as_object();
        let missing: Vec<String> = required
            .iter()
            .filter_map(Value::as_str)
            .filter(|req| match args_obj {
                Some(map) => !map.contains_key(*req) || map.get(*req).is_some_and(Value::is_null),
                None => true,
            })
            .map(str::to_string)
            .collect();
        if !missing.is_empty() {
            return Some(json!({
                "error": "invalid_arguments",
                "message": format!("missing required argument(s): {}", missing.join(", ")),
                "server": server_id,
                "tool": tool_name,
                "missing_required": missing,
                "inputSchema": tool_def.get("inputSchema").cloned().unwrap_or_else(|| json!({})),
            }));
        }
    }

    None
}

/// `{"error": ...}` value (or a dispatch error) marks the result as `isError`.
///
/// v0.7.6 parity: `job_output` reports killed jobs and non-zero exit codes as
/// ordinary fields (`status` / `exit_code`) in a successful result, so those
/// results must never be promoted to `isError: true` by the transport.
pub(super) fn mcp_call_tool_result_for(tool_name: &str, result: Result<Value, String>) -> Value {
    let (value, is_error) = match result {
        Ok(value) => {
            let is_job_output = is_structured_job_payload(tool_name, &value);
            let upstream_is_error = value
                .get("isError")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let is_error = upstream_is_error || (value.get("error").is_some() && !is_job_output);
            (value, is_error)
        }
        Err(message) => (json!({ "error": message }), true),
    };

    // `read_media` (and similar tools) already build spec-shaped MCP content
    // blocks. Forward them as-is instead of hiding images inside a JSON string.
    let preformed_content = value
        .get("content")
        .and_then(Value::as_array)
        .filter(|blocks| {
            !blocks.is_empty()
                && blocks
                    .iter()
                    .all(|block| block.get("type").and_then(Value::as_str).is_some())
        })
        .cloned();
    if let Some(content) = preformed_content {
        return json!({
            "content": content,
            "isError": is_error,
        });
    }

    let text = serde_json::to_string(&value).unwrap_or_else(|error| {
        format!("{{\"error\":\"failed to serialize tool result: {error}\"}}")
    });

    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": is_error,
    })
}

#[cfg(test)]
pub(super) fn mcp_call_tool_result(result: Result<Value, String>) -> Value {
    mcp_call_tool_result_for("", result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhm_core::policy::NodePolicy;
    use rhm_core::protocol::JsonRpcRequest;

    #[test]
    fn tool_call_summaries_are_redacted_before_logging_and_events() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let events_cb = Arc::clone(&events);
        let mut state = AppState::new(NodePolicy::default(), None, true);
        state.on_event = Some(Arc::new(move |event| {
            events_cb
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(event);
        }));

        let _ = finish_tool_call(
            &state,
            Some(json!(1)),
            7,
            "bash_exec",
            "command=echo sk-abcdefghijklmnop1234".to_string(),
            "args_full".to_string(),
            Instant::now(),
            Err("failed with sk-zyxwvutsrqponmlk9876".to_string()),
        );

        let logs = lock_recent_logs(&state.recent_logs);
        let entry = logs.back().expect("recent log entry");
        assert_eq!(entry["args_summary"], "command=echo sk-...[REDACTED]");
        assert_eq!(
            entry["result_summary"],
            "error: failed with sk-...[REDACTED]"
        );

        let recorded = events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match recorded.last().expect("tool call event") {
            NodeEvent::ToolCall {
                args_summary,
                result_summary,
                ..
            } => {
                assert_eq!(args_summary, "command=echo sk-...[REDACTED]");
                assert_eq!(result_summary, "error: failed with sk-...[REDACTED]");
            }
            other => panic!("expected ToolCall event, got {other:?}"),
        }
    }

    #[test]
    fn tool_call_started_event_redacts_args_summary() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let events_cb = Arc::clone(&events);
        let mut state = AppState::new(NodePolicy::default(), None, true);
        state.on_event = Some(Arc::new(move |event| {
            events_cb
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(event);
        }));

        let request: JsonRpcRequest = serde_json::from_value(json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "unknown_tool_for_redaction_test",
                "arguments": { "command": "echo sk-abcdefghijklmnop1234" }
            }
        }))
        .expect("valid JSON-RPC request");

        let _ = dispatch_rpc(&state, request, None);

        let recorded = events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match recorded.first().expect("tool call started event") {
            NodeEvent::ToolCallStarted { args_summary, .. } => {
                assert!(!args_summary.contains("sk-abcdefghijklmnop1234"));
                assert!(args_summary.contains("[REDACTED]"));
            }
            other => panic!("expected ToolCallStarted event, got {other:?}"),
        }
    }

    #[test]
    fn list_mcp_tools_auto_mode_switches_compact_above_count_or_byte_thresholds() {
        let make_tool = |i: usize, desc: &str| {
            json!({
                "name": format!("tool_{i:02}"),
                "description": desc,
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "chat_id": { "type": "string" },
                        "opt_b": { "type": "string" },
                        "opt_a": { "type": "string" }
                    },
                    "required": ["chat_id"]
                }
            })
        };

        // Small server (<= 15 tools and <= 24 KiB) -> full
        let small: Vec<Value> = (0..5).map(|i| make_tool(i, "Short description")).collect();
        let resp_small = format_list_mcp_tools_response("blender", "Blender", &small, "auto", None);
        assert_eq!(resp_small["mode"], "full");
        assert_eq!(resp_small["total_count"], 5);
        assert!(resp_small["tools"][0].get("inputSchema").is_some());

        // Large count (> 15 tools) -> compact with all tools
        let many: Vec<Value> = (0..16)
            .map(|i| make_tool(i, "First line summary.\n\nSecond paragraph ignored."))
            .collect();
        let resp_many =
            format_list_mcp_tools_response("telegram-mcp", "Telegram", &many, "auto", None);
        assert_eq!(resp_many["mode"], "compact");
        assert_eq!(resp_many["total_count"], 16);
        assert_eq!(resp_many["tools"].as_array().unwrap().len(), 16);
        assert_eq!(
            resp_many["tools"][0]["params"],
            json!(["chat_id*", "opt_a", "opt_b"])
        );
        assert_eq!(resp_many["tools"][0]["summary"], "First line summary.");

        // Small count (<= 15) but > 24 KiB serialized -> compact
        let huge_desc = "word ".repeat(6000);
        let heavy = vec![make_tool(0, &huge_desc)];
        let resp_heavy = format_list_mcp_tools_response("heavy-mcp", "Heavy", &heavy, "auto", None);
        assert_eq!(resp_heavy["mode"], "compact");
        assert!(
            resp_heavy["tools"][0]["summary"].as_str().unwrap().len() <= COMPACT_SUMMARY_MAX_CHARS
        );
        assert!(resp_heavy["tools"][0]["summary"]
            .as_str()
            .unwrap()
            .ends_with("..."));

        // Filtered tools returns full schemas + not_found + tolerates mcp_<slug>__ prefix
        let filter = vec![
            "mcp_telegram_mcp__tool_02".to_string(),
            "nonexistent".to_string(),
        ];
        let resp_filtered = format_list_mcp_tools_response(
            "telegram-mcp",
            "Telegram",
            &many,
            "auto",
            Some(&filter),
        );
        assert_eq!(resp_filtered["mode"], "full");
        assert_eq!(resp_filtered["returned_count"], 1);
        assert_eq!(resp_filtered["tools"][0]["name"], "tool_02");
        assert_eq!(resp_filtered["not_found"], json!(["nonexistent"]));
    }

    #[test]
    fn compact_params_truncates_beyond_eight_items() {
        let mut props = serde_json::Map::new();
        for idx in 0..10 {
            props.insert(format!("p{idx:02}"), json!({ "type": "string" }));
        }
        let tool = json!({
            "name": "many_params",
            "inputSchema": {
                "type": "object",
                "properties": props,
                "required": ["p09", "p01"]
            }
        });
        let params = compact_tool_params(&tool);
        assert_eq!(params.len(), 9);
        assert_eq!(params[0], "p01*");
        assert_eq!(params[1], "p09*");
        assert_eq!(params[8], "+2 more");
    }

    #[test]
    fn call_mcp_tool_validation_handles_prefix_suggestions_and_missing_required() {
        let catalog = vec![
            json!({
                "name": "send_message",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "chat_id": { "type": "string" },
                        "message": { "type": "string" }
                    },
                    "required": ["chat_id", "message"]
                }
            }),
            json!({
                "name": "inspect_document",
                "inputSchema": { "type": "object", "properties": {} }
            }),
        ];

        assert_eq!(
            normalize_remote_tool_name("telegram-mcp", "mcp_telegram_mcp__send_message"),
            "send_message"
        );

        let unknown = validate_mcp_tool_call("telegram-mcp", "send_msg", &json!({}), &catalog)
            .expect("unknown tool should error");
        assert_eq!(unknown["error"], "tool_not_found");
        assert_eq!(unknown["did_you_mean"][0], "send_message");

        let missing = validate_mcp_tool_call(
            "telegram-mcp",
            "send_message",
            &json!({ "chat_id": "123" }),
            &catalog,
        )
        .expect("missing required arg should error");
        assert_eq!(missing["error"], "invalid_arguments");
        assert_eq!(missing["missing_required"], json!(["message"]));
        assert!(missing["inputSchema"].get("properties").is_some());

        assert!(validate_mcp_tool_call(
            "telegram-mcp",
            "send_message",
            &json!({ "chat_id": "123", "message": "hi" }),
            &catalog,
        )
        .is_none());
    }

    #[test]
    fn mcp_call_tool_result_preserves_native_image_content_and_is_error() {
        let upstream = json!({
            "content": [
                { "type": "text", "text": "Photo sheet" },
                { "type": "image", "data": "AAAA", "mimeType": "image/png" }
            ],
            "isError": false
        });
        let wrapped = mcp_call_tool_result_for("call_mcp_tool", Ok(upstream));
        assert_eq!(wrapped["isError"], false);
        assert_eq!(wrapped["content"][1]["type"], "image");

        let upstream_err = json!({
            "content": [{ "type": "text", "text": "failed" }],
            "isError": true
        });
        let wrapped_err = mcp_call_tool_result_for("call_mcp_tool", Ok(upstream_err));
        assert_eq!(wrapped_err["isError"], true);
    }
}
