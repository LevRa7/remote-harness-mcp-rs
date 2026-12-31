//! Native click-through, capture-excluded on-screen HUD annotations (`gui_annotate`).
//!
//! Renders circles, boxes, arrows, callout badges, and spotlight cutouts directly
//! over the live desktop so the agent can guide a human user without intercepting
//! mouse/keyboard input or polluting vision/screen capture (`WDA_EXCLUDEFROMCAPTURE`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use image::{Rgba, RgbaImage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[cfg(windows)]
use crate::gui_safety::virtual_desktop_bounds;
use crate::gui_safety::VirtualDesktopBounds;
use crate::policy::NodePolicy;
use crate::protocol::ToolDefinition;

pub const DEFAULT_TTL_MS: u64 = 10_000;
pub const MAX_TTL_MS: u64 = 60_000;

static HUD_ANNOTATIONS_ENABLED: AtomicBool = AtomicBool::new(true);

/// Global toggle for on-screen annotations (controlled from desktop UI / config).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct HudAnnotationConfig {
    pub enabled: bool,
}

pub fn is_hud_annotations_enabled() -> bool {
    HUD_ANNOTATIONS_ENABLED.load(Ordering::Relaxed)
}

pub fn set_hud_annotations_enabled(enabled: bool) {
    HUD_ANNOTATIONS_ENABLED.store(enabled, Ordering::Relaxed);
    if !enabled {
        let _ = clear_annotations();
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AnnotationKind {
    Circle,
    Box,
    Arrow,
    Callout,
    Spotlight,
}

impl AnnotationKind {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "circle" => Ok(Self::Circle),
            "box" | "rect" | "rectangle" => Ok(Self::Box),
            "arrow" => Ok(Self::Arrow),
            "callout" | "label" | "badge" => Ok(Self::Callout),
            "spotlight" | "focus" => Ok(Self::Spotlight),
            other => Err(format!(
                "invalid annotation kind '{other}'; expected 'circle', 'box', 'arrow', 'callout', or 'spotlight'"
            )),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AnnotationItem {
    pub kind: AnnotationKind,
    #[serde(rename = "ref", default)]
    pub ref_id: Option<String>,
    #[serde(default)]
    pub x: Option<i32>,
    #[serde(default)]
    pub y: Option<i32>,
    #[serde(default)]
    pub width: Option<i32>,
    #[serde(default)]
    pub height: Option<i32>,
    #[serde(default)]
    pub to_x: Option<i32>,
    #[serde(default)]
    pub to_y: Option<i32>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub step: Option<u32>,
    #[serde(default)]
    pub color: Option<String>,
}

/// Physical-coordinate annotation ready for software rendering and click hit-testing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAnnotation {
    pub kind: AnnotationKind,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub to_x: Option<i32>,
    pub to_y: Option<i32>,
    pub label: Option<String>,
    pub step: Option<u32>,
    pub color: Rgba<u8>,
}

impl ResolvedAnnotation {
    /// Physical bounding rectangle `(left, top, right, bottom)` for click dismissal.
    pub fn hit_rect(&self) -> (i32, i32, i32, i32) {
        match self.kind {
            AnnotationKind::Circle => {
                let rx = (self.width.max(36)) / 2;
                let ry = (self.height.max(36)) / 2;
                (self.x - rx, self.y - ry, self.x + rx, self.y + ry)
            }
            AnnotationKind::Arrow => {
                let tx = self.to_x.unwrap_or(self.x);
                let ty = self.to_y.unwrap_or(self.y);
                (
                    self.x.min(tx) - 16,
                    self.y.min(ty) - 16,
                    self.x.max(tx) + 16,
                    self.y.max(ty) + 16,
                )
            }
            AnnotationKind::Box | AnnotationKind::Spotlight | AnnotationKind::Callout => {
                let w = self.width.max(48);
                let h = self.height.max(32);
                (self.x, self.y, self.x + w, self.y + h)
            }
        }
    }

    pub fn contains_point(&self, px: i32, py: i32) -> bool {
        let (l, t, r, b) = self.hit_rect();
        px >= l && px <= r && py >= t && py <= b
    }
}

/// Parse `#RRGGBB`, `#RRGGBBAA`, or named colors (`red`, `cyan`, `yellow`, `green`, `orange`, `blue`, `white`).
pub fn parse_color(raw: Option<&str>) -> Rgba<u8> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Rgba([0, 224, 255, 255]);
    };
    match s.to_ascii_lowercase().as_str() {
        "red" => return Rgba([255, 59, 48, 255]),
        "cyan" => return Rgba([0, 224, 255, 255]),
        "yellow" => return Rgba([255, 214, 10, 255]),
        "green" => return Rgba([48, 209, 88, 255]),
        "orange" => return Rgba([255, 159, 10, 255]),
        "blue" => return Rgba([10, 132, 255, 255]),
        "magenta" | "pink" => return Rgba([255, 55, 95, 255]),
        "white" => return Rgba([245, 248, 252, 255]),
        _ => {}
    }
    let hex = s.strip_prefix('#').unwrap_or(s);
    if hex.len() == 6 {
        if let (Ok(r), Ok(g), Ok(b)) = (
            u8::from_str_radix(&hex[0..2], 16),
            u8::from_str_radix(&hex[2..4], 16),
            u8::from_str_radix(&hex[4..6], 16),
        ) {
            return Rgba([r, g, b, 255]);
        }
    } else if hex.len() == 8 {
        if let (Ok(r), Ok(g), Ok(b), Ok(a)) = (
            u8::from_str_radix(&hex[0..2], 16),
            u8::from_str_radix(&hex[2..4], 16),
            u8::from_str_radix(&hex[4..6], 16),
            u8::from_str_radix(&hex[6..8], 16),
        ) {
            return Rgba([r, g, b, a]);
        }
    }
    Rgba([0, 224, 255, 255])
}

