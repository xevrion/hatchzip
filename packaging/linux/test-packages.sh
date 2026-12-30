#!/bin/sh
# Installs the .deb (and on amd64, the .rpm and AppImage) in clean containers,
# checks them with check-installed.sh, removes them again, and validates
# desktop/AppStream metadata and lintian rules on Debian Trixie. Run from
# the repository root after the packages are in dist/:
#
#   sh packaging/linux/test-packages.sh [amd64|arm64]
#
# Needs docker (or podman with DOCKER=podman). Ubuntu 22.04 is the oldest
# system the packages promise to run on, so it's tested alongside Debian
# Bookworm and Trixie; Fedora is the newest rpm system.
set -eu

DOCKER="${DOCKER:-docker}"
here=$(cd "$(dirname "$0")" && pwd)
dist=$(cd dist && pwd)

arch="${1:-${HATCHZIP_ARCH:-}}"
if [ -z "$arch" ]; then
    case "$(uname -m)" in
        x86_64 | amd64) arch=amd64 ;;
        aarch64 | arm64) arch=arm64 ;;
        *)
            echo "test-packages: unsupported architecture $(uname -m)" >&2
            exit 1
            ;;
    esac
fi
case "$arch" in
    amd64 | arm64) ;;
    *)
        echo "test-packages: expected amd64 or arm64, got $arch" >&2
        exit 1
        ;;
esac

deb="hatchzip_${arch}.deb"
if [ ! -f "$dist/$deb" ]; then
    echo "test-packages: $dist/$deb is missing" >&2
    exit 1
fi

test_deb() {
    image="$1"
    with_lint="$2"
    # Dependencies only, no recommended packages: the desktop app has to start
    # with just what the package requires. Test tools are installed only after
    # check-installed.sh passes, so they cannot hide a missing dependency.
    # shellcheck disable=SC2016 # expanded by the shell inside the container
    "$DOCKER" run --rm -e "DEB=$deb" -e "WITH_LINT=$with_lint" -e "IMAGE=$image" \
        -v "$dist:/dist:ro" -v "$here/check-installed.sh:/check.sh:ro" "$image" sh -euc '
        # Container images drop man pages on install; the check wants them.
        rm -f /etc/dpkg/dpkg.cfg.d/excludes
        apt-get update -qq
        DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends "/dist/$DEB"
        sh /check.sh
        if [ "$WITH_LINT" = 1 ]; then
            DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends \
                desktop-file-utils appstream lintian
            desktop-file-validate /usr/share/applications/io.github.xevrion.hatchzip.desktop
            appstreamcli validate --no-net --pedantic /usr/share/metainfo/io.github.xevrion.hatchzip.metainfo.xml
            cp "/dist/$DEB" "/tmp/$DEB"
            chmod 644 "/tmp/$DEB"
            su -s /bin/sh nobody -c "HOME=/tmp lintian --no-tag-display-limit --fail-on error --suppress-tags statically-linked-binary,no-changelog \"/tmp/$DEB\""
            rm -f "/tmp/$DEB"
        fi
        apt-get remove -y -qq hatchzip
        for f in /usr/bin/hatchzip /usr/bin/hz /usr/bin/hatchzip-gui \
            /usr/share/man/man1/hatchzip.1.gz /usr/share/man/man1/hz.1.gz \
            /usr/share/applications/io.github.xevrion.hatchzip.desktop; do
            if [ -e "$f" ] || [ -L "$f" ]; then echo "$f is left behind" >&2; exit 1; fi
        done
        echo "deb ($IMAGE): removed cleanly"
    '
}

test_deb ubuntu:22.04 0
test_deb debian:bookworm 0
test_deb debian:trixie 1

if [ "$arch" = amd64 ]; then
    # shellcheck disable=SC2016
    "$DOCKER" run --rm -v "$dist:/dist:ro" -v "$here/check-installed.sh:/check.sh:ro" fedora:latest sh -euc '
        dnf install -y -q --setopt=install_weak_deps=False /dist/hatchzip-x86_64.rpm
        sh /check.sh
        dnf remove -y -q hatchzip
        for f in /usr/bin/hatchzip /usr/bin/hz /usr/bin/hatchzip-gui \
            /usr/share/man/man1/hatchzip.1.gz /usr/share/man/man1/hz.1.gz \
            /usr/share/applications/io.github.xevrion.hatchzip.desktop; do
            if [ -e "$f" ] || [ -L "$f" ]; then echo "$f is left behind" >&2; exit 1; fi
        done
        echo "rpm: removed cleanly"
    '

    # Extracts itself instead of mounting, so it runs without FUSE.
    chmod +x "$dist/HatchZip-x86_64.AppImage"
    "$dist/HatchZip-x86_64.AppImage" --appimage-extract-and-run --help >/dev/null
    echo "AppImage: starts"

    # The licenses have to travel inside the AppImage, UnRAR's because its
    # license requires it, and the desktop entry is what menus and
    # AppImageLauncher read.
    unpacked=$(mktemp -d)
    (cd "$unpacked" && "$dist/HatchZip-x86_64.AppImage" --appimage-extract >/dev/null)
    # The action must point at the persistent AppImage, never its mount.
    (
        export XDG_CONFIG_HOME="$unpacked/config" XDG_DATA_HOME="$unpacked/data"
        app="$dist/HatchZip-x86_64.AppImage"
        "$app" --appimage-extract-and-run --register-shell
        cosmic="$XDG_CONFIG_HOME/cosmic/com.system76.CosmicFiles/v1/context_actions"
        grep -Fq "HatchZip-x86_64.AppImage' --test %F" "$cosmic"
        "$app" --appimage-extract-and-run --unregister-shell
        [ ! -e "$cosmic" ]
    )
    root="$unpacked/squashfs-root"
    for f in \
        usr/share/licenses/hatchzip/LICENSE-MIT \
        usr/share/licenses/hatchzip/LICENSE-APACHE \
        usr/share/licenses/hatchzip/LICENSE-UNRAR \
        usr/share/applications/io.github.xevrion.hatchzip.desktop \
        io.github.xevrion.hatchzip.desktop; do
        if [ ! -s "$root/$f" ]; then
            echo "AppImage: $f is missing or empty" >&2
            rm -rf "$unpacked"
            exit 1
        fi
    done
    rm -rf "$unpacked"
    echo "AppImage: licenses and desktop entry are inside"
fi
