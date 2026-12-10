//! FFI bridge to the Go `tsnet` Funnel helper.
//!
//! Windows loads `tsfunnel.dll` at runtime, Unix targets link the static
//! `libtsfunnel.a` archive, and Android `dlopen()`s `libtsfunnel.so` lazily so
//! the APK can ship the library without linking it at build time.

#[cfg(all(feature = "tsnet", not(target_os = "android")))]
use std::ffi::{CStr, CString};
#[cfg(all(feature = "tsnet", not(target_os = "android")))]
use std::os::raw::c_char;
use std::sync::{Arc, OnceLock, RwLock};

/// Event emitted by the embedded Tailscale Funnel helper.
#[derive(Debug, Clone)]
pub enum TailscaleEvent {
    State(String),
    AuthUrl(String),
    FunnelReady(String),
    Error(String),
}

/// Callback invoked for every [`TailscaleEvent`] coming from Go.
pub type TailscaleEventCallback = Arc<dyn Fn(TailscaleEvent) + Send + Sync>;

static EVENT_CALLBACK: OnceLock<RwLock<Option<TailscaleEventCallback>>> = OnceLock::new();

fn callback_slot() -> &'static RwLock<Option<TailscaleEventCallback>> {
    EVENT_CALLBACK.get_or_init(|| RwLock::new(None))
}

fn set_event_callback(callback: Option<TailscaleEventCallback>) {
    let mut slot = callback_slot()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = callback;
}

#[cfg(any(target_os = "android", feature = "tsnet"))]
fn emit_event(event: TailscaleEvent) {
    // Clone the callback out of the lock before invoking it: user callbacks are
    // free to call back into this module without deadlocking.
    let callback = {
        let slot = callback_slot()
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        slot.clone()
    };
    if let Some(callback) = callback {
        callback(event);
    }
}

/// C ABI trampoline handed to Go.
///
/// The Go helper only passes NUL-terminated strings and may pass NULL when no
/// callback was requested.
#[cfg(all(feature = "tsnet", not(target_os = "android")))]
extern "C" fn ts_event_trampoline(kind: *const c_char, value: *const c_char) {
    if kind.is_null() || value.is_null() {
        return;
    }
    // SAFETY: both pointers are non-null and refer to NUL-terminated strings
    // owned by the Go runtime for the duration of this call.
    let kind = unsafe { CStr::from_ptr(kind) }.to_string_lossy();
    let value = unsafe { CStr::from_ptr(value) }.to_string_lossy();
    let event = match kind.as_ref() {
        "state" => TailscaleEvent::State(value.into_owned()),
        "auth_url" => TailscaleEvent::AuthUrl(value.into_owned()),
        "funnel_ready" => TailscaleEvent::FunnelReady(value.into_owned()),
        "error" => TailscaleEvent::Error(value.into_owned()),
        _ => return,
    };
    emit_event(event);
}

/// NUL-terminated C arguments for the Go helper's C ABI (SEC-13 hardening:
/// interior NUL bytes surface as a typed field error instead of a panic).
///
/// Deliberately does NOT derive `Debug`: the auth key and bearer token are
/// credentials and must never risk being printed via a Debug impl.
#[cfg(all(feature = "tsnet", not(target_os = "android")))]
struct FunnelCArgs {
    hostname: CString,
    auth_key: CString,
    state_dir: CString,
    auth_token: CString,
}

#[cfg(all(feature = "tsnet", not(target_os = "android")))]
impl FunnelCArgs {
    fn new(
        hostname: &str,
        auth_key: &str,
        state_dir: Option<&str>,
        auth_token: &str,
    ) -> Result<Self, String> {
        Ok(Self {
            hostname: cstring_field("hostname", hostname)?,
            auth_key: cstring_field("auth_key", auth_key)?,
            state_dir: cstring_field("state_dir", state_dir.unwrap_or_default())?,
            auth_token: cstring_field("auth_token", auth_token)?,
        })
    }
}

