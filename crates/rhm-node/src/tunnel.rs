//! Process supervisor and post-sleep auto-restart watchdog for `cloudflared`
//! Quick Tunnels.
//!
//! Monitors a spawned `cloudflared tunnel --url ...` child process and restarts
//! it with exponential backoff (`2s -> 5s -> 15s -> 30s` cap, resetting after
//! `120s` of healthy uptime) if the child exits unexpectedly while shutdown has
//! not been requested.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Default exponential backoff schedule: 2s -> 5s -> 15s -> 30s (capped).
pub const DEFAULT_BACKOFF_DELAYS: [Duration; 4] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(30),
];

/// Continuous healthy uptime required before resetting the backoff streak.
pub const DEFAULT_HEALTHY_RESET_AFTER: Duration = Duration::from_secs(120);

const DEFAULT_URL_TIMEOUT: Duration = Duration::from_secs(30);
const CHILD_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Abstraction over monotonic time so unit tests can verify uptime-based
/// backoff resets deterministically without sleeping for 120 seconds.
pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;
}

/// Standard monotonic wall-clock implementation backed by [`Instant::now`].
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// Configuration for the watchdog's exponential backoff policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackoffConfig {
    /// Ordered sequence of restart delays; once exhausted, the final entry
    /// acts as the delay cap.
    pub delays: Vec<Duration>,
    /// Healthy uptime threshold after which the failure streak resets to step 0.
    pub healthy_reset_after: Duration,
    /// Optional cap on consecutive failures before stopping restarts.
    pub max_restarts: Option<u32>,
}

impl Default for BackoffConfig {
    fn default() -> Self {
        Self {
            delays: DEFAULT_BACKOFF_DELAYS.to_vec(),
            healthy_reset_after: DEFAULT_HEALTHY_RESET_AFTER,
            max_restarts: None,
        }
    }
}

/// Deterministic exponential backoff state machine.
#[derive(Debug, Clone)]
pub struct BackoffState {
    config: BackoffConfig,
    consecutive_failures: u32,
    total_restarts: u64,
}

impl BackoffState {
    pub fn new(config: BackoffConfig) -> Self {
        Self {
            config,
            consecutive_failures: 0,
            total_restarts: 0,
        }
    }

    /// Record an unexpected termination after `healthy_uptime` and compute the
    /// next restart delay, or `None` if `max_restarts` was reached.
    ///
    /// If the tunnel stayed healthy for at least `healthy_reset_after`, the
    /// failure streak resets so the next restart uses the initial delay (2s).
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

    /// Reset the consecutive failure streak (e.g. after sustained healthy uptime).
    pub fn reset_streak(&mut self) {
        self.consecutive_failures = 0;
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    pub fn total_restarts(&self) -> u64 {
        self.total_restarts
    }

    pub fn current_delay(&self) -> Duration {
        self.delay_for_step(self.consecutive_failures)
    }

    fn delay_for_step(&self, step: u32) -> Duration {
        if self.config.delays.is_empty() {
            return Duration::from_secs(30);
        }
        let idx = (step as usize).min(self.config.delays.len() - 1);
        self.config.delays[idx]
    }
}

/// Interruptible cancellation primitive shared between [`TunnelWatchdog`] and
/// its caller so `stop()` wakes any in-progress backoff sleep immediately.
#[derive(Clone, Default)]
pub struct StopSignal {
    inner: Arc<(Mutex<bool>, Condvar)>,
}

impl StopSignal {
    pub fn new() -> Self {
        Self::default()
    }

    /// Request shutdown and wake all sleepers immediately.
    pub fn stop(&self) {
        let (lock, cvar) = &*self.inner;
        let mut stopped = lock.lock().unwrap_or_else(|p| p.into_inner());
        if !*stopped {
            *stopped = true;
            cvar.notify_all();
        }
    }

