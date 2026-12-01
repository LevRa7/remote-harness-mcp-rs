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
use serde_json::{json, Value};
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
            JsonRpcResponse::ok(
                req.id,
                mcp_call_tool_result(tools::call_tool(&state.policy, name, &args)),
            )
        }
        other => JsonRpcResponse::err(req.id, -32601, format!("method not found: {other}")),
    };

    Json(response)
}

/// Wrap a tool result in the MCP `CallToolResult` envelope.
///
/// Tool implementations return raw structured JSON; the transport is the single
/// place that turns it into the spec-mandated content block. A tool-level
/// `{"error": ...}` value (or a dispatch error) marks the result as `isError`.
fn mcp_call_tool_result(result: Result<Value, String>) -> Value {
    let (value, is_error) = match result {
        Ok(value) => {
            let is_error = value.get("error").is_some();
            (value, is_error)
        }
        Err(message) => (json!({ "error": message }), true),
    };

    let text = serde_json::to_string(&value).unwrap_or_else(|error| {
        format!("{{\"error\":\"failed to serialize tool result: {error}\"}}")
    });

    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": is_error,
    })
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

#[cfg(test)]
mod tests {
    use super::*;

    fn content_payload(result: &Value) -> Value {
        assert_eq!(result["content"][0]["type"], "text");
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn successful_tool_results_use_the_call_tool_result_envelope() {
        let result = mcp_call_tool_result(Ok(json!({ "ok": true, "bytes": 7 })));
        assert_eq!(result["isError"], false);
        assert_eq!(content_payload(&result)["bytes"], 7);
    }

    #[test]
    fn tool_errors_set_is_error() {
        let result = mcp_call_tool_result(Ok(json!({ "error": "nope" })));
        assert_eq!(result["isError"], true);
        assert_eq!(content_payload(&result)["error"], "nope");
    }

    #[test]
    fn dispatch_errors_are_returned_as_tool_errors() {
        let result = mcp_call_tool_result(Err("unknown tool: missing".to_string()));
        assert_eq!(result["isError"], true);
        let payload = content_payload(&result);
        assert!(payload["error"].as_str().unwrap().contains("unknown tool"));
    }
}