/// Convert one FFI string field, mapping an interior NUL byte to a typed error
/// naming the field. The offending value is deliberately never echoed into
/// the error: it can be a secret (auth key, bearer token).
#[cfg(all(feature = "tsnet", not(target_os = "android")))]
fn cstring_field(field: &str, value: &str) -> Result<CString, String> {
    CString::new(value).map_err(|_| {
        format!("interior NUL byte in {field}; cannot pass to the Tailscale Funnel FFI")
    })
}

/// Report a funnel startup failure without panicking: log it and surface it to
/// the caller through the event callback as a [`TailscaleEvent::Error`].
#[cfg(all(feature = "tsnet", not(target_os = "android")))]
fn report_funnel_error(message: String) {
    eprintln!("[tsnet] {message}");
    emit_event(TailscaleEvent::Error(message));
}

/// Spawn the in-process Tailscale Funnel helper.
///
/// `state_dir` selects where tsnet persists its node identity; an empty value
/// makes Go fall back to `./.tsnet-state`. `on_event` is stored globally and is
/// invoked from the Go helper's threads for state/auth/ready/error updates.
pub fn spawn_funnel_ex(
    hostname: &str,
    auth_key: &str,
    state_dir: Option<&str>,
    mcp_port: u16,
    auth_token: &str,
    on_event: Option<TailscaleEventCallback>,
) {
    set_event_callback(on_event.clone());
    imp::spawn_funnel_ex(
        hostname, auth_key, state_dir, mcp_port, auth_token, on_event,
    );
}

/// Backwards-compatible entry point without a custom state directory or events.
pub fn spawn_funnel(hostname: &str, auth_key: &str, mcp_port: u16, auth_token: &str) {
    spawn_funnel_ex(hostname, auth_key, None, mcp_port, auth_token, None);
}

/// Stop any active Tailscale Funnel server/subprocess and clear the event
/// callback.
pub fn stop_funnel() {
    set_event_callback(None);
    imp::stop_funnel();
}

#[cfg(all(feature = "tsnet", target_os = "windows"))]
mod imp {
    use std::thread;

    use super::{report_funnel_error, ts_event_trampoline, FunnelCArgs, TailscaleEventCallback};

    mod win_loader {
        use std::ffi::{c_void, OsStr};
        use std::os::raw::c_char;
        use std::os::windows::ffi::OsStrExt;
        use std::path::{Path, PathBuf};
        use std::sync::atomic::{AtomicUsize, Ordering};

        use super::super::{emit_event, TailscaleEvent};

        type EventCb = Option<extern "C" fn(*const c_char, *const c_char)>;

        type StartFunnelExFn = unsafe extern "C" fn(
            *const c_char,
            *const c_char,
            *const c_char,
            i32,
            *const c_char,
            EventCb,
        );

        type StartFunnelFn = unsafe extern "C" fn(*const c_char, *const c_char, i32, *const c_char);

        type StopFunnelFn = unsafe extern "C" fn();

        static DLL_HANDLE: AtomicUsize = AtomicUsize::new(0);

        /// `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR` (winbase.h): for an explicit
        /// absolute DLL path, search the DLL's own directory for its
        /// dependencies. Combined with `LOAD_LIBRARY_SEARCH_SYSTEM32`, the
        /// loader never falls back to the process CWD or PATH.
        const LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR: u32 = 0x0000_0100;
        /// `LOAD_LIBRARY_SEARCH_APPLICATION_DIR` (winbase.h): restrict the
        /// search to the directory the executable was launched from.
        const LOAD_LIBRARY_SEARCH_APPLICATION_DIR: u32 = 0x0000_0200;
        /// `LOAD_LIBRARY_SEARCH_SYSTEM32` (winbase.h): restrict the search to
        /// System32 (32/64-bit aware).
        const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;

        extern "system" {
            fn LoadLibraryExW(
                lpLibFileName: *const u16,
                hFile: *mut c_void,
                dwFlags: u32,
            ) -> *mut c_void;
            fn GetProcAddress(hModule: *mut c_void, lpProcName: *const c_char) -> *mut c_void;
            fn GetLastError() -> u32;
        }

