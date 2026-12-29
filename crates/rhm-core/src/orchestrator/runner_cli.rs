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
use crate::orchestrator::runs::{ActionCallback, OutputCallback, RunAction, RunStatus};
use crate::shell_tools::{sanitize_output, ProcessTreeJob};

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
    pub on_action: Option<ActionCallback>,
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
    let mut haystacks: Vec<(String, String)> = Vec::with_capacity(2);
    if let Some(err) = error.map(str::trim).filter(|s| !s.is_empty()) {
        haystacks.push((err.to_string(), err.to_ascii_lowercase()));
    }
    let out = raw_output.trim();
    if !out.is_empty() {
        // Tool payloads can echo arbitrary file contents (including source code
        // that mentions approval/permission phrases). Only failed tool error
        // fields are safe to scan; successful tool output is not evidence that
        // the run itself was blocked.
        let filtered = blocked_scan_text(out);
        let filtered = filtered.trim();
        if !filtered.is_empty() {
            haystacks.push((filtered.to_string(), filtered.to_ascii_lowercase()));
        }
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

/// Build the text scanned for soft-deny patterns. Successful `tool_call` /
/// `tool_result` events are dropped entirely; failed tool events contribute
/// only their `error` field (never their result/output payload).
fn blocked_scan_text(raw_output: &str) -> String {
    let mut kept: Vec<String> = Vec::new();
    for line in raw_output.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            kept.push(line.to_string());
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            kept.push(line.to_string());
            continue;
        };
        let is_tool_event = val.get("type").and_then(Value::as_str).is_some_and(|ty| {
            ty.eq_ignore_ascii_case("tool_result") || ty.eq_ignore_ascii_case("tool_call")
        });
        if !is_tool_event {
            kept.push(line.to_string());
            continue;
        }
        let status = val
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let err_val = val.get("error").filter(|v| is_non_empty_error_val(v));
        let is_error_flag = val.get("is_error").and_then(Value::as_bool) == Some(true);
        let is_failed = matches!(status.as_str(), "error" | "failed" | "denied")
            || err_val.is_some()
            || is_error_flag;
        if !is_failed {
            continue;
        }
        let payload = err_val.or_else(|| val.get("content").filter(|v| is_non_empty_error_val(v)));
        match payload {
            Some(Value::String(s)) => kept.push(s.clone()),
            Some(other) => kept.push(other.to_string()),
            None => kept.push(format!("tool status {status}")),
        }
    }
    kept.join("\n")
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

