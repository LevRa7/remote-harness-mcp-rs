use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::body::{to_bytes, HttpBody};
use axum::extract::{ConnectInfo, Path as AxumPath, Query, State};
use axum::http::{header, Extensions, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use axum::response::Response;
use axum::Json;
use rhm_core::policy::NodePolicy;
use rhm_core::protocol::JsonRpcRequest;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use uuid::Uuid;

use super::auth::*;
use super::compression::*;
use super::local_control::*;
use super::mcp::*;
use super::runtime_info::*;
use super::sse::*;
use super::web::*;
use super::*;
use crate::auth_2fa::PasswordStore;
static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);
static START_NODE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "rhm-node-{}-{}",
            std::process::id(),
            TEST_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create test directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn content_payload(result: &Value) -> Value {
    assert_eq!(result["content"][0]["type"], "text");
    serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
}

fn request(value: Value) -> JsonRpcRequest {
    serde_json::from_value(value).expect("valid JSON-RPC request")
}

fn rpc_result(state: &AppState, value: Value) -> Value {
    let outcome = dispatch_rpc(state, request(value), None);
    outcome
        .response
        .expect("JSON-RPC response")
        .result
        .expect("JSON-RPC result")
}

fn call_tool_rpc(state: &AppState, name: &str, arguments: Value) -> Value {
    rpc_result(
        state,
        json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        }),
    )
}

fn test_state(directory: &Path) -> AppState {
    AppState::new(
        NodePolicy {
            workspace: directory.to_path_buf(),
            ..NodePolicy::default()
        },
        None,
        true,
    )
}

fn bearer_headers(token: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {token}")).expect("valid authorization header"),
    );
    headers
}

fn two_factor_state(password: &str) -> AppState {
    AppState::with_password_store(
        NodePolicy::default(),
        Some("tok-2fa-test".to_string()),
        false,
        Arc::new(PasswordStore::load_with_env(None, Some(password))),
    )
}

#[test]
fn successful_tool_results_use_the_call_tool_result_envelope() {
    let result = mcp_call_tool_result(Ok(json!({ "ok": true, "bytes": 7 })));
    assert_eq!(result["isError"], false);
    assert_eq!(content_payload(&result)["bytes"], 7);
}

#[test]
fn tool_errors_set_is_error() {
    let result = mcp_call_tool_result(Ok(json!({ "error": "nope" })));
    assert_eq!(result["isError"], true);
    assert_eq!(content_payload(&result)["error"], "nope");
}

#[test]
fn dispatch_errors_are_returned_as_tool_errors() {
    let result = mcp_call_tool_result(Err("unknown tool: missing".to_string()));
    assert_eq!(result["isError"], true);
    let payload = content_payload(&result);
    assert!(payload["error"].as_str().unwrap().contains("unknown tool"));
}

#[test]
fn job_output_killed_and_nonzero_results_are_not_tool_errors() {
    for payload in [
        json!({
            "status": "killed",
            "exit_code": null,
            "stdout": "",
            "stderr": "",
            "next_cursor": null,
            "truncated": false
        }),
        json!({
            "status": "done",
            "exit_code": 1,
            "stdout": "failed\n",
            "stderr": "boom\n",
            "next_cursor": null,
            "truncated": false
        }),
    ] {
        let result = mcp_call_tool_result(Ok(payload));
        assert_eq!(result["isError"], false);
    }
}

#[test]
fn preformed_image_content_blocks_are_forwarded_intact() {
    let image = json!({
        "type": "image",
        "data": "aGVsbG8=",
        "mimeType": "image/png"
    });
    let text = json!({ "type": "text", "text": "a media header" });
    let result = mcp_call_tool_result_for(
        "read_media",
        Ok(json!({
            "ok": true,
            "kind": "image",
            "content": [image.clone(), text.clone()]
        })),
    );

    assert_eq!(result["isError"], false);
    assert_eq!(result["content"], json!([image, text]));
    assert_eq!(result["content"][0]["type"], "image");
    assert_eq!(result["content"][0]["mimeType"], "image/png");
}

#[test]
fn initialize_returns_mcp_server_info_and_a_session_id() {
    let state = AppState::new(NodePolicy::default(), None, true);
    let outcome = dispatch_rpc(
        &state,
        request(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "0" }
            }
        })),
        None,
    );

    let response = outcome.response.expect("initialize response");
    let result = response.result.expect("initialize result");
    assert_eq!(result["protocolVersion"], PROTOCOL_VERSION);
    assert_eq!(
        result["capabilities"]["tools"],
        json!({ "listChanged": true })
    );
    assert_eq!(
        result["serverInfo"]["name"],
        json!(NodePolicy::default().server_name)
    );
    assert!(!outcome.session_id.unwrap().is_empty());
}

#[test]
fn initialize_rejects_client_supplied_session_fixation() {
    let state = AppState::new(NodePolicy::default(), None, true);
    let fixed_id = "client-fixed-session";
    let outcome = dispatch_rpc(
        &state,
        request(json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "initialize",
            "params": {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "0" }
            }
        })),
        Some(fixed_id.to_string()),
    );

    let session_id = outcome.session_id.expect("session id");
    assert_ne!(session_id, fixed_id);
    assert!(Uuid::parse_str(&session_id).is_ok());
    assert!(!lock_sessions(&state.sessions).contains_key(fixed_id));
}

#[test]
fn initialize_reuses_an_existing_server_issued_session() {
    let state = AppState::new(NodePolicy::default(), None, true);
    let existing = ensure_session(&state, None);
    let outcome = dispatch_rpc(
        &state,
        request(json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "initialize",
            "params": {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "0" }
            }
        })),
        Some(existing.clone()),
    );

    assert_eq!(outcome.session_id.as_deref(), Some(existing.as_str()));
}

#[test]
fn ensure_session_evicts_the_oldest_idle_session_at_the_cap() {
    let state = AppState::new(NodePolicy::default(), None, true);
    let oldest = ensure_session(&state, None);
    {
        let mut sessions = lock_sessions(&state.sessions);
        let entry = sessions.get_mut(&oldest).expect("oldest session");
        entry.last_seen = Instant::now()
            .checked_sub(Duration::from_secs(60))
            .unwrap_or_else(Instant::now);
    }

    for _ in 0..MAX_SESSIONS {
        let _ = ensure_session(&state, None);
    }

    let sessions = lock_sessions(&state.sessions);
    assert_eq!(sessions.len(), MAX_SESSIONS);
    assert!(!sessions.contains_key(&oldest));
}

#[test]
fn idle_sessions_past_the_ttl_are_pruned_and_not_reused() {
    let state = AppState::new(NodePolicy::default(), None, true);
    let stale = ensure_session(&state, None);
    // Advance the clock conceptually instead of backdating `Instant`, which
    // could underflow on a freshly booted test machine.
    let later = Instant::now() + SESSION_IDLE_TTL + Duration::from_secs(1);
    {
        let mut sessions = lock_sessions(&state.sessions);
        prune_stale_sessions(&mut sessions, later);
    }

    let fresh = ensure_session(&state, Some(stale.clone()));
    let sessions = lock_sessions(&state.sessions);
    assert_ne!(fresh, stale);
    assert!(!sessions.contains_key(&stale));
    assert!(sessions.contains_key(&fresh));
    assert_eq!(sessions.len(), 1);
}

#[test]
fn stale_session_guard_does_not_remove_a_recreated_session() {
    let state = AppState::new(NodePolicy::default(), None, true);
    let (id, _tx, _rx, guard) = attach_sse(&state, None).expect("open session");

    let replacement_generation = {
        let mut sessions = lock_sessions(&state.sessions);
        sessions.remove(&id);
        let (tx, rx) = tokio::sync::mpsc::channel(SESSION_CHANNEL_CAPACITY);
        let generation = next_session_generation();
        let now = Instant::now();
        sessions.insert(
            id.clone(),
            SessionEntry {
                tx,
                rx: Some(rx),
                streaming: false,
                created_at: now,
                last_seen: now,
                generation,
                detached_at: None,
            },
        );
        generation
    };

    drop(guard);
    let sessions = lock_sessions(&state.sessions);
    assert_eq!(
        sessions.get(&id).map(|entry| entry.generation),
        Some(replacement_generation)
    );
}

#[test]
fn sse_soft_reconnect_replaces_an_active_stream_without_conflict() {
    let state = AppState::new(NodePolicy::default(), None, true);
    let (id, tx1, mut rx1, guard1) = attach_sse(&state, None).expect("open session");
    drop(tx1);
    let old_generation = guard1.generation;

    let (same_id, tx2, mut rx2, guard2) = attach_sse(&state, Some(id.clone()))
        .expect("soft reconnect must replace the active stream");
    assert_eq!(same_id, id);
    assert_ne!(
        guard2.generation, old_generation,
        "soft reconnect must bump the generation"
    );

    // Replacing the channel closes the superseded stream cleanly.
    assert!(matches!(
        rx1.try_recv(),
        Err(mpsc::error::TryRecvError::Disconnected)
    ));

    // The stale guard is a no-op: it must neither detach nor remove the
    // session now owned by the newer generation.
    drop(guard1);
    {
        let sessions = lock_sessions(&state.sessions);
        let entry = sessions.get(&id).expect("session still registered");
        assert!(entry.streaming);
        assert_eq!(entry.detached_at, None);
        assert_eq!(entry.generation, guard2.generation);
    }

    assert!(
        tx2.try_send(SsePayload {
            event: None,
            data: "after-reconnect".to_string(),
        })
        .is_ok(),
        "new stream accepts payloads"
    );
    assert_eq!(rx2.try_recv().expect("payload").data, "after-reconnect");
    drop(guard2);
}

#[test]
fn detached_session_reconnects_within_grace_and_is_reaped_after_expiry() {
    let state = AppState::new(NodePolicy::default(), None, true);
    let (id, tx, _rx, guard) = attach_sse(&state, None).expect("open session");
    drop(tx);
    drop(guard);

    {
        let sessions = lock_sessions(&state.sessions);
        let entry = sessions.get(&id).expect("detached session grace entry");
        assert!(!entry.streaming);
        assert!(entry.detached_at.is_some());
    }

    // Reconnect within the grace period succeeds (no 404) and resumes the
    // same session id.
    let (same_id, tx2, _rx2, guard2) =
        attach_sse(&state, Some(id.clone())).expect("reconnect within grace period");
    assert_eq!(same_id, id);
    drop(tx2);
    drop(guard2);

    // After the grace period the reaper evicts the detached session.
    let later = Instant::now() + SESSION_DETACH_GRACE + Duration::from_secs(1);
    reap_sessions(&state.sessions, later);
    assert!(!lock_sessions(&state.sessions).contains_key(&id));
    assert!(matches!(
        attach_sse(&state, Some(id)),
        Err(StatusCode::NOT_FOUND)
    ));
}

#[test]
fn expired_detached_session_is_pruned_by_attach_sse() {
    let state = AppState::new(NodePolicy::default(), None, true);
    let (id, tx, _rx, guard) = attach_sse(&state, None).expect("open session");
    drop(tx);
    drop(guard);

    // Backdate the detach timestamp past the grace period while leaving the
    // periodic reaper untouched: attach_sse itself must prune the entry.
    let detached_at = Instant::now() - SESSION_DETACH_GRACE - Duration::from_secs(1);
    {
        let mut sessions = lock_sessions(&state.sessions);
        let entry = sessions.get_mut(&id).expect("detached session entry");
        assert!(!entry.streaming);
        entry.detached_at = Some(detached_at);
    }

    assert!(matches!(
        attach_sse(&state, Some(id.clone())),
        Err(StatusCode::NOT_FOUND)
    ));
    assert!(!lock_sessions(&state.sessions).contains_key(&id));
}

#[test]
fn detached_sessions_respect_the_hard_cap() {
    let state = AppState::new(NodePolicy::default(), None, true);
    for _ in 0..(MAX_DETACHED_SESSIONS + 5) {
        let (_id, tx, _rx, guard) = attach_sse(&state, None).expect("open session");
        drop(tx);
        drop(guard);
    }

    let sessions = lock_sessions(&state.sessions);
    let detached = sessions
        .values()
        .filter(|entry| !entry.streaming && entry.detached_at.is_some())
        .count();
    assert!(detached <= MAX_DETACHED_SESSIONS);
    assert!(sessions.len() <= MAX_SESSIONS);
}

#[test]
fn tools_list_exposes_the_node_utility_tools() {
    let state = AppState::new(NodePolicy::default(), None, true);
    let result = rpc_result(
        &state,
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    );
    let tools = result["tools"].as_array().expect("tools array");
    let names: Vec<&str> = tools
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    for expected in ["list_dir", "node_control", "mesh_status", "system_info"] {
        assert!(names.contains(&expected), "missing tool: {expected}");
    }
}

#[test]
fn tools_call_uses_the_envelope_and_marks_errors() {
    let directory = TestDir::new();
    let state = test_state(directory.path());

    let listing = call_tool_rpc(&state, "list_dir", json!({}));
    assert_eq!(listing["isError"], false);
    assert!(content_payload(&listing)["entries"].is_array());

    let missing = call_tool_rpc(&state, "write_file", json!({}));
    assert_eq!(missing["isError"], true);
    assert!(content_payload(&missing)["error"].is_string());
}

#[test]
fn node_control_cd_persists_across_requests() {
    let directory = TestDir::new();
    let nested = directory.path().join("nested");
    fs::create_dir_all(&nested).expect("create nested directory");
    let state = test_state(directory.path());

    let cd = call_tool_rpc(
        &state,
        "node_control",
        json!({ "action": "cd", "path": nested.to_string_lossy() }),
    );
    assert_eq!(cd["isError"], false, "{cd}");

    let persisted = lock_policy(&state.policy).workspace.clone();
    assert_eq!(
        persisted.file_name().and_then(|name| name.to_str()),
        Some("nested")
    );

    // A later HTTP request must observe the updated workspace.
    let status = call_tool_rpc(&state, "node_control", json!({ "action": "status" }));
    assert_eq!(status["isError"], false);
    let payload = content_payload(&status);
    assert!(payload["workspace"]
        .as_str()
        .expect("workspace string")
        .ends_with("nested"));
}

#[test]
fn remote_node_control_cannot_spoof_a_local_origin() {
    let directory = TestDir::new();
    let nested = directory.path().join("nested");
    fs::create_dir_all(&nested).expect("create nested directory");
    let state = test_state(directory.path());

    // A remote call may tighten the node to read-only.
    let read_only = call_tool_rpc(
        &state,
        "node_control",
        json!({ "action": "mode", "mode": "read_only" }),
    );
    assert_eq!(read_only["isError"], false, "{read_only}");
    assert!(lock_policy(&state.policy).read_only);

    // The transport overwrites a forged `_origin`, so a remote caller can
    // never use it to lift read-only mode.
    let spoofed = call_tool_rpc(
        &state,
        "node_control",
        json!({ "action": "mode", "mode": "full", "_origin": "local" }),
    );
    assert_eq!(spoofed["isError"], true, "{spoofed}");
    assert!(lock_policy(&state.policy).read_only);

    // Remote-safe control actions still work.
    let cd = call_tool_rpc(
        &state,
        "node_control",
        json!({ "action": "cd", "path": nested.to_string_lossy() }),
    );
    assert_eq!(cd["isError"], false, "{cd}");
}

#[test]
fn remote_tool_arguments_always_stamp_mcp_origin() {
    for params in [
        json!({}),
        json!({ "arguments": null }),
        json!({ "arguments": { "_origin": "local", "action": "status" } }),
        json!({ "arguments": "not-an-object" }),
    ] {
        let arguments = remote_tool_arguments(&params);
        assert!(arguments.is_object(), "{arguments}");
        assert_eq!(arguments["_origin"], "mcp", "{arguments}");
    }

    let stamped = remote_tool_arguments(&json!({
        "arguments": { "_origin": "local", "action": "status" }
    }));
    assert_eq!(stamped["action"], "status");
}

#[test]
fn token_auth_accepts_bearer_and_query_but_rejects_wrong_credentials() {
    let token = "s3cret-token";
    let empty = HeaderMap::new();
    assert!(!request_is_authorized(
        Some(token),
        false,
        &empty,
        None,
        false
    ));

    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer s3cret-token"),
    );
    assert!(request_is_authorized(
        Some(token),
        false,
        &headers,
        None,
        false
    ));

    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer wrong-token"),
    );
    assert!(!request_is_authorized(
        Some(token),
        false,
        &headers,
        None,
        false
    ));

    assert!(request_is_authorized(
        Some(token),
        false,
        &empty,
        Some("foo=1&token=s3cret-token"),
        false
    ));
    assert!(!request_is_authorized(
        Some(token),
        false,
        &empty,
        Some("token=wrong"),
        false
    ));
}

#[test]
fn strict_header_auth_ignores_query_tokens() {
    let token = "s3cret-token";
    let empty = HeaderMap::new();
    assert!(!request_is_authorized(
        Some(token),
        false,
        &empty,
        Some("token=s3cret-token"),
        true
    ));

    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer s3cret-token"),
    );
    assert!(request_is_authorized(
        Some(token),
        false,
        &headers,
        None,
        true
    ));
}

#[test]
fn strict_header_auth_env_flag_is_case_insensitive() {
    for value in ["1", "true", "TRUE", "yes", " Yes "] {
        assert!(env_flag_is_truthy(value), "expected truthy: {value:?}");
    }
    for value in ["", "0", "false", "no", "on", "2"] {
        assert!(!env_flag_is_truthy(value), "expected falsy: {value:?}");
    }
}

#[test]
fn no_auth_mode_allows_unauthenticated_requests() {
    assert!(request_is_authorized(
        Some("s3cret-token"),
        true,
        &HeaderMap::new(),
        None,
        false
    ));
    // Fail closed: no configured token with auth enabled denies the request.
    assert!(!request_is_authorized(
        None,
        false,
        &HeaderMap::new(),
        None,
        true
    ));
}

#[tokio::test]
async fn auth_rate_limit_is_enforced_before_2fa_verification() {
    let state = two_factor_state("correct-password");
    let mut wrong = bearer_headers("tok-2fa-test");
    wrong.insert("x-rhm-password", HeaderValue::from_static("wrong-password"));

    // Exhaust the limiter (5 failures within the window).
    for _ in 0..5 {
        let _ = verify_token_and_optional_2fa(&state, &wrong, None, None, true)
            .await
            .expect_err("wrong 2FA password must fail");
    }

    // Even the correct password must now be rejected by the limiter before
    // the password store is consulted.
    let mut correct = bearer_headers("tok-2fa-test");
    correct.insert(
        "x-rhm-password",
        HeaderValue::from_static("correct-password"),
    );
    let response = verify_token_and_optional_2fa(&state, &correct, None, None, true)
        .await
        .expect_err("locked-out client must be rate limited");
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn bearer_failures_are_rate_limited_even_without_2fa() {
    let state = AppState::new(
        NodePolicy::default(),
        Some("tok-bearer-rl".to_string()),
        false,
    );
    let wrong = bearer_headers("wrong-token");

    for attempt in 1..=4 {
        let response = verify_token_and_optional_2fa(&state, &wrong, None, None, false)
            .await
            .expect_err("bad bearer token must fail");
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "attempt {attempt}"
        );
    }

    // The 5th failure trips the limiter and reports 429 immediately.
    let response = verify_token_and_optional_2fa(&state, &wrong, None, None, false)
        .await
        .expect_err("5th bad bearer token must lock the client out");
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);

    // Even a correct token is rejected while the bucket is locked.
    let response =
        verify_token_and_optional_2fa(&state, &bearer_headers("tok-bearer-rl"), None, None, false)
            .await
            .expect_err("locked-out bearer client must stay rate limited");
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn bad_bearer_tokens_count_towards_the_2fa_rate_limit() {
    let state = two_factor_state("correct-password");
    let wrong = bearer_headers("wrong-token");

    for attempt in 1..=4 {
        let response = verify_token_and_optional_2fa(&state, &wrong, None, None, true)
            .await
            .expect_err("bad bearer token must fail while 2FA is active");
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "attempt {attempt}"
        );
    }
    let response = verify_token_and_optional_2fa(&state, &wrong, None, None, true)
        .await
        .expect_err("5th bad bearer token must trip the limiter");
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);

    let mut correct = bearer_headers("tok-2fa-test");
    correct.insert(
        "x-rhm-password",
        HeaderValue::from_static("correct-password"),
    );
    let response = verify_token_and_optional_2fa(&state, &correct, None, None, true)
        .await
        .expect_err("locked-out client cannot use valid credentials yet");
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn pass_query_parameter_no_longer_authenticates() {
    let state = two_factor_state("correct-password");
    // Query token auth is still allowed in relaxed mode, but `?pass=` must
    // never satisfy the 2FA password gate.
    let response = verify_token_and_optional_2fa(
        &state,
        &HeaderMap::new(),
        Some("token=tok-2fa-test&pass=correct-password"),
        None,
        true,
    )
    .await
    .expect_err("?pass= must not authenticate");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read 2FA challenge body");
    let payload: Value = serde_json::from_slice(&body).expect("JSON 2FA challenge");
    assert_eq!(payload["two_factor_required"], json!(true));

    // The supported header credential still works.
    let mut headers = bearer_headers("tok-2fa-test");
    headers.insert(
        "x-rhm-password",
        HeaderValue::from_static("correct-password"),
    );
    verify_token_and_optional_2fa(&state, &headers, None, None, true)
        .await
        .expect("header 2FA password must authenticate");
}

