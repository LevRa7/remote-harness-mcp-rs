//! Web UI landing, `/health`, `/api/web/*` dashboard endpoints, and `/share/*`
//! public share handlers.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, Extensions, HeaderMap, HeaderName, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::stream;
use rhm_core::node_tools;
use rhm_core::policy::NodePolicy;
use serde_json::{json, Value};

use super::auth::{
    authenticate_web_request, bearer_credential, begin_token_auth_attempt,
    clear_session_cookie_header, client_rate_limit_key, constant_time_eq, extract_cookie,
    https_session_active, is_direct_loopback_request, peer_addr_from_extensions,
    rate_limited_response, record_token_auth_result, request_is_authorized, request_presents_token,
    set_session_cookie_header, two_factor_required_response,
};
use super::local_control::{dispatch_control_action, ControlOrigin};
use super::{
    lock_lang, lock_policy, lock_public_url, lock_recent_logs, lock_sessions,
    public_base_from_request, AppState, WEB_SESSION_COOKIE_NAME,
};

/// Content-Security-Policy for the built-in Web UI. The page renders inline
/// `<script>`/`<style>` blocks and inline event handlers, so `'unsafe-inline'`
/// is required, but every directive is otherwise pinned to the node origin:
/// no third-party scripts, styles, frames, or XHR targets are allowed.
const WEB_UI_CSP: &str = "default-src 'self'; script-src 'self' 'unsafe-inline'; \
     style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; \
     font-src 'self' data:; object-src 'none'; base-uri 'self'; form-action 'self'; \
     frame-ancestors 'none'";

fn apply_web_ui_security_headers(response: &mut Response) {
    let headers = response.headers_mut();
    headers.insert(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static(WEB_UI_CSP),
    );
    headers.insert(
        HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("DENY"),
    );
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
}

#[cfg(test)]
pub(super) fn web_app_response(
    state: &AppState,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
    auto_open_connect: bool,
) -> Response {
    web_app_response_with_peer(state, headers, params, auto_open_connect, None)
}

pub(super) fn web_app_response_with_peer(
    state: &AppState,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
    auto_open_connect: bool,
    peer_addr: Option<SocketAddr>,
) -> Response {
    let public_base = public_base_from_request(
        headers,
        peer_addr,
        state.trust_tailscale_headers,
        state.trust_cf_headers,
        state.bound_port.load(Ordering::Relaxed),
    );
    let lang = lock_lang(&state.landing_lang).clone();
    let server_name = lock_policy(&state.policy).server_name.clone();
    let two_factor_enabled = state.password_store.is_enabled();

    let has_valid_cookie = extract_cookie(headers, WEB_SESSION_COOKIE_NAME)
        .is_some_and(|sid| state.web_sessions.validate(&sid));

    // Public GET / still inspects an optional token to decide whether to mint a
    // web session. Feed those token probes through the same limiter as the
    // protected routes so they cannot be brute-forced for free.
    let token_presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(bearer_credential)
        .is_some()
        || (!state.strict_header_auth && params.contains_key("token"));
    let rate_limit_key = if token_presented && !state.no_auth {
        match begin_token_auth_attempt(state, headers, peer_addr) {
            Ok(key) => Some(key),
            Err(response) => return response,
        }
    } else {
        None
    };

    let token_ok = if state.no_auth {
        true
    } else if let Some(expected) = state.token.as_deref().filter(|t| !t.is_empty()) {
        let header_ok = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(bearer_credential)
            .is_some_and(|provided| constant_time_eq(provided.as_bytes(), expected.as_bytes()));
        // Strict header-only mode must not mint a web session from the
        // `?token=` query parameter.
        let query_ok = !state.strict_header_auth
            && params
                .get("token")
                .is_some_and(|provided| constant_time_eq(provided.as_bytes(), expected.as_bytes()));
        header_ok || query_ok
    } else {
        // Fail closed when auth is enabled but no non-empty token is
        // configured, matching the middleware's behavior in auth.rs.
        false
    };

    let (authenticated, token_verified, minted_session) = if has_valid_cookie {
        (true, true, None)
    } else if token_ok && !two_factor_enabled {
        let sid = state.web_sessions.create();
        (true, true, Some(sid))
    } else if token_ok && two_factor_enabled {
        (false, true, None)
    } else {
        (false, false, None)
    };

    if let Some(key) = rate_limit_key.as_deref() {
        if let Some(response) = record_token_auth_result(state, key, token_ok) {
            return response;
        }
    }

    let ctx = crate::landing::WebAppPageContext {
        server_name: &server_name,
        version: env!("CARGO_PKG_VERSION"),
        base_url: &public_base,
        lang: &lang,
        authenticated,
        token_verified,
        two_factor_enabled,
        no_auth: state.no_auth,
        auto_open_connect,
    };
    let html = crate::landing::render_web_app(&ctx);

    let mut response = (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        html,
    )
        .into_response();
    if let Some(sid) = minted_session {
        if let Ok(cookie) =
            set_session_cookie_header(&sid, https_session_active(state, headers, peer_addr))
        {
            response.headers_mut().insert(header::SET_COOKIE, cookie);
        }
    }
    apply_web_ui_security_headers(&mut response);
    response
}

