"""Draws the background of the dmg window, at 1x and 2x.

The images are committed, so the release build doesn't need Pillow. Run
this again only to change them, on a Mac (for tiffutil), with Inter 4.1
Regular, which is under the SIL Open Font License
(https://github.com/rsms/inter/releases/tag/v4.1):

    uv run -q --no-project --python 3.12 --with pillow \
        python packaging/macos/dmg-background/make.py path/to/Inter-Regular.ttf

The window's size and the icons' places come from layout.json, which
packaging/macos/dmg-settings.py reads too, so the arrow stays between the
icons. Change them there and run this again.
"""

import json
import pathlib
import subprocess
import sys

from PIL import Image, ImageDraw, ImageFont

OUT = pathlib.Path(__file__).resolve().parent
LAYOUT = json.loads((OUT / "layout.json").read_text())
WIDTH, HEIGHT = LAYOUT["width"], LAYOUT["height"]
ICON_Y = LAYOUT["icon_y"]
APP_X, APPLICATIONS_X = LAYOUT["app_x"], LAYOUT["applications_x"]
ICON_SIZE = LAYOUT["icon_size"]

TOP = (0xF5, 0xF5, 0xF7)
BOTTOM = (0xEC, 0xEC, 0xEE)
ARROW = (0xF0, 0xB4, 0x00)
TEXT = (0x6E, 0x6E, 0x6E)
MESSAGE = "Drag HatchZip to Applications to install"

# Drawn this many times larger than the output and scaled down, which
# antialiases the arrow and the text alike.
SUPERSAMPLE = 4


def background(scale: int, font_path: str) -> Image.Image:
    k = scale * SUPERSAMPLE
    w, h = WIDTH * k, HEIGHT * k

    # A faint vertical gradient, one row at a time.
    image = Image.new("RGB", (w, h))
    draw = ImageDraw.Draw(image)
    for y in range(h):
        t = y / (h - 1)
        draw.line(
            [(0, y), (w, y)],
            fill=tuple(round(a + (b - a) * t) for a, b in zip(TOP, BOTTOM)),
        )

    def stroke(p0, p1, width):
        # A line with round caps: Pillow's own lines end square.
        (x0, y0), (x1, y1) = p0, p1
        width *= k
        draw.line([(x0 * k, y0 * k), (x1 * k, y1 * k)], fill=ARROW, width=round(width))
        r = width / 2
        for x, y in (p0, p1):
            draw.ellipse([x * k - r, y * k - r, x * k + r, y * k + r], fill=ARROW)

    # Shaped like SF Symbols' arrow.right: one stroke weight, round caps,
    # a head at right angles. It is centred between the two icons and on
    # their centres, with room on either side.
    weight = 5
    middle = (APP_X + APPLICATIONS_X) / 2
    half = (APPLICATIONS_X - APP_X - ICON_SIZE) / 2 * 0.5
    start, end = middle - half, middle + half
    head = half * 0.42
    stroke((start, ICON_Y), (end, ICON_Y), weight)
    stroke((end - head, ICON_Y - head), (end, ICON_Y), weight)
    stroke((end - head, ICON_Y + head), (end, ICON_Y), weight)

    # One line of help, well below Finder's icon labels, in the size they use.
    font = ImageFont.truetype(font_path, LAYOUT["text_size"] * k)
    draw.text((WIDTH / 2 * k, 336 * k), MESSAGE, font=font, fill=TEXT, anchor="mm")

    return image.resize((WIDTH * scale, HEIGHT * scale), Image.Resampling.LANCZOS)


def main() -> None:
    font_path = sys.argv[1]
    one = OUT / "background.png"
    two = OUT / "background@2x.png"
    for scale, path in ((1, one), (2, two)):
        # 72 and 144 dpi, so both read as the same size in points.
        background(scale, font_path).save(path, dpi=(72 * scale, 72 * scale), optimize=True)
    # One TIFF with both, from which Finder picks by the screen's scale.
    subprocess.run(
        ["tiffutil", "-cathidpicheck", str(one), str(two), "-out", str(OUT / "background.tiff")],
        check=True,
    )


if __name__ == "__main__":
    main()
