#!/bin/sh
# Opens a dmg the way a user does, copies the app out of it, and checks the
# copy: signature, Info.plist, icon, and that both programs start. Only the
# dmg for this Mac's own architecture can be run. Checks the dmg's layout
# too.
#
#   sh packaging/macos/test-dmg.sh dist/HatchZip-aarch64.dmg
set -eu

dmg="$1"
mnt=$(mktemp -d)
dest=$(mktemp -d)
cleanup() {
    hdiutil detach "$mnt" -quiet || true
    rm -rf "$dest"
}
trap cleanup EXIT

hdiutil verify "$dmg"
hdiutil attach "$dmg" -nobrowse -readonly -mountpoint "$mnt" -quiet
[ -L "$mnt/Applications" ] || { echo "no Applications link in the dmg" >&2; exit 1; }
# The window dmg-settings.py lays out: only the app and the link to see,
# the background and volume icon there but hidden, the app's extension
# hidden, and the volume named HatchZip.
[ "$(ls "$mnt" | tr '\n' ' ')" = "Applications HatchZip.app " ] || { echo "unexpected files in the dmg: $(ls "$mnt")" >&2; exit 1; }
for f in .DS_Store .background.tiff .VolumeIcon.icns; do
    [ -s "$mnt/$f" ] || { echo "no $f in the dmg" >&2; exit 1; }
done
for f in .background.tiff .VolumeIcon.icns; do
    ls -lO "$mnt/$f" | grep -q ' hidden ' || { echo "$f isn't hidden in the dmg" >&2; exit 1; }
done
[ "$(GetFileInfo -aE "$mnt/HatchZip.app")" = 1 ] || { echo "HatchZip.app shows its extension in the dmg" >&2; exit 1; }
[ "$(diskutil info "$mnt" | sed -n 's/^ *Volume Name: *//p')" = HatchZip ] || { echo "the dmg's volume isn't named HatchZip" >&2; exit 1; }
# ditto keeps the bundle exactly as it is, signature included.
ditto "$mnt/HatchZip.app" "$dest/HatchZip.app"
app="$dest/HatchZip.app"

# The hidden extension is a flag in the bundle's Finder info, outside the
# signature, which strict verification refuses as detritus. Gatekeeper
# doesn't mind it, so the strict check runs on everything else.
xattr -d com.apple.FinderInfo "$app"
codesign --verify --strict --verbose=2 "$app"
plutil -lint "$app/Contents/Info.plist"
[ "$(defaults read "$app/Contents/Info" CFBundleExecutable)" = hatchzip-gui ]
[ -s "$app/Contents/Resources/HatchZip.icns" ]
[ -s "$app/Contents/Resources/man/man1/hatchzip.1" ]
# UnRAR's license has to travel with the programs it's compiled into.
[ -s "$app/Contents/Resources/LICENSE-UNRAR" ] || { echo "no LICENSE-UNRAR in the app" >&2; exit 1; }
for f in hatchzip.bash _hatchzip hatchzip.fish hz.bash _hz hz.fish; do
    [ -s "$app/Contents/Resources/completions/$f" ] || { echo "no completions/$f in the app" >&2; exit 1; }
done

# The Quick Look preview: an app extension in the App Sandbox with nothing
# added to it, so it can only read the file it previews.
appex="$app/Contents/PlugIns/HatchZipPreview.appex"
[ -x "$appex/Contents/MacOS/hatchzip-preview" ] || { echo "no Quick Look preview in the app" >&2; exit 1; }
plutil -lint "$appex/Contents/Info.plist"
[ "$(defaults read "$appex/Contents/Info" CFBundleIdentifier)" = io.github.xevrion.hatchzip.preview ]
codesign --verify --strict --verbose=2 "$appex"
entitlements=$(codesign -d --entitlements - --xml "$appex" 2>/dev/null | plutil -convert json -o - -)
[ "$entitlements" = '{"com.apple.security.app-sandbox":true}' ] || { echo "the preview's entitlements are $entitlements" >&2; exit 1; }
python3 .github/scripts/no-network.py "$appex/Contents/MacOS/hatchzip-preview"

"$app/Contents/MacOS/hatchzip" --version
python3 .github/scripts/smoke.py "$app/Contents/MacOS/hatchzip"
"$app/Contents/MacOS/hatchzip-gui" --help >/dev/null
echo "test-dmg: $(basename "$dmg") is good"