/// Convert `RgbaImage` to premultiplied BGRA byte buffer required by Win32 `UpdateLayeredWindow`.
pub fn rgba_to_premultiplied_bgra(img: &RgbaImage) -> Vec<u8> {
    let mut out = Vec::with_capacity((img.width() as usize) * (img.height() as usize) * 4);
    for px in img.pixels() {
        let a = px[3] as u16;
        let r = ((px[0] as u16 * a + 127) / 255) as u8;
        let g = ((px[1] as u16 * a + 127) / 255) as u8;
        let b = ((px[2] as u16 * a + 127) / 255) as u8;
        out.push(b);
        out.push(g);
        out.push(r);
        out.push(px[3]);
    }
    out
}

// ---------------------------------------------------------------------------
// Pure-Rust Software Renderer
// ---------------------------------------------------------------------------

pub fn render_annotations_canvas(
    bounds: VirtualDesktopBounds,
    items: &[ResolvedAnnotation],
) -> RgbaImage {
    let w = bounds.width.max(1) as u32;
    let h = bounds.height.max(1) as u32;
    let mut canvas = RgbaImage::from_pixel(w, h, Rgba([0, 0, 0, 0]));

    let spotlights: Vec<&ResolvedAnnotation> = items
        .iter()
        .filter(|it| it.kind == AnnotationKind::Spotlight)
        .collect();
    if !spotlights.is_empty() {
        let dim = Rgba([8, 12, 18, 145]);
        for px in canvas.pixels_mut() {
            *px = dim;
        }
        for sp in &spotlights {
            let lx = sp.x - bounds.left;
            let ly = sp.y - bounds.top;
            let pad = 6i32;
            let x0 = (lx - pad).max(0) as u32;
            let y0 = (ly - pad).max(0) as u32;
            let x1 = (lx + sp.width.max(32) + pad).clamp(0, w as i32) as u32;
            let y1 = (ly + sp.height.max(24) + pad).clamp(0, h as i32) as u32;
            for py in y0..y1 {
                for px in x0..x1 {
                    canvas.put_pixel(px, py, Rgba([0, 0, 0, 0]));
                }
            }
            draw_box_outline(
                &mut canvas,
                lx - pad,
                ly - pad,
                sp.width.max(32) + pad * 2,
                sp.height.max(24) + pad * 2,
                4,
                sp.color,
            );
        }
    }

    for item in items {
        let lx = item.x - bounds.left;
        let ly = item.y - bounds.top;
        match item.kind {
            AnnotationKind::Circle => {
                let rx = (item.width.max(44) / 2).max(18);
                let ry = (item.height.max(44) / 2).max(18);
                draw_ellipse_ring(&mut canvas, lx, ly, rx, ry, 5, item.color);
                if item.label.is_some() || item.step.is_some() {
                    draw_callout_pill(
                        &mut canvas,
                        lx - rx,
                        ly - ry - 30,
                        item.step,
                        item.label.as_deref(),
                        item.color,
                    );
                }
            }
            AnnotationKind::Box => {
                let bw = item.width.max(36);
                let bh = item.height.max(24);
                draw_box_outline(&mut canvas, lx, ly, bw, bh, 4, item.color);
                if item.label.is_some() || item.step.is_some() {
                    draw_callout_pill(
                        &mut canvas,
                        lx,
                        ly - 30,
                        item.step,
                        item.label.as_deref(),
                        item.color,
                    );
                }
            }
            AnnotationKind::Arrow => {
                let tx = item.to_x.unwrap_or(item.x + 80) - bounds.left;
                let ty = item.to_y.unwrap_or(item.y) - bounds.top;
                draw_arrow(&mut canvas, lx, ly, tx, ty, 4, item.color);
                if item.label.is_some() || item.step.is_some() {
                    draw_callout_pill(
                        &mut canvas,
                        lx,
                        ly - 30,
                        item.step,
                        item.label.as_deref(),
                        item.color,
                    );
                }
            }
            AnnotationKind::Callout => {
                draw_callout_pill(
                    &mut canvas,
                    lx,
                    ly,
                    item.step,
                    item.label.as_deref().or(Some("HERE")),
                    item.color,
                );
            }
            AnnotationKind::Spotlight => {
                if item.label.is_some() || item.step.is_some() {
                    draw_callout_pill(
                        &mut canvas,
                        lx,
                        ly - 34,
                        item.step,
                        item.label.as_deref(),
                        item.color,
                    );
                }
            }
        }
    }

    canvas
}

