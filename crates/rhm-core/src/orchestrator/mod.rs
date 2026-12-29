//! Orchestrator Mode runtime, public facade for `rhm-node` & `rhm-desktop`,
//! and MCP tool definitions/handlers (`orchestrator_config`, `orchestrator_status`,
//! `orchestrator_dispatch`, `orchestrator_jobs`).

pub mod config;
pub mod discovery;
pub mod harness_docs;
pub mod leases;
pub mod manifests;
pub mod runner_cli;
pub mod runner_http;
pub mod runs;
pub mod session_store;
pub mod worktree;

pub use config::{EnforcementMode, HarnessSource};
pub use leases::{LeaseManager, WriteLease};
pub use manifests::{CliManifest, ManifestApplyReport};
pub use runs::AgentState;
pub use worktree::{WorktreeCleanupReport, WorktreeHandle, WorktreeSummary};

use std::collections::BTreeMap;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::thread;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::node_tools;
use crate::orchestrator::config::{
    default_orchestrator_config_path, load_config_from, now_unix_ms, save_config_to,
    validate_endpoint_url, AgentRole, ApiEndpointConfig, CliHarnessConfig, CliHarnessKind,
    OrchestratorConfig, SanitizedOrchestratorSnapshot, DEFAULT_MODEL_CACHE_TTL_MS,
    MAX_PARALLEL_RUNS_CAP, MAX_TIMEOUT_SEC_CAP, MIN_TIMEOUT_SEC,
};
use crate::orchestrator::discovery::merge_discovered_harnesses;
use crate::orchestrator::leases::{MAX_LEASE_TTL_SEC, MIN_LEASE_TTL_SEC};
use crate::orchestrator::runner_cli::{run_cli, CliRunRequest};
use crate::orchestrator::runner_http::{
    run_http, HttpExecutionMode, HttpRunRequest, DEFAULT_TOOL_USE_MAX_TURNS, MAX_TOOL_USE_TURNS,
};
use crate::orchestrator::runs::{
    clamp_wait_ms, ActionCallback, OutputCallback, RunAction, RunEntry, RunEventHook, RunManager,
    SubagentRunSnapshot, SubagentRunSummary, WaitJobsResult, WaitMode, DEFAULT_WAIT_MS,
    MAX_WAIT_MS,
};
use crate::policy::{canonicalize_lossy, path_contains, NodePolicy};
use crate::protocol::ToolDefinition;
use crate::shell_tools::{ensure_shell_allowed, resolve_cwd};

const DEFAULT_OUTPUT_MAX_CHARS: usize = 16_000;
const MAX_OUTPUT_MAX_CHARS: usize = 512 * 1024;
const MAX_DISPATCH_TASKS: usize = 16;

/// Partial update payload for an existing CLI harness.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HarnessUpdate {
    pub name: Option<String>,
    pub enabled: Option<bool>,
    pub command: Option<String>,
    pub args_template: Option<Vec<String>>,
    pub prompt_via_stdin: Option<bool>,
    pub allowed_models: Option<Vec<String>>,
    pub default_model: Option<Option<String>>,
    pub role: Option<AgentRole>,
    pub mutates_workspace: Option<bool>,
}

/// Upsert payload for an OpenAI-compatible HTTP API endpoint.
#[derive(Clone, Serialize, Deserialize)]
pub struct ApiEndpointUpsert {
    pub id: String,
    pub name: String,
    pub base_url: String,
    /// `None` preserves an existing key on update; `Some("")` clears it.
    pub api_key: Option<String>,
    pub enabled: bool,
    #[serde(default)]
    pub discovered_models: Option<Vec<String>>,
    #[serde(default)]
    pub allowed_models: Vec<String>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub role: AgentRole,
}

/// Process-wide Orchestrator Mode runtime state.
pub struct OrchestratorRuntime {
    config: RwLock<OrchestratorConfig>,
    config_path: PathBuf,
    state_revision: AtomicU64,
    refresh_in_flight: AtomicBool,
    run_manager: Arc<RunManager>,
    leases: LeaseManager,
}

impl OrchestratorRuntime {
    fn from_default_path() -> Self {
        let path = default_orchestrator_config_path();
        Self::with_config_path(path)
    }

    pub fn with_config_path(config_path: PathBuf) -> Self {
        let mut cfg = load_config_from(&config_path).unwrap_or_default();
        let harnesses_dir = config::default_harnesses_dir(&config_path);
        let load_report = manifests::load_manifests_from_dir(&harnesses_dir);
        let _ = manifests::apply_manifests_to_config(&mut cfg, &load_report);
        cfg.normalize();
        let max_parallel = cfg.max_parallel_runs;
        Self {
            config: RwLock::new(cfg),
            config_path,
            state_revision: AtomicU64::new(1),
            refresh_in_flight: AtomicBool::new(false),
            run_manager: Arc::new(RunManager::new(max_parallel)),
            leases: LeaseManager::new(),
        }
    }

    pub fn reload_manifests(&self) -> Result<ManifestApplyReport, String> {
        let harnesses_dir = config::default_harnesses_dir(&self.config_path);
        let load_report = manifests::load_manifests_from_dir(&harnesses_dir);
        let mut cfg = self.write_cfg();
        let apply_report = manifests::apply_manifests_to_config(&mut cfg, &load_report);
        let _ = self.persist_and_snapshot(&mut cfg)?;
        Ok(apply_report)
    }

