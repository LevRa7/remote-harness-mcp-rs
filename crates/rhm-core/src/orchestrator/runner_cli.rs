//! Headless CLI subagent runner (direct `Command::new`, no shell wrapper).

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::orchestrator::config::{CliHarnessConfig, CliHarnessKind, HarnessSource};
use crate::orchestrator::runs::{OutputCallback, RunStatus};
use crate::shell_tools::{kill_process_tree, sanitize_output};

const STREAM_CAPTURE_CAP: usize = 2 * 1024 * 1024;
const READER_GRACE: Duration = Duration::from_millis(500);
const MAX_POLL_US: u64 = 15_000;
static PATCH_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempFilesGuard(Vec<PathBuf>);

impl Drop for TempFilesGuard {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = fs::remove_file(p);
        }
    }
}

/// Built CLI invocation (program + argv + extra env + optional stdin payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliInvocation {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub stdin_payload: Option<String>,
    pub temp_files: Vec<PathBuf>,
}

fn monotonic_millis() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    let start = START.get_or_init(Instant::now);
    start.elapsed().as_millis() as u64
}

fn is_idle_timed_out(now_ms: u64, last_activity_ms: u64, idle_timeout_sec: u64) -> bool {
    if idle_timeout_sec == 0 {
        return false;
    }
    let idle_timeout_ms = idle_timeout_sec.saturating_mul(1000);
    now_ms.saturating_sub(last_activity_ms) >= idle_timeout_ms
}

/// Request parameters for executing a CLI harness.
pub struct CliRunRequest {
    pub harness: CliHarnessConfig,
    pub prompt: String,
    pub model: Option<String>,
    pub cwd: PathBuf,
    pub read_only: bool,
    pub timeout_sec: u64,
    pub idle_timeout_sec: u64,
    pub cancel: Arc<AtomicBool>,
    pub on_output: Option<OutputCallback>,
}

/// Final outcome of a CLI harness execution.
#[derive(Debug, Clone)]
pub struct CliRunOutcome {
    pub status: RunStatus,
    pub exit_code: Option<i32>,
    pub output: String,
    pub stderr: String,
    pub truncated: bool,
    pub error: Option<String>,
    pub blocked_reason: Option<String>,
}

const DEFAULT_BLOCKED_PATTERNS: &[&str] = &[
    "permission denied",
    "requires approval",
    "approval required",
    "not approved",
    "tool call denied",
    "waiting for user",
    "interactive confirmation",
    "authentication required",
    "login required",
    "api key missing",
];

/// Detect whether a CLI run's output or error indicates a soft-deny, approval gate,
/// or authentication requirement rather than a normal execution failure.
pub fn detect_blocked_reason(
    raw_output: &str,
    error: Option<&str>,
    extra_patterns: &[String],
) -> Option<String> {
    let mut haystacks = Vec::with_capacity(2);
    if let Some(err) = error.map(str::trim).filter(|s| !s.is_empty()) {
        haystacks.push((err, err.to_ascii_lowercase()));
    }
    let out = raw_output.trim();
    if !out.is_empty() {
        haystacks.push((out, out.to_ascii_lowercase()));
    }
    if haystacks.is_empty() {
        return None;
    }

    for pattern in DEFAULT_BLOCKED_PATTERNS {
        for (orig, lower) in &haystacks {
            if lower.contains(pattern) {
                return Some(extract_matching_line(orig, pattern));
            }
        }
    }

    for raw_pat in extra_patterns {
        let pat = raw_pat.trim();
        if pat.is_empty() {
            continue;
        }
        let pat_lower = pat.to_ascii_lowercase();
        for (orig, lower) in &haystacks {
            if lower.contains(&pat_lower) {
                return Some(extract_matching_line(orig, &pat_lower));
            }
        }
    }

    None
}

fn extract_matching_line(text: &str, pattern_lower: &str) -> String {
    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() && trimmed.to_ascii_lowercase().contains(pattern_lower) {
            return if trimmed.chars().count() > 240 {
                format!("{}...", trimmed.chars().take(237).collect::<String>())
            } else {
                trimmed.to_string()
            };
        }
    }
    pattern_lower.to_string()
}

/// Build a direct `Command::new` invocation by rendering `harness.args_template`
/// placeholders (`{prompt}`, `{model}`, `{cwd}` as well as `{{prompt}}`, `{{model}}`,
/// `{{cwd}}`, `{{workspace}}`) without touching `Dsh` Electron resolution.
pub fn build_template_cli_invocation(
    harness: &CliHarnessConfig,
    prompt: &str,
    model: Option<&str>,
    cwd: &Path,
) -> Result<CliInvocation, String> {
    let program = harness.command.trim();
    if program.is_empty() {
        return Err(format!("harness '{}' has an empty command", harness.id));
    }
    let cwd_str = cwd.to_string_lossy().into_owned();
    let model_str = model.map(str::trim).filter(|m| !m.is_empty()).unwrap_or("");

    let mut args = Vec::with_capacity(harness.args_template.len() + 1);
    let mut prompt_injected = false;
    for template in &harness.args_template {
        if template.contains("{{prompt}}") || template.contains("{prompt}") {
            prompt_injected = true;
        }
        let replaced = template
            .replace("{{model}}", model_str)
            .replace("{{workspace}}", &cwd_str)
            .replace("{{cwd}}", &cwd_str)
            .replace("{{prompt}}", prompt)
            .replace("{model}", model_str)
            .replace("{workspace}", &cwd_str)
            .replace("{cwd}", &cwd_str)
            .replace("{prompt}", prompt);
        args.push(replaced);
    }

    let stdin_payload = if harness.prompt_via_stdin {
        Some(prompt.to_string())
    } else {
        if !prompt_injected {
            args.push(prompt.to_string());
        }
        None
    };

    Ok(CliInvocation {
        program: program.to_string(),
        args,
        env: vec![("RHM_SUBAGENT_DEPTH".to_string(), "1".to_string())],
        stdin_payload,
        temp_files: Vec::new(),
    })
}