// ---------------------------------------------------------------------------
// Health / Root
// ---------------------------------------------------------------------------

pub(super) async fn root_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    Query(params): Query<HashMap<String, String>>,
    extensions: Extensions,
) -> Response {
    if crate::landing::is_browser(&headers) {
        return web_app_response_with_peer(
            &state,
            &headers,
            &params,
            false,
            peer_addr_from_extensions(&extensions),
        );
    }
    // P1: non-browser `GET /` is a status probe, not an authenticated API. It
    // must expose exactly the same redacted payload as `/health` so the
    // workspace path, tunnel URL and server identity never leak to
    // unauthenticated external callers.
    match health_payload_for_request(&state, &headers, uri.query(), &extensions) {
        Ok(payload) => Json(payload).into_response(),
        Err(response) => response,
    }
}

pub(super) async fn health(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    extensions: Extensions,
) -> Response {
    match health_payload_for_request(&state, &headers, uri.query(), &extensions) {
        Ok(payload) => Json(payload).into_response(),
        Err(response) => response,
    }
}

/// Return the full health payload only to direct loopback callers (local
/// CLI/TUI) or requests carrying valid node credentials; everyone else gets
/// the minimal liveness payload. `/` and `/health` share this decision.
///
/// A presented bearer/query token is always rate-limited, even on this public
/// probe, and a lockout short-circuits with the limiter's 429 response.
#[allow(clippy::result_large_err)]
fn health_payload_for_request(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    extensions: &Extensions,
) -> Result<Value, Response> {
    let direct_loopback = headers.get(header::ORIGIN).is_none()
        && peer_addr_from_extensions(extensions).is_some_and(|addr| addr.ip().is_loopback())
        && is_direct_loopback_request(headers);

    let rate_limit_key =
        if request_presents_token(headers, query, state.strict_header_auth) && !state.no_auth {
            Some(begin_token_auth_attempt(
                state,
                headers,
                peer_addr_from_extensions(extensions),
            )?)
        } else {
            None
        };

    // `/health` accepts either a valid web session cookie or the node bearer
    // token (2FA stays a web-login concern). Token validity is tracked
    // separately from the cookie so a presented token is always scored
    // correctly by the limiter.
    let token_authenticated = request_is_authorized(
        state.token.as_deref(),
        state.no_auth,
        headers,
        query,
        state.strict_header_auth,
    );
    let authenticated = token_authenticated
        || extract_cookie(headers, WEB_SESSION_COOKIE_NAME)
            .is_some_and(|sid| state.web_sessions.validate(&sid));
    if let Some(key) = rate_limit_key.as_deref() {
        if let Some(response) = record_token_auth_result(state, key, token_authenticated) {
            return Err(response);
        }
    }

    Ok(if direct_loopback || authenticated {
        health_payload(state)
    } else {
        health_public_payload()
    })
}

/// Minimal liveness payload for unauthenticated non-loopback callers.
fn health_public_payload() -> Value {
    json!({
        "status": "ok",
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
    })
}

