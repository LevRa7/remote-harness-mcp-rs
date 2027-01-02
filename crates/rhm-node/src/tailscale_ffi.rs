//! FFI bridge to the Go `tsnet` Funnel helper.
//!
//! Desktop targets load the platform shared library dynamically at runtime
//! (`tsfunnel.dll` on Windows, `libtsfunnel.so` on Linux, `libtsfunnel.dylib`
//! on macOS) from the on-demand plugin directory (or alongside the executable),
//! and Android spawns `libtsfunnel.so` as a helper subprocess.

#[cfg(all(feature = "tsnet", not(target_os = "android")))]
use std::ffi::{CStr, CString};
#[cfg(all(feature = "tsnet", not(target_os = "android")))]
use std::os::raw::c_char;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Platform-native filename of the dynamically loaded Tailscale Funnel plugin.
pub fn plugin_filename() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "tsfunnel.dll"
    }
    #[cfg(target_os = "macos")]
    {
        "libtsfunnel.dylib"
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        "libtsfunnel.so"
    }
}

/// Directory where the on-demand Tailscale Funnel plugin is installed.
pub fn plugin_install_dir() -> std::path::PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(dir) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            return std::path::PathBuf::from(dir)
                .join("remote-harness-mcp")
                .join("plugins");
        }
        if let Some(home) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
            return std::path::PathBuf::from(home)
                .join(".remote-harness-mcp")
                .join("plugins");
        }
        std::path::PathBuf::from(".rhm-plugins")
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return std::path::PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("remote-harness-mcp")
                .join("plugins");
        }
        std::path::PathBuf::from(".rhm-plugins")
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            return std::path::PathBuf::from(xdg)
                .join("remote-harness-mcp")
                .join("plugins");
        }
        if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
            return std::path::PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("remote-harness-mcp")
                .join("plugins");
        }
        std::path::PathBuf::from(".rhm-plugins")
    }
}

