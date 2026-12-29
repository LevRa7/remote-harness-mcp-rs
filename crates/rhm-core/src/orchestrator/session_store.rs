//! Persistent session storage, append-only JSONL transcripts/actions,
//! artifact storage, crash-recovery message replay, and session GC for
//! Orchestrator Mode subagent runs.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::orchestrator::runs::RunAction;

pub const MAX_RESUME_ATTEMPTS: u32 = 5;
pub const DEFAULT_SESSION_TTL_DAYS: u64 = 14;
pub const DEFAULT_MAX_SESSIONS: usize = 200;

const MAX_RUN_ID_LEN: usize = 128;
const MAX_TOOL_CALL_ID_LEN: usize = 64;
const MAX_ARTIFACT_FILENAME_LEN: usize = 255;

const DEFAULT_CONTINUATION_PROMPT: &str =
    "Continue from where the previous run stopped. Review the last tool results and finish the task.";

const INTERRUPTED_TOOL_RESULT_CONTENT: &str = "{\"error\":\"interrupted_by_crash\",\"detail\":\"Previous run terminated before this tool completed. Verify current state before retrying.\"}";

/// Default directory for persisted orchestrator sessions.
pub fn default_sessions_dir() -> PathBuf {
    crate::policy::default_config_dir().join("sessions")
}

/// Validate and sanitize a `run_id` for safe use as a single directory name.
///
/// Rules: non-empty, at most 128 characters, ASCII alphanumeric plus `-` and `_`.
/// Rejects `..`, `/`, `\`, and empty strings.
pub fn sanitize_run_id(run_id: &str) -> Result<String, String> {
    if run_id.is_empty() {
        return Err("run_id must not be empty".to_string());
    }
    if run_id.len() > MAX_RUN_ID_LEN {
        return Err(format!(
            "run_id exceeds maximum length of {MAX_RUN_ID_LEN} characters"
        ));
    }
    if run_id.contains("..") || run_id.contains('/') || run_id.contains('\\') {
        return Err(format!(
            "run_id contains forbidden path characters: {run_id}"
        ));
    }
    if !run_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(format!(
            "run_id must contain only ASCII alphanumeric characters, '-', or '_': {run_id}"
        ));
    }
    Ok(run_id.to_string())
}

fn sanitize_artifact_filename(filename: &str) -> Result<String, String> {
    if filename.is_empty() {
        return Err("artifact filename must not be empty".to_string());
    }
    if filename.len() > MAX_ARTIFACT_FILENAME_LEN {
        return Err(format!(
            "artifact filename exceeds maximum length of {MAX_ARTIFACT_FILENAME_LEN} characters"
        ));
    }
    if filename == "."
        || filename == ".."
        || filename.contains("..")
        || filename.contains('/')
        || filename.contains('\\')
        || filename.contains('\0')
    {
        return Err(format!(
            "artifact filename contains forbidden path characters: {filename}"
        ));
    }
    if !filename
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
    {
        return Err(format!(
            "artifact filename must contain only ASCII alphanumeric characters, '-', '_', or '.': {filename}"
        ));
    }
    Ok(filename.to_string())
}

/// Persistent metadata stored in `<session_dir>/meta.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMeta {
    pub run_id: String,
    pub parent_run_id: Option<String>,
    pub endpoint_id: String,
    pub model: String,
    pub cwd: String,
    pub read_only: bool,
    pub allow_shell: bool,
    pub status: String,
    pub created_at: String,
    pub updated_at: String,
    pub turn_count: u32,
    pub resume_attempts: u32,
}

/// Append-only event recorded in `<session_dir>/transcript.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TranscriptEvent {
    SystemPrompt {
        ts: String,
        content: String,
    },
    UserMessage {
        ts: String,
        content: String,
    },
    AssistantMessage {
        ts: String,
        content: Option<String>,
        tool_calls: Option<Vec<Value>>,
        model: Option<String>,
    },
    ToolStart {
        ts: String,
        tool_call_id: String,
        tool_name: String,
        args_summary: String,
    },
    ToolResult {
        ts: String,
        tool_call_id: String,
        tool_name: String,
        content: String,
        is_error: bool,
        duration_ms: u64,
    },
    Compaction {
        ts: String,
        summary: String,
        pruned_messages: usize,
    },
    Error {
        ts: String,
        message: String,
    },
}

