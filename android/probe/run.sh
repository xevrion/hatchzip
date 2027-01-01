#!/usr/bin/env bash
# Runs the HatchZip storage probe on the one Android phone connected over
# USB and collects the results into android/probe/results/.
#
#   ./run.sh                  first run: command checks, then the app
#   ./run.sh --after-reboot   run again after restarting the phone, and
#                             compare with the first run
#   ./run.sh --flush          only time ways to flush many files (no taps,
#                             several minutes)
#   ./run.sh --pack           Pack's questions: a folder grant on a test
#                             folder in DCIM, and a read-only look at a real
#                             photo folder (a few taps)
#   ./run.sh --pack --after-reboot
#                             the same grant after restarting the phone
#   ./run.sh --clean          remove everything the probe left on the phone
#
# Nothing is built here. The probe comes from the latest successful run of
# the android-probe workflow, a download of a few megabytes through `gh`.
# Works with the bash that macOS ships.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
repo=${HATCHZIP_REPO:-xevrion/hatchzip}
package=dev.hatchzip.probe
tag=HatchZipProbe
probe=/data/local/tmp/hatchzip-probe
shared=/sdcard/Download/hatchzip-probe
plain=/data/local/tmp/hatchzip-probe-scratch
app_folder=/sdcard/Download/hatchzip-probe-app
pick=hatchzip-probe-pick.bin
pack_dir=/sdcard/DCIM/hatchzip-probe-pack

large=64
small=2000
mode=first
pack=0
pack_files=10000
pack_kib=32
pack_videos=4
pack_video_mb=64
download=1
branch=

usage() {
    sed -n '2,19p' "$0" | sed 's/^# \{0,1\}//'
    cat <<EOF

Options:
  --large-mb N      size of the large test file (default $large)
  --small-files N   number of small files (default $small)
  --pack-files N    with --pack: small files in the test folder (default $pack_files)
  --pack-kib N      with --pack: size of each, in KiB (default $pack_kib)
  --pack-videos N   with --pack: large files in the test folder (default $pack_videos)
  --pack-video-mb N with --pack: size of each, in MiB (default $pack_video_mb)
  --branch NAME     take the build from this branch's latest successful run
  --no-download     use the build already in android/probe/build/artifact-*
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
        --after-reboot) mode=after ;;
        --clean) mode=clean ;;
        --flush) mode=flush ;;
        --pack) pack=1 ;;
        --pack-files) pack_files=${2:?--pack-files needs a number}; shift ;;
        --pack-kib) pack_kib=${2:?--pack-kib needs a number}; shift ;;
        --pack-videos) pack_videos=${2:?--pack-videos needs a number}; shift ;;
        --pack-video-mb) pack_video_mb=${2:?--pack-video-mb needs a number}; shift ;;
        --large-mb) large=${2:?--large-mb needs a number}; shift ;;
        --small-files) small=${2:?--small-files needs a number}; shift ;;
        --branch) branch=${2:?--branch needs a name}; shift ;;
        --no-download) download=0 ;;
        -h | --help) usage; exit 0 ;;
        *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
    esac
    shift
done

# ---- adb and the phone -------------------------------------------------------

if ! command -v adb >/dev/null 2>&1; then
    cat >&2 <<'EOF'
adb is not installed. Install it with:

    brew install --cask android-platform-tools

Then run this again.
EOF
    exit 1
fi

if [ -z "${ANDROID_SERIAL:-}" ]; then
    devices=$(adb devices | awk 'NR > 1 && $2 == "device" { print $1 }')
    count=$(printf '%s\n' "$devices" | grep -c . || true)
    if [ "$count" -eq 0 ]; then
        cat >&2 <<'EOF'
No phone found. On the phone:
  1. Settings, About phone: tap "Build number" seven times.
  2. Settings, Developer options: turn on "USB debugging".
  3. Connect the cable and accept the "Allow USB debugging?" prompt.
