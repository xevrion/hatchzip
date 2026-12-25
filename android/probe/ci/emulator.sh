#!/usr/bin/env bash
# Runs the probe on the emulator that the android-probe workflow started and
# writes every result line to one file: the "emulator" column of the
# measurements.
#
#   emulator.sh <folder build.sh wrote> <result file>
#
# Three parts. The command over adb shell and the app's folder checks must
# work, or the job fails. Driving the system file picker and rebooting the
# emulator are attempted and reported in the result file (suite "ci"), but
# do not fail the job: a picker that looks different on some system image is
# not a reason to lose the measurements that did work.
set -euo pipefail

art=${1:?folder with bin/ and hatchzip-probe.apk}
results=${2:?result file}

package=dev.hatchzip.probe
tag=HatchZipProbe
probe=/data/local/tmp/hatchzip-probe
shared=/sdcard/Download/hatchzip-probe
plain=/data/local/tmp/hatchzip-probe-scratch
pick=hatchzip-probe-pick.bin
# Small sizes: this checks behavior, and an emulator's speed says little
# about a phone's.
large=16
small=200

mkdir -p "$(dirname "$results")"
: >"$results"

note() {
    # A line of our own, in the probe's format.
    printf '{"v":1,"label":"ci","suite":"ci","check":"%s","ok":%s,"note":"%s"}\n' "$1" "$2" "$3" |
        tee -a "$results"
}

prop() {
    adb shell getprop "$1" | tr -d '\r"\\'
}

# Waits until a file can be created in shared storage, not only listed:
# for a while after boot MediaProvider answers new files with EPERM.
storage_waited=0
wait_for_storage() {
    local ready=/sdcard/Download/.hatchzip-probe-ready
    storage_waited=0
    until adb shell "echo ready > $ready && rm $ready" >/dev/null 2>&1; do
        sleep 2
        storage_waited=$((storage_waited + 2))
        if [ "$storage_waited" -ge 180 ]; then
            echo "Shared storage did not become writable." >&2
            return 1
        fi
    done
}

app_lines() {
    adb logcat -d -v raw -s "$tag:I" | tr -d '\r' | grep '^{' || true
}

# Waits until the app has logged a line containing $1, for at most $2 seconds.
wait_for_line() {
    local waited=0
    while [ "$waited" -lt "$2" ]; do
        if app_lines | grep -q "$1"; then
            return 0
        fi
        sleep 3
        waited=$((waited + 3))
    done
    return 1
}

run_probe() {
    adb shell "$probe $*" | tr -d '\r' | tee -a "$results"
}

adb wait-for-device
wait_for_storage

abi=$(prop ro.product.cpu.abi)
printf '{"v":1,"label":"ci","suite":"env","check":"device","ok":true,"model":"%s","release":"%s","sdk":"%s","abi":"%s","fingerprint":"%s"}\n' \
    "$(prop ro.product.model)" "$(prop ro.build.version.release)" \
    "$(prop ro.build.version.sdk)" "$abi" "$(prop ro.build.fingerprint)" | tee -a "$results"

# ---- the command, as the shell user ----------------------------------------

adb push "$art/bin/$abi/hatchzip-probe" "$probe" >/dev/null
adb shell chmod 755 "$probe"
adb shell rm -f "$probe-before.jsonl" "$probe-after.jsonl"

# Shared storage, which goes through MediaProvider's FUSE daemon.
run_probe run --dir "$shared" --label adb-shell --large-mb "$large" --small-files "$small" \
    --out "$probe-before.jsonl"
# The same checks on the plain filesystem under it, for comparison.
run_probe run --dir "$plain" --label adb-tmp --large-mb "$large" --small-files "$small" \
    --out "$probe-before.jsonl"

grep -q '"label":"adb-shell","suite":"dir","check":"cleanup","ok":true' "$results"
grep -q '"label":"adb-tmp","suite":"dir","check":"cleanup","ok":true' "$results"

# ---- the app, with no taps ---------------------------------------------------

