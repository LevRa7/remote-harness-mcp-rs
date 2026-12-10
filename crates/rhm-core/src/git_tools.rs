//! Read-only git tools (`git_status` and `git_diff`).
//!
//! Both tools invoke `git` directly - never through a shell - and disable
//! optional locks, hooks, fsmonitor, external diff drivers, and textconv
//! filters so a hostile repository cannot run arbitrary code.

use std::ffi::OsString;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::policy::NodePolicy;
use crate::protocol::ToolDefinition;

const DEFAULT_MAX_CHARS: usize = 16_000;
const MAX_MAX_CHARS: usize = 50 * 1024 * 1024;
const GIT_TIMEOUT: Duration = Duration::from_secs(20);
const GIT_POLL_INTERVAL: Duration = Duration::from_millis(10);
const GIT_STDOUT_CAP: usize = 4 * 1024 * 1024;
const GIT_STDERR_CAP: usize = 1024 * 1024;

/// MCP tool definitions for the read-only git tools.
pub fn git_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "git_status",
            description: "Read-only git status without shell or hooks.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Repo path (default workspace)."
                    },
                    "short": {
                        "type": "boolean",
                        "description": "Short branch format (default true)."
                    },
                    "untracked": {
                        "type": "boolean",
                        "description": "Show untracked files (default true)."
                    },
                    "max_chars": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Max output chars (default 16000)."
                    }
                },
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "git_diff",
            description: "Read-only git diff without shell or hooks.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Repo or file path (default workspace)."
                    },
                    "staged": {
                        "type": "boolean",
                        "description": "Show staged diff (--staged)."
                    },
                    "stat": {
                        "type": "boolean",
                        "description": "Diffstat only (--stat)."
                    },
                    "ref": {
                        "type": "string",
                        "description": "Git ref/range; cannot start with '-'."
                    },
                    "file": {
                        "type": "string",
                        "description": "Relative file filter, passed after '--'."
                    },
                    "max_chars": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Max output chars (default 16000)."
                    }
                },
                "additionalProperties": false
            }),
        },
    ]
}

/// `git_status` MCP tool implementation.
pub fn git_status(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    let cwd = resolve_directory(policy, args)?;
    let short = bool_arg(args, "short", true);
    let untracked = bool_arg(args, "untracked", true);

    let mut command = base_git_command();
    configure_git_isolation(&mut command, policy);
    command.arg("status");
    if short {
        command.args(["--short", "--branch"]);
    } else {
        command.arg("--long");
    }
    command.arg(if untracked {
        "--untracked-files=all"
    } else {
        "--untracked-files=no"
    });

    run_git(command, &cwd, max_chars_arg(args))
}

/// `git_diff` MCP tool implementation.
pub fn git_diff(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    let resolved = resolve_optional_path(policy, args)?;
    let mut file_filter = optional_trimmed_string(args, "file")?;

    let cwd = if resolved.is_file() {
        if file_filter.is_none() {
            file_filter = resolved
                .file_name()
                .map(|name| name.to_string_lossy().into_owned());
        }
        match resolved.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
            _ => policy.workspace.clone(),
        }
    } else {
        resolved
    };
    ensure_directory(&cwd)?;
    if let Some(file) = &file_filter {
        validate_git_pathspec(policy, &cwd, file)?;
    }

    let staged = bool_arg(args, "staged", false);
    let stat = bool_arg(args, "stat", false);
    let reference = optional_trimmed_string(args, "ref")?;
    if let Some(invalid) = reference
        .as_deref()
        .filter(|reference| reference.starts_with('-'))
    {
        return Err(format!(
            "invalid git ref (cannot start with '-'): {invalid}"
        ));
    }

    let mut command = base_git_command();
    configure_git_isolation(&mut command, policy);
    command.args(["diff", "--no-ext-diff", "--no-textconv"]);
    if staged {
        command.arg("--staged");
    }
    if stat {
        command.arg("--stat");
    }
    if let Some(reference) = &reference {
        command.arg(reference);
    }
    if let Some(file) = &file_filter {
        command.arg("--").arg(file);
    }

    run_git(command, &cwd, max_chars_arg(args))
}

/// Build the shared `git` invocation prefix. Every mutating / code-executing
/// feature that a repository configuration could enable is disabled here.
fn base_git_command() -> Command {
    isolated_git_command(None)
}

