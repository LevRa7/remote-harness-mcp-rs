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
}
