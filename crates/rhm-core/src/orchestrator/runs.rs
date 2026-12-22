//! Subagent run lifecycle, bounded ring buffer, concurrency limiter,
//! cursor-paginated output retrieval, cancellation, and event hooks.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::orchestrator::config::{AgentRole, DEFAULT_MAX_PARALLEL_RUNS, MAX_PARALLEL_RUNS_CAP};

pub const MAX_RUNS: usize = 64;
pub const MAX_OUTPUT_BYTES_STORED: usize = 2 * 1024 * 1024;
pub const MAX_RUN_ACTIONS_STORED: usize = 500;
pub const MAX_ACTION_DETAIL_BYTES: usize = 16 * 1024;
pub const DEFAULT_WAIT_MS: u64 = 45_000;
pub const MAX_WAIT_MS: u64 = 50_000;
const PREVIEW_MAX_CHARS: usize = 240;
const OUTPUT_CHAR_CHECKPOINT_STRIDE: usize = 4096;

/// Clamp an optional `wait_ms` parameter to `[0, MAX_WAIT_MS]`, defaulting to `DEFAULT_WAIT_MS`.
pub fn clamp_wait_ms(wait_ms: Option<u64>) -> u64 {
    wait_ms.unwrap_or(DEFAULT_WAIT_MS).min(MAX_WAIT_MS)
}

/// Completion policy for batch waiting in [`RunManager::wait_jobs`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitMode {
    All,
    Any,
}

/// Compact status snapshot returned by [`RunManager::wait_jobs`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitJobsResult {
    pub all_done: bool,
    pub timed_out: bool,
    pub running: Vec<String>,
    pub completed: Vec<String>,
    pub failed: Vec<String>,
    #[serde(default)]
    pub blocked: Vec<String>,
    pub missing: Vec<String>,
    pub jobs: Vec<SubagentRunSnapshot>,
}

static RUN_COUNTER: AtomicU64 = AtomicU64::new(0);
static BATCH_COUNTER: AtomicU64 = AtomicU64::new(0);

/// High-level semantic state of a subagent run for dashboards and orchestrators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    Queued,
    Working,
    Blocked,
    Done,
    Idle,
    Failed,
}

impl AgentState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Working => "working",
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::Idle => "idle",
            Self::Failed => "failed",
        }
    }
}

/// Lifecycle status of a subagent run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    TimedOut,
    Cancelled,
}

impl RunStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::TimedOut | Self::Cancelled
        )
    }
}

/// Serializable point-in-time snapshot of a subagent run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentRunSnapshot {
    pub run_id: String,
    pub batch_id: Option<String>,
    pub target_id: String,
    pub target_kind: String,
    pub model: Option<String>,
    pub role: AgentRole,
    pub prompt: String,
    pub prompt_summary: String,
    pub status: RunStatus,
    pub agent_state: AgentState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    #[serde(default)]
    pub seen: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_stat: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_files: Vec<String>,
    pub started_at_unix_ms: u64,
    pub elapsed_ms: u64,
    pub exit_code: Option<i32>,
    pub turns_used: usize,
    pub output_preview: String,
    pub output_chars: usize,
    pub truncated: bool,
    pub error: Option<String>,
}

/// Live lifecycle event emitted to an optional [`RunEventHook`].
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum RunEvent {
    Started(SubagentRunSnapshot),
    Output { run_id: String, chunk: String },
    Finished(SubagentRunSnapshot),
}

pub type RunEventHook = Arc<dyn Fn(RunEvent) + Send + Sync>;
pub type OutputCallback = Arc<dyn Fn(&str) + Send + Sync>;
pub type ActionCallback = Arc<dyn Fn(RunAction) + Send + Sync>;

/// Structured tool action emitted by a subagent run for UI rendering in the
/// Subagent Monitor (matching the MCP event log row format and expandable details).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunAction {
    pub key: String,
    pub timestamp: String,
    pub level: String,
    pub tool_name: String,
    pub tool_label: String,
    pub args_summary: String,
    pub args_full: String,
    pub result_summary: String,
    pub result_full: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    pub running: bool,
}

/// Lightweight summary of a [`RunAction`] omitting `args_full` and `result_full`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunActionSummary {
    pub key: String,
    pub timestamp: String,
    pub level: String,
    pub tool_name: String,
    pub tool_label: String,
    pub args_summary: String,
    pub result_summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    pub running: bool,
}

impl RunActionSummary {
    pub fn from_action(action: &RunAction) -> Self {
        Self {
            key: action.key.clone(),
            timestamp: action.timestamp.clone(),
            level: action.level.clone(),
            tool_name: action.tool_name.clone(),
            tool_label: action.tool_label.clone(),
            args_summary: action.args_summary.clone(),
            result_summary: action.result_summary.clone(),
            duration_ms: action.duration_ms,
            running: action.running,
        }
    }
}

/// Lightweight summary of a subagent run omitting the full `prompt` and
/// `args_full` / `result_full` action payloads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentRunSummary {
    pub run_id: String,
    pub batch_id: Option<String>,
    pub target_id: String,
    pub target_kind: String,
    pub model: Option<String>,
    pub role: AgentRole,
    pub prompt_summary: String,
    pub status: RunStatus,
    pub agent_state: AgentState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    #[serde(default)]
    pub seen: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_stat: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_files: Vec<String>,
    pub started_at_unix_ms: u64,
    pub elapsed_ms: u64,
    pub exit_code: Option<i32>,
    pub turns_used: usize,
    pub output_preview: String,
    pub output_chars: usize,
    pub truncated: bool,
    pub error: Option<String>,
    pub actions_total: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions_tail: Vec<RunActionSummary>,
}

/// Paginated slice of a run's captured output.
#[derive(Debug, Clone, Serialize)]
pub struct RunOutputPage {
    pub run: SubagentRunSnapshot,
    pub output: String,
    pub next_cursor: Option<usize>,
    pub truncated: bool,
}

#[derive(Debug)]
struct RunState {
    status: RunStatus,
    exit_code: Option<i32>,
    turns_used: usize,
    output: String,
    output_chars: usize,
    char_byte_offsets: Vec<usize>,
    truncated: bool,
    error: Option<String>,
    finished_elapsed_ms: Option<u64>,
    blocked_reason: Option<String>,
    seen: bool,
    worktree_path: Option<String>,
    worktree_branch: Option<String>,
    diff_stat: Option<String>,
    changed_files: Vec<String>,
    actions: Vec<RunAction>,
}

/// Handle to a single tracked run inside [`RunManager`].
pub struct RunEntry {
    pub run_id: String,
    pub batch_id: Option<String>,
    pub target_id: String,
    pub target_kind: String,
    pub model: Option<String>,
    pub role: AgentRole,
    pub prompt: String,
    pub prompt_summary: String,
    pub started_at_unix_ms: u64,
    started_at: Instant,
    cancel: Arc<AtomicBool>,
    state: Mutex<RunState>,
    finished_cv: Condvar,
}

impl RunEntry {
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    pub fn set_worktree_info(&self, path: String, branch: String) {
        let mut st = lock_or_recover(&self.state);
        st.worktree_path = Some(path);
        st.worktree_branch = Some(branch);
    }

    pub fn set_worktree_diff_summary(&self, diff_stat: String, changed_files: Vec<String>) {
        let mut st = lock_or_recover(&self.state);
        st.diff_stat = Some(diff_stat);
        st.changed_files = changed_files;
    }

    pub fn set_blocked_reason(&self, reason: String) {
        let mut st = lock_or_recover(&self.state);
        let trimmed = reason.trim();
        if !trimmed.is_empty() {
            st.blocked_reason = Some(trimmed.to_string());
        }
    }

    fn resolve_elapsed_and_agent_state(&self, st: &RunState) -> (u64, AgentState) {
        let elapsed_ms = st
            .finished_elapsed_ms
            .unwrap_or_else(|| self.started_at.elapsed().as_millis() as u64);
        let agent_state = match st.status {
            RunStatus::Queued => AgentState::Queued,
            RunStatus::Running => AgentState::Working,
            RunStatus::Succeeded => {
                if st.seen {
                    AgentState::Idle
                } else {
                    AgentState::Done
                }
            }
            RunStatus::Failed if st.blocked_reason.is_some() => AgentState::Blocked,
            RunStatus::Failed | RunStatus::TimedOut | RunStatus::Cancelled => AgentState::Failed,
        };
        (elapsed_ms, agent_state)
    }

