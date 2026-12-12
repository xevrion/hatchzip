#!/usr/bin/env bash
# Installs a release APK on the emulator the android release workflow
# started, opens it and checks it reaches the Start screen. Opening it loads
# libhatchzip_android.so and calls the bridge (init, then listRuns for the
# Start screen), so a minified build that lost a native method, or a library
# that does not load, fails here instead of on a phone.
#
#   release-smoke.sh <release APK, signed> <evidence folder>
set -euo pipefail

apk=${1:?a signed release APK}
out=${2:?evidence folder}
package=dev.hatchzip.app
mkdir -p "$out"

adb wait-for-device
until [ "$(adb shell getprop sys.boot_completed | tr -d '\r')" = 1 ]; do sleep 2; done

adb install -r "$apk"
adb logcat -c
adb shell am start -W -n "$package/.MainActivity" | tee "$out/am-start.txt"

# The Start screen asks the engine for unfinished runs as it opens. Wait for
# its button, or for the process to die.
found=0
for _ in $(seq 1 30); do
    sleep 2
    adb shell uiautomator dump /sdcard/window.xml >/dev/null 2>&1 || continue
    adb exec-out cat /sdcard/window.xml >"$out/window.xml" || continue
    if grep -q 'text="Pick an archive"' "$out/window.xml"; then
        found=1
        break
    fi
    adb shell pidof "$package" >/dev/null || break
done

adb logcat -d >"$out/logcat.txt"
adb exec-out screencap -p >"$out/start-screen.png" || true

status=0
crashed=$(grep -A2 "FATAL EXCEPTION" "$out/logcat.txt" | grep "Process: $package" || true)
if [ -n "$crashed" ] ||
    grep -E "UnsatisfiedLinkError|No implementation found|ExceptionInInitializerError" "$out/logcat.txt"; then
    echo "The release build failed while opening; see logcat.txt." >&2
    status=1
fi
if ! adb shell pidof "$package" >/dev/null; then
    echo "The app is not running after opening." >&2
    status=1
fi
if [ "$found" != 1 ]; then
    echo "The Start screen never showed \"Pick an archive\"." >&2
    status=1
fi
[ "$status" = 0 ] && echo "OK: the release build opened to the Start screen with the engine loaded."
exit "$status"