/// Build the direct `Command::new` invocation for a built-in or custom CLI harness.
pub fn build_cli_invocation(
    harness: &CliHarnessConfig,
    prompt: &str,
    model: Option<&str>,
    cwd: &Path,
    read_only: bool,
) -> Result<CliInvocation, String> {
    let program = harness.command.trim();
    if program.is_empty() {
        return Err(format!("harness '{}' has an empty command", harness.id));
    }
    let is_dsh_electron_bin_js = harness.kind == CliHarnessKind::Dsh
        && harness.args_template.len() == 1
        && harness.args_template[0]
            .trim()
            .to_ascii_lowercase()
            .ends_with("bin.js");
    if harness.source == HarnessSource::Manifest
        && !harness.args_template.is_empty()
        && !is_dsh_electron_bin_js
    {
        return build_template_cli_invocation(harness, prompt, model, cwd);
    }
    let cwd_str = cwd.to_string_lossy().into_owned();
    let model_opt = model.map(str::trim).filter(|m| !m.is_empty());

    let mut args = Vec::new();
    let mut env = vec![("RHM_SUBAGENT_DEPTH".to_string(), "1".to_string())];
    let mut stdin_payload = None;
    let mut temp_files = Vec::new();

    match harness.kind {
        CliHarnessKind::Agy => {
            args.push("-p".to_string());
            args.push(prompt.to_string());
            if let Some(m) = model_opt {
                args.push("--model".to_string());
                args.push(m.to_string());
            }
            args.push("--mode".to_string());
            args.push("auto".to_string());
            args.push("--output-format".to_string());
            args.push("stream-json".to_string());
        }
        CliHarnessKind::Codex => {
            args.push("exec".to_string());
            args.push("--cd".to_string());
            args.push(cwd_str);
            if let Some(m) = model_opt {
                args.push("-m".to_string());
                args.push(m.to_string());
            }
            args.push("--sandbox".to_string());
            args.push(if read_only {
                "read-only".to_string()
            } else {
                "workspace-write".to_string()
            });
            args.push("-a".to_string());
            args.push("never".to_string());
            args.push("-".to_string());
            stdin_payload = Some(prompt.to_string());
        }
        CliHarnessKind::ClaudeCode => {
            args.push("-p".to_string());
            args.push(prompt.to_string());
            if let Some(m) = model_opt {
                args.push("--model".to_string());
                args.push(m.to_string());
            }
            args.push("--output-format".to_string());
            args.push("stream-json".to_string());
            args.push("--verbose".to_string());
        }
        CliHarnessKind::OpenCode => {
            // OpenCode v2 resolves workspace via `$PWD ?? process.cwd()`; set PWD explicitly
            // so edits never fail with `Permission denied: edit` in a different cwd.
            env.push(("PWD".to_string(), cwd_str));
            args.push("run".to_string());
            if let Some(m) = model_opt {
                args.push("-m".to_string());
                args.push(m.to_string());
            }
            args.push("--format".to_string());
            args.push("json".to_string());
            args.push(prompt.to_string());
        }
        CliHarnessKind::Omp => {
            args.push("--cwd".to_string());
            args.push(cwd_str);
            args.push("-p".to_string());
            args.push("--mode".to_string());
            args.push("json".to_string());
            #[cfg(windows)]
            args.push("--no-pty".to_string());
            if let Some(m) = model_opt {
                args.push("--model".to_string());
                args.push(m.to_string());
            }
            args.push(prompt.to_string());
        }
        CliHarnessKind::Kimi => {
            args.push("-p".to_string());
            args.push(prompt.to_string());
            if let Some(m) = model_opt {
                args.push("-m".to_string());
                args.push(m.to_string());
            }
            args.push("-w".to_string());
            args.push(cwd_str);
        }
        CliHarnessKind::Copilot => {
            args.push("-p".to_string());
            args.push(prompt.to_string());
            if let Some(m) = model_opt {
                args.push("--model".to_string());
                args.push(m.to_string());
            }
            args.push("--allow-all-tools".to_string());
            args.push("--no-auto-update".to_string());
            args.push("--stream".to_string());
            args.push("off".to_string());
        }
        CliHarnessKind::Dsh => {
            if let Some(bin_js) = resolve_dsh_electron_bin_js(program, &harness.args_template)? {
                env.push(("ELECTRON_RUN_AS_NODE".to_string(), "1".to_string()));
                env.push(("ELECTRON_NO_ATTACH_CONSOLE".to_string(), "1".to_string()));
                args.push(bin_js);
            }
            args.push("--profile".to_string());
            args.push("headless".to_string());
            args.push("--json".to_string());
            if let Some(m) = model_opt {
                let (provider, model_name) = match m.split_once('/') {
                    Some((p, name)) if !p.trim().is_empty() && !name.trim().is_empty() => {
                        (p.trim(), name.trim())
                    }
                    _ => ("deepseek", m),
                };

                // Inherit provider settings (e.g. `apiKeyEnv`, `baseUrl`) from user's
                // `~/.dsh/profiles/*/cordis.patch.yml` and resolve missing secret refs from
                // `~/.dsh/.credentials.yaml` (or `~/.local/share/opencode/auth.json` fallback)
                // so `--profile headless` can authenticate providers configured in the desktop UI.
                let dsh_home = resolve_dsh_home();
                let mut prov_cfg = dsh_home
                    .as_deref()
                    .and_then(|dir| load_dsh_provider_config(dir, provider))
                    .unwrap_or_default();
                let cred_refs = dsh_home
                    .as_deref()
                    .map(load_dsh_credential_refs)
                    .unwrap_or_default();

                if prov_cfg.api_key_env.is_none()
                    && provider == "opencode-go"
                    && (cred_refs.contains_key("OPENCODE_GO_API_KEY")
                        || std::env::var_os("OPENCODE_GO_API_KEY")
                            .filter(|v| !v.is_empty())
                            .is_some())
                {
                    prov_cfg.api_key_env = Some("OPENCODE_GO_API_KEY".to_string());
                }

                if let Some(env_var) = prov_cfg.api_key_env.as_deref() {
                    let already_set = std::env::var_os(env_var)
                        .filter(|v| !v.is_empty())
                        .is_some();
                    if !already_set {
                        let resolved_key = cred_refs.get(env_var).cloned().or_else(|| {
                            (provider == "opencode-go")
                                .then(|| load_opencode_auth_key(provider))
                                .flatten()
                        });
                        if let Some(key) = resolved_key {
                            env.push((env_var.to_string(), key));
                        }
                    }
                } else if provider == "opencode-go"
                    && std::env::var_os("OPENCODE_API_KEY")
                        .filter(|v| !v.is_empty())
                        .is_none()
                {
                    if let Some(key) = load_opencode_auth_key(provider) {
                        env.push(("OPENCODE_API_KEY".to_string(), key));
                    }
                }

                let seq = PATCH_SEQ.fetch_add(1, Ordering::Relaxed);
                let patch_path = std::env::temp_dir()
                    .join(format!("rhm-dsh-patch-{}-{seq}.yml", std::process::id()));
                let patch_yaml = build_dsh_patch_yaml(provider, model_name, &prov_cfg);
                fs::write(&patch_path, patch_yaml)
                    .map_err(|e| format!("failed to write dsh patch file: {e}"))?;
                args.push("--patch".to_string());
                args.push(patch_path.to_string_lossy().into_owned());
                temp_files.push(patch_path);
            }
            args.push("--permission-mode".to_string());
            args.push(if read_only {
                "read-only".to_string()
            } else {
                "danger-full-access".to_string()
            });
            args.push("--approval-policy".to_string());
            args.push("never".to_string());
            args.push("-".to_string());
            stdin_payload = Some(prompt.to_string());
        }
        CliHarnessKind::Custom => {
            let model_str = model_opt.unwrap_or("");
            let mut prompt_injected = false;
            for template in &harness.args_template {
                if template.contains("{{prompt}}") {
                    prompt_injected = true;
                }
                let replaced = template
                    .replace("{{model}}", model_str)
                    .replace("{{workspace}}", &cwd_str)
                    .replace("{{prompt}}", prompt);
                args.push(replaced);
            }
            if harness.prompt_via_stdin {
                stdin_payload = Some(prompt.to_string());
            } else if !prompt_injected {
                args.push(prompt.to_string());
            }
        }
    }

    Ok(CliInvocation {
        program: program.to_string(),
        args,
        env,
        stdin_payload,
        temp_files,
    })
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct DshProviderConfig {
    api_key_env: Option<String>,
    base_url: Option<String>,
}

fn resolve_dsh_home() -> Option<PathBuf> {
    if let Some(dsh_home) = std::env::var_os("DSH_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dsh_home));
    }
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)?;
    Some(home.join(".dsh"))
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        trimmed[1..trimmed.len() - 1].to_string()
    } else {
        trimmed.to_string()
    }
}