EOF
        adb devices >&2
        exit 1
    fi
    if [ "$count" -gt 1 ]; then
        echo "More than one device is connected. Pick one with ANDROID_SERIAL=<serial>:" >&2
        adb devices >&2
        exit 1
    fi
    export ANDROID_SERIAL=$devices
fi

prop() {
    adb shell getprop "$1" | tr -d '\r"\\'
}

if [ "$mode" = clean ]; then
    if adb shell "[ -x $probe ]"; then
        adb shell "$probe clean --dir $shared; $probe clean --dir $plain; $probe clean --dir $app_folder" || true
    fi
    adb shell "rm -f /sdcard/Download/$pick $probe $probe-before.jsonl $probe-after.jsonl" || true
    adb shell "rm -rf $pack_dir" || true
    adb uninstall "$package" >/dev/null 2>&1 || true
    echo "Removed the probe, its app and its scratch folders from the phone."
    exit 0
fi

# ---- the build from CI ---------------------------------------------------------

art=
if [ "$download" = 1 ]; then
    if ! command -v gh >/dev/null 2>&1; then
        echo "gh is not installed (brew install gh). It downloads the build from GitHub Actions." >&2
        exit 1
    fi
    run_id=$(gh run list -R "$repo" --workflow android-probe.yml --status success --limit 1 \
        ${branch:+--branch "$branch"} --json databaseId --jq '.[0].databaseId // empty')
    if [ -z "$run_id" ]; then
        echo "No successful android-probe run found in $repo${branch:+ on $branch}." >&2
        echo "Start one with: gh workflow run android-probe.yml -R $repo" >&2
        exit 1
    fi
    art="$here/build/artifact-$run_id"
    if [ ! -f "$art/SHA256SUMS" ]; then
        mkdir -p "$art"
        echo "Downloading the build from run $run_id ..."
        gh run download "$run_id" -R "$repo" -n hatchzip-probe -D "$art"
    fi
else
    art=$(ls -d "$here"/build/artifact-* 2>/dev/null | tail -n 1 || true)
    if [ -z "$art" ]; then
        echo "No downloaded build in $here/build. Run without --no-download." >&2
        exit 1
    fi
fi
(cd "$art" && shasum -a 256 -c SHA256SUMS >/dev/null) || {
    echo "The downloaded build does not match its checksums: $art" >&2
    exit 1
}

# ---- where the results go --------------------------------------------------------

model=$(prop ro.product.model)
release=$(prop ro.build.version.release)
name=$(printf '%s-%s' "$model" "$release" | tr ' /' '--' | tr -cd 'A-Za-z0-9._-')
mkdir -p "$here/results"
first="$here/results/$name.jsonl"
if [ "$pack" = 1 ]; then
    results="$here/results/$name-pack$([ "$mode" = after ] && echo -after-reboot).jsonl"
elif [ "$mode" = flush ]; then
    results="$here/results/$name-flush.jsonl"
elif [ "$mode" = after ]; then
    results="$here/results/$name-after-reboot.jsonl"
    if [ ! -f "$first" ]; then
        echo "No first run for this phone ($first). Run without --after-reboot first." >&2
        exit 1
    fi
else
    results=$first
fi
# An earlier result is kept under its date, not overwritten.
if [ -f "$results" ]; then
    mv "$results" "${results%.jsonl}.replaced-$(date +%Y%m%d-%H%M%S).jsonl"
fi

abi=
for candidate in $(prop ro.product.cpu.abilist | tr ',' ' '); do
    if [ -f "$art/bin/$candidate/hatchzip-probe" ]; then
        abi=$candidate
        break
    fi
done
if [ -z "$abi" ]; then
    echo "No probe build for this phone's ABIs: $(prop ro.product.cpu.abilist)" >&2
    exit 1
fi