adb install -r "$art/hatchzip-probe.apk"
adb logcat -c
adb shell am start -W -n "$package/.MainActivity" --ez auto true \
    --ei large_mb "$large" --ei small_files "$small"
if ! wait_for_line '"check":"auto_done"' 600; then
    echo "The app did not finish its folder checks." >&2
    app_lines >>"$results"
    adb logcat -d -t 300 >&2 || true
    exit 1
fi
app_lines | tee -a "$results"
grep -q '"label":"app-private","suite":"dir","check":"cleanup","ok":true' "$results"

# The app can be left with a file in Download/ that it created and can no
# longer list or delete (a name ending in a dot). The shell user can.
run_probe clean --dir /sdcard/Download/hatchzip-probe-app --keep-marker --label adb-sweep

# ---- flush speed ---------------------------------------------------------------

# At the sizes phones run, so the lines have the same shape; the emulator's
# numbers are not a phone's.
run_probe flush-bench --dir "$shared" --label adb-shell
adb shell am force-stop "$package"
adb logcat -c
adb shell am start -W -n "$package/.MainActivity" --ez auto_flush true >/dev/null
if ! wait_for_line '"check":"auto_done"' 900; then
    echo "The app did not finish its flush bench." >&2
    app_lines >>"$results"
    exit 1
fi
app_lines | tee -a "$results"
for label in adb-shell app-download app-private; do
    grep -q "\"label\":\"$label\",\"suite\":\"flush\",\"check\":\"summary\"" "$results"
    grep -q "\"label\":\"$label\",\"suite\":\"flush\",\"check\":\"cleanup\",\"ok\":true" "$results"
done
run_probe clean --dir /sdcard/Download/hatchzip-probe-app --keep-marker --label adb-sweep

# ---- the picker, driven by taps (attempted) ----------------------------------

# A file the app did not create: the shell makes it.
adb shell "head -c 1048576 /dev/urandom > /sdcard/Download/$pick"
adb shell am broadcast -a android.intent.action.MEDIA_SCANNER_SCAN_FILE \
    -d "file:///storage/emulated/0/Download/$pick" >/dev/null 2>&1 || true

tap_file() {
    # Finds the file's row in what is on screen and taps its middle.
    local node x1 y1 x2 y2
    if ! adb shell uiautomator dump /data/local/tmp/hatchzip-window.xml >&2; then
        echo "picker: no dump of the screen" >&2
        return 1
    fi
    adb shell cat /data/local/tmp/hatchzip-window.xml >"$(dirname "$results")/window.xml" 2>/dev/null || return 1
    node=$(grep -o "text=\"$pick\"[^>]*bounds=\"\[[0-9]*,[0-9]*\]\[[0-9]*,[0-9]*\]\"" \
        "$(dirname "$results")/window.xml" | head -n 1) || true
    if [ -z "$node" ]; then
        echo "picker: $pick is not on screen" >&2
        return 1
    fi
    read -r x1 y1 x2 y2 < <(echo "$node" |
        sed -E 's/.*bounds="\[([0-9]+),([0-9]+)\]\[([0-9]+),([0-9]+)\]".*/\1 \2 \3 \4/')
    # The name, or with $1 the thumbnail above it: which of the two opens
    # the file differs between versions of the picker.
    echo "picker: tap $(((x1 + x2) / 2)) $(((y1 + y2) / 2 - ${1:-0}))" >&2
    adb shell input tap $(((x1 + x2) / 2)) $(((y1 + y2) / 2 - ${1:-0}))
}

# Android 11's picker shows the file and ignores taps sent with `input tap`.
# It does follow the keyboard: move the focus until it is on the file's
# tile, then press Enter.
key_file() {
    local window presses=0
    window="$(dirname "$results")/window.xml"
    while [ "$presses" -lt 30 ]; do
        adb shell uiautomator dump /data/local/tmp/hatchzip-window.xml >/dev/null 2>&1 || return 1
        adb shell cat /data/local/tmp/hatchzip-window.xml >"$window" 2>/dev/null || return 1
        # A focused tile with the file's name inside it, before the next tile.
        if grep -Pq "item_root\"[^>]*focused=\"true\"[^>]*>(?:(?!item_root).)*text=\"$pick\"" "$window"; then
            echo "picker: Enter on the focused file after $presses key presses" >&2
            adb shell input keyevent KEYCODE_ENTER
            return 0
        fi
        adb shell input keyevent KEYCODE_TAB
        presses=$((presses + 1))
    done
    echo "picker: the focus never reached $pick" >&2
    return 1
}