    fn read_cfg(&self) -> RwLockReadGuard<'_, OrchestratorConfig> {
        self.config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn write_cfg(&self) -> RwLockWriteGuard<'_, OrchestratorConfig> {
        self.config
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn bump_revision(&self) -> u64 {
        self.state_revision.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn persist_and_snapshot(
        &self,
        cfg: &mut OrchestratorConfig,
    ) -> Result<SanitizedOrchestratorSnapshot, String> {
        cfg.normalize();
        self.run_manager
            .set_max_parallel_runs(cfg.max_parallel_runs);
        save_config_to(&self.config_path, cfg)?;
        let rev = self.bump_revision();
        Ok(cfg.to_sanitized_snapshot(rev))
    }

    pub fn is_enabled(&self) -> bool {
        self.read_cfg().enabled
    }

    pub fn enforcement_mode(&self) -> EnforcementMode {
        self.read_cfg().enforcement_mode
    }

    pub fn leases(&self) -> &LeaseManager {
        &self.leases
    }

    pub fn state_revision(&self) -> u64 {
        self.state_revision.load(Ordering::Acquire)
    }

    pub fn snapshot(&self) -> SanitizedOrchestratorSnapshot {
        let cfg = self.read_cfg();
        cfg.to_sanitized_snapshot(self.state_revision())
    }

    pub fn set_enabled(&self, enabled: bool) -> Result<SanitizedOrchestratorSnapshot, String> {
        let mut cfg = self.write_cfg();
        cfg.enabled = enabled;
        if !enabled {
            self.leases.revoke_all();
        }
        self.persist_and_snapshot(&mut cfg)
    }

    pub fn update_settings(
        &self,
        max_parallel_runs: Option<usize>,
        default_timeout_sec: Option<u64>,
        idle_timeout_sec: Option<u64>,
        custom_instructions: Option<Option<String>>,
        enforcement_mode: Option<EnforcementMode>,
    ) -> Result<SanitizedOrchestratorSnapshot, String> {
        let mut cfg = self.write_cfg();
        if let Some(p) = max_parallel_runs {
            cfg.max_parallel_runs = p.clamp(1, MAX_PARALLEL_RUNS_CAP);
        }
        if let Some(t) = default_timeout_sec {
            cfg.default_timeout_sec = t.clamp(MIN_TIMEOUT_SEC, MAX_TIMEOUT_SEC_CAP);
        }
        if let Some(idle) = idle_timeout_sec {
            cfg.idle_timeout_sec = idle.clamp(MIN_TIMEOUT_SEC, MAX_TIMEOUT_SEC_CAP);
        }
        if let Some(instr) = custom_instructions {
            cfg.custom_instructions = instr.filter(|s| !s.trim().is_empty());
        }
        if let Some(mode) = enforcement_mode {
            if cfg.enforcement_mode == EnforcementMode::Lease && mode == EnforcementMode::Advisory {
                self.leases.revoke_all();
            }
            cfg.enforcement_mode = mode;
        }
        self.persist_and_snapshot(&mut cfg)
    }

    pub fn scan_harnesses(&self) -> Result<SanitizedOrchestratorSnapshot, String> {
        let discovered = discovery::discover_builtin_harnesses();
        let mut cfg = self.write_cfg();
        merge_discovered_harnesses(&mut cfg.cli_harnesses, discovered);
        self.persist_and_snapshot(&mut cfg)
    }

    /// Return the built-in harness kinds whose cached model list is stale or
    /// missing (older than `ttl_ms`).
    pub fn stale_harness_kinds(&self, ttl_ms: u64) -> Vec<CliHarnessKind> {
        let now = now_unix_ms();
        let cfg = self.read_cfg();
        cfg.cli_harnesses
            .iter()
            .filter(|h| h.is_models_cache_stale(now, ttl_ms))
            .map(|h| h.kind)
            .collect()
    }

    /// Refresh only the specified harness kinds and persist the updated cache.
    pub fn refresh_harness_kinds(
        &self,
        kinds: &[CliHarnessKind],
    ) -> Result<SanitizedOrchestratorSnapshot, String> {
        if kinds.is_empty() {
            return Ok(self.snapshot());
        }
        let discovered = discovery::discover_harness_kinds(kinds);
        let mut cfg = self.write_cfg();
        merge_discovered_harnesses(&mut cfg.cli_harnesses, discovered);
        self.persist_and_snapshot(&mut cfg)
    }

    pub fn update_harness(
        &self,
        id: &str,
        patch: HarnessUpdate,
    ) -> Result<SanitizedOrchestratorSnapshot, String> {
        let mut cfg = self.write_cfg();
        let Some(harness) = cfg.cli_harnesses.iter_mut().find(|h| h.id == id) else {
            return Err(format!("CLI harness not found: {id}"));
        };
        if let Some(name) = patch.name.filter(|s| !s.trim().is_empty()) {
            harness.name = name.trim().to_string();
        }
        if let Some(enabled) = patch.enabled {
            harness.enabled = enabled;
        }
        if let Some(command) = patch.command.filter(|s| !s.trim().is_empty()) {
            harness.command = command.trim().to_string();
        }
        if let Some(args) = patch.args_template {
            harness.args_template = args;
        }
        if let Some(stdin) = patch.prompt_via_stdin {
            harness.prompt_via_stdin = stdin;
        }
        if let Some(allowed) = patch.allowed_models {
            harness.allowed_models = allowed
                .into_iter()
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty())
                .collect();
        }
        if let Some(default_model) = patch.default_model {
            harness.default_model = default_model
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty());
        }
        if let Some(role) = patch.role {
            harness.role = role;
        }
        if let Some(mutates) = patch.mutates_workspace {
            harness.mutates_workspace = mutates;
        }
        self.persist_and_snapshot(&mut cfg)
    }

    pub fn add_custom_harness(
        &self,
        mut harness: CliHarnessConfig,
    ) -> Result<SanitizedOrchestratorSnapshot, String> {
        harness.id = harness.id.trim().to_string();
        harness.name = harness.name.trim().to_string();
        harness.command = harness.command.trim().to_string();
        if harness.id.is_empty() {
            return Err("custom harness id is required".to_string());
        }
        if harness.command.is_empty() {
            return Err("custom harness command is required".to_string());
        }
        if harness.name.is_empty() {
            harness.name = harness.id.clone();
        }
        harness.kind = CliHarnessKind::Custom;
        harness.is_custom = true;
        harness.source = HarnessSource::Custom;
        harness.detected = true;

        let mut cfg = self.write_cfg();
        if cfg.cli_harnesses.iter().any(|h| h.id == harness.id) {
            return Err(format!("harness with id '{}' already exists", harness.id));
        }
        cfg.cli_harnesses.push(harness);
        self.persist_and_snapshot(&mut cfg)
    }

    pub fn delete_custom_harness(&self, id: &str) -> Result<SanitizedOrchestratorSnapshot, String> {
        let mut cfg = self.write_cfg();
        let Some(pos) = cfg.cli_harnesses.iter().position(|h| h.id == id) else {
            return Err(format!("CLI harness not found: {id}"));
        };
        if !cfg.cli_harnesses[pos].is_custom {
            return Err(format!("cannot delete built-in CLI harness '{id}'"));
        }
        cfg.cli_harnesses.remove(pos);
        self.persist_and_snapshot(&mut cfg)
    }

    pub fn upsert_api_endpoint(
        &self,
        upsert: ApiEndpointUpsert,
    ) -> Result<SanitizedOrchestratorSnapshot, String> {
        let id = upsert.id.trim().to_string();
        if id.is_empty() {
            return Err("endpoint id is required".to_string());
        }
        let name = if upsert.name.trim().is_empty() {
            id.clone()
        } else {
            upsert.name.trim().to_string()
        };
        let base_url = validate_endpoint_url(&upsert.base_url)?;
        let allowed_models: Vec<String> = upsert
            .allowed_models
            .into_iter()
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty())
            .collect();
        let default_model = upsert
            .default_model
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty());

        let mut cfg = self.write_cfg();
        if let Some(existing) = cfg.api_endpoints.iter_mut().find(|e| e.id == id) {
            existing.name = name;
            existing.base_url = base_url;
            if let Some(key) = upsert.api_key {
                let trimmed = key.trim().to_string();
                existing.api_key = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed)
                };
            }
            existing.enabled = upsert.enabled;
            if let Some(models) = upsert.discovered_models {
                existing.discovered_models = models;
            }
            existing.allowed_models = allowed_models;
            existing.default_model = default_model;
            existing.role = upsert.role;
        } else {
            let api_key = upsert
                .api_key
                .map(|k| k.trim().to_string())
                .filter(|k| !k.is_empty());
            cfg.api_endpoints.push(ApiEndpointConfig {
                id,
                name,
                base_url,
                api_key,
                extra_headers: Default::default(),
                enabled: upsert.enabled,
                discovered_models: upsert.discovered_models.unwrap_or_default(),
                allowed_models,
                default_model,
                default_execution_mode: None,
                role: upsert.role,
                last_test_ok: None,
                last_test_latency_ms: None,
                last_error: None,
            });
        }
        self.persist_and_snapshot(&mut cfg)
    }

    pub fn set_api_endpoint_extra_headers(
        &self,
        id: &str,
        extra_headers: BTreeMap<String, String>,
    ) -> Result<SanitizedOrchestratorSnapshot, String> {
        let cleaned: BTreeMap<String, String> = extra_headers
            .into_iter()
            .filter_map(|(k, v)| {
                let k = k.trim().to_string();
                if k.is_empty() {
                    None
                } else {
                    Some((k, v.trim().to_string()))
                }
            })
            .collect();
        let mut cfg = self.write_cfg();
        let Some(ep) = cfg.api_endpoints.iter_mut().find(|e| e.id == id) else {
            return Err(format!("API endpoint not found: {id}"));
        };
        ep.extra_headers = cleaned;
        self.persist_and_snapshot(&mut cfg)
    }

    pub fn delete_api_endpoint(&self, id: &str) -> Result<SanitizedOrchestratorSnapshot, String> {
        let mut cfg = self.write_cfg();
        let before = cfg.api_endpoints.len();
        cfg.api_endpoints.retain(|e| e.id != id);
        if cfg.api_endpoints.len() == before {
            return Err(format!("API endpoint not found: {id}"));
        }
        self.persist_and_snapshot(&mut cfg)
    }

    pub fn fetch_endpoint_models(&self, endpoint_id: &str) -> Result<Vec<String>, String> {
        let (base_url, api_key) = {
            let cfg = self.read_cfg();
            let ep = cfg
                .api_endpoints
                .iter()
                .find(|e| e.id == endpoint_id)
                .ok_or_else(|| format!("API endpoint not found: {endpoint_id}"))?;
            (ep.base_url.clone(), ep.api_key.clone())
        };
        let models = discovery::fetch_endpoint_models(&base_url, api_key.as_deref())?;
        let mut cfg = self.write_cfg();
        if let Some(ep) = cfg.api_endpoints.iter_mut().find(|e| e.id == endpoint_id) {
            ep.discovered_models = models.clone();
            if ep.default_model.is_none() {
                ep.default_model = models.first().cloned();
            }
            ep.last_error = None;
            let _ = self.persist_and_snapshot(&mut cfg);
        }
        Ok(models)
    }

    pub fn test_api_endpoint(&self, endpoint_id: &str) -> Result<(u64, usize), String> {
        let (base_url, api_key) = {
            let cfg = self.read_cfg();
            let ep = cfg
                .api_endpoints
                .iter()
                .find(|e| e.id == endpoint_id)
                .ok_or_else(|| format!("API endpoint not found: {endpoint_id}"))?;
            (ep.base_url.clone(), ep.api_key.clone())
        };
        let res = discovery::test_api_endpoint(&base_url, api_key.as_deref());
        let mut cfg = self.write_cfg();
        if let Some(ep) = cfg.api_endpoints.iter_mut().find(|e| e.id == endpoint_id) {
            match &res {
                Ok((latency_ms, _count)) => {
                    ep.last_test_ok = Some(true);
                    ep.last_test_latency_ms = Some(*latency_ms);
                    ep.last_error = None;
                }
                Err(err) => {
                    ep.last_test_ok = Some(false);
                    ep.last_test_latency_ms = None;
                    ep.last_error = Some(err.clone());
                }
            }
            let _ = self.persist_and_snapshot(&mut cfg);
        }
        res
    }

    pub fn cancel_run(&self, run_id: &str) -> Result<SubagentRunSnapshot, String> {
        self.run_manager.cancel_run(run_id)
    }

    pub fn clear_finished_runs(&self) -> usize {
        self.run_manager.clear_finished_runs()
    }

    pub fn set_event_hook(&self, hook: Option<RunEventHook>) {
        self.run_manager.set_event_hook(hook);
    }

    pub fn list_runs(&self, limit: usize, batch_id: Option<&str>) -> Vec<SubagentRunSnapshot> {
        self.run_manager.list_runs(limit, batch_id)
    }

    pub fn list_run_summaries(
        &self,
        limit: usize,
        max_actions_tail: usize,
    ) -> Vec<SubagentRunSummary> {
        self.run_manager.list_run_summaries(limit, max_actions_tail)
    }

    pub fn read_run_actions(&self, run_id: &str) -> Vec<RunAction> {
        self.run_manager.read_run_actions(run_id)
    }

    pub fn mark_runs_seen(&self, run_ids: &[String]) -> usize {
        self.run_manager.mark_runs_seen(run_ids)
    }

    pub fn worktree_diff(&self, job_id: &str, max_chars: usize) -> Result<Value, String> {
        let entry = self
            .run_manager
            .get(job_id)
            .ok_or_else(|| format!("subagent run not found: {job_id}"))?;
        let snap = entry.snapshot();
        let wt_path = snap
            .worktree_path
            .as_deref()
            .filter(|p| !p.is_empty())
            .ok_or_else(|| format!("subagent run '{job_id}' has no worktree"))?;
        let diff = worktree::worktree_diff(Path::new(wt_path), max_chars)?;
        Ok(json!({
            "job_id": job_id,
            "worktree_path": wt_path,
            "worktree_branch": snap.worktree_branch,
            "diff": diff,
        }))
    }

    pub fn worktree_cleanup(
        &self,
        job_id: Option<&str>,
        repo_root: Option<&Path>,
        prune_orphans: bool,
    ) -> Result<Value, String> {
        let job_id = job_id.map(str::trim).filter(|s| !s.is_empty());
        if job_id.is_none() && !prune_orphans {
            return Err(
                "worktree_cleanup requires job_id (or run_id) and/or prune_orphans=true"
                    .to_string(),
            );
        }

        let mut removed_worktree: Option<String> = None;
        let mut removed_branch: Option<String> = None;
        let mut inferred_repo_root: Option<PathBuf> = None;

        if let Some(jid) = job_id {
            let entry = self
                .run_manager
                .get(jid)
                .ok_or_else(|| format!("subagent run not found: {jid}"))?;
            let snap = entry.snapshot();
            let wt_path_str = snap
                .worktree_path
                .as_deref()
                .filter(|p| !p.is_empty())
                .ok_or_else(|| format!("subagent run '{jid}' has no worktree"))?;
            let wt_path = Path::new(wt_path_str);
            let resolved_root = resolve_repo_root_for_cleanup(repo_root, Some(wt_path))
                .ok_or_else(|| {
                    format!(
                        "could not resolve git repository root for worktree {}",
                        wt_path.display()
                    )
                })?;
            worktree::remove_worktree(&resolved_root, wt_path, snap.worktree_branch.as_deref())?;
            removed_worktree = Some(wt_path_str.to_string());
            removed_branch = snap.worktree_branch;
            inferred_repo_root = Some(resolved_root);
        }

        let prune_report = if prune_orphans {
            let root = inferred_repo_root
                .or_else(|| resolve_repo_root_for_cleanup(repo_root, None))
                .ok_or_else(|| {
                    "could not resolve git repository root for prune_orphans".to_string()
                })?;
            let active = self.run_manager.active_worktree_paths();
            Some(worktree::prune_orphan_worktrees(&root, &active))
        } else {
            None
        };

        Ok(json!({
            "ok": true,
            "job_id": job_id,
            "removed_worktree": removed_worktree,
            "removed_branch": removed_branch,
            "prune_report": prune_report,
        }))
    }

    pub fn build_initialize_instructions(&self, policy: &NodePolicy) -> Option<String> {
        let cfg = self.read_cfg();
        if !cfg.enabled {
            return None;
        }
        let mut lines = Vec::new();
        lines.push(format!(
            "Orchestrator Mode is ENABLED on this node (live max_parallel_runs={}).",
            cfg.max_parallel_runs
        ));
        lines.push(format!(
            "ORCHESTRATOR MODE SYSTEM CONTRACT (DEFAULT OPERATING MODE): While Orchestrator Mode is ENABLED, orchestration is your DEFAULT operating mode—you MUST operate as an orchestrator (planner, delegator, and verifier) rather than performing heavy multi-step coding, refactoring, or deep codebase analysis inline. Treat BOTH host native-model subagents (running on your own native model) AND external local harnesses/APIs via `orchestrator_dispatch` (up to live `max_parallel_runs={}`) as equal peers in one unified subagent pool. Decompose multi-step tasks into concrete, parallelizable subtasks across this unified pool, inspect external targets via `orchestrator_status`, and monitor, poll, or cancel external runs via `orchestrator_jobs` before synthesizing and verifying the final outcome.",
            cfg.max_parallel_runs
        ));
        lines.push(
            "Model-awareness & routing discipline: Stay explicitly aware of what your own native model is and route subtasks deliberately across the unified subagent pool. Use host native-model subagents (your own native model) for complex architecture, deep reasoning, nuanced synthesis, and work requiring tight native tool or context integration. Route to external fast or specialized subagents via `orchestrator_dispatch` (pass `target` and `model` explicitly) for parallel codebase scanning, routine edits, boilerplate, `jev-1.14`/`gemini-decision-1` structured decisions, and cost/token optimization (e.g. `gemini-4-hydrogen-*`, `deepseek-flash`, or other enabled models below), keeping your primary context focused on planning, delegation, and verification."
                .to_string(),
        );
        lines.push(harness_docs::orchestrator_runtime_note().to_string());

        let enabled_cli: Vec<String> = cfg
            .cli_harnesses
            .iter()
            .filter(|h| h.enabled && h.detected)
            .map(|h| {
                let model_list = if !h.allowed_models.is_empty() {
                    &h.allowed_models
                } else {
                    &h.discovered_models
                };
                let models = if !model_list.is_empty() {
                    format!("models=[{}]", model_list.join(", "))
                } else {
                    "models=[default]".to_string()
                };
                let providers = if !h.providers.is_empty() {
                    format!(", providers=[{}]", h.providers.join(", "))
                } else {
                    String::new()
                };
                format!(
                    "- target=cli:{} ({}, mutates_workspace={}{}, {})",
                    h.id, h.name, h.mutates_workspace, providers, models
                )
            })
            .collect();

        let enabled_api: Vec<String> = cfg
            .api_endpoints
            .iter()
            .filter(|e| e.enabled)
            .map(|e| {
                let model_list = if !e.allowed_models.is_empty() {
                    &e.allowed_models
                } else {
                    &e.discovered_models
                };
                let models = if !model_list.is_empty() {
                    format!("models=[{}]", model_list.join(", "))
                } else {
                    "models=[none]".to_string()
                };
                format!("- target=api:{} ({}, {})", e.id, e.name, models)
            })
            .collect();

        if !enabled_cli.is_empty() || !enabled_api.is_empty() {
            lines.push("Enabled targets:".to_string());
            lines.extend(enabled_cli);
            lines.extend(enabled_api);
        } else {
            lines.push("No CLI harnesses or API endpoints are currently enabled.".to_string());
        }

        // Embed concise verified harness usage notes for enabled CLI harnesses.
        let harness_notes: Vec<String> = cfg
            .cli_harnesses
            .iter()
            .filter(|h| h.enabled && h.detected)
            .map(|h| format!("- {}", harness_docs::harness_usage_note(h.kind)))
            .collect();
        if !harness_notes.is_empty() {
            lines.push("Harness usage reference:".to_string());
            lines.extend(harness_notes);
        }

        if policy.read_only {
            lines.push(
                "Policy constraint: node is in READ-ONLY mode (mutating CLI harnesses are blocked; HTTP tool_use subagents only have read-only tools)."
                    .to_string(),
            );
        }
        if !policy.allow_shell {
            lines.push(
                "Policy constraint: shell execution is DISABLED (all CLI harnesses are blocked; only HTTP API endpoints may be dispatched)."
                    .to_string(),
            );
        }
        if cfg.enforcement_mode == EnforcementMode::Lease {
            lines.push(
                "ENFORCEMENT MODE: `lease` (Scoped Write-Lease enforcement is ACTIVE). Direct mutating calls (`write_file`, `edit_file`, `batch_edit`, `bash_exec`, `run_job`) without a valid `lease_id` are BLOCKED (`ORCHESTRATOR_LEASE_REQUIRED`). Either delegate via `orchestrator_dispatch`, or mint a scoped lease via `orchestrator_lease` (`label`, `scope_paths`, `allow_shell`, `ttl_sec`) and pass its `lease_id` ONLY to a native-model subagent. Read-only tools remain unblocked."
                    .to_string(),
            );
        }
        if let Some(custom) = cfg.custom_instructions.as_deref().map(str::trim) {
            if !custom.is_empty() {
                lines.push(format!("Custom orchestrator instructions:\n{custom}"));
            }
        }
        Some(lines.join("\n"))
    }

    pub fn health_summary(&self) -> Value {
        let cfg = self.read_cfg();
        let (active_runs, total_runs) = self.run_manager.counts();
        let cli_detected = cfg.cli_harnesses.iter().filter(|h| h.detected).count();
        let cli_enabled = cfg
            .cli_harnesses
            .iter()
            .filter(|h| h.enabled && h.detected)
            .count();
        let api_enabled = cfg.api_endpoints.iter().filter(|e| e.enabled).count();
        let cli_models: usize = cfg
            .cli_harnesses
            .iter()
            .filter(|h| h.enabled && (h.detected || h.is_custom))
            .map(|h| {
                if !h.allowed_models.is_empty() {
                    h.allowed_models.len()
                } else {
                    h.discovered_models.len()
                }
            })
            .sum();
        let api_models: usize = cfg
            .api_endpoints
            .iter()
            .filter(|e| e.enabled)
            .map(|e| {
                if !e.allowed_models.is_empty() {
                    e.allowed_models.len()
                } else {
                    e.discovered_models.len()
                }
            })
            .sum();
        json!({
            "enabled": cfg.enabled,
            "enforcement_mode": cfg.enforcement_mode,
            "active_leases": self.leases.active_count(),
            "state_revision": self.state_revision(),
            "max_parallel_runs": cfg.max_parallel_runs,
            "default_timeout_sec": cfg.default_timeout_sec,
            "idle_timeout_sec": cfg.idle_timeout_sec,
            "cli_harnesses_detected": cli_detected,
            "cli_harnesses_enabled": cli_enabled,
            "cli_models": cli_models,
            "api_endpoints_enabled": api_enabled,
            "api_models": api_models,
            "active_runs": active_runs,
            "total_runs": total_runs,
        })
    }

    // -----------------------------------------------------------------------
    // MCP tool handlers (bound to `self` so unit tests can run isolated)
    // -----------------------------------------------------------------------

    pub fn handle_status(&self, policy: &NodePolicy, args: &Value) -> Result<Value, String> {
        let include_disabled = args
            .get("include_disabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let snap = self.snapshot();
        let (active_runs, total_runs) = self.run_manager.counts();

        let (cli_harnesses, api_endpoints) = if include_disabled {
            (json!(snap.cli_harnesses), json!(snap.api_endpoints))
        } else {
            let cli: Vec<Value> = snap
                .cli_harnesses
                .iter()
                .filter(|h| h.enabled && (h.detected || h.is_custom))
                .map(|h| {
                    let models = if !h.allowed_models.is_empty() {
                        &h.allowed_models
                    } else {
                        &h.discovered_models
                    };
                    json!({
                        "id": h.id,
                        "name": h.name,
                        "kind": h.kind,
                        "role": h.role,
                        "version": h.version,
                        "default_model": h.default_model,
                        "models": models,
                        "providers": h.providers,
                        "mutates_workspace": h.mutates_workspace,
                        "supports_read_only_sandbox": !h.is_custom
                            && h.source == HarnessSource::Builtin
                            && matches!(h.kind, CliHarnessKind::Codex | CliHarnessKind::Dsh),
                    })
                })
                .collect();
            let api: Vec<Value> = snap
                .api_endpoints
                .iter()
                .filter(|e| e.enabled)
                .map(|e| {
                    let models = if !e.allowed_models.is_empty() {
                        &e.allowed_models
                    } else {
                        &e.discovered_models
                    };
                    json!({
                        "id": e.id,
                        "name": e.name,
                        "role": e.role,
                        "base_url": e.base_url,
                        "default_model": e.default_model,
                        "models": models,
                        "has_api_key": e.has_api_key,
                        "last_test_ok": e.last_test_ok,
                        "last_test_latency_ms": e.last_test_latency_ms,
                    })
                })
                .collect();
            (Value::Array(cli), Value::Array(api))
        };

        Ok(json!({
            "enabled": snap.enabled,
            "enforcement_mode": snap.enforcement_mode,
            "active_leases": self.leases.active_count(),
            "state_revision": snap.state_revision,
            "max_parallel_runs": snap.max_parallel_runs,
            "default_timeout_sec": snap.default_timeout_sec,
            "idle_timeout_sec": snap.idle_timeout_sec,
            "custom_instructions": snap.custom_instructions,
            "policy": {
                "workspace": policy.workspace.to_string_lossy(),
                "read_only": policy.read_only,
                "allow_shell": policy.allow_shell,
            },
            "cli_harnesses": cli_harnesses,
            "api_endpoints": api_endpoints,
            "runs": {
                "active": active_runs,
                "total": total_runs,
            }
        }))
    }

    pub fn handle_dispatch(&self, policy: &NodePolicy, args: &Value) -> Result<Value, String> {
        block_on_orchestrator(self.handle_dispatch_async(policy, args))
    }

    pub async fn handle_dispatch_async(
        &self,
        policy: &NodePolicy,
        args: &Value,
    ) -> Result<Value, String> {
        if current_subagent_depth() >= 1 {
            return Err(
                "nested orchestrator_dispatch is blocked (RHM_SUBAGENT_DEPTH >= 1)".to_string(),
            );
        }

        let cfg = self.read_cfg().clone();
        if !cfg.enabled {
            return Err("Orchestrator Mode is disabled on this node".to_string());
        }

        let default_cwd = resolve_cwd(policy, args)?;
        let wait = args.get("wait").and_then(Value::as_bool).unwrap_or(true);
        let wait_ms = if let Some(raw) = args.get("wait_ms") {
            let parsed = raw
                .as_u64()
                .ok_or_else(|| "wait_ms must be a non-negative integer".to_string())?;
            clamp_wait_ms(Some(parsed))
        } else if wait {
            DEFAULT_WAIT_MS
        } else {
            0
        };

        let sandbox_state = crate::node_tools::active_sandbox_state();
        let sandbox_enabled = sandbox_state.as_ref().is_some_and(|s| s.enabled);
        let sandbox_root = sandbox_state.as_ref().filter(|s| s.enabled).map(|s| {
            s.workspace
                .clone()
                .unwrap_or_else(|| policy.workspace.clone())
        });

        let task_specs = parse_dispatch_tasks(args, policy, &default_cwd, &cfg)?;
        let batch_id = if task_specs.len() > 1 {
            Some(RunManager::new_batch_id())
        } else {
            None
        };

        // Pre-validate every task against config & policy before launching any.
        let mut resolved_tasks = Vec::with_capacity(task_specs.len());
        for spec in task_specs {
            if spec.worktree && (policy.read_only || spec.read_only) {
                return Err("worktree=true is not allowed in read_only mode".to_string());
            }
            if spec.worktree && sandbox_enabled {
                worktree::check_worktree_sandbox(&spec.cwd, sandbox_root.as_deref())?;
            }
            let target = resolve_dispatch_target(&cfg, policy, &spec)?;
            resolved_tasks.push((spec, target));
        }

        let mut handles: Vec<Arc<RunEntry>> = Vec::with_capacity(resolved_tasks.len());
        for (spec, target) in resolved_tasks {
            let (target_id, target_kind, model, role) = match &target {
                ResolvedTarget::Cli { harness, model } => (
                    harness.id.clone(),
                    "cli".to_string(),
                    model.clone(),
                    spec.role.unwrap_or(harness.role),
                ),
                ResolvedTarget::Api { endpoint, model } => (
                    endpoint.id.clone(),
                    "api".to_string(),
                    Some(model.clone()),
                    spec.role.unwrap_or(endpoint.role),
                ),
            };

            let entry = self.run_manager.register_run(
                batch_id.clone(),
                target_id,
                target_kind,
                model,
                role,
                &spec.prompt,
            )?;
            handles.push(Arc::clone(&entry));

            let run_policy = NodePolicy {
                workspace: spec.cwd.clone(),
                read_only: policy.read_only || spec.read_only,
                write_roots: policy.write_roots.clone(),
                extra_sandbox_roots: policy.extra_sandbox_roots.clone(),
                allow_shell: policy.allow_shell,
                allow_desktop_input: false,
                server_name: policy.server_name.clone(),
            };

            self.spawn_run_worker(
                entry,
                target,
                spec,
                run_policy,
                sandbox_enabled,
                sandbox_root.clone(),
            );
        }

        if wait_ms == 0 {
            let snapshots: Vec<SubagentRunSnapshot> =
                handles.iter().map(|h| h.snapshot()).collect();
            return Ok(json!({
                "batch_id": batch_id,
                "waited": false,
                "wait_ms": 0,
                "runs": snapshots,
            }));
        }

        let run_ids: Vec<String> = handles.iter().map(|h| h.run_id.clone()).collect();
        let wait_res = self
            .run_manager
            .wait_jobs(&run_ids, WaitMode::All, wait_ms)
            .await;

        let mut results = Vec::new();
        let mut runs_snapshots = Vec::with_capacity(handles.len());
        for entry in &handles {
            let snap = entry.snapshot();
            if snap.status.is_terminal() {
                let page = entry.read_output_page(0, DEFAULT_OUTPUT_MAX_CHARS);
                results.push(json!({
                    "run": page.run,
                    "output": page.output,
                    "next_cursor": page.next_cursor,
                    "truncated": page.truncated,
                }));
            }
            runs_snapshots.push(snap);
        }

        Ok(json!({
            "batch_id": batch_id,
            "waited": true,
            "wait_ms": wait_ms,
            "all_done": wait_res.all_done,
            "timed_out": wait_res.timed_out,
            "running": wait_res.running,
            "completed": wait_res.completed,
            "failed": wait_res.failed,
            "blocked": wait_res.blocked,
            "results": results,
            "runs": runs_snapshots,
        }))
    }

    fn spawn_run_worker(
        &self,
        entry: Arc<RunEntry>,
        target: ResolvedTarget,
        spec: DispatchTaskSpec,
        mut run_policy: NodePolicy,
        sandbox_enabled: bool,
        sandbox_root: Option<PathBuf>,
    ) {
        let manager = Arc::clone(&self.run_manager);
        thread::spawn(move || {
            let Some(_slot) = manager.acquire_slot(&entry) else {
                return;
            };
            let cancel = entry.cancel_flag();
            let cb_manager = Arc::clone(&manager);
            let cb_entry = Arc::clone(&entry);
            let on_output: OutputCallback = Arc::new(move |chunk: &str| {
                cb_manager.append_output(&cb_entry, chunk);
            });
            let act_manager = Arc::clone(&manager);
            let act_entry = Arc::clone(&entry);
            let on_action: ActionCallback = Arc::new(move |action: RunAction| {
                act_manager.record_action(&act_entry, action);
            });

            let mut effective_cwd = spec.cwd.clone();
            let worktree_handle = if spec.worktree {
                match worktree::create_worktree_with_sandbox(
                    &spec.cwd,
                    &entry.run_id,
                    spec.base_ref.as_deref(),
                    sandbox_enabled,
                    sandbox_root.as_deref(),
                ) {
                    Ok(handle) => {
                        entry.set_worktree_info(
                            handle.worktree_root.to_string_lossy().into_owned(),
                            handle.branch.clone(),
                        );
                        effective_cwd = handle.effective_cwd.clone();
                        run_policy.workspace = handle.effective_cwd.clone();
                        if !sandbox_enabled {
                            run_policy =
                                run_policy.with_extra_sandbox_root(handle.worktree_root.clone());
                        }
                        if !run_policy
                            .write_roots
                            .iter()
                            .any(|r| r == &handle.worktree_root)
                        {
                            run_policy.write_roots.push(handle.worktree_root.clone());
                        }
                        Some(handle)
                    }
                    Err(err) => {
                        manager.finish_run(
                            &entry,
                            runs::RunStatus::Failed,
                            None,
                            0,
                            None,
                            false,
                            Some(format!("failed to create worktree: {err}")),
                        );
                        return;
                    }
                }
            } else {
                None
            };

            let finalize_worktree = |entry: &RunEntry, handle: &WorktreeHandle, keep: bool| {
                let summary = worktree::collect_worktree_summary(handle);
                let is_clean = summary.changed_files.is_empty();
                entry.set_worktree_diff_summary(summary.diff_stat, summary.changed_files);
                if !keep && is_clean {
                    let _ = worktree::remove_worktree(
                        &handle.repo_root,
                        &handle.worktree_root,
                        Some(&handle.branch),
                    );
                }
            };

            match target {
                ResolvedTarget::Cli { harness, model } => {
                    let outcome = run_cli(CliRunRequest {
                        harness,
                        prompt: spec.prompt,
                        model,
                        cwd: effective_cwd,
                        read_only: run_policy.read_only,
                        timeout_sec: spec.timeout_sec,
                        idle_timeout_sec: spec.idle_timeout_sec,
                        cancel,
                        on_output: Some(on_output),
                        on_action: Some(on_action),
                    });
                    if let Some(reason) = outcome.blocked_reason {
                        entry.set_blocked_reason(reason);
                    }
                    if let Some(ref handle) = worktree_handle {
                        finalize_worktree(&entry, handle, spec.keep_worktree);
                    }
                    manager.finish_run(
                        &entry,
                        outcome.status,
                        outcome.exit_code,
                        1,
                        Some(outcome.output),
                        outcome.truncated,
                        outcome.error,
                    );
                }
                ResolvedTarget::Api { endpoint, model } => {
                    let effective_execution_mode = spec.execution_mode.unwrap_or_else(|| {
                        endpoint
                            .default_execution_mode
                            .as_deref()
                            .and_then(|raw| HttpExecutionMode::parse(raw).ok())
                            .unwrap_or(HttpExecutionMode::PromptResponse)
                    });
                    let outcome = run_http(HttpRunRequest {
                        endpoint,
                        model,
                        prompt: spec.prompt,
                        system_prompt: spec.system_prompt,
                        execution_mode: effective_execution_mode,
                        max_turns: spec.max_turns,
                        timeout_sec: spec.timeout_sec,
                        policy: run_policy,
                        cancel,
                        on_output: Some(on_output),
                        on_action: Some(on_action),
                        run_id: Some(entry.run_id.clone()),
                        resume_run_id: spec.resume_run_id.clone(),
                        sessions_dir: None,
                    });
                    if let Some(ref handle) = worktree_handle {
                        finalize_worktree(&entry, handle, spec.keep_worktree);
                    }
                    manager.finish_run(
                        &entry,
                        outcome.status,
                        None,
                        outcome.turns_used,
                        Some(outcome.output),
                        outcome.truncated,
                        outcome.error,
                    );
                }
            }
        });
    }

    pub fn handle_jobs(&self, policy: &NodePolicy, args: &Value) -> Result<Value, String> {
        block_on_orchestrator(self.handle_jobs_async(policy, args))
    }

    pub async fn handle_jobs_async(
        &self,
        policy: &NodePolicy,
        args: &Value,
    ) -> Result<Value, String> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("list")
            .trim()
            .to_ascii_lowercase();

        match action.as_str() {
            "list" => {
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
                let runs = self.run_manager.list_runs(limit, batch_id);
                Ok(json!({
                    "count": runs.len(),
                    "runs": runs,
                }))
            }
            "output" => {
                let run_id = required_str(args, "run_id")?;
                let cursor = args
                    .get("cursor")
                    .and_then(Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok())
                    .unwrap_or(0);
                let max_chars = args
                    .get("max_chars")
                    .and_then(Value::as_u64)
                    .unwrap_or(DEFAULT_OUTPUT_MAX_CHARS as u64)
                    .clamp(1, MAX_OUTPUT_MAX_CHARS as u64) as usize;
                let page = self
                    .run_manager
                    .read_run_output(&run_id, cursor, max_chars)?;
                Ok(json!({
                    "run": page.run,
                    "output": page.output,
                    "next_cursor": page.next_cursor,
                    "truncated": page.truncated,
                }))
            }
            "wait" => {
                let wait_ms = clamp_wait_ms(args.get("wait_ms").and_then(Value::as_u64));
                if let Some(batch_id) = args
                    .get("batch_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let runs = self
                        .run_manager
                        .wait_for_batch_async(batch_id, wait_ms)
                        .await?;
                    Ok(json!({ "batch_id": batch_id, "runs": runs }))
                } else {
                    let run_id = required_str(args, "run_id")?;
                    let run = self
                        .run_manager
                        .wait_for_run_async(&run_id, wait_ms)
                        .await?;
                    Ok(json!({ "run": run }))
                }
            }
            "wait_all" | "wait_any" => {
                let mode = if action == "wait_all" {
                    WaitMode::All
                } else {
                    WaitMode::Any
                };
                let wait_ms = clamp_wait_ms(args.get("wait_ms").and_then(Value::as_u64));
                let job_ids = if let Some(raw_ids) = args.get("job_ids") {
                    let arr = raw_ids.as_array().ok_or_else(|| {
                        "job_ids must be an array of run_id strings".to_string()
                    })?;
                    let mut ids = Vec::with_capacity(arr.len());
                    for item in arr {
                        let s = item
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| {
                                "each entry in job_ids must be a non-empty string".to_string()
                            })?;
                        ids.push(s.to_string());
                    }
                    if ids.is_empty() {
                        return Err(
                            "job_ids must contain at least one run_id (or pass batch_id)"
                                .to_string(),
                        );
                    }
                    ids
                } else if let Some(batch_id) = args
                    .get("batch_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let ids = self.run_manager.run_ids_for_batch(batch_id);
                    if ids.is_empty() {
                        return Err(format!("subagent batch not found: {batch_id}"));
                    }
                    ids
                } else {
                    return Err(format!(
                        "job_ids (array of run IDs) or batch_id is required for {action}"
                    ));
                };

                let result: WaitJobsResult =
                    self.run_manager.wait_jobs(&job_ids, mode, wait_ms).await;
                serde_json::to_value(&result)
                    .map_err(|err| format!("failed to serialize wait_jobs result: {err}"))
            }
            "cancel" => {
                let run_id = required_str(args, "run_id")?;
                let run = self.run_manager.cancel_run(&run_id)?;
                Ok(json!({ "ok": true, "run": run }))
            }
            "clear" => {
                let cleared = self.run_manager.clear_finished_runs();
                Ok(json!({ "ok": true, "cleared": cleared }))
            }
            "worktree_diff" => {
                let job_id = args
                    .get("job_id")
                    .or_else(|| args.get("run_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        "job_id (or run_id) is required for worktree_diff".to_string()
                    })?;
                let max_chars = args
                    .get("max_chars")
                    .and_then(Value::as_u64)
                    .unwrap_or(DEFAULT_OUTPUT_MAX_CHARS as u64)
                    .clamp(512, 128_000) as usize;
                self.worktree_diff(job_id, max_chars)
            }
            "worktree_cleanup" => {
                if policy.read_only {
                    return Err(
                        "server is in read-only mode; worktree_cleanup is blocked".to_string(),
                    );
                }
                let job_id = args
                    .get("job_id")
                    .or_else(|| args.get("run_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let prune_orphans = args
                    .get("prune_orphans")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.worktree_cleanup(job_id, Some(policy.workspace.as_path()), prune_orphans)
            }
            "mark_seen" => {
                let ids: Vec<String> = if let Some(raw_ids) = args.get("job_ids") {
                    let arr = raw_ids.as_array().ok_or_else(|| {
                        "job_ids must be an array of run_id strings".to_string()
                    })?;
                    let mut out = Vec::with_capacity(arr.len());
                    for item in arr {
                        let s = item
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| {
                                "each entry in job_ids must be a non-empty string".to_string()
                            })?;
                        out.push(s.to_string());
                    }
                    out
                } else if let Some(run_id) = args
                    .get("job_id")
                    .or_else(|| args.get("run_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    vec![run_id.to_string()]
                } else {
                    Vec::new()
                };
                let updated = self.mark_runs_seen(&ids);
                Ok(json!({ "ok": true, "updated": updated }))
            }
            "actions" => {
                let run_id = required_str(args, "run_id")?;
                let actions_limit = args
                    .get("actions_limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(100)
                    .clamp(1, 500) as usize;
                let mut actions = if let Some(entry) = self.run_manager.get(&run_id) {
                    entry.read_actions()
                } else {
                    session_store::SessionStore::read_actions(
                        &session_store::default_sessions_dir(),
                        &run_id,
                    )?
                };
                let start = actions.len().saturating_sub(actions_limit);
                if start > 0 {
                    actions.drain(..start);
                }
                Ok(json!({
                    "run_id": run_id,
                    "count": actions.len(),
                    "actions": actions,
                }))
            }
            other => Err(format!(
                "unknown orchestrator_jobs action '{other}'; expected list, output, wait, wait_all, wait_any, cancel, clear, worktree_diff, worktree_cleanup, mark_seen, or actions"
            )),
        }
    }

    pub fn handle_config(&self, policy: &NodePolicy, args: &Value) -> Result<Value, String> {
        let action = required_str(args, "action")?.to_ascii_lowercase();
        let origin = origin_arg(args);

        if action != "get" {
            if !is_trusted_operator_origin(&origin) {
                let remote_control = node_tools::node_state()
                    .lock()
                    .map(|state| state.remote_control)
                    .unwrap_or_else(|poisoned| poisoned.into_inner().remote_control);
                if !remote_control {
                    return Err(format!(
                        "remote_control_disabled: remote control is disabled on this node; \
orchestrator_config '{action}' is blocked for remote callers"
                    ));
                }
                // These actions change trust boundaries (enablement, enforcement,
                // CLI harness commands, API endpoints, manifests), so a remote
                // model may never invoke them even when remote control is on.
                if matches!(
                    action.as_str(),
                    "set_enabled"
                        | "update_settings"
                        | "add_custom_harness"
                        | "update_harness"
                        | "remove_custom_harness"
                        | "upsert_api_endpoint"
                        | "remove_api_endpoint"
                        | "test_api_endpoint"
                        | "reload_manifests"
                ) {
                    return Err(format!(
                        "orchestrator_config_protected: privileged mutation '{action}' \
cannot be invoked over MCP; use a local operator surface"
                    ));
                }
            }
            if policy.read_only {
                return Err(
                    "server is in read-only mode; orchestrator_config mutation is blocked"
                        .to_string(),
                );
            }
            if current_subagent_depth() >= 1 {
                return Err(
                    "nested orchestrator_config mutation is blocked (RHM_SUBAGENT_DEPTH >= 1)"
                        .to_string(),
                );
            }
        }

        let include_all = args
            .get("include_all")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let serialize_snap = |snap: SanitizedOrchestratorSnapshot| -> Result<Value, String> {
            serde_json::to_value(&snap)
                .map_err(|err| format!("failed to serialize orchestrator snapshot: {err}"))
        };

        let serialize_compact = |snap: SanitizedOrchestratorSnapshot| -> Result<Value, String> {
            if include_all {
                return serialize_snap(snap);
            }
            if !snap.enabled {
                return Ok(Value::Null);
            }
            let cli: Vec<Value> = snap
                .cli_harnesses
                .iter()
                .filter(|h| h.enabled && (h.detected || h.is_custom))
                .map(|h| {
                    let models = if !h.allowed_models.is_empty() {
                        &h.allowed_models
                    } else {
                        &h.discovered_models
                    };
                    json!({
                        "id": h.id,
                        "name": h.name,
                        "kind": h.kind,
                        "role": h.role,
                        "version": h.version,
                        "default_model": h.default_model,
                        "models": models,
                        "providers": h.providers,
                        "mutates_workspace": h.mutates_workspace,
                    })
                })
                .collect();
            let api: Vec<Value> = snap
                .api_endpoints
                .iter()
                .filter(|e| e.enabled)
                .map(|e| {
                    let models = if !e.allowed_models.is_empty() {
                        &e.allowed_models
                    } else {
                        &e.discovered_models
                    };
                    json!({
                        "id": e.id,
                        "name": e.name,
                        "role": e.role,
                        "base_url": e.base_url,
                        "default_model": e.default_model,
                        "models": models,
                    })
                })
                .collect();
            Ok(json!({
                "enabled": snap.enabled,
                "enforcement_mode": snap.enforcement_mode,
                "max_parallel_runs": snap.max_parallel_runs,
                "default_timeout_sec": snap.default_timeout_sec,
                "idle_timeout_sec": snap.idle_timeout_sec,
                "custom_instructions": snap.custom_instructions,
                "cli_harnesses": cli,
                "api_endpoints": api,
            }))
        };

        match action.as_str() {
            "get" => serialize_compact(self.snapshot()),
            "set_enabled" => {
                let enabled = args
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| "enabled is required and must be a boolean".to_string())?;
                serialize_snap(self.set_enabled(enabled)?)
            }
            "update_settings" => {
                let max_parallel_runs = match args.get("max_parallel_runs") {
                    None => None,
                    Some(v) => Some(
                        v.as_u64()
                            .and_then(|n| usize::try_from(n).ok())
                            .ok_or_else(|| {
                                "max_parallel_runs must be a non-negative integer".to_string()
                            })?,
                    ),
                };
                let default_timeout_sec = match args.get("default_timeout_sec") {
                    None => None,
                    Some(v) => Some(v.as_u64().ok_or_else(|| {
                        "default_timeout_sec must be a non-negative integer".to_string()
                    })?),
                };
                let idle_timeout_sec = match args.get("idle_timeout_sec") {
                    None => None,
                    Some(v) => Some(v.as_u64().ok_or_else(|| {
                        "idle_timeout_sec must be a non-negative integer".to_string()
                    })?),
                };
                let custom_instructions = optional_nullable_str(args, "custom_instructions")?;
                let enforcement_mode = match args.get("enforcement_mode") {
                    None => None,
                    Some(Value::String(raw)) => {
                        Some(EnforcementMode::parse(raw).ok_or_else(|| {
                            format!("invalid enforcement_mode '{raw}'; expected 'advisory' or 'lease'")
                        })?)
                    }
                    Some(_) => {
                        return Err(
                            "enforcement_mode must be a string ('advisory' or 'lease')"
                                .to_string(),
                        )
                    }
                };
                serialize_snap(self.update_settings(
                    max_parallel_runs,
                    default_timeout_sec,
                    idle_timeout_sec,
                    custom_instructions,
                    enforcement_mode,
                )?)
            }
            "scan" => serialize_compact(self.scan_harnesses()?),
            "update_harness" => {
                let id = required_str(args, "id")?;
                let patch = HarnessUpdate {
                    name: optional_str(args, "name")?,
                    enabled: optional_bool(args, "enabled")?,
                    command: optional_str(args, "command")?,
                    args_template: optional_str_vec(args, "args_template")?,
                    prompt_via_stdin: optional_bool(args, "prompt_via_stdin")?,
                    allowed_models: optional_str_vec(args, "allowed_models")?,
                    default_model: optional_nullable_str(args, "default_model")?,
                    role: optional_role(args, "role")?,
                    mutates_workspace: optional_bool(args, "mutates_workspace")?,
                };
                serialize_snap(self.update_harness(&id, patch)?)
            }
            "add_custom_harness" => {
                let id = required_str(args, "id")?;
                let command = required_str(args, "command")?;
                let name = optional_str(args, "name")?
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| id.clone());
                let enabled = optional_bool(args, "enabled")?.unwrap_or(true);
                let args_template = optional_str_vec(args, "args_template")?.unwrap_or_default();
                let prompt_via_stdin = optional_bool(args, "prompt_via_stdin")?.unwrap_or(false);
                let allowed_models = optional_str_vec(args, "allowed_models")?
                    .unwrap_or_default()
                    .into_iter()
                    .map(|m| m.trim().to_string())
                    .filter(|m| !m.is_empty())
                    .collect();
                let default_model = optional_nullable_str(args, "default_model")?
                    .flatten()
                    .map(|m| m.trim().to_string())
                    .filter(|m| !m.is_empty());
                let role = optional_role(args, "role")?.unwrap_or_default();
                let mutates_workspace = optional_bool(args, "mutates_workspace")?.unwrap_or(true);

                let harness = CliHarnessConfig {
                    id,
                    name,
                    kind: CliHarnessKind::Custom,
                    enabled,
                    command,
                    version: None,
                    detected: true,
                    is_custom: true,
                    source: HarnessSource::Custom,
                    args_template,
                    prompt_via_stdin,
                    blocked_patterns: Vec::new(),
                    providers: Vec::new(),
                    discovered_models: Vec::new(),
                    models_updated_at_unix_ms: None,
                    allowed_models,
                    default_model,
                    role,
                    mutates_workspace,
                };
                serialize_snap(self.add_custom_harness(harness)?)
            }
            "remove_custom_harness" => {
                let id = required_str(args, "id")?;
                serialize_snap(self.delete_custom_harness(&id)?)
            }
            "upsert_api_endpoint" => {
                let id = required_str(args, "id")?;
                let existing = self
                    .read_cfg()
                    .api_endpoints
                    .iter()
                    .find(|e| e.id == id)
                    .cloned();

                let name = optional_str(args, "name")?
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| existing.as_ref().map(|e| e.name.clone()))
                    .unwrap_or_else(|| id.clone());
                let base_url = optional_str(args, "base_url")?
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| existing.as_ref().map(|e| e.base_url.clone()))
                    .ok_or_else(|| {
                        "base_url is required and must be a non-empty string".to_string()
                    })?;
                let api_key = optional_str(args, "api_key")?;
                let enabled = optional_bool(args, "enabled")?
                    .or_else(|| existing.as_ref().map(|e| e.enabled))
                    .unwrap_or(true);
                let allowed_models = optional_str_vec(args, "allowed_models")?
                    .or_else(|| existing.as_ref().map(|e| e.allowed_models.clone()))
                    .unwrap_or_default();
                let default_model = match optional_nullable_str(args, "default_model")? {
                    Some(v) => v,
                    None => existing.as_ref().and_then(|e| e.default_model.clone()),
                };
                let role = optional_role(args, "role")?
                    .or_else(|| existing.as_ref().map(|e| e.role))
                    .unwrap_or_default();
                let extra_headers = optional_string_map(args, "extra_headers")?;

                let mut snap = self.upsert_api_endpoint(ApiEndpointUpsert {
                    id: id.clone(),
                    name,
                    base_url,
                    api_key,
                    enabled,
                    discovered_models: None,
                    allowed_models,
                    default_model,
                    role,
                })?;
                if let Some(headers) = extra_headers {
                    snap = self.set_api_endpoint_extra_headers(&id, headers)?;
                }
                serialize_snap(snap)
            }
            "remove_api_endpoint" => {
                let id = required_str(args, "id")?;
                serialize_snap(self.delete_api_endpoint(&id)?)
            }
            "test_api_endpoint" => {
                let id = required_str(args, "id")?;
                let (latency_ms, model_count) = self.test_api_endpoint(&id)?;
                Ok(json!({
                    "ok": true,
                    "id": id,
                    "latency_ms": latency_ms,
                    "model_count": model_count,
                    "snapshot": self.snapshot(),
                }))
            }
            "reload_manifests" => {
                let report = self.reload_manifests()?;
                Ok(json!({
                    "ok": true,
                    "report": report,
                    "snapshot": self.snapshot(),
                }))
            }
            other => Err(format!(
                "unknown orchestrator_config action '{other}'; expected get, set_enabled, update_settings, scan, reload_manifests, update_harness, add_custom_harness, remove_custom_harness, upsert_api_endpoint, remove_api_endpoint, or test_api_endpoint"
            )),
        }
    }

    pub fn handle_lease(&self, policy: &NodePolicy, args: &Value) -> Result<Value, String> {
        let action = required_str(args, "action")?.to_ascii_lowercase();
        let origin = origin_arg(args);
        match action.as_str() {
            "create" => {
                if policy.read_only {
                    return Err(
                        "server is in read-only mode; orchestrator_lease creation is blocked"
                            .to_string(),
                    );
                }
                if current_subagent_depth() >= 1 {
                    return Err(
                        "nested orchestrator_lease mutation is blocked (RHM_SUBAGENT_DEPTH >= 1)"
                            .to_string(),
                    );
                }
                if !self.is_enabled() {
                    return Err("Orchestrator Mode is disabled on this node".to_string());
                }
                let label = optional_str(args, "label")?
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "subagent".to_string());
                let scope_paths = optional_str_vec(args, "scope_paths")?.unwrap_or_default();
                if !is_trusted_operator_origin(&origin) {
                    validate_remote_lease_scope_paths(policy, &scope_paths)?;
                }
                let allow_shell = optional_bool(args, "allow_shell")?.unwrap_or(false);
                if allow_shell {
                    ensure_shell_allowed(policy)?;
                }
                let ttl_sec = match args.get("ttl_sec") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(v.as_u64().ok_or_else(|| {
                        "ttl_sec must be a non-negative integer".to_string()
                    })?),
                };
                let lease = self
                    .leases
                    .create(label, scope_paths, allow_shell, ttl_sec)?;
                Ok(json!({
                    "ok": true,
                    "lease": lease,
                    "active_leases": self.leases.active_count(),
                }))
            }
            "list" => {
                if origin != "local" {
                    return Err(
                        "orchestrator_lease_protected: 'list' requires a local operator origin"
                            .to_string(),
                    );
                }
                let leases = self.leases.list();
                Ok(json!({
                    "count": leases.len(),
                    "leases": leases,
                }))
            }
            "revoke" => {
                if origin != "local" {
                    return Err(
                        "orchestrator_lease_protected: 'revoke' requires a local operator origin"
                            .to_string(),
                    );
                }
                if policy.read_only {
                    return Err(
                        "server is in read-only mode; orchestrator_lease revocation is blocked"
                            .to_string(),
                    );
                }
                if current_subagent_depth() >= 1 {
                    return Err(
                        "nested orchestrator_lease mutation is blocked (RHM_SUBAGENT_DEPTH >= 1)"
                            .to_string(),
                    );
                }
                let lease_id = required_str(args, "lease_id")?;
                let revoked = self
                    .leases
                    .revoke(&lease_id)
                    .ok_or_else(|| format!("write lease not found: {lease_id}"))?;
                Ok(json!({
                    "ok": true,
                    "revoked": revoked,
                    "active_leases": self.leases.active_count(),
                }))
            }
            "revoke_all" => {
                if origin != "local" {
                    return Err(
                        "orchestrator_lease_protected: 'revoke_all' requires a local operator origin"
                            .to_string(),
                    );
                }
                if policy.read_only {
                    return Err(
                        "server is in read-only mode; orchestrator_lease revocation is blocked"
                            .to_string(),
                    );
                }
                if current_subagent_depth() >= 1 {
                    return Err(
                        "nested orchestrator_lease mutation is blocked (RHM_SUBAGENT_DEPTH >= 1)"
                            .to_string(),
                    );
                }
                let revoked_count = self.leases.revoke_all();
                Ok(json!({
                    "ok": true,
                    "revoked_count": revoked_count,
                    "active_leases": 0,
                }))
            }
            other => Err(format!(
                "unknown orchestrator_lease action '{other}'; expected create, list, revoke, or revoke_all"
            )),
        }
    }
}

