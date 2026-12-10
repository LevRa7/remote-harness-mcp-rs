//! Parallel discovery of local CLI coding harnesses and OpenAI/Ollama HTTP
//! endpoint model probing.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use serde_json::Value;

use crate::orchestrator::config::{
    now_unix_ms, resolve_and_validate_endpoint, validate_endpoint_url, validate_resolved_ips,
    AgentRole, CliHarnessConfig, CliHarnessKind, HarnessSource,
};
use crate::shell_tools::{kill_process_tree, sanitize_output};

pub const CLI_PROBE_TIMEOUT: Duration = Duration::from_millis(3_500);
pub const CLI_MODELS_TIMEOUT: Duration = Duration::from_millis(8_000);
pub const SHIM_VALIDATE_TIMEOUT: Duration = Duration::from_millis(2_500);
pub const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
pub const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_CAPTURE_CAP: usize = 256 * 1024;

#[cfg(windows)]
fn dsh_electron_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        roots.push(
            PathBuf::from(local)
                .join("Programs")
                .join("DeepSeek Harness"),
        );
    }
    if let Some(pf) = std::env::var_os("ProgramFiles").filter(|v| !v.is_empty()) {
        roots.push(PathBuf::from(pf).join("DeepSeek Harness"));
    }
    for dir in extra_bin_dirs() {
        roots.push(dir.clone());
        roots.push(dir.join("DeepSeek Harness"));
    }
    roots
}

#[cfg(target_os = "macos")]
fn dsh_macos_app_roots() -> Vec<PathBuf> {
    let mut roots = vec![PathBuf::from("/Applications/DeepSeek Harness.app")];
    if let Some(home) = home_dir() {
        roots.push(home.join("Applications").join("DeepSeek Harness.app"));
    }
    roots
}

/// Result of probing a single built-in CLI harness.
#[derive(Debug, Clone)]
pub struct DiscoveredHarness {
    pub kind: CliHarnessKind,
    pub detected: bool,
    pub command: String,
    pub version: Option<String>,
    pub args_template: Vec<String>,
    pub providers: Vec<String>,
    pub discovered_models: Vec<String>,
    pub models_updated_at_unix_ms: Option<u64>,
    pub default_model: Option<String>,
}

/// Probe all 8 built-in CLI harnesses concurrently with strict per-probe timeouts.
pub fn discover_builtin_harnesses() -> Vec<DiscoveredHarness> {
    let kinds = [
        CliHarnessKind::Agy,
        CliHarnessKind::OpenCode,
        CliHarnessKind::Dsh,
        CliHarnessKind::Codex,
        CliHarnessKind::ClaudeCode,
        CliHarnessKind::Omp,
        CliHarnessKind::Kimi,
        CliHarnessKind::Copilot,
    ];

    thread::scope(|scope| {
        let handles: Vec<_> = kinds
            .into_iter()
            .map(|kind| scope.spawn(move || probe_kind(kind)))
            .collect();
        handles
            .into_iter()
            .filter_map(|handle| handle.join().ok())
            .collect()
    })
}

/// Probe only the specified built-in CLI harness kinds concurrently (used for
/// periodic background model-cache refreshes of stale detected harnesses).
pub fn discover_harness_kinds(kinds: &[CliHarnessKind]) -> Vec<DiscoveredHarness> {
    thread::scope(|scope| {
        let handles: Vec<_> = kinds
            .iter()
            .copied()
            .map(|kind| scope.spawn(move || probe_kind(kind)))
            .collect();
        handles
            .into_iter()
            .filter_map(|handle| handle.join().ok())
            .collect()
    })
}

/// Merge newly discovered built-in harness metadata into `existing` while
/// preserving user-configured fields (`enabled`, `allowed_models`, `role`,
/// `mutates_workspace`, custom harnesses, and user-chosen `default_model`).
pub fn merge_discovered_harnesses(
    existing: &mut Vec<CliHarnessConfig>,
    discovered: Vec<DiscoveredHarness>,
) {
    for probe in discovered {
        if let Some(entry) = existing
            .iter_mut()
            .find(|h| !h.is_custom && h.kind == probe.kind)
        {
            let is_manifest = entry.source == HarnessSource::Manifest;
            entry.detected = probe.detected;
            if probe.detected {
                if !is_manifest && !probe.command.is_empty() {
                    entry.command = probe.command;
                }
                if probe.version.is_some() {
                    entry.version = probe.version;
                }
                if !is_manifest {
                    entry.args_template = probe.args_template.clone();
                }
            } else {
                if !is_manifest {
                    entry.command.clear();
                    entry.args_template.clear();
                }
                entry.version = None;
            }
            if !probe.providers.is_empty() || !probe.detected {
                entry.providers = probe.providers;
            }
            // Preserve previously cached models if a probe transiently returned none.
            if !probe.discovered_models.is_empty() || !probe.detected {
                entry.discovered_models = probe.discovered_models;
                entry.models_updated_at_unix_ms = probe.models_updated_at_unix_ms;
            } else if probe.models_updated_at_unix_ms.is_some()
                && entry.models_updated_at_unix_ms.is_none()
            {
                entry.models_updated_at_unix_ms = probe.models_updated_at_unix_ms;
            }
            if entry.default_model.is_none() {
                entry.default_model = probe.default_model;
            }
        } else {
            existing.push(CliHarnessConfig {
                id: probe.kind.default_id().to_string(),
                name: probe.kind.display_name().to_string(),
                kind: probe.kind,
                enabled: false,
                command: probe.command,
                version: probe.version,
                detected: probe.detected,
                is_custom: false,
                source: HarnessSource::Builtin,
                args_template: probe.args_template,
                prompt_via_stdin: matches!(probe.kind, CliHarnessKind::Codex),
                blocked_patterns: Vec::new(),
                providers: probe.providers,
                discovered_models: probe.discovered_models,
                models_updated_at_unix_ms: probe.models_updated_at_unix_ms,
                allowed_models: Vec::new(),
                default_model: probe.default_model,
                role: default_role_for_kind(probe.kind),
                mutates_workspace: true,
            });
        }
    }
}

fn default_role_for_kind(kind: CliHarnessKind) -> AgentRole {
    match kind {
        CliHarnessKind::Codex | CliHarnessKind::ClaudeCode | CliHarnessKind::OpenCode => {
            AgentRole::Coding
        }
        CliHarnessKind::Dsh | CliHarnessKind::Kimi => AgentRole::Reasoning,
        CliHarnessKind::Agy | CliHarnessKind::Omp | CliHarnessKind::Copilot => AgentRole::Fast,
        CliHarnessKind::Custom => AgentRole::Coding,
    }
}

fn probe_kind(kind: CliHarnessKind) -> DiscoveredHarness {
    match kind {
        CliHarnessKind::Agy => probe_agy(),
        CliHarnessKind::OpenCode => probe_opencode(),
        CliHarnessKind::Dsh => probe_dsh(),
        CliHarnessKind::Codex => probe_codex(),
        CliHarnessKind::ClaudeCode => probe_claude(),
        CliHarnessKind::Omp => probe_omp(),
        CliHarnessKind::Kimi => probe_kimi(),
        CliHarnessKind::Copilot => probe_copilot(),
        CliHarnessKind::Custom => empty_discovered(CliHarnessKind::Custom),
    }
}

fn empty_discovered(kind: CliHarnessKind) -> DiscoveredHarness {
    DiscoveredHarness {
        kind,
        detected: false,
        command: String::new(),
        version: None,
        args_template: Vec::new(),
        providers: Vec::new(),
        discovered_models: Vec::new(),
        models_updated_at_unix_ms: None,
        default_model: None,
    }
}

fn probe_agy() -> DiscoveredHarness {
    let mut extra = Vec::new();
    #[cfg(windows)]
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        extra.push(PathBuf::from(local).join("agy").join("bin").join("agy.exe"));
    }
    #[cfg(not(windows))]
    if let Some(home) = home_dir() {
        extra.push(home.join(".local").join("bin").join("agy"));
    }

    let Some(bin) = find_executable("agy", &extra) else {
        return empty_discovered(CliHarnessKind::Agy);
    };
    let version = probe_version(&bin, &["--version"], &[]);
    let models = run_probe_command(&bin, &["models"], &[], CLI_MODELS_TIMEOUT)
        .map(|out| parse_agy_models_tsv(&out))
        .unwrap_or_default();
    let default_model = models.first().cloned();
    let updated_at = (!models.is_empty()).then(now_unix_ms);

    DiscoveredHarness {
        kind: CliHarnessKind::Agy,
        detected: true,
        command: bin.to_string_lossy().into_owned(),
        version,
        args_template: Vec::new(),
        providers: Vec::new(),
        discovered_models: models,
        models_updated_at_unix_ms: updated_at,
        default_model,
    }
}

fn probe_opencode() -> DiscoveredHarness {
    let mut extra = Vec::new();
    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            extra.push(
                PathBuf::from(local)
                    .join("Programs")
                    .join("Opencode")
                    .join("opencode.exe"),
            );
        }
        if let Some(pf) = std::env::var_os("ProgramFiles").filter(|v| !v.is_empty()) {
            extra.push(PathBuf::from(pf).join("Opencode").join("opencode.exe"));
        }
        if let Some(home) = home_dir() {
            extra.push(home.join(".opencode").join("bin").join("opencode.exe"));
            extra.push(home.join(".opencode").join("bin").join("opencode.cmd"));
        }
    }
    #[cfg(not(windows))]
    if let Some(home) = home_dir() {
        extra.push(home.join(".opencode").join("bin").join("opencode"));
    }

    let Some(bin) = find_executable("opencode", &extra) else {
        return empty_discovered(CliHarnessKind::OpenCode);
    };
    let version = probe_version(&bin, &["--version"], &[]);

    let mut providers = BTreeSet::new();
    let mut models = BTreeSet::new();
    let mut default_model = None;

    // 1. Query OpenCode CLI directly (`opencode models`) for all active providers/models.
    if let Some(out) = run_probe_command(&bin, &["models"], &[], CLI_MODELS_TIMEOUT) {
        let (cli_models, cli_providers) = parse_opencode_models_output(&out);
        models.extend(cli_models);
        providers.extend(cli_providers);
    }

    // 2. Read user config + auth provider keys (never secrets) and merge OpenCode's
    //    local models.dev cache (~/.cache/opencode/models.json) for all configured
    //    or authenticated providers (ensures providers like `opencode-go` list all
    //    their models even when a plugin slows down or blocks `opencode models`).
    if let Some(home) = home_dir() {
        let cfg_path = home.join(".config").join("opencode").join("opencode.json");
        if let Ok(raw) = fs::read_to_string(&cfg_path) {
            let (cfg_models, cfg_providers, cfg_default) = parse_opencode_config_json(&raw);
            models.extend(cfg_models);
            providers.extend(cfg_providers);
            if default_model.is_none() {
                default_model = cfg_default;
            }
        }
        // Only read top-level provider keys from auth.json — NEVER read tokens/secrets.
        let auth_path = home
            .join(".local")
            .join("share")
            .join("opencode")
            .join("auth.json");
        if let Ok(raw) = fs::read_to_string(&auth_path) {
            providers.extend(parse_opencode_auth_providers(&raw));
        }

        if !providers.is_empty() {
            let cache_path = home.join(".cache").join("opencode").join("models.json");
            if let Ok(raw) = fs::read_to_string(&cache_path) {
                let prov_vec: Vec<String> = providers.iter().cloned().collect();
                models.extend(parse_opencode_models_cache_for_providers(&raw, &prov_vec));
            }
        }
    }

    let discovered_models: Vec<String> = models.into_iter().collect();
    if default_model.is_none() {
        default_model = discovered_models.first().cloned();
    }
    let updated_at = (!discovered_models.is_empty()).then(now_unix_ms);

    DiscoveredHarness {
        kind: CliHarnessKind::OpenCode,
        detected: true,
        command: bin.to_string_lossy().into_owned(),
        version,
        args_template: Vec::new(),
        providers: providers.into_iter().collect(),
        discovered_models,
        models_updated_at_unix_ms: updated_at,
        default_model,
    }
}

