//! Native screen capture and media reading.
//!
//! This is the Rust counterpart of the v0.7.6 reference media layer, narrowed to
//! the two tools the node exposes here:
//!
//! * [`screen_capture`] grabs the primary screen through Win32 GDI on Windows or
//!   through pure-Rust X11 on Linux, optionally downscales it and writes a PNG or
//!   JPEG. No shell process and no external screen-grab utility is involved.
//! * [`read_media`] turns one file into the MCP content blocks a client can show:
//!   an `image` block (base64 + `mimeType`) for PNG/JPEG, a `text` block with
//!   offset pagination for UTF-8 text, and an honest metadata-only text block for
//!   anything binary. Raw binary bytes are never decoded as text.
//!
//! Every response is bounded: 30 MiB per file, 24,000 characters of text per
//! call, 1280 px on the long side of an image by default, and 2.6 M base64
//! characters in one answer.

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat};
use serde_json::{json, Value};

use crate::policy::NodePolicy;
use crate::protocol::ToolDefinition;

/// A file read whole before it is inspected; the cap protects both the node's
/// memory and the client's context. Matches v0.7.6 `DEFAULT_MAX_BYTES`.
pub const DEFAULT_MAX_BYTES: u64 = 30 * 1024 * 1024;

/// Characters of text returned in one `read_media` call.
pub const DEFAULT_MAX_CHARS: usize = 24_000;

/// Longest side of a downscaled image, in pixels.
pub const DEFAULT_MAX_SIDE: u32 = 1280;

/// Base64 characters of media in one response (~2 MiB of text).
pub const DEFAULT_MAX_TOTAL_B64: usize = 2_600_000;

/// An encoded image larger than this is worth re-encoding when possible.
pub const DEFAULT_MAX_IMAGE_BYTES: usize = 700 * 1024;

const DEFAULT_JPEG_QUALITY: u8 = 75;
const READ_MEDIA_JPEG_QUALITY: u8 = 85;
const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const JPEG_SIGNATURE: &[u8; 3] = b"\xff\xd8\xff";
const MAX_IMAGE_SIDE: u32 = 16_384;

/// Decoding limits for caller-supplied images. Untrusted headers can declare
/// enormous dimensions, so cap both each axis and the total decoder allocation
/// to stop decompression-bomb OOMs before any pixel buffer is reserved.
const MAX_DECODE_SIDE: u32 = 32_768;
const MAX_DECODE_ALLOC: u64 = 256 * 1024 * 1024;

fn image_decode_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DECODE_SIDE);
    limits.max_image_height = Some(MAX_DECODE_SIDE);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    limits
}

fn decode_image_with_limits(data: &[u8], mime: &str) -> Result<DynamicImage, image::ImageError> {
    let format = if mime == "image/jpeg" {
        ImageFormat::Jpeg
    } else {
        ImageFormat::Png
    };
    let mut reader = image::ImageReader::with_format(Cursor::new(data), format);
    reader.limits(image_decode_limits());
    reader.decode()
}

/// MCP definitions for `screen_capture` and `read_media`.
pub fn media_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            name: "screen_capture",
            description: "Capture the primary screen and save it as a PNG or JPEG image.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "format": {
                        "type": "string",
                        "enum": ["png", "jpeg"],
                        "default": "png",
                        "description": "Output image format (default png)."
                    },
                    "max_side": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Longest output side in pixels (default 1280 for JPEG, no resize for PNG)."
                    },
                    "quality": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 100,
                        "default": 75,
                        "description": "JPEG quality from 1 to 100 (default 75)."
                    },
                    "path": {
                        "type": "string",
                        "description": "Destination path; a timestamped temp file is used when omitted."
                    },
                    "window": {
                        "type": "string",
                        "description": "Optional target window title substring, numeric HWND, or 'pid:<id>' for background PrintWindow capture."
                    },
                    "pid": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional target process ID for background PrintWindow capture."
                    }
                },
                "required": [],
                "additionalProperties": false
            }),
        },
        ToolDefinition {
            name: "read_media",
            description:
                "Read an image or text file as MCP content blocks with size and length budgets.",
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "File to read."
                    },
                    "max_side": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_IMAGE_SIDE,
                        "default": DEFAULT_MAX_SIDE,
                        "description": "Longest image side after downscaling (default 1280)."
                    },
                    "max_chars": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": DEFAULT_MAX_CHARS,
                        "default": DEFAULT_MAX_CHARS,
                        "description": "Maximum text characters returned in this call (default and cap 24000)."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 0,
                        "default": 0,
                        "description": "Character offset for text pagination (default 0)."
                    },
                    "encoding": {
                        "type": "string",
                        "description": "Optional text encoding hint (utf-8, utf-16, utf-16le, utf-16be, latin-1)."
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }),
        },
    ]
}

/// Whether this process can reasonably expect a readable graphical display.
///
/// v0.7.6 logic: Windows and macOS answer true, Android/Termux answers false, and
/// Linux requires `DISPLAY` or `WAYLAND_DISPLAY`. WSL2 additionally requires an
/// X display because the native capture path talks to an X server.
#[allow(clippy::let_and_return)]
pub fn has_graphical_display() -> bool {
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    let available = true;

    #[cfg(target_os = "android")]
    let available = crate::device_bridge::is_registered();

    #[cfg(target_os = "linux")]
    let available = linux_graphical_display();

    #[cfg(not(any(
        target_os = "windows",
        target_os = "macos",
        target_os = "android",
        target_os = "linux"
    )))]
    let available = false;

    available
}

#[cfg(target_os = "linux")]
fn linux_graphical_display() -> bool {
    if is_android_runtime() {
        return false;
    }
    if is_wsl() && !env_nonempty("DISPLAY") {
        return false;
    }
    env_nonempty("DISPLAY") || env_nonempty("WAYLAND_DISPLAY")
}

#[cfg(target_os = "linux")]
fn env_nonempty(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| !value.is_empty())
}

