#!/usr/bin/env bash
# Renders graphics/icon-512.png, the 512 x 512 Play Store icon: the app's launcher
# icon (assets/icon/hatchzip.svg on #fafafa, the adaptive icon's background)
# as a full opaque square, saved as a 32-bit PNG. The drawing is 320 px (20 px a grid unit, so its
# edges stay on whole pixels), 96 px in from each side, which keeps its
# corners inside Play's rounded mask (radius 30% of the size). On a phone
# the launcher shows the drawing at the same share of the visible icon:
# 44 dp of the 72 dp a mask keeps. Needs rsvg-convert, ImageMagick and,
# optionally, oxipng.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
rsvg-convert -w 320 -h 320 "$here/../../assets/icon/hatchzip.svg" -o "$tmp/mark.png"
magick -size 512x512 'xc:#fafafa' "$tmp/mark.png" -geometry +96+96 -composite \
  -alpha set -strip "PNG32:$here/graphics/icon-512.png"
# Play asks for a "32-bit PNG": --nc keeps the RGBA colour type.
if command -v oxipng >/dev/null; then oxipng -q -o max --nc --strip all "$here/graphics/icon-512.png"; fi
magick identify "$here/graphics/icon-512.png"