/// Per-run filesystem store rooted at `<base_dir>/<sanitized_run_id>`.
#[derive(Debug, Clone)]
pub struct SessionStore {
    base_dir: PathBuf,
    run_id: String,
    session_dir: PathBuf,
}

impl SessionStore {
    /// Open (and create if needed) a session directory under `base_dir`.
    pub fn open(base_dir: PathBuf, run_id: &str) -> Result<Self, String> {
        let sanitized = sanitize_run_id(run_id)?;
        let session_dir = base_dir.join(&sanitized);
        fs::create_dir_all(&session_dir).map_err(|e| {
            format!(
                "failed to create session directory {}: {e}",
                session_dir.display()
            )
        })?;
        Ok(Self {
            base_dir,
            run_id: sanitized,
            session_dir,
        })
    }

    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    pub fn session_dir(&self) -> &Path {
        &self.session_dir
    }

    /// Atomically write `meta.json` via a `.tmp` sibling file and rename,
    /// with a Windows-safe remove+rename fallback when the target already exists.
    pub fn write_meta(&self, meta: &SessionMeta) -> Result<(), String> {
        let target = self.session_dir.join("meta.json");
        let tmp = self.session_dir.join("meta.json.tmp");
        let payload = serde_json::to_vec_pretty(meta)
            .map_err(|e| format!("failed to serialize session meta: {e}"))?;

        {
            let mut file = File::create(&tmp)
                .map_err(|e| format!("failed to create temp meta file {}: {e}", tmp.display()))?;
            file.write_all(&payload)
                .map_err(|e| format!("failed to write temp meta file {}: {e}", tmp.display()))?;
            file.flush()
                .map_err(|e| format!("failed to flush temp meta file {}: {e}", tmp.display()))?;
            let _ = file.sync_all();
        }

        if let Err(first_err) = fs::rename(&tmp, &target) {
            if target.exists() {
                fs::remove_file(&target).map_err(|rm_err| {
                    let _ = fs::remove_file(&tmp);
                    format!(
                        "failed to replace existing meta file {} (rename err: {first_err}; remove err: {rm_err})",
                        target.display()
                    )
                })?;
                fs::rename(&tmp, &target).map_err(|retry_err| {
                    let _ = fs::remove_file(&tmp);
                    format!(
                        "failed to rename temp meta file {} to {}: {retry_err}",
                        tmp.display(),
                        target.display()
                    )
                })?;
            } else {
                let _ = fs::remove_file(&tmp);
                return Err(format!(
                    "failed to rename temp meta file {} to {}: {first_err}",
                    tmp.display(),
                    target.display()
                ));
            }
        }

        Ok(())
    }

    /// Read and deserialize `meta.json` for `run_id` under `base_dir`.
    pub fn read_meta(base_dir: &Path, run_id: &str) -> Result<SessionMeta, String> {
        let sanitized = sanitize_run_id(run_id)?;
        let path = base_dir.join(&sanitized).join("meta.json");
        let bytes = fs::read(&path)
            .map_err(|e| format!("failed to read session meta {}: {e}", path.display()))?;
        serde_json::from_slice(&bytes)
            .map_err(|e| format!("failed to parse session meta {}: {e}", path.display()))
    }

    /// Append a single [`TranscriptEvent`] as a flushed JSONL line in `transcript.jsonl`.
    pub fn append_event(&self, event: &TranscriptEvent) -> Result<(), String> {
        let path = self.session_dir.join("transcript.jsonl");
        let line = serde_json::to_string(event)
            .map_err(|e| format!("failed to serialize transcript event: {e}"))?;
        append_jsonl_line(&path, &line)
    }

    /// Append a single [`RunAction`] as a flushed JSONL line in `actions.jsonl`.
    pub fn append_action(&self, action: &RunAction) -> Result<(), String> {
        let path = self.session_dir.join("actions.jsonl");
        let line = serde_json::to_string(action)
            .map_err(|e| format!("failed to serialize run action: {e}"))?;
        append_jsonl_line(&path, &line)
    }

    /// Read all valid [`RunAction`] records from `actions.jsonl`, tolerating a
    /// truncated or corrupt trailing line.
    pub fn read_actions(base_dir: &Path, run_id: &str) -> Result<Vec<RunAction>, String> {
        let sanitized = sanitize_run_id(run_id)?;
        let path = base_dir.join(&sanitized).join("actions.jsonl");
        read_jsonl_tolerating_trailing_corrupt(&path)
    }