picker() {
    adb shell am force-stop "$package"
    adb logcat -c
    adb shell am start -W -n "$package/.MainActivity" --es auto_pick "$pick" \
        --ez auto_grants true --ei large_mb "$large" >/dev/null
    local tries=0
    while [ "$tries" -lt 10 ]; do
        if app_lines | grep -q '"check":"picked'; then
            break
        fi
        tap_file $((tries % 2 * 50)) || true
        sleep 3
        tries=$((tries + 1))
    done
    if ! app_lines | grep -q '"check":"picked'; then
        key_file || true
        sleep 5
    fi
    if ! app_lines | grep -q '"check":"picked'; then
        # What the picker looked like, for whoever reads the artifact.
        adb exec-out screencap -p >"$(dirname "$results")/picker.png" 2>/dev/null || true
        return 1
    fi
    wait_for_line '"check":"auto_done"' 300 || return 1
    app_lines | tee -a "$results"
    grep -q '"label":"saf","suite":"fd","check":"fstat_end"' "$results"
}

picked=false
if picker; then
    picked=true
    note picker true "the app got a document from the system picker and ran the descriptor checks on it"
else
    app_lines >>"$results"
    note picker false "the picker could not be driven on this image; no Storage Access Framework results"
fi

# ---- Pack: a folder grant on DCIM (attempted) ---------------------------------

# Random files the shell makes, so the app did not create them, named like a
# camera's. The app deletes them through its folder grant (step 7).
pack_dir=/sdcard/DCIM/hatchzip-probe-pack
pack_files=2000
pack_kib=8
pack_videos=2
pack_video_mb=16

make_pack_folder() {
    adb shell "rm -rf $pack_dir && mkdir -p $pack_dir && cd $pack_dir &&
        i=0; while [ \$i -lt $pack_files ]; do
            head -c $((pack_kib * 1024)) /dev/urandom > IMG_\$i.jpg; i=\$((i + 1)); done &&
        i=0; while [ \$i -lt $pack_videos ]; do
            dd if=/dev/urandom of=VID_\$i.mp4 bs=1048576 count=$pack_video_mb 2>/dev/null; i=\$((i + 1)); done"
}

# MediaStore's rows for the folder, as the shell sees them; -1 if it can't ask.
media_rows() {
    local out
    out=$(adb shell "content query --uri content://media/external/file --projection _id --where \"_data LIKE '%/hatchzip-probe-pack/%'\"" 2>/dev/null) || {
        echo -1
        return
    }
    printf '%s\n' "$out" | grep -c '^Row' || true
}

# Taps the first element whose text matches $1 (an extended regex, any case).
tap_label() {
    local window node x1 y1 x2 y2
    window="$(dirname "$results")/window.xml"
    adb shell uiautomator dump /data/local/tmp/hatchzip-window.xml >/dev/null 2>&1 || return 1
    adb shell cat /data/local/tmp/hatchzip-window.xml >"$window" 2>/dev/null || return 1
    node=$(grep -oiE "text=\"($1)\"[^>]*bounds=\"\[[0-9]*,[0-9]*\]\[[0-9]*,[0-9]*\]\"" "$window" |
        head -n 1) || true
    [ -n "$node" ] || return 1
    read -r x1 y1 x2 y2 < <(echo "$node" |
        sed -E 's/.*bounds="\[([0-9]+),([0-9]+)\]\[([0-9]+),([0-9]+)\]".*/\1 \2 \3 \4/')
    echo "pack picker: tap \"$1\" at $(((x1 + x2) / 2)) $(((y1 + y2) / 2))" >&2
    adb shell input tap $(((x1 + x2) / 2)) $(((y1 + y2) / 2))
}

