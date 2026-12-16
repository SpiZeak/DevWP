#!/usr/bin/env python3
"""Generate the DevWP app icon set.

Outputs (overwrites):
  build/icon.png        512x512 (downsampled from a 1024px render)
  resources/icon.png    512x512 copy (used by cargo-packager)
  src/assets/icon_32.png 32x32 (embedded via include_bytes!)

Plus multi-resolution .ico and .icns files in build/. The mark is rendered at
1024px so the icns can ship a full-size ic10 (512pt@2x) entry.

Design: three stacked browser windows (multiple local sites) on a deep
gunmetal squircle. The front window is pumpkin orange and carries a globe,
the two windows behind it are quieter gunmetal so the stack reads as depth.
The warm glow around the front window ties the mark to the app's orange
accent without any lettering, so the icon stays legible down to 16px.
"""

from __future__ import annotations

import io
import os
import struct
from pathlib import Path

from PIL import Image, ImageDraw, ImageFilter

ROOT = Path(__file__).resolve().parent.parent
BUILD = ROOT / "build"
RESOURCES = ROOT / "resources"
ASSETS = ROOT / "src" / "assets"

BG_TOP = (0x2A, 0x3A, 0x4E)                 # #2a3a4e gunmetal
BG_BOTTOM = (0x10, 0x16, 0x1E)              # #10161e
PUMPKIN_TOP = (0xFF, 0x9A, 0x4D)            # #ff9a4d
PUMPKIN_BOTTOM = (0xF0, 0x4E, 0x00)         # #f04e00
SEASALT = (0xF9, 0xFA, 0xFB)                # #f9fafb

SS = 4                                      # supersampling factor

# Window stack geometry, as fractions of the canvas. The two back windows are
# narrower and step upwards so the hero window reads as the top site.
WINDOWS = [
    # (width, top)
    (0.60, 0.14),
    (0.65, 0.24),
    (0.70, 0.34),                           # hero
]
WIN_H = 0.48
WIN_RADIUS = 0.060
BAR_H = 0.085                               # title bar height
DOT_R = 0.013
DOT_X = 0.050
DOT_GAP = 0.046
GLOBE_R = 0.150
GLOBE_STROKE = 0.036


def vertical_gradient(size: int, top: tuple[int, int, int],
                      bottom: tuple[int, int, int]) -> Image.Image:
    """Smooth vertical RGB gradient rendered small and upscaled (linear)."""
    g = Image.new("RGB", (1, size))
    px = g.load()
    for y in range(size):
        t = y / (size - 1)
        px[0, y] = tuple(round(top[i] + (bottom[i] - top[i]) * t) for i in range(3))
    return g.resize((size, size), Image.BILINEAR)


def squircle_mask(size: int, radius_frac: float = 0.225) -> Image.Image:
    mask = Image.new("L", (size, size), 0)
    ImageDraw.Draw(mask).rounded_rectangle(
        (0, 0, size - 1, size - 1), radius=int(size * radius_frac), fill=255)
    return mask


def top_sheen(size: int, alpha: int = 16, stop: float = 0.5) -> Image.Image:
    """White (alpha) mask fading from the top edge downward."""
    mask = Image.new("L", (size, size), 0)
    d = ImageDraw.Draw(mask)
    height = int(size * stop)
    for y in range(height):
        d.line((0, y, size, y), fill=int(alpha * (1 - y / height) ** 1.5))
    return mask


def soft_glow(size: int, center: tuple[float, float], radius: float,
              peak: int) -> Image.Image:
    """Soft elliptical light centered at `center` (fractions of the canvas)."""
    mask = Image.new("L", (size, size), 0)
    d = ImageDraw.Draw(mask)
    cx, cy = center[0] * size, center[1] * size
    steps = 120
    for i in range(steps, 0, -1):
        r = i / steps * radius * size
        d.ellipse((cx - r, cy - r * 0.9, cx + r, cy + r * 0.9),
                  fill=int(peak * (1 - i / steps) ** 1.5))
    return mask


def rounded_mask(size: int, rect: tuple[float, float, float, float],
                 radius: float) -> Image.Image:
    """Rounded-rectangle mask; rect and radius are canvas fractions."""
    x0, y0, x1, y1 = (v * size for v in rect)
    mask = Image.new("L", (size, size), 0)
    ImageDraw.Draw(mask).rounded_rectangle(
        (x0, y0, x1, y1), radius=radius * size, fill=255)
    return mask