fn parse_dsh_provider_config_yaml(raw: &str, target_provider: &str) -> Option<DshProviderConfig> {
    let mut in_pi_ai = false;
    let mut in_providers = false;
    let mut providers_indent: usize = 0;
    let mut in_target_provider = false;
    let mut provider_indent: usize = 0;
    let mut cfg = DshProviderConfig::default();

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();

        if trimmed.starts_with("- ") {
            if in_target_provider && (cfg.api_key_env.is_some() || cfg.base_url.is_some()) {
                return Some(cfg);
            }
            in_pi_ai = false;
            in_providers = false;
            in_target_provider = false;
            let rest = trimmed.trim_start_matches("- ").trim();
            if let Some(val) = rest.strip_prefix("id:") {
                let id_val = unquote_yaml_scalar(val);
                if id_val == "llm-pi-ai" {
                    in_pi_ai = true;
                }
            }
            continue;
        }

        if !in_pi_ai {
            if let Some(val) = trimmed.strip_prefix("name:") {
                let name_val = unquote_yaml_scalar(val);
                if name_val.contains("dsh-llm-pi-ai") {
                    in_pi_ai = true;
                }
            }
            continue;
        }

        if in_target_provider {
            if indent <= provider_indent {
                if cfg.api_key_env.is_some() || cfg.base_url.is_some() {
                    return Some(cfg);
                }
                in_target_provider = false;
            } else if let Some((k, v)) = trimmed.split_once(':') {
                let key = k.trim();
                let val = unquote_yaml_scalar(v);
                if !val.is_empty() {
                    if key == "apiKeyEnv" {
                        cfg.api_key_env = Some(val);
                    } else if key == "baseUrl" {
                        cfg.base_url = Some(val);
                    }
                }
                continue;
            }
        }

        if in_providers {
            if indent <= providers_indent {
                in_providers = false;
            } else if let Some((k, _)) = trimmed.split_once(':') {
                let prov_name = unquote_yaml_scalar(k);
                if prov_name == target_provider {
                    in_target_provider = true;
                    provider_indent = indent;
                }
                continue;
            }
        }

        if trimmed == "providers:" {
            in_providers = true;
            providers_indent = indent;
        }
    }

    if cfg.api_key_env.is_some() || cfg.base_url.is_some() {
        Some(cfg)
    } else {
        None
    }
}

fn load_dsh_provider_config(dsh_home: &Path, provider: &str) -> Option<DshProviderConfig> {
    let profiles_dir = dsh_home.join("profiles");
    let mut profile_dirs: Vec<PathBuf> = Vec::new();
    // Prefer headless -> desktop -> any other profile alphabetically.
    for preferred in ["headless", "desktop"] {
        let p = profiles_dir.join(preferred);
        if p.is_dir() {
            profile_dirs.push(p);
        }
    }
    if let Ok(entries) = fs::read_dir(&profiles_dir) {
        let mut extras: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir() && !profile_dirs.contains(p))
            .collect();
        extras.sort();
        profile_dirs.extend(extras);
    }

    for dir in profile_dirs {
        for fname in ["cordis.patch.yml", "cordis.yml"] {
            let path = dir.join(fname);
            if let Ok(raw) = fs::read_to_string(&path) {
                if let Some(cfg) = parse_dsh_provider_config_yaml(&raw, provider) {
                    return Some(cfg);
                }
            }
        }
    }
    None
}

fn parse_dsh_credential_refs_yaml(raw: &str) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    let mut in_refs = false;
    let mut refs_indent: usize = 0;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        if !in_refs {
            if trimmed == "refs:" {
                in_refs = true;
                refs_indent = indent;
            }
            continue;
        }
        if indent <= refs_indent {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = unquote_yaml_scalar(k);
            let val = unquote_yaml_scalar(v);
            if !key.is_empty() && !val.is_empty() {
                map.insert(key, val);
            }
        }
    }
    map
}

fn load_dsh_credential_refs(dsh_home: &Path) -> std::collections::HashMap<String, String> {
    let creds_path = dsh_home.join(".credentials.yaml");
    match fs::read_to_string(creds_path) {
        Ok(raw) => parse_dsh_credential_refs_yaml(&raw),
        Err(_) => std::collections::HashMap::new(),
    }
}

fn build_dsh_patch_yaml(provider: &str, model_name: &str, cfg: &DshProviderConfig) -> String {
    let mut provider_block = String::new();
    if cfg.api_key_env.is_none() && cfg.base_url.is_none() {
        provider_block.push_str(&format!("      {provider}: {{}}\n"));
    } else {
        provider_block.push_str(&format!("      {provider}:\n"));
        if let Some(env_var) = cfg.api_key_env.as_deref() {
            provider_block.push_str(&format!("        apiKeyEnv: {env_var}\n"));
        }
        if let Some(base_url) = cfg.base_url.as_deref() {
            provider_block.push_str(&format!("        baseUrl: {base_url}\n"));
        }
    }
    format!(
        "- id: llm-pi-ai\n  config:\n    providers:\n{provider_block}- id: agent-default-model\n  config:\n    provider: {provider}\n    model: {model_name}\n"
    )
}

