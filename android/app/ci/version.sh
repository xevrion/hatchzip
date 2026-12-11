#!/usr/bin/env bash
# Prints the Android versionCode and versionName for a build, as
# `<code> <name>`.
#
# On a tag vX.Y.Z the code is X * 1000000 + Y * 1000 + Z, so anyone can
# rebuild a release with the same code, and every later tag gets a larger
# one, which Play requires. Anything else (a branch, a pull request) takes
# the workspace version from Cargo.toml and the name gets "-dev".
#
# Usage: version.sh <git ref> <Cargo.toml>
set -euo pipefail

ref=${1:?usage: version.sh <git ref> <Cargo.toml>}
cargo_toml=${2:?usage: version.sh <git ref> <Cargo.toml>}

case "$ref" in
    refs/tags/v*)
        version=${ref#refs/tags/v}
        suffix=
        ;;
    refs/tags/*)
        echo "version.sh: tag ${ref#refs/tags/} does not start with v" >&2
        exit 1
        ;;
    *)
        version=$(sed -nE '/^\[workspace\.package\]/,/^\[/ s/^version = "([^"]+)"/\1/p' "$cargo_toml")
        suffix=-dev
        ;;
esac

if ! [[ "$version" =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)$ ]]; then
    echo "version.sh: '$version' is not X.Y.Z" >&2
    exit 1
fi
major=$((10#${BASH_REMATCH[1]}))
minor=$((10#${BASH_REMATCH[2]}))
patch=$((10#${BASH_REMATCH[3]}))
if [ "$minor" -ge 1000 ] || [ "$patch" -ge 1000 ] || [ "$major" -ge 2100 ]; then
    echo "version.sh: $version does not fit the versionCode scheme" >&2
    exit 1
fi
# At least 1: Play refuses a versionCode of 0.
code=$((major * 1000000 + minor * 1000 + patch))
[ "$code" -ge 1 ] || code=1
echo "$code $major.$minor.$patch$suffix"