fn select_dsh_default_model(discovered_models: &[String]) -> Option<String> {
    if discovered_models.iter().any(|m| m == "deepseek-chat") {
        Some("deepseek-chat".to_string())
    } else {
        discovered_models.first().cloned()
    }
}

fn is_dsh_non_provider_key(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "config"
            | "models"
            | "model"
            | "provider"
            | "providers"
            | "fork"
            | "spawn"
            | "disabled"
            | "enabled"
            | "name"
            | "id"
            | "type"
            | "default"
            | "options"
            | "settings"
            | "plugins"
            | "env"
            | "headers"
            | "baseurl"
            | "base_url"
            | "base-url"
            | "url"
            | "endpoint"
            | "timeout"
            | "proxy"
    )
}

fn normalize_dsh_provider(provider: &str) -> String {
    let trimmed = provider.trim();
    if trimmed.eq_ignore_ascii_case("deepseek-official") {
        "deepseek".to_string()
    } else {
        trimmed.to_string()
    }
}

fn normalize_dsh_model(model: &str) -> String {
    let trimmed = model.trim();
    if let Some(rest) = trimmed.strip_prefix("deepseek-official/") {
        rest.trim().to_string()
    } else if let Some(rest) = trimmed.strip_prefix("deepseek/") {
        rest.trim().to_string()
    } else {
        trimmed.to_string()
    }
}