#[tokio::test]
async fn strict_header_auth_rejects_query_token_and_accepts_bearer() {
    let state = AppState::new(NodePolicy::default(), Some("tok-strict".to_string()), false)
        .with_strict_header_auth(true);

    let response = verify_token_and_optional_2fa(
        &state,
        &HeaderMap::new(),
        Some("token=tok-strict"),
        None,
        false,
    )
    .await
    .expect_err("strict mode must ignore ?token=");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    verify_token_and_optional_2fa(&state, &bearer_headers("tok-strict"), None, None, false)
        .await
        .expect("Authorization: Bearer must still authenticate in strict mode");

    // The same query credential remains valid when strict mode is off.
    let relaxed = AppState::new(NodePolicy::default(), Some("tok-strict".to_string()), false)
        .with_strict_header_auth(false);
    verify_token_and_optional_2fa(
        &relaxed,
        &HeaderMap::new(),
        Some("token=tok-strict"),
        None,
        false,
    )
    .await
    .expect("query token auth is allowed outside strict mode");
}

#[tokio::test]
async fn verified_two_factor_credentials_use_password_store_cache_and_invalidate() {
    let state = two_factor_state("correct-password");
    assert!(
        state.verify_two_factor_password("correct-password").await,
        "first verification must succeed"
    );
    assert!(
        state.verify_two_factor_password("correct-password").await,
        "second verification must succeed via PasswordStore cache"
    );
    assert!(
        !state.verify_two_factor_password("wrong-password").await,
        "wrong password must still be rejected"
    );

    // Explicit invalidation clears the underlying PasswordStore cache without
    // breaking subsequent valid verifications.
    state.invalidate_two_factor_cache();
    assert!(
        state.verify_two_factor_password("correct-password").await,
        "valid password must re-verify cleanly after cache invalidation"
    );

    // Changing the password invalidates the previous credential immediately.
    state
        .password_store
        .set_password("new-password")
        .expect("update 2FA password");
    state.invalidate_two_factor_cache();
    assert!(!state.verify_two_factor_password("correct-password").await);
    assert!(state.verify_two_factor_password("new-password").await);
}

#[test]
fn health_and_root_are_public_get_routes() {
    assert!(is_public_request(&Method::GET, "/"));
    assert!(is_public_request(&Method::GET, "/health"));
    assert!(is_public_request(&Method::GET, "/share/demo-1234"));
    assert!(is_public_request(&Method::GET, "/share/demo-1234/file.txt"));
    assert!(is_public_request(
        &Method::HEAD,
        "/share/demo-1234/file.txt"
    ));
    assert!(!is_public_request(&Method::POST, "/share/demo-1234"));
    assert!(!is_public_request(&Method::POST, "/health"));
    assert!(!is_public_request(&Method::GET, "/mcp"));
}

#[test]
fn health_reports_live_policy_and_sse_session_count() {
    let directory = TestDir::new();
    let state = test_state(directory.path());
    let payload = health_payload(&state);
    assert_eq!(payload["read_only"], false);
    assert_eq!(
        payload["workspace"],
        json!(directory.path().to_string_lossy())
    );
    assert_eq!(payload["active_sse_sessions"], json!(0));
    assert!(payload["paused"].is_boolean());
    assert!(payload["remote_control"].is_boolean());
    assert!(payload["sandbox_enabled"].is_boolean());
    assert!(payload["sandbox_network"].is_boolean());
    assert_eq!(payload["usage_today"], json!(0));
    assert!(payload["public_url"].is_null());
    assert!(matches!(payload["language"].as_str(), Some("en" | "ru")));

    *lock_public_url(&state.public_url) = Some("https://demo.trycloudflare.com".to_string());
    state.tool_calls.fetch_add(3, Ordering::Relaxed);
    let enriched = health_payload(&state);
    assert_eq!(
        enriched["public_url"],
        json!("https://demo.trycloudflare.com")
    );
    assert_eq!(enriched["usage_today"], json!(3));

    let (_id, _tx, _rx, guard) = attach_sse(&state, None).expect("open session");
    assert_eq!(health_payload(&state)["active_sse_sessions"], json!(1));
    drop(guard);
    assert_eq!(health_payload(&state)["active_sse_sessions"], json!(0));
}

#[test]
fn constant_time_comparison_matches_only_equal_bytes() {
    assert!(constant_time_eq(b"same", b"same"));
    assert!(!constant_time_eq(b"same", b"diff"));
    assert!(!constant_time_eq(b"short", b"longer"));
}

#[test]
fn load_or_create_token_persists_across_calls() {
    let dir = TestDir::new();
    let token_path = dir.path().join("nested").join(".mcp_token");
    let first = load_or_create_token(&token_path).expect("create token");
    assert!(!first.is_empty());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&token_path)
            .expect("token file metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "token file must be owner-only");

        // Reloading also tightens a pre-existing wider mode.
        fs::set_permissions(&token_path, fs::Permissions::from_mode(0o644))
            .expect("widen token mode for regression test");
    }

    let second = load_or_create_token(&token_path).expect("reload token");
    assert_eq!(first, second);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&token_path)
            .expect("token file metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "reloaded token file must be owner-only");
    }
}

#[test]
fn with_mcp_suffix_always_appends_once() {
    assert_eq!(with_mcp_suffix("MateBook16"), "MateBook16-mcp");
    assert_eq!(with_mcp_suffix("matebook16-mcp"), "matebook16-mcp");
    assert_eq!(with_mcp_suffix("MateBook16-MCP"), "MateBook16-MCP");
}

#[tokio::test]
async fn start_node_serves_health_updates_read_only_and_shuts_down_cleanly() {
    let _start_guard = START_NODE_TEST_LOCK.lock().await;
    let events = Arc::new(Mutex::new(Vec::<NodeEvent>::new()));
    let callback_events = Arc::clone(&events);
    let callback: EventCallback = Arc::new(move |event| {
        callback_events.lock().expect("event mutex").push(event);
    });

    let config = NodeConfig {
        port: 0,
        no_auth: true,
        ..NodeConfig::default()
    };
    let handle = start_node(config, Some(callback))
        .await
        .expect("start embedded node");
    let addr = handle.local_addr();
    assert_ne!(addr.port(), 0);

    {
        let events = events.lock().expect("event mutex");
        assert!(events.iter().any(|event| matches!(
            event,
            NodeEvent::Listening {
                addr: listening_addr,
                auth_mode,
                ..
            } if *listening_addr == addr && auth_mode == "no-auth"
        )));
    }

    let client = reqwest::Client::new();
    let health_url = format!("http://{addr}/health");
    let health: Value = client
        .get(&health_url)
        .send()
        .await
        .expect("health request")
        .json()
        .await
        .expect("health response");
    assert_eq!(health["read_only"], json!(false));

    handle.set_read_only(true);
    let health: Value = client
        .get(&health_url)
        .send()
        .await
        .expect("health request after read-only update")
        .json()
        .await
        .expect("health response after read-only update");
    assert_eq!(health["read_only"], json!(true));

    // Browser GET /mcp (without Accept: text/event-stream) returns JSON status
    // instead of hanging an open SSE stream.
    let mcp_url = format!("http://{addr}/mcp");
    let browser_mcp: Value = client
        .get(&mcp_url)
        .header(header::ACCEPT, "text/html,application/xhtml+xml,*/*;q=0.8")
        .send()
        .await
        .expect("browser GET /mcp")
        .json()
        .await
        .expect("browser GET /mcp json");
    assert_eq!(browser_mcp["read_only"], json!(true));

    handle.shutdown().await.expect("shutdown embedded node");
    let events = events.lock().expect("event mutex");
    assert!(events
        .iter()
        .any(|event| matches!(event, NodeEvent::Stopped)));
}

#[test]
fn accepts_event_stream_matches_only_sse_clients() {
    let mut sse_headers = HeaderMap::new();
    sse_headers.insert(
        header::ACCEPT,
        HeaderValue::from_static("text/event-stream"),
    );
    assert!(accepts_event_stream(&sse_headers));

    let mut browser_headers = HeaderMap::new();
    browser_headers.insert(
        header::ACCEPT,
        HeaderValue::from_static("text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"),
    );
    assert!(!accepts_event_stream(&browser_headers));
    assert!(!accepts_event_stream(&HeaderMap::new()));
}

#[test]
fn public_base_from_headers_infers_scheme_and_host() {
    let mut ts_headers = HeaderMap::new();
    ts_headers.insert(
        header::HOST,
        HeaderValue::from_static("matebook16-mcp.tail.ts.net"),
    );
    assert_eq!(
        public_base_from_headers(&ts_headers, 18096),
        "https://matebook16-mcp.tail.ts.net"
    );

    // Without a trusted loopback proxy peer, x-forwarded-* headers are ignored.
    let mut cf_headers = HeaderMap::new();
    cf_headers.insert(
        "x-forwarded-host",
        HeaderValue::from_static("demo.trycloudflare.com, proxy.local"),
    );
    assert_eq!(
        public_base_from_headers(&cf_headers, 18096),
        "http://127.0.0.1:18096"
    );

    let loopback: SocketAddr = "127.0.0.1:54321".parse().unwrap();
    assert_eq!(
        public_base_from_request(&cf_headers, Some(loopback), false, true, 18096),
        "https://demo.trycloudflare.com"
    );

    let mut forwarded = HeaderMap::new();
    forwarded.insert("x-forwarded-proto", HeaderValue::from_static("https"));
    forwarded.insert(
        "x-forwarded-host",
        HeaderValue::from_static("mcp.example.com"),
    );
    assert_eq!(
        public_base_from_request(&forwarded, Some(loopback), true, false, 18096),
        "https://mcp.example.com"
    );

    let mut ot_headers = HeaderMap::new();
    ot_headers.insert(
        header::HOST,
        HeaderValue::from_static("rhm.kccwvvedzijc.opentunnel.xyz"),
    );
    assert_eq!(
        public_base_from_headers(&ot_headers, 18096),
        "https://rhm.kccwvvedzijc.opentunnel.xyz"
    );

    // Self-hosted OpenTunnel relay (custom domain) upgrades to https:// when
    // state.public_url advertises https:// for the matching host, while local
    // loopback stays http://.
    let state = AppState::new(NodePolicy::default(), Some("tok".to_string()), false);
    state.bound_port.store(18096, Ordering::Relaxed);
    *lock_public_url(&state.public_url) = Some("https://rhm.abc123.myrelay.example".to_string());
    let mut custom_ot_headers = HeaderMap::new();
    custom_ot_headers.insert(
        header::HOST,
        HeaderValue::from_static("rhm.abc123.myrelay.example"),
    );
    assert_eq!(
        public_base_for_state(&state, &custom_ot_headers, Some(loopback)),
        "https://rhm.abc123.myrelay.example"
    );
    let mut local_headers = HeaderMap::new();
    local_headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:18096"));
    assert_eq!(
        public_base_for_state(&state, &local_headers, Some(loopback)),
        "http://127.0.0.1:18096"
    );

    assert_eq!(
        public_base_from_headers(&HeaderMap::new(), 19000),
        "http://127.0.0.1:19000"
    );
}

#[test]
fn public_base_from_request_enforces_trusted_loopback_proxy_and_validates_scheme_and_host() {
    let loopback: SocketAddr = "127.0.0.1:43210".parse().unwrap();
    let remote: SocketAddr = "203.0.113.42:43210".parse().unwrap();

    let mut spoofed = HeaderMap::new();
    spoofed.insert(header::HOST, HeaderValue::from_static("127.0.0.1:18096"));
    spoofed.insert(
        "x-forwarded-host",
        HeaderValue::from_static("evil.attacker.example"),
    );
    spoofed.insert("x-forwarded-proto", HeaderValue::from_static("https"));

    // Untrusted flags -> x-forwarded-* ignored even from loopback.
    assert_eq!(
        public_base_from_request(&spoofed, Some(loopback), false, false, 18096),
        "http://127.0.0.1:18096"
    );
    // Non-loopback peer -> x-forwarded-* ignored even when trust flags are set.
    assert_eq!(
        public_base_from_request(&spoofed, Some(remote), true, true, 18096),
        "http://127.0.0.1:18096"
    );
    // Missing peer -> x-forwarded-* ignored even when trust flags are set.
    assert_eq!(
        public_base_from_request(&spoofed, None, true, true, 18096),
        "http://127.0.0.1:18096"
    );

    // Invalid schemes (e.g. javascript:, data:) fall back to http/https.
    for bad_proto in ["javascript", "data", "ftp", "http://evil"] {
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-proto", HeaderValue::from_static(bad_proto));
        h.insert("x-forwarded-host", HeaderValue::from_static("demo.ts.net"));
        assert_eq!(
            public_base_from_request(&h, Some(loopback), true, false, 18096),
            "https://demo.ts.net",
            "bad proto {bad_proto} must fall back to https for .ts.net"
        );

        let mut h2 = HeaderMap::new();
        h2.insert("x-forwarded-proto", HeaderValue::from_static(bad_proto));
        h2.insert(
            "x-forwarded-host",
            HeaderValue::from_static("mcp.example.com"),
        );
        assert_eq!(
            public_base_from_request(&h2, Some(loopback), false, true, 18096),
            "http://mcp.example.com",
            "bad proto {bad_proto} must fall back to http for generic host"
        );
    }

    // Invalid host characters (whitespace, /, @, control chars) are rejected.
    for bad_host in [
        "evil.com/path",
        "user@evil.com",
        "bad host.com",
        "bad\thost.com",
    ] {
        let mut h = HeaderMap::new();
        h.insert(header::HOST, HeaderValue::from_static("127.0.0.1:18096"));
        h.insert("x-forwarded-host", HeaderValue::from_static(bad_host));
        assert_eq!(
            public_base_from_request(&h, Some(loopback), true, false, 18096),
            "http://127.0.0.1:18096",
            "malformed forwarded host {bad_host:?} must be rejected"
        );
    }

    let mut bad_direct_host = HeaderMap::new();
    bad_direct_host.insert(header::HOST, HeaderValue::from_static("evil.com/bad"));
    assert_eq!(
        public_base_from_request(&bad_direct_host, Some(loopback), false, false, 19001),
        "http://127.0.0.1:19001"
    );
}

#[tokio::test]
async fn browser_requests_receive_bilingual_landing_page() {
    let _start_guard = START_NODE_TEST_LOCK.lock().await;
    let config = NodeConfig {
        port: 0,
        token: Some("tok-landing-42".to_string()),
        ..NodeConfig::default()
    };
    let handle = start_node(config, None).await.expect("start node");
    let addr = handle.local_addr();
    handle.set_language("en");
    assert_eq!(handle.language(), "en");

    let client = reqwest::Client::new();

    // Browser GET /mcp?token=... returns Web Dashboard with Connect modal auto-opened.
    let resp = client
        .get(format!("http://{addr}/mcp?token=tok-landing-42"))
        .header("sec-fetch-dest", "document")
        .header(header::ACCEPT, "text/html,*/*")
        .send()
        .await
        .expect("browser GET /mcp");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/html; charset=utf-8")
    );
    assert!(resp.headers().contains_key(header::SET_COOKIE));
    let body = resp.text().await.expect("html body");
    assert!(body.contains("<html lang=\"en\">"));
    assert!(body.contains("id=\"dashboardView\" class=\"app\""));
    assert!(body.contains("id=\"connectModal\""));
    assert!(body.contains("authenticated: true"));
    assert!(body.contains("autoOpenConnect: true"));
    assert!(body.contains(&format!("http://{addr}/mcp?token=&lt;token&gt;")));
    assert!(body.contains(&format!("http://{addr}/sse?token=&lt;token&gt;")));

    // Switch language live to Russian and verify GET /sse and GET /.
    handle.set_language("ru-RU");
    assert_eq!(handle.language(), "ru");

    let sse_html = client
        .get(format!("http://{addr}/sse?token=tok-landing-42"))
        .header("sec-fetch-mode", "navigate")
        .send()
        .await
        .expect("browser GET /sse")
        .text()
        .await
        .expect("sse html");
    assert!(sse_html.contains("<html lang=\"ru\">"));
    assert!(sse_html.contains("id=\"connectModal\""));
    assert!(sse_html.contains("authenticated: true"));
    assert!(sse_html.contains("autoOpenConnect: true"));

    let root_html = client
        .get(format!("http://{addr}/"))
        .header(header::ACCEPT, "text/html")
        .header(header::USER_AGENT, "Mozilla/5.0")
        .send()
        .await
        .expect("browser GET /")
        .text()
        .await
        .expect("root html");
    assert!(root_html.contains("<html lang=\"ru\">"));
    assert!(root_html.contains("autoOpenConnect: false"));
    assert!(!root_html.contains("tok-landing-42"));

    // Non-browser GET / still returns JSON status.
    let root_json: Value = client
        .get(format!("http://{addr}/"))
        .send()
        .await
        .expect("non-browser GET /")
        .json()
        .await
        .expect("root json");
    assert_eq!(root_json["status"], json!("ok"));

    handle.shutdown().await.expect("shutdown node");
}

static ORCHESTRATOR_TEST_LOCK: Mutex<()> = Mutex::new(());

struct OrchestratorEnabledGuard {
    _lock: MutexGuard<'static, ()>,
    previous: bool,
    previous_mode: rhm_core::orchestrator::EnforcementMode,
}

impl OrchestratorEnabledGuard {
    fn acquire() -> Self {
        let lock = ORCHESTRATOR_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = rhm_core::orchestrator::is_enabled();
        let previous_mode = rhm_core::orchestrator::enforcement_mode();
        Self {
            _lock: lock,
            previous,
            previous_mode,
        }
    }
}

impl Drop for OrchestratorEnabledGuard {
    fn drop(&mut self) {
        rhm_core::orchestrator::leases().revoke_all();
        let _ = rhm_core::orchestrator::update_settings(
            None,
            None,
            None,
            None,
            Some(self.previous_mode),
        );
        let _ = rhm_core::orchestrator::set_enabled(self.previous);
    }
}

#[test]
fn health_includes_orchestrator_summary_fields() {
    let _guard = OrchestratorEnabledGuard::acquire();
    let directory = TestDir::new();
    let state = test_state(directory.path());

    rhm_core::orchestrator::set_enabled(false).expect("disable orchestrator");
    let off = health_payload(&state);
    assert_eq!(off["orchestrator_enabled"], json!(false));
    assert!(off["orchestrator_harnesses"].is_u64());
    assert!(off["orchestrator_endpoints"].is_u64());
    assert!(off["orchestrator_models"].is_u64());
    assert!(off["orchestrator_running"].is_u64());

    rhm_core::orchestrator::set_enabled(true).expect("enable orchestrator");
    let on = health_payload(&state);
    assert_eq!(on["orchestrator_enabled"], json!(true));
}

