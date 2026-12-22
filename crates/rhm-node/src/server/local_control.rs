//! Local loopback control plane (`/local/control`) and shared control action
//! dispatcher used by both the CLI/TUI and authenticated Web UI endpoints.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::State;
use axum::http::{header, Extensions, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use rhm_core::node_tools;
use serde_json::{json, Value};
use uuid::Uuid;

use super::auth::{is_direct_loopback_request, peer_addr_from_extensions};
use super::{lock_lang, lock_policy, lock_recent_logs, AppState};

fn slugify_orchestrator_id(raw: &str, fallback: &str, existing: &[&str]) -> String {
    let mut base = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            base.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !base.is_empty() {
            base.push('-');
            prev_dash = true;
        }
    }
    let base = base.trim_matches('-');
    let root = if base.is_empty() { fallback } else { base };
    if !existing.contains(&root) {
        return root.to_string();
    }
    for n in 2..1000 {
        let candidate = format!("{root}-{n}");
        if !existing.iter().any(|&e| e == candidate) {
            return candidate;
        }
    }
    format!("{root}-{}", Uuid::new_v4().simple())
}

fn parse_opt_str_field(args: &Value, key: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .map(|s| Some(s.to_string()))
            .ok_or_else(|| format!("'{key}' must be a string")),
    }
}

fn parse_opt_bool_field(args: &Value, key: &str) -> Result<Option<bool>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_bool()
            .map(Some)
            .ok_or_else(|| format!("'{key}' must be a boolean")),
    }
}

fn parse_opt_str_vec_field(args: &Value, key: &str) -> Result<Option<Vec<String>>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let arr = v
                .as_array()
                .ok_or_else(|| format!("'{key}' must be an array of strings"))?;
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item
                    .as_str()
                    .ok_or_else(|| format!("'{key}' entries must be strings"))?;
                out.push(s.to_string());
            }
            Ok(Some(out))
        }
    }
}

fn parse_opt_role_field(
    args: &Value,
    key: &str,
) -> Result<Option<rhm_core::orchestrator::config::AgentRole>, String> {
    use rhm_core::orchestrator::config::AgentRole;
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let raw = v
                .as_str()
                .ok_or_else(|| format!("'{key}' must be a string"))?
                .trim()
                .to_ascii_lowercase();
            match raw.as_str() {
                "fast" => Ok(Some(AgentRole::Fast)),
                "coding" => Ok(Some(AgentRole::Coding)),
                "review" => Ok(Some(AgentRole::Review)),
                "reasoning" => Ok(Some(AgentRole::Reasoning)),
                other => Err(format!(
                    "invalid '{key}' value '{other}'; expected fast, coding, review, or reasoning"
                )),
            }
        }
    }
}

fn parse_opt_string_map_field(
    args: &Value,
    key: &str,
) -> Result<Option<BTreeMap<String, String>>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let obj = v
                .as_object()
                .ok_or_else(|| format!("'{key}' must be a JSON object of string values"))?;
            let mut out = BTreeMap::new();
            for (k, val) in obj {
                let s = val
                    .as_str()
                    .ok_or_else(|| format!("'{key}.{k}' must be a string"))?;
                out.insert(k.clone(), s.to_string());
            }
            Ok(Some(out))
        }
    }
}