    /// Lazily create and return `<session_dir>/artifacts`.
    pub fn artifacts_dir(&self) -> Result<PathBuf, String> {
        let dir = self.session_dir.join("artifacts");
        fs::create_dir_all(&dir).map_err(|e| {
            format!(
                "failed to create session artifacts directory {}: {e}",
                dir.display()
            )
        })?;
        Ok(dir)
    }

    /// Sanitize `filename` and write `content` to `<session_dir>/artifacts/<filename>`.
    pub fn write_artifact(&self, filename: &str, content: &str) -> Result<PathBuf, String> {
        let safe_name = sanitize_artifact_filename(filename)?;
        let dir = self.artifacts_dir()?;
        let path = dir.join(safe_name);
        fs::write(&path, content.as_bytes())
            .map_err(|e| format!("failed to write artifact {}: {e}", path.display()))?;
        Ok(path)
    }
}

fn append_jsonl_line(path: &Path, json_line: &str) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("failed to open {} for append: {e}", path.display()))?;
    file.write_all(json_line.as_bytes())
        .and_then(|_| file.write_all(b"\n"))
        .and_then(|_| file.flush())
        .map_err(|e| format!("failed to append line to {}: {e}", path.display()))
}

fn read_jsonl_tolerating_trailing_corrupt<T: for<'de> Deserialize<'de>>(
    path: &Path,
) -> Result<Vec<T>, String> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    let file = File::open(path).map_err(|e| format!("failed to open {}: {e}", path.display()))?;
    let reader = BufReader::new(file);

    let mut non_empty_lines = Vec::new();
    for (idx, line_res) in reader.lines().enumerate() {
        let line = line_res
            .map_err(|e| format!("failed to read line {} of {}: {e}", idx + 1, path.display()))?;
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            non_empty_lines.push((idx + 1, trimmed.to_string()));
        }
    }

    let total = non_empty_lines.len();
    let mut items = Vec::with_capacity(total);
    for (pos, (line_no, line)) in non_empty_lines.into_iter().enumerate() {
        match serde_json::from_str::<T>(&line) {
            Ok(item) => items.push(item),
            Err(err) => {
                if pos + 1 == total {
                    // Tolerate a truncated/corrupt trailing line (e.g. crash mid-write).
                    break;
                }
                return Err(format!(
                    "corrupt JSONL line {line_no} in {}: {err}",
                    path.display()
                ));
            }
        }
    }

    Ok(items)
}

/// Reconstructed state ready to resume an interrupted session.
#[derive(Debug, Clone)]
pub struct ResumeContext {
    pub meta: SessionMeta,
    pub messages: Vec<Value>,
    pub next_resume_attempts: u32,
}

/// Map any raw `tool_call_id` to a valid identifier matching `^[a-zA-Z0-9_-]{1,64}$`.
///
/// Invalid characters are replaced with `_`, empty inputs receive `call_<index>`,
/// and oversized IDs are truncated to 64 chars with a deterministic `_<index>`
/// suffix to avoid prefix collisions.
pub fn normalize_tool_call_id(raw: &str, index: usize) -> String {
    let cleaned: String = if raw.is_empty() {
        format!("call_{index}")
    } else {
        raw.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };

    if cleaned.len() <= MAX_TOOL_CALL_ID_LEN {
        return cleaned;
    }

    let suffix = format!("_{index}");
    let prefix_len = MAX_TOOL_CALL_ID_LEN.saturating_sub(suffix.len());
    format!("{}{}", &cleaned[..prefix_len], suffix)
}

fn resolve_normalized_id(
    raw: &str,
    id_map: &mut HashMap<String, String>,
    used_ids: &mut HashSet<String>,
    counter: &mut usize,
) -> String {
    if let Some(existing) = id_map.get(raw) {
        return existing.clone();
    }

    let base_idx = *counter;
    *counter += 1;
    let mut candidate = normalize_tool_call_id(raw, base_idx);

    if used_ids.contains(&candidate) {
        let mut attempt = 0usize;
        loop {
            let suffix = format!("_{}_{}", base_idx, attempt);
            let prefix_len = MAX_TOOL_CALL_ID_LEN.saturating_sub(suffix.len());
            let prefix = &candidate[..candidate.len().min(prefix_len)];
            let next_candidate = format!("{prefix}{suffix}");
            if !used_ids.contains(&next_candidate) {
                candidate = next_candidate;
                break;
            }
            attempt += 1;
        }
    }

    used_ids.insert(candidate.clone());
    id_map.insert(raw.to_string(), candidate.clone());
    candidate
}