printf '{"v":1,"label":"host","suite":"env","check":"device","ok":true,"manufacturer":"%s","model":"%s","release":"%s","sdk":"%s","abi":"%s","security_patch":"%s","run":"%s"}\n' \
    "$(prop ro.product.manufacturer)" "$model" "$release" "$(prop ro.build.version.sdk)" \
    "$abi" "$(prop ro.build.version.security_patch)" "$mode" | tee "$results"

# ---- the command, as the shell user ------------------------------------------------

echo
echo "== Command checks over adb shell ($model, Android $release, $abi) =="
adb push "$art/bin/$abi/hatchzip-probe" "$probe" >/dev/null
adb shell chmod 755 "$probe"

run_probe() {
    adb shell "$probe $*" | tr -d '\r' | tee -a "$results"
}

# Right after a restart Android refuses new files in shared storage for a
# while, and until the phone is unlocked it refuses everything.
ready=/sdcard/Download/.hatchzip-probe-ready
waited=0
until adb shell "echo ready > $ready && rm $ready" >/dev/null 2>&1; do
    if [ "$waited" -ge 120 ]; then
        echo "Shared storage is not writable. Unlock the phone and run this again." >&2
        exit 1
    fi
    [ "$waited" -gt 0 ] || echo "Waiting for shared storage (unlock the phone if it is locked) ..."
    sleep 2
    waited=$((waited + 2))
done

if [ "$pack" = 1 ]; then
    collect() {
        adb logcat -d -v raw -s "$tag:I" -T "$since" | tr -d '\r' | grep '^{' >>"$results" || true
    }
    since="$(adb shell date +%s | tr -d '\r').000"
    if [ "$mode" = after ]; then
        echo
        echo "== Pack, after the restart =="
        adb shell am start -n "$package/.MainActivity" >/dev/null
        cat <<EOF

The app "HatchZip probe" is open on the phone. Tap, in order, and wait for
each to finish:

  1. "3. Check grants"             does the folder grant hold after the restart?
  2. "4. Delete the picked file"   removes the last test file and its folder

EOF
        printf 'Press Enter here when the phone is done. '
        read -r _ || true
        collect
        adb shell "rm -rf $pack_dir" || true
        grep '"check":"pack_kept_reopen"\|"check":"pack_cleanup"' "$results" || true
        echo "Results: $results"
        exit 0
    fi

    need_kb=$(((pack_files * pack_kib + pack_videos * pack_video_mb * 1024) * 3))
    free_kb=$(adb shell df -k /sdcard | tail -n 1 | awk '{ print $4 }' | tr -d '\r')
    if [ "${free_kb:-0}" -lt "$need_kb" ]; then
        echo "The pack test needs about $((need_kb / 1024)) MB free; the phone has $((${free_kb:-0} / 1024)) MB. Use smaller --pack-files or --pack-videos." >&2
        exit 1
    fi
    if ! adb install -r "$art/hatchzip-probe.apk" >/dev/null 2>&1; then
        adb uninstall "$package" >/dev/null 2>&1 || true
        adb install "$art/hatchzip-probe.apk" >/dev/null
    fi
    echo
    echo "== Pack: making $pack_files files of $pack_kib KiB and $pack_videos of $pack_video_mb MiB in DCIM/hatchzip-probe-pack =="
    # Made by the shell, so the app did not create them, named like a
    # camera's. Random bytes, so nothing real is ever in the folder.
    adb shell "rm -rf $pack_dir && mkdir -p $pack_dir && cd $pack_dir &&
        i=0; while [ \$i -lt $pack_files ]; do
            head -c $((pack_kib * 1024)) /dev/urandom > IMG_\$i.jpg; i=\$((i + 1)); done &&
        i=0; while [ \$i -lt $pack_videos ]; do
            dd if=/dev/urandom of=VID_\$i.mp4 bs=1048576 count=$pack_video_mb 2>/dev/null; i=\$((i + 1)); done"
    media_rows() {
        local out
        out=$(adb shell "content query --uri content://media/external/file --projection _id --where \"_data LIKE '%/hatchzip-probe-pack/%'\"" 2>/dev/null) || {
            echo -1
            return
        }
        printf '%s\n' "$out" | grep -c '^Row' || true
    }
    sleep 5
    printf '{"v":1,"label":"adb-shell","suite":"pack","check":"media_rows_before","ok":true,"rows":%s,"files":%s}\n' \
        "$(media_rows)" "$((pack_files + pack_videos))" | tee -a "$results"
    adb shell am force-stop "$package"
    adb shell am start -n "$package/.MainActivity" >/dev/null
    cat <<EOF

