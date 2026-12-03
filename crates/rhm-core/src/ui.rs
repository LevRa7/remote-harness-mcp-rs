//! Shared UI assets (Material 3 Dark Teal CSS and Orchestrator / Logs HTML fragments)
//! consumed by both the Desktop (`rhm-desktop`) and Web (`rhm-node`) shells.

pub const SHARED_CSS: &str = include_str!("../ui/shared.css");
pub const ORCHESTRATOR_HTML: &str = include_str!("../ui/orchestrator.html");
pub const CUSTOM_CLI_MODAL_HTML: &str = include_str!("../ui/custom_cli_modal.html");
pub const LOGS_HTML: &str = include_str!("../ui/logs.html");

/// Expand shared UI placeholders (`__SHARED_CSS__`, `__ORCHESTRATOR_HTML__`,
/// `__CUSTOM_CLI_MODAL_HTML__`, `__LOGS_HTML__`) in a shell HTML template.
///
/// Standalone templates without placeholders are returned unchanged.
pub fn inject_shared_ui(template: &str) -> String {
    template
        .replace("__SHARED_CSS__", SHARED_CSS)
        .replace("__ORCHESTRATOR_HTML__", ORCHESTRATOR_HTML)
        .replace("__CUSTOM_CLI_MODAL_HTML__", CUSTOM_CLI_MODAL_HTML)
        .replace("__LOGS_HTML__", LOGS_HTML)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inject_shared_ui_expands_all_placeholders_cleanly() {
        let tpl = "<!doctype html><html><head><style>\n__SHARED_CSS__\n</style></head>\
            <body><section id=\"orch\">__ORCHESTRATOR_HTML__</section>\
            <section id=\"logs\">__LOGS_HTML__</section>\
            __CUSTOM_CLI_MODAL_HTML__</body></html>";
        let out = inject_shared_ui(tpl);
        assert!(!out.contains("__SHARED_CSS__"));
        assert!(!out.contains("__ORCHESTRATOR_HTML__"));
        assert!(!out.contains("__CUSTOM_CLI_MODAL_HTML__"));
        assert!(!out.contains("__LOGS_HTML__"));
        assert!(out.contains("--primary: #80CBC4;"));
        assert!(out.contains("id=\"orchHarnessesList\""));
        assert!(out.contains("id=\"customCliModal\""));
        assert!(out.contains("id=\"logsList\""));
    }

    #[test]
    fn inject_shared_ui_leaves_standalone_template_untouched() {
        let standalone = "<!doctype html><html><head><style>body{color:#fff}</style></head><body>ok</body></html>";
        assert_eq!(inject_shared_ui(standalone), standalone);
    }
}