fn probe_dsh() -> DiscoveredHarness {
    if let Some(bin) = find_executable("dsh", &[]) {
        let version = probe_version(&bin, &["--version"], &[]);
        let (providers, discovered_models) =
            discover_dsh_providers_and_models(Some(&bin), None, &[]);
        let default_model = select_dsh_default_model(&discovered_models);
        let updated_at = (!discovered_models.is_empty()).then(now_unix_ms);
        return DiscoveredHarness {
            kind: CliHarnessKind::Dsh,
            detected: true,
            command: bin.to_string_lossy().into_owned(),
            version,
            args_template: Vec::new(),
            providers,
            discovered_models,
            models_updated_at_unix_ms: updated_at,
            default_model,
        };
    }

    #[cfg(windows)]
    {
        for root in dsh_electron_roots() {
            let electron = root.join("DeepSeek Harness.exe");
            let asar = root.join("resources").join("app.asar");
            if electron.is_file() && asar.is_file() {
                let bin_js = asar
                    .join("dsh")
                    .join("node_modules")
                    .join("@deepseek-ai")
                    .join("dsh")
                    .join("lib")
                    .join("bin.js");
                let bin_js_str = bin_js.to_string_lossy().into_owned();
                let version = probe_version(
                    &electron,
                    &[&bin_js_str, "--version"],
                    &[("ELECTRON_RUN_AS_NODE", "1")],
                );
                let (providers, discovered_models) = discover_dsh_providers_and_models(
                    Some(&electron),
                    Some(&bin_js_str),
                    &[("ELECTRON_RUN_AS_NODE", "1")],
                );
                let default_model = select_dsh_default_model(&discovered_models);
                let updated_at = (!discovered_models.is_empty()).then(now_unix_ms);
                return DiscoveredHarness {
                    kind: CliHarnessKind::Dsh,
                    detected: true,
                    command: electron.to_string_lossy().into_owned(),
                    version,
                    args_template: vec![bin_js_str],
                    providers,
                    discovered_models,
                    models_updated_at_unix_ms: updated_at,
                    default_model,
                };
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        for app_root in dsh_macos_app_roots() {
            let cli_wrapper = app_root
                .join("Contents")
                .join("Resources")
                .join("runtime")
                .join("cli")
                .join("bin")
                .join("dsh");
            if cli_wrapper.is_file() {
                let version = probe_version(&cli_wrapper, &["--version"], &[]);
                let (providers, discovered_models) =
                    discover_dsh_providers_and_models(Some(&cli_wrapper), None, &[]);
                let default_model = select_dsh_default_model(&discovered_models);
                let updated_at = (!discovered_models.is_empty()).then(now_unix_ms);
                return DiscoveredHarness {
                    kind: CliHarnessKind::Dsh,
                    detected: true,
                    command: cli_wrapper.to_string_lossy().into_owned(),
                    version,
                    args_template: Vec::new(),
                    providers,
                    discovered_models,
                    models_updated_at_unix_ms: updated_at,
                    default_model,
                };
            }
            let electron = app_root
                .join("Contents")
                .join("MacOS")
                .join("DeepSeek Harness");
            let asar = app_root.join("Contents").join("Resources").join("app.asar");
            if electron.is_file() && asar.is_file() {
                let bin_js = asar
                    .join("dsh")
                    .join("node_modules")
                    .join("@deepseek-ai")
                    .join("dsh")
                    .join("lib")
                    .join("bin.js");
                let bin_js_str = bin_js.to_string_lossy().into_owned();
                let version = probe_version(
                    &electron,
                    &[&bin_js_str, "--version"],
                    &[("ELECTRON_RUN_AS_NODE", "1")],
                );
                let (providers, discovered_models) = discover_dsh_providers_and_models(
                    Some(&electron),
                    Some(&bin_js_str),
                    &[("ELECTRON_RUN_AS_NODE", "1")],
                );
                let default_model = select_dsh_default_model(&discovered_models);
                let updated_at = (!discovered_models.is_empty()).then(now_unix_ms);
                return DiscoveredHarness {
                    kind: CliHarnessKind::Dsh,
                    detected: true,
                    command: electron.to_string_lossy().into_owned(),
                    version,
                    args_template: vec![bin_js_str],
                    providers,
                    discovered_models,
                    models_updated_at_unix_ms: updated_at,
                    default_model,
                };
            }
        }
    }

    empty_discovered(CliHarnessKind::Dsh)
}

fn discover_dsh_providers_and_models(
    bin: Option<&Path>,
    bin_js: Option<&str>,
    extra_env: &[(&str, &str)],
) -> (Vec<String>, Vec<String>) {
    let mut providers = BTreeSet::new();
    let mut models = BTreeSet::new();
    providers.insert("deepseek".to_string());
    models.insert("deepseek-chat".to_string());
    models.insert("deepseek-reasoner".to_string());

    // 1. Query `dsh --profile headless --dump-config` directly for active providers/models.
    if let Some(exe) = bin {
        let mut dump_args: Vec<&str> = Vec::new();
        if let Some(js) = bin_js {
            dump_args.push(js);
        }
        dump_args.extend(["--profile", "headless", "--dump-config"]);
        if let Some(out) = run_probe_command(exe, &dump_args, extra_env, CLI_PROBE_TIMEOUT) {
            let (p_list, m_list) = parse_dsh_yaml_providers_models(&out);
            for p in p_list {
                let normalized = normalize_dsh_provider(&p);
                if !normalized.is_empty() && !is_dsh_non_provider_key(&normalized) {
                    providers.insert(normalized);
                }
            }
            for m in m_list {
                let normalized = normalize_dsh_model(&m);
                if !normalized.is_empty() {
                    models.insert(normalized);
                }
            }
        }
    }

    let dsh_home = std::env::var_os("DSH_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|h| h.join(".dsh")));

    if let Some(dsh_dir) = dsh_home {
        // 2. Inspect all profile cordis*.yml / cordis.patch.yml (non-secret provider/model keys only).
        let mut profile_dirs: Vec<PathBuf> = ["headless", "web", "tui", "desktop"]
            .into_iter()
            .map(|p| dsh_dir.join("profiles").join(p))
            .collect();
        if let Ok(entries) = fs::read_dir(dsh_dir.join("profiles")) {
            for entry in entries.filter_map(Result::ok) {
                let path = entry.path();
                if path.is_dir() && !profile_dirs.contains(&path) {
                    profile_dirs.push(path);
                }
            }
        }
        for profile_dir in profile_dirs {
            for fname in ["cordis.patch.yml", "cordis.yml"] {
                let p = profile_dir.join(fname);
                if let Ok(raw) = fs::read_to_string(&p) {
                    let (p_list, m_list) = parse_dsh_yaml_providers_models(&raw);
                    for prov in p_list {
                        let normalized = normalize_dsh_provider(&prov);
                        if !normalized.is_empty() && !is_dsh_non_provider_key(&normalized) {
                            providers.insert(normalized);
                        }
                    }
                    for model in m_list {
                        let normalized = normalize_dsh_model(&model);
                        if !normalized.is_empty() {
                            models.insert(normalized);
                        }
                    }
                }
            }
        }

        // 3. Inspect recent dsh session cache for custom providers/models actually used.
        let sess_dir = dsh_dir
            .join("storages")
            .join("session_projcache")
            .join("sessions");
        if let Ok(entries) = fs::read_dir(&sess_dir) {
            let mut files: Vec<_> = entries
                .filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|e| e == "json"))
                .filter_map(|p| {
                    let mtime = fs::metadata(&p).and_then(|m| m.modified()).ok()?;
                    Some((mtime, p))
                })
                .collect();
            files.sort_by_key(|a| std::cmp::Reverse(a.0));
            for (_, path) in files.into_iter().take(25) {
                if let Ok(raw) = fs::read_to_string(&path) {
                    if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                        if let Some(last) = val.pointer("/record/rows/modelSelection/val/lastUsed")
                        {
                            let prov = last
                                .get("provider")
                                .and_then(Value::as_str)
                                .map(normalize_dsh_provider)
                                .filter(|s| !s.is_empty() && !is_dsh_non_provider_key(s));
                            let mod_name = last
                                .get("model")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty());
                            if let Some(ref p) = prov {
                                providers.insert(p.clone());
                            }
                            if let (Some(p), Some(m)) = (&prov, mod_name) {
                                let normalized = if m.contains('/') {
                                    normalize_dsh_model(m)
                                } else {
                                    normalize_dsh_model(&format!("{p}/{m}"))
                                };
                                if !normalized.is_empty() {
                                    models.insert(normalized);
                                }
                            } else if let Some(m) = mod_name {
                                let normalized = normalize_dsh_model(m);
                                if !normalized.is_empty() {
                                    models.insert(normalized);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 4. Also check opencode auth.json provider names (without reading secrets).
    if let Some(home) = home_dir() {
        let auth_path = home
            .join(".local")
            .join("share")
            .join("opencode")
            .join("auth.json");
        if let Ok(raw) = fs::read_to_string(&auth_path) {
            for p in parse_opencode_auth_providers(&raw) {
                let normalized = normalize_dsh_provider(&p);
                if !normalized.is_empty() && !is_dsh_non_provider_key(&normalized) {
                    providers.insert(normalized);
                }
            }
        }
    }

    // 5. Query DSH's own bundled `@earendil-works/pi-ai` provider catalog via its
    //    Node/Electron runtime for every discovered provider.
    if let Some(exe) = bin {
        let prov_list: Vec<String> = providers.iter().cloned().collect();
        if let Some(catalog_models) = query_dsh_piai_catalog(exe, bin_js, extra_env, &prov_list) {
            for m in catalog_models {
                let normalized = normalize_dsh_model(&m);
                if !normalized.is_empty() {
                    models.insert(normalized);
                }
            }
        }
    }

    (
        providers.into_iter().collect(),
        models.into_iter().collect(),
    )
}

fn locate_dsh_piai_data_dir(bin_path: &Path) -> Option<PathBuf> {
    let resolved = fs::canonicalize(bin_path).unwrap_or_else(|_| bin_path.to_path_buf());
    for anc in resolved.ancestors() {
        let candidates = [
            anc.join("node_modules")
                .join("@earendil-works")
                .join("pi-ai")
                .join("dist")
                .join("providers")
                .join("data"),
            anc.join("@earendil-works")
                .join("pi-ai")
                .join("dist")
                .join("providers")
                .join("data"),
            anc.join("node_modules")
                .join("@deepseek-ai")
                .join("dsh")
                .join("node_modules")
                .join("@earendil-works")
                .join("pi-ai")
                .join("dist")
                .join("providers")
                .join("data"),
        ];
        for candidate in candidates {
            if candidate.is_dir() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Locate DSH's Electron binary and bundled `app.asar` `pi-ai` catalog dir
/// starting from a `dsh` CLI wrapper or binary path.
fn locate_dsh_electron_asar(bin_path: &Path) -> Option<(PathBuf, String)> {
    let resolved = fs::canonicalize(bin_path).unwrap_or_else(|_| bin_path.to_path_buf());
    for anc in resolved.ancestors() {
        let candidates = [
            (
                anc.join("app.asar"),
                anc.parent()
                    .map(|p| p.join("MacOS").join("DeepSeek Harness")),
            ),
            (
                anc.join("app.asar"),
                anc.parent().map(|p| p.join("DeepSeek Harness.exe")),
            ),
            (
                anc.join("app.asar"),
                anc.parent().map(|p| p.join("deepseek-harness")),
            ),
            (
                anc.join("resources").join("app.asar"),
                Some(anc.join("DeepSeek Harness.exe")),
            ),
            (
                anc.join("resources").join("app.asar"),
                Some(anc.join("deepseek-harness")),
            ),
            (
                anc.join("Contents").join("Resources").join("app.asar"),
                Some(anc.join("Contents").join("MacOS").join("DeepSeek Harness")),
            ),
        ];
        for (asar, exe_opt) in candidates {
            if let Some(electron_exe) = exe_opt {
                if asar.is_file() && electron_exe.is_file() {
                    let data_dir = asar
                        .join("dsh")
                        .join("node_modules")
                        .join("@earendil-works")
                        .join("pi-ai")
                        .join("dist")
                        .join("providers")
                        .join("data")
                        .to_string_lossy()
                        .into_owned();
                    return Some((electron_exe, data_dir));
                }
            }
        }
    }
    None
}

/// Query DSH's bundled `@earendil-works/pi-ai/dist/providers/data/<provider>.json`
/// catalog via either DSH's Electron-as-Node runtime (reads `.asar` natively on
/// Windows/macOS/Linux) or native `node` for npm-installed `dsh`.
fn query_dsh_piai_catalog(
    exe: &Path,
    bin_js: Option<&str>,
    extra_env: &[(&str, &str)],
    providers: &[String],
) -> Option<Vec<String>> {
    if providers.is_empty() {
        return None;
    }
    let (runtime_exe, runtime_env, data_dir): (PathBuf, &[(&str, &str)], String) =
        if let Some(js) = bin_js {
            let idx = js.find("node_modules")?;
            let node_modules = &js[..idx + "node_modules".len()];
            let data_dir = PathBuf::from(node_modules)
                .join("@earendil-works")
                .join("pi-ai")
                .join("dist")
                .join("providers")
                .join("data")
                .to_string_lossy()
                .into_owned();
            (exe.to_path_buf(), extra_env, data_dir)
        } else if let Some((electron_exe, data_dir)) = locate_dsh_electron_asar(exe) {
            (electron_exe, &[("ELECTRON_RUN_AS_NODE", "1")], data_dir)
        } else {
            let data_dir = locate_dsh_piai_data_dir(exe)?
                .to_string_lossy()
                .into_owned();
            let node_bin = find_executable("node", &[])?;
            (node_bin, &[], data_dir)
        };
    let prov_json = serde_json::to_string(providers).ok()?;
    let script = format!(
        "const fs=require('fs'),path=require('path');\
         const dir={dir_json};\
         const provs={prov_json};\
         const out=[];\
         const walk=(x,p)=>{{if(!x)return;if(Array.isArray(x)){{x.forEach(v=>walk(v,p));return;}}\
         if(typeof x==='object'){{if(typeof x.id==='string'){{out.push(p==='deepseek'?x.id:p+'/'+x.id);}}\
         else{{Object.values(x).forEach(v=>walk(v,p));}}}}}};\
         for(const p of provs){{try{{const f=path.join(dir,p+'.json');\
         if(fs.existsSync(f))walk(JSON.parse(fs.readFileSync(f,'utf8')),p);}}catch{{}}}}\
         process.stdout.write(JSON.stringify(out));",
        dir_json = serde_json::to_string(&data_dir).ok()?,
        prov_json = prov_json,
    );
    let raw = run_probe_command(
        &runtime_exe,
        &["-e", &script],
        runtime_env,
        CLI_PROBE_TIMEOUT,
    )?;
    serde_json::from_str::<Vec<String>>(raw.trim()).ok()
}

fn strip_yaml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '#' if !in_double && !in_single => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn split_yaml_kv(line: &str) -> Option<(&str, &str)> {
    let stripped = strip_yaml_comment(line).trim();
    let (k, v) = stripped.split_once(':')?;
    let key = k.trim().trim_matches('"').trim_matches('\'').trim();
    let val = v.trim();
    let val = if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2)
        || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2)
    {
        val[1..val.len() - 1].trim()
    } else {
        val
    };
    if key.is_empty() || val.is_empty() {
        None
    } else {
        Some((key, val))
    }
}

pub(crate) fn parse_dsh_yaml_providers_models(raw: &str) -> (Vec<String>, Vec<String>) {
    let mut providers = BTreeSet::new();
    let mut models = BTreeSet::new();
    let mut in_providers = false;
    let mut providers_indent: usize = 0;
    let mut provider_entry_indent: Option<usize> = None;
    let mut active_providers_entry: Option<String> = None;
    let mut in_provider_models: Option<(usize, String)> = None;
    let mut models_entry_indent: Option<usize> = None;
    let mut current_provider: Option<(usize, String)> = None;
    for line in raw.lines() {
        let no_comment = strip_yaml_comment(line);
        let trimmed = no_comment.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        let is_list_item = trimmed.starts_with("- ") || trimmed == "-";
        if let Some((prov_indent, _)) = &current_provider {
            if indent < *prov_indent || (is_list_item && indent <= *prov_indent) {
                current_provider = None;
            }
        }
        if let Some((m_indent, _)) = &in_provider_models {
            if indent <= *m_indent {
                in_provider_models = None;
                models_entry_indent = None;
            }
        }
        if in_providers && indent <= providers_indent {
            in_providers = false;
            provider_entry_indent = None;
            active_providers_entry = None;
            in_provider_models = None;
            models_entry_indent = None;
        }
        if trimmed == "providers:" {
            in_providers = true;
            providers_indent = indent;
            provider_entry_indent = None;
            active_providers_entry = None;
            in_provider_models = None;
            models_entry_indent = None;
            current_provider = None;
            continue;
        }
        let (key_indent, kv_source) = if let Some(rest) = trimmed.strip_prefix("- ") {
            let rest_trimmed = rest.trim_start();
            let offset = trimmed.len() - rest_trimmed.len();
            (indent + offset, rest_trimmed)
        } else {
            (indent, trimmed)
        };
        if in_providers {
            let entry_indent = *provider_entry_indent.get_or_insert(indent);
            if indent == entry_indent {
                active_providers_entry = None;
                in_provider_models = None;
                models_entry_indent = None;
                let candidate = if is_list_item {
                    split_yaml_kv(kv_source)
                        .and_then(|(k, v)| matches!(k, "id" | "name" | "provider").then_some(v))
                } else if let Some((k, _)) = split_yaml_kv(kv_source) {
                    Some(k)
                } else if trimmed.ends_with(':') {
                    Some(
                        trimmed
                            .trim_end_matches(':')
                            .trim()
                            .trim_matches('"')
                            .trim_matches('\'')
                            .trim(),
                    )
                } else {
                    None
                };
                if let Some(name) = candidate {
                    if !name.is_empty() && !is_secret_key(name) && !is_dsh_non_provider_key(name) {
                        let normalized = normalize_dsh_provider(name);
                        if !normalized.is_empty() && !is_dsh_non_provider_key(&normalized) {
                            providers.insert(normalized.clone());
                            active_providers_entry = Some(normalized);
                        }
                    }
                }
            } else if indent > entry_indent {
                if trimmed == "models:" {
                    if let Some(prov) = &active_providers_entry {
                        in_provider_models = Some((indent, prov.clone()));
                        models_entry_indent = None;
                        continue;
                    }
                } else if let Some((_, prov)) = &in_provider_models {
                    if let Some((k, v)) = split_yaml_kv(kv_source) {
                        if matches!(k, "id" | "model" | "name") && !is_secret_key(v) {
                            let model = if v.contains('/') {
                                normalize_dsh_model(v)
                            } else {
                                normalize_dsh_model(&format!("{prov}/{v}"))
                            };
                            if !model.is_empty() {
                                models.insert(model);
                            }
                        }
                    } else if is_list_item {
                        let raw_item = kv_source.trim().trim_matches('"').trim_matches('\'').trim();
                        if !raw_item.is_empty()
                            && !raw_item.contains(':')
                            && !is_secret_key(raw_item)
                        {
                            let model = if raw_item.contains('/') {
                                normalize_dsh_model(raw_item)
                            } else {
                                normalize_dsh_model(&format!("{prov}/{raw_item}"))
                            };
                            if !model.is_empty() {
                                models.insert(model);
                            }
                        }
                    } else if trimmed.ends_with(':') {
                        let m_entry = *models_entry_indent.get_or_insert(indent);
                        if indent == m_entry {
                            let m_key = trimmed
                                .trim_end_matches(':')
                                .trim()
                                .trim_matches('"')
                                .trim_matches('\'')
                                .trim();
                            if !m_key.is_empty()
                                && !is_secret_key(m_key)
                                && !is_dsh_non_provider_key(m_key)
                            {
                                let model = if m_key.contains('/') {
                                    normalize_dsh_model(m_key)
                                } else {
                                    normalize_dsh_model(&format!("{prov}/{m_key}"))
                                };
                                if !model.is_empty() {
                                    models.insert(model);
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Some((k, v)) = split_yaml_kv(kv_source) {
            if k == "provider" && !is_secret_key(v) {
                let normalized = normalize_dsh_provider(v);
                if !normalized.is_empty() && !is_dsh_non_provider_key(&normalized) {
                    providers.insert(normalized.clone());
                    current_provider = Some((key_indent, normalized));
                } else {
                    current_provider = None;
                }
            } else if k == "model" && !is_secret_key(v) {
                let model = if v.contains('/') {
                    normalize_dsh_model(v)
                } else if let Some((prov_indent, p)) = &current_provider {
                    if key_indent == *prov_indent {
                        normalize_dsh_model(&format!("{p}/{v}"))
                    } else {
                        normalize_dsh_model(v)
                    }
                } else {
                    normalize_dsh_model(v)
                };
                if !model.is_empty() {
                    models.insert(model);
                }
            }
        }
    }
    (
        providers.into_iter().collect(),
        models.into_iter().collect(),
    )
}

fn probe_codex() -> DiscoveredHarness {
    let Some(bin) = find_executable("codex", &[]) else {
        return empty_discovered(CliHarnessKind::Codex);
    };
    let version = probe_version(&bin, &["--version"], &[]);

    let mut providers = BTreeSet::new();
    let mut models = BTreeSet::new();
    let mut default_model = None;

    // 1. Query Codex CLI directly (`codex debug models`, fallback `--bundled`).
    if let Some(out) = run_probe_command(&bin, &["debug", "models"], &[], CLI_MODELS_TIMEOUT)
        .or_else(|| {
            run_probe_command(
                &bin,
                &["debug", "models", "--bundled"],
                &[],
                CLI_PROBE_TIMEOUT,
            )
        })
    {
        models.extend(parse_codex_debug_models_json(&out));
    }

    // 2. Supplement with ~/.codex/config.toml (default model + custom providers).
    if let Some(home) = home_dir() {
        let cfg_path = home.join(".codex").join("config.toml");
        if let Ok(raw) = fs::read_to_string(&cfg_path) {
            let (m, p, def) = parse_codex_config_toml(&raw);
            models.extend(m);
            providers.extend(p);
            if default_model.is_none() {
                default_model = def;
            }
        }
    }

    let discovered_models: Vec<String> = models.into_iter().collect();
    if default_model.is_none() {
        default_model = discovered_models.first().cloned();
    }
    let updated_at = (!discovered_models.is_empty()).then(now_unix_ms);

    DiscoveredHarness {
        kind: CliHarnessKind::Codex,
        detected: true,
        command: bin.to_string_lossy().into_owned(),
        version,
        args_template: Vec::new(),
        providers: providers.into_iter().collect(),
        discovered_models,
        models_updated_at_unix_ms: updated_at,
        default_model,
    }
}

fn probe_claude() -> DiscoveredHarness {
    let mut extra = Vec::new();
    if let Some(home) = home_dir() {
        #[cfg(windows)]
        {
            extra.push(home.join(".claude").join("local").join("claude.exe"));
            extra.push(home.join(".claude").join("local").join("claude.cmd"));
        }
        #[cfg(not(windows))]
        {
            extra.push(home.join(".claude").join("local").join("claude"));
        }
    }

    let Some(bin) = find_executable("claude", &extra) else {
        return empty_discovered(CliHarnessKind::ClaudeCode);
    };
    let version = probe_version(&bin, &["--version"], &[]);

    let mut providers = BTreeSet::new();
    let mut models = BTreeSet::new();
    let mut default_model = None;

    if let Some(home) = home_dir() {
        let settings_path = home.join(".claude").join("settings.json");
        if let Ok(raw) = fs::read_to_string(&settings_path) {
            let (m, p, def) = parse_claude_settings_json(&raw);
            models.extend(m);
            providers.extend(p);
            default_model = def;
        }
    }

    // Claude Code has no `claude models` CLI subcommand; include official stable aliases
    // when settings.json did not populate an explicit model list.
    if models.is_empty() {
        for alias in ["sonnet", "opus", "haiku", "opusplan"] {
            models.insert(alias.to_string());
        }
    }

    let discovered_models: Vec<String> = models.into_iter().collect();
    if default_model.is_none() {
        default_model = Some("sonnet".to_string());
    }
    let updated_at = (!discovered_models.is_empty()).then(now_unix_ms);

    DiscoveredHarness {
        kind: CliHarnessKind::ClaudeCode,
        detected: true,
        command: bin.to_string_lossy().into_owned(),
        version,
        args_template: Vec::new(),
        providers: providers.into_iter().collect(),
        discovered_models,
        models_updated_at_unix_ms: updated_at,
        default_model,
    }
}

fn probe_omp() -> DiscoveredHarness {
    let Some(bin) = find_executable("omp", &[]) else {
        return empty_discovered(CliHarnessKind::Omp);
    };
    let version = probe_version(&bin, &["--version"], &[]);
    let (discovered_models, providers) =
        run_probe_command(&bin, &["models", "--json"], &[], CLI_MODELS_TIMEOUT)
            .map(|out| parse_omp_models_and_providers_json(&out))
            .unwrap_or_default();
    let default_model = discovered_models.first().cloned();
    let updated_at = (!discovered_models.is_empty()).then(now_unix_ms);

    DiscoveredHarness {
        kind: CliHarnessKind::Omp,
        detected: true,
        command: bin.to_string_lossy().into_owned(),
        version,
        args_template: Vec::new(),
        providers,
        discovered_models,
        models_updated_at_unix_ms: updated_at,
        default_model,
    }
}

fn probe_kimi() -> DiscoveredHarness {
    let Some(bin) = find_executable("kimi", &[]) else {
        return empty_discovered(CliHarnessKind::Kimi);
    };
    let version = probe_version(&bin, &["--version"], &[]);

    let mut models = BTreeSet::new();
    let mut providers = BTreeSet::new();
    let mut default_model = None;

    // 1. Query Kimi Code CLI directly (`kimi provider list --json`).
    if let Some(out) = run_probe_command(
        &bin,
        &["provider", "list", "--json"],
        &[],
        CLI_PROBE_TIMEOUT,
    ) {
        let (cli_models, cli_providers) = parse_kimi_provider_list_json(&out);
        models.extend(cli_models);
        providers.extend(cli_providers);
    }

    // 2. Supplement with ~/.kimi-code/config.toml (managed OAuth models live here).
    if let Some(home) = home_dir() {
        let candidates = [
            home.join(".kimi-code").join("config.toml"),
            home.join(".kimi").join("config.toml"),
        ];
        for path in candidates {
            if let Ok(raw) = fs::read_to_string(&path) {
                let (m, p, def) = parse_kimi_config_toml(&raw);
                models.extend(m);
                providers.extend(p);
                if default_model.is_none() {
                    default_model = def;
                }
                break;
            }
        }
    }

    let discovered_models: Vec<String> = models.into_iter().collect();
    if default_model.is_none() {
        default_model = discovered_models.first().cloned();
    }
    let updated_at = (!discovered_models.is_empty()).then(now_unix_ms);

    DiscoveredHarness {
        kind: CliHarnessKind::Kimi,
        detected: true,
        command: bin.to_string_lossy().into_owned(),
        version,
        args_template: Vec::new(),
        providers: providers.into_iter().collect(),
        discovered_models,
        models_updated_at_unix_ms: updated_at,
        default_model,
    }
}

fn probe_copilot() -> DiscoveredHarness {
    let Some(bin) = find_executable("copilot", &[]) else {
        return empty_discovered(CliHarnessKind::Copilot);
    };
    let version = probe_version(&bin, &["--version"], &[]);

    let mut providers = BTreeSet::new();
    providers.insert("github-copilot".to_string());
    let mut models = BTreeSet::new();

    // 1. Parse multi-line `--model ... (choices: ...)` from `copilot --help`.
    if let Some(out) = run_probe_command(&bin, &["--help"], &[], CLI_PROBE_TIMEOUT) {
        models.extend(parse_copilot_help_models(&out));
    }

    // 2. Supplement with BYOK providers/models in ~/.copilot/providers.json.
    let providers_path = std::env::var_os("COPILOT_PROVIDERS_CONFIG")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("COPILOT_HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join("providers.json"))
        })
        .or_else(|| home_dir().map(|h| h.join(".copilot").join("providers.json")));
    if let Some(path) = providers_path {
        if let Ok(raw) = fs::read_to_string(&path) {
            let (byok_models, byok_providers) = parse_copilot_providers_json(&raw);
            models.extend(byok_models);
            providers.extend(byok_providers);
        }
    }

    let discovered_models: Vec<String> = models.into_iter().collect();
    let default_model = discovered_models.first().cloned();
    let updated_at = (!discovered_models.is_empty()).then(now_unix_ms);

    DiscoveredHarness {
        kind: CliHarnessKind::Copilot,
        detected: true,
        command: bin.to_string_lossy().into_owned(),
        version,
        args_template: Vec::new(),
        providers: providers.into_iter().collect(),
        discovered_models,
        models_updated_at_unix_ms: updated_at,
        default_model,
    }
}

// ---------------------------------------------------------------------------
// Parsers (pub(crate) for unit tests; NEVER read secrets/tokens/keys)
// ---------------------------------------------------------------------------

pub(crate) fn parse_agy_models_tsv(output: &str) -> Vec<String> {
    let mut models = BTreeSet::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('-') || trimmed.starts_with('=') {
            continue;
        }
        let first = trimmed
            .split('\t')
            .next()
            .unwrap_or("")
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim();
        if first.is_empty() {
            continue;
        }
        let upper = first.to_ascii_uppercase();
        if matches!(upper.as_str(), "MODEL" | "MODELS" | "ID" | "NAME") {
            continue;
        }
        models.insert(first.to_string());
    }
    models.into_iter().collect()
}

pub(crate) fn parse_opencode_config_json(raw: &str) -> (Vec<String>, Vec<String>, Option<String>) {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return (Vec::new(), Vec::new(), None);
    };
    let mut models = BTreeSet::new();
    let mut providers = BTreeSet::new();
    let mut default_model = None;

    if let Some(m) = val.get("model").and_then(Value::as_str).map(str::trim) {
        if !m.is_empty() {
            default_model = Some(m.to_string());
            models.insert(m.to_string());
        }
    }
    if let Some(sm) = val
        .get("small_model")
        .and_then(Value::as_str)
        .map(str::trim)
    {
        if !sm.is_empty() {
            models.insert(sm.to_string());
        }
    }
    if let Some(prov_map) = val.get("provider").and_then(Value::as_object) {
        for (prov_name, prov_val) in prov_map {
            providers.insert(prov_name.clone());
            if let Some(model_map) = prov_val.get("models").and_then(Value::as_object) {
                for model_id in model_map.keys() {
                    models.insert(format!("{prov_name}/{model_id}"));
                }
            }
        }
    }
    (
        models.into_iter().collect(),
        providers.into_iter().collect(),
        default_model,
    )
}

/// Extract ONLY top-level provider keys from OpenCode `auth.json`.
pub(crate) fn parse_opencode_auth_providers(raw: &str) -> Vec<String> {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let Some(obj) = val.as_object() else {
        return Vec::new();
    };
    let mut providers: Vec<String> = obj
        .keys()
        .filter(|k| !k.trim().is_empty())
        .cloned()
        .collect();
    providers.sort();
    providers
}

pub(crate) fn parse_codex_config_toml(raw: &str) -> (Vec<String>, Vec<String>, Option<String>) {
    let mut models = BTreeSet::new();
    let mut providers = BTreeSet::new();
    let mut default_model = None;
    let mut current_section = String::new();

    for line in raw.lines() {
        let clean = strip_toml_comment(line).trim();
        if clean.is_empty() {
            continue;
        }
        if clean.starts_with('[') && clean.ends_with(']') {
            current_section = clean[1..clean.len() - 1].trim().to_string();
            if let Some(prov) = current_section.strip_prefix("model_providers.") {
                let prov_name = prov.split('.').next().unwrap_or("").trim();
                if !prov_name.is_empty() {
                    providers.insert(prov_name.to_string());
                }
            }
            continue;
        }
        let Some((key, val)) = parse_toml_kv(clean) else {
            continue;
        };
        if is_secret_key(key) {
            continue;
        }
        if current_section.is_empty() {
            if key == "model" {
                default_model = Some(val.clone());
                models.insert(val);
            } else if key == "model_provider" {
                providers.insert(val);
            }
        } else if key == "model" {
            models.insert(val);
        }
    }

    (
        models.into_iter().collect(),
        providers.into_iter().collect(),
        default_model,
    )
}

/// Extract ONLY non-secret model and host metadata from `~/.claude/settings.json`.
pub(crate) fn parse_claude_settings_json(raw: &str) -> (Vec<String>, Vec<String>, Option<String>) {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return (Vec::new(), Vec::new(), None);
    };
    let mut models = BTreeSet::new();
    let mut providers = BTreeSet::new();
    let mut default_model = None;

    if let Some(m) = val.get("model").and_then(Value::as_str).map(str::trim) {
        if !m.is_empty() {
            default_model = Some(m.to_string());
            models.insert(m.to_string());
        }
    }

    if let Some(env_obj) = val.get("env").and_then(Value::as_object) {
        for (k, v) in env_obj {
            let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                continue;
            };
            if k == "ANTHROPIC_MODEL"
                || (k.starts_with("ANTHROPIC_DEFAULT_") && k.ends_with("_MODEL"))
            {
                if default_model.is_none() && k == "ANTHROPIC_MODEL" {
                    default_model = Some(s.to_string());
                }
                models.insert(s.to_string());
            } else if k == "ANTHROPIC_BASE_URL" {
                if let Some(host) = extract_url_host(s) {
                    providers.insert(host);
                }
            }
        }
    }

    (
        models.into_iter().collect(),
        providers.into_iter().collect(),
        default_model,
    )
}

#[cfg(test)]
pub(crate) fn parse_omp_models_json(raw: &str) -> Vec<String> {
    let Ok(val) = serde_json::from_str::<Value>(raw.trim()) else {
        return Vec::new();
    };
    let mut models = BTreeSet::new();
    let arr = val
        .as_array()
        .or_else(|| val.get("models").and_then(Value::as_array))
        .or_else(|| val.get("data").and_then(Value::as_array));

    if let Some(items) = arr {
        for item in items {
            if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                models.insert(s.to_string());
            } else if let Some(id) = item
                .get("id")
                .or_else(|| item.get("model"))
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                models.insert(id.to_string());
            }
        }
    }
    models.into_iter().collect()
}

pub(crate) fn parse_kimi_config_toml(raw: &str) -> (Vec<String>, Vec<String>, Option<String>) {
    let mut models = BTreeSet::new();
    let mut providers = BTreeSet::new();
    let mut default_model = None;
    let mut current_section = String::new();

    for line in raw.lines() {
        let clean = strip_toml_comment(line).trim();
        if clean.is_empty() {
            continue;
        }
        if clean.starts_with('[') && clean.ends_with(']') {
            current_section = clean[1..clean.len() - 1].trim().to_string();
            if let Some(model_name) = current_section.strip_prefix("models.") {
                let trimmed = model_name.trim().trim_matches('"').trim_matches('\'');
                if !trimmed.is_empty() {
                    models.insert(trimmed.to_string());
                }
            } else if let Some(prov_name) = current_section.strip_prefix("providers.") {
                let trimmed = prov_name.trim().trim_matches('"').trim_matches('\'');
                if !trimmed.is_empty() {
                    providers.insert(trimmed.to_string());
                }
            }
            continue;
        }
        let Some((key, val)) = parse_toml_kv(clean) else {
            continue;
        };
        if is_secret_key(key) {
            continue;
        }
        if current_section.is_empty() && (key == "default_model" || key == "model") {
            default_model = Some(val.clone());
            models.insert(val);
        } else if current_section.starts_with("models.") && key == "model" {
            models.insert(val);
        } else if current_section.starts_with("models.") && key == "provider" {
            providers.insert(val);
        }
    }

    (
        models.into_iter().collect(),
        providers.into_iter().collect(),
        default_model,
    )
}

/// Parse `opencode models` stdout lines (`provider/model` per line).
pub(crate) fn parse_opencode_models_output(output: &str) -> (Vec<String>, Vec<String>) {
    let mut models = BTreeSet::new();
    let mut providers = BTreeSet::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("INFO ")
            || trimmed.starts_with("WARN ")
            || trimmed.starts_with("ERROR ")
            || trimmed.starts_with("DEBUG ")
            || trimmed.starts_with('{')
            || trimmed.starts_with('}')
        {
            continue;
        }
        let token = trimmed.split_whitespace().next().unwrap_or("");
        if let Some((prov, model)) = token.split_once('/') {
            let p = prov.trim();
            let m = model.trim();
            if !p.is_empty()
                && !m.is_empty()
                && !p.contains(':')
                && !p.contains('\\')
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            {
                providers.insert(p.to_string());
                models.insert(format!("{p}/{m}"));
            }
        }
    }
    (
        models.into_iter().collect(),
        providers.into_iter().collect(),
    )
}

/// Extract `<provider>/<model_id>` entries from `~/.cache/opencode/models.json`
/// for the specified configured/authenticated providers only.
pub(crate) fn parse_opencode_models_cache_for_providers(
    raw: &str,
    providers: &[String],
) -> Vec<String> {
    if providers.is_empty() {
        return Vec::new();
    }
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let Some(root) = val.as_object() else {
        return Vec::new();
    };
    let mut models = BTreeSet::new();
    for prov in providers {
        if let Some(prov_obj) = root.get(prov.as_str()).and_then(Value::as_object) {
            if let Some(model_map) = prov_obj.get("models").and_then(Value::as_object) {
                for model_id in model_map.keys() {
                    let mid = model_id.trim();
                    if !mid.is_empty() {
                        models.insert(format!("{prov}/{mid}"));
                    }
                }
            }
        }
    }
    models.into_iter().collect()
}

/// Parse `codex debug models [--bundled]` JSON output.
pub(crate) fn parse_codex_debug_models_json(raw: &str) -> Vec<String> {
    let Ok(val) = serde_json::from_str::<Value>(raw.trim()) else {
        return Vec::new();
    };
    let mut models = BTreeSet::new();
    let arr = val
        .as_array()
        .or_else(|| val.get("models").and_then(Value::as_array))
        .or_else(|| val.get("data").and_then(Value::as_array));
    if let Some(items) = arr {
        for item in items {
            if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                models.insert(s.to_string());
            } else if let Some(id) = item
                .get("slug")
                .or_else(|| item.get("id"))
                .or_else(|| item.get("model"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                models.insert(id.to_string());
            }
        }
    }
    models.into_iter().collect()
}

/// Parse `omp models --json` into `(models, providers)`.
pub(crate) fn parse_omp_models_and_providers_json(raw: &str) -> (Vec<String>, Vec<String>) {
    let Ok(val) = serde_json::from_str::<Value>(raw.trim()) else {
        return (Vec::new(), Vec::new());
    };
    let mut models = BTreeSet::new();
    let mut providers = BTreeSet::new();
    let arr = val
        .as_array()
        .or_else(|| val.get("models").and_then(Value::as_array))
        .or_else(|| val.get("data").and_then(Value::as_array));
    if let Some(items) = arr {
        for item in items {
            if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                models.insert(s.to_string());
                continue;
            }
            let prov = item
                .get("provider")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(p) = prov {
                providers.insert(p.to_string());
            }
            if let Some(sel) = item
                .get("selector")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                models.insert(sel.to_string());
            } else if let Some(id) = item
                .get("id")
                .or_else(|| item.get("model"))
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if let Some(p) = prov {
                    if !id.contains('/') {
                        models.insert(format!("{p}/{id}"));
                    } else {
                        models.insert(id.to_string());
                    }
                } else {
                    models.insert(id.to_string());
                }
            }
        }
    }
    (
        models.into_iter().collect(),
        providers.into_iter().collect(),
    )
}

/// Parse `kimi provider list --json` output into `(models, providers)`.
pub(crate) fn parse_kimi_provider_list_json(raw: &str) -> (Vec<String>, Vec<String>) {
    let Ok(val) = serde_json::from_str::<Value>(raw.trim()) else {
        return (Vec::new(), Vec::new());
    };
    let mut models = BTreeSet::new();
    let mut providers = BTreeSet::new();
    if let Some(prov_obj) = val.get("providers").and_then(Value::as_object) {
        for k in prov_obj.keys() {
            if !k.trim().is_empty() {
                providers.insert(k.trim().to_string());
            }
        }
    } else if let Some(prov_arr) = val.get("providers").and_then(Value::as_array) {
        for item in prov_arr {
            if let Some(name) = item
                .get("name")
                .or_else(|| item.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                providers.insert(name.to_string());
            }
        }
    }
    if let Some(mod_obj) = val.get("models").and_then(Value::as_object) {
        for k in mod_obj.keys() {
            if !k.trim().is_empty() {
                models.insert(k.trim().to_string());
            }
        }
    }
    (
        models.into_iter().collect(),
        providers.into_iter().collect(),
    )
}

/// Parse `~/.copilot/providers.json` BYOK providers and models (never reads secrets).
pub(crate) fn parse_copilot_providers_json(raw: &str) -> (Vec<String>, Vec<String>) {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return (Vec::new(), Vec::new());
    };
    let mut models = BTreeSet::new();
    let mut providers = BTreeSet::new();
    if let Some(arr) = val.get("providers").and_then(Value::as_array) {
        for p in arr {
            let pname = p
                .get("name")
                .or_else(|| p.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(name) = pname {
                providers.insert(name.to_string());
            }
            if let Some(ms) = p.get("models").and_then(Value::as_array) {
                for m in ms {
                    let mid = m
                        .as_str()
                        .or_else(|| m.get("id").and_then(Value::as_str))
                        .or_else(|| m.get("name").and_then(Value::as_str))
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    if let Some(id) = mid {
                        if let Some(name) = pname {
                            models.insert(format!("{name}/{id}"));
                        } else {
                            models.insert(id.to_string());
                        }
                    }
                }
            }
        }
    }
    (
        models.into_iter().collect(),
        providers.into_iter().collect(),
    )
}

pub(crate) fn parse_copilot_help_models(help: &str) -> Vec<String> {
    let mut models = BTreeSet::new();
    let mut in_model_flag = false;
    let mut in_choices = false;
    let mut choices_buf = String::new();

    for line in help.lines() {
        let trimmed = line.trim();
        if trimmed.contains("--model") {
            in_model_flag = true;
            in_choices = false;
        } else if in_model_flag && trimmed.starts_with('-') && !in_choices {
            in_model_flag = false;
        }
        if !in_model_flag {
            continue;
        }
        if !in_choices {
            if let Some(idx) = trimmed.find("choices:") {
                let tail = &trimmed[idx + "choices:".len()..];
                if let Some(end) = tail.find(')') {
                    choices_buf.push_str(&tail[..end]);
                    in_model_flag = false;
                } else {
                    choices_buf.push_str(tail);
                    choices_buf.push(' ');
                    in_choices = true;
                }
            }
        } else if let Some(end) = trimmed.find(')') {
            choices_buf.push_str(&trimmed[..end]);
            in_choices = false;
            in_model_flag = false;
        } else {
            choices_buf.push_str(trimmed);
            choices_buf.push(' ');
        }
    }

    for raw_item in choices_buf.split(',') {
        let cleaned = raw_item
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .trim_matches('`');
        if !cleaned.is_empty() && !cleaned.contains(' ') {
            models.insert(cleaned.to_string());
        }
    }
    models.into_iter().collect()
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '#' if !in_double && !in_single => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn parse_toml_kv(line: &str) -> Option<(&str, String)> {
    let (k, v) = line.split_once('=')?;
    let key = k.trim();
    let val = v.trim();
    if key.is_empty() || val.is_empty() {
        return None;
    }
    let unquoted = if (val.starts_with('"') && val.ends_with('"') && val.len() >= 2)
        || (val.starts_with('\'') && val.ends_with('\'') && val.len() >= 2)
    {
        val[1..val.len() - 1].trim().to_string()
    } else {
        val.to_string()
    };
    if unquoted.is_empty() {
        None
    } else {
        Some((key, unquoted))
    }
}

fn is_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    lower.contains("key")
        || lower.contains("token")
        || lower.contains("secret")
        || lower.contains("password")
        || lower.contains("auth")
}

fn extract_url_host(url: &str) -> Option<String> {
    let rest = url
        .trim()
        .strip_prefix("https://")
        .or_else(|| url.trim().strip_prefix("http://"))?;
    let authority = rest.split('/').next()?;
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = if host_port.starts_with('[') {
        host_port
            .find(']')
            .map(|end| &host_port[..=end])
            .unwrap_or(host_port)
    } else {
        host_port.split(':').next().unwrap_or(host_port)
    };
    if host.is_empty() {
        None
    } else {
        Some(host.to_string())
    }
}

// ---------------------------------------------------------------------------
// HTTP Endpoint Model Discovery & Health Test
// ---------------------------------------------------------------------------

/// Reqwest DNS resolver that re-validates every resolved IP at connect time
/// to close DNS-rebinding TOCTOU windows.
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

fn ssrf_safe_http_client() -> Result<Client, String> {
    Client::builder()
        .redirect(Policy::none())
        .dns_resolver(Arc::new(SsrfSafeDnsResolver))
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
        .timeout(HTTP_REQUEST_TIMEOUT)
        .build()
        .map_err(|err| format!("failed to build HTTP client: {err}"))
}

/// Fetch available model IDs from an OpenAI-compatible (`/models`) or Ollama
/// (`/api/tags`) endpoint. Redirects are disabled and resolved IPs are validated
/// both up front and at connect time to prevent SSRF / DNS-rebinding pivots.
pub fn fetch_endpoint_models(base_url: &str, api_key: Option<&str>) -> Result<Vec<String>, String> {
    let base = validate_endpoint_url(base_url)?;
    resolve_and_validate_endpoint(&base)?;
    let client = ssrf_safe_http_client()?;

    let primary_url = format!("{base}/models");
    let primary_result = fetch_models_url(&client, &primary_url, api_key);
    if primary_result.is_ok() {
        return primary_result;
    }

    // Fallback for native Ollama root URLs (e.g. http://127.0.0.1:11434).
    if !base.ends_with("/v1") {
        let ollama_url = format!("{base}/api/tags");
        if let Ok(models) = fetch_models_url(&client, &ollama_url, api_key) {
            return Ok(models);
        }
    }

    primary_result
}

fn fetch_models_url(
    client: &Client,
    url: &str,
    api_key: Option<&str>,
) -> Result<Vec<String>, String> {
    let mut req = client.get(url);
    if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        req = req.bearer_auth(key);
    }
    let resp = req.send().map_err(|err| {
        redact_secret(&format!("endpoint request to {url} failed: {err}"), api_key)
    })?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!(
            "endpoint returned HTTP {} for {url}",
            status.as_u16()
        ));
    }
    let body: Value = resp
        .json()
        .map_err(|err| format!("failed to parse models JSON from {url}: {err}"))?;
    parse_endpoint_models_json(&body)
}

pub(crate) fn parse_endpoint_models_json(body: &Value) -> Result<Vec<String>, String> {
    let mut models = BTreeSet::new();

    if let Some(data) = body.get("data").and_then(Value::as_array) {
        for item in data {
            if let Some(id) = item
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                models.insert(id.to_string());
            }
        }
    }

    if let Some(list) = body.get("models").and_then(Value::as_array) {
        for item in list {
            if let Some(name) = item
                .get("name")
                .or_else(|| item.get("id"))
                .or_else(|| item.get("model"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                models.insert(name.to_string());
            } else if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                models.insert(s.to_string());
            }
        }
    }

    Ok(models.into_iter().collect())
}

