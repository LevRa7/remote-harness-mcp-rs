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
    let is_two_factor_step2 = ctx.token_verified && ctx.two_factor_enabled;
    let token_row_hidden = if is_two_factor_step2 || ctx.no_auth {
        " hidden"
    } else {
        ""
    };
    let pwd_row_hidden = if is_two_factor_step2 { "" } else { " hidden" };
    let login_back_hidden = if is_two_factor_step2 { "" } else { " hidden" };
    let clear_2fa_hidden = if ctx.two_factor_enabled {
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
        .replace("__LOGIN_BACK_HIDDEN__", login_back_hidden)
        .replace("__CLEAR_2FA_HIDDEN__", clear_2fa_hidden)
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

  /* Orchestrator Parity UI */
  .orch-stack { display: flex; flex-direction: column; gap: 14px; }
  .orch-hero-right { display: flex; align-items: center; gap: 12px; flex-wrap: wrap; }
  .orch-master-toggle {
    display: inline-flex; align-items: center; gap: 10px;
    padding: 5px 12px; background: var(--bg);
    border: 1px solid var(--border-strong); border-radius: 999px;
  }
  .orch-master-label {
    font-family: var(--font-mono); font-size: 11.5px; font-weight: 700;
    letter-spacing: 0.04em; color: var(--text-muted);
  }
  .orch-master-label.on { color: #4ADE80; }
  .orch-toggle-chip {
    display: inline-flex; align-items: center; gap: 6px;
    padding: 4px 10px; border-radius: 999px;
    border: 1px solid var(--border); background: var(--surface-variant);
    color: var(--text-muted); font-size: 12px; cursor: pointer; user-select: none;
  }
  .orch-toggle-chip:hover { border-color: var(--border-strong); color: var(--text); }
  .orch-toggle-chip input { accent-color: var(--primary); cursor: pointer; margin: 0; }
  .brand-tag {
    display: inline-flex; align-items: center;
    font-family: var(--font-mono); font-size: 11px; font-weight: 600;
    padding: 2px 8px; border-radius: 999px;
    background: var(--surface-variant); color: var(--text-muted);
    border: 1px solid var(--border);
  }
  .brand-tag.online {
    background: rgba(34, 197, 94, 0.16); color: #86EFAC;
    border-color: rgba(34, 197, 94, 0.32);
  }
  .accordion-list { display: flex; flex-direction: column; gap: 8px; }
  .acc-item {
    background: var(--bg); border: 1px solid var(--border);
    border-radius: var(--radius-sm); overflow: hidden;
    transition: border-color 0.15s ease;
  }
  .acc-item.enabled { border-color: var(--border-strong); }
  .acc-item.undetected { opacity: 0.68; }
  .acc-head {
    display: flex; align-items: center; justify-content: space-between;
    gap: 10px; padding: 10px 12px; cursor: pointer;
    transition: background 0.15s ease;
  }
  .acc-head:hover { background: rgba(128, 203, 196, 0.05); }
  .acc-head-left { display: flex; align-items: center; gap: 10px; min-width: 0; flex: 1; }
  .acc-chevron {
    font-size: 11px; color: var(--text-muted); width: 14px; text-align: center;
    flex-shrink: 0; transition: transform 0.15s ease;
  }
  .acc-item.open .acc-chevron { transform: rotate(90deg); color: var(--primary); }
  .acc-title-wrap { display: flex; flex-direction: column; gap: 2px; min-width: 0; flex: 1; }
  .acc-title-line { display: flex; align-items: center; gap: 7px; flex-wrap: wrap; }
  .acc-name { font-size: 13.5px; font-weight: 600; color: var(--text); }
  .acc-sub {
    font-family: var(--font-mono); font-size: 11px; color: var(--text-muted);
    overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
  }
  .acc-head-right {
    display: flex; align-items: center; justify-content: flex-end;
    gap: 8px; flex-wrap: wrap; flex-shrink: 0;
  }
  .acc-body {
    display: none; padding: 12px;
    border-top: 1px solid var(--border); background: rgba(20, 28, 28, 0.55);
  }
  .acc-item.open .acc-body { display: block; }
  .chip-row { display: flex; flex-wrap: wrap; gap: 6px; align-items: center; }
  .provider-chip {
    font-family: var(--font-mono); font-size: 10.5px;
    padding: 2px 8px; border-radius: 999px;
    background: rgba(128, 203, 196, 0.1); border: 1px solid var(--border);
    color: var(--secondary);
  }
  .provider-chip.provider-toggle { cursor: pointer; user-select: none; }
  .provider-chip.provider-toggle.active {
    background: rgba(0, 150, 136, 0.24); border-color: var(--primary);
    color: var(--on-primary-container);
  }
  .provider-chip.provider-toggle.inactive {
    background: transparent; border-color: var(--border);
    color: var(--text-muted); opacity: 0.48;
  }
  .model-toolbar {
    display: flex; align-items: center; justify-content: space-between;
    gap: 8px; margin-bottom: 8px; flex-wrap: wrap;
  }
  .model-filter { flex: 1; min-width: 140px; max-width: 240px; padding: 5px 9px; font-size: 12px; }
  .model-chips-box {
    display: flex; flex-wrap: wrap; gap: 6px; max-height: 168px; overflow-y: auto;
    padding: 8px; background: var(--bg); border: 1px solid var(--border);
    border-radius: 10px;
  }
  .model-chip {
    display: inline-flex; align-items: center; gap: 5px;
    padding: 4px 9px; border-radius: 999px;
    border: 1px solid var(--border); background: var(--surface);
    color: var(--text-muted); font-family: var(--font-mono); font-size: 11px;
    cursor: pointer; user-select: none;
  }
  .model-chip:hover { border-color: var(--border-strong); color: var(--text); }
  .model-chip.checked {
    background: var(--primary-container); border-color: var(--primary);
    color: var(--on-primary-container);
  }
  .model-chip input { accent-color: var(--primary); cursor: pointer; margin: 0; }
  .api-form {
    background: var(--bg); border: 1px solid var(--border);
    border-radius: var(--radius-sm); padding: 12px 14px; margin-bottom: 12px;
  }
  .api-form-grid { display: grid; grid-template-columns: 1fr 1.6fr; gap: 10px; }
  .run-list { display: flex; flex-direction: column; gap: 8px; }
  .run-card {
    background: var(--bg); border: 1px solid var(--border);
    border-radius: var(--radius-sm); padding: 11px 13px;
  }
  .run-top {
    display: flex; align-items: center; justify-content: space-between;
    gap: 8px; flex-wrap: wrap;
  }
  .run-meta { display: flex; align-items: center; gap: 7px; flex-wrap: wrap; }
  .run-prompt { margin-top: 6px; font-size: 12.5px; color: var(--secondary); }
  .run-error {
    margin-top: 6px; padding: 7px 10px; border-radius: 8px;
    background: rgba(110, 26, 24, 0.45); border: 1px solid rgba(255, 180, 171, 0.35);
    color: var(--on-error-container); font-family: var(--font-mono); font-size: 11.5px;
  }
  .modal-actions { display: flex; justify-content: flex-end; gap: 8px; margin-top: 16px; }
  .login-actions { display: flex; gap: 8px; align-items: center; }
  .login-actions .btn-primary { flex: 1; }

  /* Logs Tab */
  .logs-shell {
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    display: flex;
    flex-direction: column;
    height: calc(100vh - 130px);
    min-height: 260px;
    overflow: hidden;
  }

  .logs-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 10px 16px;
    border-bottom: 1px solid var(--border);
  }

  .logs-header .field-label { margin-bottom: 0; }

  .logs-header .btn {
    border-radius: 10px;
    padding: 6px 11px;
    font-size: 12px;
  }

  .btn-outlined {
    background: transparent;
    color: var(--text);
    border-color: var(--border-strong);
  }
  .btn-outlined:hover:not(:disabled) {
    background: rgba(128, 203, 196, 0.08);
    border-color: var(--primary);
  }

  .logs-list {
    flex: 1;
    overflow-y: auto;
    padding: 12px 16px;
    font-family: var(--font-mono);
    font-size: 12px;
    -webkit-user-select: text;
    user-select: text;
  }

  @keyframes logRunPulse {
    0%, 100% { opacity: 1; transform: scale(1); }
    50% { opacity: 0.35; transform: scale(0.75); }
  }

  .logs-running-indicator {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    margin-left: 8px;
    padding: 1px 7px;
    border-radius: 999px;
    font-size: 11px;
    font-weight: 700;
    color: #2DD4BF;
    background: rgba(45, 212, 191, 0.14);
    border: 1px solid rgba(45, 212, 191, 0.35);
    vertical-align: middle;
  }

  .log-run-dot {
    display: inline-block;
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: #2DD4BF;
    box-shadow: 0 0 6px rgba(45, 212, 191, 0.8);
    animation: logRunPulse 1.2s ease-in-out infinite;
    flex-shrink: 0;
  }

  .log-line {
    display: flex;
    flex-direction: column;
    padding: 5px 8px;
    margin: 0 -8px;
    border-radius: 6px;
    border-bottom: 1px solid rgba(128, 203, 196, 0.06);
    cursor: pointer;
    transition: background 0.12s ease;
  }

  .log-line.running {
    background: rgba(45, 212, 191, 0.06);
    border-left: 2px solid #2DD4BF;
    padding-left: 6px;
  }

  .log-line:hover {
    background: rgba(128, 203, 196, 0.08);
  }

  .log-line.expanded {
    background: rgba(128, 203, 196, 0.10);
  }

  .log-row-main {
    display: flex;
    align-items: flex-start;
    gap: 8px;
    min-width: 0;
  }

  .log-chevron {
    flex-shrink: 0;
    width: 12px;
    color: var(--text-muted);
    font-size: 10px;
    line-height: 18px;
    text-align: center;
    opacity: 0.7;
    transition: transform 0.14s ease, color 0.12s ease, opacity 0.12s ease;
  }

  .log-chevron.empty {
    opacity: 0;
  }

  .log-line.expanded .log-chevron {
    transform: rotate(90deg);
    color: var(--primary);
    opacity: 1;
  }

  .log-ts { color: var(--text-muted); flex-shrink: 0; line-height: 18px; }
  .log-lvl { font-weight: 700; flex-shrink: 0; line-height: 18px; }
  .log-lvl.INFO { color: var(--primary); }
  .log-lvl.WARN { color: var(--warn); }
  .log-lvl.ERROR { color: var(--error); }
  .log-lvl.DEBUG { color: var(--text-muted); }
  .log-lvl.MCP { color: #34D399; }
  .log-lvl.ORCH { color: #818CF8; }
  .log-lvl.RUN {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    padding: 0 6px;
    border-radius: 4px;
    color: #2DD4BF;
    background: rgba(45, 212, 191, 0.14);
    border: 1px solid rgba(45, 212, 191, 0.35);
    font-size: 11px;
    line-height: 16px;
  }

  .log-msg {
    color: var(--text);
    flex: 1;
    min-width: 0;
    line-height: 18px;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }

  .log-line.expanded .log-msg {
    white-space: pre-wrap;
    word-break: break-word;
    overflow: visible;
    text-overflow: clip;
  }

  .log-details {
    display: none;
    margin: 6px 0 2px 20px;
    padding: 10px 12px;
    border-radius: 6px;
    background: rgba(0, 0, 0, 0.28);
    border: 1px solid var(--border);
    color: var(--text);
    font-family: var(--font-mono);
    font-size: 11.5px;
    line-height: 1.5;
    white-space: pre-wrap;
    word-break: break-word;
    overflow-x: auto;
    -webkit-user-select: text;
    user-select: text;
    cursor: text;
  }

  .log-line.expanded .log-details {
    display: block;
  }

  .log-copy-btn {
    flex-shrink: 0;
    margin-left: 4px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 26px;
    height: 20px;
    padding: 0;
    border-radius: 4px;
    border: 1px solid var(--border);
    background: var(--surface-variant);
    color: var(--text-muted);
    font-family: var(--font-sans);
    font-size: 12px;
    font-weight: 700;
    line-height: 1;
    cursor: pointer;
    opacity: 0.45;
    transition: opacity 0.12s ease, background 0.12s ease, color 0.12s ease, border-color 0.12s ease;
  }

  .log-line:hover .log-copy-btn,
  .log-line.expanded .log-copy-btn,
  .log-copy-btn:focus-visible,
  .log-copy-btn.copied {
    opacity: 1;
  }

  .log-copy-btn:hover {
    background: var(--surface-elevated);
    color: var(--primary);
    border-color: var(--border-strong);
  }

  .log-copy-btn.copied {
    color: var(--online);
    border-color: rgba(34, 197, 94, 0.45);
    background: rgba(34, 197, 94, 0.12);
  }

  @media (max-width: 760px) {
    .grid-2 { grid-template-columns: 1fr; }
    .api-form-grid { grid-template-columns: 1fr; }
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

      <div class="login-actions">
        <button id="btnLoginBack" type="button" class="btn__LOGIN_BACK_HIDDEN__" onclick="loginGoBack()" data-i18n="btnBack">Back</button>
        <button id="loginSubmitBtn" type="submit" class="btn btn-primary btn-block">__LOGIN_BTN_LABEL__</button>
      </div>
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
        <button type="button" class="nav-tab" data-tab="logs" onclick="switchTab('logs')">
          <span data-i18n="tabLogs">Logs</span>
          <span id="logCountBadge" class="tab-badge">0</span>
        </button>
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
            <button type="button" id="btnClear2fa" class="btn btn-danger__CLEAR_2FA_HIDDEN__" onclick="clearTwoFactor()" data-i18n="btnDisable2fa">Disable 2FA</button>
          </div>
        </div>
      </div>
    </section>

    <!-- Tab 2: Orchestrator -->
    <section id="tab-orchestrator" class="orch-stack hidden">
      <!-- 1. Master Hero Card -->
      <div class="card">
        <div class="card-head" style="margin-bottom:0;">
          <div>
            <div style="display:flex;align-items:center;gap:10px;flex-wrap:wrap;">
              <span id="orchStatusPill" class="pill off">OFF</span>
              <span class="card-title" data-i18n="orchTitle">Orchestrator Mode</span>
            </div>
            <div id="orchHeroSummary" class="card-sub hidden">0 harnesses · 0 APIs · 0 models</div>
          </div>
          <div class="orch-hero-right">
            <div class="orch-master-toggle">
              <span id="orchMasterLabel" class="orch-master-label">OFF</span>
              <label class="switch" title="Orchestrator Mode">
                <input id="chkOrchEnabled" type="checkbox" onchange="toggleOrchEnabled(this.checked)">
                <span class="slider"></span>
              </label>
            </div>
            <button type="button" id="btnScanMachine" class="btn btn-tonal hidden" onclick="scanHarnesses()" data-i18n="btnScanMachine">Scan Machine</button>
          </div>
        </div>

        <div id="orchMaxParallelRow" class="control-row hidden" style="margin-top:12px;">
          <div>
            <div class="control-row-title" data-i18n="labelMaxParallel">Max Parallel Runs</div>
            <div class="control-row-sub" data-i18n="subMaxParallel">Concurrent subagent runs allowed (1–8, applies immediately)</div>
          </div>
          <select id="selOrchMaxParallel" class="select-input input-mono" style="width:auto;min-width:78px;" aria-label="Max Parallel Runs" onchange="setMaxParallel(this.value)">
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

        <div id="orchZeroModelsBanner" class="banner banner-warn hidden" style="margin-top:12px;margin-bottom:0;">
          <span data-i18n="orchZeroModelsWarn">Orchestrator is ON, but 0 models are enabled. Enable at least one CLI harness or API endpoint with models below.</span>
        </div>
      </div>

      <!-- 2-4. Orchestrator Body (hidden while Orchestrator Mode is OFF) -->
      <div id="orchEnabledBody" class="orch-stack hidden">
        <!-- 2. Installed CLI Harnesses Accordion Card -->
        <div class="card">
          <div class="card-head">
            <span class="card-title" data-i18n="orchCliTitle">Installed CLI Harnesses</span>
            <div class="input-row" style="flex-wrap:wrap;">
              <label class="orch-toggle-chip">
                <input id="chkShowUndetected" type="checkbox" onchange="toggleShowUndetected(this.checked)">
                <span data-i18n="labelShowUndetected">Show undetected</span>
              </label>
              <span id="orchCliCountBadge" class="brand-tag">0</span>
              <button type="button" class="btn btn-sm" onclick="openCustomCliModal()" data-i18n="orchAddCustomCli">+ Add Custom CLI</button>
            </div>
          </div>
          <div id="orchHarnessesList" class="accordion-list"></div>
        </div>

        <!-- 3. Custom API Endpoints Card -->
        <div class="card">
          <div class="card-head">
            <span class="card-title" data-i18n="orchApiTitle">Custom API Endpoints</span>
            <span id="orchApiCountBadge" class="brand-tag">0</span>
          </div>

          <div class="api-form">
            <div class="card-head" style="margin-bottom:8px;">
              <span id="apiFormHeading" class="field-label" style="margin-bottom:0;color:var(--text);" data-i18n="orchAddEndpointTitle">Add OpenAI-Compatible Endpoint</span>
              <button id="btnApiFormReset" type="button" class="btn btn-sm hidden" onclick="resetApiForm()" data-i18n="orchCancelEdit">Cancel Edit</button>
            </div>
            <input id="apiEditId" type="hidden" value="">
            <div class="api-form-grid">
              <div class="field" style="margin-bottom:10px;">
                <label class="field-label" for="apiName" data-i18n="orchNameLabel">Name</label>
                <input id="apiName" class="input" type="text" placeholder="Local Ollama / OpenRouter">
              </div>
              <div class="field" style="margin-bottom:10px;">
                <label class="field-label" for="apiBaseUrl" data-i18n="orchBaseUrlLabel">Base URL</label>
                <input id="apiBaseUrl" class="input input-mono" type="text" placeholder="https://api.openai.com/v1 or http://127.0.0.1:11434/v1">
              </div>
            </div>

            <div class="field" style="margin-bottom:10px;">
              <label class="field-label" for="apiKey" data-i18n="orchApiKeyLabel">API Key (optional for localhost)</label>
              <div class="input-row">
                <input id="apiKey" class="input input-mono" type="password" placeholder="sk-..." autocomplete="off">
                <button id="btnToggleApiKey" type="button" class="btn btn-sm" onclick="toggleApiKeyVis()" data-i18n="btnReveal">Reveal</button>
              </div>
            </div>

            <div id="apiFetchedModelsWrap" class="field hidden" style="margin-bottom:10px;">
              <div class="model-toolbar">
                <span class="field-label" style="margin-bottom:0;" data-i18n="orchAllowedModelsLabel">Allowed Models</span>
                <div class="input-row">
                  <button type="button" class="btn btn-sm" onclick="setFormModelsAll(true)" data-i18n="orchSelectAll">Select All</button>
                  <button type="button" class="btn btn-sm" onclick="setFormModelsAll(false)" data-i18n="orchClearSel">Clear</button>
                </div>
              </div>
              <div id="apiFormModelsBox" class="model-chips-box"></div>
            </div>

            <div class="input-row" style="margin-top:10px;flex-wrap:wrap;">
              <button id="btnFetchFormModels" type="button" class="btn btn-sm" onclick="fetchFormEndpointModels()" data-i18n="orchFetchModels">Fetch Models (GET /models)</button>
              <button id="btnTestFormEndpoint" type="button" class="btn btn-sm hidden" onclick="testEditedEndpoint()" data-i18n="orchTestEndpoint">Test</button>
              <button type="button" class="btn btn-primary btn-sm" onclick="saveApiEndpointForm()" data-i18n="orchSaveEndpoint">Save</button>
            </div>
          </div>

          <div id="orchEndpointsList" class="accordion-list"></div>
        </div>

        <!-- 4. Live Subagent Monitor Card -->
        <div class="card">
          <div class="card-head">
            <span class="card-title" data-i18n="orchRunsTitle">Live Subagent Monitor</span>
            <div class="input-row">
              <span id="orchRunsCountBadge" class="brand-tag">0</span>
              <button id="btnClearFinishedRuns" type="button" class="btn btn-sm" onclick="clearFinishedRuns()" data-i18n="orchClearFinished">Clear Finished</button>
            </div>
          </div>
          <div id="orchRunsList" class="run-list"></div>
        </div>
      </div>
    </section>

    <!-- Tab 3: Logs -->
    <section id="tab-logs" class="stack hidden">
      <div class="logs-shell">
        <div class="logs-header">
          <span id="logsSummary" class="field-label">0 events</span>
          <div class="input-row">
            <button type="button" class="btn btn-outlined btn-sm" data-i18n="copyLogs" onclick="copyAllLogs()">Copy Logs</button>
            <button type="button" class="btn btn-outlined btn-sm" data-i18n="clear" onclick="clearLogs()">Clear</button>
          </div>
        </div>
        <div id="logsList" class="logs-list"></div>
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

<!-- Custom CLI Modal Dialog -->
<div id="customCliModal" class="modal-backdrop hidden" onclick="if(event.target===this) closeCustomCliModal()" role="dialog" aria-modal="true" aria-labelledby="customCliModalTitle">
  <div class="modal" style="max-width:520px;" onclick="event.stopPropagation()">
    <div class="modal-head">
      <h2 id="customCliModalTitle" class="card-title" style="font-size:17px;" data-i18n="orchCustomCliModalTitle">Add Custom CLI Harness</h2>
      <button type="button" class="modal-close" onclick="closeCustomCliModal()" aria-label="Close">&times;</button>
    </div>

    <div class="field">
      <label class="field-label" for="cliName" data-i18n="orchNameLabel">Name</label>
      <input id="cliName" class="input" type="text" placeholder="My Agent CLI">
    </div>

    <div class="field">
      <label class="field-label" for="cliCommand" data-i18n="orchCommandLabel">Executable / Path</label>
      <input id="cliCommand" class="input input-mono" type="text" placeholder="my-agent or /usr/local/bin/agent">
    </div>

    <div class="field">
      <label class="field-label" for="cliArgs" data-i18n="orchArgsLabel">Args Template (space-separated, supports {prompt} &amp; {model})</label>
      <input id="cliArgs" class="input input-mono" type="text" placeholder="--model {model} --prompt {prompt}">
    </div>

    <div class="field">
      <label class="field-label" for="cliModels" data-i18n="orchModelsCsvLabel">Models (comma-separated, optional)</label>
      <input id="cliModels" class="input input-mono" type="text" placeholder="model-a, model-b">
    </div>

    <div class="control-row" style="border-top:none;padding-top:0;">
      <div>
        <div class="control-row-title" data-i18n="orchStdinTitle">Pass prompt via STDIN</div>
        <div class="control-row-sub" data-i18n="orchStdinSub">Pipe the prompt to stdin instead of {prompt} argument</div>
      </div>
      <label class="switch">
        <input id="cliStdin" type="checkbox">
        <span class="slider"></span>
      </label>
    </div>

    <div class="modal-actions">
      <button type="button" class="btn btn-sm" onclick="closeCustomCliModal()" data-i18n="btnClose">Close</button>
      <button type="button" class="btn btn-primary btn-sm" onclick="submitCustomCli()" data-i18n="orchAddBtn">Add</button>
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
      btnBack: "Back",
      btnClose: "Close",
      btnReveal: "Reveal",
      btnHide: "Hide",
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
      orchOn: "ON",
      orchOff: "OFF",
      labelMaxParallel: "Max Parallel Runs",
      subMaxParallel: "Concurrent subagent runs allowed (1–8, applies immediately)",
      orchZeroModelsWarn: "Orchestrator is ON, but 0 models are enabled. Enable at least one CLI harness or API endpoint with models below.",
      orchCliTitle: "Installed CLI Harnesses",
      labelShowUndetected: "Show undetected",
      orchAddCustomCli: "+ Add Custom CLI",
      orchCustomCliModalTitle: "Add Custom CLI Harness",
      orchCommandLabel: "Executable / Path",
      orchArgsLabel: "Args Template (space-separated, supports {prompt} & {model})",
      orchModelsCsvLabel: "Models (comma-separated, optional)",
      orchStdinTitle: "Pass prompt via STDIN",
      orchStdinSub: "Pipe the prompt to stdin instead of {prompt} argument",
      orchAddBtn: "Add",
      orchNoHarnesses: "No CLI harnesses detected yet. Click \"Scan Machine\" to discover installed tools.",
      orchDetected: "Detected",
      orchNotFound: "Not found",
      orchNotFoundInPath: "Not found in PATH",
      orchCustomBadge: "Custom",
      orchProvidersLabel: "Providers",
      orchAllowedModelsLabel: "Allowed Models",
      orchFilterModelsPlaceholder: "Filter models…",
      orchSelectAll: "Select All",
      orchClearSel: "Clear",
      orchNoModels: "No models discovered yet",
      orchDefaultModelLabel: "Default Model",
      orchAutoModel: "Auto (first allowed)",
      orchDelete: "Delete",
      orchApiTitle: "Custom API Endpoints",
      orchAddEndpointTitle: "Add OpenAI-Compatible Endpoint",
      orchEditEndpointTitle: "Edit API Endpoint",
      orchCancelEdit: "Cancel Edit",
      orchNameLabel: "Name",
      orchBaseUrlLabel: "Base URL",
      orchApiKeyLabel: "API Key (optional for localhost)",
      orchApiKeyKeepHint: "Leave blank to keep existing key",
      orchFetchModels: "Fetch Models (GET /models)",
      orchFetching: "Fetching…",
      orchTestEndpoint: "Test",
      orchTesting: "Testing…",
      orchSaveEndpoint: "Save",
      orchEdit: "Edit",
      orchNoEndpoints: "No custom API endpoints configured yet.",
      orchUntested: "Untested",
      orchTestFail: "Failed",
      orchRunsTitle: "Live Subagent Monitor",
      orchClearFinished: "Clear Finished",
      orchNoRuns: "No subagent runs yet. Dispatch tasks via MCP orchestrator_dispatch.",
      orchCancelRun: "Cancel",
      orchNoOutputYet: "(no output yet)",
      toastCliRequired: "Name and executable command are required.",
      toastApiRequired: "Name and Base URL are required.",
      toastModelsFetched: "Models fetched:",
      toastTestOk: "Endpoint connection OK",
      logsTitle: "Recent MCP Tool Calls",
      logsSub: "Live audit trail of tool invocations on this node",
      copyLogs: "Copy Logs",
      clear: "Clear",
      labelLogs: "Logs",
      toastCopiedSuffix: " copied",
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
      btnBack: "Назад",
      btnClose: "Закрыть",
      btnReveal: "Показать",
      btnHide: "Скрыть",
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
      orchOn: "ВКЛ",
      orchOff: "ВЫКЛ",
      labelMaxParallel: "Макс. параллельных запусков",
      subMaxParallel: "Одновременных субагентов (1–8, применяется сразу)",
      orchZeroModelsWarn: "Оркестратор включён, но выбрано 0 моделей. Включите хотя бы один CLI-агент или API-эндпоинт с моделями ниже.",
      orchCliTitle: "Установленные CLI-агенты",
      labelShowUndetected: "Показать ненайденные",
      orchAddCustomCli: "+ Добавить CLI",
      orchCustomCliModalTitle: "Добавить свой CLI-агент",
      orchCommandLabel: "Команда / путь к файлу",
      orchArgsLabel: "Шаблон аргументов (через пробел, доступны {prompt} и {model})",
      orchModelsCsvLabel: "Модели (через запятую, опционально)",
      orchStdinTitle: "Передавать промпт через STDIN",
      orchStdinSub: "Отправлять текст в stdin вместо аргумента {prompt}",
      orchAddBtn: "Добавить",
      orchNoHarnesses: "CLI-агенты пока не найдены. Нажмите «Сканировать ПК» для поиска установленных утилит.",
      orchDetected: "Найден",
      orchNotFound: "Не найден",
      orchNotFoundInPath: "Не найден в PATH",
      orchCustomBadge: "Свой",
      orchProvidersLabel: "Провайдеры",
      orchAllowedModelsLabel: "Разрешённые модели",
      orchFilterModelsPlaceholder: "Фильтр моделей…",
      orchSelectAll: "Выбрать все",
      orchClearSel: "Сбросить",
      orchNoModels: "Модели не обнаружены",
      orchDefaultModelLabel: "Модель по умолчанию",
      orchAutoModel: "Авто (первая из разрешённых)",
      orchDelete: "Удалить",
      orchApiTitle: "Пользовательские API-эндпоинты",
      orchAddEndpointTitle: "Добавить OpenAI-совместимый API",
      orchEditEndpointTitle: "Редактировать API-эндпоинт",
      orchCancelEdit: "Отмена",
      orchNameLabel: "Название",
      orchBaseUrlLabel: "Base URL",
      orchApiKeyLabel: "API-ключ (опционально для localhost)",
      orchApiKeyKeepHint: "Оставьте пустым, чтобы сохранить текущий ключ",
      orchFetchModels: "Загрузить модели (GET /models)",
      orchFetching: "Загрузка…",
      orchTestEndpoint: "Тест",
      orchTesting: "Проверка…",
      orchSaveEndpoint: "Сохранить",
      orchEdit: "Изменить",
      orchNoEndpoints: "Пользовательские API-эндпоинты ещё не добавлены.",
      orchUntested: "Не проверен",
      orchTestFail: "Ошибка",
      orchRunsTitle: "Монитор субагентов",
      orchClearFinished: "Очистить завершённые",
      orchNoRuns: "Запусков субагентов пока нет. Отправляйте задачи через MCP orchestrator_dispatch.",
      orchCancelRun: "Отменить",
      orchNoOutputYet: "(вывода пока нет)",
      toastCliRequired: "Укажите название и исполняемую команду.",
      toastApiRequired: "Укажите название и Base URL.",
      toastModelsFetched: "Загружено моделей:",
      toastTestOk: "Подключение к эндпоинту успешно",
      logsTitle: "Недавние вызовы MCP-инструментов",
      logsSub: "Журнал вызовов инструментов на этом узле",
      copyLogs: "Копировать логи",
      clear: "Очистить",
      labelLogs: "Логи",
      toastCopiedSuffix: " — скопировано",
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
  let sigHarnesses = "";
  let sigEndpoints = "";
  let sigRuns = "";
  let sigLogs = "";
  const openHarnesses = new Set();
  const openEndpoints = new Set();
  const harnessFilters = {};
  const harnessDisabledProviders = {};
  let apiKeyVisible = false;
  let formAvailableModels = [];
  let formSelectedModels = new Set();
  let fetchingModels = false;
  let testingEndpointId = "";
  const expandedRuns = new Set();
  const expandedLogs = new Set();
  const copiedLogTimers = new Map();
  let renderedLogEntries = [];

  function t(key) {
    const dict = I18N[currentLang] || I18N.en;
    return dict[key] !== undefined ? dict[key] : (I18N.en[key] || key);
  }

  function ruPlural(n, one, few, many) {
    const mod100 = Math.abs(n) % 100;
    const mod10 = mod100 % 10;
    if (mod100 > 10 && mod100 < 20) return many;
    if (mod10 === 1) return one;
    if (mod10 >= 2 && mod10 <= 4) return few;
    return many;
  }

  function formatEventsCount(n) {
    if (currentLang === "ru") {
      return n + " " + ruPlural(n, "событие", "события", "событий");
    }
    return n + (n === 1 ? " event" : " events");
  }

  function formatRunningCount(n) {
    if (currentLang === "ru") {
      return n + " " + (n === 1 ? "выполняется" : "выполняются");
    }
    return n + " running";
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
    sigHarnesses = "";
    sigEndpoints = "";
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
    const isStep2 = Boolean(appState.tokenVerified && appState.twoFactorEnabled);
    const h = document.getElementById("loginHeading");
    const sub = document.getElementById("loginSubtitle");
    const btn = document.getElementById("loginSubmitBtn");
    const backBtn = document.getElementById("btnLoginBack");
    const tokenRow = document.getElementById("loginTokenRow");
    const pwdRow = document.getElementById("loginPasswordRow");
    if (h) h.textContent = isStep2 ? t("loginHeading2fa") : t("loginHeadingDefault");
    if (sub) sub.textContent = isStep2 ? t("loginSub2fa") : t("loginSubDefault");
    if (btn) btn.textContent = isStep2 ? t("loginBtn2fa") : t("loginBtnDefault");
    if (tokenRow) tokenRow.classList.toggle("hidden", isStep2 || appState.noAuth);
    if (pwdRow) pwdRow.classList.toggle("hidden", !isStep2);
    if (backBtn) backBtn.classList.toggle("hidden", !isStep2);
    const tokenInput = document.getElementById("loginToken");
    if (tokenInput && capturedUrlToken && !tokenInput.value) {
      tokenInput.value = capturedUrlToken;
    }
  }

  function loginGoBack() {
    appState.tokenVerified = false;
    const pwdInput = document.getElementById("loginPassword");
    if (pwdInput) pwdInput.value = "";
    const errEl = document.getElementById("loginError");
    if (errEl) errEl.classList.add("hidden");
    renderLoginGate();
    const tokenInput = document.getElementById("loginToken");
    if (tokenInput) tokenInput.focus();
  }
  window.loginGoBack = loginGoBack;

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
    const isStep2 = Boolean(appState.tokenVerified && appState.twoFactorEnabled);
    const tokenVal = isStep2
      ? capturedUrlToken
      : (tokenInput ? tokenInput.value.trim() : "");
    const pwdVal = isStep2 ? (pwdInput ? pwdInput.value : "") : "";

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
        if (!appState.tokenVerified && res.status === 401 && body && body.two_factor_required && body.token_verified) {
          capturedUrlToken = tokenVal;
          appState.twoFactorEnabled = true;
          appState.tokenVerified = true;
          renderLoginGate();
          errEl.classList.add("hidden");
          if (pwdInput) {
            pwdInput.value = "";
            pwdInput.focus();
          }
          return;
        }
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

  function unionModels(a, b) {
    const out = [];
    const seen = new Set();
    (a || []).concat(b || []).forEach(function (m) {
      if (m && !seen.has(m)) {
        seen.add(m);
        out.push(m);
      }
    });
    return out;
  }

  function effectiveModelCount(item) {
    if (!item) return 0;
    const allowed = Array.isArray(item.allowed_models) ? item.allowed_models.length : 0;
    if (allowed > 0) return allowed;
    const disc = Array.isArray(item.discovered_models) ? item.discovered_models.length : 0;
    if (disc > 0) return disc;
    return item.default_model ? 1 : 0;
  }

  function formatOrchSummary(harnessesCount, apisCount, modelsCount) {
    if (currentLang === "ru") {
      return harnessesCount + " CLI · " + apisCount + " API · " + modelsCount + " мод.";
    }
    return harnessesCount + " harnesses · " + apisCount + " APIs · " + modelsCount + " models";
  }

  function formatCacheAge(tsMs) {
    if (!tsMs) return "";
    const diffSec = Math.max(0, Math.floor((Date.now() - tsMs) / 1000));
    if (diffSec < 60) return currentLang === "ru" ? "обновлено только что" : "updated just now";
    const mins = Math.floor(diffSec / 60);
    if (mins < 60) return currentLang === "ru" ? ("обновлено " + mins + "м назад") : ("updated " + mins + "m ago");
    const hrs = Math.floor(mins / 60);
    if (hrs < 48) return currentLang === "ru" ? ("обновлено " + hrs + "ч назад") : ("updated " + hrs + "h ago");
    const days = Math.floor(hrs / 24);
    return currentLang === "ru" ? ("обновлено " + days + "д назад") : ("updated " + days + "d ago");
  }

  function findHarness(id) {
    const list = appState.orchestrator && Array.isArray(appState.orchestrator.cli_harnesses)
      ? appState.orchestrator.cli_harnesses
      : [];
    return list.find(function (h) { return h.id === id; }) || null;
  }

  function findEndpoint(id) {
    const list = appState.orchestrator && Array.isArray(appState.orchestrator.api_endpoints)
      ? appState.orchestrator.api_endpoints
      : [];
    return list.find(function (e) { return e.id === id; }) || null;
  }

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
      await postControl({ action: "orchestrator", op: "update_settings", max_parallel_runs: n });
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

  async function sendHarnessUpdate(h, overrides) {
    if (!h) return;
    const payload = Object.assign({
      action: "orchestrator",
      op: "update_harness",
      id: h.id,
      enabled: Boolean(h.enabled),
      allowed_models: (h.allowed_models || []).slice(),
      default_model: h.default_model || null,
      role: h.role || "coding"
    }, overrides || {});
    try {
      await postControl(payload);
      await fetchState(true);
    } catch (e) {
      showToast(e.message);
      await fetchState(true);
    }
  }

  function toggleShowUndetected(checked) {
    showUndetected = Boolean(checked);
    sigHarnesses = "";
    renderHarnessesList();
  }
  window.toggleShowUndetected = toggleShowUndetected;

  function toggleHarnessOpen(id) {
    if (openHarnesses.has(id)) openHarnesses.delete(id);
    else openHarnesses.add(id);
    sigHarnesses = "";
    renderHarnessesList();
  }
  window.toggleHarnessOpen = toggleHarnessOpen;

  function toggleHarnessEnabled(id, enabled) {
    sendHarnessUpdate(findHarness(id), { enabled: Boolean(enabled) });
  }
  window.toggleHarnessEnabled = toggleHarnessEnabled;

  function getModelProvider(h, model) {
    const slash = model.indexOf("/");
    if (slash > 0) return model.slice(0, slash);
    const provs = (h && Array.isArray(h.providers)) ? h.providers : [];
    if (provs.indexOf("deepseek") >= 0) return "deepseek";
    if (provs.indexOf("github-copilot") >= 0) return "github-copilot";
    return provs[0] || "";
  }

  function isModelVisibleForHarness(h, model) {
    const q = (harnessFilters[h.id] || "").trim().toLowerCase();
    if (q && model.toLowerCase().indexOf(q) === -1) return false;
    const disabled = harnessDisabledProviders[h.id];
    if (disabled && disabled.size > 0) {
      const prov = getModelProvider(h, model);
      if (prov && disabled.has(prov)) return false;
    }
    return true;
  }

  function toggleHarnessProvider(id, provider) {
    if (!harnessDisabledProviders[id]) harnessDisabledProviders[id] = new Set();
    const disabled = harnessDisabledProviders[id];
    if (disabled.has(provider)) disabled.delete(provider);
    else disabled.add(provider);
    sigHarnesses = "";
    renderHarnessesList();
  }
  window.toggleHarnessProvider = toggleHarnessProvider;

  function toggleHarnessModel(id, model, checked) {
    const h = findHarness(id);
    if (!h) return;
    const set = new Set(h.allowed_models || []);
    if (checked) set.add(model);
    else set.delete(model);
    const allowed = Array.from(set);
    let defModel = h.default_model || null;
    if (defModel && allowed.length && !set.has(defModel)) {
      defModel = allowed[0];
    }
    const patch = { allowed_models: allowed, default_model: defModel };
    if (checked && allowed.length > 0 && !h.enabled) {
      patch.enabled = true;
    }
    sendHarnessUpdate(h, patch);
  }
  window.toggleHarnessModel = toggleHarnessModel;

  function setHarnessModelsAll(id, selectAll) {
    const h = findHarness(id);
    if (!h) return;
    const all = unionModels(h.discovered_models, h.allowed_models);
    const visible = all.filter(function (m) { return isModelVisibleForHarness(h, m); });
    const set = new Set(h.allowed_models || []);
    if (selectAll) {
      visible.forEach(function (m) { set.add(m); });
    } else {
      visible.forEach(function (m) { set.delete(m); });
    }
    const allowed = Array.from(set);
    const defModel = allowed.length
      ? (h.default_model && set.has(h.default_model) ? h.default_model : allowed[0])
      : null;
    const patch = { allowed_models: allowed, default_model: defModel };
    if (selectAll && allowed.length > 0 && !h.enabled) {
      patch.enabled = true;
    }
    sendHarnessUpdate(h, patch);
  }
  window.setHarnessModelsAll = setHarnessModelsAll;

  function onHarnessFilterInput(id, value) {
    harnessFilters[id] = value || "";
    const h = findHarness(id);
    const box = document.getElementById("h-models-" + encodeURIComponent(id));
    if (!box || !h) return;
    box.querySelectorAll(".model-chip").forEach(function (chip) {
      const m = chip.getAttribute("data-model") || "";
      chip.classList.toggle("hidden", !isModelVisibleForHarness(h, m));
    });
  }
  window.onHarnessFilterInput = onHarnessFilterInput;

  function setHarnessDefaultModel(id, model) {
    sendHarnessUpdate(findHarness(id), { default_model: model || null });
  }
  window.setHarnessDefaultModel = setHarnessDefaultModel;

  async function removeCustomHarness(id) {
    try {
      await postControl({ action: "orchestrator", op: "remove_custom_harness", id: id });
      await fetchState(true);
    } catch (e) { showToast(e.message); }
  }
  window.removeCustomHarness = removeCustomHarness;

  function openCustomCliModal() {
    document.getElementById("cliName").value = "";
    document.getElementById("cliCommand").value = "";
    document.getElementById("cliArgs").value = "";
    document.getElementById("cliModels").value = "";
    document.getElementById("cliStdin").checked = false;
    document.getElementById("customCliModal").classList.remove("hidden");
  }
  window.openCustomCliModal = openCustomCliModal;

  function closeCustomCliModal() {
    const el = document.getElementById("customCliModal");
    if (el) el.classList.add("hidden");
  }
  window.closeCustomCliModal = closeCustomCliModal;

  async function submitCustomCli() {
    const name = document.getElementById("cliName").value.trim();
    const command = document.getElementById("cliCommand").value.trim();
    if (!name || !command) {
      showToast(t("toastCliRequired"));
      return;
    }
    const argsRaw = document.getElementById("cliArgs").value.trim();
    const args_template = argsRaw ? argsRaw.split(/\s+/).filter(Boolean) : [];
    const modelsRaw = document.getElementById("cliModels").value.trim();
    const models = modelsRaw ? modelsRaw.split(/[,\n]+/).map(function (s) { return s.trim(); }).filter(Boolean) : [];
    const prompt_via_stdin = Boolean(document.getElementById("cliStdin").checked);
    try {
      await postControl({
        action: "orchestrator",
        op: "add_custom_harness",
        name: name,
        command: command,
        args_template: args_template,
        models: models,
        role: "coding",
        prompt_via_stdin: prompt_via_stdin
      });
      closeCustomCliModal();
      await fetchState(true);
    } catch (e) {
      showToast(e.message);
    }
  }
  window.submitCustomCli = submitCustomCli;

  function toggleApiKeyVis() {
    apiKeyVisible = !apiKeyVisible;
    const inp = document.getElementById("apiKey");
    const btn = document.getElementById("btnToggleApiKey");
    if (inp) inp.type = apiKeyVisible ? "text" : "password";
    if (btn) btn.textContent = apiKeyVisible ? t("btnHide") : t("btnReveal");
  }
  window.toggleApiKeyVis = toggleApiKeyVis;

  function renderFormModelsBox() {
    const wrap = document.getElementById("apiFetchedModelsWrap");
    const box = document.getElementById("apiFormModelsBox");
    if (!wrap || !box) return;
    wrap.classList.toggle("hidden", formAvailableModels.length === 0);
    box.innerHTML = formAvailableModels.map(function (m) {
      const checked = formSelectedModels.has(m);
      return '<label class="model-chip ' + (checked ? "checked" : "") + '" data-model="' + escHtml(m) + '">' +
        '<input type="checkbox"' + (checked ? " checked" : "") + ' onchange="toggleFormModel(' + escHtml(JSON.stringify(m)) + ', this.checked)">' +
        '<span>' + escHtml(m) + "</span></label>";
    }).join("");
  }

  function toggleFormModel(model, checked) {
    if (checked) formSelectedModels.add(model);
    else formSelectedModels.delete(model);
    renderFormModelsBox();
  }
  window.toggleFormModel = toggleFormModel;

  function setFormModelsAll(selectAll) {
    formSelectedModels = selectAll ? new Set(formAvailableModels) : new Set();
    renderFormModelsBox();
  }
  window.setFormModelsAll = setFormModelsAll;

  async function fetchFormEndpointModels() {
    const idVal = document.getElementById("apiEditId").value.trim();
    const base_url = document.getElementById("apiBaseUrl").value.trim();
    const keyRaw = document.getElementById("apiKey").value.trim();
    if (!base_url && !idVal) {
      showToast(t("toastApiRequired"));
      return;
    }
    const btn = document.getElementById("btnFetchFormModels");
    fetchingModels = true;
    if (btn) { btn.disabled = true; btn.textContent = t("orchFetching"); }
    try {
      const res = await postControl({
        action: "orchestrator",
        op: "fetch_endpoint_models",
        id: idVal || null,
        base_url: base_url,
        api_key: keyRaw ? keyRaw : null
      });
      const fetched = (res && Array.isArray(res.models))
        ? res.models
        : ((res && res.result && Array.isArray(res.result.models)) ? res.result.models : []);
      if (fetched.length > 0) {
        if (!idVal) {
          formAvailableModels = fetched.slice();
          formSelectedModels = new Set(fetched);
        } else {
          const existing = findEndpoint(idVal);
          const prevSelected = new Set(formSelectedModels);
          formAvailableModels = unionModels(fetched, Array.from(prevSelected));
          if (prevSelected.size === 0 && existing && Array.isArray(existing.allowed_models) && existing.allowed_models.length) {
            formSelectedModels = new Set(existing.allowed_models);
          } else if (prevSelected.size === 0) {
            formSelectedModels = new Set(fetched);
          }
        }
        renderFormModelsBox();
        showToast(t("toastModelsFetched") + " " + fetched.length);
      }
      await fetchState(true);
    } catch (e) {
      showToast(e.message);
    } finally {
      fetchingModels = false;
      if (btn) { btn.disabled = false; btn.textContent = t("orchFetchModels"); }
      sigEndpoints = "";
      renderEndpointsList();
    }
  }
  window.fetchFormEndpointModels = fetchFormEndpointModels;

  async function testSavedEndpoint(id) {
    if (!id) return;
    testingEndpointId = id;
    sigEndpoints = "";
    renderEndpointsList();
    try {
      const res = await postControl({ action: "orchestrator", op: "test_api_endpoint", id: id });
      showToast((res && res.message) ? res.message : t("toastTestOk"));
      await fetchState(true);
    } catch (e) {
      showToast(e.message);
      await fetchState(true);
    } finally {
      testingEndpointId = "";
      sigEndpoints = "";
      renderEndpointsList();
    }
  }
  window.testSavedEndpoint = testSavedEndpoint;

  function testEditedEndpoint() {
    const idVal = document.getElementById("apiEditId").value.trim();
    if (idVal) testSavedEndpoint(idVal);
  }
  window.testEditedEndpoint = testEditedEndpoint;

  async function saveApiEndpointForm() {
    const idVal = document.getElementById("apiEditId").value.trim();
    const name = document.getElementById("apiName").value.trim();
    const base_url = document.getElementById("apiBaseUrl").value.trim();
    if (!name || !base_url) {
      showToast(t("toastApiRequired"));
      return;
    }
    const keyRaw = document.getElementById("apiKey").value.trim();
    const allowed_models = Array.from(formSelectedModels);
    const existing = idVal ? findEndpoint(idVal) : null;
    try {
      await postControl({
        action: "orchestrator",
        op: "upsert_api_endpoint",
        id: idVal || null,
        name: name,
        base_url: base_url,
        api_key: keyRaw ? keyRaw : null,
        enabled: existing ? Boolean(existing.enabled) : true,
        allowed_models: allowed_models,
        default_model: existing ? (existing.default_model || null) : null,
        role: existing ? (existing.role || "coding") : "coding"
      });
      resetApiForm();
      await fetchState(true);
    } catch (e) {
      showToast(e.message);
    }
  }
  window.saveApiEndpointForm = saveApiEndpointForm;

  function editApiEndpoint(id) {
    const ep = findEndpoint(id);
    if (!ep) return;
    document.getElementById("apiEditId").value = ep.id;
    document.getElementById("apiName").value = ep.name || "";
    document.getElementById("apiBaseUrl").value = ep.base_url || "";
    const keyInput = document.getElementById("apiKey");
    keyInput.value = "";
    keyInput.placeholder = ep.has_api_key
      ? ((ep.api_key_hint || "****") + " — " + t("orchApiKeyKeepHint"))
      : "sk-...";
    formAvailableModels = unionModels(ep.discovered_models, ep.allowed_models);
    formSelectedModels = new Set(ep.allowed_models || []);
    renderFormModelsBox();
    document.getElementById("apiFormHeading").textContent = t("orchEditEndpointTitle");
    document.getElementById("btnApiFormReset").classList.remove("hidden");
    document.getElementById("btnTestFormEndpoint").classList.remove("hidden");
  }
  window.editApiEndpoint = editApiEndpoint;

  function resetApiForm() {
    document.getElementById("apiEditId").value = "";
    document.getElementById("apiName").value = "";
    document.getElementById("apiBaseUrl").value = "";
    const keyInput = document.getElementById("apiKey");
    keyInput.value = "";
    keyInput.placeholder = "sk-...";
    formAvailableModels = [];
    formSelectedModels = new Set();
    renderFormModelsBox();
    document.getElementById("apiFormHeading").textContent = t("orchAddEndpointTitle");
    document.getElementById("btnApiFormReset").classList.add("hidden");
    document.getElementById("btnTestFormEndpoint").classList.add("hidden");
  }
  window.resetApiForm = resetApiForm;

  async function sendEndpointUpdate(ep, overrides) {
    if (!ep) return;
    const payload = Object.assign({
      action: "orchestrator",
      op: "upsert_api_endpoint",
      id: ep.id,
      name: ep.name,
      base_url: ep.base_url,
      api_key: null,
      enabled: Boolean(ep.enabled),
      allowed_models: (ep.allowed_models || []).slice(),
      default_model: ep.default_model || null,
      role: ep.role || "coding"
    }, overrides || {});
    try {
      await postControl(payload);
      await fetchState(true);
    } catch (e) {
      showToast(e.message);
      await fetchState(true);
    }
  }

  function toggleEndpointOpen(id) {
    if (openEndpoints.has(id)) openEndpoints.delete(id);
    else openEndpoints.add(id);
    sigEndpoints = "";
    renderEndpointsList();
  }
  window.toggleEndpointOpen = toggleEndpointOpen;

  function toggleEndpointEnabled(id, enabled) {
    sendEndpointUpdate(findEndpoint(id), { enabled: Boolean(enabled) });
  }
  window.toggleEndpointEnabled = toggleEndpointEnabled;

  function toggleEndpointModel(id, model, checked) {
    const ep = findEndpoint(id);
    if (!ep) return;
    const set = new Set(ep.allowed_models || []);
    if (checked) set.add(model);
    else set.delete(model);
    const allowed = Array.from(set);
    let defModel = ep.default_model || null;
    if (defModel && allowed.length && !set.has(defModel)) {
      defModel = allowed[0];
    }
    sendEndpointUpdate(ep, { allowed_models: allowed, default_model: defModel });
  }
  window.toggleEndpointModel = toggleEndpointModel;

  function setEndpointModelsAll(id, selectAll) {
    const ep = findEndpoint(id);
    if (!ep) return;
    const all = unionModels(ep.discovered_models, ep.allowed_models);
    const allowed = selectAll ? all : [];
    const defModel = selectAll ? (ep.default_model || all[0] || null) : null;
    sendEndpointUpdate(ep, { allowed_models: allowed, default_model: defModel });
  }
  window.setEndpointModelsAll = setEndpointModelsAll;

  function setEndpointDefaultModel(id, model) {
    sendEndpointUpdate(findEndpoint(id), { default_model: model || null });
  }
  window.setEndpointDefaultModel = setEndpointDefaultModel;

  async function fetchSavedEndpointModels(id) {
    fetchingModels = true;
    sigEndpoints = "";
    renderEndpointsList();
    try {
      await postControl({ action: "orchestrator", op: "fetch_endpoint_models", id: id, base_url: "", api_key: null });
      await fetchState(true);
    } catch (e) {
      showToast(e.message);
    } finally {
      fetchingModels = false;
      sigEndpoints = "";
      renderEndpointsList();
    }
  }
  window.fetchSavedEndpointModels = fetchSavedEndpointModels;

  async function removeSavedEndpoint(id) {
    if (document.getElementById("apiEditId").value === id) resetApiForm();
    try {
      await postControl({ action: "orchestrator", op: "remove_api_endpoint", id: id });
      await fetchState(true);
    } catch (e) { showToast(e.message); }
  }
  window.removeSavedEndpoint = removeSavedEndpoint;

  function toggleRunExpand(runId) {
    if (expandedRuns.has(runId)) expandedRuns.delete(runId);
    else expandedRuns.add(runId);
    sigRuns = "";
    renderRuns();
  }
  window.toggleRunExpand = toggleRunExpand;

  async function cancelSubagentRun(runId) {
    try {
      await postControl({ action: "orchestrator", op: "cancel", run_id: runId });
      await fetchState(true);
    } catch (e) { showToast(e.message); }
  }
  window.cancelSubagentRun = cancelSubagentRun;

  async function clearFinishedRuns() {
    try {
      await postControl({ action: "orchestrator", op: "clear_finished" });
      await fetchState(true);
    } catch (e) { showToast(e.message); }
  }
  window.clearFinishedRuns = clearFinishedRuns;

  function copyRunOutput(event, runId) {
    if (event) event.stopPropagation();
    const runs = Array.isArray(appState.recentRuns) ? appState.recentRuns : [];
    const run = runs.find(function (r) { return String(r.run_id) === String(runId); });
    if (!run) return;
    const text = run.full_output || run.output || run.output_preview || run.error || "";
    if (!text) return;
    const fallbackCopy = function () {
      try {
        const ta = document.createElement("textarea");
        ta.value = text;
        ta.setAttribute("readonly", "");
        ta.style.position = "fixed";
        ta.style.opacity = "0";
        document.body.appendChild(ta);
        ta.select();
        document.execCommand("copy");
        document.body.removeChild(ta);
      } catch (_) {}
    };
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(text).catch(fallbackCopy);
    } else {
      fallbackCopy();
    }
    const btn = event && event.currentTarget;
    if (btn) {
      const orig = btn.textContent;
      btn.textContent = "✓";
      setTimeout(function () { btn.textContent = orig; }, 1200);
    }
  }
  window.copyRunOutput = copyRunOutput;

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

  function renderHarnessesList() {
    const listEl = document.getElementById("orchHarnessesList");
    if (!listEl) return;
    const orch = appState.orchestrator || { cli_harnesses: [] };
    const allHarnesses = Array.isArray(orch.cli_harnesses) ? orch.cli_harnesses : [];
    const detectedCount = allHarnesses.filter(function (h) { return h.detected || h.is_custom; }).length;
    const harnesses = showUndetected
      ? allHarnesses
      : allHarnesses.filter(function (h) { return h.detected || h.is_custom; });
    const countBadge = document.getElementById("orchCliCountBadge");
    if (countBadge) {
      countBadge.textContent = showUndetected ? (detectedCount + "/" + allHarnesses.length) : String(detectedCount);
    }

    const nextSig = harnesses.map(function (h) {
      const disabledProvs = harnessDisabledProviders[h.id]
        ? Array.from(harnessDisabledProviders[h.id]).sort().join(",")
        : "";
      return [
        h.id, h.name || "", h.command || "", h.version || "",
        h.detected ? 1 : 0, h.is_custom ? 1 : 0, h.enabled ? 1 : 0,
        h.default_model || "",
        (h.providers || []).join(","),
        (h.discovered_models || []).join(","),
        (h.allowed_models || []).join(","),
        formatCacheAge(h.models_updated_at_unix_ms),
        openHarnesses.has(h.id) ? 1 : 0,
        disabledProvs
      ].join("|");
    }).join("\n") + "|" + (showUndetected ? 1 : 0) + "|" + currentLang;

    if (nextSig === sigHarnesses) return;
    sigHarnesses = nextSig;

    if (!harnesses.length) {
      listEl.innerHTML = '<div class="empty-state">' + escHtml(t("orchNoHarnesses")) + "</div>";
      return;
    }

    listEl.innerHTML = harnesses.map(function (h) {
      const isOpen = openHarnesses.has(h.id);
      const idJson = escHtml(JSON.stringify(h.id));
      const models = unionModels(h.discovered_models, h.allowed_models);
      const allowedSet = new Set(h.allowed_models || []);
      const filterVal = harnessFilters[h.id] || "";
      const providers = Array.isArray(h.providers) ? h.providers : [];
      const badgeClass = h.detected ? "brand-tag online" : "brand-tag";
      const badgeText = h.is_custom
        ? t("orchCustomBadge")
        : (h.detected ? (h.version ? h.version : t("orchDetected")) : t("orchNotFound"));
      const modelCountTag = models.length ? (allowedSet.size + "/" + models.length) : "";
      const cacheAge = formatCacheAge(h.models_updated_at_unix_ms);
      const defModelCandidates = (h.allowed_models && h.allowed_models.length) ? h.allowed_models : models;
      const defaultModelOptionsHtml =
        '<option value=""' + (!h.default_model ? " selected" : "") + ">" + escHtml(t("orchAutoModel")) + "</option>" +
        defModelCandidates.map(function (m) {
          return '<option value="' + escHtml(m) + '"' + (h.default_model === m ? " selected" : "") + ">" + escHtml(m) + "</option>";
        }).join("");
      const subText = (!h.detected && !h.is_custom)
        ? (t("orchNotFoundInPath") + " — " + (h.command || h.id))
        : (h.command || h.id);

      const disabledProvs = harnessDisabledProviders[h.id] || new Set();
      const providersHtml = providers.length
        ? '<div class="field" style="margin-bottom:10px;">' +
            '<span class="field-label">' + escHtml(t("orchProvidersLabel")) + "</span>" +
            '<div class="chip-row">' + providers.map(function (p) {
              const isActive = !disabledProvs.has(p);
              return '<button type="button" class="provider-chip provider-toggle ' + (isActive ? "active" : "inactive") + '" onclick="toggleHarnessProvider(' + idJson + ', ' + escHtml(JSON.stringify(p)) + ')">' + escHtml(p) + "</button>";
            }).join("") + "</div></div>"
        : "";

      const modelsHtml = models.length
        ? '<div class="model-toolbar">' +
            '<span class="field-label" style="margin-bottom:0;">' + escHtml(t("orchAllowedModelsLabel")) + " (" + allowedSet.size + "/" + models.length + ")</span>" +
            '<div class="input-row">' +
              '<input class="input model-filter" type="text" value="' + escHtml(filterVal) + '" placeholder="' + escHtml(t("orchFilterModelsPlaceholder")) + '" oninput="onHarnessFilterInput(' + idJson + ', this.value)">' +
              '<button type="button" class="btn btn-sm" onclick="setHarnessModelsAll(' + idJson + ', true)">' + escHtml(t("orchSelectAll")) + "</button>" +
              '<button type="button" class="btn btn-sm" onclick="setHarnessModelsAll(' + idJson + ', false)">' + escHtml(t("orchClearSel")) + "</button>" +
            "</div></div>" +
          '<div id="h-models-' + encodeURIComponent(h.id) + '" class="model-chips-box">' +
            models.map(function (m) {
              const checked = allowedSet.has(m);
              const hiddenCls = !isModelVisibleForHarness(h, m) ? " hidden" : "";
              return '<label class="model-chip ' + (checked ? "checked" : "") + hiddenCls + '" data-model="' + escHtml(m) + '">' +
                '<input type="checkbox"' + (checked ? " checked" : "") + ' onchange="toggleHarnessModel(' + idJson + ', ' + escHtml(JSON.stringify(m)) + ', this.checked)">' +
                '<span>' + escHtml(m) + "</span></label>";
            }).join("") +
          "</div>"
        : '<div class="control-row-sub">' + escHtml(t("orchNoModels")) + "</div>";

      const controlsHtml =
        '<div class="field" style="margin-top:10px;margin-bottom:0;">' +
          '<span class="field-label">' + escHtml(t("orchDefaultModelLabel")) + "</span>" +
          '<select class="select-input input-mono" onchange="setHarnessDefaultModel(' + idJson + ', this.value)">' + defaultModelOptionsHtml + "</select>" +
        "</div>";

      return '<div class="acc-item ' + (isOpen ? "open " : "") + (h.enabled ? "enabled " : "") + (h.detected ? "" : "undetected") + '">' +
        '<div class="acc-head" onclick="toggleHarnessOpen(' + idJson + ')">' +
          '<div class="acc-head-left">' +
            '<span class="acc-chevron">&#9656;</span>' +
            '<div class="acc-title-wrap">' +
              '<div class="acc-title-line">' +
                '<span class="acc-name">' + escHtml(h.name || h.id) + "</span>" +
                '<span class="' + badgeClass + '">' + escHtml(badgeText) + "</span>" +
                (modelCountTag ? '<span class="provider-chip">' + escHtml(modelCountTag) + "</span>" : "") +
                (cacheAge ? '<span class="provider-chip" style="opacity:0.75">' + escHtml(cacheAge) + "</span>" : "") +
              "</div>" +
              '<div class="acc-sub">' + escHtml(subText) + "</div>" +
            "</div>" +
          "</div>" +
          '<div class="acc-head-right" onclick="event.stopPropagation()">' +
            (h.is_custom ? '<button type="button" class="btn btn-danger btn-sm" onclick="removeCustomHarness(' + idJson + ')">' + escHtml(t("orchDelete")) + "</button>" : "") +
            '<label class="switch">' +
              '<input type="checkbox"' + (h.enabled ? " checked" : "") + ((!h.detected && !h.is_custom) ? " disabled" : "") + ' onchange="toggleHarnessEnabled(' + idJson + ', this.checked)">' +
              '<span class="slider"></span>' +
            "</label>" +
          "</div>" +
        "</div>" +
        '<div class="acc-body">' + providersHtml + modelsHtml + controlsHtml + "</div>" +
      "</div>";
    }).join("");
  }

  function renderEndpointsList() {
    const listEl = document.getElementById("orchEndpointsList");
    if (!listEl) return;
    const orch = appState.orchestrator || { api_endpoints: [] };
    const endpoints = Array.isArray(orch.api_endpoints) ? orch.api_endpoints : [];
    const countBadge = document.getElementById("orchApiCountBadge");
    if (countBadge) countBadge.textContent = String(endpoints.length);

    const nextSig = endpoints.map(function (ep) {
      return [
        ep.id, ep.name || "", ep.base_url || "", ep.enabled ? 1 : 0,
        ep.default_model || "", ep.has_api_key ? 1 : 0, ep.api_key_hint || "",
        ep.last_test_ok === true ? "1" : (ep.last_test_ok === false ? "0" : ""),
        ep.last_test_latency_ms != null ? ep.last_test_latency_ms : "",
        ep.last_error || "",
        (ep.discovered_models || []).join(","),
        (ep.allowed_models || []).join(","),
        openEndpoints.has(ep.id) ? 1 : 0
      ].join("|");
    }).join("\n") + "|" + (fetchingModels ? 1 : 0) + "|" + testingEndpointId + "|" + currentLang;

    if (nextSig === sigEndpoints) return;
    sigEndpoints = nextSig;

    if (!endpoints.length) {
      listEl.innerHTML = '<div class="empty-state">' + escHtml(t("orchNoEndpoints")) + "</div>";
      return;
    }

    listEl.innerHTML = endpoints.map(function (ep) {
      const isOpen = openEndpoints.has(ep.id);
      const idJson = escHtml(JSON.stringify(ep.id));
      const models = unionModels(ep.discovered_models, ep.allowed_models);
      const allowedSet = new Set(ep.allowed_models || []);
      const isTesting = testingEndpointId === ep.id;
      const defModelCandidates = (ep.allowed_models && ep.allowed_models.length) ? ep.allowed_models : models;
      const defaultModelOptionsHtml =
        '<option value=""' + (!ep.default_model ? " selected" : "") + ">" + escHtml(t("orchAutoModel")) + "</option>" +
        defModelCandidates.map(function (m) {
          return '<option value="' + escHtml(m) + '"' + (ep.default_model === m ? " selected" : "") + ">" + escHtml(m) + "</option>";
        }).join("");

      let statusPill = '<span class="brand-tag">' + escHtml(t("orchUntested")) + "</span>";
      if (ep.last_test_ok === true) {
        const ms = ep.last_test_latency_ms != null ? (" · " + ep.last_test_latency_ms + "ms") : "";
        statusPill = '<span class="brand-tag online">OK' + escHtml(ms) + "</span>";
      } else if (ep.last_test_ok === false) {
        statusPill = '<span class="pill error" title="' + escHtml(ep.last_error || "") + '">' + escHtml(t("orchTestFail")) + "</span>";
      }

      const modelsHtml = models.length
        ? '<div class="model-toolbar">' +
            '<span class="field-label" style="margin-bottom:0;">' + escHtml(t("orchAllowedModelsLabel")) + " (" + allowedSet.size + "/" + models.length + ")</span>" +
            '<div class="input-row">' +
              '<button type="button" class="btn btn-sm" onclick="setEndpointModelsAll(' + idJson + ', true)">' + escHtml(t("orchSelectAll")) + "</button>" +
              '<button type="button" class="btn btn-sm" onclick="setEndpointModelsAll(' + idJson + ', false)">' + escHtml(t("orchClearSel")) + "</button>" +
            "</div></div>" +
          '<div class="model-chips-box">' +
            models.map(function (m) {
              const checked = allowedSet.has(m);
              return '<label class="model-chip ' + (checked ? "checked" : "") + '">' +
                '<input type="checkbox"' + (checked ? " checked" : "") + ' onchange="toggleEndpointModel(' + idJson + ', ' + escHtml(JSON.stringify(m)) + ', this.checked)">' +
                '<span>' + escHtml(m) + "</span></label>";
            }).join("") +
          "</div>"
        : '<div class="control-row-sub">' + escHtml(t("orchNoModels")) + "</div>";

      const controlsHtml =
        '<div class="field" style="margin-top:10px;margin-bottom:0;">' +
          '<span class="field-label">' + escHtml(t("orchDefaultModelLabel")) + "</span>" +
          '<select class="select-input input-mono" onchange="setEndpointDefaultModel(' + idJson + ', this.value)">' + defaultModelOptionsHtml + "</select>" +
        "</div>";

      const errHtml = ep.last_error
        ? '<div class="run-error" style="margin-bottom:8px;">' + escHtml(ep.last_error) + "</div>"
        : "";

      return '<div class="acc-item ' + (isOpen ? "open " : "") + (ep.enabled ? "enabled" : "") + '">' +
        '<div class="acc-head" onclick="toggleEndpointOpen(' + idJson + ')">' +
          '<div class="acc-head-left">' +
            '<span class="acc-chevron">&#9656;</span>' +
            '<div class="acc-title-wrap">' +
              '<div class="acc-title-line">' +
                '<span class="acc-name">' + escHtml(ep.name || ep.id) + "</span>" +
                statusPill +
                (ep.api_key_hint ? '<span class="provider-chip">' + escHtml(ep.api_key_hint) + "</span>" : "") +
              "</div>" +
              '<div class="acc-sub">' + escHtml(ep.base_url) + "</div>" +
            "</div>" +
          "</div>" +
          '<div class="acc-head-right" onclick="event.stopPropagation()">' +
            '<button type="button" class="btn btn-sm"' + (isTesting ? " disabled" : "") + ' onclick="testSavedEndpoint(' + idJson + ')">' + escHtml(isTesting ? t("orchTesting") : t("orchTestEndpoint")) + "</button>" +
            '<button type="button" class="btn btn-sm" onclick="editApiEndpoint(' + idJson + ')">' + escHtml(t("orchEdit")) + "</button>" +
            '<button type="button" class="btn btn-danger btn-sm" onclick="removeSavedEndpoint(' + idJson + ')">' + escHtml(t("orchDelete")) + "</button>" +
            '<label class="switch">' +
              '<input type="checkbox"' + (ep.enabled ? " checked" : "") + ' onchange="toggleEndpointEnabled(' + idJson + ', this.checked)">' +
              '<span class="slider"></span>' +
            "</label>" +
          "</div>" +
        "</div>" +
        '<div class="acc-body">' +
          errHtml +
          '<div class="input-row" style="margin-bottom:10px;flex-wrap:wrap;">' +
            '<button type="button" class="btn btn-sm"' + (fetchingModels ? " disabled" : "") + ' onclick="fetchSavedEndpointModels(' + idJson + ')">' + escHtml(fetchingModels ? t("orchFetching") : t("orchFetchModels")) + "</button>" +
          "</div>" +
          modelsHtml + controlsHtml +
        "</div>" +
      "</div>";
    }).join("");
  }

  function renderOrchestrator() {
    const orch = appState.orchestrator || { enabled: false, max_parallel_runs: 4, cli_harnesses: [], api_endpoints: [] };
    const runs = Array.isArray(appState.recentRuns) ? appState.recentRuns : [];
    const harnesses = Array.isArray(orch.cli_harnesses) ? orch.cli_harnesses : [];
    const endpoints = Array.isArray(orch.api_endpoints) ? orch.api_endpoints : [];
    const enabled = Boolean(orch.enabled);

    const enabledHarnesses = harnesses.filter(function (h) { return h.enabled && (h.detected || h.is_custom); });
    const enabledEndpoints = endpoints.filter(function (e) { return e.enabled; });
    const totalModels =
      enabledHarnesses.reduce(function (acc, h) { return acc + effectiveModelCount(h); }, 0) +
      enabledEndpoints.reduce(function (acc, e) { return acc + effectiveModelCount(e); }, 0);
    const runningCount = runs.filter(function (r) { return r.status === "running" || r.status === "queued"; }).length;

    const tabBadge = document.getElementById("orchTabBadge");
    if (tabBadge) {
      if (!enabled) tabBadge.textContent = t("orchOff");
      else if (runningCount > 0) tabBadge.textContent = "⚡" + runningCount;
      else tabBadge.textContent = String(totalModels);
      tabBadge.classList.toggle("on", enabled);
    }

    const statusPill = document.getElementById("orchStatusPill");
    if (statusPill) {
      statusPill.textContent = enabled ? t("orchOn") : t("orchOff");
      statusPill.className = "pill " + (enabled ? "on" : "off");
    }

    const masterLabel = document.getElementById("orchMasterLabel");
    if (masterLabel) {
      masterLabel.textContent = enabled ? t("orchOn") : t("orchOff");
      masterLabel.classList.toggle("on", enabled);
    }

    const chk = document.getElementById("chkOrchEnabled");
    if (chk) chk.checked = enabled;

    const summaryEl = document.getElementById("orchHeroSummary");
    if (summaryEl) {
      summaryEl.textContent = formatOrchSummary(enabledHarnesses.length, enabledEndpoints.length, totalModels);
      summaryEl.classList.toggle("hidden", !enabled);
    }

    const scanBtn = document.getElementById("btnScanMachine");
    if (scanBtn) scanBtn.classList.toggle("hidden", !enabled);

    const maxParallelRow = document.getElementById("orchMaxParallelRow");
    if (maxParallelRow) maxParallelRow.classList.toggle("hidden", !enabled);

    const sel = document.getElementById("selOrchMaxParallel");
    if (sel && document.activeElement !== sel) {
      const val = Math.min(8, Math.max(1, Number(orch.max_parallel_runs || 4)));
      sel.value = String(val);
    }

    const zeroBanner = document.getElementById("orchZeroModelsBanner");
    if (zeroBanner) zeroBanner.classList.toggle("hidden", !(enabled && totalModels === 0));

    const enabledBody = document.getElementById("orchEnabledBody");
    if (enabledBody) enabledBody.classList.toggle("hidden", !enabled);

    const activeEl = document.activeElement;
    const isFilterFocused = activeEl && activeEl.classList && activeEl.classList.contains("model-filter");
    if (!isFilterFocused) {
      renderHarnessesList();
    }
    renderEndpointsList();
  }

  function formatDuration(ms) {
    const n = Number(ms || 0);
    if (n < 1000) return n + "ms";
    if (n < 60000) return (n / 1000).toFixed(1) + "s";
    return Math.floor(n / 60000) + "m " + Math.round((n % 60000) / 1000) + "s";
  }

  function renderRuns() {
    const runs = Array.isArray(appState.recentRuns) ? appState.recentRuns : [];
    const countBadge = document.getElementById("orchRunsCountBadge");
    if (countBadge) countBadge.textContent = String(runs.length);
    const hasFinished = runs.some(function (r) {
      const st = String(r.status || "").toLowerCase();
      return st !== "running" && st !== "queued";
    });
    const clearBtn = document.getElementById("btnClearFinishedRuns");
    if (clearBtn) clearBtn.disabled = !hasFinished;

    const nextSig = runs.map(function (r) {
      return [
        r.run_id, r.status, r.elapsed_ms || 0, r.output_chars || 0,
        (r.full_output || r.output || r.output_preview || "").length,
        expandedRuns.has(String(r.run_id)) ? 1 : 0,
        r.error || ""
      ].join("|");
    }).join("\n") + "|" + currentLang;
    if (nextSig === sigRuns) return;
    sigRuns = nextSig;

    const listEl = document.getElementById("orchRunsList");
    if (!listEl) return;
    if (!runs.length) {
      listEl.innerHTML = '<div class="empty-state">' + escHtml(t("orchNoRuns")) + "</div>";
      return;
    }

    listEl.innerHTML = runs.map(function (r, idx) {
      const rid = String(r.run_id || ("run-" + idx));
      const idJson = escHtml(JSON.stringify(rid));
      const status = String(r.status || "running").toLowerCase();
      const isActive = status === "running" || status === "queued";
      const expanded = expandedRuns.has(rid);
      const targetModel = r.model ? (r.target_id + " / " + r.model) : (r.target_id || "subagent");
      const fullOut = r.full_output || r.output || r.output_preview || "";
      return (
        '<div class="run-card">' +
          '<div class="run-top">' +
            '<div class="run-meta">' +
              '<span class="pill ' + escHtml(status) + '">' + escHtml(status.toUpperCase()) + "</span>" +
              '<span class="brand-tag">' + escHtml(targetModel) + "</span>" +
              '<span class="provider-chip">' + escHtml(formatDuration(r.elapsed_ms)) + "</span>" +
            "</div>" +
            '<div class="input-row">' +
              (expanded && fullOut ? '<button type="button" class="btn btn-sm" onclick="copyRunOutput(event, ' + idJson + ')">' + escHtml(t("btnCopy")) + "</button>" : "") +
              '<button type="button" class="btn btn-sm" onclick="toggleRunExpand(' + idJson + ')">' + escHtml(expanded ? t("hideOutput") : t("showOutput")) + "</button>" +
              (isActive ? '<button type="button" class="btn btn-danger btn-sm" onclick="cancelSubagentRun(' + idJson + ')">' + escHtml(t("orchCancelRun")) + "</button>" : "") +
            "</div>" +
          "</div>" +
          '<div class="run-prompt">' + escHtml(r.prompt_summary || rid) + "</div>" +
          (r.error ? '<div class="run-error">' + escHtml(r.error) + "</div>" : "") +
          (expanded ? '<pre class="code-block">' + escHtml(fullOut || t("orchNoOutputYet")) + "</pre>" : "") +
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
      closeCustomCliModal();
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
        // Step 1: 2FA enabled, token NOT yet verified -> password row and Back button MUST be hidden
        let step1 = render_web_app(&WebAppPageContext {
            server_name: "Matebook16-linux",
            version: "0.7.7",
            base_url: "https://node.ts.net/",
            lang: "en",
            authenticated: false,
            token_verified: false,
            two_factor_enabled: true,
            no_auth: false,
            auto_open_connect: false,
        });
        assert!(step1.contains("id=\"loginTokenRow\" class=\"field\""));
        assert!(step1.contains("id=\"loginPasswordRow\" class=\"field hidden\""));
        assert!(step1.contains("id=\"btnLoginBack\" type=\"button\" class=\"btn hidden\""));
        assert!(step1.contains("Sign in to Device Dashboard"));

        // Step 2: 2FA enabled, token verified -> token row hidden, password row and Back button visible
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
        assert!(en.contains("id=\"btnLoginBack\" type=\"button\" class=\"btn\""));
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
    fn render_web_app_orchestrator_parity_has_full_controls_and_no_role_ui() {
        let html = render_web_app(&WebAppPageContext {
            server_name: "Matebook16-linux",
            version: "0.8.0",
            base_url: "https://node.ts.net/",
            lang: "en",
            authenticated: true,
            token_verified: true,
            two_factor_enabled: false,
            no_auth: false,
            auto_open_connect: false,
        });
        assert!(html.contains("id=\"orchHeroSummary\""));
        assert!(html.contains("id=\"orchZeroModelsBanner\""));
        assert!(html.contains("id=\"orchEnabledBody\""));
        assert!(html.contains("id=\"orchHarnessesList\""));
        assert!(html.contains("id=\"orchEndpointsList\""));
        assert!(html.contains("id=\"orchRunsList\""));
        assert!(html.contains("id=\"customCliModal\""));
        assert!(html.contains("id=\"btnClearFinishedRuns\""));
        for op in [
            "set_enabled",
            "update_settings",
            "scan",
            "update_harness",
            "add_custom_harness",
            "remove_custom_harness",
            "upsert_api_endpoint",
            "remove_api_endpoint",
            "test_api_endpoint",
            "fetch_endpoint_models",
            "cancel",
            "clear_finished",
        ] {
            assert!(html.contains(op), "missing orchestrator op {op}");
        }
        assert!(!html.contains("role-badge"));
        assert!(!html.contains("id=\"cliRole\""));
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
