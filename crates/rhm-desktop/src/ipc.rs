//! JSON IPC commands sent from the WebView2 frontend to the Rust host.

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
    SetTunnelMode {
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
    RegenerateToken,
    CopyText {
        label: String,
        text: String,
    },
    OpenUrl {
        url: String,
    },
    ClearLogs,
    QuitApp,
}

/// Parse a raw JSON string received from the WebView IPC bridge.
pub fn parse_command(raw: &str) -> Result<UiCommand, serde_json::Error> {
    serde_json::from_str(raw)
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
            parse_command(r#"{"cmd":"set_tunnel_mode","mode":"cloudflare"}"#).unwrap(),
            UiCommand::SetTunnelMode {
                mode: TunnelMode::Cloudflare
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
}
