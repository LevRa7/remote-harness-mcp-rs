//! Shell execution and background job tools.
//!
//! [`bash_exec`] runs a command synchronously with a hard timeout. The
//! `run_job` / `job_list` / `job_output` / `job_kill` quartet manages
//! background children in a process-wide, thread-safe [`JobManager`].

use std::io::{self, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::policy::NodePolicy;
use crate::protocol::ToolDefinition;

/// Largest accepted `timeout_sec` for [`bash_exec`].
pub const MAX_TIMEOUT_SEC: i64 = 120;
/// Largest accepted `wait_ms` for [`job_output`].
pub const MAX_WAIT_MS: i64 = 20_000;
/// Number of jobs retained by [`JobManager`].
pub const MAX_JOBS: usize = 50;
/// Default number of entries returned by [`job_list`].
pub const DEFAULT_LIST_LIMIT: usize = 20;

const DEFAULT_TIMEOUT_SEC: i64 = 25;
const DEFAULT_MAX_CHARS: usize = 16_000;
const MAX_MAX_CHARS: usize = 50 * 1024 * 1024;
const BASH_EXEC_CAPTURE_CAP: usize = 4 * 1024 * 1024;
const JOB_OUTPUT_CAP: usize = 1024 * 1024;
const READER_GRACE: Duration = Duration::from_millis(500);
const REAPER_READER_GRACE: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const REAPER_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// Hard ceiling for a background job. A wedged command must not keep a process
/// (and its children) alive for the lifetime of the node.
const MAX_JOB_RUNTIME: Duration = Duration::from_secs(60 * 60);
/// Maximum time the reaper waits after killing a timed-out process before
/// giving up and exiting so unkillable (e.g. D-state) processes don't leak threads.
const REAPER_KILL_GRACE: Duration = Duration::from_secs(10);
const READ_ONLY_ERROR: &str = "server is in read-only mode";
const SHELL_DISABLED_ERROR: &str = "shell access is disabled on this node";

#[cfg(windows)]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static JOB_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Process-wide background job registry.
pub static JOB_MANAGER: OnceLock<Mutex<JobManager>> = OnceLock::new();

/// Return the process-wide [`JobManager`], creating it on first use.
pub fn global_job_manager() -> &'static Mutex<JobManager> {
    JOB_MANAGER.get_or_init(|| Mutex::new(JobManager::new()))
}

/// MCP tool schemas for the shell and background-job tools.
pub fn shell_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "bash_exec",
            description: "Run a host shell command with timeout and paginated output.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "cwd": { "type": "string" },
                    "timeout_sec": { "type": "integer", "minimum": 1, "maximum": 120 },
                    "max_chars": { "type": "integer", "minimum": 1 },
                    "cursor": { "type": "integer", "minimum": 0 },
                    "lease_id": {
                        "type": "string",
                        "description": "Optional scoped write lease ID issued via orchestrator_lease (required when enforcement_mode is 'lease')."
                    }
                },
                "required": ["command"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "run_job",
            description: "Start a background command; returns a job id.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string" },
                    "cwd": { "type": "string" },
                    "lease_id": {
                        "type": "string",
                        "description": "Optional scoped write lease ID issued via orchestrator_lease (required when enforcement_mode is 'lease')."
                    }
                },
                "required": ["command"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "job_list",
            description: "List recent background jobs, newest first.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50 }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "job_output",
            description: "Read background job output; waits up to 20 seconds.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "job_id": { "type": "string" },
                    "wait_ms": { "type": "integer", "minimum": 0, "maximum": 20000 },
                    "max_chars": { "type": "integer", "minimum": 1 },
                    "cursor": { "type": "integer", "minimum": 0 }
                },
                "required": ["job_id"],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "job_kill",
            description: "Terminate a running background job.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "job_id": { "type": "string" }
                },
                "required": ["job_id"],
                "additionalProperties": false
            }),
        },
    ]
}

