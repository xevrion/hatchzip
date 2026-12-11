#!/usr/bin/env bash
# Runs the app's instrumented tests and hatchzip-android-ctl on the emulator
# the android workflow started, and keeps the evidence.
#
#   emulator.sh <folder with the debug and test APKs> <evidence folder>
#
# GrantRoutesTest answers the open question in docs/android.md (which routes
# give the app a persistable grant without a person); its result lines are
# printed and kept in grant-routes.jsonl. WalkTest walks the screens through
# the system picker. CheckTest shows the Check screen for an archive that
# fits, one that does not, and a taken output folder. Then the driver runs
# once on generated archives.
set -euo pipefail

apks=${1:?folder with hatchzip-debug.apk and hatchzip-debug-androidTest.apk}
out=${2:?evidence folder}
here=$(cd "$(dirname "$0")" && pwd)
runner=dev.hatchzip.app.test/androidx.test.runner.AndroidJUnitRunner

mkdir -p "$out"

adb wait-for-device
until [ "$(adb shell getprop sys.boot_completed | tr -d '\r')" = 1 ]; do sleep 2; done
# For a while after boot MediaProvider answers new files with EPERM.
waited=0
until adb shell "mkdir -p /sdcard/Download && echo ready > /sdcard/Download/.hatchzip-ready && rm /sdcard/Download/.hatchzip-ready" >/dev/null 2>&1; do
    sleep 2
    waited=$((waited + 2))
    [ "$waited" -lt 180 ] || { echo "Shared storage did not become writable." >&2; exit 1; }
done

adb install -r -t "$apks/hatchzip-debug.apk"
adb install -r -t "$apks/hatchzip-debug-androidTest.apk"
adb shell rm -rf /data/local/tmp/hatchzip-app
adb shell run-as dev.hatchzip.app rm -f files/results.jsonl

# The tests' result lines, from a file in the app's storage (the route
# tests clear logcat as they go). $1 is the check: grant_route or walk.
lines() {
    adb exec-out run-as dev.hatchzip.app cat files/results.jsonl 2>/dev/null | grep "\"check\":\"$1\"" || true
}

# Runs one test class; its output is kept, and the job fails if it failed.
instrument() {
    local class=$1 log=$out/$2.txt
    # A test class that hangs ends here, so the steps after it still run.
    timeout 900 adb shell am instrument -w -e class "dev.hatchzip.app.$class" "$runner" | tr -d '\r' | tee "$log"
    grep -q '^OK (' "$log"
}

status=0

instrument LaunchTest launch || status=1

adb logcat -c
instrument GrantRoutesTest grant-routes || status=1

# Route a-shell again, from here, where adb shows what am prints on stderr:
# the reason the shell cannot hand the app a grant.
adb shell "mkdir -p /sdcard/Download/hatchzip-verify && echo probe > /sdcard/Download/hatchzip-verify/route-a-shell-host.bin"
adb shell am start -W -a android.intent.action.VIEW \
    -d content://com.android.externalstorage.documents/document/primary%3ADownload%2Fhatchzip-verify%2Froute-a-shell-host.bin \
    -n dev.hatchzip.app/.MainActivity \
    --grant-read-uri-permission --grant-write-uri-permission --grant-persistable-uri-permission 2>&1 |
    tr -d '\r' | tee "$out/route-a-shell-am.txt" || true
adb shell rm -f /sdcard/Download/hatchzip-verify/route-a-shell-host.bin
lines grant_route | tee "$out/grant-routes.jsonl"
# The whole log, for why a route was refused (ActivityManager, UriGrantsManager).
adb logcat -d >"$out/logcat-grant-routes.txt"
{
    echo "### Grant routes, API $(adb shell getprop ro.build.version.sdk | tr -d '\r')"
    echo
    echo '| route | granted | persisted | opened rw | bytes match |'
    echo '|---|---|---|---|---|'
    jq -r '"| \(.route) | \(.granted) | \(.persisted) | \(.opened_rw) | \(.bytes_match) |"' "$out/grant-routes.jsonl" || true
} | tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"

# A real extraction through the JNI bridge, which the debug build's screens
# don't use: they run FakeEngine.
adb logcat -c
instrument NativeExtractTest native-extract || status=1
lines native_extract | tee "$out/native-extract.jsonl"
adb logcat -d >"$out/logcat-native-extract.txt"

adb logcat -c
instrument CheckTest check || status=1
lines check | tee "$out/check.jsonl"

adb logcat -c
instrument WalkTest walk || status=1
lines walk | tee "$out/walk.jsonl"
adb logcat -d >"$out/logcat-walk.txt"

# The driver, once, on archives it generates. FakeEngine writes nothing, so
# the fake comparison checks that and that the archive is untouched.
python3 "$here/../verify/hatchzip-android-ctl" drive --engine fake | tee "$out/ctl-drive.json" || status=1

# Screenshots and screen dumps.
adb pull /data/local/tmp/hatchzip-app "$out/screens" >/dev/null 2>&1 || true
adb exec-out run-as dev.hatchzip.app tar -cf - -C files evidence 2>/dev/null | tar -xf - -C "$out" 2>/dev/null || true

exit "$status"