        fn resolve_dll_path() -> PathBuf {
            if let Ok(exe) = std::env::current_exe() {
                if let Some(dir) = exe.parent() {
                    let candidate = dir.join("tsfunnel.dll");
                    if candidate.is_file() {
                        return candidate;
                    }
                }
            }
            if let Some(build_path) = option_env!("TSFUNNEL_DLL_PATH") {
                let candidate = PathBuf::from(build_path);
                if candidate.is_file() {
                    return candidate;
                }
            }
            PathBuf::from("tsfunnel.dll")
        }

        /// SEC-13: choose loader flags that defeat DLL search-order hijacking.
        /// An absolute path pins the load to that exact file and resolves its
        /// dependencies from its own directory plus System32; a bare name
        /// searches only the application directory and System32 — never the
        /// CWD or PATH.
        fn dll_load_flags(dll_path: &Path) -> u32 {
            if dll_path.is_absolute() {
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32
            } else {
                LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32
            }
        }

        fn load_tsfunnel_dll(dll_path: &Path) -> *mut c_void {
            // `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR` requires a fully-qualified
            // Windows path, so normalize any `/` separators to `\` before
            // encoding (a forward slash would defeat the pinned load dir).
            let wide: Vec<u16> = OsStr::new(dll_path)
                .encode_wide()
                .map(|unit| {
                    if unit == u16::from(b'/') {
                        u16::from(b'\\')
                    } else {
                        unit
                    }
                })
                .chain(std::iter::once(0))
                .collect();
            // SAFETY: `wide` is a valid NUL-terminated UTF-16 path and
            // LoadLibraryExW only reads it for the duration of the call.
            unsafe {
                LoadLibraryExW(
                    wide.as_ptr(),
                    std::ptr::null_mut(),
                    dll_load_flags(dll_path),
                )
            }
        }

        pub unsafe fn call_start_funnel_ex(
            hostname: *const c_char,
            auth_key: *const c_char,
            state_dir: *const c_char,
            target_port: i32,
            auth_token: *const c_char,
            event_cb: EventCb,
        ) {
            let mut handle = DLL_HANDLE.load(Ordering::Acquire) as *mut c_void;
            if handle.is_null() {
                let dll_path = resolve_dll_path();
                handle = load_tsfunnel_dll(&dll_path);
                if handle.is_null() {
                    let err = GetLastError();
                    let message =
                        format!("failed to load {} (Win32 error {err})", dll_path.display());
                    eprintln!("[tsnet] {message}");
                    emit_event(TailscaleEvent::Error(message));
                    return;
                }
                DLL_HANDLE.store(handle as usize, Ordering::Release);
            }

            let ex_symbol = b"StartTailscaleFunnelEx\0";
            let ex_proc = GetProcAddress(handle, ex_symbol.as_ptr() as *const c_char);
            if !ex_proc.is_null() {
                let func: StartFunnelExFn = std::mem::transmute(ex_proc);
                func(
                    hostname,
                    auth_key,
                    state_dir,
                    target_port,
                    auth_token,
                    event_cb,
                );
                return;
            }

            let legacy_symbol = b"StartTailscaleFunnel\0";
            let legacy_proc = GetProcAddress(handle, legacy_symbol.as_ptr() as *const c_char);
            if !legacy_proc.is_null() {
                let func: StartFunnelFn = std::mem::transmute(legacy_proc);
                func(hostname, auth_key, target_port, auth_token);
                return;
            }

            let err = GetLastError();
            let message = format!(
                "StartTailscaleFunnelEx/StartTailscaleFunnel symbols not found in {} \
                 (Win32 error {err})",
                resolve_dll_path().display()
            );
            eprintln!("[tsnet] {message}");
            emit_event(TailscaleEvent::Error(message));
        }

        pub unsafe fn call_stop_funnel() {
            let handle = DLL_HANDLE.load(Ordering::Acquire) as *mut c_void;
            if handle.is_null() {
                return;
            }
            let stop_symbol = b"StopTailscaleFunnel\0";
            let stop_proc = GetProcAddress(handle, stop_symbol.as_ptr() as *const c_char);
            if !stop_proc.is_null() {
                let func: StopFunnelFn = std::mem::transmute(stop_proc);
                func();
            }
        }

        #[cfg(test)]
        mod tests {
            use super::*;

