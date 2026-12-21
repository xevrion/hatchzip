#!/usr/bin/env python3
"""Renders the HatchZip icon into every file the packages need.

    python3 -I assets/icon/build.py

Needs rsvg-convert (librsvg) and the Python standard library. The macOS
icon is rebuilt only when Apple's iconutil is available.

Writes, all committed so packaging never needs librsvg:
    assets/icon/png/hatchzip-<size>.png
    assets/icon/hatchzip.ico      Windows, 16 to 256 px
    assets/icon/hatchzip.icns     macOS, 16 to 512 px at 1x and 2x
    packaging/linux/icons/hicolor/<size>x<size>/apps/<APP_ID>.png
    packaging/linux/icons/hicolor/scalable/apps/<APP_ID>.svg
"""

import shutil
import struct
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
APP_ID = "io.github.xevrion.hatchzip"
SIZES = [16, 24, 32, 48, 64, 128, 256, 512, 1024]
ICO_SIZES = [16, 24, 32, 48, 64, 128, 256]
# The hicolor theme has no 1024 folder, and nothing on Linux asks for one.
HICOLOR_SIZES = [16, 24, 32, 48, 64, 128, 256, 512]
ICNS_POINTS = [16, 32, 128, 256, 512]


def source_for(size: int) -> Path:
    # The smallest sizes have their own pixel-fitted drawings; see the
    # comments inside each SVG.
    return HERE / {16: "hatchzip-16.svg", 24: "hatchzip-24.svg"}.get(size, "hatchzip.svg")


def render(source: Path, size: int, out: Path) -> None:
    subprocess.run(
        ["rsvg-convert", "-w", str(size), "-h", str(size), "-o", str(out), str(source)],
        check=True,
    )


def write_ico(pngs: dict[int, bytes], out: Path) -> None:
    # Windows Vista and later read PNG entries at every size, and HatchZip
    # needs Windows 10, so the older bitmap entries aren't worth the code.
    header = struct.pack("<HHH", 0, 1, len(ICO_SIZES))
    offset = len(header) + 16 * len(ICO_SIZES)
    entries, data = b"", b""
    for size in ICO_SIZES:
        png = pngs[size]
        # A width or height of 0 means 256.
        entries += struct.pack("<BBBBHHII", size % 256, size % 256, 0, 0, 1, 32, len(png), offset)
        offset += len(png)
        data += png
    out.write_bytes(header + entries + data)


def write_icns(out: Path) -> None:
    # iconutil encodes the two small 1x slots as ARGB instead of PNG.
    with tempfile.TemporaryDirectory() as tmp:
        iconset = Path(tmp) / "HatchZip.iconset"
        iconset.mkdir()
        for points in ICNS_POINTS:
            for scale, suffix in [(1, ""), (2, "@2x")]:
                size = points * scale
                # The documents under the lid disappear at Finder list sizes.
                variant = f"-{size}" if size in (16, 32) else ""
                source = HERE / "macos" / f"hatchzip-macos{variant}.svg"
                render(source, size, iconset / f"icon_{points}x{points}{suffix}.png")
        subprocess.run(["iconutil", "-c", "icns", "-o", str(out), str(iconset)], check=True)


def main() -> int:
    if shutil.which("rsvg-convert") is None:
        print("build.py needs rsvg-convert (librsvg2-tools on Fedora, librsvg2-bin on Debian)", file=sys.stderr)
        return 1
    png_dir = HERE / "png"
    png_dir.mkdir(exist_ok=True)
    pngs = {}
    for size in SIZES:
        out = png_dir / f"hatchzip-{size}.png"
        render(source_for(size), size, out)
        pngs[size] = out.read_bytes()
    write_ico(pngs, HERE / "hatchzip.ico")
    if shutil.which("iconutil"):
        write_icns(HERE / "hatchzip.icns")
        print("wrote hatchzip.icns")
    else:
        print("skipped hatchzip.icns (needs iconutil on macOS)")

    hicolor = ROOT / "packaging/linux/icons/hicolor"
    for size in HICOLOR_SIZES:
        dest = hicolor / f"{size}x{size}/apps/{APP_ID}.png"
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_bytes(pngs[size])
    scalable = hicolor / f"scalable/apps/{APP_ID}.svg"
    scalable.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(HERE / "hatchzip.svg", scalable)
    print(f"wrote {len(SIZES)} PNGs, hatchzip.ico and the hicolor icons")
    return 0


if __name__ == "__main__":
    sys.exit(main())