pub(super) fn health_payload(state: &AppState) -> Value {
    let (server_name, read_only, workspace) = {
        let policy = lock_policy(&state.policy);
        (
            policy.server_name.clone(),
            policy.read_only,
            policy.workspace.to_string_lossy().into_owned(),
        )
    };
    let (paused, remote_control, sandbox_enabled, sandbox_network) = {
        let rt = node_tools::node_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (sandbox_enabled, sandbox_network) = match &rt.sandbox {
            Some(sb) => (sb.enabled, sb.network),
            None => (false, false),
        };
        (
            rt.paused,
            rt.remote_control,
            sandbox_enabled,
            sandbox_network,
        )
    };
    let active_sse_sessions = lock_sessions(&state.sessions)
        .values()
        .filter(|session| session.streaming)
        .count();
    let usage_today = state.tool_calls.load(Ordering::Relaxed);
    let public_url = lock_public_url(&state.public_url).clone();
    let language = lock_lang(&state.landing_lang).clone();

    let orch_summary = rhm_core::orchestrator::health_summary();
    let orchestrator_enabled = orch_summary
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let orchestrator_harnesses = orch_summary
        .get("cli_harnesses_enabled")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let orchestrator_endpoints = orch_summary
        .get("api_endpoints_enabled")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let orchestrator_running = orch_summary
        .get("active_runs")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cli_models = orch_summary
        .get("cli_models")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let api_models = orch_summary
        .get("api_models")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let orchestrator_models = cli_models + api_models;

    let bound_port = state.bound_port.load(Ordering::Relaxed);
    let requested_port = state.requested_port.load(Ordering::Relaxed);
    let port_drifted = requested_port != 0 && bound_port != 0 && bound_port != requested_port;

    json!({
        "status": "ok",
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "server": &server_name,
        "server_name": &server_name,
        "name": &server_name,
        "port": (bound_port != 0).then_some(bound_port),
        "bound_port": (bound_port != 0).then_some(bound_port),
        "requested_port": (requested_port != 0).then_some(requested_port),
        "port_drifted": port_drifted,
        "read_only": read_only,
        "workspace": workspace,
        "active_sse_sessions": active_sse_sessions,
        "paused": paused,
        "remote_control": remote_control,
        "sandbox_enabled": sandbox_enabled,
        "sandbox_network": sandbox_network,
        "usage_today": usage_today,
        "public_url": public_url,
        "language": language,
        "two_factor_enabled": state.password_store.is_enabled(),
        "orchestrator_enabled": orchestrator_enabled,
        "orchestrator_harnesses": orchestrator_harnesses,
        "orchestrator_endpoints": orchestrator_endpoints,
        "orchestrator_models": orchestrator_models,
        "orchestrator_running": orchestrator_running,
        "orchestrator": orch_summary,
    })
}

// ---------------------------------------------------------------------------
// Web Dashboard API (/api/web/*)
// ---------------------------------------------------------------------------

pub(super) async fn web_login(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: Extensions,
    Json(payload): Json<Value>,
) -> Response {
    let rl_key = client_rate_limit_key(&state, &headers, peer_addr_from_extensions(&extensions));
    let two_factor_enabled = state.password_store.is_enabled();
    if let Err(retry_after) = state.auth_rate_limiter.check(&rl_key) {
        return rate_limited_response(retry_after, two_factor_enabled);
    }

    let raw_token = payload
        .get("token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let raw_password = payload
        .get("password")
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut effective_password = raw_password;
    let token_ok = if state.no_auth {
        true
    } else if let Some(expected) = state.token.as_deref().filter(|t| !t.is_empty()) {
        if constant_time_eq(raw_token.as_bytes(), expected.as_bytes()) {
            true
        } else if raw_password.is_empty() {
            if let Some((tok_part, pass_part)) = raw_token.split_once(':') {
                if constant_time_eq(tok_part.as_bytes(), expected.as_bytes()) {
                    effective_password = pass_part;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        }
    } else {
        // Fail closed when auth is enabled but no non-empty token is configured.
        false
    };

    if !token_ok {
        return match state.auth_rate_limiter.record_failure(&rl_key) {
            Err(retry_after) => rate_limited_response(retry_after, two_factor_enabled),
            Ok(()) => (
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "ok": false,
                    "error": "invalid token",
                    "two_factor_required": two_factor_enabled,
                    "token_verified": false,
                })),
            )
                .into_response(),
        };
    }

    if two_factor_enabled {
        if effective_password.is_empty() {
            return two_factor_required_response(None);
        }
        if !state.verify_two_factor_password(effective_password).await {
            return match state.auth_rate_limiter.record_failure(&rl_key) {
                Err(retry_after) => rate_limited_response(retry_after, true),
                Ok(()) => two_factor_required_response(Some("invalid 2FA password")),
            };
        }
    }

    state.auth_rate_limiter.record_success(&rl_key);
    let session_id = state.web_sessions.create();
    let mut response = (StatusCode::OK, Json(json!({ "ok": true }))).into_response();
    if let Ok(cookie) = set_session_cookie_header(
        &session_id,
        https_session_active(&state, &headers, peer_addr_from_extensions(&extensions)),
    ) {
        response.headers_mut().insert(header::SET_COOKIE, cookie);
    }
    response
}

pub(super) async fn web_logout(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: Extensions,
) -> Response {
    if let Some(sid) = extract_cookie(&headers, WEB_SESSION_COOKIE_NAME) {
        state.web_sessions.remove(&sid);
    }
    let mut response = (StatusCode::OK, Json(json!({ "ok": true }))).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        clear_session_cookie_header(https_session_active(
            &state,
            &headers,
            peer_addr_from_extensions(&extensions),
        )),
    );
    response
}

