//! Safe access to the Termux:API command set.
//!
//! Every `termux-*` command this project may run is listed in
//! [`REQUIRED_COMMANDS`]; nothing outside that allowlist can reach an exec.
//! Commands are always started as an argv list (never through a shell), are
//! bounded by a hard timeout, and every failure is returned as a JSON object a
//! caller can act on instead of a panic or an opaque process error.
//!
//! The Android 16 behaviour that motivated several details here: a refused
//! permission is printed as `{"error": "Please grant ..."}` on **stdout** with
//! exit code 0. A runner that only looks at the exit code reports an empty
//! answer instead of a missing permission, so the JSON payload is inspected on
//! success as well.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// Every Termux:API command this project may execute, sorted alphabetically.
///
/// The inventory reported to a model and the allowlist enforced before an exec
/// are the same list, so they cannot drift apart.
pub const REQUIRED_COMMANDS: &[&str] = &[
    "termux-battery-status",
    "termux-brightness",
    "termux-call-log",
    "termux-camera-info",
    "termux-camera-photo",
    "termux-clipboard-get",
    "termux-clipboard-set",
    "termux-contact-list",
    "termux-dialog",
    "termux-download",
    "termux-fingerprint",
    "termux-infrared-frequencies",
    "termux-infrared-transmit",
    "termux-job-scheduler",
    "termux-location",
    "termux-media-player",
    "termux-media-scan",
    "termux-microphone-record",
    "termux-notification",
    "termux-notification-list",
    "termux-notification-remove",
    "termux-open",
    "termux-open-url",
    "termux-sensor",
    "termux-share",
    "termux-sms-list",
    "termux-sms-send",
    "termux-storage-get",
    "termux-telephony-call",
    "termux-telephony-cellinfo",
    "termux-telephony-deviceinfo",
    "termux-toast",
    "termux-torch",
    "termux-tts-engines",
    "termux-tts-speak",
    "termux-usb",
    "termux-vibrate",
    "termux-volume",
    "termux-wake-lock",
    "termux-wake-unlock",
    "termux-wallpaper",
    "termux-wifi-connectioninfo",
    "termux-wifi-enable",
    "termux-wifi-scaninfo",
];

/// Without these three a phone cannot even be described: battery, clipboard
/// and the notification channel. A partial install is reported as not
/// installed.
pub const MANDATORY_COMMANDS: &[&str] = &[
    "termux-battery-status",
    "termux-clipboard-get",
    "termux-notification",
];

/// The one sentence a user needs when a `termux-*` command is missing. Both
/// halves matter: an app from a *different* store than the package fails to
/// bind, which looks exactly like "the command is not installed".
pub const TERMUX_API_FIX: &str = "install the Termux:API app from the SAME store as Termux \
(F-Droid or GitHub, never mixed) and run `pkg install termux-api`";

/// Told whenever a command exists but never answers. Android freezes the
/// Termux:API app in the background, and the binder call then waits forever.
pub const TERMUX_TIMEOUT_FIX: &str = "open the Termux:API app once after installing it, and \
disable battery optimisation for Termux and Termux:API";

/// Told when `~/storage/shared` is missing: that symlink is the only reason the
/// node can read or write the phone's own storage.
pub const TERMUX_STORAGE_FIX: &str = "run `termux-setup-storage` in Termux and grant the \
storage permission it asks for";

/// Default budget for one `termux-*` command, in milliseconds.
pub const DEFAULT_TIMEOUT_MS: u64 = 6_000;

const MIN_TIMEOUT_MS: u64 = 500;
const MAX_TIMEOUT_MS: u64 = 60_000;

/// Where Termux really lives. `$PREFIX` is not trusted on its own - many build
/// systems export it - so the application data path is an independent signal.
const TERMUX_BIN_DIR: &str = "/data/data/com.termux/files/usr/bin";

/// Android permission-denial vocabulary from the Termux:API app.
const PERMISSION_PHRASES: &[&str] = &[
    "permission denied",
    "not granted",
    "requires permission",
    "securityexception",
    "location services",
    "user denied",
    "no such file or directory: /dev/video",
    "please grant",
];

/// Words that turn a plain noun ("camera", "microphone") into a permission
/// failure. The nouns alone are not enough: "no camera found" is a hardware
/// answer, not a permission one.
const PERMISSION_CONTEXT: &[&str] = &[
    "permission",
    "denied",
    "not granted",
    "securityexception",
    "security exception",
    "not allowed",
    "forbidden",
    "unauthorized",
    "requires",
];