fn load_opencode_auth_key(provider: &str) -> Option<String> {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)?;
    let auth_path = home
        .join(".local")
        .join("share")
        .join("opencode")
        .join("auth.json");
    let raw = fs::read_to_string(auth_path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let entry = val.get(provider)?;
    entry
        .get("key")
        .or_else(|| entry.get("apiKey"))
        .or_else(|| entry.get("token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Resolve the bundled `dsh` CLI entry script (`bin.js`) when invoking `dsh`
/// via the Electron desktop executable (`DeepSeek Harness.exe`).
///
/// Standard `node.exe` cannot read modules inside `app.asar`, so Electron must
/// be launched with `ELECTRON_RUN_AS_NODE=1` and `bin.js` as `argv[1]`.
/// Launching `DeepSeek Harness.exe` without `ELECTRON_RUN_AS_NODE=1` and
/// `bin.js` boots the Electron GUI (`lib/main.js` / `NsisUpdater`), which fails
/// with `EPIPE` on piped stdio. Refuses to launch an Electron wrapper if
/// `bin.js` cannot be resolved.
fn resolve_dsh_electron_bin_js(
    program: &str,
    args_template: &[String],
) -> Result<Option<String>, String> {
    if let Some(bin_js) = args_template
        .first()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        return Ok(Some(bin_js.to_string()));
    }

    let prog_path = Path::new(program);
    let sibling_asar = prog_path
        .parent()
        .map(|dir| dir.join("resources").join("app.asar"))
        .filter(|p| p.is_file());

    if let Some(asar) = sibling_asar {
        let derived = asar
            .join("dsh")
            .join("node_modules")
            .join("@deepseek-ai")
            .join("dsh")
            .join("lib")
            .join("bin.js");
        return Ok(Some(derived.to_string_lossy().into_owned()));
    }

    let lower_name = prog_path
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if lower_name.contains("deepseek harness") || lower_name.contains("electron") {
        return Err(format!(
            "refusing to launch Electron GUI executable '{program}' without dsh bin.js entry point (resources/app.asar not found)"
        ));
    }

    Ok(None)
}

/// Execute a CLI harness directly without a shell wrapper, enforcing bounded
/// 2 MiB capture per stream, timeout, and cooperative cancellation.
pub fn run_cli(req: CliRunRequest) -> CliRunOutcome {
    if req.cancel.load(Ordering::Acquire) {
        return CliRunOutcome {
            status: RunStatus::Cancelled,
            exit_code: None,
            output: String::new(),
            stderr: String::new(),
            truncated: false,
            error: Some("cancelled before start".to_string()),
            blocked_reason: None,
        };
    }

    let inv = match build_cli_invocation(
        &req.harness,
        &req.prompt,
        req.model.as_deref(),
        &req.cwd,
        req.read_only,
    ) {
        Ok(inv) => inv,
        Err(err) => {
            return CliRunOutcome {
                status: RunStatus::Failed,
                exit_code: None,
                output: String::new(),
                stderr: String::new(),
                truncated: false,
                error: Some(err),
                blocked_reason: None,
            };
        }
    };
    let _temp_guard = TempFilesGuard(inv.temp_files.clone());

    let mut cmd = Command::new(&inv.program);
    cmd.args(&inv.args)
        .current_dir(&req.cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if inv.stdin_payload.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }

    for (k, v) in &inv.env {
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

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            return CliRunOutcome {
                status: RunStatus::Failed,
                exit_code: None,
                output: String::new(),
                stderr: String::new(),
                truncated: false,
                error: Some(format!("failed to spawn '{}': {err}", inv.program)),
                blocked_reason: None,
            };
        }
    };
    let pid = child.id();

    if let (Some(payload), Some(mut stdin)) = (inv.stdin_payload, child.stdin.take()) {
        thread::spawn(move || {
            let _ = stdin.write_all(payload.as_bytes());
            let _ = stdin.flush();
        });
    }

    let Some(stdout) = child.stdout.take() else {
        kill_process_tree(pid, &mut child);
        let _ = child.wait();
        return CliRunOutcome {
            status: RunStatus::Failed,
            exit_code: None,
            output: String::new(),
            stderr: String::new(),
            truncated: false,
            error: Some("failed to capture CLI stdout".to_string()),
            blocked_reason: None,
        };
    };
    let Some(stderr) = child.stderr.take() else {
        kill_process_tree(pid, &mut child);
        let _ = child.wait();
        return CliRunOutcome {
            status: RunStatus::Failed,
            exit_code: None,
            output: String::new(),
            stderr: String::new(),
            truncated: false,
            error: Some("failed to capture CLI stderr".to_string()),
            blocked_reason: None,
        };
    };

    let stdout_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    let stdout_done = Arc::new(AtomicBool::new(false));
    let stderr_done = Arc::new(AtomicBool::new(false));
    let stdout_overflow = Arc::new(AtomicBool::new(false));
    let stderr_overflow = Arc::new(AtomicBool::new(false));
    let last_activity_ms = Arc::new(AtomicU64::new(monotonic_millis()));

    let stdout_pump = spawn_stream_pump(
        stdout,
        Arc::clone(&stdout_buf),
        Arc::clone(&stdout_done),
        Arc::clone(&stdout_overflow),
        Arc::clone(&last_activity_ms),
        req.on_output.clone(),
        Some(req.harness.kind),
    );
    let stderr_pump = spawn_stream_pump(
        stderr,
        Arc::clone(&stderr_buf),
        Arc::clone(&stderr_done),
        Arc::clone(&stderr_overflow),
        Arc::clone(&last_activity_ms),
        None,
        None,
    );

    let started = Instant::now();
    let timeout = (req.timeout_sec > 0).then(|| Duration::from_secs(req.timeout_sec));
    let mut poll_us = 500u64;

    let (mut status, exit_code, mut error) = loop {
        if req.cancel.load(Ordering::Acquire) {
            kill_process_tree(pid, &mut child);
            let _ = child.wait();
            break (
                RunStatus::Cancelled,
                None,
                Some("run cancelled".to_string()),
            );
        }
        match child.try_wait() {
            Ok(Some(exit)) => {
                let code = exit.code();
                if exit.success() {
                    break (RunStatus::Succeeded, code, None);
                } else {
                    break (
                        RunStatus::Failed,
                        code,
                        Some(format!("CLI exited with status {:?}", code)),
                    );
                }
            }
            Ok(None) => {
                let now_ms = monotonic_millis();
                let last_ms = last_activity_ms.load(Ordering::Acquire);
                if is_idle_timed_out(now_ms, last_ms, req.idle_timeout_sec) {
                    kill_process_tree(pid, &mut child);
                    let _ = child.wait();
                    break (
                        RunStatus::TimedOut,
                        Some(124),
                        Some(format!(
                            "CLI timed out after {}s of inactivity (idle timeout)",
                            req.idle_timeout_sec
                        )),
                    );
                }
                if timeout.is_some_and(|t| started.elapsed() >= t) {
                    kill_process_tree(pid, &mut child);
                    let _ = child.wait();
                    break (
                        RunStatus::TimedOut,
                        Some(124),
                        Some(format!("CLI timed out after {} seconds", req.timeout_sec)),
                    );
                }
                thread::sleep(Duration::from_micros(poll_us));
                poll_us = (poll_us * 2).min(MAX_POLL_US);
            }
            Err(err) => {
                kill_process_tree(pid, &mut child);
                let _ = child.wait();
                break (
                    RunStatus::Failed,
                    None,
                    Some(format!("failed waiting for CLI process: {err}")),
                );
            }
        }
    };

    wait_readers(&stdout_done, &stderr_done, READER_GRACE);
    if stdout_done.load(Ordering::Acquire) {
        let _ = stdout_pump.join();
    }
    if stderr_done.load(Ordering::Acquire) {
        let _ = stderr_pump.join();
    }

    let raw_stdout = {
        let guard = stdout_buf
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        sanitize_output(&String::from_utf8_lossy(&guard))
    };
    let raw_stderr = {
        let guard = stderr_buf
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        sanitize_output(&String::from_utf8_lossy(&guard))
    };
    let truncated =
        stdout_overflow.load(Ordering::Relaxed) || stderr_overflow.load(Ordering::Relaxed);

    let extracted = extract_cli_output(req.harness.kind, &raw_stdout);
    if matches!(status, RunStatus::Succeeded | RunStatus::Failed) {
        if let Some(json_err) = detect_json_cli_error(req.harness.kind, &raw_stdout) {
            status = RunStatus::Failed;
            error = Some(json_err);
        }
    }
    let final_output =
        if extracted.is_empty() && !raw_stderr.is_empty() && status != RunStatus::Succeeded {
            raw_stderr.clone()
        } else {
            extracted
        };

    let blocked_reason = if matches!(status, RunStatus::Succeeded | RunStatus::Failed) {
        let combined_raw = if raw_stderr.is_empty() {
            raw_stdout.clone()
        } else if raw_stdout.is_empty() {
            raw_stderr.clone()
        } else {
            format!("{raw_stdout}\n{raw_stderr}")
        };
        detect_blocked_reason(
            &combined_raw,
            error.as_deref(),
            &req.harness.blocked_patterns,
        )
    } else {
        None
    };
    if let Some(ref reason) = blocked_reason {
        if status == RunStatus::Succeeded {
            status = RunStatus::Failed;
        }
        if error.is_none() {
            error = Some(reason.clone());
        }
    }

    CliRunOutcome {
        status,
        exit_code,
        output: final_output,
        stderr: raw_stderr,
        truncated,
        error,
        blocked_reason,
    }
}

fn spawn_stream_pump(
    mut reader: impl Read + Send + 'static,
    buffer: Arc<Mutex<Vec<u8>>>,
    done: Arc<AtomicBool>,
    overflow: Arc<AtomicBool>,
    last_activity_ms: Arc<AtomicU64>,
    on_output: Option<OutputCallback>,
    stream_kind: Option<CliHarnessKind>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let json_stream = match (on_output.as_ref(), stream_kind) {
            (Some(_), Some(kind)) if is_json_cli_harness(kind) => Some(kind),
            _ => None,
        };
        let mut pending = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if n > 0 {
                        last_activity_ms.store(monotonic_millis(), Ordering::Release);
                    }
                    let slice = &chunk[..n];
                    let captured = {
                        let mut guard = buffer
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let remaining = STREAM_CAPTURE_CAP.saturating_sub(guard.len());
                        if remaining == 0 {
                            overflow.store(true, Ordering::Relaxed);
                            0
                        } else {
                            let take = remaining.min(slice.len());
                            guard.extend_from_slice(&slice[..take]);
                            if take < slice.len() {
                                overflow.store(true, Ordering::Relaxed);
                            }
                            take
                        }
                    };
                    match (&on_output, json_stream) {
                        (Some(cb), Some(kind)) => {
                            pending.extend_from_slice(&slice[..captured]);
                            while let Some(pos) = pending.iter().position(|b| *b == b'\n') {
                                let line_bytes: Vec<u8> = pending.drain(..=pos).collect();
                                let line = String::from_utf8_lossy(&line_bytes);
                                if let Some(formatted) =
                                    format_stream_json_line(kind, &line).filter(|s| !s.is_empty())
                                {
                                    cb(&formatted);
                                }
                            }
                        }
                        (Some(cb), None) => {
                            let text =
                                sanitize_output(&String::from_utf8_lossy(&slice[..captured]));
                            if !text.is_empty() {
                                cb(&text);
                            }
                        }
                        _ => {}
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        if let (Some(cb), Some(kind)) = (&on_output, json_stream) {
            if !pending.is_empty() {
                let line = String::from_utf8_lossy(&pending);
                if let Some(formatted) =
                    format_stream_json_line(kind, &line).filter(|s| !s.is_empty())
                {
                    cb(&formatted);
                }
            }
        }
        done.store(true, Ordering::Release);
    })
}

