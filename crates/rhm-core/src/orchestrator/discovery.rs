//! Parallel discovery of local CLI coding harnesses and OpenAI/Ollama HTTP
//! endpoint model probing.

use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use serde_json::Value;

use crate::orchestrator::config::{
    validate_endpoint_url, AgentRole, CliHarnessConfig, CliHarnessKind,
};
use crate::shell_tools::{kill_process_tree, sanitize_output};

pub const CLI_PROBE_TIMEOUT: Duration = Duration::from_millis(3_500);
pub const CLI_MODELS_TIMEOUT: Duration = Duration::from_millis(8_000);
pub const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
pub const HTTP_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_CAPTURE_CAP: usize = 256 * 1024;

#[cfg(windows)]
const DSH_ELECTRON_EXE: &str = r"D:\Programs\DeepSeek Harness\DeepSeek Harness.exe";
#[cfg(windows)]
const DSH_ELECTRON_ASAR: &str = r"D:\Programs\DeepSeek Harness\resources\app.asar";
#[cfg(windows)]
const DSH_ELECTRON_BIN_JS: &str =
    r"D:\Programs\DeepSeek Harness\resources\app.asar\dsh\node_modules\@deepseek-ai\dsh\lib\bin.js";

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
            entry.detected = probe.detected;
            if probe.detected && !probe.command.is_empty() {
                entry.command = probe.command;
            }
            if probe.version.is_some() {
                entry.version = probe.version;
            }
            if !probe.args_template.is_empty() {
                entry.args_template = probe.args_template;
            }
            entry.providers = probe.providers;
            entry.discovered_models = probe.discovered_models;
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
                args_template: probe.args_template,
                prompt_via_stdin: matches!(probe.kind, CliHarnessKind::Codex),
                providers: probe.providers,
                discovered_models: probe.discovered_models,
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

    DiscoveredHarness {
        kind: CliHarnessKind::Agy,
        detected: true,
        command: bin.to_string_lossy().into_owned(),
        version,
        args_template: Vec::new(),
        providers: Vec::new(),
        discovered_models: models,
        default_model,
    }
}

fn probe_opencode() -> DiscoveredHarness {
    let mut extra = Vec::new();
    #[cfg(windows)]
    {
        extra.push(PathBuf::from(r"D:\Programs\Opencode\opencode.exe"));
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
    }

    let discovered_models: Vec<String> = models.into_iter().collect();
    if default_model.is_none() {
        default_model = discovered_models.first().cloned();
    }

    DiscoveredHarness {
        kind: CliHarnessKind::OpenCode,
        detected: true,
        command: bin.to_string_lossy().into_owned(),
        version,
        args_template: Vec::new(),
        providers: providers.into_iter().collect(),
        discovered_models,
        default_model,
    }
}

fn probe_dsh() -> DiscoveredHarness {
    if let Some(bin) = find_executable("dsh", &[]) {
        let version = probe_version(&bin, &["--version"], &[]);
        return DiscoveredHarness {
            kind: CliHarnessKind::Dsh,
            detected: true,
            command: bin.to_string_lossy().into_owned(),
            version,
            args_template: Vec::new(),
            providers: vec!["deepseek".to_string()],
            discovered_models: Vec::new(),
            default_model: None,
        };
    }

    #[cfg(windows)]
    {
        let electron = Path::new(DSH_ELECTRON_EXE);
        let asar = Path::new(DSH_ELECTRON_ASAR);
        if electron.is_file() && asar.is_file() {
            let version = probe_version(
                electron,
                &[DSH_ELECTRON_BIN_JS, "--version"],
                &[("ELECTRON_RUN_AS_NODE", "1")],
            );
            let (providers, discovered_models) = discover_dsh_providers_and_models();
            return DiscoveredHarness {
                kind: CliHarnessKind::Dsh,
                detected: true,
                command: DSH_ELECTRON_EXE.to_string(),
                version,
                args_template: vec![DSH_ELECTRON_BIN_JS.to_string()],
                providers,
                discovered_models,
                default_model: None,
            };
        }
    }

    empty_discovered(CliHarnessKind::Dsh)
}