/// Run a shell command synchronously and return its captured output.
///
/// The child is killed when `timeout_sec` elapses; the timeout is reported as
/// exit code `124`. Output is paginated over the concatenation of stdout and
/// stderr so a single `next_cursor` can walk both streams.
pub fn bash_exec(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    ensure_shell_allowed(policy)?;
    let command = required_command(args)?;
    let timeout_sec = arg_i64(args, "timeout_sec", DEFAULT_TIMEOUT_SEC, 1, MAX_TIMEOUT_SEC);
    let max_chars = arg_usize(args, "max_chars", DEFAULT_MAX_CHARS, 1, MAX_MAX_CHARS);
    let cursor = cursor_arg(args);
    let cwd = resolve_cwd(policy, args)?;

    let started = Instant::now();
    let mut child = build_shell_command(&command)
        .current_dir(&cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("failed to start command: {error}"))?;
    let pid = child.id();

    let Some(stdout) = child.stdout.take() else {
        kill_process_tree(pid, &mut child);
        let _ = child.wait();
        return Err("failed to capture command stdout".to_string());
    };
    let Some(stderr) = child.stderr.take() else {
        kill_process_tree(pid, &mut child);
        let _ = child.wait();
        return Err("failed to capture command stderr".to_string());
    };

    let stdout_buffer = Arc::new(Mutex::new(Vec::new()));
    let stderr_buffer = Arc::new(Mutex::new(Vec::new()));
    let stdout_done = Arc::new(AtomicBool::new(false));
    let stderr_done = Arc::new(AtomicBool::new(false));
    let stdout_overflow = Arc::new(AtomicBool::new(false));
    let stderr_overflow = Arc::new(AtomicBool::new(false));

    let stdout_pump = spawn_pump(
        stdout,
        Arc::clone(&stdout_buffer),
        Arc::clone(&stdout_done),
        Arc::clone(&stdout_overflow),
        BASH_EXEC_CAPTURE_CAP,
    );
    let stderr_pump = spawn_pump(
        stderr,
        Arc::clone(&stderr_buffer),
        Arc::clone(&stderr_done),
        Arc::clone(&stderr_overflow),
        BASH_EXEC_CAPTURE_CAP,
    );

    let mut poll_us: u64 = 500;
    let max_poll_us = POLL_INTERVAL.as_micros() as u64;
    let (exit_code, timed_out) = loop {
        match child.try_wait() {
            Ok(Some(status)) => break (status.code(), false),
            Ok(None) => {
                if started.elapsed() >= Duration::from_secs(timeout_sec as u64) {
                    kill_process_tree(pid, &mut child);
                    let _ = child.wait();
                    break (Some(124), true);
                }
                thread::sleep(Duration::from_micros(poll_us));
                poll_us = (poll_us * 2).min(max_poll_us);
            }
            Err(error) => {
                kill_process_tree(pid, &mut child);
                let _ = child.wait();
                return Err(format!("wait for command failed: {error}"));
            }
        }
    };

    let duration = elapsed_seconds(started);

    wait_for_readers(&stdout_done, &stderr_done, READER_GRACE);
    let stdout_text = buffer_text(&stdout_buffer);
    let mut stderr_text = buffer_text(&stderr_buffer);
    if timed_out {
        if !stderr_text.is_empty() && !stderr_text.ends_with('\n') {
            stderr_text.push('\n');
        }
        stderr_text.push_str(&format!(
            "Command timed out after {timeout_sec} seconds. Tip: for long tasks start them \
             with run_job instead of bash_exec."
        ));
    }
    let overflow =
        stdout_overflow.load(Ordering::Relaxed) || stderr_overflow.load(Ordering::Relaxed);

    if stdout_done.load(Ordering::Acquire) {
        let _ = stdout_pump.join();
    }
    if stderr_done.load(Ordering::Acquire) {
        let _ = stderr_pump.join();
    }

    let (stdout_part, stderr_part, truncated, next_cursor) =
        paginate_combined(&stdout_text, &stderr_text, cursor, max_chars);

    Ok(json!({
        "stdout": stdout_part,
        "stderr": stderr_part,
        "exit_code": exit_code,
        "duration": duration,
        "truncated": truncated || overflow,
        "next_cursor": next_cursor,
    }))
}

/// Start a background command and return its job metadata immediately.
pub fn run_job(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    ensure_shell_allowed(policy)?;
    let command = required_command(args)?;
    let cwd = resolve_cwd(policy, args)?;

    {
        let mut manager = lock_or_recover(global_job_manager());
        manager.ensure_capacity()?;
    }

    let mut child = build_shell_command(&command)
        .current_dir(&cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("failed to start job: {error}"))?;
    let pid = child.id();

    let Some(stdout) = child.stdout.take() else {
        kill_process_tree(pid, &mut child);
        let _ = child.wait();
        return Err("failed to capture job stdout".to_string());
    };
    let Some(stderr) = child.stderr.take() else {
        kill_process_tree(pid, &mut child);
        let _ = child.wait();
        return Err("failed to capture job stderr".to_string());
    };

    let counter = JOB_COUNTER.fetch_add(1, Ordering::Relaxed);
    let job_id = new_job_id(counter);
    let started_at = now_iso8601();
    let started = Instant::now();

    let stdout_buffer = Arc::new(Mutex::new(Vec::new()));
    let stderr_buffer = Arc::new(Mutex::new(Vec::new()));
    let stdout_done = Arc::new(AtomicBool::new(false));
    let stderr_done = Arc::new(AtomicBool::new(false));
    let stdout_overflow = Arc::new(AtomicBool::new(false));
    let stderr_overflow = Arc::new(AtomicBool::new(false));

    let job = Arc::new(Job {
        id: job_id,
        command,
        pid,
        started_at,
        started,
        state: Mutex::new(JobState::running()),
        finished: Condvar::new(),
        child: Arc::new(Mutex::new(child)),
        stdout: Arc::clone(&stdout_buffer),
        stderr: Arc::clone(&stderr_buffer),
        stdout_done: Arc::clone(&stdout_done),
        stderr_done: Arc::clone(&stderr_done),
        stdout_overflow: Arc::clone(&stdout_overflow),
        stderr_overflow: Arc::clone(&stderr_overflow),
    });

    let insert_error = {
        let mut manager = lock_or_recover(global_job_manager());
        manager.insert(Arc::clone(&job)).err()
    };
    if let Some(error) = insert_error {
        let mut child = lock_or_recover(&job.child);
        kill_process_tree(job.pid, &mut child);
        let _ = child.wait();
        return Err(error);
    }

    let _stdout_pump = spawn_pump(
        stdout,
        stdout_buffer,
        stdout_done,
        stdout_overflow,
        JOB_OUTPUT_CAP,
    );
    let _stderr_pump = spawn_pump(
        stderr,
        stderr_buffer,
        stderr_done,
        stderr_overflow,
        JOB_OUTPUT_CAP,
    );
    let reaper_job = Arc::clone(&job);
    let _reaper = thread::spawn(move || reap(reaper_job));

    Ok(json!({
        "job_id": job.id.clone(),
        "pid": job.pid,
        "command": job.command.clone(),
        "started_at": job.started_at.clone(),
    }))
}

