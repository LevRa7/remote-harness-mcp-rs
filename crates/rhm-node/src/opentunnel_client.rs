//! In-process OpenTunnel blind TLS tunnel integration.
//!
//! Uses the native Rust [`opentunnel`] client so TLS terminates inside `rhm-node`
//! (end-to-end encrypted; the relay never sees HTTP plaintext or Bearer tokens)
//! and each machine gets a stable `https://<route>.<id>.opentunnel.xyz` URL
//! without requiring an account or manual setup.
//!
//! Supports self-hosted relays via the `OPENTUNNEL_API` environment variable.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Context;
use opentunnel::{Client, ClientOptions, Event, ProvisionStage, Route, Routes, Storage};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::server::{EventCallback, NodeEvent};

/// Default OpenTunnel profile name stored on disk.
pub const DEFAULT_PROFILE: &str = "rhm";

/// Default subdomain route label. Kept as a non-root wildcard route so the
/// route name itself never appears in public Certificate Transparency logs.
pub const DEFAULT_ROUTE: &str = "rhm";

/// Environment variable overriding the OpenTunnel relay API base URL
/// (defaults to `https://opentunnel.xyz`).
pub const OPENTUNNEL_API_ENV: &str = "OPENTUNNEL_API";

/// Configuration for starting an embedded OpenTunnel bridge.
#[derive(Debug, Clone)]
pub struct OpenTunnelConfig {
    pub local_port: u16,
    pub profile: String,
    pub route: String,
    pub storage_dir: PathBuf,
    pub api_url: Option<String>,
}

impl OpenTunnelConfig {
    pub fn for_node(local_port: u16, state_dir: Option<&Path>) -> Self {
        let api_url = std::env::var(OPENTUNNEL_API_ENV)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        Self {
            local_port,
            profile: DEFAULT_PROFILE.to_string(),
            route: DEFAULT_ROUTE.to_string(),
            storage_dir: resolve_storage_dir(state_dir),
            api_url,
        }
    }
}

/// Handle to a running background OpenTunnel task.
pub struct OpenTunnelHandle {
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl OpenTunnelHandle {
    /// Gracefully stop the OpenTunnel bridge and wait for the background task to exit.
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let _ = self.task.await;
    }
}

/// Resolve a persistent directory for storing OpenTunnel identities (private key,
/// certificate, and tunnel token).
///
/// When `state_dir` points to a Tailscale state folder (e.g. `.tsnet-state` or
/// `tsnet-state`), we place `opentunnel` alongside it in the parent directory so
/// signing out of Tailscale never deletes the OpenTunnel identity.
pub fn resolve_storage_dir(state_dir: Option<&Path>) -> PathBuf {
    if let Some(dir) = state_dir {
        let is_tsnet_dir = dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name.to_ascii_lowercase().contains("tsnet"));
        if is_tsnet_dir {
            if let Some(parent) = dir.parent() {
                if !parent.as_os_str().is_empty() {
                    return parent.join("opentunnel");
                }
            }
        }
        return dir.join("opentunnel");
    }

    if let Some(cfg_dir) = crate::cli_control::default_config_dir() {
        return cfg_dir.join("opentunnel");
    }

    opentunnel::paths::data_dir()
}

/// Build the public HTTPS base URL for an OpenTunnel hostname and route label.
pub fn build_public_url(hostname: &str, route: &str) -> String {
    let host = hostname.trim().trim_end_matches('/');
    let route = route.trim();
    if route.is_empty() || route == "@" {
        format!("https://{host}")
    } else {
        format!("https://{route}.{host}")
    }
}

/// Human-readable status string for a [`ProvisionStage`].
pub fn provision_stage_label(stage: ProvisionStage) -> &'static str {
    match stage {
        ProvisionStage::CreatingTunnel => "Creating tunnel...",
        ProvisionStage::GeneratingKey => "Generating TLS key...",
        ProvisionStage::GeneratingCsr => "Generating certificate request...",
        ProvisionStage::ResumingCertificate => "Resuming TLS certificate...",
        ProvisionStage::RequestingCertificate => "Requesting TLS certificate...",
        ProvisionStage::WaitingCertificate => "Issuing TLS certificate...",
        ProvisionStage::SavingIdentity => "Saving tunnel identity...",
        ProvisionStage::Ready => "Certificate ready",
    }
}

