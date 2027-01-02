//! JSON IPC commands sent from the WebView2 frontend to the Rust host.

use rhm_core::orchestrator::config::{AgentRole, EnforcementMode};
use serde::{Deserialize, Serialize};

use crate::config::{IsolationMode, TunnelMode};

/// Tagged command envelope posted via `window.ipc.postMessage(JSON.stringify(cmd))`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum UiCommand {
    GetState,
    StartNode,
    StopNode,
    RestartNode,
    SetPaused {
        paused: bool,
    },
    SetReadOnly {
        read_only: bool,
    },
    SetWorkspace {
        path: String,
    },
    PickWorkspace,
    SetIsolation {
        mode: IsolationMode,
    },
    SetRemoteControl {
        enabled: bool,
    },
    SetHidBackend {
        preference: rhm_core::hid_input::InputBackendPreference,
    },
    SetAllowElevatedInput {
        enabled: bool,
    },
    RefreshHidStatus,
    InstallOrStartHidDriver,
    SetTunnelMode {
        mode: TunnelMode,
    },
    SelectTunnelAndStart {
        mode: TunnelMode,
    },
    SetNoAuth {
        no_auth: bool,
    },
    SetServerName {
        name: String,
    },
    SetPort {
        port: u16,
    },
    #[serde(rename = "set_language")]
    SetLanguage {
        language: String,
    },
    #[serde(rename = "set_theme")]
    SetTheme {
        theme: serde_json::Value,
    },
    RegenerateToken,
    CopyText {
        label: String,
        text: String,
    },
    OpenUrl {
        url: String,
    },
    ClearLogs,
    SetOrchestratorEnabled {
        enabled: bool,
    },
    SetOrchestratorMaxParallelRuns {
        max_parallel_runs: usize,
    },
    SetOrchestratorEnforcementMode {
        enforcement_mode: EnforcementMode,
    },
    ScanHarnesses,
    UpdateHarness {
        id: String,
        enabled: bool,
        #[serde(default)]
        allowed_models: Vec<String>,
        #[serde(default)]
        default_model: Option<String>,
        #[serde(default)]
        role: AgentRole,
    },
    AddCustomHarness {
        name: String,
        command: String,
        #[serde(default)]
        args_template: Vec<String>,
        #[serde(default)]
        models: Vec<String>,
        #[serde(default)]
        role: AgentRole,
        #[serde(default)]
        prompt_via_stdin: bool,
    },
    DeleteCustomHarness {
        id: String,
    },
    UpsertApiEndpoint {
        #[serde(default)]
        id: Option<String>,
        name: String,
        base_url: String,
        #[serde(default)]
        api_key: Option<String>,
        #[serde(default)]
        enabled: bool,
        #[serde(default)]
        allowed_models: Vec<String>,
        #[serde(default)]
        default_model: Option<String>,
        #[serde(default)]
        role: AgentRole,
    },
    DeleteApiEndpoint {
        id: String,
    },
    FetchEndpointModels {
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        base_url: String,
        #[serde(default)]
        api_key: Option<String>,
    },
    TestApiEndpoint {
        id: String,
    },
    CancelSubagent {
        run_id: String,
    },
    ClearFinishedSubagents,
    SetExpandedRuns {
        #[serde(default)]
        run_ids: Vec<String>,
    },
    OrchestratorReloadManifests,
    OrchestratorMarkRunsSeen {
        #[serde(default)]
        run_ids: Vec<String>,
    },
    OrchestratorWorktreeCleanup {
        #[serde(default)]
        job_id: Option<String>,
        #[serde(default)]
        prune_orphans: bool,
    },
    OrchestratorWorktreeDiff {
        job_id: String,
    },
    OrchestratorClearWorktreeDiff,
    ToolsUpsertMcp {
        #[serde(default)]
        id: String,
        name: String,
        #[serde(default)]
        transport: String,
        #[serde(default = "default_true_ipc")]
        enabled: bool,
        #[serde(default)]
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: std::collections::BTreeMap<String, String>,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        headers: std::collections::BTreeMap<String, String>,
    },
    ToolsToggleMcp {
        id: String,
        enabled: bool,
    },
    ToolsDeleteMcp {
        id: String,
    },
    ToolsRegenerateMcpKey {
        id: String,
    },
    ToolsMcpQr {
        id: String,
    },
    TailscaleLogout,
    InstallTailscalePlugin,
    ToolsPickMcpFolder,
    ToolsSetSkillsDir {
        #[serde(default)]
        path: Option<String>,
    },
    ToolsPickSkillsDir,
    GuiPickStorageDir,
    ToolsOpenSkillsDir,
    ToolsToggleSkill {
        id: String,
        enabled: bool,
    },
    ToolsToggleHarnessImport {
        harness: String,
        enabled: bool,
    },
    ToolsRefreshHarnesses,
    ToolsDeleteSkill {
        id: String,
    },
    StartUpdate,
    RestartToUpdate,
    CheckUpdate,
    GuiAgentAction {
        #[serde(default)]
        payload: serde_json::Value,
    },
    QuitApp,
}