/// List background jobs, newest first.
pub fn job_list(args: &Value) -> Result<Value, String> {
    let limit = arg_usize(args, "limit", DEFAULT_LIST_LIMIT, 1, MAX_JOBS);
    let (jobs, total) = {
        let manager = lock_or_recover(global_job_manager());
        (manager.recent(limit), manager.len())
    };

    let entries: Vec<Value> = jobs
        .iter()
        .map(|job| {
            let state = job.snapshot();
            json!({
                "job_id": job.id.clone(),
                "command": truncate_chars(&job.command, 80),
                "status": state.status.as_str(),
                "exit_code": state.exit_code,
                "duration": state.duration,
                "started_at": job.started_at.clone(),
                "pid": job.pid,
            })
        })
        .collect();

    let count = entries.len();
    let note = if total > count {
        Some(format!(
            "showing the {count} most recent of {total}; pass limit=<n> for more"
        ))
    } else {
        None
    };

    Ok(json!({
        "jobs": entries,
        "count": count,
        "total": total,
        "note": note,
    }))
}

/// Read the output of a background job, optionally waiting for it to finish.
///
/// `stdout` and `stderr` are paginated as one stream, so a single
/// `next_cursor` walks both without repeating `stderr` on later pages.
pub fn job_output(args: &Value) -> Result<Value, String> {
    let job_id = required_job_id(args)?;
    let job = {
        let manager = lock_or_recover(global_job_manager());
        manager
            .get(&job_id)
            .ok_or_else(|| format!("job not found: {job_id}"))?
    };

    let wait_ms = arg_i64(args, "wait_ms", 0, 0, MAX_WAIT_MS);
    if wait_ms > 0 {
        let wait = Duration::from_millis(u64::try_from(wait_ms).unwrap_or(0));
        job.wait_for_finish(wait);
    }

    let state = job.snapshot();
    let stdout_text = job.stdout_text();
    let stderr_text = job.stderr_text();
    let max_chars = arg_usize(args, "max_chars", DEFAULT_MAX_CHARS, 1, MAX_MAX_CHARS);
    let cursor = cursor_arg(args);

    // Paginate stdout and stderr as one stream so stderr is neither repeated on
    // every page nor silently dropped past the first `max_chars` characters.
    let (stdout_part, stderr_part, page_truncated, next_cursor) =
        paginate_combined(&stdout_text, &stderr_text, cursor, max_chars);
    let truncated = page_truncated || job.output_truncated();

    Ok(json!({
        "status": state.status.as_str(),
        "exit_code": state.exit_code,
        "stdout": stdout_part,
        "stderr": stderr_part,
        "next_cursor": next_cursor,
        "truncated": truncated,
    }))
}

/// Terminate a running background job.
pub fn job_kill(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    ensure_shell_allowed(policy)?;
    let job_id = required_job_id(args)?;
    let job = {
        let manager = lock_or_recover(global_job_manager());
        manager
            .get(&job_id)
            .ok_or_else(|| format!("job not found: {job_id}"))?
    };

    let state = job.snapshot();
    if state.status != JobStatus::Running {
        return Ok(json!({
            "ok": true,
            "status": state.status.as_str(),
        }));
    }

    {
        let mut child = lock_or_recover(&job.child);
        match child.try_wait() {
            Ok(Some(exit_status)) => {
                // Process already exited naturally before kill was invoked.
                job.mark_finished(exit_status.code());
            }
            _ => {
                kill_process_tree(job.pid, &mut child);
                // Mark the job while the child lock is still held so the reaper cannot
                // observe the exit first and report it as `done`.
                job.mark_killed();
            }
        }
    }
    let status = job.snapshot().status;
    Ok(json!({
        "ok": true,
        "status": status.as_str(),
    }))
}

/// Thread-safe registry of recent background jobs.
#[derive(Default)]
pub struct JobManager {
    jobs: Vec<Arc<Job>>,
}

impl JobManager {
    /// Create an empty job registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of retained jobs (at most [`MAX_JOBS`]).
    pub fn len(&self) -> usize {
        self.jobs.len()
    }

    /// Whether the registry currently holds no jobs.
    pub fn is_empty(&self) -> bool {
        self.jobs.is_empty()
    }

    fn ensure_capacity(&mut self) -> Result<(), String> {
        while self.jobs.len() >= MAX_JOBS {
            let Some(index) = self
                .jobs
                .iter()
                .position(|job| job.snapshot().status != JobStatus::Running)
            else {
                return Err(format!("too many running jobs (limit {MAX_JOBS})"));
            };
            self.jobs.remove(index);
        }
        Ok(())
    }

    fn insert(&mut self, job: Arc<Job>) -> Result<(), String> {
        self.ensure_capacity()?;
        self.jobs.push(job);
        Ok(())
    }

    fn get(&self, job_id: &str) -> Option<Arc<Job>> {
        self.jobs
            .iter()
            .find(|job| job.id.as_str() == job_id)
            .map(Arc::clone)
    }