#[cfg(target_os = "linux")]
fn is_wsl() -> bool {
    env_nonempty("WSL_DISTRO_NAME")
        || env_nonempty("WSL_INTEROP")
        || fs::read_to_string("/proc/version")
            .map(|version| version.to_ascii_lowercase().contains("microsoft"))
            .unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn is_android_runtime() -> bool {
    env_nonempty("TERMUX_VERSION")
        || std::env::var_os("PREFIX")
            .map(|prefix| prefix.to_string_lossy().contains("com.termux"))
            .unwrap_or(false)
        || Path::new("/data/data/com.termux/files/usr").is_dir()
}

/// Capture the primary screen directly into an in-memory `DynamicImage` (no disk I/O).
#[allow(dead_code)]
pub(crate) fn capture_primary_screen_image() -> Result<DynamicImage, String> {
    if !has_graphical_display() {
        return Err("no graphical display available for screen capture".to_string());
    }
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    {
        capture_primary_screen()
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        Err("screen capture is not implemented on this platform".to_string())
    }
}

/// Fast physical-pixel region capture (supports negative multi-monitor coordinates on Windows).
#[allow(dead_code)]
pub(crate) fn capture_region_image(
    x: i32,
    y: i32,
    width: u32,
    height: u32,
) -> Result<DynamicImage, String> {
    if width == 0 || height == 0 {
        return Err("capture_region_image requires positive width and height".to_string());
    }
    if !has_graphical_display() {
        return Err("no graphical display available for screen capture".to_string());
    }
    #[cfg(windows)]
    {
        capture_region_windows(x, y, width, height)
    }
    #[cfg(not(windows))]
    {
        let full = capture_primary_screen_image()?;
        let fw = full.width();
        let fh = full.height();
        let cx = x.max(0) as u32;
        let cy = y.max(0) as u32;
        let cw = width.min(fw.saturating_sub(cx)).max(1);
        let ch = height.min(fh.saturating_sub(cy)).max(1);
        Ok(full.crop_imm(
            cx.min(fw.saturating_sub(1)),
            cy.min(fh.saturating_sub(1)),
            cw,
            ch,
        ))
    }
}

/// `screen_capture` MCP tool implementation.
pub fn screen_capture(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    let started = Instant::now();
    let request = parse_capture_request(args)?;

    #[cfg(target_os = "android")]
    {
        screen_capture_via_device_bridge(policy, &request, started)
    }

    #[cfg(not(target_os = "android"))]
    {
        let target = match &request.path {
            Some(raw) => match policy.resolve_path_checked(raw) {
                Ok(target) => target,
                Err(error) => return Ok(error_answer(error, started)),
            },
            None => match default_capture_path(policy, request.format) {
                Ok(target) => target,
                Err(error) => return Ok(error_answer(error, started)),
            },
        };
        if let Err(error) = policy.check_write(&target, request.path.as_deref()) {
            return Ok(error_answer(error, started));
        }

        if !has_graphical_display() {
            return Ok(unavailable_answer(
                "no graphical display: screen capture needs a desktop session \
                 (Linux requires DISPLAY or WAYLAND_DISPLAY)",
                started,
            ));
        }

        #[cfg(windows)]
        let captured = if request.window.is_some() || request.pid.is_some() {
            let query = request.window.as_deref().unwrap_or("");
            match crate::background_input::capture_window_image_with_pid(query, request.pid) {
                Ok(win_res) => Ok((
                    win_res.image,
                    Some(json!({
                        "capture_mode": "print_window",
                        "window": {
                            "hwnd": win_res.hwnd,
                            "title": win_res.title,
                            "width": win_res.width,
                            "height": win_res.height,
                            "backend": win_res.backend,
                        }
                    })),
                )),
                Err(err) => Err(err),
            }
        } else {
            capture_primary_screen().map(|img| (img, None))
        };
        #[cfg(target_os = "linux")]
        let captured: Result<(DynamicImage, Option<Value>), String> =
            if request.window.is_some() || request.pid.is_some() {
                Err("window/pid capture is currently supported on Windows".to_string())
            } else {
                capture_primary_screen().map(|img| (img, None))
            };
        #[cfg(target_os = "macos")]
        let captured: Result<(DynamicImage, Option<Value>), String> =
            if request.window.is_some() || request.pid.is_some() {
                Err("window/pid capture is currently supported on Windows".to_string())
            } else {
                capture_primary_screen().map(|img| (img, None))
            };
        #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
        let captured: Result<(DynamicImage, Option<Value>), String> =
            Err("screen capture is not implemented on this platform".to_string());

        let (source, window_meta) = match captured {
            Ok(pair) => pair,
            Err(reason) => return Ok(unavailable_answer(reason, started)),
        };

        let source_width = source.width();
        let source_height = source.height();
        if source_width == 0 || source_height == 0 {
            return Ok(unavailable_answer(
                "the captured screen has zero pixels",
                started,
            ));
        }

        let (target_width, target_height) =
            fit_within(source_width, source_height, request.max_side);
        let output = if target_width == source_width && target_height == source_height {
            source
        } else {
            source.resize_exact(target_width, target_height, FilterType::Triangle)
        };

        let encoded = match request.format {
            "jpeg" => encode_jpeg(&output, request.quality),
            _ => encode_png(&output),
        };
        let encoded = match encoded {
            Ok(data) => data,
            Err(error) => return Ok(error_answer(error, started)),
        };

        if let Some(parent) = target
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            if let Err(error) = fs::create_dir_all(parent) {
                return Ok(error_answer(
                    format!(
                        "cannot create the screenshot directory {}: {error}",
                        parent.display()
                    ),
                    started,
                ));
            }
        }
        if let Err(error) = fs::write(&target, &encoded) {
            return Ok(error_answer(
                format!(
                    "cannot save the screenshot to {}: {error}",
                    target.display()
                ),
                started,
            ));
        }

        let mime = if request.format == "jpeg" {
            "image/jpeg"
        } else {
            "image/png"
        };
        let mut result = json!({
            "ok": true,
            "path": target.to_string_lossy(),
            "format": request.format,
            "mime": mime,
            "width": output.width(),
            "height": output.height(),
            "bytes": encoded.len(),
            "elapsed_ms": elapsed_ms(started),
        });
        if let (Some(meta), Some(obj)) = (window_meta, result.as_object_mut()) {
            if let Some(meta_obj) = meta.as_object() {
                for (k, v) in meta_obj {
                    obj.insert(k.clone(), v.clone());
                }
            }
        }
        Ok(result)
    }
}

#[cfg(any(target_os = "android", test))]
fn screen_capture_via_device_bridge(
    policy: &NodePolicy,
    request: &CaptureRequest,
    started: Instant,
) -> Result<Value, String> {
    let target_path_str = match &request.path {
        Some(raw) => {
            let resolved = match policy.resolve_path_checked(raw) {
                Ok(resolved) => resolved,
                Err(error) => return Ok(error_answer(error, started)),
            };
            if let Err(error) = policy.check_write(&resolved, Some(raw)) {
                return Ok(error_answer(error, started));
            }
            resolved.to_string_lossy().into_owned()
        }
        None => {
            if policy.read_only {
                return Ok(error_answer("server is in read-only mode", started));
            }
            String::new()
        }
    };

    if !crate::device_bridge::is_registered() {
        return Ok(unavailable_answer(
            "no graphical display: native device bridge is not registered",
            started,
        ));
    }

    let bridge_args = json!({
        "action": "screen_capture",
        "path": target_path_str,
        "format": request.format,
        "quality": request.quality,
        "max_side": request.max_side,
    });

    let mut response = match crate::device_bridge::dispatch_device_tool(
        policy.read_only,
        "device_capture",
        &bridge_args,
    ) {
        Some(Ok(value)) => value,
        Some(Err(error)) => return Ok(error_answer(error, started)),
        None => {
            return Ok(unavailable_answer(
                "device_capture bridge tool is unavailable",
                started,
            ));
        }
    };

    if !target_path_str.is_empty() {
        if let Some(returned_path) = response
            .get("path")
            .and_then(Value::as_str)
            .map(str::to_string)
        {
            let src = PathBuf::from(&returned_path);
            let dst = PathBuf::from(&target_path_str);
            let src_canon = crate::policy::canonicalize_lossy(&src);
            let dst_canon = crate::policy::canonicalize_lossy(&dst);
            if src_canon != dst_canon
                && src.is_file()
                && policy.check_write(&dst, Some(&target_path_str)).is_ok()
            {
                if let Some(parent) = dst.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let moved = fs::rename(&src, &dst).is_ok() || {
                    let tmp = dst.with_extension(format!("rhm-tmp-{}", std::process::id()));
                    if fs::copy(&src, &tmp).is_ok() && fs::rename(&tmp, &dst).is_ok() {
                        let _ = fs::remove_file(&src);
                        true
                    } else {
                        let _ = fs::remove_file(&tmp);
                        false
                    }
                };
                if moved {
                    if let Some(obj) = response.as_object_mut() {
                        obj.insert("path".to_string(), json!(target_path_str));
                    }
                }
            }
        }
    }

    if let Some(obj) = response.as_object_mut() {
        obj.entry("elapsed_ms".to_string())
            .or_insert_with(|| json!(elapsed_ms(started)));
    }
    Ok(response)
}

struct CaptureRequest {
    format: &'static str,
    max_side: u32,
    quality: u8,
    path: Option<String>,
    window: Option<String>,
    pid: Option<u32>,
}

fn parse_capture_request(args: &Value) -> Result<CaptureRequest, String> {
    validate_args_object(args)?;

    let raw_format = optional_string(args, "format")?;
    let normalized_format = raw_format.as_deref().map(str::to_ascii_lowercase);
    let format = match normalized_format.as_deref() {
        None | Some("png") => "png",
        Some("jpeg") | Some("jpg") => "jpeg",
        Some(other) => {
            return Err(format!("format must be 'png' or 'jpeg' (got {other:?})"));
        }
    };

    let max_side = match optional_u64(args, "max_side")? {
        None => {
            if format == "jpeg" {
                DEFAULT_MAX_SIDE
            } else {
                0
            }
        }
        Some(value) => u32::try_from(value).map_err(|_| "max_side is too large".to_string())?,
    };

    let quality = match optional_u64(args, "quality")? {
        None => DEFAULT_JPEG_QUALITY,
        Some(value) => {
            if !(1..=100).contains(&value) {
                return Err("quality must be an integer from 1 to 100".to_string());
            }
            value as u8
        }
    };

    let pid = match optional_u64(args, "pid")? {
        None => None,
        Some(0) => return Err("pid must be a positive integer".to_string()),
        Some(value) => Some(u32::try_from(value).map_err(|_| "pid is too large".to_string())?),
    };

    Ok(CaptureRequest {
        format,
        max_side,
        quality,
        path: optional_string(args, "path")?,
        window: optional_string(args, "window")?,
        pid,
    })
}

fn unavailable_answer(reason: impl Into<String>, started: Instant) -> Value {
    json!({
        "available": false,
        "reason": reason.into(),
        "elapsed_ms": elapsed_ms(started),
    })
}