#[test]
fn initialize_includes_instructions_when_orchestrator_enabled() {
    let _guard = OrchestratorEnabledGuard::acquire();
    let state = AppState::new(NodePolicy::default(), None, true);
    let init_req = || {
        request(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "0" }
            }
        }))
    };

    rhm_core::orchestrator::set_enabled(false).expect("disable orchestrator");
    let off = dispatch_rpc(&state, init_req(), None)
        .response
        .expect("initialize response")
        .result
        .expect("initialize result");
    if let Some(instr) = off.get("instructions").and_then(|v| v.as_str()) {
        assert!(
            !instr.contains("Orchestrator Mode") && !instr.contains("orchestrator_dispatch"),
            "orchestrator instructions must not leak when disabled: {instr}"
        );
    }

    // Verify mutating tools do not advertise lease_id when orchestrator is disabled.
    let tools_off = dispatch_rpc(
        &state,
        request(json!({ "jsonrpc": "2.0", "id": 11, "method": "tools/list", "params": {} })),
        None,
    )
    .response
    .expect("tools/list response")
    .result
    .expect("tools/list result");
    let write_tool = tools_off["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .find(|t| t["name"] == "write_file")
        .expect("write_file tool");
    assert!(
        write_tool["inputSchema"]["properties"]
            .get("lease_id")
            .is_none(),
        "lease_id must not appear in write_file schema when orchestrator is disabled"
    );

    rhm_core::orchestrator::set_enabled(true).expect("enable orchestrator");
    let on = dispatch_rpc(&state, init_req(), None)
        .response
        .expect("initialize response")
        .result
        .expect("initialize result");
    let instructions = on["instructions"]
        .as_str()
        .expect("initialize instructions when enabled");
    assert!(instructions.contains("Orchestrator Mode"));
}

#[test]
fn tools_list_refreshes_dynamically_when_orchestrator_revision_changes() {
    let _guard = OrchestratorEnabledGuard::acquire();
    let state = AppState::new(NodePolicy::default(), None, true);
    let list_names = || -> Vec<String> {
        let result = rpc_result(
            &state,
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        );
        result["tools"]
            .as_array()
            .expect("tools array")
            .iter()
            .filter_map(|tool| tool["name"].as_str().map(ToString::to_string))
            .collect()
    };

    rhm_core::orchestrator::set_enabled(false).expect("disable orchestrator");
    let names_off = list_names();
    assert!(!names_off.iter().any(|name| name == "orchestrator_dispatch"));
    assert!(names_off.iter().any(|name| name == "orchestrator_config"));

    rhm_core::orchestrator::set_enabled(true).expect("enable orchestrator");
    let names_on = list_names();
    for expected in [
        "orchestrator_config",
        "orchestrator_status",
        "orchestrator_dispatch",
        "orchestrator_jobs",
    ] {
        assert!(
            names_on.iter().any(|name| name == expected),
            "missing orchestrator tool: {expected}"
        );
    }

    rhm_core::orchestrator::set_enabled(false).expect("disable orchestrator again");
    let names_off_again = list_names();
    assert!(!names_off_again
        .iter()
        .any(|name| name == "orchestrator_dispatch"));
    assert!(names_off_again
        .iter()
        .any(|name| name == "orchestrator_config"));
}

#[test]
fn tools_list_and_initialize_refresh_dynamically_for_gui_agent_modes() {
    if !rhm_core::desktop_input::is_desktop_input_available() {
        return;
    }
    let _guard = OrchestratorEnabledGuard::acquire();
    let cfg_dir = TestDir::new();
    let prev_cfg_dir = std::env::var_os("MESH_CONFIG_DIR");
    std::env::set_var("MESH_CONFIG_DIR", cfg_dir.path());

    struct RestoreEnv(Option<std::ffi::OsString>);
    impl Drop for RestoreEnv {
        fn drop(&mut self) {
            if let Some(prev) = self.0.take() {
                std::env::set_var("MESH_CONFIG_DIR", prev);
            } else {
                std::env::remove_var("MESH_CONFIG_DIR");
            }
            let _ = rhm_core::gui_agent::handle_control_action(&json!({ "op": "status" }));
        }
    }
    let _restore = RestoreEnv(prev_cfg_dir);

    let state = AppState::new(NodePolicy::default(), None, true);
    let list_tools = || -> Vec<Value> {
        rpc_result(
            &state,
            json!({ "jsonrpc": "2.0", "id": 21, "method": "tools/list" }),
        )["tools"]
            .as_array()
            .expect("tools array")
            .clone()
    };
    let init_instructions = || -> Option<String> {
        dispatch_rpc(
            &state,
            request(json!({
                "jsonrpc": "2.0",
                "id": 22,
                "method": "initialize",
                "params": {
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": { "name": "test", "version": "0" }
                }
            })),
            None,
        )
        .response
        .expect("initialize response")
        .result
        .expect("initialize result")
        .get("instructions")
        .and_then(Value::as_str)
        .map(ToString::to_string)
    };

    // 1) Disabled: neither gui_agent nor gui_live_navigate should be listed.
    rhm_core::gui_agent::handle_control_action(&json!({ "op": "set_enabled", "enabled": false }))
        .expect("disable gui_agent");
    let tools_off = list_tools();
    assert!(!tools_off.iter().any(|t| t["name"] == "gui_agent"));
    assert!(!tools_off.iter().any(|t| t["name"] == "gui_live_navigate"));
    if let Some(instr) = init_instructions() {
        assert!(!instr.contains("GUI Agent"));
    }

    // 2) Enabled in standard fast_native mode: gui_agent present, gui_live_navigate absent.
    rhm_core::gui_agent::handle_control_action(&json!({
        "op": "set_backend",
        "backend": "fast_native",
        "activate": true
    }))
    .expect("enable fast_native");
    let tools_fast = list_tools();
    assert!(tools_fast.iter().any(|t| t["name"] == "gui_agent"));
    assert!(!tools_fast.iter().any(|t| t["name"] == "gui_live_navigate"));
    let fast_instr = init_instructions().expect("instructions in fast_native mode");
    assert!(fast_instr.contains("standard screenshot/plan mode"));
    assert!(!fast_instr.contains("gui_live_navigate"));

    // 3) Live API probe FAILS (HTTP 503): gui_live_navigate must NOT activate;
    //    live_health records the error code and tools/list automatically falls back to gui_agent.
    let fail_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock 503 server");
    let fail_addr = fail_listener.local_addr().expect("local addr");
    let fail_srv = std::thread::spawn(move || {
        use std::io::{Read, Write};
        if let Ok((mut stream, _)) = fail_listener.accept() {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
            );
        }
    });
    let fail_res = rhm_core::gui_agent::handle_control_action(&json!({
        "op": "configure_api",
        "base_url": format!("http://127.0.0.1:{}/v1", fail_addr.port()),
        "model": "gemini-3.1-flash-live-preview",
        "transport_mode": "live_gemini",
        "activate": true
    }))
    .expect("configure failing live_gemini");
    let _ = fail_srv.join();
    assert_eq!(fail_res["snapshot"]["live_tool_active"], json!(false));
    assert_eq!(
        fail_res["snapshot"]["live_health"]["fallback_active"],
        json!(true)
    );
    assert_eq!(
        fail_res["snapshot"]["live_health"]["last_error_code"],
        json!("HTTP_503")
    );
    let tools_fallback = list_tools();
    assert!(!tools_fallback
        .iter()
        .any(|t| t["name"] == "gui_live_navigate"));
    assert!(tools_fallback.iter().any(|t| t["name"] == "gui_agent"));

    // 4) Live API probe SUCCEEDS (HTTP 200): gui_live_navigate replaces gui_agent cleanly
    //    with no noisy prefixes on desktop_input.
    let ok_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock 200 server");
    let ok_addr = ok_listener.local_addr().expect("local addr");
    let ok_srv = std::thread::spawn(move || {
        use std::io::{Read, Write};
        if let Ok((mut stream, _)) = ok_listener.accept() {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"data\":[]}",
            );
        }
    });
    let live_base = format!("http://127.0.0.1:{}/v1", ok_addr.port());
    let ok_res = rhm_core::gui_agent::handle_control_action(&json!({
        "op": "configure_api",
        "base_url": &live_base,
        "model": "gemini-3.1-flash-live-preview",
        "transport_mode": "live_gemini",
        "activate": true
    }))
    .expect("configure healthy live_gemini");
    let _ = ok_srv.join();
    assert_eq!(ok_res["snapshot"]["live_tool_active"], json!(true));
    assert_eq!(ok_res["snapshot"]["live_health"]["verified"], json!(true));
    assert_eq!(
        ok_res["snapshot"]["live_health"]["fallback_active"],
        json!(false)
    );

    let tools_live = list_tools();
    assert!(tools_live.iter().any(|t| t["name"] == "gui_live_navigate"));
    assert!(!tools_live.iter().any(|t| t["name"] == "gui_agent"));
    let desktop_desc = tools_live
        .iter()
        .find(|t| t["name"] == "desktop_input")
        .and_then(|t| t["description"].as_str())
        .expect("desktop_input description");
    assert!(!desktop_desc.contains("prefer gui_live_navigate FIRST"));
    let live_instr = init_instructions().expect("instructions in live mode");
    assert!(live_instr.contains("gui_live_navigate"));

    // 5) After 3 consecutive Live connection errors: auto-disable gui_live_navigate and
    //    switch tools/list back to standard gui_agent.
    for _ in 0..rhm_core::gui_agent::LIVE_FAILURE_THRESHOLD {
        let _ = rhm_core::gui_agent::record_live_runtime_connection_error(
            &live_base,
            "gemini-3.1-flash-live-preview",
            "Live WS connect failed: connection refused",
        );
    }
    let tools_after_trip = list_tools();
    assert!(!tools_after_trip
        .iter()
        .any(|t| t["name"] == "gui_live_navigate"));
    assert!(tools_after_trip.iter().any(|t| t["name"] == "gui_agent"));
    let trip_instr = init_instructions().expect("instructions after live fallback");
    assert!(trip_instr.contains("standard screenshot/plan mode"));

    // 6) Disabled again: cache must invalidate so both GUI tools disappear immediately.
    rhm_core::gui_agent::handle_control_action(&json!({ "op": "set_enabled", "enabled": false }))
        .expect("disable gui_agent again");
    let tools_off_again = list_tools();
    assert!(!tools_off_again.iter().any(|t| t["name"] == "gui_agent"));
    assert!(!tools_off_again
        .iter()
        .any(|t| t["name"] == "gui_live_navigate"));
}

#[test]
fn notify_tools_list_changed_pushes_notification_to_active_sse_sessions() {
    let state = AppState::new(NodePolicy::default(), None, true);
    let (_id, _tx, mut rx, _guard) = attach_sse(&state, None).expect("open session");
    state.notify_tools_list_changed();

    let payload = rx.try_recv().expect("sse notification");
    let parsed: Value = serde_json::from_str(&payload.data).expect("valid JSON");
    assert_eq!(
        parsed,
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/tools/list_changed"
        })
    );
}

#[test]
fn extract_progress_token_accepts_strings_and_numbers_only() {
    let string = json!({ "_meta": { "progressToken": "token-1" } });
    assert_eq!(extract_progress_token(&string), Some(json!("token-1")));

    let number = json!({ "_meta": { "progressToken": 42 } });
    assert_eq!(extract_progress_token(&number), Some(json!(42)));

    // Missing `_meta`, a missing token, and non string/number tokens all
    // mean "no progress reporting", per the MCP spec.
    assert_eq!(extract_progress_token(&json!({ "arguments": {} })), None);
    assert_eq!(extract_progress_token(&json!({ "_meta": {} })), None);
    assert_eq!(
        extract_progress_token(&json!({ "_meta": { "progressToken": [1] } })),
        None
    );
}

#[test]
fn build_progress_notification_emits_a_valid_mcp_frame() {
    let message = "orchestrator_jobs waiting (wait_all, 20s elapsed, 2 active, 1 done)";
    let frame = build_progress_notification(&json!("tok-7"), 20, message);

    assert_eq!(frame["jsonrpc"], "2.0");
    assert_eq!(frame["method"], "notifications/progress");
    assert_eq!(frame["params"]["progressToken"], "tok-7");
    assert_eq!(frame["params"]["progress"], 20);
    assert_eq!(frame["params"]["message"], message);
    // A pure JSON-RPC 2.0 notification never carries an id.
    assert!(frame.get("id").is_none());
    // The frame must survive a serialize/parse round trip.
    let body = serde_json::to_string(&frame).expect("serializable frame");
    assert_eq!(
        serde_json::from_str::<Value>(&body).expect("valid JSON"),
        frame
    );
}

#[test]
fn progress_notification_is_delivered_to_attached_sessions_and_no_ops_elsewhere() {
    let state = AppState::new(NodePolicy::default(), None, true);
    let (session_id, _tx, mut rx, _guard) = attach_sse(&state, None).expect("open session");

    send_progress_notification(
        &state,
        &session_id,
        &json!(7),
        10,
        "orchestrator_jobs waiting (wait, 10s elapsed)",
    );

    let payload = rx
        .try_recv()
        .expect("progress frame on the session channel");
    let frame: Value = serde_json::from_str(&payload.data).expect("valid JSON-RPC frame");
    assert_eq!(frame["jsonrpc"], "2.0");
    assert_eq!(frame["method"], "notifications/progress");
    assert_eq!(frame["params"]["progressToken"], 7);
    assert_eq!(frame["params"]["progress"], 10);
    assert_eq!(
        frame["params"]["message"],
        "orchestrator_jobs waiting (wait, 10s elapsed)"
    );

    // Unknown session: silent no-op, nothing is delivered anywhere.
    send_progress_notification(&state, "no-such-session", &json!(7), 20, "still waiting");
    assert!(matches!(
        rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));

    // Closed channel (receiver dropped): silent no-op, never panics.
    drop(rx);
    send_progress_notification(&state, &session_id, &json!(7), 30, "last heartbeat");
}

#[test]
fn wait_progress_plan_requires_a_wait_action_a_token_and_a_live_session() {
    let state = AppState::new(NodePolicy::default(), None, true);
    let (session_id, _tx, _rx, _guard) = attach_sse(&state, None).expect("open session");

    let wait_all = json!({
        "name": "orchestrator_jobs",
        "arguments": { "action": "wait_all", "job_ids": ["run-1", "run-2"] },
        "_meta": { "progressToken": 5 },
    });
    let plan = plan_wait_progress(&state, "orchestrator_jobs", &wait_all, Some(&session_id))
        .expect("wait_all with a token and a live session plans a heartbeat");
    assert_eq!(plan.progress_token, json!(5));
    assert_eq!(plan.session_id, session_id);
    assert_eq!(plan.action, "wait_all");
    assert_eq!(
        plan.target.run_ids,
        vec!["run-1".to_string(), "run-2".to_string()]
    );
    assert_eq!(plan.target.batch_id, None);

    // The action is normalized exactly like the tool handler normalizes it.
    let wait_batch = json!({
        "name": "orchestrator_jobs",
        "arguments": { "action": "Wait", "batch_id": "batch-9" },
        "_meta": { "progressToken": "tok" },
    });
    let batch_plan =
        plan_wait_progress(&state, "orchestrator_jobs", &wait_batch, Some(&session_id))
            .expect("case-insensitive wait with a batch plans a heartbeat");
    assert_eq!(batch_plan.action, "wait");
    assert_eq!(batch_plan.target.batch_id.as_deref(), Some("batch-9"));
    assert!(batch_plan.target.run_ids.is_empty());

    // No token: identical pre-progress behavior.
    let no_token = json!({
        "name": "orchestrator_jobs",
        "arguments": { "action": "wait_all", "job_ids": ["run-1"] },
    });
    assert!(
        plan_wait_progress(&state, "orchestrator_jobs", &no_token, Some(&session_id)).is_none()
    );

    // No session id: identical pre-progress behavior.
    assert!(plan_wait_progress(&state, "orchestrator_jobs", &wait_all, None).is_none());

    // No live SSE stream behind the id: identical pre-progress behavior.
    assert!(plan_wait_progress(
        &state,
        "orchestrator_jobs",
        &wait_all,
        Some("ghost-session")
    )
    .is_none());

    // Non-wait actions: identical pre-progress behavior.
    let list = json!({
        "name": "orchestrator_jobs",
        "arguments": { "action": "list" },
        "_meta": { "progressToken": 5 },
    });
    assert!(plan_wait_progress(&state, "orchestrator_jobs", &list, Some(&session_id)).is_none());

    // Other tools never get heartbeats, token or not.
    let other = json!({
        "name": "fs_read",
        "arguments": { "path": "Cargo.toml" },
        "_meta": { "progressToken": 5 },
    });
    assert!(plan_wait_progress(&state, "fs_read", &other, Some(&session_id)).is_none());
}

