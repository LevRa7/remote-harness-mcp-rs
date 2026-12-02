use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use rhm_node::cli_control::{resolve_target, run_control_command, Commands, DEFAULT_NODE_PORT};
use rhm_node::server::{start_node, EventCallback, NodeConfig, NodeEvent};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "rhm",
    version,
    about = "Remote Harness MCP standalone node & CLI"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    #[arg(long, global = true, default_value = "127.0.0.1")]
    host: String,
    #[arg(long, global = true, default_value_t = DEFAULT_NODE_PORT)]
    port: u16,
    #[arg(long, global = true, env = "MESH_WORKSPACE")]
    workspace: Option<PathBuf>,
    #[arg(
        long,
        global = true,
        env = "MESH_READ_ONLY",
        default_value_t = false,
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    read_only: bool,
    /// Restrict mutating filesystem tools to these roots (repeatable).
    #[arg(
        long = "write-root",
        global = true,
        env = "MESH_WRITE_ROOTS",
        value_delimiter = ','
    )]
    write_roots: Vec<PathBuf>,
    #[arg(
        long,
        global = true,
        env = "MESH_NO_SHELL",
        default_value_t = false,
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    no_shell: bool,
    #[arg(long, global = true, env = "MESH_TOKEN")]
    token: Option<String>,
    /// Explicitly allow unauthenticated requests (Cloudflare Tunnel / local).
    #[arg(
        long,
        global = true,
        env = "MESH_NO_AUTH",
        default_value_t = false,
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    no_auth: bool,
    #[arg(long, global = true, env = "MESH_SERVER_NAME")]
    server_name: Option<String>,
    #[arg(long, global = true, default_value_t = false)]
    funnel: bool,
    /// Expose the local node via an in-process Cloudflare Quick Tunnel (*.trycloudflare.com).
    #[arg(long, global = true, default_value_t = false)]
    cloudflare: bool,
    #[arg(long, global = true, default_value = "./.mcp_token")]
    token_file: PathBuf,
    /// Directory where embedded tsnet persists its Tailscale node state.
    #[arg(long, global = true, env = "MESH_STATE_DIR")]
    state_dir: Option<PathBuf>,
}