/// True only inside Termux on Android.
///
/// A phone is never Windows: a Windows host that happens to export
/// `TERMUX_VERSION` (a CI matrix, a wrapper script, WSL leaking through) must
/// still take the Windows path and never run phone commands.
pub fn is_termux_env() -> bool {
    if cfg!(windows) {
        return false;
    }
    if cfg!(target_os = "android") {
        return true;
    }
    std::env::var("TERMUX_VERSION").is_ok_and(|value| !value.trim().is_empty())
        || std::env::var("PREFIX").is_ok_and(|value| value.contains("com.termux"))
        || Path::new(TERMUX_BIN_DIR).is_dir()
}

/// The security guard: only bare `termux-*` names from the allowlist may run.
///
/// A caller must never be able to turn a tool argument into arbitrary
/// execution, so a path separator is refused as well:
/// `termux-../../bin/sh` satisfies a prefix check while escaping the allowlist.
pub fn is_allowed_command(cmd: &str) -> bool {
    !cmd.contains('/') && !cmd.contains('\\') && REQUIRED_COMMANDS.contains(&cmd)
}

/// Cheap inventory probe: resolve the command without starting a process.
pub fn command_exists(cmd: &str) -> bool {
    resolve_command_path(cmd).is_some()
}

/// Resolve `cmd` under `$PREFIX/bin`, Termux's fixed bin directory and `PATH`.
///
/// A missing command is answered from the filesystem, exactly like
/// `shutil.which`, so a status call never pays for a failed spawn.
pub(crate) fn resolve_command_path(cmd: &str) -> Option<PathBuf> {
    if cmd.is_empty() || cmd.contains('/') || cmd.contains('\\') {
        return None;
    }

    let mut candidates: Vec<PathBuf> = Vec::new();

    if let Ok(prefix) = std::env::var("PREFIX") {
        let prefix = prefix.trim();
        if !prefix.is_empty() {
            candidates.push(Path::new(prefix).join("bin").join(cmd));
        }
    }

    if !cfg!(windows) {
        candidates.push(Path::new(TERMUX_BIN_DIR).join(cmd));
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&path_var) {
            candidates.push(directory.join(cmd));
        }
    }

    candidates.into_iter().find(|path| is_executable_file(path))
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    path.is_file()
        && std::fs::metadata(path)
            .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

/// Clamp a caller-provided timeout into a range that is always usable.
pub fn clamp_timeout_ms(timeout_ms: u64) -> u64 {
    timeout_ms.clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS)
}