/// Maximum number of rendered QR SVGs kept in the per-state cache. More than
/// one slot matters because a browser can alternate between `localhost` and
/// Tailscale/Cloudflare URLs.
pub(super) const QR_SVG_CACHE_LIMIT: usize = 8;

/// Render (or reuse) the QR SVG for the MCP endpoint URL. The polling
/// `/api/web/state` handler calls this every ~2s; the QR payload only
/// changes when the public URL or token changes, so rendered SVGs are cached
/// keyed by the exact endpoint string.
pub(super) fn cached_qr_svg(state: &AppState, endpoint: &str) -> String {
    let mut cache = state
        .qr_svg_cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(idx) = cache.iter().position(|(cached, _)| cached == endpoint) {
        // Refresh recency so an actively polled endpoint is evicted last.
        let entry = cache.remove(idx);
        let svg = entry.1.clone();
        cache.push(entry);
        return svg;
    }
    let svg = rhm_core::qr::render_qr_svg(endpoint).unwrap_or_default();
    while cache.len() >= QR_SVG_CACHE_LIMIT {
        cache.remove(0);
    }
    cache.push((endpoint.to_string(), svg.clone()));
    svg
}

/// Maximum number of recent runs included in `/api/web/state` polls.
const WEB_STATE_RUN_LIMIT: usize = 20;
/// Cap on compact per-run action summaries embedded in `/api/web/state`.
/// The full action list (including `args_full` / `result_full` bodies) is
/// served on demand by `/api/web/runs/{id}`.
const WEB_STATE_RUN_ACTIONS_PREVIEW: usize = 12;

/// Strip the heavy `args_full` / `result_full` payloads from a stored log
/// entry for the slim polling payload. The full entry stays in
/// `state.recent_logs` so `/api/web/logs/{call_id}` can serve it on demand.
fn slim_web_log_entry(entry: &Value) -> Value {
    let Some(map) = entry.as_object() else {
        return entry.clone();
    };
    let has_details = ["args_full", "result_full"].iter().any(|key| {
        map.get(*key)
            .and_then(Value::as_str)
            .is_some_and(|payload| !payload.is_empty())
    });
    // Build the slim object field by field instead of cloning the whole entry
    // and deleting the heavy keys afterwards: cloning first would copy
    // `args_full` / `result_full` on every 2s dashboard poll.
    let mut slim = serde_json::Map::with_capacity(map.len().saturating_sub(1));
    for (key, value) in map {
        if key == "args_full" || key == "result_full" {
            continue;
        }
        slim.insert(key.clone(), value.clone());
    }
    slim.insert("has_details".to_string(), Value::Bool(has_details));
    Value::Object(slim)
}

/// Format a lightweight [`RunActionSummary`] for the `/api/web/state` polling
/// payload, preserving the exact JSON shape expected by the Web UI.
pub(super) fn slim_web_run_action(
    action: &rhm_core::orchestrator::runs::RunActionSummary,
) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("key".to_string(), json!(&action.key));
    map.insert("timestamp".to_string(), json!(&action.timestamp));
    map.insert("level".to_string(), json!(&action.level));
    map.insert("tool_name".to_string(), json!(&action.tool_name));
    map.insert("tool_label".to_string(), json!(&action.tool_label));
    map.insert("args_summary".to_string(), json!(&action.args_summary));
    map.insert("result_summary".to_string(), json!(&action.result_summary));
    if let Some(duration_ms) = action.duration_ms {
        map.insert("duration_ms".to_string(), json!(duration_ms));
    }
    map.insert("running".to_string(), json!(action.running));
    Value::Object(map)
}