            #[test]
            fn load_flag_constants_match_winbase_values() {
                // Guard the raw flag values against typos: they are passed
                // straight to LoadLibraryExW and a wrong bit silently reopens
                // the default (hijackable) search order.
                assert_eq!(LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, 0x0000_0100);
                assert_eq!(LOAD_LIBRARY_SEARCH_APPLICATION_DIR, 0x0000_0200);
                assert_eq!(LOAD_LIBRARY_SEARCH_SYSTEM32, 0x0000_0800);
            }

            #[test]
            fn absolute_dll_path_pins_dll_load_dir_and_system32() {
                let exe_dir = resolve_dll_path();
                // Whatever resolve_dll_path() returns, an absolute path must
                // load with LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR |
                // LOAD_LIBRARY_SEARCH_SYSTEM32 (dependencies resolve from the
                // DLL's own directory and System32, never CWD/PATH).
                if exe_dir.is_absolute() {
                    assert_eq!(
                        dll_load_flags(&exe_dir),
                        LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32
                    );
                }
                assert_eq!(
                    dll_load_flags(Path::new(r"C:\apps\rhm\tsfunnel.dll")),
                    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32
                );
                assert_eq!(
                    dll_load_flags(Path::new(r"\\server\share\tsfunnel.dll")),
                    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32
                );
            }

            #[test]
            fn bare_dll_name_restricts_search_to_app_dir_and_system32() {
                // A bare name must never resolve through the CWD or PATH.
                assert_eq!(
                    dll_load_flags(Path::new("tsfunnel.dll")),
                    LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32
                );
                assert_eq!(
                    dll_load_flags(Path::new(r"..\hijack\tsfunnel.dll")),
                    LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32
                );
            }
        }
    }

    pub fn spawn_funnel_ex(
        hostname: &str,
        auth_key: &str,
        state_dir: Option<&str>,
        mcp_port: u16,
        auth_token: &str,
        on_event: Option<TailscaleEventCallback>,
    ) {
        // SEC-13: interior NUL bytes yield a typed error reported through the
        // event callback instead of panicking the node process.
        let args = match FunnelCArgs::new(hostname, auth_key, state_dir, auth_token) {
            Ok(args) => args,
            Err(message) => {
                report_funnel_error(message);
                return;
            }
        };
        let event_cb: Option<
            extern "C" fn(*const std::os::raw::c_char, *const std::os::raw::c_char),
        > = on_event.as_ref().map(|_| ts_event_trampoline as _);

        thread::spawn(move || unsafe {
            win_loader::call_start_funnel_ex(
                args.hostname.as_ptr(),
                args.auth_key.as_ptr(),
                args.state_dir.as_ptr(),
                mcp_port as i32,
                args.auth_token.as_ptr(),
                event_cb,
            );
        });
    }

    pub fn stop_funnel() {
        unsafe {
            win_loader::call_stop_funnel();
        }
    }
}

#[cfg(all(
    feature = "tsnet",
    not(target_os = "windows"),
    not(target_os = "android")
))]
mod imp {
    use std::os::raw::c_char;
    use std::thread;

    use super::{report_funnel_error, ts_event_trampoline, FunnelCArgs, TailscaleEventCallback};

    extern "C" {
        fn StartTailscaleFunnelEx(
            hostname: *const c_char,
            auth_key: *const c_char,
            state_dir: *const c_char,
            target_port: i32,
            auth_token: *const c_char,
            event_cb: Option<extern "C" fn(*const c_char, *const c_char)>,
        );
        fn StopTailscaleFunnel();
    }

    pub fn spawn_funnel_ex(
        hostname: &str,
        auth_key: &str,
        state_dir: Option<&str>,
        mcp_port: u16,
        auth_token: &str,
        on_event: Option<TailscaleEventCallback>,
    ) {
        // SEC-13: interior NUL bytes yield a typed error reported through the
        // event callback instead of panicking the node process.
        let args = match FunnelCArgs::new(hostname, auth_key, state_dir, auth_token) {
            Ok(args) => args,
            Err(message) => {
                report_funnel_error(message);
                return;
            }
        };
        let event_cb: Option<extern "C" fn(*const c_char, *const c_char)> =
            on_event.as_ref().map(|_| ts_event_trampoline as _);

        thread::spawn(move || unsafe {
            StartTailscaleFunnelEx(
                args.hostname.as_ptr(),
                args.auth_key.as_ptr(),
                args.state_dir.as_ptr(),
                mcp_port as i32,
                args.auth_token.as_ptr(),
                event_cb,
            );
        });
    }