// ---------------------------------------------------------------------------
// Internal dispatch parsing & policy enforcement
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct DispatchTaskSpec {
    prompt: String,
    target_id: Option<String>,
    role: Option<AgentRole>,
    model: Option<String>,
    cwd: PathBuf,
    timeout_sec: u64,
    idle_timeout_sec: u64,
    read_only: bool,
    worktree: bool,
    base_ref: Option<String>,
    keep_worktree: bool,
    execution_mode: Option<HttpExecutionMode>,
    max_turns: usize,
    system_prompt: Option<String>,
    resume_run_id: Option<String>,
}

enum ResolvedTarget {
    Cli {
        harness: CliHarnessConfig,
        model: Option<String>,
    },
    Api {
        endpoint: ApiEndpointConfig,
        model: String,
    },
}

fn parse_dispatch_tasks(
    args: &Value,
    policy: &NodePolicy,
    default_cwd: &Path,
    cfg: &OrchestratorConfig,
) -> Result<Vec<DispatchTaskSpec>, String> {
    if let Some(tasks_val) = args.get("tasks").and_then(Value::as_array) {
        if tasks_val.is_empty() {
            return Err("tasks array must not be empty".to_string());
        }
        if tasks_val.len() > MAX_DISPATCH_TASKS {
            return Err(format!(
                "too many tasks in single dispatch (max {MAX_DISPATCH_TASKS})"
            ));
        }
        let mut specs = Vec::with_capacity(tasks_val.len());
        for item in tasks_val {
            specs.push(parse_single_task(item, args, policy, default_cwd, cfg)?);
        }
        Ok(specs)
    } else {
        Ok(vec![parse_single_task(
            args,
            args,
            policy,
            default_cwd,
            cfg,
        )?])
    }
}

