//! Bilingual (Russian + English) browser connection landing page.
//!
//! When a human opens the MCP endpoint (`/`, `/mcp`, or `/sse`) in a web
//! browser, returning a self-contained HTML connection card is far more useful
//! than JSON status or a hanging SSE stream. Non-browser clients (MCP SDKs,
//! `curl`, `Accept: text/event-stream`) are never intercepted.

use axum::http::{header, HeaderMap};

/// Normalize a language code into either `"ru"` or `"en"`.
///
/// Returns `"ru"` for any value whose trimmed, ASCII-lowercased form starts
/// with `"ru"` (e.g. `"ru"`, `"RU"`, `"ru-RU"`, `"ru_RU"`), and `"en"` for
/// everything else.
pub fn normalize_lang(raw: &str) -> &'static str {
    if raw.trim().to_ascii_lowercase().starts_with("ru") {
        "ru"
    } else {
        "en"
    }
}

fn header_lower(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// Return `true` when the HTTP request looks like a human opening the URL in a
/// web browser rather than an MCP client or CLI probe.
///
/// Mirrors the Python reference (`core/landing.py`):
/// 1. An explicit `Accept: text/event-stream` always wins and returns `false`.
/// 2. Fetch Metadata headers (`Sec-Fetch-Dest: document` or
///    `Sec-Fetch-Mode: navigate`) identify a browser navigation directly.
/// 3. Otherwise both `Accept` containing `text/html` AND `User-Agent`
///    containing `mozilla` are required.
pub fn is_browser(headers: &HeaderMap) -> bool {
    let accept = headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if accept.contains("text/event-stream") {
        return false;
    }
    if header_lower(headers, "sec-fetch-dest") == "document" {
        return true;
    }
    if header_lower(headers, "sec-fetch-mode") == "navigate" {
        return true;
    }
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    accept.contains("text/html") && user_agent.contains("mozilla")
}

/// Escape HTML special characters (`&`, `<`, `>`, `"`, `'`).
fn html_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            other => out.push(other),
        }
    }
    out
}

