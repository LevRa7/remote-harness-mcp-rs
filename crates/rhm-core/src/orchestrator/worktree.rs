//! Isolated Git worktree engine for parallel subagent execution.
//!
//! Creates, inspects, diffs, removes, and prunes per-run Git worktrees under a
//! sibling `.rhm-worktrees/` directory on the same drive as the target repository.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};

const WORKTREES_DIR_NAME: &str = ".rhm-worktrees";
const WORKTREE_BRANCH_PREFIX: &str = "rhm/";
const MAX_IDENT_LEN: usize = 48;
const MAX_CHANGED_FILES: usize = 200;
const MAX_DIFF_STAT_CHARS: usize = 4_000;
const MIN_DIFF_MAX_CHARS: usize = 512;
const MAX_DIFF_MAX_CHARS: usize = 128_000;
const REMOVE_RETRY_ATTEMPTS: usize = 3;
const REMOVE_RETRY_DELAY: Duration = Duration::from_millis(150);

/// Metadata for an active isolated Git worktree created for a subagent run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeHandle {
    pub repo_root: PathBuf,
    pub worktree_root: PathBuf,
    pub effective_cwd: PathBuf,
    pub branch: String,
    pub base_commit: String,
}

/// Compact summary of changes inside a subagent worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeSummary {
    pub path: String,
    pub branch: String,
    pub diff_stat: String,
    pub changed_files: Vec<String>,
}

/// Report returned by [`prune_orphan_worktrees`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WorktreeCleanupReport {
    pub removed_worktrees: Vec<String>,
    pub removed_branches: Vec<String>,
    pub errors: Vec<String>,
}

/// Creates a new isolated Git worktree for `run_id` rooted on the same drive as
/// the Git repository containing `cwd`.
pub fn create_worktree(
    cwd: &Path,
    run_id: &str,
    base_ref: Option<&str>,
) -> Result<WorktreeHandle, String> {
    let sandbox = crate::node_tools::active_sandbox_state();
    let sandbox_enabled = sandbox.as_ref().is_some_and(|s| s.enabled);
    let sandbox_root = sandbox
        .as_ref()
        .filter(|s| s.enabled)
        .and_then(|s| s.workspace.as_deref());
    create_worktree_with_sandbox(cwd, run_id, base_ref, sandbox_enabled, sandbox_root)
}

fn resolve_repo_root_for_worktree(cwd: &Path) -> Result<PathBuf, String> {
    if !cwd.exists() {
        return Err(format!(
            "working directory does not exist: {}",
            cwd.display()
        ));
    }

    let repo_root_stdout = run_git([
        OsStr::new("-C"),
        cwd.as_os_str(),
        OsStr::new("rev-parse"),
        OsStr::new("--show-toplevel"),
    ])
    .map_err(|e| {
        format!(
            "failed to resolve git repository root from {}: {e}",
            cwd.display()
        )
    })?;

    let repo_root_trimmed = repo_root_stdout.trim();
    if repo_root_trimmed.is_empty() {
        return Err(format!(
            "git rev-parse --show-toplevel returned empty output for {}",
            cwd.display()
        ));
    }
    Ok(normalize_git_path(repo_root_trimmed))
}

fn ensure_worktree_within_sandbox(
    worktree_path: &Path,
    sandbox_enabled: bool,
    sandbox_root: Option<&Path>,
) -> Result<(), String> {
    if !sandbox_enabled {
        return Ok(());
    }
    let Some(ws_root) = sandbox_root else {
        return Err(
            "sandbox: refusing to create worktree while workspace sandbox is enabled without a workspace root"
                .to_string(),
        );
    };
    let canon_ws = crate::policy::canonicalize_lossy(ws_root);
    let canon_wt = crate::policy::canonicalize_lossy(worktree_path);
    if !crate::policy::path_contains(&canon_ws, &canon_wt) {
        return Err(format!(
            "sandbox: refusing to create worktree outside workspace root {}: {}",
            canon_ws.display(),
            canon_wt.display()
        ));
    }
    Ok(())
}

