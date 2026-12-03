//! Subagent run lifecycle, bounded ring buffer, concurrency limiter,
//! cursor-paginated output retrieval, cancellation, and event hooks.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::orchestrator::config::{AgentRole, DEFAULT_MAX_PARALLEL_RUNS, MAX_PARALLEL_RUNS_CAP};

pub const MAX_RUNS: usize = 64;
pub const MAX_OUTPUT_CHARS_STORED: usize = 2 * 1024 * 1024;
pub const DEFAULT_WAIT_MS: u64 = 45_000;
pub const MAX_WAIT_MS: u64 = 50_000;
const PREVIEW_MAX_CHARS: usize = 240;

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
    pub missing: Vec<String>,
    pub jobs: Vec<SubagentRunSnapshot>,
}

static RUN_COUNTER: AtomicU64 = AtomicU64::new(0);
static BATCH_COUNTER: AtomicU64 = AtomicU64::new(0);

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
    truncated: bool,
    error: Option<String>,
    finished_elapsed_ms: Option<u64>,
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

    fn snapshot_from_state(&self, st: &RunState) -> SubagentRunSnapshot {
        let elapsed_ms = st
            .finished_elapsed_ms
            .unwrap_or_else(|| self.started_at.elapsed().as_millis() as u64);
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

    pub fn snapshot(&self) -> SubagentRunSnapshot {
        let st = lock_or_recover(&self.state);
        self.snapshot_from_state(&st)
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
                let mut start_byte = st.output.len();
                let mut end_byte = st.output.len();
                for (char_idx, (byte_idx, _)) in st.output.char_indices().enumerate() {
                    if char_idx == offset {
                        start_byte = byte_idx;
                    }
                    if char_idx == end {
                        end_byte = byte_idx;
                        break;
                    }
                }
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
                truncated: false,
                error: None,
                finished_elapsed_ms: None,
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
            let remaining = MAX_OUTPUT_CHARS_STORED.saturating_sub(st.output_chars);
            if remaining == 0 {
                st.truncated = true;
            } else {
                let mut added = 0usize;
                for ch in chunk.chars() {
                    if added >= remaining {
                        st.truncated = true;
                        break;
                    }
                    st.output.push(ch);
                    added += 1;
                }
                st.output_chars += added;
            }
        }
        self.emit(RunEvent::Output {
            run_id: entry.run_id.clone(),
            chunk: chunk.to_string(),
        });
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
                    let count = out.chars().count();
                    if count > MAX_OUTPUT_CHARS_STORED {
                        st.output = out.chars().take(MAX_OUTPUT_CHARS_STORED).collect();
                        st.output_chars = MAX_OUTPUT_CHARS_STORED;
                        st.truncated = true;
                    } else {
                        st.output = out;
                        st.output_chars = count;
                    }
                }
            }
            st.truncated = st.truncated || truncated;
            st.error = error;
            st.finished_elapsed_ms = Some(entry.started_at.elapsed().as_millis() as u64);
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

    pub fn cancel_run(&self, run_id: &str) -> Result<SubagentRunSnapshot, String> {
        let entry = self
            .get(run_id)
            .ok_or_else(|| format!("subagent run not found: {run_id}"))?;
        entry.cancel.store(true, Ordering::Release);
        // Wake any queued waiters so a queued run transitions to Cancelled promptly.
        self.slot_cv.notify_all();
        Ok(entry.snapshot())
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
}