#[tokio::test]
async fn wait_progress_heartbeat_streams_frames_until_the_guard_aborts_it() {
    let state = AppState::new(NodePolicy::default(), None, true);
    let (session_id, _tx, mut rx, _guard) = attach_sse(&state, None).expect("open session");

    let fast = Duration::from_millis(20);
    let heartbeat = WaitProgressGuard::new(spawn_wait_progress_heartbeat(
        &state,
        WaitProgressPlan {
            progress_token: json!("tok-42"),
            session_id: session_id.clone(),
            action: "wait".to_string(),
            target: OrchestratorWaitTarget {
                run_ids: vec!["run-404".to_string()],
                batch_id: None,
            },
        },
        Instant::now(),
        fast,
    ));

    for _ in 0..3 {
        let payload = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("heartbeat frame within the timeout")
            .expect("session channel stays open");
        let frame: Value = serde_json::from_str(&payload.data).expect("valid JSON-RPC frame");
        assert_eq!(frame["jsonrpc"], "2.0");
        assert_eq!(frame["method"], "notifications/progress");
        assert_eq!(frame["params"]["progressToken"], "tok-42");
        assert!(frame["params"]["progress"].is_u64());
        assert!(frame["params"]["message"]
            .as_str()
            .expect("message text")
            .starts_with("orchestrator_jobs waiting (wait,"));
    }

    // Dropping the guard aborts the heartbeat for good.
    drop(heartbeat);
    // Discard anything that raced the abort, then prove the stream is silent.
    while rx.try_recv().is_ok() {}
    tokio::time::sleep(fast * 20).await;
    assert!(matches!(
        rx.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[test]
fn orchestrator_jobs_structured_failure_is_not_promoted_to_is_error() {
    let result = mcp_call_tool_result_for(
        "orchestrator_jobs",
        Ok(json!({
            "status": "failed",
            "error": "subagent exited non-zero"
        })),
    );
    assert_eq!(result["isError"], false);

    let batch_result = mcp_call_tool_result_for(
        "orchestrator_jobs",
        Ok(json!({
            "all_done": true,
            "timed_out": false,
            "running": [],
            "completed": ["run-1"],
            "failed": ["run-2"],
            "missing": [],
            "jobs": []
        })),
    );
    assert_eq!(batch_result["isError"], false);
}

#[test]
fn orchestrator_jobs_schema_exposes_wait_all_wait_any_and_wait_cap() {
    let defs = rhm_core::orchestrator::orchestrator_tool_definitions();
    let jobs_def = defs
        .iter()
        .find(|d| d.name == "orchestrator_jobs")
        .expect("orchestrator_jobs definition should exist");
    assert!(jobs_def.description.contains("wait_all"));
    assert!(jobs_def.description.contains("wait_any"));
    let actions = jobs_def.input_schema["properties"]["action"]["enum"]
        .as_array()
        .expect("action enum");
    let action_strs: Vec<&str> = actions.iter().filter_map(Value::as_str).collect();
    assert!(action_strs.contains(&"wait_all"));
    assert!(action_strs.contains(&"wait_any"));
    assert_eq!(
        jobs_def.input_schema["properties"]["job_ids"]["type"],
        "array"
    );
    assert_eq!(
        jobs_def.input_schema["properties"]["wait_ms"]["default"],
        45_000
    );
    assert_eq!(
        jobs_def.input_schema["properties"]["wait_ms"]["maximum"],
        50_000
    );
}

#[test]
fn sensitive_arg_keys_and_priority_keys_cover_orchestrator_fields() {
    for key in [
        "api_key",
        "API_KEY",
        "authorization",
        "bearer_token",
        "bearer",
        "extra_headers",
        "EXTRA_HEADERS",
    ] {
        assert!(is_sensitive_arg_key(key), "expected sensitive key: {key}");
    }

    let summary = summarize_tool_args(&json!({
        "harness": "codex",
        "endpoint": "local",
        "model": "gpt-5",
        "run_id": "run-42",
        "target_id": "cli:codex",
        "api_key": "sk-secret",
        "extra_headers": { "X-Api-Key": "hdr-secret" }
    }));
    assert!(summary.contains("harness=\"codex\""));
    assert!(summary.contains("endpoint=\"local\""));
    assert!(summary.contains("model=\"gpt-5\""));
    assert!(summary.contains("run_id=\"run-42\""));
    assert!(summary.contains("target_id=\"cli:codex\""));
    assert!(!summary.contains("sk-secret"));
    assert!(!summary.contains("hdr-secret"));
}

#[test]
fn format_tool_args_and_result_full_redact_secrets_and_preserve_long_values() {
    let long_path = "D:\\MyProjects\\remote-harness-mcp-rs\\crates\\rhm-node\\src\\very\\deeply\\nested\\directory\\structure\\server.rs";
    let args = json!({
        "path": long_path,
        "api_key": "sk-live-secret",
        "extra_headers": { "Authorization": "Bearer top-secret" },
        "nested": {
            "token": "tok-123",
            "password": "pw-456",
            "secret_value": "sec-789",
            "keep": "visible"
        }
    });
    let full_args = format_tool_args_full(&args);
    assert!(full_args.contains("server.rs"));
    assert!(full_args.contains("visible"));
    assert!(full_args.contains("[REDACTED]"));
    assert!(!full_args.contains("sk-live-secret"));
    assert!(!full_args.contains("top-secret"));
    assert!(!full_args.contains("tok-123"));
    assert!(!full_args.contains("pw-456"));
    assert!(!full_args.contains("sec-789"));

    let ok_full = format_tool_result_full(&Ok(json!({
        "status": "ok",
        "authorization": "Bearer hidden",
        "stdout": "full untruncated output"
    })));
    assert!(ok_full.contains("full untruncated output"));
    assert!(ok_full.contains("[REDACTED]"));
    assert!(!ok_full.contains("Bearer hidden"));

    let err_full = format_tool_result_full(&Err("boom: detailed error message".to_string()));
    assert_eq!(err_full, "boom: detailed error message");

    let huge = "x".repeat(MAX_FULL_LOG_CHARS + 500);
    let capped = format_tool_result_full(&Err(huge));
    assert!(capped.ends_with("\n[...truncated at 16KB]"));
}

#[test]
fn sensitive_arg_keys_cover_common_credential_names() {
    for key in [
        "private_key",
        "PRIVATE_KEY",
        "credentials",
        "access_token",
        "refresh_token",
        "cookie",
        "Cookie",
        "passwd",
        "client_secret",
        "api-key",
        "x-api-key",
    ] {
        assert!(is_sensitive_arg_key(key), "expected sensitive key: {key}");
    }
    for key in ["path", "command", "model", "user"] {
        assert!(
            !is_sensitive_arg_key(key),
            "unexpected sensitive key: {key}"
        );
    }
}

#[test]
fn redact_secret_patterns_masks_known_credential_prefixes() {
    for (input, expected) in [
        (
            "token sk-abcdefghijklmnop1234 end",
            "token sk-...[REDACTED] end",
        ),
        ("ghp_ABCDEFGHIJKLMNOP1234", "ghp_...[REDACTED]"),
        ("oc_abcdefghijklmnop1234", "oc_...[REDACTED]"),
        ("glpat-abcdefghijklmnop1234", "glpat-...[REDACTED]"),
        ("xoxb-abcdefghijklmnop1234", "xoxb-...[REDACTED]"),
    ] {
        assert_eq!(redact_secret_patterns(input), expected);
    }

    // Too short to be a credential token.
    assert_eq!(redact_secret_patterns("sk-short"), "sk-short");
    // The prefix must start at a token boundary.
    assert_eq!(
        redact_secret_patterns("task-abcdefghijklmnop"),
        "task-abcdefghijklmnop"
    );
    // Ordinary text is untouched.
    assert_eq!(
        redact_secret_patterns("ordinary output with no secrets"),
        "ordinary output with no secrets"
    );
    // Multi-byte UTF-8 around the secret survives intact.
    assert_eq!(
        redact_secret_patterns("РєР»СЋС‡: sk-abcdefghijklmnop1234 вЂ” РіРѕС‚РѕРІРѕ"),
        "РєР»СЋС‡: sk-...[REDACTED] вЂ” РіРѕС‚РѕРІРѕ"
    );
}

#[test]
fn redact_sensitive_json_masks_secret_patterns_inside_strings() {
    let redacted = redact_sensitive_json(&json!({
        "stdout": "using sk-abcdefghijklmnop1234 here",
        "stderr": "fatal: ghp_ABCDEFGHIJKLMNOP1234",
        "nested": ["oc_abcdefghijklmnop1234"],
        "keep": "normal command output",
        "path": "crates/rhm-node/src/server.rs"
    }));

    let rendered = redacted.to_string();
    assert!(rendered.contains("sk-...[REDACTED]"));
    assert!(rendered.contains("ghp_...[REDACTED]"));
    assert!(rendered.contains("oc_...[REDACTED]"));
    assert!(!rendered.contains("abcdefghijklmnop1234"));
    assert!(!rendered.contains("ABCDEFGHIJKLMNOP1234"));
    assert_eq!(redacted["keep"], json!("normal command output"));
    assert_eq!(redacted["path"], json!("crates/rhm-node/src/server.rs"));

    let err_full = format_tool_result_full(&Err(
        "request failed for sk-abcdefghijklmnop1234".to_string()
    ));
    assert_eq!(err_full, "request failed for sk-...[REDACTED]");
}

#[test]
fn dispatch_rpc_emits_tool_call_started_before_tool_call_with_matching_id() {
    let events = Arc::new(Mutex::new(Vec::<NodeEvent>::new()));
    let events_cb = Arc::clone(&events);
    let mut state = AppState::new(NodePolicy::default(), None, true);
    state.on_event = Some(Arc::new(move |ev| {
        events_cb.lock().unwrap().push(ev);
    }));

    let req = request(json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "tools/call",
        "params": {
            "name": "unknown_tool_for_event_test",
            "arguments": {
                "path": "D:\\MyProjects\\remote-harness-mcp-rs\\Cargo.toml",
                "api_key": "sk-do-not-leak"
            }
        }
    }));
    let _ = dispatch_rpc(&state, req, None);

    let recorded = events.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    let started_id = match &recorded[0] {
        NodeEvent::ToolCallStarted {
            call_id,
            tool,
            args_full,
            ..
        } => {
            assert_eq!(tool, "unknown_tool_for_event_test");
            assert!(args_full.contains("Cargo.toml"));
            assert!(!args_full.contains("sk-do-not-leak"));
            *call_id
        }
        other => panic!("expected ToolCallStarted first, got {other:?}"),
    };
    match &recorded[1] {
        NodeEvent::ToolCall {
            call_id,
            tool,
            args_full,
            result_full,
            ok,
            ..
        } => {
            assert_eq!(*call_id, started_id);
            assert_eq!(tool, "unknown_tool_for_event_test");
            assert!(args_full.contains("Cargo.toml"));
            assert!(!args_full.contains("sk-do-not-leak"));
            assert!(!result_full.is_empty());
            assert!(!ok);
        }
        other => panic!("expected ToolCall second, got {other:?}"),
    }
}

#[tokio::test]
async fn start_node_enforces_token_file_auth_on_loopback_unless_no_auth() {
    let _start_guard = START_NODE_TEST_LOCK.lock().await;
    let dir = TestDir::new();
    let token_path = dir.path().join("loopback.mcp_token");

    let config = NodeConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        no_auth: false,
        funnel: false,
        cloudflare: false,
        token: None,
        token_file: token_path.clone(),
        ..NodeConfig::default()
    };
    let handle = start_node(config, None)
        .await
        .expect("start loopback node with token_file");
    assert_eq!(handle.auth_mode(), "bearer");
    let token = handle
        .bearer_token()
        .expect("bearer token created from token_file")
        .to_string();
    assert!(!token.is_empty());
    assert_eq!(
        fs::read_to_string(&token_path)
            .expect("read token_file")
            .trim(),
        token
    );

    let addr = handle.local_addr();
    let client = reqwest::Client::new();
    let mcp_url = format!("http://{addr}/mcp");
    let ping = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "ping"
    });

    let unauth = client
        .post(&mcp_url)
        .json(&ping)
        .send()
        .await
        .expect("unauthenticated POST /mcp");
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let authed = client
        .post(&mcp_url)
        .bearer_auth(&token)
        .json(&ping)
        .send()
        .await
        .expect("authenticated POST /mcp");
    assert_eq!(authed.status(), StatusCode::OK);

    handle.shutdown().await.expect("shutdown loopback node");
}

#[tokio::test]
async fn start_node_fails_closed_instead_of_starting_without_a_token() {
    // Authentication is enabled, but neither an explicit token nor a
    // token-file path is available. Previously this silently started in
    // `auth_mode = "open"`; it must now be a hard configuration error.
    let config = NodeConfig {
        port: 0,
        no_auth: false,
        token: None,
        token_file: PathBuf::new(),
        ..NodeConfig::default()
    };
    let error = match start_node(config, None).await {
        Ok(_) => panic!("open auth mode must be rejected"),
        Err(error) => error,
    };
    let message = format!("{error:#}");
    assert!(
        message.contains("no bearer token") && message.contains("--no-auth"),
        "unexpected fail-closed error: {message}"
    );
}

#[tokio::test]
async fn clear_logs_control_action_empties_recent_logs() {
    let state = AppState::new(NodePolicy::default(), None, true);
    lock_recent_logs(&state.recent_logs).push_back(json!({
        "call_id": 1,
        "tool": "read_file",
        "ok": true,
    }));
    assert_eq!(lock_recent_logs(&state.recent_logs).len(), 1);

    let resp = dispatch_control_action(
        &state,
        json!({ "action": "clear_logs" }),
        super::local_control::ControlOrigin::Local,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024)
        .await
        .expect("read body");
    let body: Value = serde_json::from_slice(&bytes).expect("json body");
    assert_eq!(body["ok"], json!(true));
    assert_eq!(body["result"]["cleared"], json!(true));
    assert!(lock_recent_logs(&state.recent_logs).is_empty());

    // Clearing an already-empty log is still a successful no-op.
    let resp = dispatch_control_action(
        &state,
        json!({ "action": "clear_logs" }),
        super::local_control::ControlOrigin::Local,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(lock_recent_logs(&state.recent_logs).is_empty());
}

#[tokio::test]
async fn local_orchestrator_control_supports_get_list_runs_and_update_harness_validation() {
    let state = AppState::new(NodePolicy::default(), None, true);

    let snap = handle_local_orchestrator_control(
        &state,
        &json!({ "action": "orchestrator", "op": "get" }),
    )
    .await
    .expect("op=get succeeds");
    assert!(snap.get("enabled").and_then(Value::as_bool).is_some());
    assert!(snap
        .get("cli_harnesses")
        .and_then(Value::as_array)
        .is_some());
    assert!(snap
        .get("api_endpoints")
        .and_then(Value::as_array)
        .is_some());

    let runs = handle_local_orchestrator_control(
        &state,
        &json!({ "action": "orchestrator", "op": "list_runs" }),
    )
    .await
    .expect("op=list_runs succeeds");
    assert!(runs.get("runs").and_then(Value::as_array).is_some());
    assert!(runs.get("count").and_then(Value::as_u64).is_some());

    let missing_id = handle_local_orchestrator_control(
        &state,
        &json!({ "action": "orchestrator", "op": "update_harness", "enabled": true }),
    )
    .await;
    assert!(missing_id.is_err());

    let empty_settings = handle_local_orchestrator_control(
        &state,
        &json!({ "action": "orchestrator", "op": "update_settings" }),
    )
    .await;
    assert!(empty_settings.is_err());

    let cleared = handle_local_orchestrator_control(
        &state,
        &json!({ "action": "orchestrator", "op": "clear_finished" }),
    )
    .await
    .expect("op=clear_finished succeeds");
    assert!(cleared.get("cleared").and_then(Value::as_u64).is_some());
    assert!(cleared.get("runs").and_then(Value::as_array).is_some());

    assert!(handle_local_orchestrator_control(
        &state,
        &json!({ "action": "orchestrator", "op": "add_custom_harness" }),
    )
    .await
    .is_err());
    assert!(handle_local_orchestrator_control(
        &state,
        &json!({ "action": "orchestrator", "op": "remove_custom_harness" }),
    )
    .await
    .is_err());
    assert!(handle_local_orchestrator_control(
        &state,
        &json!({ "action": "orchestrator", "op": "upsert_api_endpoint" }),
    )
    .await
    .is_err());
    assert!(handle_local_orchestrator_control(
        &state,
        &json!({ "action": "orchestrator", "op": "remove_api_endpoint" }),
    )
    .await
    .is_err());
    assert!(handle_local_orchestrator_control(
        &state,
        &json!({ "action": "orchestrator", "op": "test_api_endpoint" }),
    )
    .await
    .is_err());
    assert!(handle_local_orchestrator_control(
        &state,
        &json!({ "action": "orchestrator", "op": "fetch_endpoint_models" }),
    )
    .await
    .is_err());

    let unknown_err = handle_local_orchestrator_control(
        &state,
        &json!({ "action": "orchestrator", "op": "nope" }),
    )
    .await
    .expect_err("unknown op errors");
    for expected in [
        "add_custom_harness",
        "remove_custom_harness",
        "upsert_api_endpoint",
        "remove_api_endpoint",
        "test_api_endpoint",
        "fetch_endpoint_models",
        "clear_finished",
    ] {
        assert!(
            unknown_err.contains(expected),
            "unknown-op error missing '{expected}': {unknown_err}"
        );
    }
}

#[tokio::test]
async fn web_login_2fa_reports_token_verified_and_distinct_error_messages() {
    let state = AppState::new(
        NodePolicy::default(),
        Some("secret-token".to_string()),
        false,
    );
    state
        .password_store
        .set_password("my-2fa-pass")
        .expect("enable 2FA");

    let headers = HeaderMap::new();

    // Invalid token -> token_verified: false
    let resp = web_login(
        State(state.clone()),
        headers.clone(),
        Extensions::new(),
        Json(json!({ "token": "wrong" })),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024)
        .await
        .expect("read body");
    let body: Value = serde_json::from_slice(&bytes).expect("json body");
    assert_eq!(body["ok"], false);
    assert_eq!(body["error"], "invalid token");
    assert_eq!(body["two_factor_required"], true);
    assert_eq!(body["token_verified"], false);

    // Valid token, empty password -> token_verified: true, "2FA password required"
    let resp = web_login(
        State(state.clone()),
        headers.clone(),
        Extensions::new(),
        Json(json!({ "token": "secret-token" })),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024)
        .await
        .expect("read body");
    let body: Value = serde_json::from_slice(&bytes).expect("json body");
    assert_eq!(body["ok"], false);
    assert_eq!(body["error"], "2FA password required");
    assert_eq!(body["two_factor_required"], true);
    assert_eq!(body["token_verified"], true);

    // Valid token, wrong password -> token_verified: true, "invalid 2FA password"
    let resp = web_login(
        State(state.clone()),
        headers.clone(),
        Extensions::new(),
        Json(json!({ "token": "secret-token", "password": "nope" })),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024)
        .await
        .expect("read body");
    let body: Value = serde_json::from_slice(&bytes).expect("json body");
    assert_eq!(body["ok"], false);
    assert_eq!(body["error"], "invalid 2FA password");
    assert_eq!(body["two_factor_required"], true);
    assert_eq!(body["token_verified"], true);

    // Valid token + valid password -> 200 OK
    let resp = web_login(
        State(state.clone()),
        headers,
        Extensions::new(),
        Json(json!({ "token": "secret-token", "password": "my-2fa-pass" })),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    // Rate-limit key ignores spoofed proxy headers when tunnels are not enabled.
    let mut spoofed = HeaderMap::new();
    spoofed.insert("cf-connecting-ip", HeaderValue::from_static("1.2.3.4"));
    spoofed.insert("x-forwarded-for", HeaderValue::from_static("5.6.7.8"));
    spoofed.insert(
        "tailscale-user-login",
        HeaderValue::from_static("evil@example.com"),
    );
    let peer: SocketAddr = "127.0.0.1:54321".parse().expect("socket addr");
    assert_eq!(
        client_rate_limit_key(&state, &spoofed, Some(peer)),
        "127.0.0.1"
    );

    let mut cf_state = state.clone();
    cf_state.trust_cf_headers = true;
    assert_eq!(
        client_rate_limit_key(&cf_state, &spoofed, Some(peer)),
        "1.2.3.4"
    );

    let mut ts_state = state.clone();
    ts_state.trust_tailscale_headers = true;
    assert_eq!(
        client_rate_limit_key(&ts_state, &spoofed, Some(peer)),
        "evil@example.com"
    );

    // Behind Tailscale Funnel the proxy injects the real external client
    // IP; it must be preferred over the shared Tailscale login so distinct
    // clients do not collide in one `127.0.0.1` bucket.
    let mut funnel_headers = spoofed.clone();
    funnel_headers.insert("x-rhm-client-ip", HeaderValue::from_static("198.51.100.7"));
    assert_eq!(
        client_rate_limit_key(&ts_state, &funnel_headers, Some(peer)),
        "198.51.100.7"
    );
    assert_eq!(
        client_rate_limit_key(&cf_state, &funnel_headers, Some(peer)),
        "1.2.3.4",
        "X-Rhm-Client-Ip is only trusted for the Tailscale Funnel integration"
    );

    // A non-loopback peer can never select a proxy-derived bucket, even
    // when the corresponding tunnel integration is enabled.
    let remote_peer: SocketAddr = "203.0.113.9:45678".parse().expect("remote socket addr");
    for configured in [&cf_state, &ts_state] {
        assert_eq!(
            client_rate_limit_key(configured, &funnel_headers, Some(remote_peer)),
            "203.0.113.9",
            "proxy headers from a direct remote peer must be ignored"
        );
    }
    assert_eq!(
        client_rate_limit_key(&state, &funnel_headers, None),
        "direct",
        "missing peer info falls back to a single local bucket"
    );
}

#[tokio::test]
async fn start_node_falls_back_to_next_free_port_when_busy() {
    let _start_guard = START_NODE_TEST_LOCK.lock().await;
    let busy_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind occupied listener");
    let busy_port = busy_listener
        .local_addr()
        .expect("read occupied local_addr")
        .port();

    let config = NodeConfig {
        host: "127.0.0.1".to_string(),
        port: busy_port,
        no_auth: true,
        funnel: false,
        cloudflare: false,
        token: None,
        token_file: PathBuf::new(),
        ..NodeConfig::default()
    };
    let handle = start_node(config, None)
        .await
        .expect("start node with occupied port falls back to next free port");
    let bound_port = handle.local_addr().port();
    assert_ne!(bound_port, busy_port);
    assert_ne!(bound_port, 0);

    handle.shutdown().await.expect("shutdown fallback node");
    drop(busy_listener);
}

#[tokio::test]
async fn web_state_includes_mcp_endpoint_client_config_and_qr_svg() {
    let policy = NodePolicy {
        server_name: "workstation".to_string(),
        ..Default::default()
    };
    let state = AppState::new(policy, Some("tok-123".to_string()), false);
    state.bound_port.store(18096, Ordering::Relaxed);

    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, HeaderValue::from_static("work.ts.net"));
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer tok-123"),
    );

    let resp = web_state(
        State(state),
        headers,
        Uri::from_static("/api/web/state"),
        Extensions::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 128 * 1024)
        .await
        .expect("read body");
    let body: Value = serde_json::from_slice(&bytes).expect("json body");
    assert_eq!(
        body["mcp_endpoint"],
        "https://work.ts.net/mcp?token=tok-123"
    );
    let cfg: Value = serde_json::from_str(
        body["client_config_json"]
            .as_str()
            .expect("client_config_json string"),
    )
    .expect("valid client config json");
    assert_eq!(
        cfg["mcpServers"]["workstation"]["url"],
        "https://work.ts.net/mcp"
    );
    assert_eq!(
        cfg["mcpServers"]["workstation"]["headers"]["Authorization"],
        "Bearer tok-123"
    );
    let svg = body["qr_svg"].as_str().expect("qr_svg string");
    assert!(svg.starts_with("<svg "));
    assert!(svg.ends_with("</svg>"));
}

fn lock_qr_svg_cache(state: &AppState) -> std::sync::MutexGuard<'_, Vec<(String, String)>> {
    state
        .qr_svg_cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[test]
