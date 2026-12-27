#!/usr/bin/env bash
set -euo pipefail
[[ $EUID -eq 0 && $# -ge 3 && $# -le 4 ]] || { echo 'usage: volume.sh IMAGE_PARENT CLI mixed|noise [ZSTD]' >&2; exit 2; }
parent=$(realpath -e -- "$1")
cli=$(realpath -e -- "$2")
[[ $3 = mixed || $3 = noise ]] || exit 2
here=$(cd -- "$(dirname -- "$0")" && pwd)
scratch=$(mktemp -d "$parent/hatchzip-volume.XXXXXXXX")
image=$scratch/image
mnt=$(mktemp -d /tmp/hatchzip-mount.XXXXXXXX)
cleanup() {
    status=$?
    if [[ $status -ne 0 ]]; then
        if mountpoint -q "$mnt"; then umount -- "$mnt" || true; fi
        echo "Preserved image: $image" >&2
        return
    fi
    if mountpoint -q "$mnt"; then umount -- "$mnt" || return; fi
    rmdir -- "$mnt"
    rm -f -- "$image"
    rmdir -- "$scratch"
}
trap cleanup EXIT
truncate -s 10760000000 "$image"
mkfs.ext4 -q -F -m 0 -E nodiscard,lazy_itable_init=0,lazy_journal_init=0 "$image"
mount -o loop,nosuid,nodev,noatime "$image" "$mnt"
chmod 777 "$mnt"
df -B1 --output=size,avail "$mnt"
args=(--cli "$cli" --scratch-parent "$mnt" --size 10000000000 --fixture "$3" --pressure)
if [[ $# -eq 4 ]]; then args+=(--zstd "$(realpath -e -- "$4")"); fi
setpriv --reuid=65534 --regid=65534 --clear-groups python3 "$here/large.py" "${args[@]}"