fn parse_single_task(
    obj: &Value,
    top_args: &Value,
    policy: &NodePolicy,
    default_cwd: &Path,
    cfg: &OrchestratorConfig,
) -> Result<DispatchTaskSpec, String> {
    let resume_run_id = match obj
        .get("resume_run_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(session_store::sanitize_run_id(raw)?),
        None => None,
    };
    let prompt = if resume_run_id.is_some() {
        obj.get("prompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string()
    } else {
        required_str(obj, "prompt")?
    };
    let target_id = obj
        .get("target")
        .or_else(|| obj.get("target_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let role = match obj
        .get("role")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(AgentRole::parse(raw).ok_or_else(|| {
            format!("invalid role '{raw}'; expected fast, coding, review, or reasoning")
        })?),
        None => None,
    };
    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let cwd = if obj.get("cwd").is_some() {
        resolve_cwd(policy, obj)?
    } else {
        default_cwd.to_path_buf()
    };
    let timeout_sec = obj
        .get("timeout_sec")
        .and_then(Value::as_u64)
        .unwrap_or(cfg.default_timeout_sec)
        .clamp(MIN_TIMEOUT_SEC, MAX_TIMEOUT_SEC_CAP);
    let idle_timeout_sec = cfg
        .idle_timeout_sec
        .clamp(MIN_TIMEOUT_SEC, MAX_TIMEOUT_SEC_CAP);
    let read_only = obj
        .get("read_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let worktree = obj
        .get("worktree")
        .or_else(|| top_args.get("worktree"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let base_ref = obj
        .get("base_ref")
        .or_else(|| top_args.get("base_ref"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let keep_worktree = obj
        .get("keep_worktree")
        .or_else(|| top_args.get("keep_worktree"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let execution_mode = match obj
        .get("execution_mode")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(HttpExecutionMode::parse(raw)?),
        None => None,
    };
    let max_turns = obj
        .get("max_turns")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_TOOL_USE_MAX_TURNS as u64)
        .clamp(1, MAX_TOOL_USE_TURNS as u64) as usize;
    let system_prompt = obj
        .get("system_prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    Ok(DispatchTaskSpec {
        prompt,
        target_id,
        role,
        model,
        cwd,
        timeout_sec,
        idle_timeout_sec,
        read_only,
        worktree,
        base_ref,
        keep_worktree,
        execution_mode,
        max_turns,
        system_prompt,
        resume_run_id,
    })
}

fn resolve_dispatch_target(
    cfg: &OrchestratorConfig,
    policy: &NodePolicy,
    spec: &DispatchTaskSpec,
) -> Result<ResolvedTarget, String> {
    if let Some(raw_target) = &spec.target_id {
        let (kind_hint, id) = if let Some(rest) = raw_target.strip_prefix("cli:") {
            (Some("cli"), rest)
        } else if let Some(rest) = raw_target.strip_prefix("api:") {
            (Some("api"), rest)
        } else {
            (None, raw_target.as_str())
        };

        if kind_hint != Some("api") {
            if let Some(h) = cfg.cli_harnesses.iter().find(|h| h.id == id) {
                return validate_cli_target(h, policy, spec.read_only, spec.model.as_deref());
            }
        }
        if kind_hint != Some("cli") {
            if let Some(ep) = cfg.api_endpoints.iter().find(|e| e.id == id) {
                return validate_api_target(ep, spec.model.as_deref());
            }
        }
        return Err(format!("orchestrator target not found: '{raw_target}'"));
    }

    // Role-based routing: prefer enabled CLI harnesses (when shell & policy allow),
    // then enabled API endpoints matching the requested role (or any enabled target).
    let wanted_role = spec.role.unwrap_or(AgentRole::Coding);

    if policy.allow_shell {
        for h in cfg
            .cli_harnesses
            .iter()
            .filter(|h| h.enabled && h.detected && h.role == wanted_role)
        {
            if let Ok(resolved) =
                validate_cli_target(h, policy, spec.read_only, spec.model.as_deref())
            {
                return Ok(resolved);
            }
        }
    }

    for ep in cfg
        .api_endpoints
        .iter()
        .filter(|e| e.enabled && e.role == wanted_role)
    {
        if let Ok(resolved) = validate_api_target(ep, spec.model.as_deref()) {
            return Ok(resolved);
        }
    }

    // Fallback to any enabled target if no exact role match succeeded.
    if policy.allow_shell {
        for h in cfg.cli_harnesses.iter().filter(|h| h.enabled && h.detected) {
            if let Ok(resolved) =
                validate_cli_target(h, policy, spec.read_only, spec.model.as_deref())
            {
                return Ok(resolved);
            }
        }
    }
    for ep in cfg.api_endpoints.iter().filter(|e| e.enabled) {
        if let Ok(resolved) = validate_api_target(ep, spec.model.as_deref()) {
            return Ok(resolved);
        }
    }

    Err(format!(
        "no enabled, policy-compliant CLI harness or API endpoint available for role '{}'",
        wanted_role.as_str()
    ))
}

fn validate_cli_target(
    harness: &CliHarnessConfig,
    policy: &NodePolicy,
    task_read_only: bool,
    requested_model: Option<&str>,
) -> Result<ResolvedTarget, String> {
    let sandbox = crate::node_tools::active_sandbox_state();
    validate_cli_target_with_sandbox(
        harness,
        policy,
        task_read_only,
        requested_model,
        sandbox.as_ref(),
    )
}

fn validate_cli_target_with_sandbox(
    harness: &CliHarnessConfig,
    policy: &NodePolicy,
    task_read_only: bool,
    requested_model: Option<&str>,
    sandbox: Option<&crate::node_tools::SandboxState>,
) -> Result<ResolvedTarget, String> {
    if !harness.enabled {
        return Err(format!("CLI harness '{}' is disabled", harness.id));
    }
    if !harness.detected && !harness.is_custom {
        return Err(format!(
            "CLI harness '{}' is not detected on this host",
            harness.id
        ));
    }
    if !policy.allow_shell {
        return Err(format!(
            "shell access is disabled on this node; cannot run CLI harness '{}'",
            harness.id
        ));
    }
    let is_builtin = !harness.is_custom && harness.source == HarnessSource::Builtin;
    let supports_read_only_sandbox =
        is_builtin && matches!(harness.kind, CliHarnessKind::Codex | CliHarnessKind::Dsh);
    // Non-builtin/custom harnesses self-declare `mutates_workspace`; never trust
    // a manifest/operator claiming false to bypass read-only enforcement.
    let effective_mutates = harness.mutates_workspace || !is_builtin;
    if policy.read_only && effective_mutates && !supports_read_only_sandbox {
        return Err(format!(
            "server is in read-only mode; mutating CLI harness '{}' is blocked",
            harness.id
        ));
    }
    if !policy.read_only && task_read_only && effective_mutates && !supports_read_only_sandbox {
        return Err(format!(
            "task requested read_only=true, but CLI harness '{}' has no read-only sandbox",
            harness.id
        ));
    }
    let sandbox_enabled = sandbox.is_some_and(|s| s.enabled);
    let non_containerized_sandbox = sandbox.is_some_and(|s| s.enabled && s.container.is_empty());
    let effective_read_only = policy.read_only || task_read_only;
    if non_containerized_sandbox {
        if !policy.read_only {
            ensure_shell_allowed(policy)?;
        }
        return Err(
            "sandbox_shell_blocked: shell execution is disabled while workspace \
sandbox is active without a container runtime"
                .to_string(),
        );
    }
    if !effective_read_only || (sandbox_enabled && !policy.read_only) {
        ensure_shell_allowed(policy)?;
    }
    let model = harness.check_model_allowed(requested_model)?;
    Ok(ResolvedTarget::Cli {
        harness: harness.clone(),
        model,
    })
}

fn validate_api_target(
    endpoint: &ApiEndpointConfig,
    requested_model: Option<&str>,
) -> Result<ResolvedTarget, String> {
    if !endpoint.enabled {
        return Err(format!("API endpoint '{}' is disabled", endpoint.id));
    }
    let _ = validate_endpoint_url(&endpoint.base_url)?;
    let model = endpoint.resolve_model(requested_model)?;
    Ok(ResolvedTarget::Api {
        endpoint: endpoint.clone(),
        model,
    })
}

fn current_subagent_depth() -> u32 {
    std::env::var("RHM_SUBAGENT_DEPTH")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(0)
}

fn required_str(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| format!("{key} is required and must be a non-empty string"))
}

/// Caller origin stamped by the gateway/local surfaces. Missing origins are
/// treated as the remote model (matching `node_tools.rs`), never as a trusted
/// local operator.
fn origin_arg(args: &Value) -> String {
    args.get("_origin")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|origin| !origin.is_empty())
        .unwrap_or("mcp")
        .to_ascii_lowercase()
}

/// Only the local console and the authenticated web cabinet are trusted
/// operator surfaces. Any other `_origin` value (including unknown or forged
/// strings) is treated as an untrusted remote caller.
fn is_trusted_operator_origin(origin: &str) -> bool {
    matches!(origin, "local" | "web")
}

/// Remote callers may only mint leases scoped to concrete paths strictly inside
/// the workspace. Empty, trivial, wildcard, or escaping scopes would grant
/// workspace-wide write access, so reject them.
fn validate_remote_lease_scope_paths(
    policy: &NodePolicy,
    scope_paths: &[String],
) -> Result<(), String> {
    if scope_paths.is_empty() {
        return Err(
            "scope_paths is required for remote orchestrator_lease creation; \
empty scope_paths would grant workspace-wide write access"
                .to_string(),
        );
    }
    let workspace_root = canonicalize_lossy(&policy.workspace);
    for entry in scope_paths {
        let trimmed = entry.trim();
        if matches!(trimmed, "" | "." | "./" | ".\\" | "/" | "\\" | "*" | "**")
            || trimmed.contains('*')
        {
            return Err(format!(
                "invalid scope_paths entry '{entry}' for remote orchestrator_lease creation; \
wildcard or workspace-root scopes are not allowed"
            ));
        }
        let resolved = canonicalize_lossy(&policy.resolve_path(trimmed));
        if !path_contains(&workspace_root, &resolved) || path_contains(&resolved, &workspace_root) {
            return Err(format!(
                "invalid scope_paths entry '{entry}' for remote orchestrator_lease creation; \
scope must resolve strictly inside the workspace"
            ));
        }
    }
    Ok(())
}

fn optional_str(args: &Value, key: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("{key} must be a string")),
    }
}

fn optional_nullable_str(args: &Value, key: &str) -> Result<Option<Option<String>>, String> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(s)) => Ok(Some(Some(s.clone()))),
        Some(_) => Err(format!("{key} must be a string or null")),
    }
}

fn optional_bool(args: &Value, key: &str) -> Result<Option<bool>, String> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("{key} must be a boolean")),
    }
}

fn optional_str_vec(args: &Value, key: &str) -> Result<Option<Vec<String>>, String> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let s = item
                    .as_str()
                    .ok_or_else(|| format!("{key} must be an array of strings"))?;
                out.push(s.to_string());
            }
            Ok(Some(out))
        }
        Some(_) => Err(format!("{key} must be an array of strings")),
    }
}

fn optional_role(args: &Value, key: &str) -> Result<Option<AgentRole>, String> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::String(s)) => AgentRole::parse(s).map(Some).ok_or_else(|| {
            format!("invalid role '{s}'; expected fast, coding, review, or reasoning")
        }),
        Some(_) => Err(format!("{key} must be a string")),
    }
}

fn optional_string_map(
    args: &Value,
    key: &str,
) -> Result<Option<BTreeMap<String, String>>, String> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::Object(map)) => {
            let mut out = BTreeMap::new();
            for (k, v) in map {
                let val = v
                    .as_str()
                    .ok_or_else(|| format!("{key}.{k} must be a string"))?;
                out.insert(k.clone(), val.to_string());
            }
            Ok(Some(out))
        }
        Some(_) => Err(format!(
            "{key} must be an object mapping strings to strings"
        )),
    }
}

// ---------------------------------------------------------------------------
// Global singleton & public facade for rhm-node / rhm-desktop / tools.rs
// ---------------------------------------------------------------------------

static ORCHESTRATOR_RUNTIME: OnceLock<OrchestratorRuntime> = OnceLock::new();

pub fn global_runtime() -> &'static OrchestratorRuntime {
    ORCHESTRATOR_RUNTIME.get_or_init(OrchestratorRuntime::from_default_path)
}

pub fn is_enabled() -> bool {
    global_runtime().is_enabled()
}

pub fn enforcement_mode() -> EnforcementMode {
    global_runtime().enforcement_mode()
}

pub fn leases() -> &'static LeaseManager {
    global_runtime().leases()
}

pub fn state_revision() -> u64 {
    global_runtime().state_revision()
}

pub fn snapshot() -> SanitizedOrchestratorSnapshot {
    global_runtime().snapshot()
}

pub fn set_enabled(enabled: bool) -> Result<SanitizedOrchestratorSnapshot, String> {
    global_runtime().set_enabled(enabled)
}

pub fn update_settings(
    max_parallel_runs: Option<usize>,
    default_timeout_sec: Option<u64>,
    idle_timeout_sec: Option<u64>,
    custom_instructions: Option<Option<String>>,
    enforcement_mode: Option<EnforcementMode>,
) -> Result<SanitizedOrchestratorSnapshot, String> {
    global_runtime().update_settings(
        max_parallel_runs,
        default_timeout_sec,
        idle_timeout_sec,
        custom_instructions,
        enforcement_mode,
    )
}

pub fn scan_harnesses() -> Result<SanitizedOrchestratorSnapshot, String> {
    global_runtime().scan_harnesses()
}

pub fn reload_manifests() -> Result<ManifestApplyReport, String> {
    global_runtime().reload_manifests()
}

pub fn update_harness(
    id: &str,
    patch: HarnessUpdate,
) -> Result<SanitizedOrchestratorSnapshot, String> {
    global_runtime().update_harness(id, patch)
}

pub fn add_custom_harness(cfg: CliHarnessConfig) -> Result<SanitizedOrchestratorSnapshot, String> {
    global_runtime().add_custom_harness(cfg)
}

pub fn delete_custom_harness(id: &str) -> Result<SanitizedOrchestratorSnapshot, String> {
    global_runtime().delete_custom_harness(id)
}

pub fn upsert_api_endpoint(
    upsert: ApiEndpointUpsert,
) -> Result<SanitizedOrchestratorSnapshot, String> {
    global_runtime().upsert_api_endpoint(upsert)
}

pub fn set_api_endpoint_extra_headers(
    id: &str,
    extra_headers: BTreeMap<String, String>,
) -> Result<SanitizedOrchestratorSnapshot, String> {
    global_runtime().set_api_endpoint_extra_headers(id, extra_headers)
}

pub fn delete_api_endpoint(id: &str) -> Result<SanitizedOrchestratorSnapshot, String> {
    global_runtime().delete_api_endpoint(id)
}

pub fn fetch_endpoint_models(endpoint_id: &str) -> Result<Vec<String>, String> {
    global_runtime().fetch_endpoint_models(endpoint_id)
}

pub fn test_api_endpoint(endpoint_id: &str) -> Result<(u64, usize), String> {
    global_runtime().test_api_endpoint(endpoint_id)
}

pub fn cancel_run(run_id: &str) -> Result<SubagentRunSnapshot, String> {
    global_runtime().cancel_run(run_id)
}

pub fn clear_finished_runs() -> usize {
    global_runtime().clear_finished_runs()
}

pub fn set_event_hook(hook: Option<RunEventHook>) {
    global_runtime().set_event_hook(hook);
}

pub fn list_runs(limit: usize, batch_id: Option<&str>) -> Vec<SubagentRunSnapshot> {
    global_runtime().list_runs(limit, batch_id)
}

pub fn list_run_summaries(limit: usize, max_actions_tail: usize) -> Vec<SubagentRunSummary> {
    global_runtime().list_run_summaries(limit, max_actions_tail)
}

pub fn read_run_actions(run_id: &str) -> Vec<RunAction> {
    global_runtime().read_run_actions(run_id)
}