pub(super) async fn handle_local_orchestrator_control(
    state: &AppState,
    args: &Value,
) -> Result<Value, String> {
    let op = args
        .get("op")
        .and_then(Value::as_str)
        .unwrap_or("status")
        .trim()
        .to_ascii_lowercase();

    match op.as_str() {
        "get" => {
            let snap = rhm_core::orchestrator::snapshot();
            serde_json::to_value(&snap)
                .map_err(|err| format!("failed to serialize orchestrator snapshot: {err}"))
        }
        "status" => {
            let policy = lock_policy(&state.policy).clone();
            rhm_core::orchestrator::tool_orchestrator_status(&policy, &json!({}))
        }
        "set_enabled" => {
            let enabled = args
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or_else(|| "missing boolean 'enabled' field".to_string())?;
            let snap = rhm_core::orchestrator::set_enabled(enabled)?;
            state.notify_tools_list_changed();
            Ok(json!({
                "enabled": snap.enabled,
                "state_revision": snap.state_revision,
                "message": format!(
                    "Orchestrator mode {}",
                    if snap.enabled { "enabled" } else { "disabled" }
                ),
                "snapshot": snap,
            }))
        }
        "set_settings" | "update_settings" | "set_max_parallel" | "parallel" => {
            let max_parallel = match args
                .get("max_parallel_runs")
                .or_else(|| args.get("max_parallel"))
            {
                None => None,
                Some(v) => {
                    let n = v.as_u64().ok_or_else(|| {
                        "missing positive integer 'max_parallel_runs' field".to_string()
                    })?;
                    if n == 0 {
                        return Err("'max_parallel_runs' must be at least 1".to_string());
                    }
                    let n = usize::try_from(n)
                        .map_err(|_| "'max_parallel_runs' is out of range".to_string())?;
                    Some(n)
                }
            };
            let default_timeout_sec = match args.get("default_timeout_sec") {
                None => None,
                Some(v) => Some(v.as_u64().ok_or_else(|| {
                    "'default_timeout_sec' must be a non-negative integer".to_string()
                })?),
            };
            let idle_timeout_sec = match args.get("idle_timeout_sec") {
                None => None,
                Some(v) => Some(v.as_u64().ok_or_else(|| {
                    "'idle_timeout_sec' must be a non-negative integer".to_string()
                })?),
            };
            let custom_instructions = match args.get("custom_instructions") {
                None => None,
                Some(Value::Null) => Some(None),
                Some(v) => Some(Some(
                    v.as_str()
                        .ok_or_else(|| "'custom_instructions' must be a string or null".to_string())?
                        .to_string(),
                )),
            };
            let enforcement_mode = match args.get("enforcement_mode") {
                None => None,
                Some(v) => {
                    let raw = v.as_str().ok_or_else(|| {
                        "'enforcement_mode' must be a string ('advisory' or 'lease')".to_string()
                    })?;
                    let parsed =
                        rhm_core::orchestrator::config::EnforcementMode::parse(raw).ok_or_else(
                            || {
                                format!(
                                    "invalid 'enforcement_mode' value '{raw}'; expected 'advisory' or 'lease'"
                                )
                            },
                        )?;
                    Some(parsed)
                }
            };
            if max_parallel.is_none()
                && default_timeout_sec.is_none()
                && idle_timeout_sec.is_none()
                && custom_instructions.is_none()
                && enforcement_mode.is_none()
            {
                return Err(
                    "missing settings field: provide 'max_parallel_runs', 'default_timeout_sec', 'idle_timeout_sec', 'custom_instructions', or 'enforcement_mode'"
                        .to_string(),
                );
            }
            let snap = rhm_core::orchestrator::update_settings(
                max_parallel,
                default_timeout_sec,
                idle_timeout_sec,
                custom_instructions,
                enforcement_mode,
            )?;
            state.notify_tools_list_changed();
            Ok(json!({
                "max_parallel_runs": snap.max_parallel_runs,
                "default_timeout_sec": snap.default_timeout_sec,
                "idle_timeout_sec": snap.idle_timeout_sec,
                "enforcement_mode": snap.enforcement_mode,
                "state_revision": snap.state_revision,
                "message": format!(
                    "Orchestrator settings updated (max_parallel_runs={}, default_timeout_sec={}, idle_timeout_sec={}, enforcement_mode={})",
                    snap.max_parallel_runs, snap.default_timeout_sec, snap.idle_timeout_sec, snap.enforcement_mode.as_str()
                ),
                "snapshot": snap,
            }))
        }
        "update_harness" => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "missing non-empty 'id' field".to_string())?;
            let mut patch: rhm_core::orchestrator::HarnessUpdate =
                serde_json::from_value(args.clone())
                    .map_err(|err| format!("invalid harness update fields: {err}"))?;
            if matches!(args.get("default_model"), Some(Value::Null)) {
                patch.default_model = Some(None);
            }
            let snap = rhm_core::orchestrator::update_harness(id, patch)?;
            state.notify_tools_list_changed();
            let updated = snap.cli_harnesses.iter().find(|h| h.id == id);
            let status_label = updated
                .map(|h| if h.enabled { "enabled" } else { "disabled" })
                .unwrap_or("updated");
            Ok(json!({
                "id": id,
                "enabled": updated.map(|h| h.enabled),
                "harness": updated,
                "state_revision": snap.state_revision,
                "message": format!("Orchestrator harness '{id}' {status_label}"),
                "snapshot": snap,
            }))
        }
        "add_custom_harness" => {
            use rhm_core::orchestrator::config::{AgentRole, CliHarnessConfig, CliHarnessKind};
            let command = parse_opt_str_field(args, "command")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "missing non-empty 'command' field".to_string())?;
            let raw_name = parse_opt_str_field(args, "name")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let current = rhm_core::orchestrator::snapshot();
            let id = match parse_opt_str_field(args, "id")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
            {
                Some(explicit_id) => explicit_id,
                None => {
                    let existing_ids: Vec<&str> = current
                        .cli_harnesses
                        .iter()
                        .map(|h| h.id.as_str())
                        .collect();
                    let seed = raw_name.as_deref().unwrap_or(command.as_str());
                    slugify_orchestrator_id(seed, "custom-cli", &existing_ids)
                }
            };
            let name = raw_name.unwrap_or_else(|| id.clone());
            let args_template = parse_opt_str_vec_field(args, "args_template")?.unwrap_or_default();
            let role = parse_opt_role_field(args, "role")?.unwrap_or(AgentRole::Coding);
            let allowed_models: Vec<String> = if args.get("allowed_models").is_some() {
                parse_opt_str_vec_field(args, "allowed_models")?.unwrap_or_default()
            } else {
                parse_opt_str_vec_field(args, "models")?.unwrap_or_default()
            }
            .into_iter()
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
            .collect();
            let default_model = if args.get("default_model").is_some() {
                parse_opt_str_field(args, "default_model")?
                    .map(|m| m.trim().to_string())
                    .filter(|m| !m.is_empty())
            } else {
                allowed_models.first().cloned()
            };
            let prompt_via_stdin = parse_opt_bool_field(args, "prompt_via_stdin")?.unwrap_or(false);
            let mutates_workspace =
                parse_opt_bool_field(args, "mutates_workspace")?.unwrap_or(true);
            let enabled = parse_opt_bool_field(args, "enabled")?.unwrap_or(true);

            let cfg = CliHarnessConfig {
                id: id.clone(),
                name,
                kind: CliHarnessKind::Custom,
                enabled,
                command,
                version: None,
                detected: true,
                is_custom: true,
                source: rhm_core::orchestrator::config::HarnessSource::Custom,
                args_template,
                prompt_via_stdin,
                providers: Vec::new(),
                discovered_models: allowed_models.clone(),
                models_updated_at_unix_ms: None,
                allowed_models,
                default_model,
                role,
                mutates_workspace,
                blocked_patterns: Vec::new(),
            };
            let snap = rhm_core::orchestrator::add_custom_harness(cfg)?;
            state.notify_tools_list_changed();
            Ok(json!({
                "id": id,
                "state_revision": snap.state_revision,
                "snapshot": snap,
                "message": format!("Added custom CLI harness '{id}'"),
            }))
        }
        "remove_custom_harness" | "delete_custom_harness" => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "missing non-empty 'id' field".to_string())?;
            let snap = rhm_core::orchestrator::delete_custom_harness(id)?;
            state.notify_tools_list_changed();
            Ok(json!({
                "id": id,
                "state_revision": snap.state_revision,
                "snapshot": snap,
                "message": format!("Removed custom CLI harness '{id}'"),
            }))
        }
        "upsert_api_endpoint" => {
            use rhm_core::orchestrator::config::AgentRole;
            use rhm_core::orchestrator::ApiEndpointUpsert;

            let current = rhm_core::orchestrator::snapshot();
            let raw_name = parse_opt_str_field(args, "name")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let raw_base_url = parse_opt_str_field(args, "base_url")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let resolved_id = match parse_opt_str_field(args, "id")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
            {
                Some(explicit_id) => explicit_id,
                None => {
                    let existing_ids: Vec<&str> = current
                        .api_endpoints
                        .iter()
                        .map(|e| e.id.as_str())
                        .collect();
                    let seed = raw_name
                        .as_deref()
                        .or(raw_base_url.as_deref())
                        .unwrap_or("api-endpoint");
                    slugify_orchestrator_id(seed, "api-endpoint", &existing_ids)
                }
            };
            let existing = current
                .api_endpoints
                .iter()
                .find(|e| e.id == resolved_id);

            let name = raw_name
                .or_else(|| existing.map(|e| e.name.clone()))
                .unwrap_or_else(|| resolved_id.clone());
            let base_url = raw_base_url
                .or_else(|| existing.map(|e| e.base_url.clone()))
                .ok_or_else(|| "missing non-empty 'base_url' field".to_string())?;
            let api_key = parse_opt_str_field(args, "api_key")?;
            let enabled = parse_opt_bool_field(args, "enabled")?
                .or_else(|| existing.map(|e| e.enabled))
                .unwrap_or(true);
            let role = parse_opt_role_field(args, "role")?
                .or_else(|| existing.map(|e| e.role))
                .unwrap_or(AgentRole::Coding);
            let discovered_models = parse_opt_str_vec_field(args, "discovered_models")?.map(|v| {
                v.into_iter()
                    .map(|m| m.trim().to_string())
                    .filter(|m| !m.is_empty())
                    .collect()
            });
            let allowed_models = parse_opt_str_vec_field(args, "allowed_models")?
                .or_else(|| existing.map(|e| e.allowed_models.clone()))
                .unwrap_or_default();
            let default_model = if args.get("default_model").is_some() {
                parse_opt_str_field(args, "default_model")?
                    .map(|m| m.trim().to_string())
                    .filter(|m| !m.is_empty())
            } else {
                existing.and_then(|e| e.default_model.clone())
            };
            let extra_headers = parse_opt_string_map_field(args, "extra_headers")?;

            let mut snap = rhm_core::orchestrator::upsert_api_endpoint(ApiEndpointUpsert {
                id: resolved_id.clone(),
                name,
                base_url,
                api_key,
                enabled,
                discovered_models,
                allowed_models,
                default_model,
                role,
            })?;
            if let Some(headers) = extra_headers {
                snap = rhm_core::orchestrator::set_api_endpoint_extra_headers(
                    &resolved_id,
                    headers,
                )?;
            }
            state.notify_tools_list_changed();
            Ok(json!({
                "id": resolved_id,
                "state_revision": snap.state_revision,
                "snapshot": snap,
                "message": format!("Saved API endpoint '{resolved_id}'"),
            }))
        }
        "remove_api_endpoint" | "delete_api_endpoint" => {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "missing non-empty 'id' field".to_string())?;
            let snap = rhm_core::orchestrator::delete_api_endpoint(id)?;
            state.notify_tools_list_changed();
            Ok(json!({
                "id": id,
                "state_revision": snap.state_revision,
                "snapshot": snap,
                "message": format!("Removed API endpoint '{id}'"),
            }))
        }
        "test_api_endpoint" => {
            let id = parse_opt_str_field(args, "id")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let base_url = parse_opt_str_field(args, "base_url")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let api_key = parse_opt_str_field(args, "api_key")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            if id.is_none() && base_url.is_none() {
                return Err("missing non-empty 'id' or 'base_url' field".to_string());
            }
            let id_for_task = id.clone();
            let (latency_ms, model_count) = tokio::task::spawn_blocking(move || {
                if let Some(ep_id) = id_for_task.as_deref() {
                    rhm_core::orchestrator::test_api_endpoint(ep_id)
                } else {
                    rhm_core::orchestrator::discovery::test_api_endpoint(
                        base_url.as_deref().unwrap_or(""),
                        api_key.as_deref(),
                    )
                }
            })
            .await
            .map_err(|err| format!("orchestrator endpoint test task failed: {err}"))??;
            let snap = rhm_core::orchestrator::snapshot();
            let label = id.as_deref().unwrap_or("endpoint");
            Ok(json!({
                "ok": true,
                "id": id,
                "latency_ms": latency_ms,
                "model_count": model_count,
                "models": model_count,
                "snapshot": snap,
                "message": format!("API endpoint '{label}' OK ({latency_ms}ms, {model_count} models)"),
            }))
        }
        "fetch_endpoint_models" => {
            let id = parse_opt_str_field(args, "id")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let base_url = parse_opt_str_field(args, "base_url")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let api_key = parse_opt_str_field(args, "api_key")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            if id.is_none() && base_url.is_none() {
                return Err("missing non-empty 'base_url' or 'id' field".to_string());
            }
            let models = tokio::task::spawn_blocking(move || {
                if let Some(ep_id) = id.as_deref() {
                    if base_url.is_none() || api_key.is_none() {
                        rhm_core::orchestrator::fetch_endpoint_models(ep_id)
                    } else {
                        rhm_core::orchestrator::discovery::fetch_endpoint_models(
                            base_url.as_deref().unwrap_or(""),
                            api_key.as_deref(),
                        )
                    }
                } else {
                    rhm_core::orchestrator::discovery::fetch_endpoint_models(
                        base_url.as_deref().unwrap_or(""),
                        api_key.as_deref(),
                    )
                }
            })
            .await
            .map_err(|err| format!("orchestrator fetch models task failed: {err}"))??;
            let count = models.len();
            Ok(json!({
                "models": models,
                "count": count,
                "message": format!("Fetched {count} model(s)"),
            }))
        }
        "clear_finished" | "clear_finished_runs" => {
            let cleared = rhm_core::orchestrator::clear_finished_runs();
            let runs = rhm_core::orchestrator::list_runs(64, None);
            Ok(json!({
                "cleared": cleared,
                "runs": runs,
                "message": format!("Cleared {cleared} finished subagent run(s)"),
            }))
        }
        "scan" => {
            let snap = tokio::task::spawn_blocking(rhm_core::orchestrator::scan_harnesses)
                .await
                .map_err(|err| format!("orchestrator scan task failed: {err}"))??;
            state.notify_tools_list_changed();
            let detected = snap.cli_harnesses.iter().filter(|h| h.detected).count();
            Ok(json!({
                "state_revision": snap.state_revision,
                "cli_harnesses": snap.cli_harnesses,
                "api_endpoints": snap.api_endpoints,
                "message": format!("Scanned orchestrator harnesses ({detected} detected)"),
                "snapshot": snap,
            }))
        }
        "list" => {
            let snap = rhm_core::orchestrator::snapshot();
            Ok(json!({
                "enabled": snap.enabled,
                "state_revision": snap.state_revision,
                "cli_harnesses": snap.cli_harnesses,
                "api_endpoints": snap.api_endpoints,
            }))
        }
        "tasks" | "list_runs" => {
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(20)
                .clamp(1, 64) as usize;
            let batch_id = args
                .get("batch_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let runs = rhm_core::orchestrator::list_runs(limit, batch_id);
            Ok(json!({
                "count": runs.len(),
                "runs": runs,
            }))
        }
        "reload_manifests" => {
            let report = tokio::task::spawn_blocking(rhm_core::orchestrator::reload_manifests)
                .await
                .map_err(|err| format!("orchestrator reload_manifests task failed: {err}"))??;
            state.notify_tools_list_changed();
            let snap = rhm_core::orchestrator::snapshot();
            Ok(json!({
                "ok": true,
                "report": report,
                "orchestrator": snap,
            }))
        }
        "mark_runs_seen" => {
            let run_ids = parse_opt_str_vec_field(args, "run_ids")?.unwrap_or_default();
            let count = rhm_core::orchestrator::mark_runs_seen(&run_ids);
            Ok(json!({
                "ok": true,
                "marked": count,
            }))
        }
        "worktree_diff" => {
            let job_id = args
                .get("job_id")
                .or_else(|| args.get("run_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "missing non-empty 'job_id' field".to_string())?
                .to_string();
            let max_chars = args
                .get("max_chars")
                .and_then(Value::as_u64)
                .map(|n| (n as usize).clamp(256, 256_000))
                .unwrap_or(32_000);
            let mut val = tokio::task::spawn_blocking(move || {
                rhm_core::orchestrator::worktree_diff(&job_id, max_chars)
            })
            .await
            .map_err(|err| format!("orchestrator worktree_diff task failed: {err}"))??;
            if let Some(map) = val.as_object_mut() {
                map.insert("ok".to_string(), json!(true));
                Ok(val)
            } else {
                Ok(json!({
                    "ok": true,
                    "diff": val,
                }))
            }
        }
        "worktree_cleanup" => {
            let job_id = parse_opt_str_field(args, "job_id")?
                .or(parse_opt_str_field(args, "run_id")?)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let prune_orphans = parse_opt_bool_field(args, "prune_orphans")?.unwrap_or(false);
            let repo_root = {
                let ws = lock_policy(&state.policy).workspace.clone();
                if ws.as_os_str().is_empty() {
                    None
                } else {
                    Some(ws)
                }
            };
            let res = tokio::task::spawn_blocking(move || {
                rhm_core::orchestrator::worktree_cleanup(
                    job_id.as_deref(),
                    repo_root.as_deref(),
                    prune_orphans,
                )
            })
            .await
            .map_err(|err| format!("orchestrator worktree_cleanup task failed: {err}"))??;
            Ok(json!({
                "ok": true,
                "result": res,
            }))
        }
        "cancel" => {
            let run_id = args
                .get("run_id")
                .or_else(|| args.get("task_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "missing 'run_id' (or 'task_id')".to_string())?;
            let run = rhm_core::orchestrator::cancel_run(run_id)?;
            Ok(json!({
                "ok": true,
                "run": run,
                "message": format!("Cancelled orchestrator run {run_id}"),
            }))
        }
        other => Err(format!(
            "unknown orchestrator op '{other}'; expected get, status, set_enabled, set_settings, update_settings, update_harness, add_custom_harness, remove_custom_harness, upsert_api_endpoint, remove_api_endpoint, test_api_endpoint, fetch_endpoint_models, scan, list, tasks, list_runs, cancel, clear_finished, reload_manifests, mark_runs_seen, worktree_diff, or worktree_cleanup"
        )),
    }
}

async fn handle_two_factor_control(state: &AppState, args: &Value) -> Result<Value, String> {
    let op = args
        .get("op")
        .and_then(Value::as_str)
        .unwrap_or("status")
        .trim()
        .to_ascii_lowercase();

    match op.as_str() {
        "status" => Ok(json!({
            "enabled": state.password_store.is_enabled(),
        })),
        "set" => {
            let password = args
                .get("password")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing string 'password' field".to_string())?
                .to_string();
            let store = Arc::clone(&state.password_store);
            tokio::task::spawn_blocking(move || store.set_password(&password))
                .await
                .map_err(|err| format!("password update task failed: {err}"))??;
            state.invalidate_two_factor_cache();
            state.web_sessions.clear_all();
            Ok(json!({
                "enabled": true,
                "message": "2FA password enabled; active web sessions cleared",
            }))
        }
        "clear" => {
            let store = Arc::clone(&state.password_store);
            tokio::task::spawn_blocking(move || store.clear_password())
                .await
                .map_err(|err| format!("password clear task failed: {err}"))??;
            state.invalidate_two_factor_cache();
            state.web_sessions.clear_all();
            Ok(json!({
                "enabled": false,
                "message": "2FA password disabled; active web sessions cleared",
            }))
        }
        other => Err(format!(
            "unknown two_factor op '{other}'; expected status, set, or clear"
        )),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ControlOrigin {
    Local,
    Web,
}

fn web_forbidden_response(msg: &str) -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({ "ok": false, "error": msg })),
    )
        .into_response()
}

pub(super) async fn dispatch_control_action(
    state: &AppState,
    mut args: Value,
    origin: ControlOrigin,
) -> Response {
    match args.get("action").and_then(Value::as_str) {
        Some("orchestrator") => {
            if origin == ControlOrigin::Web {
                let op = args
                    .get("op")
                    .or_else(|| args.get("subaction"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                let allowed_op = matches!(
                    op,
                    "get"
                        | "scan"
                        | "set_enabled"
                        | "update_settings"
                        | "list_runs"
                        | "get_run"
                        | "cancel_run"
                        | "clear_runs"
                        | "worktree_list"
                        | "worktree_diff"
                        | "worktree_cleanup"
                        | "update_harness"
                );
                let update_harness_fields_ok = if op == "update_harness" {
                    args.as_object().is_some_and(|obj| {
                        obj.keys().all(|k| {
                            matches!(
                                k.as_str(),
                                "action"
                                    | "op"
                                    | "subaction"
                                    | "id"
                                    | "enabled"
                                    | "default_model"
                                    | "allowed_models"
                                    | "role"
                                    | "providers"
                                    | "mutates_workspace"
                                    | "_origin"
                            )
                        })
                    })
                } else {
                    true
                };
                if !allowed_op || !update_harness_fields_ok {
                    return web_forbidden_response(
                        "privileged orchestrator mutation requires local loopback control",
                    );
                }
            }
            match handle_local_orchestrator_control(state, &args).await {
                Ok(val) => {
                    (StatusCode::OK, Json(json!({ "ok": true, "result": val }))).into_response()
                }
                Err(err) => (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": err })),
                )
                    .into_response(),
            }
        }
        Some("gui_agent") => {
            let res = tokio::task::spawn_blocking(move || {
                rhm_core::gui_agent::handle_control_action(&args)
            })
            .await
            .map_err(|e| format!("gui_agent control task failed: {e}"))
            .and_then(|r| r);
            match res {
                Ok(val) => {
                    (StatusCode::OK, Json(json!({ "ok": true, "result": val }))).into_response()
                }
                Err(err) => (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": err })),
                )
                    .into_response(),
            }
        }
        Some("two_factor") => {
            if origin == ControlOrigin::Web {
                let op = args
                    .get("op")
                    .and_then(Value::as_str)
                    .unwrap_or("status")
                    .trim();
                if op != "status" {
                    return web_forbidden_response(
                        "two_factor mutation requires local loopback control",
                    );
                }
            }
            match handle_two_factor_control(state, &args).await {
                Ok(val) => {
                    (StatusCode::OK, Json(json!({ "ok": true, "result": val }))).into_response()
                }
                Err(err) => (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": err })),
                )
                    .into_response(),
            }
        }
        Some("language") => {
            let lang = args
                .get("language")
                .or_else(|| args.get("lang"))
                .and_then(Value::as_str)
                .unwrap_or("en");
            let normalized = crate::landing::normalize_lang(lang);
            *lock_lang(&state.landing_lang) = normalized.to_string();
            (
                StatusCode::OK,
                Json(json!({ "ok": true, "result": { "language": normalized } })),
            )
                .into_response()
        }
        Some("clear_logs") => {
            lock_recent_logs(&state.recent_logs).clear();
            (
                StatusCode::OK,
                Json(json!({ "ok": true, "result": { "cleared": true } })),
            )
                .into_response()
        }
        Some("start_update") => {
            if origin == ControlOrigin::Web {
                return web_forbidden_response(
                    "binary update installation requires local loopback control",
                );
            }
            let policy = lock_policy(&state.policy).clone();
            match rhm_core::updater::start_update_download(&policy) {
                Ok(snap) => {
                    (StatusCode::OK, Json(json!({ "ok": true, "update": snap }))).into_response()
                }
                Err(err) => (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": err })),
                )
                    .into_response(),
            }
        }
        Some("restart_to_update") => {
            if origin == ControlOrigin::Web {
                return web_forbidden_response(
                    "restarting for update requires local loopback control",
                );
            }
            if lock_policy(&state.policy).read_only {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": "updates are blocked in read-only mode" })),
                )
                    .into_response();
            }
            match rhm_core::updater::trigger_restart_to_update() {
                Ok(snap) => {
                    (StatusCode::OK, Json(json!({ "ok": true, "update": snap }))).into_response()
                }
                Err(err) => (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": err })),
                )
                    .into_response(),
            }
        }
        Some("check_update") => {
            let snap = rhm_core::updater::trigger_update_check();
            (StatusCode::OK, Json(json!({ "ok": true, "update": snap }))).into_response()
        }
        _ => {
            let origin_str = match origin {
                ControlOrigin::Local => "local",
                ControlOrigin::Web => "web",
            };
            if let Some(obj) = args.as_object_mut() {
                obj.insert("_origin".to_string(), json!(origin_str));
            }
            match node_tools::node_control(&state.policy, &args) {
                Ok(val) => {
                    (StatusCode::OK, Json(json!({ "ok": true, "result": val }))).into_response()
                }
                Err(err) => (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "ok": false, "error": err })),
                )
                    .into_response(),
            }
        }
    }
}

pub(super) async fn local_control(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: Extensions,
    Json(args): Json<Value>,
) -> Response {
    // `/local/control` is the CLI/TUI control plane: it must arrive over a
    // direct loopback connection (peer socket AND loopback Host, no proxy
    // headers) and must never originate from a browser page (any `Origin`
    // header disqualifies the request). 2FA is deliberately not enforced
    // here; local callers authenticate with the node bearer token only.
    let peer_is_loopback =
        peer_addr_from_extensions(&extensions).is_some_and(|addr| addr.ip().is_loopback());
    if !peer_is_loopback
        || headers.get(header::ORIGIN).is_some()
        || !is_direct_loopback_request(&headers)
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "ok": false,
                "error": "local control requires direct loopback access"
            })),
        )
            .into_response();
    }
    dispatch_control_action(&state, args, ControlOrigin::Local).await
}
