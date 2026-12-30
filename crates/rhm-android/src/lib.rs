//! UniFFI bridge that exposes the embedded `rhm-node` server to Android.
//!
//! Kotlin registers an [`AndroidEventListener`] for lifecycle events and, when
//! the app holds the required permissions, an [`AndroidDeviceBridge`] that is
//! installed into the process-wide `rhm-core` device registry.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use rhm_core::device_bridge::{
    clear_device_bridge, register_device_bridge, set_device_bridge_policy, DeviceBridge,
    DeviceBridgePolicy,
};
use rhm_node::server::{EventCallback, NodeConfig, NodeEvent, NodeHandle};
use serde_json::Value;
use tokio::runtime::Runtime;

uniffi::setup_scaffolding!();

/// Configuration for one Android-hosted `rhm-node` instance.
#[derive(Debug, Clone, uniffi::Record)]
pub struct AndroidNodeConfig {
    pub host: String,
    pub port: u16,
    pub workspace: Option<String>,
    pub read_only: bool,
    pub no_shell: bool,
    pub token: Option<String>,
    pub no_auth: bool,
    pub server_name: Option<String>,
    pub funnel: bool,
    pub cloudflare: bool,
    pub opentunnel: bool,
    pub token_file: String,
    pub state_dir: Option<String>,
    pub allow_device_actions: bool,
    pub allow_pim: bool,
}

/// Lifecycle events forwarded to Kotlin.
#[derive(Debug, Clone, uniffi::Enum)]
pub enum AndroidNodeEvent {
    Listening {
        addr: String,
        server_name: String,
        auth_mode: String,
        bearer_token: Option<String>,
    },
    CloudflareReady {
        url: String,
        mcp_url: String,
        edge: String,
    },
    OpenTunnelStarting,
    OpenTunnelState {
        state: String,
    },
    OpenTunnelReady {
        url: String,
        mcp_url: String,
    },
    OpenTunnelError {
        message: String,
    },
    TailscaleStarting {
        hostname: String,
        port: u16,
    },
    TailscaleState {
        state: String,
    },
    TailscaleAuthUrl {
        url: String,
    },
    TailscaleReady {
        url: String,
        mcp_url: String,
    },
    TailscaleError {
        message: String,
    },
    ToolCall {
        tool: String,
        args_summary: String,
        result_summary: String,
        ok: bool,
        elapsed_ms: u64,
    },
    Stopped,
}

/// Errors returned across the UniFFI boundary.
///
/// Field is named `reason` (not `message`) so UniFFI Kotlin bindings do not
/// collide with `Throwable.message`.
#[derive(Debug, uniffi::Error)]
pub enum AndroidNodeError {
    Failed { reason: String },
}

impl AndroidNodeError {
    fn new(reason: impl Into<String>) -> Self {
        Self::Failed {
            reason: reason.into(),
        }
    }
}

impl std::fmt::Display for AndroidNodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed { reason } => f.write_str(reason),
        }
    }
}

impl std::error::Error for AndroidNodeError {}

fn try_into_android_event(event: NodeEvent) -> Option<AndroidNodeEvent> {
    match event {
        NodeEvent::Listening {
            addr,
            server_name,
            auth_mode,
            bearer_token,
        } => Some(AndroidNodeEvent::Listening {
            addr: addr.to_string(),
            server_name,
            auth_mode,
            bearer_token,
        }),
        NodeEvent::CloudflareReady { url, mcp_url, edge } => {
            Some(AndroidNodeEvent::CloudflareReady { url, mcp_url, edge })
        }
        NodeEvent::OpenTunnelStarting => Some(AndroidNodeEvent::OpenTunnelStarting),
        NodeEvent::OpenTunnelState { state } => Some(AndroidNodeEvent::OpenTunnelState { state }),
        NodeEvent::OpenTunnelReady { url, mcp_url } => {
            Some(AndroidNodeEvent::OpenTunnelReady { url, mcp_url })
        }
        NodeEvent::OpenTunnelError { message } => {
            Some(AndroidNodeEvent::OpenTunnelError { message })
        }
        NodeEvent::TailscaleStarting { hostname, port } => {
            Some(AndroidNodeEvent::TailscaleStarting { hostname, port })
        }
        NodeEvent::TailscaleState { state } => Some(AndroidNodeEvent::TailscaleState { state }),
        NodeEvent::TailscaleAuthUrl { url } => Some(AndroidNodeEvent::TailscaleAuthUrl { url }),
        NodeEvent::TailscaleReady { url, mcp_url } => {
            Some(AndroidNodeEvent::TailscaleReady { url, mcp_url })
        }
        NodeEvent::TailscaleError { message } => Some(AndroidNodeEvent::TailscaleError { message }),
        NodeEvent::ToolCallStarted { .. } => None,
        NodeEvent::ToolCall {
            tool,
            args_summary,
            result_summary,
            ok,
            elapsed_ms,
            ..
        } => Some(AndroidNodeEvent::ToolCall {
            tool,
            args_summary,
            result_summary,
            ok,
            elapsed_ms,
        }),
        NodeEvent::Stopped => Some(AndroidNodeEvent::Stopped),
    }
}