fn blend_pixel(canvas: &mut RgbaImage, x: i32, y: i32, src: Rgba<u8>) {
    if x < 0 || y < 0 || x >= canvas.width() as i32 || y >= canvas.height() as i32 {
        return;
    }
    let dst = *canvas.get_pixel(x as u32, y as u32);
    let sa = src[3] as f32 / 255.0;
    let da = dst[3] as f32 / 255.0;
    let out_a = sa + da * (1.0 - sa);
    if out_a <= 0.0001 {
        return;
    }
    let r = ((src[0] as f32 * sa + dst[0] as f32 * da * (1.0 - sa)) / out_a).round() as u8;
    let g = ((src[1] as f32 * sa + dst[1] as f32 * da * (1.0 - sa)) / out_a).round() as u8;
    let b = ((src[2] as f32 * sa + dst[2] as f32 * da * (1.0 - sa)) / out_a).round() as u8;
    let a = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
    canvas.put_pixel(x as u32, y as u32, Rgba([r, g, b, a]));
}

fn fill_rect(canvas: &mut RgbaImage, x: i32, y: i32, w: i32, h: i32, color: Rgba<u8>) {
    for py in y..(y + h) {
        for px in x..(x + w) {
            blend_pixel(canvas, px, py, color);
        }
    }
}

fn draw_box_outline(
    canvas: &mut RgbaImage,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    thickness: i32,
    color: Rgba<u8>,
) {
    let t = thickness.max(1);
    let halo = Rgba([10, 14, 20, 200]);
    fill_rect(canvas, x - 1, y - 1, w + 2, t + 2, halo);
    fill_rect(canvas, x - 1, y + h - t - 1, w + 2, t + 2, halo);
    fill_rect(canvas, x - 1, y - 1, t + 2, h + 2, halo);
    fill_rect(canvas, x + w - t - 1, y - 1, t + 2, h + 2, halo);

    fill_rect(canvas, x, y, w, t, color);
    fill_rect(canvas, x, y + h - t, w, t, color);
    fill_rect(canvas, x, y, t, h, color);
    fill_rect(canvas, x + w - t, y, t, h, color);
}

fn draw_ellipse_ring(
    canvas: &mut RgbaImage,
    cx: i32,
    cy: i32,
    rx: i32,
    ry: i32,
    thickness: i32,
    color: Rgba<u8>,
) {
    let rx_f = rx.max(4) as f32;
    let ry_f = ry.max(4) as f32;
    let half_t = (thickness.max(2) as f32) * 0.5;
    let pad = thickness + 2;
    for dy in -(ry + pad)..=(ry + pad) {
        for dx in -(rx + pad)..=(rx + pad) {
            let nx = dx as f32 / rx_f;
            let ny = dy as f32 / ry_f;
            let norm = (nx * nx + ny * ny).sqrt();
            let dist_px = (norm - 1.0).abs() * rx_f.min(ry_f);
            if dist_px <= half_t {
                blend_pixel(canvas, cx + dx, cy + dy, color);
            } else if dist_px <= half_t + 1.5 {
                let alpha = ((1.0 - (dist_px - half_t) / 1.5) * color[3] as f32) as u8;
                blend_pixel(
                    canvas,
                    cx + dx,
                    cy + dy,
                    Rgba([color[0], color[1], color[2], alpha]),
                );
            }
        }
    }
}

fn draw_thick_line(
    canvas: &mut RgbaImage,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    thickness: i32,
    color: Rgba<u8>,
) {
    let dx = (x1 - x0) as f32;
    let dy = (y1 - y0) as f32;
    let steps = dx.abs().max(dy.abs()).max(1.0) as i32;
    let r = (thickness / 2).max(1);
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let px = (x0 as f32 + dx * t).round() as i32;
        let py = (y0 as f32 + dy * t).round() as i32;
        for oy in -r..=r {
            for ox in -r..=r {
                if ox * ox + oy * oy <= r * r + 1 {
                    blend_pixel(canvas, px + ox, py + oy, color);
                }
            }
        }
    }
}

fn draw_arrow(
    canvas: &mut RgbaImage,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    thickness: i32,
    color: Rgba<u8>,
) {
    draw_thick_line(canvas, x0, y0, x1, y1, thickness, color);
    let angle = ((y1 - y0) as f32).atan2((x1 - x0) as f32);
    let head_len = 18.0_f32;
    let spread = 0.52_f32;
    let lx = x1 - (head_len * (angle - spread).cos()).round() as i32;
    let ly = y1 - (head_len * (angle - spread).sin()).round() as i32;
    let rx = x1 - (head_len * (angle + spread).cos()).round() as i32;
    let ry = y1 - (head_len * (angle + spread).sin()).round() as i32;
    draw_thick_line(canvas, x1, y1, lx, ly, thickness, color);
    draw_thick_line(canvas, x1, y1, rx, ry, thickness, color);
}

