#!/bin/sh
# Builds dist/HatchZip-<arch>.dmg: HatchZip.app next to a link to
# /Applications, to drag it onto, in a window laid out for that. Runs on a
# Mac (hdiutil, codesign, and dmgbuild from requirements-dmg.txt, or the
# one DMGBUILD names), from the repository root:
#
#   sh packaging/macos/build-dmg.sh aarch64 \
#       target/aarch64-apple-darwin/release/hatchzip-gui \
#       dist/hatchzip-aarch64-macos \
#       updater/target/aarch64-apple-darwin/release/hatchzip-updater \
#       target/aarch64-apple-darwin/release/hatchzip-preview
#
# The third argument is the unpacked CLI release tarball. Its hatchzip, man
# page and shell completions go inside the app too, so the one download has everything; the
# app's README section in packaging/README.md shows how to put them on PATH.
# The fourth, optional, is the update helper (updater/README.md), which goes
# next to the app's program; without it the app has no update checks. The
# fifth, optional, is the Quick Look preview (crates/quicklook), which goes
# in Contents/PlugIns as an app extension; without it Space in Finder shows
# no contents for archives.
#
# By default the app is signed ad hoc, which Apple Silicon requires to run
# anything at all; Gatekeeper still asks the user to confirm the first
# launch. With MACOS_SIGN_IDENTITY set to a Developer ID Application
# identity in the keychain search list (its name or SHA-1), the programs and
# the bundle are signed with it under the hardened runtime, and so is the
# dmg. The preview is signed with packaging/macos/preview.entitlements either
# way: the system loads no app extension outside the App Sandbox. Notarizing the dmg is left to the caller; see "macOS: signing and
# notarization" in packaging/README.md.
set -eu

arch="$1"
gui="$2"
cli="$3"
updater="${4:-}"
preview="${5:-}"

# Read from the workspace rather than by running the CLI, since the Intel
# build can't run on an Apple Silicon Mac without Rosetta.
version="${HATCHZIP_VERSION:-$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)}"
[ -n "$version" ] || { echo "build-dmg.sh: no version in Cargo.toml" >&2; exit 1; }

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
app="$stage/HatchZip.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources/man/man1"

cp "$gui" "$app/Contents/MacOS/hatchzip-gui"
cp "$cli/hatchzip" "$app/Contents/MacOS/hatchzip"
chmod 755 "$app/Contents/MacOS/hatchzip-gui" "$app/Contents/MacOS/hatchzip"
bins="hatchzip hatchzip-gui"
if [ -n "$updater" ]; then
    cp "$updater" "$app/Contents/MacOS/hatchzip-updater"
    chmod 755 "$app/Contents/MacOS/hatchzip-updater"
    bins="$bins hatchzip-updater"
fi
appex="$app/Contents/PlugIns/HatchZipPreview.appex"
if [ -n "$preview" ]; then
    mkdir -p "$appex/Contents/MacOS"
    cp "$preview" "$appex/Contents/MacOS/hatchzip-preview"
    chmod 755 "$appex/Contents/MacOS/hatchzip-preview"
    sed "s/@VERSION@/$version/g" packaging/macos/Preview-Info.plist > "$appex/Contents/Info.plist"
    plutil -lint "$appex/Contents/Info.plist"
fi
cp "$cli/man/hatchzip.1" "$app/Contents/Resources/man/man1/hatchzip.1"
# bash, zsh and fish completions for hatchzip and hz, as the deb and rpm
# install them.
cp -R "$cli/completions" "$app/Contents/Resources/completions"
# The licenses, UnRAR's included: its source is compiled into both programs
# and its license has to travel with them.
cp "$cli/LICENSE-MIT" "$cli/LICENSE-APACHE" "$cli/LICENSE-UNRAR" "$app/Contents/Resources/"
cp assets/icon/hatchzip.icns "$app/Contents/Resources/HatchZip.icns"
sed "s/@VERSION@/$version/g" packaging/macos/Info.plist > "$app/Contents/Info.plist"
printf 'APPL????' > "$app/Contents/PkgInfo"
plutil -lint "$app/Contents/Info.plist"

# Inside out: the programs and the preview first, then the bundle, whose
# signature covers them. No --deep: it signs nested code with the bundle's options, which is
# not what each piece needs. No entitlements either: the app draws with
# OpenGL and has no JIT, unsigned libraries or Apple Events to send, so the
# hardened runtime's defaults fit it.
identity="${MACOS_SIGN_IDENTITY:-}"
if [ -n "$identity" ]; then
    # The preview before the programs: signing hatchzip-gui, the bundle's
    # main executable, checks the nested code, and an Intel preview has no
    # signature from the linker.
    [ -z "$preview" ] || codesign --force --timestamp --options runtime \
        --entitlements packaging/macos/preview.entitlements --sign "$identity" "$appex"
    for bin in $bins; do
        codesign --force --timestamp --options runtime --sign "$identity" "$app/Contents/MacOS/$bin"
    done
    codesign --force --timestamp --options runtime --sign "$identity" "$app"
else
    codesign --force --sign - "$app/Contents/MacOS/hatchzip"
    [ -z "$updater" ] || codesign --force --sign - "$app/Contents/MacOS/hatchzip-updater"
    [ -z "$preview" ] || codesign --force --sign - --entitlements packaging/macos/preview.entitlements "$appex"
    codesign --force --sign - "$app"
fi
codesign --verify --strict --verbose=2 "$app"

# dmgbuild adds the Applications link, the background and the volume icon,
# and writes the window layout itself; dmg-settings.py has the details.
mkdir -p dist
"${DMGBUILD:-dmgbuild}" -s packaging/macos/dmg-settings.py -D app="$app" HatchZip "dist/HatchZip-$arch.dmg"
if [ -n "$identity" ]; then
    codesign --force --timestamp --sign "$identity" "dist/HatchZip-$arch.dmg"
    codesign --verify --strict --verbose=2 "dist/HatchZip-$arch.dmg"
fi
