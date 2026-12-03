#!/usr/bin/env bash
# Extracts a fixture in place with HatchZip, cutting it off again and again,
# resumes it by running the same command, and checks every file it wrote
# against the manifest made before the archive was packed.
set -eu
set -o pipefail

usage() {
    cat <<'EOF'
Usage:
  run.sh --fixture DIR [options]             kill HatchZip at random points
  run.sh --manual --fixture DIR --work DIR   start a run for you to cut by hand
  run.sh --verify-after-cut --work DIR       after the cut: resume, then verify

Options:
  --fixture DIR      folder made by make-fixture.sh
  --format F         zip, 7z, tar or tar.zst (default zip)
  --work DIR         folder for the copy and the output (default DIR/run).
                     It is created, and only ever deleted when it holds this
                     script's marker file
  --hatchzip PATH    the hatchzip command (default: hatchzip on PATH, then
                     the macOS app's)
  --kills N          kill -9 this many times before letting it finish
                     (default 10)
  --min-delay S      shortest time before a kill, in seconds (default 0.5)
  --max-delay S      longest time before a kill (default: from the archive
                     size, so the kills spread over the whole extraction)
  --keep-free SIZE   passed to hatchzip extract --keep-free
  --batch-mb N       leave HatchZip only N MB of free space beyond what
                     `hatchzip check` says it requires, by passing the rest
                     of what is free as --keep-free. It then commits in many
                     small batches, so kills land between commits and not
                     only inside the first batch. 50 to 200 is a good range
  --seed N           seed for the kill delays, to repeat a run
  --keep-work        keep the work folder after a PASS
  -h, --help         show this help

Exit status: 0 PASS, 1 FAIL, 2 the test could not run.
EOF
}

here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=lib.sh
. "$here/lib.sh"

mode=auto
fixture=
format=zip
work=
hz=
kills=10
min_delay=0.5
max_delay=
keep_free=
batch_mb=
seed=
keep_work=0

while [ $# -gt 0 ]; do
    case $1 in
        --fixture) fixture=${2:?}; shift 2 ;;
        --format) format=${2:?}; shift 2 ;;
        --work) work=${2:?}; shift 2 ;;
        --hatchzip) hz=${2:?}; shift 2 ;;
        --kills) kills=${2:?}; shift 2 ;;
        --min-delay) min_delay=${2:?}; shift 2 ;;
        --max-delay) max_delay=${2:?}; shift 2 ;;
        --keep-free) keep_free=${2:?}; shift 2 ;;
        --batch-mb) batch_mb=${2:?}; shift 2 ;;
        --seed) seed=${2:?}; shift 2 ;;
        --keep-work) keep_work=1; shift ;;
        --manual) mode=manual; shift ;;
        --verify-after-cut) mode=verify; shift ;;
        -h | --help) usage; exit 0 ;;
        *) usage >&2; die "unknown argument $1" ;;
    esac
done
case $kills in *[!0-9]* | '') die "--kills takes a whole number" ;; esac
if [ -n "$batch_mb" ]; then
    case $batch_mb in *[!0-9]*) die "--batch-mb takes a whole number" ;; esac
    [ -z "$keep_free" ] || die "--batch-mb and --keep-free can't be used together"
fi
case $format in zip | 7z | tar | tar.zst) ;; *) die "--format is zip, 7z, tar or tar.zst" ;; esac

pick_tools
marker=.pull-the-plug-run

# Refuses anything that is not a folder this script made.
check_work_is_ours() {
    [ -d "$1" ] || die "$1 does not exist"
    [ -f "$1/$marker" ] || die "$1 has no $marker file, so it is not a folder this script made; nothing was touched"
}

save_state() {
    {
        printf 'hatchzip=%s\n' "$hz"
        printf 'archive=%s\n' "$archive"
        printf 'output=%s\n' "$out"
        printf 'keep_free=%s\n' "$keep_free"
        printf 'format=%s\n' "$format"
        printf 'fixture=%s\n' "$fixture"
    } >"$work/state"
}