/// Callback implemented by Kotlin to observe node lifecycle events.
#[uniffi::export(callback_interface)]
pub trait AndroidEventListener: Send + Sync {
    fn on_event(&self, event: AndroidNodeEvent);
}

/// Callback implemented by Kotlin to service native device tools.
#[uniffi::export(callback_interface)]
pub trait AndroidDeviceBridge: Send + Sync {
    fn device_info(&self, args_json: String) -> Result<String, AndroidNodeError>;

    fn device_control(&self, args_json: String) -> Result<String, AndroidNodeError>;

    fn device_capture(&self, args_json: String) -> Result<String, AndroidNodeError>;

    fn device_messages(&self, args_json: String) -> Result<String, AndroidNodeError>;
}

/// Adapts the Kotlin [`AndroidDeviceBridge`] to the `rhm-core` bridge trait.
struct KotlinDeviceBridgeAdapter(Arc<dyn AndroidDeviceBridge>);

impl KotlinDeviceBridgeAdapter {
    fn dispatch(
        &self,
        call: impl FnOnce(&dyn AndroidDeviceBridge, String) -> Result<String, AndroidNodeError>,
        args: &Value,
    ) -> Result<Value, String> {
        let args_json = serde_json::to_string(args)
            .map_err(|error| format!("failed to encode device bridge arguments: {error}"))?;
        let response = call(self.0.as_ref(), args_json)
            .map_err(|error| format!("Android device bridge call failed: {error}"))?;
        serde_json::from_str(&response)
            .map_err(|error| format!("Android device bridge returned invalid JSON: {error}"))
    }
}

impl DeviceBridge for KotlinDeviceBridgeAdapter {
    fn device_info(&self, args: &Value) -> Result<Value, String> {
        self.dispatch(|bridge, args_json| bridge.device_info(args_json), args)
    }

    fn device_control(&self, args: &Value) -> Result<Value, String> {
        self.dispatch(|bridge, args_json| bridge.device_control(args_json), args)
    }

    fn device_capture(&self, args: &Value) -> Result<Value, String> {
        self.dispatch(|bridge, args_json| bridge.device_capture(args_json), args)
    }

    fn device_messages(&self, args: &Value) -> Result<Value, String> {
        self.dispatch(|bridge, args_json| bridge.device_messages(args_json), args)
    }
}

/// Buffers lifecycle events emitted while `start_node` is still initializing
/// so `NodeHandle` is stored in `RhmAndroidRuntime::handle` before any listener
/// sees `AndroidNodeEvent::Listening`.
struct BufferedEventForwarder {
    listener: Arc<dyn AndroidEventListener>,
    ready: AtomicBool,
    pending: Mutex<Option<Vec<AndroidNodeEvent>>>,
}

impl BufferedEventForwarder {
    fn new(listener: Box<dyn AndroidEventListener>) -> Arc<Self> {
        Arc::new(Self {
            listener: Arc::from(listener),
            ready: AtomicBool::new(false),
            pending: Mutex::new(Some(Vec::new())),
        })
    }

    fn emit(&self, event: NodeEvent) {
        let Some(android_event) = try_into_android_event(event) else {
            return;
        };
        if self.ready.load(Ordering::Acquire) {
            self.listener.on_event(android_event);
            return;
        }
        let mut guard = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(queue) = guard.as_mut() {
            queue.push(android_event);
        } else {
            drop(guard);
            self.listener.on_event(android_event);
        }
    }