pack_picker() {
    adb shell am force-stop "$package"
    adb logcat -c
    adb shell am start -W -n "$package/.MainActivity" --ez auto_pack true >/dev/null
    local tries=0
    while [ "$tries" -lt 15 ]; do
        if app_lines | grep -q '"check":"pack_tree"'; then
            break
        fi
        # The folder screen, then the "Allow access" question.
        tap_label 'allow' || tap_label 'use this folder' || true
        sleep 3
        tries=$((tries + 1))
    done
    if ! app_lines | grep -q '"check":"pack_tree","ok":true'; then
        adb exec-out screencap -p >"$(dirname "$results")/pack-picker.png" 2>/dev/null || true
        return 1
    fi
    wait_for_line '"check":"auto_done"' 600 || return 1
    app_lines | tee -a "$results"
    grep -q '"check":"pack_delete"' "$results"
}

packed=false
make_pack_folder
sleep 5
printf '{"v":1,"label":"adb-shell","suite":"pack","check":"media_rows_before","ok":true,"rows":%s,"files":%s}\n' \
    "$(media_rows)" "$((pack_files + pack_videos))" | tee -a "$results"
if pack_picker; then
    packed=true
    note pack_picker true "the app got a folder grant on DCIM/hatchzip-probe-pack and ran the pack checks"
    sleep 5
    printf '{"v":1,"label":"adb-shell","suite":"pack","check":"after_delete","ok":true,"rows":%s,"names":%s,"trashed":%s}\n' \
        "$(media_rows)" \
        "$(adb shell "ls -A $pack_dir | wc -l" | tr -d '\r ')" \
        "$(adb shell "ls -A $pack_dir | grep -c '^\.trashed-'" | tr -d '\r ' || true)" | tee -a "$results"
else
    app_lines >>"$results"
    note pack_picker false "the folder picker could not be driven on this image; no pack results"
fi

# ---- across a reboot (attempted) ----------------------------------------------

reboot_and_compare() {
    # Android writes its list of persisted grants a few seconds after one
    # changes, and a restart from the power menu goes through an orderly
    # shutdown. Do the same, or the test measures a pulled plug instead.
    sleep 20
    adb shell svc power reboot || adb reboot
    sleep 10
    timeout 300 adb wait-for-device || return 1
    local waited=0
    until [ "$(adb shell getprop sys.boot_completed 2>/dev/null | tr -d '\r')" = 1 ]; do
        sleep 5
        waited=$((waited + 5))
        [ "$waited" -lt 300 ] || return 1
    done
    wait_for_storage || return 1
    note storage_after_boot true "shared storage took new files $storage_waited s after boot completed"

    # The second run goes to a file of its own; the compare lines join the
    # main results.
    local after="${results%.jsonl}-after-reboot.jsonl"
    adb shell "$probe run --dir $shared --label adb-shell --large-mb 1 --no-bench --out $probe-after.jsonl" | tr -d '\r' >"$after"
    adb shell "$probe run --dir $plain --label adb-tmp --large-mb 1 --no-bench --out $probe-after.jsonl" | tr -d '\r' >>"$after"
    run_probe compare "$probe-before.jsonl" "$probe-after.jsonl"

    # Did the grant, and the document's identity, survive?
    if [ "$picked" = true ] || [ "$packed" = true ]; then
        adb logcat -c
        adb shell am start -W -n "$package/.MainActivity" --ez auto_grants true \
            --ez auto_delete true >/dev/null
        wait_for_line '"check":"auto_done"' 120 || return 1
        app_lines | sed 's/"label":"saf-reopen"/"label":"saf-reopen-after-reboot"/' | tee -a "$results"
    fi
}

if reboot_and_compare; then
    note reboot true "ran again after a reboot; see the compare lines"
else
    note reboot false "the emulator did not come back from a reboot in time"
fi

adb shell rm -rf "/sdcard/Download/$pick" "$pack_dir" /data/local/tmp/hatchzip-window.xml || true
echo "Results: $results ($(wc -l <"$results") lines)"