fn flush_dangling_tool_calls(pending_tool_calls: &mut Vec<String>, messages: &mut Vec<Value>) {
    for norm_id in pending_tool_calls.drain(..) {
        messages.push(json!({
            "role": "tool",
            "tool_call_id": norm_id,
            "content": INTERRUPTED_TOOL_RESULT_CONTENT,
        }));
    }
}

/// Load a persisted session for crash recovery and rebuild OpenAI-compatible
/// chat `messages`.
pub fn load_messages_for_resume(
    base_dir: &Path,
    run_id: &str,
    continuation_prompt: Option<&str>,
) -> Result<ResumeContext, String> {
    let sanitized = sanitize_run_id(run_id)?;
    let meta = SessionStore::read_meta(base_dir, &sanitized)?;
    if meta.resume_attempts >= MAX_RESUME_ATTEMPTS {
        return Err(format!(
            "session '{}' exceeded MAX_RESUME_ATTEMPTS ({})",
            sanitized, MAX_RESUME_ATTEMPTS
        ));
    }

    let transcript_path = base_dir.join(&sanitized).join("transcript.jsonl");
    let events: Vec<TranscriptEvent> = read_jsonl_tolerating_trailing_corrupt(&transcript_path)?;

    let mut messages: Vec<Value> = Vec::new();
    let mut id_map: HashMap<String, String> = HashMap::new();
    let mut used_ids: HashSet<String> = HashSet::new();
    let mut id_counter: usize = 0;
    let mut pending_tool_calls: Vec<String> = Vec::new();

    for event in events {
        match event {
            TranscriptEvent::SystemPrompt { content, .. } => {
                flush_dangling_tool_calls(&mut pending_tool_calls, &mut messages);
                messages.push(json!({
                    "role": "system",
                    "content": content,
                }));
            }
            TranscriptEvent::UserMessage { content, .. } => {
                flush_dangling_tool_calls(&mut pending_tool_calls, &mut messages);
                messages.push(json!({
                    "role": "user",
                    "content": content,
                }));
            }
            TranscriptEvent::AssistantMessage {
                content,
                tool_calls,
                ..
            } => {
                flush_dangling_tool_calls(&mut pending_tool_calls, &mut messages);

                let mut normalized_calls: Vec<Value> = Vec::new();
                if let Some(calls) = tool_calls {
                    for call in calls {
                        let raw_id = call.get("id").and_then(Value::as_str).unwrap_or("");
                        let norm_id = resolve_normalized_id(
                            raw_id,
                            &mut id_map,
                            &mut used_ids,
                            &mut id_counter,
                        );
                        pending_tool_calls.push(norm_id.clone());

                        let call_type = call
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("function");
                        let function_val =
                            call.get("function").cloned().unwrap_or_else(|| json!({}));

                        normalized_calls.push(json!({
                            "id": norm_id,
                            "type": call_type,
                            "function": function_val,
                        }));
                    }
                }

                // Keep only OpenAI-standard fields (`role`, `content`, and non-empty `tool_calls`),
                // stripping `reasoning_content` or other provider-native fields.
                let mut msg = serde_json::Map::new();
                msg.insert("role".to_string(), json!("assistant"));
                match content {
                    Some(text) => {
                        msg.insert("content".to_string(), json!(text));
                    }
                    None if !normalized_calls.is_empty() => {
                        msg.insert("content".to_string(), Value::Null);
                    }
                    None => {
                        msg.insert("content".to_string(), json!(""));
                    }
                }
                if !normalized_calls.is_empty() {
                    msg.insert("tool_calls".to_string(), Value::Array(normalized_calls));
                }
                messages.push(Value::Object(msg));
            }
            TranscriptEvent::ToolStart { .. } => {
                // Informational marker; if a crash occurs before ToolResult,
                // the dangling tool_call_id remains in `pending_tool_calls`.
            }
            TranscriptEvent::ToolResult {
                tool_call_id,
                content,
                ..
            } => {
                let norm_id = resolve_normalized_id(
                    &tool_call_id,
                    &mut id_map,
                    &mut used_ids,
                    &mut id_counter,
                );
                if let Some(pos) = pending_tool_calls.iter().position(|id| id == &norm_id) {
                    pending_tool_calls.remove(pos);
                }
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": norm_id,
                    "content": content,
                }));
            }
            TranscriptEvent::Compaction { summary, .. } => {
                pending_tool_calls.clear();
                let initial_system_count = messages
                    .iter()
                    .take_while(|m| m.get("role").and_then(Value::as_str) == Some("system"))
                    .count();
                messages.truncate(initial_system_count);
                messages.push(json!({
                    "role": "user",
                    "content": format!("[Compacted conversation summary]\n{summary}"),
                }));
            }
            TranscriptEvent::Error { .. } => {
                // Informational marker; not sent as a chat message.
            }
        }
    }

    flush_dangling_tool_calls(&mut pending_tool_calls, &mut messages);

    let final_prompt = continuation_prompt
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_CONTINUATION_PROMPT);
    messages.push(json!({
        "role": "user",
        "content": final_prompt,
    }));

    let next_resume_attempts = meta.resume_attempts.saturating_add(1);
    Ok(ResumeContext {
        meta,
        messages,
        next_resume_attempts,
    })
}