fn error_answer(message: impl Into<String>, started: Instant) -> Value {
    json!({
        "error": message.into(),
        "elapsed_ms": elapsed_ms(started),
    })
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(not(target_os = "android"))]
fn default_capture_path(policy: &NodePolicy, format: &str) -> Result<PathBuf, String> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let extension = if format == "jpeg" { "jpg" } else { "png" };
    let file_name = format!("screen-{stamp}-{}.{extension}", std::process::id());

    let temp = std::env::temp_dir().join(&file_name);
    let temp_error = match policy.check_write(&temp, None) {
        Ok(()) => return Ok(temp),
        Err(error) => error,
    };

    // Sandbox/write-root configurations often leave the OS temp directory
    // outside the allowed roots. Fall back to the workspace rather than failing
    // the capture outright; read-only mode still fails through both checks.
    let fallback = policy.workspace.join(file_name);
    match policy.check_write(&fallback, None) {
        Ok(()) => Ok(fallback),
        Err(_) => Err(temp_error),
    }
}

fn fit_within(width: u32, height: u32, max_side: u32) -> (u32, u32) {
    let longest = width.max(height);
    if max_side == 0 || longest <= max_side {
        return (width, height);
    }
    let ratio = f64::from(max_side) / f64::from(longest);
    let scaled_width = ((f64::from(width) * ratio).round() as u32).max(1);
    let scaled_height = ((f64::from(height) * ratio).round() as u32).max(1);
    (scaled_width, scaled_height)
}

fn encode_png(image: &DynamicImage) -> Result<Vec<u8>, String> {
    let mut cursor = Cursor::new(Vec::new());
    image
        .write_to(&mut cursor, ImageFormat::Png)
        .map_err(|error| format!("PNG encoding failed: {error}"))?;
    Ok(cursor.into_inner())
}

fn encode_jpeg(image: &DynamicImage, quality: u8) -> Result<Vec<u8>, String> {
    let rgb = image.to_rgb8();
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut encoder = JpegEncoder::new_with_quality(&mut cursor, quality);
        encoder
            .encode_image(&rgb)
            .map_err(|error| format!("JPEG encoding failed: {error}"))?;
    }
    Ok(cursor.into_inner())
}

fn encode_for_mime(image: &DynamicImage, mime: &str) -> Result<Vec<u8>, String> {
    if mime == "image/jpeg" {
        encode_jpeg(image, READ_MEDIA_JPEG_QUALITY)
    } else {
        encode_png(image)
    }
}

/// `read_media` MCP tool implementation.
pub fn read_media(policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    validate_args_object(args)?;

    let raw_path = required_string(args, "path")?;
    let offset = match optional_u64(args, "offset")? {
        None => 0usize,
        Some(value) => usize::try_from(value).map_err(|_| "offset is too large".to_string())?,
    };
    let max_chars = match optional_u64(args, "max_chars")? {
        None | Some(0) => DEFAULT_MAX_CHARS,
        Some(value) => value.min(DEFAULT_MAX_CHARS as u64) as usize,
    };
    let max_side = match optional_u64(args, "max_side")? {
        None | Some(0) => DEFAULT_MAX_SIDE,
        Some(value) => {
            let side = u32::try_from(value).map_err(|_| "max_side is too large".to_string())?;
            side.min(MAX_IMAGE_SIDE)
        }
    };
    let encoding = optional_string(args, "encoding")?.unwrap_or_default();

    let target = policy.resolve_path_checked(&raw_path)?;
    let metadata = fs::metadata(&target).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            format!("file not found: {} (nothing to read)", target.display())
        } else {
            format!("cannot stat {}: {error}", target.display())
        }
    })?;
    if metadata.is_dir() {
        return Err(format!(
            "{} is a directory: use list_dir (or glob_find) instead",
            target.display()
        ));
    }

    let size = metadata.len();
    if size > DEFAULT_MAX_BYTES {
        return Err(format!(
            "{} is above the {} cap for read_media. Do not retry a larger read: \
             use a smaller file or the dedicated sharing tool instead.",
            target.display(),
            human_bytes(DEFAULT_MAX_BYTES)
        ));
    }
    if size == 0 {
        return Err(format!(
            "{} is empty (0 bytes): there is nothing to send",
            target.display()
        ));
    }

    let data =
        fs::read(&target).map_err(|error| format!("cannot read {}: {error}", target.display()))?;
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| target.display().to_string());

    if let Some(mime) = sniff_image_mime(&data, &target) {
        return read_media_image(&target, &name, &data, mime, size, max_side);
    }

    let text_like = is_text_extension(&target) || looks_text(&data) || !encoding.trim().is_empty();
    if text_like {
        let guessed = mime_for_path(&target);
        let mime = if guessed == "application/octet-stream" {
            "text/plain"
        } else {
            guessed
        };
        return Ok(read_media_text(
            &target, &name, &data, mime, offset, max_chars, &encoding,
        ));
    }

    Ok(read_media_binary(
        &target,
        &name,
        &data,
        mime_for_path(&target),
        size,
    ))
}

fn read_media_text(
    target: &Path,
    name: &str,
    data: &[u8],
    mime: &str,
    offset: usize,
    max_chars: usize,
    preferred_encoding: &str,
) -> Value {
    let size = data.len() as u64;
    let (decoded, used_encoding, notes) = decode_text(data, preferred_encoding);
    let text = sanitize_text(&decoded);
    let total_chars = text.chars().count();
    let start = offset.min(total_chars);
    let chunk: String = text.chars().skip(start).take(max_chars).collect();
    let consumed = chunk.chars().count();
    let end = start + consumed;
    let truncated = end < total_chars;
    let next_cursor = if truncated { Some(end) } else { None };
    let lines = text.matches('\n').count() + 1;

    let warnings = notes;
    let mut extra = vec![format!(
        "text: {total_chars} characters, {lines} lines, encoding {used_encoding}"
    )];
    if let Some(cursor) = next_cursor {
        extra.push(format!(
            "showing characters {start}-{end} of {total_chars}: call read_media again with \
             offset={cursor} (cursor={cursor}) for the next page"
        ));
    }
    if !warnings.is_empty() {
        extra.extend(warnings.iter().cloned());
    }

    let header = media_header(target, name, mime, size, &extra);
    let block_text = format!("{header}\n{}\n{chunk}", "-".repeat(60));
    let meta = json!({
        "mime": mime,
        "kind": "text",
        "bytes": size,
        "encoding": used_encoding,
        "characters": total_chars,
        "lines": lines,
    });

    json!({
        "ok": true,
        "path": target.to_string_lossy(),
        "name": name,
        "mime": mime,
        "kind": "text",
        "bytes": size,
        "content": [{ "type": "text", "text": block_text }],
        "meta": meta,
        "warnings": warnings,
        "truncated": truncated,
        "next_cursor": next_cursor,
        "budget": { "limit": DEFAULT_MAX_TOTAL_B64, "used": 0 },
    })
}

