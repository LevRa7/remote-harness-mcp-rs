#!/usr/bin/env python3
"""Generate unified high-resolution Remote Harness MCP icons.

Matches the Material 3 Dark Teal brand design in `crates/rhm-desktop/src/icon.rs`:
- Rounded square badge (#00504A container, subtle #80CBC4 rim)
- 3-node connected mesh triangle (#A7F3EB nodes, #80CBC4 edges)
- App variant: #22C55E green online status dot with #0E1414 halo in bottom-right
- Installer variant: crisp white/mint download-arrow badge in bottom-right
- Android legacy & round mipmap PNGs (mdpi..xxxhdpi)

All assets are rendered at 4x supersampling and downsampled with Lanczos filtering.
"""

from __future__ import annotations

from pathlib import Path
from PIL import Image, ImageDraw

REPO_ROOT = Path(__file__).resolve().parent.parent
ICONS_DIR = REPO_ROOT / "assets" / "icons"
ANDROID_RES_DIR = REPO_ROOT / "android" / "app" / "src" / "main" / "res"

ICO_SIZES = [16, 24, 32, 48, 64, 128, 256]
ANDROID_MIPMAPS = {
    "mipmap-mdpi": 48,
    "mipmap-hdpi": 72,
    "mipmap-xhdpi": 96,
    "mipmap-xxhdpi": 144,
    "mipmap-xxxhdpi": 192,
}

# Material 3 Dark Teal palette (matching crates/rhm-desktop/src/icon.rs)
COLOR_BG = (0x00, 0x50, 0x4A, 0xFF)          # primaryContainer #00504A
COLOR_BORDER = (0x80, 0xCB, 0xC4, 0xAA)      # primary #80CBC4 subtle rim
COLOR_GLYPH = (0xA7, 0xF3, 0xEB, 0xFF)       # onPrimaryContainer #A7F3EB
COLOR_ACCENT = (0x80, 0xCB, 0xC4, 0xFF)      # primary #80CBC4
COLOR_ONLINE = (0x22, 0xC5, 0x5E, 0xFF)      # green online dot #22C55E
COLOR_HALO = (0x0E, 0x14, 0x14, 0xFF)        # dark halo #0E1414

# Installer badge palette (cohesive teal/mint + crisp white arrow)
COLOR_DL_BG = (0x0D, 0x94, 0x88, 0xFF)       # vibrant teal #0D9488
COLOR_DL_RIM = (0xA7, 0xF3, 0xEB, 0xEE)      # mint rim #A7F3EB
COLOR_WHITE = (0xFF, 0xFF, 0xFF, 0xFF)       # crisp white arrow #FFFFFF


def _ellipse_bbox(cx: float, cy: float, r: float) -> tuple[float, float, float, float]:
    return (cx - r, cy - r, cx + r, cy + r)