fn draw_callout_pill(
    canvas: &mut RgbaImage,
    raw_x: i32,
    raw_y: i32,
    step: Option<u32>,
    label: Option<&str>,
    accent: Rgba<u8>,
) {
    let text = match (step, label.map(str::trim).filter(|s| !s.is_empty())) {
        (Some(s), Some(l)) => format!("{s}. {l}"),
        (Some(s), None) => format!("STEP {s}"),
        (None, Some(l)) => l.to_string(),
        (None, None) => return,
    };
    let scale = 2i32;
    let char_w = 6 * scale;
    let text_w = (text.chars().count() as i32) * char_w;
    let pad_x = 10;
    let pad_y = 6;
    let pill_w = text_w + pad_x * 2;
    let pill_h = 7 * scale + pad_y * 2;

    let max_x = (canvas.width() as i32 - pill_w - 4).max(4);
    let max_y = (canvas.height() as i32 - pill_h - 4).max(4);
    let x = raw_x.clamp(4, max_x);
    let y = raw_y.clamp(4, max_y);

    fill_rect(canvas, x, y, pill_w, pill_h, Rgba([14, 18, 26, 232]));
    draw_box_outline(canvas, x, y, pill_w, pill_h, 2, accent);
    draw_text_5x7(
        canvas,
        x + pad_x,
        y + pad_y,
        &text,
        scale,
        Rgba([244, 248, 255, 255]),
    );
}

fn draw_text_5x7(
    canvas: &mut RgbaImage,
    start_x: i32,
    start_y: i32,
    text: &str,
    scale: i32,
    color: Rgba<u8>,
) {
    let mut cx = start_x;
    for ch in text.chars() {
        if let Some(rows) = glyph_5x7(ch.to_ascii_uppercase()) {
            for (ry, bits) in rows.iter().enumerate() {
                for rx in 0..5 {
                    if (bits >> (4 - rx)) & 1 == 1 {
                        for sy in 0..scale {
                            for sx in 0..scale {
                                blend_pixel(
                                    canvas,
                                    cx + rx * scale + sx,
                                    start_y + (ry as i32) * scale + sy,
                                    color,
                                );
                            }
                        }
                    }
                }
            }
        }
        cx += 6 * scale;
    }
}