fn wait_readers(stdout_done: &AtomicBool, stderr_done: &AtomicBool, grace: Duration) {
    let deadline = Instant::now() + grace;
    let mut poll_us = 250u64;
    while (!stdout_done.load(Ordering::Acquire) || !stderr_done.load(Ordering::Acquire))
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_micros(poll_us));
        poll_us = (poll_us * 2).min(5_000);
    }
}

fn is_json_cli_harness(kind: CliHarnessKind) -> bool {
    matches!(
        kind,
        CliHarnessKind::ClaudeCode
            | CliHarnessKind::Agy
            | CliHarnessKind::OpenCode
            | CliHarnessKind::Omp
            | CliHarnessKind::Dsh
    )
}

fn brief_tool_args(val: Option<&Value>) -> String {
    let Some(v) = val else {
        return String::new();
    };
    let raw = match v {
        Value::Null => return String::new(),
        Value::String(s) => s.trim().to_string(),
        Value::Object(map) => {
            for key in [
                "path",
                "file_path",
                "AbsolutePath",
                "TargetFile",
                "command",
                "CommandLine",
                "pattern",
                "query",
                "url",
            ] {
                if let Some(s) = map.get(key).and_then(Value::as_str) {
                    let t = s.trim();
                    if !t.is_empty() {
                        return if t.chars().count() > 90 {
                            format!("{}…", t.chars().take(90).collect::<String>())
                        } else {
                            t.to_string()
                        };
                    }
                }
            }
            v.to_string()
        }
        other => other.to_string(),
    };
    let single: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if single.chars().count() > 90 {
        format!("{}…", single.chars().take(90).collect::<String>())
    } else {
        single
    }
}