fn qr_svg_cache_hits_same_url_and_keeps_alternate_urls() {
    let state = AppState::new(NodePolicy::default(), Some("tok-qr".to_string()), false);
    let url_a = "https://a.example/mcp?token=tok-qr";
    let url_b = "https://b.example/mcp?token=tok-qr";

    // The first call renders the QR SVG and caches it keyed by the URL.
    // (Every render embeds a fresh gradient id, so two renders of the
    // same URL differ вЂ” only the cache makes the SVG stable across
    // polls.)
    let first = cached_qr_svg(&state, url_a);
    assert!(first.starts_with("<svg "), "qr render must produce an svg");
    {
        let cache = lock_qr_svg_cache(&state);
        assert_eq!(*cache, vec![(url_a.to_string(), first.clone())]);
    }

    // A cache hit must reuse the stored SVG verbatim: poison the entry
    // and confirm the next call returns the poisoned bytes without
    // re-running the QR renderer.
    {
        let mut cache = lock_qr_svg_cache(&state);
        cache.clear();
        cache.push((url_a.to_string(), "<svg>poison</svg>".to_string()));
    }
    assert_eq!(cached_qr_svg(&state, url_a), "<svg>poison</svg>");

    // A different URL renders from scratch and is cached alongside the
    // first slot instead of evicting it.
    let second = cached_qr_svg(&state, url_b);
    assert!(
        second.starts_with("<svg "),
        "url_b must re-render a real svg"
    );
    assert_ne!(second, "<svg>poison</svg>");
    assert_ne!(second, first, "different url must produce a new render");
    {
        let cache = lock_qr_svg_cache(&state);
        assert_eq!(
            *cache,
            vec![
                (url_a.to_string(), "<svg>poison</svg>".to_string()),
                (url_b.to_string(), second.clone()),
            ]
        );
    }

    // Switching back hits the retained entry instead of re-rendering,
    // so alternating localhost / Tailscale URLs do not thrash the cache.
    assert_eq!(cached_qr_svg(&state, url_a), "<svg>poison</svg>");

    // The cache is bounded: the least recently used endpoints are
    // evicted once more than QR_SVG_CACHE_LIMIT URLs are seen.
    for idx in 0..QR_SVG_CACHE_LIMIT {
        let url = format!("https://bulk-{idx}.example/mcp");
        assert!(cached_qr_svg(&state, &url).starts_with("<svg "));
    }
    {
        let cache = lock_qr_svg_cache(&state);
        assert_eq!(cache.len(), QR_SVG_CACHE_LIMIT);
        assert!(
            cache
                .iter()
                .all(|(url, _)| url.starts_with("https://bulk-")),
            "oldest endpoints must be evicted: {cache:?}"
        );
        assert!(
            cache
                .iter()
                .any(|(url, _)| url == "https://bulk-0.example/mcp"),
            "the first bulk URL must be retained while older endpoints are evicted"
        );
    }
}

#[tokio::test]
async fn web_state_slims_logs_while_web_log_detail_serves_full_payloads() {
    let state = AppState::new(
        NodePolicy {
            server_name: "workstation".to_string(),
            ..Default::default()
        },
        Some("tok-web-logs".to_string()),
        false,
    );
    state.bound_port.store(18096, Ordering::Relaxed);

    lock_recent_logs(&state.recent_logs).push_back(json!({
        "call_id": 42u64,
        "tool": "read_file",
        "args_summary": "Cargo.toml",
        "args_full": "{\n  \"path\": \"Cargo.toml\"\n}",
        "result_summary": "142 bytes",
        "result_full": "[package]\nname = \"rhm-node\"",
        "ok": true,
        "elapsed_ms": 3u64,
        "ts_ms": 1_700_000_000_000u64,
    }));

    let uri = Uri::from_static("/api/web/logs/42");

    // Unauthenticated detail requests are rejected before any lookup.
    let resp = web_log_detail(
        State(state.clone()),
        AxumPath("42".to_string()),
        HeaderMap::new(),
        uri,
        Extensions::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, HeaderValue::from_static("work.ts.net"));
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer tok-web-logs"),
    );

    // The polling payload keeps only the light log fields.
    let resp = web_state(
        State(state.clone()),
        headers.clone(),
        Uri::from_static("/api/web/state"),
        Extensions::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 512 * 1024)
        .await
        .expect("read state body");
    let body: Value = serde_json::from_slice(&bytes).expect("json state body");
    let entry = body["recent_logs"]
        .as_array()
        .expect("recent_logs array")
        .iter()
        .find(|entry| entry["call_id"] == json!(42u64))
        .expect("stored log entry is present in the poll")
        .clone();
    assert!(entry.get("args_full").is_none(), "poll must omit args_full");
    assert!(
        entry.get("result_full").is_none(),
        "poll must omit result_full"
    );
    assert_eq!(entry["has_details"], json!(true));
    assert_eq!(entry["tool"], "read_file");
    assert_eq!(entry["args_summary"], "Cargo.toml");
    assert_eq!(entry["result_summary"], "142 bytes");
    assert_eq!(entry["ok"], json!(true));
    assert_eq!(entry["elapsed_ms"], json!(3u64));
    assert_eq!(entry["ts_ms"], json!(1_700_000_000_000u64));

    // Runs embedded in the poll stay light too, whatever else is
    // registered in the global orchestrator right now.
    for run in body["recent_runs"].as_array().cloned().unwrap_or_default() {
        assert!(
            run.get("full_output").is_none(),
            "poll must omit run full_output"
        );
        for action in run["actions"].as_array().cloned().unwrap_or_default() {
            assert!(
                action.get("args_full").is_none(),
                "poll actions must omit args_full"
            );
            assert!(
                action.get("result_full").is_none(),
                "poll actions must omit result_full"
            );
        }
    }

    // The on-demand endpoint returns the full stored entry.
    let resp = web_log_detail(
        State(state.clone()),
        AxumPath("42".to_string()),
        headers.clone(),
        Uri::from_static("/api/web/logs/42"),
        Extensions::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), 512 * 1024)
        .await
        .expect("read log detail body");
    let full: Value = serde_json::from_slice(&bytes).expect("json log detail");
    assert_eq!(full["call_id"], json!(42u64));
    assert_eq!(
        full["args_full"].as_str().expect("args_full string"),
        "{\n  \"path\": \"Cargo.toml\"\n}"
    );
    assert_eq!(
        full["result_full"].as_str().expect("result_full string"),
        "[package]\nname = \"rhm-node\""
    );
    assert_eq!(full["tool"], "read_file");

    // Unknown call_id -> 404, even when authenticated.
    let resp = web_log_detail(
        State(state.clone()),
        AxumPath("424242".to_string()),
        headers.clone(),
        Uri::from_static("/api/web/logs/424242"),
        Extensions::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[test]
fn slim_web_run_payload_omits_prompt_and_heavy_action_bodies() {
    let action_summary = rhm_core::orchestrator::runs::RunActionSummary {
        key: "a1".to_string(),
        timestamp: "now".to_string(),
        level: "info".to_string(),
        tool_name: "read_file".to_string(),
        tool_label: "Read file".to_string(),
        args_summary: "Cargo.toml".to_string(),
        result_summary: "ok".to_string(),
        duration_ms: Some(3),
        running: false,
    };
    let slim_action = slim_web_run_action(&action_summary);
    assert!(slim_action.get("args_full").is_none());
    assert!(slim_action.get("result_full").is_none());
    assert_eq!(slim_action["args_summary"], json!("Cargo.toml"));
    assert_eq!(slim_action["duration_ms"], json!(3));

    let run = rhm_core::orchestrator::runs::SubagentRunSummary {
        run_id: "run-slim-unit".to_string(),
        batch_id: None,
        target_id: "target".to_string(),
        target_kind: "api".to_string(),
        model: Some("m1".to_string()),
        role: rhm_core::orchestrator::config::AgentRole::Fast,
        prompt_summary: "short summary".to_string(),
        status: rhm_core::orchestrator::runs::RunStatus::Succeeded,
        agent_state: rhm_core::orchestrator::runs::AgentState::Done,
        blocked_reason: None,
        seen: true,
        worktree_path: None,
        worktree_branch: None,
        diff_stat: None,
        changed_files: Vec::new(),
        started_at_unix_ms: 1_700_000_000_000,
        elapsed_ms: 42,
        exit_code: Some(0),
        turns_used: 1,
        output_preview: "preview".to_string(),
        output_chars: 7,
        truncated: false,
        error: None,
        actions_total: 1,
        actions_tail: vec![action_summary],
    };
    let slim = slim_web_run_entry(&run);
    assert_eq!(slim["prompt_summary"], json!("short summary"));
    assert!(
        slim.get("prompt").is_none(),
        "polling payload must not contain the full prompt"
    );
    assert!(
        slim.get("actions_total").is_none() && slim.get("actions_tail").is_none(),
        "polling payload must map to action_count/actions"
    );
    assert_eq!(slim["action_count"], json!(1));
    assert_eq!(slim["actions"].as_array().map(Vec::len), Some(1));
    assert_eq!(slim["target_id"], json!("target"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn web_run_detail_requires_auth_and_serves_dispatched_runs() {
    let _guard = OrchestratorEnabledGuard::acquire();
    let dir = TestDir::new();
    let state = AppState::new(
        NodePolicy {
            workspace: dir.path.clone(),
            read_only: false,
            allow_shell: true,
            ..NodePolicy::default()
        },
        Some("tok-run-detail".to_string()),
        false,
    );

    // Unauthenticated detail requests are rejected before any lookup.
    let resp = web_run_detail(
        State(state.clone()),
        AxumPath("run-x".to_string()),
        HeaderMap::new(),
        Uri::from_static("/api/web/runs/run-x"),
        Extensions::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    let headers = bearer_headers("tok-run-detail");

    // Unknown run id -> 404.
    let resp = web_run_detail(
        State(state.clone()),
        AxumPath("run-does-not-exist".to_string()),
        headers.clone(),
        Uri::from_static("/api/web/runs/run-does-not-exist"),
        Extensions::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Register a real run through the global orchestrator: dispatch to
    // an API endpoint on a closed loopback port fails fast, but the run
    // stays tracked in the ring buffer so the detail endpoint serves it.
    rhm_core::orchestrator::set_enabled(true).expect("enable orchestrator");
    rhm_core::orchestrator::upsert_api_endpoint(rhm_core::orchestrator::ApiEndpointUpsert {
        id: "web-detail-ep".to_string(),
        name: "Closed loopback port".to_string(),
        base_url: "http://127.0.0.1:9/v1".to_string(),
        api_key: None,
        enabled: true,
        discovered_models: None,
        allowed_models: Vec::new(),
        default_model: Some("m1".to_string()),
        role: rhm_core::orchestrator::config::AgentRole::Fast,
    })
    .expect("upsert loopback test endpoint");

    let dispatch_policy = NodePolicy {
        workspace: dir.path.clone(),
        ..NodePolicy::default()
    };
    let mut found: Option<(String, Value)> = None;
    for _ in 0..4 {
        let dispatch = rhm_core::orchestrator::global_runtime()
            .handle_dispatch(
                &dispatch_policy,
                &json!({
                    "target": "api:web-detail-ep",
                    "prompt": "say hi",
                    "wait": false,
                }),
            )
            .expect("dispatch test run");
        let run_id = dispatch["runs"][0]["run_id"]
            .as_str()
            .expect("dispatch returns a run id")
            .to_string();

        let resp = web_run_detail(
            State(state.clone()),
            AxumPath(run_id.clone()),
            headers.clone(),
            Uri::from_static("/api/web/runs/run-x"),
            Extensions::new(),
        )
        .await;
        if resp.status() == StatusCode::NOT_FOUND {
            // A concurrently running test cleared the finished run
            // between dispatch and lookup; re-dispatch and retry.
            continue;
        }
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 512 * 1024)
            .await
            .expect("read run detail body");
        let detail: Value = serde_json::from_slice(&bytes).expect("json run detail");
        found = Some((run_id, detail));
        break;
    }
    rhm_core::orchestrator::delete_api_endpoint("web-detail-ep")
        .expect("remove loopback test endpoint");

    let (run_id, detail) = found.expect("run detail must be served while the run is tracked");
    assert_eq!(detail["run_id"].as_str(), Some(run_id.as_str()));
    assert!(
        detail.get("full_output").is_some(),
        "detail embeds full_output"
    );
    assert!(detail["actions"].is_array(), "detail embeds full actions");
    assert!(detail["action_count"].is_u64());
    assert!(
        detail.get("prompt").is_some_and(Value::is_string),
        "detail keeps the full prompt"
    );
}

#[tokio::test]
async fn mcp_lease_mode_blocks_mutating_tools_with_is_error_and_allows_scoped_lease() {
    let _guard = OrchestratorEnabledGuard::acquire();
    let dir = TestDir::new();
    fs::create_dir_all(dir.path.join("sub")).unwrap();
    fs::write(dir.path.join("sub/existing.txt"), "hello").unwrap();

    let state = AppState::new(
        NodePolicy {
            workspace: dir.path.clone(),
            read_only: false,
            allow_shell: true,
            ..NodePolicy::default()
        },
        None,
        true,
    );

    rhm_core::orchestrator::set_enabled(true).expect("enable orchestrator");
    let ctrl_res = handle_local_orchestrator_control(
        &state,
        &json!({
            "action": "orchestrator",
            "op": "update_settings",
            "enforcement_mode": "lease"
        }),
    )
    .await
    .expect("switch enforcement_mode to lease via control");
    assert_eq!(ctrl_res["enforcement_mode"], "lease");

    // Direct mutating tools without lease_id return isError: true with ORCHESTRATOR_LEASE_REQUIRED.
    for (tool, args) in [
        (
            "write_file",
            json!({ "path": "sub/new.txt", "content": "x" }),
        ),
        (
            "edit_file",
            json!({ "path": "sub/existing.txt", "old_string": "hello", "new_string": "world" }),
        ),
        (
            "batch_edit",
            json!({ "ops": [{ "op": "write", "path": "sub/b.txt", "content": "y" }] }),
        ),
        ("bash_exec", json!({ "command": "echo hi" })),
        ("run_job", json!({ "command": "echo hi" })),
    ] {
        let res = call_tool_rpc(&state, tool, args);
        assert_eq!(res["isError"], true, "{tool} should return isError: true");
        let text = res["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            text.contains("ORCHESTRATOR_LEASE_REQUIRED"),
            "{tool} error text missing ORCHESTRATOR_LEASE_REQUIRED: {text}"
        );
    }

    // Read-only tools stay unblocked in lease mode.
    let read_res = call_tool_rpc(&state, "read_file", json!({ "path": "sub/existing.txt" }));
    assert_eq!(read_res["isError"], false, "{read_res}");
    let list_res = call_tool_rpc(&state, "list_dir", json!({}));
    assert_eq!(list_res["isError"], false, "{list_res}");

    // Mint a scoped lease via MCP orchestrator_lease tool.
    let created = call_tool_rpc(
        &state,
        "orchestrator_lease",
        json!({
            "action": "create",
            "label": "mcp-subagent",
            "scope_paths": ["sub"],
            "allow_shell": false,
            "ttl_sec": 300
        }),
    );
    assert_eq!(created["isError"], false, "{created}");
    let created_payload: Value =
        serde_json::from_str(created["content"][0]["text"].as_str().unwrap()).unwrap();
    let lease_id = created_payload["lease"]["lease_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Scoped write succeeds via MCP.
    let ok_write = call_tool_rpc(
        &state,
        "write_file",
        json!({ "path": "sub/new.txt", "content": "leased", "lease_id": lease_id }),
    );
    assert_eq!(ok_write["isError"], false, "{ok_write}");
    assert_eq!(
        fs::read_to_string(dir.path.join("sub/new.txt")).unwrap(),
        "leased"
    );

    // Out-of-scope write fails with isError: true.
    let bad_write = call_tool_rpc(
        &state,
        "write_file",
        json!({ "path": "outside.txt", "content": "nope", "lease_id": lease_id }),
    );
    assert_eq!(bad_write["isError"], true, "{bad_write}");

    // Audit summary preserves lease_id cleanly while redacting secrets.
    let summary = summarize_tool_args(&json!({
        "path": "sub/new.txt",
        "lease_id": lease_id,
        "api_key": "sk-secret-value-12345"
    }));
    assert!(summary.contains(&format!("lease_id=\"{lease_id}\"")));
    assert!(!summary.contains("sk-secret-value-12345"));

    // Switch back to advisory via control endpoint.
    let adv_res = handle_local_orchestrator_control(
        &state,
        &json!({
            "action": "orchestrator",
            "op": "update_settings",
            "enforcement_mode": "advisory"
        }),
    )
    .await
    .expect("switch back to advisory");
    assert_eq!(adv_res["enforcement_mode"], "advisory");

    // SEC-04: privileged orchestrator_config mutations over remote MCP must be blocked.
    let mcp_lease = call_tool_rpc(
        &state,
        "orchestrator_config",
        json!({ "action": "update_settings", "enforcement_mode": "lease" }),
    );
    assert_eq!(mcp_lease["isError"], true, "{mcp_lease}");
    assert!(
        mcp_lease["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("orchestrator_config_protected"),
        "expected orchestrator_config_protected error: {mcp_lease}"
    );

    // Local operator surface can switch back to lease mode and block unleased writes.
    let local_lease = handle_local_orchestrator_control(
        &state,
        &json!({
            "action": "orchestrator",
            "op": "update_settings",
            "enforcement_mode": "lease"
        }),
    )
    .await
    .expect("switch to lease via local control");
    assert_eq!(local_lease["enforcement_mode"], "lease");

    let blocked_again = call_tool_rpc(
        &state,
        "write_file",
        json!({ "path": "sub/blocked_again.txt", "content": "nope" }),
    );
    assert_eq!(blocked_again["isError"], true, "{blocked_again}");

    let local_adv = handle_local_orchestrator_control(
        &state,
        &json!({
            "action": "orchestrator",
            "op": "update_settings",
            "enforcement_mode": "advisory"
        }),
    )
    .await
    .expect("switch back to advisory via local control");
    assert_eq!(local_adv["enforcement_mode"], "advisory");

    let unblocked = call_tool_rpc(
        &state,
        "write_file",
        json!({ "path": "sub/unblocked.txt", "content": "ok" }),
    );
    assert_eq!(unblocked["isError"], false, "{unblocked}");
}

// -----------------------------------------------------------------------
// SEC-02 / SEC-03: strict origin gate, loopback-only local control,
// health redaction, Secure cookies and share XSS isolation.
// -----------------------------------------------------------------------

fn loopback_connect_info() -> ConnectInfo<SocketAddr> {
    ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345)))
}

fn remote_connect_info() -> ConnectInfo<SocketAddr> {
    ConnectInfo(SocketAddr::from(([203, 0, 113, 50], 44444)))
}

fn extensions_with(info: ConnectInfo<SocketAddr>) -> Extensions {
    let mut extensions = Extensions::new();
    extensions.insert(info);
    extensions
}

async fn spawn_test_server(state: AppState) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test listener");
    let addr = listener.local_addr().expect("test listener addr");
    let app = build_router(state).into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    addr
}

/// Send a raw HTTP/1.1 request so tests control every header byte, and
/// return `(status, headers, body)`. Every request carries
/// `Connection: close`, so the server ends the exchange and the read
/// side sees EOF once the response is complete.
async fn raw_http(addr: SocketAddr, request: &str) -> (StatusCode, HeaderMap, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("connect for raw http");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write raw request");
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .await
        .expect("read raw response");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((text.as_str(), ""));
    let mut lines = head.lines();
    let status = lines
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .unwrap_or_default();
    let mut headers = HeaderMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if let (Ok(name), Ok(value)) = (
                HeaderName::from_bytes(name.trim().as_bytes()),
                HeaderValue::from_str(value.trim()),
            ) {
                headers.insert(name, value);
            }
        }
    }
    (
        StatusCode::from_u16(status)
            .unwrap_or_else(|error| panic!("invalid status line ({error:?}): {text:?}")),
        headers,
        body.to_string(),
    )
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

#[test]
fn origin_is_allowed_matches_only_host_loopback_and_public_url() {
    let state = AppState::new(NodePolicy::default(), None, true);
    let headers = HeaderMap::new();

    // Same-port loopback aliases are interchangeable (localhost vs
    // 127.0.0.1 vs [::1]); host case is normalized.
    assert!(origin_is_allowed(
        &state,
        "http://127.0.0.1:18096",
        Some("localhost:18096"),
        &headers
    ));
    assert!(origin_is_allowed(
        &state,
        "http://localhost:18096",
        Some("127.0.0.1:18096"),
        &headers
    ));
    assert!(origin_is_allowed(
        &state,
        "http://LOCALHOST:18096",
        Some("localhost:18096"),
        &headers
    ));
    assert!(origin_is_allowed(
        &state,
        "http://[::1]:18096",
        Some("localhost:18096"),
        &headers
    ));

    // Cross-port loopback is rejected: a page on localhost:3000 must not
    // drive the node listening on 127.0.0.1:18096.
    assert!(!origin_is_allowed(
        &state,
        "http://127.0.0.1:3000",
        Some("localhost:18096"),
        &headers
    ));
    assert!(!origin_is_allowed(
        &state,
        "http://[::1]:3000",
        Some("127.0.0.1:18096"),
        &headers
    ));

    // Loopback scheme must match the active session scheme.
    assert!(!origin_is_allowed(
        &state,
        "https://127.0.0.1:18096",
        Some("localhost:18096"),
        &headers
    ));

    // Default-port normalization: no explicit port means 80 for http.
    assert!(origin_is_allowed(
        &state,
        "http://127.0.0.1",
        Some("localhost"),
        &headers
    ));
    assert!(origin_is_allowed(
        &state,
        "http://127.0.0.1:80",
        Some("localhost"),
        &headers
    ));

    // DNS rebinding: Origin and Host can agree on an attacker-controlled
    // non-loopback name that resolves to 127.0.0.1. With no public_url
    // there is nothing that authorizes this pair, so reject it.
    assert!(!origin_is_allowed(
        &state,
        "http://evil.example:18096",
        Some("evil.example:18096"),
        &headers
    ));
    assert!(!origin_is_allowed(
        &state,
        "https://evil.example",
        Some("evil.example"),
        &headers
    ));

    // Cross-origin names and ports are rejected for non-loopback hosts.
    assert!(!origin_is_allowed(
        &state,
        "https://evil.example",
        Some("127.0.0.1:18096"),
        &headers
    ));
    assert!(!origin_is_allowed(
        &state,
        "http://127.0.0.1:18096",
        Some("evil.example"),
        &headers
    ));
    assert!(!origin_is_allowed(
        &state,
        "http://example.com:8080",
        Some("example.com:18096"),
        &headers
    ));

    // Bogus origin values never match anything.
    assert!(!origin_is_allowed(
        &state,
        "null",
        Some("127.0.0.1:18096"),
        &headers
    ));
    assert!(!origin_is_allowed(
        &state,
        "chrome-extension://abcdef",
        Some("127.0.0.1:18096"),
        &headers
    ));
    assert!(!origin_is_allowed(
        &state,
        "https://evil.example",
        None,
        &headers
    ));

    // The advertised public tunnel URL is trusted only on an exact scheme,
    // host and effective-port match.
    *lock_public_url(&state.public_url) = Some("https://demo.trycloudflare.com".to_string());
    assert!(origin_is_allowed(
        &state,
        "https://demo.trycloudflare.com",
        Some("127.0.0.1:18096"),
        &headers
    ));
    assert!(origin_is_allowed(
        &state,
        "https://demo.trycloudflare.com:443",
        None,
        &headers
    ));
    assert!(origin_is_allowed(
        &state,
        "https://demo.trycloudflare.com",
        None,
        &headers
    ));
    // Scheme mismatch against public_url (http resolves to port 80, the
    // public URL is https/443).
    assert!(!origin_is_allowed(
        &state,
        "http://demo.trycloudflare.com",
        Some("127.0.0.1:18096"),
        &headers
    ));
    assert!(!origin_is_allowed(
        &state,
        "https://demo.trycloudflare.com:444",
        None,
        &headers
    ));
    assert!(!origin_is_allowed(
        &state,
        "https://other.example",
        Some("127.0.0.1:18096"),
        &headers
    ));
    // Even when Origin == Host, a non-loopback pair that is not the
    // advertised public URL stays rejected.
    assert!(!origin_is_allowed(
        &state,
        "https://evil.example",
        Some("evil.example"),
        &headers
    ));
}

#[tokio::test]
async fn strict_origin_gate_rejects_cross_origin_and_allows_originless_requests() {
    let state = AppState::new(
        NodePolicy::default(),
        Some("tok-origin-1".to_string()),
        false,
    );
    let addr = spawn_test_server(state).await;
    let client = reqwest::Client::new();

    // Cross-origin browser requests are refused before auth or handlers.
    let mcp = client
        .get(format!("http://{addr}/mcp"))
        .header(header::ACCEPT, "text/html,*/*")
        .header("origin", "https://evil.example")
        .bearer_auth("tok-origin-1")
        .send()
        .await
        .expect("evil GET /mcp");
    assert_eq!(mcp.status(), StatusCode::FORBIDDEN);
    assert!(mcp
        .headers()
        .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .is_none());

    let web = client
        .get(format!("http://{addr}/api/web/state"))
        .header("origin", "https://evil.example")
        .bearer_auth("tok-origin-1")
        .send()
        .await
        .expect("evil GET /api/web/state");
    assert_eq!(web.status(), StatusCode::FORBIDDEN);
    assert!(web
        .headers()
        .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .is_none());

    let control = client
        .post(format!("http://{addr}/local/control"))
        .header("origin", "https://evil.example")
        .bearer_auth("tok-origin-1")
        .json(&json!({ "action": "status" }))
        .send()
        .await
        .expect("evil POST /local/control");
    assert_eq!(control.status(), StatusCode::FORBIDDEN);
    assert!(control
        .headers()
        .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .is_none());

    // Same-origin browser requests pass with a scoped CORS echo.
    let same_origin = format!("http://{addr}");
    let same = client
        .get(format!("http://{addr}/mcp"))
        .header(header::ACCEPT, "text/html,*/*")
        .header("origin", &same_origin)
        .bearer_auth("tok-origin-1")
        .send()
        .await
        .expect("same-origin GET /mcp");
    assert_eq!(same.status(), StatusCode::OK);
    assert_eq!(
        same.headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|value| value.to_str().ok()),
        Some(same_origin.as_str())
    );
    assert_eq!(
        same.headers()
            .get(header::VARY)
            .and_then(|value| value.to_str().ok()),
        Some("Origin")
    );

    // Origin-less CLI/curl/desktop-client requests pass straight through.
    let plain = client
        .get(format!("http://{addr}/mcp"))
        .header(header::ACCEPT, "text/html,*/*")
        .bearer_auth("tok-origin-1")
        .send()
        .await
        .expect("origin-less GET /mcp");
    assert_eq!(plain.status(), StatusCode::OK);
    assert!(plain
        .headers()
        .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .is_none());

    let local = client
        .post(format!("http://{addr}/local/control"))
        .bearer_auth("tok-origin-1")
        .json(&json!({ "action": "status" }))
        .send()
        .await
        .expect("origin-less POST /local/control");
    assert_eq!(local.status(), StatusCode::OK);
    let body: Value = local.json().await.expect("local control body");
    assert_eq!(body["ok"], json!(true), "{body}");
}

#[tokio::test]
async fn cors_preflight_answers_allowed_origins_and_rejects_others() {
    let state = AppState::new(
        NodePolicy::default(),
        Some("tok-preflight-1".to_string()),
        false,
    );
    let addr = spawn_test_server(state).await;
    let client = reqwest::Client::new();

    let same_origin = format!("http://{addr}");
    let preflight = client
        .request(Method::OPTIONS, format!("http://{addr}/mcp"))
        .header("origin", &same_origin)
        .header("access-control-request-method", "POST")
        .header(
            "access-control-request-headers",
            "authorization, content-type",
        )
        .send()
        .await
        .expect("same-origin preflight OPTIONS /mcp");
    assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        preflight
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|value| value.to_str().ok()),
        Some(same_origin.as_str())
    );
    assert_eq!(
        preflight
            .headers()
            .get(header::VARY)
            .and_then(|value| value.to_str().ok()),
        Some("Origin")
    );
    assert!(preflight
        .headers()
        .get(header::ACCESS_CONTROL_ALLOW_METHODS)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|methods| methods.contains("POST")));
    assert_eq!(
        preflight
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_HEADERS)
            .and_then(|value| value.to_str().ok()),
        Some("authorization, content-type")
    );

    let evil = client
        .request(Method::OPTIONS, format!("http://{addr}/mcp"))
        .header("origin", "https://evil.example")
        .header("access-control-request-method", "POST")
        .send()
        .await
        .expect("cross-origin preflight OPTIONS /mcp");
    assert_eq!(evil.status(), StatusCode::FORBIDDEN);
    assert!(evil
        .headers()
        .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        .is_none());
}