def title_bar_mask(size: int, x0: float, y0: float, w: float) -> Image.Image:
    """Mask for a window title bar: rounded top corners, square bottom."""
    S = size
    mask = Image.new("L", (S, S), 0)
    d = ImageDraw.Draw(mask)
    left, top = x0 * S, y0 * S
    right, bottom = (x0 + w) * S, (y0 + BAR_H) * S
    d.rounded_rectangle((left, top, right, bottom),
                        radius=WIN_RADIUS * S, fill=255)
    d.rectangle((left, top + BAR_H * 0.5 * S, right, bottom), fill=255)
    return mask


def draw_window(canvas: Image.Image, size: int, width: float, top: float,
                fill: tuple[int, int, int], bar: tuple[int, int, int],
                dot: tuple[int, int, int]) -> None:
    """Paint one of the two background windows (flat colors, hairline edge)."""
    S = size
    x0 = (0.5 - width / 2) * S
    y0 = top * S
    rect = (x0, y0, x0 + width * S, y0 + WIN_H * S)
    d = ImageDraw.Draw(canvas)
    d.rounded_rectangle(rect, radius=WIN_RADIUS * S, fill=fill)
    d.rectangle((x0, y0 + BAR_H * 0.5 * S, x0 + width * S, y0 + BAR_H * S),
                fill=bar)
    d.rounded_rectangle(rect, radius=WIN_RADIUS * S, outline=(0x46, 0x59, 0x7A),
                        width=max(1, int(S * 0.0022)))
    for k in range(3):
        dx = x0 + (DOT_X + k * DOT_GAP) * S
        r = DOT_R * S
        d.ellipse((dx - r, y0 + (BAR_H / 2) * S - r,
                   dx + r, y0 + (BAR_H / 2) * S + r), fill=dot)


def render_master(size: int = 1024) -> Image.Image:
    """Render the icon at `size` px with 4x supersampling."""
    S = size * SS

    # Deep gunmetal field with a light from above and a warm halo.
    canvas = vertical_gradient(S, BG_TOP, BG_BOTTOM)
    canvas = Image.composite(Image.new("RGB", (S, S), (255, 255, 255)), canvas,
                             top_sheen(S))
    canvas = Image.composite(Image.new("RGB", (S, S), (255, 116, 28)), canvas,
                             soft_glow(S, (0.5, 0.46), 0.62, 26))

    # Two quiet windows behind the hero window.
    draw_window(canvas, S, *WINDOWS[0], (0x2B, 0x3A, 0x4C), (0x1E, 0x29, 0x36),
                (0x55, 0x6B, 0x85))
    draw_window(canvas, S, *WINDOWS[1], (0x39, 0x4D, 0x63), (0x27, 0x35, 0x45),
                (0x60, 0x78, 0x96))

    # Hero window: rounded mask, warm glow, orange gradient.
    win_w, win_top = WINDOWS[2]
    x0 = 0.5 - win_w / 2
    y0 = win_top
    hero = rounded_mask(S, (x0, y0, x0 + win_w, y0 + WIN_H), WIN_RADIUS)
    halo = hero.filter(ImageFilter.GaussianBlur(S * 0.012)).point(
        lambda v: int(v * 0.45))
    halo_layer = Image.new("L", (S, S), 0)
    halo_layer.paste(halo, (0, int(S * 0.008)))
    canvas = Image.composite(Image.new("RGB", (S, S), (255, 116, 28)), canvas,
                             halo_layer)
    canvas.paste(vertical_gradient(S, PUMPKIN_TOP, PUMPKIN_BOTTOM), (0, 0), hero)

    # Hero title bar with three traffic-light dots.
    bar = title_bar_mask(S, x0, y0, win_w)
    canvas.paste(Image.new("RGB", (S, S), (0x16, 0x1F, 0x2A)), (0, 0), bar)
    d = ImageDraw.Draw(canvas)
    bar_mid = (y0 + BAR_H / 2) * S
    for k, color in enumerate([(0xFF, 0xA0, 0x60), (0x6B, 0x83, 0x9F),
                               (0x6B, 0x83, 0x9F)]):
        dx = (x0 + DOT_X + k * DOT_GAP) * S
        r = DOT_R * S
        d.ellipse((dx - r, bar_mid - r, dx + r, bar_mid + r), fill=color)

    # Globe in the hero window body.
    cx = (x0 + win_w / 2) * S
    cy = (y0 + BAR_H + (WIN_H - BAR_H) / 2) * S
    r = GLOBE_R * S
    lw = max(1, int(GLOBE_STROKE * S))
    d.ellipse((cx - r, cy - r, cx + r, cy + r), outline=SEASALT, width=lw)
    d.line((cx - r * 0.97, cy, cx + r * 0.97, cy), fill=SEASALT, width=lw)
    d.ellipse((cx - r * 0.42, cy - r * 0.98, cx + r * 0.42, cy + r * 0.98),
              outline=SEASALT, width=lw)

    # Hairline inner edge for definition on light and dark docks.
    edge = Image.new("L", (S, S), 0)
    ImageDraw.Draw(edge).rounded_rectangle(
        (1, 1, S - 2, S - 2), radius=int(S * 0.225), outline=255,
        width=max(1, int(S * 0.003)))
    canvas = Image.composite(Image.new("RGB", (S, S), (255, 255, 255)), canvas,
                             edge.point(lambda v: int(v * 0.08)))

    out = canvas.convert("RGBA")
    out.putalpha(squircle_mask(S))
    return out.resize((size, size), Image.LANCZOS)


