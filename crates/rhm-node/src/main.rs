use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use clap::Parser;
use rhm_core::policy::NodePolicy;
use rhm_core::protocol::{JsonRpcRequest, JsonRpcResponse};
use rhm_core::tools;
use serde_json::json;
use tower_http::cors::CorsLayer;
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
    #[arg(long, default_value_t = 8096)]
    port: u16,
    #[arg(long, env = "MESH_WORKSPACE")]
    workspace: Option<PathBuf>,
    #[arg(long, env = "MESH_READ_ONLY", default_value_t = false)]
    read_only: bool,
    /// Restrict mutating filesystem tools to these roots (repeatable).
    #[arg(long = "write-root", env = "MESH_WRITE_ROOTS", value_delimiter = ',')]
    write_roots: Vec<PathBuf>,
}

#[derive(Clone)]
struct AppState {
    policy: Arc<NodePolicy>,
}

async fn health(State(state): State<AppState>) -> Json<serde_json::Value> {
    Json(json!({
        "status": "ok",
        "server": state.policy.server_name,
        "version": env!("CARGO_PKG_VERSION"),
        "read_only": state.policy.read_only,
    }))
}

async fn mcp_rpc(
    State(state): State<AppState>,
    Json(req): Json<JsonRpcRequest>,
) -> Json<JsonRpcResponse> {
    let response = match req.method.as_str() {
        "initialize" => JsonRpcResponse::ok(
            req.id,
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": state.policy.server_name,
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
        ),
        "tools/list" => JsonRpcResponse::ok(req.id, json!({ "tools": tools::list_tools() })),
        "tools/call" => {
            let name = req
                .params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let args = req
                .params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match tools::call_tool(&state.policy, name, &args) {
                Ok(result) => JsonRpcResponse::ok(req.id, result),
                Err(msg) => JsonRpcResponse::err(req.id, -32602, msg),
            }
        }
        other => JsonRpcResponse::err(req.id, -32601, format!("method not found: {other}")),
    };

    Json(response)
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env().add_directive("info".parse()?))
        .init();

    let cli = Cli::parse();
    let mut policy = NodePolicy {
        read_only: cli.read_only,
        ..NodePolicy::default()
    };
    if let Some(ws) = cli.workspace {
        policy.workspace = ws;
    }
    if !cli.write_roots.is_empty() {
        policy.write_roots = cli.write_roots;
    }

    let state = AppState {
        policy: Arc::new(policy),
    };

    let app = Router::new()
        .route("/", get(health))
        .route("/health", get(health))
        .route("/mcp", post(mcp_rpc))
        .route("/messages", post(mcp_rpc))
        .layer(CorsLayer::permissive())
        .with_state(state);

    let addr: SocketAddr = format!("{}:{}", cli.host, cli.port).parse()?;
    tracing::info!(%addr, "rhm-node listening");
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}