/// Run one allowlisted `termux-*` command as argv and classify the outcome.
///
/// The return value is always JSON: `ok`, `refused`, `missing`, `timeout`,
/// `denied` or `error`. The function never panics and never invokes a shell.
pub fn run_termux_raw(
    cmd: &str,
    args: &[&str],
    stdin_data: Option<&[u8]>,
    timeout_ms: u64,
) -> Value {
    if !is_allowed_command(cmd) {
        return json!({
            "ok": false,
            "reason": "refused",
            "command": cmd,
            "message": format!("refused: '{}' is not an allowed termux-* command", cmd),
        });
    }

    let Some(resolved_path) = resolve_command_path(cmd) else {
        return json!({
            "ok": false,
            "reason": "missing",
            "command": cmd,
            "missing": true,
            "fix": TERMUX_API_FIX,
            "message": format!("the {} command is not installed", cmd),
        });
    };

    let clamped_ms = clamp_timeout_ms(timeout_ms);

    let mut command = Command::new(&resolved_path);
    command
        .args(args)
        .stdin(if stdin_data.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return json!({
                "ok": false,
                "reason": "error",
                "command": cmd,
                "spawn_error": true,
                "message": format!("could not run {cmd}: {error}"),
            });
        }
    };

    // Read both pipes on their own threads so a full pipe buffer can never
    // deadlock the parent while it waits for the child.
    let stdout_handle = child.stdout.take().map(spawn_pipe_reader);
    let stderr_handle = child.stderr.take().map(spawn_pipe_reader);

    if let Some(data) = stdin_data {
        if let Some(mut stdin) = child.stdin.take() {
            // Dropping the handle after the write closes the pipe, so the child
            // observes EOF instead of waiting for more input.
            let _ = stdin.write_all(data);
        }
    }

    let deadline = Instant::now() + Duration::from_millis(clamped_ms);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    // The reader threads own the pipe handles. They are detached
                    // when this function returns: joining could block forever if
                    // the killed child left a grandchild holding a pipe open,
                    // which would defeat the timeout we are reporting.
                    return json!({
                        "ok": false,
                        "reason": "timeout",
                        "command": cmd,
                        "timeout": true,
                        "timeout_ms": clamped_ms,
                        "fix": TERMUX_TIMEOUT_FIX,
                        "message": format!("{} timed out after {}ms", cmd, clamped_ms),
                    });
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return json!({
                    "ok": false,
                    "reason": "error",
                    "command": cmd,
                    "message": format!("could not wait for {}: {}", cmd, error),
                });
            }
        }
    };

    let stdout = collect_pipe(stdout_handle);
    let stderr = collect_pipe(stderr_handle);
    let exit_code = status.code().unwrap_or(-1);

    // A refused permission is printed as JSON on stdout with exit code 0 by
    // Termux:API on Android 16. Inspect both streams: stderr for ordinary
    // failures and the stdout JSON payload even on success.
    let stderr_denied = exit_code != 0 && is_permission_denial(&stderr);
    let json_error = json_error_message(&stdout);
    let json_denied = json_error.as_deref().is_some_and(is_permission_denial);

    if stderr_denied || json_denied {
        let combined = format!("{stderr}\n{stdout}");
        let detail = json_error
            .filter(|message| !message.trim().is_empty())
            .unwrap_or_else(|| {
                if !stderr.trim().is_empty() {
                    stderr.trim().to_string()
                } else if !stdout.trim().is_empty() {
                    stdout.trim().to_string()
                } else {
                    format!("{cmd} was denied permission")
                }
            });
        return json!({
            "ok": false,
            "reason": "denied",
            "denied": true,
            "command": cmd,
            "exit_code": exit_code,
            "stdout": stdout,
            "stderr": stderr,
            "fix": permission_fix_for(cmd, &combined),
            "message": detail,
        });
    }

    if exit_code != 0 {
        let message = if !stderr.trim().is_empty() {
            stderr.trim().to_string()
        } else {
            format!("{} exited with {}", cmd, exit_code)
        };
        return json!({
            "ok": false,
            "reason": "error",
            "command": cmd,
            "exit_code": exit_code,
            "stdout": stdout,
            "stderr": stderr,
            "message": message,
        });
    }

    json!({
        "ok": true,
        "stdout": stdout,
        "stderr": stderr,
        "exit_code": 0,
    })
}

/// Run a command and return its trimmed stdout as `value` on success.
pub fn run_termux_text(cmd: &str, args: &[&str], timeout_ms: u64) -> Value {
    let raw = run_termux_raw(cmd, args, None, timeout_ms);
    if raw.get("ok").and_then(Value::as_bool) == Some(true) {
        let value = raw
            .get("stdout")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        return json!({ "ok": true, "value": value });
    }
    raw
}

/// Run a command and parse its JSON stdout, tolerating plain-text answers.
pub fn run_termux_json(cmd: &str, args: &[&str], timeout_ms: u64) -> Value {
    let raw = run_termux_raw(cmd, args, None, timeout_ms);
    if raw.get("ok").and_then(Value::as_bool) != Some(true) {
        return raw;
    }
    let stdout = raw
        .get("stdout")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    parse_termux_json_output(cmd, stdout)
}

/// Parse a successful command's stdout without turning a text answer into an
/// error: several commands (`termux-open`, `termux-toast`) answer with a
/// sentence or with nothing at all.
fn parse_termux_json_output(cmd: &str, stdout: &str) -> Value {
    if stdout.is_empty() {
        return json!({
            "ok": true,
            "data": Value::Null,
            "parsed": false,
            "raw": "",
        });
    }

    match serde_json::from_str::<Value>(stdout) {
        Ok(parsed) => {
            let error_message = parsed
                .get("error")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|message| !message.is_empty())
                .map(str::to_string);

            if let Some(message) = error_message {
                let denied = is_permission_denial(&message);
                if denied {
                    let fix = permission_fix_for(cmd, &message);
                    return json!({
                        "ok": false,
                        "reason": "denied",
                        "denied": true,
                        "command": cmd,
                        "message": message,
                        "fix": fix,
                        "raw": stdout,
                    });
                }
                return json!({
                    "ok": false,
                    "reason": "error",
                    "command": cmd,
                    "message": message,
                    "raw": stdout,
                });
            }

            json!({
                "ok": true,
                "data": parsed,
                "parsed": true,
            })
        }
        Err(_) => json!({
            "ok": true,
            "data": Value::Null,
            "parsed": false,
            "raw": stdout,
        }),
    }
}