/// Format a [`SubagentRunSummary`] from `list_run_summaries` for
/// `/api/web/state`: preserves the exact polling JSON shape (`action_count`,
/// `actions`, no full `prompt`, no `full_output`, no heavy action payloads)
/// without cloning prompts or `args_full` / `result_full` strings.
pub(super) fn slim_web_run_entry(run: &rhm_core::orchestrator::runs::SubagentRunSummary) -> Value {
    let compact: Vec<Value> = run.actions_tail.iter().map(slim_web_run_action).collect();

    let mut map = serde_json::Map::new();
    map.insert("run_id".to_string(), json!(&run.run_id));
    map.insert("batch_id".to_string(), json!(&run.batch_id));
    map.insert("target_id".to_string(), json!(&run.target_id));
    map.insert("target_kind".to_string(), json!(&run.target_kind));
    map.insert("model".to_string(), json!(&run.model));
    map.insert("role".to_string(), json!(&run.role));
    map.insert("prompt_summary".to_string(), json!(&run.prompt_summary));
    map.insert("status".to_string(), json!(&run.status));
    map.insert("agent_state".to_string(), json!(&run.agent_state));
    if let Some(reason) = &run.blocked_reason {
        map.insert("blocked_reason".to_string(), json!(reason));
    }
    map.insert("seen".to_string(), json!(run.seen));
    if let Some(path) = &run.worktree_path {
        map.insert("worktree_path".to_string(), json!(path));
    }
    if let Some(branch) = &run.worktree_branch {
        map.insert("worktree_branch".to_string(), json!(branch));
    }
    if let Some(diff_stat) = &run.diff_stat {
        map.insert("diff_stat".to_string(), json!(diff_stat));
    }
    if !run.changed_files.is_empty() {
        map.insert("changed_files".to_string(), json!(&run.changed_files));
    }
    map.insert(
        "started_at_unix_ms".to_string(),
        json!(run.started_at_unix_ms),
    );
    map.insert("elapsed_ms".to_string(), json!(run.elapsed_ms));
    map.insert("exit_code".to_string(), json!(run.exit_code));
    map.insert("turns_used".to_string(), json!(run.turns_used));
    map.insert("output_preview".to_string(), json!(&run.output_preview));
    map.insert("output_chars".to_string(), json!(run.output_chars));
    map.insert("truncated".to_string(), json!(run.truncated));
    map.insert("error".to_string(), json!(&run.error));
    map.insert("action_count".to_string(), json!(run.actions_total));
    map.insert("actions".to_string(), json!(compact));
    Value::Object(map)
}

/// Build the full on-demand run detail payload for `/api/web/runs/{id}`:
/// the run snapshot (including the full prompt), the captured output (the
/// same 32 KiB window the Desktop app reads through the orchestrator
/// runtime facade) and the complete structured action list.
fn web_run_detail_payload(run_id: &str) -> Option<Value> {
    let page = rhm_core::orchestrator::global_runtime()
        .handle_jobs(
            &NodePolicy::default(),
            &json!({
                "action": "output",
                "run_id": run_id,
                "cursor": 0,
                "max_chars": 32_768,
            }),
        )
        .ok()?;
    let run = page.get("run").cloned()?;
    let output = page
        .get("output")
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|output| !output.is_empty())
        .or_else(|| {
            run.get("output_preview")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default();
    let output_truncated = page
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let actions = rhm_core::orchestrator::read_run_actions(run_id);
    let action_count = actions.len();
    let mut value = run;
    if let Value::Object(ref mut map) = value {
        map.insert("full_output".to_string(), Value::String(output));
        map.insert(
            "output_truncated".to_string(),
            Value::Bool(output_truncated),
        );
        map.insert("action_count".to_string(), json!(action_count));
        if let Ok(actions_value) = serde_json::to_value(&actions) {
            map.insert("actions".to_string(), actions_value);
        }
    }
    Some(value)
}

/// Shared `404 Not Found` body for the on-demand detail endpoints.
fn web_detail_not_found(message: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "ok": false, "error": message })),
    )
        .into_response()
}

