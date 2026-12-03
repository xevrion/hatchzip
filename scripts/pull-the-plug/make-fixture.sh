#!/usr/bin/env bash
# Builds a test archive from generated data and writes its manifest first.
# The same --seed and --size-mb give the same files, byte for byte, on any
# machine, here and in make-fixture.ps1. Nothing is downloaded.
set -eu
set -o pipefail
# macOS tar would otherwise add a ._ file for every file with extended
# attributes, which are not in the manifest.
export COPYFILE_DISABLE=1

usage() {
    cat <<'EOF'
Usage: make-fixture.sh [options] DIR

Creates DIR (it must not exist, or be empty) and writes into it:
  manifest.tsv     path, size and SHA-256 of every file, made before packing
  fixture.zip      the files packed as ZIP (big files stored, the rest deflated)
  fixture.7z       with --formats 7z, if 7z, 7zz or 7za is installed
  fixture.tar      with --formats tar
  fixture.tar.zst  with --formats tar.zst, if zstd is installed
  fixture.info     the settings, so anyone can make the same files again

Options:
  --size-mb N       total size of the files, in MB of 1,000,000 bytes (default 2000)
  --seed TEXT       seed for the file contents and sizes (default hatchzip)
  --big N           number of large files, which take what the small ones
                    leave of the total (default 3)
  --max-files N     at most this many small files (default 20000)
  --formats LIST    comma separated: zip, 7z, tar, tar.zst, or all
                    (default zip; all means every format whose tool exists)
  --keep-source     keep the unpacked files in DIR/src
  -h, --help        show this help

The disk needs room for the files plus every archive made.
EOF
}

here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=lib.sh
. "$here/lib.sh"

size_mb=2000
seed=hatchzip
big=3
max_files=20000
formats=zip
keep_source=0
dir=

while [ $# -gt 0 ]; do
    case $1 in
        --size-mb) size_mb=${2:?}; shift 2 ;;
        --seed) seed=${2:?}; shift 2 ;;
        --big) big=${2:?}; shift 2 ;;
        --max-files) max_files=${2:?}; shift 2 ;;
        --formats) formats=${2:?}; shift 2 ;;
        --keep-source) keep_source=1; shift ;;
        -h | --help) usage; exit 0 ;;
        -*) usage >&2; die "unknown option $1" ;;
        *) [ -z "$dir" ] || die "only one DIR"; dir=$1; shift ;;
    esac
done
[ -n "$dir" ] || { usage >&2; exit 2; }
case $size_mb in *[!0-9]* | '') die "--size-mb takes a whole number" ;; esac
case $big in *[!0-9]* | '') die "--big takes a whole number" ;; esac
case $max_files in *[!0-9]* | '') die "--max-files takes a whole number" ;; esac
[ "$size_mb" -ge 10 ] || die "--size-mb must be at least 10"

pick_tools

sevenzip=
for c in 7zz 7z 7za; do
    if have "$c"; then sevenzip=$c; break; fi
done
if [ "$formats" = all ]; then
    formats=zip,tar
    [ -z "$sevenzip" ] || formats=$formats,7z
    ! have zstd || formats=$formats,tar.zst
fi
list=$(printf '%s' "$formats" | tr ',' ' ')
n_formats=0
for f in $list; do
    case $f in
        zip) have zip || have python3 || die "zip needs the zip command or python3" ;;
        7z) [ -n "$sevenzip" ] || die "7z needs 7z, 7zz or 7za (p7zip or 7-Zip)" ;;
        tar) have tar || die "tar is not installed" ;;
        tar.zst) have zstd || die "tar.zst needs zstd" ;;
        *) die "unknown format $f (zip, 7z, tar, tar.zst)" ;;
    esac
    n_formats=$((n_formats + 1))
done

if [ -e "$dir" ]; then
    [ -d "$dir" ] || die "$dir exists and is not a folder"
    [ -z "$(ls -A "$dir")" ] || die "$dir is not empty. Pick a new folder; this script never writes into one it did not create"