def render_icon(
    size: int,
    variant: str = "app",
    shape: str = "rounded",
    supersample: int = 4,
) -> Image.Image:
    """Render a single icon at `size x size` using `supersample`x anti-aliasing.

    Args:
        size: Output pixel width/height.
        variant: "app" (green online dot) or "installer" (download arrow badge).
        shape: "rounded" (rounded square badge) or "round" (circular Android mask).
        supersample: Supersampling multiplier (default 4).
    """
    canvas = size * supersample
    s = canvas / 32.0

    img = Image.new("RGBA", (canvas, canvas), (0, 0, 0, 0))
    draw = ImageDraw.Draw(img)

    margin = 1.0 * s
    outer_box = (margin, margin, canvas - margin, canvas - margin)
    rim_width = max(1, round(1.3 * s))

    # 1. Base badge container (#00504A) + alpha-composited subtle rim (#80CBC4 @ 0xAA)
    rim_layer = Image.new("RGBA", (canvas, canvas), (0, 0, 0, 0))
    rim_draw = ImageDraw.Draw(rim_layer)

    if shape == "round":
        draw.ellipse(outer_box, fill=COLOR_BG)
        rim_draw.ellipse(outer_box, outline=COLOR_BORDER, width=rim_width)
    else:
        radius = 7.0 * s
        draw.rounded_rectangle(outer_box, radius=radius, fill=COLOR_BG)
        rim_draw.rounded_rectangle(
            outer_box, radius=radius, outline=COLOR_BORDER, width=rim_width
        )

    img = Image.alpha_composite(img, rim_layer)
    draw = ImageDraw.Draw(img)

    # 2. 3-node connected mesh triangle (#80CBC4 edges, #A7F3EB nodes)
    nodes = [
        (16.0 * s, 10.0 * s),
        (10.5 * s, 20.5 * s),
        (21.5 * s, 20.5 * s),
    ]
    edges = [(0, 1), (0, 2), (1, 2)]
    edge_width = max(1, round(2.1 * s))

    for a, b in edges:
        draw.line([nodes[a], nodes[b]], fill=COLOR_ACCENT, width=edge_width)

    node_r = 3.1 * s
    for nx, ny in nodes:
        draw.ellipse(_ellipse_bbox(nx, ny, node_r), fill=COLOR_GLYPH)

    # 3. Bottom-right variant badge
    if variant == "app":
        if shape == "round":
            # Tuck status dot slightly inward so it stays cleanly inside circular mask
            sx, sy = 23.4 * s, 23.4 * s
            halo_r, dot_r = 4.3 * s, 3.1 * s
        else:
            sx, sy = 25.5 * s, 25.5 * s
            halo_r, dot_r = 5.2 * s, 3.8 * s
        draw.ellipse(_ellipse_bbox(sx, sy, halo_r), fill=COLOR_HALO)
        draw.ellipse(_ellipse_bbox(sx, sy, dot_r), fill=COLOR_ONLINE)
    elif variant == "installer":
        cx, cy = 24.4 * s, 24.4 * s
        halo_r = 6.4 * s
        badge_r = 5.2 * s
        draw.ellipse(_ellipse_bbox(cx, cy, halo_r), fill=COLOR_HALO)
        draw.ellipse(
            _ellipse_bbox(cx, cy, badge_r),
            fill=COLOR_DL_BG,
            outline=COLOR_DL_RIM,
            width=max(1, round(0.65 * s)),
        )

        # Crisp white downward arrow + tray bar
        shaft_w = max(1, round(1.35 * s))
        draw.line(
            [(cx, cy - 2.6 * s), (cx, cy + 0.7 * s)],
            fill=COLOR_WHITE,
            width=shaft_w,
        )
        arrow_head = [
            (cx - 2.35 * s, cy - 0.1 * s),
            (cx + 2.35 * s, cy - 0.1 * s),
            (cx, cy + 2.35 * s),
        ]
        draw.polygon(arrow_head, fill=COLOR_WHITE)
        bar_w = max(1, round(0.95 * s))
        draw.line(
            [(cx - 2.35 * s, cy + 2.95 * s), (cx + 2.35 * s, cy + 2.95 * s)],
            fill=COLOR_WHITE,
            width=bar_w,
        )
    else:
        raise ValueError(f"Unknown variant: {variant}")

    # Apply crisp anti-aliased circular clip for round Android launcher icon
    if shape == "round":
        mask = Image.new("L", (canvas, canvas), 0)
        mask_draw = ImageDraw.Draw(mask)
        mask_draw.ellipse(outer_box, fill=255)
        clipped = Image.new("RGBA", (canvas, canvas), (0, 0, 0, 0))
        clipped.paste(img, (0, 0), mask)
        img = clipped

    return img.resize((size, size), Image.Resampling.LANCZOS)


def save_multi_size_ico(path: Path, variant: str) -> None:
    """Render each ICO resolution natively at 4x supersampling and bundle into one .ico."""
    frames = [render_icon(sz, variant=variant, shape="rounded") for sz in ICO_SIZES]
    # Largest frame first, remaining frames via append_images so Pillow embeds all exact renders
    largest = frames[-1]
    others = frames[:-1]
    largest.save(
        path,
        format="ICO",
        sizes=[(sz, sz) for sz in ICO_SIZES],
        append_images=others,
    )


def main() -> None:
    ICONS_DIR.mkdir(parents=True, exist_ok=True)

    # 1. Desktop App ICO + 512x512 master PNG
    app_ico = ICONS_DIR / "rhm-app.ico"
    save_multi_size_ico(app_ico, variant="app")

    icon_512 = ICONS_DIR / "rhm-icon-512.png"
    render_icon(512, variant="app", shape="rounded").save(icon_512, format="PNG")

    # 2. Windows Installer ICO
    installer_ico = ICONS_DIR / "rhm-installer.ico"
    save_multi_size_ico(installer_ico, variant="installer")

    # 3. Android legacy & round mipmap PNGs
    generated_android: list[Path] = []
    for folder, px in ANDROID_MIPMAPS.items():
        out_dir = ANDROID_RES_DIR / folder
        out_dir.mkdir(parents=True, exist_ok=True)

        sq_path = out_dir / "ic_launcher.png"
        render_icon(px, variant="app", shape="rounded").save(sq_path, format="PNG")
        generated_android.append(sq_path)

        rd_path = out_dir / "ic_launcher_round.png"
        render_icon(px, variant="app", shape="round").save(rd_path, format="PNG")
        generated_android.append(rd_path)

    all_files = [app_ico, icon_512, installer_ico, *generated_android]
    for f in all_files:
        rel = f.relative_to(REPO_ROOT)
        print(f"OK  {rel} ({f.stat().st_size:,} bytes)")


if __name__ == "__main__":
    main()
