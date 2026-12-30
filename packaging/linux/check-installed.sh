#!/bin/sh
# Run as root inside a clean container right after the .deb or .rpm is
# installed (packaging/linux/test-packages.sh does that). Fails unless every
# command starts and every file `man hatchzip`, the menus and the shells
# look for is where they look.
set -eu

fail() {
    echo "check-installed: $*" >&2
    exit 1
}

hatchzip --version
hz --version
# Proves the desktop app's shared libraries are all there, which the
# package's dependencies have to guarantee. Needs no display.
hatchzip-gui --help >/dev/null || fail "hatchzip-gui does not start"

for f in \
    /usr/share/man/man1/hatchzip.1.gz \
    /usr/share/bash-completion/completions/hatchzip \
    /usr/share/bash-completion/completions/hz \
    /usr/share/fish/vendor_completions.d/hatchzip.fish \
    /usr/share/fish/vendor_completions.d/hz.fish \
    /usr/share/applications/io.github.xevrion.hatchzip.desktop \
    /usr/share/metainfo/io.github.xevrion.hatchzip.metainfo.xml \
    /usr/share/icons/hicolor/48x48/apps/io.github.xevrion.hatchzip.png \
    /usr/share/icons/hicolor/scalable/apps/io.github.xevrion.hatchzip.svg; do
    [ -s "$f" ] || fail "$f is missing or empty"
done
[ -s /usr/share/zsh/vendor-completions/_hatchzip ] || [ -s /usr/share/zsh/site-functions/_hatchzip ] ||
    fail "no zsh completion"
[ -s /usr/share/zsh/vendor-completions/_hz ] || [ -s /usr/share/zsh/site-functions/_hz ] ||
    fail "no hz zsh completion"
# UnRAR's license has to travel with the code compiled from it.
[ -s /usr/share/doc/hatchzip/LICENSE-UNRAR ] || [ -s /usr/share/licenses/hatchzip/LICENSE-UNRAR ] ||
    fail "LICENSE-UNRAR is missing"
[ -s /usr/share/doc/hatchzip/copyright ] || [ -s /usr/share/licenses/hatchzip/LICENSE-MIT ] ||
    fail "package copyright or MIT license is missing"

gzip -t /usr/share/man/man1/hatchzip.1.gz
gzip -dc /usr/share/man/man1/hatchzip.1.gz | grep -q '^\.TH' || fail "hatchzip.1.gz is not a man page"
[ "$(readlink /usr/share/man/man1/hz.1.gz)" = hatchzip.1.gz ] || fail "hz.1.gz does not point at hatchzip.1.gz"
gzip -t /usr/share/man/man1/hz.1.gz || fail "hz.1.gz does not resolve to a man page"
[ "$(readlink /usr/bin/hz)" = hatchzip ] || fail "/usr/bin/hz does not point at hatchzip"

# "Open with" comes from the desktop entry, software centres read the
# metainfo; the two have to list the same types.
desktop_types=$(sed -n 's/^MimeType=//p' /usr/share/applications/io.github.xevrion.hatchzip.desktop |
    tr ';' '\n' | sed '/^$/d' | sort)
metainfo_types=$(sed -n 's:.*<mediatype>\(.*\)</mediatype>.*:\1:p' \
    /usr/share/metainfo/io.github.xevrion.hatchzip.metainfo.xml | sort)
[ -n "$desktop_types" ] && [ "$desktop_types" = "$metainfo_types" ] ||
    fail "the desktop entry and the metainfo list different file types"
# The lists are equal by now, so one has duplicates when the other does.
dupes=$(printf '%s\n' "$desktop_types" | uniq -d | tr '\n' ' ')
[ -z "$dupes" ] || fail "listed more than once: $dupes"

# Menus are installed per user, only when requested in Settings.
menus=$(mktemp -d)
trap 'rm -rf "$menus"' EXIT
export XDG_DATA_HOME="$menus/data" XDG_CONFIG_HOME="$menus/config"
hatchzip-gui --register-shell
cosmic="$XDG_CONFIG_HOME/cosmic/com.system76.CosmicFiles/v1/context_actions"
dolphin="$XDG_DATA_HOME/kio/servicemenus/hatchzip.desktop"
nautilus="$XDG_DATA_HOME/nautilus/scripts/HatchZip - Extract here"
grep -Fq "hatchzip-gui' --extract-here %F" "$cosmic" || fail "COSMIC Files action missing"
[ -x "$dolphin" ] && [ -x "$nautilus" ] || fail "Dolphin or GNOME Files action missing"
hatchzip-gui --unregister-shell
for f in "$cosmic" "$dolphin" "$nautilus"; do
    [ ! -e "$f" ] || fail "unregister left $f behind"
done

echo "check-installed: everything is in place"
