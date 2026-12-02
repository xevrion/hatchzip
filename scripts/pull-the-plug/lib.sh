# shellcheck shell=bash
# Shared by make-fixture.sh and run.sh. Bash 3.2 compatible (macOS).

die() {
    printf 'error: %s\n' "$*" >&2
    exit 2
}

have() {
    command -v "$1" >/dev/null 2>&1
}

# SHA-256 of a string, lowercase hex.
sha256_str() {
    printf '%s' "$1" | openssl dgst -sha256 | awk '{print $NF}'
}

pick_tools() {
    have openssl || die "openssl is needed (it ships with macOS and every Linux distribution)"
    if have sha256sum; then
        SHA=(sha256sum)
    elif have shasum; then
        SHA=(shasum -a 256)
    else
        SHA=(openssl dgst -sha256 -r)
    fi
    if stat -c %s / >/dev/null 2>&1; then
        STAT=(stat -c '%s %n')
    else
        STAT=(stat -f '%z %N')
    fi
}

# Prints one line per regular file under $1, sorted bytewise:
# <relative path> TAB <size> TAB <sha256>. $2 is a scratch folder.
hash_tree() {
    local root=$1 tmp=$2 n
    n=$(cd "$root" && find . -type f | wc -l | tr -d ' ')
    if [ "$n" -eq 0 ]; then
        return 0
    fi
    (cd "$root" && find . -type f -print0 | xargs -0 "${SHA[@]}") >"$tmp/hashes"
    (cd "$root" && find . -type f -print0 | xargs -0 "${STAT[@]}") >"$tmp/sizes"
    awk '
        FNR == NR {
            p = substr($0, length($1) + 2)
            sub(/^\.\//, "", p)
            size[p] = $1
            next
        }
        {
            p = substr($0, length($1) + 2)
            sub(/^[ *]/, "", p)
            sub(/^\.\//, "", p)
            printf "%s\t%s\t%s\n", p, size[p], $1
        }
    ' "$tmp/sizes" "$tmp/hashes" | LC_ALL=C sort
    rm -f "$tmp/hashes" "$tmp/sizes"
}

# Free space in MiB on the filesystem holding $1.
free_mb() {
    df -Pk "$1" | awk 'NR == 2 { printf "%d\n", $4 / 1024 }'
}

file_bytes() {
    wc -c <"$1" | tr -d ' '
}

human_bytes() {
    awk -v b="$1" 'BEGIN {
        if (b >= 1e9) printf "%.2f GB\n", b / 1e9
        else if (b >= 1e6) printf "%.1f MB\n", b / 1e6
        else printf "%d bytes\n", b
    }'
}