    /// Returns `true` if shutdown has been requested.
    pub fn is_stopped(&self) -> bool {
        let (lock, _) = &*self.inner;
        *lock.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Sleep up to `duration`, returning `true` immediately if [`Self::stop`]
    /// was called (either before or during the wait), or `false` on timeout.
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

/// Configuration for supervising a `cloudflared` quick-tunnel child process.
#[derive(Debug, Clone)]
pub struct CloudflaredConfig {
    pub binary: PathBuf,
    pub local_host: String,
    pub local_port: u16,
    pub extra_args: Vec<String>,
    pub url_timeout: Duration,
    pub backoff: BackoffConfig,
}

impl CloudflaredConfig {
    pub fn new(local_port: u16) -> Self {
        Self {
            binary: PathBuf::from("cloudflared"),
            local_host: "127.0.0.1".to_string(),
            local_port,
            extra_args: Vec::new(),
            url_timeout: DEFAULT_URL_TIMEOUT,
            backoff: BackoffConfig::default(),
        }
    }
}

/// Lifecycle state reported by [`TunnelWatchdog`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TunnelState {
    Starting,
    Running {
        url: Option<String>,
        pid: Option<u32>,
        attempt: u32,
    },
    Backoff {
        attempt: u32,
        delay: Duration,
        reason: String,
    },
    Stopped,
}

/// Structured lifecycle events emitted by [`TunnelWatchdog`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TunnelEvent {
    StateChanged(TunnelState),
    UrlAssigned(String),
    Exited {
        pid: Option<u32>,
        code: Option<i32>,
        healthy_uptime: Duration,
        reason: String,
    },
    RestartScheduled {
        attempt: u32,
        delay: Duration,
    },
    Error(String),
}

pub type TunnelEventCallback = Arc<dyn Fn(TunnelEvent) + Send + Sync>;

/// Outcome of a single tunnel process execution inside the watchdog loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TunnelRunOutcome {
    /// Shutdown was requested via [`StopSignal`].
    Stopped,
    /// The process terminated unexpectedly while shutdown was NOT requested.
    Exited {
        pid: Option<u32>,
        code: Option<i32>,
        reason: String,
    },
    /// Unrecoverable configuration error; do not retry.
    Fatal(String),
}

/// Extract a `https://*.trycloudflare.com` quick-tunnel URL from cloudflared output.
pub fn extract_quick_tunnel_url(text: &str) -> Option<String> {
    let mut search_from = 0;
    while let Some(rel) = text[search_from..].find("https://") {
        let start = search_from + rel;
        let rest = &text[start..];
        let end = rest
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')' | ']' | '|')
            })
            .unwrap_or(rest.len());
        let candidate = rest[..end].trim_end_matches(['.', ',', ';', ':']);
        if is_valid_trycloudflare_url(candidate) {
            return Some(candidate.to_string());
        }
        search_from = start + "https://".len();
    }
    None
}

