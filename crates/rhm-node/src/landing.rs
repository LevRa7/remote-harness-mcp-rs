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
            "Streamable HTTP (Gemini, ChatGPT, Claude, большинство клиентов)",
            "SSE (клиенты со старым транспортом)",
            "Копировать",
            "Скопировано!",
            "Куда вставить",
            "<strong>Gemini</strong>: <a href=\"https://gemini.google.com/customize/connectors\" target=\"_blank\" rel=\"noreferrer\">Настройки → Коннекторы</a> → «Добавить коннектор» → вставьте <em>Streamable HTTP</em>-ссылку (<code>/mcp</code>).",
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
            "Streamable HTTP (Gemini, ChatGPT, Claude, most clients)",
            "SSE (legacy-transport clients)",
            "Copy",
            "Copied!",
            "Where to paste",
            "<strong>Gemini</strong>: <a href=\"https://gemini.google.com/customize/connectors\" target=\"_blank\" rel=\"noreferrer\">Settings → Connectors</a> → \"Add connector\" → paste the <em>Streamable HTTP</em> (<code>/mcp</code>) URL.",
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

/// Original read-only `Active: N` status pill emitted by the shared
/// orchestrator fragment.
const ACTIVE_FILTER_PILL_HTML: &str = r#"<span id="orchActiveCountPill" class="monitor-stat-pill"><span data-i18n="orchActiveLabel">Active</span>: <span id="orchActiveCountVal">0</span></span>"#;

/// Interactive replacement for the shared `Active: N` status pill. The shared
/// fragment is owned by another module, so the dashboard upgrade is applied
/// here (inside the landing page renderer) without touching that file.
const ACTIVE_FILTER_BUTTON_HTML: &str = r#"<button type="button" id="orchActiveCountPill" class="monitor-stat-pill run-filter-toggle is-on" data-run-filter="active" aria-pressed="true" title="Show or hide active subagent runs" data-i18n-title="orchFilterActiveTitle" onclick="toggleRunFilter('active')"><span data-i18n="orchActiveLabel">Active</span>: <span id="orchActiveCountVal">0</span></button>"#;

/// Original read-only `Completed: N` status pill emitted by the shared
/// orchestrator fragment.
const COMPLETED_FILTER_PILL_HTML: &str = r#"<span id="orchCompletedCountPill" class="monitor-stat-pill"><span data-i18n="orchCompletedLabel">Completed</span>: <span id="orchCompletedCountVal">0</span></span>"#;

/// Interactive replacement for the shared `Completed: N` status pill.
const COMPLETED_FILTER_BUTTON_HTML: &str = r#"<button type="button" id="orchCompletedCountPill" class="monitor-stat-pill run-filter-toggle is-on" data-run-filter="completed" aria-pressed="true" title="Show or hide completed subagent runs" data-i18n-title="orchFilterCompletedTitle" onclick="toggleRunFilter('completed')"><span data-i18n="orchCompletedLabel">Completed</span>: <span id="orchCompletedCountVal">0</span></button>"#;