/// On-demand run detail endpoint. Uses the exact same web auth (session
/// cookie / bearer token / 2FA) as `/api/web/state`, and the same Origin /
/// CORS middleware applies because it lives under `/api/web/`.
pub(super) async fn web_run_detail(
    State(state): State<AppState>,
    AxumPath(run_id): AxumPath<String>,
    headers: HeaderMap,
    uri: Uri,
    extensions: Extensions,
) -> Response {
    if let Err(resp) = authenticate_web_request(
        &state,
        &headers,
        uri.query(),
        peer_addr_from_extensions(&extensions),
    )
    .await
    {
        return resp;
    }
    // `handle_jobs` may `block_in_place`, so never call it directly on an
    // async Axum worker thread.
    match tokio::task::spawn_blocking(move || web_run_detail_payload(&run_id)).await {
        Ok(Some(payload)) => (StatusCode::OK, Json(payload)).into_response(),
        Ok(None) => web_detail_not_found("run not found"),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

/// On-demand log detail endpoint keyed on `call_id`. The full entry
/// (including `args_full` / `result_full`) is kept in memory by
/// `finish_tool_call` even though the polling payload omits those fields.
pub(super) async fn web_log_detail(
    State(state): State<AppState>,
    AxumPath(call_id): AxumPath<String>,
    headers: HeaderMap,
    uri: Uri,
    extensions: Extensions,
) -> Response {
    if let Err(resp) = authenticate_web_request(
        &state,
        &headers,
        uri.query(),
        peer_addr_from_extensions(&extensions),
    )
    .await
    {
        return resp;
    }
    let Ok(call_id) = call_id.trim().parse::<u64>() else {
        return web_detail_not_found("log entry not found");
    };
    lock_recent_logs(&state.recent_logs)
        .iter()
        .rev()
        .find(|entry| entry.get("call_id").and_then(Value::as_u64) == Some(call_id))
        .cloned()
        .map(|entry| (StatusCode::OK, Json(entry)).into_response())
        .unwrap_or_else(|| web_detail_not_found("log entry not found"))
}

pub(super) async fn web_state(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    extensions: Extensions,
) -> Response {
    let peer_addr = peer_addr_from_extensions(&extensions);
    if let Err(resp) = authenticate_web_request(&state, &headers, uri.query(), peer_addr).await {
        return resp;
    }

    let (server_name, read_only, workspace) = {
        let policy = lock_policy(&state.policy);
        (
            policy.server_name.clone(),
            policy.read_only,
            policy.workspace.to_string_lossy().into_owned(),
        )
    };
    let (paused, remote_control, sandbox_enabled, sandbox_network) = {
        let rt = node_tools::node_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (sandbox_enabled, sandbox_network) = match &rt.sandbox {
            Some(sb) => (sb.enabled, sb.network),
            None => (false, false),
        };
        (
            rt.paused,
            rt.remote_control,
            sandbox_enabled,
            sandbox_network,
        )
    };
    let active_sse_sessions = lock_sessions(&state.sessions)
        .values()
        .filter(|session| session.streaming)
        .count();
    let tool_calls = state.tool_calls.load(Ordering::Relaxed);
    let bound_port = state.bound_port.load(Ordering::Relaxed);
    let requested_port = state.requested_port.load(Ordering::Relaxed);
    let port_drifted = requested_port != 0 && bound_port != 0 && bound_port != requested_port;
    let public_url = public_base_from_request(
        &headers,
        peer_addr,
        state.trust_tailscale_headers,
        state.trust_cf_headers,
        bound_port,
    );
    let mcp_url = format!("{public_url}/mcp");
    let effective_token = state.token.as_deref().filter(|_| !state.no_auth);
    let mcp_endpoint = rhm_core::qr::build_mcp_endpoint_url(&public_url, effective_token);
    let client_config_json =
        rhm_core::qr::build_client_config_json(&server_name, &mcp_url, effective_token);
    let qr_svg = cached_qr_svg(&state, &mcp_endpoint);
    let language = lock_lang(&state.landing_lang).clone();
    let orchestrator = cached_orchestrator_snapshot_value();
    // Keep the polling payload light: compact run summaries via
    // `list_run_summaries` (no full prompt, no `full_output`, bounded compact
    // actions) and slim log rows. The heavy bodies are served on demand by
    // `/api/web/runs/{id}` and `/api/web/logs/{call_id}`.
    let recent_runs: Vec<Value> = rhm_core::orchestrator::list_run_summaries(
        WEB_STATE_RUN_LIMIT,
        WEB_STATE_RUN_ACTIONS_PREVIEW,
    )
    .iter()
    .map(slim_web_run_entry)
    .collect();
    let recent_logs: Vec<Value> = lock_recent_logs(&state.recent_logs)
        .iter()
        .map(slim_web_log_entry)
        .collect();

    (
        StatusCode::OK,
        Json(WebStatePayload {
            server_name,
            version: env!("CARGO_PKG_VERSION"),
            port: (bound_port != 0).then_some(bound_port),
            bound_port: (bound_port != 0).then_some(bound_port),
            requested_port: (requested_port != 0).then_some(requested_port),
            port_drifted,
            paused,
            read_only,
            workspace,
            remote_control,
            sandbox_enabled,
            sandbox_network,
            no_auth: state.no_auth,
            two_factor_enabled: state.password_store.is_enabled(),
            active_sse_sessions,
            tool_calls,
            public_url: public_url.clone(),
            mcp_url,
            mcp_endpoint,
            client_config_json,
            qr_svg,
            token: state.token.as_deref(),
            language,
            orchestrator: SharedJsonValue(orchestrator),
            gui_agent: rhm_core::gui_agent::ui_payload(),
            recent_runs,
            recent_logs,
            tools_hub: rhm_core::tools_hub::build_snapshot(
                &rhm_core::tools_hub::load_config(),
                Some(&public_url),
                &state.mcp_proxy.running_slugs(),
                &state.mcp_proxy.errors_snapshot(),
            ),
            update: rhm_core::updater::live_update_snapshot(),
        }),
    )
        .into_response()
}

struct SharedJsonValue(Arc<Value>);

impl serde::Serialize for SharedJsonValue {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

#[derive(serde::Serialize)]
struct WebStatePayload<'a, U: serde::Serialize> {
    server_name: String,
    version: &'static str,
    port: Option<u16>,
    bound_port: Option<u16>,
    requested_port: Option<u16>,
    port_drifted: bool,
    paused: bool,
    read_only: bool,
    workspace: String,
    remote_control: bool,
    sandbox_enabled: bool,
    sandbox_network: bool,
    no_auth: bool,
    two_factor_enabled: bool,
    active_sse_sessions: usize,
    tool_calls: u64,
    public_url: String,
    mcp_url: String,
    mcp_endpoint: String,
    client_config_json: String,
    qr_svg: String,
    token: Option<&'a str>,
    language: String,
    orchestrator: SharedJsonValue,
    gui_agent: rhm_core::gui_agent::GuiAgentUiPayload,
    recent_runs: Vec<Value>,
    recent_logs: Vec<Value>,
    tools_hub: rhm_core::tools_hub::ToolsHubSnapshot,
    update: U,
}

pub(super) async fn web_control(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    extensions: Extensions,
    Json(args): Json<Value>,
) -> Response {
    if let Err(resp) = authenticate_web_request(
        &state,
        &headers,
        uri.query(),
        peer_addr_from_extensions(&extensions),
    )
    .await
    {
        return resp;
    }
    dispatch_control_action(&state, args, ControlOrigin::Web).await
}

fn cached_orchestrator_snapshot_value() -> Arc<Value> {
    type SnapshotCache = std::sync::Mutex<Option<(u64, Arc<Value>)>>;
    static CACHE: std::sync::OnceLock<SnapshotCache> =
        std::sync::OnceLock::new();
    let rev = rhm_core::orchestrator::state_revision();
    let lock = CACHE.get_or_init(|| std::sync::Mutex::new(None));
    let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((cached_rev, ref val)) = *guard {
        if cached_rev == rev {
            return Arc::clone(val);
        }
    }
    let val =
        Arc::new(serde_json::to_value(rhm_core::orchestrator::snapshot()).unwrap_or(Value::Null));
    *guard = Some((rev, Arc::clone(&val)));
    val
}

// ---------------------------------------------------------------------------
// Public shares (/share/*)
// ---------------------------------------------------------------------------

pub(super) async fn share_root_handler(AxumPath(slug): AxumPath<String>, uri: Uri) -> Response {
    serve_public_share(&slug, uri.path()).await
}

pub(super) async fn share_subpath_handler(
    AxumPath((slug, _rest)): AxumPath<(String, String)>,
    uri: Uri,
) -> Response {
    serve_public_share(&slug, uri.path()).await
}

/// Content types a browser could treat as active content when rendered from
/// the node's own origin. Shared files of these types are forced to download
/// so untrusted bytes can never execute in (or XSS) the node's origin.
fn share_content_type_is_active(content_type: &str) -> bool {
    let lower = content_type.to_ascii_lowercase();
    lower.starts_with("text/html")
        || lower.starts_with("image/svg+xml")
        || lower.starts_with("application/xhtml+xml")
        || lower.starts_with("application/javascript")
        || lower.starts_with("text/javascript")
}

/// Every `/share/*` response serves unauthenticated public bytes, so pin it
/// down (SEC-03): `nosniff` stops content-type guessing and
/// `Content-Security-Policy: sandbox` hands the response a unique opaque
/// origin with no script or same-origin privileges, even if active content
/// sneaks past the download guard. Active file content additionally gets
/// `Content-Disposition: attachment`.
fn apply_share_isolation_headers(response: &mut Response, content_type: Option<&str>) {
    let headers = response.headers_mut();
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static("sandbox"),
    );
    if content_type.is_some_and(share_content_type_is_active) {
        headers.insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment"),
        );
    }
}