    fn flush(&self) {
        loop {
            let batch = {
                let mut guard = self
                    .pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                match guard.as_mut() {
                    Some(queue) if !queue.is_empty() => std::mem::take(queue),
                    _ => {
                        *guard = None;
                        self.ready.store(true, Ordering::Release);
                        return;
                    }
                }
            };
            for event in batch {
                self.listener.on_event(event);
            }
        }
    }
}

fn lock_handle(handle: &Mutex<Option<NodeHandle>>) -> MutexGuard<'_, Option<NodeHandle>> {
    handle
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock_lifecycle(lifecycle: &Mutex<()>) -> MutexGuard<'_, ()> {
    lifecycle
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Owns the tokio runtime and the running node handle for one Android app.
#[derive(uniffi::Object)]
pub struct RhmAndroidRuntime {
    rt: Runtime,
    /// Serializes `start()` and `stop()` so concurrent calls cannot race
    /// between checking `handle` and publishing or shutting down a `NodeHandle`.
    lifecycle: Mutex<()>,
    handle: Mutex<Option<NodeHandle>>,
}

#[uniffi::export]
impl RhmAndroidRuntime {
    #[uniffi::constructor]
    pub fn new() -> Result<Arc<Self>, AndroidNodeError> {
        let rt = Runtime::new()
            .map_err(|error| AndroidNodeError::new(format!("failed to create runtime: {error}")))?;
        Ok(Arc::new(Self {
            rt,
            lifecycle: Mutex::new(()),
            handle: Mutex::new(None),
        }))
    }

    pub fn start(
        &self,
        config: AndroidNodeConfig,
        listener: Option<Box<dyn AndroidEventListener>>,
        device_bridge: Option<Box<dyn AndroidDeviceBridge>>,
    ) -> Result<String, AndroidNodeError> {
        let _lifecycle = lock_lifecycle(&self.lifecycle);
        if lock_handle(&self.handle).is_some() {
            return Err(AndroidNodeError::new("rhm-node is already running"));
        }

        set_device_bridge_policy(DeviceBridgePolicy {
            allow_device_actions: config.allow_device_actions,
            allow_pim: config.allow_pim,
        });

        let bridge_registered = device_bridge.is_some();
        if let Some(bridge) = device_bridge {
            let bridge: Arc<dyn AndroidDeviceBridge> = Arc::from(bridge);
            register_device_bridge(Arc::new(KotlinDeviceBridgeAdapter(bridge)));
        }

        let forwarder = listener.map(BufferedEventForwarder::new);
        let callback: Option<EventCallback> = forwarder.as_ref().map(|fwd| {
            let fwd = Arc::clone(fwd);
            Arc::new(move |event: NodeEvent| fwd.emit(event)) as EventCallback
        });
        let node_config = NodeConfig {
            host: config.host,
            port: config.port,
            workspace: config.workspace.map(PathBuf::from),
            read_only: config.read_only,
            write_roots: Vec::new(),
            no_shell: config.no_shell,
            token: config.token,
            no_auth: config.no_auth,
            server_name: config.server_name,
            funnel: config.funnel,
            cloudflare: config.cloudflare,
            opentunnel: config.opentunnel,
            token_file: PathBuf::from(config.token_file),
            state_dir: config.state_dir.map(PathBuf::from),
        };

        match self
            .rt
            .block_on(rhm_node::server::start_node(node_config, callback))
        {
            Ok(node) => {
                let addr = node.local_addr().to_string();
                *lock_handle(&self.handle) = Some(node);
                if let Some(ref fwd) = forwarder {
                    fwd.flush();
                }
                tracing::info!(%addr, "rhm-node started from Android");
                Ok(addr)
            }
            Err(error) => {
                if bridge_registered {
                    clear_device_bridge();
                }
                Err(AndroidNodeError::new(format!(
                    "failed to start rhm-node: {error:#}"
                )))
            }
        }
    }

    pub fn stop(&self) -> Result<(), AndroidNodeError> {
        let _lifecycle = lock_lifecycle(&self.lifecycle);
        let handle = lock_handle(&self.handle).take();
        let mut result: Result<(), AndroidNodeError> = Ok(());
        if let Some(handle) = handle {
            result = self.rt.block_on(handle.shutdown()).map_err(|error| {
                AndroidNodeError::new(format!("failed to stop rhm-node: {error:#}"))
            });
        }
        clear_device_bridge();
        result
    }

    pub fn set_read_only(&self, read_only: bool) {
        if let Some(handle) = lock_handle(&self.handle).as_ref() {
            handle.set_read_only(read_only);
        } else {
            tracing::warn!("set_read_only called while rhm-node is not running");
        }
    }

