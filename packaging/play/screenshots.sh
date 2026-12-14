#!/usr/bin/env bash
# Captures the Google Play phone screenshots (Start, Check, Progress, Done)
# from the app on a running emulator, through the same instrumented WalkTest
# the android workflow runs, and writes them as 1080 x 1920 PNGs without an
# alpha channel, as Play asks.
#
#   screenshots.sh <folder with the debug and test APKs> <output folder>
#
# The play-screenshots workflow runs it. On a desk: start an emulator, build
# with `gradle assemblePlayDebug assemblePlayDebugAndroidTest` in android/app, copy
# the two APKs into one folder as hatchzip-debug.apk and
# hatchzip-debug-androidTest.apk, and run this. Needs ImageMagick.
#
# The debug build runs FakeEngine (src/debug), so the numbers on the Progress
# screen are the fake's, not a measurement. The screens are the app's own.
set -euo pipefail

apks=${1:?folder with hatchzip-debug.apk and hatchzip-debug-androidTest.apk}
out=${2:?output folder}
runner=dev.hatchzip.app.test/androidx.test.runner.AndroidJUnitRunner
# A plain name, never a brand. The fake reads only the size, so zeros will
# do; 1,200 MiB keeps the fake's run (40 MB/s) going long enough to catch.
archive=photos-2024.zip
mib=1200
shared=/sdcard/Download/hatchzip-verify
shots=/data/local/tmp/hatchzip-app

mkdir -p "$out/raw"

adb wait-for-device
until [ "$(adb shell getprop sys.boot_completed | tr -d '\r')" = 1 ]; do sleep 2; done
waited=0
until adb shell "mkdir -p $shared && echo ready > $shared/.ready && rm $shared/.ready" >/dev/null 2>&1; do
    sleep 2
    waited=$((waited + 2))
    [ "$waited" -lt 180 ] || { echo "Shared storage did not become writable." >&2; exit 1; }
done
api=$(adb shell getprop ro.build.version.sdk | tr -d '\r')

# 9:16 at 1080 px, the size Play needs to consider a listing for featuring.
adb shell wm size 1080x1920
adb shell wm density 420
# A clean status bar: fixed time, full battery, no notification icons.
adb shell settings put global sysui_demo_allowed 1
demo() { adb shell am broadcast -a com.android.systemui.demo -e command "$@" >/dev/null; }
demo enter
demo clock -e hhmm 1000
demo battery -e level 100 -e plugged false
demo network -e wifi show -e level 4
demo network -e mobile show -e datatype none -e level 4
demo notifications -e visible false

adb install -r -t "$apks/hatchzip-debug.apk"
adb install -r -t "$apks/hatchzip-debug-androidTest.apk"
adb shell rm -rf "$shots"
adb shell "dd if=/dev/zero of=$shared/$archive bs=1048576 count=$mib" 2>/dev/null

label=walk-${archive%.*}
check_png=$shots/api$api-$label-2-check.png
adb shell am instrument -w -e archive "$archive" -e class dev.hatchzip.app.WalkTest "$runner" |
    tr -d '\r' >"$out/walk.txt" &
walk=$!

# WalkTest taps Extract right after its Check screenshot; the Progress
# screen is caught a few seconds into the run, while it is still going.
progress=""
for _ in $(seq 1 240); do
    if adb shell "[ -s $check_png ]" 2>/dev/null; then
        sleep 8
        adb exec-out screencap -p >"$out/raw/progress.png"
        progress=1
        break
    fi
    kill -0 "$walk" 2>/dev/null || break
    sleep 1
done

status=0
wait "$walk" || status=1
cat "$out/walk.txt"
grep -q '^OK (' "$out/walk.txt" || status=1
[ -n "$progress" ] || { echo "The Check screenshot never appeared, so Progress was not caught." >&2; status=1; }

adb pull "$shots" "$out/raw/walk" >/dev/null || status=1
adb shell rm -f "$shared/$archive"
demo exit
adb shell wm size reset
adb shell wm density reset

# WalkTest's third shot is the finished run (its "Finished" state with
# Done), and its fourth is the Start screen it goes back to.
names=(01-start 02-check 03-progress 04-done)
sources=(
    "$out/raw/walk/api$api-$label-1-start.png"
    "$out/raw/walk/api$api-$label-2-check.png"
    "$out/raw/progress.png"
    "$out/raw/walk/api$api-$label-3-progress.png"
)
if command -v magick >/dev/null; then im=(magick); id=(magick identify); else im=(convert); id=(identify); fi
mkdir -p "$out/phoneScreenshots"
for i in "${!names[@]}"; do
    src=${sources[$i]}
    dst=$out/phoneScreenshots/${names[$i]}-en-light.png
    if [ ! -s "$src" ]; then
        echo "missing: $src" >&2
        status=1
        continue
    fi
    "${im[@]}" "$src" -background white -alpha remove -alpha off -strip "PNG24:$dst"
    size=$("${id[@]}" -format '%wx%h' "$dst")
    echo "$dst $size"
    [ "$size" = 1080x1920 ] || { echo "$dst is $size, not 1080x1920" >&2; status=1; }
done

exit "$status"
