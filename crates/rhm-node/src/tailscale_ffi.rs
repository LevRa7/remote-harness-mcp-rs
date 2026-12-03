//! FFI bridge to the Go `tsnet` Funnel helper.
//!
//! Windows loads `tsfunnel.dll` at runtime, Unix targets link the static
//! `libtsfunnel.a` archive, and Android `dlopen()`s `libtsfunnel.so` lazily so
//! the APK can ship the library without linking it at build time.

#[cfg(all(feature = "tsnet", not(target_os = "android")))]
use std::ffi::CStr;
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
    use std::ffi::CString;
    use std::thread;

    use super::{ts_event_trampoline, TailscaleEventCallback};

    mod win_loader {
        use std::ffi::{c_void, OsStr};
        use std::os::raw::c_char;
        use std::os::windows::ffi::OsStrExt;
        use std::path::PathBuf;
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

        extern "system" {
            fn LoadLibraryW(lpLibFileName: *const u16) -> *mut c_void;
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
                let wide: Vec<u16> = OsStr::new(&dll_path)
                    .encode_wide()
                    .chain(std::iter::once(0))
                    .collect();
                handle = LoadLibraryW(wide.as_ptr());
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
    }

    pub fn spawn_funnel_ex(
        hostname: &str,
        auth_key: &str,
        state_dir: Option<&str>,
        mcp_port: u16,
        auth_token: &str,
        on_event: Option<TailscaleEventCallback>,
    ) {
        let c_hostname = CString::new(hostname).expect("Failed to create CString for hostname");
        let c_auth_key = CString::new(auth_key).expect("Failed to create CString for auth_key");
        let c_state_dir = CString::new(state_dir.unwrap_or_default())
            .expect("Failed to create CString for state_dir");
        let c_auth_token =
            CString::new(auth_token).expect("Failed to create CString for auth_token");
        let event_cb: Option<
            extern "C" fn(*const std::os::raw::c_char, *const std::os::raw::c_char),
        > = on_event.as_ref().map(|_| ts_event_trampoline as _);

        thread::spawn(move || unsafe {
            win_loader::call_start_funnel_ex(
                c_hostname.as_ptr(),
                c_auth_key.as_ptr(),
                c_state_dir.as_ptr(),
                mcp_port as i32,
                c_auth_token.as_ptr(),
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
    use std::ffi::CString;
    use std::os::raw::c_char;
    use std::thread;

    use super::TailscaleEventCallback;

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
        let c_hostname = CString::new(hostname).expect("Failed to create CString for hostname");
        let c_auth_key = CString::new(auth_key).expect("Failed to create CString for auth_key");
        let c_state_dir = CString::new(state_dir.unwrap_or_default())
            .expect("Failed to create CString for state_dir");
        let c_auth_token =
            CString::new(auth_token).expect("Failed to create CString for auth_token");
        let event_cb: Option<extern "C" fn(*const c_char, *const c_char)> =
            on_event.as_ref().map(|_| super::ts_event_trampoline as _);

        thread::spawn(move || unsafe {
            StartTailscaleFunnelEx(
                c_hostname.as_ptr(),
                c_auth_key.as_ptr(),
                c_state_dir.as_ptr(),
                mcp_port as i32,
                c_auth_token.as_ptr(),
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

#[cfg(target_os = "android")]
mod imp {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::thread;

    use super::{emit_event, TailscaleEvent, TailscaleEventCallback};

    static ACTIVE_CHILD: OnceLock<Mutex<Option<Child>>> = OnceLock::new();

    fn child_slot() -> &'static Mutex<Option<Child>> {
        ACTIVE_CHILD.get_or_init(|| Mutex::new(None))
    }

    pub fn stop_funnel() {
        let mut slot = child_slot()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(mut child) = slot.take() {
            let _ = child.kill();
            let _ = child.wait();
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
            let mut cmd = Command::new(&bin_path);
            cmd.arg("--hostname")
                .arg(&hostname)
                .arg("--state-dir")
                .arg(&state_dir)
                .arg("--port")
                .arg(mcp_port.to_string())
                .env("RHM_TS_TOKEN", &auth_token)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            if !auth_key.is_empty() {
                cmd.arg("--auth-key").arg(&auth_key);
            }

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