fi
mkdir -p "$dir"
dir=$(cd "$dir" && pwd)
: >"$dir/.pull-the-plug-fixture"

need=$((size_mb * (n_formats + 1) + 100))
free=$(free_mb "$dir")
[ "$free" -ge "$need" ] || die "$dir has $free MB free; this needs about $need MB (the files plus $n_formats archive(s))"

src=$dir/src
mkdir "$src"
total=$((size_mb * 1000000))
alpha=abcdefghijklmnop
alpha256=
i=0
while [ $i -lt 16 ]; do alpha256=$alpha256$alpha; i=$((i + 1)); done
iv=00000000000000000000000000000000

# Writes $3 bytes of AES-256-CTR keystream (key $2, counter from zero) to $1.
# With $4 = text, each byte b becomes letter b mod 16 of a-p, which deflate
# compresses to about half.
gen() {
    mkdir -p "$(dirname "$1")"
    # BSD head refuses a count of 0.
    if [ "$3" -eq 0 ]; then
        : >"$1"
    elif [ "$4" = text ]; then
        head -c "$3" /dev/zero | openssl enc -aes-256-ctr -K "$2" -iv "$iv" -nosalt |
            LC_ALL=C tr '\000-\377' "$alpha256" >"$1"
    else
        head -c "$3" /dev/zero | openssl enc -aes-256-ctr -K "$2" -iv "$iv" -nosalt >"$1"
    fi
}

start=$(date +%s)
printf 'Generating %s MB of files in %s (seed %s)\n' "$size_mb" "$src" "$seed"

