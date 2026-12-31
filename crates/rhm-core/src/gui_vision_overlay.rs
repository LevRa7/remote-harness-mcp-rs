use image::imageops::{resize, FilterType};
use image::{DynamicImage, GenericImageView, Rgba, RgbaImage};
use serde::{Deserialize, Serialize};

pub const VLM_MAX_WIDTH: u32 = 1280;
pub const VLM_MAX_HEIGHT: u32 = 720;
pub const RULER_MARGIN_PX: u32 = 42;
pub const ZOOM_CROP_WIDTH: u32 = 400;
pub const ZOOM_CROP_HEIGHT: u32 = 260;
pub const ZOOM_SCALE: u32 = 2;
pub const FRAME_THUMB_WIDTH: usize = 32;
pub const FRAME_THUMB_HEIGHT: usize = 18;
pub const FRAME_THUMB_LEN: usize = FRAME_THUMB_WIDTH * FRAME_THUMB_HEIGHT;

const BG_COLOR: Rgba<u8> = Rgba([18, 22, 28, 255]);
const BORDER_COLOR: Rgba<u8> = Rgba([72, 84, 102, 255]);
const TICK_MAJOR_COLOR: Rgba<u8> = Rgba([180, 194, 214, 255]);
const TICK_MINOR_COLOR: Rgba<u8> = Rgba([96, 110, 130, 255]);
const LABEL_COLOR: Rgba<u8> = Rgba([226, 234, 246, 255]);
const HIGHLIGHT_COLOR: Rgba<u8> = Rgba([255, 196, 64, 255]);
const GRID_MAJOR_COLOR: Rgba<u8> = Rgba([0, 224, 255, 115]);
const GRID_MINOR_COLOR: Rgba<u8> = Rgba([0, 200, 255, 55]);
const GRID_BADGE_BG: Rgba<u8> = Rgba([12, 16, 22, 165]);
const GRID_BADGE_FG: Rgba<u8> = Rgba([255, 236, 128, 255]);
const CLICK_MARKER_COLOR: Rgba<u8> = Rgba([255, 56, 56, 255]);
const CLICK_MARKER_HALO: Rgba<u8> = Rgba([255, 255, 255, 230]);

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct PhysicalRegion {
    pub origin_x: i32,
    pub origin_y: i32,
    pub width_px: u32,
    pub height_px: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZoomResult {
    pub center_x: i32,
    pub center_y: i32,
    pub crop_region: PhysicalRegion,
    pub scale: u32,
    pub output_width: u32,
    pub output_height: u32,
    pub ruler_margin_px: u32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct PixelDiffSummary {
    pub changed_ratio: f32,
    pub mean_abs_diff: f32,
    pub is_zero_diff: bool,
}

pub fn cap_for_vlm(img: &DynamicImage) -> DynamicImage {
    cap_to_bounds(img, VLM_MAX_WIDTH, VLM_MAX_HEIGHT)
}

/// Fast downscale helper for both VLM snapshots and continuous Realtime/Live video streams.
/// Uses a direct fixed-point bilinear downscale over raw slices for RGBA8/RGB8 images
/// (much faster than `image::imageops::resize` in debug builds while keeping UI text crisp).
pub fn cap_to_bounds(img: &DynamicImage, max_w: u32, max_h: u32) -> DynamicImage {
    let (w, h) = img.dimensions();
    if w <= max_w && h <= max_h {
        return img.clone();
    }
    let scale_w = max_w as f64 / w as f64;
    let scale_h = max_h as f64 / h as f64;
    let scale = scale_w.min(scale_h);
    let target_w = ((w as f64 * scale).round() as u32).clamp(1, max_w);
    let target_h = ((h as f64 * scale).round() as u32).clamp(1, max_h);

    if let Some(rgba) = img.as_rgba8() {
        return DynamicImage::ImageRgba8(fast_bilinear_downscale_bytes(
            rgba.as_raw(),
            w,
            h,
            4,
            target_w,
            target_h,
        ));
    }
    if let Some(rgb) = img.as_rgb8() {
        return DynamicImage::ImageRgba8(fast_bilinear_downscale_bytes(
            rgb.as_raw(),
            w,
            h,
            3,
            target_w,
            target_h,
        ));
    }
    DynamicImage::ImageRgba8(resize(img, target_w, target_h, FilterType::Triangle))
}

/// Fixed-point bilinear downscale from raw RGB(3) or RGBA(4) bytes directly into an `RgbaImage`.
/// Avoids generic `GenericImageView::get_pixel` dispatch and float buffer allocations in `imageops::resize`.
fn fast_bilinear_downscale_bytes(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    src_channels: usize,
    dst_w: u32,
    dst_h: u32,
) -> RgbaImage {
    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let src_stride = sw * src_channels;
    let mut dst = vec![255u8; dw * dh * 4];

    let max_x = sw.saturating_sub(1);
    let max_y = sh.saturating_sub(1);

    // Precompute horizontal source indices and 8-bit fractional weights once.
    let mut x_map: Vec<(usize, usize, u32)> = Vec::with_capacity(dw);
    for dx in 0..dw {
        let fx = ((((dx as u64) * (sw as u64)) << 8) + ((sw as u64) << 7)) / (dw as u64);
        let fx = fx.saturating_sub(128);
        let x0 = ((fx >> 8) as usize).min(max_x);
        let x1 = (x0 + 1).min(max_x);
        let wx = (fx & 0xff) as u32;
        x_map.push((x0 * src_channels, x1 * src_channels, wx));
    }

    for dy in 0..dh {
        let fy = ((((dy as u64) * (sh as u64)) << 8) + ((sh as u64) << 7)) / (dh as u64);
        let fy = fy.saturating_sub(128);
        let y0 = ((fy >> 8) as usize).min(max_y);
        let y1 = (y0 + 1).min(max_y);
        let wy = (fy & 0xff) as u32;
        let inv_wy = 256 - wy;

        let row0 = &src[y0 * src_stride..(y0 + 1) * src_stride];
        let row1 = &src[y1 * src_stride..(y1 + 1) * src_stride];
        let dst_row = &mut dst[dy * dw * 4..(dy + 1) * dw * 4];

        for (dx, &(ox0, ox1, wx)) in x_map.iter().enumerate() {
            let inv_wx = 256 - wx;
            let w00 = inv_wx * inv_wy;
            let w10 = wx * inv_wy;
            let w01 = inv_wx * wy;
            let w11 = wx * wy;
            let out = dx * 4;
            for c in 0..3 {
                let p00 = row0[ox0 + c] as u32;
                let p10 = row0[ox1 + c] as u32;
                let p01 = row1[ox0 + c] as u32;
                let p11 = row1[ox1 + c] as u32;
                dst_row[out + c] =
                    ((p00 * w00 + p10 * w10 + p01 * w01 + p11 * w11 + 32768) >> 16) as u8;
            }
            dst_row[out + 3] = 255;
        }
    }

    RgbaImage::from_raw(dst_w, dst_h, dst).expect("valid bilinear dst buffer")
}

pub fn add_external_coordinate_ruler(img: &DynamicImage, region: PhysicalRegion) -> DynamicImage {
    add_external_coordinate_ruler_with_highlight(img, region, None, None)
}

/// Draws both the 4-edge external ruler AND a semi-transparent coordinate grid directly
/// over the screen image with `x,y` intersection labels.
pub fn add_coordinate_grid_and_ruler(img: &DynamicImage, region: PhysicalRegion) -> DynamicImage {
    add_coordinate_grid_and_ruler_with_marker(img, region, None)
}

/// Same as `add_coordinate_grid_and_ruler`, plus an optional red crosshair marker at
/// `last_click` (in `region` coordinates) so Live models see exactly where their last
/// click landed and can self-correct immediately.
pub fn add_coordinate_grid_and_ruler_with_marker(
    img: &DynamicImage,
    region: PhysicalRegion,
    last_click: Option<(i32, i32)>,
) -> DynamicImage {
    let mut canvas = add_external_coordinate_ruler_with_highlight(
        img,
        region,
        last_click.map(|(x, _)| x),
        last_click.map(|(_, y)| y),
    )
    .into_rgba8();
    let (src_w, src_h) = img.dimensions();
    if src_w == 0 || src_h == 0 {
        return DynamicImage::ImageRgba8(canvas);
    }

    let inner_left = RULER_MARGIN_PX;
    let inner_top = RULER_MARGIN_PX;
    let inner_right = RULER_MARGIN_PX + src_w;
    let inner_bottom = RULER_MARGIN_PX + src_h;

    let mut major_xs: Vec<(u32, i64)> = Vec::new();
    let mut major_ys: Vec<(u32, i64)> = Vec::new();

    // Vertical grid lines aligned with horizontal ruler ticks.
    let span_x = region.width_px as f64;
    let step_x = choose_tick_step(region.width_px, src_w);
    let first_tick_x = ceil_to_step(region.origin_x, step_x);
    let end_x = region.origin_x as i64 + region.width_px as i64;
    let mut coord_x = first_tick_x as i64;
    while coord_x <= end_x {
        let rel = (coord_x - region.origin_x as i64) as f64;
        let px_offset = ((rel / span_x.max(1.0)) * src_w as f64).round() as u32;
        if px_offset > 0 && px_offset < src_w {
            let cx = inner_left + px_offset;
            let is_major = coord_x % (step_x as i64 * 2) == 0 || step_x >= 200;
            if is_major {
                major_xs.push((cx, coord_x));
                for y in inner_top..inner_bottom {
                    blend_pixel(&mut canvas, cx, y, GRID_MAJOR_COLOR);
                }
            } else {
                for y in (inner_top..inner_bottom).step_by(2) {
                    blend_pixel(&mut canvas, cx, y, GRID_MINOR_COLOR);
                }
            }
        }
        coord_x += step_x as i64;
    }

    // Horizontal grid lines aligned with vertical ruler ticks.
    let span_y = region.height_px as f64;
    let step_y = choose_tick_step(region.height_px, src_h);
    let first_tick_y = ceil_to_step(region.origin_y, step_y);
    let end_y = region.origin_y as i64 + region.height_px as i64;
    let mut coord_y = first_tick_y as i64;
    while coord_y <= end_y {
        let rel = (coord_y - region.origin_y as i64) as f64;
        let py_offset = ((rel / span_y.max(1.0)) * src_h as f64).round() as u32;
        if py_offset > 0 && py_offset < src_h {
            let cy = inner_top + py_offset;
            let is_major = coord_y % (step_y as i64 * 2) == 0 || step_y >= 200;
            if is_major {
                major_ys.push((cy, coord_y));
                for x in inner_left..inner_right {
                    blend_pixel(&mut canvas, x, cy, GRID_MAJOR_COLOR);
                }
            } else {
                for x in (inner_left..inner_right).step_by(2) {
                    blend_pixel(&mut canvas, x, cy, GRID_MINOR_COLOR);
                }
            }
        }
        coord_y += step_y as i64;
    }

    // Compact `x,y` coordinate badges at major grid intersections for instant reading.
    for &(cx, vx) in &major_xs {
        for &(cy, vy) in &major_ys {
            let label = format!("{vx},{vy}");
            let lw = measure_text_width(&label);
            let bx = cx + 3;
            let by = cy + 3;
            if bx + lw + 2 < inner_right && by + 9 < inner_bottom {
                for yy in by.saturating_sub(1)..=(by + 7).min(inner_bottom - 1) {
                    for xx in bx.saturating_sub(1)..=(bx + lw + 1).min(inner_right - 1) {
                        blend_pixel(&mut canvas, xx, yy, GRID_BADGE_BG);
                    }
                }
                draw_text(&mut canvas, bx, by, &label, GRID_BADGE_FG);
            }
        }
    }

    // Draw bright red crosshair at last_click so the model sees exact click feedback.
    if let Some((lx, ly)) = last_click {
        let rel_x = (lx as i64 - region.origin_x as i64).clamp(0, region.width_px as i64) as f64;
        let rel_y = (ly as i64 - region.origin_y as i64).clamp(0, region.height_px as i64) as f64;
        let mx = inner_left + ((rel_x / span_x.max(1.0)) * src_w as f64).round() as u32;
        let my = inner_top + ((rel_y / span_y.max(1.0)) * src_h as f64).round() as u32;
        let radius = 12i32;
        for d in -radius..=radius {
            let px = (mx as i32 + d).clamp(inner_left as i32, (inner_right - 1) as i32) as u32;
            let py = (my as i32 + d).clamp(inner_top as i32, (inner_bottom - 1) as i32) as u32;
            if my > inner_top && my + 1 < inner_bottom {
                canvas.put_pixel(px, my - 1, CLICK_MARKER_HALO);
                canvas.put_pixel(px, my + 1, CLICK_MARKER_HALO);
                canvas.put_pixel(px, my, CLICK_MARKER_COLOR);
            }
            if mx > inner_left && mx + 1 < inner_right {
                canvas.put_pixel(mx - 1, py, CLICK_MARKER_HALO);
                canvas.put_pixel(mx + 1, py, CLICK_MARKER_HALO);
                canvas.put_pixel(mx, py, CLICK_MARKER_COLOR);
            }
        }
    }

    DynamicImage::ImageRgba8(canvas)
}

/// Draws a borderless 0..1000 coordinate grid (10x10 lines every 100 units) with bold
/// 2x-scaled (10x14 px) high-contrast labels directly over the screen image, plus an
/// optional bright red '+' crosshair at `last_click_norm` (in 0..1000 coordinates).
///
/// Designed specifically for Live/Realtime video streams (e.g. Gemini Live 768x768 encoder):
/// - Zero outer border => image edges are exact 0 and 1000 (no border-offset drift).
/// - 2x-scaled bold labels => crisp and readable even after video-stream downscaling.
/// - Native 0..1000 space => matches Gemini Live's native normalized coordinate system 1:1.
pub fn add_normalized_1000_live_grid(
    img: &DynamicImage,
    last_click_norm: Option<(i32, i32)>,
) -> DynamicImage {
    let mut canvas = img.as_rgba8().cloned().unwrap_or_else(|| img.to_rgba8());
    let (w, h) = canvas.dimensions();
    if w < 100 || h < 100 {
        return DynamicImage::ImageRgba8(canvas);
    }

    // 10x10 grid lines at 100, 200, ..., 900.
    for step in 1..10i32 {
        let val = step * 100;
        let is_major = step % 2 == 0;
        let cx = ((val as f64 / 1000.0) * w as f64).round() as u32;
        let cy = ((val as f64 / 1000.0) * h as f64).round() as u32;

        if cx > 0 && cx < w {
            if is_major {
                for y in 0..h {
                    blend_pixel(&mut canvas, cx, y, GRID_MAJOR_COLOR);
                }
            } else {
                for y in (0..h).step_by(2) {
                    blend_pixel(&mut canvas, cx, y, GRID_MINOR_COLOR);
                }
            }
            // Bold 2x top-edge X label
            let lbl = format!("{val}");
            let lw = measure_text_width_scaled(&lbl, 2);
            let bx = cx.saturating_sub(lw / 2).min(w.saturating_sub(lw + 4));
            draw_pill_text(&mut canvas, bx, 4, &lbl, 2, GRID_BADGE_BG, GRID_BADGE_FG);
        }

        if cy > 0 && cy < h {
            if is_major {
                for x in 0..w {
                    blend_pixel(&mut canvas, x, cy, GRID_MAJOR_COLOR);
                }
            } else {
                for x in (0..w).step_by(2) {
                    blend_pixel(&mut canvas, x, cy, GRID_MINOR_COLOR);
                }
            }
            // Bold 2x left-edge Y label
            let lbl = format!("{val}");
            let by = cy.saturating_sub(7).min(h.saturating_sub(18));
            draw_pill_text(&mut canvas, 4, by, &lbl, 2, GRID_BADGE_BG, GRID_BADGE_FG);
        }
    }

    // Major intersection `x,y` labels at 200, 400, 600, 800 (2x scale, readable at 768px).
    for sx in [200i32, 400, 600, 800] {
        let cx = ((sx as f64 / 1000.0) * w as f64).round() as u32;
        for sy in [200i32, 400, 600, 800] {
            let cy = ((sy as f64 / 1000.0) * h as f64).round() as u32;
            let lbl = format!("{sx},{sy}");
            let lw = measure_text_width_scaled(&lbl, 2);
            let bx = (cx + 4).min(w.saturating_sub(lw + 4));
            let by = (cy + 4).min(h.saturating_sub(18));
            draw_pill_text(&mut canvas, bx, by, &lbl, 2, GRID_BADGE_BG, GRID_BADGE_FG);
        }
    }

    // Bright red '+' crosshair at last_click_norm (0..1000) for immediate visual feedback.
    if let Some((nx, ny)) = last_click_norm {
        let mx = ((nx.clamp(0, 1000) as f64 / 1000.0) * (w - 1) as f64).round() as u32;
        let my = ((ny.clamp(0, 1000) as f64 / 1000.0) * (h - 1) as f64).round() as u32;
        let radius = 16i32;
        for d in -radius..=radius {
            let px = (mx as i32 + d).clamp(0, (w - 1) as i32) as u32;
            let py = (my as i32 + d).clamp(0, (h - 1) as i32) as u32;
            if my > 0 && my + 1 < h {
                canvas.put_pixel(px, my - 1, CLICK_MARKER_HALO);
                canvas.put_pixel(px, my + 1, CLICK_MARKER_HALO);
                canvas.put_pixel(px, my, CLICK_MARKER_COLOR);
            }
            if mx > 0 && mx + 1 < w {
                canvas.put_pixel(mx - 1, py, CLICK_MARKER_HALO);
                canvas.put_pixel(mx + 1, py, CLICK_MARKER_HALO);
                canvas.put_pixel(mx, py, CLICK_MARKER_COLOR);
            }
        }
    }

    DynamicImage::ImageRgba8(canvas)
}

fn measure_text_width_scaled(text: &str, scale: u32) -> u32 {
    measure_text_width(text) * scale.max(1)
}

fn draw_pill_text(
    img: &mut RgbaImage,
    x: u32,
    y: u32,
    text: &str,
    scale: u32,
    bg: Rgba<u8>,
    fg: Rgba<u8>,
) {
    let s = scale.max(1);
    let lw = measure_text_width_scaled(text, s);
    let lh = 7 * s;
    let x0 = x.saturating_sub(2);
    let y0 = y.saturating_sub(2);
    let x1 = (x + lw + 2).min(img.width().saturating_sub(1));
    let y1 = (y + lh + 2).min(img.height().saturating_sub(1));
    blend_rect(img, x0, y0, x1, y1, bg);
    let mut cursor_x = x;
    for ch in text.chars() {
        if let Some(glyph) = glyph_5x7(ch) {
            for (row, &bits) in glyph.iter().enumerate() {
                for col in 0..5u32 {
                    if (bits & (1 << (4 - col))) != 0 {
                        for dy in 0..s {
                            let py = y + row as u32 * s + dy;
                            if py >= img.height() {
                                continue;
                            }
                            for dx in 0..s {
                                let px = cursor_x + col * s + dx;
                                if px < img.width() {
                                    img.put_pixel(px, py, fg);
                                }
                            }
                        }
                    }
                }
            }
            cursor_x += 6 * s;
        }
    }
}

#[inline]
fn blend_pixel(img: &mut RgbaImage, x: u32, y: u32, fg: Rgba<u8>) {
    let a = fg[3] as u32;
    let inv_a = 255 - a;
    let bg = img.get_pixel_mut(x, y);
    bg[0] = ((fg[0] as u32 * a + bg[0] as u32 * inv_a) >> 8) as u8;
    bg[1] = ((fg[1] as u32 * a + bg[1] as u32 * inv_a) >> 8) as u8;
    bg[2] = ((fg[2] as u32 * a + bg[2] as u32 * inv_a) >> 8) as u8;
    bg[3] = 255;
}

/// Fast alpha-blend over a rectangle using raw slice access with precomputed alpha terms.
fn blend_rect(img: &mut RgbaImage, x0: u32, y0: u32, x1: u32, y1: u32, fg: Rgba<u8>) {
    let w = img.width();
    let h = img.height();
    if w == 0 || h == 0 || x0 > x1 || y0 > y1 {
        return;
    }
    let a = fg[3] as u32;
    let inv_a = 255 - a;
    let fr = fg[0] as u32 * a;
    let fg_c = fg[1] as u32 * a;
    let fb = fg[2] as u32 * a;
    let stride = w as usize * 4;
    let raw: &mut [u8] = img.as_mut();
    let cx1 = x1.min(w - 1) as usize;
    let cy1 = y1.min(h - 1) as usize;
    for y in y0 as usize..=cy1 {
        let row_off = y * stride;
        for x in x0 as usize..=cx1 {
            let i = row_off + x * 4;
            raw[i] = ((fr + raw[i] as u32 * inv_a) >> 8) as u8;
            raw[i + 1] = ((fg_c + raw[i + 1] as u32 * inv_a) >> 8) as u8;
            raw[i + 2] = ((fb + raw[i + 2] as u32 * inv_a) >> 8) as u8;
            raw[i + 3] = 255;
        }
    }
}

fn add_external_coordinate_ruler_with_highlight(
    img: &DynamicImage,
    region: PhysicalRegion,
    highlight_x: Option<i32>,
    highlight_y: Option<i32>,
) -> DynamicImage {
    let owned_src;
    let src = if let Some(rgba) = img.as_rgba8() {
        rgba
    } else {
        owned_src = img.to_rgba8();
        &owned_src
    };
    let (src_w, src_h) = src.dimensions();
    let out_w = src_w + 2 * RULER_MARGIN_PX;
    let out_h = src_h + 2 * RULER_MARGIN_PX;

    let mut canvas = RgbaImage::from_pixel(out_w, out_h, BG_COLOR);

    // Copy screenshot untouched into inner area (zero occlusion) via row slice memcpy.
    let src_stride = src_w as usize * 4;
    let dst_stride = out_w as usize * 4;
    let margin_bytes = RULER_MARGIN_PX as usize * 4;
    let src_raw = src.as_raw();
    let dst_raw: &mut [u8] = canvas.as_mut();
    for y in 0..src_h as usize {
        let s_off = y * src_stride;
        let d_off = (y + RULER_MARGIN_PX as usize) * dst_stride + margin_bytes;
        dst_raw[d_off..d_off + src_stride].copy_from_slice(&src_raw[s_off..s_off + src_stride]);
    }

    // 1px border around the inner screenshot.
    let left = RULER_MARGIN_PX.saturating_sub(1);
    let right = RULER_MARGIN_PX + src_w;
    let top = RULER_MARGIN_PX.saturating_sub(1);
    let bottom = RULER_MARGIN_PX + src_h;

    for x in left..=right.min(out_w.saturating_sub(1)) {
        if top < out_h {
            canvas.put_pixel(x, top, BORDER_COLOR);
        }
        if bottom < out_h {
            canvas.put_pixel(x, bottom, BORDER_COLOR);
        }
    }
    for y in top..=bottom.min(out_h.saturating_sub(1)) {
        if left < out_w {
            canvas.put_pixel(left, y, BORDER_COLOR);
        }
        if right < out_w {
            canvas.put_pixel(right, y, BORDER_COLOR);
        }
    }

    // Horizontal rulers (top & bottom external margins).
    if src_w > 0 {
        let span_x = region.width_px as f64;
        let step_x = choose_tick_step(region.width_px, src_w);
        let first_tick_x = ceil_to_step(region.origin_x, step_x);
        let end_x = region.origin_x as i64 + region.width_px as i64;

        let mut coord = first_tick_x as i64;
        while coord <= end_x {
            let rel = (coord - region.origin_x as i64) as f64;
            let px_offset = ((rel / span_x.max(1.0)) * src_w as f64).round() as u32;
            let canvas_x = (RULER_MARGIN_PX + px_offset).min(out_w - 1);
            let is_major = coord % (step_x as i64 * 2) == 0 || step_x >= 200;
            let tick_len = if is_major { 8 } else { 4 };
            let color = if is_major {
                TICK_MAJOR_COLOR
            } else {
                TICK_MINOR_COLOR
            };

            // Top tick
            for t in 0..tick_len {
                let y = RULER_MARGIN_PX.saturating_sub(1 + t);
                canvas.put_pixel(canvas_x, y, color);
            }
            // Bottom tick
            for t in 0..tick_len {
                let y = (RULER_MARGIN_PX + src_h + t).min(out_h - 1);
                canvas.put_pixel(canvas_x, y, color);
            }

            if is_major || step_x >= 100 {
                let label = format!("x{}", coord);
                let label_w = measure_text_width(&label);
                let draw_x = canvas_x
                    .saturating_sub(label_w / 2)
                    .min(out_w.saturating_sub(label_w));
                draw_text(&mut canvas, draw_x, 2, &label, LABEL_COLOR);
                draw_text(
                    &mut canvas,
                    draw_x,
                    RULER_MARGIN_PX + src_h + 10,
                    &label,
                    LABEL_COLOR,
                );
            }
            coord += step_x as i64;
        }
    }

    // Vertical rulers (left & right external margins).
    if src_h > 0 {
        let span_y = region.height_px as f64;
        let step_y = choose_tick_step(region.height_px, src_h);
        let first_tick_y = ceil_to_step(region.origin_y, step_y);
        let end_y = region.origin_y as i64 + region.height_px as i64;

        let mut coord = first_tick_y as i64;
        while coord <= end_y {
            let rel = (coord - region.origin_y as i64) as f64;
            let py_offset = ((rel / span_y.max(1.0)) * src_h as f64).round() as u32;
            let canvas_y = (RULER_MARGIN_PX + py_offset).min(out_h - 1);
            let is_major = coord % (step_y as i64 * 2) == 0 || step_y >= 200;
            let tick_len = if is_major { 8 } else { 4 };
            let color = if is_major {
                TICK_MAJOR_COLOR
            } else {
                TICK_MINOR_COLOR
            };

            // Left tick
            for t in 0..tick_len {
                let x = RULER_MARGIN_PX.saturating_sub(1 + t);
                canvas.put_pixel(x, canvas_y, color);
            }
            // Right tick
            for t in 0..tick_len {
                let x = (RULER_MARGIN_PX + src_w + t).min(out_w - 1);
                canvas.put_pixel(x, canvas_y, color);
            }

            if is_major || step_y >= 100 {
                let label = format!("y{}", coord);
                let draw_y = canvas_y.saturating_sub(3).min(out_h.saturating_sub(7));
                draw_text(&mut canvas, 2, draw_y, &label, LABEL_COLOR);
                let label_w = measure_text_width(&label);
                let right_x = (RULER_MARGIN_PX + src_w + 10).min(out_w.saturating_sub(label_w));
                draw_text(&mut canvas, right_x, draw_y, &label, LABEL_COLOR);
            }
            coord += step_y as i64;
        }
    }

    // Subtle tick highlight for center_x / center_y in build_center_zoom.
    if let Some(hx) = highlight_x {
        if region.width_px > 0 && src_w > 0 {
            let rel = (hx as i64 - region.origin_x as i64).clamp(0, region.width_px as i64) as f64;
            let px_offset = ((rel / region.width_px as f64) * src_w as f64).round() as u32;
            let canvas_x = (RULER_MARGIN_PX + px_offset).min(out_w - 1);
            for t in 0..10 {
                let top_y = RULER_MARGIN_PX.saturating_sub(1 + t);
                canvas.put_pixel(canvas_x, top_y, HIGHLIGHT_COLOR);
                let bot_y = (RULER_MARGIN_PX + src_h + t).min(out_h - 1);
                canvas.put_pixel(canvas_x, bot_y, HIGHLIGHT_COLOR);
            }
        }
    }
    if let Some(hy) = highlight_y {
        if region.height_px > 0 && src_h > 0 {
            let rel = (hy as i64 - region.origin_y as i64).clamp(0, region.height_px as i64) as f64;
            let py_offset = ((rel / region.height_px as f64) * src_h as f64).round() as u32;
            let canvas_y = (RULER_MARGIN_PX + py_offset).min(out_h - 1);
            for t in 0..10 {
                let left_x = RULER_MARGIN_PX.saturating_sub(1 + t);
                canvas.put_pixel(left_x, canvas_y, HIGHLIGHT_COLOR);
                let right_x = (RULER_MARGIN_PX + src_w + t).min(out_w - 1);
                if canvas_y < out_h && right_x < out_w {
                    canvas.put_pixel(right_x, canvas_y, HIGHLIGHT_COLOR);
                }
            }
        }
    }

    DynamicImage::ImageRgba8(canvas)
}

pub fn build_center_zoom(
    full_screen: &DynamicImage,
    screen_origin_x: i32,
    screen_origin_y: i32,
    center_x: i32,
    center_y: i32,
) -> (DynamicImage, ZoomResult) {
    let (img_w, img_h) = full_screen.dimensions();
    let crop_w = ZOOM_CROP_WIDTH.min(img_w.max(1));
    let crop_h = ZOOM_CROP_HEIGHT.min(img_h.max(1));

    let screen_end_x = screen_origin_x as i64 + img_w as i64;
    let screen_end_y = screen_origin_y as i64 + img_h as i64;

    let clamped_cx = (center_x as i64).clamp(screen_origin_x as i64, screen_end_x);
    let clamped_cy = (center_y as i64).clamp(screen_origin_y as i64, screen_end_y);

    let half_w = (crop_w / 2) as i64;
    let half_h = (crop_h / 2) as i64;

    let mut origin_x = clamped_cx - half_w;
    let mut origin_y = clamped_cy - half_h;

    if origin_x < screen_origin_x as i64 {
        origin_x = screen_origin_x as i64;
    }
    if origin_x + crop_w as i64 > screen_end_x {
        origin_x = (screen_end_x - crop_w as i64).max(screen_origin_x as i64);
    }
    if origin_y < screen_origin_y as i64 {
        origin_y = screen_origin_y as i64;
    }
    if origin_y + crop_h as i64 > screen_end_y {
        origin_y = (screen_end_y - crop_h as i64).max(screen_origin_y as i64);
    }

    let local_x = ((origin_x - screen_origin_x as i64).max(0) as u32).min(img_w.saturating_sub(1));
    let local_y = ((origin_y - screen_origin_y as i64).max(0) as u32).min(img_h.saturating_sub(1));
    let actual_w = crop_w.min(img_w.saturating_sub(local_x)).max(1);
    let actual_h = crop_h.min(img_h.saturating_sub(local_y)).max(1);

    let cropped = full_screen.crop_imm(local_x, local_y, actual_w, actual_h);
    let scaled_w = actual_w * ZOOM_SCALE;
    let scaled_h = actual_h * ZOOM_SCALE;
    let scaled =
        DynamicImage::ImageRgba8(resize(&cropped, scaled_w, scaled_h, FilterType::Nearest));

    let crop_region = PhysicalRegion {
        origin_x: origin_x as i32,
        origin_y: origin_y as i32,
        width_px: actual_w,
        height_px: actual_h,
    };

    let ruled = add_external_coordinate_ruler_with_highlight(
        &scaled,
        crop_region,
        Some(center_x),
        Some(center_y),
    );
    let (out_w, out_h) = ruled.dimensions();

    let result = ZoomResult {
        center_x,
        center_y,
        crop_region,
        scale: ZOOM_SCALE,
        output_width: out_w,
        output_height: out_h,
        ruler_margin_px: RULER_MARGIN_PX,
    };

    (ruled, result)
}

pub fn compute_pixel_diff(before: &DynamicImage, after: &DynamicImage) -> PixelDiffSummary {
    let owned_a;
    let owned_b;
    let a = if let Some(rgba) = before.as_rgba8() {
        rgba
    } else {
        owned_a = before.to_rgba8();
        &owned_a
    };
    let b = if let Some(rgba) = after.as_rgba8() {
        rgba
    } else {
        owned_b = after.to_rgba8();
        &owned_b
    };
    let (w, h) = (a.width().min(b.width()), a.height().min(b.height()));
    let total_pixels = (w as u64 * h as u64).max(1);

    let mut changed_pixels: u64 = 0;
    let mut sum_abs_diff: u64 = 0;

    let stride_a = a.width() as usize * 4;
    let stride_b = b.width() as usize * 4;
    let raw_a = a.as_raw();
    let raw_b = b.as_raw();
    let row_bytes = w as usize * 4;

    for y in 0..h as usize {
        let ra = &raw_a[y * stride_a..y * stride_a + row_bytes];
        let rb = &raw_b[y * stride_b..y * stride_b + row_bytes];
        for (pa, pb) in ra
            .as_chunks::<4>()
            .0
            .iter()
            .zip(rb.as_chunks::<4>().0.iter())
        {
            let dr = pa[0].abs_diff(pb[0]) as u64;
            let dg = pa[1].abs_diff(pb[1]) as u64;
            let db = pa[2].abs_diff(pb[2]) as u64;
            let diff = (dr + dg + db) / 3;
            if diff > 0 {
                changed_pixels += 1;
            }
            sum_abs_diff += diff;
        }
    }

    let changed_ratio = changed_pixels as f32 / total_pixels as f32;
    let mean_abs_diff = sum_abs_diff as f32 / total_pixels as f32;
    let is_zero_diff = changed_pixels == 0 && a.dimensions() == b.dimensions();

    PixelDiffSummary {
        changed_ratio,
        mean_abs_diff,
        is_zero_diff,
    }
}

/// Compact 32x18 luma grid sampled directly from a full-resolution screen capture
/// in <0.2ms without heap allocations, used for event-driven settle and frame dedup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameFingerprint {
    pub width: u32,
    pub height: u32,
    pub luma: [u8; FRAME_THUMB_LEN],
}

pub fn compute_frame_fingerprint(img: &DynamicImage) -> FrameFingerprint {
    let (w, h) = img.dimensions();
    let mut luma = [0u8; FRAME_THUMB_LEN];
    if w == 0 || h == 0 {
        return FrameFingerprint {
            width: w,
            height: h,
            luma,
        };
    }
    if let Some(rgba) = img.as_rgba8() {
        let raw = rgba.as_raw();
        let stride = (w as usize) * 4;
        for gy in 0..FRAME_THUMB_HEIGHT {
            let py = (((gy as u64) * 2 + 1) * (h as u64) / (2 * FRAME_THUMB_HEIGHT as u64))
                .min((h - 1) as u64) as usize;
            let row_off = gy * FRAME_THUMB_WIDTH;
            let row_start = py * stride;
            for gx in 0..FRAME_THUMB_WIDTH {
                let px = (((gx as u64) * 2 + 1) * (w as u64) / (2 * FRAME_THUMB_WIDTH as u64))
                    .min((w - 1) as u64) as usize;
                let idx = row_start + px * 4;
                let y = ((77u32 * raw[idx] as u32
                    + 150u32 * raw[idx + 1] as u32
                    + 29u32 * raw[idx + 2] as u32)
                    >> 8) as u8;
                luma[row_off + gx] = y;
            }
        }
    } else if let Some(rgb) = img.as_rgb8() {
        let raw = rgb.as_raw();
        let stride = (w as usize) * 3;
        for gy in 0..FRAME_THUMB_HEIGHT {
            let py = (((gy as u64) * 2 + 1) * (h as u64) / (2 * FRAME_THUMB_HEIGHT as u64))
                .min((h - 1) as u64) as usize;
            let row_off = gy * FRAME_THUMB_WIDTH;
            let row_start = py * stride;
            for gx in 0..FRAME_THUMB_WIDTH {
                let px = (((gx as u64) * 2 + 1) * (w as u64) / (2 * FRAME_THUMB_WIDTH as u64))
                    .min((w - 1) as u64) as usize;
                let idx = row_start + px * 3;
                let y = ((77u32 * raw[idx] as u32
                    + 150u32 * raw[idx + 1] as u32
                    + 29u32 * raw[idx + 2] as u32)
                    >> 8) as u8;
                luma[row_off + gx] = y;
            }
        }
    } else {
        for gy in 0..FRAME_THUMB_HEIGHT {
            let py = (((gy as u64) * 2 + 1) * (h as u64) / (2 * FRAME_THUMB_HEIGHT as u64))
                .min((h - 1) as u64) as u32;
            let row_off = gy * FRAME_THUMB_WIDTH;
            for gx in 0..FRAME_THUMB_WIDTH {
                let px = (((gx as u64) * 2 + 1) * (w as u64) / (2 * FRAME_THUMB_WIDTH as u64))
                    .min((w - 1) as u64) as u32;
                let p = img.get_pixel(px, py);
                // Fast integer Rec.601 luma approximation: (77*R + 150*G + 29*B) >> 8
                let y =
                    ((77u32 * p[0] as u32 + 150u32 * p[1] as u32 + 29u32 * p[2] as u32) >> 8) as u8;
                luma[row_off + gx] = y;
            }
        }
    }
    FrameFingerprint {
        width: w,
        height: h,
        luma,
    }
}

/// Fraction of sampled luma cells that changed by at least `luma_threshold` (0.0..=1.0).
/// Returns 1.0 if frame dimensions differ.
pub fn fingerprint_diff_ratio(
    a: &FrameFingerprint,
    b: &FrameFingerprint,
    luma_threshold: u8,
) -> f32 {
    if a.width != b.width || a.height != b.height {
        return 1.0;
    }
    let mut changed = 0usize;
    for (&la, &lb) in a.luma.iter().zip(b.luma.iter()) {
        if la.abs_diff(lb) >= luma_threshold {
            changed += 1;
        }
    }
    changed as f32 / FRAME_THUMB_LEN as f32
}

fn choose_tick_step(phys_span: u32, px_span: u32) -> u32 {
    let candidates = [50u32, 100, 200, 250, 500, 1000];
    for &step in &candidates {
        let count = phys_span / step.max(1);
        if count >= 2 && count <= (px_span / 45).max(2) {
            return step;
        }
    }
    (phys_span / 4).max(50)
}

fn ceil_to_step(val: i32, step: u32) -> i32 {
    let s = step as i64;
    let v = val as i64;
    let rem = v.rem_euclid(s);
    if rem == 0 {
        val
    } else {
        (v + (s - rem)) as i32
    }
}

fn glyph_5x7(ch: char) -> Option<[u8; 7]> {
    match ch {
        '0' => Some([
            0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
        ]),
        '1' => Some([
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ]),
        '2' => Some([
            0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
        ]),
        '3' => Some([
            0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110,
        ]),
        '4' => Some([
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ]),
        '5' => Some([
            0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
        ]),
        '6' => Some([
            0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
        ]),
        '7' => Some([
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ]),
        '8' => Some([
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ]),
        '9' => Some([
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100,
        ]),
        '-' => Some([
            0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000,
        ]),
        '+' => Some([
            0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000,
        ]),
        '.' => Some([
            0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100,
        ]),
        ',' => Some([
            0b00000, 0b00000, 0b00000, 0b00000, 0b00110, 0b00100, 0b01000,
        ]),
        'x' => Some([
            0b00000, 0b00000, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001,
        ]),
        'y' => Some([
            0b00000, 0b10001, 0b10001, 0b01111, 0b00001, 0b01110, 0b00000,
        ]),
        _ => None,
    }
}

fn measure_text_width(text: &str) -> u32 {
    let count = text.chars().filter(|c| glyph_5x7(*c).is_some()).count() as u32;
    if count == 0 {
        0
    } else {
        count * 6 - 1
    }
}

fn draw_text(img: &mut RgbaImage, x: u32, y: u32, text: &str, color: Rgba<u8>) {
    let mut cursor_x = x;
    for ch in text.chars() {
        if let Some(glyph) = glyph_5x7(ch) {
            for (row, &bits) in glyph.iter().enumerate() {
                let py = y + row as u32;
                if py >= img.height() {
                    continue;
                }
                for col in 0..5u32 {
                    if (bits & (1 << (4 - col))) != 0 {
                        let px = cursor_x + col;
                        if px < img.width() {
                            img.put_pixel(px, py, color);
                        }
                    }
                }
            }
            cursor_x += 6;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinate_grid_and_ruler_blends_grid_over_inner_image() {
        let raw_img =
            DynamicImage::ImageRgba8(RgbaImage::from_pixel(1000, 600, Rgba([20, 30, 40, 255])));
        let region = PhysicalRegion {
            origin_x: 0,
            origin_y: 0,
            width_px: 2000,
            height_px: 1200,
        };
        let gridded = add_coordinate_grid_and_ruler(&raw_img, region);
        assert_eq!(
            gridded.dimensions(),
            (1000 + 2 * RULER_MARGIN_PX, 600 + 2 * RULER_MARGIN_PX)
        );
        // Verify grid line was blended inside the image (e.g. x=1000 physical -> px_offset=500)
        let inner_px = gridded.get_pixel(RULER_MARGIN_PX + 500, RULER_MARGIN_PX + 10);
        assert_ne!(inner_px, Rgba([20, 30, 40, 255]));
    }

    #[test]
    fn cap_for_vlm_downscales_oversized_and_preserves_small() {
        let small =
            DynamicImage::ImageRgba8(RgbaImage::from_pixel(800, 600, Rgba([10, 20, 30, 255])));
        let capped_small = cap_for_vlm(&small);
        assert_eq!(capped_small.dimensions(), (800, 600));

        let large =
            DynamicImage::ImageRgba8(RgbaImage::from_pixel(2560, 1440, Rgba([10, 20, 30, 255])));
        let capped_large = cap_for_vlm(&large);
        assert!(capped_large.width() <= VLM_MAX_WIDTH);
        assert!(capped_large.height() <= VLM_MAX_HEIGHT);
        assert_eq!(capped_large.dimensions(), (1280, 720));
    }

    #[test]
    fn ruler_preserves_inner_pixels_with_negative_origins() {
        let mut src = RgbaImage::new(200, 120);
        for y in 0..120 {
            for x in 0..200 {
                src.put_pixel(x, y, Rgba([(x % 255) as u8, (y % 255) as u8, 120, 255]));
            }
        }
        let region = PhysicalRegion {
            origin_x: -1920,
            origin_y: -500,
            width_px: 200,
            height_px: 120,
        };
        let ruled = add_external_coordinate_ruler(&DynamicImage::ImageRgba8(src.clone()), region)
            .to_rgba8();
        assert_eq!(
            ruled.dimensions(),
            (200 + 2 * RULER_MARGIN_PX, 120 + 2 * RULER_MARGIN_PX)
        );

        for y in 0..120 {
            for x in 0..200 {
                assert_eq!(
                    ruled.get_pixel(x + RULER_MARGIN_PX, y + RULER_MARGIN_PX),
                    src.get_pixel(x, y)
                );
            }
        }
    }

    #[test]
    fn build_center_zoom_outputs_expected_dimensions_and_metadata() {
        let screen =
            DynamicImage::ImageRgba8(RgbaImage::from_pixel(1920, 1080, Rgba([40, 80, 120, 255])));
        let (zoomed, meta) = build_center_zoom(&screen, 0, 0, 960, 540);
        assert_eq!(meta.scale, ZOOM_SCALE);
        assert_eq!(meta.ruler_margin_px, RULER_MARGIN_PX);
        assert_eq!(
            zoomed.dimensions(),
            (
                ZOOM_CROP_WIDTH * ZOOM_SCALE + 2 * RULER_MARGIN_PX,
                ZOOM_CROP_HEIGHT * ZOOM_SCALE + 2 * RULER_MARGIN_PX,
            )
        );
    }

    #[test]
    fn pixel_diff_detects_identical_and_changed_images() {
        let a = DynamicImage::ImageRgba8(RgbaImage::from_pixel(64, 64, Rgba([100, 100, 100, 255])));
        let b = a.clone();
        let same = compute_pixel_diff(&a, &b);
        assert!(same.is_zero_diff);
        assert_eq!(same.changed_ratio, 0.0);
        assert_eq!(same.mean_abs_diff, 0.0);

        let mut c = a.to_rgba8();
        c.put_pixel(0, 0, Rgba([200, 100, 100, 255]));
        let diff = compute_pixel_diff(&a, &DynamicImage::ImageRgba8(c));
        assert!(!diff.is_zero_diff);
        assert!(diff.changed_ratio > 0.0);
        assert!(diff.mean_abs_diff > 0.0);
    }

    #[test]
    fn frame_fingerprint_detects_unchanged_and_changed_frames() {
        let a = DynamicImage::ImageRgba8(RgbaImage::from_pixel(640, 360, Rgba([40, 40, 40, 255])));
        let fp_a = compute_frame_fingerprint(&a);
        let fp_same = compute_frame_fingerprint(&a);
        assert_eq!(fingerprint_diff_ratio(&fp_a, &fp_same, 6), 0.0);

        let mut changed = a.to_rgba8();
        for y in 0..90 {
            for x in 0..160 {
                changed.put_pixel(x, y, Rgba([220, 220, 220, 255]));
            }
        }
        let fp_b = compute_frame_fingerprint(&DynamicImage::ImageRgba8(changed));
        let ratio = fingerprint_diff_ratio(&fp_a, &fp_b, 6);
        assert!(ratio > 0.04, "expected >4% changed cells, got {ratio}");

        let resized =
            DynamicImage::ImageRgba8(RgbaImage::from_pixel(800, 600, Rgba([40, 40, 40, 255])));
        let fp_resized = compute_frame_fingerprint(&resized);
        assert_eq!(fingerprint_diff_ratio(&fp_a, &fp_resized, 6), 1.0);
    }
}
