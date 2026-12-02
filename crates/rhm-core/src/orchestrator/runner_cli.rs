//! Headless CLI subagent runner (direct `Command::new`, no shell wrapper).

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::orchestrator::config::{CliHarnessConfig, CliHarnessKind};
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

/// Request parameters for executing a CLI harness.
pub struct CliRunRequest {
    pub harness: CliHarnessConfig,
    pub prompt: String,
    pub model: Option<String>,
    pub cwd: PathBuf,
    pub read_only: bool,
    pub timeout_sec: u64,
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
            args.push("json".to_string());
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
            args.push("json".to_string());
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
            args.push("--stream".to_string());
            args.push("off".to_string());
        }
        CliHarnessKind::Dsh => {
            if let Some(bin_js) = harness.args_template.first() {
                if !bin_js.trim().is_empty() {
                    env.push(("ELECTRON_RUN_AS_NODE".to_string(), "1".to_string()));
                    args.push(bin_js.clone());
                }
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
                if provider == "opencode-go"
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
                let patch_yaml = format!(
                    "- id: llm-pi-ai\n  config:\n    providers:\n      {provider}: {{}}\n- id: agent-default-model\n  config:\n    provider: {provider}\n    model: {model_name}\n"
                );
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
                "workspace-write".to_string()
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
        };
    };

    let stdout_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::new()));
    let stdout_done = Arc::new(AtomicBool::new(false));
    let stderr_done = Arc::new(AtomicBool::new(false));
    let stdout_overflow = Arc::new(AtomicBool::new(false));
    let stderr_overflow = Arc::new(AtomicBool::new(false));

    let stdout_pump = spawn_stream_pump(
        stdout,
        Arc::clone(&stdout_buf),
        Arc::clone(&stdout_done),
        Arc::clone(&stdout_overflow),
        req.on_output.clone(),
    );
    let stderr_pump = spawn_stream_pump(
        stderr,
        Arc::clone(&stderr_buf),
        Arc::clone(&stderr_done),
        Arc::clone(&stderr_overflow),
        None,
    );

    let started = Instant::now();
    let timeout = Duration::from_secs(req.timeout_sec.max(1));
    let mut poll_us = 500u64;

    let (status, exit_code, error) = loop {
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
                if started.elapsed() >= timeout {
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
    let final_output =
        if extracted.is_empty() && !raw_stderr.is_empty() && status != RunStatus::Succeeded {
            raw_stderr.clone()
        } else {
            extracted
        };

    CliRunOutcome {
        status,
        exit_code,
        output: final_output,
        stderr: raw_stderr,
        truncated,
        error,
    }
}

fn spawn_stream_pump(
    mut reader: impl Read + Send + 'static,
    buffer: Arc<Mutex<Vec<u8>>>,
    done: Arc<AtomicBool>,
    overflow: Arc<AtomicBool>,
    on_output: Option<OutputCallback>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let slice = &chunk[..n];
                    let mut guard = buffer
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    let remaining = STREAM_CAPTURE_CAP.saturating_sub(guard.len());
                    if remaining == 0 {
                        overflow.store(true, Ordering::Relaxed);
                    } else {
                        let take = remaining.min(slice.len());
                        guard.extend_from_slice(&slice[..take]);
                        if take < slice.len() {
                            overflow.store(true, Ordering::Relaxed);
                        }
                        if let Some(cb) = &on_output {
                            let text = sanitize_output(&String::from_utf8_lossy(&slice[..take]));
                            if !text.is_empty() {
                                cb(&text);
                            }
                        }
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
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

/// Best-effort extraction of assistant response text from JSON-formatted CLI
/// harnesses (`claude`, `agy`, `opencode`, `omp`), falling back to raw stdout.
fn extract_cli_output(kind: CliHarnessKind, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if !matches!(
        kind,
        CliHarnessKind::ClaudeCode
            | CliHarnessKind::Agy
            | CliHarnessKind::OpenCode
            | CliHarnessKind::Omp
    ) {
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
    trimmed.to_string()
}