pub(super) async fn serve_public_share(slug: &str, raw_request_path: &str) -> Response {
    let prefix = format!("/share/{slug}");
    let sub_path = match raw_request_path.strip_prefix(&prefix) {
        Some("") | Some("/") | None => "/",
        Some(rest) if rest.starts_with('/') => rest,
        Some(_) => {
            let mut response = (
                StatusCode::NOT_FOUND,
                [(header::CACHE_CONTROL, "no-store")],
                "not found\n",
            )
                .into_response();
            apply_share_isolation_headers(&mut response, None);
            return response;
        }
    };

    let slug_owned = slug.to_string();
    let sub_path_owned = sub_path.to_string();
    let raw_request_owned = raw_request_path.to_string();
    let resolved = tokio::task::spawn_blocking(move || {
        rhm_core::shares::resolve_share_http(&slug_owned, &sub_path_owned, &raw_request_owned)
    })
    .await
    .unwrap_or(rhm_core::shares::ShareHttpResponse::NotFound);

    match resolved {
        rhm_core::shares::ShareHttpResponse::File { path, content_type } => {
            match tokio::fs::File::open(&path).await {
                Ok(file) => {
                    let content_len = file.metadata().await.ok().map(|m| m.len());
                    let body_stream = stream::unfold(file, |mut file| async move {
                        use tokio::io::AsyncReadExt;
                        let mut buf = vec![0u8; 64 * 1024];
                        match file.read(&mut buf).await {
                            Ok(0) => None,
                            Ok(n) => {
                                buf.truncate(n);
                                Some((Ok::<Vec<u8>, io::Error>(buf), file))
                            }
                            Err(err) => Some((Err(err), file)),
                        }
                    });
                    let mut response = (
                        StatusCode::OK,
                        [
                            (header::CONTENT_TYPE, content_type),
                            (header::CACHE_CONTROL, "no-store"),
                        ],
                        axum::body::Body::from_stream(body_stream),
                    )
                        .into_response();
                    if let Some(len) = content_len {
                        if let Ok(val) = HeaderValue::from_str(&len.to_string()) {
                            response.headers_mut().insert(header::CONTENT_LENGTH, val);
                        }
                    }
                    apply_share_isolation_headers(&mut response, Some(content_type));
                    response
                }
                Err(_) => {
                    let mut response = (
                        StatusCode::NOT_FOUND,
                        [(header::CACHE_CONTROL, "no-store")],
                        "not found\n",
                    )
                        .into_response();
                    apply_share_isolation_headers(&mut response, None);
                    response
                }
            }
        }
        rhm_core::shares::ShareHttpResponse::Html(html) => {
            // Server-rendered directory listing: isolate it, but keep the
            // index viewable in browsers (no forced download of the listing
            // itself; entry names are HTML-escaped by rhm-core).
            let mut response = (
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                    (header::CACHE_CONTROL, "no-store"),
                ],
                html,
            )
                .into_response();
            apply_share_isolation_headers(&mut response, None);
            response
        }
        rhm_core::shares::ShareHttpResponse::Redirect(location) => {
            let mut response = StatusCode::MOVED_PERMANENTLY.into_response();
            if let Ok(value) = HeaderValue::from_str(&location) {
                response.headers_mut().insert(header::LOCATION, value);
            }
            apply_share_isolation_headers(&mut response, None);
            response
        }
        rhm_core::shares::ShareHttpResponse::PayloadTooLarge => {
            let mut response = (
                StatusCode::PAYLOAD_TOO_LARGE,
                [(header::CACHE_CONTROL, "no-store")],
                "file exceeds the share response limit\n",
            )
                .into_response();
            apply_share_isolation_headers(&mut response, None);
            response
        }
        rhm_core::shares::ShareHttpResponse::NotFound => {
            let mut response = (
                StatusCode::NOT_FOUND,
                [(header::CACHE_CONTROL, "no-store")],
                "not found\n",
            )
                .into_response();
            apply_share_isolation_headers(&mut response, None);
            response
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhm_core::policy::NodePolicy;

    fn state_with_token(token: &str) -> AppState {
        AppState::new(NodePolicy::default(), Some(token.to_string()), false)
    }

    fn invalid_bearer_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer wrong-token"),
        );
        headers
    }

    #[test]
    fn web_app_response_rate_limits_invalid_bearer_tokens() {
        let state = state_with_token("right-token");
        let headers = invalid_bearer_headers();

        for _ in 0..4 {
            let response = web_app_response(&state, &headers, &HashMap::new(), false);
            assert_eq!(response.status(), StatusCode::OK);
        }
        let response = web_app_response(&state, &headers, &HashMap::new(), false);
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(response.headers().contains_key(header::RETRY_AFTER));
    }

    #[test]
    fn web_app_response_rate_limits_invalid_query_tokens() {
        let state = state_with_token("right-token");
        let mut params = HashMap::new();
        params.insert("token".to_string(), "wrong-token".to_string());

        for _ in 0..4 {
            let response = web_app_response(&state, &HeaderMap::new(), &params, false);
            assert_eq!(response.status(), StatusCode::OK);
        }
        let response = web_app_response(&state, &HeaderMap::new(), &params, false);
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(response.headers().contains_key(header::RETRY_AFTER));
    }

    #[test]
    fn health_rate_limits_invalid_bearer_tokens() {
        let state = state_with_token("right-token");
        let headers = invalid_bearer_headers();
        let extensions = Extensions::new();

        for _ in 0..4 {
            let payload = health_payload_for_request(&state, &headers, None, &extensions)
                .expect("request is not rate limited yet");
            assert!(payload.get("workspace").is_none());
        }
        let response = health_payload_for_request(&state, &headers, None, &extensions)
            .expect_err("fifth failure must be rate limited");
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(response.headers().contains_key(header::RETRY_AFTER));
    }
}