/// Validates that creating a worktree from `cwd` stays inside `sandbox_root`
/// when workspace sandbox isolation is active.
pub(crate) fn check_worktree_sandbox(
    cwd: &Path,
    sandbox_root: Option<&Path>,
) -> Result<(), String> {
    let repo_root = resolve_repo_root_for_worktree(cwd)?;
    let worktrees_parent = repo_root
        .parent()
        .unwrap_or(&repo_root)
        .join(WORKTREES_DIR_NAME);
    ensure_worktree_within_sandbox(&worktrees_parent, true, sandbox_root)
}

pub(crate) fn create_worktree_with_sandbox(
    cwd: &Path,
    run_id: &str,
    base_ref: Option<&str>,
    sandbox_enabled: bool,
    sandbox_root: Option<&Path>,
) -> Result<WorktreeHandle, String> {
    let safe_run_id = sanitize_identifier(run_id, MAX_IDENT_LEN)
        .ok_or_else(|| "run_id must contain at least one valid identifier character".to_string())?;

    if let Some(r) = base_ref {
        validate_base_ref(r)?;
    }

    let repo_root = resolve_repo_root_for_worktree(cwd)?;
    let rel_subdir = compute_relative_subdir(cwd, &repo_root);

    let repo_name = repo_name_for_root(&repo_root);
    let worktrees_parent = repo_root
        .parent()
        .unwrap_or(&repo_root)
        .join(WORKTREES_DIR_NAME);
    let worktree_root = worktrees_parent.join(format!("{repo_name}-{safe_run_id}"));

    ensure_worktree_within_sandbox(&worktree_root, sandbox_enabled, sandbox_root)?;

    let target_ref = base_ref.unwrap_or("HEAD");
    let commit_spec = format!("{target_ref}^{{commit}}");
    let base_commit_stdout = run_git([
        OsStr::new("-C"),
        repo_root.as_os_str(),
        OsStr::new("rev-parse"),
        OsStr::new("--verify"),
        OsStr::new("--end-of-options"),
        OsStr::new(&commit_spec),
    ])
    .map_err(|e| format!("failed to resolve base ref '{target_ref}' to a commit: {e}"))?;

    let base_commit = base_commit_stdout.trim().to_string();
    if base_commit.is_empty() {
        return Err(format!(
            "resolved empty commit SHA for base ref '{target_ref}'"
        ));
    }

    fs::create_dir_all(&worktrees_parent).map_err(|e| {
        format!(
            "failed to create worktrees directory {}: {e}",
            worktrees_parent.display()
        )
    })?;

    let branch = format!("{WORKTREE_BRANCH_PREFIX}{safe_run_id}");

    run_git([
        OsStr::new("-C"),
        repo_root.as_os_str(),
        OsStr::new("-c"),
        OsStr::new("core.longpaths=true"),
        OsStr::new("worktree"),
        OsStr::new("add"),
        OsStr::new("-b"),
        OsStr::new(&branch),
        worktree_root.as_os_str(),
        OsStr::new(&base_commit),
    ])
    .map_err(|e| {
        format!(
            "failed to create worktree {} on branch {branch}: {e}",
            worktree_root.display()
        )
    })?;

    let effective_cwd = if rel_subdir.as_os_str().is_empty() {
        worktree_root.clone()
    } else {
        worktree_root.join(rel_subdir)
    };

    Ok(WorktreeHandle {
        repo_root,
        worktree_root,
        effective_cwd,
        branch,
        base_commit,
    })
}

/// Collects a compact summary of modified/untracked files and `diff --stat HEAD`
/// for the given worktree.
pub fn collect_worktree_summary(handle: &WorktreeHandle) -> WorktreeSummary {
    let status_out = run_git([
        OsStr::new("-C"),
        handle.worktree_root.as_os_str(),
        OsStr::new("-c"),
        OsStr::new("core.longpaths=true"),
        OsStr::new("status"),
        OsStr::new("--porcelain"),
    ])
    .unwrap_or_default();

    let changed_files = parse_porcelain_paths(&status_out, MAX_CHANGED_FILES);

    let diff_stat_raw = run_git([
        OsStr::new("-C"),
        handle.worktree_root.as_os_str(),
        OsStr::new("-c"),
        OsStr::new("core.longpaths=true"),
        OsStr::new("diff"),
        OsStr::new("--no-ext-diff"),
        OsStr::new("--no-textconv"),
        OsStr::new("--stat"),
        OsStr::new("HEAD"),
    ])
    .unwrap_or_default();

    let diff_stat = truncate_chars(diff_stat_raw.trim_end(), MAX_DIFF_STAT_CHARS);

    WorktreeSummary {
        path: handle.worktree_root.to_string_lossy().to_string(),
        branch: handle.branch.clone(),
        diff_stat,
        changed_files,
    }
}