    pub fn stop_funnel() {
        unsafe {
            StopTailscaleFunnel();
        }
    }
}

#[cfg(any(target_os = "android", test))]
fn build_android_funnel_command(
    bin_path: &str,
    hostname: &str,
    auth_key: &str,
    state_dir: &str,
    mcp_port: u16,
    auth_token: &str,
) -> std::process::Command {
    let mut cmd = std::process::Command::new(bin_path);
    cmd.arg("--hostname")
        .arg(hostname)
        .arg("--state-dir")
        .arg(state_dir)
        .arg("--port")
        .arg(mcp_port.to_string())
        .env("RHM_TS_TOKEN", auth_token)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if !auth_key.is_empty() {
        cmd.env("TSFUNNEL_AUTH_KEY", auth_key);
    } else {
        cmd.env_remove("TSFUNNEL_AUTH_KEY");
    }
    cmd
}

#[cfg(target_os = "android")]
mod imp {
    use std::io::{BufRead, BufReader};
    use std::os::raw::c_int;
    use std::process::Child;
    use std::sync::{Arc, Mutex, OnceLock};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{
        build_android_funnel_command, emit_event, TailscaleEvent, TailscaleEventCallback,
    };

    const SIGTERM: c_int = 15;
    const GRACEFUL_STOP_TIMEOUT: Duration = Duration::from_secs(2);
    const GRACEFUL_STOP_POLL_INTERVAL: Duration = Duration::from_millis(50);

    extern "C" {
        fn kill(pid: c_int, sig: c_int) -> c_int;
    }

    static ACTIVE_CHILD: OnceLock<Mutex<Option<Child>>> = OnceLock::new();