pub fn mark_runs_seen(run_ids: &[String]) -> usize {
    global_runtime().mark_runs_seen(run_ids)
}

pub fn worktree_diff(job_id: &str, max_chars: usize) -> Result<Value, String> {
    global_runtime().worktree_diff(job_id, max_chars)
}

pub fn worktree_cleanup(
    job_id: Option<&str>,
    repo_root: Option<&Path>,
    prune_orphans: bool,
) -> Result<Value, String> {
    global_runtime().worktree_cleanup(job_id, repo_root, prune_orphans)
}

fn run_git_query(cwd: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = Command::new("git");
    let null_dev = if cfg!(windows) { "NUL" } else { "/dev/null" };
    for key in [
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG_COUNT",
        "GIT_EXTERNAL_DIFF",
        "GIT_SSH_COMMAND",
        "GIT_PAGER",
        "GIT_ASKPASS",
    ] {
        cmd.env_remove(key);
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_dev)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            &format!("core.hooksPath={null_dev}"),
            "-c",
            "core.pager=cat",
            "-c",
            "diff.external=",
            "-c",
            "core.sshCommand=false",
            "-c",
            "credential.helper=",
            "-c",
            "protocol.ext.allow=never",
            "-C",
        ])
        .arg(cwd)
        .args(args);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let out = cmd.output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn resolve_repo_root_for_cleanup(
    repo_root: Option<&Path>,
    worktree_path: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(root) = repo_root {
        if let Some(top) = run_git_query(root, &["rev-parse", "--show-toplevel"]) {
            return Some(PathBuf::from(top));
        }
        if root.exists() {
            return Some(root.to_path_buf());
        }
    }
    if let Some(wt) = worktree_path {
        if wt.exists() {
            if let Some(common_raw) = run_git_query(wt, &["rev-parse", "--git-common-dir"]) {
                let common = PathBuf::from(&common_raw);
                let resolved_common = if common.is_absolute() {
                    common
                } else {
                    wt.join(common)
                };
                if let Some(parent) = resolved_common.parent() {
                    return Some(parent.to_path_buf());
                }
            }
        }
        if let Some(parent) = wt.parent().and_then(Path::parent) {
            return Some(parent.to_path_buf());
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        if let Some(top) = run_git_query(&cwd, &["rev-parse", "--show-toplevel"]) {
            return Some(PathBuf::from(top));
        }
    }
    None
}

pub fn build_initialize_instructions(policy: &NodePolicy) -> Option<String> {
    global_runtime().build_initialize_instructions(policy)
}

pub fn health_summary() -> Value {
    global_runtime().health_summary()
}

// ---------------------------------------------------------------------------
// MCP tool schemas & dispatchers
// ---------------------------------------------------------------------------

pub fn orchestrator_config_tool_definition() -> ToolDefinition {
    ToolDefinition {
        name: "orchestrator_config",
        description: "Inspect or configure Orchestrator Mode remotely: toggle enabled ON/OFF, update settings (including enforcement_mode), list all providers/harnesses/models (including disabled/undetected), scan host harnesses, configure built-in/custom CLI harnesses, or add/update/test/remove API endpoints.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": [
                        "get",
                        "set_enabled",
                        "update_settings",
                        "scan",
                        "reload_manifests",
                        "update_harness",
                        "add_custom_harness",
                        "remove_custom_harness",
                        "upsert_api_endpoint",
                        "remove_api_endpoint",
                        "test_api_endpoint"
                    ]
                },
                "enabled": { "type": "boolean" },
                "max_parallel_runs": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_PARALLEL_RUNS_CAP
                },
                "default_timeout_sec": {
                    "type": "integer",
                    "minimum": MIN_TIMEOUT_SEC,
                    "maximum": MAX_TIMEOUT_SEC_CAP
                },
                "idle_timeout_sec": {
                    "type": "integer",
                    "minimum": MIN_TIMEOUT_SEC,
                    "maximum": MAX_TIMEOUT_SEC_CAP,
                    "description": "Inactivity timeout in seconds for CLI subagents with no stdout/stderr output (0 = disabled, default 0)."
                },
                "include_all": {
                    "type": "boolean",
                    "description": "When true on 'get' or 'scan', return the full catalog including disabled/undetected harnesses and discovered models (default false: returns null when disabled, or compact enabled-only config when enabled)."
                },
                "custom_instructions": { "type": ["string", "null"] },
                "enforcement_mode": {
                    "type": "string",
                    "enum": ["lease", "advisory"],
                    "description": "Enforcement policy for direct mutating tools while Orchestrator Mode is enabled ('lease' [default] = require scoped lease_id or orchestrator_dispatch; 'advisory' = warn only)."
                },
                "id": { "type": "string" },
                "name": { "type": "string" },
                "command": { "type": "string" },
                "args_template": {
                    "type": "array",
                    "items": { "type": "string" }
                },
                "prompt_via_stdin": { "type": "boolean" },
                "allowed_models": {
                    "type": "array",
                    "items": { "type": "string" }
                },
                "default_model": { "type": ["string", "null"] },
                "role": {
                    "type": "string",
                    "enum": ["fast", "coding", "review", "reasoning"]
                },
                "mutates_workspace": { "type": "boolean" },
                "base_url": { "type": "string" },
                "api_key": { "type": "string" },
                "extra_headers": {
                    "type": "object",
                    "additionalProperties": { "type": "string" }
                }
            },
            "required": ["action"],
            "additionalProperties": false
        }),
    }
}

pub fn orchestrator_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "orchestrator_status",
            description: "Inspect Orchestrator Mode status, enabled CLI harnesses, sanitized API endpoints, policy constraints, and active run counts.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "include_disabled": {
                        "type": "boolean",
                        "description": "Include disabled/undetected targets and full discovered model catalogs (default false)."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "orchestrator_dispatch",
            description: "[PRIMARY — ORCHESTRATOR MODE ON] Dispatch one or more subagent tasks to enabled CLI harnesses or OpenAI-compatible HTTP API endpoints with policy and model allowlist enforcement; pair alongside host native-model subagents as equal peers in a unified subagent pool.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "prompt": { "type": "string" },
                    "target": { "type": "string", "description": "Optional target id (e.g. 'codex', 'cli:claude', 'api:local')." },
                    "role": { "type": "string", "enum": ["fast", "coding", "review", "reasoning"] },
                    "model": { "type": "string" },
                    "cwd": { "type": "string" },
                    "timeout_sec": { "type": "integer", "minimum": 0, "maximum": 86400, "description": "Optional hard wall-clock timeout in seconds (0 = unlimited, default 0). Omit unless you explicitly need a hard cutoff; hung processes are protected by idle_timeout_sec." },
                    "read_only": { "type": "boolean" },
                    "worktree": { "type": "boolean", "description": "Isolate the run in its own sibling .rhm-worktrees/ Git worktree (blocked in read_only mode)." },
                    "base_ref": { "type": "string", "description": "Optional Git ref/commit for the worktree base (defaults to HEAD)." },
                    "keep_worktree": { "type": "boolean", "default": true, "description": "Keep the worktree after completion (when false, clean worktrees with no changes are auto-removed)." },
                    "execution_mode": { "type": "string", "enum": ["prompt_response", "tool_use"] },
                    "max_turns": { "type": "integer", "minimum": 1, "maximum": MAX_TOOL_USE_TURNS },
                    "system_prompt": { "type": "string" },
                    "resume_run_id": { "type": "string", "description": "Optional prior HTTP subagent run_id to resume from persisted session history." },
                    "wait": { "type": "boolean" },
                    "wait_ms": { "type": "integer", "minimum": 0, "maximum": MAX_WAIT_MS, "description": "Atomic MCP wait budget in milliseconds (clamped to 50_000 ms; decoupled from timeout_sec)." },
                    "tasks": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "prompt": { "type": "string" },
                                "target": { "type": "string" },
                                "role": { "type": "string", "enum": ["fast", "coding", "review", "reasoning"] },
                                "model": { "type": "string" },
                                "cwd": { "type": "string" },
                                "timeout_sec": { "type": "integer", "minimum": 0, "maximum": 86400, "description": "Optional hard wall-clock timeout in seconds (0 = unlimited, default 0). Omit unless you explicitly need a hard cutoff; hung processes are protected by idle_timeout_sec." },
                                "read_only": { "type": "boolean" },
                                "worktree": { "type": "boolean" },
                                "base_ref": { "type": "string" },
                                "keep_worktree": { "type": "boolean", "default": true },
                                "execution_mode": { "type": "string", "enum": ["prompt_response", "tool_use"] },
                                "max_turns": { "type": "integer", "minimum": 1, "maximum": MAX_TOOL_USE_TURNS },
                                "system_prompt": { "type": "string" },
                                "resume_run_id": { "type": "string", "description": "Optional prior HTTP subagent run_id to resume from persisted session history." }
                            },
                            "required": ["prompt"]
                        }
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "orchestrator_jobs",
            description: "List, wait on (`wait`, `wait_all`, `wait_any` for batch waiting under the 60s MCP timeout), read paginated output from, cancel, or clear Orchestrator Mode subagent runs.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "output", "wait", "wait_all", "wait_any", "cancel", "clear", "worktree_diff", "worktree_cleanup", "mark_seen", "actions"] },
                    "run_id": { "type": "string" },
                    "job_id": { "type": "string" },
                    "batch_id": { "type": "string" },
                    "job_ids": { "type": "array", "items": { "type": "string" } },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 64 },
                    "actions_limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 100 },
                    "wait_ms": { "type": "integer", "minimum": 0, "maximum": MAX_WAIT_MS, "default": DEFAULT_WAIT_MS },
                    "cursor": { "type": "integer", "minimum": 0 },
                    "max_chars": { "type": "integer", "minimum": 1 },
                    "prune_orphans": { "type": "boolean", "description": "When true on worktree_cleanup, prune orphaned worktrees and rhm/* branches." }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "orchestrator_lease",
            description: "Mint, list, or revoke short-lived scoped write leases for native-model subagents when enforcement_mode is 'lease'.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["create", "list", "revoke", "revoke_all"]
                    },
                    "label": {
                        "type": "string",
                        "description": "Short human-readable label for the subagent or task."
                    },
                    "scope_paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Allowed relative or absolute path prefixes (empty = entire workspace)."
                    },
                    "allow_shell": {
                        "type": "boolean",
                        "default": false,
                        "description": "Whether bash_exec/run_job are permitted under this lease (default false)."
                    },
                    "ttl_sec": {
                        "type": "integer",
                        "minimum": MIN_LEASE_TTL_SEC,
                        "maximum": MAX_LEASE_TTL_SEC,
                        "description": "Lease lifetime in seconds (default 600, clamped 30..=3600)."
                    },
                    "lease_id": {
                        "type": "string",
                        "description": "Lease ID to revoke (required for action='revoke')."
                    }
                },
                "required": ["action"],
                "additionalProperties": false
            }),
        },
    ]
}

/// Trigger a non-blocking background refresh for any detected built-in CLI
/// harnesses whose cached model list is missing or older than
/// `DEFAULT_MODEL_CACHE_TTL_MS` (6 hours). Safe to call frequently.
pub fn maybe_refresh_stale_models_async() {
    let rt = global_runtime();
    if !rt.is_enabled() {
        return;
    }
    let stale = rt.stale_harness_kinds(DEFAULT_MODEL_CACHE_TTL_MS);
    if stale.is_empty() {
        return;
    }
    if rt
        .refresh_in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let _ = thread::Builder::new()
        .name("rhm-model-refresh".to_string())
        .spawn(move || {
            let _ = rt.refresh_harness_kinds(&stale);
            rt.refresh_in_flight.store(false, Ordering::Release);
        });
}

pub fn tool_orchestrator_config(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    global_runtime().handle_config(policy, args)
}

pub fn tool_orchestrator_lease(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    global_runtime().handle_lease(policy, args)
}

pub fn tool_orchestrator_status(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    maybe_refresh_stale_models_async();
    global_runtime().handle_status(policy, args)
}

pub fn tool_orchestrator_dispatch(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    maybe_refresh_stale_models_async();
    global_runtime().handle_dispatch(policy, args)
}

pub async fn tool_orchestrator_dispatch_async(
    policy: &NodePolicy,
    args: &Value,
) -> Result<Value, String> {
    maybe_refresh_stale_models_async();
    global_runtime().handle_dispatch_async(policy, args).await
}

fn block_on_orchestrator<F: std::future::Future>(fut: F) -> F::Output {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread {
            return tokio::task::block_in_place(|| handle.block_on(fut));
        }
    }
    static FALLBACK_RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    let rt = FALLBACK_RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_time()
            .thread_name("rhm-orch-wait")
            .build()
            .expect("failed to initialize fallback tokio runtime for orchestrator_jobs")
    });
    rt.block_on(fut)
}

pub fn tool_orchestrator_jobs(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    global_runtime().handle_jobs(policy, args)
}