/// Environment variables that let the surrounding process inject Git
/// configuration or an external diff command. They are never inherited by a
/// hardened invocation.
const DANGEROUS_GIT_ENV: &[&str] = &[
    "GIT_EXTERNAL_DIFF",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
];

/// Build a `git` command with repository-controlled execution features
/// disabled: no hooks, no fsmonitor, no external diff or pager, no `ext::`
/// transports, and no inherited dangerous configuration environment.
///
/// When `ceiling_dir` is provided it becomes the `GIT_CEILING_DIRECTORIES`
/// entry so repository discovery cannot climb above it. Worktree operations
/// pass `None` because they always address an explicit repository with `-C`.
pub(crate) fn isolated_git_command(ceiling_dir: Option<&Path>) -> Command {
    let mut command = Command::new("git");

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        command.creation_flags(CREATE_NO_WINDOW);
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // A dedicated process group lets the timeout path terminate git and any
        // helpers it spawned without touching this node's own group.
        command.process_group(0);
    }

    command.args([
        "--no-optional-locks",
        "--no-pager",
        "--literal-pathspecs",
        "-c",
        hooks_path_setting(),
    ]);
    command.args([
        "-c",
        "core.fsmonitor=false",
        "-c",
        "diff.external=",
        "-c",
        "core.pager=cat",
        "-c",
        "protocol.ext.allow=never",
        "-c",
        "color.ui=false",
        "-c",
        "color.status=false",
        "-c",
        "color.diff=false",
    ]);
    for name in DANGEROUS_GIT_ENV {
        command.env_remove(name);
    }

    if let Some(ceiling) = ceiling_dir {
        apply_git_ceiling(&mut command, ceiling);
    }

    command
}

/// Point `core.hooksPath` at the platform's null device. An empty value makes
/// git fall back to its default hook lookup on some versions, so use an
/// explicit device that can never contain an executable hook.
fn hooks_path_setting() -> &'static str {
    if cfg!(windows) {
        "core.hooksPath=NUL"
    } else {
        "core.hooksPath=/dev/null"
    }
}

fn run_git(mut command: Command, cwd: &Path, max_chars: usize) -> Result<Value, String> {
    let mut child = command
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                "git is not installed or not in PATH".to_string()
            } else {
                format!("git execution failed: {error}")
            }
        })?;
    let pid = child.id();

    let Some(stdout) = child.stdout.take() else {
        crate::shell_tools::kill_process_tree(pid, &mut child);
        let _ = child.wait();
        return Err("failed to capture git stdout".to_string());
    };
    let Some(stderr) = child.stderr.take() else {
        crate::shell_tools::kill_process_tree(pid, &mut child);
        let _ = child.wait();
        return Err("failed to capture git stderr".to_string());
    };

    let stdout_reader = spawn_bounded_reader(stdout, GIT_STDOUT_CAP);
    let stderr_reader = spawn_bounded_reader(stderr, GIT_STDERR_CAP);

    let started = Instant::now();
    let mut poll_us: u64 = 500;
    let max_poll_us = GIT_POLL_INTERVAL.as_micros() as u64;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if started.elapsed() >= GIT_TIMEOUT {
                    crate::shell_tools::kill_process_tree(pid, &mut child);
                    let _ = child.wait();
                    return Err(format!(
                        "git command timed out after {} seconds",
                        GIT_TIMEOUT.as_secs()
                    ));
                }
                thread::sleep(Duration::from_micros(poll_us));
                poll_us = (poll_us * 2).min(max_poll_us);
            }
            Err(error) => {
                crate::shell_tools::kill_process_tree(pid, &mut child);
                let _ = child.wait();
                return Err(format!("git execution failed: {error}"));
            }
        }
    };

    let (stdout_bytes, stdout_overflow) =
        stdout_reader.join().unwrap_or_else(|_| (Vec::new(), false));
    let (stderr_bytes, stderr_overflow) =
        stderr_reader.join().unwrap_or_else(|_| (Vec::new(), false));

    let (stdout, stdout_truncated) = truncate_text(&stdout_bytes, max_chars);
    let (stderr, stderr_truncated) = truncate_text(&stderr_bytes, max_chars);
    let exit_code = status.code().unwrap_or(-1);

    Ok(json!({
        "stdout": stdout,
        "stderr": stderr,
        "exit_code": exit_code,
        "truncated": stdout_truncated || stderr_truncated || stdout_overflow || stderr_overflow,
        "cwd": cwd.to_string_lossy(),
    }))
}