    fn child_slot() -> &'static Mutex<Option<Child>> {
        ACTIVE_CHILD.get_or_init(|| Mutex::new(None))
    }

    fn terminate_child(mut child: Child) {
        // Reap immediately if already exited so we never signal a recycled PID.
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        if let Ok(pid) = c_int::try_from(child.id()) {
            if pid > 0 {
                // SAFETY: `child` has not been waited on yet, so `pid` still
                // refers to our child process.
                let rc = unsafe { kill(pid, SIGTERM) };
                if rc == 0 {
                    let deadline = Instant::now() + GRACEFUL_STOP_TIMEOUT;
                    loop {
                        match child.try_wait() {
                            Ok(Some(_)) => return,
                            Ok(None) if Instant::now() < deadline => {
                                thread::sleep(GRACEFUL_STOP_POLL_INTERVAL);
                            }
                            _ => break,
                        }
                    }
                }
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    }

    pub fn stop_funnel() {
        let child = {
            let mut slot = child_slot()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.take()
        };
        if let Some(child) = child {
            terminate_child(child);
        }
    }

    pub fn spawn_funnel_ex(
        hostname: &str,
        auth_key: &str,
        state_dir: Option<&str>,
        mcp_port: u16,
        auth_token: &str,
        _on_event: Option<TailscaleEventCallback>,
    ) {
        stop_funnel();

        let bin_path = match std::env::var("RHM_TSFUNNEL_BIN") {
            Ok(path) if !path.trim().is_empty() => path,
            _ => {
                let message =
                    "RHM_TSFUNNEL_BIN is not set; cannot launch libtsfunnel.so".to_string();
                eprintln!("[tsnet] {message}");
                emit_event(TailscaleEvent::Error(message));
                return;
            }
        };

        let hostname = hostname.to_string();
        let auth_key = auth_key.to_string();
        let state_dir = state_dir.unwrap_or("./.tsnet-state").to_string();
        let auth_token = auth_token.to_string();

        thread::spawn(move || {
            let mut cmd = build_android_funnel_command(
                &bin_path,
                &hostname,
                &auth_key,
                &state_dir,
                mcp_port,
                &auth_token,
            );

            let mut child = match cmd.spawn() {
                Ok(child) => child,
                Err(error) => {
                    let message = format!("failed to launch {bin_path}: {error}");
                    eprintln!("[tsnet] {message}");
                    emit_event(TailscaleEvent::Error(message));
                    return;
                }
            };

            let stdout = child.stdout.take();
            let stderr = child.stderr.take();
            let child_pid = child.id();

            {
                let mut slot = child_slot()
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                *slot = Some(child);
            }

            let last_stderr = Arc::new(Mutex::new(String::new()));
            let stderr_capture = Arc::clone(&last_stderr);
            let stderr_thread = thread::spawn(move || {
                if let Some(stderr) = stderr {
                    let reader = BufReader::new(stderr);
                    for line in reader.lines().map_while(Result::ok) {
                        eprintln!("[tsnet-proc] {line}");
                        let mut guard = stderr_capture
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        *guard = line;
                    }
                }
            });

            let mut emitted_error = false;
            if let Some(stdout) = stdout {
                let reader = BufReader::new(stdout);
                for line in reader.lines().map_while(Result::ok) {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
                        let kind = val.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                        let value = val
                            .get("value")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        match kind {
                            "state" => emit_event(TailscaleEvent::State(value)),
                            "auth_url" => emit_event(TailscaleEvent::AuthUrl(value)),
                            "funnel_ready" => emit_event(TailscaleEvent::FunnelReady(value)),
                            "error" => {
                                emitted_error = true;
                                emit_event(TailscaleEvent::Error(value));
                            }
                            _ => {}
                        }
                    }
                }
            }

            let _ = stderr_thread.join();

            // Reap the child only if it is still the active child (not killed by stop_funnel).
            let exit_status = {
                let mut slot = child_slot()
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if slot.as_ref().is_some_and(|c| c.id() == child_pid) {
                    slot.take().and_then(|mut c| c.wait().ok())
                } else {
                    None
                }
            };

            if let Some(status) = exit_status {
                if !status.success() && !emitted_error {
                    let detail = last_stderr
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .clone();
                    let message = if detail.is_empty() {
                        format!("Tailscale helper exited unexpectedly ({status})")
                    } else {
                        format!("Tailscale helper exited ({status}): {detail}")
                    };
                    emit_event(TailscaleEvent::Error(message));
                }
            }
        });
    }
}

#[cfg(all(not(feature = "tsnet"), not(target_os = "android")))]
mod imp {
    use super::TailscaleEventCallback;

    pub fn spawn_funnel_ex(
        hostname: &str,
        _auth_key: &str,
        _state_dir: Option<&str>,
        mcp_port: u16,
        _auth_token: &str,
        _on_event: Option<TailscaleEventCallback>,
    ) {
        eprintln!(
            "[tsnet] In-process Tailscale Funnel is not compiled into this build \
             (hostname={hostname}, port={mcp_port}). Use --cloudflare or run \
             `tailscale funnel` externally."
        );
    }

    pub fn stop_funnel() {}
}

#[cfg(all(test, feature = "tsnet", not(target_os = "android")))]
mod tests {
    use super::*;

    #[test]
    fn funnel_c_args_convert_nul_free_strings() {
        let args = FunnelCArgs::new(
            "node-a",
            "tskey-auth",
            Some("C:/state/dir"),
            "tok-123-secret",
        )
        .expect("NUL-free FFI arguments convert without panic");
        assert_eq!(args.hostname.to_bytes(), b"node-a");
        assert_eq!(args.auth_key.to_bytes(), b"tskey-auth");
        assert_eq!(args.state_dir.to_bytes(), b"C:/state/dir");
        assert_eq!(args.auth_token.to_bytes(), b"tok-123-secret");

        // `None` state dir follows the C ABI contract: an empty string.
        let default_args = FunnelCArgs::new("node-a", "tskey", None, "tok")
            .expect("None state dir converts to an empty C string");
        assert_eq!(default_args.state_dir.to_bytes(), b"");
    }

