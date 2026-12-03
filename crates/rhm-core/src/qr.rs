//! QR code SVG generation and MCP client configuration JSON builder.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

use qrcode::{Color, EcLevel, QrCode};
use serde_json::{json, Map, Value};

static QR_GRADIENT_SEQ: AtomicU64 = AtomicU64::new(1);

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

/// Render a theme-adaptive, scannable SVG QR code with custom squircle finder patterns,
/// connected rounded data modules, and an embedded Remote Harness MCP center medallion
/// (when `EcLevel::H` succeeds).
///
/// Emits `viewBox="0 0 N N"` with no fixed root `width`/`height` attributes and no built-in
/// quiet zone (UI CSS provides crisp container padding).
pub fn render_qr_svg(payload: &str) -> anyhow::Result<String> {
    let (code, is_high_ec) =
        match QrCode::with_error_correction_level(payload.as_bytes(), EcLevel::H) {
            Ok(code) => (code, true),
            Err(_) => (
                QrCode::with_error_correction_level(payload.as_bytes(), EcLevel::M)?,
                false,
            ),
        };

    let n = code.width();
    let colors = code.to_colors();
    let grad_id = make_gradient_id(payload);

    let logo_mods = if is_high_ec {
        compute_logo_cutout_modules(n)
    } else {
        0
    };
    let logo_start = if logo_mods > 0 {
        (n - logo_mods) / 2
    } else {
        0
    };
    let logo_end = logo_start + logo_mods;

    let is_data_dark = |x: usize, y: usize| -> bool {
        if x >= n || y >= n {
            return false;
        }
        if is_in_finder(x, y, n) {
            return false;
        }
        if logo_mods > 0 && x >= logo_start && x < logo_end && y >= logo_start && y < logo_end {
            return false;
        }
        colors[y * n + x] == Color::Dark
    };

    let mut svg = String::with_capacity(n * n * 24);
    let _ = write!(
        svg,
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {n} {n}" shape-rendering="geometricPrecision" role="img" aria-label="QR Code">"#
    );

    // Unique per-render gradient so simultaneous card + modal rendering never collides.
    let _ = write!(
        svg,
        concat!(
            r#"<defs>"#,
            r#"<linearGradient id="{grad_id}" gradientUnits="userSpaceOnUse" x1="0%" y1="0%" x2="100%" y2="100%">"#,
            r#"<stop offset="0%" style="stop-color: var(--qr-fg-start, #042F2E)"/>"#,
            r#"<stop offset="55%" style="stop-color: var(--qr-fg-mid, #00504A)"/>"#,
            r#"<stop offset="100%" style="stop-color: var(--qr-fg-end, #0F4C5C)"/>"#,
            r#"</linearGradient>"#,
            r#"</defs>"#
        ),
        grad_id = grad_id
    );

    // Background (no extra quiet zone inside SVG; UI CSS provides container padding).
    let _ = write!(
        svg,
        r#"<rect x="0" y="0" width="{n}" height="{n}" fill="var(--qr-bg, #F2FBF9)"/>"#
    );

    // Liquid / connected rounded data modules.
    let _ = write!(svg, r#"<g fill="url(#{grad_id})">"#);
    for y in 0..n {
        for x in 0..n {
            if !is_data_dark(x, y) {
                continue;
            }
            let _ = write!(
                svg,
                r#"<rect x="{x}" y="{y}" width="1" height="1" rx="0.38"/>"#
            );
            if is_data_dark(x + 1, y) {
                let _ = write!(svg, r#"<rect x="{x}.5" y="{y}" width="1" height="1"/>"#);
            }
            if is_data_dark(x, y + 1) {
                let _ = write!(svg, r#"<rect x="{x}" y="{y}.5" width="1" height="1"/>"#);
            }
        }
    }
    svg.push_str("</g>");

    // 3 custom double-rounded-squircle finder patterns preserving exact 1:1:3:1:1 proportions.
    for (fx, fy) in [(0usize, 0usize), (n - 7, 0), (0, n - 7)] {
        let _ = write!(
            svg,
            concat!(
                r#"<rect x="{fx}" y="{fy}" width="7" height="7" rx="1.8" ry="1.8" fill="var(--qr-eye-outer, #003D38)"/>"#,
                r#"<rect x="{ix}" y="{iy}" width="5" height="5" rx="0.85" ry="0.85" fill="var(--qr-bg, #F2FBF9)"/>"#,
                r#"<rect x="{ex}" y="{ey}" width="3" height="3" rx="0.85" ry="0.85" fill="var(--qr-eye-inner, #0D9488)"/>"#
            ),
            fx = fx,
            fy = fy,
            ix = fx + 1,
            iy = fy + 1,
            ex = fx + 2,
            ey = fy + 2
        );
    }

    // Center Remote Harness MCP 3-node connected triangle logo medallion (EcLevel::H only).
    if logo_mods > 0 {
        let halo_r = (logo_mods as f64) * 0.22;
        let badge_x = (logo_start as f64) + 0.5;
        let badge_y = (logo_start as f64) + 0.5;
        let badge_size = (logo_mods as f64) - 1.0;
        let scale = badge_size / 32.0;

        let _ = write!(
            svg,
            r#"<rect x="{logo_start}" y="{logo_start}" width="{logo_mods}" height="{logo_mods}" rx="{halo_r:.2}" ry="{halo_r:.2}" fill="var(--qr-bg, #F2FBF9)"/>"#
        );
        let _ = write!(
            svg,
            concat!(
                r#"<g class="rhm-qr-logo" transform="translate({bx:.2} {by:.2}) scale({sc:.5})">"#,
                r#"<rect x="0.65" y="0.65" width="30.7" height="30.7" rx="7" ry="7" fill="var(--qr-logo-bg, #00504A)" stroke="var(--qr-logo-edge, #80CBC4)" stroke-width="1.3"/>"#,
                r#"<line x1="16" y1="10" x2="10.5" y2="20.5" stroke="var(--qr-logo-edge, #80CBC4)" stroke-width="2.3" stroke-linecap="round"/>"#,
                r#"<line x1="16" y1="10" x2="21.5" y2="20.5" stroke="var(--qr-logo-edge, #80CBC4)" stroke-width="2.3" stroke-linecap="round"/>"#,
                r#"<line x1="10.5" y1="20.5" x2="21.5" y2="20.5" stroke="var(--qr-logo-edge, #80CBC4)" stroke-width="2.3" stroke-linecap="round"/>"#,
                r#"<circle cx="16" cy="10" r="3.2" fill="var(--qr-logo-node, #A7F3EB)"/>"#,
                r#"<circle cx="10.5" cy="20.5" r="3.2" fill="var(--qr-logo-node, #A7F3EB)"/>"#,
                r#"<circle cx="21.5" cy="20.5" r="3.2" fill="var(--qr-logo-node, #A7F3EB)"/>"#,
                r#"<circle cx="25.5" cy="25.5" r="4.4" fill="var(--qr-logo-bg, #00504A)"/>"#,
                r#"<circle cx="25.5" cy="25.5" r="3.0" fill="var(--qr-logo-dot, #22C55E)"/>"#,
                r#"</g>"#
            ),
            bx = badge_x,
            by = badge_y,
            sc = scale
        );
    }

    svg.push_str("</svg>");
    Ok(svg)
}

fn make_gradient_id(payload: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in payload.as_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let folded = ((hash >> 32) ^ hash) as u32;
    let seq = QR_GRADIENT_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("rhm-qr-fg-{folded:08x}-{seq}")
}

fn is_in_finder(x: usize, y: usize, n: usize) -> bool {
    (x < 7 && y < 7) || (x + 7 >= n && y < 7) || (x < 7 && y + 7 >= n)
}

/// Compute an odd centered logo cutout width (~20–22% of `n`) strictly bounded by
/// `logo_mods^2 <= n^2 / 16` (~6.25% of total area, well inside `EcLevel::H`'s 30% recovery).
fn compute_logo_cutout_modules(n: usize) -> usize {
    let max_area = (n * n) / 16;
    let mut m = ((n as f64) * 0.21).round() as usize;
    if m < 5 {
        m = 5;
    }
    if m.is_multiple_of(2) {
        if (m + 1) * (m + 1) <= max_area {
            m += 1;
        } else {
            m = m.saturating_sub(1);
        }
    }
    while m > 3 && m * m > max_area {
        m -= 2;
    }
    if m >= 3 && m * m <= max_area {
        m
    } else {
        0
    }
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
        assert!(svg.starts_with("<svg "));
        assert!(svg.ends_with("</svg>"));
        assert!(svg.contains("viewBox=\"0 0 "));
        assert!(svg.contains("<linearGradient"));
        assert!(svg.contains("var(--qr-bg"));
        assert!(svg.contains("var(--qr-fg-start"));
        assert!(svg.contains("var(--qr-fg-mid"));
        assert!(svg.contains("var(--qr-fg-end"));
        assert!(svg.contains("var(--qr-eye-outer"));
        assert!(svg.contains("var(--qr-eye-inner"));
        assert!(svg.contains(r#"class="rhm-qr-logo""#));
        assert!(svg.contains("var(--qr-logo-bg"));
        assert!(svg.contains("var(--qr-logo-edge"));
        assert!(svg.contains("var(--qr-logo-node"));
        assert!(svg.contains("var(--qr-logo-dot"));

        let open_tag_start = svg.find("<svg").expect("svg open tag");
        let open_tag_end = open_tag_start + svg[open_tag_start..].find('>').expect("svg tag end");
        let open_tag = &svg[open_tag_start..open_tag_end];
        assert!(!open_tag.contains(" width=\""));
        assert!(!open_tag.contains(" height=\""));
    }

    #[test]
    fn qr_svg_uses_unique_gradient_ids_across_renders() {
        let payload = "https://matebook16.example.ts.net/mcp?token=abc";
        let first = render_qr_svg(payload).expect("first render");
        let second = render_qr_svg(payload).expect("second render");

        let extract_grad_id = |doc: &str| -> String {
            let marker = r#"<linearGradient id=""#;
            let start = doc.find(marker).expect("gradient tag") + marker.len();
            let end = start + doc[start..].find('"').expect("closing quote");
            doc[start..end].to_string()
        };

        assert_ne!(extract_grad_id(&first), extract_grad_id(&second));
    }

    #[test]
    fn qr_svg_logo_cutout_respects_area_budget() {
        for n in [21usize, 25, 29, 33, 37, 41, 45, 49, 53] {
            let m = compute_logo_cutout_modules(n);
            assert!(m >= 5, "expected logo cutout >= 5 for n={n}, got {m}");
            assert_eq!(m % 2, 1, "expected odd logo cutout for n={n}, got {m}");
            assert!(
                m * m <= (n * n) / 16,
                "cutout {m}x{m} exceeds 1/16 area budget for n={n}"
            );
        }
    }

    #[test]
    fn qr_svg_falls_back_to_ec_medium_without_logo_for_large_payload() {
        // Exceeds Version 40 EcLevel::H byte capacity (1273 bytes) while fitting EcLevel::M (2331 bytes).
        let payload = format!("https://example.ts.net/mcp?p={}", "ab12!@".repeat(250));
        let svg = render_qr_svg(&payload).expect("fallback render");
        assert!(svg.starts_with("<svg "));
        assert!(svg.contains("<linearGradient"));
        assert!(svg.contains("var(--qr-"));
        assert!(!svg.contains(r#"class="rhm-qr-logo""#));
    }
}
