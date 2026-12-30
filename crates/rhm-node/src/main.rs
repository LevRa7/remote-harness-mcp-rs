use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::Parser;
use rhm_node::cli_control::{
    default_config_dir, resolve_target, run_control_command, Commands, ControlTarget,
    DEFAULT_NODE_PORT,
};
use rhm_node::server::{start_node, EventCallback, NodeConfig, NodeEvent};
use rhm_node::tui::UiLang;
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
    /// Expose the local node via an in-process OpenTunnel blind TLS bridge (*.opentunnel.xyz).
    #[arg(long, global = true, default_value_t = false)]
    opentunnel: bool,
    /// Override the OpenTunnel relay API URL (defaults to https://opentunnel.xyz).
    #[arg(long, global = true, env = "OPENTUNNEL_API")]
    opentunnel_api: Option<String>,
    #[arg(long, global = true, default_value = "./.mcp_token")]
    token_file: PathBuf,
    /// Directory where embedded tsnet persists its Tailscale node state.
    #[arg(long, global = true, env = "MESH_STATE_DIR")]
    state_dir: Option<PathBuf>,
    /// Optional 2FA password for protecting remote MCP access.
    #[arg(long, global = true, env = "RHM_PASSWORD", hide_env_values = true)]
    password: Option<String>,
    /// Require `Authorization: Bearer <token>` headers and reject `?token=`
    /// URL query credentials (SEC-08). Mirrored to the process environment as
    /// `RHM_STRICT_HEADER_AUTH` for the server and the Go Funnel helper.
    #[arg(
        long,
        global = true,
        env = "RHM_STRICT_HEADER_AUTH",
        default_value_t = false,
        action = clap::ArgAction::Set,
        num_args = 0..=1,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    strict_header_auth: bool,
}

fn has_server_start_flags(cli: &Cli) -> bool {
    cli.funnel
        || cli.cloudflare
        || cli.opentunnel
        || cli.opentunnel_api.is_some()
        || cli.workspace.is_some()
        || cli.read_only
        || !cli.write_roots.is_empty()
        || cli.no_shell
        || cli.server_name.is_some()
        || cli.state_dir.is_some()
        || cli.password.is_some()
        || cli.strict_header_auth
}

const TAILSCALE_HTTPS_ADMIN_URL: &str = "https://login.tailscale.com/admin/dns";

/// Maximum length accepted for a URL handed to the OS browser launcher.
const MAX_BROWSER_URL_LEN: usize = 2048;

/// Validate a URL before it is handed to an OS browser launcher (SEC-09).
///
/// The check enforces an `http(s)://` scheme, a dot-qualified host authority
/// without userinfo, and a byte-level allowlist of RFC 3986 URL characters
/// (percent-encodings must be well-formed `%HH`). Anything else — control
/// bytes, spaces, quotes, angle brackets, backslashes, pipes, non-ASCII —
/// fails validation and is never passed to a shell or protocol handler.
fn is_safe_browser_url(url: &str) -> bool {
    if url.len() > MAX_BROWSER_URL_LEN {
        return false;
    }
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    // The authority must be a plain host[:port]; userinfo (`user@host`) can
    // spoof how a URL is displayed while routing elsewhere.
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('@') {
        return false;
    }
    let host = authority.rsplit_once(':').unwrap_or((authority, "")).0;
    if host.is_empty() || !host.contains('.') {
        return false;
    }
    url.as_bytes().iter().all(|&b| {
        matches!(
            b,
            b'a'..=b'z'
                | b'A'..=b'Z'
                | b'0'..=b'9'
                | b'-'
                | b'.'
                | b'_'
                | b'~'
                | b'%'
                | b':'
                | b'/'
                | b'?'
                | b'#'
                | b'['
                | b']'
                | b'!'
                | b'$'
                | b'&'
                | b'\''
                | b'('
                | b')'
                | b'*'
                | b'+'
                | b','
                | b';'
                | b'='
        )
    }) && percent_encoding_is_well_formed(url)
}