    fn snapshot_from_state(&self, st: &RunState) -> SubagentRunSnapshot {
        let (elapsed_ms, agent_state) = self.resolve_elapsed_and_agent_state(st);
        SubagentRunSnapshot {
            run_id: self.run_id.clone(),
            batch_id: self.batch_id.clone(),
            target_id: self.target_id.clone(),
            target_kind: self.target_kind.clone(),
            model: self.model.clone(),
            role: self.role,
            prompt: self.prompt.clone(),
            prompt_summary: self.prompt_summary.clone(),
            status: st.status,
            agent_state,
            blocked_reason: st.blocked_reason.clone(),
            seen: st.seen,
            worktree_path: st.worktree_path.clone(),
            worktree_branch: st.worktree_branch.clone(),
            diff_stat: st.diff_stat.clone(),
            changed_files: st.changed_files.clone(),
            started_at_unix_ms: self.started_at_unix_ms,
            elapsed_ms,
            exit_code: st.exit_code,
            turns_used: st.turns_used,
            output_preview: preview_text(&st.output, PREVIEW_MAX_CHARS),
            output_chars: st.output_chars,
            truncated: st.truncated,
            error: st.error.clone(),
        }
    }

    fn summary_from_state(&self, st: &RunState, max_actions_tail: usize) -> SubagentRunSummary {
        let (elapsed_ms, agent_state) = self.resolve_elapsed_and_agent_state(st);
        let actions_total = st.actions.len();
        let actions_tail = if max_actions_tail == 0 || st.actions.is_empty() {
            Vec::new()
        } else {
            let start = st.actions.len().saturating_sub(max_actions_tail);
            st.actions[start..]
                .iter()
                .map(RunActionSummary::from_action)
                .collect()
        };
        SubagentRunSummary {
            run_id: self.run_id.clone(),
            batch_id: self.batch_id.clone(),
            target_id: self.target_id.clone(),
            target_kind: self.target_kind.clone(),
            model: self.model.clone(),
            role: self.role,
            prompt_summary: self.prompt_summary.clone(),
            status: st.status,
            agent_state,
            blocked_reason: st.blocked_reason.clone(),
            seen: st.seen,
            worktree_path: st.worktree_path.clone(),
            worktree_branch: st.worktree_branch.clone(),
            diff_stat: st.diff_stat.clone(),
            changed_files: st.changed_files.clone(),
            started_at_unix_ms: self.started_at_unix_ms,
            elapsed_ms,
            exit_code: st.exit_code,
            turns_used: st.turns_used,
            output_preview: preview_text(&st.output, PREVIEW_MAX_CHARS),
            output_chars: st.output_chars,
            truncated: st.truncated,
            error: st.error.clone(),
            actions_total,
            actions_tail,
        }
    }

    pub fn snapshot(&self) -> SubagentRunSnapshot {
        let st = lock_or_recover(&self.state);
        self.snapshot_from_state(&st)
    }

    pub fn summary(&self, max_actions_tail: usize) -> SubagentRunSummary {
        let st = lock_or_recover(&self.state);
        self.summary_from_state(&st, max_actions_tail)
    }

    pub fn wait_for_finish(&self, timeout: Duration) -> SubagentRunSnapshot {
        let st = lock_or_recover(&self.state);
        let st = if !st.status.is_terminal() {
            self.finished_cv
                .wait_timeout_while(st, timeout, |s| !s.status.is_terminal())
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0
        } else {
            st
        };
        self.snapshot_from_state(&st)
    }

    pub fn read_actions(&self) -> Vec<RunAction> {
        lock_or_recover(&self.state).actions.clone()
    }

    pub fn read_action_summaries(&self, max_tail: usize) -> Vec<RunActionSummary> {
        if max_tail == 0 {
            return Vec::new();
        }
        let st = lock_or_recover(&self.state);
        let start = st.actions.len().saturating_sub(max_tail);
        st.actions[start..]
            .iter()
            .map(RunActionSummary::from_action)
            .collect()
    }

    pub fn read_output_page(&self, cursor: usize, max_chars: usize) -> RunOutputPage {
        let max_chars = max_chars.max(1);
        let (snapshot, page, next_cursor, page_truncated) = {
            let st = lock_or_recover(&self.state);
            let total = st.output_chars;
            let offset = cursor.min(total);
            let end = offset.saturating_add(max_chars).min(total);
            let chunk = if offset == end {
                String::new()
            } else {
                let start_byte =
                    byte_offset_for_char(&st.output, &st.char_byte_offsets, total, offset);
                let end_byte = if end == total {
                    st.output.len()
                } else if end / OUTPUT_CHAR_CHECKPOINT_STRIDE
                    == offset / OUTPUT_CHAR_CHECKPOINT_STRIDE
                {
                    st.output[start_byte..]
                        .char_indices()
                        .nth(end - offset)
                        .map(|(rel, _)| start_byte + rel)
                        .unwrap_or(st.output.len())
                } else {
                    byte_offset_for_char(&st.output, &st.char_byte_offsets, total, end)
                };
                st.output[start_byte..end_byte].to_string()
            };
            let next = if end < total { Some(end) } else { None };
            let snap = self.snapshot_from_state(&st);
            (snap, chunk, next, next.is_some() || st.truncated)
        };

        RunOutputPage {
            run: snapshot,
            output: page,
            next_cursor,
            truncated: page_truncated,
        }
    }
}

struct SlotState {
    active: usize,
    limit: usize,
}

/// Concurrency-bounded registry of recent subagent runs.
pub struct RunManager {
    runs: Mutex<VecDeque<Arc<RunEntry>>>,
    slots: Mutex<SlotState>,
    slot_cv: Condvar,
    hook: Mutex<Option<RunEventHook>>,
    notify: Notify,
}

impl Default for RunManager {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_PARALLEL_RUNS)
    }
}

impl RunManager {
    pub fn new(max_parallel_runs: usize) -> Self {
        Self {
            runs: Mutex::new(VecDeque::new()),
            slots: Mutex::new(SlotState {
                active: 0,
                limit: max_parallel_runs.clamp(1, MAX_PARALLEL_RUNS_CAP),
            }),
            slot_cv: Condvar::new(),
            hook: Mutex::new(None),
            notify: Notify::new(),
        }
    }

    pub fn set_max_parallel_runs(&self, limit: usize) {
        let mut slots = lock_or_recover(&self.slots);
        slots.limit = limit.clamp(1, MAX_PARALLEL_RUNS_CAP);
        self.slot_cv.notify_all();
    }

    pub fn set_event_hook(&self, hook: Option<RunEventHook>) {
        let mut guard = lock_or_recover(&self.hook);
        *guard = hook;
    }

    fn emit(&self, event: RunEvent) {
        let hook = lock_or_recover(&self.hook).clone();
        if let Some(cb) = hook {
            cb(event);
        }
    }

    pub fn new_batch_id() -> String {
        let seq = BATCH_COUNTER.fetch_add(1, Ordering::Relaxed);
        let ts = now_unix_ms();
        format!("batch-{ts:x}-{seq:x}")
    }

    /// Register a new run in `Queued` state inside the bounded ring buffer.
    pub fn register_run(
        &self,
        batch_id: Option<String>,
        target_id: String,
        target_kind: String,
        model: Option<String>,
        role: AgentRole,
        prompt: &str,
    ) -> Result<Arc<RunEntry>, String> {
        let seq = RUN_COUNTER.fetch_add(1, Ordering::Relaxed);
        let ts = now_unix_ms();
        let run_id = format!("run-{ts:x}-{seq:x}");
        let entry = Arc::new(RunEntry {
            run_id,
            batch_id,
            target_id,
            target_kind,
            model,
            role,
            prompt: prompt.to_string(),
            prompt_summary: preview_text(prompt, 120),
            started_at_unix_ms: ts,
            started_at: Instant::now(),
            cancel: Arc::new(AtomicBool::new(false)),
            state: Mutex::new(RunState {
                status: RunStatus::Queued,
                exit_code: None,
                turns_used: 0,
                output: String::new(),
                output_chars: 0,
                char_byte_offsets: Vec::new(),
                truncated: false,
                error: None,
                finished_elapsed_ms: None,
                blocked_reason: None,
                seen: false,
                worktree_path: None,
                worktree_branch: None,
                diff_stat: None,
                changed_files: Vec::new(),
                actions: Vec::new(),
            }),
            finished_cv: Condvar::new(),
        });

        let mut runs = lock_or_recover(&self.runs);
        while runs.len() >= MAX_RUNS {
            let Some(idx) = runs.iter().position(|r| r.snapshot().status.is_terminal()) else {
                return Err(format!(
                    "too many active subagent runs (ring buffer cap {MAX_RUNS})"
                ));
            };
            runs.remove(idx);
        }
        runs.push_back(Arc::clone(&entry));
        Ok(entry)
    }