fn has_server_start_flags(cli: &Cli) -> bool {
    cli.funnel
        || cli.cloudflare
        || cli.workspace.is_some()
        || cli.read_only
        || !cli.write_roots.is_empty()
        || cli.no_shell
        || cli.server_name.is_some()
        || cli.state_dir.is_some()
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Some(ref cmd) if !matches!(cmd, Commands::Start) => {
            let target = resolve_target(
                &cli.host,
                cli.port,
                cli.token.as_deref(),
                cli.no_auth,
                &cli.token_file,
            );
            return run_control_command(cmd, &target).await;
        }
        None if !has_server_start_flags(&cli) => {
            let target = resolve_target(
                &cli.host,
                cli.port,
                cli.token.as_deref(),
                cli.no_auth,
                &cli.token_file,
            );
            if std::io::stdout().is_terminal() {
                return rhm_node::tui::run_tui(&target).await;
            }
            return run_control_command(&Commands::Status { json: false }, &target).await;
        }
        _ => {}
    }

    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env().add_directive("info".parse()?))
        .init();

    let print_funnel_token = cli.funnel;
    let config = NodeConfig {
        host: cli.host,
        port: cli.port,
        workspace: cli.workspace,
        read_only: cli.read_only,
        write_roots: cli.write_roots,
        no_shell: cli.no_shell,
        token: cli.token,
        no_auth: cli.no_auth,
        server_name: cli.server_name,
        funnel: cli.funnel,
        cloudflare: cli.cloudflare,
        token_file: cli.token_file,
        state_dir: cli.state_dir,
    };

    let on_event: EventCallback = Arc::new(move |event| match event {
        NodeEvent::Listening {
            bearer_token: Some(token),
            ..
        } if print_funnel_token => {
            println!("Security Token (Bearer): {token}");
        }
        NodeEvent::CloudflareReady { url, mcp_url, .. } => {
            println!("Cloudflare Quick Tunnel URL: {url}");
            println!("Cloudflare MCP Endpoint: {mcp_url}");
        }
        NodeEvent::TailscaleState { state } => {
            tracing::info!(%state, "Tailscale state changed");
            match state.as_str() {
                "NeedsHTTPS" => {
                    println!(
                        "Action required: Enable Tailscale HTTPS certificates at https://login.tailscale.com/admin/dns (waiting...)"
                    );
                }
                "NeedsFunnel" => {
                    println!(
                        "Action required: Enable Tailscale Funnel for this node in the Tailscale admin console (waiting...)"
                    );
                }
                "Verified" => {
                    println!(
                        "Tailscale Funnel verified and online! Public MCP endpoint with token is reachable."
                    );
                }
                _ => {}
            }
        }
        NodeEvent::TailscaleAuthUrl { url } => {
            println!("Tailscale Authorization URL: {url}");
        }
        NodeEvent::TailscaleReady { url, mcp_url } => {
            println!("Tailscale Funnel URL: {url}");
            println!("Tailscale MCP Endpoint: {mcp_url}");
            println!(
                "Note: The public Funnel link may take up to 10 minutes to become reachable while DNS/TLS propagates and the connection is verified with your token."
            );
        }
        NodeEvent::TailscaleError { message } => {
            eprintln!("Tailscale Funnel error: {message}");
        }
        _ => {}
    });

    let handle = start_node(config, Some(on_event)).await?;
    tokio::signal::ctrl_c().await?;
    handle.shutdown().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_no_auth_and_standalone_flags() {
        let workspace = std::env::temp_dir().to_string_lossy().into_owned();
        let cli = Cli::try_parse_from([
            "rhm-node",
            "--host",
            "0.0.0.0",
            "--port",
            "9001",
            "--workspace",
            workspace.as_str(),
            "--read-only",
            "--no-shell",
            "--token",
            "secret",
            "--no-auth",
            "--server-name",
            "node-a",
        ])
        .expect("parse standalone CLI flags");

        assert_eq!(cli.host, "0.0.0.0");
        assert_eq!(cli.port, 9001);
        assert_eq!(cli.workspace, Some(PathBuf::from(workspace.as_str())));
        assert!(cli.read_only);
        assert!(cli.no_shell);
        assert_eq!(cli.token.as_deref(), Some("secret"));
        assert!(cli.no_auth);
        assert_eq!(cli.server_name.as_deref(), Some("node-a"));
        assert!(!cli.funnel);
        assert_eq!(cli.token_file, PathBuf::from("./.mcp_token"));
    }

    #[test]
    fn cli_parses_funnel_and_token_file_flags() {
        let cli = Cli::try_parse_from([
            "rhm-node",
            "--port",
            "18096",
            "--funnel",
            "--token-file",
            "custom.token",
        ])
        .expect("parse funnel CLI flags");

        assert_eq!(cli.port, 18096);
        assert!(cli.funnel);
        assert_eq!(cli.token_file, PathBuf::from("custom.token"));
    }

    #[test]
    fn cli_default_port_avoids_legacy_8096() {
        let cli = Cli::try_parse_from(["rhm-node"]).expect("parse default CLI");
        assert_eq!(cli.port, 18096);
        assert!(!cli.cloudflare);
    }

    #[test]
    fn cli_parses_cloudflare_flag() {
        let cli = Cli::try_parse_from(["rhm-node", "--cloudflare"]).expect("parse --cloudflare");
        assert!(cli.cloudflare);
        assert!(!cli.funnel);
        assert!(cli.command.is_none());
    }

    #[test]
    fn cli_parses_control_subcommands() {
        use rhm_node::cli_control::{AccessModeArg, IsolationArg, ToggleArg};

        let status = Cli::try_parse_from(["rhm", "status", "--json"]).expect("parse status");
        assert_eq!(status.command, Some(Commands::Status { json: true }));

        let status_plain =
            Cli::try_parse_from(["rhm", "--port", "19000", "status"]).expect("parse status plain");
        assert_eq!(status_plain.port, 19000);
        assert_eq!(status_plain.command, Some(Commands::Status { json: false }));

        let mode_ro = Cli::try_parse_from(["rhm", "mode", "read_only"]).expect("parse mode ro");
        assert_eq!(
            mode_ro.command,
            Some(Commands::Mode {
                mode: AccessModeArg::ReadOnly
            })
        );

        let mode_full = Cli::try_parse_from(["rhm", "mode", "full"]).expect("parse mode full");
        assert_eq!(
            mode_full.command,
            Some(Commands::Mode {
                mode: AccessModeArg::Full
            })
        );

        let cd = Cli::try_parse_from(["rhm", "cd", r"D:\MyProjects"]).expect("parse cd");
        assert_eq!(
            cd.command,
            Some(Commands::Cd {
                path: r"D:\MyProjects".to_string()
            })
        );

        for (raw, expected) in [
            ("off", IsolationArg::Off),
            ("strict", IsolationArg::Strict),
            ("with_network", IsolationArg::WithNetwork),
            ("on", IsolationArg::On),
        ] {
            let iso =
                Cli::try_parse_from(["rhm", "isolation", raw]).expect("parse isolation variant");
            assert_eq!(iso.command, Some(Commands::Isolation { mode: expected }));
        }

        let rc_on =
            Cli::try_parse_from(["rhm", "remote-control", "on"]).expect("parse remote-control on");
        assert_eq!(
            rc_on.command,
            Some(Commands::RemoteControl {
                state: ToggleArg::On
            })
        );

        let rc_off = Cli::try_parse_from(["rhm", "remote-control", "off"])
            .expect("parse remote-control off");
        assert_eq!(
            rc_off.command,
            Some(Commands::RemoteControl {
                state: ToggleArg::Off
            })
        );

        let pause = Cli::try_parse_from(["rhm", "pause"]).expect("parse pause");
        assert_eq!(pause.command, Some(Commands::Pause));

        let resume = Cli::try_parse_from(["rhm", "resume"]).expect("parse resume");
        assert_eq!(resume.command, Some(Commands::Resume));

        let endpoint = Cli::try_parse_from(["rhm", "endpoint"]).expect("parse endpoint");
        assert_eq!(endpoint.command, Some(Commands::Endpoint { json: false }));

        let tui = Cli::try_parse_from(["rhm", "tui"]).expect("parse tui");
        assert_eq!(tui.command, Some(Commands::Tui));

        let start = Cli::try_parse_from(["rhm", "start", "--port", "18100", "--cloudflare"])
            .expect("start");
        assert_eq!(start.command, Some(Commands::Start));
        assert_eq!(start.port, 18100);
        assert!(start.cloudflare);
    }

    #[test]
    fn bare_rhm_has_no_server_start_flags_while_explicit_flags_start_server() {
        let bare = Cli::try_parse_from(["rhm"]).expect("parse bare rhm");
        assert!(bare.command.is_none());
        assert!(!has_server_start_flags(&bare));

        let bare_port = Cli::try_parse_from(["rhm", "--port", "18096"]).expect("parse bare port");
        assert!(bare_port.command.is_none());
        assert!(!has_server_start_flags(&bare_port));

        let funnel =
            Cli::try_parse_from(["rhm-node", "--port", "18096", "--funnel"]).expect("parse funnel");
        assert!(has_server_start_flags(&funnel));

        let cf = Cli::try_parse_from(["rhm-node", "--cloudflare"]).expect("parse cloudflare");
        assert!(has_server_start_flags(&cf));

        let ws = Cli::try_parse_from(["rhm-node", "--workspace", "."]).expect("parse workspace");
        assert!(has_server_start_flags(&ws));
    }
}