def write_png(img: Image.Image, path: Path, size: int | None = None) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    out = img if size is None else img.resize((size, size), Image.LANCZOS)
    out.save(path, format="PNG", optimize=True)


def write_ico(img: Image.Image, path: Path, sizes: list[int]) -> None:
    """Write a multi-resolution .ico (PNGs inside the .ico container)."""
    path.parent.mkdir(parents=True, exist_ok=True)
    out = path.with_suffix(".ico")
    out.unlink(missing_ok=True)
    # PIL's ICO writer accepts `sizes=[(w,h), ...]` and embeds all of them
    # when saving a single image source.
    img.save(out, format="ICO", sizes=[(s, s) for s in sizes])


def write_icns(master: Image.Image, path: Path) -> None:
    """Write an Apple ICNS container with multiple PNG-encoded entries.

    Apple's ICNS container is just: 'icns' magic + total length, followed by
    typed chunks {'TYPE' (4 ASCII chars) + chunk length (4B big-endian) + PNG bytes}.

    Type codes select the icon by *point size* (and scale), and macOS renders
    them at the pixel size the code declares — mismatched art gets upscaled and
    looks blurry. Canonical iconutil-equivalent set (needs a 1024px master):

      ic11  16pt@2x = 32px    ic12  32pt@2x = 64px
      ic07 128pt@1x = 128px   ic08 256pt@1x = 256px   ic13 128pt@2x = 256px
      ic09 512pt@1x = 512px   ic14 256pt@2x = 512px   ic10 512pt@2x = 1024px
    """
    path.parent.mkdir(parents=True, exist_ok=True)

    # (pixel_size, type_code) — Apple ICNS reference.
    entries: list[tuple[int, str]] = [
        (32, "ic11"),
        (64, "ic12"),
        (128, "ic07"),
        (256, "ic08"),
        (256, "ic13"),
        (512, "ic09"),
        (512, "ic14"),
        (1024, "ic10"),
    ]

    body = bytearray()
    for pixel_size, type_code in entries:
        im = master if master.size[0] == pixel_size else master.resize(
            (pixel_size, pixel_size), Image.LANCZOS)
        buf = io.BytesIO()
        im.save(buf, format="PNG", optimize=True)
        png = buf.getvalue()
        chunk = struct.pack(">4sI", type_code.encode("ascii"), 8 + len(png)) + png
        body.extend(chunk)

    path.write_bytes(struct.pack(">4sI", b"icns", 8 + len(body)) + bytes(body))


def main() -> None:
    # Render at 1024 so the icns can carry a true 512pt@2x entry (ic10).
    master = render_master(1024)

    # 512 copies (used by cargo-packager / desktop files).
    write_png(master, BUILD / "icon.png", 512)
    write_png(master, RESOURCES / "icon.png", 512)

    # Embedded 32x32 (downsampled with LANCZOS).
    write_png(master, ASSETS / "icon_32.png", 32)

    # Multi-res .ico for Windows installers.
    write_ico(master, BUILD / "icon", sizes=[16, 32, 48, 64, 128, 256])

    # .icns for macOS.
    write_icns(master, BUILD / "icon.icns")

    # Sanity print.
    for p in [BUILD / "icon.png", BUILD / "icon.ico", BUILD / "icon.icns",
              RESOURCES / "icon.png", ASSETS / "icon_32.png"]:
        size = os.path.getsize(p)
        print(f"{p}  {size:,} bytes")


if __name__ == "__main__":
    main()