/// Upgrade the shared subagent summary pills into accessible toggle buttons.
///
/// The markup lives in `rhm_core::ui::orchestrator.html`, which is outside this
/// file's ownership. The static replacement keeps the very first rendered HTML
/// interactive; `ensureRunFilterButtons()` in the page script is an idempotent
/// runtime fallback for older/newer shared fragments.
fn upgrade_run_filter_markup(html: String) -> String {
    html.replace(ACTIVE_FILTER_PILL_HTML, ACTIVE_FILTER_BUTTON_HTML)
        .replace(COMPLETED_FILTER_PILL_HTML, COMPLETED_FILTER_BUTTON_HTML)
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
    let two_factor_badge_class = if ctx.two_factor_enabled {
        " online"
    } else {
        ""
    };

    // Expand shared UI fragments first, then structural/boolean placeholders,
    // and user-supplied values last so user input can never trigger secondary
    // placeholder expansion.
    upgrade_run_filter_markup(rhm_core::ui::inject_shared_ui(WEB_APP_TEMPLATE))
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
__SHARED_CSS__
</style>
<style>
  /* Rich log / subagent action viewer (self-contained, no external assets). */
  .log-details-rich {
    padding: 0;
    border: 0;
    background: transparent;
    white-space: normal;
    word-break: normal;
  }
  .log-details-loading {
    margin: 6px 0;
    padding: 4px 10px;
    font-family: var(--font-mono);
    font-size: 11px;
    color: var(--text-muted);
  }
  .detail-toolbar {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 8px;
    margin: 8px 0 4px;
    font-family: var(--font-mono);
    font-size: 11px;
  }
  .detail-tool-name {
    color: var(--text);
    font-weight: 600;
  }
  .detail-status {
    padding: 1px 7px;
    border-radius: 999px;
    border: 1px solid var(--border);
    color: var(--text-muted);
    font-size: 10px;
    letter-spacing: 0.03em;
  }
  .detail-status.is-ok { color: #6EE7B7; border-color: rgba(52, 211, 153, 0.32); background: rgba(16, 185, 129, 0.10); }
  .detail-status.is-running { color: #93C5FD; border-color: rgba(96, 165, 250, 0.34); background: rgba(59, 130, 246, 0.10); }
  .detail-status.is-error { color: #FCA5A5; border-color: rgba(248, 113, 113, 0.34); background: rgba(239, 68, 68, 0.10); }
  .detail-section { margin: 8px 0; }
  .detail-section-title {
    margin: 0 0 4px;
    color: var(--text-muted);
    font-family: var(--font-mono);
    font-size: 10.5px;
    letter-spacing: 0.04em;
    text-transform: uppercase;
  }
  .detail-card {
    margin: 8px 0;
    border: 1px solid rgba(143, 168, 164, 0.22);
    border-radius: 8px;
    overflow: hidden;
    background: rgba(0, 0, 0, 0.25);
  }
  .detail-card-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    flex-wrap: wrap;
    gap: 6px 12px;
    padding: 6px 10px;
    border-bottom: 1px solid rgba(143, 168, 164, 0.16);
    background: rgba(15, 31, 28, 0.72);
    font-family: var(--font-mono);
    font-size: 11px;
  }
  .detail-path {
    color: #7DD3FC;
    font-weight: 600;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .detail-meta { color: var(--text-muted); font-size: 10.5px; }
  .code-viewer {
    max-height: 420px;
    overflow: auto;
    padding: 6px 0;
    background: rgba(0, 0, 0, 0.22);
    font-family: var(--font-mono);
    font-size: 11.5px;
    line-height: 1.55;
    tab-size: 4;
  }
  .code-row {
    display: flex;
    align-items: flex-start;
    min-width: max-content;
  }
  .code-ln {
    flex: 0 0 auto;
    min-width: 46px;
    padding: 0 9px 0 6px;
    border-right: 1px solid rgba(143, 168, 164, 0.14);
    margin-right: 9px;
    text-align: right;
    color: rgba(148, 163, 184, 0.7);
    -webkit-user-select: none;
    user-select: none;
  }
  .code-sign {
    flex: 0 0 18px;
    text-align: center;
    -webkit-user-select: none;
    user-select: none;
    font-weight: 700;
  }
  .code-src {
    flex: 1 1 auto;
    padding-right: 14px;
    white-space: pre;
    color: #D7E3E0;
  }
  .code-row.diff-ctx { background: transparent; }
  .code-row.diff-del { background: rgba(239, 68, 68, 0.12); }
  .code-row.diff-del .code-sign { color: #FCA5A5; }
  .code-row.diff-add { background: rgba(34, 197, 94, 0.12); }
  .code-row.diff-add .code-sign { color: #86EFAC; }
  .shell-command {
    display: flex;
    align-items: flex-start;
    gap: 8px;
    padding: 9px 12px;
    border-bottom: 1px solid rgba(143, 168, 164, 0.14);
    background: rgba(0, 0, 0, 0.4);
    font-family: var(--font-mono);
    font-size: 11.5px;
    line-height: 1.55;
    white-space: pre-wrap;
    word-break: break-word;
  }
  .shell-prompt { color: #6EE7B7; font-weight: 700; user-select: none; }
  .shell-command-text { color: #E5E7EB; white-space: pre-wrap; }
  .stream-label {
    padding: 5px 12px 0;
    color: var(--text-muted);
    font-family: var(--font-mono);
    font-size: 10px;
    letter-spacing: 0.05em;
    text-transform: uppercase;
  }
  .stream-label.is-err { color: #FCA5A5; }
  .stream-block {
    margin: 4px 10px 8px;
    padding: 8px 10px;
    border: 1px solid rgba(143, 168, 164, 0.16);
    border-radius: 6px;
    background: rgba(0, 0, 0, 0.32);
    color: #D1D5DB;
    font-family: var(--font-mono);
    font-size: 11.5px;
    line-height: 1.55;
    white-space: pre-wrap;
    word-break: break-word;
    max-height: 320px;
    overflow: auto;
  }
  .stream-block.is-err { color: #FCA5A5; border-color: rgba(248, 113, 113, 0.24); background: rgba(127, 29, 29, 0.12); }
  .json-view {
    margin: 0;
    padding: 9px 12px;
    overflow: auto;
    max-height: 420px;
    background: rgba(0, 0, 0, 0.22);
    color: #D7E3E0;
    font-family: var(--font-mono);
    font-size: 11.5px;
    line-height: 1.55;
    white-space: pre;
    tab-size: 2;
  }
  .detail-plain {
    margin: 4px 0;
    padding: 9px 12px;
    border: 1px solid rgba(143, 168, 164, 0.16);
    border-radius: 6px;
    background: rgba(0, 0, 0, 0.26);
    color: #D7E3E0;
    font-family: var(--font-mono);
    font-size: 11.5px;
    line-height: 1.55;
    white-space: pre-wrap;
    word-break: break-word;
  }
  .detail-plain.is-err { color: #FCA5A5; border-color: rgba(248, 113, 113, 0.24); }
  .detail-empty { padding: 12px; color: var(--text-muted); font-family: var(--font-mono); font-size: 11px; }
  .tok-kw { color: #C792EA; font-weight: 600; }
  .tok-str { color: #A7E8B5; }
  .tok-com { color: #6B8F89; font-style: italic; }
  .tok-num { color: #F6BD60; }
  .tok-type { color: #7DD3FC; }
  .tok-tag { color: #F0A6CA; }
  .tok-key { color: #7FDBFF; }

  /* Interactive Active / Completed run filters. */
  button.run-filter-toggle {
    appearance: none;
    -webkit-appearance: none;
    font-family: var(--font-mono);
    font-size: 11px;
    line-height: 1.4;
    cursor: pointer;
    transition: background-color 150ms ease-out, border-color 150ms ease-out, color 150ms ease-out, opacity 150ms ease-out;
  }
  .run-filter-toggle.is-on {
    background: rgba(16, 185, 129, 0.15);
    border-color: rgba(52, 211, 153, 0.45);
    color: #A7F3D0;
    opacity: 1;
  }
  .run-filter-toggle.is-on:hover {
    background: rgba(16, 185, 129, 0.24);
    border-color: rgba(52, 211, 153, 0.7);
  }
  .run-filter-toggle.is-off {
    background: rgba(255, 255, 255, 0.02);
    border-color: rgba(143, 168, 164, 0.26);
    border-style: dashed;
    color: var(--text-muted);
    opacity: 0.55;
    filter: saturate(0.35);
  }
  .run-filter-toggle.is-off:hover {
    opacity: 0.85;
    border-color: rgba(143, 168, 164, 0.5);
  }
  .run-filter-toggle:focus-visible {
    outline: 2px solid #34D399;
    outline-offset: 2px;
  }
  .run-filter-empty {
    display: flex;
    align-items: center;
    justify-content: center;
    flex-wrap: wrap;
    gap: 10px;
    padding: 18px 14px;
    border: 1px dashed rgba(52, 211, 153, 0.25);
    border-radius: 8px;
    background: rgba(15, 31, 28, 0.55);
    color: var(--text-muted);
    font-size: 12px;
    text-align: center;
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
        <button type="button" class="nav-tab" data-tab="tools" onclick="switchTab('tools')">
          <span data-i18n="tabTools">Tools</span>
          <span id="toolsTabBadge" class="tab-badge">0</span>
        </button>
        <button type="button" class="nav-tab" data-tab="logs" onclick="switchTab('logs')">
          <span data-i18n="tabLogs">Logs</span>
          <span id="logCountBadge" class="tab-badge">0</span>
        </button>
      </nav>
    </div>

    <div class="topbar-right">
      <button type="button" id="btnOpenConnect" class="btn btn-tonal" onclick="openConnectModal()" data-i18n="btnConnect">Connect</button>
      <div class="theme-controls" role="group" aria-label="Appearance">
        <button type="button" id="btnQuickTheme" class="theme-icon-btn" title="Switch Light / Dark mode" aria-label="Switch Light or Dark mode" onclick="toggleQuickTheme()">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="4"/><path d="M12 2v2M12 20v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M2 12h2M20 12h2M6.34 17.66l-1.41 1.41M19.07 4.93l-1.41 1.41"/></svg>
        </button>
        <button type="button" id="btnOpenThemeModal" class="theme-icon-btn" data-i18n-title="themeModalTitle" title="Appearance &amp; Themes" aria-label="Appearance and Themes" onclick="openThemeModal()">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="13.5" cy="6.5" r=".5" fill="currentColor"/><circle cx="17.5" cy="10.5" r=".5" fill="currentColor"/><circle cx="8.5" cy="7.5" r=".5" fill="currentColor"/><circle cx="6.5" cy="12.5" r=".5" fill="currentColor"/><path d="M12 2C6.5 2 2 6.5 2 12s4.5 10 10 10c.926 0 1.648-.746 1.648-1.688 0-.437-.18-.835-.437-1.125-.29-.289-.438-.652-.438-1.125a1.64 1.64 0 0 1 1.668-1.668h1.996c3.051 0 5.555-2.503 5.555-5.554C21.965 6.012 17.461 2 12 2z"/></svg>
        </button>
      </div>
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
      <div class="card-hero">
        <div class="hero-top">
          <div class="hero-meta">
            <div class="hero-title-line">
              <span id="nodeStatusPill" class="status-pill online">ONLINE</span>
              <span id="heroServerName" class="node-name">__SERVER_NAME_HTML__</span>
            </div>
            <div class="hero-sub">
              <span id="heroBaseUrl">__BASE_URL_HTML__</span>
              <span id="usageChip" class="usage-chip">0 calls today</span>
              <span id="sessionsChip" class="usage-chip">0 SSE sessions</span>
            </div>
          </div>
          <div class="hero-actions">
            <button type="button" id="btnPauseResume" class="btn btn-tonal" onclick="togglePauseResume()" data-i18n="btnPause">Pause</button>
          </div>
        </div>
      </div>

      <div class="grid-2">
        <!-- Access & Security Card -->
        <div class="card">
          <div class="card-title-row">
            <span class="card-title" data-i18n="cardAccessTitle">Access &amp; Security</span>
            <span class="brand-tag" data-i18n="liveBadge">Live</span>
          </div>

          <div>
            <span class="field-label" data-i18n="modeLabel">Mode</span>
            <div class="segmented" style="margin-top: var(--space-field-gap);">
              <button type="button" id="btnModeRo" class="seg-btn" onclick="setAccessMode('read_only')" data-i18n="modeReadOnly">Read-only</button>
              <button type="button" id="btnModeFull" class="seg-btn active" onclick="setAccessMode('full')" data-i18n="modeFull">Full access</button>
            </div>
          </div>

          <div class="field-group">
            <label class="field-label" for="wsInput" data-i18n="workspaceLabel">Home / Workspace</label>
            <div class="input-row">
              <input id="wsInput" class="input input-mono" type="text" placeholder="/path/to/workspace" onkeydown="if(event.key==='Enter') setWorkspace()">
              <button type="button" class="btn btn-tonal btn-sm" onclick="setWorkspace()" data-i18n="btnSet">Set</button>
            </div>
          </div>

          <div class="toggle-row">
            <div>
              <div class="toggle-title" data-i18n="labelRemoteControl">Remote Control</div>
              <div class="toggle-sub" data-i18n="subRemoteControl">Allow remote clients to change node switches</div>
            </div>
            <label class="switch">
              <input id="chkRemoteControl" type="checkbox" onchange="toggleRemoteControl(this.checked)">
              <span class="slider"></span>
            </label>
          </div>
        </div>

        <!-- 2FA Password Protection Card -->
        <div class="card">
          <div class="card-title-row">
            <span class="card-title" data-i18n="card2faTitle">2FA Password Protection</span>
            <span id="twoFactorPill" class="brand-tag__TWO_FACTOR_BADGE_CLASS__">__TWO_FACTOR_BADGE__</span>
          </div>

          <div id="twoFactorMsg" class="banner hidden"></div>

          <div class="field-group" style="margin-top: 0;">
            <label class="field-label" for="twoFaNewPwd" data-i18n="labelNew2faPwd">New 2FA password</label>
            <input id="twoFaNewPwd" class="input" type="password" autocomplete="new-password" placeholder="••••••••">
          </div>
          <div class="field-group">
            <label class="field-label" for="twoFaConfirmPwd" data-i18n="labelConfirm2faPwd">Confirm password</label>
            <input id="twoFaConfirmPwd" class="input" type="password" autocomplete="new-password" placeholder="••••••••">
          </div>

          <div class="input-row" style="margin-top: var(--space-field-top); flex-wrap: wrap;">
            <button type="button" id="btnSet2fa" class="btn btn-primary btn-sm" onclick="saveTwoFactor()" data-i18n="btnSet2fa">Set 2FA Password</button>
            <button type="button" id="btnClear2fa" class="btn btn-danger btn-sm__CLEAR_2FA_HIDDEN__" onclick="clearTwoFactor()" data-i18n="btnDisable2fa">Disable 2FA</button>
          </div>
        </div>
      </div>

__MCP_CARD_HTML__
    </section>

    <!-- Tab 2: Orchestrator -->
    <section id="tab-orchestrator" class="hidden">
__ORCHESTRATOR_HTML__
    </section>

    <!-- Tab 2b: Tools -->
    <section id="tab-tools" class="stack hidden">
__TOOLS_HTML__
    </section>

    <!-- Tab 3: Logs -->
    <section id="tab-logs" class="stack hidden">
__LOGS_HTML__
    </section>
  </main>
__UPDATE_BAR_HTML__
</div>

<!-- Connect MCP Client Modal Popup -->
__CONNECT_MODAL_HTML__

<!-- QR Code Modal Dialog -->
__QR_MODAL_HTML__

<!-- Appearance & Theme Studio Modal Dialog -->
__THEME_MODAL_HTML__

<!-- Custom CLI Modal Dialog -->
__CUSTOM_CLI_MODAL_HTML__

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
      tabTools: "Tools",
      tabLogs: "Logs",
      themeModalTitle: "Appearance & Themes",
      themeModalSub: "Customize light/dark mode, color scheme, background texture, and corners.",
      themeModeLabel: "Color Mode",
      themeModeSystem: "System",
      themeModeLight: "Light",
      themeModeDark: "Dark",
      themePresetLabel: "Color Scheme",
      themeSavedLabel: "My Themes",
      themeCustomAccentLabel: "Custom Accent & Save Theme",
      themeSaveNamePlaceholder: "Theme name...",
      themeSaveBtn: "Save",
      themeDeleteBtn: "Delete theme",
      themeNameRequired: "Enter a theme name",
      themeSavedToast: "Theme saved",
      themeDeletedToast: "Theme deleted",
      themeResetToast: "Theme reset",
      themeTextureLabel: "Background Texture",
      themeUploadImageBtn: "Upload Image",
      themeTexNone: "None",
      themeTexAurora: "Aurora",
      themeTexDots: "Dots",
      themeTexGrid: "Grid",
      themeTexDiagonal: "Lines",
      themeTexWaves: "Waves",
      themeTexHex: "Hex",
      themeTexCustom: "Photo",
      themeOpacityLabel: "Opacity",
      themeBlurLabel: "Blur",
      themeSurfaceOpacityLabel: "Panel Opacity",
      themeInvalidImage: "Please choose a valid image file",
      themeImageApplied: "Background image applied",
      themeSurfaceLabel: "Surface Style",
      themeSurfaceNeutral: "Neutral",
      themeSurfaceTinted: "Tinted",
      themeSurfaceContrast: "Contrast",
      themeRadiusLabel: "Corners",
      themeRadiusSharp: "Sharp",
      themeRadiusBalanced: "Balanced",
      themeRadiusSoft: "Soft",
      themeResetBtn: "Reset Default",
      themeDoneBtn: "Done",
      themeSwitchToDark: "Switch to Dark mode",
      themeSwitchToLight: "Switch to Light mode",
      toolsHarnessImportsTitle: "IMPORT FROM HARNESSES",
      toolsHarnessImportsHint: "One-click import of MCP servers and skills from installed AI harnesses (OpenCode, Codex, Antigravity, Claude Code, DeepSeek Harness, Hermes). Toggle a harness ON to expose its tools below, or expand it to inspect what is inside.",
      toolsMcpTitle: "LOCAL MCP SERVERS",
      toolsAddMcp: "+ Add MCP",
      toolsMcpHint: "Local MCP servers added here are automatically exposed at /mcp/<slug> through your active tunnel (Tailscale Funnel, Cloudflare, or Localhost) using this node's auth token.",
      toolsMcpEmpty: "No local MCP servers yet. Click \"+ Add MCP\" to expose a local stdio or HTTP MCP server over your active tunnel.",
      toolsSkillsTitle: "SKILLS",
      toolsOpenFolder: "Open Folder",
      toolsResetDefault: "Default",
      toolsSkillsHint: "Drop any <skill-name>/SKILL.md folder or <name>.md file into this directory — it appears in the list automatically.",
      toolsSkillsEmpty: "No skills found in this folder yet. Drop a <name>/SKILL.md folder or <name>.md file to add one.",
      toolsModalAddTitle: "Add Local MCP Server",
      toolsFieldName: "Name",
      toolsFieldSlug: "Endpoint Slug (/mcp/...)",
      toolsFieldTransport: "Transport",
      toolsFieldCommand: "Command",
      toolsFieldArgs: "Arguments (space-separated)",
      toolsFieldCwd: "Working Directory (optional)",
      toolsFieldEnv: "Environment Variables (KEY=VALUE per line, optional)",
      toolsFieldUrl: "Local MCP Endpoint URL",
      toolsFieldHeaders: "Headers (Header: Value per line, optional)",
      btnBrowse: "Browse",
      btnSave: "Save",
      btnCancel: "Cancel",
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
      reveal: "Reveal",
      hide: "Hide",
      close: "Close",
      copy: "Copy",
      btnScanMachine: "Scan Machine",
      btnScanning: "Scanning…",
      orchScanMachine: "Scan Machine",
      orchScanning: "Scanning…",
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
      liveBadge: "Live",
      modeLabel: "Mode",
      workspaceLabel: "Home / Workspace",
      mcpTitle: "MCP Connection & QR",
      authModeBearer: "bearer",
      authModeNoAuth: "no-auth",
      mcpEndpoint: "MCP Endpoint",
      bearerToken: "Bearer Token",
      tokenDisabled: "Disabled (no-auth)",
      regenerate: "Regenerate",
      copyClientJson: "Copy Client JSON (Claude / Gemini / Cursor)",
      qrExpandShort: "Expand",
      qrHoverClickHint: "Hover to preview · Click to enlarge",
      qrModalTitle: "Connect MCP Client",
      qrModeUrl: "MCP URL",
      qrModeJson: "Client JSON",
      labelMcpEndpoint: "MCP Endpoint",
      labelBearerToken: "Bearer Token",
      labelClientJson: "Client Config JSON",
      labelMcpUrl: "MCP URL",
      labelClientJsonShort: "Client JSON",
      card2faTitle: "2FA Password Protection",
      card2faSub: "Require a second-factor password in addition to the node token",
      labelNew2faPwd: "New 2FA password",
      labelConfirm2faPwd: "Confirm password",
      orchTitle: "Orchestrator Mode",
      orchOn: "ON",
      orchOff: "OFF",
      labelMaxParallel: "Max Parallel Runs",
      subMaxParallel: "Concurrent subagent runs allowed (1–8, applies immediately)",
      orchMaxParallelTitle: "Max Parallel Runs",
      orchMaxParallelSub: "Concurrent subagent runs allowed (1–8, applies immediately)",
      orchEnforcementTitle: "Strict enforcement",
      orchEnforcementSub: "Block direct edits & shell without a write lease — require orchestrator dispatch or orchestrator_lease",
      orchEnforcementTooltip: "Blocks direct file edits and shell commands from the orchestrator without a write lease. Agents must delegate via orchestrator_dispatch or mint a scoped lease for a native subagent.",
      orchZeroModelsWarn: "Orchestrator is ON, but 0 models are enabled. Enable at least one CLI harness or API endpoint with models below.",
      orchCliTitle: "Installed CLI Harnesses",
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
      orchRunsSub: "Real-time task execution log",
      orchSourcesTitle: "Harnesses & Endpoints",
      orchSourcesSub: "Configured harnesses & APIs",
      orchLiveStreaming: "LIVE STREAMING",
      orchStandby: "STANDBY",
      orchSubagentsUnit: "SUBAGENTS",
      orchActiveLabel: "Active",
      orchCompletedLabel: "Completed",
      orchFilterActiveTitle: "Show or hide active subagent runs",
      orchFilterCompletedTitle: "Show or hide completed subagent runs",
      orchFilterShowAll: "Show all runs",
      orchFilterAllHidden: "All subagent runs are hidden by the filters.",
      orchAutoScroll: "Auto-scroll",
      orchMonitorFooterOn: "• Connected to Orchestrator • Auto-scrolling to bottom •",
      orchMonitorFooterOff: "• Connected to Orchestrator • Auto-scroll paused •",
      orchClearFinished: "Clear Finished",
      orchNoRuns: "No subagent runs yet. Dispatch tasks via MCP orchestrator_dispatch.",
      orchCancelRun: "Cancel",
      orchOutputShow: "Show output",
      orchOutputHide: "Hide output",
      orchNoOutputYet: "(no output yet)",
      orchLoadingDetails: "Loading details…",
      orchDetailsUnavailable: "(details no longer available)",
      run_queued: "QUEUED",
      run_running: "RUNNING",
      run_succeeded: "SUCCEEDED",
      run_failed: "FAILED",
      run_timed_out: "TIMED OUT",
      run_cancelled: "CANCELLED",
      orchReloadManifests: "Reload Manifests",
      orchReloadingManifests: "Reloading…",
      orchManifestsReloaded: "Manifests reloaded",
      orchManifestBadge: "Manifest",
      orchPruneWorktrees: "Prune Worktrees",
      orchWorktreesPruned: "Orphan worktrees pruned",
      orchWorktreeCleaned: "Worktree cleaned up",
      orchMarkSeen: "Mark Seen",
      orchDiff: "Diff",
      orchCleanup: "Cleanup",
      orchDiffModalTitle: "Worktree Diff",
      orchDiffEmpty: "(no changes in worktree)",
      orchBlockedPrefix: "Blocked:",
      orchFilesChanged: "files",
      orchClose: "Close",
      agent_queued: "QUEUED",
      agent_working: "WORKING",
      agent_blocked: "BLOCKED",
      agent_done: "DONE",
      agent_idle: "IDLE",
      agent_failed: "FAILED",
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
      mcpConnectHelpTitle: "How to connect MCP client",
      connectModalTitle: "Connect MCP Client",
      connectModalSub: "Copy the endpoint URL or JSON config into your AI assistant",
      connect2faTitle: "2FA Password Protection is active",
      connect2faBody: "Use <code>&lt;token&gt;:&lt;password&gt;</code> in the URL/Bearer token or send the <code>X-RHM-Password</code> header.",
      tabRawJson: "Raw JSON & URL",
      labelSseUrl: "MCP Endpoint URL (Gemini)",
      labelChatgptUrl: "Streamable HTTP URL (ChatGPT Web)",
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
        'Click <strong>Add connector</strong> and paste the <em>MCP</em> URL below.'
      ],
      stepsChatgpt: [
        'Open <a href="https://chatgpt.com/#settings/Connectors" target="_blank" rel="noreferrer">ChatGPT Settings → Connectors</a> and enable <strong>Developer Mode</strong>.',
        'Click <strong>Add custom connector</strong> (or <strong>Create</strong>) and paste the <em>Streamable HTTP</em> URL below.'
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
      tabTools: "Инструменты",
      tabLogs: "Логи",
      themeModalTitle: "Оформление и темы",
      themeModalSub: "Настройте светлую или тёмную тему, цветовую схему, текстуру фона и скругления.",
      themeModeLabel: "Режим темы",
      themeModeSystem: "Системная",
      themeModeLight: "Светлая",
      themeModeDark: "Тёмная",
      themePresetLabel: "Цветовая схема",
      themeSavedLabel: "Мои темы",
      themeCustomAccentLabel: "Свой акцент и сохранение темы",
      themeSaveNamePlaceholder: "Название темы...",
      themeSaveBtn: "Сохранить",
      themeDeleteBtn: "Удалить тему",
      themeNameRequired: "Введите название темы",
      themeSavedToast: "Тема сохранена",
      themeDeletedToast: "Тема удалена",
      themeResetToast: "Тема сброшена",
      themeTextureLabel: "Текстура фона",
      themeUploadImageBtn: "Своё фото",
      themeTexNone: "Нет",
      themeTexAurora: "Аврора",
      themeTexDots: "Точки",
      themeTexGrid: "Сетка",
      themeTexDiagonal: "Линии",
      themeTexWaves: "Волны",
      themeTexHex: "Соты",
      themeTexCustom: "Фото",
      themeOpacityLabel: "Прозрачность",
      themeBlurLabel: "Размытие",
      themeSurfaceOpacityLabel: "Прозрачность панелей",
      themeInvalidImage: "Выберите корректный файл изображения",
      themeImageApplied: "Фоновое изображение установлено",
      themeSurfaceLabel: "Стиль поверхностей",
      themeSurfaceNeutral: "Нейтральный",
      themeSurfaceTinted: "С оттенком",
      themeSurfaceContrast: "Контрастный",
      themeRadiusLabel: "Скругления",
      themeRadiusSharp: "Строгие",
      themeRadiusBalanced: "Баланс",
      themeRadiusSoft: "Мягкие",
      themeResetBtn: "Сбросить",
      themeDoneBtn: "Готово",
      themeSwitchToDark: "Переключить на тёмную тему",
      themeSwitchToLight: "Переключить на светлую тему",
      toolsHarnessImportsTitle: "ИМПОРТ ИЗ ХАРНЕСОВ",
      toolsHarnessImportsHint: "Быстрый импорт MCP-серверов и скиллов из установленных харнесов (OpenCode, Codex, Antigravity, Claude Code, DeepSeek Harness, Hermes) в один клик. Включите переключатель харнеса, чтобы добавить его инструменты в список ниже, или раскройте для просмотра.",
      toolsMcpTitle: "ЛОКАЛЬНЫЕ MCP СЕРВЕРЫ",
      toolsAddMcp: "+ Добавить MCP",
      toolsMcpHint: "Добавленные локальные MCP-серверы автоматически публикуются по пути /mcp/<slug> через активный туннель (Tailscale Funnel, Cloudflare или Localhost) с защитой токеном узла.",
      toolsMcpEmpty: "Локальных MCP-серверов пока нет. Нажми «+ Добавить MCP», чтобы поднять эндпоинт через активный туннель.",
      toolsSkillsTitle: "СКИЛЛЫ (SKILLS)",
      toolsOpenFolder: "Открыть папку",
      toolsResetDefault: "По умолчанию",
      toolsSkillsHint: "Положи в эту папку директорию <имя>/SKILL.md или файл <имя>.md — скилл сразу появится в списке.",
      toolsSkillsEmpty: "В этой папке пока нет скиллов. Закинь <имя>/SKILL.md или <имя>.md, и он появится автоматически.",
      toolsModalAddTitle: "Добавить локальный MCP-сервер",
      toolsFieldName: "Название",
      toolsFieldSlug: "Slug эндпоинта (/mcp/...)",
      toolsFieldTransport: "Транспорт",
      toolsFieldCommand: "Команда",
      toolsFieldArgs: "Аргументы (через пробел)",
      toolsFieldCwd: "Рабочая папка (опционально)",
      toolsFieldEnv: "Переменные окружения (KEY=VALUE построчно)",
      toolsFieldUrl: "Локальный URL MCP-сервера",
      toolsFieldHeaders: "Заголовки (Header: Value построчно)",
      btnBrowse: "Обзор",
      btnSave: "Сохранить",
      btnCancel: "Отмена",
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
      reveal: "Показать",
      hide: "Скрыть",
      close: "Закрыть",
      copy: "Копировать",
      btnScanMachine: "Сканировать ПК",
      btnScanning: "Сканирование…",
      orchScanMachine: "Сканировать ПК",
      orchScanning: "Сканирование…",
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
      liveBadge: "На лету",
      modeLabel: "Режим",
      workspaceLabel: "Рабочая папка",
      mcpTitle: "Подключение MCP и QR",
      authModeBearer: "токен",
      authModeNoAuth: "без токена",
      mcpEndpoint: "MCP-эндпоинт",
      bearerToken: "Токен доступа",
      tokenDisabled: "Отключён (без авторизации)",
      regenerate: "Обновить",
      copyClientJson: "Копировать JSON клиента (Claude / Gemini / Cursor)",
      qrExpandShort: "Увеличить",
      qrHoverClickHint: "Наведите — показать · Клик — увеличить",
      qrModalTitle: "Подключение MCP-клиента",
      qrModeUrl: "MCP URL",
      qrModeJson: "JSON клиента",
      labelMcpEndpoint: "MCP-эндпоинт",
      labelBearerToken: "Токен доступа",
      labelClientJson: "JSON-конфиг клиента",
      labelMcpUrl: "MCP URL",
      labelClientJsonShort: "JSON клиента",
      card2faTitle: "Защита паролем 2FA",
      card2faSub: "Запрашивать второй фактор (пароль) в дополнение к токену узла",
      labelNew2faPwd: "Новый пароль 2FA",
      labelConfirm2faPwd: "Подтвердите пароль",
      orchTitle: "Режим оркестратора",
      orchOn: "ВКЛ",
      orchOff: "ВЫКЛ",
      labelMaxParallel: "Макс. параллельных запусков",
      subMaxParallel: "Одновременных субагентов (1–8, применяется сразу)",
      orchMaxParallelTitle: "Макс. параллельных запусков",
      orchMaxParallelSub: "Одновременных субагентов (1–8, применяется сразу)",
      orchEnforcementTitle: "Принудительный режим",
      orchEnforcementSub: "Блокировать прямые правки и shell без мандата — требовать оркестратор или orchestrator_lease",
      orchEnforcementTooltip: "Блокирует прямые правки файлов и shell-команды от оркестратора без мандата. Агенты обязаны делегировать задачи через оркестратор или выписывать временный lease для нативного субагента.",
      orchZeroModelsWarn: "Оркестратор включён, но выбрано 0 моделей. Включите хотя бы один CLI-агент или API-эндпоинт с моделями ниже.",
      orchCliTitle: "Установленные CLI-агенты",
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
      orchRunsSub: "Журнал выполнения задач в реальном времени",
      orchSourcesTitle: "Агенты и эндпоинты",
      orchSourcesSub: "Настроенные CLI-агенты и API",
      orchLiveStreaming: "АКТИВНЫЙ ПОТОК",
      orchStandby: "ОЖИДАНИЕ",
      orchSubagentsUnit: "СУБАГЕНТОВ",
      orchActiveLabel: "Активно",
      orchCompletedLabel: "Завершено",
      orchFilterActiveTitle: "Показать или скрыть активные запуски субагентов",
      orchFilterCompletedTitle: "Показать или скрыть завершённые запуски субагентов",
      orchFilterShowAll: "Показать все запуски",
      orchFilterAllHidden: "Все запуски субагентов скрыты фильтрами.",
      orchAutoScroll: "Автопрокрутка",
      orchMonitorFooterOn: "• Подключено к оркестратору • Автопрокрутка вниз •",
      orchMonitorFooterOff: "• Подключено к оркестратору • Автопрокрутка приостановлена •",
      orchClearFinished: "Очистить завершённые",
      orchNoRuns: "Запусков субагентов пока нет. Отправляйте задачи через MCP orchestrator_dispatch.",
      orchCancelRun: "Отменить",
      orchOutputShow: "Показать вывод",
      orchOutputHide: "Скрыть вывод",
      orchNoOutputYet: "(вывода пока нет)",
      orchLoadingDetails: "Загрузка подробностей…",
      orchDetailsUnavailable: "(подробности больше недоступны)",
      run_queued: "В ОЧЕРЕДИ",
      run_running: "ВЫПОЛНЯЕТСЯ",
      run_succeeded: "ГОТОВО",
      run_failed: "ОШИБКА",
      run_timed_out: "ТАЙМАУТ",
      run_cancelled: "ОТМЕНЁН",
      orchReloadManifests: "Обновить манифесты",
      orchReloadingManifests: "Обновление…",
      orchManifestsReloaded: "Манифесты обновлены",
      orchManifestBadge: "Манифест",
      orchPruneWorktrees: "Очистить worktree",
      orchWorktreesPruned: "Лишние worktree очищены",
      orchWorktreeCleaned: "Worktree удалён",
      orchMarkSeen: "Отметить просмотренным",
      orchDiff: "Дифф",
      orchCleanup: "Очистить",
      orchDiffModalTitle: "Дифф worktree",
      orchDiffEmpty: "(нет изменений в worktree)",
      orchBlockedPrefix: "Заблокировано:",
      orchFilesChanged: "ф.",
      orchClose: "Закрыть",
      agent_queued: "В ОЧЕРЕДИ",
      agent_working: "В РАБОТЕ",
      agent_blocked: "ЗАБЛОКИРОВАН",
      agent_done: "ГОТОВО",
      agent_idle: "ПРОСМОТРЕНО",
      agent_failed: "ОШИБКА",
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
      mcpConnectHelpTitle: "Как подключить MCP-клиент",
      connectModalTitle: "Подключить MCP-клиент",
      connectModalSub: "Скопируйте ссылку или JSON-конфиг в вашего ИИ-ассистента",
      connect2faTitle: "Включена защита паролем 2FA",
      connect2faBody: "Используйте <code>&lt;token&gt;:&lt;password&gt;</code> в URL/Bearer-токене или передавайте заголовок <code>X-RHM-Password</code>.",
      tabRawJson: "Raw JSON и URL",
      labelSseUrl: "MCP-адрес (Gemini)",
      labelChatgptUrl: "Streamable HTTP-ссылка (ChatGPT Web)",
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
        'Нажмите <strong>Добавить коннектор</strong> и вставьте <em>MCP</em>-ссылку ниже.'
      ],
      stepsChatgpt: [
        'Откройте <a href="https://chatgpt.com/#settings/Connectors" target="_blank" rel="noreferrer">Настройки ChatGPT → Коннекторы</a> и включите <strong>Режим разработчика</strong> (Developer Mode).',
        'Нажмите <strong>Add custom connector</strong> (или <strong>Create</strong>) и вставьте <em>Streamable HTTP</em>-ссылку ниже.'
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
    mcpEndpoint: "",
    clientConfigJson: "",
    qrSvg: "",
    orchestrator: { enabled: false, enforcement_mode: "lease", max_parallel_runs: 4, cli_harnesses: [], api_endpoints: [] },
    recentRuns: [],
    recentLogs: []
  };

  let activeTab = "node";
  let pollTimer = null;
  let pollInFlight = false;
  let updateFastPollTimer = null;
  let restartPollTimer = null;
  let sigNode = "";
  let sigHarnesses = "";
  let sigEndpoints = "";
  let activeWorktreeDiff = null;
  let lastLogsSig = "";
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
  const runScrollPrefs = new Map();
  let suppressScrollTrack = false;
  let orchAutoScroll = true;
  const expandedRunActionKeys = new Set();
  const copiedRunActionTimers = new Map();
  let renderedRunActionEntries = new Map();
  const expandedLogs = new Set();
  const copiedLogTimers = new Map();
  let renderedLogEntries = [];
  // Rich tool details re-run JSON parsing plus regex highlighting. Cache the
  // rendered result so the 2s poll never repeats that work for unchanged rows.
  const TOOL_DETAIL_CACHE_LIMIT = 200;
  const toolDetailCache = new Map();

  // /api/web/state stays slim: heavy run output and log payloads load on
  // demand when a card/row is expanded. Fetched details live in bounded
  // oldest-evicted Map caches; completed runs/logs stay cached while
  // still-running runs are refreshed while expanded so live output stays
  // fresh.
  const RUN_DETAIL_CACHE_LIMIT = 64;
  const LOG_DETAIL_CACHE_LIMIT = 64;
  const DETAIL_RETRY_MS = 2500;
  const runDetailCache = new Map();  // rid -> { status, run, fetchedAt, refreshing }
  const logDetailCache = new Map();  // call_id string -> { status, entry, fetchedAt }
  const pendingRunDetailFetches = new Set();
  const pendingLogDetailFetches = new Set();

  // Bounded-cache insert helper: refresh recency and evict the oldest entry
  // beyond the limit.
  function rememberBoundedDetail(cache, limit, key, detail) {
    cache.delete(key);
    cache.set(key, detail);
    while (cache.size > limit) {
      const oldest = cache.keys().next().value;
      if (oldest === undefined) break;
      cache.delete(oldest);
    }
    return detail;
  }

  function rememberRunDetail(rid, detail) {
    return rememberBoundedDetail(runDetailCache, RUN_DETAIL_CACHE_LIMIT, rid, detail);
  }

  function rememberLogDetail(callId, detail) {
    return rememberBoundedDetail(logDetailCache, LOG_DETAIL_CACHE_LIMIT, String(callId), detail);
  }

  function logDetailReady(callId) {
    const cached = logDetailCache.get(String(callId));
    return Boolean(cached && cached.status === "ready" && cached.entry);
  }

  function runDetailRun(rid) {
    const cached = runDetailCache.get(String(rid));
    return cached && cached.status === "ready" ? cached.run : null;
  }

  // Fetch the full log entry (args_full / result_full) on demand. On success
  // the merged entry changes the renderLogs signature, so the next render
  // paints the rich details without collapsing the expanded row.
  async function fetchLogDetails(callId) {
    const key = String(callId);
    if (pendingLogDetailFetches.has(key)) return;
    pendingLogDetailFetches.add(key);
    try {
      const res = await fetch("/api/web/logs/" + encodeURIComponent(key), {
        cache: "no-store",
        credentials: "same-origin"
      });
      if (res.status === 401) {
        showView(false);
        return;
      }
      let data = null;
      try { data = await res.json(); } catch (_) {}
      if (!res.ok || !data || data.call_id == null) {
        // 404: the entry is no longer stored (e.g. logs were cleared).
        rememberLogDetail(key, { status: "missing", entry: null, fetchedAt: Date.now() });
      } else {
        rememberLogDetail(key, { status: "ready", entry: data, fetchedAt: Date.now() });
      }
      renderLogs();
    } catch (_) {
      // Transient failure: forget the loading marker so a later poll can
      // retry while the row stays expanded.
      const cached = logDetailCache.get(key);
      if (cached && cached.status === "loading") logDetailCache.delete(key);
    } finally {
      pendingLogDetailFetches.delete(key);
    }
  }

  // Fetch the full run payload (full_output + complete actions) on demand
  // and refresh the rendered card. Background refreshes (for still-running
  // runs) keep the previous payload visible until the new one lands.
  async function fetchRunDetail(rid) {
    if (pendingRunDetailFetches.has(rid)) return;
    pendingRunDetailFetches.add(rid);
    try {
      const res = await fetch("/api/web/runs/" + encodeURIComponent(rid), {
        cache: "no-store",
        credentials: "same-origin"
      });
      if (res.status === 401) {
        showView(false);
        return;
      }
      let data = null;
      try { data = await res.json(); } catch (_) {}
      if (!res.ok || !data || String(data.run_id || "") !== String(rid)) {
        // 404: the run is no longer tracked (e.g. cleared while expanded).
        rememberRunDetail(rid, { status: "missing", run: null, fetchedAt: Date.now() });
      } else {
        rememberRunDetail(rid, { status: "ready", run: data, fetchedAt: Date.now() });
      }
      renderRuns();
    } catch (_) {
      // Transient failure: drop the loading marker so a later poll retries
      // while the card stays expanded; a failed background refresh keeps
      // the previous ready payload visible.
      const cached = runDetailCache.get(rid);
      if (cached && cached.status === "loading") runDetailCache.delete(rid);
    } finally {
      pendingRunDetailFetches.delete(rid);
    }
  }

  // Called from renderRuns for expanded cards. Completed runs are fetched
  // once and stay cached; still-running runs are re-fetched on a short TTL
  // so live output keeps streaming while expanded.
  function ensureRunDetail(rid, run) {
    const cached = runDetailCache.get(rid);
    if (cached) {
      const staleDetail = Boolean(
        cached.run &&
        (isActiveRun(cached.run) !== isActiveRun(run) ||
         (run && run.output_chars != null && cached.run.output_chars !== run.output_chars) ||
         (run && run.action_count != null && cached.run.action_count !== run.action_count))
      );
      const retryWindowOk = Date.now() - (cached.lastAttemptAt || cached.fetchedAt || 0) > DETAIL_RETRY_MS;
      const terminalRetryOk = staleDetail && Date.now() - (cached.lastAttemptAt || 0) > 500;
      if (
        cached.status === "ready" &&
        !cached.refreshing &&
        (terminalRetryOk || (isActiveRun(run) && retryWindowOk))
      ) {
        cached.refreshing = true;
        cached.lastAttemptAt = Date.now();
        fetchRunDetail(rid).finally(function () {
          const current = runDetailCache.get(rid);
          if (current) current.refreshing = false;
        });
      }
      return cached;
    }
    const loadingEntry = rememberRunDetail(rid, { status: "loading", run: null, fetchedAt: Date.now(), lastAttemptAt: Date.now() });
    fetchRunDetail(rid);
    return loadingEntry;
  }


  const RUN_FILTERS_STORAGE_KEY = "rhm_run_filters_v1";
  let runFilters = (function () {
    try {
      const raw = localStorage.getItem(RUN_FILTERS_STORAGE_KEY);
      if (raw) {
        const parsed = JSON.parse(raw);
        if (parsed && typeof parsed === "object") {
          return {
            active: parsed.active !== false,
            completed: parsed.completed !== false
          };
        }
      }
    } catch (_) {}
    return { active: true, completed: true };
  })();

  function saveRunFilters() {
    try {
      localStorage.setItem(RUN_FILTERS_STORAGE_KEY, JSON.stringify({
        active: runFilters.active !== false,
        completed: runFilters.completed !== false
      }));
    } catch (_) {}
  }

  function isActiveRun(run) {
    const status = String((run && run.status) || "").toLowerCase();
    return status === "running" || status === "queued";
  }

  function applyRunFilterButton(btn, kind, enabled) {
    if (!btn) return;
    const on = enabled !== false;
    btn.classList.add("run-filter-toggle");
    btn.classList.toggle("is-on", on);
    btn.classList.toggle("is-off", !on);
    btn.setAttribute("aria-pressed", on ? "true" : "false");
    const title = t(kind === "active" ? "orchFilterActiveTitle" : "orchFilterCompletedTitle");
    btn.setAttribute("title", title);
    btn.setAttribute("aria-label", title);
  }

  function ensureRunFilterButtons() {
    [["orchActiveCountPill", "active"], ["orchCompletedCountPill", "completed"]].forEach(function (pair) {
      const el = document.getElementById(pair[0]);
      if (!el) return;
      if (el.tagName === "BUTTON") {
        if (!el.getAttribute("data-run-filter")) el.setAttribute("data-run-filter", pair[1]);
        if (typeof el.onclick !== "function") {
          el.onclick = function () { toggleRunFilter(pair[1]); };
        }
        return;
      }
      const btn = document.createElement("button");
      btn.type = "button";
      btn.id = el.id;
      btn.className = (el.className ? el.className + " " : "") + "run-filter-toggle";
      btn.setAttribute("data-run-filter", pair[1]);
      btn.innerHTML = el.innerHTML;
      btn.onclick = function () { toggleRunFilter(pair[1]); };
      if (el.parentNode) el.parentNode.replaceChild(btn, el);
    });
  }

  function toggleRunFilter(kind) {
    if (kind !== "active" && kind !== "completed") return;
    runFilters[kind] = !(runFilters[kind] !== false);
    saveRunFilters();
    renderRuns();
  }
  window.toggleRunFilter = toggleRunFilter;

  function showAllRunFilters() {
    runFilters.active = true;
    runFilters.completed = true;
    saveRunFilters();
    renderRuns();
  }
  window.showAllRunFilters = showAllRunFilters;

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

  function formatCallsToday(n) {
    if (currentLang === "ru") {
      return n + " " + ruPlural(n, "вызов сегодня", "вызова сегодня", "вызовов сегодня");
    }
    return n + (n === 1 ? " call today" : " calls today");
  }

  function formatSseSessions(n) {
    if (currentLang === "ru") {
      return n + " " + ruPlural(n, "SSE-сессия", "SSE-сессии", "SSE-сессий");
    }
    return n + (n === 1 ? " SSE session" : " SSE sessions");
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
    if (typeof window.refreshUpdateBarLanguage === "function") window.refreshUpdateBarLanguage();
    renderLoginGate();
    updateConnectModalContent();
    sigNode = "";
    sigHarnesses = "";
    sigEndpoints = "";
    lastLogsSig = "";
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
    document.querySelectorAll("[data-i18n-title]").forEach(function (el) {
      const key = el.getAttribute("data-i18n-title");
      if (key) el.setAttribute("title", t(key));
    });
    document.querySelectorAll("[data-i18n-placeholder]").forEach(function (el) {
      const key = el.getAttribute("data-i18n-placeholder");
      if (key) el.setAttribute("placeholder", t(key));
    });
    if (typeof renderConnectSteps === "function") {
      renderConnectSteps();
    }
    if (typeof updateOrchMonitorFooter === "function") {
      updateOrchMonitorFooter();
    }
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
      closeQrModal();
      // Drop lazily fetched run/log payloads so a previous session's details
      // are never rendered after the next authentication change.
      runDetailCache.clear();
      logDetailCache.clear();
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
    ["node", "orchestrator", "tools", "logs"].forEach(function (name) {
      const sec = document.getElementById("tab-" + name);
      if (sec) sec.classList.toggle("hidden", name !== tab);
    });
    if (tab === "logs") {
      const list = document.getElementById("logsList");
      if (list) list.scrollTop = list.scrollHeight;
    } else if (tab === "orchestrator") {
      requestAnimationFrame(function () { syncRunOutputsToBottom(); });
    }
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
  const sendControl = postControl;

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
      await sendControl({ action: "orchestrator", op: "set_enabled", enabled: Boolean(enabled) });
      await fetchState(true);
    } catch (e) {
      showToast(e.message);
      await fetchState(true);
    }
  }
  window.toggleOrchEnabled = toggleOrchEnabled;

  function onOrchEnabledChange(enabled) {
    return toggleOrchEnabled(enabled);
  }
  window.onOrchEnabledChange = onOrchEnabledChange;

  async function setMaxParallel(val) {
    const n = parseInt(val, 10);
    if (!n || n < 1 || n > 8) return;
    try {
      await sendControl({ action: "orchestrator", op: "update_settings", max_parallel_runs: n });
      await fetchState(true);
    } catch (e) { showToast(e.message); }
  }
  window.setMaxParallel = setMaxParallel;

  function commitOrchMaxParallel() {
    const sel = document.getElementById("selOrchMaxParallel");
    if (!sel) return;
    return setMaxParallel(sel.value);
  }
  window.commitOrchMaxParallel = commitOrchMaxParallel;

  async function setEnforcementMode(val) {
    const mode = val === "advisory" ? "advisory" : "lease";
    try {
      await sendControl({ action: "orchestrator", op: "update_settings", enforcement_mode: mode });
      await fetchState(true);
    } catch (e) {
      showToast(e.message);
      await fetchState(true);
    }
  }
  window.setEnforcementMode = setEnforcementMode;

  function onOrchEnforcementChange(checked) {
    return setEnforcementMode(checked ? "lease" : "advisory");
  }
  window.onOrchEnforcementChange = onOrchEnforcementChange;

  async function scanHarnesses() {
    const btn = document.getElementById("btnScanMachine");
    if (btn) {
      btn.disabled = true;
      btn.textContent = t("orchScanning");
    }
    try {
      await sendControl({ action: "orchestrator", op: "scan" });
      showToast(t("msgScanComplete"));
      await fetchState(true);
    } catch (e) {
      showToast(e.message);
    } finally {
      if (btn) {
        btn.disabled = false;
        btn.textContent = t("orchScanMachine");
      }
    }
  }
  window.scanHarnesses = scanHarnesses;

  function onScanHarnesses() {
    return scanHarnesses();
  }
  window.onScanHarnesses = onScanHarnesses;

  async function onReloadManifests() {
    const btn = document.getElementById("btnReloadManifests");
    if (btn) {
      btn.disabled = true;
      btn.textContent = t("orchReloadingManifests");
    }
    try {
      const res = await postControl({ action: "orchestrator", op: "reload_manifests" });
      if (res && res.orchestrator) {
        appState.orchestrator = res.orchestrator;
        sigHarnesses = "";
        renderOrchestrator();
      }
      showToast(t("orchManifestsReloaded"));
      await fetchState(true);
    } catch (e) {
      showToast(e.message);
    } finally {
      if (btn) {
        btn.disabled = false;
        btn.textContent = t("orchReloadManifests");
      }
    }
  }
  window.onReloadManifests = onReloadManifests;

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
    let set;
    if (selectAll) {
      // Only currently visible (unfiltered & active-provider) models should end up checked.
      if (visible.length === 0) return;
      set = new Set(visible);
    } else {
      set = new Set(h.allowed_models || []);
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
    if (btn) btn.textContent = apiKeyVisible ? t("hide") : t("reveal");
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
    else {
      expandedRuns.clear();
      expandedRuns.add(runId);
      const runs = Array.isArray(appState.recentRuns) ? appState.recentRuns : [];
      const found = runs.find(function (r) { return String(r.run_id) === String(runId); });
      if (found && String(found.agent_state || "").toLowerCase() === "done" && !found.seen) {
        markRunSeen(runId);
      }
    }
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
      await sendControl({ action: "orchestrator", op: "clear_finished" });
      await fetchState(true);
    } catch (e) { showToast(e.message); }
  }
  window.clearFinishedRuns = clearFinishedRuns;

  function onClearFinishedRuns() {
    return clearFinishedRuns();
  }
  window.onClearFinishedRuns = onClearFinishedRuns;

  function formatDiffHtml(diffText) {
    if (!diffText) return '<span class="diff-line-meta">' + escHtml(t("orchDiffEmpty")) + "</span>";
    return String(diffText).split("\n").map(function (line) {
      if (line.startsWith("+++") || line.startsWith("---") || line.startsWith("diff --git") || line.startsWith("index ")) {
        return '<span class="diff-line-meta">' + escHtml(line) + "</span>";
      }
      if (line.startsWith("@@")) {
        return '<span class="diff-line-hunk">' + escHtml(line) + "</span>";
      }
      if (line.startsWith("+")) {
        return '<span class="diff-line-add">' + escHtml(line) + "</span>";
      }
      if (line.startsWith("-")) {
        return '<span class="diff-line-del">' + escHtml(line) + "</span>";
      }
      return escHtml(line);
    }).join("\n");
  }

  function renderWorktreeDiffModal() {
    const modal = document.getElementById("worktreeDiffModal");
    if (!modal) return;
    if (!activeWorktreeDiff) {
      modal.classList.add("hidden");
      return;
    }
    const metaEl = document.getElementById("worktreeDiffMeta");
    const bodyEl = document.getElementById("worktreeDiffBody");
    if (metaEl) {
      const parts = [];
      if (activeWorktreeDiff.branch) parts.push("git: " + activeWorktreeDiff.branch);
      if (activeWorktreeDiff.job_id) parts.push(activeWorktreeDiff.job_id);
      metaEl.textContent = parts.join(" · ");
    }
    if (bodyEl) {
      bodyEl.innerHTML = formatDiffHtml(activeWorktreeDiff.diff || "");
    }
    modal.classList.remove("hidden");
  }

  async function markRunSeen(runId) {
    try {
      await postControl({ action: "orchestrator", op: "mark_runs_seen", run_ids: [runId] });
      await fetchState(true);
    } catch (e) { showToast(e.message); }
  }
  window.markRunSeen = markRunSeen;

  async function openWorktreeDiff(runId) {
    try {
      const res = await postControl({ action: "orchestrator", op: "worktree_diff", job_id: runId });
      activeWorktreeDiff = {
        job_id: (res && res.job_id) || runId,
        branch: (res && (res.worktree_branch || res.branch)) || "",
        diff: (res && typeof res.diff === "string") ? res.diff : ""
      };
      renderWorktreeDiffModal();
      renderRuns();
    } catch (e) { showToast(e.message); }
  }
  window.openWorktreeDiff = openWorktreeDiff;

  function closeWorktreeDiffModal() {
    activeWorktreeDiff = null;
    const modal = document.getElementById("worktreeDiffModal");
    if (modal) modal.classList.add("hidden");
  }
  window.closeWorktreeDiffModal = closeWorktreeDiffModal;

  function copyWorktreeDiff() {
    if (!activeWorktreeDiff || !activeWorktreeDiff.diff) return;
    copyTextWeb(activeWorktreeDiff.diff);
    showToast(t("orchDiffModalTitle") + t("toastCopiedSuffix"));
  }
  window.copyWorktreeDiff = copyWorktreeDiff;

  async function cleanupRunWorktree(runId) {
    try {
      await postControl({ action: "orchestrator", op: "worktree_cleanup", job_id: runId });
      if (activeWorktreeDiff && activeWorktreeDiff.job_id === runId) {
        closeWorktreeDiffModal();
      }
      showToast(t("orchWorktreeCleaned"));
      await fetchState(true);
    } catch (e) { showToast(e.message); }
  }
  window.cleanupRunWorktree = cleanupRunWorktree;

  async function onPruneWorktrees() {
    try {
      await postControl({ action: "orchestrator", op: "worktree_cleanup", prune_orphans: true });
      showToast(t("orchWorktreesPruned"));
      await fetchState(true);
    } catch (e) { showToast(e.message); }
  }
  window.onPruneWorktrees = onPruneWorktrees;

  function copyRunOutput(event, runId) {
    if (event) event.stopPropagation();
    const rid = String(runId);
    // Prefer the lazily fetched full output; fall back to the light polling
    // fields when the detail payload was never loaded or has been evicted.
    const detailRun = runDetailRun(rid);
    const runs = Array.isArray(appState.recentRuns) ? appState.recentRuns : [];
    const run = runs.find(function (r) { return String(r.run_id) === rid; });
    const text =
      (detailRun && (detailRun.full_output || detailRun.output)) ||
      (run && (run.output || run.output_preview || run.error)) ||
      "";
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
    else { expandedLogs.clear(); expandedLogs.add(key); }
    lastLogsSig = "";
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
      noAuth: appState.noAuth,
      token: appState.token,
      mcpEndpoint: appState.mcpEndpoint,
      clientConfigJson: appState.clientConfigJson,
      qrSvg: appState.qrSvg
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
    pill.className = "status-pill " + (appState.paused ? "paused" : "online");
    pill.textContent = appState.paused ? t("statusPaused") : t("statusOnline");

    const pauseBtn = document.getElementById("btnPauseResume");
    pauseBtn.textContent = appState.paused ? t("btnResume") : t("btnPause");

    const usageChip = document.getElementById("usageChip");
    if (usageChip) usageChip.textContent = formatCallsToday(appState.toolCallsToday);
    const sessionsChip = document.getElementById("sessionsChip");
    if (sessionsChip) sessionsChip.textContent = formatSseSessions(appState.activeSseSessions);

    document.getElementById("btnModeRo").classList.toggle("active", appState.readOnly);
    document.getElementById("btnModeFull").classList.toggle("active", !appState.readOnly);

    const wsInput = document.getElementById("wsInput");
    if (wsInput && document.activeElement !== wsInput) {
      wsInput.value = appState.workspace || "";
    }
    const chkRc = document.getElementById("chkRemoteControl");
    if (chkRc) chkRc.checked = Boolean(appState.remoteControl);

    const tfPill = document.getElementById("twoFactorPill");
    tfPill.className = "brand-tag" + (appState.twoFactorEnabled ? " online" : "");
    tfPill.textContent = appState.twoFactorEnabled ? "ON" : "OFF";
    document.getElementById("btnSet2fa").textContent = appState.twoFactorEnabled ? t("btnUpdate2fa") : t("btnSet2fa");
    document.getElementById("btnClear2fa").classList.toggle("hidden", !appState.twoFactorEnabled);

    renderMcpCredentials({
      visible: Boolean(appState.authenticated),
      noAuth: Boolean(appState.noAuth),
      authMode: appState.noAuth ? "no-auth" : "bearer",
      mcpEndpoint: appState.mcpEndpoint,
      token: appState.noAuth ? "" : appState.token,
      clientConfigJson: appState.clientConfigJson,
      qrUrlSvg: appState.qrSvg,
      qrJsonSvg: "",
      canRegenerate: false
    });

    updateConnectModalContent();
  }

  function renderHarnessesList() {
    const listEl = document.getElementById("orchHarnessesList");
    if (!listEl) return;
    const orch = appState.orchestrator || { cli_harnesses: [] };
    const allHarnesses = Array.isArray(orch.cli_harnesses) ? orch.cli_harnesses : [];
    const detectedCount = allHarnesses.filter(function (h) { return h.detected || h.is_custom; }).length;
    const harnesses = allHarnesses.filter(function (h) { return h.detected || h.is_custom; });
    const countBadge = document.getElementById("orchCliCountBadge");
    if (countBadge) {
      countBadge.textContent = String(detectedCount);
    }

    const nextSig = harnesses.map(function (h) {
      const disabledProvs = harnessDisabledProviders[h.id]
        ? Array.from(harnessDisabledProviders[h.id]).sort().join(",")
        : "";
      return [
        h.id, h.name || "", h.command || "", h.version || "",
        h.detected ? 1 : 0, h.is_custom ? 1 : 0, h.enabled ? 1 : 0,
        h.source || "",
        h.default_model || "",
        (h.providers || []).join(","),
        (h.discovered_models || []).join(","),
        (h.allowed_models || []).join(","),
        formatCacheAge(h.models_updated_at_unix_ms),
        openHarnesses.has(h.id) ? 1 : 0,
        disabledProvs
      ].join("|");
    }).join("\n") + "|" + currentLang;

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
      const source = String(h.source || (h.is_custom ? "custom" : "builtin")).toLowerCase();
      const sourceBadgeHtml = source === "manifest"
        ? '<span class="source-tag">' + escHtml(t("orchManifestBadge")) + "</span>"
        : (source === "custom" ? '<span class="source-tag custom">' + escHtml(t("orchCustomBadge")) + "</span>" : "");
      const badgeText = h.is_custom
        ? (h.detected ? (h.version ? h.version : t("orchDetected")) : t("orchNotFound"))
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
        ? '<div class="field-group" style="margin-top:0;margin-bottom:10px;">' +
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
              '<button type="button" class="btn btn-outlined btn-sm" onclick="setHarnessModelsAll(' + idJson + ', true)">' + escHtml(t("orchSelectAll")) + "</button>" +
              '<button type="button" class="btn btn-outlined btn-sm" onclick="setHarnessModelsAll(' + idJson + ', false)">' + escHtml(t("orchClearSel")) + "</button>" +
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
        : '<div class="toggle-sub">' + escHtml(t("orchNoModels")) + "</div>";

      const controlsHtml =
        '<div class="field-group" style="margin-top:10px;">' +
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
                sourceBadgeHtml +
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
        statusPill = '<span class="status-pill error" title="' + escHtml(ep.last_error || "") + '">' + escHtml(t("orchTestFail")) + "</span>";
      }

      const modelsHtml = models.length
        ? '<div class="model-toolbar">' +
            '<span class="field-label" style="margin-bottom:0;">' + escHtml(t("orchAllowedModelsLabel")) + " (" + allowedSet.size + "/" + models.length + ")</span>" +
            '<div class="input-row">' +
              '<button type="button" class="btn btn-outlined btn-sm" onclick="setEndpointModelsAll(' + idJson + ', true)">' + escHtml(t("orchSelectAll")) + "</button>" +
              '<button type="button" class="btn btn-outlined btn-sm" onclick="setEndpointModelsAll(' + idJson + ', false)">' + escHtml(t("orchClearSel")) + "</button>" +
            "</div></div>" +
          '<div class="model-chips-box">' +
            models.map(function (m) {
              const checked = allowedSet.has(m);
              return '<label class="model-chip ' + (checked ? "checked" : "") + '">' +
                '<input type="checkbox"' + (checked ? " checked" : "") + ' onchange="toggleEndpointModel(' + idJson + ', ' + escHtml(JSON.stringify(m)) + ', this.checked)">' +
                '<span>' + escHtml(m) + "</span></label>";
            }).join("") +
          "</div>"
        : '<div class="toggle-sub">' + escHtml(t("orchNoModels")) + "</div>";

      const controlsHtml =
        '<div class="field-group" style="margin-top:10px;">' +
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
            '<button type="button" class="btn btn-outlined btn-sm"' + (isTesting ? " disabled" : "") + ' onclick="testSavedEndpoint(' + idJson + ')">' + escHtml(isTesting ? t("orchTesting") : t("orchTestEndpoint")) + "</button>" +
            '<button type="button" class="btn btn-outlined btn-sm" onclick="editApiEndpoint(' + idJson + ')">' + escHtml(t("orchEdit")) + "</button>" +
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
            '<button type="button" class="btn btn-outlined btn-sm"' + (fetchingModels ? " disabled" : "") + ' onclick="fetchSavedEndpointModels(' + idJson + ')">' + escHtml(fetchingModels ? t("orchFetching") : t("orchFetchModels")) + "</button>" +
          "</div>" +
          modelsHtml + controlsHtml +
        "</div>" +
      "</div>";
    }).join("");
  }

  function renderOrchestrator() {
    const orch = appState.orchestrator || { enabled: false, enforcement_mode: "lease", max_parallel_runs: 4, cli_harnesses: [], api_endpoints: [] };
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
      statusPill.className = "status-pill " + (enabled ? "online" : "stopped");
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
    const reloadBtn = document.getElementById("btnReloadManifests");
    if (reloadBtn) reloadBtn.classList.toggle("hidden", !enabled);

    const maxParallelRow = document.getElementById("orchMaxParallelRow");
    if (maxParallelRow) maxParallelRow.classList.toggle("hidden", !enabled);

    const sel = document.getElementById("selOrchMaxParallel");
    if (sel && document.activeElement !== sel) {
      const val = Math.min(8, Math.max(1, Number(orch.max_parallel_runs || 4)));
      sel.value = String(val);
    }

    const enforcementRow = document.getElementById("orchEnforcementRow");
    if (enforcementRow) enforcementRow.classList.toggle("hidden", !enabled);

    const chkEnforcement = document.getElementById("chkOrchEnforcement");
    if (chkEnforcement) {
      const mode = orch.enforcement_mode || "lease";
      chkEnforcement.checked = (mode === "lease");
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

  const LOG_COPY_ICON_SVG = '<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="9" y="9" width="13" height="13" rx="2" ry="2"></rect><path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"></path></svg>';

  function humanSubagentToolLabel(tool) {
    const key = String(tool || "").toLowerCase();
    switch (key) {
      case "read_file": case "view_file": case "read": return "Read file";
      case "write_file": case "write_to_file": case "write": return "Write file";
      case "edit_file": case "replace_file_content": case "multi_replace_file_content":
      case "edit": case "multiedit": return "Edit file";
      case "batch_read": return "Batch read";
      case "batch_edit": return "Batch edit";
      case "list_dir": case "ls": return "List dir";
      case "glob_find": case "find_by_name": case "glob": return "Find files";
      case "grep_search": case "grep": return "Search code";
      case "bash_exec": case "run_command": case "bash": case "shell": case "execute": return "Run shell";
      case "command_status": return "Command status";
      case "send_command_input": return "Command input";
      case "web_fetch": case "webfetch": case "read_url_content": return "Web fetch";
      case "search_web": case "web_search": case "websearch": return "Search web";
      case "invoke_subagent": case "agent": case "task": return "Subagent";
      case "orchestrator_dispatch": return "Dispatch subagents";
      case "orchestrator_jobs": return "Subagent jobs";
      case "git_status": return "Git status";
      case "git_diff": return "Git diff";
      default: return String(tool || "tool");
    }
  }

  function briefToolArgsWithDetail(val) {
    if (val === undefined || val === null) return "";
    if (typeof val === "string") {
      return val.trim().replace(/\s+/g, " ").slice(0, 120);
    }
    if (typeof val === "object") {
      const groups = [
        ["path", ["path", "file_path", "Path", "FilePath", "AbsolutePath", "TargetFile", "TargetDir", "DirectoryPath", "SearchPath"]],
        ["command", ["command", "CommandLine", "cmd", "command_line"]],
        ["cwd", ["cwd", "Cwd", "working_dir", "workdir"]],
        ["query", ["query", "Query"]],
        ["pattern", ["pattern", "Pattern", "glob", "regex"]],
        ["url", ["url", "Url", "uri"]],
        ["start_line", ["start_line", "StartLine"]],
        ["end_line", ["end_line", "EndLine"]]
      ];
      const parts = [];
      for (const [canonical, aliases] of groups) {
        for (const alias of aliases) {
          const entry = val[alias];
          if (entry === undefined || entry === null) continue;
          if (typeof entry === "string" && !entry.trim()) continue;
          let formatted;
          if (typeof entry === "string") {
            const clean = entry.trim().replace(/\s+/g, " ");
            formatted = '"' + (clean.length > 64 ? clean.slice(0, 64) + "…" : clean) + '"';
          } else if (Array.isArray(entry)) {
            formatted = "[" + entry.length + " items]";
          } else if (typeof entry === "object") {
            formatted = "{" + Object.keys(entry).length + " keys}";
          } else {
            formatted = String(entry);
          }
          parts.push(canonical + "=" + formatted);
          break;
        }
        if (parts.length >= 3) break;
      }
      if (!parts.length) {
        for (const k of Object.keys(val)) {
          if (k.startsWith("_")) continue;
          const entry = val[k];
          if (entry === undefined || entry === null) continue;
          if (typeof entry === "string" && !entry.trim()) continue;
          const s = typeof entry === "string"
            ? ('"' + entry.trim().replace(/\s+/g, " ").slice(0, 48) + '"')
            : (typeof entry === "object" ? JSON.stringify(entry).slice(0, 48) : String(entry));
          parts.push(k + "=" + s);
          if (parts.length >= 3) break;
        }
      }
      if (parts.length) return parts.join(", ").slice(0, 180);
      try {
        return JSON.stringify(val).replace(/\s+/g, " ").slice(0, 140);
      } catch (_) {}
    }
    return String(val).slice(0, 140);
  }

  function summarizeToolResult(resVal, isError) {
    if (resVal === undefined || resVal === null) return isError ? "error" : "";
    let s = "";
    if (typeof resVal === "string") {
      s = resVal.trim();
    } else if (typeof resVal === "object") {
      const candidate = resVal.error || resVal.message || resVal.output || resVal.result || resVal.text || resVal.content;
      if (typeof candidate === "string" && candidate.trim()) {
        s = candidate.trim();
      } else if (Array.isArray(resVal.content)) {
        s = resVal.content
          .map(c => (c && typeof c.text === "string" ? c.text : ""))
          .filter(Boolean)
          .join(" ")
          .trim();
      } else {
        try { s = JSON.stringify(resVal); } catch (_) { s = ""; }
      }
    } else {
      s = String(resVal);
    }
    const clean = s.replace(/\s+/g, " ").trim();
    if (!clean) return isError ? "error" : "";
    return clean.length > 120 ? (clean.slice(0, 120) + "…") : clean;
  }

  function formatActionFullDetail(v) {
    if (v === undefined || v === null) return "";
    if (typeof v === "string") return v.trim();
    if (typeof v === "object") {
      if (!Array.isArray(v) && Object.keys(v).length === 0) return "";
      try { return JSON.stringify(v, null, 2); } catch (_) { return String(v); }
    }
    return String(v);
  }

  // ---- Human-readable tool / log rendering (self-contained, XSS-safe) ----
  //
  // Everything below builds HTML from escaped text only: `escHtml` is applied
  // to every literal chunk before it is wrapped in a token span. Internal
  // `_origin`-style fields are stripped before display, JSON payloads are
  // parsed (with a safe plain-text fallback), and the highlighter has no
  // external dependencies.

  const HL_KEYWORDS = {
    rust: "fn let mut pub use crate mod impl trait struct enum match if else for while loop return self Self where async await move ref dyn unsafe const static type as in break continue extern true false",
    js: "function const let var return if else for while do switch case break continue new class extends import export from default async await try catch finally throw typeof instanceof in of null undefined true false this super",
    go: "package import func var const type struct interface map chan go defer select case switch for range if else return break continue fallthrough goto nil true false",
    python: "def class return if elif else for while in not and or import from as try except finally with lambda yield async await pass raise global nonlocal assert del is None True False",
    json: "true false null",
    toml: "true false",
    yaml: "true false null yes no on off",
    shell: "if then else elif fi for while do done case esac function in select until return local export readonly declare set unset source alias echo cd sudo printf exit",
    sql: "select from where insert into update delete create table drop alter join left right inner outer on group by order having limit offset and or not null as values set distinct union all case when then else end",
    html: "html head body div span script style link meta title a p ul li table tr td th button input form label",
    css: "important media supports keyframes import charset font-face from to",
    md: "",
    clike: "class struct public private protected static void int char float double long short unsigned signed if else for while do switch case break continue return new delete try catch throw import package namespace using const auto true false null",
    plain: ""
  };

  function makeHighlightSpec(commentRe, keywords, extraRe) {
    const comment = commentRe ? commentRe.source : "__rhm_no_comment__";
    const extra = extraRe ? extraRe.source : "__rhm_no_extra__";
    const words = String(keywords || "").trim().split(/\s+/).filter(Boolean);
    const kw = words.length ? words.join("|") : "__rhm_no_keyword__";
    return new RegExp(
      "(" + comment + ")|(\"(?:\\\\.|[^\"\\\\])*\"|'(?:\\\\.|[^'\\\\])*'|`(?:\\\\.|[^`\\\\])*`)|(\\b\\d+(?:\\.\\d+)?\\b)|(\\b(?:" + kw + ")\\b)|(\\b[A-Z][A-Za-z0-9_]*\\b)|(" + extra + ")",
      "g"
    );
  }

  const HL_SPECS = {
    rust: makeHighlightSpec(/\/\/[^\n]*|\/\*[\s\S]*?\*\//, HL_KEYWORDS.rust, null),
    js: makeHighlightSpec(/\/\/[^\n]*|\/\*[\s\S]*?\*\//, HL_KEYWORDS.js, null),
    go: makeHighlightSpec(/\/\/[^\n]*|\/\*[\s\S]*?\*\//, HL_KEYWORDS.go, null),
    python: makeHighlightSpec(/#[^\n]*/, HL_KEYWORDS.python, null),
    json: makeHighlightSpec(null, HL_KEYWORDS.json, null),
    toml: makeHighlightSpec(/#[^\n]*/, HL_KEYWORDS.toml, null),
    yaml: makeHighlightSpec(/#[^\n]*/, HL_KEYWORDS.yaml, null),
    shell: makeHighlightSpec(/#[^\n]*/, HL_KEYWORDS.shell, null),
    sql: makeHighlightSpec(/--[^\n]*|\/\*[\s\S]*?\*\//, HL_KEYWORDS.sql, null),
    html: makeHighlightSpec(/<!--[\s\S]*?-->/, HL_KEYWORDS.html, /<\/?[A-Za-z][A-Za-z0-9:-]*|\/?>/),
    css: makeHighlightSpec(/\/\*[\s\S]*?\*\//, HL_KEYWORDS.css, /#[0-9A-Fa-f]{3,8}\b|--[A-Za-z0-9-]+/),
    md: makeHighlightSpec(null, HL_KEYWORDS.md, /^#{1,6}[^\n]*/),
    clike: makeHighlightSpec(/\/\/[^\n]*|\/\*[\s\S]*?\*\//, HL_KEYWORDS.clike, null),
    plain: makeHighlightSpec(null, HL_KEYWORDS.plain, null)
  };

  const HL_EXTENSIONS = {
    ".rs": "rust",
    ".js": "js", ".mjs": "js", ".cjs": "js", ".jsx": "js", ".ts": "js", ".tsx": "js",
    ".go": "go",
    ".py": "python", ".pyw": "python",
    ".json": "json", ".jsonc": "json",
    ".toml": "toml",
    ".yaml": "yaml", ".yml": "yaml",
    ".sh": "shell", ".bash": "shell", ".zsh": "shell", ".ps1": "shell", ".cmd": "shell", ".bat": "shell",
    ".html": "html", ".htm": "html", ".xml": "html", ".svg": "html", ".vue": "html",
    ".css": "css", ".scss": "css", ".less": "css",
    ".md": "md", ".markdown": "md",
    ".sql": "sql",
    ".c": "clike", ".h": "clike", ".cc": "clike", ".cpp": "clike", ".cxx": "clike", ".hpp": "clike", ".cs": "clike",
    ".java": "clike", ".kt": "clike", ".kts": "clike", ".swift": "clike", ".php": "clike",
    ".rb": "plain", ".lua": "plain", ".dart": "clike"
  };

  function detectLanguage(path, fallback) {
    const p = String(path || "").toLowerCase().split("?")[0];
    const dot = p.lastIndexOf(".");
    const ext = dot >= 0 ? p.slice(dot) : "";
    if (HL_EXTENSIONS[ext]) return HL_EXTENSIONS[ext];
    if (fallback === "json" || fallback === "shell") return fallback;
    return "plain";
  }

  function detectLanguageForContent(path, content) {
    const byExt = detectLanguage(path, "");
    if (byExt !== "plain") return byExt;
    const trimmed = String(content || "").trim();
    if (trimmed.charAt(0) === "{" || trimmed.charAt(0) === "[") {
      try { JSON.parse(trimmed); return "json"; } catch (_) {}
    }
    return "plain";
  }

  function highlightCode(code, lang) {
    const src = String(code == null ? "" : code);
    // Massive minified bundles make the tokenizer regex crawl; show them as
    // escaped plain text instead of freezing the tab during polling.
    if (src.length > 32000) return escHtml(src);
    const spec = HL_SPECS[lang] || HL_SPECS.plain;
    const re = new RegExp(spec.source, "g");
    let out = "";
    let last = 0;
    let m;
    while ((m = re.exec(src))) {
      if (m[0].length === 0) { re.lastIndex++; continue; }
      if (m.index > last) out += escHtml(src.slice(last, m.index));
      let cls = "";
      if (m[1] != null) cls = "tok-com";
      else if (m[2] != null) cls = "tok-str";
      else if (m[3] != null) cls = "tok-num";
      else if (m[4] != null) cls = "tok-kw";
      else if (m[5] != null) cls = "tok-type";
      else if (m[6] != null) cls = "tok-tag";
      out += cls ? ('<span class="' + cls + '">' + escHtml(m[0]) + "</span>") : escHtml(m[0]);
      last = m.index + m[0].length;
    }
    out += escHtml(src.slice(last));
    return out;
  }

  function unescapeLiteralNewlines(value) {
    const s = String(value == null ? "" : value);
    // A string that already contains real newlines came from JSON.parse (or a
    // real multiline payload). Literal "\n" sequences in it are source code,
    // e.g. println!("a\nb"), so unescaping would corrupt it.
    if (s.indexOf("\n") !== -1) return s;
    return s
      .replace(/\\r\\n/g, "\n")
      .replace(/\\n/g, "\n")
      .replace(/\\r/g, "\n")
      .replace(/\\t/g, "\t");
  }

  function parseStructuredValue(value) {
    if (value === undefined || value === null) return { value: null, isJson: false, text: "" };
    if (typeof value === "object") return { value: value, isJson: true, text: "" };
    const raw = String(value);
    const trimmed = raw.trim();
    if (!trimmed) return { value: null, isJson: false, text: "" };
    const tryParse = function (candidate) {
      try {
        const parsed = JSON.parse(candidate);
        if (parsed !== null && typeof parsed === "object") return parsed;
        if (typeof parsed === "string" && parsed.trim() && (parsed.trim().charAt(0) === "{" || parsed.trim().charAt(0) === "[")) {
          try { return JSON.parse(parsed); } catch (_) {}
        }
      } catch (_) {}
      return undefined;
    };
    if (trimmed.charAt(0) === "{" || trimmed.charAt(0) === "[" || trimmed.charAt(0) === "\"") {
      let parsed = tryParse(trimmed);
      if (parsed === undefined) {
        const withoutTail = trimmed.replace(/\n?\[\.\.\.truncated[^\]]*\]\s*$/i, "");
        if (withoutTail !== trimmed) parsed = tryParse(withoutTail);
      }
      if (parsed !== undefined) return { value: parsed, isJson: true, text: trimmed };
    }
    return { value: unescapeLiteralNewlines(raw), isJson: false, text: unescapeLiteralNewlines(raw) };
  }

  function stripInternalFields(value) {
    if (Array.isArray(value)) return value.map(stripInternalFields);
    if (value && typeof value === "object") {
      const out = {};
      for (const key of Object.keys(value)) {
        if (key.charAt(0) === "_") continue;
        out[key] = stripInternalFields(value[key]);
      }
      return out;
    }
    return value;
  }

  function hasJsonFields(value) {
    if (Array.isArray(value)) return value.length > 0;
    return Boolean(value && typeof value === "object" && Object.keys(value).length > 0);
  }

  function jsonPrimitiveHtml(value) {
    if (value === undefined || value === null) return '<span class="tok-kw">null</span>';
    if (typeof value === "boolean") return '<span class="tok-kw">' + (value ? "true" : "false") + "</span>";
    if (typeof value === "number") return '<span class="tok-num">' + escHtml(String(value)) + "</span>";
    const str = String(value);
    if (str.indexOf("\n") !== -1) {
      return '<span class="tok-str">"' + str.split("\n").map(escHtml).join("\n") + '"</span>';
    }
    return '<span class="tok-str">"' + escHtml(str) + '"</span>';
  }

  function renderJsonValue(value, indent) {
    const pad = "  ".repeat(indent);
    const padInner = "  ".repeat(indent + 1);
    if (Array.isArray(value)) {
      if (!value.length) return "[]";
      const parts = value.map(function (item) { return padInner + renderJsonValue(item, indent + 1); });
      return "[\n" + parts.join(",\n") + "\n" + pad + "]";
    }
    if (value && typeof value === "object") {
      const keys = Object.keys(value);
      if (!keys.length) return "{}";
      const parts = keys.map(function (key) {
        return padInner + '<span class="tok-key">"' + escHtml(key) + '"</span>: ' + renderJsonValue(value[key], indent + 1);
      });
      return "{\n" + parts.join(",\n") + "\n" + pad + "}";
    }
    return jsonPrimitiveHtml(value);
  }

  function prettyJsonHtml(value) {
    return '<div class="json-view">' + renderJsonValue(value, 0) + "</div>";
  }

  function prettyJsonText(value) {
    try { return JSON.stringify(value, null, 2); } catch (_) { return String(value); }
  }

  function splitTextLines(text) {
    const s = String(text == null ? "" : text).replace(/\r\n/g, "\n").replace(/\r/g, "\n");
    if (!s) return [];
    const lines = s.split("\n");
    if (lines.length > 1 && lines[lines.length - 1] === "") lines.pop();
    return lines;
  }

  function pickValue(obj, keys) {
    if (!obj || typeof obj !== "object") return undefined;
    for (const key of keys) {
      if (Object.prototype.hasOwnProperty.call(obj, key) && obj[key] !== undefined && obj[key] !== null) {
        return obj[key];
      }
    }
    return undefined;
  }

  function pickString(obj, keys) {
    const value = pickValue(obj, keys);
    return typeof value === "string" ? value : "";
  }

  function toIntOrNull(value) {
    if (value === undefined || value === null || value === "") return null;
    const n = Number(value);
    return Number.isFinite(n) ? Math.trunc(n) : null;
  }

  function hasLineNumbers(text) {
    return /(^|\n)\s*\d+\s*\|\s/.test(String(text || ""));
  }

  function extractTaggedPath(text) {
    const m = String(text || "").match(/<path>([\s\S]*?)<\/path>/i);
    return m ? m[1].trim() : "";
  }

  function extractTaggedContent(text) {
    const m = String(text || "").match(/<content>([\s\S]*?)<\/content>/i);
    return m ? m[1] : "";
  }

  function parseLineNumberedText(text) {
    const lines = String(text || "").split("\n");
    const parsed = [];
    let numbered = 0;
    for (const line of lines) {
      const match = line.match(/^\s*(\d+)\s*\|\s?(.*)$/);
      if (match) {
        parsed.push({ n: parseInt(match[1], 10), text: match[2] });
        numbered++;
      } else {
        parsed.push({ n: null, text: line });
      }
    }
    return numbered > 0 ? parsed : null;
  }

  function findContentCandidate(value, depth) {
    const level = depth || 0;
    if (value === undefined || value === null || level > 5) return null;
    if (typeof value === "string") {
      if (/<path>/i.test(value) || hasLineNumbers(value)) {
        return {
          content: extractTaggedContent(value) || value,
          path: extractTaggedPath(value),
          start_line: null,
          end_line: null,
          total_lines: null
        };
      }
      return null;
    }
    if (Array.isArray(value)) {
      for (const item of value) {
        const found = findContentCandidate(item, level + 1);
        if (found) return found;
      }
      return null;
    }
    if (typeof value === "object") {
      if (Array.isArray(value.content)) {
        const texts = value.content.map(function (item) {
          if (typeof item === "string") return item;
          if (item && typeof item.text === "string") return item.text;
          return "";
        }).filter(Boolean);
        if (texts.length) {
          return {
            content: texts.join("\n"),
            path: value.path || "",
            start_line: value.start_line,
            end_line: value.end_line,
            total_lines: value.total_lines
          };
        }
      }
      if (typeof value.content === "string" &&
          (value.path || value.start_line != null || value.end_line != null || value.total_lines != null || hasLineNumbers(value.content))) {
        return {
          content: value.content,
          path: value.path || "",
          start_line: value.start_line,
          end_line: value.end_line,
          total_lines: value.total_lines
        };
      }
      for (const key of ["result", "results", "data"]) {
        if (Object.prototype.hasOwnProperty.call(value, key)) {
          const found = findContentCandidate(value[key], level + 1);
          if (found) {
            if (!found.path && value.path) found.path = value.path;
            return found;
          }
        }
      }
      if (value.output && typeof value.output === "object") {
        const found = findContentCandidate(value.output, level + 1);
        if (found) {
          if (!found.path && value.path) found.path = value.path;
          return found;
        }
      }
    }
    return null;
  }

  function findReadData(resultVal, argsVal, resultText, argsText, isReadTool) {
    const hit = findContentCandidate(resultVal);
    if (hit) return hit;
    if (typeof resultVal === "string") {
      const text = unescapeLiteralNewlines(resultVal);
      if (/<path>/i.test(text) || hasLineNumbers(text)) {
        return {
          content: extractTaggedContent(text) || text,
          path: extractTaggedPath(text),
          start_line: null,
          end_line: null,
          total_lines: null
        };
      }
    }
    if (isReadTool) {
      if (resultVal && typeof resultVal === "object" && typeof resultVal.content === "string") {
        return {
          content: resultVal.content,
          path: resultVal.path || pickString(argsVal, ["path", "file_path", "Path", "FilePath", "AbsolutePath", "TargetFile", "target_file"]),
          start_line: resultVal.start_line,
          end_line: resultVal.end_line,
          total_lines: resultVal.total_lines
        };
      }
      const argsHit = findContentCandidate(argsVal);
      if (argsHit) return argsHit;
    }
    if (resultText && (/<path>/i.test(resultText) || hasLineNumbers(resultText))) {
      return {
        content: extractTaggedContent(resultText) || unescapeLiteralNewlines(resultText),
        path: extractTaggedPath(resultText),
        start_line: null,
        end_line: null,
        total_lines: null
      };
    }
    if (argsText && isReadTool && (/<path>/i.test(argsText) || hasLineNumbers(argsText))) {
      return {
        content: extractTaggedContent(argsText) || unescapeLiteralNewlines(argsText),
        path: extractTaggedPath(argsText),
        start_line: null,
        end_line: null,
        total_lines: null
      };
    }
    return null;
  }

  function detailCardHtml(path, meta, inner) {
    const label = path || "details";
    return '<div class="detail-card">' +
      '<div class="detail-card-head">' +
        '<span class="detail-path" title="' + escHtml(label) + '">' + escHtml(label) + "</span>" +
        '<span class="detail-meta">' + escHtml(meta || "") + "</span>" +
      "</div>" + inner + "</div>";
  }

  function codeViewerHtml(codeLines, lang, startLine) {
    if (!codeLines.length) return '<div class="detail-empty">(empty)</div>';
    const base = startLine == null ? 1 : startLine;
    const rows = codeLines.map(function (line, idx) {
      const number = line.n != null ? line.n : (base + idx);
      return '<div class="code-row"><span class="code-ln">' + escHtml(String(number)) + "</span>" +
        '<span class="code-src">' + highlightCode(line.text, lang) + "</span></div>";
    });
    return '<div class="code-viewer">' + rows.join("") + "</div>";
  }

  function lineRangeMeta(start, end, total, count) {
    const parts = [];
    if (start != null && end != null) parts.push("lines " + start + "–" + end);
    else if (start != null) parts.push("from line " + start);
    if (total != null) parts.push(total + " total lines");
    if (!parts.length) parts.push(count + " lines");
    return parts.join(" · ");
  }

  function renderReadDetails(data, argsVal) {
    const content = unescapeLiteralNewlines(String(data.content == null ? "" : data.content));
    const parsed = parseLineNumberedText(content);
    let start = toIntOrNull(data.start_line);
    let end = toIntOrNull(data.end_line);
    let total = toIntOrNull(data.total_lines);
    let codeLines = [];
    if (parsed && parsed.length) {
      codeLines = parsed.map(function (line) { return { n: line.n, text: line.text }; });
      const numbers = parsed.filter(function (line) { return line.n != null; }).map(function (line) { return line.n; });
      if (start == null && numbers.length) start = numbers[0];
      if (end == null && numbers.length) end = numbers[numbers.length - 1];
      if (total == null && numbers.length) total = numbers[numbers.length - 1];
    } else {
      const lines = splitTextLines(content);
      const base = start == null ? 1 : start;
      codeLines = lines.map(function (text, idx) { return { n: base + idx, text: text }; });
      if (start == null) start = base;
      if (end == null && codeLines.length) end = codeLines[codeLines.length - 1].n;
      if (total == null) total = codeLines.length;
    }
    const path = data.path ||
      pickString(argsVal, ["path", "file_path", "Path", "FilePath", "AbsolutePath", "TargetFile", "target_file"]) ||
      extractTaggedPath(content);
    const lang = detectLanguageForContent(path, content);
    const html = detailCardHtml(
      path || "file read",
      lineRangeMeta(start, end, total, codeLines.length),
      codeViewerHtml(codeLines, lang, start)
    );
    return { text: (path ? path + "\n" : "") + content, html: html };
  }

  function buildDiffRows(oldText, newText) {
    const oldLines = splitTextLines(oldText);
    const newLines = splitTextLines(newText);
    let prefix = 0;
    while (prefix < oldLines.length && prefix < newLines.length && oldLines[prefix] === newLines[prefix]) prefix++;
    let suffix = 0;
    while (suffix < oldLines.length - prefix && suffix < newLines.length - prefix &&
           oldLines[oldLines.length - 1 - suffix] === newLines[newLines.length - 1 - suffix]) {
      suffix++;
    }
    const rows = [];
    for (let i = 0; i < prefix; i++) rows.push({ type: "ctx", text: oldLines[i] });
    for (let i = prefix; i < oldLines.length - suffix; i++) rows.push({ type: "del", text: oldLines[i] });
    for (let i = prefix; i < newLines.length - suffix; i++) rows.push({ type: "add", text: newLines[i] });
    for (let i = oldLines.length - suffix; i < oldLines.length; i++) rows.push({ type: "ctx", text: oldLines[i] });
    return rows;
  }

  function diffText(rows) {
    return rows.map(function (row) {
      const sign = row.type === "del" ? "-" : (row.type === "add" ? "+" : " ");
      return sign + row.text;
    }).join("\n");
  }

  function diffViewerHtml(rows, lang) {
    if (!rows.length) return '<div class="detail-empty">(no textual changes)</div>';
    const html = rows.map(function (row) {
      const cls = row.type === "del" ? " diff-del" : (row.type === "add" ? " diff-add" : " diff-ctx");
      const sign = row.type === "del" ? "-" : (row.type === "add" ? "+" : " ");
      return '<div class="code-row diff-row' + cls + '"><span class="code-sign">' + sign + "</span>" +
        '<span class="code-src">' + highlightCode(row.text, lang) + "</span></div>";
    });
    return '<div class="code-viewer diff-viewer">' + html.join("") + "</div>";
  }

  function renderEditDetails(path, oldText, newText, label) {
    const oldStr = String(oldText == null ? "" : oldText);
    const newStr = String(newText == null ? "" : newText);
    const lang = detectLanguageForContent(path, newStr || oldStr);
    const rows = buildDiffRows(oldStr, newStr);
    const removed = rows.filter(function (row) { return row.type === "del"; }).length;
    const added = rows.filter(function (row) { return row.type === "add"; }).length;
    const meta = [label || "edit", "-" + removed, "+" + added].join(" · ");
    return {
      text: (path ? path + "\n" : "") + diffText(rows),
      html: detailCardHtml(path || "edit", meta, diffViewerHtml(rows, lang))
    };
  }

  function renderWriteDetails(path, content, label) {
    const body = unescapeLiteralNewlines(String(content == null ? "" : content));
    const lines = splitTextLines(body);
    const codeLines = lines.map(function (text, idx) { return { n: idx + 1, text: text }; });
    const lang = detectLanguageForContent(path, body);
    const meta = [label || "write", lines.length + " lines"].join(" · ");
    return {
      text: (path ? path + "\n" : "") + body,
      html: detailCardHtml(path || "file write", meta, codeViewerHtml(codeLines, lang, 1))
    };
  }

  function renderBatchEditDetails(ops, resultVal) {
    const htmlParts = [];
    const textParts = [];
    for (let idx = 0; idx < ops.length; idx++) {
      const op = ops[idx];
      if (!op || typeof op !== "object" || Array.isArray(op)) {
        const plain = typeof op === "string" ? op : prettyJsonText(op);
        htmlParts.push('<pre class="detail-plain">' + escHtml(plain) + "</pre>");
        textParts.push(plain);
        continue;
      }
      const path = pickString(op, ["path", "file_path", "Path", "FilePath", "AbsolutePath", "TargetFile", "target_file"]);
      const opType = String(op.op || (op.old_string !== undefined ? "edit" : "write")).toLowerCase();
      let block;
      if (opType === "write" || (op.content !== undefined && op.old_string === undefined)) {
        block = renderWriteDetails(path, op.content, "write #" + (idx + 1));
      } else {
        block = renderEditDetails(path, op.old_string, op.new_string, "edit #" + (idx + 1));
      }
      htmlParts.push(block.html);
      textParts.push(block.text);
    }
    const resultObj = resultVal && typeof resultVal === "object" && !Array.isArray(resultVal) ? resultVal : {};
    if (resultObj.completed != null || resultObj.failed != null) {
      const summary = "completed: " + (resultObj.completed || 0) + " · failed: " + (resultObj.failed || 0);
      htmlParts.push('<div class="detail-meta" style="padding:6px 2px;">' + escHtml(summary) + "</div>");
      textParts.push(summary);
    }
    return { text: textParts.join("\n\n"), html: htmlParts.join("") };
  }

  function stripAnsi(text) {
    return String(text == null ? "" : text)
      .replace(/\x1b\[[0-9;?]*[A-Za-z]/g, "")
      .replace(/\x1b\][^\x07]*\x07/g, "");
  }

  function renderShellDetails(argsVal, resultVal, argsInfo, resultInfo, opts) {
    const argsObj = argsVal && typeof argsVal === "object" && !Array.isArray(argsVal) ? argsVal : {};
    const commandValue = pickValue(argsObj, ["command", "cmd", "CommandLine", "command_line", "script", "commands"]);
    let command = Array.isArray(commandValue) ? commandValue.join("\n") : String(commandValue == null ? "" : commandValue);
    if (!command && typeof argsVal === "string") command = argsVal;
    const cwd = pickString(argsObj, ["cwd", "Cwd", "working_dir", "workdir"]);
    const resultObj = resultVal && typeof resultVal === "object" && !Array.isArray(resultVal) ? resultVal : {};
    let stdout = "";
    let stderr = "";
    let exitCode = null;
    if (typeof resultVal === "string") {
      stdout = resultVal;
    } else if (resultVal && typeof resultVal === "object") {
      stdout = pickString(resultObj, ["stdout", "output", "out"]);
      stderr = pickString(resultObj, ["stderr", "err"]);
      exitCode = resultObj.exit_code != null ? resultObj.exit_code : (resultObj.exitCode != null ? resultObj.exitCode : null);
      if (!stdout && !stderr && typeof resultObj.result === "string") stdout = resultObj.result;
      if (!stdout && !stderr && typeof resultObj.message === "string") stdout = resultObj.message;
    }
    stdout = stripAnsi(unescapeLiteralNewlines(stdout));
    stderr = stripAnsi(unescapeLiteralNewlines(stderr));
    if (opts && opts.status === "ERR" && !stderr && stdout) {
      stderr = stdout;
      stdout = "";
    }
    const metaParts = [];
    if (cwd) metaParts.push(cwd);
    if (exitCode != null) metaParts.push("exit " + exitCode);
    else if (opts && opts.status) metaParts.push(String(opts.status).toLowerCase());
    if (!metaParts.length) metaParts.push("shell");
    let inner = '<div class="shell-command"><span class="shell-prompt">$</span>' +
      '<span class="shell-command-text">' + highlightCode(command || "(no command)", "shell") + "</span></div>";
    if (stdout) inner += '<div class="stream-label">stdout</div><pre class="stream-block">' + escHtml(stdout) + "</pre>";
    if (stderr) inner += '<div class="stream-label is-err">stderr</div><pre class="stream-block is-err">' + escHtml(stderr) + "</pre>";
    if (!stdout && !stderr && hasJsonFields(resultVal)) {
      const extra = stripInternalFields(resultVal);
      if (hasJsonFields(extra)) inner += prettyJsonHtml(extra);
    }
    let text = "$ " + (command || "(no command)");
    if (stdout) text += "\n\n[stdout]\n" + stdout;
    if (stderr) text += "\n\n[stderr]\n" + stderr;
    if (!stdout && !stderr && hasJsonFields(resultVal)) text += "\n\n" + prettyJsonText(stripInternalFields(resultVal));
    return { text: text, html: detailCardHtml(cwd || "shell", metaParts.join(" · "), inner) };
  }

  function plainSectionHtml(label, text, isError) {
    return '<div class="detail-section"><div class="detail-section-title">' + escHtml(label) + "</div>" +
      '<pre class="detail-plain' + (isError ? " is-err" : "") + '">' + escHtml(unescapeLiteralNewlines(text)) + "</pre></div>";
  }

  function appendPlainResult(detail, text, label, isError) {
    const clean = unescapeLiteralNewlines(String(text == null ? "" : text));
    if (!clean.trim()) return detail;
    detail.text += "\n\n" + label + ":\n" + clean;
    detail.html += plainSectionHtml(label, clean, isError);
    return detail;
  }

  function isErrorText(text) {
    const value = String(text || "").trim();
    if (!value) return false;
    return /^error\b|^\[tool error\]|failed:|not found|denied|timed out|mismatch|not unique|required/i.test(value);
  }

  function renderGenericDetails(argsInfo, resultInfo, argsVal, resultVal, opts) {
    const parts = [];
    const textParts = [];
    const argsLabel = t("argsLabel") || "Arguments";
    const resultLabel = t("resultLabel") || "Result";
    const cleanArgs = stripInternalFields(argsVal);
    const cleanResult = stripInternalFields(resultVal);
    if (argsInfo.isJson && hasJsonFields(cleanArgs)) {
      parts.push('<div class="detail-section"><div class="detail-section-title">' + escHtml(argsLabel) + "</div>" + prettyJsonHtml(cleanArgs) + "</div>");
      textParts.push(argsLabel + ":\n" + prettyJsonText(cleanArgs));
    } else if (argsInfo.text) {
      const plain = unescapeLiteralNewlines(argsInfo.text);
      parts.push(plainSectionHtml(argsLabel, plain, false));
      textParts.push(argsLabel + ":\n" + plain);
    }
    if (resultInfo.isJson && hasJsonFields(cleanResult)) {
      parts.push('<div class="detail-section"><div class="detail-section-title">' + escHtml(resultLabel) + "</div>" + prettyJsonHtml(cleanResult) + "</div>");
      textParts.push(resultLabel + ":\n" + prettyJsonText(cleanResult));
    } else if (resultInfo.text) {
      const plain = unescapeLiteralNewlines(resultInfo.text);
      const isErr = (opts && opts.status === "ERR") || isErrorText(plain);
      parts.push(plainSectionHtml(resultLabel, plain, isErr));
      textParts.push(resultLabel + ":\n" + plain);
    }
    if (opts && opts.error) {
      const errorText = String(opts.error);
      if (!resultInfo.text || resultInfo.text.indexOf(errorText) === -1) {
        parts.push(plainSectionHtml(resultLabel, errorText, true));
        textParts.push(resultLabel + ":\n" + errorText);
      }
    }
    return { text: textParts.join("\n\n"), html: parts.join("") };
  }

  function toolDetailCachePart(value) {
    if (typeof value === "string") return "s" + value.length + ":" + value;
    if (value === undefined) return "u";
    try { return "j" + JSON.stringify(value); } catch (_) { return "r" + String(value); }
  }

  function buildToolDetailCacheKey(toolName, argsRaw, resultRaw, options) {
    return [
      String(toolName || ""),
      String(options.status || ""),
      String(options.error || ""),
      currentLang,
      toolDetailCachePart(argsRaw),
      toolDetailCachePart(resultRaw)
    ].join("\u0001");
  }

  function getCachedToolDetails(key) {
    if (!toolDetailCache.has(key)) return null;
    const cached = toolDetailCache.get(key);
    // Refresh recency so the bounded eviction below keeps hot entries.
    toolDetailCache.delete(key);
    toolDetailCache.set(key, cached);
    return cached;
  }

  function cacheToolDetails(key, detail) {
    toolDetailCache.set(key, detail);
    while (toolDetailCache.size > TOOL_DETAIL_CACHE_LIMIT) {
      const oldest = toolDetailCache.keys().next().value;
      if (oldest === undefined) break;
      toolDetailCache.delete(oldest);
    }
    return detail;
  }

  function buildToolDetails(toolName, argsRaw, resultRaw, opts) {
    const options = opts || {};
    const cacheKey = buildToolDetailCacheKey(toolName, argsRaw, resultRaw, options);
    const cached = getCachedToolDetails(cacheKey);
    if (cached) return cached;
    return cacheToolDetails(cacheKey, buildToolDetailsUncached(toolName, argsRaw, resultRaw, options));
  }

  function buildToolDetailsUncached(toolName, argsRaw, resultRaw, opts) {
    const options = opts || {};
    const argsInfo = parseStructuredValue(argsRaw);
    const resultInfo = parseStructuredValue(resultRaw);
    const argsVal = stripInternalFields(argsInfo.value);
    const resultVal = stripInternalFields(resultInfo.value);
    const argsObj = argsVal && typeof argsVal === "object" && !Array.isArray(argsVal) ? argsVal : {};
    const toolKey = String(toolName || "").trim().toLowerCase().replace(/[^a-z0-9]+/g, "_");
    const isReadTool = /(read_file|view_file|batch_read)/.test(toolKey);
    const isWriteTool = /(write_file|write_to_file|system_write)/.test(toolKey);
    const isEditTool = /(edit_file|replace_file_content|multi_replace_file_content|edit|multiedit)/.test(toolKey);
    const isShellTool = /(bash_exec|run_job|system_change|run_command|shell|execute|command_status|send_command_input)/.test(toolKey);
    const readData = findReadData(resultVal, argsVal, resultInfo.text, argsInfo.text, isReadTool);
    if (readData) return renderReadDetails(readData, argsVal);

    const opsValue = pickValue(argsObj, ["ops", "edits"]);
    if (Array.isArray(opsValue) && opsValue.length) {
      return renderBatchEditDetails(opsValue, resultVal);
    }
    if (opsValue && typeof opsValue === "object" && !Array.isArray(opsValue)) {
      return renderBatchEditDetails([opsValue], resultVal);
    }

    const contentValue = argsObj ? pickValue(argsObj, ["content", "new_content", "code"]) : undefined;
    const writeBodyValue = contentValue !== undefined ? contentValue : ((isWriteTool || isEditTool) ? pickValue(argsObj, ["text"]) : undefined);
    if (writeBodyValue !== undefined && typeof writeBodyValue !== "object") {
      const path = pickString(argsObj, ["path", "file_path", "Path", "FilePath", "AbsolutePath", "TargetFile", "target_file"]) ||
        pickString(resultVal, ["path", "file_path"]);
      const body = writeBodyValue;
      const detail = renderWriteDetails(path, body, "write");
      if (resultInfo.text && !resultInfo.isJson) {
        appendPlainResult(detail, resultInfo.text, t("resultLabel"), isErrorText(resultInfo.text) || options.status === "ERR");
      } else if (resultInfo.isJson && hasJsonFields(resultVal)) {
        const resLabel = t("resultLabel") || "Result";
        detail.text += "\n\n" + resLabel + ":\n" + prettyJsonText(resultVal);
        detail.html += '<div class="detail-section"><div class="detail-section-title">' + escHtml(resLabel) + "</div>" + prettyJsonHtml(resultVal) + "</div>";
      }
      return detail;
    }

    const oldValue = argsObj ? pickValue(argsObj, ["old_string", "oldText", "old"]) : undefined;
    const newValue = argsObj ? pickValue(argsObj, ["new_string", "newText", "new"]) : undefined;
    if ((oldValue !== undefined || newValue !== undefined) && (isEditTool || isWriteTool || Object.keys(argsObj).length > 0)) {
      const path = pickString(argsObj, ["path", "file_path", "Path", "FilePath", "AbsolutePath", "TargetFile", "target_file"]) ||
        pickString(resultVal, ["path", "file_path"]);
      const detail = renderEditDetails(path, oldValue, newValue, "edit");
      if (resultInfo.text && !resultInfo.isJson) {
        appendPlainResult(detail, resultInfo.text, t("resultLabel"), isErrorText(resultInfo.text) || options.status === "ERR");
      } else if (resultInfo.isJson && hasJsonFields(resultVal)) {
        const resLabel = t("resultLabel") || "Result";
        detail.text += "\n\n" + resLabel + ":\n" + prettyJsonText(resultVal);
        detail.html += '<div class="detail-section"><div class="detail-section-title">' + escHtml(resLabel) + "</div>" + prettyJsonHtml(resultVal) + "</div>";
      }
      return detail;
    }

    const commandValue = pickValue(argsObj, ["command", "cmd", "CommandLine", "command_line", "script", "commands"]);
    if (isShellTool || commandValue !== undefined) {
      return renderShellDetails(argsVal, resultVal, argsInfo, resultInfo, options);
    }

    return renderGenericDetails(argsInfo, resultInfo, argsVal, resultVal, options);
  }

  function buildLogDetailsForEntry(entry, toolName, argsFull, resFull) {
    if (entry && entry.details) {
      const clean = String(entry.details);
      return { text: clean, html: '<pre class="detail-plain">' + escHtml(clean) + "</pre>" };
    }
    const isError = Boolean(entry && (entry.ok === false || entry.error));
    const detail = buildToolDetails(toolName, argsFull, resFull, {
      status: isError ? "ERR" : "OK",
      error: entry && entry.error ? String(entry.error) : ""
    });
    if (!detail.text && !detail.html) return { text: "", html: "" };
    const status = isError ? "ERROR" : "OK";
    const toolbar = '<div class="detail-toolbar"><span class="detail-tool-name">' + escHtml(toolName || "tool") +
      '</span><span class="detail-status ' + (isError ? "is-error" : "is-ok") + '">' + escHtml(status) + "</span></div>";
    return {
      text: (toolName ? "Tool: " + toolName + " · Status: " + status + "\n\n" : "") + detail.text,
      html: toolbar + detail.html
    };
  }

  function buildRunActionMsg(item) {
    let msg = item.toolLabel || item.toolName || "tool";
    if (item.argsSummary) msg += " · " + item.argsSummary;
    if (item.durationMs != null) msg += " [" + item.durationMs + "ms]";
    if (item.resultSummary) msg += " → " + item.resultSummary;
    return msg;
  }

  function buildRunActionDetails(item) {
    const toolName = item.toolName || item.toolLabel || "tool";
    const isError = item.level === "ERR";
    const statusText = item.level === "RUN"
      ? "RUNNING"
      : (isError ? "ERROR" : (item.level === "STOP" ? "STOPPED" : "OK"));
    const argsBlock = item.argsFull || item.argsSummary || "";
    const resBlock = item.resultFull || item.resultSummary || "";
    const detail = buildToolDetails(toolName, argsBlock, resBlock, {
      status: item.level,
      durationMs: item.durationMs
    });
    const statusCls = item.level === "RUN" ? "is-running" : (isError ? "is-error" : "is-ok");
    const toolbar = '<div class="detail-toolbar">' +
      '<span class="detail-tool-name">' + escHtml(toolName) + "</span>" +
      '<span class="detail-status ' + statusCls + '">' + escHtml(statusText) +
        (item.durationMs != null ? " · " + escHtml(String(item.durationMs)) + "ms" : "") +
      "</span></div>";
    const header = "Tool: " + toolName + " · Status: " + statusText +
      (item.durationMs != null ? " (" + item.durationMs + "ms)" : "");
    return {
      text: header + (detail.text ? "\n\n" + detail.text : ""),
      html: toolbar + detail.html
    };
  }

  function findRunActionRowEl(domKey) {
    const rows = document.querySelectorAll(".run-output .log-line[data-run-action-id]");
    for (const el of rows) {
      if (el.getAttribute("data-run-action-id") === domKey) return el;
    }
    return null;
  }

  function toggleRunActionRow(rowEl, domKey) {
    const sel = window.getSelection && window.getSelection();
    if (sel && sel.toString().length > 0) return;
    const entry = renderedRunActionEntries.get(domKey);
    const stableKey = entry ? entry.key : domKey;
    if (expandedRunActionKeys.has(stableKey)) {
      expandedRunActionKeys.delete(stableKey);
      if (rowEl) {
        rowEl.classList.remove("expanded");
        rowEl.setAttribute("aria-expanded", "false");
      }
    } else {
      expandedRunActionKeys.clear();
      for (const prev of document.querySelectorAll("#orchRunsList .log-line.expanded")) {
        prev.classList.remove("expanded");
        prev.setAttribute("aria-expanded", "false");
      }
      expandedRunActionKeys.add(stableKey);
      if (rowEl) {
        rowEl.classList.add("expanded");
        rowEl.setAttribute("aria-expanded", "true");
      }
    }
  }
  window.toggleRunActionRow = toggleRunActionRow;

  function copyRunActionRow(event, domKey) {
    if (event) event.stopPropagation();
    const entry = renderedRunActionEntries.get(domKey);
    if (!entry) return;
    copyTextWeb(entry.fullText);
    const stableKey = entry.key;
    const prevTimer = copiedRunActionTimers.get(stableKey);
    if (prevTimer) clearTimeout(prevTimer);
    const btn = event && event.currentTarget;
    if (btn) {
      btn.classList.add("copied");
      btn.textContent = "✓";
    }
    const timerId = setTimeout(function () {
      copiedRunActionTimers.delete(stableKey);
      const row = findRunActionRowEl(domKey);
      const curBtn = row ? row.querySelector(".log-copy-btn") : null;
      if (curBtn) {
        curBtn.classList.remove("copied");
        curBtn.innerHTML = LOG_COPY_ICON_SVG;
      }
    }, 1200);
    copiedRunActionTimers.set(stableKey, timerId);
  }
  window.copyRunActionRow = copyRunActionRow;

  function parseFormattedToolLine(rawLine) {
    const m = rawLine.match(/^(▸|✓|✕)\s+(?:(\d{2}:\d{2}:\d{2})\s+)?\[(RUN|TOOL|OK|DONE|ERR|STOP)\]\s+(.+)$/);
    if (m) {
      const ts = m[2] || "";
      const level = m[3];
      let body = m[4];
      let resultSummary = "";
      const arrowIdx = body.indexOf(" → ");
      if (arrowIdx !== -1) {
        resultSummary = body.slice(arrowIdx + 3).trim();
        body = body.slice(0, arrowIdx);
      }
      let durationMs = null;
      const durMatch = body.match(/\s+\[(\d+)ms\]$/);
      if (durMatch) {
        durationMs = parseInt(durMatch[1], 10);
        body = body.slice(0, body.length - durMatch[0].length);
      }
      let toolName = body.trim();
      let argsSummary = "";
      const dotIdx = body.indexOf(" · ");
      if (dotIdx !== -1) {
        toolName = body.slice(0, dotIdx).trim();
        argsSummary = body.slice(dotIdx + 3).trim();
      }
      return {
        kind: "tool",
        matchKey: "",
        ts: ts,
        level: level,
        toolName: toolName,
        toolLabel: humanSubagentToolLabel(toolName),
        argsSummary: argsSummary,
        argsFull: "",
        resultSummary: resultSummary,
        resultFull: "",
        durationMs: durationMs,
        running: level === "RUN"
      };
    }
    if (rawLine.indexOf("▸ ") === 0 || rawLine.indexOf("✓ ") === 0 || rawLine.indexOf("✕ ") === 0) {
      const level = rawLine.indexOf("✕ ") === 0 ? "ERR" : (rawLine.indexOf("✓ ") === 0 ? "TOOL" : "RUN");
      let body = rawLine.slice(2).trim();
      let resultSummary = "";
      const arrowIdx = body.indexOf(" → ");
      if (arrowIdx !== -1) {
        resultSummary = body.slice(arrowIdx + 3).trim();
        body = body.slice(0, arrowIdx);
      }
      const spIdx = body.indexOf(" ");
      const toolName = spIdx === -1 ? body : body.slice(0, spIdx);
      const argsSummary = spIdx === -1 ? "" : body.slice(spIdx + 1).trim();
      return {
        kind: "tool",
        matchKey: "",
        ts: "",
        level: level,
        toolName: toolName,
        toolLabel: humanSubagentToolLabel(toolName),
        argsSummary: argsSummary,
        argsFull: "",
        resultSummary: resultSummary,
        resultFull: "",
        durationMs: null,
        running: level === "RUN"
      };
    }
    return null;
  }

  function extractToolMatchKey(obj, preferStepIndex) {
    if (!obj || typeof obj !== "object") return "";
    if (preferStepIndex && obj.step_index != null) {
      return "step:" + String(obj.step_index);
    }
    const idFields = ["tool_use_id", "call_id", "callId", "action_id", "actionId", "tool_call_id", "toolCallId", "callID", "id"];
    for (const field of idFields) {
      const val = obj[field];
      if (typeof val === "string" && val.trim()) return "call:" + val.trim();
      if (typeof val === "number" && Number.isFinite(val)) return "call:" + String(val);
    }
    return "";
  }

  function isGenericToolLabel(item) {
    if (!item) return true;
    const name = String(item.toolName || "").trim().toLowerCase();
    const label = String(item.toolLabel || "").trim().toLowerCase();
    return (!name || name === "tool") && (!label || label === "tool");
  }

  function toolsMatchForCollapse(prev, next) {
    if (isGenericToolLabel(next)) return false;
    const prevLabel = String(prev.toolLabel || humanSubagentToolLabel(prev.toolName) || "").trim().toLowerCase();
    const nextLabel = String(next.toolLabel || humanSubagentToolLabel(next.toolName) || "").trim().toLowerCase();
    if (prevLabel && nextLabel && prevLabel === nextLabel) return true;
    const prevName = String(prev.toolName || "").trim().toLowerCase();
    const nextName = String(next.toolName || "").trim().toLowerCase();
    return Boolean(prevName && nextName && prevName === nextName);
  }

  function terminalRunToolLevel(runStatus) {
    const st = String(runStatus || "").toLowerCase();
    if (st === "succeeded" || st === "completed" || st === "done") return "DONE";
    if (st === "cancelled" || st === "timed_out" || st === "stopped") return "STOP";
    if (st === "failed" || st === "error") return "ERR";
    return "";
  }

  function pushCollapsedToolItem(items, next) {
    let matchIdx = -1;
    if (next.matchKey) {
      for (let i = 0; i < items.length; i++) {
        const it = items[i];
        if (it.kind === "tool" && it.running && it.matchKey === next.matchKey) {
          matchIdx = i;
          break;
        }
      }
      if (matchIdx === -1) {
        for (let i = items.length - 1; i >= 0; i--) {
          const it = items[i];
          if (it.kind === "tool" && it.matchKey === next.matchKey) {
            matchIdx = i;
            break;
          }
        }
      }
    }
    if (matchIdx === -1 && !next.running) {
      if (!isGenericToolLabel(next) && next.argsSummary) {
        for (let i = 0; i < items.length; i++) {
          const it = items[i];
          if (it.kind === "tool" && it.running && toolsMatchForCollapse(it, next) &&
              it.argsSummary && it.argsSummary === next.argsSummary) {
            matchIdx = i;
            break;
          }
        }
      }
      if (matchIdx === -1 && !isGenericToolLabel(next)) {
        for (let i = 0; i < items.length; i++) {
          const it = items[i];
          if (it.kind === "tool" && it.running && toolsMatchForCollapse(it, next) &&
              (!next.argsSummary || !it.argsSummary || next.argsSummary === it.argsSummary)) {
            matchIdx = i;
            break;
          }
        }
      }
      if (matchIdx === -1 && isGenericToolLabel(next)) {
        for (let i = 0; i < items.length; i++) {
          const it = items[i];
          if (it.kind === "tool" && it.running &&
              (!next.argsSummary || !it.argsSummary || next.argsSummary === it.argsSummary)) {
            matchIdx = i;
            break;
          }
        }
      }
    }
    if (matchIdx !== -1) {
      const prev = items[matchIdx];
      if (next.ts) prev.ts = next.ts;
      prev.level = next.level;
      prev.running = next.running;
      if (next.matchKey && !prev.matchKey) prev.matchKey = next.matchKey;
      if (!isGenericToolLabel(next)) {
        if (next.toolName && (!prev.toolName || isGenericToolLabel(prev) || (prev.toolName === prev.toolLabel && next.toolName !== next.toolLabel))) {
          prev.toolName = next.toolName;
        }
        if (next.toolLabel && (!prev.toolLabel || isGenericToolLabel(prev))) {
          prev.toolLabel = next.toolLabel;
        }
      }
      if (next.argsSummary) prev.argsSummary = next.argsSummary;
      if (next.argsFull) prev.argsFull = next.argsFull;
      if (next.resultSummary) prev.resultSummary = next.resultSummary;
      if (next.resultFull) prev.resultFull = next.resultFull;
      if (next.durationMs != null) prev.durationMs = next.durationMs;
    } else {
      items.push(next);
    }
  }

  function formatRunOutputHtml(output, runId, actions, runStatus) {
    const rid = String(runId || "run");
    const rawLines = String(output == null ? "" : output).split("\n");
    const items = [];
    const pushText = function (txt) {
      const clean = String(txt || "");
      if (!clean.trim()) return;
      const last = items[items.length - 1];
      if (last && last.kind === "text") {
        last.text += "\n" + clean;
      } else {
        items.push({ kind: "text", text: clean });
      }
    };

    for (const rawLine of rawLines) {
      const trimmed = rawLine.trim();
      if (!trimmed) continue;
      if (trimmed.indexOf("{") === 0) {
        try {
          const ev = JSON.parse(trimmed);
          if (ev && typeof ev === "object") {
            if (ev.event === "step_update" && ev.step_update && typeof ev.step_update === "object") {
              const su = ev.step_update;
              const stype = String(su.step_type || "").toLowerCase();
              const info = (su.tool_info && typeof su.tool_info === "object") ? su.tool_info : null;
              const toolName = su.tool_name || (info && info.name) || su.tool || su.name || "";
              if (stype.indexOf("thought") >= 0 || stype.indexOf("thinking") >= 0 || stype.indexOf("reasoning") >= 0) {
                const txt = String(su.text_delta || su.thought || su.thinking || su.text || "").trim();
                if (txt) items.push({ kind: "thought", text: "[thought] " + txt });
                continue;
              }
              if (stype.indexOf("tool") >= 0 || stype.indexOf("command") >= 0 || toolName || info) {
                const stateStr = String(su.state || "").toUpperCase();
                if (stateStr === "DONE" && !toolName) continue;
                const params = (info && info.parameters !== undefined) ? info.parameters : (su.args || su.input || su.command_line);
                const rawErr = (info && info.error !== undefined) ? info.error : su.error;
                const hasErr = Boolean(rawErr && rawErr !== false && (typeof rawErr !== "string" || rawErr.trim()));
                const rawOut = (info && info.output !== undefined) ? info.output : ((info && info.result !== undefined) ? info.result : (su.output !== undefined ? su.output : su.result));
                const isErr = stateStr === "ERROR" || stateStr === "FAILED" || stateStr === "DENIED" || hasErr;
                const isDone = stateStr === "DONE" || stateStr === "COMPLETED" || stateStr === "SUCCESS";
                const level = isErr ? "ERR" : (isDone ? "TOOL" : "RUN");
                const durMs = su.duration_seconds != null
                  ? Math.max(0, Math.round(Number(su.duration_seconds) * 1000))
                  : (su.duration_ms != null ? Number(su.duration_ms) : null);
                const resolvedName = toolName || stype || "tool";
                const resVal = isErr ? (rawErr || rawOut) : (isDone ? rawOut : null);
                pushCollapsedToolItem(items, {
                  kind: "tool",
                  matchKey: extractToolMatchKey(su, true),
                  ts: "",
                  level: level,
                  toolName: resolvedName,
                  toolLabel: humanSubagentToolLabel(resolvedName),
                  argsSummary: briefToolArgsWithDetail(params),
                  argsFull: formatActionFullDetail(params),
                  resultSummary: level === "RUN" ? "" : summarizeToolResult(resVal, isErr),
                  resultFull: level === "RUN" ? "" : formatActionFullDetail(resVal),
                  durationMs: Number.isFinite(durMs) ? durMs : null,
                  running: level === "RUN"
                });
                continue;
              }
              if (stype === "agent_response" && su.text_delta) {
                pushText(String(su.text_delta).trim());
                continue;
              }
            }
            if ((ev.type === "assistant" || ev.type === "user") && ev.message && Array.isArray(ev.message.content)) {
              for (const c of ev.message.content) {
                if (!c || typeof c !== "object") continue;
                if ((c.type === "thinking" || c.type === "reasoning") && (c.thinking || c.text)) {
                  items.push({ kind: "thought", text: "[thought] " + String(c.thinking || c.text).trim() });
                } else if (c.type === "tool_use" || c.type === "tool_call") {
                  const name = c.name || c.tool || "tool";
                  const params = c.input || c.args;
                  pushCollapsedToolItem(items, {
                    kind: "tool",
                    matchKey: extractToolMatchKey(c, false),
                    ts: "",
                    level: "RUN",
                    toolName: name,
                    toolLabel: humanSubagentToolLabel(name),
                    argsSummary: briefToolArgsWithDetail(params),
                    argsFull: formatActionFullDetail(params),
                    resultSummary: "",
                    resultFull: "",
                    durationMs: null,
                    running: true
                  });
                } else if (c.type === "tool_result") {
                  const isErr = Boolean(c.is_error);
                  const name = c.name || "tool";
                  pushCollapsedToolItem(items, {
                    kind: "tool",
                    matchKey: extractToolMatchKey(c, false),
                    ts: "",
                    level: isErr ? "ERR" : "TOOL",
                    toolName: name,
                    toolLabel: humanSubagentToolLabel(name),
                    argsSummary: "",
                    argsFull: "",
                    resultSummary: summarizeToolResult(c.content, isErr),
                    resultFull: formatActionFullDetail(c.content),
                    durationMs: null,
                    running: false
                  });
                } else if (c.type === "text" && c.text && ev.type === "assistant") {
                  pushText(String(c.text).trim());
                }
              }
              continue;
            }
            if (ev.type === "tool_call" || ev.type === "tool_execution_start") {
              const name = ev.toolName || ev.tool || ev.name || "tool";
              const params = ev.input !== undefined ? ev.input : ev.args;
              pushCollapsedToolItem(items, {
                kind: "tool",
                matchKey: extractToolMatchKey(ev, false),
                ts: "",
                level: "RUN",
                toolName: name,
                toolLabel: humanSubagentToolLabel(name),
                argsSummary: briefToolArgsWithDetail(params),
                argsFull: formatActionFullDetail(params),
                resultSummary: "",
                resultFull: "",
                durationMs: null,
                running: true
              });
              continue;
            }
            if (ev.type === "tool_result" || ev.type === "tool_execution_end") {
              const statusStr = String(ev.status || "").toLowerCase();
              const rawErr = ev.error;
              const hasErr = Boolean(ev.isError || ev.is_error || (rawErr && rawErr !== false && (typeof rawErr !== "string" || rawErr.trim())));
              const isErr = hasErr || statusStr === "error" || statusStr === "failed" || statusStr === "denied";
              const resVal = isErr ? (rawErr || ev.result || ev.output) : (ev.result !== undefined ? ev.result : ev.output);
              const name = ev.toolName || ev.tool || ev.name || "tool";
              const durMs = ev.durationMs != null
                ? Number(ev.durationMs)
                : (ev.duration_ms != null ? Number(ev.duration_ms) : (ev.duration_seconds != null ? Math.max(0, Math.round(Number(ev.duration_seconds) * 1000)) : null));
              pushCollapsedToolItem(items, {
                kind: "tool",
                matchKey: extractToolMatchKey(ev, false),
                ts: "",
                level: isErr ? "ERR" : "TOOL",
                toolName: name,
                toolLabel: humanSubagentToolLabel(name),
                argsSummary: "",
                argsFull: "",
                resultSummary: summarizeToolResult(resVal, isErr),
                resultFull: formatActionFullDetail(resVal),
                durationMs: Number.isFinite(durMs) ? durMs : null,
                running: false
              });
              continue;
            }
          }
        } catch (_) {}
      }
      if (rawLine.indexOf("[thought]") === 0) {
        items.push({ kind: "thought", text: rawLine });
      } else {
        const parsedTool = parseFormattedToolLine(rawLine);
        if (parsedTool) {
          pushCollapsedToolItem(items, parsedTool);
        } else {
          pushText(rawLine);
        }
      }
    }

    const structuredActions = Array.isArray(actions) ? actions : [];
    const hasToolItems = items.some(function (it) { return it.kind === "tool"; });
    if (structuredActions.length > 0) {
      if (hasToolItems) {
        let actionCursor = 0;
        for (const it of items) {
          if (it.kind !== "tool") continue;
          let matched = null;
          if (it.matchKey) {
            matched = structuredActions.find(function (a) {
              const aKey = a.key || a.action_id || a.call_id || "";
              return aKey === it.matchKey;
            }) || null;
          }
          if (!matched) {
            for (let j = actionCursor; j < structuredActions.length; j++) {
              const cand = structuredActions[j];
              const labelMatches = cand.tool_label === it.toolLabel || cand.tool_name === it.toolName;
              const genericMatches = isGenericToolLabel(it) &&
                it.resultSummary && cand.result_summary && cand.result_summary === it.resultSummary;
              if (labelMatches || genericMatches) {
                matched = cand;
                actionCursor = j + 1;
                break;
              }
            }
          }
          if (matched) {
            if (matched.tool_name && matched.tool_name !== "tool") it.toolName = matched.tool_name;
            if (matched.tool_label && matched.tool_label !== "tool" && (!it.toolLabel || it.toolLabel === "tool")) {
              it.toolLabel = matched.tool_label;
            }
            if (matched.timestamp && !it.ts) it.ts = matched.timestamp;
            if (matched.args_summary && !it.argsSummary) it.argsSummary = matched.args_summary;
            if (matched.args_full) it.argsFull = matched.args_full;
            if (matched.result_summary && !it.resultSummary) it.resultSummary = matched.result_summary;
            if (matched.result_full) it.resultFull = matched.result_full;
            if (matched.duration_ms != null && it.durationMs == null) it.durationMs = matched.duration_ms;
            if (matched.key || matched.action_id || matched.call_id) {
              it.matchKey = matched.key || matched.action_id || matched.call_id;
            }
            if (it.running && !matched.running) {
              it.running = false;
              it.level = (matched.level && matched.level !== "RUN") ? matched.level : "TOOL";
            } else if (!it.running && it.level === "RUN") {
              it.level = (matched.level && matched.level !== "RUN") ? matched.level : "TOOL";
            }
          }
        }
      } else {
        const actionItems = structuredActions.map(function (a) {
          const isRunning = Boolean(a.running);
          let lvl = a.level || (isRunning ? "RUN" : "TOOL");
          if (!isRunning && lvl === "RUN") lvl = "TOOL";
          return {
            kind: "tool",
            matchKey: a.key || a.action_id || a.call_id || "",
            ts: a.timestamp || "",
            level: lvl,
            toolName: a.tool_name || a.tool_label || "tool",
            toolLabel: a.tool_label || humanSubagentToolLabel(a.tool_name),
            argsSummary: a.args_summary || "",
            argsFull: a.args_full || "",
            resultSummary: a.result_summary || "",
            resultFull: a.result_full || "",
            durationMs: a.duration_ms != null ? a.duration_ms : null,
            running: isRunning
          };
        });
        items.unshift.apply(items, actionItems);
      }
    }

    const terminalFallbackLevel = terminalRunToolLevel(runStatus);
    for (const it of items) {
      if (it.kind !== "tool") continue;
      if (terminalFallbackLevel) {
        if (it.running || it.level === "RUN") {
          it.running = false;
          if (it.level === "RUN") it.level = terminalFallbackLevel;
        }
      } else if (!it.running && it.level === "RUN") {
        it.level = "TOOL";
      } else if (it.running && it.level !== "RUN") {
        it.running = false;
      }
    }

    const copyTitle = escHtml(t("copy"));
    let toolIdx = 0;
    return items.map(function (it) {
      if (it.kind === "thought") {
        return '<span class="run-stream-line run-line-thought">' + escHtml(it.text) + "</span>";
      }
      if (it.kind === "text") {
        return '<div class="run-text-block">' + escHtml(it.text) + "</div>";
      }
      const curIdx = toolIdx++;
      const stableKey = rid + "::" + (it.matchKey || ("row-" + curIdx));
      const domKey = rid + "::" + curIdx;
      const domKeyJson = escHtml(JSON.stringify(domKey));
      const msg = buildRunActionMsg(it);
      const detailInfo = buildRunActionDetails(it);
      const details = detailInfo.text;
      const detailsHtml = detailInfo.html;
      const head = (it.ts ? ("[" + it.ts + "] ") : "") + "[" + it.level + "] " + msg;
      const fullText = details ? (head + "\n" + details) : head;
      renderedRunActionEntries.set(domKey, { key: stableKey, fullText: fullText });

      const isExpanded = expandedRunActionKeys.has(stableKey);
      const isCopied = copiedRunActionTimers.has(stableKey);
      const hasDetails = Boolean(detailsHtml);
      const isExpandable = hasDetails || msg.length > 85;
      const showRunningBadge = it.running && it.level === "RUN";
      const lvlCls = it.level === "DONE" ? "TOOL" : (it.level === "STOP" ? "WARN" : it.level);
      const lvlHtml = showRunningBadge
        ? '<span class="log-lvl RUN"><span class="log-run-dot"></span>RUN</span>'
        : '<span class="log-lvl ' + escHtml(lvlCls) + '">[' + escHtml(it.level) + "]</span>";

      return (
        '<div class="log-line' + (isExpanded ? " expanded" : "") + (showRunningBadge ? " running" : "") + '" data-run-action-id="' + escHtml(domKey) + '" ' +
        'role="button" tabindex="0" aria-expanded="' + (isExpanded ? "true" : "false") + '" ' +
        'onclick="toggleRunActionRow(this, ' + domKeyJson + ')" ' +
        'onkeydown="if(event.target===this&&(event.key===\'Enter\'||event.key===\' \')){event.preventDefault();toggleRunActionRow(this, ' + domKeyJson + ');}">' +
          '<div class="log-row-main">' +
            '<span class="log-chevron' + (isExpandable ? "" : " empty") + '" aria-hidden="true">▸</span>' +
            (it.ts ? '<span class="log-ts">' + escHtml(it.ts) + "</span>" : "") +
            lvlHtml +
            '<span class="log-msg">' + escHtml(msg) + "</span>" +
            '<button type="button" class="log-copy-btn' + (isCopied ? " copied" : "") + '" ' +
            'title="' + copyTitle + '" aria-label="' + copyTitle + '" ' +
            'onclick="copyRunActionRow(event, ' + domKeyJson + ')">' + (isCopied ? "✓" : LOG_COPY_ICON_SVG) + "</button>" +
          "</div>" +
          (hasDetails ? '<div class="log-details log-details-rich" onclick="event.stopPropagation()">' + detailsHtml + "</div>" : "") +
        "</div>"
      );
    }).join("");
  }

  function clearRunActionEntries(rid) {
    const prefix = rid + "::";
    for (const key of Array.from(renderedRunActionEntries.keys())) {
      if (key.indexOf(prefix) === 0) renderedRunActionEntries.delete(key);
    }
  }

  function bindRunOutputScroll(outEl, rid) {
    if (!outEl || outEl.dataset.scrollBound === "1") return;
    outEl.dataset.scrollBound = "1";
    outEl.addEventListener("scroll", function () {
      if (suppressScrollTrack) return;
      if (outEl.clientHeight === 0) return;
      const atBottom = (outEl.scrollHeight - outEl.scrollTop - outEl.clientHeight) <= 36;
      runScrollPrefs.set(rid, { pinnedToBottom: atBottom, scrollTop: outEl.scrollTop });
    }, { passive: true });
  }

  function updateOrchMonitorFooter() {
    const footerEl = document.getElementById("orchMonitorFooter");
    if (!footerEl) return;
    footerEl.textContent = orchAutoScroll ? t("orchMonitorFooterOn") : t("orchMonitorFooterOff");
    footerEl.classList.toggle("autoscroll-off", !orchAutoScroll);
  }

  function onOrchAutoScrollChange(checked) {
    orchAutoScroll = Boolean(checked);
    const chk = document.getElementById("chkOrchAutoScroll");
    if (chk && chk.checked !== orchAutoScroll) chk.checked = orchAutoScroll;
    updateOrchMonitorFooter();
    if (orchAutoScroll) {
      for (const [rid, pref] of runScrollPrefs.entries()) {
        runScrollPrefs.set(rid, { pinnedToBottom: true, scrollTop: pref ? pref.scrollTop : 0 });
      }
      syncRunOutputsToBottom();
    }
  }
  window.onOrchAutoScrollChange = onOrchAutoScrollChange;

  function applyRunOutputScroll(outEl, rid) {
    if (!outEl) return;
    const writeScroll = function () {
      if (!outEl.isConnected || outEl.clientHeight === 0) return;
      const pref = runScrollPrefs.get(rid);
      suppressScrollTrack = true;
      if (!orchAutoScroll) {
        if (pref && typeof pref.scrollTop === "number") {
          outEl.scrollTop = pref.scrollTop;
        }
      } else if (!pref || pref.pinnedToBottom) {
        outEl.scrollTop = outEl.scrollHeight;
      } else {
        outEl.scrollTop = pref.scrollTop;
      }
      suppressScrollTrack = false;
    };
    writeScroll();
    requestAnimationFrame(writeScroll);
  }

  function syncRunOutputsToBottom() {
    if (!orchAutoScroll) return;
    const listEl = document.getElementById("orchRunsList");
    if (!listEl) return;
    for (const card of listEl.querySelectorAll(".run-card[data-run-id]")) {
      const rid = card.getAttribute("data-run-id");
      const outEl = card.querySelector(".run-output");
      if (rid && outEl) {
        applyRunOutputScroll(outEl, rid);
      }
    }
  }

  function renderRuns() {
    ensureRunFilterButtons();
    const runs = Array.isArray(appState.recentRuns) ? appState.recentRuns : [];
    const activeCount = runs.filter(isActiveRun).length;
    const completedCount = runs.length - activeCount;
    const visibleRuns = [];
    for (let idx = 0; idx < runs.length; idx++) {
      const run = runs[idx];
      const isActive = isActiveRun(run);
      const filterOn = isActive ? runFilters.active !== false : runFilters.completed !== false;
      if (filterOn) {
        visibleRuns.push({ run: run, rid: String(run.run_id || ("run-" + idx)), idx: idx });
      }
    }

    const countBadge = document.getElementById("orchRunsCountBadge");
    if (countBadge) countBadge.textContent = String(runs.length);

    const activePill = document.getElementById("orchActiveCountPill");
    const activeVal = document.getElementById("orchActiveCountVal");
    if (activeVal) activeVal.textContent = String(activeCount);
    if (activePill) activePill.classList.toggle("has-active", activeCount > 0);
    applyRunFilterButton(activePill, "active", runFilters.active !== false);

    const completedPill = document.getElementById("orchCompletedCountPill");
    const completedVal = document.getElementById("orchCompletedCountVal");
    if (completedVal) completedVal.textContent = String(completedCount);
    applyRunFilterButton(completedPill, "completed", runFilters.completed !== false);

    const streamPill = document.getElementById("orchLiveStreamPill");
    if (streamPill) {
      streamPill.textContent = activeCount > 0 ? t("orchLiveStreaming") : t("orchStandby");
      streamPill.classList.toggle("live", activeCount > 0);
    }

    const monitorDot = document.getElementById("orchMonitorDot");
    if (monitorDot) monitorDot.classList.toggle("live", activeCount > 0);

    updateOrchMonitorFooter();

    const hasFinished = runs.some(function (r) {
      const st = String(r.status || "").toLowerCase();
      return st !== "running" && st !== "queued";
    });
    const clearBtn = document.getElementById("btnClearFinishedRuns");
    if (clearBtn) clearBtn.disabled = !hasFinished;

    const listEl = document.getElementById("orchRunsList");
    if (!listEl) return;

    const activeIds = new Set(runs.map(function (r, idx) { return String(r.run_id || ("run-" + idx)); }));
    for (const prevId of Array.from(runScrollPrefs.keys())) {
      if (!activeIds.has(prevId)) runScrollPrefs.delete(prevId);
    }
    const visibleIds = new Set(visibleRuns.map(function (item) { return item.rid; }));

    listEl.classList.toggle("has-runs", visibleRuns.length > 0);

    if (!runs.length) {
      renderedRunActionEntries.clear();
      if (
        listEl.children.length !== 1 ||
        !listEl.firstElementChild ||
        !listEl.firstElementChild.classList.contains("empty-state") ||
        listEl.dataset.emptyLang !== currentLang
      ) {
        listEl.innerHTML = '<div class="empty-state">' + escHtml(t("orchNoRuns")) + "</div>";
        listEl.dataset.emptyLang = currentLang;
      }
      return;
    }
    delete listEl.dataset.emptyLang;

    if (!visibleRuns.length) {
      renderedRunActionEntries.clear();
      const noticeKey = "filtered-" + currentLang;
      if (
        listEl.children.length !== 1 ||
        !listEl.firstElementChild ||
        !listEl.firstElementChild.classList.contains("run-filter-empty") ||
        listEl.dataset.emptyLang !== noticeKey
      ) {
        listEl.innerHTML = '<div class="run-filter-empty"><span>' + escHtml(t("orchFilterAllHidden")) + "</span>" +
          '<button type="button" class="btn btn-outlined btn-sm" onclick="showAllRunFilters()">' +
          escHtml(t("orchFilterShowAll")) + "</button></div>";
        listEl.dataset.emptyLang = noticeKey;
      }
      return;
    }

    const existingById = new Map();
    for (const child of Array.from(listEl.children)) {
      if (child.classList.contains("run-card")) {
        const existingId = child.getAttribute("data-run-id");
        if (existingId && visibleIds.has(existingId) && !existingById.has(existingId)) {
          existingById.set(existingId, child);
        } else {
          if (existingId) clearRunActionEntries(existingId);
          child.remove();
        }
      } else {
        child.remove();
      }
    }

    for (let visIdx = 0; visIdx < visibleRuns.length; visIdx++) {
      const visible = visibleRuns[visIdx];
      const r = visible.run;
      const rid = visible.rid;
      const idJson = escHtml(JSON.stringify(rid));
      const status = String(r.status || "running").toLowerCase();
      const isActive = isActiveRun(r);
      const expanded = expandedRuns.has(rid);
      const targetModel = r.model ? (r.target_id + " / " + r.model) : (r.target_id || "subagent");
      const agentState = String(r.agent_state || (
        status === "running" ? "working"
        : status === "queued" ? "queued"
        : status === "succeeded" ? (r.seen ? "idle" : "done")
        : "failed"
      )).toLowerCase();
      const isUnreadDone = agentState === "done" && !r.seen;
      const isBlocked = agentState === "blocked";
      const runStateCls = isBlocked ? "run-state-blocked"
        : (status === "cancelled") ? "run-state-cancelled"
        : (status === "queued" || agentState === "queued") ? "run-state-queued"
        : (status === "running" || agentState === "working") ? "run-state-running"
        : (status === "succeeded" || agentState === "done" || agentState === "idle") ? "run-state-done"
        : "run-state-failed";
      const statusLabel = t("agent_" + agentState) || t("run_" + status) || agentState.toUpperCase();
      const changedFiles = Array.isArray(r.changed_files) ? r.changed_files : [];
      const cardExtraCls = (isUnreadDone ? " run-unread" : "") + (isBlocked ? " run-blocked" : "");
      // The poll only carries light fields: the heavy `full_output` and full
      // actions load on demand (and stay cached) once the card is expanded.
      const detailEntry = expanded ? ensureRunDetail(rid, r) : runDetailCache.get(rid);
      const detailRun = detailEntry && detailEntry.status === "ready" ? detailEntry.run : null;
      const detailLoading = expanded && detailEntry && detailEntry.status === "loading";
      const detailActions = detailRun && Array.isArray(detailRun.actions) ? detailRun.actions : [];
      const fullOut = detailRun
        ? (detailRun.full_output || detailRun.output || r.output_preview || "")
        : (r.output_preview || "");
      const effectiveActions = detailActions.length
        ? detailActions
        : (Array.isArray(r.actions) ? r.actions : []);
      const effectiveStatus = (detailRun && detailRun.status) || status;
      const hasActions = effectiveActions.length > 0 ||
        (detailRun && detailRun.action_count != null && detailRun.action_count > 0);
      const actionsSig = effectiveActions.length + ":" + effectiveActions.map(function (a) {
        return (a.key || "") + ":" + (a.level || "") + ":" + (a.running ? 1 : 0) + ":" + (a.duration_ms != null ? a.duration_ms : "") + ":" + (a.result_summary || "") + ":" + (a.result_full || "").length;
      }).join(",");
      const promptText = (detailRun && detailRun.prompt) || r.prompt || r.prompt_summary || rid;
      const detailSig = detailEntry
        ? (detailEntry.status + ":" + (detailEntry.fetchedAt || 0) + ":" + (detailEntry.run && detailEntry.run.output_chars != null ? detailEntry.run.output_chars : ""))
        : "none";

      const metaSig = [
        status,
        agentState,
        r.blocked_reason || "",
        r.seen ? 1 : 0,
        targetModel,
        promptText,
        r.prompt_summary || "",
        r.worktree_branch || "",
        r.worktree_path || "",
        r.diff_stat || "",
        changedFiles.length,
        r.error || "",
        expanded ? 1 : 0,
        fullOut ? 1 : 0,
        currentLang
      ].join("|");
      const outputSig = expanded
        ? ["1", fullOut.length, fullOut.slice(-64), actionsSig, detailSig, effectiveStatus, currentLang].join("|")
        : "0";

      let card = existingById.get(rid);
      const isNewCard = !card;
      if (!card) {
        card = document.createElement("div");
        card.setAttribute("data-run-id", rid);
      }

      let cardMoved = false;
      const refNode = listEl.children[visIdx] || null;
      if (refNode !== card) {
        listEl.insertBefore(card, refNode);
        if (!isNewCard) cardMoved = true;
      }

      const existingOutEl = card.querySelector(".run-output");
      if (card.dataset.metaSig !== metaSig) {
        card.dataset.metaSig = metaSig;
        card.className = "run-card " + runStateCls + cardExtraCls;
        for (const child of Array.from(card.children)) {
          if (child !== existingOutEl) card.removeChild(child);
        }
        const blockedHtml = (isBlocked && r.blocked_reason)
          ? '<div class="run-blocked-banner"><strong>' + escHtml(t("orchBlockedPrefix")) + "</strong>" + escHtml(r.blocked_reason) + "</div>"
          : "";
        const worktreeStatText = r.diff_stat
          ? r.diff_stat
          : (changedFiles.length ? (changedFiles.length + " " + t("orchFilesChanged")) : "");
        const worktreeHtml = r.worktree_branch
          ? '<div class="run-worktree-row">' +
              '<div class="run-worktree-info">' +
                '<span class="worktree-pill" title="' + escHtml(r.worktree_path || r.worktree_branch) + '">git: ' + escHtml(r.worktree_branch) + "</span>" +
                (worktreeStatText ? '<span class="worktree-stat">' + escHtml(worktreeStatText) + "</span>" : "") +
              "</div>" +
              '<div class="input-row">' +
                '<button type="button" class="btn btn-outlined btn-sm" onclick="openWorktreeDiff(' + idJson + ')">' + escHtml(t("orchDiff")) + "</button>" +
                '<button type="button" class="btn btn-outlined btn-sm" onclick="cleanupRunWorktree(' + idJson + ')">' + escHtml(t("orchCleanup")) + "</button>" +
              "</div>" +
            "</div>"
          : "";
        const progressHtml = isActive
          ? '<div class="run-progress-track" aria-hidden="true"><div class="run-progress-fill"></div></div>'
          : "";
        const headerHtml =
          '<div class="run-top">' +
            '<div class="run-meta">' +
              '<span class="status-pill ' + escHtml(agentState) + '">' + escHtml(statusLabel) + "</span>" +
              '<span class="brand-tag">' + escHtml(targetModel) + "</span>" +
              '<span class="provider-chip">' + escHtml(formatDuration(r.elapsed_ms)) + "</span>" +
            "</div>" +
            '<div class="input-row">' +
              (isUnreadDone ? '<button type="button" class="btn btn-outlined btn-sm" onclick="markRunSeen(' + idJson + ')">' + escHtml(t("orchMarkSeen")) + "</button>" : "") +
              (expanded && fullOut ? '<button type="button" class="btn btn-outlined btn-sm" onclick="copyRunOutput(event, ' + idJson + ')">' + escHtml(t("copy")) + "</button>" : "") +
              '<button type="button" class="btn btn-outlined btn-sm" onclick="toggleRunExpand(' + idJson + ')">' + escHtml(expanded ? t("orchOutputHide") : t("orchOutputShow")) + "</button>" +
              (isActive ? '<button type="button" class="btn btn-danger btn-sm" onclick="cancelSubagentRun(' + idJson + ')">' + escHtml(t("orchCancelRun")) + "</button>" : "") +
            "</div>" +
          "</div>" +
          blockedHtml +
          '<div class="run-prompt' + (expanded ? " expanded" : "") + '">' + escHtml(expanded ? promptText : (r.prompt_summary || rid)) + "</div>" +
          worktreeHtml +
          (r.error ? '<div class="run-error">' + escHtml(r.error) + "</div>" : "") +
          progressHtml;
        card.insertAdjacentHTML("afterbegin", headerHtml);
      } else {
        const chip = card.querySelector(".run-top .provider-chip");
        const nextElapsed = formatDuration(r.elapsed_ms);
        if (chip && chip.textContent !== nextElapsed) {
          chip.textContent = nextElapsed;
        }
      }

      if (!expanded) {
        if (existingOutEl) existingOutEl.remove();
        card.dataset.outputSig = "0";
        clearRunActionEntries(rid);
      } else {
        let outEl = existingOutEl;
        if (!outEl) {
          outEl = document.createElement("div");
          outEl.className = "run-output";
          card.appendChild(outEl);
        }
        bindRunOutputScroll(outEl, rid);
        if (card.dataset.outputSig !== outputSig) {
          card.dataset.outputSig = outputSig;
          clearRunActionEntries(rid);
          outEl.innerHTML = detailLoading
            ? '<div class="log-details-loading">' + escHtml(t("orchLoadingDetails")) + "</div>"
            : ((fullOut || hasActions)
              ? formatRunOutputHtml(fullOut, rid, effectiveActions, effectiveStatus)
              : escHtml(t("orchNoOutputYet")));
          applyRunOutputScroll(outEl, rid);
        } else if (cardMoved) {
          applyRunOutputScroll(outEl, rid);
        }
      }
    }
  }

  function copyTextWeb(text) {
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
    if (navigator.clipboard && typeof navigator.clipboard.writeText === "function") {
      navigator.clipboard.writeText(text).catch(fallbackCopy);
    } else {
      fallbackCopy();
    }
  }

__SHARED_UI_JS__

  function formatLogTimestamp(entry) {
    if (entry.timestamp) return String(entry.timestamp);
    if (entry.ts_ms) {
      try {
        const d = new Date(Number(entry.ts_ms));
        return d.toLocaleTimeString([], { hour12: false });
      } catch (_) {}
    }
    return "";
  }

  function toggleLogRow(idx) {
    const sel = window.getSelection && window.getSelection();
    if (sel && sel.toString().length > 0) return;
    const entry = renderedLogEntries[idx];
    if (!entry) return;
    const row = document.querySelector('#logsList .log-line[data-log-idx="' + idx + '"]');
    if (expandedLogs.has(entry.key)) {
      expandedLogs.delete(entry.key);
      if (row) {
        row.classList.remove("expanded");
        row.setAttribute("aria-expanded", "false");
      }
    } else {
      expandedLogs.clear();
      for (const prev of document.querySelectorAll("#logsList .log-line.expanded")) {
        prev.classList.remove("expanded");
        prev.setAttribute("aria-expanded", "false");
      }
      expandedLogs.add(entry.key);
      if (row) {
        row.classList.add("expanded");
        row.setAttribute("aria-expanded", "true");
      }
      // The slim poll row carries only summaries: fetch the heavy payload
      // on demand and show a lightweight placeholder while it streams in.
      // The expanded row never collapses; the landed payload re-renders it.
      if (entry.callId && !logDetailReady(entry.callId)) {
        if (row && !row.querySelector(".log-details")) {
          const holder = document.createElement("div");
          holder.className = "log-details log-details-rich";
          holder.setAttribute("onclick", "event.stopPropagation()");
          holder.innerHTML = '<div class="log-details-loading">' + escHtml(t("orchLoadingDetails")) + "</div>";
          row.appendChild(holder);
        }
        fetchLogDetails(entry.callId);
      }
    }
  }
  window.toggleLogRow = toggleLogRow;

  function copyLogRow(event, idx) {
    if (event) event.stopPropagation();
    const entry = renderedLogEntries[idx];
    if (!entry) return;
    copyTextWeb(entry.fullText);
    const prevTimer = copiedLogTimers.get(entry.key);
    if (prevTimer) clearTimeout(prevTimer);
    const btn = event && event.currentTarget;
    if (btn) {
      btn.classList.add("copied");
      btn.textContent = "✓";
    }
    const timerId = setTimeout(function () {
      copiedLogTimers.delete(entry.key);
      const curIdx = renderedLogEntries.findIndex(function (e) { return e.key === entry.key; });
      if (curIdx !== -1) {
        const curBtn = document.querySelector('#logsList .log-line[data-log-idx="' + curIdx + '"] .log-copy-btn');
        if (curBtn) {
          curBtn.classList.remove("copied");
          curBtn.innerHTML = LOG_COPY_ICON_SVG;
        }
      }
    }, 1200);
    copiedLogTimers.set(entry.key, timerId);
  }
  window.copyLogRow = copyLogRow;

  function copyLogs() {
    if (!renderedLogEntries.length) return;
    const dump = renderedLogEntries.map(function (e) { return e.fullText; }).join("\n");
    copyTextWeb(dump);
    showToast(t("labelLogs") + t("toastCopiedSuffix"));
  }
  window.copyLogs = copyLogs;

  async function onClearLogs() {
    try {
      await sendControl({ action: "clear_logs" });
      expandedLogs.clear();
      lastLogsSig = "";
      await fetchState(true);
    } catch (e) { showToast(e.message); }
  }
  window.onClearLogs = onClearLogs;

  function renderLogs(force) {
    const logs = Array.isArray(appState.recentLogs) ? appState.recentLogs : [];
    const countBadge = document.getElementById("logCountBadge");
    if (countBadge) countBadge.textContent = String(logs.length);
    const summaryEl = document.getElementById("logsSummary");
    const runningCount = logs.filter(function (l) { return Boolean(l.running); }).length;
    if (summaryEl) {
      if (runningCount > 0) {
        summaryEl.innerHTML =
          escHtml(formatEventsCount(logs.length)) +
          '<span class="logs-running-indicator"><span class="log-run-dot"></span>' + escHtml(formatRunningCount(runningCount)) + "</span>";
      } else {
        summaryEl.textContent = formatEventsCount(logs.length);
      }
    }

    // Build only the lightweight raw rows first: the 2s poll must be able to
    // detect "nothing changed" without parsing JSON or running the regex
    // highlighter for every visible log entry.
    // Fetched full payloads (lazily loaded via /api/web/logs/<call_id>) are
    // merged back into the light polling entries up front, so the signature
    // below, the detail rendering and the copy behavior all work from one
    // enriched entry — and a landing payload naturally re-renders the row.
    const rawEntries = logs.map(function (entry, idx) {
      const callId = entry && entry.call_id != null ? String(entry.call_id) : "";
      let merged = entry;
      if (callId) {
        const cached = logDetailCache.get(callId);
        if (cached && cached.status === "ready" && cached.entry) {
          merged = Object.assign({}, entry, cached.entry);
        }
      }
      entry = merged;
      const key = String(entry.id || entry.call_id || entry.seq || ((entry.timestamp || entry.ts_ms || "") + "-" + idx));
      const ts = formatLogTimestamp(entry);
      const ok = entry.ok !== false && !entry.error;
      const lvl = entry.level || (ok ? "MCP" : "ERROR");
      const toolName = entry.tool || entry.name || entry.method || "";
      const argsSummary = entry.args_summary || "";
      const resSummary = entry.result_summary || entry.error || "";
      const elapsed = entry.elapsed_ms != null ? entry.elapsed_ms : entry.duration_ms;
      const msg = entry.message || (
        (toolName || "tool") +
        (argsSummary ? (" " + argsSummary) : "") +
        (elapsed != null ? (" (" + formatDuration(elapsed) + ")") : "") +
        (resSummary ? (" → " + resSummary) : "")
      );
      const argsFull = entry.args_full !== undefined
        ? entry.args_full
        : (entry.arguments !== undefined
          ? (typeof entry.arguments === "string" ? entry.arguments : JSON.stringify(entry.arguments, null, 2))
          : (entry.args_preview || ""));
      const resFull = entry.result_full !== undefined
        ? entry.result_full
        : (entry.result !== undefined
          ? (typeof entry.result === "string" ? entry.result : JSON.stringify(entry.result, null, 2))
          : (entry.result_preview || entry.error || ""));
      return {
        entry: entry,
        key: key,
        callId: callId,
        ts: ts,
        lvl: lvl,
        msg: msg,
        toolName: toolName,
        argsFull: argsFull,
        resFull: resFull,
        running: Boolean(entry.running)
      };
    });

    const nextSig = rawEntries.map(function (e) {
      // The on-demand detail status must be part of the signature: a
      // loading -> missing/ready transition has to repaint the row even when
      // argsFull/resFull stay empty in the slim polling payload.
      const detailStatus = e.callId ? ((logDetailCache.get(e.callId) || {}).status || "") : "";
      return [e.key, e.ts, e.lvl, (e.running ? 1 : 0), e.toolName, e.msg, e.argsFull, e.resFull, detailStatus].join("\u0001");
    }).join("\n") + "|" + currentLang;
    if (nextSig === lastLogsSig && !force) return;
    lastLogsSig = nextSig;

    const nextEntries = rawEntries.map(function (raw) {
      const detailInfo = buildLogDetailsForEntry(raw.entry, raw.toolName, raw.argsFull, raw.resFull);
      const details = detailInfo.text;
      let detailsHtml = detailInfo.html;
      const hasInlineDetails = Boolean(detailsHtml) || Boolean(raw.entry && raw.entry.details);
      let detailLoading = false;
      let detailMissing = false;
      if (expandedLogs.has(raw.key) && raw.callId && !logDetailReady(raw.callId)) {
        // The slim polling row omits the heavy bodies: fetch them on demand.
        const cached = logDetailCache.get(raw.callId);
        if (cached && cached.status === "missing") {
          detailMissing = true;
        } else if (!cached || Date.now() - (cached.fetchedAt || 0) > DETAIL_RETRY_MS) {
          rememberLogDetail(raw.callId, { status: "loading", entry: null, fetchedAt: Date.now() });
          fetchLogDetails(raw.callId);
          detailLoading = true;
        } else {
          detailLoading = true;
        }
      }
      if (detailLoading) {
        // Lightweight placeholder while the full payload streams in; the
        // expanded row never collapses on the 2s poll.
        detailsHtml = '<div class="log-details-loading">' + escHtml(t("orchLoadingDetails")) + "</div>";
      } else if (detailMissing) {
        detailsHtml = '<div class="log-details-loading">' + escHtml(t("orchDetailsUnavailable")) + "</div>";
      }
      const head = (raw.ts ? ("[" + raw.ts + "] ") : "") + "[" + raw.lvl + "] " + raw.msg;
      const fullText = details ? (head + "\n" + details) : head;
      return {
        key: raw.key,
        callId: raw.callId,
        ts: raw.ts,
        lvl: raw.lvl,
        msg: raw.msg,
        details: details,
        detailsHtml: detailsHtml,
        hasInlineDetails: hasInlineDetails,
        hasDetailsHint: Boolean(raw.entry && raw.entry.has_details === true) && !logDetailReady(raw.callId),
        running: raw.running,
        fullText: fullText
      };
    });

    renderedLogEntries = nextEntries;

    const listEl = document.getElementById("logsList");
    if (!listEl) return;
    if (!nextEntries.length) {
      listEl.innerHTML = '<div class="empty-state">' + escHtml(t("emptyLogs")) + "</div>";
      return;
    }

    const atBottom = listEl.scrollHeight - listEl.scrollTop - listEl.clientHeight < 40;
    const prevScrollTop = listEl.scrollTop;
    const copyTitle = escHtml(t("copy"));
    listEl.innerHTML = nextEntries.map(function (item, idx) {
      const isExpanded = expandedLogs.has(item.key);
      const isCopied = copiedLogTimers.has(item.key);
      const hasDetails = Boolean(item.detailsHtml);
      const isExpandable = hasDetails || item.hasDetailsHint || (item.msg && item.msg.length > 85);
      const lvlHtml = item.lvl === "RUN"
        ? '<span class="log-lvl RUN"><span class="log-run-dot"></span>RUN</span>'
        : '<span class="log-lvl ' + escHtml(item.lvl) + '">[' + escHtml(item.lvl) + "]</span>";
      return (
        '<div class="log-line' + (isExpanded ? " expanded" : "") + (item.running ? " running" : "") + '" data-log-idx="' + idx + '" ' +
        'role="button" tabindex="0" aria-expanded="' + (isExpanded ? "true" : "false") + '" ' +
        'onclick="toggleLogRow(' + idx + ')" ' +
        'onkeydown="if(event.target===this&&(event.key===\'Enter\'||event.key===\' \')){event.preventDefault();toggleLogRow(' + idx + ');}">' +
          '<div class="log-row-main">' +
            '<span class="log-chevron' + (isExpandable ? "" : " empty") + '" aria-hidden="true">▸</span>' +
            (item.ts ? '<span class="log-ts">' + escHtml(item.ts) + "</span>" : "") +
            lvlHtml +
            '<span class="log-msg">' + escHtml(item.msg) + "</span>" +
            '<button type="button" class="log-copy-btn' + (isCopied ? " copied" : "") + '" ' +
            'title="' + copyTitle + '" aria-label="' + copyTitle + '" ' +
            'onclick="copyLogRow(event, ' + idx + ')">' + (isCopied ? "✓" : LOG_COPY_ICON_SVG) + "</button>" +
          "</div>" +
          (hasDetails ? '<div class="log-details log-details-rich" onclick="event.stopPropagation()">' + item.detailsHtml + "</div>" : "") +
        "</div>"
      );
    }).join("");
    if (atBottom) listEl.scrollTop = listEl.scrollHeight;
    else listEl.scrollTop = prevScrollTop;
  }

  function renderAllDashboard(force) {
    renderNode();
    renderOrchestrator();
    renderRuns();
    renderLogs(force);
    if (typeof window.renderToolsHub === "function") {
      const pubUrl = String(appState.publicUrl || appState.baseUrl || "");
      const tLabel = pubUrl.includes(".ts.net")
        ? "Tailscale Funnel"
        : pubUrl.includes(".opentunnel.xyz")
          ? "OpenTunnel"
          : (pubUrl.includes("trycloudflare.com") ? "Cloudflare" : "Localhost");
      window.renderToolsHub(appState.toolsHub, tLabel, false);
    }
  }

  window.__rhmToolsHubAction = async function (op, payload) {
    try {
      const res = await postControl(Object.assign({ action: "tools_hub", op: op }, payload || {}));
      if (op === "qr") {
        if (res && typeof window.openQrModalFor === "function") {
          window.openQrModalFor(res);
        }
        return;
      }
      await fetchState(true);
    } catch (e) {
      showToast(e && e.message ? e.message : String(e));
    }
  };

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
      appState.toolCallsToday = Number(
        data.tool_calls_today != null
          ? data.tool_calls_today
          : (data.tool_calls != null ? data.tool_calls : (data.usage_today || 0))
      );
      if (data.two_factor_enabled !== undefined) appState.twoFactorEnabled = Boolean(data.two_factor_enabled);
      if (data.no_auth !== undefined) appState.noAuth = Boolean(data.no_auth);
      if (typeof data.token === "string") appState.token = data.token;
      else if (data.token === null) appState.token = "";
      if (typeof data.mcp_endpoint === "string") appState.mcpEndpoint = data.mcp_endpoint;
      if (typeof data.client_config_json === "string") appState.clientConfigJson = data.client_config_json;
      if (typeof data.qr_svg === "string") appState.qrSvg = data.qr_svg;
      if (data.orchestrator) appState.orchestrator = data.orchestrator;
      if (Array.isArray(data.recent_runs)) appState.recentRuns = data.recent_runs;
      else if (Array.isArray(data.orchestrator_runs)) appState.recentRuns = data.orchestrator_runs;
      if (Array.isArray(data.recent_logs)) appState.recentLogs = data.recent_logs;
      else if (Array.isArray(data.logs)) appState.recentLogs = data.logs;
      renderAllDashboard(force);
      if (typeof window.renderUpdateBar === "function") window.renderUpdateBar(data);
      if (updateFastPollTimer) {
        clearTimeout(updateFastPollTimer);
        updateFastPollTimer = null;
      }
      if (data && data.update && (data.update.status === "downloading" || data.update.status === "verifying")) {
        updateFastPollTimer = setTimeout(function () {
          updateFastPollTimer = null;
          fetchState(false);
        }, 350);
      }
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
    if (updateFastPollTimer) {
      clearTimeout(updateFastPollTimer);
      updateFastPollTimer = null;
    }
  }

  window._rhmOnWebRestarting = function () {
    if (restartPollTimer) return;
    stopPolling();
    restartPollTimer = setInterval(async function () {
      try {
        const res = await fetch("/api/web/state", { cache: "no-store" });
        if (res.status === 401) {
          clearInterval(restartPollTimer);
          restartPollTimer = null;
          window.location.reload();
          return;
        }
        if (!res.ok) return;
        const data = await res.json();
        if (!data || !data.update || data.update.status !== "restarting") {
          clearInterval(restartPollTimer);
          restartPollTimer = null;
          window.location.reload();
        }
      } catch (_) {}
    }, 1500);
  };

  document.addEventListener("keydown", function (e) {
    if (e.key === "Escape") {
      closeQrModal();
      closeConnectModal();
      closeWorktreeDiffModal();
      closeCustomCliModal();
    }
  });

  // Boot
  ensureRunFilterButtons();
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
        assert!(html.contains("id=\"chkOrchEnforcement\""));
        assert!(!html.contains("id=\"selOrchEnforcement\""));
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
        for placeholder in [
            "__SHARED_CSS__",
            "__ORCHESTRATOR_HTML__",
            "__CUSTOM_CLI_MODAL_HTML__",
            "__LOGS_HTML__",
            "__MCP_CARD_HTML__",
            "__CONNECT_MODAL_HTML__",
            "__QR_MODAL_HTML__",
            "__THEME_MODAL_HTML__",
            "__UPDATE_BAR_HTML__",
            "__SHARED_UI_JS__",
        ] {
            assert!(
                !html.contains(placeholder),
                "leftover shared placeholder {placeholder}"
            );
        }
        assert!(html.contains("id=\"usageChip\""));
        assert!(html.contains("id=\"sessionsChip\""));
        assert!(html.contains("id=\"mcpCredentialsCard\""));
        assert!(html.contains("id=\"btnMcpEndpointHelp\""));
        assert!(html.contains("id=\"btnRegenerateToken\""));
        assert!(html.contains("id=\"qrModal\""));
        assert!(html.contains("function renderMcpCredentials"));
        assert!(html.contains("function openConnectModal"));
        for handler in [
            "onOrchEnabledChange",
            "onOrchEnforcementChange",
            "onScanHarnesses",
            "onClearFinishedRuns",
            "commitOrchMaxParallel",
            "copyLogs",
            "onClearLogs",
        ] {
            assert!(html.contains(handler), "missing shared handler {handler}");
        }
        assert!(html.contains("set = new Set(visible);"));
    }

    #[test]
    fn landing_upgrades_run_summary_pills_to_toggle_filter_buttons() {
        let upgraded = upgrade_run_filter_markup(format!(
            "{ACTIVE_FILTER_PILL_HTML}{COMPLETED_FILTER_PILL_HTML}"
        ));
        assert!(upgraded.contains(ACTIVE_FILTER_BUTTON_HTML));
        assert!(upgraded.contains(COMPLETED_FILTER_BUTTON_HTML));
        assert!(!upgraded.contains(ACTIVE_FILTER_PILL_HTML));
        assert!(!upgraded.contains(COMPLETED_FILTER_PILL_HTML));

        let html = render_web_app(&WebAppPageContext {
            server_name: "Workstation",
            version: "0.9.0",
            base_url: "https://work.ts.net/",
            lang: "en",
            authenticated: true,
            token_verified: true,
            two_factor_enabled: false,
            no_auth: false,
            auto_open_connect: false,
        });
        assert!(html.contains("id=\"orchActiveCountPill\""));
        assert!(html.contains("id=\"orchCompletedCountPill\""));
        assert!(html.contains("type=\"button\""));
        assert!(html.contains("aria-pressed=\"true\""));
        assert!(html.contains("onclick=\"toggleRunFilter('active')\""));
        assert!(html.contains("onclick=\"toggleRunFilter('completed')\""));
        assert!(html.contains("class=\"monitor-stat-pill run-filter-toggle is-on\""));
        assert!(!html.contains("<span id=\"orchActiveCountPill\""));
        assert!(!html.contains("<span id=\"orchCompletedCountPill\""));

        // The runtime fallback and the persisted filter state are embedded.
        assert!(html.contains("function ensureRunFilterButtons()"));
        assert!(html.contains("function toggleRunFilter(kind)"));
        assert!(html.contains("function showAllRunFilters()"));
        assert!(html.contains("RUN_FILTERS_STORAGE_KEY"));
        assert!(html.contains("localStorage.setItem(RUN_FILTERS_STORAGE_KEY"));
        assert!(html.contains("aria-pressed"));
        assert!(html.contains("run-filter-empty"));
    }

    #[test]
    fn landing_embeds_lazy_run_and_log_detail_fetching() {
        let html = render_web_app(&WebAppPageContext {
            server_name: "Workstation",
            version: "0.9.0",
            base_url: "https://work.ts.net/",
            lang: "en",
            authenticated: true,
            token_verified: true,
            two_factor_enabled: false,
            no_auth: false,
            auto_open_connect: false,
        });

        // Both on-demand endpoints are fetched with encoded ids and the
        // web-session credentials.
        assert!(html.contains("/api/web/runs/"));
        assert!(html.contains("/api/web/logs/"));
        assert!(html.contains("encodeURIComponent(rid)"));
        assert!(html.contains("encodeURIComponent(key)"));
        assert!(html.contains("credentials: \"same-origin\""));

        // Bounded oldest-evicted detail caches keep expanded content stable
        // across 2s polls while completed entries stay cached.
        assert!(html.contains("const RUN_DETAIL_CACHE_LIMIT = 64;"));
        assert!(html.contains("const LOG_DETAIL_CACHE_LIMIT = 64;"));
        assert!(html.contains("function rememberBoundedDetail("));
        assert!(html.contains("while (cache.size > limit)"));
        assert!(html.contains(
            "rememberBoundedDetail(runDetailCache, RUN_DETAIL_CACHE_LIMIT, rid, detail)"
        ));
        assert!(html.contains(
            "rememberBoundedDetail(logDetailCache, LOG_DETAIL_CACHE_LIMIT, String(callId), detail)"
        ));

        // Slim poll rows opt into on-demand details via the has_details hint
        // and show a lightweight loading placeholder while fetching.
        assert!(html.contains("has_details"));
        assert!(html.contains("log-details-loading"));
        assert!(html.contains("orchLoadingDetails"));
        assert!(html.contains("orchDetailsUnavailable"));

        // Still-running runs refresh their cached detail on a short TTL so
        // live output stays fresh while expanded.
        assert!(html.contains("function ensureRunDetail("));
        assert!(html.contains("DETAIL_RETRY_MS"));
        // The first render after expanding must see the loading entry, and
        // every detail-status transition must change the renderLogs signature.
        assert!(html.contains("return loadingEntry;"));
        assert!(html.contains("const detailStatus ="));
        // Logging out (including the 401 branches) drops cached details.
        assert!(html.contains("runDetailCache.clear();"));
        assert!(html.contains("logDetailCache.clear();"));
    }

    #[test]
    fn landing_embeds_human_readable_highlighted_action_formatters() {
        let html = render_web_app(&WebAppPageContext {
            server_name: "Workstation",
            version: "0.9.0",
            base_url: "https://work.ts.net/",
            lang: "en",
            authenticated: true,
            token_verified: true,
            two_factor_enabled: false,
            no_auth: false,
            auto_open_connect: false,
        });
        // Structured payload parsing + internal field hiding + safe fallback.
        assert!(html.contains("function parseStructuredValue("));
        assert!(html.contains("function stripInternalFields("));
        assert!(html.contains("key.charAt(0) === \"_\""));
        // Read viewer, write/line-numbered viewer, diff and shell renderers.
        assert!(html.contains("function renderReadDetails("));
        assert!(html.contains("function renderWriteDetails("));
        assert!(html.contains("function renderEditDetails("));
        assert!(html.contains("function renderBatchEditDetails("));
        assert!(html.contains("function renderShellDetails("));
        assert!(html.contains("function buildToolDetails("));
        assert!(html.contains("function parseLineNumberedText("));
        assert!(html.contains("function buildDiffRows("));
        assert!(html.contains("diff-del"));
        assert!(html.contains("diff-add"));
        assert!(html.contains("code-ln"));
        // Self-contained highlighter and language detection.
        assert!(html.contains("function highlightCode("));
        assert!(html.contains("function detectLanguage("));
        assert!(html.contains("HL_EXTENSIONS"));
        assert!(html.contains("\".rs\": \"rust\""));
        assert!(html.contains("\".json\": \"json\""));
        assert!(html.contains("\".ps1\": \"shell\""));
        assert!(html.contains("tok-kw"));
        assert!(html.contains("tok-str"));
        assert!(html.contains("tok-com"));
        assert!(html.contains("tok-num"));
        assert!(html.contains("tok-key"));
        assert!(html.contains("function prettyJsonHtml("));
        // Html is always escaped before token markup is inserted.
        assert!(html.contains("escHtml(src.slice(last, m.index))"));
        assert!(html.contains("escHtml(m[0])"));
        // Rich details are used by both run action rows and MCP log rows.
        assert!(html.contains("buildLogDetailsForEntry"));
        assert!(html.contains("detailsHtml"));
    }

    #[test]
    fn landing_guards_literal_newlines_caps_highlight_input_and_memoizes_details() {
        let html = render_web_app(&WebAppPageContext {
            server_name: "Workstation",
            version: "0.9.0",
            base_url: "https://work.ts.net/",
            lang: "en",
            authenticated: true,
            token_verified: true,
            two_factor_enabled: false,
            no_auth: false,
            auto_open_connect: false,
        });

        // Already-multiline payloads (JSON.parse output) must be returned
        // untouched so literal "\n" inside source strings survives. The guard
        // must run before any replacement.
        let unescape_start = html
            .find("function unescapeLiteralNewlines(value) {")
            .expect("unescapeLiteralNewlines must be embedded");
        let unescape_tail = &html[unescape_start..];
        let guard_at = unescape_tail
            .find("if (s.indexOf(\"\\n\") !== -1) return s;")
            .expect("unescapeLiteralNewlines must bail out on real newlines");
        let replace_at = unescape_tail
            .find(".replace(")
            .expect("unescapeLiteralNewlines must keep the fallback replacements");
        assert!(
            guard_at < replace_at,
            "real-newline guard must precede literal \\n replacement"
        );

        // Oversized inputs are escaped verbatim instead of entering the regex
        // tokenizer, keeping 2s polling responsive on minified bundles.
        let highlight_start = html
            .find("function highlightCode(code, lang) {")
            .expect("highlightCode must be embedded");
        let highlight_tail = &html[highlight_start..];
        let cap_at = highlight_tail
            .find("if (src.length > 32000) return escHtml(src);")
            .expect("highlightCode must cap oversized input");
        let tokenizer_at = highlight_tail
            .find("const spec = HL_SPECS")
            .expect("highlightCode must keep the tokenizer");
        assert!(
            cap_at < tokenizer_at,
            "size cap must run before regex tokenization"
        );

        // Unchanged log rows are detected from raw fields before any detail
        // rendering, and rendered details are memoized in a bounded Map.
        let logs_start = html
            .find("function renderLogs(force) {")
            .expect("renderLogs must accept a force flag");
        let logs_tail = &html[logs_start..];
        let sig_at = logs_tail
            .find("if (nextSig === lastLogsSig && !force) return;")
            .expect("renderLogs must early-return on an unchanged signature");
        let build_at = logs_tail
            .find("buildLogDetailsForEntry(")
            .expect("renderLogs must render rich details");
        assert!(
            sig_at < build_at,
            "signature check must happen before buildLogDetailsForEntry"
        );
        assert!(logs_tail.contains("e.argsFull, e.resFull"));
        assert!(html.contains("const TOOL_DETAIL_CACHE_LIMIT = 200;"));
        assert!(html.contains("const toolDetailCache = new Map();"));
        assert!(html.contains("function buildToolDetailsUncached("));
        assert!(html.contains("toolDetailCache.size > TOOL_DETAIL_CACHE_LIMIT"));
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
        assert!(html.contains("id=\"btnMcpEndpointHelp\""));
        assert!(html.contains("onclick=\"openConnectModal()\""));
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
