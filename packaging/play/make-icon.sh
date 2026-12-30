#!/usr/bin/env bash
# Renders graphics/icon-512.png, the 512 x 512 Play Store icon: the app's launcher
# icon (assets/icon/hatchzip.svg on #fafafa, the adaptive icon's background)
# as an opaque 32-bit PNG. Needs rsvg-convert and ImageMagick.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
rsvg-convert -w 408 -h 408 "$here/../../assets/icon/hatchzip.svg" -o "$tmp/mark.png"
magick -size 512x512 'xc:#fafafa' "$tmp/mark.png" -geometry +52+52 -composite \
  -alpha set -strip "PNG32:$here/graphics/icon-512.png"
# Play asks for a "32-bit PNG": --nc keeps the RGBA colour type.
if command -v oxipng >/dev/null; then oxipng -q -o max --nc --strip all "$here/graphics/icon-512.png"; fi
magick identify "$here/graphics/icon-512.png"