    #[test]
    fn funnel_c_args_reject_interior_nul_bytes_per_field() {
        // Each field maps an interior NUL byte to a typed error naming the
        // field instead of panicking (SEC-13).
        type FunnelCase = (&'static str, Box<dyn Fn() -> Result<FunnelCArgs, String>>);
        let cases: [FunnelCase; 5] = [
            (
                "hostname",
                Box::new(|| FunnelCArgs::new("node\0-a", "", None, "")),
            ),
            (
                "auth_key",
                Box::new(|| FunnelCArgs::new("node", "tskey\0-1", None, "")),
            ),
            (
                "state_dir",
                Box::new(|| FunnelCArgs::new("node", "", Some("dir\0x"), "")),
            ),
            (
                "auth_token",
                Box::new(|| FunnelCArgs::new("node", "", None, "tok\0en")),
            ),
            (
                "state_dir",
                // The `None` fallback path must be validated too.
                Box::new(|| FunnelCArgs::new("node", "", Some("\0"), "")),
            ),
        ];
        for (expected_field, attempt) in cases {
            // Match instead of `expect_err` so the (secret-bearing) Ok value
            // is never Debug-printed on a failure.
            let Err(err) = attempt() else {
                panic!("interior NUL byte in {expected_field} must yield an error, not panic");
            };
            assert!(
                err.contains(expected_field),
                "error must name the offending field '{expected_field}': {err}"
            );
            assert!(
                !err.contains('\0'),
                "error must not echo the raw value: {err:?}"
            );
        }
    }

    #[test]
    fn funnel_c_args_error_does_not_echo_secret_values() {
        // The auth_key and bearer token can be credentials: a conversion
        // failure must never leak them into logs or error events.
        let secret_key = "tskey-secret\0value";
        let Err(err) = FunnelCArgs::new("node", secret_key, None, "tok") else {
            panic!("interior NUL in auth_key must yield an error, not panic");
        };
        assert!(
            !err.contains("tskey-secret"),
            "leaked auth key in error: {err}"
        );

        let secret_token = "bearer-secret\0value";
        let Err(err) = FunnelCArgs::new("node", "", None, secret_token) else {
            panic!("interior NUL in auth_token must yield an error, not panic");
        };
        assert!(
            !err.contains("bearer-secret"),
            "leaked bearer token in error: {err}"
        );
        assert!(
            err.contains("auth_token"),
            "error must name the offending field: {err}"
        );
    }
}

#[cfg(test)]
mod android_funnel_command_tests {
    use super::build_android_funnel_command;
    use std::ffi::OsStr;

    #[test]
    fn android_funnel_command_passes_auth_key_via_env_not_argv() {
        let cmd = build_android_funnel_command(
            "/data/app/libtsfunnel.so",
            "pixel-9",
            "tskey-auth-secret-123",
            "/data/data/rhm/tsnet",
            18096,
            "bearer-tok-456",
        );

        let args: Vec<&OsStr> = cmd.get_args().collect();
        assert!(!args.contains(&OsStr::new("--auth-key")));
        assert!(!args.contains(&OsStr::new("tskey-auth-secret-123")));

        let envs: std::collections::HashMap<&OsStr, Option<&OsStr>> = cmd.get_envs().collect();
        assert_eq!(
            envs.get(OsStr::new("TSFUNNEL_AUTH_KEY")).copied().flatten(),
            Some(OsStr::new("tskey-auth-secret-123"))
        );
        assert_eq!(
            envs.get(OsStr::new("RHM_TS_TOKEN")).copied().flatten(),
            Some(OsStr::new("bearer-tok-456"))
        );
    }

    #[test]
    fn android_funnel_command_omits_auth_key_env_when_empty() {
        let cmd = build_android_funnel_command(
            "/data/app/libtsfunnel.so",
            "pixel-9",
            "",
            "/data/data/rhm/tsnet",
            18096,
            "bearer-tok-456",
        );

        let args: Vec<&OsStr> = cmd.get_args().collect();
        assert!(!args.contains(&OsStr::new("--auth-key")));

        let envs: std::collections::HashMap<&OsStr, Option<&OsStr>> = cmd.get_envs().collect();
        assert_eq!(
            envs.get(OsStr::new("TSFUNNEL_AUTH_KEY")).copied(),
            Some(None),
            "empty auth_key should explicitly remove TSFUNNEL_AUTH_KEY from child env"
        );
    }
}