/// Returns the unified `git diff HEAD` plus any untracked files for a managed
/// worktree, truncated cleanly to `max_chars.clamp(512, 128_000)`.
pub fn worktree_diff(worktree_path: &Path, max_chars: usize) -> Result<String, String> {
    if !has_worktrees_component(worktree_path) {
        return Err(format!(
            "refusing to diff path outside '{WORKTREES_DIR_NAME}': {}",
            worktree_path.display()
        ));
    }
    if !worktree_path.exists() {
        return Err(format!(
            "worktree path does not exist: {}",
            worktree_path.display()
        ));
    }

    let limit = max_chars.clamp(MIN_DIFF_MAX_CHARS, MAX_DIFF_MAX_CHARS);

    let diff_out = run_git([
        OsStr::new("-C"),
        worktree_path.as_os_str(),
        OsStr::new("-c"),
        OsStr::new("core.longpaths=true"),
        OsStr::new("diff"),
        OsStr::new("--no-ext-diff"),
        OsStr::new("--no-textconv"),
        OsStr::new("HEAD"),
    ])
    .map_err(|e| format!("failed to run git diff in {}: {e}", worktree_path.display()))?;

    let status_out = run_git([
        OsStr::new("-C"),
        worktree_path.as_os_str(),
        OsStr::new("-c"),
        OsStr::new("core.longpaths=true"),
        OsStr::new("status"),
        OsStr::new("--porcelain"),
    ])
    .map_err(|e| {
        format!(
            "failed to run git status in {}: {e}",
            worktree_path.display()
        )
    })?;

    let untracked = parse_untracked_paths(&status_out);

    let mut combined = diff_out;
    if !untracked.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str("Untracked files:\n");
        for path in untracked {
            combined.push_str("  ");
            combined.push_str(&path);
            combined.push('\n');
        }
    }

    Ok(truncate_chars(&combined, limit))
}

/// Removes a managed worktree (with Windows handle-release retries and
/// `remove_dir_all` + `worktree prune` fallback) and optionally deletes its
/// `rhm/*` branch.
pub fn remove_worktree(
    repo_root: &Path,
    worktree_path: &Path,
    branch: Option<&str>,
) -> Result<(), String> {
    if !has_worktrees_component(worktree_path) {
        return Err(format!(
            "refusing to remove path outside '{WORKTREES_DIR_NAME}': {}",
            worktree_path.display()
        ));
    }

    let mut last_err: Option<String> = None;
    let mut removed_by_git = false;

    for attempt in 0..REMOVE_RETRY_ATTEMPTS {
        match run_git([
            OsStr::new("-C"),
            repo_root.as_os_str(),
            OsStr::new("-c"),
            OsStr::new("core.longpaths=true"),
            OsStr::new("worktree"),
            OsStr::new("remove"),
            OsStr::new("--force"),
            worktree_path.as_os_str(),
        ]) {
            Ok(_) if !worktree_path.exists() => {
                removed_by_git = true;
                break;
            }
            Ok(_) => {
                last_err = Some(format!(
                    "worktree directory still exists after git worktree remove: {}",
                    worktree_path.display()
                ));
            }
            Err(e) => {
                last_err = Some(e);
            }
        }

        if attempt + 1 < REMOVE_RETRY_ATTEMPTS {
            thread::sleep(REMOVE_RETRY_DELAY);
        }
    }

    if !removed_by_git {
        if worktree_path.exists() {
            fs::remove_dir_all(worktree_path).map_err(|e| {
                let git_detail = last_err.as_deref().unwrap_or("unknown git error");
                format!(
                    "failed to remove worktree {} (git error: {git_detail}; fs fallback error: {e})",
                    worktree_path.display()
                )
            })?;
        }
        let _ = run_git([
            OsStr::new("-C"),
            repo_root.as_os_str(),
            OsStr::new("worktree"),
            OsStr::new("prune"),
        ]);
    }

    if let Some(b) = branch {
        if b.starts_with(WORKTREE_BRANCH_PREFIX) {
            delete_rhm_branch(repo_root, b)?;
        }
    }

    Ok(())
}

