//! Authentication, optional 2FA, web session cookies, rate limiting, and
//! strict origin/CORS enforcement.

use std::net::{IpAddr, SocketAddr};

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, Extensions, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

use super::{
    first_header_token, lock_public_url, AppState, WEB_SESSION_COOKIE_NAME,
    WEB_SESSION_MAX_AGE_SECS,
};

pub(super) fn is_public_request(method: &Method, path: &str) -> bool {
    if method == Method::GET && matches!(path, "/" | "/health") {
        return true;
    }
    matches!(*method, Method::GET | Method::HEAD) && path.starts_with("/share/")
}

pub(super) fn bearer_credential(value: &str) -> Option<&str> {
    let (scheme, credential) = value.trim().split_once(' ')?;
    let credential = credential.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !credential.is_empty()).then_some(credential)
}

/// Truthy values accepted for boolean environment flags (`1`/`true`/`yes`,
/// case-insensitive, surrounding whitespace ignored).
pub(super) fn env_flag_is_truthy(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes"
    )
}

/// Read `RHM_STRICT_HEADER_AUTH` (set by the CLI from `--strict-header-auth`).
pub(super) fn strict_header_auth_env_enabled() -> bool {
    std::env::var("RHM_STRICT_HEADER_AUTH")
        .ok()
        .is_some_and(|raw| env_flag_is_truthy(&raw))
}

/// Constant-time byte comparison for bearer/query tokens.
pub(super) fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left, right) in left.iter().zip(right) {
        difference |= *left ^ *right;
    }
    difference == 0
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                match (hex_value(bytes[index + 1]), hex_value(bytes[index + 2])) {
                    (Some(high), Some(low)) => {
                        decoded.push((high << 4) | low);
                        index += 3;
                    }
                    _ => {
                        decoded.push(bytes[index]);
                        index += 1;
                    }
                }
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn query_param(query: Option<&str>, key: &str) -> Option<String> {
    for pair in query?.split('&') {
        let (raw_key, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode(raw_key) == key {
            return Some(percent_decode(raw_value));
        }
    }
    None
}

pub(super) fn request_is_authorized(
    token: Option<&str>,
    no_auth: bool,
    headers: &HeaderMap,
    query: Option<&str>,
    strict_header_auth: bool,
) -> bool {
    if no_auth {
        return true;
    }
    // SEC: authentication is enabled but no token is configured. There is
    // nothing to verify against, so fail closed instead of silently allowing
    // the request through.
    let Some(expected) = token.filter(|token| !token.is_empty()) else {
        return false;
    };

    let header_token = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(bearer_credential);
    if header_token
        .is_some_and(|provided| constant_time_eq(provided.as_bytes(), expected.as_bytes()))
    {
        return true;
    }

    if !strict_header_auth
        && query_param(query, "token")
            .is_some_and(|provided| constant_time_eq(provided.as_bytes(), expected.as_bytes()))
    {
        return true;
    }

    false
}

/// Whether a request actually presents a bearer token or, when allowed, a
/// `?token=` query credential. Public endpoints still inspect these optional
/// credentials, so they must feed the same auth rate limiter as protected
/// routes.
pub(super) fn request_presents_token(
    headers: &HeaderMap,
    query: Option<&str>,
    strict_header_auth: bool,
) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(bearer_credential)
        .is_some()
        || (!strict_header_auth && query_param(query, "token").is_some())
}

fn is_web_api_route(path: &str) -> bool {
    path.starts_with("/api/web/")
}

