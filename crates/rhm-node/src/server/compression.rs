//! HTTP gzip response compression middleware for buffered JSON and HTML payloads.

use std::io;

use axum::body::{to_bytes, Body, HttpBody};
use axum::extract::Request;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

const GZIP_MIN_BYTES: u64 = 128;
const GZIP_MAX_BYTES: u64 = 8 * 1024 * 1024;

/// Parse `Accept-Encoding` and return true when the caller accepts `gzip`
/// with a non-zero quality factor.
pub(super) fn accepts_gzip(headers: &HeaderMap) -> bool {
    let Some(raw) = headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    raw.split(',').any(|item| {
        let mut parts = item.split(';');
        let encoding = parts.next().map(str::trim).unwrap_or_default();
        if !encoding.eq_ignore_ascii_case("gzip") {
            return false;
        }
        for param in parts {
            let param = param.trim();
            if let Some(q_val) = param
                .strip_prefix("q=")
                .or_else(|| param.strip_prefix("Q="))
            {
                if let Ok(q) = q_val.trim().parse::<f32>() {
                    return q > 0.0;
                }
            }
        }
        true
    })
}

/// Only compress textual/JSON payloads; SSE (`text/event-stream`) and binary
/// formats must stay uncompressed so streaming frames flush immediately.
fn content_type_is_compressible(headers: &HeaderMap) -> bool {
    let Some(raw) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let mime = raw.split(';').next().map(str::trim).unwrap_or_default();
    if mime.eq_ignore_ascii_case("text/event-stream") {
        return false;
    }
    mime.eq_ignore_ascii_case("application/json")
        || mime.eq_ignore_ascii_case("text/html")
        || mime.eq_ignore_ascii_case("text/plain")
        || mime.eq_ignore_ascii_case("text/css")
        || mime.eq_ignore_ascii_case("application/javascript")
        || mime.eq_ignore_ascii_case("text/javascript")
        || mime.eq_ignore_ascii_case("image/svg+xml")
}

const GZIP_BLOCKING_THRESHOLD_BYTES: usize = 64 * 1024;

fn gzip_compress(input: &[u8]) -> io::Result<Vec<u8>> {
    use std::io::Write;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(input)?;
    encoder.finish()
}

fn append_vary_accept_encoding(headers: &mut HeaderMap) {
    let existing = headers
        .get(header::VARY)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    match existing {
        Some(current) => {
            let already_present = current
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case("accept-encoding"));
            if !already_present {
                if let Ok(merged) = HeaderValue::from_str(&format!("{current}, Accept-Encoding")) {
                    headers.insert(header::VARY, merged);
                }
            }
        }
        None => {
            headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        }
    }
}

/// Gzip-compress eligible buffered JSON/HTML responses when the client sends
/// `Accept-Encoding: gzip`, while leaving `text/event-stream` and streaming
/// share file downloads untouched.
pub(super) async fn compression_middleware(request: Request, next: Next) -> Response {
    if request.method() == Method::HEAD || !accepts_gzip(request.headers()) {
        return next.run(request).await;
    }

    let response = next.run(request).await;
    let status = response.status();
    if status.is_informational()
        || status == StatusCode::NO_CONTENT
        || status == StatusCode::NOT_MODIFIED
        || response.headers().contains_key(header::CONTENT_ENCODING)
        || !content_type_is_compressible(response.headers())
    {
        return response;
    }

    // Streaming bodies (`text/event-stream`, `/share/*` file streams) report
    // `exact() == None` and must never be buffered or compressed.
    let Some(exact_len) = response.body().size_hint().exact() else {
        return response;
    };
    if !(GZIP_MIN_BYTES..=GZIP_MAX_BYTES).contains(&exact_len) {
        return response;
    }

    let (mut parts, body) = response.into_parts();
    let Ok(raw) = to_bytes(body, GZIP_MAX_BYTES as usize).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let compressed_res = if raw.len() > GZIP_BLOCKING_THRESHOLD_BYTES {
        let raw_clone = raw.clone();
        match tokio::task::spawn_blocking(move || gzip_compress(&raw_clone)).await {
            Ok(res) => res,
            Err(_) => Err(io::Error::other("gzip task panicked")),
        }
    } else {
        gzip_compress(&raw)
    };
    match compressed_res {
        Ok(compressed) if compressed.len() < raw.len() => {
            parts.headers.remove(header::CONTENT_LENGTH);
            if let Ok(len_val) = HeaderValue::from_str(&compressed.len().to_string()) {
                parts.headers.insert(header::CONTENT_LENGTH, len_val);
            }
            parts
                .headers
                .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            append_vary_accept_encoding(&mut parts.headers);
            Response::from_parts(parts, Body::from(compressed))
        }
        _ => Response::from_parts(parts, Body::from(raw)),
    }
}