#[tokio::test]
async fn local_control_requires_loopback_peer_and_origin_free_headers() {
    let state = AppState::new(
        NodePolicy::default(),
        Some("tok-local-1".to_string()),
        false,
    );
    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:18096"));
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer tok-local-1"),
    );

    // Loopback peer + no Origin + loopback Host -> allowed.
    let resp = local_control(
        State(state.clone()),
        headers.clone(),
        extensions_with(loopback_connect_info()),
        Json(json!({ "action": "clear_logs" })),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);

    // Non-loopback peer -> forbidden.
    let resp = local_control(
        State(state.clone()),
        headers.clone(),
        extensions_with(remote_connect_info()),
        Json(json!({ "action": "clear_logs" })),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024)
        .await
        .expect("read body");
    let body: Value = serde_json::from_slice(&bytes).expect("json body");
    assert_eq!(
        body["error"],
        "local control requires direct loopback access"
    );

    // Any Origin header (even a same-origin one) disqualifies browsers.
    let mut with_origin = headers.clone();
    with_origin.insert(
        header::ORIGIN,
        HeaderValue::from_static("http://127.0.0.1:18096"),
    );
    let resp = local_control(
        State(state.clone()),
        with_origin,
        extensions_with(loopback_connect_info()),
        Json(json!({ "action": "clear_logs" })),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // Non-loopback Host (proxy/tunnel front) -> forbidden.
    let mut forwarded_host = headers;
    forwarded_host.insert(header::HOST, HeaderValue::from_static("demo.example.com"));
    let resp = local_control(
        State(state),
        forwarded_host,
        extensions_with(loopback_connect_info()),
        Json(json!({ "action": "clear_logs" })),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn local_control_skips_two_factor_but_mcp_routes_require_it() {
    let state = AppState::new(
        NodePolicy::default(),
        Some("tok-2fa-local".to_string()),
        false,
    );
    state
        .password_store
        .set_password("pw-2fa")
        .expect("enable 2FA");
    assert!(state.password_store.is_enabled());
    let addr = spawn_test_server(state).await;
    let client = reqwest::Client::new();

    // Local CLI/TUI flow: bearer token alone is enough on /local/control.
    let resp = client
        .post(format!("http://{addr}/local/control"))
        .bearer_auth("tok-2fa-local")
        .json(&json!({ "action": "clear_logs" }))
        .send()
        .await
        .expect("POST /local/control with token only");
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await.expect("local control body");
    assert_eq!(body["ok"], json!(true), "{body}");

    // MCP routes with the same token still demand the 2FA password.
    let resp = client
        .post(format!("http://{addr}/messages"))
        .bearer_auth("tok-2fa-local")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list",
            "params": {}
        }))
        .send()
        .await
        .expect("POST /messages with token only");
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let body: Value = resp.json().await.expect("messages body");
    assert_eq!(body["two_factor_required"], json!(true), "{body}");
}

async fn health_body(resp: Response) -> Value {
    let bytes = axum::body::to_bytes(resp.into_body(), 256 * 1024)
        .await
        .expect("read health body");
    serde_json::from_slice(&bytes).expect("health json body")
}

fn assert_minimal_health(payload: &Value) {
    let object = payload.as_object().expect("health object");
    assert_eq!(payload["status"], json!("ok"));
    assert_eq!(payload["ok"], json!(true));
    assert!(payload["version"].as_str().is_some());
    for leaked in [
        "workspace",
        "public_url",
        "server",
        "server_name",
        "name",
        "orchestrator",
    ] {
        assert!(
            !object.contains_key(leaked),
            "minimal health must omit '{leaked}': {payload}"
        );
    }
}

fn assert_full_health(payload: &Value) {
    assert!(payload.get("workspace").is_some_and(Value::is_string));
    assert!(payload.get("server_name").is_some());
    assert!(payload.get("orchestrator").is_some());
    assert!(payload.get("public_url").is_some());
}

#[tokio::test]
async fn non_browser_root_uses_the_same_health_redaction_as_health() {
    let state = AppState::new(
        NodePolicy::default(),
        Some("tok-root-health".to_string()),
        false,
    );

    // External unauthenticated `GET /` gets the same minimal payload as
    // `/health`; it must not expose the full server/workspace payload just
    // because the caller is not a browser.
    let mut external = HeaderMap::new();
    external.insert(header::HOST, HeaderValue::from_static("demo.example.com"));
    let resp = root_handler(
        State(state.clone()),
        external.clone(),
        Uri::from_static("/"),
        Query(HashMap::new()),
        extensions_with(remote_connect_info()),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_minimal_health(&health_body(resp).await);

    // A direct loopback probe still receives the full payload.
    let mut loopback = HeaderMap::new();
    loopback.insert(header::HOST, HeaderValue::from_static("127.0.0.1:18096"));
    let resp = root_handler(
        State(state.clone()),
        loopback.clone(),
        Uri::from_static("/"),
        Query(HashMap::new()),
        extensions_with(loopback_connect_info()),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_full_health(&health_body(resp).await);

    // Authenticated external `GET /` (bearer or web cookie) also gets the
    // full payload, matching `/health`.
    let mut authorized = external;
    authorized.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer tok-root-health"),
    );
    let resp = root_handler(
        State(state),
        authorized,
        Uri::from_static("/"),
        Query(HashMap::new()),
        extensions_with(remote_connect_info()),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_full_health(&health_body(resp).await);
}

#[test]
fn web_app_responses_set_hardening_headers() {
    let state = AppState::new(NodePolicy::default(), None, true);
    let response = web_app_response(&state, &HeaderMap::new(), &HashMap::new(), false);
    assert_eq!(response.status(), StatusCode::OK);

    let csp = header_str(response.headers(), "content-security-policy")
        .expect("CSP header on Web UI responses");
    assert!(csp.contains("default-src 'self'"), "{csp}");
    assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
    assert!(
        csp.contains("'unsafe-inline'"),
        "existing inline scripts/styles must keep working: {csp}"
    );
    assert_eq!(
        header_str(response.headers(), "x-frame-options"),
        Some("DENY")
    );
    assert_eq!(
        header_str(response.headers(), "x-content-type-options"),
        Some("nosniff")
    );
    assert_eq!(
        header_str(response.headers(), header::CACHE_CONTROL.as_str()),
        Some("no-store")
    );
}

#[tokio::test]
async fn health_redacts_sensitive_fields_for_unauthenticated_external_requests() {
    let state = AppState::new(
        NodePolicy::default(),
        Some("tok-health-1".to_string()),
        false,
    );

    let mut external_headers = HeaderMap::new();
    external_headers.insert(header::HOST, HeaderValue::from_static("demo.example.com"));

    // Non-loopback peer without credentials -> minimal payload.
    let payload = health_body(
        health(
            State(state.clone()),
            external_headers.clone(),
            Uri::from_static("/health"),
            extensions_with(remote_connect_info()),
        )
        .await,
    )
    .await;
    assert_minimal_health(&payload);

    // Direct loopback peer without Origin -> full payload.
    let mut loopback_headers = HeaderMap::new();
    loopback_headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:18096"));
    let payload = health_body(
        health(
            State(state.clone()),
            loopback_headers.clone(),
            Uri::from_static("/health"),
            extensions_with(loopback_connect_info()),
        )
        .await,
    )
    .await;
    assert_full_health(&payload);

    // Loopback peer with a browser Origin header -> minimal payload; a
    // web page must not be able to read the full health payload just by
    // reaching the node over the loopback interface.
    let mut browser_loopback = loopback_headers.clone();
    browser_loopback.insert(
        header::ORIGIN,
        HeaderValue::from_static("http://127.0.0.1:18096"),
    );
    let payload = health_body(
        health(
            State(state.clone()),
            browser_loopback.clone(),
            Uri::from_static("/health"),
            extensions_with(loopback_connect_info()),
        )
        .await,
    )
    .await;
    assert_minimal_health(&payload);

    // An authenticated browser-originated loopback request still gets the
    // full payload.
    let mut authenticated_browser = browser_loopback;
    authenticated_browser.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer tok-health-1"),
    );
    let payload = health_body(
        health(
            State(state.clone()),
            authenticated_browser,
            Uri::from_static("/health"),
            extensions_with(loopback_connect_info()),
        )
        .await,
    )
    .await;
    assert_full_health(&payload);

    // Non-loopback peer with a valid bearer token -> full payload.
    let mut authorized = external_headers.clone();
    authorized.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer tok-health-1"),
    );
    let payload = health_body(
        health(
            State(state.clone()),
            authorized,
            Uri::from_static("/health"),
            extensions_with(remote_connect_info()),
        )
        .await,
    )
    .await;
    assert_full_health(&payload);

    // Non-loopback peer with a valid web session cookie -> full payload.
    let sid = state.web_sessions.create();
    let mut cookied = external_headers.clone();
    cookied.insert(
        header::COOKIE,
        HeaderValue::from_str(&format!("{WEB_SESSION_COOKIE_NAME}={sid}")).expect("cookie header"),
    );
    let payload = health_body(
        health(
            State(state.clone()),
            cookied,
            Uri::from_static("/health"),
            extensions_with(remote_connect_info()),
        )
        .await,
    )
    .await;
    assert_full_health(&payload);

    // Proxied loopback peer (forwarding headers present) -> minimal payload.
    let mut forwarded = HeaderMap::new();
    forwarded.insert(header::HOST, HeaderValue::from_static("127.0.0.1:18096"));
    forwarded.insert(
        HeaderName::from_static("x-forwarded-for"),
        HeaderValue::from_static("198.51.100.7"),
    );
    let payload = health_body(
        health(
            State(state),
            forwarded,
            Uri::from_static("/health"),
            extensions_with(loopback_connect_info()),
        )
        .await,
    )
    .await;
    assert_minimal_health(&payload);
}