fn is_valid_trycloudflare_url(url: &str) -> bool {
    let Some(host_and_path) = url.strip_prefix("https://") else {
        return false;
    };
    let host = host_and_path.split('/').next().unwrap_or("");
    let lower = host.to_ascii_lowercase();
    let Some(sub) = lower.strip_suffix(".trycloudflare.com") else {
        return false;
    };
    !sub.is_empty()
        && !sub.starts_with('-')
        && !sub.ends_with('-')
        && sub
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Construct the `cloudflared` quick-tunnel [`Command`].
pub fn build_quick_tunnel_command(config: &CloudflaredConfig) -> Command {
    let target = format!("http://{}:{}", config.local_host, config.local_port);
    let mut cmd = Command::new(&config.binary);
    cmd.args(["tunnel", "--url", target.as_str(), "--no-autoupdate"])
        .args(&config.extra_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

/// Handle to a running `cloudflared` quick-tunnel auto-restart watchdog.
///
/// Calling [`Self::stop`] (or dropping the handle) cancels any pending backoff
/// sleep immediately, terminates an active child process, and joins the
/// supervisor thread without spawning spurious restarts.
pub struct TunnelWatchdog {
    stop_signal: StopSignal,
    thread: Option<JoinHandle<()>>,
    restart_count: Arc<AtomicU64>,
    running: Arc<AtomicBool>,
}

impl TunnelWatchdog {
    /// Start supervising a `cloudflared` quick-tunnel with default monotonic
    /// clock and exponential backoff.
    pub fn start_cloudflared(
        config: CloudflaredConfig,
        on_event: Option<TunnelEventCallback>,
    ) -> Self {
        let backoff = config.backoff.clone();
        Self::start_with_runner(
            backoff,
            Arc::new(SystemClock),
            on_event,
            move |stop_signal, mark_ready| run_cloudflared_once(&config, stop_signal, mark_ready),
        )
    }

    /// Start the watchdog loop with an injected clock and runner closure.
    pub fn start_with_runner<F>(
        backoff: BackoffConfig,
        clock: Arc<dyn Clock>,
        on_event: Option<TunnelEventCallback>,
        mut runner: F,
    ) -> Self
    where
        F: FnMut(&StopSignal, &dyn Fn(Option<String>, Option<u32>)) -> TunnelRunOutcome
            + Send
            + 'static,
    {
        let stop_signal = StopSignal::new();
        let thread_stop = stop_signal.clone();
        let restart_count = Arc::new(AtomicU64::new(0));
        let thread_restarts = Arc::clone(&restart_count);
        let running = Arc::new(AtomicBool::new(true));
        let thread_running = Arc::clone(&running);

        let handle = thread::spawn(move || {
            let mut backoff_state = BackoffState::new(backoff);
            let mut attempt: u32 = 0;

            loop {
                if thread_stop.is_stopped() {
                    break;
                }

                emit_tunnel_event(&on_event, TunnelEvent::StateChanged(TunnelState::Starting));

                let healthy_since = Mutex::new(None::<Instant>);
                let mark_ready = |url: Option<String>, pid: Option<u32>| {
                    {
                        let mut slot = healthy_since.lock().unwrap_or_else(|p| p.into_inner());
                        if slot.is_none() {
                            *slot = Some(clock.now());
                        }
                    }
                    if let Some(ref assigned) = url {
                        emit_tunnel_event(&on_event, TunnelEvent::UrlAssigned(assigned.clone()));
                    }
                    emit_tunnel_event(
                        &on_event,
                        TunnelEvent::StateChanged(TunnelState::Running { url, pid, attempt }),
                    );
                };

                let outcome = runner(&thread_stop, &mark_ready);
                let healthy_uptime = {
                    let slot = healthy_since.lock().unwrap_or_else(|p| p.into_inner());
                    slot.map(|since| clock.now().saturating_duration_since(since))
                        .unwrap_or(Duration::ZERO)
                };

                if thread_stop.is_stopped() {
                    break;
                }

                match outcome {
                    TunnelRunOutcome::Stopped => break,
                    TunnelRunOutcome::Fatal(message) => {
                        eprintln!("[tunnel-watchdog] fatal error, stopping restarts: {message}");
                        emit_tunnel_event(&on_event, TunnelEvent::Error(message));
                        break;
                    }
                    TunnelRunOutcome::Exited { pid, code, reason } => {
                        emit_tunnel_event(
                            &on_event,
                            TunnelEvent::Exited {
                                pid,
                                code,
                                healthy_uptime,
                                reason: reason.clone(),
                            },
                        );

                        let Some(delay) = backoff_state.next_delay(healthy_uptime) else {
                            let msg =
                                format!("cloudflared quick-tunnel exceeded max restarts: {reason}");
                            eprintln!("[tunnel-watchdog] {msg}");
                            emit_tunnel_event(&on_event, TunnelEvent::Error(msg));
                            break;
                        };

                        thread_restarts.store(backoff_state.total_restarts(), Ordering::Release);
                        attempt = backoff_state.consecutive_failures();
                        eprintln!(
                            "[tunnel-watchdog] quick-tunnel exited ({reason}); restarting in {:?} (attempt {attempt})",
                            delay
                        );
                        emit_tunnel_event(
                            &on_event,
                            TunnelEvent::RestartScheduled { attempt, delay },
                        );
                        emit_tunnel_event(
                            &on_event,
                            TunnelEvent::StateChanged(TunnelState::Backoff {
                                attempt,
                                delay,
                                reason,
                            }),
                        );

                        if thread_stop.wait_timeout(delay) {
                            break;
                        }
                    }
                }
            }

            thread_running.store(false, Ordering::Release);
            emit_tunnel_event(&on_event, TunnelEvent::StateChanged(TunnelState::Stopped));
        });

        Self {
            stop_signal,
            thread: Some(handle),
            restart_count,
            running,
        }
    }

    /// Return a cloneable [`StopSignal`] linked to this watchdog.
    pub fn stop_signal(&self) -> StopSignal {
        self.stop_signal.clone()
    }

    /// Total number of restart attempts scheduled so far.
    pub fn restart_count(&self) -> u64 {
        self.restart_count.load(Ordering::Acquire)
    }

    /// Returns `true` while the supervisor thread has not exited.
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    /// Cancel any pending backoff sleep, stop any active tunnel, and wait for
    /// the supervisor thread to exit cleanly. Safe to call multiple times.
    pub fn stop(&mut self) {
        self.stop_signal.stop();
        if let Some(handle) = self.thread.take() {
            if handle.thread().id() != thread::current().id() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for TunnelWatchdog {
    fn drop(&mut self) {
        self.stop();
    }
}

fn emit_tunnel_event(on_event: &Option<TunnelEventCallback>, event: TunnelEvent) {
    if let Some(cb) = on_event {
        cb(event);
    }
}

fn terminate_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn run_cloudflared_once(
    config: &CloudflaredConfig,
    stop_signal: &StopSignal,
    mark_ready: &dyn Fn(Option<String>, Option<u32>),
) -> TunnelRunOutcome {
    if config.local_port == 0 {
        return TunnelRunOutcome::Fatal("cloudflared local_port must be non-zero".to_string());
    }
    if stop_signal.is_stopped() {
        return TunnelRunOutcome::Stopped;
    }

    let mut cmd = build_quick_tunnel_command(config);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            return TunnelRunOutcome::Exited {
                pid: None,
                code: None,
                reason: format!("failed to spawn {}: {err}", config.binary.display()),
            };
        }
    };

    let pid = child.id();
    let assigned_url = Arc::new(Mutex::new(None::<String>));
    let last_line = Arc::new(Mutex::new(String::new()));

    // Wrap `mark_ready` in a local Arc-compatible bridge via a channel or wait-free
    // polling: here we inspect `assigned_url` on the supervisor thread so `mark_ready`
    // does not require `'static`.
    let stdout_handle = spawn_pipe_reader_url_only(
        child.stdout.take(),
        Arc::clone(&assigned_url),
        Arc::clone(&last_line),
    );
    let stderr_handle = spawn_pipe_reader_url_only(
        child.stderr.take(),
        Arc::clone(&assigned_url),
        Arc::clone(&last_line),
    );

    let url_deadline = Instant::now() + config.url_timeout;
    let mut announced_ready = false;

    let outcome = loop {
        if stop_signal.is_stopped() {
            terminate_child(&mut child);
            break TunnelRunOutcome::Stopped;
        }

        if !announced_ready {
            let maybe_url = {
                let guard = assigned_url.lock().unwrap_or_else(|p| p.into_inner());
                guard.clone()
            };
            if let Some(url) = maybe_url {
                announced_ready = true;
                mark_ready(Some(url), Some(pid));
            } else if Instant::now() >= url_deadline {
                terminate_child(&mut child);
                break TunnelRunOutcome::Exited {
                    pid: Some(pid),
                    code: None,
                    reason: format!(
                        "cloudflared did not assign a *.trycloudflare.com URL within {:?}",
                        config.url_timeout
                    ),
                };
            }
        }

        match child.try_wait() {
            Ok(Some(status)) => {
                if stop_signal.is_stopped() {
                    break TunnelRunOutcome::Stopped;
                }
                let detail = last_line.lock().unwrap_or_else(|p| p.into_inner()).clone();
                let reason = if detail.is_empty() {
                    format!("cloudflared exited ({status})")
                } else {
                    format!("cloudflared exited ({status}): {detail}")
                };
                break TunnelRunOutcome::Exited {
                    pid: Some(pid),
                    code: status.code(),
                    reason,
                };
            }
            Ok(None) => {
                if stop_signal.wait_timeout(CHILD_POLL_INTERVAL) {
                    terminate_child(&mut child);
                    break TunnelRunOutcome::Stopped;
                }
            }
            Err(err) => {
                terminate_child(&mut child);
                break TunnelRunOutcome::Exited {
                    pid: Some(pid),
                    code: None,
                    reason: format!("failed to poll cloudflared status: {err}"),
                };
            }
        }
    };

    if let Some(h) = stdout_handle {
        let _ = h.join();
    }
    if let Some(h) = stderr_handle {
        let _ = h.join();
    }

    outcome
}

fn spawn_pipe_reader_url_only<R: std::io::Read + Send + 'static>(
    pipe: Option<R>,
    assigned_url: Arc<Mutex<Option<String>>>,
    last_line: Arc<Mutex<String>>,
) -> Option<JoinHandle<()>> {
    let pipe = pipe?;
    Some(thread::spawn(move || {
        let reader = BufReader::new(pipe);
        for line in reader.lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            {
                let mut guard = last_line.lock().unwrap_or_else(|p| p.into_inner());
                *guard = trimmed.to_string();
            }
            if let Some(url) = extract_quick_tunnel_url(trimmed) {
                let mut guard = assigned_url.lock().unwrap_or_else(|p| p.into_inner());
                if guard.is_none() {
                    *guard = Some(url);
                }
            }
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::sync::atomic::AtomicUsize;

    struct FakeClock {
        base: Instant,
        elapsed_ms: AtomicU64,
    }

    impl FakeClock {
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

    impl Clock for FakeClock {
        fn now(&self) -> Instant {
            self.base + Duration::from_millis(self.elapsed_ms.load(Ordering::SeqCst))
        }
    }

    #[test]
    fn backoff_progresses_and_caps_at_30s() {
        let mut backoff = BackoffState::new(BackoffConfig::default());
        assert_eq!(backoff.consecutive_failures(), 0);
        assert_eq!(backoff.current_delay(), Duration::from_secs(2));

        assert_eq!(
            backoff.next_delay(Duration::from_secs(5)),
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
            backoff.next_delay(Duration::from_secs(0)),
            Some(Duration::from_secs(30))
        );
        // Capped at 30s on subsequent failures.
        assert_eq!(
            backoff.next_delay(Duration::from_secs(30)),
            Some(Duration::from_secs(30))
        );
        assert_eq!(backoff.consecutive_failures(), 5);
        assert_eq!(backoff.total_restarts(), 5);
    }

    #[test]
    fn backoff_resets_after_120s_healthy_uptime() {
        let mut backoff = BackoffState::new(BackoffConfig::default());
        assert_eq!(
            backoff.next_delay(Duration::from_secs(1)),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            backoff.next_delay(Duration::from_secs(1)),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            backoff.next_delay(Duration::from_secs(1)),
            Some(Duration::from_secs(15))
        );
        assert_eq!(backoff.consecutive_failures(), 3);

        // Sustaining >= 120s healthy uptime resets the streak back to 2s.
        assert_eq!(
            backoff.next_delay(Duration::from_secs(120)),
            Some(Duration::from_secs(2))
        );
        assert_eq!(backoff.consecutive_failures(), 1);
        assert_eq!(backoff.total_restarts(), 4);
    }

    #[test]
    fn stop_signal_cancels_sleep_immediately() {
        let signal = StopSignal::new();
        let sleeper = signal.clone();

        let stopper = thread::spawn(move || {
            thread::sleep(Duration::from_millis(25));
            signal.stop();
        });

        let start = Instant::now();
        let stopped = sleeper.wait_timeout(Duration::from_secs(30));
        let elapsed = start.elapsed();

        stopper.join().unwrap();
        assert!(stopped, "wait_timeout must return true when stopped");
        assert!(
            elapsed < Duration::from_secs(2),
            "stop must wake 30s wait immediately, took {elapsed:?}"
        );
        // Subsequent waits after stop return immediately too.
        assert!(sleeper.wait_timeout(Duration::from_secs(30)));
    }

    #[test]
    fn watchdog_restarts_unexpected_exit_with_backoff_and_resets_after_healthy_run() {
        let clock = Arc::new(FakeClock::new());
        let run_clock = Arc::clone(&clock);
        let events = Arc::new(Mutex::new(Vec::<TunnelEvent>::new()));
        let events_cb = Arc::clone(&events);
        let runs = Arc::new(AtomicUsize::new(0));
        let runs_clone = Arc::clone(&runs);

        let backoff = BackoffConfig {
            delays: vec![
                Duration::from_millis(5),
                Duration::from_millis(10),
                Duration::from_millis(20),
                Duration::from_millis(30),
            ],
            healthy_reset_after: Duration::from_secs(120),
            max_restarts: Some(4),
        };

        let mut watchdog = TunnelWatchdog::start_with_runner(
            backoff,
            clock,
            Some(Arc::new(move |ev| {
                events_cb.lock().unwrap().push(ev);
            })),
            move |stop_signal, mark_ready| {
                let idx = runs_clone.fetch_add(1, Ordering::SeqCst);
                if stop_signal.is_stopped() {
                    return TunnelRunOutcome::Stopped;
                }
                match idx {
                    0 | 1 => {
                        // Immediate crashes before becoming healthy -> escalate backoff.
                        TunnelRunOutcome::Exited {
                            pid: Some(100 + idx as u32),
                            code: Some(1),
                            reason: "network unreachable".to_string(),
                        }
                    }
                    2 => {
                        // Becomes healthy for 125s (simulated via FakeClock) then drops (e.g. sleep).
                        mark_ready(
                            Some("https://good-tunnel.trycloudflare.com".to_string()),
                            Some(102),
                        );
                        run_clock.advance(Duration::from_secs(125));
                        TunnelRunOutcome::Exited {
                            pid: Some(102),
                            code: Some(255),
                            reason: "connection lost after sleep".to_string(),
                        }
                    }
                    3 => {
                        // Should restart with reset initial delay (5ms), then crash once more.
                        TunnelRunOutcome::Exited {
                            pid: Some(103),
                            code: Some(1),
                            reason: "transient failure".to_string(),
                        }
                    }
                    _ => {
                        // Stop cleanly on run 5 (index 4).
                        stop_signal.stop();
                        TunnelRunOutcome::Stopped
                    }
                }
            },
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        while watchdog.is_running() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        watchdog.stop();

        assert_eq!(runs.load(Ordering::SeqCst), 5);
        assert_eq!(watchdog.restart_count(), 4);

        let recorded = events.lock().unwrap();
        let scheduled: Vec<(u32, Duration)> = recorded
            .iter()
            .filter_map(|ev| match ev {
                TunnelEvent::RestartScheduled { attempt, delay } => Some((*attempt, *delay)),
                _ => None,
            })
            .collect();

        // Run 0 -> 5ms (attempt 1), Run 1 -> 10ms (attempt 2),
        // Run 2 (125s healthy) -> reset -> 5ms (attempt 1), Run 3 -> 10ms (attempt 2).
        assert_eq!(
            scheduled,
            vec![
                (1, Duration::from_millis(5)),
                (2, Duration::from_millis(10)),
                (1, Duration::from_millis(5)),
                (2, Duration::from_millis(10)),
            ]
        );
    }

    #[test]
    fn explicit_stop_cancels_backoff_without_spurious_restarts() {
        let clock = Arc::new(FakeClock::new());
        let runs = Arc::new(AtomicUsize::new(0));
        let runs_clone = Arc::clone(&runs);
        let events = Arc::new(Mutex::new(Vec::<TunnelEvent>::new()));
        let events_cb = Arc::clone(&events);

        let backoff = BackoffConfig {
            delays: vec![Duration::from_secs(30)],
            healthy_reset_after: Duration::from_secs(120),
            max_restarts: None,
        };

        let mut watchdog = TunnelWatchdog::start_with_runner(
            backoff,
            clock,
            Some(Arc::new(move |ev| {
                events_cb.lock().unwrap().push(ev);
            })),
            move |_stop, _mark_ready| {
                runs_clone.fetch_add(1, Ordering::SeqCst);
                TunnelRunOutcome::Exited {
                    pid: Some(42),
                    code: Some(1),
                    reason: "unexpected exit".to_string(),
                }
            },
        );

        // Wait until the watchdog enters the 30s backoff wait after run 1.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let entered_backoff = events
                .lock()
                .unwrap()
                .iter()
                .any(|ev| matches!(ev, TunnelEvent::RestartScheduled { .. }));
            if entered_backoff || Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }

        let stop_started = Instant::now();
        watchdog.stop();
        let stop_elapsed = stop_started.elapsed();

        assert!(
            stop_elapsed < Duration::from_secs(2),
            "stop() during 30s backoff must return immediately, took {stop_elapsed:?}"
        );
        assert_eq!(
            runs.load(Ordering::SeqCst),
            1,
            "explicit stop during backoff must not spawn a spurious restart"
        );
        assert!(!watchdog.is_running());
    }

    #[test]
    fn extract_quick_tunnel_url_parses_valid_urls_and_ignores_invalid() {
        let log = "INF +--------------------------------------------------------------------------------------------+\n\
                   INF |  Your quick Tunnel has been created! Visit it at (it may take some time to be reachable):  |\n\
                   INF |  https://gentle-river-42.trycloudflare.com                                                 |\n";
        assert_eq!(
            extract_quick_tunnel_url(log).as_deref(),
            Some("https://gentle-river-42.trycloudflare.com")
        );
        assert_eq!(
            extract_quick_tunnel_url("noise https://trycloudflare.com no subdomain"),
            None
        );
        assert_eq!(
            extract_quick_tunnel_url("evil https://evil.example.com/.trycloudflare.com"),
            None
        );
    }

    #[test]
    fn build_quick_tunnel_command_includes_expected_args() {
        let cfg = CloudflaredConfig::new(8096);
        let cmd = build_quick_tunnel_command(&cfg);
        let args: Vec<&OsStr> = cmd.get_args().collect();
        assert_eq!(
            args,
            vec![
                OsStr::new("tunnel"),
                OsStr::new("--url"),
                OsStr::new("http://127.0.0.1:8096"),
                OsStr::new("--no-autoupdate"),
            ]
        );
    }
}