/// Prunes stale Git worktree metadata, removes orphaned worktree directories
/// belonging to `repo_root` that are not in `active_worktree_paths`, and
/// deletes orphaned `rhm/*` branches not currently checked out in any worktree.
pub fn prune_orphan_worktrees(
    repo_root: &Path,
    active_worktree_paths: &[PathBuf],
) -> WorktreeCleanupReport {
    let mut report = WorktreeCleanupReport::default();

    if let Err(e) = run_git([
        OsStr::new("-C"),
        repo_root.as_os_str(),
        OsStr::new("worktree"),
        OsStr::new("prune"),
    ]) {
        report
            .errors
            .push(format!("git worktree prune failed: {e}"));
    }

    let active_keys: HashSet<String> = active_worktree_paths
        .iter()
        .map(|p| path_comparison_key(p))
        .collect();

    let repo_name = repo_name_for_root(repo_root);
    let expected_prefix = format!("{repo_name}-");
    let worktrees_parent = repo_root
        .parent()
        .unwrap_or(repo_root)
        .join(WORKTREES_DIR_NAME);

    if worktrees_parent.is_dir() {
        match fs::read_dir(&worktrees_parent) {
            Ok(entries) => {
                for entry_res in entries {
                    let entry = match entry_res {
                        Ok(e) => e,
                        Err(e) => {
                            report
                                .errors
                                .push(format!("failed to read worktrees entry: {e}"));
                            continue;
                        }
                    };
                    let entry_path = entry.path();
                    if !entry_path.is_dir() {
                        continue;
                    }
                    let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                        continue;
                    };
                    if !name.starts_with(&expected_prefix) {
                        continue;
                    }
                    if active_keys.contains(&path_comparison_key(&entry_path)) {
                        continue;
                    }

                    match remove_worktree(repo_root, &entry_path, None) {
                        Ok(()) => report
                            .removed_worktrees
                            .push(entry_path.to_string_lossy().to_string()),
                        Err(e) => report.errors.push(e),
                    }
                }
            }
            Err(e) => report.errors.push(format!(
                "failed to read worktrees directory {}: {e}",
                worktrees_parent.display()
            )),
        }
    }

    let checked_out_branches = match run_git([
        OsStr::new("-C"),
        repo_root.as_os_str(),
        OsStr::new("worktree"),
        OsStr::new("list"),
        OsStr::new("--porcelain"),
    ]) {
        Ok(out) => parse_checked_out_branches(&out),
        Err(e) => {
            report
                .errors
                .push(format!("git worktree list --porcelain failed: {e}"));
            return report;
        }
    };

    let rhm_branches = match run_git([
        OsStr::new("-C"),
        repo_root.as_os_str(),
        OsStr::new("for-each-ref"),
        OsStr::new("--format=%(refname:short)"),
        OsStr::new("refs/heads/rhm/"),
    ]) {
        Ok(out) => out
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with(WORKTREE_BRANCH_PREFIX))
            .map(str::to_string)
            .collect::<Vec<_>>(),
        Err(e) => {
            report
                .errors
                .push(format!("failed to list rhm/* branches: {e}"));
            return report;
        }
    };

    for branch in rhm_branches {
        if checked_out_branches.contains(&branch) {
            continue;
        }
        match delete_rhm_branch(repo_root, &branch) {
            Ok(true) => report.removed_branches.push(branch),
            Ok(false) => {}
            Err(e) => report.errors.push(e),
        }
    }

    report
}

fn git_command() -> Command {
    // Worktree operations always target an explicit repository via `-C`, so no
    // ceiling directory is needed; the shared helper supplies all the
    // repository-controlled execution hardening (hooks, fsmonitor, external
    // diff, `ext::` transports, injected config environment, hidden window).
    crate::git_tools::isolated_git_command(None)
}