# Small files: mostly under 16 KB, some up to 1 MB, a few up to 16 MB, until
# 40% of the total or --max-files.
small_budget=$((total * 2 / 5))
small_total=0
count=0
gen "$src/small/empty/zero.dat" "$(sha256_str "hatchzip-pull-the-plug|v1|$seed|empty")" 0 data
count=1
i=0
while [ $count -lt "$max_files" ]; do
    h=$(sha256_str "hatchzip-pull-the-plug|v1|$seed|small|$i")
    r1=$((16#${h:0:8}))
    r2=$((16#${h:8:8}))
    r3=$((16#${h:16:4}))
    r4=$((16#${h:20:4}))
    cls=$((r1 % 100))
    if [ $cls -lt 80 ]; then
        size=$((r2 % 16385))
    elif [ $cls -lt 98 ]; then
        size=$((16384 + r2 % 1032192))
    else
        size=$((1048576 + r2 % 15728640))
    fi
    [ $((small_total + size)) -le $small_budget ] || break
    if [ $((r3 % 3)) -eq 0 ]; then ext=txt; kind=text; else ext=dat; kind=data; fi
    sub=$(printf '%03d' $((i / 250)))
    if [ $((r4 % 8)) -eq 0 ]; then sub=$sub/deep/er; fi
    gen "$src/small/$sub/f$(printf '%05d' "$i").$ext" "$h" "$size" "$kind"
    small_total=$((small_total + size))
    count=$((count + 1))
    i=$((i + 1))
    if [ $((i % 500)) -eq 0 ]; then
        printf '  %d small files, %s\n' "$i" "$(human_bytes "$small_total")"
    fi
done
printf '  %d small files, %s\n' "$count" "$(human_bytes "$small_total")"

# Large files share what is left, each a little short of an even split so
# no size is a round number.
big_total=0
if [ "$big" -gt 0 ]; then
    share=$(((total - small_total) / big))
    j=0
    while [ $j -lt "$big" ]; do
        h=$(sha256_str "hatchzip-pull-the-plug|v1|$seed|big|$j")
        size=$((share - (16#${h:0:8}) % 1048573))
        [ $size -ge 0 ] || size=0
        printf '  big/blob-%d.bin, %s\n' "$j" "$(human_bytes "$size")"
        gen "$src/big/blob-$j.bin" "$h" "$size" data
        big_total=$((big_total + size))
        count=$((count + 1))
        j=$((j + 1))
    done
fi

printf 'Writing the manifest\n'
mkdir "$dir/.tmp"
hash_tree "$src" "$dir/.tmp" >"$dir/manifest.tsv"
rmdir "$dir/.tmp"
lines=$(wc -l <"$dir/manifest.tsv" | tr -d ' ')
[ "$lines" -eq "$count" ] || die "manifest has $lines files, expected $count"
gen_done=$(date +%s)

tops="small"
[ "$big" -eq 0 ] || tops="big small"
for f in $list; do
    printf 'Packing fixture.%s\n' "$f"
    case $f in
        zip)
            if have zip; then
                # shellcheck disable=SC2086
                (cd "$src" && zip -r -q -X -n .bin "$dir/fixture.zip" $tops)
            else
                python3 -I - "$src" "$dir/fixture.zip" <<'PY'
import os, sys, zipfile
src, out = sys.argv[1], sys.argv[2]
with zipfile.ZipFile(out, "x", allowZip64=True) as z:
    for top in ("big", "small"):
        for root, dirs, files in os.walk(os.path.join(src, top)):
            dirs.sort()
            for name in sorted(files):
                full = os.path.join(root, name)
                rel = os.path.relpath(full, src).replace(os.sep, "/")
                method = zipfile.ZIP_STORED if name.endswith(".bin") else zipfile.ZIP_DEFLATED
                z.write(full, rel, compress_type=method)
PY
            fi
            ;;
        7z)
            # Solid blocks of 64 MB, so space frees as it goes.
            # shellcheck disable=SC2086
            (cd "$src" && "$sevenzip" a -bd -bso0 -mx=1 -ms=64m "$dir/fixture.7z" $tops)
            ;;
        tar)
            # shellcheck disable=SC2086
            (cd "$src" && tar -cf "$dir/fixture.tar" $tops)
            ;;
        tar.zst)
            # HatchZip frees a .tar.zst in place only when it holds more
            # than one frame, and the zstd command writes one. Frames
            # compressed on their own and joined are one valid stream.
            mkdir "$dir/.zst"
            # shellcheck disable=SC2086
            (cd "$src" && tar -cf - $tops) | split -b 32m - "$dir/.zst/part-"
            for part in "$dir/.zst"/part-*; do
                zstd -q -3 -c "$part" >>"$dir/fixture.tar.zst"
                rm -f "$part"
            done
            rmdir "$dir/.zst"
            ;;
    esac
done

if [ $keep_source -eq 0 ]; then
    rm -rf "$src"
fi

{
    printf 'generator=pull-the-plug v1\n'
    printf 'seed=%s\n' "$seed"
    printf 'size_mb=%s\n' "$size_mb"
    printf 'big=%s\n' "$big"
    printf 'max_files=%s\n' "$max_files"
    printf 'files=%s\n' "$count"
    printf 'bytes=%s\n' "$((small_total + big_total))"
    printf 'formats=%s\n' "$formats"
    printf 'manifest_sha256=%s\n' "$("${SHA[@]}" "$dir/manifest.tsv" | awk '{print $1}')"
} >"$dir/fixture.info"

end=$(date +%s)
printf '\nFixture ready in %s (%d s generating, %d s packing)\n' "$dir" $((gen_done - start)) $((end - gen_done))
printf '  %d files, %s\n' "$count" "$(human_bytes $((small_total + big_total)))"
for f in $list; do
    printf '  fixture.%s  %s\n' "$f" "$(human_bytes "$(file_bytes "$dir/fixture.$f")")"
done
printf '  manifest.tsv SHA-256 %s\n' "$(awk -F= '$1 == "manifest_sha256" {print $2}' "$dir/fixture.info")"
printf '\nNext: %s/run.sh --fixture %s\n' "$here" "$dir"