fn read_media_image(
    target: &Path,
    name: &str,
    data: &[u8],
    mime: &'static str,
    size: u64,
    max_side: u32,
) -> Result<Value, String> {
    let image = match decode_image_with_limits(data, mime) {
        Ok(image) => image,
        Err(error) => {
            let warning = format!("this image cannot be decoded here: {error}");
            let header = media_header(
                target,
                name,
                mime,
                size,
                &[
                    format!("image: {mime}, {}", human_bytes(size)),
                    warning.clone(),
                ],
            );
            return Ok(json!({
                "ok": true,
                "path": target.to_string_lossy(),
                "name": name,
                "mime": mime,
                "kind": "image",
                "bytes": size,
                "content": [{ "type": "text", "text": header }],
                "meta": {
                    "mime": mime,
                    "kind": "image",
                    "bytes": size,
                    "sent": false,
                    "image": {
                        "source_bytes": data.len(),
                        "action": "undecodable",
                        "sent": false,
                    },
                },
                "warnings": [warning],
                "truncated": false,
                "next_cursor": Value::Null,
                "budget": { "limit": DEFAULT_MAX_TOTAL_B64, "used": 0 },
            }));
        }
    };

    let source_width = image.width();
    let source_height = image.height();
    let (target_width, target_height) = fit_within(source_width, source_height, max_side);
    let no_resize = target_width == source_width && target_height == source_height;
    let original_b64 = b64_length(data.len());

    let (encoded, sent_width, sent_height, action) =
        if no_resize && original_b64 <= DEFAULT_MAX_TOTAL_B64 {
            (data.to_vec(), source_width, source_height, "unchanged")
        } else {
            let mut sent_width = target_width;
            let mut sent_height = target_height;
            let mut current = image.resize_exact(target_width, target_height, FilterType::Triangle);
            let mut encoded = encode_for_mime(&current, mime)?;
            loop {
                if b64_length(encoded.len()) <= DEFAULT_MAX_TOTAL_B64 {
                    break;
                }
                let longest = sent_width.max(sent_height);
                if longest <= 1 {
                    break;
                }
                let next_side = ((f64::from(longest) * 0.7).floor() as u32).max(1);
                if next_side >= longest {
                    break;
                }
                let (next_width, next_height) = fit_within(source_width, source_height, next_side);
                if next_width == sent_width && next_height == sent_height {
                    break;
                }
                sent_width = next_width;
                sent_height = next_height;
                current = image.resize_exact(sent_width, sent_height, FilterType::Triangle);
                encoded = encode_for_mime(&current, mime)?;
            }
            (encoded, sent_width, sent_height, "downscaled")
        };

    let encoded_b64 = b64_length(encoded.len());
    if encoded_b64 > DEFAULT_MAX_TOTAL_B64 {
        let warning = format!(
            "the encoded image needs {encoded_b64} base64 characters, more than this response \
             may carry ({DEFAULT_MAX_TOTAL_B64}): ask for a smaller max_side"
        );
        let header = media_header(
            target,
            name,
            mime,
            size,
            &[
                format!("image: {source_width}x{source_height}"),
                warning.clone(),
            ],
        );
        return Ok(json!({
            "ok": true,
            "path": target.to_string_lossy(),
            "name": name,
            "mime": mime,
            "kind": "image",
            "bytes": size,
            "content": [{ "type": "text", "text": header }],
            "meta": {
                "mime": mime,
                "kind": "image",
                "bytes": size,
                "sent": false,
                "image": {
                    "source_bytes": data.len(),
                    "source_pixels": [source_width, source_height],
                    "action": action,
                    "sent": false,
                },
            },
            "warnings": [warning],
            "truncated": false,
            "next_cursor": Value::Null,
            "budget": { "limit": DEFAULT_MAX_TOTAL_B64, "used": 0 },
        }));
    }

    let encoded_text = STANDARD.encode(&encoded);
    let header = media_header(
        target,
        name,
        mime,
        size,
        &[
            format!(
                "image: {source_width}x{source_height} sent as {sent_width}x{sent_height} \
                 {mime} ({encoded_b64} base64 characters)"
            ),
            "the picture is the FIRST content block of this answer: if no image reached you, \
             say so instead of describing the screen from memory"
                .to_string(),
        ],
    );
    let meta = json!({
        "mime": mime,
        "kind": "image",
        "bytes": size,
        "sent": true,
        "image": {
            "source_bytes": data.len(),
            "source_pixels": [source_width, source_height],
            "action": action,
            "sent_pixels": [sent_width, sent_height],
            "sent_bytes": encoded.len(),
            "sent_mime": mime,
            "sent": true,
        },
    });

    Ok(json!({
        "ok": true,
        "path": target.to_string_lossy(),
        "name": name,
        "mime": mime,
        "kind": "image",
        "bytes": size,
        "content": [
            { "type": "image", "data": encoded_text, "mimeType": mime },
            { "type": "text", "text": header },
        ],
        "meta": meta,
        "warnings": Vec::<String>::new(),
        "truncated": false,
        "next_cursor": Value::Null,
        "budget": { "limit": DEFAULT_MAX_TOTAL_B64, "used": encoded_b64 },
    }))
}

fn read_media_binary(target: &Path, name: &str, data: &[u8], mime: &str, size: u64) -> Value {
    let header = media_header(
        target,
        name,
        mime,
        size,
        &[
            "binary: this file has no text layer and no block type this tool can build".to_string(),
            format!("first bytes: {}", hex_preview(data)),
            "the file was not decoded as text, so no replacement characters were invented"
                .to_string(),
        ],
    );
    json!({
        "ok": true,
        "path": target.to_string_lossy(),
        "name": name,
        "mime": mime,
        "kind": "binary",
        "bytes": size,
        "content": [{ "type": "text", "text": header }],
        "meta": {
            "mime": mime,
            "kind": "binary",
            "bytes": size,
            "first_bytes": hex_preview(data),
        },
        "warnings": Vec::<String>::new(),
        "truncated": false,
        "next_cursor": Value::Null,
        "budget": { "limit": DEFAULT_MAX_TOTAL_B64, "used": 0 },
    })
}

fn media_header(target: &Path, name: &str, mime: &str, size: u64, extra: &[String]) -> String {
    let mut header = format!(
        "[VERIFIED BY TOOL] read_media: {}\nname: {name} | mime: {mime} | {}",
        target.display(),
        human_bytes(size)
    );
    for line in extra {
        header.push('\n');
        header.push_str(line);
    }
    header
}

fn validate_args_object(args: &Value) -> Result<(), String> {
    if args.is_object() || args.is_null() {
        Ok(())
    } else {
        Err("arguments must be a JSON object".to_string())
    }
}

fn required_string(args: &Value, key: &str) -> Result<String, String> {
    match args.get(key) {
        Some(Value::String(value)) if !value.trim().is_empty() => Ok(value.trim().to_string()),
        Some(Value::String(_)) | None | Some(Value::Null) => Err(format!("{key} is required")),
        Some(_) => Err(format!("{key} must be a string")),
    }
}

fn optional_string(args: &Value, key: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if value.trim().is_empty() => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.trim().to_string())),
        Some(_) => Err(format!("{key} must be a string")),
    }
}

fn optional_u64(args: &Value, key: &str) -> Result<Option<u64>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("{key} must be a non-negative integer")),
        Some(_) => Err(format!("{key} must be a non-negative integer")),
    }
}

fn hex_preview(data: &[u8]) -> String {
    data.iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn human_bytes(count: u64) -> String {
    if count >= 1024 * 1024 {
        format!("{:.1} MiB", count as f64 / (1024.0 * 1024.0))
    } else if count >= 1024 {
        format!("{:.1} KiB", count as f64 / 1024.0)
    } else {
        format!("{count} bytes")
    }
}

fn b64_length(raw_bytes: usize) -> usize {
    4 * raw_bytes.div_ceil(3)
}

fn extension_lower(path: &Path) -> String {
    path.extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

const TEXT_EXTENSIONS: &[&str] = &[
    "txt",
    "md",
    "markdown",
    "rst",
    "log",
    "csv",
    "tsv",
    "json",
    "jsonl",
    "yaml",
    "yml",
    "toml",
    "ini",
    "cfg",
    "conf",
    "xml",
    "html",
    "htm",
    "css",
    "scss",
    "js",
    "jsx",
    "ts",
    "tsx",
    "py",
    "ps1",
    "psm1",
    "sh",
    "bash",
    "zsh",
    "bat",
    "cmd",
    "sql",
    "c",
    "h",
    "cpp",
    "hpp",
    "cs",
    "java",
    "kt",
    "go",
    "rs",
    "rb",
    "php",
    "pl",
    "lua",
    "r",
    "m",
    "swift",
    "dockerfile",
    "gitignore",
    "env",
    "properties",
    "gradle",
    "make",
    "mk",
];

fn is_text_extension(path: &Path) -> bool {
    TEXT_EXTENSIONS.contains(&extension_lower(path).as_str())
}

fn mime_for_path(path: &Path) -> &'static str {
    match extension_lower(path).as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "json" => "application/json",
        "jsonl" => "application/x-ndjson",
        "html" | "htm" => "text/html",
        "csv" => "text/csv",
        "xml" => "application/xml",
        extension if TEXT_EXTENSIONS.contains(&extension) => "text/plain",
        _ => "application/octet-stream",
    }
}

fn sniff_image_mime(data: &[u8], path: &Path) -> Option<&'static str> {
    if data.starts_with(PNG_SIGNATURE) {
        return Some("image/png");
    }
    if data.starts_with(JPEG_SIGNATURE) {
        return Some("image/jpeg");
    }
    match extension_lower(path).as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        _ => None,
    }
}

fn looks_text(data: &[u8]) -> bool {
    if data.is_empty() {
        return false;
    }
    if data.starts_with(&[0xEF, 0xBB, 0xBF])
        || data.starts_with(&[0xFF, 0xFE])
        || data.starts_with(&[0xFE, 0xFF])
    {
        return true;
    }
    if data.contains(&0) {
        return false;
    }
    if std::str::from_utf8(data).is_err() {
        return false;
    }
    let sample = &data[..data.len().min(2048)];
    let control = sample
        .iter()
        .filter(|byte| **byte < 32 && !matches!(**byte, 9 | 10 | 12 | 13))
        .count();
    control * 20 <= sample.len()
}

