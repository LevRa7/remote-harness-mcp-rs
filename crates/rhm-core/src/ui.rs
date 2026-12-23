//! Shared UI assets (Material 3 Dark Teal CSS and Orchestrator / Logs / MCP & QR fragments)
//! consumed by both the Desktop (`rhm-desktop`) and Web (`rhm-node`) shells.

pub const SHARED_CSS: &str = include_str!("../ui/shared.css");
pub const SHARED_UI_JS: &str = include_str!("../ui/shared_ui.js");
pub const ORCHESTRATOR_HTML: &str = include_str!("../ui/orchestrator.html");
pub const CUSTOM_CLI_MODAL_HTML: &str = include_str!("../ui/custom_cli_modal.html");
pub const LOGS_HTML: &str = include_str!("../ui/logs.html");
pub const TOOLS_HTML: &str = include_str!("../ui/tools.html");
pub const MCP_CARD_HTML: &str = include_str!("../ui/mcp_card.html");
pub const CONNECT_MODAL_HTML: &str = include_str!("../ui/connect_modal.html");
pub const QR_MODAL_HTML: &str = include_str!("../ui/qr_modal.html");
pub const THEME_MODAL_HTML: &str = include_str!("../ui/theme_modal.html");
pub const UPDATE_BAR_HTML: &str = include_str!("../ui/update_bar.html");

/// Expand shared UI placeholders (`__SHARED_CSS__`, `__ORCHESTRATOR_HTML__`,
/// `__CUSTOM_CLI_MODAL_HTML__`, `__LOGS_HTML__`, `__MCP_CARD_HTML__`,
/// `__CONNECT_MODAL_HTML__`, `__QR_MODAL_HTML__`, `__THEME_MODAL_HTML__`,
/// `__UPDATE_BAR_HTML__`, `__SHARED_UI_JS__`) in a shell HTML template.
///
/// Standalone templates without placeholders are returned unchanged.
pub fn inject_shared_ui(template: &str) -> String {
    template
        .replace("__SHARED_CSS__", SHARED_CSS)
        .replace("__ORCHESTRATOR_HTML__", ORCHESTRATOR_HTML)
        .replace("__CUSTOM_CLI_MODAL_HTML__", CUSTOM_CLI_MODAL_HTML)
        .replace("__LOGS_HTML__", LOGS_HTML)
        .replace("__TOOLS_HTML__", TOOLS_HTML)
        .replace("__MCP_CARD_HTML__", MCP_CARD_HTML)
        .replace("__CONNECT_MODAL_HTML__", CONNECT_MODAL_HTML)
        .replace("__QR_MODAL_HTML__", QR_MODAL_HTML)
        .replace("__THEME_MODAL_HTML__", THEME_MODAL_HTML)
        .replace("__UPDATE_BAR_HTML__", UPDATE_BAR_HTML)
        .replace("__SHARED_UI_JS__", SHARED_UI_JS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inject_shared_ui_expands_all_placeholders_cleanly() {
        let tpl = "<!doctype html><html><head><style>\n__SHARED_CSS__\n</style></head>\
            <body><section id=\"node\">__MCP_CARD_HTML__</section>\
            <section id=\"orch\">__ORCHESTRATOR_HTML__</section>\
            <section id=\"logs\">__LOGS_HTML__</section><section id=\"tools\">__TOOLS_HTML__</section>\
            __UPDATE_BAR_HTML__\
            __CONNECT_MODAL_HTML__\
            __QR_MODAL_HTML__\
            __THEME_MODAL_HTML__\
            __CUSTOM_CLI_MODAL_HTML__\
            <script>\n__SHARED_UI_JS__\n</script></body></html>";
        let out = inject_shared_ui(tpl);
        for placeholder in [
            "__SHARED_CSS__",
            "__ORCHESTRATOR_HTML__",
            "__CUSTOM_CLI_MODAL_HTML__",
            "__LOGS_HTML__",
            "__TOOLS_HTML__",
            "__MCP_CARD_HTML__",
            "__CONNECT_MODAL_HTML__",
            "__QR_MODAL_HTML__",
            "__THEME_MODAL_HTML__",
            "__UPDATE_BAR_HTML__",
            "__SHARED_UI_JS__",
        ] {
            assert!(
                !out.contains(placeholder),
                "leftover placeholder {placeholder}"
            );
        }
        assert!(out.contains("--primary: #80CBC4;"));
        assert!(out.contains("id=\"mcpCredentialsCard\""));
        assert!(out.contains("id=\"btnMcpEndpointHelp\""));
        assert!(out.contains("id=\"btnRegenerateToken\""));
        assert!(out.contains("id=\"connectModal\""));
        assert!(out.contains("id=\"qrModal\""));
        assert!(out.contains("id=\"themeModal\""));
        assert!(out.contains("id=\"orchHarnessesList\""));
        assert!(out.contains("id=\"customCliModal\""));
        assert!(out.contains("id=\"logsList\""));
        assert!(out.contains("id=\"updateBar\""));
        assert!(out.contains("function renderMcpCredentials"));
        assert!(out.contains("function openConnectModal"));
        assert!(out.contains("function openQrModal"));
        assert!(out.contains("function openThemeModal"));
        assert!(out.contains("function onRegenerateToken"));
        assert!(out.contains("function renderUpdateBar"));
        assert!(out.contains("function onUpdateBarClick"));
        assert!(out.contains("function refreshUpdateBarLanguage"));
    }

    #[test]
    fn inject_shared_ui_leaves_standalone_template_untouched() {
        let standalone = "<!doctype html><html><head><style>body{color:#fff}</style></head><body>ok</body></html>";
        assert_eq!(inject_shared_ui(standalone), standalone);
    }
}