/// Test connectivity to an API endpoint, returning `(latency_ms, model_count)`.
pub fn test_api_endpoint(base_url: &str, api_key: Option<&str>) -> Result<(u64, usize), String> {
    let started = Instant::now();
    let models = fetch_endpoint_models(base_url, api_key)?;
    let latency_ms = started.elapsed().as_millis() as u64;
    Ok((latency_ms, models.len()))
}

pub(crate) fn redact_secret(text: &str, secret: Option<&str>) -> String {
    match secret.map(str::trim).filter(|s| !s.is_empty()) {
        Some(key) => text.replace(key, "<redacted>"),
        None => text.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Cross-platform executable lookup & bounded probe execution
// ---------------------------------------------------------------------------

fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }
}

/// Standard macOS user and package-manager binary directories searched when
/// GUI hosts such as `rhm-desktop` run without an interactive shell `PATH`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn macos_standard_bin_dirs(home: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ];
    if let Some(home) = home {
        dirs.push(home.join(".local").join("bin"));
        dirs.push(home.join(".npm-global").join("bin"));
        dirs.push(home.join(".opencode").join("bin"));
        dirs.push(home.join(".bun").join("bin"));
        dirs.push(home.join(".cargo").join("bin"));
    }
    dirs
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn find_executable_in_dirs(name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    for dir in dirs {
        let candidate = dir.join(name);
        if is_valid_executable_candidate(&candidate) {
            return Some(candidate);
        }
    }
    None
}

