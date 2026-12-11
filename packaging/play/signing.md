# Android signing

How the Android builds are signed, and the steps for Yash. The workflow is
[`.github/workflows/android-release.yml`](../../.github/workflows/android-release.yml).

## Two keys

| Key | Signs | Used by | Secrets |
|---|---|---|---|
| Android release key | `hatchzip-android.apk` | The GitHub release, later F-Droid | `ANDROID_RELEASE_KEYSTORE_BASE64`, `ANDROID_RELEASE_KEYSTORE_PASSWORD`, `ANDROID_RELEASE_KEY_ALIAS`, `ANDROID_RELEASE_KEY_PASSWORD` |
| Play upload key | `hatchzip-android.aab` | Google Play only | `ANDROID_UPLOAD_KEYSTORE_BASE64`, `ANDROID_UPLOAD_KEYSTORE_PASSWORD`, `ANDROID_UPLOAD_KEY_ALIAS`, `ANDROID_UPLOAD_KEY_PASSWORD` |

They are separate keys ([release-checklist.md](release-checklist.md#6-app-signing)):
the upload key can be reset by Google, the release key cannot be replaced
without every user uninstalling.

Each key is optional in CI. A run without a key's four secrets builds that
file unsigned, says so in a notice and still passes. The unsigned files are
in the run's `android-unsigned` artifact, for signing offline
([Signing offline](#signing-offline)).

Setting the secrets means GitHub holds a copy of the key, and any workflow
change on `main` could read it. Leaving them unset and signing offline keeps
the key off GitHub entirely, as docs/android.md first planned. Either works
with the same workflow.

## 1. Make the keys

On a computer Yash trusts, with a JDK installed (`keytool` comes with it).
Each command asks for a password and a name; the name is public, in the
certificate.

```sh
keytool -genkeypair -v -storetype PKCS12 \
  -keystore hatchzip-android-release.p12 -alias release \
  -keyalg RSA -keysize 4096 -validity 10000

keytool -genkeypair -v -storetype PKCS12 \
  -keystore hatchzip-play-upload.p12 -alias upload \
  -keyalg RSA -keysize 4096 -validity 10000
```

A PKCS12 keystore has one password, used for the store and the key, so each
key's `..._KEYSTORE_PASSWORD` and `..._KEY_PASSWORD` secrets hold the same
value.

Back up both files and their passwords offline, in two places. Losing the
release key means the GitHub APK can never be updated in place again.

Never commit a keystore. `*.p12` and `*.jks` files belong outside the repo.

## 2. Put a key in the repo secrets

With the GitHub CLI, from any folder, for the release key:

```sh
base64 -i hatchzip-android-release.p12 | gh secret set ANDROID_RELEASE_KEYSTORE_BASE64 --repo xevrion/hatchzip
gh secret set ANDROID_RELEASE_KEYSTORE_PASSWORD --repo xevrion/hatchzip
gh secret set ANDROID_RELEASE_KEY_PASSWORD --repo xevrion/hatchzip
gh secret set ANDROID_RELEASE_KEY_ALIAS --repo xevrion/hatchzip --body release
```

`gh secret set` without `--body` asks for the value without echoing it, so
the passwords stay out of the shell history. On Linux, `base64 -w0 file`
replaces `base64 -i file`.

For the upload key, the same four with `UPLOAD` in place of `RELEASE`,
`hatchzip-play-upload.p12` and `--body upload`.

Then check it: **Actions**, **android release**, **Run workflow** on `main`.
The run summary says which files were signed with which key, and the
`android-release` artifact holds the signed APK. A pull request never uses
these secrets; it signs with a throwaway key made in the job.

## 3. Turn on the release attachment

Off until the app runs the real engine. In
[`release.yml`](../../.github/workflows/release.yml), the `android` job
starts with this line:

```yaml
    if: false
```

Deleting it is the whole change. From then on every `v*` tag builds the
Android APK with the version code from the tag (`X.Y.Z` gives
`X * 1000000 + Y * 1000 + Z`, from `android/app/ci/version.sh`) and, when the
release key's secrets are set, attaches `hatchzip-android.apk` and its
`.sha256` to the GitHub release next to the desktop downloads. The AAB is
never attached; it is the `android-play-bundle` artifact of the same run.

## 4. Enrol in Play App Signing

Sources: [Use Play App Signing](https://support.google.com/googleplay/android-developer/answer/9842756)
and [Sign your app](https://developer.android.com/studio/publish/app-signing).
Re-read both before doing this; the console changes.

1. Create the app in Play Console ([release-checklist.md](release-checklist.md#3-create-the-app)).
   New apps are enrolled in Play App Signing by default: "Your app will be
   automatically enrolled in quantum-ready, hybrid signing with
   Google-generated keys."
2. Keep that default. Do not choose to provide your own app signing key.
3. **Test and release**, **Testing**, **Internal testing**, **Create new
   release**, and upload `hatchzip-android.aab`: from the
   `android-play-bundle` artifact, or signed offline with the upload key.
   The key that signs this first upload becomes the app's upload key.
4. **Test and release**, **App integrity**, **App signing**: check that the
   upload key certificate's SHA-256 matches the local key:

   ```sh
   keytool -list -v -keystore hatchzip-play-upload.p12 -alias upload | grep SHA256
   ```

5. Copy the **app signing key** SHA-256 from the same page into the README's
   verification section, so people can check a Play install.

If the upload key is lost or leaks: make a new one as in step 1, export its
certificate and use **Request upload key reset** on the App signing page:

```sh
keytool -export -rfc -keystore hatchzip-play-upload-new.p12 -alias upload -file upload_certificate.pem
```

## Signing offline

Download `android-unsigned` from a run, then, with the Android SDK's
build-tools on the path:

```sh
apksigner sign --ks hatchzip-android-release.p12 --ks-key-alias release \
  --out hatchzip-android.apk hatchzip-android-unsigned.apk
apksigner verify --verbose --print-certs hatchzip-android.apk

cp hatchzip-android-unsigned.aab hatchzip-android.aab
jarsigner -keystore hatchzip-play-upload.p12 hatchzip-android.aab upload
jarsigner -verify hatchzip-android.aab
```

`apksigner` cannot sign an AAB; Android's docs say to use `jarsigner` for
bundles. `android/app/ci/sign.sh` runs the same commands in CI.
