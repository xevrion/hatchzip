# Google Play release checklist

The Play Console steps, in order, for putting `dev.hatchzip.app` on Google
Play from a **new personal developer account**. Every Google requirement is
quoted from the page linked next to it, read on 2026-12-11. None of those
pages showed a "last updated" date; re-read each before acting on it.

Steps marked **Yash** need him: his identity, his money, his phone or his
key. The rest is prepared in this folder.

The long pole is the closed test (step 7): 12 testers for 14 days, then a
review of up to about a week. Start it as soon as a test build exists, in
parallel with the rest of milestone 1, not after it.

## At a glance

1. **Yash**: developer account, US$25, ID, device check ([1](#1-create-the-developer-account-yash)).
2. **Yash**: upload key and the `android-signing` environment
   ([signing.md](signing.md), steps 1 to 4).
3. Create the app ([3](#3-create-the-app)), fill App content from
   [data-safety.md](data-safety.md) ([4](#4-app-content)), and the store
   listing from the files in this folder ([5](#5-store-listing)).
4. Tag a release; upload that tag's AAB to internal testing, then closed
   testing ([First AAB upload](#first-aab-upload-from-the-tag-build)).
5. 12 or more testers, opted in for 14 days in a row ([7](#7-closed-test-required-for-new-personal-accounts)).
6. **Yash**: apply for production access, then roll out
   ([8](#8-apply-for-production-access-yash), [9](#9-production-release)).

## 0. What has to exist before the console

- [x] In-place extraction switched on in the build that goes to Play: `IN_PLACE`
  in `crates/android/src/bridge.rs` is `true` on 2026-12-14.
- A release build of the app as an **Android App Bundle** (`.aab`), not only
  an APK. See [AAB](#aab-note-for-a5).
- Target API level 36. See [Target API level](#target-api-level).
- [x] The privacy policy live at `https://hatchzip.dev/privacy.html`
  ([privacy-policy.md](privacy-policy.md)), from `site/privacy.html`.
- [x] The store graphics ([graphics.md](graphics.md)), in `graphics/`.
- A short screen recording for the foreground service declaration
  ([data-safety.md](data-safety.md#foreground-service-declaration)).

## 1. Create the developer account (Yash)

Source: [Get started with Play Console](https://support.google.com/googleplay/android-developer/answer/6112435).

> There is a US$25 one-time registration fee.

> Google Play offers two developer account types, personal and organization.

> You must be at least 18 years of age to sign up for a Play Console account.

> Google may require a valid government ID and a credit card, both issued
> under your legal name.

> personal account owners must verify access to an Android device using the
> Play Console mobile app before publishing apps.

- [ ] **Yash**: sign up with the Google account he wants to own the app
  long-term (his personal one, not a college or work account). Choose
  **personal**, matching the decision to keep the repo personal.
- [ ] **Yash**: pay the US$25 fee and complete identity verification with
  his government ID.
- [ ] **Yash**: install the Play Console app on his Android phone and verify
  device access there.
- [ ] Developer name shown on the listing: "HatchZip" or his own name. It is
  public.

## 2. Register the package name (Android developer verification)

Google's Android developer verification links each package name to its
signing keys. A web search on 2026-12-11 returned Google's
[developer verification guide](https://developer.android.com/developer-verification/guides)
and a [June 2026 blog post](https://android-developers.googleblog.com/2026/06/android-developer-verification.html)
saying registration is required in Brazil, Indonesia, Singapore and Thailand
from September 30, 2026, will expand "globally for all apps on certified
Android devices in 2027", and asking developers to "check your Play Console
Home page to register any remaining apps by September 30, 2026 to avoid
global removal from Google Play." Those lines come from search result
snippets, not a full read of the page; read the guide before this step.

- [ ] **Yash**: when Play Console offers it on Home, register
  `dev.hatchzip.app`, including the **GitHub/F-Droid release key** as well as
  the Play keys, so the sideloaded builds also install on certified devices
  from 2027.

## 3. Create the app

- [ ] **All apps**, **Create app**. App name `HatchZip: Extract in Place`
  ([listing.md](listing.md)), default language English (United States), App,
  **Free**, and accept the declarations.
- Free with an in-app purchase later is allowed; the Pro purchase in
  milestone 2 does not need the app to be paid.

## 4. App content

Fill every declaration from [data-safety.md](data-safety.md): privacy policy,
ads (No), app access, content rating, target audience, Data safety, the
foreground service (`dataSync`) declaration, government apps, financial
features, health.

## 5. Store listing

From [listing.md](listing.md) and [graphics.md](graphics.md). Check the
lines under [listing.md: The text](listing.md#the-text) against the build
first.

**Grow users**, **Store presence**, **Main store listing**:

| Play Console field | Where it comes from |
|---|---|
| App name | [listing/en-US/title.txt](listing/en-US/title.txt) |
| Short description | [listing/en-US/short_description.txt](listing/en-US/short_description.txt) |
| Full description | [listing/en-US/full_description.txt](listing/en-US/full_description.txt) |
| App icon (512 x 512) | [graphics/icon-512.png](graphics/icon-512.png), by `make-icon.sh` ([graphics.md](graphics.md#app-icon)): the launcher icon's drawing and background |
| Feature graphic (1024 x 500) | [feature-graphic.png](feature-graphic.png), from [feature-graphic.svg](feature-graphic.svg) by `make-feature-graphic.sh` |
| Phone screenshots | [graphics/phone/](graphics/phone/), in file name order ([graphics.md](graphics.md#phone-screenshots)) |
| Video | None |

**Grow users**, **Store presence**, **Store settings**:

| Play Console field | Value |
|---|---|
| App or game | App |
| Category | Tools |
| Tags | Pick the closest from Play's list (for example "File manager"); decide on sight |
| Email address | `hello@hatchzip.dev` |
| Website | `https://hatchzip.dev` |
| Phone number | Leave empty |

**Policy and programs**, **App content**, **Privacy policy**:
`https://hatchzip.dev/privacy.html`, published from
[privacy-policy.md](privacy-policy.md).

### Screenshots

The screenshots to upload are committed in [graphics/phone/](graphics/phone/),
taken from the release build with the real engine on 2026-12-14
([graphics.md](graphics.md#phone-screenshots)). To take a fresh set from
the debug build instead: run **Actions**, **play screenshots**, **Run
workflow** on `main` (or on the tag being released), and download the
`play-screenshots` artifact. It holds
four 1080 x 1920 PNGs without alpha, captured by
[screenshots.sh](screenshots.sh) from the debug build on an Android 16
emulator, plus the feature graphic. The debug build runs the fake engine, so
the Progress screen's numbers are not a measurement; the screens are the
app's own. Look at each before uploading, and take them again whenever a
screen changes.

## 6. App signing

Source: [Use Play App Signing](https://support.google.com/googleplay/android-developer/answer/9842756).

For a new app:

> Create a new app. Your app will be automatically enrolled in quantum-ready,
> hybrid signing with Google-generated keys.

The two keys:

- **Upload key**: "Google uses it to verify your identity. If compromised or
  lost, Google can reset it for you." Yash signs each `.aab` with it before
  uploading.
- **App signing key**: what phones see. "You can have Google generate this
  key, or you can provide your own." And: "This key cannot be reset if you
  manage it yourself and lose it."

Google advises: "For maximum security, your upload key and app signing key
should be different."

How this fits "Yash holds the key offline":

- **Recommended: Google-generated app signing key, plus an upload key Yash
  holds.** Nothing Yash holds can lock him out of the Play listing: if the
  upload key is lost, "you are not locked out of your app"; he makes a new
  key, exports its certificate with `keytool`, and uses **Request upload key
  reset**. Yash decided (2026-12-12) that CI may hold a copy of the upload
  key, in the `android-signing` environment only `v*` tags can use, to sign
  the AAB. The release key for the GitHub APK never goes to CI
  ([signing.md](signing.md)).
- The upload key is **a new key, not the GitHub/F-Droid release key**
  (docs/android.md: the release key "is new, used only for Android, and held
  offline"). Keeping them apart means the Play upload key can be reset
  without touching the sideloaded builds.
- Consequence, already in docs/android.md: Play builds and GitHub/F-Droid
  builds have different signatures, so moving between them needs an
  uninstall. Say so in the README when the Play build is live.
- The alternative, "Advanced developers who want to manage their own key can
  change this default" by choosing **Provide a copy of your app signing
  key**, would let Play ship builds signed with the GitHub key, so the
  builds update each other. It must be done before the first release to open
  testing or production, and Google then holds a copy of that key. Not
  recommended: it hands the offline key to Google, and the gain (cross
  updates) is small.

Steps:

- [ ] **Yash**: generate the upload key offline, as in
  [signing.md](signing.md#1-make-the-keys). Keep the keystore and its
  password with the Android release key, offline, with a backup.
- [ ] Keep Google's default (Google-generated app signing key) when the
  console asks on the first upload.
- [ ] After the first upload, copy the app signing key's SHA-256 from **Test
  and release**, **App integrity** into the README's verification section,
  so people can check a Play install.

## First AAB upload from the tag build

Only a tag's AAB goes to Play: its version code comes from the tag
(`X * 1000000 + Y * 1000 + Z`, `android/app/ci/version.sh`), and Play
refuses a code it has seen. Details in [signing.md](signing.md).

- [ ] The tag build is on: `push: {tags: ['v*']}` uncommented in
  `.github/workflows/android-release.yml` ([signing.md, step 4](signing.md#4-turn-on-the-tag-build)).
- [ ] The `android-signing` environment exists with only the `v*` tag rule,
  and holds the four `ANDROID_UPLOAD_*` secrets ([signing.md, steps 2 and 3](signing.md#2-create-the-android-signing-environment)).
- [ ] Push a normal `vX.Y.Z` tag (not `-rc`). Wait for its **android
  release** run, and download `android-play-bundle`
  (`hatchzip-android.aab`, signed with the upload key). Without the
  secrets, download `android-unsigned` and sign the AAB offline as in
  [signing.md](signing.md#signing-offline).
- [ ] Check the signature: `jarsigner -verify hatchzip-android.aab`.
- [ ] **Test and release**, **Testing**, **Internal testing**, **Create new
  release**: upload `hatchzip-android.aab`, keep the Google-generated app
  signing key ([6](#6-app-signing)), release notes from the GitHub release,
  and roll out to Yash's own account. Install it from Play on his phone and
  extract one archive.
- [ ] **Closed testing**, **Create new release**, **Add from library**: the
  same bundle, then send for review ([7](#7-closed-test-required-for-new-personal-accounts)).
- [ ] **App integrity**: compare the upload certificate's SHA-256 with the
  local key, and copy the app signing fingerprints into the README
  ([signing.md, step 6](signing.md#6-enrol-in-play-app-signing)).

## 7. Closed test (required for new personal accounts)

Source: [App testing requirements for new personal developer accounts](https://support.google.com/googleplay/android-developer/answer/14151465).

> Developers with personal accounts created after November 13, 2023, must run
> a closed test for their app with a minimum of 12 testers who have been
> opted in continuously for at least 14 days.

> the 14 days must be consecutive to count toward the minimum requirement

> Inform your testers that they need to remain opted in to your closed test
> continuously for at least 14 days.

> Reasons for required continued testing include having fewer than 12
> opted-in testers or insufficient tester engagement during the testing
> period.

So: **at least 12 testers, opted in for at least 14 consecutive days**, and
they should actually use the app during that time.

How to add testers, from [Set up an open, closed, or internal test](https://support.google.com/googleplay/android-developer/answer/9845334):

> With a closed test, you can manage testers with email lists or Google
> Groups.

> Add email addresses separated by commas or click **Upload CSV file**.

> For closed tests using a Google Group, users must join the group before
> opting into your test.

> The opt-in link displays only when an app status is 'Published'.

> Each tester needs to opt in using the link.

Steps:

- [ ] Optional but quick: an **internal testing** release to Yash's own phone
  first, to check the AAB installs before reviewers see it.
- [ ] **Closed testing**, **Manage track**, **Testers**: create an email list
  (or a Google Group such as `hatchzip-testers@googlegroups.com`; a group
  lets testers join themselves, which is easier to recruit for).
- [ ] Upload the signed `.aab` to the closed track and send it for review.
  Once its status is "Published", copy the opt-in link.
- [ ] Each tester: join the group if one is used, open the opt-in link, tap
  to become a tester, install from Play, and **stay opted in for 14 days**.
  Ask them to keep the app installed and use it:
  Google lists "insufficient tester engagement" as a reason to make you test
  longer.
- [ ] Keep a list (name, date opted in) in a private note, not in the repo.

Recruiting testers (recommendation, not a Google rule): aim for about 20 so
that drop-outs don't push the count under 12 and restart the clock.

- **#117** ([request for an Android version](https://github.com/xevrion/hatchzip/issues/117)):
  comment there once the closed test is live, with the group link and what
  to test (extract a big archive, kill the app mid-run, continue).
- **@Xnick417x**: already ran the storage probe on a OnePlus 15 and a Samsung
  S25 and is invited to review the design. Ask them directly in #117 to join
  with one or two Google accounts on those phones; their reports are the
  most useful of all.
- The site's Android page (`site/android.html`) and the sponsor page: a line
  with the group link while the test runs.
- An X post from Yash's account and a reply under earlier HatchZip posts.
- Yash's own devices and friends with Android phones count too, as long as
  each is a separate Google account that stays opted in.

## 8. Apply for production access (Yash)

From the same page (14151465):

> When you meet these criteria, you can apply for production access on the
> Dashboard in Play Console.

> When you apply, you answer questions to help clarify your app design,
> testing process, and production readiness.

The form has three parts: "About your closed test", "About your app/game",
"About your production readiness".

> Review usually takes seven days or less, but can occasionally take longer.

- [ ] **Yash**: apply on day 15 or later. Answer from real tester feedback:
  what testers reported, what changed because of it (link the PRs).

## 9. Production release

- [ ] Promote the tested release to **Production**, all countries, with a
  staged rollout (for example 20%, then 100% after a few days without
  crashes in **Android vitals**).
- [ ] Release notes: plain, from the GitHub release notes.
- [ ] Update the README, `site/android.html`, `llms.txt` and the sitemap with
  the Play link, then IndexNow (the repo's rule for new things). The Play
  build being signed by Google, and the uninstall needed to switch to the
  GitHub build, go in the README.

## Target API level

Source: [Target API level requirements for Google Play apps](https://support.google.com/googleplay/android-developer/answer/11926878)
and [developer.android.com: target SDK](https://developer.android.com/google/play/requirements/target-sdk).

> Starting August 31, 2026: New apps and app updates must target Android 16
> (API level 36) or higher to be submitted to Google Play;

> Existing apps must target Android 15 (API level 35) or higher to remain
> available to new users

No 2027 requirement was announced on either page on 2026-12-11. The pattern
so far is a new level each August 31; check again in mid-2027.

- [ ] `targetSdk = 36` in `android/app/build.gradle.kts`. docs/android.md
  already says "`targetSdk` follows Play's current requirement", and its
  emulator job runs API 36.

## AAB: note for A5

Source: [About Android App Bundles](https://developer.android.com/guide/app-bundle).

> From August 2021, new apps are required to publish with the Android App
> Bundle on Google Play.

The compressed APKs Play generates to install the app "must be no more than
4 GB"; HatchZip is nowhere near that.

Checked on 2026-12-14 with the AAB from android release run 49264473377
(`main` 848f1761 plus the `restoreWith` check fix that #655 brings to
`main`):

- `bundletool validate` (1.18.3, the jar CI pins): exit code 0.
- `bundletool dump manifest`: `targetSdkVersion="36"`,
  `minSdkVersion="30"`, `compileSdkVersion="36"`, and the six permissions
  in [data-safety.md](data-safety.md), no `INTERNET`.
- `base/lib/` holds `libhatchzip_android.so` for `arm64-v8a`,
  `armeabi-v7a` and `x86_64`; `file` reports it `stripped`.
- Version code: a branch build carries `1014` (Cargo.toml's 0.1.14,
  `-dev`), which is why only a tag's AAB goes to Play. `ci/version.sh`
  gives `2000 0.2.0` for `refs/tags/v0.2.0` and `1015 0.1.15` for
  `refs/tags/v0.1.15`. The first upload fixes the floor: after `v0.2.0`
  (2000), a later `v0.1.x` tag could never go to Play.
- AAB 12.1 MB, universal APK 19.2 MB.

What the CI build task (A5) needs:

- [x] `android-release.yml` builds the release AAB with `bundleRelease`
  next to the release APK, and uploads the unsigned pair as the
  `android-unsigned` artifact. The three ABIs (`arm64-v8a`, `armeabi-v7a`, `x86_64`) go
  in the one bundle; Play splits them per device.
- [x] The manifest permission check runs on the AAB too: bundletool turns it
  into the universal APK Play would install, and that APK goes through the
  same allowlist, so the Play build can never gain a permission the APK
  doesn't have.
- [x] The AAB is signed with `jarsigner`, not `apksigner`, which Android's
  [command line build docs](https://developer.android.com/build/building-cmdline)
  confirm. On a `v*` tag, CI signs it with the upload key from the
  `android-signing` environment when its `ANDROID_UPLOAD_*` secrets are set,
  otherwise Yash signs it offline. [signing.md](signing.md) has both.
- [x] The GitHub release gets the APK signed with the Android release key,
  as docs/android.md says. CI builds it unsigned; Yash signs it offline and
  attaches it with `gh release upload`. The AAB is only for Play and is not
  attached to the GitHub release.
- [x] Only a tag's AAB goes to Play: its version code comes from the tag, and
  a branch build carries the last release's code.
- [ ] Native debug symbols, so native crashes in Android vitals show
  function names. Not done on 2026-12-14: the workspace's release profile
  has `strip = true`, so the `.so` files in the AAB carry no symbols, and CI
  does not keep unstripped copies. Play Console warns about the missing
  symbols on upload, but takes the bundle, so the first closed test can go
  without them. Plan, a CI change for a later pull request
  (source: [Include native symbols](https://developer.android.com/build/include-native-symbols),
  read 2026-12-14):
  1. Build the bridge for Android with symbols kept: in the `cargoNdk` task
     of `android/app/build.gradle.kts`, set
     `CARGO_PROFILE_RELEASE_STRIP=none` (only for that build, so the desktop
     binaries stay stripped).
  2. In the same file, `android { buildTypes { release { ndk {
     debugSymbolLevel = "SYMBOL_TABLE" } } } }`. The Android Gradle plugin
     then strips the `.so` files it packs and puts
     `native-debug-symbols.zip` inside the AAB, which Play reads by itself;
     nothing is uploaded by hand. Check the APK size stays the same and the
     AAB holds `BUNDLE-METADATA/com.android.tools.build.debugsymbols/`.
  3. `SYMBOL_TABLE` gives function names; `FULL` adds files and line
     numbers, at a larger file (Google's limit is 1.6 GB).

## Milestone 2 additions

- [ ] **Yash**: a payments profile in Play Console to sell in-app products
  (the console asks for it when the first in-app product is created).
- [ ] Create the one-time product (for example `pro`), price about ₹149 in
  India and $2.99 in the US, and check the per-country prices Play derives.
- [ ] Redo Data safety and the content rating ([data-safety.md](data-safety.md#milestone-2-what-changes)),
  and the privacy policy ([privacy-policy.md](privacy-policy.md#milestone-2-play-billing)).
- [ ] Test the purchase with license testers before release: buy, cancel,
  a slow test card (pending, then approved and declined), Restore purchase on
  a second phone, and a refund from Play Console (Pro goes on the next start).
- [x] The app side (2026-12-14): `play` and `free` builds, Play Billing in
  `play` only, the Pro screen and themes as the first thing Pro unlocks
  (`android/app/src/main/java/dev/hatchzip/app/Pro.kt` lists what it unlocks).
- [x] `INTERNET` and `ACCESS_NETWORK_STATE` removed from the Play build and
  checked in CI ([data-safety.md](data-safety.md#milestone-2-what-changes)).
- [ ] **Yash**: Open with and the share sheet are free today. Putting them
  behind Pro is one line in `Pro.unlocks`; decide before release.
- [ ] Batch extraction is not built yet; it joins `Pro.unlocks` when it is.
