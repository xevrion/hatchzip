#!/usr/bin/env bash
# Builds the probe for Android: the hatchzip-probe command for three ABIs and
# the probe app, into android/probe/build/out.
#
# CI runs this (.github/workflows/android-probe.yml), so nobody has to
# download an SDK to use the probe: run.sh fetches what CI built. It needs an
# Android SDK and NDK ($ANDROID_HOME, $ANDROID_NDK_HOME), a JDK and rustup,
# all of which the GitHub runner already has, and downloads nothing except
# the Rust standard library for the three targets.
#
# There is no Gradle project. The app is one activity with no dependencies,
# so the SDK's own tools (aapt2, javac, d8, zipalign, apksigner) build it in
# a few seconds, and nothing is fetched from a package repository.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
out="$here/build/out"
work="$here/build/apk"

sdk=${ANDROID_HOME:?set ANDROID_HOME to the Android SDK}
ndk=${ANDROID_NDK_HOME:?set ANDROID_NDK_HOME to the Android NDK}
# The versions the ubuntu-24.04 runner image ships; override to use others.
build_tools="$sdk/build-tools/${ANDROID_BUILD_TOOLS:-36.0.0}"
platform="$sdk/platforms/${ANDROID_PLATFORM:-android-36}"
# The oldest Android the probe runs on (Android 11), as in the manifest.
api=30

for needed in "$build_tools/aapt2" "$build_tools/d8" "$build_tools/zipalign" \
    "$build_tools/apksigner" "$build_tools/core-lambda-stubs.jar" "$platform/android.jar"; do
    if [ ! -e "$needed" ]; then
        echo "Missing $needed" >&2
        echo "Installed build-tools: $(ls "$sdk/build-tools" 2>/dev/null | tr '\n' ' ')" >&2
        echo "Installed platforms: $(ls "$sdk/platforms" 2>/dev/null | tr '\n' ' ')" >&2
        exit 1
    fi
done

host=$(ls "$ndk/toolchains/llvm/prebuilt" | head -n 1)
clang="$ndk/toolchains/llvm/prebuilt/$host/bin"

rm -rf "$out" "$work"
mkdir -p "$out" "$work/classes" "$work/dex" "$work/package/lib"

# ---- the native probe -------------------------------------------------------

# Rust target, the NDK's name for its compiler, and Android's name for the ABI.
targets="
aarch64-linux-android:aarch64-linux-android:arm64-v8a
armv7-linux-androideabi:armv7a-linux-androideabi:armeabi-v7a
x86_64-linux-android:x86_64-linux-android:x86_64
"

cd "$here/native"
for entry in $targets; do
    IFS=: read -r target compiler abi <<<"$entry"
    rustup target add "$target"
    linker="$clang/$compiler$api-clang"
    [ -x "$linker" ] || { echo "No NDK compiler at $linker" >&2; exit 1; }
    variable="CARGO_TARGET_$(echo "$target" | tr 'a-z-' 'A-Z_')_LINKER"
    # Aligned for 16 KB pages, which newer phones use; older NDKs default to
    # 4 KB.
    env "$variable=$linker" RUSTFLAGS="-C link-arg=-Wl,-z,max-page-size=16384" \
        cargo build --release --locked --target "$target"
    built="${CARGO_TARGET_DIR:-target}/$target/release"
    mkdir -p "$out/bin/$abi" "$work/package/lib/$abi"
    cp "$built/hatchzip-probe" "$out/bin/$abi/hatchzip-probe"
    cp "$built/libhatchzip_probe.so" "$work/package/lib/$abi/libhatchzip_probe.so"
done
cd "$here"

# ---- the app ----------------------------------------------------------------

"$build_tools/aapt2" link \
    -o "$work/unsigned.apk" \
    -I "$platform/android.jar" \
    --manifest "$here/app/AndroidManifest.xml"

# Java 8 source level is the newest that still accepts -bootclasspath, which
# is how the Android API replaces the JDK's own classes. android.jar leaves
# out the class javac compiles lambdas against; build-tools ships it apart.
find "$here/app/src" -name '*.java' >"$work/sources.txt"
javac -source 8 -target 8 -Xlint:-options \
    -bootclasspath "$platform/android.jar:$build_tools/core-lambda-stubs.jar" \
    -d "$work/classes" @"$work/sources.txt"

find "$work/classes" -name '*.class' >"$work/classes.txt"
"$build_tools/d8" --min-api "$api" --lib "$platform/android.jar" \
    --output "$work/dex" @"$work/classes.txt"

cp "$work/dex/classes.dex" "$work/package/classes.dex"
(cd "$work/package" && zip -q -r -0 "$work/unsigned.apk" classes.dex lib)
"$build_tools/zipalign" -f -p 4 "$work/unsigned.apk" "$work/aligned.apk"

# A key made for this build and thrown away with it. The app is a debug
# build of a throwaway tool; run.sh uninstalls an older copy before
# installing, since two builds never share a key.
keytool -genkeypair -keystore "$work/debug.keystore" -storepass android -keypass android \
    -alias probe -keyalg RSA -keysize 2048 -validity 365 \
    -dname "CN=HatchZip probe debug build" >/dev/null 2>&1
"$build_tools/apksigner" sign --ks "$work/debug.keystore" --ks-pass pass:android \
    --key-pass pass:android --out "$out/hatchzip-probe.apk" "$work/aligned.apk"
rm -f "$out/hatchzip-probe.apk.idsig"
"$build_tools/apksigner" verify "$out/hatchzip-probe.apk"

# The probe measures what an app gets with no permission at all, so a
# permission in the manifest would make every result meaningless.
permissions=$("$build_tools/aapt2" dump permissions "$out/hatchzip-probe.apk" | grep -c 'uses-permission' || true)
if [ "$permissions" != 0 ]; then
    echo "The app asks for a permission; it must ask for none." >&2
    "$build_tools/aapt2" dump permissions "$out/hatchzip-probe.apk" >&2
    exit 1
fi

(cd "$out" && find . -type f ! -name SHA256SUMS | sed 's|^\./||' | sort | xargs sha256sum >SHA256SUMS)
echo "Built:"
(cd "$out" && find . -type f | sort | xargs ls -l)