fn discover_dsh_providers_and_models() -> (Vec<String>, Vec<String>) {
    let mut providers = BTreeSet::new();
    let mut models = BTreeSet::new();
    providers.insert("deepseek".to_string());
    models.insert("deepseek-chat".to_string());
    models.insert("deepseek-reasoner".to_string());

    let dsh_home = std::env::var_os("DSH_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|h| h.join(".dsh")));

    if let Some(dsh_dir) = dsh_home {
        // 1. Inspect profile cordis*.yml / cordis.patch.yml (non-secret provider/model keys only).
        for profile in ["headless", "web", "tui"] {
            for fname in ["cordis.patch.yml", "cordis.yml"] {
                let p = dsh_dir.join("profiles").join(profile).join(fname);
                if let Ok(raw) = fs::read_to_string(&p) {
                    let (p_list, m_list) = parse_dsh_yaml_providers_models(&raw);
                    providers.extend(p_list);
                    models.extend(m_list);
                }
            }
        }

        // 2. Inspect recent dsh session cache for custom providers/models actually used (e.g. opencode-go/deepseek-v4.1-flash).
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
                                .map(str::trim)
                                .filter(|s| !s.is_empty());
                            let mod_name = last
                                .get("model")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty());
                            if let Some(p) = prov {
                                providers.insert(p.to_string());
                            }
                            if let (Some(p), Some(m)) = (prov, mod_name) {
                                models.insert(format!("{p}/{m}"));
                            } else if let Some(m) = mod_name {
                                models.insert(m.to_string());
                            }
                        }
                    }
                }
            }
        }
    }

    // 3. Also check opencode auth.json provider names (without reading secrets).
    if let Some(home) = home_dir() {
        let auth_path = home
            .join(".local")
            .join("share")
            .join("opencode")
            .join("auth.json");
        if let Ok(raw) = fs::read_to_string(&auth_path) {
            for p in parse_opencode_auth_providers(&raw) {
                providers.insert(p);
            }
        }
    }

    (
        providers.into_iter().collect(),
        models.into_iter().collect(),
    )
}