fn decode_text(raw: &[u8], preferred: &str) -> (String, String, Vec<String>) {
    let mut notes = Vec::new();

    if let Some(rest) = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return match std::str::from_utf8(rest) {
            Ok(text) => (text.to_string(), "utf-8".to_string(), notes),
            Err(_) => {
                notes.push(
                    "the UTF-8 BOM was present but the bytes are not valid UTF-8".to_string(),
                );
                (
                    String::from_utf8_lossy(rest).into_owned(),
                    "utf-8-lossy".to_string(),
                    notes,
                )
            }
        };
    }
    if let Some(rest) = raw.strip_prefix(&[0xFF, 0xFE]) {
        return decode_utf16_result(rest, true, notes);
    }
    if let Some(rest) = raw.strip_prefix(&[0xFE, 0xFF]) {
        return decode_utf16_result(rest, false, notes);
    }

    let wanted = preferred.trim().to_ascii_lowercase();
    if !wanted.is_empty() {
        match wanted.as_str() {
            "utf-8" | "utf8" => {}
            "utf-16le" | "utf16le" => return decode_utf16_result(raw, true, notes),
            "utf-16be" | "utf16be" => return decode_utf16_result(raw, false, notes),
            "utf-16" | "utf16" => return decode_utf16_result(raw, true, notes),
            "latin-1" | "latin1" | "iso-8859-1" => {
                return (
                    raw.iter().map(|byte| char::from(*byte)).collect(),
                    "latin-1".to_string(),
                    notes,
                );
            }
            other => notes.push(format!(
                "the caller asked for {other}, which is not supported here: decoded as UTF-8"
            )),
        }
    }

    match std::str::from_utf8(raw) {
        Ok(text) => (text.to_string(), "utf-8".to_string(), notes),
        Err(_) => {
            notes.push(
                "not valid UTF-8: invalid sequences were replaced, the file is probably \
                 encoded differently"
                    .to_string(),
            );
            (
                String::from_utf8_lossy(raw).into_owned(),
                "utf-8-lossy".to_string(),
                notes,
            )
        }
    }
}

fn decode_utf16_result(
    raw: &[u8],
    little_endian: bool,
    mut notes: Vec<String>,
) -> (String, String, Vec<String>) {
    match decode_utf16(raw, little_endian) {
        Ok(text) => (
            text,
            if little_endian {
                "utf-16le".to_string()
            } else {
                "utf-16be".to_string()
            },
            notes,
        ),
        Err(error) => {
            notes.push(error);
            (
                String::from_utf8_lossy(raw).into_owned(),
                "utf-8-lossy".to_string(),
                notes,
            )
        }
    }
}

fn decode_utf16(raw: &[u8], little_endian: bool) -> Result<String, String> {
    if !raw.len().is_multiple_of(2) {
        return Err("invalid UTF-16: an odd number of bytes".to_string());
    }
    let units: Vec<u16> = raw
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            if little_endian {
                u16::from_le_bytes([pair[0], pair[1]])
            } else {
                u16::from_be_bytes([pair[0], pair[1]])
            }
        })
        .collect();
    String::from_utf16(&units).map_err(|error| format!("invalid UTF-16: {error}"))
}