pub(super) fn extract_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    for value in headers.get_all(header::COOKIE) {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        for part in raw.split(';') {
            let Some((k, v)) = part.trim().split_once('=') else {
                continue;
            };
            if k.trim() == name {
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    None
}

/// Decide whether the web session cookie must carry the `Secure` attribute.
///
/// The node terminates plain HTTP on loopback by default, but public tunnels
/// (Tailscale Funnel, Cloudflare Quick Tunnels) and HTTPS reverse proxies
/// front it with TLS. Trust the proxy's `x-forwarded-proto` hint or an
/// explicitly advertised `public_url` and only then mark the cookie `Secure`;
/// plain-HTTP localhost keeps working without it.
pub(super) fn https_session_active(
    state: &AppState,
    headers: &HeaderMap,
    peer_addr: Option<SocketAddr>,
) -> bool {
    let trust_forwarded = peer_addr.is_some_and(|addr| addr.ip().is_loopback())
        && (state.trust_tailscale_headers || state.trust_cf_headers);
    let forwarded_proto_https = trust_forwarded
        && headers
            .get("x-forwarded-proto")
            .and_then(|value| value.to_str().ok())
            .map(|value| {
                value
                    .split(',')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .eq_ignore_ascii_case("https")
            })
            .unwrap_or(false);
    if forwarded_proto_https {
        return true;
    }
    // An advertised https public URL only upgrades the cookie for proxied /
    // tunneled sessions. A browser talking to `http://127.0.0.1:<port>`
    // directly would drop a `Secure` cookie, so keep local plain-HTTP
    // sessions usable even when a tunnel URL is configured.
    let public_url_is_https = lock_public_url(&state.public_url)
        .as_deref()
        .is_some_and(|url| url.starts_with("https://"));
    public_url_is_https && !is_direct_loopback_request(headers)
}

pub(super) fn set_session_cookie_header(
    session_id: &str,
    secure: bool,
) -> Result<HeaderValue, header::InvalidHeaderValue> {
    let mut cookie = format!(
        "{WEB_SESSION_COOKIE_NAME}={session_id}; HttpOnly; SameSite=Strict; Path=/; Max-Age={WEB_SESSION_MAX_AGE_SECS}"
    );
    if secure {
        cookie.push_str("; Secure");
    }
    HeaderValue::from_str(&cookie)
}

pub(super) fn clear_session_cookie_header(secure: bool) -> HeaderValue {
    if secure {
        HeaderValue::from_static(
            "rhm_web_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0; Secure",
        )
    } else {
        HeaderValue::from_static("rhm_web_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0")
    }
}

pub(super) fn peer_addr_from_extensions(extensions: &Extensions) -> Option<SocketAddr> {
    extensions.get::<ConnectInfo<SocketAddr>>().map(|ci| ci.0)
}

pub(super) fn client_rate_limit_key(
    state: &AppState,
    headers: &HeaderMap,
    peer_addr: Option<SocketAddr>,
) -> String {
    // SEC-A3: proxy headers are only trustworthy when the request actually
    // arrived over the loopback interface from a local tunnel/reverse-proxy.
    // A direct remote peer must never be able to pick its own rate-limit
    // bucket (and bypass lockout) by spoofing these headers.
    let peer_is_loopback = peer_addr
        .map(|addr| addr.ip().is_loopback())
        .unwrap_or(false);
    if peer_is_loopback {
        // Tailscale Funnel connects from loopback and sets its own client-IP
        // header; prefer it so every external caller does not collapse into
        // the single `127.0.0.1` bucket.
        if state.trust_tailscale_headers {
            if let Some(ip) = first_header_token(headers, "x-rhm-client-ip") {
                return ip;
            }
        }
        if state.trust_cf_headers {
            if let Some(ip) = first_header_token(headers, "cf-connecting-ip") {
                return ip;
            }
        }
        if state.trust_tailscale_headers {
            if let Some(user) = first_header_token(headers, "tailscale-user-login") {
                return user;
            }
        }
    }
    if let Some(addr) = peer_addr {
        return addr.ip().to_string();
    }
    "direct".to_string()
}

fn unauthorized_bearer_response() -> Response {
    let mut response = (
        StatusCode::UNAUTHORIZED,
        Json(json!({
            "error": "unauthorized",
            "message": "missing or invalid bearer token",
        })),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
}

pub(super) fn rate_limited_response(retry_after_secs: u64, two_factor_required: bool) -> Response {
    let mut response = (
        StatusCode::TOO_MANY_REQUESTS,
        Json(json!({
            "ok": false,
            "error": "too many failed password attempts",
            "retry_after_secs": retry_after_secs,
            "two_factor_required": two_factor_required,
        })),
    )
        .into_response();
    if let Ok(val) = HeaderValue::from_str(&retry_after_secs.to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, val);
    }
    response
}

/// Check the shared auth rate limiter before verifying an optional token on a
/// public endpoint. Returns the bucket key so the caller can record the
/// verification outcome, or a ready-made 429 response when locked out.
#[allow(clippy::result_large_err)]
pub(super) fn begin_token_auth_attempt(
    state: &AppState,
    headers: &HeaderMap,
    peer_addr: Option<SocketAddr>,
) -> Result<String, Response> {
    let key = client_rate_limit_key(state, headers, peer_addr);
    match state.auth_rate_limiter.check(&key) {
        Ok(()) => Ok(key),
        Err(retry_after) => Err(rate_limited_response(
            retry_after,
            state.password_store.is_enabled(),
        )),
    }
}

/// Record an optional-token verification result against `key`. Returns a 429
/// response when the failure exhausts the rate limiter.
pub(super) fn record_token_auth_result(
    state: &AppState,
    key: &str,
    success: bool,
) -> Option<Response> {
    if success {
        state.auth_rate_limiter.record_success(key);
        return None;
    }
    state
        .auth_rate_limiter
        .record_failure(key)
        .err()
        .map(|retry_after| rate_limited_response(retry_after, state.password_store.is_enabled()))
}

pub(super) fn two_factor_required_response(message: Option<&str>) -> Response {
    let error = message.unwrap_or("2FA password required");
    let body = json!({
        "ok": false,
        "error": error,
        "two_factor_required": true,
        "token_verified": true,
    });
    let mut response = (StatusCode::UNAUTHORIZED, Json(body)).into_response();
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
}

#[allow(clippy::result_large_err)]
pub(super) async fn verify_token_and_optional_2fa(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    peer_addr: Option<SocketAddr>,
    enforce_2fa: bool,
) -> Result<(), Response> {
    if !enforce_2fa {
        if state.no_auth {
            return Ok(());
        }
        // SEC-A3: bearer guessing must be throttled even when there is no 2FA
        // password to verify. Without this branch an attacker could brute-force
        // the node token at full speed because only the 2FA path touched the
        // limiter.
        let rl_key = client_rate_limit_key(state, headers, peer_addr);
        if let Err(retry_after) = state.auth_rate_limiter.check(&rl_key) {
            return Err(rate_limited_response(retry_after, false));
        }
        return if request_is_authorized(
            state.token.as_deref(),
            state.no_auth,
            headers,
            query,
            state.strict_header_auth,
        ) {
            state.auth_rate_limiter.record_success(&rl_key);
            Ok(())
        } else {
            match state.auth_rate_limiter.record_failure(&rl_key) {
                Err(retry_after) => Err(rate_limited_response(retry_after, false)),
                Ok(()) => Err(unauthorized_bearer_response()),
            }
        };
    }

    // Enforce the auth rate limiter before touching the 2FA password store.
    // Otherwise an attacker could keep guessing 2FA codes without ever being
    // throttled (and successful/failed hashing would consume CPU unbounded).
    let rl_key = client_rate_limit_key(state, headers, peer_addr);
    if let Err(retry_after) = state.auth_rate_limiter.check(&rl_key) {
        return Err(rate_limited_response(retry_after, true));
    }

    let header_pass = headers
        .get("x-rhm-password")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .filter(|v| !v.is_empty());

    let mut combined_pass: Option<String> = None;
    let token_ok = if state.no_auth {
        true
    } else if let Some(expected) = state.token.as_deref().filter(|t| !t.is_empty()) {
        let mut matched = false;
        if let Some(provided) = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(bearer_credential)
        {
            if constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
                matched = true;
            } else if let Some((tok_part, pass_part)) = provided.split_once(':') {
                if constant_time_eq(tok_part.as_bytes(), expected.as_bytes()) {
                    matched = true;
                    if !pass_part.is_empty() {
                        combined_pass = Some(pass_part.to_string());
                    }
                }
            }
        }
        // Query-string authentication is disabled in strict header-only mode.
        if !matched && !state.strict_header_auth {
            if let Some(provided) = query_param(query, "token") {
                if constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
                    matched = true;
                } else if let Some((tok_part, pass_part)) = provided.split_once(':') {
                    if constant_time_eq(tok_part.as_bytes(), expected.as_bytes()) {
                        matched = true;
                        if !pass_part.is_empty() {
                            combined_pass = Some(pass_part.to_string());
                        }
                    }
                }
            }
        }
        matched
    } else {
        // Authentication is enabled but no token is configured: fail closed.
        false
    };

    if !token_ok {
        // A bad bearer credential still consumes a rate-limit slot even when
        // 2FA is enabled, so token guessing cannot bypass the lockout.
        return match state.auth_rate_limiter.record_failure(&rl_key) {
            Err(retry_after) => Err(rate_limited_response(retry_after, true)),
            Ok(()) => Err(unauthorized_bearer_response()),
        };
    }

    // `?pass=` is intentionally unsupported: the 2FA password must travel in
    // the `X-Rhm-Password` header or the `Authorization: Bearer <token>:<pass>`
    // combined credential so it never appears in URLs, logs, or referrers.
    let password = header_pass.or(combined_pass);
    let Some(password) = password.filter(|p| !p.is_empty()) else {
        return Err(two_factor_required_response(None));
    };

    let verified = state.verify_two_factor_password(&password).await;
    if verified {
        state.auth_rate_limiter.record_success(&rl_key);
        Ok(())
    } else if let Err(retry_after) = state.auth_rate_limiter.record_failure(&rl_key) {
        Err(rate_limited_response(retry_after, true))
    } else {
        Err(two_factor_required_response(Some("invalid 2FA password")))
    }
}