The app "HatchZip probe" is open on the phone. Tap, in order, and wait for
each to finish (the buttons turn grey while a step runs):

  1. "7. Pack checks (test folder)"   the folder picker opens in
     DCIM/hatchzip-probe-pack. Tap "Use this folder", then "Allow".
     It deletes the test files; it refuses any other folder.
     Ends with pack_left_by_path, after a few minutes.
  2. "8. Read a photo folder (read only)"   optional. The picker opens in
     DCIM: open Camera, tap "Use this folder", then "Allow". It only reads:
     it counts the files and deflates a few to see what compressing would
     save. No name or picture leaves the phone.

EOF
    printf 'Press Enter here when the phone is done. '
    read -r _ || true
    collect
    sleep 2
    printf '{"v":1,"label":"adb-shell","suite":"pack","check":"after_delete","ok":true,"rows":%s,"names":%s,"trashed":%s}\n' \
        "$(media_rows)" \
        "$(adb shell "ls -A $pack_dir | wc -l" | tr -d '\r ')" \
        "$(adb shell "ls -A $pack_dir | grep -c '^\.trashed-'" | tr -d '\r ' || true)" | tee -a "$results"

    echo
    echo "== Pack results (copy from here) =="
    echo '```'
    grep '"suite":"env","check":"device"' "$results" | head -n 1
    grep '"check":"pack_\|"suite":"pack"' "$results"
    echo '```'
    echo
    echo "Every line: $results"
    echo "Next: restart the phone, unlock it, then run: $0 --pack --after-reboot"
    exit 0
fi

if [ "$mode" = flush ]; then
    # The same files flushed six ways, and one large file written by one
    # thread and by several, as the shell user and then as the app, in
    # shared storage (FUSE) and next to it without FUSE.
    run_probe flush-bench --dir "$shared" --label adb-shell
    run_probe flush-bench --dir "$plain" --label adb-tmp

    echo
    echo "== The probe app (no taps needed) =="
    # Builds are signed with a key of their own, so an older copy has to go.
    if ! adb install -r "$art/hatchzip-probe.apk" >/dev/null 2>&1; then
        adb uninstall "$package" >/dev/null 2>&1 || true
        adb install "$art/hatchzip-probe.apk" >/dev/null
    fi
    since="$(adb shell date +%s | tr -d '\r').000"
    adb shell am force-stop "$package"
    adb shell am start -n "$package/.MainActivity" --ez auto_flush true >/dev/null
    echo "Running in the app. Keep the phone unlocked with the app open."
    waited=0
    until adb logcat -d -v raw -s "$tag:I" -T "$since" | grep -q '"check":"auto_done"'; do
        if [ "$waited" -ge 1800 ]; then
            echo "The app did not finish within 30 minutes. Use \"Share log\" in the app instead." >&2
            break
        fi
        sleep 5
        waited=$((waited + 5))
    done
    adb logcat -d -v raw -s "$tag:I" -T "$since" | tr -d '\r' | grep '^{' >>"$results" || true
    run_probe clean --dir "$app_folder" --keep-marker --label adb-sweep >/dev/null

    echo
    echo "== Flush speed: files per second, and MB per second for one large file (copy from here) =="
    echo '```'
    grep '"suite":"env","check":"device"' "$results" | head -n 1
    grep '"suite":"flush","check":"summary"' "$results"
    grep '"suite":"flush"' "$results" | grep '"ok":false' || true
    echo '```'
    echo
    echo "Every line: $results"
    echo "Post the block above (or the whole file) on the pull request or #117."
    exit 0
