#!/usr/bin/env bash
# Signs a release APK with apksigner or an AAB with jarsigner, then checks
# the signature. An AAB is not an APK: Play reads its JAR signature, which
# apksigner does not write.
#
# The key comes from the environment, so it never shows in a command line:
#   KEYSTORE_FILE   the keystore (.jks or PKCS12)
#   STORE_PASSWORD  its password
#   KEY_ALIAS       the key's alias in it
#   KEY_PASSWORD    the key's password
#
# Usage: sign.sh apk <build-tools dir> <unsigned.apk> <signed.apk>
#        sign.sh aab <build-tools dir> <unsigned.aab> <signed.aab>
set -euo pipefail

kind=${1:?usage: sign.sh apk|aab <build-tools dir> <in> <out>}
tools=${2:?}
in=${3:?}
out=${4:?}
: "${KEYSTORE_FILE:?}" "${STORE_PASSWORD:?}" "${KEY_ALIAS:?}" "${KEY_PASSWORD:?}"

case "$kind" in
    apk)
        # AGP aligns the unsigned APK already; apksigner keeps the
        # alignment, but would not fix a wrong one. 16 KB for the native
        # libraries on 16 KB page devices.
        "$tools/zipalign" -c -P 16 4 "$in"
        "$tools/apksigner" sign \
            --ks "$KEYSTORE_FILE" --ks-pass env:STORE_PASSWORD \
            --ks-key-alias "$KEY_ALIAS" --key-pass env:KEY_PASSWORD \
            --out "$out" "$in"
        "$tools/apksigner" verify --verbose --print-certs "$out"
        ;;
    aab)
        cp "$in" "$out"
        jarsigner -keystore "$KEYSTORE_FILE" \
            -storepass:env STORE_PASSWORD -keypass:env KEY_PASSWORD \
            "$out" "$KEY_ALIAS"
        verify=$(jarsigner -verify "$out")
        echo "$verify"
        grep -qx 'jar verified.' <<<"$verify"
        keytool -printcert -jarfile "$out"
        ;;
    *)
        echo "sign.sh: unknown kind $kind" >&2
        exit 2
        ;;
esac