fn extract_endpoint_api_key(
    headers: &HeaderMap,
    query: Option<&str>,
    strict_header_auth: bool,
) -> Option<String> {
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(token) = auth
            .strip_prefix("Bearer ")
            .or_else(|| auth.strip_prefix("bearer "))
        {
            let t = token.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    if let Some(key) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        let t = key.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    }
    if !strict_header_auth {
        if let Some(q) = query {
            for pair in q.split('&') {
                if let Some((k, v)) = pair.split_once('=') {
                    if matches!(k, "token" | "api_key") && !v.trim().is_empty() {
                        return Some(v.trim().to_string());
                    }
                }
            }
        }
    }
    None
}

pub(super) async fn auth_middleware(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    if request.method() == Method::OPTIONS
        || is_public_request(request.method(), path)
        || is_web_api_route(path)
    {
        return next.run(request).await;
    }

    // Per-endpoint scoped API key for user-added local MCP servers (`/mcp/{slug}`).
    if let Some(slug) = path
        .strip_prefix("/mcp/")
        .filter(|s| !s.is_empty() && !s.contains('/'))
    {
        if let Some(candidate) = extract_endpoint_api_key(
            request.headers(),
            request.uri().query(),
            state.strict_header_auth,
        ) {
            if rhm_core::tools_hub::verify_mcp_api_key(slug, &candidate) {
                return next.run(request).await;
            }
        }
    }

    let peer_addr = peer_addr_from_extensions(request.extensions());
    let enforce_2fa = state.password_store.is_enabled()
        && (matches!(path, "/mcp" | "/sse" | "/messages") || path.starts_with("/mcp/"));
    match verify_token_and_optional_2fa(
        &state,
        request.headers(),
        request.uri().query(),
        peer_addr,
        enforce_2fa,
    )
    .await
    {
        Ok(()) => next.run(request).await,
        Err(response) => response,
    }
}