fn run_git<I, S>(args: I) -> Result<String, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output = git_command()
        .args(args)
        .output()
        .map_err(|e| format!("failed to spawn git: {e}"))?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("git exited with status {}", output.status)
        };
        Err(detail)
    }
}

/// Deletes a `rhm/*` branch, returning `Ok(true)` if deleted, `Ok(false)` if
/// already absent, or `Err` on unexpected git failures.
fn delete_rhm_branch(repo_root: &Path, branch: &str) -> Result<bool, String> {
    if !branch.starts_with(WORKTREE_BRANCH_PREFIX) {
        return Ok(false);
    }
    match run_git([
        OsStr::new("-C"),
        repo_root.as_os_str(),
        OsStr::new("branch"),
        OsStr::new("-D"),
        OsStr::new(branch),
    ]) {
        Ok(_) => Ok(true),
        Err(e) => {
            if e.to_ascii_lowercase().contains("not found") {
                Ok(false)
            } else {
                Err(format!("failed to delete branch '{branch}': {e}"))
            }
        }
    }
}

fn validate_base_ref(base_ref: &str) -> Result<(), String> {
    if base_ref.is_empty() {
        return Err("base_ref must not be empty".to_string());
    }
    if base_ref.starts_with('-') {
        return Err(format!("base_ref must not start with '-': '{base_ref}'"));
    }
    if base_ref
        .chars()
        .any(|c| c.is_whitespace() || c.is_ascii_control())
    {
        return Err("base_ref must not contain whitespace or control characters".to_string());
    }
    Ok(())
}

fn sanitize_identifier(raw: &str, max_len: usize) -> Option<String> {
    let mut out = String::with_capacity(raw.len().min(max_len));
    for ch in raw.chars() {
        if out.len() >= max_len {
            break;
        }
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            out.push(ch);
        }
    }
    while out.contains("..") {
        out = out.replace("..", ".");
    }
    let trimmed = out.trim_matches(|c| c == '.' || c == '-');
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn repo_name_for_root(repo_root: &Path) -> String {
    repo_root
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| sanitize_identifier(n, MAX_IDENT_LEN))
        .unwrap_or_else(|| "repo".to_string())
}

fn has_worktrees_component(path: &Path) -> bool {
    path.components()
        .any(|c| matches!(c, Component::Normal(name) if name == OsStr::new(WORKTREES_DIR_NAME)))
}

fn normalize_git_path(raw: &str) -> PathBuf {
    #[cfg(windows)]
    {
        let native = PathBuf::from(raw.replace('/', "\\"));
        match fs::canonicalize(&native) {
            Ok(canon) => strip_windows_verbatim_prefix(&canon),
            Err(_) => native,
        }
    }
    #[cfg(not(windows))]
    {
        let path = PathBuf::from(raw);
        fs::canonicalize(&path).unwrap_or(path)
    }
}

#[cfg(windows)]
fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

fn compute_relative_subdir(cwd: &Path, repo_root: &Path) -> PathBuf {
    if let (Ok(canon_cwd), Ok(canon_root)) = (fs::canonicalize(cwd), fs::canonicalize(repo_root)) {
        if let Ok(rel) = canon_cwd.strip_prefix(&canon_root) {
            return rel.to_path_buf();
        }
    }
    cwd.strip_prefix(repo_root)
        .map(Path::to_path_buf)
        .unwrap_or_default()
}

fn path_comparison_key(path: &Path) -> String {
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        let stripped = strip_windows_verbatim_prefix(&resolved);
        stripped
            .to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        resolved.to_string_lossy().trim_end_matches('/').to_string()
    }
}

fn parse_porcelain_paths(status_output: &str, cap: usize) -> Vec<String> {
    let mut files = Vec::new();
    for line in status_output.lines() {
        if files.len() >= cap {
            break;
        }
        if line.len() <= 3 || !line.is_char_boundary(3) {
            continue;
        }
        let entry = line[3..].trim();
        if !entry.is_empty() {
            files.push(entry.to_string());
        }
    }
    files
}