fn spawn_pipe_reader<R>(mut pipe: R) -> JoinHandle<Vec<u8>>
where
    R: Read + Send + 'static,
{
    thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = pipe.read_to_end(&mut buffer);
        buffer
    })
}

fn collect_pipe(handle: Option<JoinHandle<Vec<u8>>>) -> String {
    let bytes = handle
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    let text = String::from_utf8_lossy(&bytes);
    normalize_newlines(&text)
}

fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn json_error_message(stdout: &str) -> Option<String> {
    let parsed: Value = serde_json::from_str(stdout.trim()).ok()?;
    parsed
        .get("error")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .map(str::to_string)
}

/// All of the "Android said no" vocabulary lives in this one function.
fn is_permission_denial(text: &str) -> bool {
    let lowered = text.to_ascii_lowercase();
    if lowered.is_empty() {
        return false;
    }

    if PERMISSION_PHRASES
        .iter()
        .any(|phrase| lowered.contains(*phrase))
    {
        return true;
    }

    let has_context = PERMISSION_CONTEXT
        .iter()
        .any(|word| lowered.contains(*word));

    if !has_context {
        return false;
    }

    lowered.contains("camera")
        || lowered.contains("microphone")
        || lowered.contains("audio record")
        || lowered.contains("recording")
}

/// The permission behind a failing command, preferring the text's own evidence
/// over the command map.
fn permission_api_for(cmd: &str, text: &str) -> &'static str {
    let lowered = text.to_ascii_lowercase();

    if lowered.contains("camera") || lowered.contains("/dev/video") {
        return "camera";
    }
    if lowered.contains("microphone")
        || lowered.contains("audio record")
        || lowered.contains("recording")
    {
        return "microphone";
    }
    if lowered.contains("location") {
        return "location";
    }

    match cmd {
        "termux-call-log" => "call_log",
        "termux-camera-info" | "termux-camera-photo" => "camera",
        "termux-clipboard-get" | "termux-clipboard-set" => "clipboard",
        "termux-contact-list" => "contacts",
        "termux-fingerprint" => "biometric",
        "termux-location" => "location",
        "termux-microphone-record" => "microphone",
        "termux-notification" | "termux-notification-list" | "termux-notification-remove" => {
            "notification"
        }
        "termux-sensor" => "sensors",
        "termux-sms-list" | "termux-sms-send" => "sms",
        "termux-storage-get" => "storage",
        "termux-telephony-call" | "termux-telephony-cellinfo" | "termux-telephony-deviceinfo" => {
            "telephony"
        }
        "termux-usb" => "usb",
        "termux-wifi-connectioninfo" | "termux-wifi-enable" | "termux-wifi-scaninfo" => "wifi",
        _ => "",
    }
}