fn split_yaml_kv(line: &str) -> Option<(&str, &str)> {
    let (k, v) = line.split_once(':')?;
    let key = k.trim();
    let val = v.trim().trim_matches('"').trim_matches('\'').trim();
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
    let mut current_provider: Option<String> = None;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if trimmed.starts_with("providers:") {
            in_providers = true;
            current_provider = None;
            continue;
        }
        if indent == 0 || trimmed.starts_with("- id:") {
            in_providers = false;
        }
        if in_providers {
            if let Some((k, _)) = split_yaml_kv(trimmed) {
                if !is_secret_key(k) && k != "config" && k != "models" {
                    providers.insert(k.to_string());
                }
            } else if trimmed.ends_with(':') {
                let name = trimmed.trim_end_matches(':').trim();
                if !name.is_empty() && !is_secret_key(name) && name != "config" {
                    providers.insert(name.to_string());
                }
            }
        }
        if let Some((k, v)) = split_yaml_kv(trimmed) {
            if k == "provider" && !is_secret_key(v) {
                providers.insert(v.to_string());
                current_provider = Some(v.to_string());
            } else if k == "model" && !is_secret_key(v) {
                if let Some(p) = &current_provider {
                    models.insert(format!("{p}/{v}"));
                } else {
                    models.insert(v.to_string());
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

    let mut providers = Vec::new();
    let mut discovered_models = Vec::new();
    let mut default_model = None;

    if let Some(home) = home_dir() {
        let cfg_path = home.join(".codex").join("config.toml");
        if let Ok(raw) = fs::read_to_string(&cfg_path) {
            let (m, p, def) = parse_codex_config_toml(&raw);
            discovered_models = m;
            providers = p;
            default_model = def;
        }
    }

    DiscoveredHarness {
        kind: CliHarnessKind::Codex,
        detected: true,
        command: bin.to_string_lossy().into_owned(),
        version,
        args_template: Vec::new(),
        providers,
        discovered_models,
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

    let mut providers = Vec::new();
    let mut discovered_models = Vec::new();
    let mut default_model = None;

    if let Some(home) = home_dir() {
        let settings_path = home.join(".claude").join("settings.json");
        if let Ok(raw) = fs::read_to_string(&settings_path) {
            let (m, p, def) = parse_claude_settings_json(&raw);
            discovered_models = m;
            providers = p;
            default_model = def;
        }
    }

    DiscoveredHarness {
        kind: CliHarnessKind::ClaudeCode,
        detected: true,
        command: bin.to_string_lossy().into_owned(),
        version,
        args_template: Vec::new(),
        providers,
        discovered_models,
        default_model,
    }
}

fn probe_omp() -> DiscoveredHarness {
    let Some(bin) = find_executable("omp", &[]) else {
        return empty_discovered(CliHarnessKind::Omp);
    };
    let version = probe_version(&bin, &["--version"], &[]);
    let discovered_models = run_probe_command(&bin, &["models", "--json"], &[], CLI_PROBE_TIMEOUT)
        .map(|out| parse_omp_models_json(&out))
        .unwrap_or_default();
    let default_model = discovered_models.first().cloned();

    DiscoveredHarness {
        kind: CliHarnessKind::Omp,
        detected: true,
        command: bin.to_string_lossy().into_owned(),
        version,
        args_template: Vec::new(),
        providers: Vec::new(),
        discovered_models,
        default_model,
    }
}

fn probe_kimi() -> DiscoveredHarness {
    let Some(bin) = find_executable("kimi", &[]) else {
        return empty_discovered(CliHarnessKind::Kimi);
    };
    let version = probe_version(&bin, &["--version"], &[]);

    let mut discovered_models = Vec::new();
    let mut providers = Vec::new();
    let mut default_model = None;

    if let Some(home) = home_dir() {
        let candidates = [
            home.join(".kimi-code").join("config.toml"),
            home.join(".kimi").join("config.toml"),
        ];
        for path in candidates {
            if let Ok(raw) = fs::read_to_string(&path) {
                let (m, p, def) = parse_kimi_config_toml(&raw);
                discovered_models = m;
                providers = p;
                default_model = def;
                break;
            }
        }
    }

    DiscoveredHarness {
        kind: CliHarnessKind::Kimi,
        detected: true,
        command: bin.to_string_lossy().into_owned(),
        version,
        args_template: Vec::new(),
        providers,
        discovered_models,
        default_model,
    }
}

fn probe_copilot() -> DiscoveredHarness {
    let Some(bin) = find_executable("copilot", &[]) else {
        return empty_discovered(CliHarnessKind::Copilot);
    };
    let version = probe_version(&bin, &["--version"], &[]);
    let discovered_models = run_probe_command(&bin, &["--help"], &[], CLI_PROBE_TIMEOUT)
        .map(|out| parse_copilot_help_models(&out))
        .unwrap_or_default();
    let default_model = discovered_models.first().cloned();

    DiscoveredHarness {
        kind: CliHarnessKind::Copilot,
        detected: true,
        command: bin.to_string_lossy().into_owned(),
        version,
        args_template: Vec::new(),
        providers: vec!["github-copilot".to_string()],
        discovered_models,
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

pub(crate) fn parse_copilot_help_models(help: &str) -> Vec<String> {
    let mut models = BTreeSet::new();
    let mut in_model_flag = false;

    for line in help.lines() {
        let trimmed = line.trim();
        if trimmed.contains("--model") {
            in_model_flag = true;
        } else if in_model_flag && trimmed.starts_with('-') {
            in_model_flag = false;
        }
        if !in_model_flag {
            continue;
        }
        if let Some(idx) = trimmed.find("choices:") {
            let tail = &trimmed[idx + "choices:".len()..];
            let segment = tail.split(')').next().unwrap_or(tail);
            for raw_item in segment.split(',') {
                let cleaned = raw_item
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .trim_matches('`');
                if !cleaned.is_empty() && !cleaned.contains(' ') {
                    models.insert(cleaned.to_string());
                }
            }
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

/// Fetch available model IDs from an OpenAI-compatible (`/models`) or Ollama
/// (`/api/tags`) endpoint. Redirects are disabled to prevent SSRF pivots.
pub fn fetch_endpoint_models(base_url: &str, api_key: Option<&str>) -> Result<Vec<String>, String> {
    let base = validate_endpoint_url(base_url)?;
    let client = Client::builder()
        .redirect(Policy::none())
        .connect_timeout(HTTP_CONNECT_TIMEOUT)
        .timeout(HTTP_REQUEST_TIMEOUT)
        .build()
        .map_err(|err| format!("failed to build HTTP client: {err}"))?;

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

pub(crate) fn find_executable(name: &str, extra_paths: &[PathBuf]) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        // Prefer explicit native .exe paths over npm shims in PATH.
        for candidate in extra_paths {
            if is_executable_file(candidate) {
                return Some(candidate.clone());
            }
        }
        find_in_path(name)
    }
    #[cfg(not(windows))]
    {
        if let Some(found) = find_in_path(name) {
            return Some(found);
        }
        for candidate in extra_paths {
            if is_executable_file(candidate) {
                return Some(candidate.clone());
            }
        }
        None
    }
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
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

    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        #[cfg(windows)]
        {
            // On Windows, NEVER pick extensionless POSIX shell shims (e.g. npm's `opencode`)
            // before `.exe`/`.cmd`/`.bat` executables.
            for ext in &exts {
                let with_ext = dir.join(format!("{name}{ext}"));
                if is_executable_file(&with_ext) {
                    return Some(with_ext);
                }
            }
            let has_ext = Path::new(name).extension().is_some();
            if has_ext {
                let exact = dir.join(name);
                if is_executable_file(&exact) {
                    return Some(exact);
                }
            }
        }
        #[cfg(not(windows))]
        {
            let exact = dir.join(name);
            if is_executable_file(&exact) {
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
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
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

    let buf = Arc::new(Mutex::new(Vec::new()));
    let buf_clone = Arc::clone(&buf);
    let reader = thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        loop {
            match stdout.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let mut guard = buf_clone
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

    let _ = reader.join();
    if !exited_ok {
        return None;
    }
    let bytes = buf.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let text = sanitize_output(&String::from_utf8_lossy(&bytes));
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}
