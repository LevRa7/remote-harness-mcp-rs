//! UI state snapshot types serialized across the Rust -> WebView2 IPC bridge.

use rhm_core::orchestrator::config::SanitizedOrchestratorSnapshot;
use rhm_core::orchestrator::runs::{RunAction, SubagentRunSummary};
use serde::{Deserialize, Serialize};

use crate::config::{IsolationMode, TunnelMode};

/// High-level lifecycle state of the embedded `rhm-node` instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum NodeStatus {
    #[default]
    Stopped,
    Starting,
    Online,
    Paused,
    Error,
}

impl NodeStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Stopped => "STOPPED",
            Self::Starting => "STARTING",
            Self::Online => "ONLINE",
            Self::Paused => "PAUSED",
            Self::Error => "ERROR",
        }
    }

    pub fn is_running(self) -> bool {
        matches!(self, Self::Online | Self::Paused | Self::Starting)
    }
}

/// One line in the real-time desktop log viewer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
    pub id: u64,
    pub timestamp: String,
    pub level: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
    #[serde(default)]
    pub running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<u64>,
}

/// Subagent run entry in the desktop snapshot, backed by the lightweight
/// [`SubagentRunSummary`] returned by desktop polling. The full untruncated
/// output buffer (capped at 64,000 chars) and complete action history are only
/// attached for runs the user has expanded, so collapsed cards never carry the
/// full prompt or unbounded action payloads on every poll tick.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesktopSubagentRun {
    #[serde(flatten)]
    pub run: SubagentRunSummary,
    #[serde(default)]
    pub full_output: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<RunAction>,
}

/// Preview of a subagent worktree's `git diff` cached in the desktop snapshot
/// so the WebView UI can display it in a modal/drawer without a separate IPC round-trip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeDiffPreview {
    pub job_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub diff: String,
}

/// Complete state payload pushed to the WebView2 UI and used to refresh the
/// Windows system tray menu.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesktopStateSnapshot {
    pub status: NodeStatus,
    pub status_label: String,
    pub node_name: String,
    pub port: u16,
    pub usage_today: u64,
    pub tunnel_mode: TunnelMode,
    pub tunnel_verified: bool,
    pub onboarding_completed: bool,
    pub credentials_ready: bool,
    pub public_url: Option<String>,
    pub local_url: String,
    pub mcp_base_url: String,
    pub mcp_endpoint: String,
    pub tailscale_state: Option<String>,
    pub tailscale_auth_url: Option<String>,
    pub cloudflare_edge: Option<String>,
    pub opentunnel_state: Option<String>,
    pub last_error: Option<String>,
    pub read_only: bool,
    pub paused: bool,
    pub workspace: String,
    pub isolation: IsolationMode,
    pub remote_control: bool,
    pub no_auth: bool,
    pub token: Option<String>,
    pub auth_mode: String,
    pub qr_url_svg: String,
    pub qr_json_svg: String,
    pub client_config_json: String,
    pub language: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<serde_json::Value>,
    pub logs: Vec<LogEntry>,
    pub orchestrator: SanitizedOrchestratorSnapshot,
    pub gui_agent: rhm_core::gui_agent::GuiAgentUiPayload,
    pub orchestrator_scanning: bool,
    pub orchestrator_fetching_models: bool,
    pub orchestrator_testing_endpoint: Option<String>,
    pub orchestrator_fetched_models: Vec<String>,
    pub orchestrator_runs: Vec<DesktopSubagentRun>,
    pub orchestrator_toast: Option<String>,
    pub orchestrator_toast_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_worktree_diff: Option<WorktreeDiffPreview>,
    pub tools_hub: rhm_core::tools_hub::ToolsHubSnapshot,
    pub update: rhm_core::updater::UpdateStatusSnapshot,
    pub hid_driver: rhm_core::hid_input::HidDriverStatus,
    pub hid_backend: rhm_core::hid_input::InputBackendPreference,
    pub allow_elevated_input: bool,
    pub hid_elevated_audit_count: usize,
    pub tailscale_plugin: rhm_node::tailscale_plugin::TailscalePluginStatus,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_labels_match_expected_ui_pills() {
        assert_eq!(NodeStatus::Online.label(), "ONLINE");
        assert_eq!(NodeStatus::Paused.label(), "PAUSED");
        assert_eq!(NodeStatus::Starting.label(), "STARTING");
        assert_eq!(NodeStatus::Stopped.label(), "STOPPED");
        assert_eq!(NodeStatus::Error.label(), "ERROR");
        assert!(NodeStatus::Online.is_running());
        assert!(NodeStatus::Paused.is_running());
        assert!(!NodeStatus::Stopped.is_running());
    }
}
