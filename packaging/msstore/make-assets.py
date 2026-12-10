#!/usr/bin/env python3
"""Renders the logos the Microsoft Store package needs from the app icon.

    python3 -I packaging/msstore/make-assets.py

Needs rsvg-convert (librsvg) and, if it's installed, uses oxipng to shrink
the files. The PNGs are committed, like the rest of the icon set, so
building the package never needs librsvg.

The icon is drawn on a 16 px grid (see assets/icon/hatchzip.svg), so each
logo places it at a multiple of 16 px on a whole pixel, centred on a
transparent canvas of the size Windows asks for. 16 and 24 px use their own
pixel-fitted drawings. Every file goes in packaging/msstore/Assets/, named
the way MakePri reads scale and target-size qualifiers.
"""

import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
ICON = HERE.parent.parent / "assets" / "icon"
OUT = HERE / "Assets"

SCALES = [100, 125, 150, 200, 400]
# The sizes File Explorer, the taskbar and Start ask for; 256 is the one
# Explorer's large icon view uses.
TARGET_SIZES = [16, 24, 32, 48, 256]

# name, width and height at scale 100, how much of the shorter side the
# icon may fill. The Store logo and the app list icon are the icon itself;
# tiles keep the margin Windows' own tiles have.
LOGOS = [
    ("StoreLogo", 50, 50, 1.0),
    ("Square44x44Logo", 44, 44, 1.0),
    ("Square150x150Logo", 150, 150, 0.66),
    ("Wide310x150Logo", 310, 150, 0.66),
    ("SmallTile", 71, 71, 0.66),
    ("LargeTile", 310, 310, 0.66),
]


def drawing(size: int) -> tuple[Path, int]:
    """The drawing to use for an icon of at most `size` px, and its size."""
    if size < 24:
        return ICON / "hatchzip-16.svg", 16
    if size < 32:
        return ICON / "hatchzip-24.svg", 24
    return ICON / "hatchzip.svg", size // 16 * 16


def inner(svg: Path) -> tuple[str, str]:
    text = svg.read_text()
    view_box = re.search(r'viewBox="([^"]+)"', text).group(1)
    body = re.search(r"<svg[^>]*>(.*)</svg>", text, re.S).group(1)
    return view_box, body


def render(width: int, height: int, fill: float, out: Path, tmp: Path) -> None:
    svg, size = drawing(int(min(width, height) * fill))
    view_box, body = inner(svg)
    x, y = (width - size) // 2, (height - size) // 2
    wrapper = tmp / "logo.svg"
    wrapper.write_text(
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}">'
        f'<svg x="{x}" y="{y}" width="{size}" height="{size}" viewBox="{view_box}">'
        f"{body}</svg></svg>"
    )
    subprocess.run(["rsvg-convert", "-o", str(out), str(wrapper)], check=True)


def main() -> int:
    if not shutil.which("rsvg-convert"):
        print("rsvg-convert not found; install librsvg", file=sys.stderr)
        return 1
    if OUT.exists():
        shutil.rmtree(OUT)
    OUT.mkdir()
    with tempfile.TemporaryDirectory() as t:
        tmp = Path(t)
        for name, w, h, fill in LOGOS:
            for scale in SCALES:
                sw, sh = round(w * scale / 100), round(h * scale / 100)
                render(sw, sh, fill, OUT / f"{name}.scale-{scale}.png", tmp)
        # Unplated icons, drawn with no tile behind them, for the taskbar and
        # Explorer. The icon has its own background, so the light-theme
        # variant is the same picture.
        for size in TARGET_SIZES:
            first = OUT / f"Square44x44Logo.targetsize-{size}.png"
            render(size, size, 1.0, first, tmp)
            for form in ("altform-unplated", "altform-lightunplated"):
                shutil.copy(first, OUT / f"Square44x44Logo.targetsize-{size}_{form}.png")
    if shutil.which("oxipng"):
        subprocess.run(["oxipng", "-q", "-o", "4", "--strip", "all", *map(str, OUT.glob("*.png"))], check=True)
    print(f"wrote {len(list(OUT.glob('*.png')))} files in {OUT}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