/// Every `%` in a browser-opened URL must introduce a strict `%HH` encoding.
fn percent_encoding_is_well_formed(url: &str) -> bool {
    let bytes = url.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len()
                || !bytes[index + 1].is_ascii_hexdigit()
                || !bytes[index + 2].is_ascii_hexdigit()
            {
                return false;
            }
            index += 3;
        } else {
            index += 1;
        }
    }
    true
}

fn open_url_in_browser(url: &str) -> bool {
    let trimmed = url.trim();
    if !is_safe_browser_url(trimmed) {
        return false;
    }

    #[cfg(target_os = "windows")]
    {
        // SEC-09: never route the URL through cmd.exe — `cmd /C start <url>`
        // re-parses the argument, so shell metacharacters (`&`, `|`, `^`,
        // `%VAR%`) became executable, and the launcher itself resolved via the
        // CWD-first executable search order. Instead invoke rundll32.exe from
        // its absolute System32 path; it passes the validated URL verbatim to
        // the registered `https` protocol handler with no shell in between.
        let rundll32 = match std::env::var_os("SystemRoot") {
            Some(root) => {
                let mut path = PathBuf::from(root);
                path.push("System32");
                path.push("rundll32.exe");
                path
            }
            None => PathBuf::from("rundll32.exe"),
        };
        Command::new(&rundll32)
            .arg("url.dll,FileProtocolHandler")
            .arg(trimmed)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
    }

    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg(trimmed)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let has_gui = std::env::var_os("DISPLAY").is_some()
            || std::env::var_os("WAYLAND_DISPLAY").is_some()
            || std::env::var_os("WSL_DISTRO_NAME").is_some();
        if !has_gui {
            return false;
        }
        let candidates: &[(&str, &[&str])] = &[
            ("xdg-open", &[]),
            ("gio", &["open"]),
            ("wslview", &[]),
            ("sensible-browser", &[]),
        ];
        for (bin, prefix) in candidates {
            let mut cmd = Command::new(bin);
            cmd.args(*prefix)
                .arg(trimmed)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if cmd.spawn().is_ok() {
                return true;
            }
        }
        false
    }
}