#[allow(clippy::result_large_err)]
pub(super) async fn authenticate_web_request(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    peer_addr: Option<SocketAddr>,
) -> Result<(), Response> {
    if extract_cookie(headers, WEB_SESSION_COOKIE_NAME)
        .is_some_and(|sid| state.web_sessions.validate(&sid))
    {
        return Ok(());
    }
    verify_token_and_optional_2fa(
        state,
        headers,
        query,
        peer_addr,
        state.password_store.is_enabled(),
    )
    .await
}

pub(super) fn is_direct_loopback_request(headers: &HeaderMap) -> bool {
    for forbidden in [
        "x-forwarded-for",
        "x-forwarded-host",
        "cf-connecting-ip",
        "tailscale-user-login",
        "x-rhm-client-ip",
        "forwarded",
    ] {
        if headers.contains_key(forbidden) {
            return false;
        }
    }
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
    else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    lower == "127.0.0.1"
        || lower.starts_with("127.0.0.1:")
        || lower == "localhost"
        || lower.starts_with("localhost:")
        || lower == "[::1]"
        || lower.starts_with("[::1]:")
}

// ---------------------------------------------------------------------------
// Strict origin enforcement (SEC-02)
// ---------------------------------------------------------------------------

/// Parse an `Origin` header value into its lowercase `(scheme, host,
/// effective_port)`. The effective port is normalized to the scheme default
/// (`80` for `http`, `443` for `https`) when the origin omits one, so
/// `https://example.com` and `https://example.com:443` compare equal.
/// Returns `None` for `null` origins, non-HTTP(S) schemes, or malformed input.
fn parse_web_origin(origin: &str) -> Option<(String, String, u16)> {
    let (scheme, rest) = origin.trim().split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let default_port = match scheme.as_str() {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    let rest = rest.split(['/', '?', '#']).next().unwrap_or("");
    let (host, explicit_port) = if let Some(bracketed) = rest.strip_prefix('[') {
        let (host, tail) = bracketed.split_once(']')?;
        let explicit_port = if tail.is_empty() {
            None
        } else {
            // Anything after `]` must be a valid `:port`; reject malformed
            // authorities instead of silently treating them as default-port.
            let digits = tail.strip_prefix(':')?;
            Some(digits.parse::<u16>().ok()?)
        };
        (host.to_ascii_lowercase(), explicit_port)
    } else {
        match rest.rsplit_once(':') {
            Some((host, digits))
                if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) =>
            {
                (host.to_ascii_lowercase(), Some(digits.parse::<u16>().ok()?))
            }
            Some(_) => return None,
            None => (rest.to_ascii_lowercase(), None),
        }
    };
    if host.is_empty() {
        return None;
    }
    Some((scheme, host, explicit_port.unwrap_or(default_port)))
}