pub(crate) fn parse_extra_bin_dirs(raw: Option<&OsStr>) -> Vec<PathBuf> {
    let Some(val) = raw.filter(|v| !v.is_empty()) else {
        return Vec::new();
    };
    std::env::split_paths(val)
        .filter(|p| !p.as_os_str().is_empty())
        .collect()
}

fn extra_bin_dirs() -> Vec<PathBuf> {
    parse_extra_bin_dirs(std::env::var_os("RHM_EXTRA_BIN_DIRS").as_deref())
}

pub(crate) fn find_executable(name: &str, extra_paths: &[PathBuf]) -> Option<PathBuf> {
    let extra_dirs = extra_bin_dirs();
    #[cfg(windows)]
    {
        // Prefer explicit native .exe paths over npm shims in PATH.
        for candidate in extra_paths {
            if is_valid_executable_candidate(candidate) {
                return Some(candidate.clone());
            }
        }
        if let Some(found) = find_executable_in_dir_iter(name, extra_dirs, false) {
            return Some(found);
        }
        find_in_path(name)
    }
    #[cfg(not(windows))]
    {
        if let Some(found) = find_in_path(name) {
            return Some(found);
        }
        for candidate in extra_paths {
            if is_valid_executable_candidate(candidate) {
                return Some(candidate.clone());
            }
        }
        if let Some(found) = find_executable_in_dir_iter(name, extra_dirs, false) {
            return Some(found);
        }
        #[cfg(target_os = "macos")]
        {
            let home = home_dir();
            let dirs = macos_standard_bin_dirs(home.as_deref());
            if let Some(found) = find_executable_in_dirs(name, &dirs) {
                return Some(found);
            }
        }
        None
    }
}

