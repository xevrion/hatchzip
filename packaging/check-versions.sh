#!/bin/sh
# Prints the version each package manifest in packaging/ is at, next to the
# workspace version in Cargo.toml. With --strict, exits 1 if any differs.
# Reads files only; no network.
#
#   sh packaging/check-versions.sh [--strict]

set -eu

strict=0
case "${1:-}" in
    --strict) strict=1 ;;
    '') ;;
    *) echo "usage: $0 [--strict]" >&2; exit 2 ;;
esac

root=$(cd "$(dirname "$0")/.." && pwd)
p="$root/packaging"

# The first match of a sed -E expression that prints with /p.
first() {
    sed -n -E "$1" "$2" 2>/dev/null | head -n 1
}

cargo=$(first 's/^version = "([^"]+)".*/\1/p' "$root/Cargo.toml")
[ -n "$cargo" ] || { echo "no version in Cargo.toml" >&2; exit 2; }

drift=0
row() {
    name=$1 ver=${2:-}
    if [ -z "$ver" ]; then
        ver='?' mark='DRIFT (not found)'
    elif [ "$ver" = "$cargo" ]; then
        mark=ok
    else
        mark=DRIFT
    fi
    [ "$mark" = ok ] || drift=1
    printf '%-24s %-10s %s\n' "$name" "$ver" "$mark"
}

printf '%-24s %-10s %s\n' 'Cargo.toml' "$cargo" ''
row 'aur/hatchzip' "$(first 's/^pkgver=(.+)$/\1/p' "$p/aur/hatchzip/PKGBUILD")"
row 'aur/hatchzip-bin' "$(first 's/^pkgver=(.+)$/\1/p' "$p/aur/hatchzip-bin/PKGBUILD")"
row 'chocolatey' "$(first 's/.*<version>([^<]+)<\/version>.*/\1/p' "$p/chocolatey/hatchzip.nuspec")"
row 'homebrew cask' "$(first 's/^ *version "([^"]+)".*/\1/p' "$p/homebrew/Casks/hatchzip.rb")"
row 'homebrew formula' "$(first 's/.*releases\/download\/v([^/]+)\/.*/\1/p' "$p/homebrew/Formula/hatchzip.rb")"
row 'homebrew core' "$(first 's/.*refs\/tags\/v([^/]+)\.tar\.gz.*/\1/p' "$p/homebrew/core/hatchzip.rb")"
row 'scoop' "$(first 's/^ *"version": *"([^"]+)".*/\1/p' "$p/scoop/hatchzip.json")"
row 'snap' "$(first "s/^version: *'?([^']+)'?\$/\\1/p" "$p/snap/snapcraft.yaml")"
row 'flatpak tag' "$(first 's/^ *tag: *v(.+)$/\1/p' "$p/flatpak/io.github.xevrion.hatchzip.yml")"
row 'flatpak metainfo' "$(first 's/.*<release version="([^"]+)".*/\1/p' "$p/flatpak/io.github.xevrion.hatchzip.metainfo.xml")"

# winget keeps one folder per version; the newest folder is the one to check.
wdir="$p/winget/manifests/x/Xevrion/HatchZip"
if [ -d "$wdir" ]; then
    wver=$(ls "$wdir" | sort -t. -k1,1n -k2,2n -k3,3n | tail -n 1)
    wfile="$wdir/$wver/Xevrion.HatchZip.yaml"
    row 'winget' "$(first 's/^PackageVersion: *(.+)$/\1/p' "$wfile")"
fi

if [ "$strict" = 1 ] && [ "$drift" = 1 ]; then
    exit 1
fi
exit 0