/// Read a child pipe into a bounded buffer while always draining it.
///
/// The buffer stops growing at `cap`, but the reader keeps consuming bytes so
/// git can never block on a full pipe (which would defeat the timeout).
fn spawn_bounded_reader(
    mut reader: impl Read + Send + 'static,
    cap: usize,
) -> thread::JoinHandle<(Vec<u8>, bool)> {
    thread::spawn(move || {
        let mut buffer = Vec::new();
        let mut overflow = false;
        let mut chunk = [0u8; 8_192];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => {
                    let remaining = cap.saturating_sub(buffer.len());
                    let take = remaining.min(read);
                    buffer.extend_from_slice(&chunk[..take]);
                    if take < read {
                        overflow = true;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        (buffer, overflow)
    })
}

fn resolve_directory(policy: &NodePolicy, args: &Value) -> Result<PathBuf, String> {
    let target = resolve_optional_path(policy, args)?;
    let directory = if target.is_file() {
        match target.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
            _ => policy.workspace.clone(),
        }
    } else {
        target
    };

    ensure_directory(&directory)?;
    Ok(directory)
}

fn resolve_optional_path(policy: &NodePolicy, args: &Value) -> Result<PathBuf, String> {
    match args.get("path") {
        None | Some(Value::Null) => {
            policy.check_read(&policy.workspace)?;
            policy.check_sandbox_path(&policy.workspace)?;
            Ok(policy.workspace.clone())
        }
        Some(Value::String(raw)) if raw.trim().is_empty() => {
            policy.check_read(&policy.workspace)?;
            policy.check_sandbox_path(&policy.workspace)?;
            Ok(policy.workspace.clone())
        }
        Some(Value::String(raw)) => policy.resolve_path_checked(raw.trim()),
        Some(_) => Err("path must be a string".to_string()),
    }
}

/// Keep git repository discovery inside the active sandbox (or the workspace
/// when no sandbox is active). `GIT_CEILING_DIRECTORIES` contains the parent
/// directory so git cannot climb out and adopt a hostile repository above the
/// workspace. An existing user value is preserved after our entry.
fn configure_git_isolation(command: &mut Command, policy: &NodePolicy) {
    let Some(ceiling) = git_ceiling_directory(policy) else {
        return;
    };
    apply_git_ceiling(command, &ceiling);
}

/// Add `ceiling` as the first `GIT_CEILING_DIRECTORIES` entry, preserving any
/// existing user value after it.
fn apply_git_ceiling(command: &mut Command, ceiling: &Path) {
    let mut value = OsString::from(ceiling);
    if let Some(existing) = std::env::var_os("GIT_CEILING_DIRECTORIES") {
        if !existing.is_empty() {
            value.push(if cfg!(windows) { ";" } else { ":" });
            value.push(existing);
        }
    }
    command.env("GIT_CEILING_DIRECTORIES", value);
}

fn git_ceiling_directory(policy: &NodePolicy) -> Option<PathBuf> {
    let root = crate::node_tools::active_sandbox_root().unwrap_or_else(|| policy.workspace.clone());
    let root = if root.is_absolute() {
        root
    } else {
        std::env::current_dir().ok()?.join(root)
    };
    let root = crate::policy::canonicalize_lossy(&root);
    root.parent().map(Path::to_path_buf)
}

/// Validate a caller-supplied `git diff` pathspec before handing it to git.
/// The pathspec must stay relative to `cwd`, and its lexical target must pass
/// the same sandbox and SEC-05 checks as a directly supplied path.
fn validate_git_pathspec(policy: &NodePolicy, cwd: &Path, pathspec: &str) -> Result<(), String> {
    if pathspec.starts_with(':') {
        return Err(format!(
            "invalid git file pathspec (pathspec magic not allowed): {pathspec}"
        ));
    }
    let path = Path::new(pathspec);
    if path.is_absolute()
        || path.has_root()
        || matches!(path.components().next(), Some(Component::Prefix(_)))
    {
        return Err(format!(
            "invalid git file pathspec (must be relative): {pathspec}"
        ));
    }
    if pathspec.contains('\0') {
        return Err("invalid git file pathspec: NUL byte".to_string());
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(format!(
            "invalid git file pathspec (parent traversal): {pathspec}"
        ));
    }

    let target = crate::policy::normalize_lexically(&cwd.join(path));
    policy.check_read(&target)?;
    policy.check_sandbox_path(&target)?;
    Ok(())
}

fn ensure_directory(path: &Path) -> Result<(), String> {
    if path.is_dir() {
        Ok(())
    } else {
        Err(format!("directory not found: {}", path.display()))
    }
}

fn bool_arg(args: &Value, key: &str, default: bool) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn optional_trimmed_string(args: &Value, key: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            let value = value.trim();
            if value.is_empty() {
                Err(format!("{key} must be a non-empty string"))
            } else {
                Ok(Some(value.to_string()))
            }
        }
        Some(_) => Err(format!("{key} must be a string")),
    }
}