    /// Block until a concurrency slot is available (or the run is cancelled).
    /// Returns `Some(SlotGuard)` if acquired, or `None` if cancelled while queued.
    pub fn acquire_slot<'a>(&'a self, entry: &RunEntry) -> Option<SlotGuard<'a>> {
        let mut slots = lock_or_recover(&self.slots);
        loop {
            if entry.is_cancelled() {
                drop(slots);
                self.finish_run(
                    entry,
                    RunStatus::Cancelled,
                    None,
                    0,
                    None,
                    false,
                    Some("cancelled while queued".to_string()),
                );
                return None;
            }
            if slots.active < slots.limit {
                slots.active += 1;
                drop(slots);
                self.mark_running(entry);
                return Some(SlotGuard { manager: self });
            }
            slots = self
                .slot_cv
                .wait(slots)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    fn mark_running(&self, entry: &RunEntry) {
        let snap = {
            let mut st = lock_or_recover(&entry.state);
            if st.status == RunStatus::Queued {
                st.status = RunStatus::Running;
            }
            drop(st);
            entry.snapshot()
        };
        self.emit(RunEvent::Started(snap));
    }

    pub fn append_output(&self, entry: &RunEntry, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        {
            let mut st = lock_or_recover(&entry.state);
            let remaining_bytes = MAX_OUTPUT_BYTES_STORED.saturating_sub(st.output.len());
            if remaining_bytes == 0 {
                st.truncated = true;
            } else if chunk.len() <= remaining_bytes {
                push_output_text(&mut st, chunk);
            } else {
                let prefix = truncate_str_to_bytes(chunk, remaining_bytes);
                push_output_text(&mut st, prefix);
                st.truncated = true;
            }
        }
        self.emit(RunEvent::Output {
            run_id: entry.run_id.clone(),
            chunk: chunk.to_string(),
        });
    }

    /// Record or update a structured subagent tool action, collapsing paired
    /// `RUN` -> `TOOL`/`ERR` events into a single row while capping stored
    /// `args_full` / `result_full` payloads to [`MAX_ACTION_DETAIL_BYTES`].
    pub fn record_action(&self, entry: &RunEntry, mut action: RunAction) {
        action.args_full = cap_string_bytes(action.args_full, MAX_ACTION_DETAIL_BYTES);
        action.result_full = cap_string_bytes(action.result_full, MAX_ACTION_DETAIL_BYTES);
        let mut st = lock_or_recover(&entry.state);
        let existing_idx = if !action.key.is_empty() {
            st.actions.iter().rposition(|a| a.key == action.key)
        } else if !action.running {
            let by_name = st.actions.iter().rposition(|a| {
                a.running
                    && a.tool_name == action.tool_name
                    && (action.args_summary.is_empty()
                        || a.args_summary.is_empty()
                        || a.args_summary == action.args_summary)
            });
            // Harnesses such as dsh omit the tool name on `tool_result`; fall
            // back to the most recent running row so generic completion events
            // still collapse into their `RUN` row in place.
            by_name.or_else(|| {
                if action.tool_name == "tool" {
                    st.actions.iter().rposition(|a| a.running)
                } else {
                    None
                }
            })
        } else {
            None
        };

        if let Some(idx) = existing_idx {
            let existing = &mut st.actions[idx];
            existing.timestamp = action.timestamp;
            existing.level = action.level;
            existing.running = action.running;
            if !action.args_summary.is_empty() {
                existing.args_summary = action.args_summary;
            }
            if !action.args_full.is_empty() {
                existing.args_full = action.args_full;
            }
            if !action.result_summary.is_empty() {
                existing.result_summary = action.result_summary;
            }
            if !action.result_full.is_empty() {
                existing.result_full = action.result_full;
            }
            if action.duration_ms.is_some() {
                existing.duration_ms = action.duration_ms;
            }
        } else if st.actions.len() < MAX_RUN_ACTIONS_STORED {
            st.actions.push(action);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn finish_run(
        &self,
        entry: &RunEntry,
        status: RunStatus,
        exit_code: Option<i32>,
        turns_used: usize,
        final_output: Option<String>,
        truncated: bool,
        error: Option<String>,
    ) {
        let snap = {
            let mut st = lock_or_recover(&entry.state);
            if st.status.is_terminal() {
                return;
            }
            st.status = status;
            st.exit_code = exit_code;
            st.turns_used = turns_used;
            if let Some(out) = final_output {
                if !out.is_empty() {
                    replace_output_text(&mut st, out);
                }
            }
            st.truncated = st.truncated || truncated;
            st.error = error;
            st.finished_elapsed_ms = Some(entry.started_at.elapsed().as_millis() as u64);
            for act in &mut st.actions {
                if act.running {
                    act.running = false;
                    if act.level == "RUN" {
                        act.level = if status == RunStatus::Succeeded {
                            "TOOL".to_string()
                        } else {
                            "ERR".to_string()
                        };
                    }
                }
            }
            drop(st);
            entry.finished_cv.notify_all();
            if status.is_terminal() {
                self.notify.notify_waiters();
            }
            entry.snapshot()
        };
        self.emit(RunEvent::Finished(snap));
    }

    pub fn get(&self, run_id: &str) -> Option<Arc<RunEntry>> {
        let runs = lock_or_recover(&self.runs);
        runs.iter().find(|r| r.run_id == run_id).map(Arc::clone)
    }

    pub fn list_runs(&self, limit: usize, batch_id: Option<&str>) -> Vec<SubagentRunSnapshot> {
        let runs = lock_or_recover(&self.runs);
        runs.iter()
            .rev()
            .filter(|r| match batch_id {
                Some(bid) => r.batch_id.as_deref() == Some(bid),
                None => true,
            })
            .take(limit.max(1))
            .map(|r| r.snapshot())
            .collect()
    }

    /// Return lightweight summaries for the newest `limit` runs, including up
    /// to `max_actions_tail` recent action summaries per run without cloning
    /// full prompts or `args_full` / `result_full` payloads.
    pub fn list_run_summaries(
        &self,
        limit: usize,
        max_actions_tail: usize,
    ) -> Vec<SubagentRunSummary> {
        let runs = lock_or_recover(&self.runs);
        runs.iter()
            .rev()
            .take(limit.max(1))
            .map(|r| r.summary(max_actions_tail))
            .collect()
    }

    pub fn run_ids_for_batch(&self, batch_id: &str) -> Vec<String> {
        let runs = lock_or_recover(&self.runs);
        runs.iter()
            .filter(|r| r.batch_id.as_deref() == Some(batch_id))
            .map(|r| r.run_id.clone())
            .collect()
    }

    fn collect_wait_snapshot(&self, job_ids: &[&str]) -> WaitJobsResult {
        let mut running = Vec::new();
        let mut completed = Vec::new();
        let mut failed = Vec::new();
        let mut blocked = Vec::new();
        let mut missing = Vec::new();
        let mut jobs = Vec::new();

        let entries: Vec<(&str, Option<Arc<RunEntry>>)> = {
            let runs = lock_or_recover(&self.runs);
            job_ids
                .iter()
                .map(|id| {
                    let found = runs.iter().find(|r| r.run_id == *id).map(Arc::clone);
                    (*id, found)
                })
                .collect()
        };

        for (id, entry_opt) in entries {
            let Some(entry) = entry_opt else {
                missing.push(id.to_string());
                continue;
            };
            let snap = entry.snapshot();
            match snap.status {
                RunStatus::Queued | RunStatus::Running => {
                    running.push(snap.run_id);
                }
                RunStatus::Succeeded => {
                    completed.push(snap.run_id.clone());
                    jobs.push(snap);
                }
                RunStatus::Failed | RunStatus::TimedOut | RunStatus::Cancelled => {
                    if snap.agent_state == AgentState::Blocked {
                        blocked.push(snap.run_id.clone());
                    }
                    failed.push(snap.run_id.clone());
                    jobs.push(snap);
                }
            }
        }

        let all_done = running.is_empty();
        WaitJobsResult {
            all_done,
            timed_out: false,
            running,
            completed,
            failed,
            blocked,
            missing,
            jobs,
        }
    }

    /// Wait asynchronously for a set of jobs using `tokio::sync::Notify` for instant wakeup.
    ///
    /// - `WaitMode::All`: returns immediately once every requested job is in a terminal state
    ///   (or missing).
    /// - `WaitMode::Any`: returns immediately once at least one requested job is in a terminal
    ///   state (or missing).
    /// - Clamps `wait_ms` to [`MAX_WAIT_MS`] (50_000 ms) so MCP calls stay under client deadlines.
    pub async fn wait_jobs(
        &self,
        job_ids: &[String],
        mode: WaitMode,
        wait_ms: u64,
    ) -> WaitJobsResult {
        let clamped_ms = wait_ms.min(MAX_WAIT_MS);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(clamped_ms);

        let mut unique_ids: Vec<&str> = Vec::with_capacity(job_ids.len());
        for id in job_ids {
            let trimmed = id.trim();
            if !trimmed.is_empty() && !unique_ids.contains(&trimmed) {
                unique_ids.push(trimmed);
            }
        }

        let is_satisfied = |snap: &WaitJobsResult| -> bool {
            match mode {
                WaitMode::All => snap.running.is_empty(),
                WaitMode::Any => {
                    unique_ids.is_empty()
                        || !snap.completed.is_empty()
                        || !snap.failed.is_empty()
                        || !snap.blocked.is_empty()
                        || !snap.missing.is_empty()
                }
            }
        };

        loop {
            // Register the Notify waiter BEFORE checking job states to avoid missed-wakeup races.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let mut snap = self.collect_wait_snapshot(&unique_ids);
            if is_satisfied(&snap) {
                snap.timed_out = false;
                return snap;
            }

            let now = tokio::time::Instant::now();
            if now >= deadline {
                snap.timed_out = true;
                return snap;
            }

            let remaining = deadline.saturating_duration_since(now);
            if tokio::time::timeout(remaining, notified).await.is_err() {
                let mut final_snap = self.collect_wait_snapshot(&unique_ids);
                final_snap.timed_out = !is_satisfied(&final_snap);
                return final_snap;
            }
        }
    }

    /// Wait asynchronously for a single run to reach a terminal state using `tokio::sync::Notify`.
    pub async fn wait_for_run_async(
        &self,
        run_id: &str,
        wait_ms: u64,
    ) -> Result<SubagentRunSnapshot, String> {
        let entry = self
            .get(run_id)
            .ok_or_else(|| format!("subagent run not found: {run_id}"))?;
        let clamped_ms = wait_ms.min(MAX_WAIT_MS);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(clamped_ms);

        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let snap = entry.snapshot();
            if snap.status.is_terminal() {
                return Ok(snap);
            }

            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Ok(snap);
            }

            let remaining = deadline.saturating_duration_since(now);
            if tokio::time::timeout(remaining, notified).await.is_err() {
                return Ok(entry.snapshot());
            }
        }
    }

    /// Wait asynchronously for all runs in a batch to reach a terminal state using `tokio::sync::Notify`.
    pub async fn wait_for_batch_async(
        &self,
        batch_id: &str,
        wait_ms: u64,
    ) -> Result<Vec<SubagentRunSnapshot>, String> {
        let entries: Vec<Arc<RunEntry>> = {
            let runs = lock_or_recover(&self.runs);
            runs.iter()
                .filter(|r| r.batch_id.as_deref() == Some(batch_id))
                .map(Arc::clone)
                .collect()
        };
        if entries.is_empty() {
            return Err(format!("subagent batch not found: {batch_id}"));
        }
        let clamped_ms = wait_ms.min(MAX_WAIT_MS);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(clamped_ms);

        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let snapshots: Vec<SubagentRunSnapshot> =
                entries.iter().map(|e| e.snapshot()).collect();
            if snapshots.iter().all(|s| s.status.is_terminal()) {
                return Ok(snapshots);
            }

            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Ok(snapshots);
            }

            let remaining = deadline.saturating_duration_since(now);
            if tokio::time::timeout(remaining, notified).await.is_err() {
                return Ok(entries.iter().map(|e| e.snapshot()).collect());
            }
        }
    }

    pub fn wait_for_run(
        &self,
        run_id: &str,
        timeout: Duration,
    ) -> Result<SubagentRunSnapshot, String> {
        let entry = self
            .get(run_id)
            .ok_or_else(|| format!("subagent run not found: {run_id}"))?;
        Ok(entry.wait_for_finish(timeout))
    }

    pub fn wait_for_batch(
        &self,
        batch_id: &str,
        timeout: Duration,
    ) -> Result<Vec<SubagentRunSnapshot>, String> {
        let entries: Vec<Arc<RunEntry>> = {
            let runs = lock_or_recover(&self.runs);
            runs.iter()
                .filter(|r| r.batch_id.as_deref() == Some(batch_id))
                .map(Arc::clone)
                .collect()
        };
        if entries.is_empty() {
            return Err(format!("subagent batch not found: {batch_id}"));
        }
        let deadline = Instant::now() + timeout;
        let mut results = Vec::with_capacity(entries.len());
        for entry in entries {
            let remaining = deadline.saturating_duration_since(Instant::now());
            results.push(entry.wait_for_finish(remaining));
        }
        Ok(results)
    }

    pub fn read_run_output(
        &self,
        run_id: &str,
        cursor: usize,
        max_chars: usize,
    ) -> Result<RunOutputPage, String> {
        let entry = self
            .get(run_id)
            .ok_or_else(|| format!("subagent run not found: {run_id}"))?;
        Ok(entry.read_output_page(cursor, max_chars))
    }

    pub fn read_run_actions(&self, run_id: &str) -> Vec<RunAction> {
        self.get(run_id)
            .map(|entry| entry.read_actions())
            .unwrap_or_default()
    }

    pub fn cancel_run(&self, run_id: &str) -> Result<SubagentRunSnapshot, String> {
        let entry = self
            .get(run_id)
            .ok_or_else(|| format!("subagent run not found: {run_id}"))?;
        entry.cancel.store(true, Ordering::Release);
        // Wake any queued waiters so a queued run transitions to Cancelled promptly.
        self.slot_cv.notify_all();
        Ok(entry.snapshot())
    }

    pub fn mark_runs_seen(&self, run_ids: &[String]) -> usize {
        let entries: Vec<Arc<RunEntry>> = {
            let runs = lock_or_recover(&self.runs);
            if run_ids.is_empty() {
                runs.iter().map(Arc::clone).collect()
            } else {
                runs.iter()
                    .filter(|r| run_ids.iter().any(|id| id == &r.run_id))
                    .map(Arc::clone)
                    .collect()
            }
        };
        let mut changed = 0usize;
        for entry in entries {
            let mut st = lock_or_recover(&entry.state);
            if run_ids.is_empty() {
                if st.status == RunStatus::Succeeded && !st.seen {
                    st.seen = true;
                    changed += 1;
                }
            } else if !st.seen {
                st.seen = true;
                changed += 1;
            }
        }
        changed
    }

    pub fn active_worktree_paths(&self) -> Vec<PathBuf> {
        let entries: Vec<Arc<RunEntry>> = {
            let runs = lock_or_recover(&self.runs);
            runs.iter().map(Arc::clone).collect()
        };
        entries
            .into_iter()
            .filter_map(|entry| {
                let st = lock_or_recover(&entry.state);
                st.worktree_path
                    .as_deref()
                    .filter(|p| !p.is_empty())
                    .map(PathBuf::from)
            })
            .collect()
    }

    pub fn clear_finished_runs(&self) -> usize {
        let mut runs = lock_or_recover(&self.runs);
        let before = runs.len();
        runs.retain(|r| !r.snapshot().status.is_terminal());
        before - runs.len()
    }

    pub fn counts(&self) -> (usize, usize) {
        let runs = lock_or_recover(&self.runs);
        let total = runs.len();
        let active = runs
            .iter()
            .filter(|r| !r.snapshot().status.is_terminal())
            .count();
        (active, total)
    }
}

