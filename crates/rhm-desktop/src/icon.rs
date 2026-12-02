//! Procedural RGBA icon generator for the Windows system tray and window icon.
//!
//! Draws a crisp Material 3 Dark Teal rounded badge (`#00504A` container,
//! `#80CBC4` hub/node glyph, and a corner status indicator dot) without
//! requiring external binary icon files.

use crate::state::NodeStatus;

/// Icon pixel dimensions (RGBA8888, 32x32).
pub const ICON_SIZE: u32 = 32;

/// Generate a 32x32 RGBA8888 icon buffer reflecting the current [`NodeStatus`].
pub fn generate_rgba_icon(status: NodeStatus) -> Vec<u8> {
    let size = ICON_SIZE as i32;
    let mut buf = vec![0u8; (ICON_SIZE * ICON_SIZE * 4) as usize];

    let bg = [0x00u8, 0x50, 0x4A, 0xFF]; // primaryContainer #00504A
    let border = [0x80u8, 0xCB, 0xC4, 0xAA]; // primary #80CBC4 subtle rim
    let glyph = [0xA7u8, 0xF3, 0xEB, 0xFF]; // onPrimaryContainer #A7F3EB
    let accent = [0x80u8, 0xCB, 0xC4, 0xFF]; // primary #80CBC4
    let status_dot = match status {
        NodeStatus::Online => [0x22u8, 0xC5, 0x5E, 0xFF], // green
        NodeStatus::Paused => [0xF5u8, 0x9E, 0x0B, 0xFF], // amber
        NodeStatus::Starting => [0xF5u8, 0x9E, 0x0B, 0xFF], // amber
        NodeStatus::Error => [0xFFu8, 0xB4, 0xAB, 0xFF],  // M3 error coral
        NodeStatus::Stopped => [0x64u8, 0x74, 0x74, 0xFF], // muted slate
    };

    let put = |buf: &mut [u8], x: i32, y: i32, rgba: [u8; 4]| {
        if x < 0 || y < 0 || x >= size || y >= size {
            return;
        }
        let idx = ((y * size + x) * 4) as usize;
        buf[idx..idx + 4].copy_from_slice(&rgba);
    };

    // 1. Rounded square background (radius 7)
    let radius = 7.0_f32;
    for y in 0..size {
        for x in 0..size {
            let fx = x as f32 + 0.5;
            let fy = y as f32 + 0.5;
            let dx = (fx - 16.0).abs() - (15.0 - radius);
            let dy = (fy - 16.0).abs() - (15.0 - radius);
            let dist = (dx.max(0.0).hypot(dy.max(0.0))) + dx.max(dy).min(0.0) - radius;
            if dist <= 0.0 {
                if dist > -1.3 {
                    put(&mut buf, x, y, border);
                } else {
                    put(&mut buf, x, y, bg);
                }
            }
        }
    }

    // 2. Stylized hub / terminal node glyph (3 connected nodes in a clean triangle)
    let nodes = [(16.0_f32, 10.0_f32), (10.5, 20.5), (21.5, 20.5)];
    let edges = [(0, 1), (0, 2), (1, 2)];

    for (a, b) in edges {
        let (x0, y0) = nodes[a];
        let (x1, y1) = nodes[b];
        for step in 0..=28 {
            let t = step as f32 / 28.0;
            let px = x0 + (x1 - x0) * t;
            let py = y0 + (y1 - y0) * t;
            for oy in -1..=1 {
                for ox in -1..=1 {
                    if (ox * ox + oy * oy) <= 1 {
                        put(
                            &mut buf,
                            px.round() as i32 + ox,
                            py.round() as i32 + oy,
                            accent,
                        );
                    }
                }
            }
        }
    }

    for (nx, ny) in nodes {
        for y in 0..size {
            for x in 0..size {
                let d = ((x as f32 + 0.5) - nx).hypot((y as f32 + 0.5) - ny);
                if d <= 3.1 {
                    put(&mut buf, x, y, glyph);
                }
            }
        }
    }

    // 3. Status dot in bottom-right corner with dark halo
    let (sx, sy) = (25.5_f32, 25.5_f32);
    for y in 0..size {
        for x in 0..size {
            let d = ((x as f32 + 0.5) - sx).hypot((y as f32 + 0.5) - sy);
            if d <= 5.2 {
                put(&mut buf, x, y, [0x0E, 0x14, 0x14, 0xFF]);
            }
            if d <= 3.8 {
                put(&mut buf, x, y, status_dot);
            }
        }
    }

    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_buffer_has_exact_rgba_dimensions() {
        let bytes = generate_rgba_icon(NodeStatus::Online);
        assert_eq!(bytes.len(), (ICON_SIZE * ICON_SIZE * 4) as usize);
        // Center pixel should be opaque
        let center_alpha = bytes[((16 * ICON_SIZE + 16) * 4 + 3) as usize];
        assert_eq!(center_alpha, 0xFF);
    }
}