/// Returns true if `path` resides inside a version-manager or package-manager
/// shim/wrapper directory that may contain auto-installing stubs for
/// uninstalled tools.
pub(crate) fn is_shim_path(path: &Path) -> bool {
    const SHIM_DIR_MARKERS: [&str; 8] = [
        "mise/shims",
        "mise/command-wrappers",
        "asdf/shims",
        "volta/bin",
        "pyenv/shims",
        "rbenv/shims",
        "nodenv/shims",
        "scoop/shims",
    ];
    let normalized = format!(
        "/{}/",
        path.to_string_lossy()
            .replace('\\', "/")
            .to_ascii_lowercase()
            .trim_matches('/')
    );
    SHIM_DIR_MARKERS.iter().any(|marker| {
        normalized.contains(&format!("/{marker}/")) || normalized.contains(&format!("/.{marker}/"))
    })
}

/// Returns true when command output looks like a shim-manager error or
/// auto-install prompt rather than output from an installed CLI binary.
pub(crate) fn looks_like_uninstalled_shim_output(text: &str) -> bool {
    const SHIM_ERROR_PATTERNS: [&str; 7] = [
        "mise error",
        "mise by @jdx",
        "installing 1 tool",
        "no version is set for shim",
        "not installed",
        "no preset version installed",
        "command not found",
    ];
    let lower = text.to_ascii_lowercase();
    SHIM_ERROR_PATTERNS.iter().any(|pat| lower.contains(pat))
}

fn is_valid_executable_candidate(path: &Path) -> bool {
    if !is_executable_file(path) {
        return false;
    }
    if is_shim_path(path) {
        return validate_shim_executable(path);
    }
    true
}

fn validate_shim_executable(path: &Path) -> bool {
    let Some((exited_ok, stdout, stderr)) =
        run_probe_command_capture(path, &["--version"], &[], SHIM_VALIDATE_TIMEOUT, true)
    else {
        return false;
    };
    if !exited_ok {
        return false;
    }
    let combined = match (stdout.trim().is_empty(), stderr.trim().is_empty()) {
        (true, true) => return false,
        (false, true) => stdout,
        (true, false) => stderr,
        (false, false) => format!("{stdout}\n{stderr}"),
    };
    !looks_like_uninstalled_shim_output(&combined)
}

#[cfg(target_os = "linux")]
fn is_running_in_wsl() -> bool {
    static IS_WSL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *IS_WSL.get_or_init(|| {
        if std::env::var_os("WSL_DISTRO_NAME").is_some() {
            return true;
        }
        fs::read_to_string("/proc/version")
            .map(|v| {
                let lower = v.to_ascii_lowercase();
                lower.contains("microsoft") || lower.contains("wsl")
            })
            .unwrap_or(false)
    })
}

/// Returns true for WSL Windows drive-mount interop paths like `/mnt/c/...`
/// or `/mnt/d` (single ASCII drive letter under `/mnt/`), while preserving
/// non-drive mounts like `/mnt/wsl/...` or `/mnt/data/...`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn is_wsl_windows_mount_path(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    let Some(rest) = raw.strip_prefix("/mnt/") else {
        return false;
    };
    let mut chars = rest.chars();
    let Some(drive) = chars.next() else {
        return false;
    };
    if !drive.is_ascii_alphabetic() {
        return false;
    }
    matches!(chars.next(), None | Some('/'))
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    #[cfg(target_os = "linux")]
    let skip_wsl_mounts = is_running_in_wsl();
    #[cfg(not(target_os = "linux"))]
    let skip_wsl_mounts = false;
    find_executable_in_dir_iter(name, std::env::split_paths(&path_var), skip_wsl_mounts)
}

