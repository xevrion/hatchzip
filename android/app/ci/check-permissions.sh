#!/usr/bin/env bash
# Fails if a built APK asks for a permission outside the allowlist.
#
# The APK's manifest is the merged one, so a permission a library brings in
# shows up here even though android/app/src/main/AndroidManifest.xml never
# names it. The app has no network permission and no All files access
# (docs/android.md); the allowlist is the foreground service's four, the
# boot receiver's RECEIVE_BOOT_COMPLETED, plus the
# signature-level permission androidx.core declares for the app's own
# receivers, which no other app can hold.
#
# --play is for the Play build: it must also ask for
# com.android.vending.BILLING (Play Billing, for HatchZip Pro), which the
# free build must not. Play Billing's datatransport dependency declares
# INTERNET and ACCESS_NETWORK_STATE; src/play/AndroidManifest.xml removes
# them, and this check is what proves it.
#
# Usage: check-permissions.sh [--play] <aapt2> <apk>...
set -euo pipefail

play=false
if [ "${1:-}" = --play ]; then
    play=true
    shift
fi
aapt2=${1:?usage: check-permissions.sh [--play] <aapt2> <apk>...}
shift
[ $# -gt 0 ] || { echo "No APK given" >&2; exit 2; }

allowed="
android.permission.FOREGROUND_SERVICE
android.permission.FOREGROUND_SERVICE_DATA_SYNC
android.permission.POST_NOTIFICATIONS
android.permission.WAKE_LOCK
android.permission.RECEIVE_BOOT_COMPLETED
dev.hatchzip.app.DYNAMIC_RECEIVER_NOT_EXPORTED_PERMISSION
"
billing=com.android.vending.BILLING
if $play; then
    allowed="$allowed$billing
"
fi
# Named apart so the message says what the design rules out, whatever the
# allowlist above becomes.
never="android.permission.INTERNET android.permission.ACCESS_NETWORK_STATE android.permission.MANAGE_EXTERNAL_STORAGE"

status=0
for apk in "$@"; do
    echo "== $(basename "$apk")"
    dump=$("$aapt2" dump permissions "$apk")
    printf '%s\n' "$dump"
    requested=$(printf '%s\n' "$dump" | sed -nE "s/^uses-permission(-sdk-23)?: name='([^']+)'.*/\2/p" | sort -u)
    # The manifest always asks for this one. Not finding it means aapt2's
    # output changed and the parse above sees nothing, which must not pass.
    if ! grep -qxF android.permission.FOREGROUND_SERVICE <<<"$requested"; then
        echo "FAIL: found no FOREGROUND_SERVICE in $apk; the aapt2 output was not understood." >&2
        status=1
    fi
    # A free APK checked as Play, or the other way round, fails here.
    if $play && ! grep -qxF "$billing" <<<"$requested"; then
        echo "FAIL: $apk was checked as the Play build but has no $billing; is it the free build?" >&2
        status=1
    fi
    while IFS= read -r permission; do
        [ -n "$permission" ] || continue
        for banned in $never; do
            if [ "$permission" = "$banned" ]; then
                echo "FAIL: $apk asks for $permission, which the app must never have." >&2
                status=1
            fi
        done
        if ! grep -qxF "$permission" <<<"$allowed"; then
            echo "FAIL: $apk asks for $permission, which is not on the allowlist." >&2
            status=1
        fi
    done <<<"$requested"
done
[ "$status" = 0 ] && echo "OK: every permission is on the allowlist."
exit "$status"