/// RAII concurrency permit released on drop.
pub struct SlotGuard<'a> {
    manager: &'a RunManager,
}

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        let mut slots = lock_or_recover(&self.manager.slots);
        slots.active = slots.active.saturating_sub(1);
        self.manager.slot_cv.notify_one();
    }
}

fn record_char_checkpoints(
    checkpoints: &mut Vec<usize>,
    base_byte: usize,
    base_char: usize,
    text: &str,
) -> usize {
    if text.is_empty() {
        return base_char;
    }
    if text.is_ascii() {
        let mut next_checkpoint = if base_char == 0 {
            0
        } else {
            ((base_char - 1) / OUTPUT_CHAR_CHECKPOINT_STRIDE + 1) * OUTPUT_CHAR_CHECKPOINT_STRIDE
        };
        let new_total = base_char + text.len();
        while next_checkpoint < new_total {
            checkpoints.push(base_byte + (next_checkpoint - base_char));
            next_checkpoint += OUTPUT_CHAR_CHECKPOINT_STRIDE;
        }
        new_total
    } else {
        let mut char_idx = base_char;
        for (rel_byte, _) in text.char_indices() {
            if char_idx.is_multiple_of(OUTPUT_CHAR_CHECKPOINT_STRIDE) {
                checkpoints.push(base_byte + rel_byte);
            }
            char_idx += 1;
        }
        char_idx
    }
}