fn session_dir_mtime(dir: &Path) -> SystemTime {
    let mut latest = fs::metadata(dir)
        .and_then(|m| m.modified())
        .unwrap_or(UNIX_EPOCH);

    for name in ["meta.json", "transcript.jsonl", "actions.jsonl"] {
        let p = dir.join(name);
        if let Ok(modified) = fs::metadata(&p).and_then(|m| m.modified()) {
            if modified > latest {
                latest = modified;
            }
        }
    }

    latest
}

/// Best-effort garbage collection of session directories older than `max_age_days`
/// or exceeding `max_sessions` (oldest mtime first). Never panics.
pub fn gc_old_sessions(base_dir: &Path, max_age_days: u64, max_sessions: usize) -> usize {
    let Ok(entries) = fs::read_dir(base_dir) else {
        return 0;
    };

    let now = SystemTime::now();
    let max_age = Duration::from_secs(max_age_days.saturating_mul(86_400));
    let cutoff = now.checked_sub(max_age);

    let mut removed = 0usize;
    let mut survivors: Vec<(PathBuf, SystemTime, String)> = Vec::new();

    for entry_res in entries {
        let Ok(entry) = entry_res else {
            continue;
        };
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() {
            continue;
        }

        let mtime = session_dir_mtime(&path);
        let expired = cutoff.is_some_and(|c| mtime < c);
        if expired {
            if fs::remove_dir_all(&path).is_ok() {
                removed += 1;
            }
            continue;
        }

        let name = entry.file_name().to_string_lossy().into_owned();
        survivors.push((path, mtime, name));
    }

    if survivors.len() > max_sessions {
        survivors.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.2.cmp(&b.2)));
        let excess = survivors.len() - max_sessions;
        for (path, _, _) in survivors.into_iter().take(excess) {
            if fs::remove_dir_all(&path).is_ok() {
                removed += 1;
            }
        }
    }

    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn unique_test_dir(label: &str) -> PathBuf {
        let n = TEST_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let dir = std::env::temp_dir().join(format!("rhm_session_store_{label}_{pid}_{n}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    fn sample_meta(run_id: &str, resume_attempts: u32) -> SessionMeta {
        SessionMeta {
            run_id: run_id.to_string(),
            parent_run_id: None,
            endpoint_id: "ep-1".to_string(),
            model: "gpt-test".to_string(),
            cwd: "/tmp/work".to_string(),
            read_only: false,
            allow_shell: true,
            status: "running".to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:01:00Z".to_string(),
            turn_count: 1,
            resume_attempts,
        }
    }

    fn sample_action(key: &str, tool_name: &str) -> RunAction {
        RunAction {
            key: key.to_string(),
            timestamp: "2026-01-01T00:00:10Z".to_string(),
            level: "info".to_string(),
            tool_name: tool_name.to_string(),
            tool_label: tool_name.to_string(),
            args_summary: "path=foo.rs".to_string(),
            args_full: "{\"path\":\"foo.rs\"}".to_string(),
            result_summary: "ok".to_string(),
            result_full: "ok".to_string(),
            duration_ms: Some(12),
            running: false,
        }
    }

    #[test]
    fn test_sanitize_run_id_valid_and_invalid() {
        assert_eq!(sanitize_run_id("run_123-ABC").unwrap(), "run_123-ABC");
        assert_eq!(sanitize_run_id("a").unwrap(), "a");
        assert_eq!(sanitize_run_id(&"x".repeat(128)).unwrap().len(), 128);

        assert!(sanitize_run_id("").is_err());
        assert!(sanitize_run_id(&"x".repeat(129)).is_err());
        assert!(sanitize_run_id("../escape").is_err());
        assert!(sanitize_run_id("a..b").is_err());
        assert!(sanitize_run_id("a/b").is_err());
        assert!(sanitize_run_id(r"a\b").is_err());
        assert!(sanitize_run_id("run with space").is_err());
        assert!(sanitize_run_id("run:1").is_err());
    }

    #[test]
    fn test_meta_atomic_write_and_overwrite() {
        let base = unique_test_dir("meta_atomic");
        let store = SessionStore::open(base.clone(), "run-meta-1").unwrap();

        let mut meta = sample_meta("run-meta-1", 0);
        store.write_meta(&meta).unwrap();
        let read1 = SessionStore::read_meta(&base, "run-meta-1").unwrap();
        assert_eq!(read1, meta);

        meta.status = "completed".to_string();
        meta.turn_count = 4;
        store.write_meta(&meta).unwrap();
        let read2 = SessionStore::read_meta(&base, "run-meta-1").unwrap();
        assert_eq!(read2, meta);
        assert!(!store.session_dir().join("meta.json.tmp").exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_transcript_and_actions_append_and_read() {
        let base = unique_test_dir("append_read");
        let store = SessionStore::open(base.clone(), "run-log-1").unwrap();
        store.write_meta(&sample_meta("run-log-1", 0)).unwrap();

        store
            .append_event(&TranscriptEvent::SystemPrompt {
                ts: "2026-01-01T00:00:00Z".to_string(),
                content: "You are helpful.".to_string(),
            })
            .unwrap();
        store
            .append_event(&TranscriptEvent::UserMessage {
                ts: "2026-01-01T00:00:01Z".to_string(),
                content: "Hello".to_string(),
            })
            .unwrap();

        let a1 = sample_action("k1", "read_file");
        let a2 = sample_action("k2", "grep_search");
        store.append_action(&a1).unwrap();
        store.append_action(&a2).unwrap();

        let actions = SessionStore::read_actions(&base, "run-log-1").unwrap();
        assert_eq!(actions, vec![a1.clone(), a2.clone()]);

        // Append a corrupt trailing line to actions.jsonl and ensure it is tolerated.
        append_jsonl_line(
            &store.session_dir().join("actions.jsonl"),
            "{\"key\":\"broken",
        )
        .unwrap();
        let actions_after_corrupt = SessionStore::read_actions(&base, "run-log-1").unwrap();
        assert_eq!(actions_after_corrupt, vec![a1, a2]);

        // Artifacts dir + write_artifact
        let artifact_path = store
            .write_artifact("report_1.txt", "hello artifact")
            .unwrap();
        assert!(artifact_path.exists());
        assert_eq!(
            fs::read_to_string(&artifact_path).unwrap(),
            "hello artifact"
        );
        assert!(store.write_artifact("../evil.txt", "nope").is_err());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_crash_recovery_dangling_tool_call_synthesizes_interrupted_error() {
        let base = unique_test_dir("dangling_tool");
        let store = SessionStore::open(base.clone(), "run-crash-1").unwrap();
        store.write_meta(&sample_meta("run-crash-1", 0)).unwrap();

        store
            .append_event(&TranscriptEvent::SystemPrompt {
                ts: "2026-01-01T00:00:00Z".to_string(),
                content: "sys".to_string(),
            })
            .unwrap();
        store
            .append_event(&TranscriptEvent::UserMessage {
                ts: "2026-01-01T00:00:01Z".to_string(),
                content: "run tests".to_string(),
            })
            .unwrap();
        store
            .append_event(&TranscriptEvent::AssistantMessage {
                ts: "2026-01-01T00:00:02Z".to_string(),
                content: None,
                tool_calls: Some(vec![
                    json!({
                        "id": "tc_1",
                        "type": "function",
                        "function": { "name": "read_file", "arguments": "{\"path\":\"a.rs\"}" }
                    }),
                    json!({
                        "id": "tc_2",
                        "type": "function",
                        "function": { "name": "bash_exec", "arguments": "{\"cmd\":\"cargo test\"}" }
                    }),
                ]),
                model: Some("gpt-test".to_string()),
            })
            .unwrap();
        store
            .append_event(&TranscriptEvent::ToolResult {
                ts: "2026-01-01T00:00:03Z".to_string(),
                tool_call_id: "tc_1".to_string(),
                tool_name: "read_file".to_string(),
                content: "file contents".to_string(),
                is_error: false,
                duration_ms: 5,
            })
            .unwrap();
        // Crash happens after ToolStart for tc_2 with no ToolResult.
        store
            .append_event(&TranscriptEvent::ToolStart {
                ts: "2026-01-01T00:00:04Z".to_string(),
                tool_call_id: "tc_2".to_string(),
                tool_name: "bash_exec".to_string(),
                args_summary: "cargo test".to_string(),
            })
            .unwrap();

        let ctx = load_messages_for_resume(&base, "run-crash-1", None).unwrap();
        assert_eq!(ctx.next_resume_attempts, 1);
        // Expected messages: system, user, assistant, tool(tc_1), synthetic tool(tc_2), continuation user
        assert_eq!(ctx.messages.len(), 6);
        assert_eq!(ctx.messages[3]["role"], "tool");
        assert_eq!(ctx.messages[3]["tool_call_id"], "tc_1");
        assert_eq!(ctx.messages[4]["role"], "tool");
        assert_eq!(ctx.messages[4]["tool_call_id"], "tc_2");
        assert_eq!(ctx.messages[4]["content"], INTERRUPTED_TOOL_RESULT_CONTENT);
        assert_eq!(ctx.messages[5]["role"], "user");
        assert_eq!(ctx.messages[5]["content"], DEFAULT_CONTINUATION_PROMPT);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_crash_recovery_truncated_trailing_json_line() {
        let base = unique_test_dir("truncated_line");
        let store = SessionStore::open(base.clone(), "run-trunc-1").unwrap();
        store.write_meta(&sample_meta("run-trunc-1", 1)).unwrap();

        store
            .append_event(&TranscriptEvent::UserMessage {
                ts: "2026-01-01T00:00:01Z".to_string(),
                content: "step 1".to_string(),
            })
            .unwrap();

        // Simulate crash mid-write of a JSONL line.
        let transcript_path = store.session_dir().join("transcript.jsonl");
        let mut f = OpenOptions::new()
            .append(true)
            .open(&transcript_path)
            .unwrap();
        f.write_all(b"{\"type\":\"assistant_message\",\"ts\":\"2026-01-01T00:00:02Z\",\"con")
            .unwrap();
        f.flush().unwrap();

        let ctx = load_messages_for_resume(&base, "run-trunc-1", Some("Please finish.")).unwrap();
        assert_eq!(ctx.next_resume_attempts, 2);
        assert_eq!(ctx.messages.len(), 2);
        assert_eq!(ctx.messages[0]["role"], "user");
        assert_eq!(ctx.messages[0]["content"], "step 1");
        assert_eq!(ctx.messages[1]["role"], "user");
        assert_eq!(ctx.messages[1]["content"], "Please finish.");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_tool_call_id_normalization_across_assistant_and_tool_messages() {
        let base = unique_test_dir("norm_ids");
        let store = SessionStore::open(base.clone(), "run-norm-1").unwrap();
        store.write_meta(&sample_meta("run-norm-1", 0)).unwrap();

        let raw_id = "call:foo/bar.1";
        let expected_norm = normalize_tool_call_id(raw_id, 0);
        assert_eq!(expected_norm, "call_foo_bar_1");
        assert!(expected_norm.len() <= 64 && !expected_norm.is_empty());
        assert!(expected_norm
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'));

        // Empty and overly long IDs also normalize cleanly.
        assert_eq!(normalize_tool_call_id("", 7), "call_7");
        let long_norm = normalize_tool_call_id(&"a".repeat(100), 3);
        assert_eq!(long_norm.len(), 64);
        assert!(long_norm.ends_with("_3"));

        store
            .append_event(&TranscriptEvent::AssistantMessage {
                ts: "2026-01-01T00:00:02Z".to_string(),
                content: Some("checking".to_string()),
                tool_calls: Some(vec![json!({
                    "id": raw_id,
                    "type": "function",
                    "function": { "name": "read_file", "arguments": "{}" },
                    "reasoning_content": "should be stripped"
                })]),
                model: Some("model-x".to_string()),
            })
            .unwrap();
        store
            .append_event(&TranscriptEvent::ToolResult {
                ts: "2026-01-01T00:00:03Z".to_string(),
                tool_call_id: raw_id.to_string(),
                tool_name: "read_file".to_string(),
                content: "done".to_string(),
                is_error: false,
                duration_ms: 10,
            })
            .unwrap();

        let ctx = load_messages_for_resume(&base, "run-norm-1", None).unwrap();
        assert_eq!(ctx.messages.len(), 3);
        let assistant = &ctx.messages[0];
        let assistant_id = assistant["tool_calls"][0]["id"].as_str().unwrap();
        let tool_id = ctx.messages[1]["tool_call_id"].as_str().unwrap();
        assert_eq!(assistant_id, expected_norm);
        assert_eq!(tool_id, expected_norm);
        assert!(assistant.get("reasoning_content").is_none());
        assert!(assistant["tool_calls"][0]
            .get("reasoning_content")
            .is_none());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_max_resume_attempts_enforced() {
        let base = unique_test_dir("max_resume");
        let store = SessionStore::open(base.clone(), "run-max-1").unwrap();
        store
            .write_meta(&sample_meta("run-max-1", MAX_RESUME_ATTEMPTS))
            .unwrap();

        let err = load_messages_for_resume(&base, "run-max-1", None).unwrap_err();
        assert!(err.contains("MAX_RESUME_ATTEMPTS"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_compaction_event_replay() {
        let base = unique_test_dir("compaction");
        let store = SessionStore::open(base.clone(), "run-compact-1").unwrap();
        store.write_meta(&sample_meta("run-compact-1", 0)).unwrap();

        store
            .append_event(&TranscriptEvent::SystemPrompt {
                ts: "2026-01-01T00:00:00Z".to_string(),
                content: "system rules".to_string(),
            })
            .unwrap();
        store
            .append_event(&TranscriptEvent::UserMessage {
                ts: "2026-01-01T00:00:01Z".to_string(),
                content: "old question".to_string(),
            })
            .unwrap();
        store
            .append_event(&TranscriptEvent::AssistantMessage {
                ts: "2026-01-01T00:00:02Z".to_string(),
                content: Some("old answer".to_string()),
                tool_calls: None,
                model: None,
            })
            .unwrap();
        store
            .append_event(&TranscriptEvent::Compaction {
                ts: "2026-01-01T00:00:03Z".to_string(),
                summary: "Completed steps 1-3.".to_string(),
                pruned_messages: 2,
            })
            .unwrap();
        store
            .append_event(&TranscriptEvent::UserMessage {
                ts: "2026-01-01T00:00:04Z".to_string(),
                content: "now do step 4".to_string(),
            })
            .unwrap();

        let ctx = load_messages_for_resume(&base, "run-compact-1", Some("go")).unwrap();
        // Expected: system, compaction summary, post-compaction user, continuation user
        assert_eq!(ctx.messages.len(), 4);
        assert_eq!(ctx.messages[0]["role"], "system");
        assert_eq!(ctx.messages[0]["content"], "system rules");
        assert_eq!(ctx.messages[1]["role"], "user");
        assert!(ctx.messages[1]["content"]
            .as_str()
            .unwrap()
            .contains("Completed steps 1-3."));
        assert_eq!(ctx.messages[2]["role"], "user");
        assert_eq!(ctx.messages[2]["content"], "now do step 4");
        assert_eq!(ctx.messages[3]["role"], "user");
        assert_eq!(ctx.messages[3]["content"], "go");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_gc_old_sessions_prunes_excess() {
        let base = unique_test_dir("gc_excess");
        for i in 0..5 {
            let run_id = format!("run_{i:02}");
            let store = SessionStore::open(base.clone(), &run_id).unwrap();
            store.write_meta(&sample_meta(&run_id, 0)).unwrap();
            // Sleep slightly so mtimes are distinct across filesystems.
            std::thread::sleep(Duration::from_millis(25));
        }

        let removed = gc_old_sessions(&base, DEFAULT_SESSION_TTL_DAYS, 2);
        assert_eq!(removed, 3);

        let mut remaining: Vec<String> = fs::read_dir(&base)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        remaining.sort();
        assert_eq!(remaining, vec!["run_03".to_string(), "run_04".to_string()]);

        // Non-existent dir never panics and returns 0.
        assert_eq!(gc_old_sessions(&base.join("does_not_exist"), 14, 10), 0);

        let _ = fs::remove_dir_all(&base);
    }
}
