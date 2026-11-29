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
import math
import pathlib
import random
import subprocess
import sys

from PIL import Image, ImageDraw, ImageFont

OUT = pathlib.Path(__file__).resolve().parent
LAYOUT = json.loads((OUT / "layout.json").read_text())
WIDTH, HEIGHT = LAYOUT["width"], LAYOUT["height"]
IMAGE_HEIGHT = LAYOUT["image_height"]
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


def wobble(seed: int):
    """A smooth, small, repeatable unevenness over t in [0, 1]: a few slow
    sine waves with phases from a fixed seed, so every run draws the same."""
    rng = random.Random(seed)
    waves = [(f, rng.uniform(0, 2 * math.pi), a) for f, a in ((1.3, 0.6), (2.9, 0.3), (5.1, 0.12))]
    return lambda t: sum(a * math.sin(2 * math.pi * f * t + p) for f, p, a in waves)


def bezier(p0, p1, p2, p3, t):
    u = 1 - t
    return tuple(u**3 * a + 3 * u * u * t * b + 3 * u * t * t * c + t**3 * d for a, b, c, d in zip(p0, p1, p2, p3))


def smoothstep(e0, e1, x):
    x = min(max((x - e0) / (e1 - e0), 0.0), 1.0)
    return x * x * (3 - 2 * x)


def background(scale: int, font_path: str) -> Image.Image:
    k = scale * SUPERSAMPLE
    w, h = WIDTH * k, IMAGE_HEIGHT * k

    # A faint vertical gradient over the window, one row at a time, then
    # its last colour down to the bottom of the image.
    image = Image.new("RGB", (w, h), BOTTOM)
    draw = ImageDraw.Draw(image)
    for y in range(HEIGHT * k):
        t = y / (HEIGHT * k - 1)
        draw.line(
            [(0, y), (w, y)],
            fill=tuple(round(a + (b - a) * t) for a, b in zip(TOP, BOTTOM)),
        )

    def marker(points, widths):
        # A marker stroke: a disc stamped every fraction of a pixel along
        # the path, so the width can change smoothly along it.
        for (x, y), width in zip(points, widths):
            r = width * k / 2
            draw.ellipse([x * k - r, y * k - r, x * k + r, y * k + r], fill=ARROW)

    def path(p0, p1, p2, p3, length, seed, sway):
        # Samples close enough at this scale that the discs overlap well.
        n = max(int(length * k * 2), 2)
        noise = wobble(seed)
        points = []
        for i in range(n + 1):
            t = i / n
            x, y = bezier(p0, p1, p2, p3, t)
            # The unevenness of a hand, across the stroke, gone at the ends.
            dx, dy = bezier(p0, p1, p2, p3, min(t + 1e-3, 1))
            ux, uy = bezier(p0, p1, p2, p3, max(t - 1e-3, 0))
            nx, ny = uy - dy, dx - ux
            norm = math.hypot(nx, ny) or 1
            off = sway * noise(t) * math.sin(math.pi * t)
            points.append((x + off * nx / norm, y + off * ny / norm))
        return points

    # A designer's sketch of an arrow: one soft arc from the app towards
    # Applications, rising a little in the middle, in a marker stroke that
    # thickens from a thin tail, with a head of two quick strokes that
    # don't quite meet. Centred between the icons and on their centres.
    middle = (APP_X + APPLICATIONS_X) / 2
    half = (APPLICATIONS_X - APP_X - ICON_SIZE) / 2 * 0.58
    rise = 12
    start = (middle - half, ICON_Y + rise * 0.4)
    tip = (middle + half, ICON_Y + rise * 0.15)
    c1 = (middle - half * 0.45, ICON_Y - rise * 1.1)
    c2 = (middle + half * 0.4, ICON_Y - rise * 1.0)
    length = 2 * half * 1.05

    shaft = path(start, c1, c2, tip, length, seed=11, sway=0.7)
    thickness = wobble(23)
    n = len(shaft) - 1

    def shaft_width(t):
        # Thin at the tail, full through the middle, easing off towards
        # the tip so the head's strokes don't pool there.
        body = 3.8 + 1.4 * smoothstep(0.0, 0.5, t) + 0.5 * thickness(t)
        return body * (0.4 + 0.6 * smoothstep(0.0, 0.2, t)) * (1 - 0.3 * smoothstep(0.8, 1.0, t))

    # The shaft stops just short of where the head meets.
    stop = int(n * 0.975)
    marker(shaft[:stop], [shaft_width(i / n) for i in range(stop)])

    # The head: two short strokes flicked back from near the tip, each
    # starting a little off it so they don't meet exactly, the upper one
    # longer. Their angle follows the shaft's last direction, half way to
    # level, as a hand would draw them.
    ex, ey = shaft[-1]
    px, py = shaft[-int(n * 0.05)]
    heading = 0.5 * math.atan2(ey - py, ex - px)
    for spread, size, (ox, oy), bow, seed in (
        (math.radians(-47), 25, (1.2, -0.6), 1.4, 31),
        (math.radians(43), 21, (-0.9, 1.3), -1.1, 37),
    ):
        a = math.pi + heading + spread
        origin = (ex + ox, ey + oy)
        far = (origin[0] + size * math.cos(a), origin[1] + size * math.sin(a))
        # A slight bow, as a flick of the wrist makes.
        bx, by = bow * -math.sin(a), bow * math.cos(a)
        mid1 = (origin[0] + (far[0] - origin[0]) / 3 + bx, origin[1] + (far[1] - origin[1]) / 3 + by)
        mid2 = (origin[0] + 2 * (far[0] - origin[0]) / 3 + bx, origin[1] + 2 * (far[1] - origin[1]) / 3 + by)
        stroke = path(origin, mid1, mid2, far, size, seed=seed, sway=0.15)
        m = len(stroke) - 1
        # Light where the pen lands, heavier, then lifting off.
        marker(stroke, [(3.0 + 1.8 * smoothstep(0.0, 0.25, i / m)) - 2.0 * smoothstep(0.4, 1.0, i / m) for i in range(m + 1)])

    # One line of help, well below Finder's icon labels, in the size they use.
    font = ImageFont.truetype(font_path, LAYOUT["text_size"] * k)
    draw.text((WIDTH / 2 * k, 336 * k), MESSAGE, font=font, fill=TEXT, anchor="mm")

    return image.resize((WIDTH * scale, IMAGE_HEIGHT * scale), Image.Resampling.LANCZOS)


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
