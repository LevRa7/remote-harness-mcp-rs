use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;
use rhm_node::server::{start_node, EventCallback, NodeConfig, NodeEvent};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "rhm-node",
    version,
    about = "Remote Harness MCP standalone node"
)]
struct Cli {
    #[arg(long, default_value = "127.0.0.1")]
    host: String,
    #[arg(long, default_value_t = 18096)]
    port: u16,
    #[arg(long, env = "MESH_WORKSPACE")]
    workspace: Option<PathBuf>,
    #[arg(
        long,
        env = "MESH_READ_ONLY",
        default_value_t = false,
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    read_only: bool,
    /// Restrict mutating filesystem tools to these roots (repeatable).
    #[arg(long = "write-root", env = "MESH_WRITE_ROOTS", value_delimiter = ',')]
    write_roots: Vec<PathBuf>,
    #[arg(
        long,
        env = "MESH_NO_SHELL",
        default_value_t = false,
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    no_shell: bool,
    #[arg(long, env = "MESH_TOKEN")]
    token: Option<String>,
    /// Explicitly allow unauthenticated requests (Cloudflare Tunnel / local).
    #[arg(
        long,
        env = "MESH_NO_AUTH",
        default_value_t = false,
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    no_auth: bool,
    #[arg(long, env = "MESH_SERVER_NAME")]
    server_name: Option<String>,
    #[arg(long, default_value_t = false)]
    funnel: bool,
    /// Expose the local node via an in-process Cloudflare Quick Tunnel (*.trycloudflare.com).
    #[arg(long, default_value_t = false)]
    cloudflare: bool,
    #[arg(long, default_value = "./.mcp_token")]
    token_file: PathBuf,
    /// Directory where embedded tsnet persists its Tailscale node state.
    #[arg(long, env = "MESH_STATE_DIR")]
    state_dir: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env().add_directive("info".parse()?))
        .init();

    let cli = Cli::parse();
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
        }
        NodeEvent::TailscaleAuthUrl { url } => {
            println!("Tailscale Authorization URL: {url}");
        }
        NodeEvent::TailscaleReady { url, mcp_url } => {
            println!("Tailscale Funnel URL: {url}");
            println!("Tailscale MCP Endpoint: {mcp_url}");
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
    }
}