pub async fn tool_orchestrator_jobs_async(
    policy: &NodePolicy,
    args: &Value,
) -> Result<Value, String> {
    global_runtime().handle_jobs_async(policy, args).await
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;

    use super::*;
    use crate::orchestrator::config::{load_config_from, save_config_to, validate_endpoint_url};
    use crate::orchestrator::discovery::{
        parse_agy_models_tsv, parse_claude_settings_json, parse_codex_config_toml,
        parse_copilot_help_models, parse_endpoint_models_json, parse_kimi_config_toml,
        parse_omp_models_json, parse_opencode_auth_providers, parse_opencode_config_json,
        redact_secret,
    };
    use crate::orchestrator::runner_cli::build_cli_invocation;
    use crate::orchestrator::runner_http::is_subagent_tool_allowed;
    use crate::orchestrator::runs::{RunEvent, RunStatus, MAX_RUNS};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("rhm-orch-{label}-{}-{seq}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn sample_cli_harness(id: &str, kind: CliHarnessKind) -> CliHarnessConfig {
        CliHarnessConfig {
            id: id.to_string(),
            name: id.to_string(),
            kind,
            enabled: true,
            command: id.to_string(),
            version: Some("1.0.0".to_string()),
            detected: true,
            is_custom: kind == CliHarnessKind::Custom,
            source: if kind == CliHarnessKind::Custom {
                HarnessSource::Custom
            } else {
                HarnessSource::Builtin
            },
            args_template: Vec::new(),
            prompt_via_stdin: kind == CliHarnessKind::Codex,
            blocked_patterns: Vec::new(),
            providers: Vec::new(),
            discovered_models: vec!["model-a".to_string(), "model-b".to_string()],
            models_updated_at_unix_ms: Some(now_unix_ms()),
            allowed_models: Vec::new(),
            default_model: Some("model-a".to_string()),
            role: AgentRole::Coding,
            mutates_workspace: true,
        }
    }

    #[test]
    fn config_persistence_and_secret_masking() {
        let dir = TempDir::new("config");
        let cfg_path = dir.path.join("orchestrator.json");

        let mut cfg = OrchestratorConfig {
            enabled: true,
            max_parallel_runs: 99,        // should clamp to 8
            default_timeout_sec: 100_000, // should clamp to MAX_TIMEOUT_SEC_CAP (86400)
            idle_timeout_sec: 100_000,    // should clamp to MAX_TIMEOUT_SEC_CAP (86400)
            custom_instructions: Some("Prefer fast models for triage.".to_string()),
            cli_harnesses: vec![sample_cli_harness("codex", CliHarnessKind::Codex)],
            api_endpoints: vec![ApiEndpointConfig {
                id: "local-vllm".to_string(),
                name: "Local vLLM".to_string(),
                base_url: "http://127.0.0.1:8000/v1".to_string(),
                api_key: Some("sk-super-secret-token-9876".to_string()),
                extra_headers: Default::default(),
                enabled: true,
                discovered_models: vec!["qwen-2.5".to_string()],
                allowed_models: vec!["qwen-2.5".to_string()],
                default_model: Some("qwen-2.5".to_string()),
                default_execution_mode: None,
                role: AgentRole::Fast,
                last_test_ok: Some(true),
                last_test_latency_ms: Some(42),
                last_error: None,
            }],
            ..OrchestratorConfig::default()
        };

        // Manual Debug must redact api_key.
        let debug_str = format!("{:?}", cfg.api_endpoints[0]);
        assert!(!debug_str.contains("sk-super-secret-token-9876"));
        assert!(debug_str.contains("<redacted>"));

        save_config_to(&cfg_path, &cfg).expect("save config");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let loaded = load_config_from(&cfg_path).expect("load config");
        assert!(loaded.enabled);
        assert_eq!(loaded.max_parallel_runs, MAX_PARALLEL_RUNS_CAP);
        assert_eq!(loaded.default_timeout_sec, MAX_TIMEOUT_SEC_CAP);
        assert_eq!(loaded.idle_timeout_sec, MAX_TIMEOUT_SEC_CAP);
        assert_eq!(
            loaded.api_endpoints[0].api_key.as_deref(),
            Some("sk-super-secret-token-9876")
        );

        let snap = loaded.to_sanitized_snapshot(7);
        let snap_json = serde_json::to_string(&snap).expect("serialize snapshot");
        assert!(!snap_json.contains("sk-super-secret-token-9876"));
        assert!(snap.api_endpoints[0].has_api_key);
        assert_eq!(
            snap.api_endpoints[0].api_key_hint.as_deref(),
            Some("sk-...9876")
        );

        // Short key hint masks completely.
        cfg.api_endpoints[0].api_key = Some("short".to_string());
        assert_eq!(cfg.api_endpoints[0].api_key_hint().as_deref(), Some("****"));

        // Redact helper strips secrets from error text.
        let redacted = redact_secret(
            "auth failed with sk-super-secret-token-9876 on host",
            Some("sk-super-secret-token-9876"),
        );
        assert!(!redacted.contains("sk-super-secret-token-9876"));
        assert!(redacted.contains("<redacted>"));
    }

    #[test]
    fn url_validation_allows_https_and_loopback_http_only() {
        assert_eq!(
            validate_endpoint_url("https://api.openai.com/v1/").unwrap(),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            validate_endpoint_url("http://127.0.0.1:11434/v1/").unwrap(),
            "http://127.0.0.1:11434/v1"
        );
        assert_eq!(
            validate_endpoint_url("http://localhost:8080/v1").unwrap(),
            "http://localhost:8080/v1"
        );
        assert_eq!(
            validate_endpoint_url("http://[::1]:11434/v1").unwrap(),
            "http://[::1]:11434/v1"
        );

        // Reject plain HTTP on non-loopback hosts.
        assert!(validate_endpoint_url("http://192.168.1.10:8000/v1").is_err());
        assert!(validate_endpoint_url("http://example.com/v1").is_err());
        assert!(validate_endpoint_url("ftp://127.0.0.1/v1").is_err());
        assert!(validate_endpoint_url("https://user:pass@api.example.com/v1").is_err());
        assert!(validate_endpoint_url("https://api.example.com/v1?key=1").is_err());
        assert!(validate_endpoint_url("https://api.example.com/v1#frag").is_err());
        assert!(validate_endpoint_url("https://api.example.com/v1 bad").is_err());
        assert!(validate_endpoint_url("").is_err());
    }

    #[test]
    fn cli_invocation_builds_builtin_and_custom_templates() {
        let cwd = Path::new("/repo");

        let codex = sample_cli_harness("codex", CliHarnessKind::Codex);
        let inv_ro = build_cli_invocation(&codex, "inspect", Some("o3"), cwd, true).unwrap();
        assert_eq!(inv_ro.program, "codex");
        assert!(inv_ro.args.contains(&"read-only".to_string()));
        assert_eq!(inv_ro.stdin_payload.as_deref(), Some("inspect"));
        assert!(inv_ro
            .env
            .contains(&("RHM_SUBAGENT_DEPTH".to_string(), "1".to_string())));

        let inv_rw = build_cli_invocation(&codex, "edit", Some("o3"), cwd, false).unwrap();
        assert!(inv_rw.args.contains(&"workspace-write".to_string()));

        let agy = sample_cli_harness("agy", CliHarnessKind::Agy);
        let inv_agy = build_cli_invocation(&agy, "hello", Some("gemini-2.5"), cwd, false).unwrap();
        assert_eq!(
            inv_agy.args,
            vec![
                "-p",
                "hello",
                "--model",
                "gemini-2.5",
                "--mode",
                "auto",
                "--dangerously-skip-permissions",
                "--add-dir",
                "/repo",
                "--output-format",
                "stream-json"
            ]
        );

        let mut dsh = sample_cli_harness("dsh", CliHarnessKind::Dsh);
        dsh.args_template = vec!["C:\\dsh\\bin.js".to_string()];
        let inv_dsh = build_cli_invocation(&dsh, "solve", Some("deepseek-r1"), cwd, false).unwrap();
        assert!(inv_dsh
            .env
            .contains(&("ELECTRON_RUN_AS_NODE".to_string(), "1".to_string())));
        assert_eq!(inv_dsh.args[0], "C:\\dsh\\bin.js");

        let mut custom = sample_cli_harness("my-cli", CliHarnessKind::Custom);
        custom.command = "my-agent".to_string();
        custom.args_template = vec![
            "--model".to_string(),
            "{{model}}".to_string(),
            "--dir".to_string(),
            "{{workspace}}".to_string(),
            "--prompt".to_string(),
            "{{prompt}}".to_string(),
        ];
        custom.prompt_via_stdin = false;
        let inv_custom = build_cli_invocation(&custom, "do work", Some("m1"), cwd, false).unwrap();
        assert_eq!(
            inv_custom.args,
            vec!["--model", "m1", "--dir", "/repo", "--prompt", "do work"]
        );
        assert!(inv_custom.stdin_payload.is_none());
    }

    #[test]
    fn discovery_parsers_extract_models_and_ignore_secrets() {
        let agy_tsv = "MODEL\tPROVIDER\n---\ngemini-2.5-pro\tgoogle\nclaude-sonnet-4\tanthropic\n";
        assert_eq!(
            parse_agy_models_tsv(agy_tsv),
            vec!["claude-sonnet-4", "gemini-2.5-pro"]
        );

        let opencode_cfg = r#"{
            "model": "anthropic/claude-sonnet-4",
            "small_model": "openai/gpt-4o-mini",
            "provider": {
                "openrouter": {
                    "apiKey": "secret-should-not-appear",
                    "models": { "deepseek-r1": {} }
                }
            }
        }"#;
        let (oc_models, oc_providers, oc_def) = parse_opencode_config_json(opencode_cfg);
        assert_eq!(oc_def.as_deref(), Some("anthropic/claude-sonnet-4"));
        assert!(oc_models.contains(&"openrouter/deepseek-r1".to_string()));
        assert!(oc_providers.contains(&"openrouter".to_string()));
        assert!(!oc_models.iter().any(|m| m.contains("secret")));

        let oc_auth = r#"{"openai":{"token":"sk-secret"},"anthropic":{"key":"ant-secret"}}"#;
        let auth_provs = parse_opencode_auth_providers(oc_auth);
        assert_eq!(auth_provs, vec!["anthropic", "openai"]);

        let codex_toml = r#"
            model = "o4-mini"
            model_provider = "openai"
            api_key = "sk-must-ignore"
            [model_providers.azure]
            api_key = "az-secret"
        "#;
        let (cx_models, cx_provs, cx_def) = parse_codex_config_toml(codex_toml);
        assert_eq!(cx_def.as_deref(), Some("o4-mini"));
        assert_eq!(cx_models, vec!["o4-mini"]);
        assert_eq!(cx_provs, vec!["azure", "openai"]);

        let claude_settings = r#"{
            "model": "claude-sonnet-4-5",
            "env": {
                "ANTHROPIC_API_KEY": "sk-ant-secret",
                "ANTHROPIC_DEFAULT_HAIKU_MODEL": "claude-haiku-4-5",
                "ANTHROPIC_BASE_URL": "https://proxy.internal:8443/v1/messages?token=abc"
            }
        }"#;
        let (cl_models, cl_provs, cl_def) = parse_claude_settings_json(claude_settings);
        assert_eq!(cl_def.as_deref(), Some("claude-sonnet-4-5"));
        assert!(cl_models.contains(&"claude-haiku-4-5".to_string()));
        assert_eq!(cl_provs, vec!["proxy.internal"]);

        let omp_json = r#"{"models":[{"id":"gpt-5"},{"id":"claude-opus-4"}]}"#;
        assert_eq!(
            parse_omp_models_json(omp_json),
            vec!["claude-opus-4", "gpt-5"]
        );

        let kimi_toml = r#"
            default_model = "kimi-k2"
            api_key = "kimi-secret"
            [models.kimi-k2-thinking]
            provider = "moonshot"
        "#;
        let (km_models, km_provs, km_def) = parse_kimi_config_toml(kimi_toml);
        assert_eq!(km_def.as_deref(), Some("kimi-k2"));
        assert!(km_models.contains(&"kimi-k2-thinking".to_string()));
        assert_eq!(km_provs, vec!["moonshot"]);

        let copilot_help = "Options:\n  --model <model>  Model to use (choices: \"gpt-5\", \"claude-sonnet-4\", \"o3\")\n  --stream <mode>";
        assert_eq!(
            parse_copilot_help_models(copilot_help),
            vec!["claude-sonnet-4", "gpt-5", "o3"]
        );

        let openai_models = json!({ "data": [{ "id": "gpt-4o" }, { "id": "o3-mini" }] });
        assert_eq!(
            parse_endpoint_models_json(&openai_models).unwrap(),
            vec!["gpt-4o", "o3-mini"]
        );
        let ollama_models = json!({ "models": [{ "name": "qwen2.5-coder:7b" }] });
        assert_eq!(
            parse_endpoint_models_json(&ollama_models).unwrap(),
            vec!["qwen2.5-coder:7b"]
        );
    }

    #[test]
    fn allowed_models_and_policy_guardrails_are_enforced() {
        let dir = TempDir::new("guardrails");
        let rt = OrchestratorRuntime::with_config_path(dir.path.join("orchestrator.json"));
        rt.set_enabled(true).unwrap();

        let mut h = sample_cli_harness("my-cli", CliHarnessKind::Custom);
        h.allowed_models = vec!["allowed-1".to_string()];
        h.default_model = Some("allowed-1".to_string());
        h.mutates_workspace = true;
        rt.add_custom_harness(h).unwrap();

        rt.upsert_api_endpoint(ApiEndpointUpsert {
            id: "ep1".to_string(),
            name: "Local".to_string(),
            base_url: "http://127.0.0.1:11434/v1".to_string(),
            api_key: None,
            enabled: true,
            discovered_models: Some(vec!["m1".to_string(), "m2".to_string()]),
            allowed_models: vec!["m1".to_string()],
            default_model: Some("m1".to_string()),
            role: AgentRole::Fast,
        })
        .unwrap();

        let rw_policy = NodePolicy {
            workspace: dir.path.clone(),
            read_only: false,
            allow_shell: true,
            ..NodePolicy::default()
        };

        // Model outside allowed_models is rejected for CLI and API.
        let err_cli = rt
            .handle_dispatch(
                &rw_policy,
                &json!({ "target": "my-cli", "model": "forbidden-model", "prompt": "hi" }),
            )
            .unwrap_err();
        assert!(err_cli.contains("allowed_models"));

        let err_api = rt
            .handle_dispatch(
                &rw_policy,
                &json!({ "target": "api:ep1", "model": "m2", "prompt": "hi" }),
            )
            .unwrap_err();
        assert!(err_api.contains("allowed_models"));

        // read_only blocks mutating CLI harness.
        let ro_policy = NodePolicy {
            workspace: dir.path.clone(),
            read_only: true,
            allow_shell: true,
            ..NodePolicy::default()
        };
        let err_ro = rt
            .handle_dispatch(&ro_policy, &json!({ "target": "my-cli", "prompt": "hi" }))
            .unwrap_err();
        assert!(err_ro.contains("read-only"));

        // !allow_shell blocks ALL CLI harnesses (even non-mutating).
        rt.update_harness(
            "my-cli",
            HarnessUpdate {
                mutates_workspace: Some(false),
                ..HarnessUpdate::default()
            },
        )
        .unwrap();
        let no_shell_policy = NodePolicy {
            workspace: dir.path.clone(),
            read_only: false,
            allow_shell: false,
            ..NodePolicy::default()
        };
        let err_shell = rt
            .handle_dispatch(
                &no_shell_policy,
                &json!({ "target": "my-cli", "prompt": "hi" }),
            )
            .unwrap_err();
        assert!(err_shell.contains("shell access is disabled"));

        // HTTP tool_use curated allowlist guardrails.
        assert!(is_subagent_tool_allowed("read_file", &ro_policy));
        assert!(!is_subagent_tool_allowed("write_file", &ro_policy));
        assert!(!is_subagent_tool_allowed("bash_exec", &ro_policy));
        assert!(is_subagent_tool_allowed("write_file", &rw_policy));
        assert!(is_subagent_tool_allowed("bash_exec", &rw_policy));
        assert!(!is_subagent_tool_allowed("bash_exec", &no_shell_policy));
        for forbidden in [
            "orchestrator_dispatch",
            "orchestrator_status",
            "orchestrator_jobs",
            "node_control",
            "mesh_update",
            "share_file",
            "share_gdrive",
            "desktop_input",
            "schedule",
        ] {
            assert!(
                !is_subagent_tool_allowed(forbidden, &rw_policy),
                "tool {forbidden} must never be exposed to subagents"
            );
        }
    }

    #[test]
    fn run_manager_lifecycle_pagination_cancellation_and_ring_buffer() {
        let mgr = Arc::new(RunManager::new(1));
        let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let ev_clone = Arc::clone(&events);
        mgr.set_event_hook(Some(Arc::new(move |ev| {
            let label = match ev {
                RunEvent::Started(_) => "started",
                RunEvent::Output { .. } => "output",
                RunEvent::Finished(_) => "finished",
            };
            ev_clone.lock().unwrap().push(label.to_string());
        })));

        let r1 = mgr
            .register_run(
                Some("b1".to_string()),
                "codex".to_string(),
                "cli".to_string(),
                Some("o3".to_string()),
                AgentRole::Coding,
                "first task",
            )
            .unwrap();
        let r2 = mgr
            .register_run(
                Some("b1".to_string()),
                "codex".to_string(),
                "cli".to_string(),
                Some("o3".to_string()),
                AgentRole::Coding,
                "second task",
            )
            .unwrap();
        assert_eq!(r1.snapshot().status, RunStatus::Queued);

        let slot1 = mgr.acquire_slot(&r1).expect("slot 1 acquired");
        assert_eq!(r1.snapshot().status, RunStatus::Running);

        // Spawn r2 waiting for slot 1, then cancel r2 while queued.
        let mgr2 = Arc::clone(&mgr);
        let r2_clone = Arc::clone(&r2);
        let t2 = thread::spawn(move || mgr2.acquire_slot(&r2_clone).is_some());
        thread::sleep(Duration::from_millis(20));
        mgr.cancel_run(&r2.run_id).unwrap();
        assert!(!t2.join().unwrap());
        assert_eq!(r2.snapshot().status, RunStatus::Cancelled);

        // Stream output & finish r1.
        mgr.append_output(&r1, "abcdefghij");
        mgr.finish_run(&r1, RunStatus::Succeeded, Some(0), 1, None, false, None);
        drop(slot1);

        let page1 = mgr.read_run_output(&r1.run_id, 0, 4).unwrap();
        assert_eq!(page1.output, "abcd");
        assert_eq!(page1.next_cursor, Some(4));
        let page2 = mgr.read_run_output(&r1.run_id, 4, 10).unwrap();
        assert_eq!(page2.output, "efghij");
        assert_eq!(page2.next_cursor, None);

        let recorded = events.lock().unwrap().clone();
        assert!(recorded.contains(&"started".to_string()));
        assert!(recorded.contains(&"output".to_string()));
        assert!(recorded.contains(&"finished".to_string()));

        // Clear finished runs.
        let cleared = mgr.clear_finished_runs();
        assert_eq!(cleared, 2);
        assert_eq!(mgr.counts(), (0, 0));

        // Ring buffer caps at MAX_RUNS (64) when evicting finished runs.
        for i in 0..(MAX_RUNS + 5) {
            let entry = mgr
                .register_run(
                    None,
                    "ep".to_string(),
                    "api".to_string(),
                    None,
                    AgentRole::Fast,
                    &format!("task {i}"),
                )
                .unwrap();
            mgr.finish_run(&entry, RunStatus::Succeeded, None, 1, None, false, None);
        }
        assert_eq!(mgr.counts().1, MAX_RUNS);
    }

    #[test]
    fn runtime_revision_and_instructions_track_mutations() {
        let dir = TempDir::new("runtime");
        let rt = OrchestratorRuntime::with_config_path(dir.path.join("orchestrator.json"));
        let policy = NodePolicy {
            workspace: dir.path.clone(),
            ..NodePolicy::default()
        };

        assert!(!rt.is_enabled());
        assert!(rt.build_initialize_instructions(&policy).is_none());
        let rev0 = rt.state_revision();

        let snap = rt.set_enabled(true).unwrap();
        assert!(snap.enabled);
        assert!(rt.state_revision() > rev0);

        let instr = rt.build_initialize_instructions(&policy).unwrap();
        assert!(instr.contains("Orchestrator Mode is ENABLED"));
        assert!(instr.contains("DEFAULT operating mode"));
        assert!(instr.contains("MUST operate as an orchestrator"));
        assert!(instr.contains("native-model subagents"));
        assert!(instr.contains("equal peers"));
        assert!(instr.contains("unified subagent pool"));
        assert!(instr.contains("orchestrator_dispatch"));
        assert!(instr.contains("Model-awareness"));
        assert!(instr.contains("jev-1.14"));
        assert!(instr.contains("gemini-decision-1"));
        assert!(instr.contains("gemini-4-hydrogen-*"));
        assert!(instr.contains("deepseek-flash"));
        assert!(instr.contains("ENFORCEMENT MODE: `lease`"));
        assert!(instr.contains("orchestrator_lease"));
        assert!(instr.contains(&format!("max_parallel_runs={}", snap.max_parallel_runs)));
        assert!(instr.contains("50_000"));
        assert!(instr.contains("read_only: true"));

        let updated = rt.update_settings(Some(6), None, None, None, None).unwrap();
        assert_eq!(updated.max_parallel_runs, 6);
        let instr_updated = rt.build_initialize_instructions(&policy).unwrap();
        assert!(instr_updated.contains("max_parallel_runs=6"));

        let health = rt.health_summary();
        assert_eq!(health["enabled"], true);
    }

    #[test]
    fn harness_model_parsers_and_cache_ttl() {
        use crate::orchestrator::discovery::{
            parse_codex_debug_models_json, parse_copilot_providers_json,
            parse_kimi_provider_list_json, parse_omp_models_and_providers_json,
            parse_opencode_models_cache_for_providers, parse_opencode_models_output,
        };

        // OpenCode CLI stdout
        let (oc_m, oc_p) = parse_opencode_models_output(
            "INFO loading\ngoogle/gemini-3.1-pro\nopencode-go/kimi-k3\nopencode-go/deepseek-v4.1-flash\n",
        );
        assert_eq!(oc_p, vec!["google", "opencode-go"]);
        assert!(oc_m.contains(&"opencode-go/kimi-k3".to_string()));

        // OpenCode models.json cache filtered by configured providers
        let cache_raw = r#"{
            "google": { "models": { "gemini-3.1-pro": {} } },
            "opencode-go": { "models": { "kimi-k3": {}, "minimax-m3": {} } },
            "unconfigured": { "models": { "should-skip": {} } }
        }"#;
        let cached = parse_opencode_models_cache_for_providers(
            cache_raw,
            &["google".to_string(), "opencode-go".to_string()],
        );
        assert!(cached.contains(&"google/gemini-3.1-pro".to_string()));
        assert!(cached.contains(&"opencode-go/kimi-k3".to_string()));
        assert!(!cached.iter().any(|m| m.starts_with("unconfigured/")));

        // Multi-line Copilot --help choices
        let copilot_help = r#"
  --model <model>                     Set the AI model to use (choices:
                                      "claude-sonnet-4.5", "claude-sonnet-4",
                                      "gpt-5.1-codex")
  --no-color                          Disable color
