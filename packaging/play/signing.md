# Android signing

How the Android builds are signed, and the steps for Yash. The workflow is
[`.github/workflows/android-release.yml`](../../.github/workflows/android-release.yml).

## The keys

| Key | Signs | Held by |
|---|---|---|
| Android release key | `hatchzip-android.apk`, for the GitHub release and later F-Droid | Yash, offline only. Never in CI. |
| Play upload key | `hatchzip-android.aab`, uploaded to Play | Yash offline, plus a copy in the `android-signing` environment's secrets so CI can sign the AAB. |
| Google's app signing keys | The APKs Play delivers to phones | Google. Never leaves Play. |

The upload key and the app signing key are different keys. From
[Use Play App Signing](https://support.google.com/googleplay/android-developer/answer/9842756):
the upload key is the one "You use ... to sign your app bundle before
uploading it to the Play Console. Google uses it to verify your identity. If
compromised or lost, Google can reset it for you." Google then signs what it
delivers with its own app signing keys; a new app gets "quantum-ready,
hybrid signing with Google-generated keys", plus "a separate classical key to
be used in signature blocks recognized on devices running Android 16 or
lower". The page lists three keys on Google's side for such an app.

The release key and the upload key are separate too
([release-checklist.md](release-checklist.md#6-app-signing)): the upload key
can be reset by Google, the release key can't be replaced without every user
uninstalling. That is why only the upload key goes to CI.

## What CI does

- Every run builds the release APK and the AAB unsigned, as the
  `android-unsigned` artifact (with a `SHA256SUMS` file).
- Pull requests and runs on a branch sign both with a throwaway key made in
  the job and deleted after it, so the signing commands are tested. Those
  files are the `android-throwaway-signed` artifact. They can't be uploaded
  to Play or installed over a real build.
- On a `v*` tag, the `sign` job signs the AAB with the upload key and uploads
  it as the `android-play-bundle` artifact. The APK stays unsigned, with a
  notice; Yash signs it offline ([Signing offline](#signing-offline)).
- Pre-release tags such as `v0.2.0-rc.1` are skipped. The Play version code
  comes from `X.Y.Z` only: `X * 1000000 + Y * 1000 + Z`
  (`android/app/ci/version.sh`), so a pre-release would have no code of its
  own. Make a normal tag for anything that goes to Play.
- **Upload only a tag's AAB to Play.** Play refuses a version code it has
  seen, and a branch build carries the code of the last release.

The `sign` job runs in the `android-signing` environment, the only place the
upload key's secrets live. GitHub only lets a job use an environment from
the branches and tags its rules allow, so a pull request, or a workflow
edited on a branch, can't reach the key. Anyone who can push a `v*` tag can.

## 1. Make the keys

On a computer Yash trusts, with a JDK installed (`keytool` comes with it).
Each command asks for a password and a name; the name is public, in the
certificate. Google requires an RSA upload key of at least 2048 bits.

```sh
keytool -genkeypair -v -storetype PKCS12 \
  -keystore hatchzip-android-release.p12 -alias release \
  -keyalg RSA -keysize 4096 -validity 10000

keytool -genkeypair -v -storetype PKCS12 \
  -keystore hatchzip-play-upload.p12 -alias upload \
  -keyalg RSA -keysize 4096 -validity 10000
```

A PKCS12 keystore has one password, used for the store and the key, so
`ANDROID_UPLOAD_KEYSTORE_PASSWORD` and `ANDROID_UPLOAD_KEY_PASSWORD` below
hold the same value.

Back up both files and their passwords offline, in two places. Losing the
release key means the GitHub APK can never be updated in place again.

Never commit a keystore. `*.p12` and `*.jks` files belong outside the repo.

## 2. Create the `android-signing` environment

Before the first tag. A job that names an environment that doesn't exist
creates it with no rules, so make it first:

```sh
gh api -X PUT repos/xevrion/hatchzip/environments/android-signing \
  -F 'deployment_branch_policy[protected_branches]=false' \
  -F 'deployment_branch_policy[custom_branch_policies]=true'
gh api -X POST repos/xevrion/hatchzip/environments/android-signing/deployment-branch-policies \
  -f name='v*' -f type=tag
```

Or in the browser: **Settings**, **Environments**, **New environment**,
`android-signing`; under **Deployment branches and tags** choose **Selected
branches and tags** and add the tag rule `v*`, and nothing else.

Check it: the second command's output shows `"type": "tag"`, and **Settings**,
**Environments**, `android-signing` lists only `v*`.

## 3. Put the upload key in the environment's secrets

From any folder:

```sh
base64 -i hatchzip-play-upload.p12 | gh secret set ANDROID_UPLOAD_KEYSTORE_BASE64 --env android-signing --repo xevrion/hatchzip
gh secret set ANDROID_UPLOAD_KEYSTORE_PASSWORD --env android-signing --repo xevrion/hatchzip
gh secret set ANDROID_UPLOAD_KEY_PASSWORD --env android-signing --repo xevrion/hatchzip
gh secret set ANDROID_UPLOAD_KEY_ALIAS --env android-signing --repo xevrion/hatchzip --body upload
```

`gh secret set` without `--body` asks for the value without echoing it, so
the passwords stay out of the shell history. On Linux, `base64 -w0 file`
replaces `base64 -i file`. Use `--env android-signing` every time: a
repository secret of the same name would be readable by every workflow.

The release key gets no secret.

## 4. Turn on the tag build

Off until the app runs the real engine. In `android-release.yml`, under
`on:`, this line is commented out:

```yaml
  # push: {tags: ['v*']}
```

Uncommenting it is the whole change. From then on every `v*` tag (not a
pre-release) builds the APK and the AAB with the tag's version code, and
signs the AAB when the secrets are set. The run is separate from
`release.yml`, so an Android failure never holds up the desktop release.

## 5. Each release

1. Wait for the tag's **android release** run. Download `android-unsigned`
   and, if the upload key is set up, `android-play-bundle`.
2. Sign the APK offline with the release key ([Signing offline](#signing-offline)).
3. Attach it to the release:

   ```sh
   sha256sum hatchzip-android.apk > hatchzip-android.apk.sha256
   gh release upload vX.Y.Z hatchzip-android.apk hatchzip-android.apk.sha256 --repo xevrion/hatchzip
   ```

   On macOS, `shasum -a 256` in place of `sha256sum`.
4. Upload `hatchzip-android.aab` to Play. The AAB is never attached to the
   GitHub release.

## 6. Enrol in Play App Signing

Sources: [Use Play App Signing](https://support.google.com/googleplay/android-developer/answer/9842756)
(read 2026-12-12) and [Sign your app](https://developer.android.com/studio/publish/app-signing).
Re-read both before doing this; the console changes.

1. Create the app in Play Console ([release-checklist.md](release-checklist.md#3-create-the-app)).
   Google's page: "Create a new app. Your app will be automatically enrolled
   in quantum-ready, hybrid signing with Google-generated keys."
2. Keep that default. Don't use **Change key**: providing an app signing key
   would mean giving Google a copy of a key Yash holds.
3. **Test and release**, **Testing**, **Internal testing**, **Create new
   release**, and upload the tag's `hatchzip-android.aab`, signed with the
   upload key.
4. On the **Play app signing** page (Google's path: **Protected with Play**,
   **Play Store distribution**, **Go to Play app signing & Protected with
   Play**, **Play Store protection**, **Manage Play app signing**), check the
   upload key certificate's SHA-256 against the local key:

   ```sh
   keytool -list -v -keystore hatchzip-play-upload.p12 -alias upload | grep SHA256
   ```

5. Copy the app signing key fingerprints from the same page into the
   README's verification section, so people can check a Play install. With
   hybrid signing there is more than one; copy each.

If the upload key is lost or leaks: make a new one as in step 1, export its
certificate, use **Request upload key reset** on the same page, and replace
the four secrets:

```sh
keytool -export -rfc -keystore hatchzip-play-upload-new.p12 -alias upload -file upload_certificate.pem
```

## Signing offline

With the Android SDK's build-tools on the path, in the folder holding the
`android-unsigned` files:

```sh
apksigner sign --ks hatchzip-android-release.p12 --ks-key-alias release \
  --out hatchzip-android.apk hatchzip-android-unsigned.apk
apksigner verify --verbose --print-certs hatchzip-android.apk
```

And the AAB, when the upload key isn't in CI:

```sh
cp hatchzip-android-unsigned.aab hatchzip-android.aab
jarsigner -keystore hatchzip-play-upload.p12 hatchzip-android.aab upload
jarsigner -verify hatchzip-android.aab
```

`apksigner` can't sign an AAB; Android's
[command line build docs](https://developer.android.com/build/building-cmdline)
say to use `jarsigner` for bundles. `android/app/ci/sign.sh` runs the same
commands in CI.