/// Parse a `Host` header value into its lowercase host and optional port.
fn parse_host_header_value(host: &str) -> (String, Option<u16>) {
    let host = host.trim();
    if let Some(bracketed) = host.strip_prefix('[') {
        if let Some((v6, tail)) = bracketed.split_once(']') {
            let port = tail
                .strip_prefix(':')
                .and_then(|digits| digits.parse().ok());
            return (v6.to_ascii_lowercase(), port);
        }
    }
    match host.rsplit_once(':') {
        Some((name, digits))
            if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            (name.to_ascii_lowercase(), digits.parse().ok())
        }
        _ => (host.to_ascii_lowercase(), None),
    }
}

fn host_is_loopback(host: &str) -> bool {
    if host == "localhost" {
        return true;
    }
    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Strict origin gate replacing the previous blanket `CorsLayer::permissive()`.
///
/// CLI, TUI, curl and desktop MCP clients never send `Origin` and pass
/// through untouched. Browser-initiated requests carry `Origin` and are
/// allowed only in two cases:
///
/// 1. the origin exactly matches the advertised `public_url` (scheme, host
///    and effective port), or
/// 2. both the `Origin` host and the request `Host` are loopback aliases and
///    the effective port matches the port the browser actually targeted.
///
/// A plain `Origin == Host` match is deliberately not enough: DNS rebinding
/// (`evil.com` resolving to `127.0.0.1`) sends the same non-loopback host in
/// both headers and must be rejected. Cross-port loopback origins are also
/// rejected so a page served from `localhost:3000` cannot drive the node on
/// `127.0.0.1:18096`.
#[cfg(test)]
pub(super) fn origin_is_allowed(
    state: &AppState,
    origin: &str,
    host_header: Option<&str>,
    headers: &HeaderMap,
) -> bool {
    origin_is_allowed_with_peer(state, origin, host_header, headers, None)
}

pub(super) fn origin_is_allowed_with_peer(
    state: &AppState,
    origin: &str,
    host_header: Option<&str>,
    headers: &HeaderMap,
    peer_addr: Option<SocketAddr>,
) -> bool {
    let Some((origin_scheme, origin_host, origin_port)) = parse_web_origin(origin) else {
        return false;
    };

    // (a) Advertised public URL (Tailscale Funnel / Cloudflare Quick Tunnel):
    // scheme, host and effective port must all match exactly.
    if let Some(public_url) = lock_public_url(&state.public_url).clone() {
        if let Some((public_scheme, public_host, public_port)) =
            parse_web_origin(public_url.trim_end_matches('/'))
        {
            if origin_scheme == public_scheme
                && origin_host == public_host
                && origin_port == public_port
            {
                return true;
            }
        }
    }

    // (b) Loopback aliases are interchangeable, but only on the same port and
    // only over the scheme the current session actually uses.
    let Some(host_raw) = host_header else {
        return false;
    };
    let (host, host_port) = parse_host_header_value(host_raw);
    if !host_is_loopback(&host) || !host_is_loopback(&origin_host) {
        return false;
    }

    let expected_scheme = if https_session_active(state, headers, peer_addr) {
        "https"
    } else {
        "http"
    };
    if origin_scheme != expected_scheme {
        return false;
    }

    let bound_port = state.bound_port.load(std::sync::atomic::Ordering::Relaxed);
    let expected_port = host_port.unwrap_or_else(|| {
        if bound_port == 0 {
            if expected_scheme == "https" {
                443
            } else {
                80
            }
        } else {
            bound_port
        }
    });
    origin_port == expected_port
}

fn origin_forbidden_response() -> Response {
    (
        StatusCode::FORBIDDEN,
        [(header::CACHE_CONTROL, "no-store")],
        "forbidden: cross-origin requests are not allowed\n",
    )
        .into_response()
}

/// Answer an allowed CORS preflight without invoking any handler.
fn origin_preflight_response(origin: &str, requested_headers: Option<&str>) -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(origin) {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
    }
    headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, DELETE, OPTIONS"),
    );
    let allow_headers = requested_headers
        .and_then(|raw| HeaderValue::from_str(raw.trim()).ok())
        .unwrap_or_else(|| {
            HeaderValue::from_static(
                "Authorization, Content-Type, Mcp-Session-Id, X-Rhm-Password, X-Requested-With",
            )
        });
    headers.insert(header::ACCESS_CONTROL_ALLOW_HEADERS, allow_headers);
    headers.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("600"),
    );
    response
}