    fn recent(&self, limit: usize) -> Vec<Arc<Job>> {
        self.jobs.iter().rev().take(limit).map(Arc::clone).collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobStatus {
    Running,
    Done,
    Killed,
}

impl JobStatus {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Done => "done",
            Self::Killed => "killed",
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct JobState {
    status: JobStatus,
    exit_code: Option<i32>,
    duration: Option<f64>,
}

impl JobState {
    fn running() -> Self {
        Self {
            status: JobStatus::Running,
            exit_code: None,
            duration: None,
        }
    }
}

struct Job {
    id: String,
    command: String,
    pid: u32,
    started_at: String,
    started: Instant,
    state: Mutex<JobState>,
    finished: Condvar,
    child: Arc<Mutex<Child>>,
    stdout: Arc<Mutex<Vec<u8>>>,
    stderr: Arc<Mutex<Vec<u8>>>,
    stdout_done: Arc<AtomicBool>,
    stderr_done: Arc<AtomicBool>,
    stdout_overflow: Arc<AtomicBool>,
    stderr_overflow: Arc<AtomicBool>,
}

impl Job {
    fn snapshot(&self) -> JobState {
        *lock_or_recover(&self.state)
    }

    fn elapsed(&self) -> f64 {
        elapsed_seconds(self.started)
    }

    fn mark_finished(&self, exit_code: Option<i32>) {
        let mut state = lock_or_recover(&self.state);
        if state.status == JobStatus::Running {
            state.status = JobStatus::Done;
            state.duration = Some(self.elapsed());
        }
        if state.exit_code.is_none() {
            state.exit_code = exit_code;
        }
        drop(state);
        self.finished.notify_all();
    }

    fn mark_killed(&self) {
        let mut state = lock_or_recover(&self.state);
        if state.status == JobStatus::Running {
            state.status = JobStatus::Killed;
            state.duration = Some(self.elapsed());
        }
        drop(state);
        self.finished.notify_all();
    }

    fn wait_for_finish(&self, timeout: Duration) {
        let state = lock_or_recover(&self.state);
        if state.status == JobStatus::Running {
            let (_guard, _timeout) = self
                .finished
                .wait_timeout_while(state, timeout, |state| state.status == JobStatus::Running)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    fn stdout_text(&self) -> String {
        buffer_text(&self.stdout)
    }

    fn stderr_text(&self) -> String {
        buffer_text(&self.stderr)
    }

    fn wait_for_readers(&self, timeout: Duration) {
        wait_for_readers(&self.stdout_done, &self.stderr_done, timeout);
    }

    fn output_truncated(&self) -> bool {
        self.stdout_overflow.load(Ordering::Relaxed) || self.stderr_overflow.load(Ordering::Relaxed)
    }
}

fn reap(job: Arc<Job>) {
    let mut killed_at: Option<Instant> = None;
    loop {
        let polled = {
            let mut child = lock_or_recover(&job.child);
            child.try_wait()
        };
        match polled {
            Ok(Some(status)) => {
                job.wait_for_readers(REAPER_READER_GRACE);
                job.mark_finished(status.code());
                return;
            }
            Ok(None) => {
                if let Some(ts) = killed_at {
                    if ts.elapsed() >= REAPER_KILL_GRACE {
                        job.wait_for_readers(READER_GRACE);
                        job.mark_killed();
                        return;
                    }
                } else if job.started.elapsed() >= MAX_JOB_RUNTIME {
                    killed_at = Some(Instant::now());
                    let mut child = lock_or_recover(&job.child);
                    kill_process_tree(job.pid, &mut child);
                    drop(child);
                    job.mark_killed();
                }
                thread::sleep(REAPER_POLL_INTERVAL);
            }
            Err(_) => {
                let mut child = lock_or_recover(&job.child);
                kill_process_tree(job.pid, &mut child);
                drop(child);
                job.wait_for_readers(READER_GRACE);
                job.mark_finished(None);
                return;
            }
        }
    }
}

pub(crate) fn ensure_shell_allowed(policy: &NodePolicy) -> Result<(), String> {
    if policy.read_only {
        return Err(READ_ONLY_ERROR.to_string());
    }
    if !policy.allow_shell {
        return Err(SHELL_DISABLED_ERROR.to_string());
    }
    if let Some(sandbox) = crate::node_tools::active_sandbox_state() {
        if sandbox.enabled && sandbox.container.is_empty() {
            return Err(
                "sandbox_shell_blocked: shell execution is disabled while workspace \
sandbox is active without a container runtime"
                    .to_string(),
            );
        }
    }
    Ok(())
}

fn required_command(args: &Value) -> Result<String, String> {
    match args.get("command").and_then(Value::as_str) {
        Some(command) if !command.trim().is_empty() => Ok(command.to_string()),
        _ => Err("command is required and must be a non-empty string".to_string()),
    }
}

fn required_job_id(args: &Value) -> Result<String, String> {
    match args.get("job_id").and_then(Value::as_str) {
        Some(job_id) if !job_id.trim().is_empty() => Ok(job_id.trim().to_string()),
        _ => Err("job_id is required".to_string()),
    }
}

pub(crate) fn resolve_cwd(policy: &NodePolicy, args: &Value) -> Result<PathBuf, String> {
    let cwd = match args.get("cwd") {
        None | Some(Value::Null) => policy.resolve_path_checked(".")?,
        Some(Value::String(raw)) if !raw.trim().is_empty() => {
            policy.resolve_path_checked(raw.trim())?
        }
        Some(Value::String(_)) => policy.resolve_path_checked(".")?,
        Some(_) => return Err("cwd must be a string".to_string()),
    };
    if !cwd.is_dir() {
        return Err(format!("cwd is not a directory: {}", cwd.display()));
    }
    Ok(cwd)
}

#[cfg(not(windows))]
fn unix_shell_binary() -> PathBuf {
    // On Android/Termux there is no `/bin/sh`; prefer `$PREFIX/bin/sh` or
    // the standard Termux prefix before falling back to `sh` in `PATH`.
    if let Ok(prefix) = std::env::var("PREFIX") {
        let candidate = PathBuf::from(prefix).join("bin").join("sh");
        if candidate.is_file() {
            return candidate;
        }
    }
    if cfg!(target_os = "android") {
        let termux_sh = PathBuf::from("/data/data/com.termux/files/usr/bin/sh");
        if termux_sh.is_file() {
            return termux_sh;
        }
        let system_sh = PathBuf::from("/system/bin/sh");
        if system_sh.is_file() {
            return system_sh;
        }
    }
    PathBuf::from("sh")
}

fn build_shell_command(command: &str) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut builder = Command::new("powershell");
        let utf8_command = format!(
            "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; $OutputEncoding = [System.Text.Encoding]::UTF8; {command}"
        );
        builder.args(["-NoProfile", "-NonInteractive", "-Command", &utf8_command]);
        builder.creation_flags(CREATE_NO_WINDOW);
        builder
    }
    #[cfg(not(windows))]
    {
        let mut builder = Command::new(unix_shell_binary());
        builder.arg("-c").arg(command);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Put the shell in its own process group so a negative PID reaches
            // every grandchild it spawned.
            builder.process_group(0);
        }
        builder
    }
}

/// Terminate a child together with any processes it spawned.
///
/// Windows has no process groups to signal, so the tree is ended through
/// `taskkill /T`. On Unix the shell is spawned as a process-group leader (see
/// [`build_shell_command`]) and the whole group receives `SIGKILL`.
pub(crate) fn kill_process_tree(pid: u32, child: &mut Child) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        let mut taskkill = Command::new("taskkill");
        taskkill
            .arg("/PID")
            .arg(pid.to_string())
            .args(["/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        let _ = taskkill.status();
    }

    #[cfg(unix)]
    {
        // Best effort: `kill` is a standard POSIX utility. The direct
        // `child.kill()` below still runs if the group signal cannot be sent.
        let group = format!("-{pid}");
        let _ = Command::new("kill")
            .args(["-9", group.as_str()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    let _ = child.kill();
}

fn arg_i64(args: &Value, key: &str, default: i64, minimum: i64, maximum: i64) -> i64 {
    args.get(key)
        .and_then(Value::as_i64)
        .unwrap_or(default)
        .clamp(minimum, maximum)
}

fn arg_usize(args: &Value, key: &str, default: usize, minimum: usize, maximum: usize) -> usize {
    let value = args
        .get(key)
        .and_then(Value::as_i64)
        .unwrap_or(default as i64)
        .clamp(minimum as i64, maximum as i64);
    value as usize
}

fn cursor_arg(args: &Value) -> usize {
    args.get("cursor")
        .and_then(Value::as_u64)
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(0)
}

fn new_job_id(counter: u64) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let pid = std::process::id();
    format!("job-{pid:x}-{nanos:x}-{counter:x}")
}

fn now_iso8601() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    format_iso8601(seconds)
}

fn format_iso8601(epoch_seconds: u64) -> String {
    let days = (epoch_seconds / 86_400) as i64;
    let seconds_of_day = (epoch_seconds % 86_400) as u32;
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    let second = seconds_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let shifted = days_since_epoch + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    let year = if month <= 2 { year + 1 } else { year };
    (year, month as u32, day as u32)
}

fn elapsed_seconds(started: Instant) -> f64 {
    (started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0
}

fn spawn_pump(
    reader: impl Read + Send + 'static,
    buffer: Arc<Mutex<Vec<u8>>>,
    done: Arc<AtomicBool>,
    overflow: Arc<AtomicBool>,
    cap: usize,
) -> thread::JoinHandle<()> {
    thread::spawn(move || pump_reader(reader, &buffer, &done, &overflow, cap))
}

fn pump_reader(
    mut reader: impl Read,
    buffer: &Mutex<Vec<u8>>,
    done: &AtomicBool,
    overflow: &AtomicBool,
    cap: usize,
) {
    let mut chunk = [0u8; 8_192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                let mut guard = lock_or_recover(buffer);
                if !append_bounded(&mut guard, &chunk[..read], cap) {
                    overflow.store(true, Ordering::Relaxed);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    done.store(true, Ordering::Release);
}

fn append_bounded(buffer: &mut Vec<u8>, chunk: &[u8], cap: usize) -> bool {
    let remaining = cap.saturating_sub(buffer.len());
    if remaining == 0 {
        return false;
    }
    let take = remaining.min(chunk.len());
    buffer.extend_from_slice(&chunk[..take]);
    take == chunk.len()
}

fn wait_for_readers(stdout_done: &AtomicBool, stderr_done: &AtomicBool, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    let mut poll_us: u64 = 200;
    while (!stdout_done.load(Ordering::Acquire) || !stderr_done.load(Ordering::Acquire))
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_micros(poll_us));
        poll_us = (poll_us * 2).min(5_000);
    }
}

fn buffer_text(buffer: &Mutex<Vec<u8>>) -> String {
    let bytes = lock_or_recover(buffer);
    sanitize_output(&String::from_utf8_lossy(bytes.as_slice()))
}

pub(crate) fn sanitize_output(text: &str) -> String {
    let mut chars = text.chars().peekable();
    let mut output = String::with_capacity(text.len());
    while let Some(ch) = chars.next() {
        match ch {
            '\u{1b}' => match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    while let Some(code) = chars.next() {
                        if ('@'..='~').contains(&code) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(code) = chars.next() {
                        if code == '\u{7}' {
                            break;
                        }
                        if code == '\u{1b}' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                output.push('\n');
            }
            '\n' | '\t' => output.push(ch),
            other if other.is_control() => {}
            other => output.push(other),
        }
    }
    output
}

#[cfg(test)]
fn paginate(text: &str, cursor: usize, max_chars: usize) -> (String, bool, Option<usize>) {
    let max_chars = max_chars.max(1);
    let total = text.chars().count();
    if cursor >= total {
        return (String::new(), false, None);
    }
    let end = cursor.saturating_add(max_chars).min(total);
    let chunk = char_slice(text, cursor, end - cursor);
    if end < total {
        (chunk, true, Some(end))
    } else {
        (chunk, false, None)
    }
}

fn paginate_combined(
    stdout: &str,
    stderr: &str,
    cursor: usize,
    max_chars: usize,
) -> (String, String, bool, Option<usize>) {
    let max_chars = max_chars.max(1);
    let stdout_len = stdout.chars().count();
    let total = stdout_len + stderr.chars().count();
    let offset = cursor.min(total);
    let end = offset.saturating_add(max_chars).min(total);

    let stdout_part = if offset < stdout_len {
        char_slice(stdout, offset, end.min(stdout_len) - offset)
    } else {
        String::new()
    };
    let stderr_start = offset.max(stdout_len);
    let stderr_part = if end > stdout_len {
        char_slice(stderr, stderr_start - stdout_len, end - stderr_start)
    } else {
        String::new()
    };
    let next_cursor = if end < total { Some(end) } else { None };
    (stdout_part, stderr_part, next_cursor.is_some(), next_cursor)
}

fn char_slice(text: &str, start: usize, len: usize) -> String {
    text.chars().skip(start).take(len).collect()
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars <= 3 {
        return text.chars().take(max_chars).collect();
    }
    let mut truncated: String = text.chars().take(max_chars - 3).collect();
    truncated.push_str("...");
    truncated
}

fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);
    static JOB_TEST_LOCK: Mutex<()> = Mutex::new(());

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "rhm-shell-{label}-{}-{}",
                std::process::id(),
                TEST_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create test directory");
            Self { path }
        }

        fn policy(&self) -> NodePolicy {
            NodePolicy {
                workspace: self.path.clone(),
                ..NodePolicy::default()
            }
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn job_test_guard() -> MutexGuard<'static, ()> {
        lock_or_recover(&JOB_TEST_LOCK)
    }

    fn echo_command(text: &str) -> String {
        if cfg!(windows) {
            format!("Write-Output '{text}'")
        } else {
            format!("printf '%s\\n' '{text}'")
        }
    }

    fn mixed_output_command() -> &'static str {
        if cfg!(windows) {
            "Write-Output 'out'; [Console]::Error.WriteLine('err')"
        } else {
            "echo out; echo err >&2"
        }
    }

    fn sleep_command(seconds: u64) -> String {
        if cfg!(windows) {
            format!("Start-Sleep -Seconds {seconds}")
        } else {
            format!("sleep {seconds}")
        }
    }

    fn delay_then_echo(delay_ms: u64, text: &str) -> String {
        if cfg!(windows) {
            format!("Start-Sleep -Milliseconds {delay_ms}; Write-Output '{text}'")
        } else {
            let seconds = delay_ms as f64 / 1000.0;
            format!("sleep {seconds}; printf '%s\\n' '{text}'")
        }
    }

    #[test]
    fn tool_definitions_expose_all_shell_tools() {
        let tools = shell_tool_definitions();
        let names: Vec<&str> = tools.iter().map(|tool| tool.name).collect();
        for expected in ["bash_exec", "run_job", "job_list", "job_output", "job_kill"] {
            assert!(names.contains(&expected), "missing tool: {expected}");
        }

        let schema = |name: &str| {
            tools
                .iter()
                .find(|tool| tool.name == name)
                .map(|tool| &tool.input_schema)
                .expect("tool is registered")
        };
        assert_eq!(schema("bash_exec")["required"], json!(["command"]));
        assert_eq!(schema("run_job")["required"], json!(["command"]));
        assert_eq!(schema("job_output")["required"], json!(["job_id"]));
        assert_eq!(schema("job_kill")["required"], json!(["job_id"]));
        assert_eq!(schema("job_list")["properties"]["limit"]["maximum"], 50);
        assert_eq!(
            schema("job_output")["properties"]["wait_ms"]["maximum"],
            20_000
        );
    }

    #[test]
    fn bash_exec_captures_stdout_stderr_and_exit_code() {
        let dir = TestDir::new("bash-output");
        let policy = dir.policy();

        let result = bash_exec(&policy, &json!({ "command": "echo hello" })).unwrap();
        assert_eq!(result["exit_code"], 0);
        assert!(!result["truncated"].as_bool().unwrap());
        assert!(result["next_cursor"].is_null());
        assert!(result["stdout"].as_str().unwrap().contains("hello"));
        assert!(result["duration"].as_f64().unwrap() >= 0.0);

        let result = bash_exec(&policy, &json!({ "command": mixed_output_command() })).unwrap();
        assert_eq!(result["exit_code"], 0);
        assert!(result["stdout"].as_str().unwrap().contains("out"));
        assert!(result["stderr"].as_str().unwrap().contains("err"));
    }

    #[test]
    fn bash_exec_paginates_output_with_a_cursor() {
        let dir = TestDir::new("bash-paginate");
        let policy = dir.policy();
        let command = echo_command("abcdefghij");

        let first = bash_exec(&policy, &json!({ "command": command, "max_chars": 4 })).unwrap();
        assert_eq!(first["stdout"], "abcd");
        assert!(first["truncated"].as_bool().unwrap());
        assert_eq!(first["next_cursor"], 4);

        let cursor = first["next_cursor"].as_u64().unwrap();
        let second = bash_exec(
            &policy,
            &json!({ "command": command, "max_chars": 4, "cursor": cursor }),
        )
        .unwrap();
        assert_eq!(second["stdout"], "efgh");
    }

    #[test]
    fn bash_exec_times_out_and_kills_the_child() {
        let dir = TestDir::new("bash-timeout");
        let policy = dir.policy();
        let started = Instant::now();

        let result = bash_exec(
            &policy,
            &json!({ "command": sleep_command(5), "timeout_sec": 1 }),
        )
        .unwrap();

        assert_eq!(result["exit_code"], 124);
        assert!(result["stderr"].as_str().unwrap().contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(8));
    }

    #[test]
    fn bash_exec_blocks_read_only_and_disabled_shells() {
        let dir = TestDir::new("bash-guards");
        let mut policy = dir.policy();

        policy.read_only = true;
        let error = bash_exec(&policy, &json!({ "command": "echo hi" })).unwrap_err();
        assert!(error.contains("read-only"));

        policy.read_only = false;
        policy.allow_shell = false;
        let error = bash_exec(&policy, &json!({ "command": "echo hi" })).unwrap_err();
        assert!(error.contains("disabled"));

        policy.allow_shell = true;
        let error = bash_exec(&policy, &json!({ "command": "  " })).unwrap_err();
        assert!(error.contains("command is required"));
    }

    #[test]
    fn shell_arguments_are_clamped() {
        assert_eq!(
            arg_i64(&json!({ "timeout_sec": 0 }), "timeout_sec", 25, 1, 120),
            1
        );
        assert_eq!(
            arg_i64(&json!({ "timeout_sec": 999 }), "timeout_sec", 25, 1, 120),
            120
        );
        assert_eq!(arg_i64(&json!({}), "timeout_sec", 25, 1, 120), 25);
        assert_eq!(
            arg_usize(
                &json!({ "max_chars": 0 }),
                "max_chars",
                16_000,
                1,
                MAX_MAX_CHARS
            ),
            1
        );
        assert_eq!(
            arg_usize(
                &json!({ "max_chars": 99_999_999 }),
                "max_chars",
                16_000,
                1,
                MAX_MAX_CHARS
            ),
            MAX_MAX_CHARS
        );
        assert_eq!(cursor_arg(&json!({ "cursor": -4 })), 0);
        assert_eq!(cursor_arg(&json!({ "cursor": 12 })), 12);
    }

    #[test]
    fn run_job_streams_output_until_done() {
        let _guard = job_test_guard();
        let dir = TestDir::new("job-output");
        let policy = dir.policy();
        let command = delay_then_echo(200, "job-ok");

        let started = run_job(&policy, &json!({ "command": command })).unwrap();
        let job_id = started["job_id"].as_str().unwrap().to_string();
        assert!(!job_id.is_empty());
        assert!(started["pid"].as_u64().unwrap_or(0) > 0);
        assert_eq!(started["command"], command);
        assert!(!started["started_at"].as_str().unwrap().is_empty());

        let output = job_output(&json!({ "job_id": job_id, "wait_ms": 20_000 })).unwrap();
        assert_eq!(output["status"], "done");
        assert_eq!(output["exit_code"], 0);
        assert!(output["stdout"].as_str().unwrap().contains("job-ok"));
        assert!(!output["truncated"].as_bool().unwrap());
        assert!(output["next_cursor"].is_null());
    }

    #[test]
    fn job_output_paginates_stdout_with_a_cursor() {
        let _guard = job_test_guard();
        let dir = TestDir::new("job-paginate");
        let policy = dir.policy();

        let started = run_job(&policy, &json!({ "command": echo_command("abcdefghij") })).unwrap();
        let job_id = started["job_id"].as_str().unwrap().to_string();

        let first =
            job_output(&json!({ "job_id": job_id, "wait_ms": 20_000, "max_chars": 4 })).unwrap();
        assert_eq!(first["status"], "done");
        assert_eq!(first["stdout"], "abcd");
        assert!(first["truncated"].as_bool().unwrap());
        assert_eq!(first["next_cursor"], 4);

        let second = job_output(&json!({ "job_id": job_id, "cursor": 4, "max_chars": 4 })).unwrap();
        assert_eq!(second["stdout"], "efgh");
    }

    #[test]
    fn job_output_paginates_stderr_without_repeating_it() {
        let _guard = job_test_guard();
        let dir = TestDir::new("job-stderr-paginate");
        let policy = dir.policy();

        let started = run_job(&policy, &json!({ "command": mixed_output_command() })).unwrap();
        let job_id = started["job_id"].as_str().unwrap().to_string();

        let first = job_output(&json!({
            "job_id": job_id,
            "wait_ms": 20_000,
            "max_chars": 5
        }))
        .unwrap();
        assert_eq!(first["stdout"], "out\n");
        assert_eq!(first["stderr"], "e");
        assert!(first["truncated"].as_bool().unwrap());
        let cursor = first["next_cursor"].as_u64().unwrap();
        assert_eq!(cursor, 5);

        let second = job_output(&json!({
            "job_id": job_id,
            "cursor": cursor,
            "max_chars": 5
        }))
        .unwrap();
        assert_eq!(second["stdout"], "");
        assert_eq!(second["stderr"], "rr\n");
        assert!(second["next_cursor"].is_null());
        assert!(!second["truncated"].as_bool().unwrap());
    }

    #[test]
    fn job_output_wait_times_out_while_running() {
        let _guard = job_test_guard();
        let dir = TestDir::new("job-wait");
        let policy = dir.policy();

        let started = run_job(&policy, &json!({ "command": sleep_command(10) })).unwrap();
        let job_id = started["job_id"].as_str().unwrap().to_string();
        let wait_started = Instant::now();

        let output = job_output(&json!({ "job_id": job_id, "wait_ms": 150 })).unwrap();
        assert_eq!(output["status"], "running");
        assert!(wait_started.elapsed() >= Duration::from_millis(100));

        job_kill(&policy, &json!({ "job_id": job_id })).unwrap();
    }

    #[test]
    fn job_list_returns_newest_first_and_clamps_limit() {
        let _guard = job_test_guard();
        let dir = TestDir::new("job-list");
        let policy = dir.policy();

        let first = run_job(&policy, &json!({ "command": echo_command("first") })).unwrap();
        let first_id = first["job_id"].as_str().unwrap().to_string();
        let first_output = job_output(&json!({ "job_id": first_id, "wait_ms": 20_000 })).unwrap();
        assert_eq!(first_output["status"], "done");

        let second = run_job(&policy, &json!({ "command": echo_command("second") })).unwrap();
        let second_id = second["job_id"].as_str().unwrap().to_string();
        let second_output = job_output(&json!({ "job_id": second_id, "wait_ms": 20_000 })).unwrap();
        assert_eq!(second_output["status"], "done");

        let list = job_list(&json!({})).unwrap();
        let jobs = list["jobs"].as_array().unwrap();
        let first_index = jobs
            .iter()
            .position(|job| job["job_id"] == first_id.as_str())
            .unwrap();
        let second_index = jobs
            .iter()
            .position(|job| job["job_id"] == second_id.as_str())
            .unwrap();
        assert!(second_index < first_index);

        let limited = job_list(&json!({ "limit": 1 })).unwrap();
        assert_eq!(limited["jobs"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn job_kill_terminates_a_running_job() {
        let _guard = job_test_guard();
        let dir = TestDir::new("job-kill");
        let policy = dir.policy();

        let started = run_job(&policy, &json!({ "command": sleep_command(10) })).unwrap();
        let job_id = started["job_id"].as_str().unwrap().to_string();

        let killed = job_kill(&policy, &json!({ "job_id": job_id })).unwrap();
        assert!(killed["ok"].as_bool().unwrap());
        assert_eq!(killed["status"], "killed");

        let output = job_output(&json!({ "job_id": job_id, "wait_ms": 2_000 })).unwrap();
        assert_eq!(output["status"], "killed");

        let again = job_kill(&policy, &json!({ "job_id": job_id })).unwrap();
        assert!(again["ok"].as_bool().unwrap());
        assert_eq!(again["status"], "killed");
    }

    #[test]
    fn job_tools_reject_invalid_requests() {
        let _guard = job_test_guard();
        let dir = TestDir::new("job-invalid");
        let mut policy = dir.policy();

        let error = job_output(&json!({})).unwrap_err();
        assert!(error.contains("job_id is required"));
        let error = job_output(&json!({ "job_id": "missing" })).unwrap_err();
        assert!(error.contains("job not found"));

        policy.read_only = true;
        let error = job_kill(&policy, &json!({ "job_id": "missing" })).unwrap_err();
        assert!(error.contains("read-only"));

        policy.read_only = false;
        policy.allow_shell = false;
        let error = job_kill(&policy, &json!({ "job_id": "missing" })).unwrap_err();
        assert!(error.contains("disabled"));

        policy.allow_shell = true;
        let error = job_kill(&policy, &json!({ "job_id": "missing" })).unwrap_err();
        assert!(error.contains("job not found"));

        let error = run_job(
            &policy,
            &json!({ "command": "echo hi", "cwd": "missing-directory" }),
        )
        .unwrap_err();
        assert!(error.contains("cwd is not a directory"));

        policy.read_only = true;
        let error = run_job(&policy, &json!({ "command": "echo hi" })).unwrap_err();
        assert!(error.contains("read-only"));

        policy.read_only = false;
        policy.allow_shell = false;
        let error = run_job(&policy, &json!({ "command": "echo hi" })).unwrap_err();
        assert!(error.contains("disabled"));
    }

    #[test]
    fn iso8601_formatting_matches_known_epochs() {
        assert_eq!(format_iso8601(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_iso8601(1_700_000_000), "2023-11-14T22:13:20Z");
    }

    #[test]
    fn output_sanitizing_strips_ansi_and_normalizes_newlines() {
        assert_eq!(
            sanitize_output("\u{1b}[31mred\u{1b}[0m\r\nnext\rline"),
            "red\nnext\nline"
        );
        assert_eq!(sanitize_output("a\u{0}b\tc"), "ab\tc");
    }

    #[test]
    fn resolve_cwd_applies_policy_read_guards() {
        let dir = TestDir::new("cwd-guard");
        let policy = dir.policy();

        assert_eq!(resolve_cwd(&policy, &json!({})).unwrap(), dir.path);
        assert_eq!(
            resolve_cwd(&policy, &json!({ "cwd": "   " })).unwrap(),
            dir.path
        );
        assert!(resolve_cwd(&policy, &json!({ "cwd": 7 })).is_err());

        let sensitive = dir.path.join("RemoteHarnessMCP");
        fs::create_dir_all(&sensitive).expect("create sensitive directory");
        let error = resolve_cwd(&policy, &json!({ "cwd": sensitive.to_string_lossy() }))
            .expect_err("sensitive cwd must be rejected");
        assert!(
            error.contains("sensitive path"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn pagination_is_character_safe_for_unicode() {
        let (chunk, truncated, next_cursor) = paginate("héllo", 1, 2);
        assert_eq!(chunk, "él");
        assert!(truncated);
        assert_eq!(next_cursor, Some(3));

        let (stdout, stderr, truncated, next_cursor) = paginate_combined("abc", "def", 2, 2);
        assert_eq!(stdout, "c");
        assert_eq!(stderr, "d");
        assert!(truncated);
        assert_eq!(next_cursor, Some(4));
    }

    #[test]
    fn test_dirs_use_the_requested_workspace() {
        let dir = TestDir::new("dir");
        let policy = dir.policy();
        assert_eq!(policy.workspace, dir.path);
        assert!(dir.path.is_dir());
    }

    #[cfg(windows)]
    #[test]
    fn bash_exec_preserves_utf8_cyrillic_output() {
        let dir = TestDir::new("bash-utf8");
        let policy = dir.policy();

        let result =
            bash_exec(&policy, &json!({ "command": "Write-Output 'Привет мир'" })).unwrap();
        assert_eq!(result["exit_code"], 0);
        assert!(
            result["stdout"].as_str().unwrap().contains("Привет мир"),
            "expected UTF-8 Cyrillic stdout, got: {:?}",
            result["stdout"]
        );
    }
}