fn emit(callback: Option<&EventCallback>, event: NodeEvent) {
    if let Some(cb) = callback {
        cb(event);
    }
}

/// Spawn the OpenTunnel provisioning and bridge supervisor on the current Tokio runtime.
pub fn spawn_opentunnel(
    config: OpenTunnelConfig,
    public_url_slot: Arc<Mutex<Option<String>>>,
    on_event: Option<EventCallback>,
) -> OpenTunnelHandle {
    // Protect the OpenTunnel private key and token directory from MCP file tools.
    rhm_core::policy::register_sensitive_path(&config.storage_dir);

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let task = tokio::spawn(run_opentunnel(
        config,
        public_url_slot,
        on_event,
        shutdown_rx,
    ));

    OpenTunnelHandle {
        shutdown_tx: Some(shutdown_tx),
        task,
    }
}

async fn run_opentunnel(
    config: OpenTunnelConfig,
    public_url_slot: Arc<Mutex<Option<String>>>,
    on_event: Option<EventCallback>,
    mut shutdown_rx: oneshot::Receiver<()>,
) {
    emit(on_event.as_ref(), NodeEvent::OpenTunnelStarting);

    let api = match config.api_url.as_deref() {
        Some(raw) => match raw.parse() {
            Ok(url) => Some(url),
            Err(err) => {
                let message = format!("invalid {OPENTUNNEL_API_ENV} URL '{raw}': {err}");
                tracing::error!(%message, "OpenTunnel configuration error");
                emit(on_event.as_ref(), NodeEvent::OpenTunnelError { message });
                return;
            }
        },
        None => None,
    };

    if let Err(err) = std::fs::create_dir_all(&config.storage_dir).with_context(|| {
        format!(
            "failed to create OpenTunnel storage dir {}",
            config.storage_dir.display()
        )
    }) {
        let message = format!("{err:#}");
        tracing::error!(%message, "OpenTunnel storage error");
        emit(on_event.as_ref(), NodeEvent::OpenTunnelError { message });
        return;
    }

    let client = Client::new(ClientOptions {
        api,
        storage: Some(Storage::at(config.storage_dir.clone())),
        ca_cert: None,
    });

    // Provision a new tunnel with progress callbacks on first run, or ensure the
    // existing identity & certificate are valid on subsequent runs.
    let identity_result = tokio::select! {
        _ = &mut shutdown_rx => {
            tracing::info!("OpenTunnel cancelled during provisioning");
            return;
        }
        res = ensure_identity(&client, &config.profile, on_event.as_ref()) => res,
    };

    let identity = match identity_result {
        Ok(id) => id,
        Err(err) => {
            let message = format!("OpenTunnel provisioning failed: {err}");
            tracing::error!(%message);
            emit(on_event.as_ref(), NodeEvent::OpenTunnelError { message });
            return;
        }
    };

    emit(
        on_event.as_ref(),
        NodeEvent::OpenTunnelState {
            state: "Connecting bridge...".to_string(),
        },
    );

    let target = format!("127.0.0.1:{}", config.local_port);
    let mut routes: Routes = Routes::new();
    routes.insert(config.route.clone(), Route::new(target));

    let tunnel = match client.connect(&config.profile, routes) {
        Ok(tunnel) => tunnel,
        Err(err) => {
            let message = format!("OpenTunnel connect failed: {err}");
            tracing::error!(%message);
            emit(on_event.as_ref(), NodeEvent::OpenTunnelError { message });
            return;
        }
    };

    let mut events = tunnel.subscribe();
    let ready_fut = tunnel.ready();

    let ready_result = tokio::select! {
        _ = &mut shutdown_rx => {
            tracing::info!("OpenTunnel cancelled before bridge attached");
            let _ = tunnel.close().await;
            return;
        }
        res = ready_fut => res,
    };

    if let Err(err) = ready_result {
        let message = format!("OpenTunnel bridge failed to attach: {err}");
        tracing::error!(%message);
        emit(on_event.as_ref(), NodeEvent::OpenTunnelError { message });
        let _ = tunnel.close().await;
        return;
    }

    let url = build_public_url(&identity.hostname, &config.route);
    let mcp_url = format!("{url}/mcp");
    if let Ok(mut guard) = public_url_slot.lock() {
        *guard = Some(url.clone());
    }
    rhm_core::shares::set_public_base_url(Some(url.clone()));

    tracing::info!(
        url = %url,
        profile = %config.profile,
        storage = %config.storage_dir.display(),
        "OpenTunnel blind TLS bridge attached"
    );
    emit(
        on_event.as_ref(),
        NodeEvent::OpenTunnelState {
            state: "Connected".to_string(),
        },
    );
    emit(
        on_event.as_ref(),
        NodeEvent::OpenTunnelReady { url, mcp_url },
    );

    // Monitor bridge lifecycle events until shutdown is requested or the tunnel stops fatally.
    loop {
        tokio::select! {
            _ = &mut shutdown_rx => {
                tracing::info!("shutting down OpenTunnel bridge");
                if let Err(err) = tunnel.close().await {
                    tracing::warn!(%err, "OpenTunnel shutdown warning");
                }
                break;
            }
            ev = events.recv() => {
                match ev {
                    Ok(Event::Connected { .. }) => {
                        emit(
                            on_event.as_ref(),
                            NodeEvent::OpenTunnelState {
                                state: "Connected".to_string(),
                            },
                        );
                    }
                    Ok(Event::Reconnecting { attempt, delay_ms }) => {
                        tracing::warn!(attempt, delay_ms, "OpenTunnel reconnecting");
                        emit(
                            on_event.as_ref(),
                            NodeEvent::OpenTunnelState {
                                state: format!("Reconnecting (attempt {attempt})..."),
                            },
                        );
                    }
                    Ok(Event::Disconnected { reason }) => {
                        tracing::warn!(%reason, "OpenTunnel disconnected");
                        emit(
                            on_event.as_ref(),
                            NodeEvent::OpenTunnelState {
                                state: "Reconnecting...".to_string(),
                            },
                        );
                    }
                    Ok(Event::CertificateRenewed { expiry }) => {
                        tracing::info!(%expiry, "OpenTunnel TLS certificate renewed");
                    }
                    Ok(Event::Stopped { error }) => {
                        if let Some(err) = error {
                            let message = format!("OpenTunnel stopped: {err}");
                            tracing::error!(%message);
                            emit(on_event.as_ref(), NodeEvent::OpenTunnelError { message });
                        }
                        break;
                    }
                    Ok(Event::Connecting { .. } | Event::ConnectionOpened { .. } | Event::ConnectionClosed { .. }) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

async fn ensure_identity(
    client: &Client,
    profile: &str,
    on_event: Option<&EventCallback>,
) -> opentunnel::Result<opentunnel::Identity> {
    if client.get(profile)?.is_some() {
        emit(
            on_event,
            NodeEvent::OpenTunnelState {
                state: "Verifying certificate...".to_string(),
            },
        );
        return client.ensure(profile).await;
    }

    let cb = on_event.cloned();
    client
        .create(profile, move |stage| {
            emit(
                cb.as_ref(),
                NodeEvent::OpenTunnelState {
                    state: provision_stage_label(stage).to_string(),
                },
            );
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_storage_dir_avoids_tsnet_directory() {
        let tsnet = PathBuf::from("/var/lib/rhm/.tsnet-state");
        assert_eq!(
            resolve_storage_dir(Some(&tsnet)),
            PathBuf::from("/var/lib/rhm/opentunnel")
        );

        let tsnet_no_dot = PathBuf::from("/home/user/.config/rhm/tsnet-state");
        assert_eq!(
            resolve_storage_dir(Some(&tsnet_no_dot)),
            PathBuf::from("/home/user/.config/rhm/opentunnel")
        );

        let generic = PathBuf::from("/var/lib/rhm/state");
        assert_eq!(
            resolve_storage_dir(Some(&generic)),
            PathBuf::from("/var/lib/rhm/state/opentunnel")
        );
    }

    #[test]
    fn build_public_url_handles_root_and_named_routes() {
        assert_eq!(
            build_public_url("abc123.opentunnel.xyz", "rhm"),
            "https://rhm.abc123.opentunnel.xyz"
        );
        assert_eq!(
            build_public_url("abc123.opentunnel.xyz", "@"),
            "https://abc123.opentunnel.xyz"
        );
        assert_eq!(
            build_public_url("abc123.opentunnel.xyz/", ""),
            "https://abc123.opentunnel.xyz"
        );
    }
}