fn glyph_5x7(ch: char) -> Option<[u8; 7]> {
    Some(match ch {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F],
        '3' => [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        'A' => [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'B' => [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        'D' => [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'G' => [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
        'H' => [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'J' => [0x07, 0x02, 0x02, 0x02, 0x12, 0x12, 0x0C],
        'K' => [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
        'L' => [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'N' => [0x11, 0x19, 0x15, 0x13, 0x11, 0x11, 0x11],
        'O' => [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'Q' => [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'U' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
        'V' => [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
        'W' => [0x11, 0x11, 0x11, 0x15, 0x15, 0x1B, 0x11],
        'X' => [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
        'Y' => [0x11, 0x11, 0x0A, 0x04, 0x04, 0x04, 0x04],
        'Z' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        ':' => [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '!' => [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
        '/' => [0x01, 0x02, 0x02, 0x04, 0x08, 0x08, 0x10],
        ' ' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Active Overlay State & Platform Driver
// ---------------------------------------------------------------------------

struct ActiveOverlayState {
    items: Vec<ResolvedAnnotation>,
    expires_at: Option<Instant>,
    dismiss_on_click: bool,
    revision: u64,
}

impl Default for ActiveOverlayState {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            expires_at: None,
            dismiss_on_click: true,
            revision: 0,
        }
    }
}

fn overlay_state() -> &'static Mutex<ActiveOverlayState> {
    static STATE: OnceLock<Mutex<ActiveOverlayState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(ActiveOverlayState::default()))
}

pub fn show_annotations(
    items: Vec<ResolvedAnnotation>,
    ttl_ms: u64,
    dismiss_on_click: bool,
) -> Result<Value, String> {
    let ttl = ttl_ms.clamp(500, MAX_TTL_MS);
    let expires_at = Instant::now() + Duration::from_millis(ttl);
    let count = items.len();
    {
        let mut st = overlay_state()
            .lock()
            .map_err(|_| "HUD overlay state poisoned".to_string())?;
        st.items = items;
        st.expires_at = Some(expires_at);
        st.dismiss_on_click = dismiss_on_click;
        st.revision = st.revision.wrapping_add(1);
    }

    #[cfg(all(windows, not(test)))]
    win_overlay::ensure_overlay_thread_started();

    Ok(json!({
        "ok": true,
        "op": "show",
        "active": count > 0,
        "count": count,
        "ttl_ms": ttl,
        "dismiss_on_click": dismiss_on_click,
        "capture_excluded": cfg!(windows),
        "platform": std::env::consts::OS,
    }))
}

pub fn clear_annotations() -> Result<Value, String> {
    let mut st = overlay_state()
        .lock()
        .map_err(|_| "HUD overlay state poisoned".to_string())?;
    let cleared = st.items.len();
    st.items.clear();
    st.expires_at = None;
    st.revision = st.revision.wrapping_add(1);
    Ok(json!({
        "ok": true,
        "op": "clear",
        "cleared": cleared,
        "active": false,
    }))
}

pub fn hud_status() -> Value {
    let mut st = overlay_state().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(exp) = st.expires_at {
        if Instant::now() >= exp {
            st.items.clear();
            st.expires_at = None;
            st.revision = st.revision.wrapping_add(1);
        }
    }
    let remaining_ms = st
        .expires_at
        .map(|e| e.saturating_duration_since(Instant::now()).as_millis() as u64)
        .unwrap_or(0);
    json!({
        "ok": true,
        "op": "status",
        "enabled": is_hud_annotations_enabled(),
        "active": !st.items.is_empty(),
        "count": st.items.len(),
        "remaining_ms": remaining_ms,
        "dismiss_on_click": st.dismiss_on_click,
        "capture_excluded": cfg!(windows),
        "platform": std::env::consts::OS,
    })
}

#[cfg(windows)]
#[allow(dead_code)]
mod win_overlay {
    use super::*;
    use std::ffi::c_void;
    use std::sync::Once;
    use std::thread;

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{
        COLORREF, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM,
    };
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
        SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
        BLENDFUNCTION, DIB_RGB_COLORS, HGDIOBJ,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_ESCAPE, VK_LBUTTON};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetCursorPos, PeekMessageW,
        RegisterClassW, SetWindowDisplayAffinity, ShowWindow, TranslateMessage,
        UpdateLayeredWindow, HMENU, MSG, PM_REMOVE, SW_HIDE, SW_SHOWNOACTIVATE, ULW_ALPHA,
        WINDOW_DISPLAY_AFFINITY, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };

    const WDA_EXCLUDEFROMCAPTURE_VAL: u32 = 0x0000_0011;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> *mut c_void;
    }

    static START_ONCE: Once = Once::new();

    pub fn ensure_overlay_thread_started() {
        START_ONCE.call_once(|| {
            let _ = thread::Builder::new()
                .name("rhm-hud-overlay".to_string())
                .spawn(overlay_thread_main);
        });
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    fn overlay_thread_main() {
        unsafe {
            let _dpi = crate::gui_safety::DpiAwarenessGuard::enter();
            let hinst = HINSTANCE(GetModuleHandleW(std::ptr::null()));
            let class_name: Vec<u16> = "RhmHudOverlayWindow\0".encode_utf16().collect();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wnd_proc),
                hInstance: hinst,
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            let bounds = virtual_desktop_bounds();
            let ex_style = WS_EX_LAYERED
                | WS_EX_TRANSPARENT
                | WS_EX_TOPMOST
                | WS_EX_TOOLWINDOW
                | WS_EX_NOACTIVATE;

            let Ok(hwnd) = CreateWindowExW(
                ex_style,
                PCWSTR(class_name.as_ptr()),
                PCWSTR::null(),
                WS_POPUP,
                bounds.left,
                bounds.top,
                bounds.width.max(1),
                bounds.height.max(1),
                HWND::default(),
                HMENU::default(),
                hinst,
                None,
            ) else {
                return;
            };

            let _ =
                SetWindowDisplayAffinity(hwnd, WINDOW_DISPLAY_AFFINITY(WDA_EXCLUDEFROMCAPTURE_VAL));

            let mut last_rev = u64::MAX;
            let mut prev_lbutton_down = false;

            loop {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, hwnd, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                let esc_down = (GetAsyncKeyState(VK_ESCAPE.0 as i32) as u16 & 0x8000) != 0;
                let lbtn_down = (GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000) != 0;
                let click_edge = lbtn_down && !prev_lbutton_down;
                prev_lbutton_down = lbtn_down;

                let mut snapshot: Option<(u64, Vec<ResolvedAnnotation>)> = None;
                if let Ok(mut st) = overlay_state().lock() {
                    let expired = st.expires_at.is_some_and(|exp| Instant::now() >= exp);
                    let mut dismissed = esc_down || expired || !is_hud_annotations_enabled();
                    if !dismissed && click_edge && st.dismiss_on_click && !st.items.is_empty() {
                        let mut pt = POINT::default();
                        if GetCursorPos(&mut pt).is_ok()
                            && st.items.iter().any(|it| it.contains_point(pt.x, pt.y))
                        {
                            dismissed = true;
                        }
                    }
                    if dismissed && !st.items.is_empty() {
                        st.items.clear();
                        st.expires_at = None;
                        st.revision = st.revision.wrapping_add(1);
                    }
                    if st.revision != last_rev {
                        snapshot = Some((st.revision, st.items.clone()));
                    }
                }

                if let Some((rev, items)) = snapshot {
                    last_rev = rev;
                    if items.is_empty() {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    } else {
                        let cur_bounds = virtual_desktop_bounds();
                        let img = render_annotations_canvas(cur_bounds, &items);
                        let bgra = rgba_to_premultiplied_bgra(&img);
                        paint_layered_window(hwnd, cur_bounds, &bgra);
                        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    }
                }

                thread::sleep(Duration::from_millis(25));
            }
        }
    }

    unsafe fn paint_layered_window(hwnd: HWND, bounds: VirtualDesktopBounds, bgra: &[u8]) {
        let w = bounds.width.max(1);
        let h = bounds.height.max(1);
        let screen_dc = GetDC(HWND::default());
        let mem_dc = CreateCompatibleDC(screen_dc);

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits_ptr: *mut c_void = std::ptr::null_mut();
        if let Ok(hbmp) = CreateDIBSection(
            mem_dc,
            &bmi,
            DIB_RGB_COLORS,
            &mut bits_ptr,
            HANDLE::default(),
            0,
        ) {
            if !bits_ptr.is_null() {
                let dst = std::slice::from_raw_parts_mut(bits_ptr as *mut u8, bgra.len());
                dst.copy_from_slice(bgra);
            }
            let hbmp_obj = HGDIOBJ(hbmp.0);
            let old = SelectObject(mem_dc, hbmp_obj);
            let dst_pt = POINT {
                x: bounds.left,
                y: bounds.top,
            };
            let size = SIZE { cx: w, cy: h };
            let src_pt = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let _ = UpdateLayeredWindow(
                hwnd,
                screen_dc,
                Some(&dst_pt),
                Some(&size),
                mem_dc,
                Some(&src_pt),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            let _ = SelectObject(mem_dc, old);
            let _ = DeleteObject(hbmp_obj);
        }

        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(HWND::default(), screen_dc);
    }
}

// ---------------------------------------------------------------------------
// MCP Tool Contract (`gui_annotate`)
// ---------------------------------------------------------------------------

pub fn gui_annotate_tool_definitions() -> Vec<ToolDefinition> {
    vec![ToolDefinition {
        name: "gui_annotate",
        description: "Draw non-intrusive, click-through on-screen visual annotations (circles, boxes, arrows, callouts, spotlight) over the live desktop to guide the user. Automatically excluded from screen capture (WDA_EXCLUDEFROMCAPTURE) and auto-dismissed on TTL, Esc, or target click.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "op": {
                    "type": "string",
                    "enum": ["show", "step", "clear", "status"],
                    "description": "Operation: 'show' displays annotations, 'step' displays a single numbered callout/badge step, 'clear' hides them immediately, 'status' returns current overlay state."
                },
                "step": {
                    "type": "integer",
                    "description": "Step number for op='step'."
                },
                "label": {
                    "type": "string",
                    "description": "Step label text for op='step'."
                },
                "text": {
                    "type": "string",
                    "description": "Alias for 'label' when op='step'."
                },
                "kind": {
                    "type": "string",
                    "enum": ["circle", "box", "arrow", "callout", "spotlight"],
                    "description": "Optional annotation kind for op='step' (default 'callout')."
                },
                "ref": {
                    "type": "string",
                    "description": "Optional UIA snapshot ref (@s<rev>:e<idx>) for op='step'."
                },
                "x": {
                    "type": "integer",
                    "description": "Physical X coordinate for op='step'."
                },
                "y": {
                    "type": "integer",
                    "description": "Physical Y coordinate for op='step'."
                },
                "width": {
                    "type": "integer",
                    "description": "Optional width for op='step'."
                },
                "height": {
                    "type": "integer",
                    "description": "Optional height for op='step'."
                },
                "radius": {
                    "type": "integer",
                    "description": "Optional radius for op='step' (sets width and height to 2*radius)."
                },
                "color": {
                    "type": "string",
                    "description": "Optional color (#RRGGBB, #RRGGBBAA, or named color) for op='step'."
                },
                "items": {
                    "type": "array",
                    "description": "Annotations to display when op='show'.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "kind": {
                                "type": "string",
                                "enum": ["circle", "box", "arrow", "callout", "spotlight"]
                            },
                            "ref": {
                                "type": "string",
                                "description": "Optional UIA snapshot ref (@s<rev>:e<idx>) resolved automatically to physical coordinates."
                            },
                            "x": { "type": "integer" },
                            "y": { "type": "integer" },
                            "width": { "type": "integer" },
                            "height": { "type": "integer" },
                            "to_x": { "type": "integer" },
                            "to_y": { "type": "integer" },
                            "label": { "type": "string" },
                            "step": { "type": "integer" },
                            "color": { "type": "string" }
                        },
                        "required": ["kind"]
                    }
                },
                "ttl_ms": {
                    "type": "integer",
                    "description": "Auto-dismiss timeout in milliseconds (default 10000, max 60000)."
                },
                "dismiss_on_click": {
                    "type": "boolean",
                    "description": "Automatically clear annotations when the user clicks inside a highlighted target (default true)."
                }
            },
            "required": ["op"],
            "additionalProperties": false
        }),
    }]
}

fn parse_annotation_item(item_val: &Value) -> Result<ResolvedAnnotation, String> {
    let kind_str = item_val
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| "annotation item missing 'kind'".to_string())?;
    let kind = AnnotationKind::parse(kind_str)?;

    let (mut x, mut y, mut width, mut height) = (
        item_val.get("x").and_then(Value::as_i64).map(|v| v as i32),
        item_val.get("y").and_then(Value::as_i64).map(|v| v as i32),
        item_val
            .get("width")
            .and_then(Value::as_i64)
            .map(|v| v as i32),
        item_val
            .get("height")
            .and_then(Value::as_i64)
            .map(|v| v as i32),
    );

    if let Some(radius) = item_val.get("radius").and_then(Value::as_i64) {
        let diam = (radius.max(1) * 2) as i32;
        width.get_or_insert(diam);
        height.get_or_insert(diam);
    }

    if let Some(ref_id) = item_val
        .get("ref")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let el = crate::uia_snapshot::resolve_ref(ref_id)
            .map_err(|e| format!("{}: {}", e.code(), e.message()))?;
        let w = el.width.max(24);
        let h = el.height.max(24);
        if kind == AnnotationKind::Circle {
            x = Some(el.x);
            y = Some(el.y);
        } else {
            x = Some(el.x - w / 2);
            y = Some(el.y - h / 2);
        }
        width = Some(w);
        height = Some(h);
    }

    let px = x.ok_or_else(|| {
        "annotation item requires either 'ref' or physical 'x' and 'y' coordinates".to_string()
    })?;
    let py = y.ok_or_else(|| {
        "annotation item requires either 'ref' or physical 'x' and 'y' coordinates".to_string()
    })?;

    Ok(ResolvedAnnotation {
        kind,
        x: px,
        y: py,
        width: width.unwrap_or(80),
        height: height.unwrap_or(40),
        to_x: item_val
            .get("to_x")
            .and_then(Value::as_i64)
            .map(|v| v as i32),
        to_y: item_val
            .get("to_y")
            .and_then(Value::as_i64)
            .map(|v| v as i32),
        label: item_val
            .get("label")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        step: item_val
            .get("step")
            .and_then(Value::as_u64)
            .map(|v| v as u32),
        color: parse_color(item_val.get("color").and_then(Value::as_str)),
    })
}

fn parse_step_item(args: &Value) -> Result<ResolvedAnnotation, String> {
    let mut item = json!({
        "kind": args.get("kind").and_then(Value::as_str).unwrap_or("callout"),
    });
    let obj = item.as_object_mut().unwrap();
    for key in [
        "ref", "x", "y", "width", "height", "radius", "to_x", "to_y", "step", "color",
    ] {
        if let Some(val) = args.get(key) {
            if !val.is_null() {
                obj.insert(key.to_string(), val.clone());
            }
        }
    }
    let label = args
        .get("label")
        .and_then(Value::as_str)
        .or_else(|| args.get("text").and_then(Value::as_str));
    if let Some(l) = label {
        obj.insert("label".to_string(), json!(l));
    }
    parse_annotation_item(&item)
}

pub fn tool_gui_annotate(_policy: &NodePolicy, args: &Value) -> Result<Value, String> {
    let op = args
        .get("op")
        .and_then(Value::as_str)
        .unwrap_or("status")
        .trim()
        .to_ascii_lowercase();

    match op.as_str() {
        "status" => Ok(hud_status()),
        "clear" => clear_annotations(),
        "show" => {
            if !is_hud_annotations_enabled() {
                return Err(
                    "HUD_ANNOTATIONS_DISABLED: on-screen annotations are disabled in settings."
                        .to_string(),
                );
            }
            let raw_items = args.get("items").and_then(Value::as_array).ok_or_else(|| {
                "gui_annotate(op='show') requires a non-empty 'items' array".to_string()
            })?;
            if raw_items.is_empty() {
                return Err("gui_annotate(op='show') requires at least one item".to_string());
            }

            let mut resolved = Vec::with_capacity(raw_items.len());
            for item_val in raw_items {
                resolved.push(parse_annotation_item(item_val)?);
            }

            let ttl_ms = args
                .get("ttl_ms")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_TTL_MS);
            let dismiss_on_click = args
                .get("dismiss_on_click")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            show_annotations(resolved, ttl_ms, dismiss_on_click)
        }
        "step" => {
            if !is_hud_annotations_enabled() {
                return Err(
                    "HUD_ANNOTATIONS_DISABLED: on-screen annotations are disabled in settings."
                        .to_string(),
                );
            }
            let resolved = if let Some(raw_items) = args.get("items").and_then(Value::as_array) {
                if raw_items.is_empty() {
                    return Err(
                        "gui_annotate(op='step') 'items' array must not be empty".to_string()
                    );
                }
                let mut items = Vec::with_capacity(raw_items.len());
                for item_val in raw_items {
                    items.push(parse_annotation_item(item_val)?);
                }
                items
            } else {
                vec![parse_step_item(args)?]
            };

            let ttl_ms = args
                .get("ttl_ms")
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_TTL_MS);
            let dismiss_on_click = args
                .get("dismiss_on_click")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let mut res = show_annotations(resolved, ttl_ms, dismiss_on_click)?;
            if let Some(obj) = res.as_object_mut() {
                obj.insert("op".to_string(), json!("step"));
            }
            Ok(res)
        }
        other => Err(format!(
            "invalid op '{other}'; expected 'show', 'step', 'clear', or 'status'"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_bounds() -> VirtualDesktopBounds {
        VirtualDesktopBounds {
            left: 0,
            top: 0,
            width: 320,
            height: 200,
        }
    }

    #[test]
    fn color_parser_handles_hex_named_and_fallback() {
        assert_eq!(parse_color(Some("#FF3B30")), Rgba([255, 59, 48, 255]));
        assert_eq!(parse_color(Some("#00E0FF80")), Rgba([0, 224, 255, 128]));
        assert_eq!(parse_color(Some("green")), Rgba([48, 209, 88, 255]));
        assert_eq!(parse_color(Some("invalid")), Rgba([0, 224, 255, 255]));
        assert_eq!(parse_color(None), Rgba([0, 224, 255, 255]));
    }

    #[test]
    fn premultiplied_bgra_scales_channels_correctly() {
        let mut img = RgbaImage::new(2, 1);
        img.put_pixel(0, 0, Rgba([200, 100, 50, 255]));
        img.put_pixel(1, 0, Rgba([200, 100, 50, 128]));
        let bgra = rgba_to_premultiplied_bgra(&img);
        assert_eq!(&bgra[0..4], &[50, 100, 200, 255]);
        assert_eq!(bgra[7], 128);
        assert!(bgra[6] >= 99 && bgra[6] <= 101);
        assert!(bgra[5] >= 49 && bgra[5] <= 51);
    }

    #[test]
    fn renderer_draws_all_primitives_onto_canvas() {
        let items = vec![
            ResolvedAnnotation {
                kind: AnnotationKind::Spotlight,
                x: 20,
                y: 20,
                width: 60,
                height: 40,
                to_x: None,
                to_y: None,
                label: Some("FOCUS".to_string()),
                step: Some(1),
                color: parse_color(Some("yellow")),
            },
            ResolvedAnnotation {
                kind: AnnotationKind::Circle,
                x: 160,
                y: 100,
                width: 50,
                height: 50,
                to_x: None,
                to_y: None,
                label: Some("CLICK".to_string()),
                step: Some(2),
                color: parse_color(Some("red")),
            },
            ResolvedAnnotation {
                kind: AnnotationKind::Box,
                x: 220,
                y: 30,
                width: 70,
                height: 36,
                to_x: None,
                to_y: None,
                label: None,
                step: None,
                color: parse_color(Some("cyan")),
            },
            ResolvedAnnotation {
                kind: AnnotationKind::Arrow,
                x: 110,
                y: 160,
                width: 10,
                height: 10,
                to_x: Some(190),
                to_y: Some(160),
                label: None,
                step: None,
                color: parse_color(Some("green")),
            },
            ResolvedAnnotation {
                kind: AnnotationKind::Callout,
                x: 10,
                y: 150,
                width: 80,
                height: 30,
                to_x: None,
                to_y: None,
                label: Some("DONE".to_string()),
                step: None,
                color: parse_color(Some("orange")),
            },
        ];

        let canvas = render_annotations_canvas(test_bounds(), &items);
        assert_eq!(canvas.dimensions(), (320, 200));
        assert_eq!(canvas.get_pixel(50, 40)[3], 0);
        assert!(canvas.get_pixel(315, 195)[3] > 100);
        assert!(canvas.get_pixel(150, 160)[3] > 200);
    }

    #[test]
    fn tool_schema_and_lifecycle_work() {
        let defs = gui_annotate_tool_definitions();
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].name, "gui_annotate");

        set_hud_annotations_enabled(true);
        let _ = clear_annotations().unwrap();
        assert_eq!(hud_status()["active"], false);

        let shown = show_annotations(
            vec![ResolvedAnnotation {
                kind: AnnotationKind::Callout,
                x: 40,
                y: 40,
                width: 60,
                height: 30,
                to_x: None,
                to_y: None,
                label: Some("HI".to_string()),
                step: Some(1),
                color: parse_color(None),
            }],
            5_000,
            true,
        )
        .unwrap();
        assert_eq!(shown["active"], true);
        assert_eq!(hud_status()["count"], 1);

        let cleared = clear_annotations().unwrap();
        assert_eq!(cleared["cleared"], 1);
        assert_eq!(hud_status()["active"], false);
    }
}