fn parse_untracked_paths(status_output: &str) -> Vec<String> {
    status_output
        .lines()
        .filter_map(|line| line.strip_prefix("?? "))
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect()
}

fn parse_checked_out_branches(porcelain_output: &str) -> HashSet<String> {
    porcelain_output
        .lines()
        .filter_map(|line| line.strip_prefix("branch refs/heads/"))
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(str::to_string)
        .collect()
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    const SUFFIX: &str = "\n... [truncated]";
    let suffix_len = SUFFIX.chars().count();
    if max_chars <= suffix_len {
        return text.chars().take(max_chars).collect();
    }
    let prefix: String = text.chars().take(max_chars - suffix_len).collect();
    format!("{prefix}{SUFFIX}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

    struct TempDirGuard {
        root: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "rhm-worktree-test-{}-{}-{}",
                label,
                std::process::id(),
                seq
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).expect("create test temp dir");
            Self { root }
        }

        fn init_repo(&self, name: &str) -> PathBuf {
            let repo = self.root.join(name);
            fs::create_dir_all(&repo).expect("create repo dir");
            run_git([OsStr::new("-C"), repo.as_os_str(), OsStr::new("init")]).expect("git init");
            run_git([
                OsStr::new("-C"),
                repo.as_os_str(),
                OsStr::new("config"),
                OsStr::new("user.email"),
                OsStr::new("test@example.com"),
            ])
            .expect("git config email");
            run_git([
                OsStr::new("-C"),
                repo.as_os_str(),
                OsStr::new("config"),
                OsStr::new("user.name"),
                OsStr::new("Test User"),
            ])
            .expect("git config name");

            let sub = repo.join("packages").join("app");
            fs::create_dir_all(&sub).expect("create nested subdir");
            fs::write(repo.join("README.md"), "hello world\n").expect("write README");
            fs::write(sub.join("lib.rs"), "pub fn answer() -> u32 { 42 }\n").expect("write lib.rs");

            run_git([
                OsStr::new("-C"),
                repo.as_os_str(),
                OsStr::new("add"),
                OsStr::new("."),
            ])
            .expect("git add");
            run_git([
                OsStr::new("-C"),
                repo.as_os_str(),
                OsStr::new("commit"),
                OsStr::new("-m"),
                OsStr::new("initial commit"),
            ])
            .expect("git commit");

            repo
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn git_command_applies_shared_repository_hardening() {
        let command = git_command();
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let hooks_path = if cfg!(windows) {
            "core.hooksPath=NUL"
        } else {
            "core.hooksPath=/dev/null"
        };
        for expected in [
            "--no-optional-locks",
            "--no-pager",
            "--literal-pathspecs",
            hooks_path,
            "core.fsmonitor=false",
            "diff.external=",
            "protocol.ext.allow=never",
        ] {
            assert!(
                args.iter().any(|arg| arg == expected),
                "missing hardened arg {expected:?} in {args:?}"
            );
        }

        for name in [
            "GIT_EXTERNAL_DIFF",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_GLOBAL",
            "GIT_CONFIG_SYSTEM",
        ] {
            assert!(
                command
                    .get_envs()
                    .any(|(key, value)| key == OsStr::new(name) && value.is_none()),
                "dangerous environment variable {name} was not removed"
            );
        }
    }

    #[test]
    fn create_worktree_from_subdirectory_preserves_effective_cwd() {
        let guard = TempDirGuard::new("subdir");
        let repo = guard.init_repo("demo-repo");
        let subdir = repo.join("packages").join("app");

        let handle = create_worktree(&subdir, "run_sub_01", None).expect("create worktree");

        assert_eq!(handle.branch, "rhm/run_sub_01");
        assert!(handle.worktree_root.exists());
        assert!(has_worktrees_component(&handle.worktree_root));
        assert!(handle.effective_cwd.exists());
        assert!(handle
            .effective_cwd
            .ends_with(Path::new("packages").join("app")));
        assert_eq!(
            handle.worktree_root.parent().and_then(|p| p.parent()),
            handle.repo_root.parent()
        );
        assert_eq!(handle.base_commit.len(), 40);

        remove_worktree(
            &handle.repo_root,
            &handle.worktree_root,
            Some(&handle.branch),
        )
        .expect("cleanup worktree");
    }

    #[test]
    fn collect_summary_and_diff_reflect_tracked_and_untracked_changes() {
        let guard = TempDirGuard::new("diff");
        let repo = guard.init_repo("diff-repo");
        let handle = create_worktree(&repo, "run-diff-1", Some("HEAD")).expect("create worktree");

        fs::write(handle.worktree_root.join("README.md"), "hello updated\n")
            .expect("modify tracked file");
        fs::write(handle.worktree_root.join("notes.txt"), "brand new file\n")
            .expect("create untracked file");

        let summary = collect_worktree_summary(&handle);
        assert_eq!(summary.branch, "rhm/run-diff-1");
        assert!(summary.changed_files.iter().any(|f| f == "README.md"));
        assert!(summary.changed_files.iter().any(|f| f == "notes.txt"));
        assert!(summary.diff_stat.contains("README.md"));

        let diff = worktree_diff(&handle.worktree_root, 16_000).expect("worktree diff");
        assert!(diff.contains("-hello world"));
        assert!(diff.contains("+hello updated"));
        assert!(diff.contains("Untracked files:"));
        assert!(diff.contains("notes.txt"));

        // Guard rejects paths outside `.rhm-worktrees`.
        let err = worktree_diff(&repo, 4_000).expect_err("should reject repo root");
        assert!(err.contains(WORKTREES_DIR_NAME));

        remove_worktree(
            &handle.repo_root,
            &handle.worktree_root,
            Some(&handle.branch),
        )
        .expect("cleanup worktree");
    }

    #[test]
    fn base_ref_flag_injection_is_rejected() {
        let guard = TempDirGuard::new("inject");
        let repo = guard.init_repo("inject-repo");

        for bad_ref in [
            "",
            "--orphan",
            "-c",
            "-c core.pager=calc",
            "HEAD --all",
            "HEAD\n--evil",
            "HEAD\tfoo",
            "HEAD\0bar",
        ] {
            let res = create_worktree(&repo, "run-bad", Some(bad_ref));
            assert!(
                res.is_err(),
                "expected base_ref '{bad_ref:?}' to be rejected"
            );
        }
    }

    #[test]
    fn remove_worktree_enforces_guard_and_removes_branch() {
        let guard = TempDirGuard::new("remove");
        let repo = guard.init_repo("remove-repo");

        let refused = remove_worktree(&repo, &repo, Some("rhm/nope"));
        assert!(refused.is_err());

        let handle = create_worktree(&repo, "run-rem-1", None).expect("create worktree");
        assert!(handle.worktree_root.exists());

        remove_worktree(
            &handle.repo_root,
            &handle.worktree_root,
            Some(&handle.branch),
        )
        .expect("remove worktree");
        assert!(!handle.worktree_root.exists());

        // Branch should be gone.
        let branches = run_git([
            OsStr::new("-C"),
            handle.repo_root.as_os_str(),
            OsStr::new("for-each-ref"),
            OsStr::new("--format=%(refname:short)"),
            OsStr::new("refs/heads/rhm/"),
        ])
        .expect("list branches");
        assert!(!branches.lines().any(|b| b.trim() == handle.branch));

        // Removing again when branch is already gone succeeds cleanly.
        remove_worktree(
            &handle.repo_root,
            &handle.worktree_root,
            Some(&handle.branch),
        )
        .expect("idempotent remove");
    }

    #[test]
    fn prune_orphan_worktrees_preserves_active_and_cleans_orphans() {
        let guard = TempDirGuard::new("prune");
        let repo = guard.init_repo("prune-repo");

        let active = create_worktree(&repo, "run-active", None).expect("create active worktree");
        let orphan = create_worktree(&repo, "run-orphan", None).expect("create orphan worktree");

        // Create an extra unattached `rhm/*` branch to ensure branch pruning catches it.
        run_git([
            OsStr::new("-C"),
            active.repo_root.as_os_str(),
            OsStr::new("branch"),
            OsStr::new("rhm/stray-branch"),
            OsStr::new("HEAD"),
        ])
        .expect("create stray branch");

        let report = prune_orphan_worktrees(
            &active.repo_root,
            std::slice::from_ref(&active.worktree_root),
        );

        assert!(
            report.errors.is_empty(),
            "unexpected prune errors: {:?}",
            report.errors
        );
        assert!(active.worktree_root.exists());
        assert!(!orphan.worktree_root.exists());
        assert_eq!(report.removed_worktrees.len(), 1);
        assert!(report
            .removed_branches
            .iter()
            .any(|b| b == "rhm/run-orphan"));
        assert!(report
            .removed_branches
            .iter()
            .any(|b| b == "rhm/stray-branch"));
        assert!(!report
            .removed_branches
            .iter()
            .any(|b| b == "rhm/run-active"));

        remove_worktree(
            &active.repo_root,
            &active.worktree_root,
            Some(&active.branch),
        )
        .expect("cleanup active worktree");
    }

    #[test]
    fn sandbox_refuses_worktree_outside_workspace_root_but_allows_subrepo_inside_workspace() {
        let guard = TempDirGuard::new("sandbox-wt");
        let repo = guard.init_repo("ws-repo");

        // When the repository root IS the sandbox workspace, the sibling `.rhm-worktrees/`
        // directory would live outside the workspace root and must be refused without
        // creating any directory on disk.
        let err = create_worktree_with_sandbox(&repo, "run-escape", None, true, Some(&repo))
            .expect_err("sibling worktree outside sandbox workspace must be refused");
        assert!(err.contains("sandbox:"), "unexpected error: {err}");
        assert!(
            !guard.root.join(WORKTREES_DIR_NAME).exists(),
            "refused worktree must not create .rhm-worktrees outside workspace"
        );

        // Enabled sandbox without a workspace root must also refuse.
        let err_no_root = create_worktree_with_sandbox(&repo, "run-no-root", None, true, None)
            .expect_err("sandbox without workspace root must refuse worktree");
        assert!(
            err_no_root.contains("sandbox:"),
            "unexpected error: {err_no_root}"
        );

        // When the git repository is a nested sub-repo inside the sandbox workspace root,
        // its sibling `.rhm-worktrees/` directory remains inside the workspace and is allowed.
        let nested_ws = guard.root.join("sandbox-ws");
        fs::create_dir_all(&nested_ws).expect("create outer workspace");
        let sub_repo = nested_ws.join("sub-repo");
        fs::create_dir_all(&sub_repo).expect("create sub repo");
        run_git([OsStr::new("-C"), sub_repo.as_os_str(), OsStr::new("init")]).expect("git init");
        run_git([
            OsStr::new("-C"),
            sub_repo.as_os_str(),
            OsStr::new("config"),
            OsStr::new("user.email"),
            OsStr::new("test@example.com"),
        ])
        .expect("git config email");
        run_git([
            OsStr::new("-C"),
            sub_repo.as_os_str(),
            OsStr::new("config"),
            OsStr::new("user.name"),
            OsStr::new("Test User"),
        ])
        .expect("git config name");
        fs::write(sub_repo.join("README.md"), "sub\n").expect("write sub readme");
        run_git([
            OsStr::new("-C"),
            sub_repo.as_os_str(),
            OsStr::new("add"),
            OsStr::new("."),
        ])
        .expect("git add");
        run_git([
            OsStr::new("-C"),
            sub_repo.as_os_str(),
            OsStr::new("commit"),
            OsStr::new("-m"),
            OsStr::new("init"),
        ])
        .expect("git commit");

        let handle =
            create_worktree_with_sandbox(&sub_repo, "run-inside", None, true, Some(&nested_ws))
                .expect("worktree inside sandbox workspace should succeed");
        assert!(
            handle.worktree_root.starts_with(
                crate::policy::canonicalize_lossy(&nested_ws)
                    .to_string_lossy()
                    .trim_start_matches(r"\\?\")
            ) || crate::policy::path_contains(
                &crate::policy::canonicalize_lossy(&nested_ws),
                &crate::policy::canonicalize_lossy(&handle.worktree_root),
            )
        );

        remove_worktree(
            &handle.repo_root,
            &handle.worktree_root,
            Some(&handle.branch),
        )
        .expect("cleanup nested worktree");
    }
}