    pub fn is_running(&self) -> bool {
        lock_handle(&self.handle).is_some()
    }

    pub fn set_device_bridge_policy(&self, allow_device_actions: bool, allow_pim: bool) {
        rhm_core::device_bridge::set_device_bridge_policy(DeviceBridgePolicy {
            allow_device_actions,
            allow_pim,
        });
    }

    pub fn set_paused(&self, paused: bool) {
        let mut state = rhm_core::node_tools::node_state()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.paused = paused;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    fn test_config(token_file: PathBuf) -> AndroidNodeConfig {
        AndroidNodeConfig {
            host: "127.0.0.1".to_string(),
            port: 0,
            workspace: None,
            read_only: true,
            no_shell: true,
            token: None,
            no_auth: true,
            server_name: Some("rhm-android-test".to_string()),
            funnel: false,
            cloudflare: false,
            opentunnel: false,
            token_file: token_file.to_string_lossy().into_owned(),
            state_dir: None,
            allow_device_actions: false,
            allow_pim: false,
        }
    }

    #[test]
    fn concurrent_start_calls_serialize_without_toctou_race() {
        let runtime = RhmAndroidRuntime::new().expect("create runtime");
        let temp_dir =
            std::env::temp_dir().join(format!("rhm-android-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&temp_dir);
        let token_file = temp_dir.join("token");

        let barrier = Arc::new(Barrier::new(2));
        let rt1 = Arc::clone(&runtime);
        let rt2 = Arc::clone(&runtime);
        let b1 = Arc::clone(&barrier);
        let b2 = Arc::clone(&barrier);
        let cfg1 = test_config(token_file.clone());
        let cfg2 = test_config(token_file);

        let t1 = std::thread::spawn(move || {
            b1.wait();
            rt1.start(cfg1, None, None)
        });
        let t2 = std::thread::spawn(move || {
            b2.wait();
            rt2.start(cfg2, None, None)
        });

        let r1 = t1.join().expect("thread 1 join");
        let r2 = t2.join().expect("thread 2 join");

        let (oks, errs): (Vec<_>, Vec<_>) = [r1, r2].into_iter().partition(Result::is_ok);
        assert_eq!(oks.len(), 1, "exactly one concurrent start must succeed");
        assert_eq!(errs.len(), 1, "second concurrent start must fail");
        let err = errs.into_iter().next().unwrap().unwrap_err().to_string();
        assert!(
            err.contains("already running"),
            "unexpected error for second start: {err}"
        );
        assert!(runtime.is_running());

        runtime.stop().expect("stop running node");
        assert!(!runtime.is_running());
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn listening_event_is_deferred_until_handle_is_stored() {
        use std::sync::Weak;

        struct ProbeListener {
            runtime: Weak<RhmAndroidRuntime>,
            events: Mutex<Vec<(String, bool)>>,
        }

        impl AndroidEventListener for ProbeListener {
            fn on_event(&self, event: AndroidNodeEvent) {
                let running = self
                    .runtime
                    .upgrade()
                    .map(|rt| rt.is_running())
                    .unwrap_or(false);
                let label = match event {
                    AndroidNodeEvent::Listening { .. } => "Listening",
                    AndroidNodeEvent::Stopped => "Stopped",
                    _ => "Other",
                };
                self.events
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push((label.to_string(), running));
            }
        }

        let runtime = RhmAndroidRuntime::new().expect("create runtime");
        let temp_dir =
            std::env::temp_dir().join(format!("rhm-android-listener-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&temp_dir);
        let token_file = temp_dir.join("token");

        let probe = Arc::new(ProbeListener {
            runtime: Arc::downgrade(&runtime),
            events: Mutex::new(Vec::new()),
        });

        struct ArcListener(Arc<ProbeListener>);
        impl AndroidEventListener for ArcListener {
            fn on_event(&self, event: AndroidNodeEvent) {
                self.0.on_event(event);
            }
        }

        runtime
            .start(
                test_config(token_file),
                Some(Box::new(ArcListener(Arc::clone(&probe)))),
                None,
            )
            .expect("start node");

        let events = probe
            .events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        assert!(
            events
                .iter()
                .any(|(name, running)| name == "Listening" && *running),
            "expected Listening event with is_running() == true, got: {events:?}"
        );

        runtime.stop().expect("stop running node");
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