/// Outermost router middleware: reject cross-origin browser requests before
/// they reach auth or any handler, echo a scoped CORS allow for same-origin
/// ones, and pass origin-less (non-browser) requests straight through.
pub(super) async fn origin_gate_middleware(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let origin = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let Some(origin) = origin else {
        // No `Origin` header: CLI, TUI, curl, desktop MCP clients, tests.
        return next.run(request).await;
    };

    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim().to_string());
    let peer_addr = peer_addr_from_extensions(request.extensions());
    if !origin_is_allowed_with_peer(
        &state,
        &origin,
        host.as_deref(),
        request.headers(),
        peer_addr,
    ) {
        return origin_forbidden_response();
    }

    if request.method() == Method::OPTIONS {
        let requested = request
            .headers()
            .get(header::ACCESS_CONTROL_REQUEST_HEADERS)
            .and_then(|value| value.to_str().ok());
        return origin_preflight_response(&origin, requested);
    }

    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    if let Ok(value) = HeaderValue::from_str(&origin) {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_is_authorized_fails_closed_without_a_configured_token() {
        let headers = HeaderMap::new();
        assert!(!request_is_authorized(None, false, &headers, None, false));
        assert!(!request_is_authorized(
            Some(""),
            false,
            &headers,
            None,
            false
        ));
        // Explicit no-auth mode remains open.
        assert!(request_is_authorized(None, true, &headers, None, false));
    }

    #[test]
    fn request_presents_token_detects_bearer_and_allowed_query_credentials() {
        let headers = HeaderMap::new();
        assert!(!request_presents_token(&headers, None, false));

        let mut bearer = HeaderMap::new();
        bearer.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer node-token"),
        );
        assert!(request_presents_token(&bearer, None, false));

        assert!(request_presents_token(
            &HeaderMap::new(),
            Some("token=node-token"),
            false
        ));
        // Strict header-only mode ignores the query credential entirely.
        assert!(!request_presents_token(
            &HeaderMap::new(),
            Some("token=node-token"),
            true
        ));
    }
}