/// Format a single NDJSON stdout line from a streaming JSON CLI harness
/// (`agy`, `claude`, `opencode`, `omp`) into human-readable live progress
/// (`[thought] ...`, `▸ tool ...`, or streamed assistant text).
fn format_stream_json_line(kind: CliHarnessKind, line: &str) -> Option<String> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;

    match kind {
        CliHarnessKind::Agy => {
            if val.get("event").and_then(Value::as_str) == Some("step_update") {
                let su = val.get("step_update")?;
                let step_type = su
                    .get("step_type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let state = su
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_uppercase();

                if step_type.contains("thought")
                    || step_type.contains("thinking")
                    || step_type.contains("reasoning")
                {
                    let txt = su
                        .get("text_delta")
                        .or_else(|| su.get("thought"))
                        .or_else(|| su.get("thinking"))
                        .or_else(|| su.get("text"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())?;
                    return Some(format!("[thought] {txt}\n"));
                }

                if step_type.contains("tool")
                    || step_type.contains("command")
                    || su.get("tool_name").is_some()
                    || su.get("tool").is_some()
                {
                    if state == "DONE" && su.get("tool_name").is_none() && su.get("tool").is_none()
                    {
                        return None;
                    }
                    let tool_name = su
                        .get("tool_name")
                        .or_else(|| su.get("tool"))
                        .or_else(|| su.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or(if step_type.is_empty() {
                            "tool"
                        } else {
                            step_type.as_str()
                        });
                    let brief = brief_tool_args(
                        su.get("args")
                            .or_else(|| su.get("input"))
                            .or_else(|| su.get("command_line")),
                    );
                    return if brief.is_empty() {
                        Some(format!("▸ {tool_name}\n"))
                    } else {
                        Some(format!("▸ {tool_name} {brief}\n"))
                    };
                }

                if step_type == "agent_response" {
                    if let Some(delta) = su.get("text_delta").and_then(Value::as_str) {
                        if !delta.is_empty() {
                            return Some(delta.to_string());
                        }
                    }
                }
            }
            None
        }
        CliHarnessKind::ClaudeCode => {
            if val.get("type").and_then(Value::as_str) == Some("assistant") {
                let items = val.pointer("/message/content").and_then(Value::as_array)?;
                let mut out = String::new();
                for item in items {
                    match item.get("type").and_then(Value::as_str) {
                        Some("thinking") => {
                            if let Some(t) = item
                                .get("thinking")
                                .or_else(|| item.get("text"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                out.push_str(&format!("[thought] {t}\n"));
                            }
                        }
                        Some("tool_use") => {
                            let name = item.get("name").and_then(Value::as_str).unwrap_or("tool");
                            let brief = brief_tool_args(item.get("input"));
                            if brief.is_empty() {
                                out.push_str(&format!("▸ {name}\n"));
                            } else {
                                out.push_str(&format!("▸ {name} {brief}\n"));
                            }
                        }
                        Some("text") => {
                            if let Some(t) = item
                                .get("text")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                out.push_str(t);
                                if !t.ends_with('\n') {
                                    out.push('\n');
                                }
                            }
                        }
                        _ => {}
                    }
                }
                if !out.is_empty() {
                    return Some(out);
                }
            }
            None
        }
        CliHarnessKind::OpenCode => {
            let ev_type = val.get("type").and_then(Value::as_str).unwrap_or("");
            let part = val.get("part");
            let part_type = part
                .and_then(|p| p.get("type"))
                .and_then(Value::as_str)
                .unwrap_or(ev_type);

            match part_type {
                "reasoning" | "thinking" => {
                    let t = part
                        .and_then(|p| p.get("text"))
                        .or_else(|| val.get("text"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())?;
                    Some(format!("[thought] {t}\n"))
                }
                "tool" | "tool_use" => {
                    let name = part
                        .and_then(|p| p.get("tool").or_else(|| p.get("name")))
                        .or_else(|| val.get("tool"))
                        .and_then(Value::as_str)
                        .unwrap_or("tool");
                    let brief = brief_tool_args(
                        part.and_then(|p| p.pointer("/state/input").or_else(|| p.get("input")))
                            .or_else(|| val.get("input")),
                    );
                    if brief.is_empty() {
                        Some(format!("▸ {name}\n"))
                    } else {
                        Some(format!("▸ {name} {brief}\n"))
                    }
                }
                "text" => {
                    let t = part
                        .and_then(|p| p.get("text"))
                        .or_else(|| val.get("text"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())?;
                    if t.ends_with('\n') {
                        Some(t.to_string())
                    } else {
                        Some(format!("{t}\n"))
                    }
                }
                _ => None,
            }
        }
        CliHarnessKind::Omp => {
            if val.get("type").and_then(Value::as_str) == Some("message_update") {
                let ev = val.get("assistantMessageEvent")?;
                match ev.get("type").and_then(Value::as_str) {
                    Some("thinking_delta") => {
                        let d = ev.get("delta").and_then(Value::as_str)?;
                        (!d.is_empty()).then(|| format!("[thought] {d}"))
                    }
                    Some("toolcall_start") => {
                        let name = ev
                            .get("toolName")
                            .or_else(|| ev.pointer("/partial/name"))
                            .and_then(Value::as_str)
                            .unwrap_or("tool");
                        Some(format!("▸ {name}\n"))
                    }
                    Some("text_delta") => {
                        let d = ev.get("delta").and_then(Value::as_str)?;
                        (!d.is_empty()).then(|| d.to_string())
                    }
                    _ => None,
                }
            } else {
                None
            }
        }
        CliHarnessKind::Dsh => match val.get("type").and_then(Value::as_str) {
            Some("thinking") => {
                let t = val
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())?;
                Some(format!("[thought] {t}\n"))
            }
            Some("tool_call") => {
                let name = val
                    .get("tool")
                    .or_else(|| val.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                let brief = brief_tool_args(val.get("input").or_else(|| val.get("args")));
                if brief.is_empty() {
                    Some(format!("▸ {name}\n"))
                } else {
                    Some(format!("▸ {name} {brief}\n"))
                }
            }
            Some("tool_result") => {
                let status = val
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let is_err = status == "error"
                    || status == "failed"
                    || status == "denied"
                    || val.get("error").is_some_and(|v| !v.is_null());
                let raw_res = val
                    .get("error")
                    .or_else(|| val.get("result"))
                    .or_else(|| val.get("output"));
                let brief = brief_tool_args(raw_res);
                let prefix = if is_err { "✕" } else { "✓" };
                if brief.is_empty() {
                    Some(format!("{prefix} result\n"))
                } else {
                    Some(format!("{prefix} {brief}\n"))
                }
            }
            Some("text") => {
                let t = val
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())?;
                if t.ends_with('\n') {
                    Some(t.to_string())
                } else {
                    Some(format!("{t}\n"))
                }
            }
            _ => None,
        },
        _ => None,
    }
}

/// Inspect JSON (or NDJSON) stdout from JSON-formatted CLI harnesses for
/// structured error payloads (`is_error: true`, `status` in ERROR/FAILED/DENIED,
/// or a non-empty `error` field), returning the extracted error message if found.
fn detect_json_cli_error(kind: CliHarnessKind, raw: &str) -> Option<String> {
    if !is_json_cli_harness(kind) {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        return json_value_error(&val);
    }
    // Fallback for newline-delimited JSON streams (e.g., OpenCode / Omp):
    // scan from the last line backwards so the terminal error event wins.
    for line in trimmed.lines().rev() {
        let line = line.trim();
        if !line.starts_with('{') {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(line) {
            if let Some(err) = json_value_error(&val) {
                return Some(err);
            }
        }
    }
    None
}

fn json_value_error(val: &Value) -> Option<String> {
    let obj = val.as_object()?;

    let is_error_flag = obj
        .get("is_error")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let bad_status = obj
        .get("status")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| {
            s.eq_ignore_ascii_case("error")
                || s.eq_ignore_ascii_case("failed")
                || s.eq_ignore_ascii_case("denied")
        });

    let error_field_msg = obj.get("error").and_then(|err_val| match err_val {
        Value::Null | Value::Bool(false) => None,
        Value::Bool(true) => Some("CLI reported error: true".to_string()),
        Value::String(s) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_string())
        }
        Value::Object(map) if !map.is_empty() => map
            .get("message")
            .or_else(|| map.get("error"))
            .or_else(|| map.get("detail"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| Some(err_val.to_string())),
        Value::Array(arr) if !arr.is_empty() => Some(err_val.to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    });

    if !is_error_flag && bad_status.is_none() && error_field_msg.is_none() {
        return None;
    }

    if let Some(msg) = error_field_msg {
        return Some(msg);
    }

    for key in [
        "message",
        "error_message",
        "reason",
        "detail",
        "result",
        "response",
        "output",
        "content",
    ] {
        if let Some(s) = obj
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_string());
        }
    }

    if let Some(st) = bad_status {
        Some(format!("CLI returned status '{st}'"))
    } else {
        Some("CLI reported JSON error".to_string())
    }
}

/// Best-effort extraction of assistant response text from JSON-formatted CLI
/// harnesses (`claude`, `agy`, `opencode`, `omp`), falling back to raw stdout.
fn extract_cli_output(kind: CliHarnessKind, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if !is_json_cli_harness(kind) {
        return trimmed.to_string();
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        if let Some(text) = val
            .get("result")
            .or_else(|| val.get("response"))
            .or_else(|| val.get("output"))
            .or_else(|| val.get("content"))
            .and_then(Value::as_str)
        {
            if !text.trim().is_empty() {
                return text.trim().to_string();
            }
        }
    }
    // Handle NDJSON streams (e.g. Agy `--output-format stream-json`, Claude `--output-format stream-json`,
    // OpenCode `--format json`, Omp `--mode json`).
    let mut streamed_text = String::new();
    for line in trimmed.lines() {
        let l = line.trim();
        if !l.starts_with('{') {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(l) else {
            continue;
        };
        if val.get("event").and_then(Value::as_str) == Some("result") {
            if let Some(resp) = val
                .pointer("/result/response")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return resp.to_string();
            }
        }
        if val.get("type").and_then(Value::as_str) == Some("result") {
            if let Some(resp) = val
                .get("result")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return resp.to_string();
            }
        }
        if val.get("type").and_then(Value::as_str) == Some("final") {
            if let Some(resp) = val
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return resp.to_string();
            }
        }
        if let Some(formatted) = format_stream_json_line(kind, l) {
            streamed_text.push_str(&formatted);
        }
    }
    if !streamed_text.trim().is_empty() {
        return streamed_text.trim().to_string();
    }
    trimmed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_harness(
        kind: CliHarnessKind,
        command: &str,
        args_template: Vec<String>,
    ) -> CliHarnessConfig {
        CliHarnessConfig {
            id: "test".to_string(),
            name: "Test".to_string(),
            kind,
            enabled: true,
            command: command.to_string(),
            version: None,
            detected: true,
            is_custom: false,
            source: HarnessSource::Builtin,
            args_template,
            prompt_via_stdin: false,
            blocked_patterns: Vec::new(),
            providers: Vec::new(),
            discovered_models: Vec::new(),
            models_updated_at_unix_ms: None,
            allowed_models: Vec::new(),
            default_model: None,
            role: Default::default(),
            mutates_workspace: false,
        }
    }

    #[test]
    fn format_stream_json_extracts_thoughts_tools_and_text_deltas() {
        let agy_thought = r#"{"event":"step_update","step_update":{"step_type":"thinking","state":"ACTIVE","text_delta":"Checking config"}}"#;
        assert_eq!(
            format_stream_json_line(CliHarnessKind::Agy, agy_thought),
            Some("[thought] Checking config\n".to_string())
        );
        let agy_tool = r#"{"event":"step_update","step_update":{"step_type":"tool_call","state":"ACTIVE","tool_name":"view_file","args":{"path":"Cargo.toml"}}}"#;
        assert_eq!(
            format_stream_json_line(CliHarnessKind::Agy, agy_tool),
            Some("▸ view_file Cargo.toml\n".to_string())
        );
        let agy_text = r#"{"event":"step_update","step_update":{"step_type":"agent_response","state":"ACTIVE","text_delta":"Done!"}}"#;
        assert_eq!(
            format_stream_json_line(CliHarnessKind::Agy, agy_text),
            Some("Done!".to_string())
        );
        let claude_ev = r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"Inspecting"},{"type":"tool_use","name":"Read","input":{"file_path":"src/lib.rs"}},{"type":"text","text":"All good"}]}}"#;
        assert_eq!(
            format_stream_json_line(CliHarnessKind::ClaudeCode, claude_ev),
            Some("[thought] Inspecting\n▸ Read src/lib.rs\nAll good\n".to_string())
        );
        let agy_ndjson = "{\"event\":\"init\"}\n{\"event\":\"step_update\",\"step_update\":{\"step_type\":\"agent_response\",\"text_delta\":\"Hi\"}}\n{\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"response\":\"Final answer\"}}\n";
        assert_eq!(
            extract_cli_output(CliHarnessKind::Agy, agy_ndjson),
            "Final answer"
        );
    }

    #[test]
    fn detect_json_error_is_error_true() {
        let raw = r#"{"type":"result","is_error":true,"result":"Credit balance is too low"}"#;
        assert_eq!(
            detect_json_cli_error(CliHarnessKind::ClaudeCode, raw),
            Some("Credit balance is too low".to_string())
        );
    }

    #[test]
    fn detect_json_error_status_case_insensitive() {
        assert_eq!(
            detect_json_cli_error(
                CliHarnessKind::Agy,
                r#"{"status":"ERROR","message":"quota exceeded"}"#
            ),
            Some("quota exceeded".to_string())
        );
        assert_eq!(
            detect_json_cli_error(
                CliHarnessKind::OpenCode,
                r#"{"status":"Failed","output":"permission denied"}"#
            ),
            Some("permission denied".to_string())
        );
        assert_eq!(
            detect_json_cli_error(
                CliHarnessKind::Omp,
                r#"{"status":"denied","reason":"policy blocked"}"#
            ),
            Some("policy blocked".to_string())
        );
        assert_eq!(
            detect_json_cli_error(CliHarnessKind::Agy, r#"{"status":"ERROR"}"#),
            Some("CLI returned status 'ERROR'".to_string())
        );
    }

    #[test]
    fn detect_json_error_non_empty_error_field_and_ndjson() {
        assert_eq!(
            detect_json_cli_error(
                CliHarnessKind::ClaudeCode,
                r#"{"status":"ok","error":"invalid api key"}"#
            ),
            Some("invalid api key".to_string())
        );
        assert_eq!(
            detect_json_cli_error(
                CliHarnessKind::Omp,
                r#"{"error":{"code":429,"message":"rate limit reached"}}"#
            ),
            Some("rate limit reached".to_string())
        );
        let ndjson = "{\"type\":\"start\"}\n{\"type\":\"error\",\"error\":\"model not found\"}\n";
        assert_eq!(
            detect_json_cli_error(CliHarnessKind::OpenCode, ndjson),
            Some("model not found".to_string())
        );
    }

    #[test]
    fn detect_json_error_ignores_success_and_non_json_harnesses() {
        assert_eq!(
            detect_json_cli_error(
                CliHarnessKind::ClaudeCode,
                r#"{"is_error":false,"status":"ok","error":null,"result":"all good"}"#
            ),
            None
        );
        assert_eq!(
            detect_json_cli_error(
                CliHarnessKind::Agy,
                r#"{"status":"SUCCESS","error":"","response":"done"}"#
            ),
            None
        );
        assert_eq!(
            detect_json_cli_error(
                CliHarnessKind::Codex,
                r#"{"is_error":true,"status":"ERROR","error":"ignored"}"#
            ),
            None
        );
        assert_eq!(
            detect_json_cli_error(
                CliHarnessKind::Dsh,
                r#"{"type":"final","reason":{"kind":"completed"},"text":"done"}"#
            ),
            None
        );
    }

    #[test]
    fn dsh_electron_sets_node_env_and_refuses_gui_without_bin_js() {
        let h_with_bin = test_harness(
            CliHarnessKind::Dsh,
            r"D:\Programs\DeepSeek Harness\DeepSeek Harness.exe",
            vec![r"D:\Programs\DeepSeek Harness\resources\app.asar\dsh\node_modules\@deepseek-ai\dsh\lib\bin.js".to_string()],
        );
        let inv = build_cli_invocation(&h_with_bin, "hi", None, Path::new("."), true)
            .expect("dsh with bin.js should build");
        assert!(inv
            .env
            .iter()
            .any(|(k, v)| k == "ELECTRON_RUN_AS_NODE" && v == "1"));
        assert!(inv
            .env
            .iter()
            .any(|(k, v)| k == "ELECTRON_NO_ATTACH_CONSOLE" && v == "1"));
        assert_eq!(
            inv.args.first().map(String::as_str),
            Some(
                r"D:\Programs\DeepSeek Harness\resources\app.asar\dsh\node_modules\@deepseek-ai\dsh\lib\bin.js"
            )
        );

        let h_gui_missing_asar = test_harness(
            CliHarnessKind::Dsh,
            r"Z:\nonexistent\DeepSeek Harness.exe",
            Vec::new(),
        );
        let err = build_cli_invocation(&h_gui_missing_asar, "hi", None, Path::new("."), true)
            .expect_err("Electron exe without bin.js or app.asar must be rejected");
        assert!(err.contains("refusing to launch Electron GUI executable"));

        let h_native = test_harness(CliHarnessKind::Dsh, "dsh", Vec::new());
        let inv_native = build_cli_invocation(&h_native, "hi", None, Path::new("."), true)
            .expect("native dsh should build");
        assert!(!inv_native
            .env
            .iter()
            .any(|(k, _)| k == "ELECTRON_RUN_AS_NODE"));
        assert_eq!(
            inv_native.args.first().map(String::as_str),
            Some("--profile")
        );
        // Verify read_only=true enforces `--permission-mode read-only` and no duplicate `--json`.
        let perm_idx = inv_native
            .args
            .iter()
            .position(|a| a == "--permission-mode")
            .expect("dsh must pass --permission-mode");
        assert_eq!(
            inv_native.args.get(perm_idx + 1).map(String::as_str),
            Some("read-only")
        );
        assert_eq!(
            inv_native
                .args
                .iter()
                .filter(|a| a.as_str() == "--json")
                .count(),
            1,
            "dsh must not pass duplicate --json flags"
        );

        let inv_rw = build_cli_invocation(&h_native, "hi", None, Path::new("."), false)
            .expect("native dsh rw should build");
        let rw_perm_idx = inv_rw
            .args
            .iter()
            .position(|a| a == "--permission-mode")
            .expect("dsh rw must pass --permission-mode");
        assert_eq!(
            inv_rw.args.get(rw_perm_idx + 1).map(String::as_str),
            Some("danger-full-access")
        );
    }

    #[test]
    fn omp_and_copilot_include_safety_flags() {
        let omp = test_harness(CliHarnessKind::Omp, "omp", Vec::new());
        let inv_omp = build_cli_invocation(&omp, "hi", Some("openai/gpt-5"), Path::new("."), false)
            .expect("omp should build");
        #[cfg(windows)]
        assert!(inv_omp.args.contains(&"--no-pty".to_string()));
        #[cfg(not(windows))]
        assert!(!inv_omp.args.contains(&"--no-pty".to_string()));

        let copilot = test_harness(CliHarnessKind::Copilot, "copilot", Vec::new());
        let inv_copilot =
            build_cli_invocation(&copilot, "hi", Some("gpt-5.1-codex"), Path::new("."), false)
                .expect("copilot should build");
        assert!(inv_copilot.args.contains(&"--no-auto-update".to_string()));
    }

    #[test]
    fn dsh_provider_config_and_credentials_refs_parse_cleanly() {
        let patch_yml = r#"
- id: agent-default-model
  name: "@deepseek-ai/dsh-agent-default-model"
  config:
    provider: opencode-go
    model: deepseek-v4.1-flash
- id: llm-pi-ai
  name: "@deepseek-ai/dsh-llm-pi-ai"
  config:
    providers:
      opencode-go:
        apiKeyEnv: OPENCODE_GO_API_KEY
        baseUrl: "https://example.invalid/v1"
      other:
        apiKeyEnv: OTHER_KEY
"#;
        let parsed = parse_dsh_provider_config_yaml(patch_yml, "opencode-go")
            .expect("should parse opencode-go provider config");
        assert_eq!(parsed.api_key_env.as_deref(), Some("OPENCODE_GO_API_KEY"));
        assert_eq!(
            parsed.base_url.as_deref(),
            Some("https://example.invalid/v1")
        );
        assert!(parse_dsh_provider_config_yaml(patch_yml, "missing").is_none());

        let creds_yml = r#"
version: 1
records:
  deepseek-account-platform/default:
    kind: grant
refs:
  OPENCODE_GO_API_KEY: "test_secret_123"
  ANOTHER_KEY: 'abc'
"#;
        let refs = parse_dsh_credential_refs_yaml(creds_yml);
        assert_eq!(
            refs.get("OPENCODE_GO_API_KEY").map(String::as_str),
            Some("test_secret_123")
        );
        assert_eq!(refs.get("ANOTHER_KEY").map(String::as_str), Some("abc"));

        let generated = build_dsh_patch_yaml("opencode-go", "deepseek-v4.1-flash", &parsed);
        assert!(generated.contains("apiKeyEnv: OPENCODE_GO_API_KEY"));
        assert!(generated.contains("baseUrl: https://example.invalid/v1"));
        assert!(generated.contains("model: deepseek-v4.1-flash"));
        assert!(!generated.contains("test_secret_123"));
    }

    #[test]
    fn detect_blocked_reason_matches_builtin_and_extra_patterns() {
        assert_eq!(
            detect_blocked_reason("Error: Permission Denied writing /etc/hosts", None, &[]),
            Some("Error: Permission Denied writing /etc/hosts".to_string())
        );
        assert_eq!(
            detect_blocked_reason("Step 1 ok\nTool call denied by policy\nDone", None, &[]),
            Some("Tool call denied by policy".to_string())
        );
        assert_eq!(
            detect_blocked_reason("", Some("CLI requires approval before running bash"), &[]),
            Some("CLI requires approval before running bash".to_string())
        );
        assert_eq!(
            detect_blocked_reason("AUTHENTICATION REQUIRED: run login", None, &[]),
            Some("AUTHENTICATION REQUIRED: run login".to_string())
        );
        assert_eq!(
            detect_blocked_reason(
                "Custom gate: awaiting human sign-off",
                None,
                &["awaiting human sign-off".to_string()]
            ),
            Some("Custom gate: awaiting human sign-off".to_string())
        );
        assert_eq!(
            detect_blocked_reason(
                "All 42 unit tests passed successfully.",
                None,
                &["awaiting human sign-off".to_string()]
            ),
            None
        );
    }

    #[test]
    fn build_template_cli_invocation_renders_placeholders_without_dsh_electron() {
        let mut h = test_harness(
            CliHarnessKind::Dsh,
            r"Z:\nonexistent\DeepSeek Harness.exe",
            vec![
                "--cwd".to_string(),
                "{cwd}".to_string(),
                "--model".to_string(),
                "{model}".to_string(),
                "-p".to_string(),
                "{prompt}".to_string(),
            ],
        );
        let inv = build_template_cli_invocation(&h, "fix tests", Some("gpt-5"), Path::new("/repo"))
            .expect("template invocation should not trigger Dsh Electron resolution");
        assert_eq!(inv.program, r"Z:\nonexistent\DeepSeek Harness.exe");
        assert_eq!(
            inv.args,
            vec!["--cwd", "/repo", "--model", "gpt-5", "-p", "fix tests"]
        );
        assert!(inv.stdin_payload.is_none());
        assert!(!inv.env.iter().any(|(k, _)| k == "ELECTRON_RUN_AS_NODE"));

        h.args_template = vec!["run".to_string()];
        h.prompt_via_stdin = true;
        let inv_stdin = build_template_cli_invocation(&h, "via stdin", None, Path::new("/repo"))
            .expect("stdin template invocation should succeed");
        assert_eq!(inv_stdin.args, vec!["run"]);
        assert_eq!(inv_stdin.stdin_payload.as_deref(), Some("via stdin"));
    }

    #[test]
    fn idle_timeout_logic_respects_disabled_activity_reset_and_threshold() {
        // 0 disables idle timeout regardless of elapsed inactivity.
        assert!(!is_idle_timed_out(1_000_000, 0, 0));
        assert!(!is_idle_timed_out(u64::MAX, 0, 0));

        // 180s idle timeout = 180_000ms threshold.
        assert!(!is_idle_timed_out(100_000, 100_000, 180));
        assert!(!is_idle_timed_out(279_999, 100_000, 180));
        assert!(is_idle_timed_out(280_000, 100_000, 180));
        assert!(is_idle_timed_out(500_000, 100_000, 180));

        // Activity resets last_activity_ms, preventing timeout.
        let reset_activity_ms = 270_000;
        assert!(!is_idle_timed_out(280_000, reset_activity_ms, 180));
        assert!(!is_idle_timed_out(449_999, reset_activity_ms, 180));
        assert!(is_idle_timed_out(450_000, reset_activity_ms, 180));
    }

    #[test]
    fn stream_pump_updates_last_activity_ms_only_on_non_empty_chunks() {
        let last_activity_ms = Arc::new(AtomicU64::new(u64::MAX));
        let done = Arc::new(AtomicBool::new(false));
        let overflow = Arc::new(AtomicBool::new(false));
        let buf = Arc::new(Mutex::new(Vec::new()));

        // Empty stream leaves last_activity_ms untouched.
        let empty_handle = spawn_stream_pump(
            io::Cursor::new(Vec::<u8>::new()),
            Arc::clone(&buf),
            Arc::clone(&done),
            Arc::clone(&overflow),
            Arc::clone(&last_activity_ms),
            None,
            None,
        );
        empty_handle.join().unwrap();
        assert_eq!(last_activity_ms.load(Ordering::Acquire), u64::MAX);

        // Non-empty chunk updates last_activity_ms to current monotonic millis.
        let done2 = Arc::new(AtomicBool::new(false));
        let non_empty_handle = spawn_stream_pump(
            io::Cursor::new(b"stream output chunk\n".to_vec()),
            Arc::clone(&buf),
            Arc::clone(&done2),
            Arc::clone(&overflow),
            Arc::clone(&last_activity_ms),
            None,
            None,
        );
        non_empty_handle.join().unwrap();
        assert!(last_activity_ms.load(Ordering::Acquire) < u64::MAX);
    }
}