async fn is_node_online(target: &ControlTarget) -> bool {
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_millis(900))
        .no_proxy()
        .build()
    else {
        return false;
    };
    client
        .get(target.health_url())
        .send()
        .await
        .map(|resp| resp.status().is_success())
        .unwrap_or(false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TailscaleGuideKind {
    Login,
    NeedsHttps,
    NeedsFunnel,
}

fn format_tailscale_guidance(
    kind: TailscaleGuideKind,
    url: &str,
    lang: UiLang,
    opened_browser: bool,
) -> String {
    let browser_note = match (lang, opened_browser) {
        (UiLang::Ru, true) => "Ссылка автоматически открыта в браузере.",
        (UiLang::Ru, false) => "Откройте ссылку в браузере вручную:",
        (UiLang::En, true) => "The link was opened in your browser automatically.",
        (UiLang::En, false) => "Open this link in your browser:",
    };
    match (kind, lang) {
        (TailscaleGuideKind::Login, UiLang::Ru) => format!(
            "\n==================================================\n\
             Требуется авторизация в Tailscale\n\
             {browser_note}\n\
             Ссылка для входа: {url}\n\
             Войдите в свой аккаунт Tailscale и подтвердите устройство. Ожидаем завершения...\n\
             ==================================================\n"
        ),
        (TailscaleGuideKind::Login, UiLang::En) => format!(
            "\n==================================================\n\
             Tailscale Authorization Required\n\
             {browser_note}\n\
             Login URL: {url}\n\
             Sign in to your Tailscale account and approve this device. Waiting...\n\
             ==================================================\n"
        ),
        (TailscaleGuideKind::NeedsHttps, UiLang::Ru) => format!(
            "\n==================================================\n\
             Нужно включить HTTPS в Tailscale\n\
             {browser_note}\n\
             Ссылка на настройки: {url}\n\
             Что сделать: откройте раздел DNS -> HTTPS Certificates, убедитесь что включён MagicDNS и нажмите «Enable HTTPS».\n\
             Ожидаем включения HTTPS...\n\
             ==================================================\n"
        ),
        (TailscaleGuideKind::NeedsHttps, UiLang::En) => format!(
            "\n==================================================\n\
             Tailscale HTTPS Certificates Required\n\
             {browser_note}\n\
             Settings URL: {url}\n\
             What to do: open DNS -> HTTPS Certificates, ensure MagicDNS is enabled, and click \"Enable HTTPS\".\n\
             Waiting for HTTPS to be enabled...\n\
             ==================================================\n"
        ),
        (TailscaleGuideKind::NeedsFunnel, UiLang::Ru) => format!(
            "\n==================================================\n\
             Нужно включить Tailscale Funnel\n\
             {browser_note}\n\
             Ссылка на настройки: {url}\n\
             Что сделать: нажмите «Enable Funnel» для этого устройства (или разрешите Funnel в ACL).\n\
             Ожидаем включения Funnel...\n\
             ==================================================\n"
        ),
        (TailscaleGuideKind::NeedsFunnel, UiLang::En) => format!(
            "\n==================================================\n\
             Tailscale Funnel Required\n\
             {browser_note}\n\
             Settings URL: {url}\n\
             What to do: click \"Enable Funnel\" for this device (or allow Funnel in ACLs).\n\
             Waiting for Funnel to be enabled...\n\
             ==================================================\n"
        ),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut cli = Cli::parse();
    let is_tty = std::io::stdout().is_terminal();
    let mut interactive_tui_after_ready = false;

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
            if !is_tty {
                return run_control_command(&Commands::Status { json: false }, &target).await;
            }
            if is_node_online(&target).await {
                return rhm_node::tui::run_tui(&target).await;
            }
            // No running node detected in an interactive terminal: launch embedded node
            // with OpenTunnel (zero-config E2EE HTTPS) and enter the main TUI menu once ready.
            cli.opentunnel = true;
            if cli.state_dir.is_none() {
                if let Some(cfg_dir) = default_config_dir() {
                    cli.state_dir = Some(cfg_dir.join("tsnet-state"));
                    if cli.token_file == std::path::Path::new("./.mcp_token") {
                        cli.token_file = cfg_dir.join(".mcp_token");
                    }
                }
            }
            interactive_tui_after_ready = true;
        }
        _ => {
            if is_tty && (cli.funnel || cli.opentunnel) {
                interactive_tui_after_ready = true;
            }
        }
    }

    if interactive_tui_after_ready {
        // Keep stdout clean for guided Tailscale onboarding and the interactive TUI.
        let _ = tracing_subscriber::fmt()
            .with_env_filter(EnvFilter::from_default_env().add_directive("warn".parse()?))
            .with_writer(std::io::sink)
            .try_init();
    } else {
        tracing_subscriber::fmt()
            .with_env_filter(EnvFilter::from_default_env().add_directive("info".parse()?))
            .init();
    }

    let lang = UiLang::detect_initial();
    let print_funnel_token = cli.funnel || cli.opentunnel;
    let host_for_target = cli.host.clone();
    let port_for_target = cli.port;
    let no_auth_for_target = cli.no_auth;
    let token_file_for_target = cli.token_file.clone();
    let cli_token_for_target = cli.token.clone();

    if let Some(ref api) = cli.opentunnel_api {
        let trimmed = api.trim();
        if !trimmed.is_empty() {
            std::env::set_var("OPENTUNNEL_API", trimmed);
        }
    }

    if let Some(ref pass) = cli.password {
        std::env::set_var("RHM_PASSWORD", pass);
    }

    // SEC-08: bridge the strict-header-auth opt-in into the process
    // environment before constructing NodeConfig, mirroring the RHM_PASSWORD
    // pattern above. The server and the in-process Go Funnel helper read
    // `RHM_STRICT_HEADER_AUTH` directly; NodeConfig deliberately carries no
    // field for it. Always write the value so an explicit
    // `--strict-header-auth=false` overrides an inherited env var.
    std::env::set_var(
        "RHM_STRICT_HEADER_AUTH",
        if cli.strict_header_auth { "1" } else { "0" },
    );

    rhm_core::policy::register_sensitive_path(&cli.token_file);
    if let Some(ref sd) = cli.state_dir {
        rhm_core::policy::register_sensitive_path(sd);
    }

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
        opentunnel: cli.opentunnel,
        token_file: cli.token_file,
        state_dir: cli.state_dir,
    };

    if interactive_tui_after_ready {
        if cli.opentunnel {
            match lang {
                UiLang::Ru => println!("Запуск Remote Harness MCP и подключение к OpenTunnel..."),
                UiLang::En => {
                    println!("Starting Remote Harness MCP and connecting to OpenTunnel...")
                }
            }
        } else {
            match lang {
                UiLang::Ru => println!("Запуск Remote Harness MCP и подключение к Tailscale..."),
                UiLang::En => {
                    println!("Starting Remote Harness MCP and connecting to Tailscale...")
                }
            }
        }
    }

    let ready_notify = Arc::new(tokio::sync::Notify::new());
    let ready_notify_cb = Arc::clone(&ready_notify);
    let live_token: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(cli_token_for_target));
    let live_token_cb = Arc::clone(&live_token);
    let last_state: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let last_opened_url: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));

    let on_event: EventCallback = Arc::new(move |event| match event {
        NodeEvent::Listening {
            bearer_token: Some(token),
            ..
        } => {
            if let Ok(mut guard) = live_token_cb.lock() {
                *guard = Some(token.clone());
            }
            if print_funnel_token && !interactive_tui_after_ready {
                println!("Security Token (Bearer): {token}");
            }
        }
        NodeEvent::CloudflareReady { url, mcp_url, .. } => {
            println!("Cloudflare Quick Tunnel URL: {url}");
            println!("Cloudflare MCP Endpoint: {mcp_url}");
        }
        NodeEvent::OpenTunnelState { state } => {
            if interactive_tui_after_ready {
                println!("OpenTunnel: {state}");
            } else {
                tracing::info!(%state, "OpenTunnel state changed");
            }
        }
        NodeEvent::OpenTunnelReady { url, mcp_url } => {
            if interactive_tui_after_ready {
                match lang {
                    UiLang::Ru => {
                        println!("OpenTunnel готов: {url}\nОткрываем главное меню...")
                    }
                    UiLang::En => {
                        println!("OpenTunnel ready: {url}\nOpening main menu...")
                    }
                }
                ready_notify_cb.notify_one();
            } else {
                println!("OpenTunnel URL: {url}");
                println!("OpenTunnel MCP Endpoint: {mcp_url}");
            }
        }
        NodeEvent::OpenTunnelError { message } => {
            eprintln!("OpenTunnel error: {message}");
        }
        NodeEvent::TailscaleState { state } => {
            tracing::info!(%state, "Tailscale state changed");
            let state_changed = last_state
                .lock()
                .map(|mut prev| {
                    if *prev == state {
                        false
                    } else {
                        *prev = state.clone();
                        true
                    }
                })
                .unwrap_or(true);
            if !state_changed {
                return;
            }
            match state.as_str() {
                "NeedsHTTPS" => {
                    let opened = if is_tty {
                        let first = last_opened_url
                            .lock()
                            .map(|mut prev| {
                                if *prev == TAILSCALE_HTTPS_ADMIN_URL {
                                    false
                                } else {
                                    *prev = TAILSCALE_HTTPS_ADMIN_URL.to_string();
                                    true
                                }
                            })
                            .unwrap_or(false);
                        first && open_url_in_browser(TAILSCALE_HTTPS_ADMIN_URL)
                    } else {
                        false
                    };
                    println!(
                        "{}",
                        format_tailscale_guidance(
                            TailscaleGuideKind::NeedsHttps,
                            TAILSCALE_HTTPS_ADMIN_URL,
                            lang,
                            opened
                        )
                    );
                }
                "NeedsFunnel" => {
                    // Wait for the specific node Funnel URL in TailscaleAuthUrl, or print a hint.
                    match lang {
                        UiLang::Ru => println!(
                            "Требуется включить Tailscale Funnel — ожидаем ссылку на настройки..."
                        ),
                        UiLang::En => println!(
                            "Tailscale Funnel needs to be enabled — preparing settings link..."
                        ),
                    }
                }
                "Provisioning TLS cert..." => match lang {
                    UiLang::Ru => println!("Выпускаем TLS-сертификат Tailscale..."),
                    UiLang::En => println!("Provisioning Tailscale TLS certificate..."),
                },
                "Verified" if !interactive_tui_after_ready => {
                    println!(
                        "Tailscale Funnel verified and online! Public MCP endpoint with token is reachable."
                    );
                }
                _ => {}
            }
        }
        NodeEvent::TailscaleAuthUrl { url } => {
            let is_new_url = last_opened_url
                .lock()
                .map(|mut prev| {
                    if *prev == url {
                        false
                    } else {
                        *prev = url.clone();
                        true
                    }
                })
                .unwrap_or(true);
            if !is_new_url {
                return;
            }
            let current_state = last_state.lock().map(|s| s.clone()).unwrap_or_default();
            let kind = if current_state == "NeedsHTTPS" || url.contains("/admin/dns") {
                TailscaleGuideKind::NeedsHttps
            } else if current_state == "NeedsFunnel"
                || url.contains("/f/funnel")
                || url.contains("/admin/acls")
            {
                TailscaleGuideKind::NeedsFunnel
            } else {
                TailscaleGuideKind::Login
            };
            let opened = is_tty && open_url_in_browser(&url);
            println!("{}", format_tailscale_guidance(kind, &url, lang, opened));
        }
        NodeEvent::TailscaleReady { url, mcp_url } => {
            if interactive_tui_after_ready {
                match lang {
                    UiLang::Ru => {
                        println!("Tailscale Funnel готов: {url}\nОткрываем главное меню...")
                    }
                    UiLang::En => {
                        println!("Tailscale Funnel ready: {url}\nOpening main menu...")
                    }
                }
                ready_notify_cb.notify_one();
            } else {
                println!("Tailscale Funnel URL: {url}");
                println!("Tailscale MCP Endpoint: {mcp_url}");
                println!(
                    "Note: The public Funnel link may take up to 10 minutes to become reachable while DNS/TLS propagates and the connection is verified with your token."
                );
            }
        }
        NodeEvent::TailscaleError { message } => {
            eprintln!("Tailscale Funnel error: {message}");
        }
        _ => {}
    });

    let handle = start_node(config, Some(on_event)).await?;

    if interactive_tui_after_ready {
        tokio::select! {
            _ = ready_notify.notified() => {
                let resolved_token = live_token.lock().ok().and_then(|g| g.clone());
                let target = resolve_target(
                    &host_for_target,
                    port_for_target,
                    resolved_token.as_deref(),
                    no_auth_for_target,
                    &token_file_for_target,
                );
                let _ = rhm_node::tui::run_tui(&target).await;
            }
            _ = tokio::signal::ctrl_c() => {}
        }
        return handle.shutdown().await;
    }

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
        assert!(!cli.opentunnel);
        assert!(cli.command.is_none());
    }

    #[test]
    fn cli_parses_opentunnel_flags() {
        let cli = Cli::try_parse_from([
            "rhm-node",
            "--opentunnel",
            "--opentunnel-api",
            "https://tunnel.example.com",
        ])
        .expect("parse --opentunnel");
        assert!(cli.opentunnel);
        assert!(!cli.funnel);
        assert!(!cli.cloudflare);
        assert_eq!(
            cli.opentunnel_api.as_deref(),
            Some("https://tunnel.example.com")
        );
        assert!(has_server_start_flags(&cli));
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
        assert_eq!(tui.command, Some(Commands::Tui { lang: None }));

        let tui_ru =
            Cli::try_parse_from(["rhm", "tui", "--lang", "ru"]).expect("parse tui --lang ru");
        assert_eq!(
            tui_ru.command,
            Some(Commands::Tui {
                lang: Some(rhm_node::cli_control::LangArg::Ru)
            })
        );

        let tui_en =
            Cli::try_parse_from(["rhm", "tui", "--lang", "en"]).expect("parse tui --lang en");
        assert_eq!(
            tui_en.command,
            Some(Commands::Tui {
                lang: Some(rhm_node::cli_control::LangArg::En)
            })
        );

        let orch_enable = Cli::try_parse_from(["rhm", "orchestrator", "enable"])
            .expect("parse orchestrator enable");
        assert_eq!(
            orch_enable.command,
            Some(Commands::Orchestrator {
                action: rhm_node::cli_control::OrchestratorAction::On
            })
        );

        let orch_disable = Cli::try_parse_from(["rhm", "orchestrator", "disable"])
            .expect("parse orchestrator disable");
        assert_eq!(
            orch_disable.command,
            Some(Commands::Orchestrator {
                action: rhm_node::cli_control::OrchestratorAction::Off
            })
        );

        let orch_harness =
            Cli::try_parse_from(["rhm", "orchestrator", "harness", "opencode", "on"])
                .expect("parse orchestrator harness opencode on");
        assert_eq!(
            orch_harness.command,
            Some(Commands::Orchestrator {
                action: rhm_node::cli_control::OrchestratorAction::Harness {
                    id: "opencode".to_string(),
                    state: ToggleArg::On,
                }
            })
        );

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

    #[test]
    fn tailscale_guidance_includes_url_and_instructions_in_ru_and_en() {
        let login_ru = format_tailscale_guidance(
            TailscaleGuideKind::Login,
            "https://login.tailscale.com/a/abc123",
            UiLang::Ru,
            true,
        );
        assert!(login_ru.contains("https://login.tailscale.com/a/abc123"));
        assert!(login_ru.contains("авторизация в Tailscale"));

        let https_ru = format_tailscale_guidance(
            TailscaleGuideKind::NeedsHttps,
            TAILSCALE_HTTPS_ADMIN_URL,
            UiLang::Ru,
            true,
        );
        assert!(https_ru.contains(TAILSCALE_HTTPS_ADMIN_URL));
        assert!(https_ru.contains("Enable HTTPS"));
        assert!(https_ru.contains("MagicDNS"));

        let funnel_en = format_tailscale_guidance(
            TailscaleGuideKind::NeedsFunnel,
            "https://login.tailscale.com/f/funnel?node=n123",
            UiLang::En,
            false,
        );
        assert!(funnel_en.contains("https://login.tailscale.com/f/funnel?node=n123"));
        assert!(funnel_en.contains("Enable Funnel"));
    }

    #[test]
    fn cli_parses_password_subcommands_and_flag() {
        use rhm_node::cli_control::PasswordAction;

        let pw_status =
            Cli::try_parse_from(["rhm", "password", "status"]).expect("parse password status");
        assert_eq!(
            pw_status.command,
            Some(Commands::Password {
                action: PasswordAction::Status { json: false }
            })
        );

        let pw_set = Cli::try_parse_from(["rhm", "password", "set", "secret123"])
            .expect("parse password set");
        assert_eq!(
            pw_set.command,
            Some(Commands::Password {
                action: PasswordAction::Set {
                    password: "secret123".to_string()
                }
            })
        );

        for alias in ["clear", "off", "disable"] {
            let pw_clear = Cli::try_parse_from(["rhm", "password", alias])
                .expect("parse password clear alias");
            assert_eq!(
                pw_clear.command,
                Some(Commands::Password {
                    action: PasswordAction::Clear
                })
            );
        }

        let node_pw =
            Cli::try_parse_from(["rhm-node", "--password", "secret123"]).expect("parse --password");
        assert_eq!(node_pw.password.as_deref(), Some("secret123"));
        assert!(node_pw.command.is_none());
        assert!(has_server_start_flags(&node_pw));

        let start_pw = Cli::try_parse_from(["rhm", "start", "--password", "secret123"])
            .expect("parse start --password");
        assert_eq!(start_pw.command, Some(Commands::Start));
        assert_eq!(start_pw.password.as_deref(), Some("secret123"));
    }

    #[test]
    fn cli_parses_strict_header_auth_flag() {
        let enabled =
            Cli::try_parse_from(["rhm-node", "--strict-header-auth"]).expect("parse flag form");
        assert!(enabled.strict_header_auth);
        assert!(has_server_start_flags(&enabled));

        let explicit = Cli::try_parse_from(["rhm-node", "--strict-header-auth", "true"])
            .expect("parse explicit value form");
        assert!(explicit.strict_header_auth);
        assert!(has_server_start_flags(&explicit));

        let disabled = Cli::try_parse_from(["rhm-node", "--strict-header-auth=false"])
            .expect("parse --strict-header-auth=false");
        assert!(!disabled.strict_header_auth);
        assert!(!has_server_start_flags(&disabled));

        let bare = Cli::try_parse_from(["rhm-node"]).expect("parse bare rhm-node");
        assert!(!bare.strict_header_auth);
        assert!(!has_server_start_flags(&bare));

        // Global flag: usable with the `start` subcommand like --password.
        let start_strict = Cli::try_parse_from(["rhm", "start", "--strict-header-auth"])
            .expect("parse start --strict-header-auth");
        assert_eq!(start_strict.command, Some(Commands::Start));
        assert!(start_strict.strict_header_auth);
    }

    #[test]
    fn safe_browser_url_validation_accepts_plain_http_and_https_urls() {
        assert!(is_safe_browser_url(TAILSCALE_HTTPS_ADMIN_URL));
        assert!(is_safe_browser_url(
            "https://login.tailscale.com/a/abc123?device=machine"
        ));
        assert!(is_safe_browser_url("https://example.com/a%20b"));
        assert!(is_safe_browser_url("http://127.0.0.1:18096/health"));
        // `&` is a legal RFC 3986 sub-delim: it is only dangerous when a shell
        // re-parses the URL, which the rundll32 launcher never does.
        assert!(is_safe_browser_url("https://example.com/a?b=1&c=2"));
    }

    #[test]
    fn safe_browser_url_validation_rejects_injection_and_malformed_urls() {
        // Scheme allowlist.
        assert!(!is_safe_browser_url(""));
        assert!(!is_safe_browser_url("javascript:alert(1)"));
        assert!(!is_safe_browser_url("ftp://example.com/x"));
        assert!(!is_safe_browser_url("HTTPS://EXAMPLE.COM/x"));
        // Authority must be a dot-qualified host without userinfo.
        assert!(!is_safe_browser_url("https:///no-host"));
        assert!(!is_safe_browser_url("https://localhost/x"));
        assert!(!is_safe_browser_url("https://user@example.com/"));
        // Classic cmd.exe / launcher metacharacters never reach the OS.
        assert!(!is_safe_browser_url("https://example.com/a b"));
        assert!(!is_safe_browser_url("https://example.com/a\"b"));
        assert!(!is_safe_browser_url(
            "https://example.com/<script>alert(1)</script>"
        ));
        assert!(!is_safe_browser_url("https://example.com/a\\b"));
        assert!(!is_safe_browser_url("https://example.com/a|calc"));
        assert!(!is_safe_browser_url("https://example.com/a`calc`"));
        assert!(!is_safe_browser_url("https://example.com/^&calc"));
        assert!(!is_safe_browser_url("https://example.com/%VAR%"));
        // Control bytes and non-ASCII are rejected.
        assert!(!is_safe_browser_url("https://example.com/\u{7}/x"));
        assert!(!is_safe_browser_url("https://example.com/\u{202e}/x"));
        // Percent-encodings must be well formed %HH.
        assert!(!is_safe_browser_url("https://example.com/%zz"));
        assert!(!is_safe_browser_url("https://example.com/a%4"));
    }
}