fn sanitize_text(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(character) = chars.next() {
        if character == '\x1b' {
            // Drop a CSI sequence whole instead of leaving its "[31m" tail behind.
            if chars.peek() == Some(&'[') {
                chars.next();
                while let Some(next) = chars.peek().copied() {
                    chars.next();
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        if character == '\n'
            || character == '\r'
            || character == '\t'
            || (character >= ' ' && character != '\x7f')
        {
            output.push(character);
        }
    }
    output
}

/// Windows GDI screen capture: `GetDC(0)` -> compatible bitmap -> `BitBlt` ->
/// `GetDIBits` as 32-bit BGRA, then a straight BGRA -> RGBA conversion.
#[cfg(windows)]
fn capture_primary_screen() -> Result<DynamicImage, String> {
    let _dpi = crate::gui_safety::DpiAwarenessGuard::enter();
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{GetDC, GetDeviceCaps, ReleaseDC, HORZRES, VERTRES};

    let (width, height) = unsafe {
        let screen_dc = GetDC(HWND::default());
        if screen_dc.is_invalid() {
            return Err("GetDC(0) failed: no desktop device context is available".to_string());
        }
        let w = GetDeviceCaps(screen_dc, HORZRES);
        let h = GetDeviceCaps(screen_dc, VERTRES);
        let _ = ReleaseDC(HWND::default(), screen_dc);
        (w, h)
    };
    if width <= 0 || height <= 0 {
        return Err(format!(
            "the primary display reported an invalid size: {width}x{height}"
        ));
    }
    capture_region_windows(0, 0, width as u32, height as u32)
}

#[cfg(windows)]
fn capture_region_windows(
    origin_x: i32,
    origin_y: i32,
    width_u32: u32,
    height_u32: u32,
) -> Result<DynamicImage, String> {
    let _dpi = crate::gui_safety::DpiAwarenessGuard::enter();
    use std::ffi::c_void;

    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
        GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
        SRCCOPY,
    };

    let width = i32::try_from(width_u32).map_err(|_| "region width out of range".to_string())?;
    let height = i32::try_from(height_u32).map_err(|_| "region height out of range".to_string())?;
    if width <= 0 || height <= 0 {
        return Err(format!("invalid capture region size: {width}x{height}"));
    }

    unsafe {
        let screen_dc = GetDC(HWND::default());
        if screen_dc.is_invalid() {
            return Err("GetDC(0) failed: no desktop device context is available".to_string());
        }

        let memory_dc = CreateCompatibleDC(screen_dc);
        if memory_dc.is_invalid() {
            let _ = ReleaseDC(HWND::default(), screen_dc);
            return Err("CreateCompatibleDC failed".to_string());
        }

        let bitmap = CreateCompatibleBitmap(screen_dc, width, height);
        if bitmap.is_invalid() {
            let _ = DeleteDC(memory_dc);
            let _ = ReleaseDC(HWND::default(), screen_dc);
            return Err("CreateCompatibleBitmap failed".to_string());
        }

        let previous = SelectObject(memory_dc, bitmap);
        let result = (|| -> Result<DynamicImage, String> {
            BitBlt(
                memory_dc, 0, 0, width, height, screen_dc, origin_x, origin_y, SRCCOPY,
            )
            .map_err(|error| format!("BitBlt failed: {error}"))?;

            if !previous.is_invalid() {
                let _ = SelectObject(memory_dc, previous);
            }

            let mut info = BITMAPINFO::default();
            info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            info.bmiHeader.biWidth = width;
            info.bmiHeader.biHeight = -height;
            info.bmiHeader.biPlanes = 1;
            info.bmiHeader.biBitCount = 32;
            info.bmiHeader.biCompression = BI_RGB.0;

            let pixel_count = (width as usize)
                .checked_mul(height as usize)
                .ok_or_else(|| "the screen region is too large to capture".to_string())?;
            let buffer_len = pixel_count
                .checked_mul(4)
                .ok_or_else(|| "the screen region is too large to capture".to_string())?;
            let mut buffer = vec![0u8; buffer_len];
            let copied = GetDIBits(
                memory_dc,
                bitmap,
                0,
                height as u32,
                Some(buffer.as_mut_ptr().cast::<c_void>()),
                &mut info,
                DIB_RGB_COLORS,
            );
            if copied == 0 {
                return Err("GetDIBits returned no scan lines".to_string());
            }

            let mut rgba = Vec::with_capacity(buffer_len);
            for pixel in buffer.as_chunks::<4>().0 {
                rgba.push(pixel[2]);
                rgba.push(pixel[1]);
                rgba.push(pixel[0]);
                rgba.push(255);
            }
            let image = image::RgbaImage::from_raw(width as u32, height as u32, rgba)
                .ok_or_else(|| "could not build an RGBA image from the GDI buffer".to_string())?;
            Ok(DynamicImage::ImageRgba8(image))
        })();

        if !previous.is_invalid() {
            let _ = SelectObject(memory_dc, previous);
        }
        let _ = DeleteObject(bitmap);
        let _ = DeleteDC(memory_dc);
        let _ = ReleaseDC(HWND::default(), screen_dc);
        result
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const X11_BAD_MATCH_REASON: &str = "screen_capture is not supported on WSLg/XWayland root window (X11 BadMatch); use a native X11 session or Xvfb";

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn format_x11_get_image_error(error_code: Option<u8>, detail: &str) -> String {
    if error_code == Some(8)
        || detail.contains("BadMatch")
        || (detail.contains("error_code: 8") && detail.contains("Match"))
    {
        X11_BAD_MATCH_REASON.to_string()
    } else {
        format!("X11 GetImage failed: {detail}")
    }
}

/// Linux X11 screen capture through pure-Rust `x11rb`: connect to the display,
/// read the root window as ZPixmap and convert the server's pixel layout.
#[cfg(target_os = "linux")]
fn capture_primary_screen() -> Result<DynamicImage, String> {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{get_image, ImageFormat};

    let (connection, screen_number) = x11rb::connect(None)
        .map_err(|error| format!("cannot connect to the X11 display: {error}"))?;
    let setup = connection.setup();
    let screen = setup
        .roots
        .get(screen_number)
        .ok_or_else(|| format!("the X11 display has no screen {screen_number}"))?;

    let width = screen.width_in_pixels;
    let height = screen.height_in_pixels;
    let root = screen.root;
    let root_depth = screen.root_depth;
    if width == 0 || height == 0 {
        return Err("the X11 root window has an invalid size".to_string());
    }

    let reply = get_image(
        &connection,
        ImageFormat::Z_PIXMAP,
        root,
        0,
        0,
        width,
        height,
        !0,
    )
    .map_err(|error| format!("X11 GetImage request failed: {error}"))?
    .reply()
    .map_err(|error| {
        let error_code = match &error {
            x11rb::errors::ReplyError::X11Error(x11_error) => Some(x11_error.error_code),
            _ => None,
        };
        format_x11_get_image_error(error_code, &error.to_string())
    })?;

    let format = setup
        .pixmap_formats
        .iter()
        .find(|format| format.depth == root_depth || format.depth == reply.depth);
    let bits_per_pixel = format.map(|format| format.bits_per_pixel).unwrap_or(32) as usize;
    let scanline_pad = format
        .map(|format| format.scanline_pad)
        .unwrap_or(32)
        .max(8) as usize;
    let bytes_per_pixel = bits_per_pixel / 8;
    if bytes_per_pixel == 0 || bytes_per_pixel == 1 {
        return Err(format!(
            "unsupported X11 visual: {bits_per_pixel} bits per pixel needs a colour lookup table"
        ));
    }

    let row_bits = width as usize * bits_per_pixel;
    let stride_bytes = row_bits
        .checked_add(scanline_pad - 1)
        .map(|bits| bits / scanline_pad * (scanline_pad / 8))
        .ok_or_else(|| "the X11 screen is too large to capture".to_string())?;
    let needed = stride_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| "the X11 screen is too large to capture".to_string())?;
    if reply.data.len() < needed {
        return Err(format!(
            "the X11 server returned {} bytes for a {width}x{height} screen, expected at least {needed}",
            reply.data.len()
        ));
    }

    let visual = screen
        .allowed_depths
        .iter()
        .flat_map(|depth| depth.visuals.iter())
        .find(|visual| visual.visual_id == reply.visual);
    let (red_mask, green_mask, blue_mask) = visual
        .map(|visual| (visual.red_mask, visual.green_mask, visual.blue_mask))
        .unwrap_or((0x00ff_0000, 0x0000_ff00, 0x0000_00ff));
    if red_mask == 0 && green_mask == 0 && blue_mask == 0 {
        return Err("the X11 visual has no RGB channel masks".to_string());
    }

    // X11's ImageOrder is 0 for LSBFirst and 1 for MSBFirst.
    let little_endian = u8::from(setup.image_byte_order) == 0;
    let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);

    for row in 0..height as usize {
        let row_start = row * stride_bytes;
        for column in 0..width as usize {
            let start = row_start + column * bytes_per_pixel;
            let pixel = match bytes_per_pixel {
                2 => {
                    let pair = [reply.data[start], reply.data[start + 1]];
                    if little_endian {
                        u16::from_le_bytes(pair) as u32
                    } else {
                        u16::from_be_bytes(pair) as u32
                    }
                }
                3 => {
                    let first = reply.data[start];
                    let second = reply.data[start + 1];
                    let third = reply.data[start + 2];
                    if little_endian {
                        u32::from(first) | (u32::from(second) << 8) | (u32::from(third) << 16)
                    } else {
                        (u32::from(first) << 16) | (u32::from(second) << 8) | u32::from(third)
                    }
                }
                4 => {
                    let bytes = [
                        reply.data[start],
                        reply.data[start + 1],
                        reply.data[start + 2],
                        reply.data[start + 3],
                    ];
                    if little_endian {
                        u32::from_le_bytes(bytes)
                    } else {
                        u32::from_be_bytes(bytes)
                    }
                }
                _ => 0,
            };
            rgb.push(channel_from_mask(pixel, red_mask));
            rgb.push(channel_from_mask(pixel, green_mask));
            rgb.push(channel_from_mask(pixel, blue_mask));
        }
    }

    let image = image::RgbImage::from_raw(width as u32, height as u32, rgb)
        .ok_or_else(|| "could not build an RGB image from the X11 buffer".to_string())?;
    Ok(DynamicImage::ImageRgb8(image))
}

#[cfg(target_os = "linux")]
fn channel_from_mask(pixel: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max = mask >> shift;
    if max == 0 {
        return 0;
    }
    let value = (pixel & mask) >> shift;
    ((u64::from(value) * 255 + u64::from(max) / 2) / u64::from(max)) as u8
}

/// Settings path users must enable when macOS blocks screen capture.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const MACOS_SCREEN_RECORDING_PERMISSION_HINT: &str =
    "System Settings -> Privacy & Security -> Screen & System Audio Recording";

/// Return `true` when `screencapture` stderr text points to a macOS Screen
/// Recording permission or display capture denial.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn is_macos_permission_error(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("not permitted")
        || lower.contains("permission")
        || lower.contains("denied")
        || lower.contains("tcc")
        || lower.contains("screen recording")
        || lower.contains("could not create image")
        || lower.contains("cannot capture")
}

/// Format an actionable error message for a failed or empty macOS
/// `/usr/sbin/screencapture` invocation.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn format_macos_screencapture_error(
    exit_code: Option<i32>,
    stderr: &str,
    empty_or_missing_output: bool,
) -> String {
    let exit_desc = match exit_code {
        Some(code) => format!("exit code {code}"),
        None => "terminated by signal".to_string(),
    };
    let trimmed = stderr.trim();
    let detail_suffix = if trimmed.is_empty() {
        String::new()
    } else {
        format!(": {trimmed}")
    };

    if is_macos_permission_error(trimmed) {
        format!(
            "macOS screencapture failed ({exit_desc}){detail_suffix}; grant Screen Recording \
             permission in {MACOS_SCREEN_RECORDING_PERMISSION_HINT}"
        )
    } else if empty_or_missing_output {
        format!(
            "macOS screencapture produced an empty or missing image ({exit_desc}){detail_suffix}; \
             grant Screen Recording permission in {MACOS_SCREEN_RECORDING_PERMISSION_HINT}"
        )
    } else {
        format!(
            "macOS screencapture failed ({exit_desc}){detail_suffix}; if display capture is \
             blocked, check Screen Recording permission in {MACOS_SCREEN_RECORDING_PERMISSION_HINT}"
        )
    }
}

/// Format an error message when `/usr/sbin/screencapture` exceeds its timeout.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn format_macos_screencapture_timeout_error(timeout: std::time::Duration) -> String {
    format!(
        "macOS screencapture timed out after {}s; check display state and Screen Recording \
         permission in {MACOS_SCREEN_RECORDING_PERMISSION_HINT}",
        timeout.as_secs()
    )
}

#[cfg(target_os = "macos")]
const MACOS_CAPTURE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(target_os = "macos")]
const MACOS_CAPTURE_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(25);

#[cfg(target_os = "macos")]
static MACOS_CAPTURE_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// RAII guard for a temporary screenshot PNG file created during macOS capture.
#[cfg(target_os = "macos")]
struct TempCaptureFile(PathBuf);

#[cfg(target_os = "macos")]
impl TempCaptureFile {
    /// Allocate a unique temporary `.png` path under [`std::env::temp_dir`].
    fn new_unique() -> Self {
        let seq = MACOS_CAPTURE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        let path =
            std::env::temp_dir().join(format!("rhm-cap-{}-{stamp}-{seq}.png", std::process::id()));
        Self(path)
    }
}