/// Render the standalone dark-theme HTML connection card in `"ru"` or `"en"`.
///
/// Both `public_base` and `token` are HTML-escaped because they are derived
/// from request headers and query parameters. When `token` is empty (e.g.
/// `--no-auth` mode), the rendered URLs omit `?token=` and the security note
/// adapts accordingly.
pub fn render_landing(public_base: &str, token: &str, lang: &str) -> String {
    let lang = normalize_lang(lang);
    let trimmed_base = public_base.trim().trim_end_matches('/');
    let trimmed_token = token.trim();
    let has_token = !trimmed_token.is_empty();

    let raw_http_url = if has_token {
        format!("{trimmed_base}/mcp?token={trimmed_token}")
    } else {
        format!("{trimmed_base}/mcp")
    };
    let raw_sse_url = if has_token {
        format!("{trimmed_base}/sse?token={trimmed_token}")
    } else {
        format!("{trimmed_base}/sse")
    };

    let base = html_escape(trimmed_base);
    let http_url = html_escape(&raw_http_url);
    let sse_url = html_escape(&raw_sse_url);

    let (
        html_lang,
        title,
        badge,
        intro,
        warn_title,
        warn_body,
        section_url,
        label_http,
        label_sse,
        copy_label,
        copied_label,
        section_where,
        step_gemini,
        step_chatgpt,
        step_claude,
        step_other,
        section_check,
        check_body,
    ) = if lang == "ru" {
        let (warn_title, warn_body) = if has_token {
            (
                "Ссылка с токеном - это пароль.",
                "Кто её получил, может выполнять команды на этом ПК. Не публикуйте её, не пересылайте в чаты и перевыпускайте токен, если он мог утечь.",
            )
        } else {
            (
                "Узел запущен без токена (--no-auth).",
                "Любой, у кого есть доступ к этому адресу, может выполнять команды на этом ПК. Используйте этот режим только в доверенной локальной сети.",
            )
        };
        let step_other = if has_token {
            "<strong>Другой клиент</strong>: укажите любой из адресов выше как MCP-сервер; токен уже внутри ссылки, заголовки не нужны."
        } else {
            "<strong>Другой клиент</strong>: укажите любой из адресов выше как MCP-сервер; авторизация отключена, заголовки не нужны."
        };
        (
            "ru",
            "Remote Harness MCP - подключение",
            "подключение",
            "Этот адрес - MCP-сервер на вашем компьютере. Открывать его в браузере нужно только чтобы скопировать ссылку; работать с инструментами будет ассистент.",
            warn_title,
            warn_body,
            "Адрес для MCP-клиента",
            "Streamable HTTP (ChatGPT, Claude, большинство клиентов)",
            "SSE (Gemini и клиенты со старым транспортом)",
            "Копировать",
            "Скопировано!",
            "Куда вставить",
            "<strong>Gemini</strong>: <a href=\"https://gemini.google.com/customize/connectors\" target=\"_blank\" rel=\"noreferrer\">Настройки → Коннекторы</a> → «Добавить коннектор» → вставьте <em>SSE</em>-ссылку.",
            "<strong>ChatGPT</strong>: <a href=\"https://chatgpt.com/#settings/Connectors\" target=\"_blank\" rel=\"noreferrer\">Настройки → Коннекторы</a> → включите режим разработчика → «Add custom connector» → вставьте <em>Streamable HTTP</em>-ссылку.",
            "<strong>Claude</strong>: <a href=\"https://claude.ai/settings/connectors\" target=\"_blank\" rel=\"noreferrer\">Settings → Connectors</a> → «Add custom connector» → <em>Streamable HTTP</em>-ссылка.",
            step_other,
            "Проверка",
            format!(
                "Если ассистент не подключается, откройте <a href=\"{base}/health\">{base}/health</a>: ответ <code>200</code> и <code>{{\"status\":\"ok\"}}</code> означают, что узел жив, а проблема в ссылке или в настройках клиента."
            ),
        )
    } else {
        let (warn_title, warn_body) = if has_token {
            (
                "A URL with a token is a password.",
                "Anyone who receives it can run commands on this PC. Do not publish it, do not forward it in chats, and rotate the token if it may have leaked.",
            )
        } else {
            (
                "Node is running without a token (--no-auth).",
                "Anyone who can reach this address can run commands on this PC. Only use this mode on a trusted local network.",
            )
        };
        let step_other = if has_token {
            "<strong>Other client</strong>: enter either URL above as an MCP server; the token is already inside the URL, no headers needed."
        } else {
            "<strong>Other client</strong>: enter either URL above as an MCP server; authentication is disabled, no headers needed."
        };
        (
            "en",
            "Remote Harness MCP - connection",
            "connection",
            "This address is an MCP server running on your computer. Open it in a browser only to copy the link; your AI assistant will talk to the tools.",
            warn_title,
            warn_body,
            "MCP client URL",
            "Streamable HTTP (ChatGPT, Claude, most clients)",
            "SSE (Gemini and legacy-transport clients)",
            "Copy",
            "Copied!",
            "Where to paste",
            "<strong>Gemini</strong>: <a href=\"https://gemini.google.com/customize/connectors\" target=\"_blank\" rel=\"noreferrer\">Settings → Connectors</a> → \"Add connector\" → paste the <em>SSE</em> URL.",
            "<strong>ChatGPT</strong>: <a href=\"https://chatgpt.com/#settings/Connectors\" target=\"_blank\" rel=\"noreferrer\">Settings → Connectors</a> → enable Developer Mode → \"Add custom connector\" → paste the <em>Streamable HTTP</em> URL.",
            "<strong>Claude</strong>: <a href=\"https://claude.ai/settings/connectors\" target=\"_blank\" rel=\"noreferrer\">Settings → Connectors</a> → \"Add custom connector\" → paste the <em>Streamable HTTP</em> URL.",
            step_other,
            "Health check",
            format!(
                "If your assistant cannot connect, open <a href=\"{base}/health\">{base}/health</a>: HTTP <code>200</code> and <code>{{\"status\":\"ok\"}}</code> mean the node is alive and the issue is in the URL or client settings."
            ),
        )
    };

    format!(
        r#"<!doctype html>
<html lang="{html_lang}">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="referrer" content="no-referrer">
<title>{title}</title>
<style>
:root {{ color-scheme: dark; }}
body {{ margin: 0; padding: 24px; font: 16px/1.5 -apple-system, Segoe UI, Roboto, sans-serif;
       background: #0f1115; color: #e7e9ee; }}
main {{ max-width: 860px; margin: 0 auto; }}
h1 {{ font-size: 24px; margin: 0 0 4px; }}
h2 {{ font-size: 17px; margin: 28px 0 8px; }}
.muted {{ color: #98a2b3; font-size: 14px; }}
.card {{ background: #171a21; border: 1px solid #262b36; border-radius: 10px; padding: 16px; margin: 12px 0; }}
code, input {{ font-family: ui-monospace, Consolas, monospace; font-size: 13px; }}
input {{ width: 100%; box-sizing: border-box; padding: 9px 10px; border-radius: 8px; border: 1px solid #2c3240;
        background: #0d1016; color: #e7e9ee; margin-top: 6px; }}
button {{ margin-top: 8px; padding: 8px 14px; border-radius: 8px; border: 1px solid #2c3240;
         background: #1f2530; color: #e7e9ee; cursor: pointer; font-size: 14px; }}
button:hover {{ background: #27303d; }}
ol, ul {{ padding-left: 22px; }}
li {{ margin: 6px 0; }}
a {{ color: #7cc4ff; }}
.warn {{ border-color: #6b4a1f; background: #241c10; }}
.tag {{ display: inline-block; font-size: 12px; padding: 2px 8px; border-radius: 999px;
       background: #1f2530; color: #98a2b3; margin-left: 8px; vertical-align: middle; }}
</style>
</head>
<body><main>
<h1>Remote Harness MCP <span class="tag">{badge}</span></h1>
<p class="muted">{intro}</p>

<div class="card warn">
<strong>{warn_title}</strong>
<div class="muted">{warn_body}</div>
</div>

<h2>{section_url}</h2>
<div class="card">
<div class="muted">{label_http}</div>
<input id="http" readonly value="{http_url}">
<button type="button" data-copy="http" onclick="copyText('http', this)">{copy_label}</button>
</div>
<div class="card">
<div class="muted">{label_sse}</div>
<input id="sse" readonly value="{sse_url}">
<button type="button" data-copy="sse" onclick="copyText('sse', this)">{copy_label}</button>
</div>

<h2>{section_where}</h2>
<ol>
<li>{step_gemini}</li>
<li>{step_chatgpt}</li>
<li>{step_claude}</li>
<li>{step_other}</li>
</ol>

<h2>{section_check}</h2>
<p class="muted">{check_body}</p>

<script>
var COPY_LABEL = "{copy_label}";
var COPIED_LABEL = "{copied_label}";
function copyText(id, btn) {{
  var field = document.getElementById(id);
  if (!field) return;
  field.select();
  field.setSelectionRange(0, field.value.length);
  if (navigator.clipboard && navigator.clipboard.writeText) {{
    navigator.clipboard.writeText(field.value).catch(function () {{
      document.execCommand('copy');
    }});
  }} else {{
    document.execCommand('copy');
  }}
  var target = btn || document.querySelector('button[data-copy="' + id + '"]');
  if (target) {{
    target.textContent = COPIED_LABEL;
    if (target._copyTimer) clearTimeout(target._copyTimer);
    target._copyTimer = setTimeout(function () {{
      target.textContent = COPY_LABEL;
    }}, 1500);
  }}
}}
</script>
</main></body></html>
"#
    )
}

/// Context passed by `server.rs` when rendering the full Web Dashboard UI.
pub struct WebAppPageContext<'a> {
    pub server_name: &'a str,
    pub version: &'a str,
    pub base_url: &'a str,
    pub lang: &'a str,
    pub authenticated: bool,
    pub token_verified: bool,
    pub two_factor_enabled: bool,
    pub no_auth: bool,
    pub auto_open_connect: bool,
}

/// Escape a string for safe embedding inside a double-quoted JavaScript string
/// literal within an inline `<script>` tag.
fn js_string_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\'' => out.push_str("\\'"),
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            other => out.push(other),
        }
    }
    out
}

/// Render the full responsive Material 3 Dark Teal Web Dashboard UI (EN & RU)
/// with the Login / 2FA Password Gate and Connect MCP Client modal popup.
pub fn render_web_app(ctx: &WebAppPageContext<'_>) -> String {
    let lang = normalize_lang(ctx.lang);
    let trimmed_base = ctx.base_url.trim().trim_end_matches('/');

    let server_name_html = html_escape(ctx.server_name);
    let version_html = html_escape(ctx.version);
    let base_url_html = html_escape(trimmed_base);

    let boot_server_name = js_string_escape(ctx.server_name);
    let boot_version = js_string_escape(ctx.version);
    let boot_base_url = js_string_escape(trimmed_base);

    let login_hidden = if ctx.authenticated { " hidden" } else { "" };
    let dash_hidden = if ctx.authenticated { "" } else { " hidden" };
    let token_row_hidden = if (ctx.token_verified && ctx.two_factor_enabled) || ctx.no_auth {
        " hidden"
    } else {
        ""
    };
    let pwd_row_hidden = if ctx.two_factor_enabled {
        ""
    } else {
        " hidden"
    };

    let (login_heading, login_subtitle, login_btn_label) =
        if ctx.token_verified && ctx.two_factor_enabled {
            if lang == "ru" {
                (
                    "Разблокировка 2FA",
                    "Токен подтверждён — введите пароль 2FA для доступа к панели устройства",
                    "Разблокировать",
                )
            } else {
                (
                    "2FA Password Unlock",
                    "Token verified — enter 2FA password to unlock device dashboard",
                    "Unlock",
                )
            }
        } else if lang == "ru" {
            (
                "Вход в панель устройства",
                "Введите токен доступа узла для управления этим компьютером.",
                "Войти",
            )
        } else {
            (
                "Sign in to Device Dashboard",
                "Enter your node access token to manage this machine.",
                "Sign in",
            )
        };

    let (connect_http_raw, connect_sse_raw) = if ctx.no_auth {
        (format!("{trimmed_base}/mcp"), format!("{trimmed_base}/sse"))
    } else if ctx.two_factor_enabled {
        (
            format!("{trimmed_base}/mcp?token=<token>:<password>"),
            format!("{trimmed_base}/sse?token=<token>:<password>"),
        )
    } else {
        (
            format!("{trimmed_base}/mcp?token=<token>"),
            format!("{trimmed_base}/sse?token=<token>"),
        )
    };
    let connect_http_html = html_escape(&connect_http_raw);
    let connect_sse_html = html_escape(&connect_sse_raw);
    let connect_2fa_hidden = if ctx.two_factor_enabled {
        ""
    } else {
        " hidden"
    };

    let two_factor_badge = if ctx.two_factor_enabled { "ON" } else { "OFF" };
    let two_factor_badge_class = if ctx.two_factor_enabled { "on" } else { "off" };

    // Replace structural/boolean placeholders first, then user-supplied values
    // last so user input can never trigger secondary placeholder expansion.
    WEB_APP_TEMPLATE
        .replace("__HTML_LANG__", lang)
        .replace("__LOGIN_HIDDEN__", login_hidden)
        .replace("__DASH_HIDDEN__", dash_hidden)
        .replace("__TOKEN_ROW_HIDDEN__", token_row_hidden)
        .replace("__PWD_ROW_HIDDEN__", pwd_row_hidden)
        .replace("__LOGIN_HEADING__", login_heading)
        .replace("__LOGIN_SUBTITLE__", login_subtitle)
        .replace("__LOGIN_BTN_LABEL__", login_btn_label)
        .replace("__TWO_FACTOR_BADGE__", two_factor_badge)
        .replace("__TWO_FACTOR_BADGE_CLASS__", two_factor_badge_class)
        .replace("__CONNECT_2FA_HIDDEN__", connect_2fa_hidden)
        .replace("__BOOT_LANG__", lang)
        .replace(
            "__BOOT_AUTHENTICATED__",
            if ctx.authenticated { "true" } else { "false" },
        )
        .replace(
            "__BOOT_TOKEN_VERIFIED__",
            if ctx.token_verified { "true" } else { "false" },
        )
        .replace(
            "__BOOT_TWO_FACTOR__",
            if ctx.two_factor_enabled {
                "true"
            } else {
                "false"
            },
        )
        .replace(
            "__BOOT_NO_AUTH__",
            if ctx.no_auth { "true" } else { "false" },
        )
        .replace(
            "__BOOT_AUTO_OPEN_CONNECT__",
            if ctx.auto_open_connect {
                "true"
            } else {
                "false"
            },
        )
        .replace("__CONNECT_HTTP_URL__", &connect_http_html)
        .replace("__CONNECT_SSE_URL__", &connect_sse_html)
        .replace("__SERVER_NAME_HTML__", &server_name_html)
        .replace("__VERSION_HTML__", &version_html)
        .replace("__BASE_URL_HTML__", &base_url_html)
        .replace("__BOOT_SERVER_NAME__", &boot_server_name)
        .replace("__BOOT_VERSION__", &boot_version)
        .replace("__BOOT_BASE_URL__", &boot_base_url)
}

const WEB_APP_TEMPLATE: &str = r##"<!doctype html>
<html lang="__HTML_LANG__">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="referrer" content="no-referrer">
<title>__SERVER_NAME_HTML__ — Remote Harness MCP</title>
<style>
  :root {
    color-scheme: dark;
    --bg: #0E1414;
    --surface: #141C1C;
    --surface-variant: #1E2929;
    --surface-elevated: #233030;
    --primary: #80CBC4;
    --on-primary: #003733;
    --primary-container: #00504A;
    --on-primary-container: #A7F3EB;
    --secondary: #B1CCC8;
    --text: #E2ECEA;
    --text-muted: #8FA8A4;
    --error: #FFB4AB;
    --error-container: #6E1A18;
    --on-error-container: #FFDAD6;
    --online: #22C55E;
    --warn: #F59E0B;
    --offline: #647474;
    --border: rgba(128, 203, 196, 0.14);
    --border-strong: rgba(128, 203, 196, 0.28);
    --radius-lg: 20px;
    --radius-md: 16px;
    --radius-sm: 12px;
    --font-sans: "Segoe UI Variable", "Segoe UI", system-ui, -apple-system, Roboto, sans-serif;
    --font-mono: "Cascadia Code", "JetBrains Mono", ui-monospace, Consolas, monospace;
  }

  * { box-sizing: border-box; margin: 0; padding: 0; }

  html, body {
    min-height: 100%;
    background: var(--bg);
    color: var(--text);
    font-family: var(--font-sans);
    font-size: 14px;
    line-height: 1.45;
    -webkit-font-smoothing: antialiased;
  }

  .hidden { display: none !important; }

  a { color: var(--primary); text-decoration: none; }
  a:hover { text-decoration: underline; }

  /* Login / 2FA Gate */
  .gate-wrap {
    min-height: 100vh;
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 20px;
    background:
      radial-gradient(circle at 20% 15%, rgba(0, 80, 74, 0.28), transparent 45%),
      radial-gradient(circle at 80% 85%, rgba(128, 203, 196, 0.10), transparent 50%),
      var(--bg);
  }

  .gate-card {
    width: 100%;
    max-width: 440px;
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: var(--radius-lg);
    padding: 26px;
    box-shadow: 0 20px 48px rgba(0, 0, 0, 0.45);
  }

  .gate-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    margin-bottom: 18px;
  }

  .gate-brand {
    display: flex;
    align-items: center;
    gap: 10px;
    min-width: 0;
  }

  .gate-logo {
    width: 34px;
    height: 34px;
    border-radius: 10px;
    background: var(--primary-container);
    color: var(--on-primary-container);
    display: inline-flex;
    align-items: center;
    justify-content: center;
    font-weight: 700;
    font-size: 13px;
    letter-spacing: 0.03em;
    flex-shrink: 0;
  }

  .gate-title { font-size: 19px; font-weight: 650; margin-bottom: 6px; }
  .gate-sub { color: var(--text-muted); font-size: 13.5px; margin-bottom: 18px; }

  /* App Shell */
  .app {
    display: flex;
    flex-direction: column;
    min-height: 100vh;
  }

  .topbar {
    position: sticky;
    top: 0;
    z-index: 30;
    display: flex;
    align-items: center;
    justify-content: space-between;
    flex-wrap: wrap;
    gap: 10px;
    padding: 10px 18px;
    background: rgba(20, 28, 28, 0.94);
    backdrop-filter: blur(10px);
    border-bottom: 1px solid var(--border);
  }

  .topbar-left, .topbar-right {
    display: flex;
    align-items: center;
    gap: 10px;
    flex-wrap: wrap;
  }

  .brand {
    display: flex;
    align-items: center;
    gap: 9px;
  }

  .status-dot {
    width: 10px;
    height: 10px;
    border-radius: 999px;
    background: var(--offline);
    flex-shrink: 0;
    transition: background 0.2s ease, box-shadow 0.2s ease;
  }
  .status-dot.online {
    background: var(--online);
    box-shadow: 0 0 0 3px rgba(34, 197, 94, 0.18);
  }
  .status-dot.paused {
    background: var(--warn);
    box-shadow: 0 0 0 3px rgba(245, 158, 11, 0.18);
  }

  .brand-title {
    font-size: 15px;
    font-weight: 650;
    letter-spacing: -0.01em;
    max-width: 220px;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .version-pill {
    font-family: var(--font-mono);
    font-size: 11.5px;
    padding: 2px 8px;
    border-radius: 999px;
    background: var(--surface-variant);
    color: var(--text-muted);
    border: 1px solid var(--border);
  }

  /* Navigation Tabs */
  .nav-tabs {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    padding: 3px;
    border-radius: 999px;
    background: var(--surface-variant);
    border: 1px solid var(--border);
  }

  .nav-tab {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    border: none;
    background: transparent;
    color: var(--text-muted);
    font-family: var(--font-sans);
    font-size: 13px;
    font-weight: 550;
    padding: 6px 13px;
    border-radius: 999px;
    cursor: pointer;
    transition: background 0.15s ease, color 0.15s ease;
  }
  .nav-tab:hover { color: var(--text); }
  .nav-tab.active {
    background: var(--primary-container);
    color: var(--on-primary-container);
  }

  .tab-badge {
    font-family: var(--font-mono);
    font-size: 10.5px;
    font-weight: 700;
    padding: 1px 6px;
    border-radius: 999px;
    background: rgba(14, 20, 20, 0.55);
    color: var(--text-muted);
  }
  .tab-badge.on {
    background: rgba(34, 197, 94, 0.18);
    color: #86EFAC;
  }

  /* Language Toggle */
  .lang-seg {
    display: inline-flex;
    background: var(--surface-variant);
    border: 1px solid var(--border);
    border-radius: 999px;
    padding: 2px;
  }
  .lang-btn {
    border: none;
    background: transparent;
    color: var(--text-muted);
    font-size: 11.5px;
    font-weight: 650;
    padding: 4px 9px;
    border-radius: 999px;
    cursor: pointer;
  }
  .lang-btn.active {
    background: var(--primary);
    color: var(--on-primary);
  }

  /* Main Container */
  .main {
    width: 100%;
    max-width: 1080px;
    margin: 0 auto;
    padding: 18px 18px 40px;
    flex: 1;
  }

  .grid-2 {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 14px;
  }

  .stack {
    display: flex;
    flex-direction: column;
    gap: 14px;
  }

  .card {
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    padding: 18px;
  }

  .card-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    margin-bottom: 12px;
    flex-wrap: wrap;
  }

  .card-title {
    font-size: 15px;
    font-weight: 650;
    letter-spacing: -0.01em;
  }

  .card-sub {
    color: var(--text-muted);
    font-size: 12.5px;
    margin-top: 2px;
  }

  /* Hero Metrics */
  .hero-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 16px;
    flex-wrap: wrap;
  }

  .hero-metrics {
    display: flex;
    align-items: center;
    gap: 18px;
    flex-wrap: wrap;
    margin-top: 12px;
  }

  .metric {
    background: var(--surface-variant);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    padding: 10px 14px;
    min-width: 132px;
  }
  .metric-label { font-size: 11.5px; color: var(--text-muted); }
  .metric-val {
    font-family: var(--font-mono);
    font-size: 19px;
    font-weight: 700;
    color: var(--text);
    margin-top: 2px;
  }

  /* Status Pills */
  .pill {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    font-family: var(--font-mono);
    font-size: 11.5px;
    font-weight: 700;
    padding: 3px 10px;
    border-radius: 999px;
    letter-spacing: 0.03em;
  }
  .pill.online, .pill.on, .pill.succeeded {
    background: rgba(34, 197, 94, 0.16);
    color: #86EFAC;
    border: 1px solid rgba(34, 197, 94, 0.32);
  }
  .pill.paused, .pill.running, .pill.warn {
    background: rgba(245, 158, 11, 0.16);
    color: #FCD34D;
    border: 1px solid rgba(245, 158, 11, 0.34);
  }
  .pill.off, .pill.neutral, .pill.cancelled {
    background: var(--surface-variant);
    color: var(--text-muted);
    border: 1px solid var(--border);
  }
  .pill.failed, .pill.timed_out, .pill.error {
    background: rgba(110, 26, 24, 0.55);
    color: var(--on-error-container);
    border: 1px solid rgba(255, 180, 171, 0.35);
  }

  /* Buttons */
  .btn {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 7px;
    border-radius: 999px;
    border: 1px solid var(--border-strong);
    background: var(--surface-variant);
    color: var(--text);
    font-family: var(--font-sans);
    font-size: 13px;
    font-weight: 600;
    padding: 8px 15px;
    cursor: pointer;
    transition: background 0.15s ease, border-color 0.15s ease, opacity 0.15s ease;
    white-space: nowrap;
  }
  .btn:hover:not(:disabled) { background: var(--surface-elevated); }
  .btn:disabled { opacity: 0.52; cursor: not-allowed; }

  .btn-primary {
    background: var(--primary);
    color: var(--on-primary);
    border-color: transparent;
  }
  .btn-primary:hover:not(:disabled) { background: #96D7D1; }

  .btn-tonal {
    background: var(--primary-container);
    color: var(--on-primary-container);
    border-color: rgba(128, 203, 196, 0.32);
  }
  .btn-tonal:hover:not(:disabled) { background: #00665F; }

  .btn-danger {
    background: var(--error-container);
    color: var(--on-error-container);
    border-color: rgba(255, 180, 171, 0.32);
  }
  .btn-danger:hover:not(:disabled) { background: #84201E; }

  .btn-sm { padding: 5px 11px; font-size: 12px; }
  .btn-block { width: 100%; }

  /* Form Controls */
  .field { margin-bottom: 13px; }
  .field-label {
    display: block;
    font-size: 12.5px;
    font-weight: 600;
    color: var(--secondary);
    margin-bottom: 6px;
  }

  .input, .select-input {
    width: 100%;
    padding: 9px 12px;
    border-radius: var(--radius-sm);
    border: 1px solid var(--border-strong);
    background: var(--surface-variant);
    color: var(--text);
    font-family: var(--font-sans);
    font-size: 13.5px;
    outline: none;
    color-scheme: dark;
  }
  .input:focus, .select-input:focus {
    border-color: var(--primary);
    box-shadow: 0 0 0 2px rgba(128, 203, 196, 0.22);
  }
  .input-mono { font-family: var(--font-mono); font-size: 12.5px; }

  .select-input {
    appearance: none;
    -webkit-appearance: none;
    background-image: url("data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='12' height='12' viewBox='0 0 12 12'%3E%3Cpath fill='%238FA8A4' d='M2.5 4.25L6 7.75l3.5-3.5'/%3E%3C/svg%3E");
    background-repeat: no-repeat;
    background-position: right 10px center;
    padding-right: 30px;
    cursor: pointer;
  }
  .select-input option {
    background: #141C1C;
    color: #E2ECEA;
  }

  .input-row {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .input-row .input { flex: 1; min-width: 0; }

  /* Segmented Control */
  .seg-group {
    display: inline-flex;
    background: var(--surface-variant);
    border: 1px solid var(--border);
    border-radius: 999px;
    padding: 3px;
    gap: 3px;
  }
  .seg-btn {
    border: none;
    background: transparent;
    color: var(--text-muted);
    font-family: var(--font-sans);
    font-size: 12.5px;
    font-weight: 600;
    padding: 6px 13px;
    border-radius: 999px;
    cursor: pointer;
  }
  .seg-btn.active {
    background: var(--primary-container);
    color: var(--on-primary-container);
  }

  /* Toggle Row & Material Switch */
  .control-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 11px 0;
    border-top: 1px solid var(--border);
  }
  .control-row:first-of-type { border-top: none; padding-top: 4px; }
  .control-row-title { font-size: 13.5px; font-weight: 600; }
  .control-row-sub { font-size: 12px; color: var(--text-muted); margin-top: 2px; }

  .switch {
    position: relative;
    display: inline-block;
    width: 44px;
    height: 24px;
    flex-shrink: 0;
  }
  .switch input { opacity: 0; width: 0; height: 0; }
  .slider {
    position: absolute;
    inset: 0;
    cursor: pointer;
    background: var(--surface-elevated);
    border: 1px solid var(--border-strong);
    border-radius: 999px;
    transition: background 0.18s ease, border-color 0.18s ease;
  }
  .slider::before {
    content: "";
    position: absolute;
    width: 16px;
    height: 16px;
    left: 3px;
    top: 3px;
    border-radius: 999px;
    background: var(--text-muted);
    transition: transform 0.18s ease, background 0.18s ease;
  }
  .switch input:checked + .slider {
    background: var(--primary-container);
    border-color: var(--primary);
  }
  .switch input:checked + .slider::before {
    transform: translateX(20px);
    background: var(--primary);
  }

  /* Alerts & Banners */
  .banner {
    border-radius: var(--radius-sm);
    padding: 10px 13px;
    font-size: 13px;
    margin-bottom: 12px;
    border: 1px solid var(--border);
    background: var(--surface-variant);
  }
  .banner-error {
    background: rgba(110, 26, 24, 0.45);
    border-color: rgba(255, 180, 171, 0.4);
    color: var(--on-error-container);
  }
  .banner-warn {
    background: rgba(245, 158, 11, 0.12);
    border-color: rgba(245, 158, 11, 0.36);
    color: #FDE68A;
  }
  .banner-ok {
    background: rgba(34, 197, 94, 0.12);
    border-color: rgba(34, 197, 94, 0.32);
    color: #BBF7D0;
  }

  /* Harnesses, Runs & Logs Lists */
  .item-card {
    background: var(--surface-variant);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    padding: 13px 14px;
  }

  .item-top {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    flex-wrap: wrap;
  }

  .item-meta {
    display: flex;
    align-items: center;
    gap: 7px;
    flex-wrap: wrap;
    margin-top: 6px;
  }

  .chip {
    display: inline-flex;
    align-items: center;
    font-family: var(--font-mono);
    font-size: 11px;
    padding: 2px 7px;
    border-radius: 6px;
    background: rgba(14, 20, 20, 0.6);
    color: var(--secondary);
    border: 1px solid var(--border);
  }

  .harness-controls {
    display: grid;
    grid-template-columns: 160px minmax(0, 1fr);
    gap: 10px;
    margin-top: 10px;
  }

  .expand-btn {
    border: none;
    background: transparent;
    color: var(--primary);
    font-size: 12px;
    font-weight: 600;
    cursor: pointer;
    padding: 4px 0;
  }
  .expand-btn:hover { text-decoration: underline; }

  .code-block {
    margin-top: 8px;
    padding: 10px 12px;
    border-radius: 10px;
    background: #0B1010;
    border: 1px solid var(--border);
    font-family: var(--font-mono);
    font-size: 12px;
    line-height: 1.45;
    color: var(--text);
    white-space: pre-wrap;
    word-break: break-word;
    overflow-x: auto;
    max-height: 320px;
  }

  .empty-state {
    text-align: center;
    padding: 26px 14px;
    color: var(--text-muted);
    font-size: 13px;
  }

  /* Modal Popup */
  .modal-backdrop {
    position: fixed;
    inset: 0;
    z-index: 60;
    background: rgba(5, 9, 9, 0.76);
    backdrop-filter: blur(4px);
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 18px;
  }

  .modal {
    width: 100%;
    max-width: 720px;
    max-height: 90vh;
    overflow-y: auto;
    background: var(--surface);
    border: 1px solid var(--border-strong);
    border-radius: var(--radius-lg);
    padding: 22px;
    box-shadow: 0 24px 64px rgba(0, 0, 0, 0.6);
  }

  .modal-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    margin-bottom: 14px;
  }

  .modal-close {
    width: 34px;
    height: 34px;
    border-radius: 999px;
    border: 1px solid var(--border);
    background: var(--surface-variant);
    color: var(--text);
    font-size: 18px;
    line-height: 1;
    cursor: pointer;
  }
  .modal-close:hover { background: var(--surface-elevated); }

  .client-tabs {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    margin-bottom: 14px;
  }

  .client-tab {
    border: 1px solid var(--border);
    background: var(--surface-variant);
    color: var(--text-muted);
    border-radius: 999px;
    padding: 6px 13px;
    font-size: 12.5px;
    font-weight: 600;
    cursor: pointer;
  }
  .client-tab.active {
    background: var(--primary-container);
    color: var(--on-primary-container);
    border-color: var(--primary);
  }

  .copy-box {
    background: var(--surface-variant);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    padding: 12px;
    margin-bottom: 12px;
  }
  .copy-box-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    margin-bottom: 6px;
  }
  .copy-box-label { font-size: 12px; font-weight: 600; color: var(--secondary); }

  .steps { padding-left: 20px; margin: 10px 0 12px; }
  .steps li { margin: 6px 0; color: var(--text); font-size: 13px; }

  /* Toast */
  .toast {
    position: fixed;
    right: 18px;
    bottom: 18px;
    z-index: 80;
    background: var(--surface-elevated);
    border: 1px solid var(--border-strong);
    color: var(--text);
    padding: 10px 15px;
    border-radius: var(--radius-sm);
    font-size: 13px;
    box-shadow: 0 12px 32px rgba(0, 0, 0, 0.45);
  }

  @media (max-width: 760px) {
    .grid-2 { grid-template-columns: 1fr; }
    .harness-controls { grid-template-columns: 1fr; }
    .topbar { padding: 10px 12px; }
    .main { padding: 14px 12px 32px; }
    .modal { padding: 16px; }
    .brand-title { max-width: 150px; }
  }
</style>
</head>
<body>

<!-- Login / 2FA Password Gate -->
<div id="loginView" class="gate-wrap__LOGIN_HIDDEN__">
  <div class="gate-card">
    <div class="gate-head">
      <div class="gate-brand">
        <span class="gate-logo">RHM</span>
        <div style="min-width:0;">
          <div class="brand-title" id="gateServerName">__SERVER_NAME_HTML__</div>
          <span class="version-pill">v__VERSION_HTML__</span>
        </div>
      </div>
      <div class="lang-seg" role="group" aria-label="Language">
        <button type="button" class="lang-btn" data-lang="en" onclick="setLang('en')">EN</button>
        <button type="button" class="lang-btn" data-lang="ru" onclick="setLang('ru')">RU</button>
      </div>
    </div>

    <h1 class="gate-title" id="loginHeading">__LOGIN_HEADING__</h1>
    <p class="gate-sub" id="loginSubtitle">__LOGIN_SUBTITLE__</p>

    <div id="loginError" class="banner banner-error hidden"></div>

    <form id="loginForm" onsubmit="submitLogin(event)">
      <div id="loginTokenRow" class="field__TOKEN_ROW_HIDDEN__">
        <label class="field-label" for="loginToken" data-i18n="labelToken">Access Token</label>
        <input id="loginToken" class="input input-mono" type="password" autocomplete="off" placeholder="rhm_...">
      </div>

      <div id="loginPasswordRow" class="field__PWD_ROW_HIDDEN__">
        <label class="field-label" for="loginPassword" data-i18n="label2faPassword">2FA Password</label>
        <input id="loginPassword" class="input" type="password" autocomplete="current-password" placeholder="••••••••">
      </div>

      <button id="loginSubmitBtn" type="submit" class="btn btn-primary btn-block">__LOGIN_BTN_LABEL__</button>
    </form>
  </div>
</div>

<!-- Authenticated Device Dashboard -->
<div id="dashboardView" class="app__DASH_HIDDEN__">
  <header class="topbar">
    <div class="topbar-left">
      <div class="brand">
        <span id="topStatusDot" class="status-dot online"></span>
        <span id="brandName" class="brand-title">__SERVER_NAME_HTML__</span>
        <span id="versionBadge" class="version-pill">v__VERSION_HTML__</span>
      </div>

      <nav class="nav-tabs" role="tablist">
        <button type="button" class="nav-tab active" data-tab="node" onclick="switchTab('node')" data-i18n="tabNode">Node</button>
        <button type="button" class="nav-tab" data-tab="orchestrator" onclick="switchTab('orchestrator')">
          <span data-i18n="tabOrchestrator">Orchestrator</span>
          <span id="orchTabBadge" class="tab-badge">OFF</span>
        </button>
        <button type="button" class="nav-tab" data-tab="logs" onclick="switchTab('logs')" data-i18n="tabLogs">Logs</button>
      </nav>
    </div>

    <div class="topbar-right">
      <button type="button" id="btnOpenConnect" class="btn btn-tonal" onclick="openConnectModal()" data-i18n="btnConnect">Connect</button>
      <div class="lang-seg" role="group" aria-label="Language">
        <button type="button" class="lang-btn" data-lang="en" onclick="setLang('en')">EN</button>
        <button type="button" class="lang-btn" data-lang="ru" onclick="setLang('ru')">RU</button>
      </div>
      <button type="button" id="btnLogout" class="btn btn-sm" onclick="doLogout()" data-i18n="btnLogout">Logout</button>
    </div>
  </header>

  <main class="main">
    <!-- Tab 1: Node -->
    <section id="tab-node" class="stack">
      <div class="card">
        <div class="hero-row">
          <div>
            <div style="display:flex;align-items:center;gap:10px;flex-wrap:wrap;">
              <span id="nodeStatusPill" class="pill online">ONLINE</span>
              <span id="heroServerName" class="card-title">__SERVER_NAME_HTML__</span>
            </div>
            <div class="card-sub" id="heroBaseUrl">__BASE_URL_HTML__</div>
          </div>
          <button type="button" id="btnPauseResume" class="btn" onclick="togglePauseResume()" data-i18n="btnPause">Pause</button>
        </div>

        <div class="hero-metrics">
          <div class="metric">
            <div class="metric-label" data-i18n="metricSessions">Active SSE sessions</div>
            <div class="metric-val" id="metricSessions">0</div>
          </div>
          <div class="metric">
            <div class="metric-label" data-i18n="metricCalls">Tool calls today</div>
            <div class="metric-val" id="metricCalls">0</div>
          </div>
        </div>
      </div>

      <div class="grid-2">
        <!-- Access & Security Card -->
        <div class="card">
          <div class="card-head">
            <div>
              <div class="card-title" data-i18n="cardAccessTitle">Access &amp; Security</div>
              <div class="card-sub" data-i18n="cardAccessSub">Live execution policy for connected MCP clients</div>
            </div>
          </div>

          <div class="control-row">
            <div>
              <div class="control-row-title" data-i18n="labelAccessMode">Access mode</div>
              <div class="control-row-sub" data-i18n="subAccessMode">Restrict tools to read-only or allow writes</div>
            </div>
            <div class="seg-group" role="group">
              <button type="button" id="btnModeRo" class="seg-btn" onclick="setAccessMode('read_only')" data-i18n="modeReadOnly">Read-only</button>
              <button type="button" id="btnModeFull" class="seg-btn active" onclick="setAccessMode('full')" data-i18n="modeFull">Full access</button>
            </div>
          </div>

          <div class="control-row" style="display:block;">
            <label class="control-row-title" for="wsInput" style="display:block;margin-bottom:6px;" data-i18n="labelWorkspace">Workspace</label>
            <div class="input-row">
              <input id="wsInput" class="input input-mono" type="text" placeholder="/path/to/workspace">
              <button type="button" class="btn btn-tonal" onclick="setWorkspace()" data-i18n="btnSet">Set</button>
            </div>
          </div>

          <div class="control-row">
            <div>
              <div class="control-row-title" data-i18n="labelRemoteControl">Remote control</div>
              <div class="control-row-sub" data-i18n="subRemoteControl">Allow remote clients to change node switches</div>
            </div>
            <label class="switch">
              <input id="chkRemoteControl" type="checkbox" onchange="toggleRemoteControl(this.checked)">
              <span class="slider"></span>
            </label>
          </div>
        </div>

        <!-- 2FA Password Protection Card -->
        <div class="card">
          <div class="card-head">
            <div>
              <div class="card-title" data-i18n="card2faTitle">2FA Password Protection</div>
              <div class="card-sub" data-i18n="card2faSub">Require a second-factor password in addition to the node token</div>
            </div>
            <span id="twoFactorPill" class="pill __TWO_FACTOR_BADGE_CLASS__">__TWO_FACTOR_BADGE__</span>
          </div>

          <div id="twoFactorMsg" class="banner hidden"></div>

          <div class="field">
            <label class="field-label" for="twoFaNewPwd" data-i18n="labelNew2faPwd">New 2FA password</label>
            <input id="twoFaNewPwd" class="input" type="password" autocomplete="new-password" placeholder="••••••••">
          </div>
          <div class="field">
            <label class="field-label" for="twoFaConfirmPwd" data-i18n="labelConfirm2faPwd">Confirm password</label>
            <input id="twoFaConfirmPwd" class="input" type="password" autocomplete="new-password" placeholder="••••••••">
          </div>

          <div style="display:flex;gap:8px;flex-wrap:wrap;">
            <button type="button" id="btnSet2fa" class="btn btn-primary" onclick="saveTwoFactor()" data-i18n="btnSet2fa">Set 2FA Password</button>
            <button type="button" id="btnClear2fa" class="btn btn-danger__PWD_ROW_HIDDEN__" onclick="clearTwoFactor()" data-i18n="btnDisable2fa">Disable 2FA</button>
          </div>
        </div>
      </div>
    </section>

    <!-- Tab 2: Orchestrator -->
    <section id="tab-orchestrator" class="stack hidden">
      <div class="card">
        <div class="card-head">
          <div>
            <div style="display:flex;align-items:center;gap:10px;">
              <span id="orchStatusPill" class="pill off">OFF</span>
              <span class="card-title" data-i18n="orchTitle">Orchestrator Mode</span>
            </div>
            <div class="card-sub" data-i18n="orchSub">Dispatch parallel coding &amp; reasoning subagents across local CLI harnesses</div>
          </div>
          <div style="display:flex;align-items:center;gap:12px;flex-wrap:wrap;">
            <button type="button" id="btnScanMachine" class="btn btn-tonal" onclick="scanHarnesses()" data-i18n="btnScanMachine">Scan Machine</button>
            <label class="switch" title="Orchestrator Mode">
              <input id="chkOrchEnabled" type="checkbox" onchange="toggleOrchEnabled(this.checked)">
              <span class="slider"></span>
            </label>
          </div>
        </div>

        <div class="control-row">
          <div>
            <div class="control-row-title" data-i18n="labelMaxParallel">Max Parallel Runs</div>
            <div class="control-row-sub" data-i18n="subMaxParallel">Concurrent subagent runs allowed (1–8)</div>
          </div>
          <select id="selMaxParallel" class="select-input input-mono" style="width:auto;min-width:78px;" onchange="setMaxParallel(this.value)">
            <option value="1">1</option>
            <option value="2">2</option>
            <option value="3">3</option>
            <option value="4">4</option>
            <option value="5">5</option>
            <option value="6">6</option>
            <option value="7">7</option>
            <option value="8">8</option>
          </select>
        </div>
      </div>

      <div class="card">
        <div class="card-head">
          <div>
            <div class="card-title" data-i18n="orchHarnessesTitle">CLI Harnesses</div>
            <div class="card-sub" id="harnessesSummary">0 detected</div>
          </div>
          <label style="display:inline-flex;align-items:center;gap:8px;font-size:12.5px;color:var(--text-muted);cursor:pointer;">
            <input id="chkShowUndetected" type="checkbox" onchange="toggleShowUndetected(this.checked)">
            <span data-i18n="labelShowUndetected">Show undetected</span>
          </label>
        </div>
        <div id="harnessesList" class="stack"></div>
      </div>

      <div class="card">
        <div class="card-head">
          <div>
            <div class="card-title" data-i18n="orchRunsTitle">Live Subagent Runs</div>
            <div class="card-sub" data-i18n="orchRunsSub">Recent delegated subagent executions and captured output</div>
          </div>
        </div>
        <div id="runsList" class="stack"></div>
      </div>
    </section>

    <!-- Tab 3: Logs -->
    <section id="tab-logs" class="stack hidden">
      <div class="card">
        <div class="card-head">
          <div>
            <div class="card-title" data-i18n="logsTitle">Recent MCP Tool Calls</div>
            <div class="card-sub" data-i18n="logsSub">Live audit trail of tool invocations on this node</div>
          </div>
        </div>
        <div id="logsList" class="stack"></div>
      </div>
    </section>
  </main>
</div>

<!-- Connect MCP Client Modal Popup -->
<div id="connectModal" class="modal-backdrop hidden" onclick="onModalBackdropClick(event)" role="dialog" aria-modal="true" aria-labelledby="connectModalTitle">
  <div class="modal" onclick="event.stopPropagation()">
    <div class="modal-head">
      <div>
        <h2 id="connectModalTitle" class="card-title" style="font-size:17px;" data-i18n="connectModalTitle">Connect MCP Client</h2>
        <div class="card-sub" data-i18n="connectModalSub">Copy the endpoint URL or JSON config into your AI assistant</div>
      </div>
      <button type="button" class="modal-close" onclick="closeConnectModal()" aria-label="Close">&times;</button>
    </div>

    <div id="connect2faNotice" class="banner banner-warn__CONNECT_2FA_HIDDEN__">
      <strong data-i18n="connect2faTitle">2FA Password Protection is active</strong>
      <div id="connect2faBody" style="margin-top:4px;font-size:12.5px;" data-i18n="connect2faBody">
        Use <code>&lt;token&gt;:&lt;password&gt;</code> in the URL/Bearer token or send the <code>X-RHM-Password</code> header.
      </div>
    </div>

    <div class="client-tabs" role="tablist">
      <button type="button" class="client-tab active" data-client="gemini" onclick="switchConnectClient('gemini')">Gemini</button>
      <button type="button" class="client-tab" data-client="claude" onclick="switchConnectClient('claude')">Claude Desktop</button>
      <button type="button" class="client-tab" data-client="cursor" onclick="switchConnectClient('cursor')">Cursor</button>
      <button type="button" class="client-tab" data-client="raw" onclick="switchConnectClient('raw')" data-i18n="tabRawJson">Raw JSON &amp; URL</button>
    </div>

    <!-- Gemini Panel -->
    <div id="connect-panel-gemini" class="connect-panel">
      <ol class="steps" id="stepsGemini"></ol>
      <div class="copy-box">
        <div class="copy-box-head">
          <span class="copy-box-label" data-i18n="labelSseUrl">SSE Endpoint URL (Gemini)</span>
          <button type="button" class="btn btn-sm btn-tonal" onclick="copyById('connectGeminiUrl', this)" data-i18n="btnCopy">Copy</button>
        </div>
        <input id="connectGeminiUrl" class="input input-mono" readonly value="__CONNECT_SSE_URL__">
      </div>
    </div>

    <!-- Claude Desktop Panel -->
    <div id="connect-panel-claude" class="connect-panel hidden">
      <ol class="steps" id="stepsClaude"></ol>
      <div class="copy-box">
        <div class="copy-box-head">
          <span class="copy-box-label" data-i18n="labelHttpUrl">Streamable HTTP URL (Claude Web / Connectors)</span>
          <button type="button" class="btn btn-sm btn-tonal" onclick="copyById('connectClaudeUrl', this)" data-i18n="btnCopy">Copy</button>
        </div>
        <input id="connectClaudeUrl" class="input input-mono" readonly value="__CONNECT_HTTP_URL__">
      </div>
      <div class="copy-box">
        <div class="copy-box-head">
          <span class="copy-box-label">claude_desktop_config.json</span>
          <button type="button" class="btn btn-sm btn-tonal" onclick="copyById('connectClaudeJson', this)" data-i18n="btnCopy">Copy</button>
        </div>
        <pre id="connectClaudeJson" class="code-block"></pre>
      </div>
    </div>

    <!-- Cursor Panel -->
    <div id="connect-panel-cursor" class="connect-panel hidden">
      <ol class="steps" id="stepsCursor"></ol>
      <div class="copy-box">
        <div class="copy-box-head">
          <span class="copy-box-label">.cursor/mcp.json</span>
          <button type="button" class="btn btn-sm btn-tonal" onclick="copyById('connectCursorJson', this)" data-i18n="btnCopy">Copy</button>
        </div>
        <pre id="connectCursorJson" class="code-block"></pre>
      </div>
    </div>

    <!-- Raw JSON & URL Panel -->
    <div id="connect-panel-raw" class="connect-panel hidden">
      <div class="copy-box">
        <div class="copy-box-head">
          <span class="copy-box-label">Streamable HTTP URL</span>
          <button type="button" class="btn btn-sm btn-tonal" onclick="copyById('connectRawHttp', this)" data-i18n="btnCopy">Copy</button>
        </div>
        <input id="connectRawHttp" class="input input-mono" readonly value="__CONNECT_HTTP_URL__">
      </div>
      <div class="copy-box">
        <div class="copy-box-head">
          <span class="copy-box-label">SSE URL</span>
          <button type="button" class="btn btn-sm btn-tonal" onclick="copyById('connectRawSse', this)" data-i18n="btnCopy">Copy</button>
        </div>
        <input id="connectRawSse" class="input input-mono" readonly value="__CONNECT_SSE_URL__">
      </div>
      <div class="copy-box">
        <div class="copy-box-head">
          <span class="copy-box-label" data-i18n="labelRawJson">Raw MCP Client JSON</span>
          <button type="button" class="btn btn-sm btn-tonal" onclick="copyById('connectRawJson', this)" data-i18n="btnCopy">Copy</button>
        </div>
        <pre id="connectRawJson" class="code-block"></pre>
      </div>
    </div>
  </div>
</div>

<div id="toast" class="toast hidden"></div>

<script>
(function () {
  const BOOT = {
    serverName: "__BOOT_SERVER_NAME__",
    version: "__BOOT_VERSION__",
    baseUrl: "__BOOT_BASE_URL__",
    lang: "__BOOT_LANG__",
    authenticated: __BOOT_AUTHENTICATED__,
    tokenVerified: __BOOT_TOKEN_VERIFIED__,
    twoFactorEnabled: __BOOT_TWO_FACTOR__,
    noAuth: __BOOT_NO_AUTH__,
    autoOpenConnect: __BOOT_AUTO_OPEN_CONNECT__
  };

  const I18N = {
    en: {
      tabNode: "Node",
      tabOrchestrator: "Orchestrator",
      tabLogs: "Logs",
      btnConnect: "Connect",
      btnLogout: "Logout",
      btnPause: "Pause",
      btnResume: "Resume",
      btnSet: "Set",
      btnCopy: "Copy",
      btnCopied: "Copied!",
      btnScanMachine: "Scan Machine",
      btnScanning: "Scanning…",
      btnSet2fa: "Set 2FA Password",
      btnUpdate2fa: "Update 2FA Password",
      btnDisable2fa: "Disable 2FA",
      labelToken: "Access Token",
      label2faPassword: "2FA Password",
      labelAccessMode: "Access mode",
      subAccessMode: "Restrict tools to read-only or allow writes",
      modeReadOnly: "Read-only",
      modeFull: "Full access",
      labelWorkspace: "Workspace",
      labelRemoteControl: "Remote control",
      subRemoteControl: "Allow remote clients to change node switches",
      metricSessions: "Active SSE sessions",
      metricCalls: "Tool calls today",
      cardAccessTitle: "Access & Security",
      cardAccessSub: "Live execution policy for connected MCP clients",
      card2faTitle: "2FA Password Protection",
      card2faSub: "Require a second-factor password in addition to the node token",
      labelNew2faPwd: "New 2FA password",
      labelConfirm2faPwd: "Confirm password",
      orchTitle: "Orchestrator Mode",
      orchSub: "Dispatch parallel coding & reasoning subagents across local CLI harnesses",
      labelMaxParallel: "Max Parallel Runs",
      subMaxParallel: "Concurrent subagent runs allowed (1–8)",
      orchHarnessesTitle: "CLI Harnesses",
      labelShowUndetected: "Show undetected",
      orchRunsTitle: "Live Subagent Runs",
      orchRunsSub: "Recent delegated subagent executions and captured output",
      logsTitle: "Recent MCP Tool Calls",
      logsSub: "Live audit trail of tool invocations on this node",
      connectModalTitle: "Connect MCP Client",
      connectModalSub: "Copy the endpoint URL or JSON config into your AI assistant",
      connect2faTitle: "2FA Password Protection is active",
      connect2faBody: "Use <code>&lt;token&gt;:&lt;password&gt;</code> in the URL/Bearer token or send the <code>X-RHM-Password</code> header.",
      tabRawJson: "Raw JSON & URL",
      labelSseUrl: "SSE Endpoint URL (Gemini)",
      labelHttpUrl: "Streamable HTTP URL (Claude Web / Connectors)",
      labelRawJson: "Raw MCP Client JSON",
      loginHeadingDefault: "Sign in to Device Dashboard",
      loginSubDefault: "Enter your node access token to manage this machine.",
      loginBtnDefault: "Sign in",
      loginHeading2fa: "2FA Password Unlock",
      loginSub2fa: "Token verified — enter 2FA password to unlock device dashboard",
      loginBtn2fa: "Unlock",
      errRateLimit: "Too many login attempts (429). Please wait and try again.",
      errLoginFailed: "Authentication failed. Check your credentials.",
      errPwdEmpty: "Enter a non-empty 2FA password.",
      errPwdMismatch: "Passwords do not match.",
      msg2faSaved: "2FA password enabled.",
      msg2faCleared: "2FA password disabled.",
      msgWorkspaceUpdated: "Workspace updated.",
      msgScanComplete: "Machine scan complete.",
      emptyHarnesses: "No detected CLI harnesses. Click Scan Machine or enable Show undetected.",
      emptyRuns: "No subagent runs yet.",
      emptyLogs: "No tool calls recorded yet.",
      roleLabel: "Role",
      modelLabel: "Default model",
      modelAuto: "Auto (harness default)",
      modelsCount: "models",
      detected: "detected",
      notDetected: "not detected",
      showOutput: "Show output",
      hideOutput: "Hide output",
      showDetails: "Show details",
      hideDetails: "Hide details",
      argsLabel: "Arguments",
      resultLabel: "Result",
      statusOnline: "ONLINE",
      statusPaused: "PAUSED",
      stepsGemini: [
        'Open <a href="https://gemini.google.com/customize/connectors" target="_blank" rel="noreferrer">Gemini Settings → Connectors</a>.',
        'Click <strong>Add connector</strong> and paste the <em>SSE</em> URL below.'
      ],
      stepsClaude: [
        'For Claude Web, open <a href="https://claude.ai/settings/connectors" target="_blank" rel="noreferrer">Settings → Connectors</a> → <strong>Add custom connector</strong> and paste the Streamable HTTP URL.',
        'For Claude Desktop, add the JSON snippet below to <code>claude_desktop_config.json</code>.'
      ],
      stepsCursor: [
        'Open Cursor Settings → <strong>MCP</strong> or edit <code>.cursor/mcp.json</code> in your workspace.',
        'Paste the server configuration below and reload MCP tools.'
      ]
    },
    ru: {
      tabNode: "Узел",
      tabOrchestrator: "Оркестратор",
      tabLogs: "Логи",
      btnConnect: "Подключить",
      btnLogout: "Выйти",
      btnPause: "Пауза",
      btnResume: "Возобновить",
      btnSet: "Задать",
      btnCopy: "Копировать",
      btnCopied: "Скопировано!",
      btnScanMachine: "Сканировать ПК",
      btnScanning: "Сканирование…",
      btnSet2fa: "Включить 2FA пароль",
      btnUpdate2fa: "Обновить 2FA пароль",
      btnDisable2fa: "Отключить 2FA",
      labelToken: "Токен доступа",
      label2faPassword: "Пароль 2FA",
      labelAccessMode: "Режим доступа",
      subAccessMode: "Только чтение или полный доступ на запись",
      modeReadOnly: "Только чтение",
      modeFull: "Полный доступ",
      labelWorkspace: "Рабочая папка",
      labelRemoteControl: "Удалённое управление",
      subRemoteControl: "Разрешить удалённым клиентам менять переключатели узла",
      metricSessions: "Активные SSE-сессии",
      metricCalls: "Вызовов инструментов сегодня",
      cardAccessTitle: "Доступ и безопасность",
      cardAccessSub: "Текущие политики выполнения для подключённых MCP-клиентов",
      card2faTitle: "Защита паролем 2FA",
      card2faSub: "Запрашивать второй фактор (пароль) в дополнение к токену узла",
      labelNew2faPwd: "Новый пароль 2FA",
      labelConfirm2faPwd: "Подтвердите пароль",
      orchTitle: "Режим оркестратора",
      orchSub: "Параллельный запуск субагентов через локальные CLI-харнессы",
      labelMaxParallel: "Макс. параллельных запусков",
      subMaxParallel: "Одновременных субагентов (1–8)",
      orchHarnessesTitle: "CLI-харнессы",
      labelShowUndetected: "Показать не найденные",
      orchRunsTitle: "Запуски субагентов",
      orchRunsSub: "Последние делегированные задачи и их вывод",
      logsTitle: "Недавние вызовы MCP-инструментов",
      logsSub: "Журнал вызовов инструментов на этом узле",
      connectModalTitle: "Подключить MCP-клиент",
      connectModalSub: "Скопируйте ссылку или JSON-конфиг в вашего ИИ-ассистента",
      connect2faTitle: "Включена защита паролем 2FA",
      connect2faBody: "Используйте <code>&lt;token&gt;:&lt;password&gt;</code> в URL/Bearer-токене или передавайте заголовок <code>X-RHM-Password</code>.",
      tabRawJson: "Raw JSON и URL",
      labelSseUrl: "SSE-адрес (Gemini)",
      labelHttpUrl: "Streamable HTTP (Claude Web / Коннекторы)",
      labelRawJson: "Raw JSON для MCP-клиента",
      loginHeadingDefault: "Вход в панель устройства",
      loginSubDefault: "Введите токен доступа узла для управления этим компьютером.",
      loginBtnDefault: "Войти",
      loginHeading2fa: "Разблокировка 2FA",
      loginSub2fa: "Токен подтверждён — введите пароль 2FA для доступа к панели устройства",
      loginBtn2fa: "Разблокировать",
      errRateLimit: "Слишком много попыток входа (429). Подождите и повторите.",
      errLoginFailed: "Ошибка входа. Проверьте токен и пароль.",
      errPwdEmpty: "Введите непустой пароль 2FA.",
      errPwdMismatch: "Пароли не совпадают.",
      msg2faSaved: "Пароль 2FA установлен.",
      msg2faCleared: "Защита 2FA отключена.",
      msgWorkspaceUpdated: "Рабочая папка обновлена.",
      msgScanComplete: "Сканирование завершено.",
      emptyHarnesses: "CLI-харнессы не найдены. Нажмите «Сканировать ПК» или включите показ не найденных.",
      emptyRuns: "Запусков субагентов пока нет.",
      emptyLogs: "Вызовов инструментов пока не было.",
      roleLabel: "Роль",
      modelLabel: "Модель по умолчанию",
      modelAuto: "Авто (по умолчанию)",
      modelsCount: "мод.",
      detected: "найден",
      notDetected: "не найден",
      showOutput: "Показать вывод",
      hideOutput: "Скрыть вывод",
      showDetails: "Подробности",
      hideDetails: "Скрыть",
      argsLabel: "Аргументы",
      resultLabel: "Результат",
      statusOnline: "ONLINE",
      statusPaused: "ПАУЗА",
      stepsGemini: [
        'Откройте <a href="https://gemini.google.com/customize/connectors" target="_blank" rel="noreferrer">Настройки Gemini → Коннекторы</a>.',
        'Нажмите <strong>Добавить коннектор</strong> и вставьте <em>SSE</em>-ссылку ниже.'
      ],
      stepsClaude: [
        'Для Claude Web откройте <a href="https://claude.ai/settings/connectors" target="_blank" rel="noreferrer">Settings → Connectors</a> → <strong>Add custom connector</strong> и вставьте Streamable HTTP-ссылку.',
        'Для Claude Desktop добавьте JSON ниже в <code>claude_desktop_config.json</code>.'
      ],
      stepsCursor: [
        'Откройте настройки Cursor → <strong>MCP</strong> или файл <code>.cursor/mcp.json</code>.',
        'Вставьте конфигурацию ниже и перезагрузите MCP-инструменты.'
      ]
    }
  };

  let currentLang = (function () {
    try {
      const saved = localStorage.getItem("rhm_web_lang");
      if (saved === "ru" || saved === "en") return saved;
    } catch (_) {}
    return BOOT.lang === "ru" ? "ru" : "en";
  })();

  const urlParams = new URLSearchParams(window.location.search);
  let capturedUrlToken = (urlParams.get("token") || "").trim();
  const autoOpenConnect = BOOT.autoOpenConnect || urlParams.get("connect") === "1";

  let appState = {
    authenticated: BOOT.authenticated,
    tokenVerified: BOOT.tokenVerified,
    twoFactorEnabled: BOOT.twoFactorEnabled,
    noAuth: BOOT.noAuth,
    serverName: BOOT.serverName,
    version: BOOT.version,
    baseUrl: BOOT.baseUrl,
    paused: false,
    readOnly: false,
    workspace: "",
    remoteControl: true,
    activeSseSessions: 0,
    toolCallsToday: 0,
    token: "",
    orchestrator: { enabled: false, max_parallel_runs: 4, cli_harnesses: [], api_endpoints: [] },
    recentRuns: [],
    recentLogs: []
  };

  let activeTab = "node";
  let activeConnectClient = "gemini";
  let showUndetected = false;
  let pollTimer = null;
  let pollInFlight = false;
  let sigNode = "";
  let sigOrch = "";
  let sigRuns = "";
  let sigLogs = "";
  const expandedRuns = new Set();
  const expandedLogs = new Set();

  function t(key) {
    const dict = I18N[currentLang] || I18N.en;
    return dict[key] !== undefined ? dict[key] : (I18N.en[key] || key);
  }

  function escHtml(s) {
    return String(s == null ? "" : s)
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;")
      .replace(/'/g, "&#x27;");
  }

  function stripTokenFromUrl() {
    try {
      const u = new URL(window.location.href);
      let changed = false;
      if (u.searchParams.has("token")) {
        u.searchParams.delete("token");
        changed = true;
      }
      if (u.pathname === "/mcp" || u.pathname === "/sse") {
        u.pathname = "/";
        changed = true;
      }
      if (changed) {
        const q = u.searchParams.toString();
        window.history.replaceState({}, "", u.pathname + (q ? "?" + q : "") + u.hash);
      }
    } catch (_) {}
  }

  function showToast(msg) {
    const el = document.getElementById("toast");
    if (!el) return;
    el.textContent = msg;
    el.classList.remove("hidden");
    if (el._t) clearTimeout(el._t);
    el._t = setTimeout(function () { el.classList.add("hidden"); }, 2600);
  }

  function setLang(lang) {
    currentLang = lang === "ru" ? "ru" : "en";
    document.documentElement.lang = currentLang;
    try { localStorage.setItem("rhm_web_lang", currentLang); } catch (_) {}
    document.querySelectorAll(".lang-btn").forEach(function (btn) {
      btn.classList.toggle("active", btn.getAttribute("data-lang") === currentLang);
    });
    applyStaticI18n();
    renderLoginGate();
    updateConnectModalContent();
    sigNode = "";
    sigOrch = "";
    sigRuns = "";
    sigLogs = "";
    if (appState.authenticated) {
      renderAllDashboard();
    }
  }
  window.setLang = setLang;

  function applyStaticI18n() {
    document.querySelectorAll("[data-i18n]").forEach(function (el) {
      const key = el.getAttribute("data-i18n");
      if (!key) return;
      if (key === "connect2faBody") {
        el.innerHTML = t(key);
      } else {
        el.textContent = t(key);
      }
    });
    const renderSteps = function (id, items) {
      const ol = document.getElementById(id);
      if (!ol) return;
      ol.innerHTML = items.map(function (s) { return "<li>" + s + "</li>"; }).join("");
    };
    renderSteps("stepsGemini", t("stepsGemini"));
    renderSteps("stepsClaude", t("stepsClaude"));
    renderSteps("stepsCursor", t("stepsCursor"));
  }

  function renderLoginGate() {
    const is2faOnly = appState.tokenVerified && appState.twoFactorEnabled;
    const h = document.getElementById("loginHeading");
    const sub = document.getElementById("loginSubtitle");
    const btn = document.getElementById("loginSubmitBtn");
    const tokenRow = document.getElementById("loginTokenRow");
    const pwdRow = document.getElementById("loginPasswordRow");
    if (h) h.textContent = is2faOnly ? t("loginHeading2fa") : t("loginHeadingDefault");
    if (sub) sub.textContent = is2faOnly ? t("loginSub2fa") : t("loginSubDefault");
    if (btn) btn.textContent = is2faOnly ? t("loginBtn2fa") : t("loginBtnDefault");
    if (tokenRow) tokenRow.classList.toggle("hidden", is2faOnly || appState.noAuth);
    if (pwdRow) pwdRow.classList.toggle("hidden", !appState.twoFactorEnabled);
    const tokenInput = document.getElementById("loginToken");
    if (tokenInput && capturedUrlToken && !tokenInput.value) {
      tokenInput.value = capturedUrlToken;
    }
  }

  function showView(authenticated) {
    appState.authenticated = authenticated;
    document.getElementById("loginView").classList.toggle("hidden", authenticated);
    document.getElementById("dashboardView").classList.toggle("hidden", !authenticated);
    if (authenticated) {
      stripTokenFromUrl();
      startPolling();
      if (autoOpenConnect && !window._rhmConnectAutoOpened) {
        window._rhmConnectAutoOpened = true;
        openConnectModal();
      }
    } else {
      stopPolling();
      renderLoginGate();
    }
  }

  async function submitLogin(e) {
    e.preventDefault();
    const errEl = document.getElementById("loginError");
    const btn = document.getElementById("loginSubmitBtn");
    errEl.classList.add("hidden");
    const tokenInput = document.getElementById("loginToken");
    const pwdInput = document.getElementById("loginPassword");
    const tokenVal = (appState.tokenVerified && appState.twoFactorEnabled)
      ? capturedUrlToken
      : (tokenInput ? tokenInput.value.trim() : "");
    const pwdVal = pwdInput ? pwdInput.value : "";

    btn.disabled = true;
    try {
      const res = await fetch("/api/web/login", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ token: tokenVal, password: pwdVal })
      });
      let body = null;
      try { body = await res.json(); } catch (_) {}
      if (!res.ok) {
        let msg = (body && body.error) ? body.error : t("errLoginFailed");
        if (res.status === 429) {
          msg = (body && body.error) ? body.error : t("errRateLimit");
        }
        errEl.textContent = msg;
        errEl.classList.remove("hidden");
        return;
      }
      if (pwdInput) pwdInput.value = "";
      showView(true);
      await fetchState(true);
    } catch (err) {
      errEl.textContent = String(err && err.message ? err.message : t("errLoginFailed"));
      errEl.classList.remove("hidden");
    } finally {
      btn.disabled = false;
    }
  }
  window.submitLogin = submitLogin;

  async function doLogout() {
    try {
      await fetch("/api/web/logout", { method: "POST" });
    } catch (_) {}
    capturedUrlToken = "";
    appState.tokenVerified = false;
    showView(false);
  }
  window.doLogout = doLogout;

  function switchTab(tab) {
    activeTab = tab;
    document.querySelectorAll(".nav-tab").forEach(function (btn) {
      btn.classList.toggle("active", btn.getAttribute("data-tab") === tab);
    });
    ["node", "orchestrator", "logs"].forEach(function (name) {
      const sec = document.getElementById("tab-" + name);
      if (sec) sec.classList.toggle("hidden", name !== tab);
    });
  }
  window.switchTab = switchTab;

  async function postControl(payload) {
    const res = await fetch("/api/web/control", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(payload)
    });
    if (res.status === 401) {
      showView(false);
      throw new Error("Unauthorized");
    }
    let data = null;
    try { data = await res.json(); } catch (_) {}
    if (!res.ok || (data && data.ok === false)) {
      throw new Error((data && data.error) ? data.error : ("HTTP " + res.status));
    }
    return data;
  }

  async function togglePauseResume() {
    try {
      await postControl({ action: appState.paused ? "resume" : "pause" });
      await fetchState(true);
    } catch (e) { showToast(e.message); }
  }
  window.togglePauseResume = togglePauseResume;

  async function setAccessMode(mode) {
    try {
      await postControl({ action: "mode", mode: mode });
      await fetchState(true);
    } catch (e) { showToast(e.message); }
  }
  window.setAccessMode = setAccessMode;

  async function setWorkspace() {
    const input = document.getElementById("wsInput");
    const path = input ? input.value.trim() : "";
    if (!path) return;
    try {
      await postControl({ action: "cd", path: path });
      showToast(t("msgWorkspaceUpdated"));
      await fetchState(true);
    } catch (e) { showToast(e.message); }
  }
  window.setWorkspace = setWorkspace;

  async function toggleRemoteControl(enabled) {
    try {
      await postControl({ action: "remote_control", enabled: Boolean(enabled) });
      await fetchState(true);
    } catch (e) {
      showToast(e.message);
      await fetchState(true);
    }
  }
  window.toggleRemoteControl = toggleRemoteControl;

  async function saveTwoFactor() {
    const msgEl = document.getElementById("twoFactorMsg");
    const p1 = document.getElementById("twoFaNewPwd");
    const p2 = document.getElementById("twoFaConfirmPwd");
    const v1 = p1 ? p1.value : "";
    const v2 = p2 ? p2.value : "";
    msgEl.className = "banner hidden";
    if (!v1) {
      msgEl.textContent = t("errPwdEmpty");
      msgEl.className = "banner banner-error";
      return;
    }
    if (v1 !== v2) {
      msgEl.textContent = t("errPwdMismatch");
      msgEl.className = "banner banner-error";
      return;
    }
    try {
      await postControl({ action: "two_factor", op: "set", password: v1 });
      if (p1) p1.value = "";
      if (p2) p2.value = "";
      msgEl.textContent = t("msg2faSaved");
      msgEl.className = "banner banner-ok";
      await fetchState(true);
    } catch (e) {
      msgEl.textContent = e.message;
      msgEl.className = "banner banner-error";
    }
  }
  window.saveTwoFactor = saveTwoFactor;

  async function clearTwoFactor() {
    const msgEl = document.getElementById("twoFactorMsg");
    msgEl.className = "banner hidden";
    try {
      await postControl({ action: "two_factor", op: "clear" });
      msgEl.textContent = t("msg2faCleared");
      msgEl.className = "banner banner-ok";
      await fetchState(true);
    } catch (e) {
      msgEl.textContent = e.message;
      msgEl.className = "banner banner-error";
    }
  }
  window.clearTwoFactor = clearTwoFactor;

  async function toggleOrchEnabled(enabled) {
    try {
      await postControl({ action: "orchestrator", op: "set_enabled", enabled: Boolean(enabled) });
      await fetchState(true);
    } catch (e) {
      showToast(e.message);
      await fetchState(true);
    }
  }
  window.toggleOrchEnabled = toggleOrchEnabled;

  async function setMaxParallel(val) {
    const n = parseInt(val, 10);
    if (!n || n < 1 || n > 8) return;
    try {
      await postControl({ action: "orchestrator", op: "set_settings", max_parallel_runs: n });
      await fetchState(true);
    } catch (e) { showToast(e.message); }
  }
  window.setMaxParallel = setMaxParallel;

  async function scanHarnesses() {
    const btn = document.getElementById("btnScanMachine");
    if (btn) {
      btn.disabled = true;
      btn.textContent = t("btnScanning");
    }
    try {
      await postControl({ action: "orchestrator", op: "scan" });
      showToast(t("msgScanComplete"));
      await fetchState(true);
    } catch (e) {
      showToast(e.message);
    } finally {
      if (btn) {
        btn.disabled = false;
        btn.textContent = t("btnScanMachine");
      }
    }
  }
  window.scanHarnesses = scanHarnesses;

  async function updateHarness(id, patch) {
    try {
      await postControl(Object.assign({ action: "orchestrator", op: "update_harness", id: id }, patch));
      await fetchState(true);
    } catch (e) {
      showToast(e.message);
      await fetchState(true);
    }
  }
  window.updateHarness = updateHarness;

  function toggleShowUndetected(checked) {
    showUndetected = Boolean(checked);
    sigOrch = "";
    renderOrchestrator();
  }
  window.toggleShowUndetected = toggleShowUndetected;

  function toggleRunExpand(runId) {
    if (expandedRuns.has(runId)) expandedRuns.delete(runId);
    else expandedRuns.add(runId);
    sigRuns = "";
    renderRuns();
  }
  window.toggleRunExpand = toggleRunExpand;

  function toggleLogExpand(key) {
    if (expandedLogs.has(key)) expandedLogs.delete(key);
    else expandedLogs.add(key);
    sigLogs = "";
    renderLogs();
  }
  window.toggleLogExpand = toggleLogExpand;

  function renderNode() {
    const nextSig = JSON.stringify({
      serverName: appState.serverName,
      version: appState.version,
      baseUrl: appState.baseUrl,
      paused: appState.paused,
      readOnly: appState.readOnly,
      workspace: appState.workspace,
      remoteControl: appState.remoteControl,
      activeSseSessions: appState.activeSseSessions,
      toolCallsToday: appState.toolCallsToday,
      twoFactorEnabled: appState.twoFactorEnabled,
      noAuth: appState.noAuth
    });
    if (nextSig === sigNode) return;
    sigNode = nextSig;

    document.getElementById("brandName").textContent = appState.serverName;
    document.getElementById("heroServerName").textContent = appState.serverName;
    document.getElementById("versionBadge").textContent = "v" + appState.version;
    document.getElementById("heroBaseUrl").textContent = appState.baseUrl;

    const dot = document.getElementById("topStatusDot");
    dot.className = "status-dot " + (appState.paused ? "paused" : "online");

    const pill = document.getElementById("nodeStatusPill");
    pill.className = "pill " + (appState.paused ? "paused" : "online");
    pill.textContent = appState.paused ? t("statusPaused") : t("statusOnline");

    const pauseBtn = document.getElementById("btnPauseResume");
    pauseBtn.textContent = appState.paused ? t("btnResume") : t("btnPause");

    document.getElementById("metricSessions").textContent = String(appState.activeSseSessions);
    document.getElementById("metricCalls").textContent = String(appState.toolCallsToday);

    document.getElementById("btnModeRo").classList.toggle("active", appState.readOnly);
    document.getElementById("btnModeFull").classList.toggle("active", !appState.readOnly);

    const wsInput = document.getElementById("wsInput");
    if (wsInput && document.activeElement !== wsInput) {
      wsInput.value = appState.workspace || "";
    }
    const chkRc = document.getElementById("chkRemoteControl");
    if (chkRc) chkRc.checked = Boolean(appState.remoteControl);

    const tfPill = document.getElementById("twoFactorPill");
    tfPill.className = "pill " + (appState.twoFactorEnabled ? "on" : "off");
    tfPill.textContent = appState.twoFactorEnabled ? "ON" : "OFF";
    document.getElementById("btnSet2fa").textContent = appState.twoFactorEnabled ? t("btnUpdate2fa") : t("btnSet2fa");
    document.getElementById("btnClear2fa").classList.toggle("hidden", !appState.twoFactorEnabled);

    updateConnectModalContent();
  }

  function renderOrchestrator() {
    const orch = appState.orchestrator || { enabled: false, max_parallel_runs: 4, cli_harnesses: [] };
    const harnesses = Array.isArray(orch.cli_harnesses) ? orch.cli_harnesses : [];
    const nextSig = JSON.stringify({
      enabled: Boolean(orch.enabled),
      max_parallel_runs: orch.max_parallel_runs || 4,
      showUndetected: showUndetected,
      cli_harnesses: harnesses
    });
    if (nextSig === sigOrch) return;
    sigOrch = nextSig;

    const enabled = Boolean(orch.enabled);
    const tabBadge = document.getElementById("orchTabBadge");
    tabBadge.textContent = enabled ? "ON" : "OFF";
    tabBadge.classList.toggle("on", enabled);

    const statusPill = document.getElementById("orchStatusPill");
    statusPill.textContent = enabled ? "ON" : "OFF";
    statusPill.className = "pill " + (enabled ? "on" : "off");

    const chk = document.getElementById("chkOrchEnabled");
    if (chk) chk.checked = enabled;

    const sel = document.getElementById("selMaxParallel");
    if (sel && document.activeElement !== sel) {
      const val = Math.min(8, Math.max(1, Number(orch.max_parallel_runs || 4)));
      sel.value = String(val);
    }

    const detectedCount = harnesses.filter(function (h) { return h.detected; }).length;
    document.getElementById("harnessesSummary").textContent =
      detectedCount + " " + t("detected") + " / " + harnesses.length;

    const visible = harnesses.filter(function (h) { return showUndetected || h.detected || h.enabled; });
    const listEl = document.getElementById("harnessesList");
    if (!visible.length) {
      listEl.innerHTML = '<div class="empty-state">' + escHtml(t("emptyHarnesses")) + "</div>";
      return;
    }

    const roles = ["fast", "coding", "review", "reasoning"];
    listEl.innerHTML = visible.map(function (h) {
      const models = [];
      const seen = new Set();
      const pushModel = function (m) {
        if (m && !seen.has(m)) { seen.add(m); models.push(m); }
      };
      (h.discovered_models || []).forEach(pushModel);
      (h.allowed_models || []).forEach(pushModel);
      pushModel(h.default_model);

      const providersHtml = (h.providers || []).map(function (p) {
        return '<span class="chip">' + escHtml(p) + "</span>";
      }).join("");

      const roleOptions = roles.map(function (r) {
        const selected = (h.role || "coding") === r ? " selected" : "";
        return '<option value="' + r + '"' + selected + ">" + r + "</option>";
      }).join("");

      const modelOptions = ['<option value="">' + escHtml(t("modelAuto")) + "</option>"]
        .concat(models.map(function (m) {
          const selected = h.default_model === m ? " selected" : "";
          return '<option value="' + escHtml(m) + '"' + selected + ">" + escHtml(m) + "</option>";
        }))
        .join("");

      const hid = escHtml(h.id);
      return (
        '<div class="item-card">' +
          '<div class="item-top">' +
            '<div style="display:flex;align-items:center;gap:8px;flex-wrap:wrap;">' +
              '<strong>' + escHtml(h.name || h.id) + "</strong>" +
              '<span class="pill ' + (h.detected ? "online" : "off") + '">' + escHtml(h.detected ? t("detected") : t("notDetected")) + "</span>" +
              (h.version ? '<span class="chip">' + escHtml(h.version) + "</span>" : "") +
              '<span class="chip">' + models.length + " " + escHtml(t("modelsCount")) + "</span>" +
            "</div>" +
            '<label class="switch">' +
              '<input type="checkbox"' + (h.enabled ? " checked" : "") + ' onchange="updateHarness(\'' + hid + '\', { enabled: this.checked })">' +
              '<span class="slider"></span>' +
            "</label>" +
          "</div>" +
          (providersHtml ? '<div class="item-meta">' + providersHtml + "</div>" : "") +
          '<div class="harness-controls">' +
            '<div>' +
              '<div class="metric-label" style="margin-bottom:4px;">' + escHtml(t("roleLabel")) + "</div>" +
              '<select class="select-input" onchange="updateHarness(\'' + hid + '\', { role: this.value })">' + roleOptions + "</select>" +
            "</div>" +
            '<div>' +
              '<div class="metric-label" style="margin-bottom:4px;">' + escHtml(t("modelLabel")) + "</div>" +
              '<select class="select-input input-mono" onchange="updateHarness(\'' + hid + '\', { default_model: this.value || null })">' + modelOptions + "</select>" +
            "</div>" +
          "</div>" +
        "</div>"
      );
    }).join("");
  }

  function formatDuration(ms) {
    const n = Number(ms || 0);
    if (n < 1000) return n + "ms";
    if (n < 60000) return (n / 1000).toFixed(1) + "s";
    return Math.floor(n / 60000) + "m " + Math.round((n % 60000) / 1000) + "s";
  }

  function renderRuns() {
    const runs = Array.isArray(appState.recentRuns) ? appState.recentRuns : [];
    const nextSig = JSON.stringify(runs) + "|" + Array.from(expandedRuns).join(",");
    if (nextSig === sigRuns) return;
    sigRuns = nextSig;

    const listEl = document.getElementById("runsList");
    if (!runs.length) {
      listEl.innerHTML = '<div class="empty-state">' + escHtml(t("emptyRuns")) + "</div>";
      return;
    }

    listEl.innerHTML = runs.map(function (r, idx) {
      const rid = String(r.run_id || ("run-" + idx));
      const status = String(r.status || "running").toLowerCase();
      const expanded = expandedRuns.has(rid);
      const outputText = r.output || r.output_preview || r.error || "";
      return (
        '<div class="item-card">' +
          '<div class="item-top">' +
            '<div style="display:flex;align-items:center;gap:8px;flex-wrap:wrap;">' +
              '<span class="pill ' + escHtml(status) + '">' + escHtml(status.toUpperCase()) + "</span>" +
              '<strong>' + escHtml(r.target_id || "subagent") + "</strong>" +
              (r.model ? '<span class="chip">' + escHtml(r.model) + "</span>" : "") +
              '<span class="chip">' + escHtml(formatDuration(r.elapsed_ms)) + "</span>" +
            "</div>" +
            (outputText
              ? '<button type="button" class="expand-btn" onclick="toggleRunExpand(\'' + escHtml(rid) + '\')">' + escHtml(expanded ? t("hideOutput") : t("showOutput")) + "</button>"
              : "") +
          "</div>" +
          (r.prompt_summary ? '<div class="card-sub" style="margin-top:6px;">' + escHtml(r.prompt_summary) + "</div>" : "") +
          (expanded && outputText ? '<pre class="code-block">' + escHtml(outputText) + "</pre>" : "") +
        "</div>"
      );
    }).join("");
  }

  function renderLogs() {
    const logs = Array.isArray(appState.recentLogs) ? appState.recentLogs : [];
    const nextSig = JSON.stringify(logs) + "|" + Array.from(expandedLogs).join(",");
    if (nextSig === sigLogs) return;
    sigLogs = nextSig;

    const listEl = document.getElementById("logsList");
    if (!logs.length) {
      listEl.innerHTML = '<div class="empty-state">' + escHtml(t("emptyLogs")) + "</div>";
      return;
    }

    listEl.innerHTML = logs.map(function (entry, idx) {
      const key = String(entry.id || entry.seq || (entry.timestamp + "-" + idx));
      const expanded = expandedLogs.has(key);
      const toolName = entry.tool || entry.name || entry.method || "tool";
      const ok = entry.ok !== false && !entry.error;
      const argsPreview = entry.arguments !== undefined
        ? (typeof entry.arguments === "string" ? entry.arguments : JSON.stringify(entry.arguments, null, 2))
        : (entry.args_preview || "");
      const resPreview = entry.result !== undefined
        ? (typeof entry.result === "string" ? entry.result : JSON.stringify(entry.result, null, 2))
        : (entry.result_preview || entry.error || entry.message || "");
      const hasDetails = Boolean(argsPreview || resPreview);
      return (
        '<div class="item-card">' +
          '<div class="item-top">' +
            '<div style="display:flex;align-items:center;gap:8px;flex-wrap:wrap;">' +
              '<span class="pill ' + (ok ? "online" : "error") + '">' + (ok ? "OK" : "ERR") + "</span>" +
              '<strong class="input-mono">' + escHtml(toolName) + "</strong>" +
              (entry.duration_ms != null ? '<span class="chip">' + escHtml(formatDuration(entry.duration_ms)) + "</span>" : "") +
              (entry.timestamp ? '<span class="chip">' + escHtml(entry.timestamp) + "</span>" : "") +
            "</div>" +
            (hasDetails
              ? '<button type="button" class="expand-btn" onclick="toggleLogExpand(\'' + escHtml(key) + '\')">' + escHtml(expanded ? t("hideDetails") : t("showDetails")) + "</button>"
              : "") +
          "</div>" +
          (expanded && argsPreview
            ? '<div class="metric-label" style="margin-top:8px;">' + escHtml(t("argsLabel")) + '</div><pre class="code-block">' + escHtml(argsPreview) + "</pre>"
            : "") +
          (expanded && resPreview
            ? '<div class="metric-label" style="margin-top:8px;">' + escHtml(t("resultLabel")) + '</div><pre class="code-block">' + escHtml(resPreview) + "</pre>"
            : "") +
        "</div>"
      );
    }).join("");
  }

  function renderAllDashboard() {
    renderNode();
    renderOrchestrator();
    renderRuns();
    renderLogs();
  }

  function updateConnectModalContent() {
    const base = (appState.baseUrl || window.location.origin).replace(/\/+$/, "");
    const twoFa = Boolean(appState.twoFactorEnabled);
    const noAuth = Boolean(appState.noAuth);
    const tokenPart = noAuth ? "" : (twoFa ? "<token>:<password>" : (appState.token || "<token>"));
    const httpUrl = noAuth ? (base + "/mcp") : (base + "/mcp?token=" + tokenPart);
    const sseUrl = noAuth ? (base + "/sse") : (base + "/sse?token=" + tokenPart);

    const notice = document.getElementById("connect2faNotice");
    if (notice) notice.classList.toggle("hidden", !twoFa);

    const setVal = function (id, v) {
      const el = document.getElementById(id);
      if (el) el.value = v;
    };
    const setText = function (id, v) {
      const el = document.getElementById(id);
      if (el) el.textContent = v;
    };

    setVal("connectGeminiUrl", sseUrl);
    setVal("connectClaudeUrl", httpUrl);
    setVal("connectRawHttp", httpUrl);
    setVal("connectRawSse", sseUrl);

    const serverKey = (appState.serverName || "remote-harness").toLowerCase().replace(/[^a-z0-9_-]+/g, "-") || "remote-harness";
    const headersObj = {};
    if (!noAuth) {
      headersObj["Authorization"] = "Bearer " + tokenPart;
    }
    if (twoFa) {
      headersObj["X-RHM-Password"] = "<password>";
    }

    const claudeObj = { mcpServers: {} };
    claudeObj.mcpServers[serverKey] = {
      url: httpUrl,
      headers: Object.keys(headersObj).length ? headersObj : undefined
    };
    const cursorObj = { mcpServers: {} };
    cursorObj.mcpServers[serverKey] = {
      url: httpUrl,
      transport: "streamable-http",
      headers: Object.keys(headersObj).length ? headersObj : undefined
    };
    const rawObj = {
      server: appState.serverName,
      streamable_http: httpUrl,
      sse: sseUrl,
      health: base + "/health",
      headers: Object.keys(headersObj).length ? headersObj : undefined
    };

    setText("connectClaudeJson", JSON.stringify(claudeObj, null, 2));
    setText("connectCursorJson", JSON.stringify(cursorObj, null, 2));
    setText("connectRawJson", JSON.stringify(rawObj, null, 2));
  }

  function openConnectModal() {
    updateConnectModalContent();
    document.getElementById("connectModal").classList.remove("hidden");
  }
  window.openConnectModal = openConnectModal;

  function closeConnectModal() {
    document.getElementById("connectModal").classList.add("hidden");
  }
  window.closeConnectModal = closeConnectModal;

  function onModalBackdropClick(e) {
    if (e.target && e.target.id === "connectModal") {
      closeConnectModal();
    }
  }
  window.onModalBackdropClick = onModalBackdropClick;

  function switchConnectClient(client) {
    activeConnectClient = client;
    document.querySelectorAll(".client-tab").forEach(function (btn) {
      btn.classList.toggle("active", btn.getAttribute("data-client") === client);
    });
    ["gemini", "claude", "cursor", "raw"].forEach(function (name) {
      const panel = document.getElementById("connect-panel-" + name);
      if (panel) panel.classList.toggle("hidden", name !== client);
    });
  }
  window.switchConnectClient = switchConnectClient;

  function copyById(id, btn) {
    const el = document.getElementById(id);
    if (!el) return;
    const text = el.value !== undefined ? el.value : el.textContent;
    const fallbackCopy = function () {
      try {
        const ta = document.createElement("textarea");
        ta.value = text;
        ta.setAttribute("readonly", "");
        ta.style.position = "fixed";
        ta.style.opacity = "0";
        document.body.appendChild(ta);
        ta.select();
        ta.setSelectionRange(0, ta.value.length);
        document.execCommand("copy");
        document.body.removeChild(ta);
      } catch (_) {}
    };
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(text).catch(fallbackCopy);
    } else {
      fallbackCopy();
    }
    if (btn) {
      btn.textContent = t("btnCopied");
      if (btn._ct) clearTimeout(btn._ct);
      btn._ct = setTimeout(function () { btn.textContent = t("btnCopy"); }, 1500);
    }
  }
  window.copyById = copyById;

  async function fetchState(force) {
    if (!appState.authenticated) return;
    if (pollInFlight && !force) return;
    pollInFlight = true;
    try {
      const res = await fetch("/api/web/state", { cache: "no-store" });
      if (res.status === 401) {
        showView(false);
        return;
      }
      if (!res.ok) return;
      const data = await res.json();
      appState.serverName = data.server_name || data.server || appState.serverName;
      appState.version = data.version || appState.version;
      appState.baseUrl = data.public_url || data.base_url || appState.baseUrl;
      appState.paused = Boolean(data.paused);
      appState.readOnly = Boolean(data.read_only);
      appState.workspace = data.workspace || "";
      if (data.remote_control !== undefined) appState.remoteControl = Boolean(data.remote_control);
      appState.activeSseSessions = Number(data.active_sse_sessions || 0);
      appState.toolCallsToday = Number(data.tool_calls_today != null ? data.tool_calls_today : (data.usage_today || 0));
      if (data.two_factor_enabled !== undefined) appState.twoFactorEnabled = Boolean(data.two_factor_enabled);
      if (data.no_auth !== undefined) appState.noAuth = Boolean(data.no_auth);
      if (typeof data.token === "string") appState.token = data.token;
      if (data.orchestrator) appState.orchestrator = data.orchestrator;
      if (Array.isArray(data.recent_runs)) appState.recentRuns = data.recent_runs;
      else if (Array.isArray(data.orchestrator_runs)) appState.recentRuns = data.orchestrator_runs;
      if (Array.isArray(data.recent_logs)) appState.recentLogs = data.recent_logs;
      else if (Array.isArray(data.logs)) appState.recentLogs = data.logs;
      renderAllDashboard();
    } catch (_) {
    } finally {
      pollInFlight = false;
    }
  }

  function startPolling() {
    stopPolling();
    pollTimer = setInterval(function () { fetchState(false); }, 2000);
  }

  function stopPolling() {
    if (pollTimer) {
      clearInterval(pollTimer);
      pollTimer = null;
    }
  }

  document.addEventListener("keydown", function (e) {
    if (e.key === "Escape") {
      closeConnectModal();
    }
  });

  // Boot
  setLang(currentLang);
  if (appState.authenticated) {
    showView(true);
    fetchState(true);
  } else {
    showView(false);
  }
})();
</script>
</body>
</html>
"##;

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    #[test]
    fn normalize_lang_detects_russian_and_defaults_to_english() {
        assert_eq!(normalize_lang("ru"), "ru");
        assert_eq!(normalize_lang("RU"), "ru");
        assert_eq!(normalize_lang("ru-RU"), "ru");
        assert_eq!(normalize_lang("  ru_RU.UTF-8 "), "ru");
        assert_eq!(normalize_lang("en"), "en");
        assert_eq!(normalize_lang("en-US"), "en");
        assert_eq!(normalize_lang("de"), "en");
        assert_eq!(normalize_lang(""), "en");
    }

    #[test]
    fn is_browser_distinguishes_browsers_from_sse_and_curl() {
        // Real browser with Sec-Fetch-Dest: document
        let mut browser_fetch = HeaderMap::new();
        browser_fetch.insert("sec-fetch-dest", HeaderValue::from_static("document"));
        browser_fetch.insert(header::ACCEPT, HeaderValue::from_static("text/html,*/*"));
        assert!(is_browser(&browser_fetch));

        // Real browser with Sec-Fetch-Mode: navigate
        let mut browser_nav = HeaderMap::new();
        browser_nav.insert("sec-fetch-mode", HeaderValue::from_static("navigate"));
        assert!(is_browser(&browser_nav));

        // Legacy browser without Sec-Fetch-* but with text/html + Mozilla UA
        let mut legacy_browser = HeaderMap::new();
        legacy_browser.insert(
            header::ACCEPT,
            HeaderValue::from_static("text/html,application/xhtml+xml,*/*;q=0.8"),
        );
        legacy_browser.insert(
            header::USER_AGENT,
            HeaderValue::from_static("Mozilla/5.0 (Windows NT 10.0; Win64; x64)"),
        );
        assert!(is_browser(&legacy_browser));

        // SSE client always wins even if Sec-Fetch-* or Mozilla UA is present
        let mut sse_client = HeaderMap::new();
        sse_client.insert(
            header::ACCEPT,
            HeaderValue::from_static("text/event-stream, text/html"),
        );
        sse_client.insert("sec-fetch-dest", HeaderValue::from_static("document"));
        sse_client.insert(header::USER_AGENT, HeaderValue::from_static("Mozilla/5.0"));
        assert!(!is_browser(&sse_client));

        // curl / plain HTTP probe
        let mut curl = HeaderMap::new();
        curl.insert(header::ACCEPT, HeaderValue::from_static("*/*"));
        curl.insert(header::USER_AGENT, HeaderValue::from_static("curl/8.7.1"));
        assert!(!is_browser(&curl));

        // HTTP probe advertising text/html without Mozilla UA or Sec-Fetch-*
        let mut probe = HeaderMap::new();
        probe.insert(header::ACCEPT, HeaderValue::from_static("text/html,*/*"));
        assert!(!is_browser(&probe));

        // Empty headers
        assert!(!is_browser(&HeaderMap::new()));
    }

    #[test]
    fn render_landing_renders_russian_and_english_with_token() {
        let ru = render_landing("https://node.ts.net/", "tok123", "ru");
        assert!(ru.starts_with("<!doctype html>"));
        assert!(ru.contains("<html lang=\"ru\">"));
        assert!(ru.contains("<meta name=\"referrer\" content=\"no-referrer\">"));
        assert!(ru.contains("Ссылка с токеном - это пароль."));
        assert!(ru.contains("https://node.ts.net/mcp?token=tok123"));
        assert!(ru.contains("https://node.ts.net/sse?token=tok123"));
        assert!(ru.contains("https://node.ts.net/health"));
        assert!(ru.contains("Копировать"));
        assert!(ru.contains("Скопировано!"));
        assert!(ru.contains("https://gemini.google.com/customize/connectors"));
        assert!(ru.contains("https://chatgpt.com/#settings/Connectors"));
        assert!(ru.contains("https://claude.ai/settings/connectors"));
        assert!(ru.contains("Другой клиент"));

        let en = render_landing("https://node.ts.net", "tok123", "en");
        assert!(en.contains("<html lang=\"en\">"));
        assert!(en.contains("A URL with a token is a password."));
        assert!(en.contains("https://node.ts.net/mcp?token=tok123"));
        assert!(en.contains("https://node.ts.net/sse?token=tok123"));
        assert!(en.contains("https://node.ts.net/health"));
        assert!(en.contains("Copy"));
        assert!(en.contains("Copied!"));
        assert!(en.contains("Other client"));
    }

    #[test]
    fn render_landing_handles_no_auth_empty_token_cleanly() {
        let en = render_landing("http://127.0.0.1:18096", "", "en");
        assert!(en.contains("value=\"http://127.0.0.1:18096/mcp\""));
        assert!(en.contains("value=\"http://127.0.0.1:18096/sse\""));
        assert!(!en.contains("?token="));
        assert!(en.contains("--no-auth"));

        let ru = render_landing("http://127.0.0.1:18096", "", "ru");
        assert!(ru.contains("value=\"http://127.0.0.1:18096/mcp\""));
        assert!(!ru.contains("?token="));
        assert!(ru.contains("--no-auth"));
    }

    #[test]
    fn render_landing_escapes_html_in_base_and_token() {
        let html = render_landing(
            "https://evil.example/\"><script>alert(1)</script>",
            "a&b<\"'c>",
            "en",
        );
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(html.contains("a&amp;b&lt;&quot;&#x27;c&gt;"));
    }

    #[test]
    fn render_web_app_renders_2fa_gate_in_en_and_ru() {
        let en = render_web_app(&WebAppPageContext {
            server_name: "Matebook16-linux",
            version: "0.7.7",
            base_url: "https://node.ts.net/",
            lang: "en",
            authenticated: false,
            token_verified: true,
            two_factor_enabled: true,
            no_auth: false,
            auto_open_connect: false,
        });
        assert!(en.starts_with("<!doctype html>"));
        assert!(en.contains("<html lang=\"en\">"));
        assert!(en.contains("id=\"loginView\" class=\"gate-wrap\""));
        assert!(en.contains("id=\"dashboardView\" class=\"app hidden\""));
        assert!(en.contains("id=\"loginTokenRow\" class=\"field hidden\""));
        assert!(en.contains("id=\"loginPasswordRow\" class=\"field\""));
        assert!(en.contains("Token verified — enter 2FA password to unlock device dashboard"));
        assert!(en.contains("/api/web/login"));

        let ru = render_web_app(&WebAppPageContext {
            server_name: "Matebook16-linux",
            version: "0.7.7",
            base_url: "https://node.ts.net",
            lang: "ru",
            authenticated: false,
            token_verified: true,
            two_factor_enabled: true,
            no_auth: false,
            auto_open_connect: false,
        });
        assert!(ru.contains("<html lang=\"ru\">"));
        assert!(ru.contains("Токен подтверждён — введите пароль 2FA"));
    }

    #[test]
    fn render_web_app_renders_authenticated_dashboard_and_connect_modal() {
        let html = render_web_app(&WebAppPageContext {
            server_name: "Workstation",
            version: "0.8.0",
            base_url: "https://work.ts.net/",
            lang: "en",
            authenticated: true,
            token_verified: true,
            two_factor_enabled: true,
            no_auth: false,
            auto_open_connect: false,
        });
        assert!(html.contains("id=\"loginView\" class=\"gate-wrap hidden\""));
        assert!(html.contains("id=\"dashboardView\" class=\"app\""));
        assert!(html.contains("Workstation"));
        assert!(html.contains("v0.8.0"));
        assert!(html.contains("/api/web/state"));
        assert!(html.contains("/api/web/logout"));
        assert!(html.contains("/api/web/control"));
        assert!(html.contains("id=\"connectModal\""));
        assert!(html.contains("Claude Desktop"));
        assert!(html.contains("Cursor"));
        assert!(html.contains("https://work.ts.net/mcp?token=&lt;token&gt;:&lt;password&gt;"));
        assert!(html.contains("https://work.ts.net/sse?token=&lt;token&gt;:&lt;password&gt;"));
        assert!(html.contains("X-RHM-Password"));
        assert!(html.contains("color-scheme: dark;"));
    }

    #[test]
    fn render_web_app_handles_no_auth_connect_urls() {
        let html = render_web_app(&WebAppPageContext {
            server_name: "LocalNode",
            version: "0.8.0",
            base_url: "http://127.0.0.1:18096/",
            lang: "en",
            authenticated: true,
            token_verified: false,
            two_factor_enabled: false,
            no_auth: true,
            auto_open_connect: true,
        });
        assert!(html.contains("autoOpenConnect: true"));
        assert!(html.contains("value=\"http://127.0.0.1:18096/mcp\""));
        assert!(html.contains("value=\"http://127.0.0.1:18096/sse\""));
        assert!(html.contains("id=\"connect2faNotice\" class=\"banner banner-warn hidden\""));
    }

    #[test]
    fn render_web_app_escapes_html_and_script_in_server_name_and_base_url() {
        let html = render_web_app(&WebAppPageContext {
            server_name: "Evil\"><script>alert(1)</script>",
            version: "1.0&<b>2</b>",
            base_url: "https://evil.example/'\"><script>alert(2)</script>",
            lang: "en",
            authenticated: true,
            token_verified: true,
            two_factor_enabled: false,
            no_auth: false,
            auto_open_connect: false,
        });
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(!html.contains("<script>alert(2)</script>"));
        assert!(html.contains("Evil&quot;&gt;&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(html.contains("1.0&amp;&lt;b&gt;2&lt;/b&gt;"));
        assert!(html.contains(
            "https://evil.example/&#x27;&quot;&gt;&lt;script&gt;alert(2)&lt;/script&gt;"
        ));
    }
}