fi

# Shared storage goes through Android's FUSE layer; /data/local/tmp is the
# plain filesystem under it, as a baseline.
run_probe run --dir "$shared" --label adb-shell --large-mb "$large" --small-files "$small"
run_probe run --dir "$plain" --label adb-tmp --large-mb "$large" --small-files "$small"

# ---- the app ------------------------------------------------------------------------

echo
echo "== The probe app =="
if [ "$mode" = first ]; then
    # Builds are signed with a key of their own, so an older copy has to go.
    adb uninstall "$package" >/dev/null 2>&1 || true
    adb install "$art/hatchzip-probe.apk" >/dev/null
    # A throwaway file for step 2 that the app did not create.
    adb shell "head -c 1048576 /dev/urandom > /sdcard/Download/$pick"
fi
since="$(adb shell date +%s | tr -d '\r').000"
adb shell am start -n "$package/.MainActivity" --ei large_mb "$large" --ei small_files "$small" >/dev/null

if [ "$mode" = first ]; then
    cat <<EOF

The app "HatchZip probe" is open on the phone. Tap, in order, and wait for
each to finish (the buttons turn grey while a step runs):

  1. "1. Folder checks"            about a minute; ends with folder_checks_done
  2. "2. Pick a throwaway file"    choose $pick in Downloads,
                                    then "Overwrite it". It is emptied.
  3. "3. Check grants"

Leave "4. Delete the picked file" for the run after the reboot.
"5. Grant limit" is optional; it explains itself.

EOF
else
    cat <<EOF

The app "HatchZip probe" is open on the phone. Tap, in order, and wait for
each to finish:

  1. "1. Folder checks"             the same folders as before the reboot
  2. "3. Check grants"              does the grant from before the reboot hold?
  3. "4. Delete the picked file"

EOF
fi
printf 'Press Enter here when the phone is done. '
read -r _ || true

adb logcat -d -v raw -s "$tag:I" -T "$since" | tr -d '\r' | grep '^{' >>"$results" || true
if ! grep -q '"label":"app"' "$results"; then
    echo "No lines from the app were found in logcat. Use \"Share log\" in the app to send them." >&2
fi
# The app can be left with a file in Download/ that it created and can no
# longer list or delete (a name ending in a dot). The shell user can.
run_probe clean --dir "$app_folder" --keep-marker --label adb-sweep >/dev/null

# ---- compare with the run before the reboot ------------------------------------------

if [ "$mode" = after ]; then
    echo
    echo "== Compared with the run before the reboot =="
    adb push "$first" "$probe-before.jsonl" >/dev/null
    adb push "$results" "$probe-after.jsonl" >/dev/null
    adb shell "$probe compare $probe-before.jsonl $probe-after.jsonl" | tr -d '\r' |
        tee "$here/results/$name-compare.jsonl"
    adb shell "rm -f $probe-before.jsonl $probe-after.jsonl"
fi

# ---- summary ------------------------------------------------------------------------

echo
echo "== Summary =="
echo "$(grep -c '"ok":true' "$results" || true) checks ok, $(grep -c '"skipped":true' "$results" || true) skipped."
echo "Not ok:"
grep '"ok":false' "$results" | grep -v '"skipped":true' |
    sed -E 's/.*"label":"([^"]*)","suite":"([^"]*)","check":"([^"]*)".*("errno_name":"[^"]*"|"err":"[^"]*").*/  \1 \2.\3  \4/' || echo "  none"
echo
echo "Results: $results"
if [ "$mode" = first ]; then
    echo "Next: restart the phone, unlock it, then run: $0 --after-reboot"
else
    echo "Done. To remove the probe from the phone: $0 --clean"
fi