/// Parse a raw JSON string received from the WebView IPC bridge.
pub fn parse_command(raw: &str) -> Result<UiCommand, serde_json::Error> {
    serde_json::from_str(raw)
}

fn default_true_ipc() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_set_language_command() {
        assert_eq!(
            parse_command(r#"{"cmd":"set_language","language":"ru"}"#).unwrap(),
            UiCommand::SetLanguage {
                language: "ru".to_string()
            }
        );
        assert_eq!(
            parse_command(r#"{"cmd":"set_language","language":"en"}"#).unwrap(),
            UiCommand::SetLanguage {
                language: "en".to_string()
            }
        );
    }

    #[test]
    fn parses_all_core_ipc_commands() {
        assert_eq!(
            parse_command(r#"{"cmd":"get_state"}"#).unwrap(),
            UiCommand::GetState
        );
        assert_eq!(
            parse_command(r#"{"cmd":"start_node"}"#).unwrap(),
            UiCommand::StartNode
        );
        assert_eq!(
            parse_command(r#"{"cmd":"stop_node"}"#).unwrap(),
            UiCommand::StopNode
        );
        assert_eq!(
            parse_command(r#"{"cmd":"restart_node"}"#).unwrap(),
            UiCommand::RestartNode
        );
        assert_eq!(
            parse_command(r#"{"cmd":"set_paused","paused":true}"#).unwrap(),
            UiCommand::SetPaused { paused: true }
        );
        assert_eq!(
            parse_command(r#"{"cmd":"set_read_only","read_only":true}"#).unwrap(),
            UiCommand::SetReadOnly { read_only: true }
        );
        assert_eq!(
            parse_command(r#"{"cmd":"set_workspace","path":"D:\\Projects"}"#).unwrap(),
            UiCommand::SetWorkspace {
                path: r"D:\Projects".to_string()
            }
        );
        assert_eq!(
            parse_command(r#"{"cmd":"set_isolation","mode":"with_network"}"#).unwrap(),
            UiCommand::SetIsolation {
                mode: IsolationMode::WithNetwork
            }
        );
        assert_eq!(
            parse_command(r#"{"cmd":"set_remote_control","enabled":false}"#).unwrap(),
            UiCommand::SetRemoteControl { enabled: false }
        );
        assert_eq!(
            parse_command(r#"{"cmd":"set_hid_backend","preference":"hid_driver_only"}"#).unwrap(),
            UiCommand::SetHidBackend {
                preference: rhm_core::hid_input::InputBackendPreference::HidDriverOnly
            }
        );
        assert_eq!(
            parse_command(r#"{"cmd":"set_allow_elevated_input","enabled":true}"#).unwrap(),
            UiCommand::SetAllowElevatedInput { enabled: true }
        );
        assert_eq!(
            parse_command(r#"{"cmd":"refresh_hid_status"}"#).unwrap(),
            UiCommand::RefreshHidStatus
        );
        assert_eq!(
            parse_command(r#"{"cmd":"install_or_start_hid_driver"}"#).unwrap(),
            UiCommand::InstallOrStartHidDriver
        );
        assert_eq!(
            parse_command(r#"{"cmd":"set_tunnel_mode","mode":"cloudflare"}"#).unwrap(),
            UiCommand::SetTunnelMode {
                mode: TunnelMode::Cloudflare
            }
        );
        assert_eq!(
            parse_command(r#"{"cmd":"select_tunnel_and_start","mode":"tailscale_funnel"}"#)
                .unwrap(),
            UiCommand::SelectTunnelAndStart {
                mode: TunnelMode::TailscaleFunnel
            }
        );
        assert_eq!(
            parse_command(r#"{"cmd":"set_port","port":18096}"#).unwrap(),
            UiCommand::SetPort { port: 18096 }
        );
        assert_eq!(
            parse_command(r#"{"cmd":"regenerate_token"}"#).unwrap(),
            UiCommand::RegenerateToken
        );
        assert_eq!(
            parse_command(r#"{"cmd":"copy_text","label":"Token","text":"xyz"}"#).unwrap(),
            UiCommand::CopyText {
                label: "Token".to_string(),
                text: "xyz".to_string()
            }
        );
        assert_eq!(
            parse_command(r#"{"cmd":"quit_app"}"#).unwrap(),
            UiCommand::QuitApp
        );
    }

    #[test]
    fn rejects_unknown_command() {
        assert!(parse_command(r#"{"cmd":"does_not_exist"}"#).is_err());
    }

    #[test]
    fn parses_all_orchestrator_ipc_commands() {
        assert_eq!(
            parse_command(r#"{"cmd":"set_orchestrator_enabled","enabled":true}"#).unwrap(),
            UiCommand::SetOrchestratorEnabled { enabled: true }
        );
        assert_eq!(
            parse_command(r#"{"cmd":"set_orchestrator_max_parallel_runs","max_parallel_runs":6}"#)
                .unwrap(),
            UiCommand::SetOrchestratorMaxParallelRuns {
                max_parallel_runs: 6
            }
        );
        assert_eq!(
            parse_command(
                r#"{"cmd":"set_orchestrator_enforcement_mode","enforcement_mode":"lease"}"#
            )
            .unwrap(),
            UiCommand::SetOrchestratorEnforcementMode {
                enforcement_mode: EnforcementMode::Lease
            }
        );
        assert_eq!(
            parse_command(
                r#"{"cmd":"set_orchestrator_enforcement_mode","enforcement_mode":"advisory"}"#
            )
            .unwrap(),
            UiCommand::SetOrchestratorEnforcementMode {
                enforcement_mode: EnforcementMode::Advisory
            }
        );
        assert_eq!(
            parse_command(r#"{"cmd":"scan_harnesses"}"#).unwrap(),
            UiCommand::ScanHarnesses
        );
        assert_eq!(
            parse_command(
                r#"{"cmd":"update_harness","id":"codex","enabled":true,"allowed_models":["o3"],"default_model":"o3","role":"reasoning"}"#
            )
            .unwrap(),
            UiCommand::UpdateHarness {
                id: "codex".to_string(),
                enabled: true,
                allowed_models: vec!["o3".to_string()],
                default_model: Some("o3".to_string()),
                role: AgentRole::Reasoning,
            }
        );
        assert_eq!(
            parse_command(
                r#"{"cmd":"add_custom_harness","name":"My CLI","command":"mycli","args_template":["--prompt","{prompt}"],"models":["m1"],"role":"coding","prompt_via_stdin":false}"#
            )
            .unwrap(),
            UiCommand::AddCustomHarness {
                name: "My CLI".to_string(),
                command: "mycli".to_string(),
                args_template: vec!["--prompt".to_string(), "{prompt}".to_string()],
                models: vec!["m1".to_string()],
                role: AgentRole::Coding,
                prompt_via_stdin: false,
            }
        );
        assert_eq!(
            parse_command(r#"{"cmd":"delete_custom_harness","id":"my-cli"}"#).unwrap(),
            UiCommand::DeleteCustomHarness {
                id: "my-cli".to_string()
            }
        );
        assert_eq!(
            parse_command(
                r#"{"cmd":"upsert_api_endpoint","id":null,"name":"Local Ollama","base_url":"http://127.0.0.1:11434/v1","api_key":null,"enabled":true,"allowed_models":["qwen3"],"default_model":"qwen3","role":"fast"}"#
            )
            .unwrap(),
            UiCommand::UpsertApiEndpoint {
                id: None,
                name: "Local Ollama".to_string(),
                base_url: "http://127.0.0.1:11434/v1".to_string(),
                api_key: None,
                enabled: true,
                allowed_models: vec!["qwen3".to_string()],
                default_model: Some("qwen3".to_string()),
                role: AgentRole::Fast,
            }
        );
        assert_eq!(
            parse_command(r#"{"cmd":"delete_api_endpoint","id":"local-ollama"}"#).unwrap(),
            UiCommand::DeleteApiEndpoint {
                id: "local-ollama".to_string()
            }
        );
        assert_eq!(
            parse_command(
                r#"{"cmd":"fetch_endpoint_models","id":null,"base_url":"http://127.0.0.1:11434/v1","api_key":"sk-test"}"#
            )
            .unwrap(),
            UiCommand::FetchEndpointModels {
                id: None,
                base_url: "http://127.0.0.1:11434/v1".to_string(),
                api_key: Some("sk-test".to_string()),
            }
        );
        assert_eq!(
            parse_command(r#"{"cmd":"test_api_endpoint","id":"local-ollama"}"#).unwrap(),
            UiCommand::TestApiEndpoint {
                id: "local-ollama".to_string()
            }
        );
        assert_eq!(
            parse_command(r#"{"cmd":"cancel_subagent","run_id":"run-123"}"#).unwrap(),
            UiCommand::CancelSubagent {
                run_id: "run-123".to_string()
            }
        );
        assert_eq!(
            parse_command(r#"{"cmd":"clear_finished_subagents"}"#).unwrap(),
            UiCommand::ClearFinishedSubagents
        );
        assert_eq!(
            parse_command(r#"{"cmd":"set_expanded_runs","run_ids":["run-1","run-2"]}"#).unwrap(),
            UiCommand::SetExpandedRuns {
                run_ids: vec!["run-1".to_string(), "run-2".to_string()]
            }
        );
        assert_eq!(
            parse_command(r#"{"cmd":"start_update"}"#).unwrap(),
            UiCommand::StartUpdate
        );
        assert_eq!(
            parse_command(r#"{"cmd":"restart_to_update"}"#).unwrap(),
            UiCommand::RestartToUpdate
        );
        assert_eq!(
            parse_command(r#"{"cmd":"check_update"}"#).unwrap(),
            UiCommand::CheckUpdate
        );
        assert_eq!(
            parse_command(r#"{"cmd":"tools_mcp_qr","id":"tg-local"}"#).unwrap(),
            UiCommand::ToolsMcpQr {
                id: "tg-local".to_string()
            }
        );
        assert_eq!(
            parse_command(r#"{"cmd":"tailscale_logout"}"#).unwrap(),
            UiCommand::TailscaleLogout
        );
    }

    #[test]
    fn parses_gui_pick_storage_dir_command() {
        assert_eq!(
            serde_json::from_str::<UiCommand>(r#"{"cmd":"gui_pick_storage_dir"}"#).unwrap(),
            UiCommand::GuiPickStorageDir
        );
    }
}
