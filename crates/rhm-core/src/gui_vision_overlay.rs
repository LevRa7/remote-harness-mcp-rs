use image::imageops::{resize, FilterType};
use image::{DynamicImage, GenericImageView, Rgba, RgbaImage};
use serde::{Deserialize, Serialize};

pub const VLM_MAX_WIDTH: u32 = 1280;
pub const VLM_MAX_HEIGHT: u32 = 720;
pub const RULER_MARGIN_PX: u32 = 42;
pub const ZOOM_CROP_WIDTH: u32 = 400;
pub const ZOOM_CROP_HEIGHT: u32 = 260;
pub const ZOOM_SCALE: u32 = 2;

const BG_COLOR: Rgba<u8> = Rgba([18, 22, 28, 255]);
const BORDER_COLOR: Rgba<u8> = Rgba([72, 84, 102, 255]);
const TICK_MAJOR_COLOR: Rgba<u8> = Rgba([180, 194, 214, 255]);
const TICK_MINOR_COLOR: Rgba<u8> = Rgba([96, 110, 130, 255]);
const LABEL_COLOR: Rgba<u8> = Rgba([226, 234, 246, 255]);
const HIGHLIGHT_COLOR: Rgba<u8> = Rgba([255, 196, 64, 255]);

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
    let (w, h) = img.dimensions();
    if w <= VLM_MAX_WIDTH && h <= VLM_MAX_HEIGHT {
        return img.clone();
    }
    let scale_w = VLM_MAX_WIDTH as f64 / w as f64;
    let scale_h = VLM_MAX_HEIGHT as f64 / h as f64;
    let scale = scale_w.min(scale_h);
    let target_w = ((w as f64 * scale).round() as u32).clamp(1, VLM_MAX_WIDTH);
    let target_h = ((h as f64 * scale).round() as u32).clamp(1, VLM_MAX_HEIGHT);
    DynamicImage::ImageRgba8(resize(img, target_w, target_h, FilterType::Lanczos3))
}

pub fn add_external_coordinate_ruler(img: &DynamicImage, region: PhysicalRegion) -> DynamicImage {
    add_external_coordinate_ruler_with_highlight(img, region, None, None)
}

fn add_external_coordinate_ruler_with_highlight(
    img: &DynamicImage,
    region: PhysicalRegion,
    highlight_x: Option<i32>,
    highlight_y: Option<i32>,
) -> DynamicImage {
    let src = img.to_rgba8();
    let (src_w, src_h) = src.dimensions();
    let out_w = src_w + 2 * RULER_MARGIN_PX;
    let out_h = src_h + 2 * RULER_MARGIN_PX;

    let mut canvas = RgbaImage::from_pixel(out_w, out_h, BG_COLOR);

    // Copy screenshot untouched into inner area (zero occlusion).
    for y in 0..src_h {
        for x in 0..src_w {
            let px = *src.get_pixel(x, y);
            canvas.put_pixel(x + RULER_MARGIN_PX, y + RULER_MARGIN_PX, px);
        }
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

            if is_major {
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

            if is_major {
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
    let a = before.to_rgba8();
    let b = after.to_rgba8();
    let (w, h) = (a.width().min(b.width()), a.height().min(b.height()));
    let total_pixels = (w as u64 * h as u64).max(1);

    let mut changed_pixels: u64 = 0;
    let mut sum_abs_diff: u64 = 0;

    for y in 0..h {
        for x in 0..w {
            let pa = a.get_pixel(x, y);
            let pb = b.get_pixel(x, y);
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
}