fn push_output_text(st: &mut RunState, text: &str) {
    if text.is_empty() {
        return;
    }
    let base_byte = st.output.len();
    let new_total =
        record_char_checkpoints(&mut st.char_byte_offsets, base_byte, st.output_chars, text);
    st.output.push_str(text);
    st.output_chars = new_total;
}

fn replace_output_text(st: &mut RunState, mut out: String) {
    st.output.clear();
    st.output_chars = 0;
    st.char_byte_offsets.clear();
    if out.len() > MAX_OUTPUT_BYTES_STORED {
        let valid_len = truncate_str_to_bytes(&out, MAX_OUTPUT_BYTES_STORED).len();
        out.truncate(valid_len);
        st.truncated = true;
    }
    st.output_chars = record_char_checkpoints(&mut st.char_byte_offsets, 0, 0, &out);
    st.output = out;
}

fn byte_offset_for_char(
    output: &str,
    checkpoints: &[usize],
    total_chars: usize,
    target_char: usize,
) -> usize {
    if target_char >= total_chars {
        return output.len();
    }
    let cp_idx = target_char / OUTPUT_CHAR_CHECKPOINT_STRIDE;
    let base_char = cp_idx * OUTPUT_CHAR_CHECKPOINT_STRIDE;
    let base_byte = checkpoints.get(cp_idx).copied().unwrap_or(0);
    let rem = target_char - base_char;
    if rem == 0 {
        return base_byte;
    }
    output[base_byte..]
        .char_indices()
        .nth(rem)
        .map(|(rel, _)| base_byte + rel)
        .unwrap_or(output.len())
}

fn truncate_str_to_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn cap_string_bytes(s: String, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s;
    }
    const SUFFIX: &str = "\n... [truncated]";
    if max_bytes <= SUFFIX.len() {
        return truncate_str_to_bytes(&s, max_bytes).to_string();
    }
    let prefix = truncate_str_to_bytes(&s, max_bytes - SUFFIX.len());
    // Allocate a tightly sized buffer so large dropped payloads release heap memory.
    let mut out = String::with_capacity(prefix.len() + SUFFIX.len());
    out.push_str(prefix);
    out.push_str(SUFFIX);
    out
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn preview_text(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut out = String::with_capacity(max_chars + 4);
    let mut char_count = 0usize;
    let mut truncated = false;
    let mut trunc_byte_idx = 0usize;
    let ellipsis_limit = max_chars.saturating_sub(3);

    for (idx, word) in text.split_whitespace().enumerate() {
        if idx > 0 {
            if char_count == max_chars {
                truncated = true;
                break;
            }
            out.push(' ');
            char_count += 1;
            if max_chars > 3 && char_count == ellipsis_limit {
                trunc_byte_idx = out.len();
            }
        }
        for ch in word.chars() {
            if char_count == max_chars {
                truncated = true;
                break;
            }
            out.push(ch);
            char_count += 1;
            if max_chars > 3 && char_count == ellipsis_limit {
                trunc_byte_idx = out.len();
            }
        }
        if truncated {
            break;
        }
    }

    if truncated && max_chars > 3 {
        out.truncate(trunc_byte_idx);
        out.push_str("...");
    }
    out
}

fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_for_finish_returns_immediately_when_already_succeeded() {
        let mgr = RunManager::new(2);
        let entry = mgr
            .register_run(
                None,
                "target-1".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Coding,
                "test succeeded run",
            )
            .expect("register_run should succeed");

        mgr.finish_run(
            &entry,
            RunStatus::Succeeded,
            Some(0),
            2,
            Some("all good".to_string()),
            false,
            None,
        );

        let start = Instant::now();
        let snap = entry.wait_for_finish(Duration::from_secs(5));
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "wait_for_finish should return immediately for an already-succeeded run"
        );
        assert_eq!(snap.status, RunStatus::Succeeded);
        assert_eq!(snap.exit_code, Some(0));
        assert_eq!(snap.turns_used, 2);
        assert_eq!(snap.output_preview, "all good");
        assert!(snap.error.is_none());
    }

    #[test]
    fn wait_for_finish_returns_immediately_when_already_failed() {
        let mgr = RunManager::new(2);
        let entry = mgr
            .register_run(
                None,
                "target-2".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Coding,
                "test failed run",
            )
            .expect("register_run should succeed");

        mgr.finish_run(
            &entry,
            RunStatus::Failed,
            Some(1),
            1,
            None,
            false,
            Some("boom".to_string()),
        );

        let start = Instant::now();
        let snap = mgr
            .wait_for_run(&entry.run_id, Duration::from_secs(5))
            .expect("wait_for_run should succeed");
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "wait_for_run should return immediately for an already-failed run"
        );
        assert_eq!(snap.status, RunStatus::Failed);
        assert_eq!(snap.exit_code, Some(1));
        assert_eq!(snap.error.as_deref(), Some("boom"));
    }

    #[test]
    fn wait_for_batch_returns_immediately_for_already_terminal_runs() {
        let mgr = RunManager::new(4);
        let batch_id = RunManager::new_batch_id();

        let ok_entry = mgr
            .register_run(
                Some(batch_id.clone()),
                "target-ok".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Coding,
                "batch run ok",
            )
            .expect("register ok_entry");
        let err_entry = mgr
            .register_run(
                Some(batch_id.clone()),
                "target-err".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Review,
                "batch run err",
            )
            .expect("register err_entry");

        mgr.finish_run(
            &ok_entry,
            RunStatus::Succeeded,
            Some(0),
            1,
            Some("ok output".to_string()),
            false,
            None,
        );
        mgr.finish_run(
            &err_entry,
            RunStatus::Failed,
            Some(2),
            1,
            None,
            false,
            Some("failed output".to_string()),
        );

        let start = Instant::now();
        let snapshots = mgr
            .wait_for_batch(&batch_id, Duration::from_secs(5))
            .expect("wait_for_batch should succeed");
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "wait_for_batch should return immediately when all runs are already terminal"
        );
        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[0].run_id, ok_entry.run_id);
        assert_eq!(snapshots[0].status, RunStatus::Succeeded);
        assert_eq!(snapshots[1].run_id, err_entry.run_id);
        assert_eq!(snapshots[1].status, RunStatus::Failed);
        assert_eq!(snapshots[1].error.as_deref(), Some("failed output"));
    }

    #[test]
    fn wait_for_finish_wakes_when_finished_from_another_thread() {
        let mgr = Arc::new(RunManager::new(2));
        let entry = mgr
            .register_run(
                None,
                "target-async".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Coding,
                "async finish",
            )
            .expect("register_run should succeed");

        let mgr_bg = Arc::clone(&mgr);
        let entry_bg = Arc::clone(&entry);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            mgr_bg.finish_run(
                &entry_bg,
                RunStatus::Succeeded,
                Some(0),
                1,
                Some("done".to_string()),
                false,
                None,
            );
        });

        let snap = entry.wait_for_finish(Duration::from_secs(5));
        handle.join().expect("background thread should join");
        assert_eq!(snap.status, RunStatus::Succeeded);
        assert_eq!(snap.output_preview, "done");
    }

    #[test]
    fn preview_text_collapses_whitespace_and_truncates_utf8() {
        assert_eq!(preview_text("  hello \n\t  world  ", 20), "hello world");
        assert_eq!(preview_text("hello world", 11), "hello world");
        assert_eq!(preview_text("hello   world!", 11), "hello wo...");
        assert_eq!(preview_text("hello world", 5), "he...");
        assert_eq!(preview_text("hello", 3), "hel");
        assert_eq!(preview_text("hello", 0), "");
        assert_eq!(preview_text("   \n\t ", 10), "");
        assert_eq!(preview_text("🦀🦀🦀🦀🦀", 4), "🦀...");
    }

    #[test]
    fn read_output_page_slices_ascii_and_utf8_boundaries() {
        let mgr = RunManager::new(2);
        let entry = mgr
            .register_run(
                None,
                "target-page".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Coding,
                "pagination test",
            )
            .expect("register_run should succeed");
        mgr.append_output(&entry, "a🦀b🎉cdef");

        let p1 = entry.read_output_page(0, 3);
        assert_eq!(p1.output, "a🦀b");
        assert_eq!(p1.next_cursor, Some(3));
        assert!(p1.truncated);

        let p2 = entry.read_output_page(3, 4);
        assert_eq!(p2.output, "🎉cde");
        assert_eq!(p2.next_cursor, Some(7));
        assert!(p2.truncated);

        let p3 = entry.read_output_page(7, 10);
        assert_eq!(p3.output, "f");
        assert_eq!(p3.next_cursor, None);
        assert!(!p3.truncated);

        let p_end = entry.read_output_page(99, 10);
        assert_eq!(p_end.output, "");
        assert_eq!(p_end.next_cursor, None);
    }

    #[tokio::test]
    async fn wait_all_wakes_immediately_when_last_job_finishes() {
        let mgr = Arc::new(RunManager::new(4));
        let j1 = mgr
            .register_run(
                None,
                "target-1".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Coding,
                "job 1",
            )
            .expect("register j1");
        let j2 = mgr
            .register_run(
                None,
                "target-2".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Coding,
                "job 2",
            )
            .expect("register j2");

        let mgr_bg = Arc::clone(&mgr);
        let j1_bg = Arc::clone(&j1);
        let j2_bg = Arc::clone(&j2);
        let finisher = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            mgr_bg.finish_run(
                &j1_bg,
                RunStatus::Succeeded,
                Some(0),
                1,
                Some("first done".to_string()),
                false,
                None,
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
            mgr_bg.finish_run(
                &j2_bg,
                RunStatus::Succeeded,
                Some(0),
                1,
                Some("second done".to_string()),
                false,
                None,
            );
        });

        let start = Instant::now();
        let res = mgr
            .wait_jobs(
                &[j1.run_id.clone(), j2.run_id.clone()],
                WaitMode::All,
                10_000,
            )
            .await;
        finisher.await.expect("finisher task should join");

        assert!(
            start.elapsed() < Duration::from_secs(1),
            "wait_all should wake immediately via Notify, took {:?}",
            start.elapsed()
        );
        assert!(res.all_done);
        assert!(!res.timed_out);
        assert!(res.running.is_empty());
        assert_eq!(res.completed, vec![j1.run_id.clone(), j2.run_id.clone()]);
        assert!(res.failed.is_empty());
        assert!(res.missing.is_empty());
        assert_eq!(res.jobs.len(), 2);
    }

    #[tokio::test]
    async fn wait_any_wakes_immediately_when_first_job_finishes() {
        let mgr = Arc::new(RunManager::new(4));
        let j1 = mgr
            .register_run(
                None,
                "target-1".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Coding,
                "fast job",
            )
            .expect("register j1");
        let j2 = mgr
            .register_run(
                None,
                "target-2".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Coding,
                "slow job",
            )
            .expect("register j2");

        let mgr_bg = Arc::clone(&mgr);
        let j1_bg = Arc::clone(&j1);
        let finisher = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            mgr_bg.finish_run(
                &j1_bg,
                RunStatus::Succeeded,
                Some(0),
                1,
                Some("fast output".to_string()),
                false,
                None,
            );
        });

        let start = Instant::now();
        let res = mgr
            .wait_jobs(
                &[j1.run_id.clone(), j2.run_id.clone()],
                WaitMode::Any,
                10_000,
            )
            .await;
        finisher.await.expect("finisher task should join");

        assert!(
            start.elapsed() < Duration::from_secs(1),
            "wait_any should wake immediately when first job finishes, took {:?}",
            start.elapsed()
        );
        assert!(!res.all_done);
        assert!(!res.timed_out);
        assert_eq!(res.completed, vec![j1.run_id.clone()]);
        assert_eq!(res.running, vec![j2.run_id.clone()]);
        assert!(res.failed.is_empty());
        assert!(res.missing.is_empty());
        assert_eq!(res.jobs.len(), 1);
        assert_eq!(res.jobs[0].run_id, j1.run_id);
    }

    #[tokio::test]
    async fn wait_jobs_timeout_returns_accurate_lists() {
        let mgr = RunManager::new(4);
        let done_job = mgr
            .register_run(
                None,
                "target-done".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Coding,
                "already done",
            )
            .expect("register done_job");
        let failed_job = mgr
            .register_run(
                None,
                "target-failed".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Review,
                "already failed",
            )
            .expect("register failed_job");
        let running_job = mgr
            .register_run(
                None,
                "target-running".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Coding,
                "still running",
            )
            .expect("register running_job");

        mgr.finish_run(
            &done_job,
            RunStatus::Succeeded,
            Some(0),
            1,
            Some("ok".to_string()),
            false,
            None,
        );
        mgr.finish_run(
            &failed_job,
            RunStatus::Failed,
            Some(1),
            1,
            None,
            false,
            Some("err".to_string()),
        );

        let missing_id = "run-does-not-exist".to_string();
        let res = mgr
            .wait_jobs(
                &[
                    done_job.run_id.clone(),
                    failed_job.run_id.clone(),
                    running_job.run_id.clone(),
                    missing_id.clone(),
                ],
                WaitMode::All,
                40,
            )
            .await;

        assert!(!res.all_done);
        assert!(res.timed_out);
        assert_eq!(res.running, vec![running_job.run_id.clone()]);
        assert_eq!(res.completed, vec![done_job.run_id.clone()]);
        assert_eq!(res.failed, vec![failed_job.run_id.clone()]);
        assert_eq!(res.missing, vec![missing_id]);
        assert_eq!(res.jobs.len(), 2);
    }

    #[tokio::test]
    async fn wait_ms_clamps_at_50_000() {
        assert_eq!(DEFAULT_WAIT_MS, 45_000);
        assert_eq!(MAX_WAIT_MS, 50_000);
        assert_eq!(clamp_wait_ms(None), 45_000);
        assert_eq!(clamp_wait_ms(Some(0)), 0);
        assert_eq!(clamp_wait_ms(Some(12_345)), 12_345);
        assert_eq!(clamp_wait_ms(Some(50_000)), 50_000);
        assert_eq!(clamp_wait_ms(Some(120_000)), 50_000);
        assert_eq!(clamp_wait_ms(Some(u64::MAX)), 50_000);

        // Passing u64::MAX to wait_jobs must clamp cleanly without Duration overflow.
        let mgr = RunManager::new(2);
        let j1 = mgr
            .register_run(
                None,
                "target-clamp".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Coding,
                "already finished",
            )
            .expect("register j1");
        mgr.finish_run(&j1, RunStatus::Succeeded, Some(0), 1, None, false, None);

        let res = mgr
            .wait_jobs(std::slice::from_ref(&j1.run_id), WaitMode::All, u64::MAX)
            .await;
        assert!(res.all_done);
        assert!(!res.timed_out);
        assert_eq!(res.completed, vec![j1.run_id.clone()]);
    }

    #[tokio::test]
    async fn wait_for_run_async_wakes_immediately_via_notify() {
        let mgr = Arc::new(RunManager::new(2));
        let entry = mgr
            .register_run(
                None,
                "target-single".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Coding,
                "single notify wait",
            )
            .expect("register entry");

        let mgr_bg = Arc::clone(&mgr);
        let entry_bg = Arc::clone(&entry);
        let finisher = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            mgr_bg.finish_run(
                &entry_bg,
                RunStatus::Succeeded,
                Some(0),
                1,
                Some("single done".to_string()),
                false,
                None,
            );
        });

        let start = Instant::now();
        let snap = mgr
            .wait_for_run_async(&entry.run_id, 50_000)
            .await
            .expect("wait_for_run_async should succeed");
        finisher.await.expect("finisher should join");

        assert!(
            start.elapsed() < Duration::from_secs(1),
            "single wait should wake immediately via Notify, took {:?}",
            start.elapsed()
        );
        assert_eq!(snap.status, RunStatus::Succeeded);
        assert_eq!(snap.output_preview, "single done");
    }

    #[test]
    fn agent_state_transitions_and_mark_runs_seen() {
        let mgr = RunManager::new(2);
        let entry = mgr
            .register_run(
                None,
                "target-state".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Coding,
                "lifecycle test",
            )
            .expect("register entry");

        assert_eq!(entry.snapshot().agent_state, AgentState::Queued);
        assert_eq!(entry.snapshot().agent_state.as_str(), "queued");

        let _slot = mgr.acquire_slot(&entry).expect("acquire slot");
        assert_eq!(entry.snapshot().agent_state, AgentState::Working);
        assert_eq!(entry.snapshot().agent_state.as_str(), "working");

        mgr.finish_run(
            &entry,
            RunStatus::Succeeded,
            Some(0),
            1,
            Some("ok".to_string()),
            false,
            None,
        );
        let done_snap = entry.snapshot();
        assert_eq!(done_snap.agent_state, AgentState::Done);
        assert_eq!(done_snap.agent_state.as_str(), "done");
        assert!(!done_snap.seen);

        // Empty slice marks all terminal Succeeded runs seen.
        assert_eq!(mgr.mark_runs_seen(&[]), 1);
        let idle_snap = entry.snapshot();
        assert_eq!(idle_snap.agent_state, AgentState::Idle);
        assert_eq!(idle_snap.agent_state.as_str(), "idle");
        assert!(idle_snap.seen);

        // Second call is a no-op.
        assert_eq!(mgr.mark_runs_seen(&[]), 0);

        // Explicit run_id list marks only matching runs.
        let entry2 = mgr
            .register_run(
                None,
                "target-state-2".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Coding,
                "second lifecycle test",
            )
            .expect("register entry2");
        mgr.finish_run(&entry2, RunStatus::Succeeded, Some(0), 1, None, false, None);
        assert_eq!(entry2.snapshot().agent_state, AgentState::Done);
        assert_eq!(mgr.mark_runs_seen(std::slice::from_ref(&entry2.run_id)), 1);
        assert_eq!(entry2.snapshot().agent_state, AgentState::Idle);
    }

    #[tokio::test]
    async fn blocked_state_and_wait_jobs_result_blocked() {
        let mgr = RunManager::new(2);
        let blocked_entry = mgr
            .register_run(
                None,
                "target-blocked".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Coding,
                "needs approval",
            )
            .expect("register blocked_entry");
        let failed_entry = mgr
            .register_run(
                None,
                "target-failed".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Coding,
                "hard failure",
            )
            .expect("register failed_entry");

        blocked_entry.set_blocked_reason("Tool call denied: requires approval".to_string());
        mgr.finish_run(
            &blocked_entry,
            RunStatus::Failed,
            Some(1),
            1,
            None,
            false,
            Some("Tool call denied: requires approval".to_string()),
        );
        mgr.finish_run(
            &failed_entry,
            RunStatus::Failed,
            Some(2),
            1,
            None,
            false,
            Some("compile error".to_string()),
        );

        let b_snap = blocked_entry.snapshot();
        assert_eq!(b_snap.agent_state, AgentState::Blocked);
        assert_eq!(b_snap.agent_state.as_str(), "blocked");
        assert_eq!(
            b_snap.blocked_reason.as_deref(),
            Some("Tool call denied: requires approval")
        );
        assert_eq!(failed_entry.snapshot().agent_state, AgentState::Failed);

        let wait = mgr
            .wait_jobs(
                &[blocked_entry.run_id.clone(), failed_entry.run_id.clone()],
                WaitMode::All,
                1_000,
            )
            .await;
        assert!(wait.all_done);
        assert!(!wait.timed_out);
        assert_eq!(wait.blocked, vec![blocked_entry.run_id.clone()]);
        assert_eq!(
            wait.failed,
            vec![blocked_entry.run_id.clone(), failed_entry.run_id.clone()]
        );
    }

    #[test]
    fn record_action_collapses_empty_key_generic_tool_into_latest_running() {
        let mgr = RunManager::new(1);
        let entry = mgr
            .register_run(
                None,
                "target-tool".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Coding,
                "read file action",
            )
            .expect("register run");

        mgr.record_action(
            &entry,
            RunAction {
                key: "call:abc".to_string(),
                timestamp: "01:02:08".to_string(),
                level: "RUN".to_string(),
                tool_name: "read_file".to_string(),
                tool_label: "Read file".to_string(),
                args_summary: "path=\"src/lib.rs\"".to_string(),
                args_full: "{\"path\":\"src/lib.rs\"}".to_string(),
                result_summary: String::new(),
                result_full: String::new(),
                duration_ms: None,
                running: true,
            },
        );
        mgr.record_action(
            &entry,
            RunAction {
                key: String::new(),
                timestamp: "01:02:09".to_string(),
                level: "TOOL".to_string(),
                tool_name: "tool".to_string(),
                tool_label: "tool".to_string(),
                args_summary: String::new(),
                args_full: String::new(),
                result_summary: "contents".to_string(),
                result_full: "file contents".to_string(),
                duration_ms: Some(12),
                running: false,
            },
        );

        let actions = entry.read_actions();
        assert_eq!(actions.len(), 1);
        assert!(!actions[0].running);
        assert_eq!(actions[0].level, "TOOL");
        assert_eq!(actions[0].tool_name, "read_file");
        assert_eq!(actions[0].tool_label, "Read file");
        assert_eq!(actions[0].result_summary, "contents");
        assert_eq!(actions[0].duration_ms, Some(12));
    }

    #[test]
    fn worktree_metadata_and_active_worktree_paths() {
        let mgr = RunManager::new(2);
        let entry = mgr
            .register_run(
                None,
                "target-wt".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Coding,
                "worktree task",
            )
            .expect("register entry");

        assert!(mgr.active_worktree_paths().is_empty());

        entry.set_worktree_info("/tmp/wt/run-1".to_string(), "rhm/run-1".to_string());
        entry.set_worktree_diff_summary(
            "2 files changed, 14 insertions(+), 3 deletions(-)".to_string(),
            vec!["src/lib.rs".to_string(), "src/main.rs".to_string()],
        );

        let snap = entry.snapshot();
        assert_eq!(snap.worktree_path.as_deref(), Some("/tmp/wt/run-1"));
        assert_eq!(snap.worktree_branch.as_deref(), Some("rhm/run-1"));
        assert_eq!(
            snap.diff_stat.as_deref(),
            Some("2 files changed, 14 insertions(+), 3 deletions(-)")
        );
        assert_eq!(
            snap.changed_files,
            vec!["src/lib.rs".to_string(), "src/main.rs".to_string()]
        );
        assert_eq!(
            mgr.active_worktree_paths(),
            vec![PathBuf::from("/tmp/wt/run-1")]
        );
    }

    #[test]
    fn append_output_and_finish_run_enforce_byte_cap_on_multibyte_utf8() {
        let mgr = RunManager::new(2);
        let entry = mgr
            .register_run(
                None,
                "target-bytes".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Coding,
                "byte cap test",
            )
            .expect("register entry");

        // 4-byte emoji repeated so char count < MAX_OUTPUT_BYTES_STORED while byte len > cap.
        let chunk = "🦀".repeat((MAX_OUTPUT_BYTES_STORED / 4) + 128);
        assert!(chunk.chars().count() < MAX_OUTPUT_BYTES_STORED);
        assert!(chunk.len() > MAX_OUTPUT_BYTES_STORED);

        mgr.append_output(&entry, &chunk);
        let snap = entry.snapshot();
        assert!(snap.truncated);
        {
            let st = lock_or_recover(&entry.state);
            assert!(st.output.len() <= MAX_OUTPUT_BYTES_STORED);
            assert_eq!(st.output.len(), MAX_OUTPUT_BYTES_STORED);
            assert_eq!(snap.output_chars, st.output.chars().count());
        }

        // Subsequent append after cap is a no-op and keeps truncated=true.
        mgr.append_output(&entry, "extra");
        {
            let st = lock_or_recover(&entry.state);
            assert_eq!(st.output.len(), MAX_OUTPUT_BYTES_STORED);
            assert!(st.truncated);
        }

        // finish_run with oversized multi-byte final_output also caps by bytes.
        let entry2 = mgr
            .register_run(
                None,
                "target-bytes-finish".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Coding,
                "finish byte cap test",
            )
            .expect("register entry2");
        let oversized = format!("a{}", "🦀".repeat(MAX_OUTPUT_BYTES_STORED / 4 + 10));
        mgr.finish_run(
            &entry2,
            RunStatus::Succeeded,
            Some(0),
            1,
            Some(oversized),
            false,
            None,
        );
        let snap2 = entry2.snapshot();
        assert!(snap2.truncated);
        let st2 = lock_or_recover(&entry2.state);
        assert!(st2.output.len() <= MAX_OUTPUT_BYTES_STORED);
        assert_eq!(snap2.output_chars, st2.output.chars().count());
    }

    #[test]
    fn record_action_caps_args_full_and_result_full_at_16_kib() {
        let mgr = RunManager::new(1);
        let entry = mgr
            .register_run(
                None,
                "target-cap".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Coding,
                "action cap test",
            )
            .expect("register run");

        let huge_args = "🦀".repeat(6_000); // 24,000 bytes > 16 KiB
        let huge_result = "x".repeat(MAX_ACTION_DETAIL_BYTES + 4096);

        mgr.record_action(
            &entry,
            RunAction {
                key: "call-1".to_string(),
                timestamp: "00:00:01".to_string(),
                level: "RUN".to_string(),
                tool_name: "read_file".to_string(),
                tool_label: "Read file".to_string(),
                args_summary: "path".to_string(),
                args_full: huge_args,
                result_summary: String::new(),
                result_full: String::new(),
                duration_ms: None,
                running: true,
            },
        );
        mgr.record_action(
            &entry,
            RunAction {
                key: "call-1".to_string(),
                timestamp: "00:00:02".to_string(),
                level: "TOOL".to_string(),
                tool_name: "read_file".to_string(),
                tool_label: "Read file".to_string(),
                args_summary: String::new(),
                args_full: String::new(),
                result_summary: "ok".to_string(),
                result_full: huge_result,
                duration_ms: Some(5),
                running: false,
            },
        );

        let actions = entry.read_actions();
        assert_eq!(actions.len(), 1);
        assert!(actions[0].args_full.len() <= MAX_ACTION_DETAIL_BYTES);
        assert!(actions[0].args_full.ends_with("[truncated]"));
        assert!(actions[0].result_full.len() <= MAX_ACTION_DETAIL_BYTES);
        assert!(actions[0].result_full.ends_with("[truncated]"));
    }

    #[test]
    fn list_run_summaries_omits_full_prompt_and_action_payloads() {
        let mgr = RunManager::new(2);
        let full_prompt_1 = format!("FIRST_PROMPT_START {} FIRST_PROMPT_END", "p".repeat(500));
        let full_prompt_2 = format!("SECOND_PROMPT_START {} SECOND_PROMPT_END", "q".repeat(500));

        let r1 = mgr
            .register_run(
                None,
                "t1".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Coding,
                &full_prompt_1,
            )
            .expect("register r1");
        let r2 = mgr
            .register_run(
                None,
                "t2".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Review,
                &full_prompt_2,
            )
            .expect("register r2");

        for i in 0..4 {
            mgr.record_action(
                &r2,
                RunAction {
                    key: format!("k-{i}"),
                    timestamp: format!("00:00:0{i}"),
                    level: "TOOL".to_string(),
                    tool_name: format!("tool_{i}"),
                    tool_label: format!("Tool {i}"),
                    args_summary: format!("arg_{i}"),
                    args_full: format!("FULL_ARGS_SECRET_{i}"),
                    result_summary: format!("res_{i}"),
                    result_full: format!("FULL_RESULT_SECRET_{i}"),
                    duration_ms: Some(i as u64),
                    running: false,
                },
            );
        }

        let summaries = mgr.list_run_summaries(1, 2);
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].run_id, r2.run_id);
        assert_ne!(summaries[0].run_id, r1.run_id);
        assert_eq!(summaries[0].actions_total, 4);
        assert_eq!(summaries[0].actions_tail.len(), 2);
        assert_eq!(summaries[0].actions_tail[0].tool_name, "tool_2");
        assert_eq!(summaries[0].actions_tail[1].tool_name, "tool_3");

        let json_str = serde_json::to_string(&summaries).expect("serialize summaries");
        assert!(!json_str.contains("SECOND_PROMPT_END"));
        assert!(!json_str.contains("FULL_ARGS_SECRET_"));
        assert!(!json_str.contains("FULL_RESULT_SECRET_"));

        let no_tail = mgr.list_run_summaries(10, 0);
        assert_eq!(no_tail.len(), 2);
        assert_eq!(no_tail[0].actions_total, 4);
        assert!(no_tail[0].actions_tail.is_empty());
    }

    #[test]
    fn read_output_page_checkpoint_index_matches_exact_char_slices_across_boundaries() {
        let mgr = RunManager::new(1);
        let entry = mgr
            .register_run(
                None,
                "target-cp".to_string(),
                "cli".to_string(),
                None,
                AgentRole::Coding,
                "checkpoint pagination",
            )
            .expect("register run");

        // Append mixed ASCII and 4-byte UTF-8 chunks crossing multiple 4096-char checkpoints.
        let mut expected = String::new();
        for i in 0..45 {
            let chunk = if i % 3 == 0 {
                format!("chunk-{i:02}-🦀🎉-")
            } else {
                "x".repeat(430)
            };
            expected.push_str(&chunk);
            mgr.append_output(&entry, &chunk);
        }
        let total_chars = expected.chars().count();
        assert!(total_chars > OUTPUT_CHAR_CHECKPOINT_STRIDE * 3);

        {
            let st = lock_or_recover(&entry.state);
            assert_eq!(st.output_chars, total_chars);
            let expected_cp_count = (total_chars - 1) / OUTPUT_CHAR_CHECKPOINT_STRIDE + 1;
            assert_eq!(st.char_byte_offsets.len(), expected_cp_count);
            for (k, &byte_off) in st.char_byte_offsets.iter().enumerate() {
                let expected_byte = expected
                    .char_indices()
                    .nth(k * OUTPUT_CHAR_CHECKPOINT_STRIDE)
                    .unwrap()
                    .0;
                assert_eq!(byte_off, expected_byte, "checkpoint {k} mismatch");
            }
        }

        // Verify slices around checkpoint boundaries and multi-checkpoint spans.
        for (cursor, max_chars) in [
            (0, 17),
            (4094, 5),
            (4096, 1),
            (4096, 4096),
            (8190, 10),
            (1000, 10_000),
            (total_chars.saturating_sub(12), 50),
        ] {
            let page = entry.read_output_page(cursor, max_chars);
            let expected_slice: String = expected.chars().skip(cursor).take(max_chars).collect();
            assert_eq!(
                page.output, expected_slice,
                "cursor={cursor}, max_chars={max_chars}"
            );
            let expected_next = if cursor + max_chars < total_chars {
                Some(cursor + max_chars)
            } else {
                None
            };
            assert_eq!(page.next_cursor, expected_next);
        }

        // Replacing output in finish_run clears and rebuilds checkpoints cleanly.
        let replaced = format!("{}{}", "🚀".repeat(5_000), "end");
        mgr.finish_run(
            &entry,
            RunStatus::Succeeded,
            Some(0),
            1,
            Some(replaced.clone()),
            false,
            None,
        );
        let p_cross = entry.read_output_page(4095, 4);
        assert_eq!(p_cross.output, "🚀🚀🚀🚀");
        let p_tail = entry.read_output_page(5_000, 10);
        assert_eq!(p_tail.output, "end");
        assert_eq!(p_tail.next_cursor, None);
    }
}