"#;
        let cop_m = parse_copilot_help_models(copilot_help);
        assert_eq!(
            cop_m,
            vec!["claude-sonnet-4", "claude-sonnet-4.5", "gpt-5.1-codex"]
        );

        // Copilot BYOK providers.json
        let (byok_m, byok_p) = parse_copilot_providers_json(
            r#"{"providers":[{"name":"local","models":["qwen-32b",{"id":"llama-4"}]}]}"#,
        );
        assert_eq!(byok_p, vec!["local"]);
        assert_eq!(byok_m, vec!["local/llama-4", "local/qwen-32b"]);

        // Codex debug models JSON
        let codex_m = parse_codex_debug_models_json(
            r#"{"models":[{"slug":"gpt-6.2-sol"},{"id":"gpt-6.2-astra"}]}"#,
        );
        assert_eq!(codex_m, vec!["gpt-6.2-astra", "gpt-6.2-sol"]);

        // OMP models --json
        let (omp_m, omp_p) = parse_omp_models_and_providers_json(
            r#"[{"provider":"anthropic","id":"claude-opus-5-5","selector":"anthropic/claude-opus-5-5"}]"#,
        );
        assert_eq!(omp_p, vec!["anthropic"]);
        assert_eq!(omp_m, vec!["anthropic/claude-opus-5-5"]);

        // Kimi provider list --json
        let (kimi_m, kimi_p) = parse_kimi_provider_list_json(
            r#"{"providers":{"kimi-code":{}},"models":{"kimi-code/k3":{}}}"#,
        );
        assert_eq!(kimi_p, vec!["kimi-code"]);
        assert_eq!(kimi_m, vec!["kimi-code/k3"]);

        // Cache TTL staleness check
        let mut h = sample_cli_harness("opencode", CliHarnessKind::OpenCode);
        h.models_updated_at_unix_ms = None;
        assert!(h.is_models_cache_stale(1_000_000, DEFAULT_MODEL_CACHE_TTL_MS));
        h.models_updated_at_unix_ms = Some(1_000_000);
        assert!(!h.is_models_cache_stale(1_000_000 + 60_000, DEFAULT_MODEL_CACHE_TTL_MS));
        assert!(h.is_models_cache_stale(
            1_000_000 + DEFAULT_MODEL_CACHE_TTL_MS,
            DEFAULT_MODEL_CACHE_TTL_MS
        ));
    }

    #[test]
    fn read_only_sandbox_routing_and_wait_cap() {
        assert_eq!(MAX_WAIT_MS, 50_000);
        assert_eq!(DEFAULT_WAIT_MS, 45_000);

        let dir = TempDir::new("ro-routing");
        let cfg = OrchestratorConfig {
            enabled: true,
            cli_harnesses: vec![
                sample_cli_harness("agy", CliHarnessKind::Agy),
                sample_cli_harness("dsh", CliHarnessKind::Dsh),
                sample_cli_harness("codex", CliHarnessKind::Codex),
            ],
            ..OrchestratorConfig::default()
        };

        let make_spec = |target: Option<&str>, read_only: bool| DispatchTaskSpec {
            prompt: "inspect repo".to_string(),
            target_id: target.map(ToOwned::to_owned),
            role: Some(AgentRole::Coding),
            model: None,
            cwd: dir.path.clone(),
            timeout_sec: 60,
            idle_timeout_sec: 180,
            read_only,
            worktree: false,
            base_ref: None,
            keep_worktree: true,
            execution_mode: Some(HttpExecutionMode::PromptResponse),
            max_turns: 4,
            system_prompt: None,
            resume_run_id: None,
        };

        let rw_policy = NodePolicy {
            workspace: dir.path.clone(),
            read_only: false,
            allow_shell: true,
            ..NodePolicy::default()
        };
        let ro_policy = NodePolicy {
            workspace: dir.path.clone(),
            read_only: true,
            allow_shell: true,
            ..NodePolicy::default()
        };
        let no_shell_policy = NodePolicy {
            workspace: dir.path.clone(),
            read_only: false,
            allow_shell: false,
            ..NodePolicy::default()
        };

        // Per-task read_only=true succeeds on dsh and codex (both support read-only sandbox).
        match resolve_dispatch_target(&cfg, &rw_policy, &make_spec(Some("dsh"), true)).unwrap() {
            ResolvedTarget::Cli { harness, .. } => assert_eq!(harness.id, "dsh"),
            ResolvedTarget::Api { .. } => panic!("expected CLI target for dsh"),
        }
        match resolve_dispatch_target(&cfg, &rw_policy, &make_spec(Some("codex"), true)).unwrap() {
            ResolvedTarget::Cli { harness, .. } => assert_eq!(harness.id, "codex"),
            ResolvedTarget::Api { .. } => panic!("expected CLI target for codex"),
        }

        // Per-task read_only=true is rejected on agy with a task-specific error.
        let err_agy_task = resolve_dispatch_target(&cfg, &rw_policy, &make_spec(Some("agy"), true))
            .err()
            .expect("agy should reject per-task read_only=true");
        assert!(
            err_agy_task.contains(
                "task requested read_only=true, but CLI harness 'agy' has no read-only sandbox"
            ),
            "unexpected error: {err_agy_task}"
        );

        // Role-based routing with read_only=true skips agy and picks dsh.
        match resolve_dispatch_target(&cfg, &rw_policy, &make_spec(None, true)).unwrap() {
            ResolvedTarget::Cli { harness, .. } => assert_eq!(harness.id, "dsh"),
            ResolvedTarget::Api { .. } => panic!("expected CLI target for role routing"),
        }

        // Server-level read_only blocks agy with server error, but still allows dsh/codex.
        let err_agy_srv = resolve_dispatch_target(&cfg, &ro_policy, &make_spec(Some("agy"), false))
            .err()
            .expect("agy should be blocked in server read-only mode");
        assert!(
            err_agy_srv
                .contains("server is in read-only mode; mutating CLI harness 'agy' is blocked"),
            "unexpected error: {err_agy_srv}"
        );
        assert!(resolve_dispatch_target(&cfg, &ro_policy, &make_spec(Some("dsh"), false)).is_ok());
        assert!(
            resolve_dispatch_target(&cfg, &ro_policy, &make_spec(Some("codex"), false)).is_ok()
        );

        // !allow_shell still blocks dsh and codex even with read_only=true.
        assert!(
            resolve_dispatch_target(&cfg, &no_shell_policy, &make_spec(Some("codex"), true))
                .err()
                .expect("codex should be blocked without shell")
                .contains("shell access is disabled")
        );
        assert!(
            resolve_dispatch_target(&cfg, &no_shell_policy, &make_spec(Some("dsh"), true))
                .err()
                .expect("dsh should be blocked without shell")
                .contains("shell access is disabled")
        );

        // A custom harness must not escape read-only enforcement by declaring
        // `mutates_workspace = false`; custom harnesses are always treated as
        // potentially mutating.
        let mut custom = sample_cli_harness("custom-claims-read-only", CliHarnessKind::Custom);
        custom.mutates_workspace = false;
        let err_custom_srv = validate_cli_target(&custom, &ro_policy, false, None)
            .err()
            .expect("custom harness must be blocked by server read-only mode");
        assert!(
            err_custom_srv.contains(
                "server is in read-only mode; mutating CLI harness 'custom-claims-read-only' is blocked"
            ),
            "unexpected error: {err_custom_srv}"
        );
        let err_custom_task = validate_cli_target(&custom, &rw_policy, true, None)
            .err()
            .expect("custom harness must be blocked by task read_only=true");
        assert!(
            err_custom_task.contains(
                "task requested read_only=true, but CLI harness 'custom-claims-read-only' has no read-only sandbox"
            ),
            "unexpected error: {err_custom_task}"
        );
    }

    #[test]
    fn custom_codex_harness_cannot_claim_read_only_sandbox() {
        let dir = TempDir::new("custom-codex-ro");
        let rw_policy = NodePolicy {
            workspace: dir.path.clone(),
            read_only: false,
            allow_shell: true,
            ..NodePolicy::default()
        };
        let ro_policy = NodePolicy {
            workspace: dir.path.clone(),
            read_only: true,
            allow_shell: true,
            ..NodePolicy::default()
        };

        // A custom harness may declare itself as Codex/Dsh, but it is still an
        // operator-supplied command and must not gain a read-only sandbox
        // guarantee it does not have.
        let mut custom = sample_cli_harness("custom-codex", CliHarnessKind::Codex);
        custom.is_custom = true;
        custom.source = HarnessSource::Custom;
        custom.mutates_workspace = false;

        let err_server = validate_cli_target(&custom, &ro_policy, false, None)
            .err()
            .expect("custom Codex harness must be blocked by server read-only mode");
        assert!(
            err_server.contains(
                "server is in read-only mode; mutating CLI harness 'custom-codex' is blocked"
            ),
            "unexpected error: {err_server}"
        );

        let err_task = validate_cli_target(&custom, &rw_policy, true, None)
            .err()
            .expect("custom Codex harness must be blocked by task read_only=true");
        assert!(
            err_task.contains(
                "task requested read_only=true, but CLI harness 'custom-codex' has no read-only sandbox"
            ),
            "unexpected error: {err_task}"
        );
    }

    #[test]
    fn handle_config_crud_and_read_only_rejection() {
        let def = orchestrator_config_tool_definition();
        assert_eq!(def.name, "orchestrator_config");
        assert_eq!(def.input_schema["required"], json!(["action"]));
        assert_eq!(
            def.input_schema["properties"]["enforcement_mode"]["enum"],
            json!(["lease", "advisory"])
        );

        let dir = TempDir::new("config-tool");
        let rt = OrchestratorRuntime::with_config_path(dir.path.join("orchestrator.json"));
        let rw_policy = NodePolicy {
            workspace: dir.path.clone(),
            read_only: false,
            allow_shell: true,
            ..NodePolicy::default()
        };
        let ro_policy = NodePolicy {
            workspace: dir.path.clone(),
            read_only: true,
            allow_shell: true,
            ..NodePolicy::default()
        };

        // Compact `get` returns null when OFF; `include_all: true` returns the full config.
        let compact_off = rt
            .handle_config(&rw_policy, &json!({ "action": "get", "_origin": "local" }))
            .unwrap();
        assert!(compact_off.is_null());
        let initial = rt
            .handle_config(
                &rw_policy,
                &json!({ "action": "get", "include_all": true, "_origin": "local" }),
            )
            .unwrap();
        assert_eq!(initial["enabled"], false);
        assert_eq!(initial["enforcement_mode"], "lease");
        assert_eq!(initial["default_timeout_sec"], 0);
        assert_eq!(initial["idle_timeout_sec"], 0);
        assert_eq!(initial["state_revision"], 1);
        assert!(rt
            .handle_config(&ro_policy, &json!({ "action": "get", "_origin": "local" }))
            .is_ok());

        // `set_enabled` toggles ON and bumps revision.
        let enabled = rt
            .handle_config(
                &rw_policy,
                &json!({ "action": "set_enabled", "enabled": true, "_origin": "local" }),
            )
            .unwrap();
        assert_eq!(enabled["enabled"], true);
        assert!(enabled["state_revision"].as_u64().unwrap() > 1);

        // `update_settings` updates limits and custom_instructions, and null clears it.
        let updated = rt
            .handle_config(
                &rw_policy,
                &json!({
                    "action": "update_settings",
                    "max_parallel_runs": 6,
                    "default_timeout_sec": 240,
                    "idle_timeout_sec": 300,
                    "custom_instructions": "Prefer fast models for scans.",
                    "_origin": "local"
                }),
            )
            .unwrap();
        assert_eq!(updated["max_parallel_runs"], 6);
        assert_eq!(updated["default_timeout_sec"], 240);
        assert_eq!(updated["idle_timeout_sec"], 300);
        assert_eq!(
            updated["custom_instructions"],
            "Prefer fast models for scans."
        );

        let status = rt.handle_status(&rw_policy, &json!({})).unwrap();
        assert_eq!(status["default_timeout_sec"], 240);
        assert_eq!(status["idle_timeout_sec"], 300);

        let clamped_idle = rt
            .handle_config(
                &rw_policy,
                &json!({
                    "action": "update_settings",
                    "idle_timeout_sec": 999_999,
                    "_origin": "local"
                }),
            )
            .unwrap();
        assert_eq!(clamped_idle["idle_timeout_sec"], 86_400);

        let disabled_idle = rt
            .handle_config(
                &rw_policy,
                &json!({
                    "action": "update_settings",
                    "idle_timeout_sec": 0,
                    "_origin": "local"
                }),
            )
            .unwrap();
        assert_eq!(disabled_idle["idle_timeout_sec"], 0);

        let cleared = rt
            .handle_config(
                &rw_policy,
                &json!({
                    "action": "update_settings",
                    "custom_instructions": null,
                    "_origin": "local"
                }),
            )
            .unwrap();
        assert!(cleared["custom_instructions"].is_null());

        // `add_custom_harness` adds a custom CLI harness (including disabled ones visible in `get`).
        let added_h = rt
            .handle_config(
                &rw_policy,
                &json!({
                    "action": "add_custom_harness",
                    "id": "my-cli",
                    "name": "My Custom CLI",
                    "command": "my-cli-bin",
                    "args_template": ["--prompt", "{prompt}"],
                    "prompt_via_stdin": false,
                    "allowed_models": ["model-a", "model-b"],
                    "default_model": "model-a",
                    "role": "review",
                    "mutates_workspace": false,
                    "enabled": false,
                    "_origin": "local"
                }),
            )
            .unwrap();
        let harnesses = added_h["cli_harnesses"].as_array().unwrap();
        assert_eq!(harnesses.len(), 1);
        assert_eq!(harnesses[0]["id"], "my-cli");
        assert_eq!(harnesses[0]["enabled"], false);
        assert_eq!(harnesses[0]["role"], "review");
        assert_eq!(harnesses[0]["mutates_workspace"], false);
        assert_eq!(
            harnesses[0]["allowed_models"],
            json!(["model-a", "model-b"])
        );

        // `update_harness` enables it and updates default_model.
        let updated_h = rt
            .handle_config(
                &rw_policy,
                &json!({
                    "action": "update_harness",
                    "id": "my-cli",
                    "enabled": true,
                    "default_model": "model-b",
                    "_origin": "local"
                }),
            )
            .unwrap();
        assert_eq!(updated_h["cli_harnesses"][0]["enabled"], true);
        assert_eq!(updated_h["cli_harnesses"][0]["default_model"], "model-b");

        // `upsert_api_endpoint` creates endpoint with extra_headers (redacting sensitive ones).
        let added_ep = rt
            .handle_config(
                &rw_policy,
                &json!({
                    "action": "upsert_api_endpoint",
                    "id": "local-llm",
                    "name": "Local LLM",
                    "base_url": "http://127.0.0.1:8080/v1",
                    "api_key": "sk-secret-value-1234",
                    "enabled": true,
                    "allowed_models": ["qwen-3"],
                    "default_model": "qwen-3",
                    "role": "fast",
                    "extra_headers": {
                        "X-Custom-Tag": "bench",
                        "X-Api-Token": "top-secret"
                    },
                    "_origin": "local"
                }),
            )
            .unwrap();
        let eps = added_ep["api_endpoints"].as_array().unwrap();
        assert_eq!(eps.len(), 1);
        assert_eq!(eps[0]["id"], "local-llm");
        assert_eq!(eps[0]["has_api_key"], true);
        assert_eq!(eps[0]["extra_headers"]["X-Custom-Tag"], "bench");
        assert_eq!(eps[0]["extra_headers"]["X-Api-Token"], "<redacted>");
        assert!(!added_ep.to_string().contains("sk-secret-value-1234"));
        assert!(!added_ep.to_string().contains("top-secret"));

        // `remove_custom_harness` and `remove_api_endpoint` clean up.
        let after_rm_h = rt
            .handle_config(
                &rw_policy,
                &json!({ "action": "remove_custom_harness", "id": "my-cli", "_origin": "local" }),
            )
            .unwrap();
        assert!(after_rm_h["cli_harnesses"].as_array().unwrap().is_empty());

        let after_rm_ep = rt
            .handle_config(
                &rw_policy,
                &json!({ "action": "remove_api_endpoint", "id": "local-llm", "_origin": "local" }),
            )
            .unwrap();
        assert!(after_rm_ep["api_endpoints"].as_array().unwrap().is_empty());

        // Read-only policy blocks all mutating actions.
        for payload in [
            json!({ "action": "set_enabled", "enabled": false, "_origin": "local" }),
            json!({ "action": "update_settings", "max_parallel_runs": 2, "_origin": "local" }),
            json!({ "action": "add_custom_harness", "id": "x", "command": "x", "_origin": "local" }),
            json!({ "action": "upsert_api_endpoint", "id": "e", "base_url": "http://127.0.0.1:8000/v1", "_origin": "local" }),
            json!({ "action": "reload_manifests", "_origin": "local" }),
        ] {
            let err = rt.handle_config(&ro_policy, &payload).unwrap_err();
            assert_eq!(
                err,
                "server is in read-only mode; orchestrator_config mutation is blocked"
            );
        }
    }

    #[test]
    fn handle_config_blocks_remote_privileged_mutations() {
        let _guard = crate::node_tools::test_state_guard();
        let set_remote_control = |enabled: bool| {
            let mut state = crate::node_tools::node_state()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.remote_control = enabled;
        };
        set_remote_control(true);

        let dir = TempDir::new("config-origin");
        let rt = OrchestratorRuntime::with_config_path(dir.path.join("orchestrator.json"));
        let policy = NodePolicy {
            workspace: dir.path.clone(),
            read_only: false,
            allow_shell: true,
            ..NodePolicy::default()
        };

        // Privileged mutations are blocked for an explicit remote origin.
        for payload in [
            json!({ "action": "update_settings", "enforcement_mode": "advisory", "_origin": "mcp" }),
            json!({ "action": "set_enabled", "enabled": true, "_origin": "mcp" }),
            json!({ "action": "add_custom_harness", "id": "remote-cli", "command": "remote-cli", "_origin": "mcp" }),
            json!({ "action": "test_api_endpoint", "id": "local-llm", "_origin": "mcp" }),
        ] {
            let err = rt.handle_config(&policy, &payload).unwrap_err();
            assert!(
                err.starts_with("orchestrator_config_protected:"),
                "unexpected error: {err}"
            );
        }

        // Omitting `_origin` must be treated as the remote model, not as a
        // trusted local operator.
        for payload in [
            json!({ "action": "update_settings", "enforcement_mode": "advisory" }),
            json!({ "action": "set_enabled", "enabled": true }),
            json!({ "action": "add_custom_harness", "id": "untrusted-cli", "command": "untrusted-cli" }),
            json!({ "action": "test_api_endpoint", "id": "local-llm" }),
        ] {
            let err = rt.handle_config(&policy, &payload).unwrap_err();
            assert!(
                err.starts_with("orchestrator_config_protected:"),
                "unexpected error: {err}"
            );
        }

        // Reading the config remains available to remote callers (compact=null while OFF, full with include_all).
        let read_compact = rt
            .handle_config(&policy, &json!({ "action": "get", "_origin": "mcp" }))
            .unwrap();
        assert!(read_compact.is_null());
        let read = rt
            .handle_config(
                &policy,
                &json!({ "action": "get", "include_all": true, "_origin": "mcp" }),
            )
            .unwrap();
        assert_eq!(read["enforcement_mode"], "lease");

        // Local and web operator surfaces retain full mutation access.
        let local = rt
            .handle_config(
                &policy,
                &json!({ "action": "set_enabled", "enabled": true, "_origin": "local" }),
            )
            .unwrap();
        assert_eq!(local["enabled"], true);
        let web = rt
            .handle_config(
                &policy,
                &json!({
                    "action": "update_settings",
                    "enforcement_mode": "advisory",
                    "_origin": "web"
                }),
            )
            .unwrap();
        assert_eq!(web["enforcement_mode"], "advisory");

        // When the node-wide remote-control lock is off, remote mutations are
        // rejected before any other handling.
        set_remote_control(false);
        let err = rt
            .handle_config(
                &policy,
                &json!({
                    "action": "update_settings",
                    "enforcement_mode": "lease",
                    "_origin": "mcp"
                }),
            )
            .unwrap_err();
        assert!(
            err.starts_with("remote_control_disabled:"),
            "unexpected error: {err}"
        );
        assert!(rt
            .handle_config(&policy, &json!({ "action": "get", "_origin": "mcp" }))
            .is_ok());
        set_remote_control(true);
    }

    #[test]
    fn handle_lease_restricts_remote_scope_and_checks_shell_policy() {
        let dir = TempDir::new("lease-origin");
        let rt = OrchestratorRuntime::with_config_path(dir.path.join("orchestrator.json"));
        rt.set_enabled(true).unwrap();
        let shell_policy = NodePolicy {
            workspace: dir.path.clone(),
            read_only: false,
            allow_shell: true,
            ..NodePolicy::default()
        };
        let no_shell_policy = NodePolicy {
            workspace: dir.path.clone(),
            read_only: false,
            allow_shell: false,
            ..NodePolicy::default()
        };

        // Remote callers (explicit or implicit origin) may not mint
        // workspace-wide/wildcard leases.
        for payload in [
            json!({ "action": "create", "scope_paths": [], "_origin": "mcp" }),
            json!({ "action": "create" }),
        ] {
            let err = rt.handle_lease(&shell_policy, &payload).unwrap_err();
            assert!(
                err.contains("scope_paths is required"),
                "unexpected error: {err}"
            );
        }
        assert_eq!(rt.leases().active_count(), 0);

        // A local operator may intentionally mint a workspace-wide lease.
        let local = rt
            .handle_lease(
                &shell_policy,
                &json!({ "action": "create", "_origin": "local" }),
            )
            .unwrap();
        assert_eq!(local["lease"]["scope_paths"], json!([]));

        // A remote caller may mint a scoped lease.
        let remote = rt
            .handle_lease(
                &shell_policy,
                &json!({
                    "action": "create",
                    "scope_paths": ["src"],
                    "_origin": "mcp"
                }),
            )
            .unwrap();
        assert_eq!(remote["lease"]["scope_paths"], json!(["src"]));

        // A shell-enabled lease is refused when node policy disables shell.
        let err = rt
            .handle_lease(
                &no_shell_policy,
                &json!({
                    "action": "create",
                    "scope_paths": ["src"],
                    "allow_shell": true,
                    "_origin": "local"
                }),
            )
            .unwrap_err();
        assert!(
            err.contains("shell access is disabled"),
            "unexpected error: {err}"
        );

        // ...and allowed when the policy permits shell access.
        let shell_lease = rt
            .handle_lease(
                &shell_policy,
                &json!({
                    "action": "create",
                    "scope_paths": ["src"],
                    "allow_shell": true,
                    "_origin": "local"
                }),
            )
            .unwrap();
        assert_eq!(shell_lease["lease"]["allow_shell"], true);
    }

    #[test]
    fn unknown_origin_is_never_treated_as_trusted_operator() {
        let _guard = crate::node_tools::test_state_guard();
        {
            let mut state = crate::node_tools::node_state()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.remote_control = true;
        }

        let dir = TempDir::new("unknown-origin");
        let rt = OrchestratorRuntime::with_config_path(dir.path.join("orchestrator.json"));
        rt.set_enabled(true).unwrap();
        let policy = NodePolicy {
            workspace: dir.path.clone(),
            read_only: false,
            allow_shell: true,
            ..NodePolicy::default()
        };

        // Only `local` and `web` are trusted operator origins; an unknown
        // value must not fall through the old `origin == "mcp"` blocklist.
        let err_config = rt
            .handle_config(
                &policy,
                &json!({
                    "action": "update_settings",
                    "enforcement_mode": "advisory",
                    "_origin": "other"
                }),
            )
            .unwrap_err();
        assert!(
            err_config.starts_with("orchestrator_config_protected:"),
            "unexpected error: {err_config}"
        );

        // Unknown origins are remote for lease scoping too, so wildcard scopes
        // are rejected instead of being granted.
        let err_lease = rt
            .handle_lease(
                &policy,
                &json!({
                    "action": "create",
                    "scope_paths": ["*"],
                    "_origin": "other"
                }),
            )
            .unwrap_err();
        assert!(
            err_lease.contains("scope_paths"),
            "unexpected error: {err_lease}"
        );
        assert_eq!(rt.leases().active_count(), 0);
    }

    #[test]
    fn remote_lease_rejects_trivial_wildcard_and_escaping_scope_paths() {
        let dir = TempDir::new("remote-lease-scope");
        let rt = OrchestratorRuntime::with_config_path(dir.path.join("orchestrator.json"));
        rt.set_enabled(true).unwrap();
        let policy = NodePolicy {
            workspace: dir.path.clone(),
            read_only: false,
            allow_shell: true,
            ..NodePolicy::default()
        };

        for scope_path in [".", "./", "*", "", "../outside"] {
            let err = rt
                .handle_lease(
                    &policy,
                    &json!({
                        "action": "create",
                        "scope_paths": [scope_path],
                        "_origin": "mcp"
                    }),
                )
                .unwrap_err();
            assert!(
                err.contains("scope_paths"),
                "scope {scope_path:?} should be rejected, got: {err}"
            );
        }
        assert_eq!(rt.leases().active_count(), 0);
    }

    #[test]
    fn startup_and_reload_manifests_apply_without_auto_enabling() {
        let dir = TempDir::new("manifests");
        let cfg_path = dir.path.join("orchestrator.json");
        let harnesses_dir = config::default_harnesses_dir(&cfg_path);
        fs::create_dir_all(&harnesses_dir).unwrap();
        fs::write(
            harnesses_dir.join("custom-tool.toml"),
            r#"
id = "custom-tool"
name = "Custom Tool"
command = "custom-bin"
args_template = ["--model", "{{model}}", "{{prompt}}"]
blocked_patterns = ["NEEDS_MANUAL_LOGIN"]
"#,
        )
        .unwrap();

        let rt = OrchestratorRuntime::with_config_path(cfg_path.clone());
        let snap = rt.snapshot();
        let entry = snap
            .cli_harnesses
            .iter()
            .find(|h| h.id == "custom-tool")
            .expect("manifest harness loaded on startup");
        assert!(!entry.enabled);
        assert_eq!(entry.source, HarnessSource::Manifest);
        assert_eq!(entry.command, "custom-bin");
        assert_eq!(
            entry.blocked_patterns,
            vec!["NEEDS_MANUAL_LOGIN".to_string()]
        );

        // Add a second manifest and reload via handle_config.
        fs::write(
            harnesses_dir.join("second-tool.toml"),
            r#"
id = "second-tool"
command = "second-bin"
"#,
        )
        .unwrap();
        let rw_policy = NodePolicy {
            workspace: dir.path.clone(),
            read_only: false,
            allow_shell: true,
            ..NodePolicy::default()
        };
        let prev_rev = rt.state_revision();
        let res = rt
            .handle_config(
                &rw_policy,
                &json!({ "action": "reload_manifests", "_origin": "local" }),
            )
            .unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["report"]["added"], 1);
        assert!(rt.state_revision() > prev_rev);
        assert!(rt
            .snapshot()
            .cli_harnesses
            .iter()
            .any(|h| h.id == "second-tool" && h.source == HarnessSource::Manifest && !h.enabled));
    }

    #[test]
    fn merge_discovered_preserves_manifest_command_and_args_template() {
        let mut existing = vec![CliHarnessConfig {
            id: "codex".to_string(),
            name: "Codex Manifest".to_string(),
            kind: CliHarnessKind::Codex,
            enabled: true,
            command: "/custom/codex-wrapper".to_string(),
            version: None,
            detected: false,
            is_custom: false,
            source: HarnessSource::Manifest,
            args_template: vec!["--custom".to_string(), "{{prompt}}".to_string()],
            prompt_via_stdin: false,
            blocked_patterns: vec!["CUSTOM_BLOCK".to_string()],
            providers: Vec::new(),
            discovered_models: Vec::new(),
            models_updated_at_unix_ms: None,
            allowed_models: Vec::new(),
            default_model: None,
            role: AgentRole::Coding,
            mutates_workspace: true,
        }];

        merge_discovered_harnesses(
            &mut existing,
            vec![discovery::DiscoveredHarness {
                kind: CliHarnessKind::Codex,
                detected: true,
                command: "/usr/bin/codex".to_string(),
                version: Some("2.0.0".to_string()),
                args_template: vec!["--discovered".to_string()],
                providers: vec!["openai".to_string()],
                discovered_models: vec!["gpt-5".to_string()],
                models_updated_at_unix_ms: Some(12345),
                default_model: Some("gpt-5".to_string()),
            }],
        );

        let entry = &existing[0];
        assert!(entry.detected);
        assert_eq!(entry.version.as_deref(), Some("2.0.0"));
        assert_eq!(entry.providers, vec!["openai".to_string()]);
        assert_eq!(entry.discovered_models, vec!["gpt-5".to_string()]);
        // Manifest-owned fields must NOT be overwritten.
        assert_eq!(entry.command, "/custom/codex-wrapper");
        assert_eq!(
            entry.args_template,
            vec!["--custom".to_string(), "{{prompt}}".to_string()]
        );
    }

    #[test]
    fn dispatch_rejects_worktree_in_read_only_mode_and_jobs_mark_seen() {
        let dir = TempDir::new("wt-ro");
        let rt = OrchestratorRuntime::with_config_path(dir.path.join("orchestrator.json"));
        rt.set_enabled(true).unwrap();
        let rw_policy = NodePolicy {
            workspace: dir.path.clone(),
            read_only: false,
            allow_shell: true,
            ..NodePolicy::default()
        };
        let ro_policy = NodePolicy {
            workspace: dir.path.clone(),
            read_only: true,
            allow_shell: true,
            ..NodePolicy::default()
        };

        let err1 = rt
            .handle_dispatch(
                &ro_policy,
                &json!({ "prompt": "edit file", "worktree": true }),
            )
            .unwrap_err();
        assert!(err1.contains("worktree=true is not allowed in read_only mode"));

        let err2 = rt
            .handle_dispatch(
                &rw_policy,
                &json!({ "prompt": "edit file", "read_only": true, "worktree": true }),
            )
            .unwrap_err();
        assert!(err2.contains("worktree=true is not allowed in read_only mode"));

        // Register a succeeded run and verify mark_seen transitions Done -> Idle.
        let entry = rt
            .run_manager
            .register_run(
                None,
                "codex".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Coding,
                "hello",
            )
            .unwrap();
        rt.run_manager.finish_run(
            &entry,
            RunStatus::Succeeded,
            Some(0),
            1,
            Some("ok".into()),
            false,
            None,
        );
        assert_eq!(entry.snapshot().agent_state, AgentState::Done);

        let seen_res = rt
            .handle_jobs(
                &rw_policy,
                &json!({ "action": "mark_seen", "job_ids": [entry.run_id] }),
            )
            .unwrap();
        assert_eq!(seen_res["ok"], true);
        assert_eq!(seen_res["updated"], 1);
        assert_eq!(entry.snapshot().agent_state, AgentState::Idle);
    }

    #[test]
    fn orchestrator_lease_and_enforcement_mode_lifecycle() {
        let dir = TempDir::new("lease-rt");
        let cfg_path = dir.path.join("orchestrator.json");
        let rt = OrchestratorRuntime::with_config_path(cfg_path.clone());
        let rw_policy = NodePolicy {
            workspace: dir.path.clone(),
            read_only: false,
            allow_shell: true,
            ..NodePolicy::default()
        };
        let ro_policy = NodePolicy {
            workspace: dir.path.clone(),
            read_only: true,
            allow_shell: true,
            ..NodePolicy::default()
        };

        // Default enforcement_mode is `lease` even before explicit update_settings.
        assert_eq!(rt.enforcement_mode(), EnforcementMode::Lease);

        // Enable orchestrator mode and verify initialize instructions default to `lease`.
        rt.set_enabled(true).unwrap();
        let instr = rt.build_initialize_instructions(&rw_policy).unwrap();
        assert!(instr.contains("lease"));
        assert!(instr.contains("orchestrator_lease"));

        // Switch enforcement_mode to "advisory", then back to "lease" via handle_config.
        let rev_before_adv = rt.state_revision();
        let adv = rt
            .handle_config(
                &rw_policy,
                &json!({ "action": "update_settings", "enforcement_mode": "advisory", "_origin": "local" }),
            )
            .unwrap();
        assert_eq!(adv["enforcement_mode"], "advisory");
        assert!(rt.state_revision() > rev_before_adv);
        assert_eq!(
            load_config_from(&cfg_path).unwrap().enforcement_mode,
            EnforcementMode::Advisory
        );

        let rev_before = rt.state_revision();
        let updated = rt
            .handle_config(
                &rw_policy,
                &json!({ "action": "update_settings", "enforcement_mode": "lease", "_origin": "local" }),
            )
            .unwrap();
        assert_eq!(updated["enforcement_mode"], "lease");
        assert!(rt.state_revision() > rev_before);

        // Persisted config reloads as `lease`.
        let reloaded = load_config_from(&cfg_path).unwrap();
        assert_eq!(reloaded.enforcement_mode, EnforcementMode::Lease);

        // Invalid enforcement_mode is rejected.
        let bad = rt
            .handle_config(
                &rw_policy,
                &json!({ "action": "update_settings", "enforcement_mode": "strict", "_origin": "local" }),
            )
            .unwrap_err();
        assert!(bad.contains("advisory"));

        // Create lease (read_only blocked for create).
        assert!(rt
            .handle_lease(
                &ro_policy,
                &json!({ "action": "create", "_origin": "local" })
            )
            .is_err());

        let created = rt
            .handle_lease(
                &rw_policy,
                &json!({
                    "action": "create",
                    "label": "rust-worker",
                    "scope_paths": ["crates/core"],
                    "allow_shell": false,
                    "ttl_sec": 120,
                    "_origin": "local"
                }),
            )
            .unwrap();
        assert_eq!(created["ok"], true);
        assert_eq!(created["active_leases"], 1);
        let lease_id = created["lease"]["lease_id"].as_str().unwrap().to_string();
        assert!(lease_id.starts_with("lease-"));

        // Status includes enforcement_mode and active_leases.
        let status = rt.handle_status(&rw_policy, &json!({})).unwrap();
        assert_eq!(status["enforcement_mode"], "lease");
        assert_eq!(status["active_leases"], 1);

        // List & revoke single lease.
        let listed = rt
            .handle_lease(&ro_policy, &json!({ "action": "list", "_origin": "local" }))
            .unwrap();
        assert_eq!(listed["count"], 1);

        let revoked = rt
            .handle_lease(
                &rw_policy,
                &json!({ "action": "revoke", "lease_id": lease_id, "_origin": "local" }),
            )
            .unwrap();
        assert_eq!(revoked["ok"], true);
        assert_eq!(revoked["active_leases"], 0);

        // Create two more leases and verify transitioning Lease -> Advisory revokes all.
        rt.handle_lease(
            &rw_policy,
            &json!({ "action": "create", "label": "a", "_origin": "local" }),
        )
        .unwrap();
        rt.handle_lease(
            &rw_policy,
            &json!({ "action": "create", "label": "b", "_origin": "local" }),
        )
        .unwrap();
        assert_eq!(rt.leases().active_count(), 2);

        rt.handle_config(
            &rw_policy,
            &json!({ "action": "update_settings", "enforcement_mode": "advisory", "_origin": "local" }),
        )
        .unwrap();
        assert_eq!(rt.leases().active_count(), 0);

        // Switch back to Lease, create leases again, and verify disabling orchestrator mode revokes all.
        rt.handle_config(
            &rw_policy,
            &json!({ "action": "update_settings", "enforcement_mode": "lease", "_origin": "local" }),
        )
        .unwrap();
        rt.handle_lease(
            &rw_policy,
            &json!({ "action": "create", "label": "c", "_origin": "local" }),
        )
        .unwrap();
        rt.handle_lease(
            &rw_policy,
            &json!({ "action": "create", "label": "d", "_origin": "local" }),
        )
        .unwrap();
        assert_eq!(rt.leases().active_count(), 2);

        rt.set_enabled(false).unwrap();
        assert_eq!(rt.leases().active_count(), 0);
    }

    #[test]
    fn handle_lease_blocks_remote_enumeration_revocation_and_read_only_mutations() {
        let dir = TempDir::new("lease-acl");
        let rt = OrchestratorRuntime::with_config_path(dir.path.join("orchestrator.json"));
        rt.set_enabled(true).unwrap();
        let rw_policy = NodePolicy {
            workspace: dir.path.clone(),
            read_only: false,
            allow_shell: true,
            ..NodePolicy::default()
        };
        let ro_policy = NodePolicy {
            workspace: dir.path.clone(),
            read_only: true,
            allow_shell: true,
            ..NodePolicy::default()
        };

        let created = rt
            .handle_lease(
                &rw_policy,
                &json!({ "action": "create", "label": "op-lease", "_origin": "local" }),
            )
            .unwrap();
        let lease_id = created["lease"]["lease_id"].as_str().unwrap().to_string();

        // Any origin other than `local` (including omitted, mcp, web, unknown)
        // must be rejected for list, revoke, and revoke_all.
        for payload in [
            json!({ "action": "list" }),
            json!({ "action": "list", "_origin": "mcp" }),
            json!({ "action": "list", "_origin": "web" }),
            json!({ "action": "list", "_origin": "other" }),
            json!({ "action": "revoke", "lease_id": lease_id }),
            json!({ "action": "revoke", "lease_id": lease_id, "_origin": "mcp" }),
            json!({ "action": "revoke", "lease_id": lease_id, "_origin": "web" }),
            json!({ "action": "revoke_all" }),
            json!({ "action": "revoke_all", "_origin": "mcp" }),
            json!({ "action": "revoke_all", "_origin": "web" }),
        ] {
            let err = rt.handle_lease(&rw_policy, &payload).unwrap_err();
            assert!(
                err.starts_with("orchestrator_lease_protected:"),
                "expected orchestrator_lease_protected for {payload}, got: {err}"
            );
        }
        assert_eq!(rt.leases().active_count(), 1);

        // Mutating lease actions (revoke / revoke_all) are also blocked in read_only mode.
        for payload in [
            json!({ "action": "revoke", "lease_id": lease_id, "_origin": "local" }),
            json!({ "action": "revoke_all", "_origin": "local" }),
        ] {
            let err = rt.handle_lease(&ro_policy, &payload).unwrap_err();
            assert!(
                err.contains("read-only mode"),
                "expected read-only error for {payload}, got: {err}"
            );
        }
        assert_eq!(rt.leases().active_count(), 1);

        // Local operator in rw mode can revoke_all cleanly.
        let revoked_all = rt
            .handle_lease(
                &rw_policy,
                &json!({ "action": "revoke_all", "_origin": "local" }),
            )
            .unwrap();
        assert_eq!(revoked_all["ok"], true);
        assert_eq!(revoked_all["revoked_count"], 1);
        assert_eq!(revoked_all["active_leases"], 0);
    }

    #[test]
    fn non_containerized_sandbox_blocks_cli_target_even_with_task_read_only() {
        let dir = TempDir::new("sandbox-cli-ro");
        let rw_policy = NodePolicy {
            workspace: dir.path.clone(),
            read_only: false,
            allow_shell: true,
            ..NodePolicy::default()
        };
        let ro_policy = NodePolicy {
            workspace: dir.path.clone(),
            read_only: true,
            allow_shell: true,
            ..NodePolicy::default()
        };

        let non_containerized = crate::node_tools::SandboxState {
            enabled: true,
            workspace: Some(dir.path.clone()),
            runtime: "workspace-guard".to_string(),
            container: String::new(),
            network: false,
        };
        let containerized = crate::node_tools::SandboxState {
            enabled: true,
            workspace: Some(dir.path.clone()),
            runtime: "docker".to_string(),
            container: "rhm-sandbox".to_string(),
            network: false,
        };

        for kind in [CliHarnessKind::Dsh, CliHarnessKind::Codex] {
            let harness = sample_cli_harness("test-cli", kind);
            let err_task_ro = validate_cli_target_with_sandbox(
                &harness,
                &rw_policy,
                true,
                None,
                Some(&non_containerized),
            )
            .err()
            .expect("task read_only=true must not bypass non-containerized sandbox");
            assert!(
                err_task_ro.contains("sandbox_shell_blocked"),
                "unexpected error: {err_task_ro}"
            );

            let err_srv_ro = validate_cli_target_with_sandbox(
                &harness,
                &ro_policy,
                false,
                None,
                Some(&non_containerized),
            )
            .err()
            .expect("server read_only must not bypass non-containerized sandbox");
            assert!(
                err_srv_ro.contains("sandbox_shell_blocked"),
                "unexpected error: {err_srv_ro}"
            );

            // Containerized sandbox permits read-only sandbox harnesses.
            assert!(validate_cli_target_with_sandbox(
                &harness,
                &rw_policy,
                true,
                None,
                Some(&containerized),
            )
            .is_ok());
            assert!(validate_cli_target_with_sandbox(
                &harness,
                &ro_policy,
                false,
                None,
                Some(&containerized),
            )
            .is_ok());
        }
    }

    #[test]
    fn dispatch_with_active_sandbox_refuses_worktree_outside_workspace() {
        let dir = TempDir::new("sandbox-dispatch-wt");
        let repo = dir.path.join("ws-repo");
        std::fs::create_dir_all(&repo).unwrap();
        let status = std::process::Command::new("git")
            .args(["-C", repo.to_str().unwrap(), "init"])
            .status()
            .expect("git init");
        assert!(status.success());

        let rt = OrchestratorRuntime::with_config_path(dir.path.join("orchestrator.json"));
        rt.set_enabled(true).unwrap();

        let policy_lock = std::sync::Mutex::new(NodePolicy {
            workspace: repo.clone(),
            read_only: false,
            allow_shell: true,
            ..NodePolicy::default()
        });

        struct SandboxOffGuard<'a>(&'a std::sync::Mutex<NodePolicy>);
        impl Drop for SandboxOffGuard<'_> {
            fn drop(&mut self) {
                let _ = crate::node_tools::node_control(
                    self.0,
                    &json!({ "action": "sandbox", "enabled": false, "_origin": "local" }),
                );
            }
        }

        crate::node_tools::node_control(
            &policy_lock,
            &json!({
                "action": "sandbox",
                "enabled": true,
                "workspace": repo.to_string_lossy(),
                "_origin": "local"
            }),
        )
        .expect("enable sandbox");
        let _guard = SandboxOffGuard(&policy_lock);

        let policy = policy_lock.lock().unwrap().clone();
        let err = rt
            .handle_dispatch(
                &policy,
                &json!({
                    "prompt": "edit file",
                    "worktree": true,
                    "wait": false
                }),
            )
            .expect_err("dispatch with worktree=true outside sandbox workspace must fail");
        assert!(err.contains("sandbox:"), "unexpected error: {err}");
        assert!(
            !dir.path.join(".rhm-worktrees").exists(),
            "refused dispatch must not create .rhm-worktrees outside workspace"
        );
    }
}
