#!/usr/bin/env bash
# Renders feature-graphic.svg to feature-graphic.png, the 1024 x 500 feature
# graphic Google Play asks for: 24-bit PNG, no alpha. Needs rsvg-convert
# (librsvg) and ImageMagick. The text uses the system's Helvetica or Arial,
# so check the PNG by eye after rendering on another machine.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
tmp=$(mktemp)
trap 'rm -f "$tmp"' EXIT
rsvg-convert -w 1024 -h 500 "$here/feature-graphic.svg" -o "$tmp"
magick "$tmp" -background '#fafafa' -alpha remove -alpha off -strip "PNG24:$here/feature-graphic.png"
magick identify "$here/feature-graphic.png"