load_state() {
    local k v
    [ -f "$work/state" ] || die "$work/state is missing; run --manual first"
    while IFS='=' read -r k v; do
        case $k in
            hatchzip) hz=$v ;;
            archive) archive=$v ;;
            output) out=$v ;;
            keep_free) keep_free=$v ;;
            format) format=$v ;;
            fixture) fixture=$v ;;
        esac
    done <"$work/state"
}

find_hatchzip() {
    if [ -z "$hz" ]; then
        if have hatchzip; then
            hz=$(command -v hatchzip)
        elif [ -x /Applications/HatchZip.app/Contents/MacOS/hatchzip ]; then
            hz=/Applications/HatchZip.app/Contents/MacOS/hatchzip
        else
            die "hatchzip not found; pass --hatchzip PATH"
        fi
    fi
    [ -x "$hz" ] || die "$hz is not an executable"
    case $hz in /*) ;; *) hz=$(cd "$(dirname "$hz")" && pwd)/$(basename "$hz") ;; esac
}

# Copies the fixture's archive and manifest into a fresh work folder.
setup() {
    [ -n "$fixture" ] || die "--fixture is required"
    [ -f "$fixture/.pull-the-plug-fixture" ] || die "$fixture was not made by make-fixture.sh"
    fixture=$(cd "$fixture" && pwd)
    [ -f "$fixture/fixture.$format" ] || die "$fixture/fixture.$format does not exist; make it with make-fixture.sh --formats $format"
    [ -n "$work" ] || work=$fixture/run
    if [ -e "$work" ]; then
        check_work_is_ours "$work"
        if [ -f "$work/archive.$format.hatchzip" ] || [ -d "$work/out" ]; then
            printf 'Removing the earlier run in %s\n' "$work"
        fi
        rm -rf "$work"
    fi
    mkdir -p "$work"
    work=$(cd "$work" && pwd)
    : >"$work/$marker"
    archive=$work/archive.$format
    out=$work/out
    bytes=$(file_bytes "$fixture/fixture.$format")
    free=$(free_mb "$work")
    need=$((bytes / 1048576 * 2 + 100))
    [ "$free" -ge "$need" ] || die "$work has $free MB free; the copy and its extraction need about $need MB"
    printf 'Copying fixture.%s (%s) to %s\n' "$format" "$(human_bytes "$bytes")" "$work"
    cp "$fixture/fixture.$format" "$archive"
    cp "$fixture/manifest.tsv" "$work/manifest.tsv"
    if [ -n "$batch_mb" ]; then
        # check prints "required  121.9 MB (+2.0 GB reserved)".
        req=$("$hz" check "$archive" 2>/dev/null | awk '$1 == "required" {
            u = toupper($3); m = 1
            if (u == "KB") m = 1e3; else if (u == "MB") m = 1e6
            else if (u == "GB") m = 1e9; else if (u == "TB") m = 1e12
            printf "%.0f\n", $2 * m; exit }') || true
        [ -n "$req" ] || die "could not read the required space from: $hz check $archive"
        free_kb=$(df -Pk "$work" | awk 'NR == 2 { print $4 }')
        keep_free=$((free_kb * 1024 - req - batch_mb * 1000000))
        [ "$keep_free" -gt 0 ] || die "$work does not have $(human_bytes "$req") plus $batch_mb MB free"
        printf 'HatchZip requires %s; reserving all but %s MB more (--keep-free %s)\n' "$(human_bytes "$req")" "$batch_mb" "$keep_free"
    fi
    save_state
}

# KB the archive takes on disk. A .tar.zst is freed by punching holes, which
# its length does not show.
on_disk() {
    if [ -e "$archive" ]; then du -k "$archive" | awk '{ print $1 }'; else echo 0; fi
}

build_cmd() {
    cmd=("$hz" extract "$archive" -o "$out" --yes)
    if [ -n "$keep_free" ]; then cmd+=(--keep-free "$keep_free"); fi
}

runs=0
killed=0
lost=0
result_lines=
freed=0
run_secs=0

# Runs the extraction to its end in the foreground. Returns its status.
run_to_end() {
    local t0 rc
    t0=$(date +%s)
    runs=$((runs + 1))
    printf '\n=== run %d (to the end) ===\n' "$runs" >>"$work/log"
    set +e
    "${cmd[@]}" >>"$work/log" 2>&1
    rc=$?
    set -e
    run_secs=$((run_secs + $(date +%s) - t0))
    printf '  run %d: ran to the end, exit %d, %d s\n' "$runs" "$rc" $(($(date +%s) - t0))
    return $rc
}

verify() {
    local problems=0 got exp missing extra wrong left n bytes rec
    printf '\nVerifying %s against the manifest\n' "$out"
    mkdir -p "$work/.tmp"
    if [ -d "$out" ]; then
        hash_tree "$out" "$work/.tmp" >"$work/actual.tsv"
    else
        : >"$work/actual.tsv"
    fi
    rmdir "$work/.tmp"
    exp=$(wc -l <"$work/manifest.tsv" | tr -d ' ')
    got=$(wc -l <"$work/actual.tsv" | tr -d ' ')
    bytes=$(awk -F'\t' '{ s += $2 } END { printf "%.0f\n", s }' "$work/manifest.tsv")

    # Paths only in the manifest, only in the output, and in both but with
    # another size or hash.
    cut -f1 "$work/manifest.tsv" >"$work/.paths-expected"
    cut -f1 "$work/actual.tsv" >"$work/.paths-actual"
    missing=$(LC_ALL=C comm -23 "$work/.paths-expected" "$work/.paths-actual")
    extra=$(LC_ALL=C comm -13 "$work/.paths-expected" "$work/.paths-actual")
    wrong=$(awk -F'\t' 'FNR == NR { m[$1] = $2 " bytes " $3; next }
        ($1 in m) && m[$1] != $2 " bytes " $3 { print $1 ": expected " m[$1] ", got " $2 " bytes " $3 }' \
        "$work/manifest.tsv" "$work/actual.tsv")
    rm -f "$work/.paths-expected" "$work/.paths-actual"
    n=$(awk -F'\t' 'FNR == NR { m[$1] = $2 "\t" $3; next } ($1 in m) && m[$1] == $2 "\t" $3 { c++ } END { print c + 0 }' \
        "$work/manifest.tsv" "$work/actual.tsv")

    result_lines=
    add() { result_lines="$result_lines$1
"; }

    if [ "$n" -eq "$exp" ] && [ "$got" -eq "$exp" ]; then
        add "  files           $n of $exp match the manifest (path, size, SHA-256), $(human_bytes "$bytes")"
    else
        problems=1
        add "  files           FAIL: $n of $exp match; $got files in the output"
    fi
    if [ -n "$missing" ]; then
        lost=1
        add "  missing         FAIL: $(printf '%s\n' "$missing" | wc -l | tr -d ' ') file(s):"
        add "$(printf '%s\n' "$missing" | head -n 20 | sed 's/^/                    /')"
    fi
    if [ -n "$wrong" ]; then
        lost=1
        add "  wrong content   FAIL: $(printf '%s\n' "$wrong" | wc -l | tr -d ' ') file(s):"
        add "$(printf '%s\n' "$wrong" | head -n 20 | sed 's/^/                    /')"
    fi
    if [ -n "$extra" ]; then
        problems=1
        add "  extra files     FAIL: $(printf '%s\n' "$extra" | wc -l | tr -d ' ') file(s) not in the manifest:"
        add "$(printf '%s\n' "$extra" | head -n 20 | sed 's/^/                    /')"
    fi
    if [ -e "$archive" ]; then
        problems=1
        add "  archive         FAIL: $archive is still there ($(human_bytes "$(file_bytes "$archive")"))"
    else
        add "  archive         gone, as an in-place extraction leaves it"
    fi
    left=$(cd "$work" && find . -name '*.hatchzip*' | head -n 20)
    if [ -n "$left" ]; then
        problems=1
        add "  progress files  FAIL: left behind:"
        add "$(printf '%s\n' "$left" | sed 's/^/                    /')"
    else
        add "  progress files  none left (no *.hatchzip* anywhere in the work folder)"
    fi
    rec=
    for d in "$HOME/Library/Application Support/HatchZip/outputs" "${XDG_STATE_HOME:-$HOME/.local/state}/hatchzip/outputs"; do
        if [ -d "$d" ]; then
            rec=$rec$(grep -rlF -- "$archive" "$d" 2>/dev/null || true)
        fi
    done
    if [ -n "$rec" ]; then
        problems=1
        add "  resume record   FAIL: HatchZip still has a record for this archive: $rec"
    else
        add "  resume record   removed from the profile folder"
    fi
    return $problems
}

summary() {
    local status=$1 end
    end=$(date +%s)
    printf '\npull-the-plug result: %s\n' "$status"
    printf '  hatchzip        %s (%s)\n' "$hz" "$("$hz" --version 2>/dev/null || echo 'version unknown')"
    printf '  archive         %s, from %s\n' "$format" "$fixture"
    case $mode in
        auto)
            printf '  cuts            %d kill -9, %d runs, %d resumes\n' "$killed" "$runs" $((runs - 1))
            printf '                  %d of the kills came after that run had freed part of the archive\n' "$freed"
            ;;
        *) printf '  cuts            by hand, then %d run(s) to finish\n' "$runs" ;;
    esac
    printf '  time            %d s in total, %d s of it extracting\n' $((end - t_start)) "$run_secs"
    printf '%s' "$result_lines"
    printf '  log             %s/log\n' "$work"
    if [ "$status" = FAIL ]; then
        if [ $lost -eq 1 ]; then
            printf '\nA file is missing or wrong. Report it privately, as a security advisory, at\n'
            printf 'https://github.com/xevrion/hatchzip/security/advisories/new and not in a public issue.\n'
        else
            printf '\nNo file is missing or wrong, but something else failed. Open an issue at\n'
            printf 'https://github.com/xevrion/hatchzip/issues\n'
        fi
        printf 'Attach %s/log, %s/manifest.tsv, %s/actual.tsv and this summary.\n' "$work" "$work" "$work"
        printf 'The work folder is kept as it is.\n'
    fi
}

fail_run() {
    printf '\nHatchZip stopped by itself with exit status %d. Last lines of the log:\n' "$1"
    tail -n 15 "$work/log" | sed 's/^/  | /'
    result_lines="  error           HatchZip exited with status $1 without being killed
"
    if [ -n "$batch_mb" ] && tail -n 3 "$work/log" | grep -q 'Insufficient disk space'; then
        printf '\nThat is a space refusal made before anything was changed, so --batch-mb %s is too\n' "$batch_mb"
        printf 'small for this archive: run again with a larger --batch-mb. It is not a failure of\n'
        printf 'crash safety and needs no report.\n'
        exit 2
    fi
    summary FAIL
    exit 1
}

finish() {
    if verify; then
        summary PASS
        if [ $keep_work -eq 0 ]; then
            rm -rf "$work"
            printf '  (work folder deleted; --keep-work keeps it)\n'
        fi
        exit 0
    fi
    summary FAIL
    exit 1
}

t_start=$(date +%s)

case $mode in
auto)
    find_hatchzip
    setup
    build_cmd
    if [ -n "$seed" ]; then RANDOM=$seed; fi
    if [ -z "$max_delay" ]; then
        # Guess about 150 MB/s, and spread the kills so that on average they
        # land evenly over the run: twice the share of each kill, at least 1.5 s.
        max_delay=$(awk -v b="$bytes" -v k="$kills" -v lo="$min_delay" 'BEGIN {
            t = b / 1048576 / 150; d = (k > 0) ? 2 * t / k : 1.5
            if (d < 1.5) d = 1.5; if (d < lo) d = lo; printf "%.1f\n", d }')
    fi
    printf 'Extracting with up to %d kills, each after %s to %s s\n' "$kills" "$min_delay" "$max_delay"
    printf '  %s\n' "${cmd[*]}"
    prev=$(on_disk)
    while [ $killed -lt "$kills" ]; do
        delay=$(awk -v a="$min_delay" -v b="$max_delay" -v r="$RANDOM" 'BEGIN { printf "%.2f\n", a + (b - a) * r / 32767 }')
        runs=$((runs + 1))
        printf '\n=== run %d (kill after %s s) ===\n' "$runs" "$delay" >>"$work/log"
        t0=$(date +%s)
        "${cmd[@]}" >>"$work/log" 2>&1 &
        pid=$!
        sleep "$delay"
        # kill also succeeds on a process that just exited and is not yet
        # reaped, so the exit status decides what happened. A launcher that
        # does not exec would leave the real process, hence pkill. The
        # redirection keeps bash's own "Killed: 9" line out of the output.
        set +e
        {
            kill -9 "$pid"
            if have pkill; then pkill -9 -f -- "$archive"; fi
            wait "$pid"
        } 2>/dev/null
        rc=$?
        set -e
        run_secs=$((run_secs + $(date +%s) - t0))
        if [ $rc -eq 137 ]; then
            killed=$((killed + 1))
            cur=$(on_disk)
            if [ "$cur" -lt "$prev" ]; then
                freed=$((freed + 1))
                what="archive down to $(human_bytes $((cur * 1024))) on disk"
            else
                what="nothing freed yet in this run"
            fi
            prev=$cur
            printf '  run %d: killed after %s s, %s\n' "$runs" "$delay" "$what"
            continue
        fi
        printf '  run %d: finished before its kill at %s s, exit %d\n' "$runs" "$delay" "$rc"
        [ $rc -eq 0 ] || fail_run $rc
        if [ $killed -lt "$kills" ]; then
            printf '  Only %d of %d kills landed; a larger fixture or a lower --max-delay gives more.\n' "$killed" "$kills"
        fi
        finish
    done
    run_to_end || fail_run $?
    finish
    ;;

manual)
    [ -n "$work" ] || die "--manual needs --work DIR, on the drive you will cut (not under /tmp, which a reboot may clear)"
    case $work in /tmp/* | /private/tmp/* | /var/tmp/* | /dev/shm/*) printf "warning: %s may be cleared by a reboot, so use it only for a process kill, not a power cut\n" "$work" ;; esac
    if [ -f "$work/state" ]; then
        check_work_is_ours "$work"
        work=$(cd "$work" && pwd)
        # The original run may have used a HatchZip executable off PATH.
        load_state
        find_hatchzip
        printf 'Continuing the run in %s for another cut\n' "$work"
    else
        find_hatchzip
        setup
    fi
    build_cmd
    cat <<EOF

Manual cut. HatchZip now extracts $archive.
While it runs, cut it off one of these ways:
  power:   hold the power button, or pull the power cord, until the machine is off
  USB:     pull the cable of the drive that holds $work
  process: kill it from Activity Monitor, top or another terminal (kill -9)

Then reconnect or restart, and run:
  $here/run.sh --verify-after-cut --work $work

Starting in 5 seconds; Ctrl+C now to stop.
EOF
    sleep 5
    printf '\n=== manual run (waiting for a cut) ===\n' >>"$work/log"
    set +e
    { "${cmd[@]}" 2>&1 | tee -a "$work/log"; } 2>/dev/null
    rc=$?
    set -e
    if [ $rc -eq 0 ]; then
        printf '\nThe extraction finished before any cut. Verifying it anyway.\n'
        runs=1
        finish
    fi
    printf '\nHatchZip stopped with exit status %d, as expected after a cut.\n' "$rc"
    printf 'Reconnect the drive if you pulled it (at the same path), then run:\n'
    printf '  %s/run.sh --verify-after-cut --work %s\n' "$here" "$work"
    exit 0
    ;;

verify)
    [ -n "$work" ] || die "--verify-after-cut needs --work DIR"
    check_work_is_ours "$work"
    work=$(cd "$work" && pwd)
    load_state
    [ -x "$hz" ] || find_hatchzip
    build_cmd
    if [ -e "$archive" ] || [ -e "$archive.hatchzip" ]; then
        printf 'Resuming: %s\n' "${cmd[*]}"
        run_to_end || fail_run $?
    else
        printf 'Nothing left to resume; verifying what is there.\n'
    fi
    finish
    ;;
esac
