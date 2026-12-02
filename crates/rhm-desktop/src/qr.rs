//! QR code SVG generation and MCP client configuration JSON builder.

use qrcode::render::svg;
use qrcode::QrCode;
use serde_json::{json, Map, Value};

/// Build the ready-to-paste MCP client JSON snippet for Claude Desktop / Gemini / Cursor.
pub fn build_client_config_json(
    server_name: &str,
    mcp_url: &str,
    bearer_token: Option<&str>,
) -> String {
    let key = server_name.trim();
    let server_key = if key.is_empty() {
        "remote-harness-mcp"
    } else {
        key
    };

    let mut entry = Map::new();
    entry.insert("url".to_string(), Value::String(mcp_url.to_string()));
    if let Some(token) = bearer_token.map(str::trim).filter(|t| !t.is_empty()) {
        entry.insert(
            "headers".to_string(),
            json!({
                "Authorization": format!("Bearer {token}")
            }),
        );
    }

    let mut servers = Map::new();
    servers.insert(server_key.to_string(), Value::Object(entry));

    let root = json!({
        "mcpServers": Value::Object(servers)
    });

    serde_json::to_string_pretty(&root).unwrap_or_else(|_| "{}".to_string())
}

/// Build the full display MCP endpoint URL (appending `?token=...` when auth is enabled).
pub fn build_mcp_endpoint_url(base_url: &str, bearer_token: Option<&str>) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let mcp_base = if trimmed.ends_with("/mcp") || trimmed.ends_with("/sse") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/mcp")
    };
    match bearer_token.map(str::trim).filter(|t| !t.is_empty()) {
        Some(token) => format!("{mcp_base}?token={token}"),
        None => mcp_base,
    }
}

/// Render a crisp SVG QR code with a clean white quiet zone and deep-teal dark modules.
pub fn render_qr_svg(payload: &str) -> anyhow::Result<String> {
    let code = QrCode::new(payload.as_bytes())?;
    let svg_xml = code
        .render::<svg::Color<'_>>()
        .min_dimensions(200, 200)
        .quiet_zone(true)
        .dark_color(svg::Color("#0E1414"))
        .light_color(svg::Color("#FFFFFF"))
        .build();
    Ok(svg_xml)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_config_json_includes_bearer_header_when_token_present() {
        let raw = build_client_config_json(
            "matebook16",
            "https://matebook16.example.ts.net/mcp",
            Some("secret-token"),
        );
        let parsed: Value = serde_json::from_str(&raw).expect("valid JSON");
        assert_eq!(
            parsed["mcpServers"]["matebook16"]["url"],
            "https://matebook16.example.ts.net/mcp"
        );
        assert_eq!(
            parsed["mcpServers"]["matebook16"]["headers"]["Authorization"],
            "Bearer secret-token"
        );
    }

    #[test]
    fn client_config_json_omits_headers_in_no_auth_mode() {
        let raw = build_client_config_json("matebook16", "https://abc.trycloudflare.com/mcp", None);
        let parsed: Value = serde_json::from_str(&raw).expect("valid JSON");
        assert!(parsed["mcpServers"]["matebook16"].get("headers").is_none());
    }

    #[test]
    fn mcp_endpoint_appends_path_and_token_cleanly() {
        assert_eq!(
            build_mcp_endpoint_url("https://node.ts.net/", Some("tok")),
            "https://node.ts.net/mcp?token=tok"
        );
        assert_eq!(
            build_mcp_endpoint_url("http://127.0.0.1:18096", None),
            "http://127.0.0.1:18096/mcp"
        );
    }

    #[test]
    fn qr_svg_renders_valid_svg_markup() {
        let svg = render_qr_svg("https://matebook16.example.ts.net/mcp?token=abc")
            .expect("render qr svg");
        assert!(svg.contains("<svg"));
        assert!(svg.contains("</svg>"));
        assert!(svg.contains("#0E1414"));
    }
}