/// Single-pass placeholder substitution so values inside `prompt` (such as
/// `{model}` or `{{cwd}}`) are never re-expanded by subsequent replacements.
fn render_template_arg(
    template: &str,
    prompt: &str,
    model: &str,
    cwd: &str,
    allow_single_brace: bool,
) -> (String, bool) {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    let mut prompt_injected = false;
    let double_tokens: &[(&str, &str, bool)] = &[
        ("{{prompt}}", prompt, true),
        ("{{model}}", model, false),
        ("{{workspace}}", cwd, false),
        ("{{cwd}}", cwd, false),
    ];
    let single_tokens: &[(&str, &str, bool)] = &[
        ("{prompt}", prompt, true),
        ("{model}", model, false),
        ("{workspace}", cwd, false),
        ("{cwd}", cwd, false),
    ];
    while !rest.is_empty() {
        let mut matched = false;
        for &(tok, val, is_prompt) in double_tokens {
            if let Some(after) = rest.strip_prefix(tok) {
                out.push_str(val);
                if is_prompt {
                    prompt_injected = true;
                }
                rest = after;
                matched = true;
                break;
            }
        }
        if matched {
            continue;
        }
        if allow_single_brace {
            for &(tok, val, is_prompt) in single_tokens {
                if let Some(after) = rest.strip_prefix(tok) {
                    out.push_str(val);
                    if is_prompt {
                        prompt_injected = true;
                    }
                    rest = after;
                    matched = true;
                    break;
                }
            }
            if matched {
                continue;
            }
        }
        let ch = rest.chars().next().unwrap();
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    (out, prompt_injected)
}

fn redact_cli_error_snippet(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut redact_next = false;
    for part in text.split_inclusive(|c: char| c.is_whitespace()) {
        let trimmed = part.trim_end();
        let ws = &part[trimmed.len()..];
        if redact_next {
            out.push_str("[REDACTED]");
            out.push_str(ws);
            redact_next = false;
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower == "bearer" || lower == "basic" {
            out.push_str(trimmed);
            out.push_str(ws);
            redact_next = true;
            continue;
        }
        let looks_secret = trimmed.starts_with("sk-")
            || trimmed.starts_with("ghp_")
            || trimmed.starts_with("gho_")
            || trimmed.starts_with("github_pat_")
            || trimmed.starts_with("AIza")
            || trimmed.starts_with("xoxb-")
            || trimmed.starts_with("xoxp-")
            || trimmed.starts_with("rhm_");
        if looks_secret && trimmed.len() >= 12 {
            out.push_str("[REDACTED]");
            out.push_str(ws);
        } else {
            out.push_str(part);
        }
    }
    out
}

fn write_restricted_temp_file(path: &Path, content: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(content)?;
    Ok(())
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
        let (replaced, had_prompt) =
            render_template_arg(template, prompt, model_str, &cwd_str, true);
        if had_prompt {
            prompt_injected = true;
        }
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
            // Headless `-p` mode does not auto-approve unsandboxed shell/write tools
            // (e.g. `run_command`, `write_file`), so grant them explicitly.
            if !read_only {
                args.push("--dangerously-skip-permissions".to_string());
            }
            // Isolated `.rhm-worktrees/...` cwd is outside `agy`'s default workspace
            // roots; add it explicitly so file writes there are permitted.
            args.push("--add-dir".to_string());
            args.push(cwd_str);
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

                let patch_yaml = build_dsh_patch_yaml(provider, model_name, &prov_cfg)?;
                let seq = PATCH_SEQ.fetch_add(1, Ordering::Relaxed);
                let nonce = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                let patch_path = std::env::temp_dir().join(format!(
                    "rhm-dsh-patch-{}-{seq}-{nonce:x}.yml",
                    std::process::id()
                ));
                write_restricted_temp_file(&patch_path, patch_yaml.as_bytes())
                    .map_err(|e| format!("failed to write dsh patch file: {e}"))?;
                args.push("--patch".to_string());
                args.push(patch_path.to_string_lossy().into_owned());
                temp_files.push(patch_path);
            }
            // Launcher flags (`--profile`, `--patch`) must precede app flags (`--json`,
            // `--permission-mode`, etc.), because `dsh` stops parsing launcher options at
            // the first unrecognized flag and forwards the remainder to the profile app.
            args.push("--json".to_string());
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
                let (replaced, had_prompt) =
                    render_template_arg(template, prompt, model_str, &cwd_str, false);
                if had_prompt {
                    prompt_injected = true;
                }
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

fn yaml_quote_scalar(field: &str, value: &str) -> Result<String, String> {
    if value.trim().is_empty() {
        return Err(format!("invalid dsh patch {field}: value cannot be empty"));
    }
    if value
        .chars()
        .any(|c| c.is_control() || c == '\u{2028}' || c == '\u{2029}')
    {
        return Err(format!(
            "invalid dsh patch {field}: control characters and newlines are not allowed"
        ));
    }
    serde_json::to_string(value).map_err(|err| format!("failed to quote dsh patch {field}: {err}"))
}

fn build_dsh_patch_yaml(
    provider: &str,
    model_name: &str,
    cfg: &DshProviderConfig,
) -> Result<String, String> {
    let q_provider = yaml_quote_scalar("provider", provider)?;
    let q_model = yaml_quote_scalar("model", model_name)?;
    let mut provider_block = String::new();
    if cfg.api_key_env.is_none() && cfg.base_url.is_none() {
        provider_block.push_str(&format!("      {q_provider}: {{}}\n"));
    } else {
        provider_block.push_str(&format!("      {q_provider}:\n"));
        if let Some(env_var) = cfg.api_key_env.as_deref() {
            let q_env_var = yaml_quote_scalar("apiKeyEnv", env_var)?;
            provider_block.push_str(&format!("        apiKeyEnv: {q_env_var}\n"));
        }
        if let Some(base_url) = cfg.base_url.as_deref() {
            let q_base_url = yaml_quote_scalar("baseUrl", base_url)?;
            provider_block.push_str(&format!("        baseUrl: {q_base_url}\n"));
        }
    }
    Ok(format!(
        "- id: llm-pi-ai\n  config:\n    providers:\n{provider_block}- id: agent-default-model\n  config:\n    provider: {q_provider}\n    model: {q_model}\n"
    ))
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

    crate::shell_tools::strip_sensitive_child_env(&mut cmd);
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
    let tree_job = ProcessTreeJob::attach(&child);

    if let (Some(payload), Some(mut stdin)) = (inv.stdin_payload, child.stdin.take()) {
        thread::spawn(move || {
            let _ = stdin.write_all(payload.as_bytes());
            let _ = stdin.flush();
        });
    }

    let Some(stdout) = child.stdout.take() else {
        tree_job.terminate(pid, &mut child);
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
        tree_job.terminate(pid, &mut child);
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
        req.on_action.clone(),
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
        None,
    );

    let started = Instant::now();
    let timeout = (req.timeout_sec > 0).then(|| Duration::from_secs(req.timeout_sec));
    let mut poll_us = 500u64;

    let (mut status, exit_code, mut error) = loop {
        if req.cancel.load(Ordering::Acquire) {
            tree_job.terminate(pid, &mut child);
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
                    tree_job.terminate(pid, &mut child);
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
                    tree_job.terminate(pid, &mut child);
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
                tree_job.terminate(pid, &mut child);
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
        if let Some(json_err) = detect_json_cli_error(req.harness.kind, &raw_stdout)
            .or_else(|| detect_json_cli_error(req.harness.kind, &raw_stderr))
        {
            status = RunStatus::Failed;
            error = Some(json_err);
        } else if status == RunStatus::Failed {
            let detail_src = if !raw_stderr.trim().is_empty() {
                raw_stderr.trim()
            } else {
                raw_stdout.trim()
            };
            if !detail_src.is_empty() {
                let tail: String = detail_src
                    .lines()
                    .rev()
                    .take(4)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join(" | ");
                let snippet: String = redact_cli_error_snippet(&tail).chars().take(400).collect();
                if let Some(base) = error.take() {
                    if !base.contains(&snippet) {
                        error = Some(format!("{base}: {snippet}"));
                    } else {
                        error = Some(base);
                    }
                } else {
                    error = Some(snippet);
                }
            }
        }
    }
    // `agy` can soft-deny every tool call yet still exit 0; surface that as a
    // failure instead of a clean empty run. A recovered denial (at least one
    // completed mutation) is intentionally left alone.
    if status == RunStatus::Succeeded {
        if let Some(denial) =
            detect_agy_permission_denial(req.harness.kind, &raw_stdout, &raw_stderr)
        {
            status = RunStatus::Failed;
            error = Some(denial);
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

#[allow(clippy::too_many_arguments)]
fn spawn_stream_pump(
    mut reader: impl Read + Send + 'static,
    buffer: Arc<Mutex<Vec<u8>>>,
    done: Arc<AtomicBool>,
    overflow: Arc<AtomicBool>,
    last_activity_ms: Arc<AtomicU64>,
    on_output: Option<OutputCallback>,
    on_action: Option<ActionCallback>,
    stream_kind: Option<CliHarnessKind>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let json_stream = match (on_output.is_some() || on_action.is_some(), stream_kind) {
            (true, Some(kind)) if is_json_cli_harness(kind) => Some(kind),
            _ => None,
        };
        let mut pending = Vec::new();
        let mut chunk = [0u8; 8192];
        let mut last_ended_with_newline = true;
        let emit_parsed_line = |kind: CliHarnessKind, line: &str, last_nl: &mut bool| {
            let ts = format_wall_clock();
            let (formatted_opt, actions) = parse_stream_json_events(kind, line, &ts);
            if let Some(cb) = &on_action {
                for act in actions {
                    cb(act);
                }
            }
            if let Some(cb) = &on_output {
                if let Some(formatted) = formatted_opt.filter(|s| !s.is_empty()) {
                    let needs_leading_nl = !*last_nl
                        && (formatted.starts_with("▸ ")
                            || formatted.starts_with("✓ ")
                            || formatted.starts_with("✕ ")
                            || formatted.starts_with("[thought]"));
                    if needs_leading_nl {
                        cb(&format!("\n{formatted}"));
                    } else {
                        cb(&formatted);
                    }
                    *last_nl = formatted.ends_with('\n');
                }
            }
        };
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
                    if let Some(kind) = json_stream {
                        pending.extend_from_slice(&slice[..captured]);
                        while let Some(pos) = pending.iter().position(|b| *b == b'\n') {
                            let line_bytes: Vec<u8> = pending.drain(..=pos).collect();
                            let line = String::from_utf8_lossy(&line_bytes);
                            emit_parsed_line(kind, &line, &mut last_ended_with_newline);
                        }
                    } else if let Some(cb) = &on_output {
                        let text = sanitize_output(&String::from_utf8_lossy(&slice[..captured]));
                        if !text.is_empty() {
                            last_ended_with_newline = text.ends_with('\n');
                            cb(&text);
                        }
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        if let Some(kind) = json_stream {
            if !pending.is_empty() {
                let line = String::from_utf8_lossy(&pending);
                emit_parsed_line(kind, &line, &mut last_ended_with_newline);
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

#[cfg(windows)]
pub(crate) fn format_wall_clock() -> String {
    #[repr(C)]
    struct SystemTimeWin {
        w_year: u16,
        w_month: u16,
        w_day_of_week: u16,
        w_day: u16,
        w_hour: u16,
        w_minute: u16,
        w_second: u16,
        w_milliseconds: u16,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetLocalTime(lp_system_time: *mut SystemTimeWin);
    }

    let mut st = std::mem::MaybeUninit::<SystemTimeWin>::zeroed();
    // SAFETY: `GetLocalTime` populates the entire `SYSTEMTIME` struct.
    let st = unsafe {
        GetLocalTime(st.as_mut_ptr());
        st.assume_init()
    };
    format!("{:02}:{:02}:{:02}", st.w_hour, st.w_minute, st.w_second)
}

#[cfg(all(unix, target_pointer_width = "64"))]
pub(crate) fn format_wall_clock() -> String {
    extern "C" {
        fn time(tloc: *mut i64) -> i64;
        fn localtime_r(timep: *const i64, result: *mut u8) -> *mut u8;
        fn strftime(s: *mut u8, max: usize, format: *const u8, tm: *const u8) -> usize;
    }

    let now = unsafe { time(std::ptr::null_mut()) };
    let mut tm_buf = [0_u64; 16];
    let tm_ptr = unsafe { localtime_r(&now, tm_buf.as_mut_ptr().cast::<u8>()) };
    if !tm_ptr.is_null() {
        let mut out = [0_u8; 16];
        let fmt = b"%H:%M:%S\0";
        let len = unsafe { strftime(out.as_mut_ptr(), out.len(), fmt.as_ptr(), tm_ptr) };
        if len == 8 {
            if let Ok(s) = std::str::from_utf8(&out[..len]) {
                return s.to_string();
            }
        }
    }
    format_wall_clock_utc()
}

#[cfg(not(any(windows, all(unix, target_pointer_width = "64"))))]
pub(crate) fn format_wall_clock() -> String {
    format_wall_clock_utc()
}

#[cfg(not(windows))]
fn format_wall_clock_utc() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};

    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let h = (secs / 3600) % 24;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

pub(crate) fn human_subagent_tool_label(tool: &str) -> &str {
    match tool.to_ascii_lowercase().as_str() {
        "read_file" | "view_file" | "read" => "Read file",
        "write_file" | "write_to_file" | "write" => "Write file",
        "edit_file"
        | "replace_file_content"
        | "multi_replace_file_content"
        | "edit"
        | "multiedit" => "Edit file",
        "batch_read" => "Batch read",
        "batch_edit" => "Batch edit",
        "list_dir" | "ls" => "List dir",
        "glob_find" | "find_by_name" | "glob" => "Find files",
        "grep_search" | "grep" => "Search code",
        "bash_exec" | "run_command" | "bash" | "shell" | "execute" => "Run shell",
        "command_status" => "Command status",
        "send_command_input" => "Command input",
        "web_fetch" | "webfetch" | "read_url_content" => "Web fetch",
        "search_web" | "web_search" | "websearch" => "Search web",
        "invoke_subagent" | "agent" | "task" => "Subagent",
        "orchestrator_dispatch" => "Dispatch subagents",
        "orchestrator_jobs" => "Subagent jobs",
        "git_status" => "Git status",
        "git_diff" => "Git diff",
        _ => tool,
    }
}

pub(crate) fn truncate_single_line(s: &str, max_chars: usize) -> String {
    let single: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if single.chars().count() > max_chars {
        format!("{}…", single.chars().take(max_chars).collect::<String>())
    } else {
        single
    }
}

fn format_arg_value(val: &Value, max_chars: usize) -> String {
    match val {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => format!("\"{}\"", truncate_single_line(s, max_chars)),
        Value::Array(arr) => format!("[{} items]", arr.len()),
        Value::Object(map) => format!("{{{} keys}}", map.len()),
    }
}

pub(crate) fn brief_tool_args(val: Option<&Value>) -> String {
    let Some(v) = val else {
        return String::new();
    };
    match v {
        Value::Null => String::new(),
        Value::String(s) => {
            let clean = truncate_single_line(s, 96);
            if clean.is_empty() {
                String::new()
            } else {
                clean
            }
        }
        Value::Object(map) => {
            const KEY_GROUPS: &[(&str, &[&str])] = &[
                (
                    "path",
                    &[
                        "path",
                        "file_path",
                        "filePath",
                        "Path",
                        "FilePath",
                        "AbsolutePath",
                        "TargetFile",
                        "TargetDir",
                        "DirectoryPath",
                        "SearchPath",
                    ],
                ),
                (
                    "command",
                    &["command", "CommandLine", "cmd", "command_line"],
                ),
                ("cwd", &["cwd", "Cwd", "working_dir", "workdir"]),
                ("query", &["query", "Query"]),
                ("pattern", &["pattern", "Pattern", "glob", "regex"]),
                ("url", &["url", "Url", "uri"]),
                ("start_line", &["start_line", "StartLine"]),
                ("end_line", &["end_line", "EndLine"]),
            ];
            let mut parts: Vec<String> = Vec::new();
            for (canonical, aliases) in KEY_GROUPS {
                for alias in *aliases {
                    if let Some(entry) = map.get(*alias) {
                        if entry.is_null() {
                            continue;
                        }
                        if entry.as_str().is_some_and(|s| s.trim().is_empty()) {
                            continue;
                        }
                        parts.push(format!("{canonical}={}", format_arg_value(entry, 64)));
                        break;
                    }
                }
                if parts.len() >= 3 {
                    break;
                }
            }
            if parts.is_empty() {
                for (k, entry) in map {
                    if k.starts_with('_') || entry.is_null() {
                        continue;
                    }
                    if entry.as_str().is_some_and(|s| s.trim().is_empty()) {
                        continue;
                    }
                    parts.push(format!("{k}={}", format_arg_value(entry, 48)));
                    if parts.len() >= 3 {
                        break;
                    }
                }
            }
            truncate_single_line(&parts.join(", "), 180)
        }
        other => truncate_single_line(&other.to_string(), 96),
    }
}

pub(crate) fn summarize_tool_result_text(val: Option<&Value>, is_err: bool) -> String {
    let Some(v) = val else {
        return if is_err {
            "error".to_string()
        } else {
            String::new()
        };
    };
    let extracted = match v {
        Value::Null => String::new(),
        Value::String(s) => s.trim().to_string(),
        Value::Object(map) => {
            let mut found = None;
            for key in ["error", "message", "output", "result", "text", "content"] {
                if let Some(val) = map.get(key) {
                    if let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        found = Some(s.to_string());
                        break;
                    }
                }
            }
            found.unwrap_or_else(|| v.to_string())
        }
        Value::Array(arr) => {
            let joined: Vec<&str> = arr
                .iter()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if joined.is_empty() {
                format!("[{} items]", arr.len())
            } else {
                joined.join(" ")
            }
        }
        other => other.to_string(),
    };
    let clean = truncate_single_line(&extracted, 120);
    if clean.is_empty() && is_err {
        "error".to_string()
    } else {
        clean
    }
}

fn format_full_detail_value(val: Option<&Value>) -> String {
    const MAX_DETAIL_CHARS: usize = 16_384;
    let Some(v) = val else {
        return String::new();
    };
    let raw = match v {
        Value::Null => return String::new(),
        Value::Object(map) if map.is_empty() => return String::new(),
        Value::String(s) => s.trim().to_string(),
        other => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
    };
    if raw.is_empty() {
        return String::new();
    }
    if raw.chars().count() > MAX_DETAIL_CHARS {
        let prefix: String = raw.chars().take(MAX_DETAIL_CHARS).collect();
        format!("{prefix}\n[...truncated]")
    } else {
        raw
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolEventState {
    Running,
    Done,
    Error,
}

fn format_tool_event_line(
    ts: &str,
    state: ToolEventState,
    tool_name: &str,
    args_summary: &str,
    result_summary: &str,
    duration_ms: Option<u64>,
) -> String {
    let label = human_subagent_tool_label(tool_name);
    let (prefix, level) = match state {
        ToolEventState::Running => ("▸", "RUN"),
        ToolEventState::Done => ("✓", "TOOL"),
        ToolEventState::Error => ("✕", "ERR"),
    };
    let mut line = format!("{prefix} {ts} [{level}] {label}");
    if !args_summary.is_empty() {
        line.push_str(" · ");
        line.push_str(args_summary);
    }
    if let Some(ms) = duration_ms {
        line.push_str(&format!(" [{ms}ms]"));
    }
    if !result_summary.is_empty() {
        line.push_str(" → ");
        line.push_str(result_summary);
    }
    line.push('\n');
    line
}

#[allow(clippy::too_many_arguments)]
fn build_run_action(
    key: String,
    ts: &str,
    state: ToolEventState,
    tool_name: &str,
    args_val: Option<&Value>,
    result_val: Option<&Value>,
    duration_ms: Option<u64>,
) -> (String, RunAction) {
    let args_summary = brief_tool_args(args_val);
    let result_summary = match state {
        ToolEventState::Running => String::new(),
        ToolEventState::Done => summarize_tool_result_text(result_val, false),
        ToolEventState::Error => summarize_tool_result_text(result_val, true),
    };
    let line = format_tool_event_line(
        ts,
        state,
        tool_name,
        &args_summary,
        &result_summary,
        duration_ms,
    );
    let level = match state {
        ToolEventState::Running => "RUN",
        ToolEventState::Done => "TOOL",
        ToolEventState::Error => "ERR",
    };
    let action = RunAction {
        key,
        timestamp: ts.to_string(),
        level: level.to_string(),
        tool_name: tool_name.to_string(),
        tool_label: human_subagent_tool_label(tool_name).to_string(),
        args_summary,
        args_full: format_full_detail_value(args_val),
        result_summary,
        result_full: if state == ToolEventState::Running {
            String::new()
        } else {
            format_full_detail_value(result_val)
        },
        duration_ms,
        running: state == ToolEventState::Running,
    };
    (line, action)
}

fn is_non_empty_error_val(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(false) => false,
        Value::String(s) => !s.trim().is_empty(),
        Value::Object(m) => !m.is_empty(),
        Value::Array(a) => !a.is_empty(),
        _ => true,
    }
}

fn parse_stream_json_events(
    kind: CliHarnessKind,
    line: &str,
    ts: &str,
) -> (Option<String>, Vec<RunAction>) {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return (None, Vec::new());
    }
    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
        return (None, Vec::new());
    };

    let mut actions = Vec::new();
    let formatted = match kind {
        CliHarnessKind::Agy => {
            if val.get("event").and_then(Value::as_str) == Some("step_update") {
                let Some(su) = val.get("step_update") else {
                    return (None, actions);
                };
                let step_type = su
                    .get("step_type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let state_str = su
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
                        .filter(|s| !s.is_empty());
                    return (txt.map(|t| format!("[thought] {t}\n")), actions);
                }

                if step_type.contains("tool")
                    || step_type.contains("command")
                    || su.get("tool_name").is_some()
                    || su.get("tool").is_some()
                    || su.get("tool_info").is_some()
                {
                    let explicit_name = su
                        .get("tool_name")
                        .or_else(|| su.pointer("/tool_info/name"))
                        .or_else(|| su.get("tool"))
                        .or_else(|| su.get("name"))
                        .and_then(Value::as_str);
                    if state_str == "DONE" && explicit_name.is_none() {
                        return (None, actions);
                    }
                    let tool_name = explicit_name.unwrap_or(if step_type.is_empty() {
                        "tool"
                    } else {
                        step_type.as_str()
                    });
                    let params = su
                        .pointer("/tool_info/parameters")
                        .or_else(|| su.get("args"))
                        .or_else(|| su.get("input"))
                        .or_else(|| su.get("command_line"));
                    let err_val = su
                        .pointer("/tool_info/error")
                        .or_else(|| su.get("error"))
                        .filter(|v| is_non_empty_error_val(v));
                    let out_val = su
                        .pointer("/tool_info/output")
                        .or_else(|| su.pointer("/tool_info/result"))
                        .or_else(|| su.get("output"))
                        .or_else(|| su.get("result"));
                    let duration_ms = su
                        .get("duration_seconds")
                        .and_then(Value::as_f64)
                        .map(|s| (s * 1000.0).round().max(0.0) as u64)
                        .or_else(|| su.get("duration_ms").and_then(Value::as_u64));
                    let event_state = if state_str == "ERROR"
                        || state_str == "FAILED"
                        || state_str == "DENIED"
                        || err_val.is_some()
                    {
                        ToolEventState::Error
                    } else if state_str == "DONE"
                        || state_str == "COMPLETED"
                        || state_str == "SUCCESS"
                    {
                        ToolEventState::Done
                    } else {
                        ToolEventState::Running
                    };
                    let res_val = match event_state {
                        ToolEventState::Error => err_val.or(out_val),
                        ToolEventState::Done => out_val,
                        ToolEventState::Running => None,
                    };
                    let key = su
                        .get("step_index")
                        .and_then(Value::as_u64)
                        .map(|idx| format!("step:{idx}"))
                        .unwrap_or_default();
                    let (line_text, action) = build_run_action(
                        key,
                        ts,
                        event_state,
                        tool_name,
                        params,
                        res_val,
                        duration_ms,
                    );
                    actions.push(action);
                    return (Some(line_text), actions);
                }

                if step_type == "agent_response" {
                    if let Some(delta) = su.get("text_delta").and_then(Value::as_str) {
                        if !delta.is_empty() {
                            return (Some(delta.to_string()), actions);
                        }
                    }
                }
            }
            None
        }
        CliHarnessKind::ClaudeCode => {
            let ev_type = val.get("type").and_then(Value::as_str);
            if matches!(ev_type, Some("assistant") | Some("user")) {
                let Some(items) = val.pointer("/message/content").and_then(Value::as_array) else {
                    return (None, actions);
                };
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
                            let key = item
                                .get("id")
                                .and_then(Value::as_str)
                                .map(|id| format!("call:{id}"))
                                .unwrap_or_default();
                            let (line_text, action) = build_run_action(
                                key,
                                ts,
                                ToolEventState::Running,
                                name,
                                item.get("input"),
                                None,
                                None,
                            );
                            actions.push(action);
                            out.push_str(&line_text);
                        }
                        Some("tool_result") => {
                            let is_err = item
                                .get("is_error")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let name = item.get("name").and_then(Value::as_str).unwrap_or("tool");
                            let key = item
                                .get("tool_use_id")
                                .and_then(Value::as_str)
                                .map(|id| format!("call:{id}"))
                                .unwrap_or_default();
                            let state = if is_err {
                                ToolEventState::Error
                            } else {
                                ToolEventState::Done
                            };
                            let (line_text, action) = build_run_action(
                                key,
                                ts,
                                state,
                                name,
                                None,
                                item.get("content"),
                                None,
                            );
                            actions.push(action);
                            out.push_str(&line_text);
                        }
                        Some("text") if ev_type == Some("assistant") => {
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
                    Some(out)
                } else {
                    None
                }
            } else {
                None
            }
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
                        .filter(|s| !s.is_empty());
                    t.map(|s| format!("[thought] {s}\n"))
                }
                "tool" | "tool_use" => {
                    let name = part
                        .and_then(|p| p.get("tool").or_else(|| p.get("name")))
                        .or_else(|| val.get("tool"))
                        .and_then(Value::as_str)
                        .unwrap_or("tool");
                    let params = part
                        .and_then(|p| p.pointer("/state/input").or_else(|| p.get("input")))
                        .or_else(|| val.get("input"));
                    let state_str = part
                        .and_then(|p| p.pointer("/state/status"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    let err_val = part
                        .and_then(|p| p.pointer("/state/error"))
                        .filter(|v| is_non_empty_error_val(v));
                    let out_val = part.and_then(|p| p.pointer("/state/output"));
                    let duration_ms = part.and_then(|p| {
                        let start = p.pointer("/state/time/start").and_then(Value::as_u64)?;
                        let end = p.pointer("/state/time/end").and_then(Value::as_u64)?;
                        end.checked_sub(start)
                    });
                    let event_state =
                        if state_str == "error" || state_str == "failed" || err_val.is_some() {
                            ToolEventState::Error
                        } else if state_str == "completed"
                            || state_str == "success"
                            || state_str == "done"
                        {
                            ToolEventState::Done
                        } else {
                            ToolEventState::Running
                        };
                    let res_val = match event_state {
                        ToolEventState::Error => err_val.or(out_val),
                        ToolEventState::Done => out_val,
                        ToolEventState::Running => None,
                    };
                    let key = part
                        .and_then(|p| p.get("callID").or_else(|| p.get("id")))
                        .and_then(Value::as_str)
                        .map(|id| format!("call:{id}"))
                        .unwrap_or_default();
                    let (line_text, action) =
                        build_run_action(key, ts, event_state, name, params, res_val, duration_ms);
                    actions.push(action);
                    Some(line_text)
                }
                "text" => {
                    let t = part
                        .and_then(|p| p.get("text"))
                        .or_else(|| val.get("text"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    t.map(|s| {
                        if s.ends_with('\n') {
                            s.to_string()
                        } else {
                            format!("{s}\n")
                        }
                    })
                }
                _ => None,
            }
        }
        CliHarnessKind::Omp => match val.get("type").and_then(Value::as_str) {
            Some("message_update") => {
                let Some(ev) = val.get("assistantMessageEvent") else {
                    return (None, actions);
                };
                match ev.get("type").and_then(Value::as_str) {
                    Some("thinking_delta") => ev
                        .get("delta")
                        .and_then(Value::as_str)
                        .filter(|d| !d.is_empty())
                        .map(|d| format!("[thought] {d}")),
                    Some("toolcall_start") => {
                        let name = ev
                            .get("toolName")
                            .or_else(|| ev.pointer("/partial/name"))
                            .and_then(Value::as_str)
                            .unwrap_or("tool");
                        let key = ev
                            .get("toolCallId")
                            .or_else(|| ev.pointer("/partial/id"))
                            .and_then(Value::as_str)
                            .map(|id| format!("call:{id}"))
                            .unwrap_or_default();
                        let (line_text, action) = build_run_action(
                            key,
                            ts,
                            ToolEventState::Running,
                            name,
                            ev.pointer("/partial/arguments"),
                            None,
                            None,
                        );
                        actions.push(action);
                        Some(line_text)
                    }
                    Some("text_delta") => ev
                        .get("delta")
                        .and_then(Value::as_str)
                        .filter(|d| !d.is_empty())
                        .map(str::to_string),
                    _ => None,
                }
            }
            Some("tool_execution_start") => {
                let name = val
                    .get("toolName")
                    .or_else(|| val.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                let key = val
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .map(|id| format!("call:{id}"))
                    .unwrap_or_default();
                let (line_text, action) = build_run_action(
                    key,
                    ts,
                    ToolEventState::Running,
                    name,
                    val.get("args"),
                    None,
                    None,
                );
                actions.push(action);
                Some(line_text)
            }
            Some("tool_execution_end") => {
                let name = val
                    .get("toolName")
                    .or_else(|| val.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                let is_err = val.get("isError").and_then(Value::as_bool).unwrap_or(false);
                let key = val
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .map(|id| format!("call:{id}"))
                    .unwrap_or_default();
                let state = if is_err {
                    ToolEventState::Error
                } else {
                    ToolEventState::Done
                };
                let (line_text, action) = build_run_action(
                    key,
                    ts,
                    state,
                    name,
                    None,
                    val.get("result"),
                    val.get("durationMs").and_then(Value::as_u64),
                );
                actions.push(action);
                Some(line_text)
            }
            _ => None,
        },
        CliHarnessKind::Dsh => match val.get("type").and_then(Value::as_str) {
            Some("thinking") => val
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|t| format!("[thought] {t}\n")),
            Some("tool_call") => {
                let name = val
                    .get("tool")
                    .or_else(|| val.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                let key = extract_call_key(&val);
                let (line_text, action) = build_run_action(
                    key,
                    ts,
                    ToolEventState::Running,
                    name,
                    val.get("input").or_else(|| val.get("args")),
                    None,
                    None,
                );
                actions.push(action);
                Some(line_text)
            }
            Some("tool_result") => {
                let status = val
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let err_val = val.get("error").filter(|v| is_non_empty_error_val(v));
                let is_err = status == "error"
                    || status == "failed"
                    || status == "denied"
                    || err_val.is_some();
                let raw_res = err_val
                    .or_else(|| val.get("result"))
                    .or_else(|| val.get("output"));
                let name = val
                    .get("tool")
                    .or_else(|| val.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                let key = extract_call_key(&val);
                let duration_ms = val.get("duration_ms").and_then(Value::as_u64).or_else(|| {
                    val.get("duration_seconds")
                        .and_then(Value::as_f64)
                        .map(|s| (s * 1000.0).round().max(0.0) as u64)
                });
                let state = if is_err {
                    ToolEventState::Error
                } else {
                    ToolEventState::Done
                };
                let (line_text, action) =
                    build_run_action(key, ts, state, name, None, raw_res, duration_ms);
                actions.push(action);
                Some(line_text)
            }
            Some("text") => val
                .get("text")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|t| {
                    if t.ends_with('\n') {
                        t.to_string()
                    } else {
                        format!("{t}\n")
                    }
                }),
            _ => None,
        },
        _ => None,
    };

    (formatted, actions)
}

/// Format a single NDJSON stdout line from a streaming JSON CLI harness
/// (`agy`, `claude`, `opencode`, `omp`, `dsh`) into human-readable live progress
/// (`[thought] ...`, `▸ HH:MM:SS [RUN] ...`, `✓ HH:MM:SS [TOOL] ...`, `✕ HH:MM:SS [ERR] ...`,
/// or streamed assistant text).
fn format_stream_json_line(kind: CliHarnessKind, line: &str) -> Option<String> {
    let ts = format_wall_clock();
    format_stream_json_line_with_ts(kind, line, &ts)
}

fn format_stream_json_line_with_ts(kind: CliHarnessKind, line: &str, ts: &str) -> Option<String> {
    parse_stream_json_events(kind, line, ts).0
}

/// Common field names carrying a tool-call correlation ID across harnesses
/// (notably dsh's camelCase `callId`). Both string and integer IDs are accepted.
const CALL_KEY_FIELDS: &[&str] = &[
    "call_id",
    "callId",
    "tool_call_id",
    "toolCallId",
    "tool_use_id",
    "id",
];

fn call_key_id_value(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn extract_call_key(val: &Value) -> String {
    CALL_KEY_FIELDS
        .iter()
        .find_map(|field| val.get(*field).and_then(call_key_id_value))
        .map(|id| format!("call:{id}"))
        .unwrap_or_default()
}

/// True when the event is a successful terminal event for a streaming CLI run.
fn is_terminal_success_event(val: &Value) -> bool {
    let ty = val.get("type").and_then(Value::as_str).unwrap_or("");
    if ty.eq_ignore_ascii_case("final")
        && val
            .pointer("/reason/kind")
            .and_then(Value::as_str)
            .is_some_and(|kind| kind.eq_ignore_ascii_case("completed"))
    {
        return true;
    }
    if val
        .get("event")
        .and_then(Value::as_str)
        .is_some_and(|event| event.eq_ignore_ascii_case("result"))
        && val
            .pointer("/result/status")
            .and_then(Value::as_str)
            .is_some_and(|status| status.eq_ignore_ascii_case("SUCCESS"))
    {
        return true;
    }
    ty.eq_ignore_ascii_case("result")
        && val.get("is_error").and_then(Value::as_bool) == Some(false)
        && json_value_error(val).is_none()
}

fn is_intermediate_tool_event(val: &Value) -> bool {
    val.get("type").and_then(Value::as_str).is_some_and(|ty| {
        ty.eq_ignore_ascii_case("tool_result") || ty.eq_ignore_ascii_case("tool_call")
    })
}

/// `agy` stream-json reports denied tool calls as per-step errors (usually in
/// `step_update.tool_info.error`, e.g. `permission check failed ... user denied
/// permission`) while still exiting with code 0. Detect the case where every
/// attempted tool mutation was denied so callers never mistake it for a clean
/// empty run. A run where at least one mutating tool completed is left alone.
fn detect_agy_permission_denial(
    kind: CliHarnessKind,
    raw_stdout: &str,
    raw_stderr: &str,
) -> Option<String> {
    if kind != CliHarnessKind::Agy {
        return None;
    }

    let mut denials: Vec<String> = Vec::new();
    let mut completed_mutations = 0usize;

    for line in raw_stdout.lines().chain(raw_stderr.lines()) {
        let line = line.trim();
        if !line.starts_with('{') {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(su) = val.get("step_update") else {
            continue;
        };
        let state = su
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_uppercase();
        let tool_name = su
            .get("tool_name")
            .or_else(|| su.pointer("/tool_info/name"))
            .or_else(|| su.get("tool"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let error_text = agy_step_error_text(su);
        let denied = state == "DENIED" || is_permission_denial_text(&error_text);
        if denied {
            let detail = if error_text.is_empty() {
                "tool call denied by permission layer".to_string()
            } else {
                error_text
            };
            denials.push(format!(
                "{}: {detail}",
                if tool_name.is_empty() {
                    "tool"
                } else {
                    tool_name
                }
            ));
        } else if matches!(state.as_str(), "DONE" | "COMPLETED" | "SUCCESS")
            && is_mutating_cli_tool(tool_name)
        {
            completed_mutations += 1;
        }
    }

    // Fallback for stderr-only denials (no parsable tool step events).
    if denials.is_empty() {
        if let Some(line) = raw_stderr
            .lines()
            .find(|line| is_permission_denial_text(line))
            .filter(|_| completed_mutations == 0)
        {
            denials.push(line.trim().to_string());
        }
    }

    if denials.is_empty() || completed_mutations > 0 {
        return None;
    }
    Some(format!(
        "agy denied all tool mutations (headless run exited 0): {}",
        denials[0]
    ))
}

fn agy_step_error_text(su: &Value) -> String {
    for pointer in [
        "/tool_info/error",
        "/tool_info/output",
        "/tool_info/result",
        "/error",
        "/output",
        "/result",
    ] {
        let Some(val) = su.pointer(pointer) else {
            continue;
        };
        let text = match val {
            Value::String(s) => s.trim().to_string(),
            Value::Object(_) => val
                .get("message")
                .or_else(|| val.get("error"))
                .or_else(|| val.get("detail"))
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_string(),
            _ => String::new(),
        };
        if !text.is_empty() {
            return text;
        }
    }
    String::new()
}

fn is_permission_denial_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("permission check failed") || lower.contains("user denied permission")
}

fn is_mutating_cli_tool(tool: &str) -> bool {
    matches!(
        human_subagent_tool_label(tool),
        "Run shell" | "Write file" | "Edit file" | "Batch edit" | "Command input"
    )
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
        if is_terminal_success_event(&val) {
            return None;
        }
        return json_value_error(&val);
    }
    // Fallback for newline-delimited JSON streams (e.g. dsh / OpenCode / Omp):
    // scan from the last line backwards, but a successful terminal event wins
    // over intermediate tool errors the agent recovered from.
    for line in trimmed.lines().rev() {
        let line = line.trim();
        if !line.starts_with('{') {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(line) {
            if is_terminal_success_event(&val) {
                return None;
            }
            if is_intermediate_tool_event(&val) {
                continue;
            }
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
            format_stream_json_line_with_ts(CliHarnessKind::Agy, agy_thought, "01:02:03"),
            Some("[thought] Checking config\n".to_string())
        );

        let agy_tool_active = r#"{"event":"step_update","step_update":{"step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"read_file","tool_info":{"name":"read_file","parameters":{"EndLine":1,"Path":"D:\\repo\\Cargo.toml","StartLine":1}}}}"#;
        assert_eq!(
            format_stream_json_line_with_ts(CliHarnessKind::Agy, agy_tool_active, "01:02:03"),
            Some("▸ 01:02:03 [RUN] Read file · path=\"D:\\repo\\Cargo.toml\", start_line=1, end_line=1\n".to_string())
        );

        let agy_tool_done = r#"{"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"tool","tool_name":"read_file","duration_seconds":0.263224,"tool_info":{"name":"read_file","parameters":{"EndLine":1,"Path":"D:\\repo\\Cargo.toml","StartLine":1},"output":"48 lines, 1456 bytes"}}}"#;
        assert_eq!(
            format_stream_json_line_with_ts(CliHarnessKind::Agy, agy_tool_done, "01:02:04"),
            Some("✓ 01:02:04 [TOOL] Read file · path=\"D:\\repo\\Cargo.toml\", start_line=1, end_line=1 [263ms] → 48 lines, 1456 bytes\n".to_string())
        );

        let agy_tool_err = r#"{"event":"step_update","step_update":{"step_index":3,"state":"ERROR","step_type":"tool","tool_name":"run_command","duration_seconds":0.12,"tool_info":{"name":"run_command","parameters":{"CommandLine":"cargo test","Cwd":"D:\\repo"},"error":"exit code 1"}}}"#;
        assert_eq!(
            format_stream_json_line_with_ts(CliHarnessKind::Agy, agy_tool_err, "01:02:05"),
            Some("✕ 01:02:05 [ERR] Run shell · command=\"cargo test\", cwd=\"D:\\repo\" [120ms] → exit code 1\n".to_string())
        );

        let agy_text = r#"{"event":"step_update","step_update":{"step_type":"agent_response","state":"ACTIVE","text_delta":"Done!"}}"#;
        assert_eq!(
            format_stream_json_line_with_ts(CliHarnessKind::Agy, agy_text, "01:02:05"),
            Some("Done!".to_string())
        );

        let claude_ev = r#"{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"Inspecting"},{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"src/lib.rs"}},{"type":"text","text":"All good"}]}}"#;
        assert_eq!(
            format_stream_json_line_with_ts(CliHarnessKind::ClaudeCode, claude_ev, "01:02:06"),
            Some("[thought] Inspecting\n▸ 01:02:06 [RUN] Read file · path=\"src/lib.rs\"\nAll good\n".to_string())
        );

        let opencode_ev = r#"{"type":"tool_use","part":{"type":"tool","callID":"c1","tool":"read","state":{"status":"completed","input":{"filePath":"Cargo.toml"},"output":"ok","time":{"start":1000,"end":1045}}}}"#;
        assert_eq!(
            format_stream_json_line_with_ts(CliHarnessKind::OpenCode, opencode_ev, "01:02:07"),
            Some("✓ 01:02:07 [TOOL] Read file · path=\"Cargo.toml\" [45ms] → ok\n".to_string())
        );

        let dsh_call = r#"{"type":"tool_call","call_id":"d1","tool":"grep_search","input":{"query":"RunAction"}}"#;
        assert_eq!(
            format_stream_json_line_with_ts(CliHarnessKind::Dsh, dsh_call, "01:02:08"),
            Some("▸ 01:02:08 [RUN] Search code · query=\"RunAction\"\n".to_string())
        );
        let dsh_res = r#"{"type":"tool_result","call_id":"d1","tool":"grep_search","status":"ok","output":"3 matches"}"#;
        assert_eq!(
            format_stream_json_line_with_ts(CliHarnessKind::Dsh, dsh_res, "01:02:09"),
            Some("✓ 01:02:09 [TOOL] Search code → 3 matches\n".to_string())
        );

        let wall_formatted = format_stream_json_line(CliHarnessKind::Agy, agy_tool_done)
            .expect("live wall clock line");
        assert!(wall_formatted.starts_with("✓ "));
        assert!(wall_formatted.contains(" [TOOL] Read file · "));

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
    fn agy_passes_dangerous_skip_permissions_and_workspace_dir() {
        let agy = test_harness(CliHarnessKind::Agy, "agy", Vec::new());
        let cwd = Path::new("/repo/.rhm-worktrees/task-1");
        let inv = build_cli_invocation(&agy, "hello", Some("gemini-2.5"), cwd, false)
            .expect("agy should build");

        assert!(inv
            .args
            .contains(&"--dangerously-skip-permissions".to_string()));
        let add_dir_idx = inv
            .args
            .iter()
            .position(|a| a == "--add-dir")
            .expect("agy must pass --add-dir");
        assert_eq!(
            inv.args.get(add_dir_idx + 1).map(String::as_str),
            Some("/repo/.rhm-worktrees/task-1")
        );
        assert_eq!(
            inv.args,
            vec![
                "-p",
                "hello",
                "--model",
                "gemini-2.5",
                "--mode",
                "auto",
                "--dangerously-skip-permissions",
                "--add-dir",
                "/repo/.rhm-worktrees/task-1",
                "--output-format",
                "stream-json"
            ]
        );

        // `agy` rejects read_only, but the skip flag must never be added there.
        let inv_ro = build_cli_invocation(&agy, "hello", None, cwd, true)
            .expect("agy read-only invocation should still build");
        assert!(!inv_ro
            .args
            .contains(&"--dangerously-skip-permissions".to_string()));
        assert!(inv_ro.args.contains(&"--add-dir".to_string()));
    }

    #[test]
    fn agy_permission_denial_on_clean_exit_is_surfaced() {
        let denied = r#"{"event":"step_update","step_update":{"step_index":1,"step_type":"tool","tool_name":"run_command","state":"ERROR","tool_info":{"name":"run_command","error":"permission check failed for tool run_command: user denied permission"}}}"#;
        let succeeded = r#"{"event":"step_update","step_update":{"step_index":2,"step_type":"tool","tool_name":"write_file","state":"DONE","tool_info":{"name":"write_file","output":"wrote 3 lines"}}}"#;

        let hint = detect_agy_permission_denial(CliHarnessKind::Agy, denied, "")
            .expect("all-denied agy run must be surfaced");
        assert!(hint.contains("permission check failed"));
        assert!(hint.contains("run_command"));

        assert_eq!(
            detect_agy_permission_denial(CliHarnessKind::Agy, succeeded, ""),
            None,
            "successful mutation must remain a clean run"
        );
        assert_eq!(
            detect_agy_permission_denial(
                CliHarnessKind::Agy,
                &format!("{denied}\n{succeeded}"),
                ""
            ),
            None,
            "a completed mutation after a denial means work still landed"
        );
        assert!(
            detect_agy_permission_denial(
                CliHarnessKind::Agy,
                "",
                "permission check failed: user denied permission"
            )
            .is_some(),
            "stderr-only denial must also be surfaced"
        );
        assert_eq!(
            detect_agy_permission_denial(CliHarnessKind::ClaudeCode, denied, ""),
            None,
            "only agy uses this soft-denial format"
        );
    }

    #[test]
    fn dsh_call_id_events_share_key_and_collapse_run_row() {
        use crate::orchestrator::config::AgentRole;
        use crate::orchestrator::runs::RunManager;

        assert_eq!(
            extract_call_key(&serde_json::json!({"callId": 42})),
            "call:42"
        );
        assert_eq!(
            extract_call_key(&serde_json::json!({"tool_call_id": "tc-1"})),
            "call:tc-1"
        );

        let call = r#"{"type":"tool_call","callId":"call_e8467391dafa49508ef5140e","tool":"read_file","input":{"path":"src/lib.rs"}}"#;
        let result = r#"{"type":"tool_result","callId":"call_e8467391dafa49508ef5140e","status":"completed","result":"fn main() {}"}"#;
        let (_, call_actions) = parse_stream_json_events(CliHarnessKind::Dsh, call, "01:02:08");
        let (_, result_actions) = parse_stream_json_events(CliHarnessKind::Dsh, result, "01:02:09");
        assert_eq!(call_actions.len(), 1);
        assert_eq!(result_actions.len(), 1);
        assert_eq!(call_actions[0].key, result_actions[0].key);
        assert_eq!(call_actions[0].key, "call:call_e8467391dafa49508ef5140e");
        assert_eq!(call_actions[0].tool_label, "Read file");
        // dsh omits the tool name on tool_result, so the completion row is generic.
        assert_eq!(result_actions[0].tool_name, "tool");

        let mgr = RunManager::new(1);
        let entry = mgr
            .register_run(
                None,
                "dsh".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Coding,
                "read a file",
            )
            .expect("register dsh run");
        mgr.record_action(&entry, call_actions.into_iter().next().unwrap());
        mgr.record_action(&entry, result_actions.into_iter().next().unwrap());

        let actions = entry.read_actions();
        assert_eq!(actions.len(), 1, "RUN and TOOL rows must collapse in place");
        assert!(!actions[0].running);
        assert_eq!(actions[0].level, "TOOL");
        assert_eq!(actions[0].tool_name, "read_file");
        assert_eq!(actions[0].tool_label, "Read file");
        assert_eq!(actions[0].result_summary, "fn main() {}");
    }

    #[test]
    fn dsh_intermediate_tool_error_does_not_fail_completed_stream() {
        let ndjson = concat!(
            "{\"type\":\"tool_result\",\"callId\":\"call_1\",\"status\":\"completed\",\"error\":{\"code\":\"SEARCH_FAILED\",\"name\":\"SearchError\"}}\n",
            "{\"type\":\"final\",\"reason\":{\"kind\":\"completed\"},\"text\":\"done\"}\n",
        );
        assert_eq!(detect_json_cli_error(CliHarnessKind::Dsh, ndjson), None);
    }

    #[test]
    fn dsh_file_read_permission_text_does_not_fail_or_block() {
        let raw = r#"{"type":"tool_result","callId":"call_1","status":"completed","result":"fn check() { panic!(\"permission check failed\"); }"}
{"type":"final","reason":{"kind":"completed"},"text":"done"}"#;
        assert_eq!(detect_json_cli_error(CliHarnessKind::Dsh, raw), None);
        assert_eq!(detect_blocked_reason(raw, None, &[]), None);
        assert_eq!(
            detect_blocked_reason(raw, None, &["permission check failed".to_string()]),
            None,
            "tool result payload text must not be scanned for blocked patterns"
        );
        // A genuine failed tool error field is still inspected.
        let failed_tool = r#"{"type":"tool_result","callId":"call_1","status":"error","error":"permission check failed"}
{"type":"final","reason":{"kind":"completed"},"text":"done"}"#;
        assert_eq!(
            detect_blocked_reason(failed_tool, None, &["permission check failed".to_string()]),
            Some("permission check failed".to_string())
        );
        // `is_error: true` marks a failed tool event even without an error
        // status; fall back to `content` when no `error` field is present.
        let is_error_tool = r#"{"type":"tool_result","callId":"call_1","is_error":true,"content":"permission check failed"}
{"type":"final","reason":{"kind":"completed"},"text":"done"}"#;
        assert_eq!(
            detect_blocked_reason(
                is_error_tool,
                None,
                &["permission check failed".to_string()]
            ),
            Some("permission check failed".to_string())
        );
    }

    #[test]
    fn agy_recovered_permission_denial_does_not_fail_successful_run() {
        let recovered = concat!(
            "{\"event\":\"step_update\",\"step_update\":{\"step_type\":\"tool\",\"tool_name\":\"run_command\",\"state\":\"ERROR\",\"tool_info\":{\"error\":\"permission check failed\"}}}\n",
            "{\"event\":\"step_update\",\"step_update\":{\"step_type\":\"tool\",\"tool_name\":\"write_file\",\"state\":\"DONE\",\"tool_info\":{\"output\":\"wrote 3 lines\"}}}\n",
            "{\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"response\":\"done\"}}\n",
        );
        assert_eq!(
            detect_json_cli_error(CliHarnessKind::Agy, recovered),
            None,
            "terminal success must win in the JSON error detector"
        );
        assert_eq!(
            detect_agy_permission_denial(CliHarnessKind::Agy, recovered, ""),
            None,
            "a completed mutation means the denial was recovered from"
        );

        let all_denied = concat!(
            "{\"event\":\"step_update\",\"step_update\":{\"step_type\":\"tool\",\"tool_name\":\"run_command\",\"state\":\"ERROR\",\"tool_info\":{\"error\":\"permission check failed: user denied permission\"}}}\n",
            "{\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"response\":\"done\"}}\n",
        );
        assert_eq!(
            detect_json_cli_error(CliHarnessKind::Agy, all_denied),
            None,
            "agy soft denials are only surfaced by detect_agy_permission_denial"
        );
        let denial = detect_agy_permission_denial(CliHarnessKind::Agy, all_denied, "")
            .expect("all-denied agy run must still be surfaced");
        assert!(denial.contains("permission check failed"));
        assert!(denial.contains("run_command"));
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

        // Launcher flags (`--profile`, `--patch`) must precede app flags (`--json`, `--permission-mode`, ...).
        let inv_with_model = build_cli_invocation(
            &h_native,
            "hi",
            Some("deepseek/deepseek-chat"),
            Path::new("."),
            true,
        )
        .expect("native dsh with model should build");
        let _cleanup = TempFilesGuard(inv_with_model.temp_files.clone());
        let patch_idx = inv_with_model
            .args
            .iter()
            .position(|a| a == "--patch")
            .expect("dsh with model must pass --patch");
        let json_idx = inv_with_model
            .args
            .iter()
            .position(|a| a == "--json")
            .expect("dsh with model must pass --json");
        let perm_idx2 = inv_with_model
            .args
            .iter()
            .position(|a| a == "--permission-mode")
            .expect("dsh with model must pass --permission-mode");
        assert!(
            patch_idx < json_idx && json_idx < perm_idx2,
            "launcher flag --patch ({patch_idx}) must come before app flags --json ({json_idx}) and --permission-mode ({perm_idx2}): {:?}",
            inv_with_model.args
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

        let generated = build_dsh_patch_yaml("opencode-go", "deepseek-v4.1-flash", &parsed)
            .expect("should generate quoted patch yaml");
        assert!(generated.contains("apiKeyEnv: \"OPENCODE_GO_API_KEY\""));
        assert!(generated.contains("baseUrl: \"https://example.invalid/v1\""));
        assert!(generated.contains("provider: \"opencode-go\""));
        assert!(generated.contains("model: \"deepseek-v4.1-flash\""));
        assert!(!generated.contains("test_secret_123"));
    }

    #[test]
    fn build_dsh_patch_yaml_rejects_control_chars_and_escapes_yaml_scalars() {
        let valid_cfg = DshProviderConfig {
            api_key_env: Some("MY_KEY".to_string()),
            base_url: Some("https://example.invalid/v1#frag".to_string()),
        };

        // Escapes quotes, backslashes, colons, hashes as JSON-style double-quoted YAML scalars.
        let escaped = build_dsh_patch_yaml("prov: \"x\"\\y", "model #1: \"fast\"", &valid_cfg)
            .expect("special printable chars should be safely quoted");
        assert!(escaped.contains("\"prov: \\\"x\\\"\\\\y\":\n"));
        assert!(escaped.contains("provider: \"prov: \\\"x\\\"\\\\y\""));
        assert!(escaped.contains("model: \"model #1: \\\"fast\\\"\""));
        assert!(escaped.contains("baseUrl: \"https://example.invalid/v1#frag\""));

        // Rejects newlines, CR, NUL, tabs, and Unicode line/paragraph separators in every field.
        for bad in [
            "a\nb",
            "a\rb",
            "a\0b",
            "a\tb",
            "a\u{2028}b",
            "a\u{2029}b",
            "   ",
        ] {
            assert!(build_dsh_patch_yaml(bad, "model", &valid_cfg).is_err());
            assert!(build_dsh_patch_yaml("prov", bad, &valid_cfg).is_err());
            let bad_env = DshProviderConfig {
                api_key_env: Some(bad.to_string()),
                base_url: None,
            };
            assert!(build_dsh_patch_yaml("prov", "model", &bad_env).is_err());
            let bad_url = DshProviderConfig {
                api_key_env: None,
                base_url: Some(bad.to_string()),
            };
            assert!(build_dsh_patch_yaml("prov", "model", &bad_url).is_err());
        }

        // End-to-end via build_cli_invocation rejects YAML injection in model argument.
        let h = test_harness(CliHarnessKind::Dsh, "dsh", Vec::new());
        let err = build_cli_invocation(
            &h,
            "hello",
            Some("deepseek/chat\n  evil: true"),
            Path::new("/repo"),
            true,
        )
        .unwrap_err();
        assert!(
            err.contains("control characters"),
            "unexpected error: {err}"
        );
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
            None,
        );
        non_empty_handle.join().unwrap();
        assert!(last_activity_ms.load(Ordering::Acquire) < u64::MAX);
    }

    #[cfg(windows)]
    #[test]
    fn run_cli_cancel_terminates_grandchild_via_job_object() {
        use std::ffi::c_void;

        const SYNCHRONIZE: u32 = 0x0010_0000;
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const WAIT_OBJECT_0: u32 = 0x0000_0000;
        const WAIT_TIMEOUT: u32 = 0x0000_0102;

        #[link(name = "kernel32")]
        extern "system" {
            fn OpenProcess(
                dw_desired_access: u32,
                b_inherit_handle: i32,
                dw_process_id: u32,
            ) -> *mut c_void;
            fn WaitForSingleObject(h_handle: *mut c_void, dw_milliseconds: u32) -> u32;
            fn CloseHandle(h_object: *mut c_void) -> i32;
        }

        struct OwnedProcessHandle(*mut c_void);

        unsafe impl Send for OwnedProcessHandle {}
        unsafe impl Sync for OwnedProcessHandle {}

        impl Drop for OwnedProcessHandle {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe {
                        CloseHandle(self.0);
                    }
                }
            }
        }

        let harness = test_harness(
            CliHarnessKind::Custom,
            "powershell",
            vec![
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-Command".to_string(),
                "{{prompt}}".to_string(),
            ],
        );
        let prompt = concat!(
            "$p = Start-Process -FilePath 'powershell' ",
            "-ArgumentList '-NoProfile','-NonInteractive','-Command','Start-Sleep -Seconds 30' ",
            "-PassThru -WindowStyle Hidden; ",
            "Write-Output ('GRANDCHILD_PID:' + $p.Id); ",
            "[Console]::Out.Flush(); ",
            "Start-Sleep -Seconds 30"
        );

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_cb = Arc::clone(&cancel);
        let captured = Arc::new(Mutex::new(String::new()));
        let grandchild = Arc::new(Mutex::new(None::<(u32, OwnedProcessHandle)>));
        let grandchild_cb = Arc::clone(&grandchild);

        let on_output: OutputCallback = Arc::new(move |chunk: &str| {
            let mut text = captured
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            text.push_str(chunk);
            if let Some(pos) = text.find("GRANDCHILD_PID:") {
                let tail = &text[pos + "GRANDCHILD_PID:".len()..];
                if let Some(nl) = tail.find('\n') {
                    let pid: u32 = tail[..nl].trim().parse().expect("parse grandchild pid");
                    let mut slot = grandchild_cb
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if slot.is_none() {
                        let handle = unsafe {
                            OpenProcess(SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION, 0, pid)
                        };
                        assert!(!handle.is_null(), "OpenProcess failed for pid {pid}");
                        let alive = unsafe { WaitForSingleObject(handle, 0) == WAIT_TIMEOUT };
                        assert!(alive, "grandchild {pid} should be alive before cancel");
                        *slot = Some((pid, OwnedProcessHandle(handle)));
                        cancel_cb.store(true, Ordering::Release);
                    }
                }
            }
        });

        let outcome = run_cli(CliRunRequest {
            harness,
            prompt: prompt.to_string(),
            model: None,
            cwd: std::env::temp_dir(),
            read_only: true,
            timeout_sec: 15,
            idle_timeout_sec: 0,
            cancel,
            on_output: Some(on_output),
            on_action: None,
        });

        assert_eq!(outcome.status, RunStatus::Cancelled);
        let slot = grandchild
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (pid, handle) = slot
            .as_ref()
            .expect("should have captured grandchild PID before cancellation");
        let exited = unsafe { WaitForSingleObject(handle.0, 5_000) == WAIT_OBJECT_0 };
        assert!(
            exited,
            "grandchild {pid} should be terminated when run_cli is cancelled"
        );
    }
}