#[tokio::test]
async fn health_redaction_is_wired_into_the_served_router() {
    let state = AppState::new(
        NodePolicy::default(),
        Some("tok-health-2".to_string()),
        false,
    );
    let addr = spawn_test_server(state).await;

    // Loopback TCP peer but a non-loopback Host: external from /health's
    // point of view, so only the minimal payload is served.
    let (status, headers, body) = raw_http(
        addr,
        "GET /health HTTP/1.1\r\nHost: demo.example.com\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        header_str(&headers, header::CONTENT_TYPE.as_str()),
        Some("application/json")
    );
    let payload: Value = serde_json::from_str(&body).expect("health json");
    assert_minimal_health(&payload);

    // Direct loopback Host gets the full payload.
    let (status, _headers, body) = raw_http(
        addr,
        &format!(
            "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
            addr.port()
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let payload: Value = serde_json::from_str(&body).expect("health json");
    assert_full_health(&payload);

    // A loopback TCP peer that also sends a browser Origin is treated as a
    // browser request and receives only the minimal payload.
    let (status, _headers, body) = raw_http(
        addr,
        &format!(
            "GET /health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nConnection: close\r\n\r\n",
            port = addr.port()
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let payload: Value = serde_json::from_str(&body).expect("health json");
    assert_minimal_health(&payload);
}

fn set_cookie_str(resp: &Response) -> &str {
    resp.headers()
        .get(header::SET_COOKIE)
        .and_then(|value| value.to_str().ok())
        .expect("Set-Cookie header")
}

#[test]
fn strict_header_auth_does_not_mint_web_session_from_query_token() {
    let token = "tok-strict-web";
    let strict = AppState::new(NodePolicy::default(), Some(token.to_string()), false)
        .with_strict_header_auth(true);

    let mut params = HashMap::new();
    params.insert("token".to_string(), token.to_string());
    let resp = web_app_response(&strict, &HeaderMap::new(), &params, false);
    assert!(
        resp.headers().get(header::SET_COOKIE).is_none(),
        "strict mode must not turn ?token= into a web session"
    );

    let mut headers = bearer_headers(token);
    headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:18096"));
    let resp = web_app_response(&strict, &headers, &HashMap::new(), false);
    assert!(
        set_cookie_str(&resp).starts_with("rhm_web_session="),
        "Authorization: Bearer must still mint a web session in strict mode"
    );
}

#[tokio::test]
async fn web_login_mints_secure_cookies_only_over_https() {
    let state = AppState::new(
        NodePolicy::default(),
        Some("tok-secure-1".to_string()),
        false,
    );
    let mut proxied = HeaderMap::new();
    proxied.insert("x-forwarded-proto", HeaderValue::from_static("https"));

    // Plain HTTP loopback: session cookie without the Secure attribute.
    let resp = web_login(
        State(state.clone()),
        HeaderMap::new(),
        Extensions::new(),
        Json(json!({ "token": "tok-secure-1" })),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let cookie = set_cookie_str(&resp);
    assert!(cookie.starts_with("rhm_web_session="), "{cookie}");
    assert!(cookie.contains("HttpOnly"), "{cookie}");
    assert!(cookie.contains("SameSite=Strict"), "{cookie}");
    assert!(!cookie.contains("Secure"), "{cookie}");

    // Spoofed x-forwarded-proto: https without a trusted loopback proxy is ignored.
    let resp = web_login(
        State(state.clone()),
        proxied.clone(),
        Extensions::new(),
        Json(json!({ "token": "tok-secure-1" })),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(!set_cookie_str(&resp).contains("; Secure"));

    // Trusted loopback proxy with x-forwarded-proto: https -> Secure.
    let loopback_addr = SocketAddr::from(([127, 0, 0, 1], 54321));
    let mut trusted_state = state.clone();
    trusted_state.trust_cf_headers = true;
    let mut loopback_ext = Extensions::new();
    loopback_ext.insert(ConnectInfo(loopback_addr));
    let resp = web_login(
        State(trusted_state.clone()),
        proxied.clone(),
        loopback_ext.clone(),
        Json(json!({ "token": "tok-secure-1" })),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(set_cookie_str(&resp).contains("; Secure"));

    // An https:// public_url also upgrades the cookie for proxied/non-direct
    // sessions.
    *lock_public_url(&state.public_url) = Some("https://demo.trycloudflare.com".to_string());
    let resp = web_login(
        State(state.clone()),
        HeaderMap::new(),
        Extensions::new(),
        Json(json!({ "token": "tok-secure-1" })),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(set_cookie_str(&resp).contains("; Secure"));

    // A direct plain-HTTP loopback session must not receive `Secure` just
    // because an https tunnel URL is advertised; otherwise the browser
    // would discard the cookie.
    let mut local_headers = HeaderMap::new();
    local_headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:18096"));
    let resp = web_login(
        State(state.clone()),
        local_headers.clone(),
        Extensions::new(),
        Json(json!({ "token": "tok-secure-1" })),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        !set_cookie_str(&resp).contains("Secure"),
        "direct loopback over plain HTTP must not set Secure"
    );

    // The same loopback Host behind a trusted TLS-terminating loopback proxy does.
    local_headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
    let resp = web_login(
        State(trusted_state.clone()),
        local_headers,
        loopback_ext.clone(),
        Json(json!({ "token": "tok-secure-1" })),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(set_cookie_str(&resp).contains("; Secure"));

    // Drop the advertised tunnel URL again: plain HTTP must not send
    // `Secure` (a plain-HTTP client would drop the cookie entirely).
    *lock_public_url(&state.public_url) = None;

    // The browser landing (web_app_response_with_peer) follows the same rule.
    let mut params = HashMap::new();
    params.insert("token".to_string(), "tok-secure-1".to_string());
    let resp = web_app_response_with_peer(
        &trusted_state,
        &proxied,
        &params,
        false,
        Some(loopback_addr),
    );
    assert!(
        set_cookie_str(&resp).contains("; Secure"),
        "landing cookie must be Secure over https"
    );

    // Logout clears the cookie with the same scheme decision.
    let resp = web_logout(State(trusted_state.clone()), proxied, loopback_ext).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let cookie = set_cookie_str(&resp);
    assert!(cookie.starts_with("rhm_web_session=;"), "{cookie}");
    assert!(cookie.contains("; Secure"), "{cookie}");

    let resp = web_logout(State(state), HeaderMap::new(), Extensions::new()).await;
    let cookie = set_cookie_str(&resp);
    assert!(!cookie.contains("Secure"), "{cookie}");
}

#[tokio::test]
async fn share_responses_isolate_active_content() {
    let dir = TestDir::new();
    fs::write(dir.path.join("page.html"), "<html><body>xss</body></html>").expect("write html");
    fs::write(
        dir.path.join("icon.svg"),
        "<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
    )
    .expect("write svg");
    fs::write(dir.path.join("notes.txt"), "plain text\n").expect("write txt");
    let policy = NodePolicy {
        workspace: dir.path.clone(),
        ..NodePolicy::default()
    };

    for (file, active) in [
        ("page.html", true),
        ("icon.svg", true),
        ("notes.txt", false),
    ] {
        let name = format!(
            "sec-{}-{}-{}",
            file.replace('.', "-"),
            std::process::id(),
            TEST_COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let published = rhm_core::shares::share_file(
            &policy,
            &json!({
                "path": dir.path.join(file).to_string_lossy(),
                "name": name
            }),
        )
        .expect("publish share");
        let slug = published["slug"].as_str().expect("slug").to_string();

        // Axum route: /share/{slug}/{filename} serves the shared file.
        let request_path = format!("/share/{slug}/{file}");
        let resp = serve_public_share(&slug, &request_path).await;
        assert_eq!(resp.status(), StatusCode::OK, "{file}");
        let headers = resp.headers().clone();
        assert_eq!(
            header_str(&headers, "x-content-type-options"),
            Some("nosniff"),
            "{file}"
        );
        assert_eq!(
            header_str(&headers, "content-security-policy"),
            Some("sandbox"),
            "{file}"
        );
        if active {
            assert_eq!(
                header_str(&headers, header::CONTENT_DISPOSITION.as_str()),
                Some("attachment"),
                "{file} must be forced to download"
            );
        } else {
            assert!(
                headers.get(header::CONTENT_DISPOSITION).is_none(),
                "{file} must stay inline"
            );
        }

        // The standalone TCP share server is implemented in
        // `rhm_core::shares` and is covered there; this test only owns the
        // Axum `/share/*` response emitted by this server.
        rhm_core::shares::unshare(&policy, name.as_str()).expect("revoke test share");
    }
}

fn parse_sse_events(body: &str) -> Vec<(Option<String>, Option<String>, Option<String>)> {
    body.split("\n\n")
        .filter(|block| !block.trim().is_empty())
        .filter_map(|block| {
            let mut id = None;
            let mut event = None;
            let mut data = None;
            let mut has_field = false;
            for line in block.lines() {
                if line.starts_with(':') {
                    continue;
                }
                has_field = true;
                if let Some(rest) = line.strip_prefix("id:") {
                    id = Some(rest.trim().to_string());
                } else if let Some(rest) = line.strip_prefix("event:") {
                    event = Some(rest.trim().to_string());
                } else if let Some(rest) = line.strip_prefix("data:") {
                    data = Some(rest.trim_start().to_string());
                }
            }
            has_field.then_some((id, event, data))
        })
        .collect()
}

#[tokio::test]
async fn streamable_rpc_sse_emits_keep_alive_comments_and_final_message() {
    let buffer = Arc::new(StreamableSseBuffer::default());
    let resp = streamable_rpc_sse_response(
        buffer,
        None,
        Some(json!(1)),
        Some("sess-keepalive-1"),
        Duration::from_millis(25),
        async {
            tokio::time::sleep(Duration::from_millis(95)).await;
            Some("{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}".to_string())
        },
    );
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        header_str(resp.headers(), header::CONTENT_TYPE.as_str()),
        Some("text/event-stream")
    );
    assert_eq!(
        header_str(resp.headers(), header::CACHE_CONTROL.as_str()),
        Some("no-cache")
    );
    assert_eq!(header_str(resp.headers(), "x-accel-buffering"), Some("no"));
    assert_eq!(
        header_str(resp.headers(), MCP_SESSION_HEADER),
        Some("sess-keepalive-1")
    );
    assert!(resp.headers().get(header::CONTENT_ENCODING).is_none());

    let body_bytes = to_bytes(resp.into_body(), 64 * 1024)
        .await
        .expect("read streamable SSE body");
    let body = String::from_utf8(body_bytes.to_vec()).expect("utf8 SSE body");

    let keep_alives = body.matches(": keep-alive\n\n").count();
    assert!(
        keep_alives >= 2,
        "expected at least 2 SSE keep-alive comments, got {keep_alives}: {body:?}"
    );

    let msg_frame =
        "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n\n";
    let first_keepalive_pos = body.find(": keep-alive\n\n").expect("keep-alive frame");
    let msg_pos = body.find(msg_frame).expect("final message frame");
    assert!(
        first_keepalive_pos < msg_pos,
        "keep-alive comments must precede the final JSON-RPC message frame: {body:?}"
    );
    assert!(
        body.ends_with(msg_frame),
        "stream must close cleanly right after the JSON-RPC message frame: {body:?}"
    );
}

#[tokio::test]
async fn post_mcp_upgrades_tools_call_to_sse_for_event_stream_clients_and_preserves_json_fallback()
{
    let dir = TestDir::new();
    fs::write(dir.path.join("hello.txt"), "world").expect("write test file");
    let state = test_state(dir.path());
    let addr = spawn_test_server(state).await;
    let mcp_url = format!("http://{addr}/mcp");
    let client = reqwest::Client::new();

    // Non-`tools/call` methods (`initialize`, `tools/list`, `ping`) keep
    // returning `application/json` even when `Accept` includes `text/event-stream`.
    let init_resp = client
        .post(&mcp_url)
        .header(header::ACCEPT, "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "streamable-test", "version": "1.0" }
            }
        }))
        .send()
        .await
        .expect("POST /mcp initialize");
    assert_eq!(init_resp.status(), StatusCode::OK);
    assert_eq!(
        header_str(init_resp.headers(), header::CONTENT_TYPE.as_str()),
        Some("application/json")
    );
    let session_id = header_str(init_resp.headers(), MCP_SESSION_HEADER)
        .expect("Mcp-Session-Id from initialize")
        .to_string();

    let ping_resp = client
        .post(&mcp_url)
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(MCP_SESSION_HEADER, &session_id)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "ping"
        }))
        .send()
        .await
        .expect("POST /mcp ping");
    assert_eq!(ping_resp.status(), StatusCode::OK);
    assert_eq!(
        header_str(ping_resp.headers(), header::CONTENT_TYPE.as_str()),
        Some("application/json")
    );

    // `tools/call` with `Accept: application/json, text/event-stream` (and
    // even `Accept-Encoding: gzip`) upgrades to uncompressed `text/event-stream`
    // and preserves `Mcp-Session-Id`.
    let sse_call_resp = client
        .post(&mcp_url)
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::ACCEPT_ENCODING, "gzip")
        .header(MCP_SESSION_HEADER, &session_id)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "fs_list", "arguments": { "path": "." } }
        }))
        .send()
        .await
        .expect("POST /mcp tools/call SSE");
    assert_eq!(sse_call_resp.status(), StatusCode::OK);
    assert_eq!(
        header_str(sse_call_resp.headers(), header::CONTENT_TYPE.as_str()),
        Some("text/event-stream")
    );
    assert_eq!(
        header_str(sse_call_resp.headers(), header::CACHE_CONTROL.as_str()),
        Some("no-cache")
    );
    assert_eq!(
        header_str(sse_call_resp.headers(), "x-accel-buffering"),
        Some("no")
    );
    assert_eq!(
        header_str(sse_call_resp.headers(), MCP_SESSION_HEADER),
        Some(session_id.as_str())
    );
    assert!(
        sse_call_resp
            .headers()
            .get(header::CONTENT_ENCODING)
            .is_none(),
        "SSE responses must never be gzip-compressed"
    );
    let sse_body = sse_call_resp.text().await.expect("SSE tools/call body");
    let events = parse_sse_events(&sse_body);
    assert_eq!(
        events.len(),
        2,
        "expected priming + message events: {sse_body:?}"
    );
    let priming_id = events[0].0.as_deref().expect("priming id");
    let (stream_id, seq0) = parse_last_event_id(priming_id).expect("valid priming id");
    assert_eq!(seq0, 0);
    let msg_id = events[1].0.as_deref().expect("message id");
    let (msg_stream_id, seq1) = parse_last_event_id(msg_id).expect("valid message id");
    assert_eq!(msg_stream_id, stream_id);
    assert_eq!(seq1, 1);
    assert_eq!(events[1].1.as_deref(), Some("message"));
    let data_line = events[1]
        .2
        .as_deref()
        .unwrap_or_else(|| panic!("missing data in Streamable HTTP SSE framing: {sse_body:?}"));
    let rpc_json: Value = serde_json::from_str(data_line).expect("JSON-RPC payload in SSE");
    assert_eq!(rpc_json["jsonrpc"], json!("2.0"));
    assert_eq!(rpc_json["id"], json!(3));
    assert!(rpc_json["result"]["content"].is_array());

    // `tools/call` without `text/event-stream` in `Accept` preserves the
    // existing `application/json` response path untouched.
    let json_call_resp = client
        .post(&mcp_url)
        .header(header::ACCEPT, "application/json")
        .header(MCP_SESSION_HEADER, &session_id)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "fs_list", "arguments": { "path": "." } }
        }))
        .send()
        .await
        .expect("POST /mcp tools/call JSON fallback");
    assert_eq!(json_call_resp.status(), StatusCode::OK);
    assert_eq!(
        header_str(json_call_resp.headers(), header::CONTENT_TYPE.as_str()),
        Some("application/json")
    );
    let json_body: Value = json_call_resp.json().await.expect("JSON fallback body");
    assert_eq!(json_body["id"], json!(4));
    assert!(json_body["result"]["content"].is_array());
}

#[tokio::test]
async fn gzip_compression_applies_to_json_and_html_and_skips_sse() {
    use std::io::Read;

    let mut ok_gzip = HeaderMap::new();
    ok_gzip.insert(
        header::ACCEPT_ENCODING,
        HeaderValue::from_static("br, gzip;q=0.8"),
    );
    assert!(accepts_gzip(&ok_gzip));

    let mut rejected_gzip = HeaderMap::new();
    rejected_gzip.insert(
        header::ACCEPT_ENCODING,
        HeaderValue::from_static("gzip;q=0, br"),
    );
    assert!(!accepts_gzip(&rejected_gzip));
    assert!(!accepts_gzip(&HeaderMap::new()));

    let state = AppState::new(NodePolicy::default(), None, true);
    state.bound_port.store(18096, Ordering::Relaxed);
    let addr = spawn_test_server(state).await;
    let client = reqwest::Client::new();

    // JSON `/health` compresses when client advertises `Accept-Encoding: gzip`.
    let health_gz = client
        .get(format!("http://{addr}/health"))
        .header(header::ACCEPT_ENCODING, "gzip")
        .send()
        .await
        .expect("gzipped GET /health");
    assert_eq!(health_gz.status(), StatusCode::OK);
    assert_eq!(
        header_str(health_gz.headers(), header::CONTENT_ENCODING.as_str()),
        Some("gzip")
    );
    assert!(
        header_str(health_gz.headers(), header::VARY.as_str())
            .is_some_and(|v| v.to_ascii_lowercase().contains("accept-encoding")),
        "compressed response must advertise Vary: Accept-Encoding"
    );
    let gz_bytes = health_gz.bytes().await.expect("gzipped /health bytes");
    let mut decoder = flate2::read::GzDecoder::new(&gz_bytes[..]);
    let mut decoded_health = String::new();
    decoder
        .read_to_string(&mut decoded_health)
        .expect("decompress gzipped /health");
    let health_json: Value = serde_json::from_str(&decoded_health).expect("health JSON");
    assert_eq!(health_json["status"], json!("ok"));
    assert_eq!(health_json["bound_port"], json!(18096));

    // HTML dashboard `/` compresses when client advertises `Accept-Encoding: gzip`.
    let html_gz = client
        .get(format!("http://{addr}/"))
        .header(header::ACCEPT, "text/html")
        .header(header::USER_AGENT, "Mozilla/5.0")
        .header(header::ACCEPT_ENCODING, "gzip")
        .send()
        .await
        .expect("gzipped GET / HTML");
    assert_eq!(html_gz.status(), StatusCode::OK);
    assert_eq!(
        header_str(html_gz.headers(), header::CONTENT_ENCODING.as_str()),
        Some("gzip")
    );
    let html_gz_bytes = html_gz.bytes().await.expect("gzipped HTML bytes");
    let mut html_decoder = flate2::read::GzDecoder::new(&html_gz_bytes[..]);
    let mut decoded_html = String::new();
    html_decoder
        .read_to_string(&mut decoded_html)
        .expect("decompress gzipped HTML");
    assert!(decoded_html.contains("<html"));

    // Plain `/health` without `Accept-Encoding` stays uncompressed.
    let health_plain = client
        .get(format!("http://{addr}/health"))
        .send()
        .await
        .expect("plain GET /health");
    assert_eq!(health_plain.status(), StatusCode::OK);
    assert!(health_plain
        .headers()
        .get(header::CONTENT_ENCODING)
        .is_none());

    // `GET /mcp` SSE stream stays uncompressed even with `Accept-Encoding: gzip`.
    let sse_resp = client
        .get(format!("http://{addr}/mcp"))
        .header(header::ACCEPT, "text/event-stream")
        .header(header::ACCEPT_ENCODING, "gzip")
        .send()
        .await
        .expect("GET /mcp SSE");
    assert_eq!(sse_resp.status(), StatusCode::OK);
    assert!(
        header_str(sse_resp.headers(), header::CONTENT_TYPE.as_str())
            .is_some_and(|ct| ct.starts_with("text/event-stream"))
    );
    assert!(sse_resp.headers().get(header::CONTENT_ENCODING).is_none());
}

#[tokio::test]
async fn start_node_propagates_drifted_port_to_handle_and_health_metadata() {
    let _start_guard = START_NODE_TEST_LOCK.lock().await;
    let busy_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind occupied listener");
    let busy_port = busy_listener
        .local_addr()
        .expect("read occupied local_addr")
        .port();

    let config = NodeConfig {
        host: "127.0.0.1".to_string(),
        port: busy_port,
        no_auth: true,
        funnel: false,
        cloudflare: false,
        token: None,
        token_file: PathBuf::new(),
        ..NodeConfig::default()
    };
    let handle = start_node(config, None)
        .await
        .expect("start node on fallback port");
    let bound_port = handle.local_addr().port();
    assert_eq!(handle.requested_port(), busy_port);
    assert_ne!(bound_port, busy_port);
    assert!(handle.port_drifted());

    let client = reqwest::Client::new();
    let health_json: Value = client
        .get(format!("http://{}/health", handle.local_addr()))
        .send()
        .await
        .expect("GET /health on drifted port")
        .json()
        .await
        .expect("parse drifted /health JSON");
    assert_eq!(health_json["port"], json!(bound_port));
    assert_eq!(health_json["bound_port"], json!(bound_port));
    assert_eq!(health_json["requested_port"], json!(busy_port));
    assert_eq!(health_json["port_drifted"], json!(true));

    handle.shutdown().await.expect("shutdown drifted node");
    drop(busy_listener);
}

#[test]
fn streamable_sse_buffer_enforces_ttl_cap_and_per_session_and_global_bounds() {
    assert_eq!(DEFAULT_STREAMABLE_SSE_GRACE_TTL, Duration::from_secs(300));
    assert_eq!(MAX_STREAMABLE_SSE_GRACE_TTL, Duration::from_secs(600));

    let capped = StreamableSseBuffer::new(Duration::from_secs(9999));
    assert_eq!(capped.grace_ttl(), MAX_STREAMABLE_SSE_GRACE_TTL);

    let buffer = StreamableSseBuffer::with_limits(Duration::from_secs(300), 3, 2, 2);

    // Per-session cap (2): creating 3 streams in sess-a evicts the oldest one.
    let s1 = buffer.create_stream(Some("sess-a".to_string()));
    buffer.mark_completed(&s1);
    let s2 = buffer.create_stream(Some("sess-a".to_string()));
    buffer.mark_completed(&s2);
    let s3 = buffer.create_stream(Some("sess-a".to_string()));
    assert_eq!(buffer.session_stream_count("sess-a"), 2);
    assert!(buffer
        .lookup_for_replay(&s1.stream_id, Some("sess-a"))
        .is_none());
    assert!(buffer
        .lookup_for_replay(&s2.stream_id, Some("sess-a"))
        .is_some());
    assert!(buffer
        .lookup_for_replay(&s3.stream_id, Some("sess-a"))
        .is_some());

    // Global cap (3): adding 2 streams for sess-b evicts oldest globally.
    let b1 = buffer.create_stream(Some("sess-b".to_string()));
    let b2 = buffer.create_stream(Some("sess-b".to_string()));
    assert_eq!(buffer.len(), 3);
    assert!(buffer
        .lookup_for_replay(&b1.stream_id, Some("sess-b"))
        .is_some());
    assert!(buffer
        .lookup_for_replay(&b2.stream_id, Some("sess-b"))
        .is_some());

    // Per-stream event cap (2): oldest intermediate events are evicted while
    // retaining the latest sequence numbers.
    assert_eq!(buffer.push_event(&b2, "message", "one".to_string()), 1);
    assert_eq!(buffer.push_event(&b2, "message", "two".to_string()), 2);
    assert_eq!(buffer.push_event(&b2, "message", "three".to_string()), 3);
    buffer.mark_completed(&b2);

    let replayed = buffer
        .lookup_for_replay(&b2.stream_id, Some("sess-b"))
        .expect("b2 present before TTL");
    assert_eq!(replayed.stream_id, b2.stream_id);

    // Grace TTL expiration removes completed streams cleanly.
    let after_ttl = Instant::now() + Duration::from_secs(301);
    buffer.prune_expired(after_ttl);
    assert!(buffer
        .lookup_for_replay(&b2.stream_id, Some("sess-b"))
        .is_none());
}