fn find_executable_in_dir_iter<I>(name: &str, dirs: I, skip_wsl_mounts: bool) -> Option<PathBuf>
where
    I: IntoIterator<Item = PathBuf>,
{
    #[cfg(windows)]
    let exts: Vec<String> = {
        let pathext =
            std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.COM;.CMD;.BAT".to_string());
        let mut list: Vec<String> = pathext
            .split(';')
            .map(|e| e.trim().to_ascii_lowercase())
            .filter(|e| !e.is_empty() && e != ".ps1")
            .collect();
        // Ensure .exe comes first so native binaries win over .cmd/.bat shims.
        list.sort_by_key(|e| match e.as_str() {
            ".exe" => 0,
            ".com" => 1,
            ".cmd" => 2,
            ".bat" => 3,
            _ => 4,
        });
        list
    };
    #[cfg(not(target_os = "linux"))]
    let _ = skip_wsl_mounts;

    for dir in dirs {
        if dir.as_os_str().is_empty() {
            continue;
        }
        #[cfg(target_os = "linux")]
        if skip_wsl_mounts && is_wsl_windows_mount_path(&dir) {
            continue;
        }
        #[cfg(windows)]
        {
            // On Windows, NEVER pick extensionless POSIX shell shims (e.g. npm's `opencode`)
            // before `.exe`/`.cmd`/`.bat` executables.
            for ext in &exts {
                let with_ext = dir.join(format!("{name}{ext}"));
                if is_valid_executable_candidate(&with_ext) {
                    return Some(with_ext);
                }
            }
            let has_ext = Path::new(name).extension().is_some();
            if has_ext {
                let exact = dir.join(name);
                if is_valid_executable_candidate(&exact) {
                    return Some(exact);
                }
            }
        }
        #[cfg(not(windows))]
        {
            let exact = dir.join(name);
            if is_valid_executable_candidate(&exact) {
                return Some(exact);
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

fn probe_version(program: &Path, args: &[&str], env: &[(&str, &str)]) -> Option<String> {
    let out = run_probe_command(program, args, env, CLI_PROBE_TIMEOUT)?;
    if looks_like_uninstalled_shim_output(&out) {
        return None;
    }
    out.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| {
            let truncated: String = line.chars().take(120).collect();
            truncated
        })
}

fn run_probe_command(
    program: &Path,
    args: &[&str],
    env: &[(&str, &str)],
    timeout: Duration,
) -> Option<String> {
    let (exited_ok, stdout, _) = run_probe_command_capture(program, args, env, timeout, false)?;
    if !exited_ok || stdout.trim().is_empty() {
        None
    } else {
        Some(stdout)
    }
}

fn run_probe_command_capture(
    program: &Path,
    args: &[&str],
    env: &[(&str, &str)],
    timeout: Duration,
    capture_stderr: bool,
) -> Option<(bool, String, String)> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env("MISE_AUTO_INSTALL", "0")
        .env("MISE_NOT_FOUND_AUTO_INSTALL", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(if capture_stderr {
            Stdio::piped()
        } else {
            Stdio::null()
        });
    #[cfg(target_os = "macos")]
    if !env.iter().any(|(k, _)| *k == "PATH") {
        let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();
        let home = home_dir();
        for extra_dir in macos_standard_bin_dirs(home.as_deref()) {
            if !dirs.contains(&extra_dir) {
                dirs.push(extra_dir);
            }
        }
        if let Ok(joined) = std::env::join_paths(dirs) {
            cmd.env("PATH", joined);
        }
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(crate::shell_tools::CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd.spawn().ok()?;
    let pid = child.id();
    let mut stdout = child.stdout.take()?;

    let out_buf = Arc::new(Mutex::new(Vec::new()));
    let out_buf_clone = Arc::clone(&out_buf);
    let out_reader = thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        loop {
            match stdout.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let mut guard = out_buf_clone
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let remaining = PROBE_CAPTURE_CAP.saturating_sub(guard.len());
                    if remaining == 0 {
                        break;
                    }
                    guard.extend_from_slice(&chunk[..n.min(remaining)]);
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });

    let err_buf = Arc::new(Mutex::new(Vec::new()));
    let err_reader = child.stderr.take().map(|mut stderr| {
        let err_buf_clone = Arc::clone(&err_buf);
        thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            loop {
                match stderr.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        let mut guard = err_buf_clone
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let remaining = PROBE_CAPTURE_CAP.saturating_sub(guard.len());
                        if remaining == 0 {
                            break;
                        }
                        guard.extend_from_slice(&chunk[..n.min(remaining)]);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        })
    });

    let started = Instant::now();
    let mut poll_ms = 5u64;
    let exited_ok = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) => {
                if started.elapsed() >= timeout {
                    kill_process_tree(pid, &mut child);
                    let _ = child.wait();
                    break false;
                }
                thread::sleep(Duration::from_millis(poll_ms));
                poll_ms = (poll_ms * 2).min(50);
            }
            Err(_) => {
                kill_process_tree(pid, &mut child);
                let _ = child.wait();
                break false;
            }
        }
    };

    let _ = out_reader.join();
    if let Some(reader) = err_reader {
        let _ = reader.join();
    }
    let out_bytes = out_buf
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let err_bytes = err_buf
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let stdout_text = sanitize_output(&String::from_utf8_lossy(&out_bytes));
    let stderr_text = sanitize_output(&String::from_utf8_lossy(&err_bytes));
    Some((exited_ok, stdout_text, stderr_text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_yaml_kv_strips_inline_comments_outside_quotes() {
        assert_eq!(
            split_yaml_kv("model: deepseek-chat # default chat model"),
            Some(("model", "deepseek-chat"))
        );
        assert_eq!(
            split_yaml_kv("model: \"deepseek-chat #1\" # trailing comment"),
            Some(("model", "deepseek-chat #1"))
        );
        assert_eq!(
            split_yaml_kv("provider: 'openrouter#beta' # inline"),
            Some(("provider", "openrouter#beta"))
        );
        assert_eq!(split_yaml_kv("model:   # only comment"), None);
    }

    #[test]
    fn parse_dsh_yaml_normalizes_deepseek_and_prevents_provider_leak() {
        let yaml = r#"
providers: # active providers
  deepseek-official: # built-in deepseek
    enabled: true
  openrouter: # custom provider
    enabled: true
agents:
  - id: coder
    provider: deepseek-official # should normalize to deepseek
    model: deepseek-chat # bare model
  - id: reasoner
    provider: deepseek
    model: deepseek/deepseek-reasoner # should strip deepseek/
  - id: router
    provider: openrouter
    model: openrouter/anthropic/claude-3.7-sonnet # already prefixed
  - id: fallback
    model: deepseek-official/deepseek-chat # must not inherit openrouter
"#;
        let (providers, models) = parse_dsh_yaml_providers_models(yaml);
        assert_eq!(
            providers,
            vec!["deepseek".to_string(), "openrouter".to_string()]
        );
        assert_eq!(
            models,
            vec![
                "deepseek-chat".to_string(),
                "deepseek-reasoner".to_string(),
                "openrouter/anthropic/claude-3.7-sonnet".to_string(),
            ]
        );
    }

    #[test]
    fn select_dsh_default_model_prefers_deepseek_chat() {
        assert_eq!(
            select_dsh_default_model(&[
                "anthropic/claude-sonnet".to_string(),
                "deepseek-chat".to_string(),
                "deepseek-reasoner".to_string(),
            ]),
            Some("deepseek-chat".to_string())
        );
        assert_eq!(
            select_dsh_default_model(&["openrouter/qwen-3".to_string()]),
            Some("openrouter/qwen-3".to_string())
        );
        assert_eq!(select_dsh_default_model(&[]), None);
    }

    #[test]
    fn merge_discovered_harnesses_clears_stale_args_and_undetected_fields() {
        let mut existing = vec![
            CliHarnessConfig {
                id: "dsh".to_string(),
                name: "DeepSeek Harness".to_string(),
                kind: CliHarnessKind::Dsh,
                enabled: true,
                command: r"D:\Programs\DeepSeek Harness\DeepSeek Harness.exe".to_string(),
                version: Some("1.0.0".to_string()),
                detected: true,
                is_custom: false,
                source: HarnessSource::Builtin,
                args_template: vec![r"D:\Programs\DeepSeek Harness\resources\app.asar\dsh\node_modules\@deepseek-ai\dsh\lib\bin.js".to_string()],
                prompt_via_stdin: false,
                blocked_patterns: Vec::new(),
                providers: vec!["deepseek".to_string()],
                discovered_models: vec!["deepseek-chat".to_string()],
                models_updated_at_unix_ms: Some(100),
                allowed_models: vec!["deepseek-chat".to_string()],
                default_model: Some("deepseek-chat".to_string()),
                role: AgentRole::Reasoning,
                mutates_workspace: true,
            },
            CliHarnessConfig {
                id: "opencode".to_string(),
                name: "OpenCode".to_string(),
                kind: CliHarnessKind::OpenCode,
                enabled: true,
                command: r"D:\Programs\Opencode\opencode.exe".to_string(),
                version: Some("0.9.0".to_string()),
                detected: true,
                is_custom: false,
                source: HarnessSource::Builtin,
                args_template: vec!["--legacy".to_string()],
                prompt_via_stdin: false,
                blocked_patterns: Vec::new(),
                providers: vec!["openai".to_string()],
                discovered_models: vec!["openai/gpt-4o".to_string()],
                models_updated_at_unix_ms: Some(100),
                allowed_models: Vec::new(),
                default_model: Some("openai/gpt-4o".to_string()),
                role: AgentRole::Coding,
                mutates_workspace: true,
            },
        ];

        merge_discovered_harnesses(
            &mut existing,
            vec![
                DiscoveredHarness {
                    kind: CliHarnessKind::Dsh,
                    detected: true,
                    command: r"C:\Users\me\bin\dsh.exe".to_string(),
                    version: Some("1.1.0".to_string()),
                    args_template: Vec::new(),
                    providers: vec!["deepseek".to_string()],
                    discovered_models: vec!["deepseek-chat".to_string()],
                    models_updated_at_unix_ms: Some(200),
                    default_model: Some("deepseek-chat".to_string()),
                },
                empty_discovered(CliHarnessKind::OpenCode),
            ],
        );

        let dsh = existing
            .iter()
            .find(|h| h.kind == CliHarnessKind::Dsh)
            .unwrap();
        assert!(dsh.detected);
        assert_eq!(dsh.command, r"C:\Users\me\bin\dsh.exe");
        assert_eq!(dsh.version.as_deref(), Some("1.1.0"));
        assert!(dsh.args_template.is_empty());

        let opencode = existing
            .iter()
            .find(|h| h.kind == CliHarnessKind::OpenCode)
            .unwrap();
        assert!(!opencode.detected);
        assert!(opencode.command.is_empty());
        assert_eq!(opencode.version, None);
        assert!(opencode.args_template.is_empty());
        assert!(opencode.providers.is_empty());
        assert!(opencode.discovered_models.is_empty());
    }

    #[test]
    fn parse_dsh_yaml_filters_fork_spawn_and_picks_up_cordis_models() {
        let yaml = r#"
plugins:
  subagent:
    providers:
      fork:
        enabled: true
      spawn:
        enabled: true
    workers:
      - name: child
        provider: fork
      - name: runner
        provider: spawn
  model:
    providers:
      deepseek-official:
        models:
          - id: deepseek-chat
      openrouter:
        models:
          - id: anthropic/claude-3.7-sonnet
"#;
        let (providers, models) = parse_dsh_yaml_providers_models(yaml);
        assert_eq!(
            providers,
            vec!["deepseek".to_string(), "openrouter".to_string()]
        );
        assert_eq!(
            models,
            vec![
                "anthropic/claude-3.7-sonnet".to_string(),
                "deepseek-chat".to_string(),
            ]
        );
    }

    #[test]
    fn wsl_windows_mount_path_filter_matches_only_drive_mounts() {
        assert!(is_wsl_windows_mount_path(Path::new(
            "/mnt/c/Users/me/AppData/Roaming/npm"
        )));
        assert!(is_wsl_windows_mount_path(Path::new("/mnt/D/Programs/bin")));
        assert!(is_wsl_windows_mount_path(Path::new("/mnt/c")));
        assert!(is_wsl_windows_mount_path(Path::new("/mnt/c/")));

        assert!(!is_wsl_windows_mount_path(Path::new("/mnt/wsl/bin")));
        assert!(!is_wsl_windows_mount_path(Path::new("/mnt/wslg/bin")));
        assert!(!is_wsl_windows_mount_path(Path::new("/mnt/data/bin")));
        assert!(!is_wsl_windows_mount_path(Path::new("/mnt/1/bin")));
        assert!(!is_wsl_windows_mount_path(Path::new("/mnt/")));
        assert!(!is_wsl_windows_mount_path(Path::new("/usr/local/bin")));
    }

    #[test]
    fn is_shim_path_matches_known_shim_wrapper_directories() {
        assert!(is_shim_path(Path::new(
            "/home/lev/.local/share/mise/shims/dsh"
        )));
        assert!(is_shim_path(Path::new(
            "/home/lev/.local/share/mise/command-wrappers/bin/codex"
        )));
        assert!(is_shim_path(Path::new("/home/lev/.asdf/shims/claude")));
        assert!(is_shim_path(Path::new("/home/lev/.volta/bin/codex")));
        assert!(is_shim_path(Path::new("/home/lev/.pyenv/shims/kimi")));
        assert!(is_shim_path(Path::new("/home/lev/.rbenv/shims/tool")));
        assert!(is_shim_path(Path::new("/home/lev/.nodenv/shims/omp")));
        assert!(is_shim_path(Path::new(
            r"C:\Users\lev\scoop\shims\copilot.exe"
        )));

        assert!(!is_shim_path(Path::new("/usr/local/bin/codex")));
        assert!(!is_shim_path(Path::new("/home/lev/.local/bin/agy")));
        assert!(!is_shim_path(Path::new("/home/lev/.opencode/bin/opencode")));
        assert!(!is_shim_path(Path::new("/opt/promise/shims/tool")));
        assert!(!is_shim_path(Path::new(
            r"C:\Program Files\Opencode\opencode.exe"
        )));
    }

    #[test]
    fn looks_like_uninstalled_shim_output_detects_shim_errors() {
        assert!(looks_like_uninstalled_shim_output(
            "mise ERROR No version is set for shim: dsh"
        ));
        assert!(looks_like_uninstalled_shim_output(
            "mise by @jdx – installing 1 tool"
        ));
        assert!(looks_like_uninstalled_shim_output(
            "installing 1 tool (codex@latest)"
        ));
        assert!(looks_like_uninstalled_shim_output(
            "no version is set for shim `claude`"
        ));
        assert!(looks_like_uninstalled_shim_output("codex is not installed"));
        assert!(looks_like_uninstalled_shim_output(
            "No preset version installed for command copilot"
        ));
        assert!(looks_like_uninstalled_shim_output(
            "bash: kimi: command not found"
        ));

        assert!(!looks_like_uninstalled_shim_output("opencode v2.4.4"));
        assert!(!looks_like_uninstalled_shim_output("codex-cli 0.116.0"));
        assert!(!looks_like_uninstalled_shim_output("1.0.51 (Claude Code)"));
        assert!(!looks_like_uninstalled_shim_output(""));
    }

    #[test]
    fn macos_standard_bin_dirs_include_homebrew_local_and_user_tool_paths() {
        let home = Path::new("/Users/example");
        let dirs = macos_standard_bin_dirs(Some(home));
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("/opt/homebrew/bin"),
                PathBuf::from("/usr/local/bin"),
                PathBuf::from("/Users/example/.local/bin"),
                PathBuf::from("/Users/example/.npm-global/bin"),
                PathBuf::from("/Users/example/.opencode/bin"),
                PathBuf::from("/Users/example/.bun/bin"),
                PathBuf::from("/Users/example/.cargo/bin"),
            ]
        );

        assert_eq!(
            macos_standard_bin_dirs(None),
            vec![
                PathBuf::from("/opt/homebrew/bin"),
                PathBuf::from("/usr/local/bin"),
            ]
        );
    }

    #[test]
    fn find_executable_in_dirs_locates_harnesses_and_node_in_fallback_dirs() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let root = std::env::temp_dir().join(format!(
            "rhm-discovery-macos-bins-{}-{unique}",
            std::process::id()
        ));
        let home = root.join("home");
        let homebrew = root.join("opt").join("homebrew").join("bin");
        let local_bin = home.join(".local").join("bin");
        let npm_global = home.join(".npm-global").join("bin");
        let opencode_bin = home.join(".opencode").join("bin");
        let bun_bin = home.join(".bun").join("bin");
        let cargo_bin = home.join(".cargo").join("bin");
        for dir in [
            &homebrew,
            &local_bin,
            &npm_global,
            &opencode_bin,
            &bun_bin,
            &cargo_bin,
        ] {
            fs::create_dir_all(dir).expect("create bin dir");
        }

        let targets = [
            (&local_bin, "agy"),
            (&opencode_bin, "opencode"),
            (&npm_global, "codex"),
            (&homebrew, "claude"),
            (&bun_bin, "gemini"),
            (&cargo_bin, "dsh"),
            (&homebrew, "node"),
        ];
        for (dir, bin) in targets {
            let path = dir.join(bin);
            fs::write(&path, "#!/bin/sh\nexit 0\n").expect("write stub binary");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = fs::metadata(&path).expect("meta").permissions();
                perms.set_mode(0o755);
                fs::set_permissions(&path, perms).expect("chmod");
            }
        }

        let search_dirs = vec![
            homebrew.clone(),
            local_bin.clone(),
            npm_global.clone(),
            opencode_bin.clone(),
            bun_bin.clone(),
            cargo_bin.clone(),
        ];

        for (expected_dir, bin) in targets {
            assert_eq!(
                find_executable_in_dirs(bin, &search_dirs),
                Some(expected_dir.join(bin)),
                "failed to find {bin}"
            );
        }
        assert_eq!(
            find_executable_in_dirs("nonexistent-tool", &search_dirs),
            None
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn locate_dsh_electron_asar_finds_macos_app_bundle() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let root =
            std::env::temp_dir().join(format!("rhm-dsh-asar-{}-{unique}", std::process::id()));
        let app_contents = root.join("DeepSeek Harness.app").join("Contents");
        let macos_bin = app_contents.join("MacOS").join("DeepSeek Harness");
        let resources = app_contents.join("Resources");
        let asar = resources.join("app.asar");
        let cli_bin = resources
            .join("runtime")
            .join("cli")
            .join("bin")
            .join("dsh");

        fs::create_dir_all(macos_bin.parent().unwrap()).expect("create MacOS dir");
        fs::create_dir_all(cli_bin.parent().unwrap()).expect("create cli bin dir");
        fs::write(&macos_bin, "electron").expect("write electron");
        fs::write(&asar, "asar").expect("write app.asar");
        fs::write(&cli_bin, "#!/bin/sh\n").expect("write dsh wrapper");

        let found = locate_dsh_electron_asar(&cli_bin).expect("should find Electron + app.asar");
        assert_eq!(
            found.0,
            fs::canonicalize(&macos_bin).unwrap_or_else(|_| macos_bin.clone())
        );
        assert!(found.1.contains("app.asar"));
        assert!(found.1.contains("pi-ai"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_extra_bin_dirs_and_find_executable_in_dir_iter_support_custom_dirs() {
        assert!(parse_extra_bin_dirs(None).is_empty());
        assert!(parse_extra_bin_dirs(Some(OsStr::new(""))).is_empty());

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let root = std::env::temp_dir().join(format!(
            "rhm-discovery-extra-bins-{}-{unique}",
            std::process::id()
        ));
        let bin_dir = root.join("custom-bin");
        fs::create_dir_all(&bin_dir).expect("create custom bin dir");

        #[cfg(windows)]
        let bin_path = bin_dir.join("opencode.exe");
        #[cfg(not(windows))]
        let bin_path = bin_dir.join("opencode");
        fs::write(&bin_path, b"stub").expect("write stub bin");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&bin_path).expect("meta").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&bin_path, perms).expect("chmod");
        }

        let joined = std::env::join_paths([root.join("missing"), bin_dir.clone()]).unwrap();
        let parsed = parse_extra_bin_dirs(Some(joined.as_os_str()));
        assert_eq!(parsed, vec![root.join("missing"), bin_dir.clone()]);
        assert_eq!(
            find_executable_in_dir_iter("opencode", parsed, false),
            Some(bin_path)
        );

        #[cfg(windows)]
        {
            let roots = dsh_electron_roots();
            assert!(
                !roots
                    .iter()
                    .any(|p| p == Path::new(r"D:\Programs\DeepSeek Harness")),
                "hardcoded personal path must not appear in default roots: {roots:?}"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fetch_endpoint_models_and_test_api_endpoint_block_ssrf_and_allow_loopback() {
        for bad_url in [
            "https://169.254.169.254/v1",
            "https://10.0.0.1/v1",
            "https://[::ffff:169.254.169.254]/v1",
            "http://example.com/v1",
        ] {
            assert!(
                fetch_endpoint_models(bad_url, None).is_err(),
                "expected SSRF rejection for {bad_url}"
            );
            assert!(
                test_api_endpoint(bad_url, None).is_err(),
                "expected SSRF rejection in test_api_endpoint for {bad_url}"
            );
        }

        // Loopback HTTP endpoint works end-to-end through SsrfSafeDnsResolver.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let server = thread::spawn(move || {
            for _ in 0..2 {
                if let Ok((mut stream, _)) = listener.accept() {
                    use std::io::Write;
                    let mut buf = [0_u8; 1024];
                    let _ = stream.read(&mut buf);
                    let body = r#"{"data":[{"id":"gpt-test"}]}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        });

        let base = format!("http://127.0.0.1:{}/v1", addr.port());
        let models = fetch_endpoint_models(&base, None).expect("loopback models");
        assert_eq!(models, vec!["gpt-test".to_string()]);
        let (_latency, count) = test_api_endpoint(&base, None).expect("loopback test");
        assert_eq!(count, 1);
        server.join().expect("server thread");
    }
}