#[cfg(target_os = "macos")]
impl Drop for TempCaptureFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// macOS screen capture via `/usr/sbin/screencapture -x -t png`, bounded by a
/// 5-second timeout and decoded into a [`DynamicImage`].
#[cfg(target_os = "macos")]
fn capture_primary_screen() -> Result<DynamicImage, String> {
    use std::io::Read as _;
    use std::process::{Command, Stdio};

    let temp_file = TempCaptureFile::new_unique();
    let mut child = Command::new("/usr/sbin/screencapture")
        .args(["-x", "-t", "png"])
        .arg(&temp_file.0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("failed to launch /usr/sbin/screencapture: {error}"))?;

    let deadline = Instant::now() + MACOS_CAPTURE_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format_macos_screencapture_timeout_error(
                        MACOS_CAPTURE_TIMEOUT,
                    ));
                }
                std::thread::sleep(MACOS_CAPTURE_POLL_INTERVAL);
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "failed waiting for /usr/sbin/screencapture: {error}"
                ));
            }
        }
    };

    let mut stderr_bytes = Vec::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = stderr.read_to_end(&mut stderr_bytes);
    }
    let stderr_text = String::from_utf8_lossy(&stderr_bytes);

    if !status.success() {
        let missing_or_empty = fs::metadata(&temp_file.0)
            .map(|meta| meta.len() == 0)
            .unwrap_or(true);
        return Err(format_macos_screencapture_error(
            status.code(),
            &stderr_text,
            missing_or_empty,
        ));
    }

    let bytes = fs::read(&temp_file.0).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            format_macos_screencapture_error(status.code(), &stderr_text, true)
        } else {
            format!(
                "failed to read captured screenshot {}: {error}",
                temp_file.0.display()
            )
        }
    })?;

    if bytes.is_empty() {
        return Err(format_macos_screencapture_error(
            status.code(),
            &stderr_text,
            true,
        ));
    }

    image::load_from_memory(&bytes)
        .map_err(|error| format!("failed to decode captured PNG from screencapture: {error}"))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "rhm-media-{}-{}",
                std::process::id(),
                TEST_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create test directory");
            Self { path }
        }

        fn policy(&self) -> NodePolicy {
            NodePolicy {
                workspace: self.path.clone(),
                ..NodePolicy::default()
            }
        }

        fn path_string(&self, name: &str) -> String {
            self.path.join(name).to_string_lossy().into_owned()
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for byte in bytes {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }

    fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut chunk = Vec::with_capacity(12 + data.len());
        chunk.extend_from_slice(&(data.len() as u32).to_be_bytes());
        chunk.extend_from_slice(kind);
        chunk.extend_from_slice(data);
        let crc = crc32(&chunk[4..]);
        chunk.extend_from_slice(&crc.to_be_bytes());
        chunk
    }

    /// A syntactically valid PNG whose IHDR advertises huge dimensions without
    /// carrying pixel data: enough to prove the decoder limit is checked first.
    fn png_with_dimensions(width: u32, height: u32) -> Vec<u8> {
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);

        let mut png = PNG_SIGNATURE.to_vec();
        png.extend(png_chunk(b"IHDR", &ihdr));
        png.extend(png_chunk(b"IEND", &[]));
        png
    }

    #[test]
    fn media_tool_definitions_advertise_both_tools() {
        let tools = media_tool_definitions();
        let screen = tools
            .iter()
            .find(|tool| tool.name == "screen_capture")
            .expect("screen_capture definition");
        assert_eq!(
            screen.input_schema["properties"]["format"]["enum"],
            json!(["png", "jpeg"])
        );
        for key in ["max_side", "quality", "path"] {
            assert!(
                screen.input_schema["properties"].get(key).is_some(),
                "missing screen_capture property {key}"
            );
        }

        let media = tools
            .iter()
            .find(|tool| tool.name == "read_media")
            .expect("read_media definition");
        assert_eq!(media.input_schema["required"], json!(["path"]));
        for key in ["max_side", "max_chars", "offset", "encoding"] {
            assert!(
                media.input_schema["properties"].get(key).is_some(),
                "missing read_media property {key}"
            );
        }
    }

    #[test]
    fn synthetic_png_is_downscaled_and_returned_as_an_mcp_image_block() {
        let dir = TestDir::new();
        let path = dir.path.join("desktop.png");
        let pixels = image::RgbaImage::from_fn(1600, 1000, |x, y| {
            image::Rgba([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8, 255])
        });
        DynamicImage::ImageRgba8(pixels)
            .save_with_format(&path, ImageFormat::Png)
            .expect("write synthetic PNG");

        let result = read_media(
            &dir.policy(),
            &json!({ "path": path.to_string_lossy(), "max_side": 800 }),
        )
        .expect("read_media should accept the PNG");

        assert_eq!(result["ok"], true);
        assert_eq!(result["kind"], "image");
        let blocks = result["content"].as_array().expect("content array");
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "image");
        assert_eq!(blocks[0]["mimeType"], "image/png");
        assert_eq!(blocks[1]["type"], "text");
        assert!(blocks[1]["text"].as_str().unwrap().contains("desktop.png"));

        let encoded = blocks[0]["data"].as_str().expect("base64 image data");
        let decoded = STANDARD.decode(encoded).expect("valid base64");
        let image = image::load_from_memory(&decoded).expect("decode returned PNG");
        assert!(image.width() <= 800, "width={}", image.width());
        assert!(image.height() <= 800, "height={}", image.height());
        assert_eq!(
            result["meta"]["image"]["action"].as_str(),
            Some("downscaled")
        );
    }

    #[test]
    fn text_is_paginated_by_character_offset_and_reports_the_next_cursor() {
        let dir = TestDir::new();
        let content: String = (0..2000)
            .map(|index| format!("line {index:04}\n"))
            .collect();
        let path = dir.path.join("long.txt");
        fs::write(&path, content.as_bytes()).expect("write long text");

        let first = read_media(
            &dir.policy(),
            &json!({ "path": path.to_string_lossy(), "max_chars": 500 }),
        )
        .expect("first page");
        assert_eq!(first["kind"], "text");
        assert_eq!(first["truncated"], true);
        let cursor = first["next_cursor"].as_u64().expect("next cursor");
        assert!(cursor >= 500);
        let first_text = first["content"][0]["text"].as_str().unwrap();
        assert!(first_text.contains(&format!("offset={cursor}")));

        let second = read_media(
            &dir.policy(),
            &json!({
                "path": path.to_string_lossy(),
                "max_chars": 500,
                "offset": cursor,
            }),
        )
        .expect("second page");
        let second_text = second["content"][0]["text"].as_str().unwrap();
        assert_ne!(first_text, second_text);
        assert!(second_text.contains("line "));
    }

    #[test]
    fn text_char_cap_is_enforced_even_when_more_is_requested() {
        let dir = TestDir::new();
        let path = dir.path.join("huge.txt");
        fs::write(&path, "x".repeat(DEFAULT_MAX_CHARS + 5000).as_bytes())
            .expect("write large text");

        let result = read_media(
            &dir.policy(),
            &json!({ "path": path.to_string_lossy(), "max_chars": 1_000_000 }),
        )
        .expect("read large text");

        assert_eq!(result["truncated"], true);
        assert_eq!(
            result["next_cursor"].as_u64(),
            Some(DEFAULT_MAX_CHARS as u64)
        );
    }

    #[test]
    fn binary_files_are_reported_as_metadata_not_mojibake() {
        let dir = TestDir::new();
        let path = dir.path.join("blob.bin");
        let bytes: Vec<u8> = (0..=255u8).cycle().take(2048).collect();
        fs::write(&path, &bytes).expect("write binary blob");

        let result = read_media(&dir.policy(), &json!({ "path": path.to_string_lossy() }))
            .expect("binary metadata");
        assert_eq!(result["kind"], "binary");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.to_ascii_lowercase().contains("binary"));
        assert!(!text.contains('\u{fffd}'));
        assert!(text.contains("first bytes:"));
    }

    #[test]
    fn missing_files_are_errors() {
        let dir = TestDir::new();
        let error = read_media(
            &dir.policy(),
            &json!({ "path": dir.path_string("absent.png") }),
        )
        .expect_err("missing file must fail");
        assert!(error.contains("not found"), "{error}");
    }

    #[test]
    fn directories_are_refused_with_a_useful_hint() {
        let dir = TestDir::new();
        let error = read_media(
            &dir.policy(),
            &json!({ "path": dir.path.to_string_lossy() }),
        )
        .expect_err("directory must fail");
        assert!(error.contains("directory"), "{error}");
    }

    #[test]
    fn image_decoding_rejects_oversized_dimensions_before_allocating() {
        let mut valid = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            4,
            3,
            image::Rgba([1, 2, 3, 255]),
        ))
        .write_to(&mut valid, ImageFormat::Png)
        .expect("encode valid PNG");
        assert!(decode_image_with_limits(valid.get_ref(), "image/png").is_ok());

        let bomb = png_with_dimensions(MAX_DECODE_SIDE + 1, MAX_DECODE_SIDE + 1);
        let error = decode_image_with_limits(&bomb, "image/png")
            .expect_err("oversized image must be rejected by decoder limits");
        assert!(
            error.to_string().to_lowercase().contains("limit")
                || error.to_string().to_lowercase().contains("dimension"),
            "unexpected decoder error: {error}"
        );
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn default_capture_path_uses_workspace_when_temp_is_outside_write_roots() {
        let dir = TestDir::new();
        let mut policy = dir.policy();
        policy.write_roots = vec![dir.path.clone()];

        let path = default_capture_path(&policy, "png").expect("workspace fallback");
        assert_eq!(path.parent(), Some(dir.path.as_path()));
        assert!(path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("screen-"));

        let ordinary = default_capture_path(&dir.policy(), "jpeg").expect("temp path");
        assert_eq!(ordinary.parent(), Some(std::env::temp_dir().as_path()));
        assert!(ordinary
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(".jpg"));
    }

    #[test]
    fn screen_capture_validates_format_quality_and_max_side() {
        let policy = NodePolicy::default();
        for args in [
            json!({ "format": "bmp" }),
            json!({ "quality": 0 }),
            json!({ "quality": 101 }),
            json!({ "max_side": -1 }),
            json!({ "path": 5 }),
        ] {
            let error = screen_capture(&policy, &args)
                .expect_err("invalid arguments must be rejected before touching a screen");
            assert!(!error.is_empty(), "empty error for {args}");
        }
    }

    #[test]
    fn screen_capture_answers_with_elapsed_ms_even_without_a_display() {
        let dir = TestDir::new();
        let target = dir.path_string("elapsed.png");
        let result = screen_capture(&dir.policy(), &json!({ "path": target }))
            .expect("screen_capture must return a JSON answer, not a transport error");
        assert!(
            result.get("elapsed_ms").and_then(Value::as_u64).is_some(),
            "elapsed_ms missing from {result}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn live_x11_capture_works_when_display_is_set() {
        let has_display = std::env::var_os("DISPLAY")
            .map(|display| !display.is_empty())
            .unwrap_or(false);
        if !has_display || x11rb::connect(None).is_err() {
            return;
        }

        let dir = TestDir::new();
        let target = dir.path_string("live.png");
        let result = screen_capture(&dir.policy(), &json!({ "path": target }))
            .expect("live X11 capture answer");
        assert_eq!(result["ok"], true, "live capture failed: {result}");
        assert!(result["width"].as_u64().unwrap_or(0) > 0);
        assert!(result["height"].as_u64().unwrap_or(0) > 0);
        assert!(result["elapsed_ms"].as_u64().is_some());

        let bytes = fs::read(&target).expect("read captured PNG");
        assert!(bytes.starts_with(PNG_SIGNATURE));
    }

    #[test]
    fn formats_x11_bad_match_as_wslg_xwayland_hint() {
        assert_eq!(
            format_x11_get_image_error(Some(8), "X11 error: Match"),
            X11_BAD_MATCH_REASON
        );
        assert_eq!(
            format_x11_get_image_error(
                None,
                "X11 error: X11Error { error_kind: Match, error_code: 8 }"
            ),
            X11_BAD_MATCH_REASON
        );
        assert_eq!(
            format_x11_get_image_error(Some(9), "BadDrawable"),
            "X11 GetImage failed: BadDrawable"
        );
    }

    #[test]
    fn formats_macos_screencapture_errors_with_permission_guidance() {
        let perm_msg = format_macos_screencapture_error(
            Some(1),
            "could not create image from display\n",
            true,
        );
        assert!(
            perm_msg.contains("exit code 1"),
            "missing exit code: {perm_msg}"
        );
        assert!(
            perm_msg.contains("could not create image from display"),
            "missing stderr detail: {perm_msg}"
        );
        assert!(
            perm_msg.contains(MACOS_SCREEN_RECORDING_PERMISSION_HINT),
            "missing permission hint: {perm_msg}"
        );

        let empty_msg = format_macos_screencapture_error(Some(0), "", true);
        assert!(
            empty_msg.contains("empty or missing image"),
            "missing empty/missing notice: {empty_msg}"
        );
        assert!(
            empty_msg.contains(MACOS_SCREEN_RECORDING_PERMISSION_HINT),
            "missing permission hint: {empty_msg}"
        );

        let signal_msg = format_macos_screencapture_error(None, "Permission denied", false);
        assert!(
            signal_msg.contains("terminated by signal"),
            "missing signal notice: {signal_msg}"
        );
        assert!(
            signal_msg.contains(MACOS_SCREEN_RECORDING_PERMISSION_HINT),
            "missing permission hint: {signal_msg}"
        );

        let generic_msg = format_macos_screencapture_error(Some(2), "", false);
        assert!(
            generic_msg.contains("exit code 2"),
            "missing exit code: {generic_msg}"
        );
        assert!(
            generic_msg.contains(MACOS_SCREEN_RECORDING_PERMISSION_HINT),
            "missing permission hint: {generic_msg}"
        );

        let timeout_msg =
            format_macos_screencapture_timeout_error(std::time::Duration::from_secs(5));
        assert!(
            timeout_msg.contains("5s"),
            "missing timeout seconds: {timeout_msg}"
        );
        assert!(
            timeout_msg.contains(MACOS_SCREEN_RECORDING_PERMISSION_HINT),
            "missing permission hint: {timeout_msg}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_temp_capture_file_is_unique_and_cleans_up_on_drop() {
        let first = TempCaptureFile::new_unique();
        let second = TempCaptureFile::new_unique();
        assert_ne!(first.0, second.0);
        assert_eq!(
            first.0.extension().and_then(|ext| ext.to_str()),
            Some("png")
        );

        let tracked_path = first.0.clone();
        fs::write(&tracked_path, b"temp").expect("write temp capture file");
        assert!(tracked_path.exists());
        drop(first);
        assert!(
            !tracked_path.exists(),
            "TempCaptureFile::drop must remove {}",
            tracked_path.display()
        );
    }

    #[test]
    fn screen_capture_via_device_bridge_dispatches_and_sets_elapsed_ms() {
        use std::sync::Arc;

        struct StubBridge;
        impl crate::device_bridge::DeviceBridge for StubBridge {
            fn device_info(&self, _args: &Value) -> Result<Value, String> {
                Ok(json!({}))
            }
            fn device_control(&self, _args: &Value) -> Result<Value, String> {
                Ok(json!({}))
            }
            fn device_capture(&self, args: &Value) -> Result<Value, String> {
                Ok(json!({
                    "ok": true,
                    "echo_action": args["action"],
                    "echo_path": args["path"],
                    "echo_format": args["format"],
                    "echo_quality": args["quality"],
                    "echo_max_side": args["max_side"],
                }))
            }
            fn device_messages(&self, _args: &Value) -> Result<Value, String> {
                Ok(json!({}))
            }
        }

        let _guard = crate::device_bridge::bridge_test_guard();
        crate::device_bridge::clear_device_bridge();
        let dir = TestDir::new();
        let policy = dir.policy();
        let request = parse_capture_request(&json!({
            "format": "jpeg",
            "quality": 75,
            "max_side": 1024,
        }))
        .expect("parse capture request");

        let unreg = screen_capture_via_device_bridge(&policy, &request, Instant::now())
            .expect("unregistered bridge returns unavailable JSON");
        assert_eq!(unreg["available"], false);
        assert!(unreg["elapsed_ms"].as_u64().is_some());

        crate::device_bridge::register_device_bridge(Arc::new(StubBridge));
        let res = screen_capture_via_device_bridge(&policy, &request, Instant::now())
            .expect("registered bridge succeeds");
        assert_eq!(res["ok"], true);
        assert_eq!(res["echo_action"], "screen_capture");
        assert_eq!(res["echo_path"], "");
        assert_eq!(res["echo_format"], "jpeg");
        assert_eq!(res["echo_quality"], 75);
        assert_eq!(res["echo_max_side"], 1024);
        assert!(res["elapsed_ms"].as_u64().is_some());

        let with_path = parse_capture_request(&json!({
            "path": "shot.png",
            "format": "png",
        }))
        .expect("parse path request");
        let res_path = screen_capture_via_device_bridge(&policy, &with_path, Instant::now())
            .expect("registered bridge with path succeeds");
        assert_eq!(
            res_path["echo_path"],
            policy.resolve_path("shot.png").to_string_lossy().as_ref()
        );

        crate::device_bridge::clear_device_bridge();
    }
}