#[tokio::test]
async fn streamable_rpc_mid_stream_disconnect_preserves_tool_task_and_replays_via_get_and_post_mcp()
{
    let buffer = Arc::new(StreamableSseBuffer::new(Duration::from_secs(300)));
    let state = AppState::new(
        NodePolicy::default(),
        Some("tok-replay-1".to_string()),
        false,
    )
    .with_sse_buffer(Arc::clone(&buffer));
    let addr = spawn_test_server(state.clone()).await;

    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    let resp = streamable_rpc_sse_response(
        Arc::clone(&buffer),
        None,
        Some(json!(99)),
        Some("sess-replay-1"),
        Duration::from_secs(10),
        async move {
            let _ = done_rx.await;
            Some("{\"jsonrpc\":\"2.0\",\"id\":99,\"result\":{\"replayed\":true}}".to_string())
        },
    );

    // Read only the priming event (`id: <stream_id>:0\n\n`) and drop the body
    // mid-stream before the tool call finishes.
    let mut body = resp.into_body();
    let first_frame = std::future::poll_fn(|cx| std::pin::Pin::new(&mut body).poll_frame(cx))
        .await
        .expect("priming frame present")
        .expect("priming frame ok");
    let first_text =
        String::from_utf8(first_frame.into_data().expect("data frame").to_vec()).expect("utf8");
    let parsed_priming = parse_sse_events(&first_text);
    assert_eq!(parsed_priming.len(), 1);
    let priming_id = parsed_priming[0]
        .0
        .as_deref()
        .expect("priming event id")
        .to_string();
    let (stream_id, priming_seq) = parse_last_event_id(&priming_id).expect("valid priming id");
    assert_eq!(priming_seq, 0);
    drop(body);

    // Complete the tool future AFTER the HTTP stream was dropped: it must not
    // have been aborted.
    done_tx.send(()).expect("signal completion");
    tokio::time::sleep(Duration::from_millis(40)).await;

    let client = reqwest::Client::new();
    let mcp_url = format!("http://{addr}/mcp");

    // Reconnect via GET /mcp with Last-Event-ID and matching Mcp-Session-Id.
    let get_replay = client
        .get(&mcp_url)
        .bearer_auth("tok-replay-1")
        .header(MCP_SESSION_HEADER, "sess-replay-1")
        .header("Last-Event-ID", format!("{stream_id}:0"))
        .send()
        .await
        .expect("GET /mcp replay");
    assert_eq!(get_replay.status(), StatusCode::OK);
    assert_eq!(
        header_str(get_replay.headers(), header::CONTENT_TYPE.as_str()),
        Some("text/event-stream")
    );
    let get_body = get_replay.text().await.expect("GET replay body");
    let get_events = parse_sse_events(&get_body);
    assert_eq!(
        get_events.len(),
        1,
        "expected 1 replayed event: {get_body:?}"
    );
    assert_eq!(
        get_events[0].0.as_deref(),
        Some(format!("{stream_id}:1").as_str())
    );
    assert_eq!(get_events[0].1.as_deref(), Some("message"));
    let payload: Value =
        serde_json::from_str(get_events[0].2.as_deref().unwrap()).expect("replayed JSON");
    assert_eq!(payload["id"], json!(99));
    assert_eq!(payload["result"]["replayed"], json!(true));

    // Reconnect via POST /mcp (empty body) with Last-Event-ID and matching Mcp-Session-Id.
    let post_replay = client
        .post(&mcp_url)
        .bearer_auth("tok-replay-1")
        .header(MCP_SESSION_HEADER, "sess-replay-1")
        .header("Last-Event-ID", format!("{stream_id}:0"))
        .send()
        .await
        .expect("POST /mcp replay");
    assert_eq!(post_replay.status(), StatusCode::OK);
    let post_body = post_replay.text().await.expect("POST replay body");
    let post_events = parse_sse_events(&post_body);
    assert_eq!(post_events.len(), 1);
    assert_eq!(post_events[0].2, get_events[0].2);

    // Reconnect from seq 1 (already received final event): replays nothing and closes cleanly.
    let caught_up = client
        .get(&mcp_url)
        .bearer_auth("tok-replay-1")
        .header(MCP_SESSION_HEADER, "sess-replay-1")
        .header("Last-Event-ID", format!("{stream_id}:1"))
        .send()
        .await
        .expect("GET /mcp caught-up replay");
    assert_eq!(caught_up.status(), StatusCode::OK);
    assert!(caught_up.text().await.expect("empty replay").is_empty());

    // Mismatched Mcp-Session-Id must not replay another session's buffered stream.
    let wrong_session = client
        .get(&mcp_url)
        .bearer_auth("tok-replay-1")
        .header(MCP_SESSION_HEADER, "sess-other")
        .header("Last-Event-ID", format!("{stream_id}:0"))
        .send()
        .await
        .expect("GET /mcp wrong session");
    assert_eq!(wrong_session.status(), StatusCode::NOT_FOUND);

    // Malformed Last-Event-ID returns 400 Bad Request.
    let bad_id = client
        .post(&mcp_url)
        .bearer_auth("tok-replay-1")
        .header(MCP_SESSION_HEADER, "sess-replay-1")
        .header("Last-Event-ID", "not-a-valid-event-id")
        .send()
        .await
        .expect("POST /mcp bad Last-Event-ID");
    assert_eq!(bad_id.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn streamable_sse_grace_buffer_expires_after_ttl_on_reconnect() {
    let dir = TestDir::new();
    let buffer = Arc::new(StreamableSseBuffer::new(Duration::from_millis(40)));
    let state = test_state(dir.path()).with_sse_buffer(buffer);
    let addr = spawn_test_server(state).await;
    let client = reqwest::Client::new();
    let mcp_url = format!("http://{addr}/mcp");

    let call_resp = client
        .post(&mcp_url)
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(MCP_SESSION_HEADER, "sess-ttl-1")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": { "name": "list_dir", "arguments": {} }
        }))
        .send()
        .await
        .expect("POST /mcp tools/call");
    assert_eq!(call_resp.status(), StatusCode::OK);
    let sse_body = call_resp.text().await.expect("SSE body");
    let events = parse_sse_events(&sse_body);
    let (stream_id, _) =
        parse_last_event_id(events[0].0.as_deref().expect("priming id")).expect("stream_id");

    let immediate = client
        .get(&mcp_url)
        .header(MCP_SESSION_HEADER, "sess-ttl-1")
        .header("Last-Event-ID", format!("{stream_id}:0"))
        .send()
        .await
        .expect("immediate replay");
    assert_eq!(immediate.status(), StatusCode::OK);
    assert_eq!(
        parse_sse_events(&immediate.text().await.expect("immediate body")).len(),
        1
    );

    tokio::time::sleep(Duration::from_millis(80)).await;
    let expired = client
        .get(&mcp_url)
        .header(MCP_SESSION_HEADER, "sess-ttl-1")
        .header("Last-Event-ID", format!("{stream_id}:0"))
        .send()
        .await
        .expect("expired replay");
    assert_eq!(expired.status(), StatusCode::NOT_FOUND);
}

#[test]
fn runtime_info_write_and_cleanup_sets_private_permissions_and_leaks_no_secrets() {
    let dir = TestDir::new();
    let runtime_path = dir.path().join("cfg").join(RUNTIME_INFO_FILENAME);
    let info = RuntimeInfo {
        requested_port: 18096,
        bound_port: 18097,
        port_drifted: true,
        host: "127.0.0.1".to_string(),
        pid: std::process::id(),
        started_at_unix_ms: 1_700_000_000_123,
        mcp_url: "http://127.0.0.1:18097/mcp".to_string(),
    };

    write_runtime_info_at(&runtime_path, &info).expect("write runtime.json");
    assert!(runtime_path.is_file());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&runtime_path)
            .expect("runtime.json metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "runtime.json must have 0o600 permissions");
    }

    let raw = fs::read_to_string(&runtime_path).expect("read runtime.json");
    let parsed: RuntimeInfo = serde_json::from_str(&raw).expect("parse runtime.json");
    assert_eq!(parsed, info);
    assert!(!raw.contains("token"));
    assert!(!raw.contains("password"));

    // A mismatched owner must not remove a newer instance's runtime.json.
    remove_runtime_info_if_owned(
        &runtime_path,
        info.pid + 1,
        info.bound_port,
        info.started_at_unix_ms,
    );
    assert!(runtime_path.exists());

    // Matching owner removes runtime.json cleanly.
    remove_runtime_info_if_owned(
        &runtime_path,
        info.pid,
        info.bound_port,
        info.started_at_unix_ms,
    );
    assert!(!runtime_path.exists());
}

#[tokio::test]
async fn start_node_persists_runtime_json_without_secrets_and_removes_on_shutdown() {
    struct EnvRestore(Option<std::ffi::OsString>);
    impl Drop for EnvRestore {
        fn drop(&mut self) {
            match self.0.take() {
                Some(prev) => std::env::set_var("RHM_CONFIG_DIR", prev),
                None => std::env::remove_var("RHM_CONFIG_DIR"),
            }
        }
    }

    let _start_guard = START_NODE_TEST_LOCK.lock().await;
    let dir = TestDir::new();
    let _env_guard = EnvRestore(std::env::var_os("RHM_CONFIG_DIR"));
    std::env::set_var("RHM_CONFIG_DIR", dir.path());

    let secret_token = "tok-super-secret-runtime-check";
    let config = NodeConfig {
        host: "127.0.0.1".to_string(),
        port: 0,
        no_auth: false,
        token: Some(secret_token.to_string()),
        token_file: PathBuf::new(),
        ..NodeConfig::default()
    };
    let handle = start_node(config, None)
        .await
        .expect("start node with runtime.json persistence");
    let bound_port = handle.local_addr().port();

    let runtime_path = default_runtime_info_path();
    assert_eq!(runtime_path, dir.path().join(RUNTIME_INFO_FILENAME));
    assert!(
        runtime_path.is_file(),
        "runtime.json must exist after start_node"
    );

    let raw = fs::read_to_string(&runtime_path).expect("read runtime.json");
    assert!(
        !raw.contains(secret_token),
        "runtime.json must never leak bearer tokens"
    );
    assert!(
        !raw.contains("token"),
        "runtime.json must not contain token fields"
    );
    assert!(
        !raw.contains("password"),
        "runtime.json must not contain password hashes"
    );

    let payload: Value = serde_json::from_str(&raw).expect("valid runtime.json");
    assert_eq!(payload["requested_port"], json!(0));
    assert_eq!(payload["bound_port"], json!(bound_port));
    assert_eq!(payload["port_drifted"], json!(false));
    assert_eq!(payload["host"], json!("127.0.0.1"));
    assert_eq!(payload["pid"], json!(std::process::id()));
    assert!(payload["started_at_unix_ms"]
        .as_u64()
        .is_some_and(|ms| ms > 0));
    assert_eq!(
        payload["mcp_url"],
        json!(format!("http://127.0.0.1:{bound_port}/mcp"))
    );

    handle.shutdown().await.expect("graceful shutdown");
    assert!(
        !runtime_path.exists(),
        "runtime.json must be removed on graceful shutdown"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn web_state_uses_list_run_summaries_and_preserves_polling_shape() {
    let _guard = OrchestratorEnabledGuard::acquire();
    let dir = TestDir::new();
    let state = AppState::new(
        NodePolicy {
            workspace: dir.path.clone(),
            read_only: false,
            allow_shell: true,
            ..NodePolicy::default()
        },
        Some("tok-web-summaries".to_string()),
        false,
    );
    state.bound_port.store(18096, Ordering::Relaxed);

    rhm_core::orchestrator::set_enabled(true).expect("enable orchestrator");
    rhm_core::orchestrator::upsert_api_endpoint(rhm_core::orchestrator::ApiEndpointUpsert {
        id: "web-state-summary-ep".to_string(),
        name: "Closed loopback port".to_string(),
        base_url: "http://127.0.0.1:9/v1".to_string(),
        api_key: None,
        enabled: true,
        discovered_models: None,
        allowed_models: Vec::new(),
        default_model: Some("m1".to_string()),
        role: rhm_core::orchestrator::config::AgentRole::Fast,
    })
    .expect("upsert loopback test endpoint");

    let unique_prompt_marker = "UNIQUE-WEB-STATE-FULL-PROMPT-SECRET";
    let dispatch = rhm_core::orchestrator::global_runtime()
        .handle_dispatch(
            &NodePolicy {
                workspace: dir.path.clone(),
                ..NodePolicy::default()
            },
            &json!({
                "target": "api:web-state-summary-ep",
                "prompt": format!("{} {unique_prompt_marker}", "summary prefix ".repeat(12)),
                "wait": false,
            }),
        )
        .expect("dispatch test run");
    let run_id = dispatch["runs"][0]["run_id"]
        .as_str()
        .expect("dispatch returns a run id")
        .to_string();

    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:18096"));
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer tok-web-summaries"),
    );

    let resp = web_state(
        State(state.clone()),
        headers.clone(),
        Uri::from_static("/api/web/state"),
        Extensions::new(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = to_bytes(resp.into_body(), 512 * 1024)
        .await
        .expect("read web_state body");
    let body_text = String::from_utf8(bytes.to_vec()).expect("utf8 web_state");
    assert!(
        !body_text.contains(unique_prompt_marker),
        "web_state polling payload must not leak full prompt text"
    );
    let body: Value = serde_json::from_str(&body_text).expect("json web_state");
    let run_entry = body["recent_runs"]
        .as_array()
        .expect("recent_runs array")
        .iter()
        .find(|entry| entry["run_id"].as_str() == Some(run_id.as_str()))
        .expect("dispatched run must appear in web_state.recent_runs");

    assert!(run_entry.get("prompt").is_none());
    assert!(run_entry.get("full_output").is_none());
    assert!(run_entry.get("actions_total").is_none());
    assert!(run_entry.get("actions_tail").is_none());
    assert!(run_entry["prompt_summary"].is_string());
    assert!(run_entry["action_count"].is_u64());
    assert!(run_entry["actions"].is_array());

    // On-demand detail endpoint still returns full prompt & detail fields.
    let detail_resp = web_run_detail(
        State(state),
        AxumPath(run_id.clone()),
        headers,
        Uri::from_static("/api/web/runs/id"),
        Extensions::new(),
    )
    .await;
    assert_eq!(detail_resp.status(), StatusCode::OK);
    let detail_bytes = to_bytes(detail_resp.into_body(), 512 * 1024)
        .await
        .expect("read detail body");
    let detail: Value = serde_json::from_slice(&detail_bytes).expect("json detail");
    assert!(detail["prompt"]
        .as_str()
        .is_some_and(|p| p.contains(unique_prompt_marker)));

    rhm_core::orchestrator::delete_api_endpoint("web-state-summary-ep")
        .expect("remove loopback test endpoint");
}

#[tokio::test]
async fn web_control_enforces_orchestrator_allowlist_and_remote_control_lock() {
    struct RemoteControlRestore(bool);
    impl Drop for RemoteControlRestore {
        fn drop(&mut self) {
            let mut rt = node_tools::node_state()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            rt.remote_control = self.0;
        }
    }

    let _start_guard = START_NODE_TEST_LOCK.lock().await;
    let _orch_guard = OrchestratorEnabledGuard::acquire();
    let prev_remote_control = {
        let mut rt = node_tools::node_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let prev = rt.remote_control;
        rt.remote_control = true;
        prev
    };
    let _rc_restore = RemoteControlRestore(prev_remote_control);

    let dir = TestDir::new();
    let state = test_state(dir.path());

    // Nonexistent ops removed from allowlist must be 403 Forbidden from Web.
    for dead_op in ["cancel_run", "clear_runs", "get_run", "worktree_list"] {
        let resp = dispatch_control_action(
            &state,
            json!({ "action": "orchestrator", "op": dead_op }),
            ControlOrigin::Web,
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "nonexistent op '{dead_op}' must be forbidden from Web"
        );
    }

    // `subaction` fallback is removed: omitting `op` defaults to `status` (does not toggle enabled).
    let before_enabled = rhm_core::orchestrator::is_enabled();
    let resp = dispatch_control_action(
        &state,
        json!({
            "action": "orchestrator",
            "subaction": "set_enabled",
            "enabled": !before_enabled
        }),
        ControlOrigin::Web,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        rhm_core::orchestrator::is_enabled(),
        before_enabled,
        "subaction must not trigger set_enabled when op is omitted"
    );

    // Valid ops in the corrected allowlist work when remote_control is true.
    for ok_op in ["status", "list", "tasks", "clear_finished_runs"] {
        let resp = dispatch_control_action(
            &state,
            json!({ "action": "orchestrator", "op": ok_op }),
            ControlOrigin::Web,
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "op '{ok_op}' should succeed when remote_control=true"
        );
    }

    // Disable remote_control: Web mutating ops + language/clear_logs/check_update must be 403.
    {
        let mut rt = node_tools::node_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        rt.remote_control = false;
    }

    for blocked_op in [
        "set_enabled",
        "scan",
        "update_settings",
        "set_settings",
        "update_harness",
        "cancel",
        "clear_finished",
        "clear_finished_runs",
        "mark_runs_seen",
        "worktree_cleanup",
    ] {
        let resp = dispatch_control_action(
            &state,
            json!({ "action": "orchestrator", "op": blocked_op }),
            ControlOrigin::Web,
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "mutating orchestrator op '{blocked_op}' must be 403 when remote_control=false"
        );
    }

    // Read-only orchestrator ops stay allowed from Web even when remote_control=false.
    for readonly_op in ["status", "get", "list", "tasks", "list_runs"] {
        let resp = dispatch_control_action(
            &state,
            json!({ "action": "orchestrator", "op": readonly_op }),
            ControlOrigin::Web,
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "read-only op '{readonly_op}' should stay allowed when remote_control=false"
        );
    }
    // `worktree_diff` passes the gate and hits parameter validation (400, not 403).
    let diff_resp = dispatch_control_action(
        &state,
        json!({ "action": "orchestrator", "op": "worktree_diff" }),
        ControlOrigin::Web,
    )
    .await;
    assert_eq!(diff_resp.status(), StatusCode::BAD_REQUEST);

    for blocked_action in [
        json!({ "action": "language", "language": "ru" }),
        json!({ "action": "clear_logs" }),
        json!({ "action": "check_update" }),
    ] {
        let resp =
            dispatch_control_action(&state, blocked_action.clone(), ControlOrigin::Web).await;
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "Web action {blocked_action} must be 403 when remote_control=false"
        );
    }

    // Local loopback control still succeeds even when remote_control=false.
    let local_lang = dispatch_control_action(
        &state,
        json!({ "action": "language", "language": "en" }),
        ControlOrigin::Local,
    )
    .await;
    assert_eq!(local_lang.status(), StatusCode::OK);
}

#[tokio::test]
async fn worktree_cleanup_is_blocked_in_read_only_mode() {
    let dir = TestDir::new();
    let state = AppState::new(
        NodePolicy {
            workspace: dir.path().to_path_buf(),
            read_only: true,
            ..NodePolicy::default()
        },
        None,
        true,
    );
    let err = handle_local_orchestrator_control(
        &state,
        &json!({ "action": "orchestrator", "op": "worktree_cleanup", "prune_orphans": true }),
    )
    .await
    .expect_err("worktree_cleanup must fail in read-only mode");
    assert!(
        err.contains("read-only"),
        "expected read-only error, got: {err}"
    );
}