fn permission_fix_for(cmd: &str, text: &str) -> String {
    let api = permission_api_for(cmd, text);
    let api = if api.is_empty() { "requested" } else { api };
    format!(
        "grant the {api} permission to Termux:API in Android Settings > Apps > \
Termux:API > Permissions"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_commands_are_the_sorted_termux_allowlist() {
        assert_eq!(REQUIRED_COMMANDS.len(), 44);
        assert!(REQUIRED_COMMANDS
            .iter()
            .all(|cmd| cmd.starts_with("termux-")));

        let mut sorted = REQUIRED_COMMANDS.to_vec();
        sorted.sort_unstable();
        assert_eq!(sorted, REQUIRED_COMMANDS.to_vec());

        assert_eq!(MANDATORY_COMMANDS.len(), 3);
        assert!(MANDATORY_COMMANDS
            .iter()
            .all(|cmd| REQUIRED_COMMANDS.contains(cmd)));
    }

    #[test]
    fn allowlist_rejects_paths_and_unknown_commands() {
        assert!(is_allowed_command("termux-toast"));
        assert!(is_allowed_command("termux-battery-status"));

        for rejected in [
            "sh",
            "rm",
            "../termux-toast",
            "termux-toast/foo",
            "termux-unknown",
            "",
        ] {
            assert!(
                !is_allowed_command(rejected),
                "{rejected:?} must not be allowed"
            );
        }
    }

    #[test]
    fn disallowed_command_is_refused_without_spawning() {
        let value = run_termux_raw("sh", &["-c", "echo hacked"], None, 6_000);
        assert_eq!(value.get("ok").and_then(Value::as_bool), Some(false));
        assert_eq!(value.get("reason").and_then(Value::as_str), Some("refused"));
        assert_eq!(value.get("command").and_then(Value::as_str), Some("sh"));
    }

    #[test]
    fn allowed_but_missing_command_reports_missing_and_fix() {
        let missing = REQUIRED_COMMANDS
            .iter()
            .copied()
            .find(|cmd| !command_exists(cmd));

        // On a fully provisioned Termux host every command may exist. The
        // missing-path contract is then already covered by command_exists; the
        // assertion below still runs on the Windows/Linux/macOS test hosts where
        // no termux-* command is installed.
        if let Some(cmd) = missing {
            let value = run_termux_raw(cmd, &[], None, 500);
            assert_eq!(value.get("ok").and_then(Value::as_bool), Some(false));
            assert_eq!(value.get("reason").and_then(Value::as_str), Some("missing"));
            assert_eq!(value.get("missing").and_then(Value::as_bool), Some(true));
            assert_eq!(
                value.get("fix").and_then(Value::as_str),
                Some(TERMUX_API_FIX)
            );
        }
    }

    #[test]
    fn timeout_is_clamped_to_safe_bounds() {
        assert_eq!(clamp_timeout_ms(0), 500);
        assert_eq!(clamp_timeout_ms(499), 500);
        assert_eq!(clamp_timeout_ms(500), 500);
        assert_eq!(clamp_timeout_ms(6_000), 6_000);
        assert_eq!(clamp_timeout_ms(60_000), 60_000);
        assert_eq!(clamp_timeout_ms(999_999), 60_000);
    }

    #[test]
    fn permission_denial_is_detected_in_stderr_and_android16_json() {
        assert!(is_permission_denial(
            "SecurityException: permission denied for camera"
        ));
        assert!(is_permission_denial(
            "java.lang.SecurityException: Permission Denial: reading"
        ));
        assert!(is_permission_denial(
            "location services are disabled; please grant location permission"
        ));
        assert!(is_permission_denial(
            "{\"error\":\"Please grant the following permission to use this command: \
android.permission.ACCESS_COARSE_LOCATION\"}"
        ));
        assert!(is_permission_denial("camera not allowed for this app"));

        // A hardware answer is not a permission answer.
        assert!(!is_permission_denial("no camera found"));
        assert!(!is_permission_denial(""));
    }

    #[test]
    fn json_parser_handles_objects_arrays_text_and_errors() {
        let object = parse_termux_json_output(
            "termux-battery-status",
            "{\"percentage\":87,\"status\":\"CHARGING\"}",
        );
        assert_eq!(object.get("ok").and_then(Value::as_bool), Some(true));
        assert_eq!(object.get("parsed").and_then(Value::as_bool), Some(true));
        assert_eq!(
            object
                .get("data")
                .and_then(|data| data.get("percentage"))
                .and_then(Value::as_i64),
            Some(87)
        );

        let array = parse_termux_json_output("termux-camera-info", "[{\"id\":0}]");
        assert_eq!(
            array
                .get("data")
                .and_then(Value::as_array)
                .map(|items| items.len()),
            Some(1)
        );

        let empty = parse_termux_json_output("termux-toast", "");
        assert_eq!(empty.get("parsed").and_then(Value::as_bool), Some(false));
        assert!(empty.get("data").is_some_and(Value::is_null));
        assert_eq!(empty.get("raw").and_then(Value::as_str), Some(""));

        let text = parse_termux_json_output("termux-open", "opened ok");
        assert_eq!(text.get("ok").and_then(Value::as_bool), Some(true));
        assert_eq!(text.get("parsed").and_then(Value::as_bool), Some(false));
        assert_eq!(text.get("raw").and_then(Value::as_str), Some("opened ok"));

        let error = parse_termux_json_output(
            "termux-location",
            "{\"error\":\"Please grant the following permission to use this command: \
android.permission.ACCESS_FINE_LOCATION\"}",
        );
        assert_eq!(error.get("ok").and_then(Value::as_bool), Some(false));
        assert_eq!(error.get("reason").and_then(Value::as_str), Some("denied"));
        assert!(error
            .get("fix")
            .and_then(Value::as_str)
            .is_some_and(|fix| fix.contains("location")));
    }
}