fn max_chars_arg(args: &Value) -> usize {
    match args.get("max_chars").and_then(Value::as_i64) {
        Some(value) => value.clamp(1, MAX_MAX_CHARS as i64) as usize,
        None => DEFAULT_MAX_CHARS,
    }
}

fn truncate_text(bytes: &[u8], max_chars: usize) -> (String, bool) {
    let text = String::from_utf8_lossy(bytes);
    let truncated_at = text.char_indices().nth(max_chars).map(|(index, _)| index);

    match truncated_at {
        Some(index) => (text[..index].to_string(), true),
        None => (text.into_owned(), false),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            let unique = format!(
                "rhm-git-{label}-{}-{}",
                std::process::id(),
                TEST_COUNTER.fetch_add(1, Ordering::Relaxed)
            );
            let path = std::env::temp_dir().join(unique);
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create test directory");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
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

    fn git_available() -> bool {
        Command::new("git")
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn git_setup(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_repo(dir: &Path) {
        git_setup(dir, &["init", "--quiet"]);
        git_setup(dir, &["config", "user.name", "RHM Test"]);
        git_setup(dir, &["config", "user.email", "rhm-test@example.invalid"]);
    }

    fn commit_all(dir: &Path, message: &str) {
        git_setup(dir, &["add", "-A"]);
        git_setup(
            dir,
            &[
                "-c",
                hooks_path_setting(),
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--quiet",
                "-m",
                message,
            ],
        );
    }

    fn repo(label: &str) -> Option<TestDir> {
        if !git_available() {
            return None;
        }
        let dir = TestDir::new(label);
        init_repo(dir.path());
        Some(dir)
    }

    fn modified_repo(label: &str) -> Option<TestDir> {
        let dir = repo(label)?;
        fs::write(dir.path().join("file.txt"), "alpha\nbeta\n").expect("write fixture");
        commit_all(dir.path(), "initial");
        fs::write(dir.path().join("file.txt"), "alpha\ngamma\n").expect("write fixture");
        Some(dir)
    }

    fn assert_cwd(value: &Value, expected: &Path) {
        let expected = expected.to_string_lossy();
        assert_eq!(value["cwd"].as_str(), Some(expected.as_ref()));
    }

    #[test]
    fn tool_definitions_expose_git_schemas() {
        let tools = git_tool_definitions();
        assert_eq!(tools.len(), 2);

        let status = tools
            .iter()
            .find(|tool| tool.name == "git_status")
            .expect("git_status definition");
        assert_eq!(status.input_schema["type"], "object");
        assert_eq!(
            status.input_schema["properties"]["short"]["type"],
            "boolean"
        );
        assert_eq!(
            status.input_schema["properties"]["untracked"]["type"],
            "boolean"
        );
        assert_eq!(
            status.input_schema["properties"]["max_chars"]["minimum"].as_i64(),
            Some(1)
        );
        let diff = tools
            .iter()
            .find(|tool| tool.name == "git_diff")
            .expect("git_diff definition");
        assert_eq!(diff.input_schema["type"], "object");
        for property in ["path", "staged", "stat", "ref", "file", "max_chars"] {
            assert!(
                diff.input_schema["properties"].get(property).is_some(),
                "missing git_diff property: {property}"
            );
        }
        assert_eq!(diff.input_schema["properties"]["staged"]["type"], "boolean");
        assert_eq!(diff.input_schema["properties"]["stat"]["type"], "boolean");
        assert_eq!(diff.input_schema["properties"]["ref"]["type"], "string");
        assert_eq!(diff.input_schema["properties"]["file"]["type"], "string");
    }

    #[test]
    fn git_status_reports_short_branch_and_untracked_files() {
        let Some(dir) = modified_repo("status-short") else {
            return;
        };
        let policy = dir.policy();
        fs::write(dir.path().join("untracked.txt"), "new\n").expect("write fixture");

        let result = git_status(&policy, &json!({})).unwrap();
        assert_eq!(result["exit_code"].as_i64(), Some(0));
        assert!(!result["truncated"].as_bool().unwrap());
        assert_cwd(&result, dir.path());

        let stdout = result["stdout"].as_str().unwrap();
        assert!(stdout.contains("##"));
        assert!(stdout.contains("file.txt"));
        assert!(stdout.contains("untracked.txt"));

        let hidden = git_status(&policy, &json!({ "untracked": false })).unwrap();
        assert!(!hidden["stdout"].as_str().unwrap().contains("untracked.txt"));
    }

    #[test]
    fn git_status_supports_long_format_and_file_paths() {
        let Some(dir) = modified_repo("status-long") else {
            return;
        };
        let policy = dir.policy();

        let long = git_status(&policy, &json!({ "short": false })).unwrap();
        let stdout = long["stdout"].as_str().unwrap();
        assert!(!stdout.contains("##"));
        assert!(stdout.contains("file.txt"));

        let file = dir.path().join("file.txt");
        let from_file = git_status(&policy, &json!({ "path": file.to_string_lossy() })).unwrap();
        assert_cwd(&from_file, dir.path());
    }

    #[test]
    fn git_status_truncates_output_and_clamps_max_chars() {
        let Some(dir) = modified_repo("status-truncate") else {
            return;
        };
        let policy = dir.policy();

        let result = git_status(&policy, &json!({ "max_chars": 4 })).unwrap();
        assert!(result["truncated"].as_bool().unwrap());
        assert!(result["stdout"].as_str().unwrap().chars().count() <= 4);

        let clamped = git_status(&policy, &json!({ "max_chars": 0 })).unwrap();
        assert!(clamped["truncated"].as_bool().unwrap());
        assert!(clamped["stdout"].as_str().unwrap().chars().count() <= 1);
    }

    #[test]
    fn git_status_rejects_missing_directories_and_bad_path_types() {
        let dir = TestDir::new("status-errors");
        let policy = dir.policy();
        let missing = dir.path().join("does-not-exist");

        let error = git_status(&policy, &json!({ "path": missing.to_string_lossy() })).unwrap_err();
        assert!(error.contains("directory not found"));

        let error = git_status(&policy, &json!({ "path": 7 })).unwrap_err();
        assert!(error.contains("path must be a string"));
    }

    #[test]
    fn git_status_defaults_blank_paths_to_the_workspace() {
        let Some(dir) = modified_repo("status-blank-path") else {
            return;
        };

        let result = git_status(&dir.policy(), &json!({ "path": "   " })).unwrap();
        assert_cwd(&result, dir.path());
    }

    #[test]
    fn git_tools_work_with_read_only_and_shell_disabled_policies() {
        let Some(dir) = modified_repo("read-only-policy") else {
            return;
        };
        let policy = NodePolicy {
            workspace: dir.path().to_path_buf(),
            read_only: true,
            allow_shell: false,
            ..NodePolicy::default()
        };

        let status = git_status(&policy, &json!({})).unwrap();
        assert_eq!(status["exit_code"].as_i64(), Some(0));
        assert!(status["stdout"].as_str().unwrap().contains("file.txt"));

        let diff = git_diff(&policy, &json!({})).unwrap();
        assert_eq!(diff["exit_code"].as_i64(), Some(0));
        assert!(diff["stdout"].as_str().unwrap().contains("+gamma"));
    }

    #[test]
    fn git_diff_shows_unstaged_changes() {
        let Some(dir) = modified_repo("diff-unstaged") else {
            return;
        };

        let result = git_diff(&dir.policy(), &json!({})).unwrap();
        assert_eq!(result["exit_code"].as_i64(), Some(0));
        assert!(!result["truncated"].as_bool().unwrap());
        assert_cwd(&result, dir.path());

        let stdout = result["stdout"].as_str().unwrap();
        assert!(stdout.contains("diff --git"));
        assert!(stdout.contains("-beta"));
        assert!(stdout.contains("+gamma"));

        let truncated = git_diff(&dir.policy(), &json!({ "max_chars": 5 })).unwrap();
        assert!(truncated["truncated"].as_bool().unwrap());
        assert!(truncated["stdout"].as_str().unwrap().chars().count() <= 5);
    }

    #[test]
    fn git_diff_supports_staged_stat_and_ref() {
        let Some(dir) = modified_repo("diff-flags") else {
            return;
        };
        let policy = dir.policy();
        git_setup(dir.path(), &["add", "file.txt"]);

        let staged = git_diff(&policy, &json!({ "staged": true })).unwrap();
        assert!(staged["stdout"].as_str().unwrap().contains("+gamma"));

        let unstaged = git_diff(&policy, &json!({})).unwrap();
        assert!(!unstaged["stdout"].as_str().unwrap().contains("+gamma"));

        let stat = git_diff(&policy, &json!({ "staged": true, "stat": true })).unwrap();
        let stat_stdout = stat["stdout"].as_str().unwrap();
        assert!(stat_stdout.contains("file.txt"));
        assert!(stat_stdout.contains('|'));

        let against_head = git_diff(&policy, &json!({ "ref": "HEAD" })).unwrap();
        assert!(against_head["stdout"].as_str().unwrap().contains("+gamma"));
    }

    #[test]
    fn git_diff_filters_by_file_and_by_file_path() {
        let Some(dir) = repo("diff-filter") else {
            return;
        };
        let policy = dir.policy();
        fs::write(dir.path().join("a.txt"), "one\n").expect("write fixture");
        fs::write(dir.path().join("b.txt"), "one\n").expect("write fixture");
        commit_all(dir.path(), "initial");
        fs::write(dir.path().join("a.txt"), "two\n").expect("write fixture");
        fs::write(dir.path().join("b.txt"), "two\n").expect("write fixture");

        let by_file = git_diff(&policy, &json!({ "file": "a.txt" })).unwrap();
        let stdout = by_file["stdout"].as_str().unwrap();
        assert!(stdout.contains("a.txt"));
        assert!(!stdout.contains("b.txt"));

        let file = dir.path().join("b.txt");
        let by_path = git_diff(&policy, &json!({ "path": file.to_string_lossy() })).unwrap();
        let stdout = by_path["stdout"].as_str().unwrap();
        assert!(stdout.contains("b.txt"));
        assert!(!stdout.contains("a.txt"));
        assert_cwd(&by_path, dir.path());
    }

    #[test]
    fn git_diff_rejects_flag_injection_and_invalid_arguments() {
        let dir = TestDir::new("diff-injection");
        let policy = dir.policy();

        for bad_ref in ["--output=owned", "-c", "--", "-"] {
            let error = git_diff(&policy, &json!({ "ref": bad_ref })).unwrap_err();
            assert!(
                error.contains("invalid git ref"),
                "expected git ref rejection for {bad_ref}: {error}"
            );
        }

        let error = git_diff(&policy, &json!({ "ref": "  --help" })).unwrap_err();
        assert!(error.contains("invalid git ref"));

        let error = git_diff(&policy, &json!({ "ref": "   " })).unwrap_err();
        assert!(error.contains("ref must be a non-empty string"));

        let error = git_diff(&policy, &json!({ "ref": 7 })).unwrap_err();
        assert!(error.contains("ref must be a string"));

        let error = git_diff(&policy, &json!({ "file": "   " })).unwrap_err();
        assert!(error.contains("file must be a non-empty string"));

        let error = git_diff(&policy, &json!({ "file": 7 })).unwrap_err();
        assert!(error.contains("file must be a string"));

        let error = git_diff(&policy, &json!({ "path": 7 })).unwrap_err();
        assert!(error.contains("path must be a string"));
    }

    #[test]
    fn git_diff_returns_non_zero_exit_as_data_for_an_unknown_ref() {
        let Some(dir) = modified_repo("diff-bad-ref") else {
            return;
        };

        let result = git_diff(&dir.policy(), &json!({ "ref": "definitely-not-a-ref" })).unwrap();
        assert_ne!(result["exit_code"].as_i64().unwrap(), 0);
        assert!(!result["stderr"].as_str().unwrap().is_empty());
    }

    #[test]
    fn git_ceiling_prevents_repo_discovery_above_the_workspace() {
        let Some(dir) = repo("ceiling") else {
            return;
        };
        let workspace = dir.path().join("workspace");
        fs::create_dir_all(&workspace).expect("create nested workspace");
        let policy = NodePolicy {
            workspace,
            ..NodePolicy::default()
        };

        let result = git_status(&policy, &json!({})).unwrap();
        assert_ne!(
            result["exit_code"].as_i64(),
            Some(0),
            "git must not discover the repository above the sandbox"
        );
        let stderr = result["stderr"].as_str().unwrap_or_default().to_lowercase();
        assert!(
            stderr.contains("not a git repository"),
            "unexpected stderr: {stderr}"
        );
    }

    #[test]
    fn git_diff_rejects_escaping_and_sensitive_pathspecs() {
        let Some(dir) = repo("diff-pathspec") else {
            return;
        };
        let policy = dir.policy();

        for bad in [
            "../outside.txt",
            "/etc/passwd",
            ":(top)orchestrator.json",
            ":/orchestrator.json",
            ":(icase)orchestrator.json",
        ] {
            let error = git_diff(&policy, &json!({ "file": bad })).unwrap_err();
            assert!(
                error.contains("invalid git file pathspec"),
                "unexpected error for {bad}: {error}"
            );
        }
        #[cfg(windows)]
        {
            let error = git_diff(&policy, &json!({ "file": r"C:\Windows\win.ini" })).unwrap_err();
            assert!(
                error.contains("invalid git file pathspec"),
                "unexpected error: {error}"
            );
        }

        let error = git_diff(&policy, &json!({ "file": "orchestrator.json" })).unwrap_err();
        assert!(
            error.contains("sensitive path"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn git_diff_treats_glob_pathspecs_literally() {
        let Some(dir) = repo("diff-literal-glob") else {
            return;
        };
        let policy = dir.policy();
        fs::write(dir.path().join("orchestrator.json"), "secret-v1\n").expect("write fixture");
        commit_all(dir.path(), "initial");
        fs::write(dir.path().join("orchestrator.json"), "secret-v2\n").expect("write fixture");

        let result = git_diff(&policy, &json!({ "file": "orchestrator.jso?" })).unwrap();
        assert_eq!(result["exit_code"].as_i64(), Some(0));
        assert_eq!(result["stdout"].as_str(), Some(""));
    }

    #[test]
    fn git_ceiling_directory_canonicalizes_workspace() {
        let dir = TestDir::new("ceiling-canonical");
        let sub = dir.path().join("sub");
        let workspace = sub.join("workspace");
        fs::create_dir_all(&workspace).expect("create workspace");

        let non_canonical = dir
            .path()
            .join("sub")
            .join("..")
            .join("sub")
            .join("workspace");
        let policy = NodePolicy {
            workspace: non_canonical,
            ..NodePolicy::default()
        };

        assert_eq!(
            git_ceiling_directory(&policy),
            Some(fs::canonicalize(&sub).expect("canonicalize sub"))
        );
    }

    #[test]
    fn truncation_preserves_utf8_boundaries() {
        let (text, truncated) = truncate_text("héllo".as_bytes(), 2);
        assert_eq!(text, "hé");
        assert!(truncated);

        let (text, truncated) = truncate_text("hé".as_bytes(), 10);
        assert_eq!(text, "hé");
        assert!(!truncated);

        let (text, truncated) = truncate_text("abc".as_bytes(), 0);
        assert_eq!(text, "");
        assert!(truncated);
    }

    #[test]
    fn max_chars_defaults_and_clamps() {
        assert_eq!(max_chars_arg(&json!({})), DEFAULT_MAX_CHARS);
        assert_eq!(max_chars_arg(&json!({ "max_chars": 0 })), 1);
        assert_eq!(max_chars_arg(&json!({ "max_chars": -5 })), 1);
        assert_eq!(
            max_chars_arg(&json!({ "max_chars": 1_000_000_000i64 })),
            MAX_MAX_CHARS
        );
        assert_eq!(
            max_chars_arg(&json!({ "max_chars": "42" })),
            DEFAULT_MAX_CHARS
        );
    }
}