/// Resolve the installed Tailscale Funnel plugin path if present on disk.
///
/// Search order:
/// 1. Explicit `RHM_TSFUNNEL_PATH` (or `RHM_TSFUNNEL_BIN` on Android) override
/// 2. On-demand plugin directory (`plugin_install_dir() / plugin_filename()`)
/// 3. Directory containing the current executable
/// 4. Build-time `TSFUNNEL_DLL_PATH` (when built with `RHM_BUILD_TSFUNNEL=1`)
pub fn resolve_installed_plugin_path() -> Option<std::path::PathBuf> {
    if let Ok(override_path) = std::env::var("RHM_TSFUNNEL_PATH") {
        let trimmed = override_path.trim();
        if !trimmed.is_empty() {
            let candidate = std::path::PathBuf::from(trimmed);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    #[cfg(target_os = "android")]
    if let Ok(bin_path) = std::env::var("RHM_TSFUNNEL_BIN") {
        let trimmed = bin_path.trim();
        if !trimmed.is_empty() {
            let candidate = std::path::PathBuf::from(trimmed);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    let installed = plugin_install_dir().join(plugin_filename());
    if installed.is_file() {
        return Some(installed);
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let next_to_exe = dir.join(plugin_filename());
            if next_to_exe.is_file() {
                return Some(next_to_exe);
            }
        }
    }

    if let Some(build_path) = option_env!("TSFUNNEL_DLL_PATH") {
        let candidate = std::path::PathBuf::from(build_path);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    None
}

/// Whether the Tailscale Funnel shared library is installed and available to load.
pub fn is_plugin_installed() -> bool {
    resolve_installed_plugin_path().is_some()
}

/// Default exponential backoff schedule for Funnel restarts: 2s -> 5s -> 15s -> 30s.
pub const FUNNEL_BACKOFF_DELAYS: [Duration; 4] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(30),
];

/// Continuous healthy uptime required before resetting the Funnel backoff streak.
pub const FUNNEL_HEALTHY_RESET_AFTER: Duration = Duration::from_secs(120);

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

type HealthHook = Arc<dyn Fn(&TailscaleEvent) + Send + Sync>;

static HEALTH_HOOK: OnceLock<RwLock<Option<HealthHook>>> = OnceLock::new();

fn health_hook_slot() -> &'static RwLock<Option<HealthHook>> {
    HEALTH_HOOK.get_or_init(|| RwLock::new(None))
}

fn set_health_hook(hook: Option<HealthHook>) {
    let mut slot = health_hook_slot()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = hook;
}

fn emit_event(event: TailscaleEvent) {
    let hook = {
        let slot = health_hook_slot()
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        slot.clone()
    };
    if let Some(hook) = hook {
        hook(&event);
    }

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

/// Monotonic clock abstraction so unit tests can exercise uptime-based backoff
/// resets without sleeping for 120 seconds.
pub trait FunnelClock: Send + Sync {
    fn now(&self) -> Instant;
}

/// Default monotonic clock backed by [`Instant::now`].
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemFunnelClock;

impl FunnelClock for SystemFunnelClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// Exponential backoff configuration for Tailscale Funnel supervision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunnelBackoffConfig {
    pub delays: Vec<Duration>,
    pub healthy_reset_after: Duration,
    pub max_restarts: Option<u32>,
}

impl Default for FunnelBackoffConfig {
    fn default() -> Self {
        Self {
            delays: FUNNEL_BACKOFF_DELAYS.to_vec(),
            healthy_reset_after: FUNNEL_HEALTHY_RESET_AFTER,
            max_restarts: None,
        }
    }
}

/// Deterministic exponential backoff state machine for Tailscale Funnel.
#[derive(Debug, Clone)]
pub struct FunnelBackoffState {
    config: FunnelBackoffConfig,
    consecutive_failures: u32,
    total_restarts: u64,
}

impl FunnelBackoffState {
    pub fn new(config: FunnelBackoffConfig) -> Self {
        Self {
            config,
            consecutive_failures: 0,
            total_restarts: 0,
        }
    }

    pub fn next_delay(&mut self, healthy_uptime: Duration) -> Option<Duration> {
        if healthy_uptime >= self.config.healthy_reset_after {
            self.reset_streak();
        }
        if let Some(max) = self.config.max_restarts {
            if self.consecutive_failures >= max {
                return None;
            }
        }
        let delay = self.delay_for_step(self.consecutive_failures);
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.total_restarts = self.total_restarts.saturating_add(1);
        Some(delay)
    }

    pub fn reset_streak(&mut self) {
        self.consecutive_failures = 0;
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    pub fn total_restarts(&self) -> u64 {
        self.total_restarts
    }

    fn delay_for_step(&self, step: u32) -> Duration {
        if self.config.delays.is_empty() {
            return Duration::from_secs(30);
        }
        let idx = (step as usize).min(self.config.delays.len() - 1);
        self.config.delays[idx]
    }
}

/// Interruptible shutdown signal shared with [`FunnelWatchdogHandle`].
#[derive(Clone, Default)]
pub struct FunnelStopSignal {
    inner: Arc<(Mutex<bool>, Condvar)>,
}

impl FunnelStopSignal {
    pub fn new() -> Self {
        Self::default()
    }

    /// Request shutdown and wake all sleepers. Returns `true` if this call
    /// transitioned the signal from not-stopped to stopped.
    pub fn stop(&self) -> bool {
        let (lock, cvar) = &*self.inner;
        let mut stopped = lock.lock().unwrap_or_else(|p| p.into_inner());
        if !*stopped {
            *stopped = true;
            cvar.notify_all();
            true
        } else {
            false
        }
    }

    pub fn is_stopped(&self) -> bool {
        let (lock, _) = &*self.inner;
        *lock.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn wait_timeout(&self, duration: Duration) -> bool {
        if duration.is_zero() {
            return self.is_stopped();
        }
        let (lock, cvar) = &*self.inner;
        let mut stopped = lock.lock().unwrap_or_else(|p| p.into_inner());
        let deadline = Instant::now() + duration;
        while !*stopped {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let remaining = deadline.saturating_duration_since(now);
            let (guard, result) = cvar
                .wait_timeout(stopped, remaining)
                .unwrap_or_else(|p| p.into_inner());
            stopped = guard;
            if *stopped {
                return true;
            }
            if result.timed_out() {
                return false;
            }
        }
        true
    }
}

/// Outcome of one blocking Tailscale Funnel execution inside the watchdog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FunnelRunOutcome {
    /// Shutdown was requested via [`FunnelStopSignal`].
    Stopped,
    /// Funnel exited or died unexpectedly while shutdown was NOT requested.
    Exited(String),
    /// Unrecoverable setup/feature error; do not retry.
    Fatal(String),
}

/// Tracks accumulated healthy uptime within a single Funnel attempt.
#[derive(Clone)]
pub struct FunnelHealthTracker {
    clock: Arc<dyn FunnelClock>,
    inner: Arc<Mutex<HealthTrackerInner>>,
}

struct HealthTrackerInner {
    healthy_since: Option<Instant>,
    accumulated: Duration,
}

impl FunnelHealthTracker {
    pub fn new(clock: Arc<dyn FunnelClock>) -> Self {
        Self {
            clock,
            inner: Arc::new(Mutex::new(HealthTrackerInner {
                healthy_since: None,
                accumulated: Duration::ZERO,
            })),
        }
    }

    pub fn mark_healthy(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if guard.healthy_since.is_none() {
            guard.healthy_since = Some(self.clock.now());
        }
    }

    pub fn mark_unhealthy(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(since) = guard.healthy_since.take() {
            guard.accumulated = guard
                .accumulated
                .saturating_add(self.clock.now().saturating_duration_since(since));
        }
    }

    pub fn healthy_uptime(&self) -> Duration {
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let active = guard
            .healthy_since
            .map(|since| self.clock.now().saturating_duration_since(since))
            .unwrap_or(Duration::ZERO);
        guard.accumulated.saturating_add(active)
    }
}

/// Handle to a running Tailscale Funnel auto-restart watchdog.
///
/// Calling [`Self::stop`] (or dropping the handle) cancels any pending backoff
/// sleep immediately, invokes the stop hook to close the active Funnel, and
/// joins the watchdog thread cleanly without spurious restarts.
pub struct FunnelWatchdogHandle {
    stop_signal: FunnelStopSignal,
    stop_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    thread: Option<JoinHandle<()>>,
    restart_count: Arc<AtomicU64>,
    running: Arc<AtomicBool>,
}

impl FunnelWatchdogHandle {
    /// Start supervising Tailscale Funnel with an injected clock and runner.
    pub fn spawn<R, S, C>(
        backoff: FunnelBackoffConfig,
        clock: Arc<dyn FunnelClock>,
        stop_hook: S,
        on_restart: Option<C>,
        mut runner: R,
    ) -> Self
    where
        R: FnMut(&FunnelStopSignal, &FunnelHealthTracker) -> FunnelRunOutcome + Send + 'static,
        S: Fn() + Send + Sync + 'static,
        C: Fn(u32, Duration, &str) + Send + Sync + 'static,
    {
        let stop_signal = FunnelStopSignal::new();
        let thread_stop = stop_signal.clone();
        let stop_hook: Arc<dyn Fn() + Send + Sync> = Arc::new(stop_hook);
        let restart_count = Arc::new(AtomicU64::new(0));
        let thread_restarts = Arc::clone(&restart_count);
        let running = Arc::new(AtomicBool::new(true));
        let thread_running = Arc::clone(&running);

        let handle = thread::spawn(move || {
            let mut backoff_state = FunnelBackoffState::new(backoff);

            loop {
                if thread_stop.is_stopped() {
                    break;
                }

                let tracker = FunnelHealthTracker::new(Arc::clone(&clock));
                let outcome = runner(&thread_stop, &tracker);
                let healthy_uptime = tracker.healthy_uptime();

                if thread_stop.is_stopped() {
                    break;
                }

                match outcome {
                    FunnelRunOutcome::Stopped => break,
                    FunnelRunOutcome::Fatal(reason) => {
                        eprintln!("[tsnet-watchdog] Funnel fatal error, not restarting: {reason}");
                        break;
                    }
                    FunnelRunOutcome::Exited(reason) => {
                        let Some(delay) = backoff_state.next_delay(healthy_uptime) else {
                            eprintln!("[tsnet-watchdog] Funnel exceeded max restarts: {reason}");
                            break;
                        };
                        thread_restarts.store(backoff_state.total_restarts(), Ordering::Release);
                        let attempt = backoff_state.consecutive_failures();
                        eprintln!(
                            "[tsnet-watchdog] Funnel exited unexpectedly ({reason}); restarting in {:?} (attempt {attempt})",
                            delay
                        );
                        if let Some(ref cb) = on_restart {
                            cb(attempt, delay, &reason);
                        }
                        if thread_stop.wait_timeout(delay) {
                            break;
                        }
                    }
                }
            }

            thread_running.store(false, Ordering::Release);
        });

        Self {
            stop_signal,
            stop_hook: Some(stop_hook),
            thread: Some(handle),
            restart_count,
            running,
        }
    }

    pub fn stop_signal(&self) -> FunnelStopSignal {
        self.stop_signal.clone()
    }

    pub fn restart_count(&self) -> u64 {
        self.restart_count.load(Ordering::Acquire)
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    /// Cancel the watchdog, tear down the active Funnel, and join the thread.
    pub fn stop(&mut self) {
        self.stop_signal.stop();
        if let Some(stop_hook) = self.stop_hook.take() {
            stop_hook();
        }
        if let Some(handle) = self.thread.take() {
            if handle.thread().id() != thread::current().id() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for FunnelWatchdogHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

static ACTIVE_WATCHDOG: OnceLock<Mutex<Option<FunnelWatchdogHandle>>> = OnceLock::new();
static FUNNEL_LIFECYCLE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn active_watchdog_slot() -> &'static Mutex<Option<FunnelWatchdogHandle>> {
    ACTIVE_WATCHDOG.get_or_init(|| Mutex::new(None))
}

fn funnel_lifecycle_lock() -> &'static Mutex<()> {
    FUNNEL_LIFECYCLE_LOCK.get_or_init(|| Mutex::new(()))
}

fn install_health_hook(tracker: FunnelHealthTracker) {
    set_health_hook(Some(Arc::new(move |event| match event {
        TailscaleEvent::FunnelReady(_) => tracker.mark_healthy(),
        TailscaleEvent::State(state) if state == "Verified" => {
            tracker.mark_healthy();
        }
        TailscaleEvent::State(state) if state == "Reconnecting" || state == "Unhealthy" => {
            tracker.mark_unhealthy();
        }
        _ => {}
    })));
}

/// Spawn the in-process Tailscale Funnel helper under an auto-restart watchdog.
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
    let _lifecycle_guard = funnel_lifecycle_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    stop_funnel_locked();
    set_event_callback(on_event);

    let hostname = hostname.to_string();
    let auth_key = auth_key.to_string();
    let state_dir = state_dir.map(str::to_string);
    let auth_token = auth_token.to_string();

    let handle = FunnelWatchdogHandle::spawn(
        FunnelBackoffConfig::default(),
        Arc::new(SystemFunnelClock),
        imp::stop_funnel,
        Some(|_attempt: u32, _delay: Duration, _reason: &str| {
            emit_event(TailscaleEvent::State("Reconnecting".to_string()));
        }),
        move |stop_signal, tracker| {
            install_health_hook(tracker.clone());

            let outcome = imp::run_funnel_blocking(
                &hostname,
                &auth_key,
                state_dir.as_deref(),
                mcp_port,
                &auth_token,
                stop_signal,
            );
            set_health_hook(None);
            outcome
        },
    );

    let mut slot = active_watchdog_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = Some(handle);
}

/// Backwards-compatible entry point without a custom state directory or events.
pub fn spawn_funnel(hostname: &str, auth_key: &str, mcp_port: u16, auth_token: &str) {
    spawn_funnel_ex(hostname, auth_key, None, mcp_port, auth_token, None);
}

/// Stop any active Tailscale Funnel server/subprocess, cancel the watchdog
/// without spurious restarts, and clear the event callback.
pub fn stop_funnel() {
    let _lifecycle_guard = funnel_lifecycle_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    stop_funnel_locked();
}

fn stop_funnel_locked() {
    set_event_callback(None);
    set_health_hook(None);
    let existing = {
        let mut slot = active_watchdog_slot()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        slot.take()
    };
    if let Some(mut handle) = existing {
        handle.stop();
    } else {
        imp::stop_funnel();
    }
}

/// Query the Go tsnet Funnel liveness flag when available.
pub fn is_funnel_healthy() -> bool {
    imp::is_funnel_healthy()
}

/// Sign out of the active Tailscale Funnel session and clear local `.tsnet-state`
/// so the next start prompts for a fresh Tailscale authorization.
pub fn logout_funnel(state_dir: Option<&std::path::Path>) -> Result<(), String> {
    let _lifecycle_guard = funnel_lifecycle_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    stop_funnel_locked();

    let dir_str = state_dir.and_then(|p| p.to_str());
    let ffi_res = imp::logout_funnel(dir_str);

    // Always ensure the local state directory is removed even if the Go library
    // wasn't loaded yet or was compiled without LogoutTailscaleFunnel.
    if let Some(dir) = state_dir {
        if dir.exists() {
            std::fs::remove_dir_all(dir).map_err(|e| {
                format!(
                    "failed to remove Tailscale state directory {}: {e}",
                    dir.display()
                )
            })?;
        }
    }

    if let Err(err) = ffi_res {
        if state_dir.is_none() {
            return Err(err);
        }
        eprintln!("[tsnet] logout FFI notice (local state cleared): {err}");
    }
    Ok(())
}

#[cfg(all(feature = "tsnet", target_os = "windows"))]
mod imp {
    use super::{
        report_funnel_error, ts_event_trampoline, FunnelCArgs, FunnelRunOutcome, FunnelStopSignal,
    };

    mod win_loader {
        use std::ffi::{c_void, OsStr};
        use std::os::raw::{c_char, c_int};
        use std::os::windows::ffi::OsStrExt;
        use std::path::{Path, PathBuf};
        use std::sync::atomic::{AtomicUsize, Ordering};

        use super::super::{emit_event, FunnelRunOutcome, TailscaleEvent};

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

        type IsFunnelHealthyFn = unsafe extern "C" fn() -> c_int;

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

        fn resolve_dll_path() -> Option<PathBuf> {
            super::super::resolve_installed_plugin_path()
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
        ) -> FunnelRunOutcome {
            let mut handle = DLL_HANDLE.load(Ordering::Acquire) as *mut c_void;
            if handle.is_null() {
                let Some(dll_path) = resolve_dll_path() else {
                    let message = "Tailscale Funnel plugin is not installed".to_string();
                    eprintln!("[tsnet] {message}");
                    emit_event(TailscaleEvent::Error(message.clone()));
                    return FunnelRunOutcome::Fatal(message);
                };
                handle = load_tsfunnel_dll(&dll_path);
                if handle.is_null() {
                    let err = GetLastError();
                    let message =
                        format!("failed to load {} (Win32 error {err})", dll_path.display());
                    eprintln!("[tsnet] {message}");
                    emit_event(TailscaleEvent::Error(message.clone()));
                    return FunnelRunOutcome::Fatal(message);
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
                return FunnelRunOutcome::Exited("tsnet funnel exited".to_string());
            }

            let legacy_symbol = b"StartTailscaleFunnel\0";
            let legacy_proc = GetProcAddress(handle, legacy_symbol.as_ptr() as *const c_char);
            if !legacy_proc.is_null() {
                let func: StartFunnelFn = std::mem::transmute(legacy_proc);
                func(hostname, auth_key, target_port, auth_token);
                return FunnelRunOutcome::Exited("tsnet funnel exited".to_string());
            }

            let err = GetLastError();
            let dll_label = resolve_dll_path()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "tsfunnel.dll".to_string());
            let message = format!(
                "StartTailscaleFunnelEx/StartTailscaleFunnel symbols not found in {dll_label} \
                 (Win32 error {err})"
            );
            eprintln!("[tsnet] {message}");
            emit_event(TailscaleEvent::Error(message.clone()));
            FunnelRunOutcome::Fatal(message)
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

        pub unsafe fn call_is_funnel_healthy() -> bool {
            let handle = DLL_HANDLE.load(Ordering::Acquire) as *mut c_void;
            if handle.is_null() {
                return false;
            }
            let health_symbol = b"IsTailscaleFunnelHealthy\0";
            let health_proc = GetProcAddress(handle, health_symbol.as_ptr() as *const c_char);
            if !health_proc.is_null() {
                let func: IsFunnelHealthyFn = std::mem::transmute(health_proc);
                return func() != 0;
            }
            false
        }

        pub unsafe fn call_logout_funnel(
            state_dir: *const c_char,
            event_cb: EventCb,
        ) -> Result<(), String> {
            type LogoutFunnelFn = unsafe extern "C" fn(*const c_char, EventCb) -> c_int;
            let mut handle = DLL_HANDLE.load(Ordering::Acquire) as *mut c_void;
            if handle.is_null() {
                let Some(dll_path) = resolve_dll_path() else {
                    return Err("Tailscale Funnel plugin is not installed".to_string());
                };
                handle = load_tsfunnel_dll(&dll_path);
                if handle.is_null() {
                    return Err(format!("tsfunnel DLL not loaded ({})", dll_path.display()));
                }
                DLL_HANDLE.store(handle as usize, Ordering::Release);
            }
            let sym = b"LogoutTailscaleFunnel\0";
            let proc = GetProcAddress(handle, sym.as_ptr() as *const c_char);
            if proc.is_null() {
                return Err("LogoutTailscaleFunnel symbol not found in tsfunnel DLL".to_string());
            }
            let func: LogoutFunnelFn = std::mem::transmute(proc);
            if func(state_dir, event_cb) != 0 {
                Ok(())
            } else {
                Err("LogoutTailscaleFunnel returned failure".to_string())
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
                // If an installed DLL path is present, an absolute path must
                // load with LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR |
                // LOAD_LIBRARY_SEARCH_SYSTEM32 (dependencies resolve from the
                // DLL's own directory and System32, never CWD/PATH).
                if let Some(exe_dir) = resolve_dll_path() {
                    if exe_dir.is_absolute() {
                        assert_eq!(
                            dll_load_flags(&exe_dir),
                            LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32
                        );
                    }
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

    pub fn run_funnel_blocking(
        hostname: &str,
        auth_key: &str,
        state_dir: Option<&str>,
        mcp_port: u16,
        auth_token: &str,
        stop_signal: &FunnelStopSignal,
    ) -> FunnelRunOutcome {
        if stop_signal.is_stopped() {
            return FunnelRunOutcome::Stopped;
        }
        // SEC-13: interior NUL bytes yield a typed error reported through the
        // event callback instead of panicking the node process.
        let args = match FunnelCArgs::new(hostname, auth_key, state_dir, auth_token) {
            Ok(args) => args,
            Err(message) => {
                report_funnel_error(message.clone());
                return FunnelRunOutcome::Fatal(message);
            }
        };
        // Always register the Rust trampoline so Go events continue driving
        // HEALTH_HOOK even when no user EVENT_CALLBACK is set.
        let event_cb: Option<
            extern "C" fn(*const std::os::raw::c_char, *const std::os::raw::c_char),
        > = Some(ts_event_trampoline as _);

        let outcome = unsafe {
            win_loader::call_start_funnel_ex(
                args.hostname.as_ptr(),
                args.auth_key.as_ptr(),
                args.state_dir.as_ptr(),
                mcp_port as i32,
                args.auth_token.as_ptr(),
                event_cb,
            )
        };
        if stop_signal.is_stopped() {
            FunnelRunOutcome::Stopped
        } else {
            outcome
        }
    }

    pub fn stop_funnel() {
        unsafe {
            win_loader::call_stop_funnel();
        }
    }

    pub fn is_funnel_healthy() -> bool {
        unsafe { win_loader::call_is_funnel_healthy() }
    }

    pub fn logout_funnel(state_dir: Option<&str>) -> Result<(), String> {
        let dir_c = std::ffi::CString::new(state_dir.unwrap_or(""))
            .map_err(|e| format!("invalid state_dir: {e}"))?;
        unsafe { win_loader::call_logout_funnel(dir_c.as_ptr(), None) }
    }
}

#[cfg(all(
    feature = "tsnet",
    not(target_os = "windows"),
    not(target_os = "android")
))]
mod imp {
    use std::ffi::{c_void, CStr, CString};
    use std::os::raw::{c_char, c_int};
    use std::os::unix::ffi::OsStrExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{
        emit_event, report_funnel_error, resolve_installed_plugin_path, ts_event_trampoline,
        FunnelCArgs, FunnelRunOutcome, FunnelStopSignal, TailscaleEvent,
    };

    type EventCb = Option<extern "C" fn(*const c_char, *const c_char)>;
    type StartFunnelExFn = unsafe extern "C" fn(
        *const c_char,
        *const c_char,
        *const c_char,
        i32,
        *const c_char,
        EventCb,
    );
    type StopFunnelFn = unsafe extern "C" fn();
    type IsFunnelHealthyFn = unsafe extern "C" fn() -> c_int;
    type LogoutFunnelFn = unsafe extern "C" fn(*const c_char, EventCb) -> c_int;

    #[cfg(target_os = "macos")]
    const RTLD_FLAGS: c_int = 0x2 | 0x4; // RTLD_NOW | RTLD_LOCAL
    #[cfg(not(target_os = "macos"))]
    const RTLD_FLAGS: c_int = 0x2; // RTLD_NOW

    extern "C" {
        fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn dlerror() -> *const c_char;
    }

    static LIB_HANDLE: AtomicUsize = AtomicUsize::new(0);

    unsafe fn last_dlerror() -> String {
        let ptr = dlerror();
        if ptr.is_null() {
            "unknown dlopen error".to_string()
        } else {
            CStr::from_ptr(ptr).to_string_lossy().into_owned()
        }
    }

    unsafe fn ensure_loaded() -> Result<*mut c_void, String> {
        let existing = LIB_HANDLE.load(Ordering::Acquire) as *mut c_void;
        if !existing.is_null() {
            return Ok(existing);
        }
        let Some(lib_path) = resolve_installed_plugin_path() else {
            return Err("Tailscale Funnel plugin is not installed".to_string());
        };
        let c_path = CString::new(lib_path.as_os_str().as_bytes())
            .map_err(|_| format!("invalid plugin path: {}", lib_path.display()))?;
        let handle = dlopen(c_path.as_ptr(), RTLD_FLAGS);
        if handle.is_null() {
            let err = last_dlerror();
            return Err(format!("failed to load {}: {err}", lib_path.display()));
        }
        LIB_HANDLE.store(handle as usize, Ordering::Release);
        Ok(handle)
    }

    pub fn run_funnel_blocking(
        hostname: &str,
        auth_key: &str,
        state_dir: Option<&str>,
        mcp_port: u16,
        auth_token: &str,
        stop_signal: &FunnelStopSignal,
    ) -> FunnelRunOutcome {
        if stop_signal.is_stopped() {
            return FunnelRunOutcome::Stopped;
        }
        // SEC-13: interior NUL bytes yield a typed error reported through the
        // event callback instead of panicking the node process.
        let args = match FunnelCArgs::new(hostname, auth_key, state_dir, auth_token) {
            Ok(args) => args,
            Err(message) => {
                report_funnel_error(message.clone());
                return FunnelRunOutcome::Fatal(message);
            }
        };
        let handle = match unsafe { ensure_loaded() } {
            Ok(handle) => handle,
            Err(message) => {
                eprintln!("[tsnet] {message}");
                emit_event(TailscaleEvent::Error(message.clone()));
                return FunnelRunOutcome::Fatal(message);
            }
        };

        let event_cb: EventCb = Some(ts_event_trampoline as _);
        let sym = b"StartTailscaleFunnelEx\0";
        let proc_ptr = unsafe { dlsym(handle, sym.as_ptr() as *const c_char) };
        if proc_ptr.is_null() {
            let message = format!(
                "StartTailscaleFunnelEx symbol not found in tsfunnel plugin ({})",
                unsafe { last_dlerror() }
            );
            eprintln!("[tsnet] {message}");
            emit_event(TailscaleEvent::Error(message.clone()));
            return FunnelRunOutcome::Fatal(message);
        }

        unsafe {
            let func: StartFunnelExFn = std::mem::transmute(proc_ptr);
            func(
                args.hostname.as_ptr(),
                args.auth_key.as_ptr(),
                args.state_dir.as_ptr(),
                mcp_port as i32,
                args.auth_token.as_ptr(),
                event_cb,
            );
        }
        if stop_signal.is_stopped() {
            FunnelRunOutcome::Stopped
        } else {
            FunnelRunOutcome::Exited("tsnet funnel exited".to_string())
        }
    }

    pub fn stop_funnel() {
        let handle = LIB_HANDLE.load(Ordering::Acquire) as *mut c_void;
        if handle.is_null() {
            return;
        }
        let sym = b"StopTailscaleFunnel\0";
        let proc_ptr = unsafe { dlsym(handle, sym.as_ptr() as *const c_char) };
        if !proc_ptr.is_null() {
            unsafe {
                let func: StopFunnelFn = std::mem::transmute(proc_ptr);
                func();
            }
        }
    }

    pub fn is_funnel_healthy() -> bool {
        let handle = LIB_HANDLE.load(Ordering::Acquire) as *mut c_void;
        if handle.is_null() {
            return false;
        }
        let sym = b"IsTailscaleFunnelHealthy\0";
        let proc_ptr = unsafe { dlsym(handle, sym.as_ptr() as *const c_char) };
        if !proc_ptr.is_null() {
            unsafe {
                let func: IsFunnelHealthyFn = std::mem::transmute(proc_ptr);
                return func() != 0;
            }
        }
        false
    }

    pub fn logout_funnel(state_dir: Option<&str>) -> Result<(), String> {
        let dir_c =
            CString::new(state_dir.unwrap_or("")).map_err(|e| format!("invalid state_dir: {e}"))?;
        let handle = unsafe { ensure_loaded() }?;
        let sym = b"LogoutTailscaleFunnel\0";
        let proc_ptr = unsafe { dlsym(handle, sym.as_ptr() as *const c_char) };
        if proc_ptr.is_null() {
            return Err("LogoutTailscaleFunnel symbol not found in tsfunnel plugin".to_string());
        }
        let ok = unsafe {
            let func: LogoutFunnelFn = std::mem::transmute(proc_ptr);
            func(dir_c.as_ptr(), None)
        };
        if ok != 0 {
            Ok(())
        } else {
            Err("LogoutTailscaleFunnel returned failure".to_string())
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
        build_android_funnel_command, emit_event, FunnelRunOutcome, FunnelStopSignal,
        TailscaleEvent,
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

    pub fn is_funnel_healthy() -> bool {
        let slot = child_slot()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        slot.is_some()
    }

    pub fn logout_funnel(_state_dir: Option<&str>) -> Result<(), String> {
        stop_funnel();
        Ok(())
    }

    pub fn run_funnel_blocking(
        hostname: &str,
        auth_key: &str,
        state_dir: Option<&str>,
        mcp_port: u16,
        auth_token: &str,
        stop_signal: &FunnelStopSignal,
    ) -> FunnelRunOutcome {
        if stop_signal.is_stopped() {
            return FunnelRunOutcome::Stopped;
        }

        let bin_path = match std::env::var("RHM_TSFUNNEL_BIN") {
            Ok(path) if !path.trim().is_empty() => path,
            _ => {
                let message =
                    "RHM_TSFUNNEL_BIN is not set; cannot launch libtsfunnel.so".to_string();
                eprintln!("[tsnet] {message}");
                emit_event(TailscaleEvent::Error(message.clone()));
                return FunnelRunOutcome::Fatal(message);
            }
        };

        let state_dir = state_dir.unwrap_or("./.tsnet-state");
        let mut cmd = build_android_funnel_command(
            &bin_path, hostname, auth_key, state_dir, mcp_port, auth_token,
        );

        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(error) => {
                if stop_signal.is_stopped() {
                    return FunnelRunOutcome::Stopped;
                }
                let message = format!("failed to launch {bin_path}: {error}");
                eprintln!("[tsnet] {message}");
                emit_event(TailscaleEvent::Error(message.clone()));
                return FunnelRunOutcome::Exited(message);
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

        if stop_signal.is_stopped() {
            stop_funnel();
            return FunnelRunOutcome::Stopped;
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

        if stop_signal.is_stopped() {
            return FunnelRunOutcome::Stopped;
        }

        if let Some(status) = exit_status {
            let detail = last_stderr
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            let message = if detail.is_empty() {
                format!("Tailscale helper exited unexpectedly ({status})")
            } else {
                format!("Tailscale helper exited ({status}): {detail}")
            };
            if !status.success() && !emitted_error {
                emit_event(TailscaleEvent::Error(message.clone()));
            }
            return FunnelRunOutcome::Exited(message);
        }

        FunnelRunOutcome::Exited("Tailscale helper exited".to_string())
    }
}

#[cfg(all(not(feature = "tsnet"), not(target_os = "android")))]
mod imp {
    use super::{FunnelRunOutcome, FunnelStopSignal};

    pub fn run_funnel_blocking(
        hostname: &str,
        _auth_key: &str,
        _state_dir: Option<&str>,
        mcp_port: u16,
        _auth_token: &str,
        _stop_signal: &FunnelStopSignal,
    ) -> FunnelRunOutcome {
        eprintln!(
            "[tsnet] In-process Tailscale Funnel is not compiled into this build \
             (hostname={hostname}, port={mcp_port}). Use --cloudflare or run \
             `tailscale funnel` externally."
        );
        FunnelRunOutcome::Fatal(
            "in-process Tailscale Funnel is not compiled into this build".to_string(),
        )
    }

    pub fn stop_funnel() {}

    pub fn is_funnel_healthy() -> bool {
        false
    }

    pub fn logout_funnel(_state_dir: Option<&str>) -> Result<(), String> {
        Ok(())
    }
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

#[cfg(test)]
mod watchdog_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct FakeFunnelClock {
        base: Instant,
        elapsed_ms: AtomicU64,
    }

    impl FakeFunnelClock {
        fn new() -> Self {
            Self {
                base: Instant::now(),
                elapsed_ms: AtomicU64::new(0),
            }
        }

        fn advance(&self, dur: Duration) {
            self.elapsed_ms
                .fetch_add(dur.as_millis() as u64, Ordering::SeqCst);
        }
    }

    impl FunnelClock for FakeFunnelClock {
        fn now(&self) -> Instant {
            self.base + Duration::from_millis(self.elapsed_ms.load(Ordering::SeqCst))
        }
    }

    #[test]
    fn funnel_backoff_escalates_and_caps_at_30s() {
        let mut backoff = FunnelBackoffState::new(FunnelBackoffConfig::default());
        assert_eq!(
            backoff.next_delay(Duration::from_secs(0)),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            backoff.next_delay(Duration::from_secs(10)),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            backoff.next_delay(Duration::from_secs(119)),
            Some(Duration::from_secs(15))
        );
        assert_eq!(
            backoff.next_delay(Duration::from_secs(20)),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            backoff.next_delay(Duration::from_secs(30)),
            Some(Duration::from_secs(30))
        );
        assert_eq!(backoff.consecutive_failures(), 5);
        assert_eq!(backoff.total_restarts(), 5);
    }

    #[test]
    fn funnel_backoff_resets_after_120s_healthy_uptime() {
        let mut backoff = FunnelBackoffState::new(FunnelBackoffConfig::default());
        assert_eq!(
            backoff.next_delay(Duration::from_secs(0)),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            backoff.next_delay(Duration::from_secs(0)),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            backoff.next_delay(Duration::from_secs(120)),
            Some(Duration::from_secs(2))
        );
        assert_eq!(backoff.consecutive_failures(), 1);
        assert_eq!(backoff.total_restarts(), 3);
    }

    #[test]
    fn funnel_stop_signal_wakes_sleep_immediately() {
        let signal = FunnelStopSignal::new();
        let sleeper = signal.clone();

        let stopper = thread::spawn(move || {
            thread::sleep(Duration::from_millis(25));
            signal.stop();
        });

        let start = Instant::now();
        let stopped = sleeper.wait_timeout(Duration::from_secs(30));
        let elapsed = start.elapsed();

        stopper.join().unwrap();
        assert!(stopped);
        assert!(
            elapsed < Duration::from_secs(2),
            "stop must wake 30s backoff wait immediately, took {elapsed:?}"
        );
    }

    #[test]
    fn funnel_watchdog_restarts_and_resets_after_healthy_uptime() {
        let clock = Arc::new(FakeFunnelClock::new());
        let run_clock = Arc::clone(&clock);
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_clone = Arc::clone(&attempts);
        let scheduled = Arc::new(Mutex::new(Vec::<(u32, Duration)>::new()));
        let scheduled_cb = Arc::clone(&scheduled);

        let backoff = FunnelBackoffConfig {
            delays: vec![
                Duration::from_millis(5),
                Duration::from_millis(10),
                Duration::from_millis(20),
                Duration::from_millis(30),
            ],
            healthy_reset_after: Duration::from_secs(120),
            max_restarts: Some(4),
        };

        let mut handle = FunnelWatchdogHandle::spawn(
            backoff,
            clock,
            || {},
            Some(move |attempt: u32, delay: Duration, _reason: &str| {
                scheduled_cb.lock().unwrap().push((attempt, delay));
            }),
            move |stop_signal, tracker| {
                let idx = attempts_clone.fetch_add(1, Ordering::SeqCst);
                if stop_signal.is_stopped() {
                    return FunnelRunOutcome::Stopped;
                }
                match idx {
                    0 | 1 => FunnelRunOutcome::Exited("connect failed".to_string()),
                    2 => {
                        // Healthy for 130s, then degrades for 20s before exiting -> 130s >= 120s resets backoff.
                        tracker.mark_healthy();
                        run_clock.advance(Duration::from_secs(130));
                        tracker.mark_unhealthy();
                        run_clock.advance(Duration::from_secs(20));
                        FunnelRunOutcome::Exited("post-sleep watchdog teardown".to_string())
                    }
                    3 => FunnelRunOutcome::Exited("transient error".to_string()),
                    _ => {
                        stop_signal.stop();
                        FunnelRunOutcome::Stopped
                    }
                }
            },
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        while handle.is_running() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        handle.stop();

        assert_eq!(attempts.load(Ordering::SeqCst), 5);
        assert_eq!(handle.restart_count(), 4);
        assert_eq!(
            *scheduled.lock().unwrap(),
            vec![
                (1, Duration::from_millis(5)),
                (2, Duration::from_millis(10)),
                (1, Duration::from_millis(5)),
                (2, Duration::from_millis(10)),
            ]
        );
    }

    #[test]
    fn funnel_watchdog_explicit_stop_cancels_backoff_without_spurious_restarts() {
        let clock = Arc::new(FakeFunnelClock::new());
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_clone = Arc::clone(&attempts);
        let stop_hook_calls = Arc::new(AtomicUsize::new(0));
        let stop_hook_clone = Arc::clone(&stop_hook_calls);
        let in_backoff = Arc::new(AtomicBool::new(false));
        let in_backoff_cb = Arc::clone(&in_backoff);

        let backoff = FunnelBackoffConfig {
            delays: vec![Duration::from_secs(30)],
            healthy_reset_after: Duration::from_secs(120),
            max_restarts: None,
        };

        let mut handle = FunnelWatchdogHandle::spawn(
            backoff,
            clock,
            move || {
                stop_hook_clone.fetch_add(1, Ordering::SeqCst);
            },
            Some(move |_attempt: u32, _delay: Duration, _reason: &str| {
                in_backoff_cb.store(true, Ordering::SeqCst);
            }),
            move |_stop, _tracker| {
                attempts_clone.fetch_add(1, Ordering::SeqCst);
                FunnelRunOutcome::Exited("unexpected funnel exit".to_string())
            },
        );

        let deadline = Instant::now() + Duration::from_secs(2);
        while !in_backoff.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(in_backoff.load(Ordering::SeqCst));

        let stop_started = Instant::now();
        handle.stop();
        let stop_elapsed = stop_started.elapsed();

        assert!(
            stop_elapsed < Duration::from_secs(2),
            "stop() during 30s backoff must return immediately, took {stop_elapsed:?}"
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(stop_hook_calls.load(Ordering::SeqCst), 1);
        assert!(!handle.is_running());
    }

    #[test]
    fn funnel_watchdog_stop_invokes_stop_hook_and_prevents_restart_while_running() {
        let clock = Arc::new(FakeFunnelClock::new());
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_clone = Arc::clone(&attempts);
        let started = Arc::new(AtomicBool::new(false));
        let started_clone = Arc::clone(&started);
        let active_stop = Arc::new(FunnelStopSignal::new());
        let active_stop_runner = active_stop.clone();

        let mut handle = FunnelWatchdogHandle::spawn(
            FunnelBackoffConfig::default(),
            clock,
            move || {
                active_stop.stop();
            },
            None::<fn(u32, Duration, &str)>,
            move |stop_signal, _tracker| {
                attempts_clone.fetch_add(1, Ordering::SeqCst);
                started_clone.store(true, Ordering::SeqCst);
                let _ = active_stop_runner.wait_timeout(Duration::from_secs(10));
                if stop_signal.is_stopped() {
                    FunnelRunOutcome::Stopped
                } else {
                    FunnelRunOutcome::Exited("unexpected".to_string())
                }
            },
        );

        let deadline = Instant::now() + Duration::from_secs(2);
        while !started.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(started.load(Ordering::SeqCst));

        handle.stop();
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(handle.restart_count(), 0);
        assert!(!handle.is_running());
    }

    #[test]
    fn funnel_watchdog_does_not_restart_on_fatal_error() {
        let clock = Arc::new(FakeFunnelClock::new());
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_clone = Arc::clone(&attempts);

        let mut handle = FunnelWatchdogHandle::spawn(
            FunnelBackoffConfig::default(),
            clock,
            || {},
            None::<fn(u32, Duration, &str)>,
            move |_stop, _tracker| {
                attempts_clone.fetch_add(1, Ordering::SeqCst);
                FunnelRunOutcome::Fatal("missing DLL".to_string())
            },
        );

        let deadline = Instant::now() + Duration::from_secs(2);
        while handle.is_running() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        handle.stop();

        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert_eq!(handle.restart_count(), 0);
    }

    static GLOBAL_HOOK_TEST_LOCK: Mutex<()> = Mutex::new(());

    struct CallbackResetGuard;

    impl Drop for CallbackResetGuard {
        fn drop(&mut self) {
            set_health_hook(None);
            set_event_callback(None);
        }
    }

    #[test]
    fn health_hook_tracks_uptime_and_resets_backoff_when_event_callback_is_none() {
        let _lock = GLOBAL_HOOK_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _reset_guard = CallbackResetGuard;
        set_event_callback(None);

        let clock = Arc::new(FakeFunnelClock::new());
        let run_clock = Arc::clone(&clock);
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_clone = Arc::clone(&attempts);
        let scheduled = Arc::new(Mutex::new(Vec::<(u32, Duration)>::new()));
        let scheduled_cb = Arc::clone(&scheduled);

        let backoff = FunnelBackoffConfig {
            delays: vec![
                Duration::from_millis(5),
                Duration::from_millis(10),
                Duration::from_millis(20),
                Duration::from_millis(30),
            ],
            healthy_reset_after: Duration::from_secs(120),
            max_restarts: Some(4),
        };

        let mut handle = FunnelWatchdogHandle::spawn(
            backoff,
            clock,
            || {},
            Some(move |attempt: u32, delay: Duration, _reason: &str| {
                scheduled_cb.lock().unwrap().push((attempt, delay));
            }),
            move |stop_signal, tracker| {
                let idx = attempts_clone.fetch_add(1, Ordering::SeqCst);
                if stop_signal.is_stopped() {
                    return FunnelRunOutcome::Stopped;
                }
                match idx {
                    0 | 1 => FunnelRunOutcome::Exited("connect failed".to_string()),
                    2 => {
                        install_health_hook(tracker.clone());
                        emit_event(TailscaleEvent::FunnelReady(
                            "https://node.tail.ts.net".to_string(),
                        ));
                        run_clock.advance(Duration::from_secs(110));
                        emit_event(TailscaleEvent::State("Unhealthy".to_string()));
                        run_clock.advance(Duration::from_secs(20));
                        emit_event(TailscaleEvent::State("Verified".to_string()));
                        run_clock.advance(Duration::from_secs(15));
                        set_health_hook(None);
                        FunnelRunOutcome::Exited("post-sleep teardown".to_string())
                    }
                    3 => FunnelRunOutcome::Exited("transient error".to_string()),
                    _ => {
                        stop_signal.stop();
                        FunnelRunOutcome::Stopped
                    }
                }
            },
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        while handle.is_running() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        handle.stop();

        assert_eq!(attempts.load(Ordering::SeqCst), 5);
        assert_eq!(
            *scheduled.lock().unwrap(),
            vec![
                (1, Duration::from_millis(5)),
                (2, Duration::from_millis(10)),
                (1, Duration::from_millis(5)),
                (2, Duration::from_millis(10)),
            ]
        );
    }

    #[cfg(all(feature = "tsnet", not(target_os = "android")))]
    #[test]
    fn ts_event_trampoline_updates_health_tracker_when_event_callback_is_none() {
        let _lock = GLOBAL_HOOK_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _reset_guard = CallbackResetGuard;
        set_event_callback(None);

        let clock = Arc::new(FakeFunnelClock::new());
        let tracker = FunnelHealthTracker::new(clock.clone());
        install_health_hook(tracker.clone());

        ts_event_trampoline(
            c"funnel_ready".as_ptr(),
            c"https://node.tail.ts.net".as_ptr(),
        );
        clock.advance(Duration::from_secs(125));
        ts_event_trampoline(c"state".as_ptr(), c"Reconnecting".as_ptr());
        clock.advance(Duration::from_secs(30));
        assert_eq!(tracker.healthy_uptime(), Duration::from_secs(125));

        ts_event_trampoline(c"state".as_ptr(), c"Verified".as_ptr());
        clock.advance(Duration::from_secs(5));
        assert_eq!(tracker.healthy_uptime(), Duration::from_secs(130));
    }

    #[test]
    fn funnel_watchdog_stop_hook_called_once_across_stop_and_drop() {
        let signal = FunnelStopSignal::new();
        assert!(signal.stop());
        assert!(!signal.stop());

        let clock = Arc::new(FakeFunnelClock::new());
        let stop_hook_calls = Arc::new(AtomicUsize::new(0));
        let stop_hook_clone = Arc::clone(&stop_hook_calls);

        let mut handle = FunnelWatchdogHandle::spawn(
            FunnelBackoffConfig::default(),
            clock,
            move || {
                stop_hook_clone.fetch_add(1, Ordering::SeqCst);
            },
            None::<fn(u32, Duration, &str)>,
            move |stop_signal, _tracker| {
                let _ = stop_signal.wait_timeout(Duration::from_secs(10));
                FunnelRunOutcome::Stopped
            },
        );

        handle.stop();
        handle.stop();
        drop(handle);

        assert_eq!(stop_hook_calls.load(Ordering::SeqCst), 1);
    }
}
