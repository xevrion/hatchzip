# Privacy policy for the Android app

The text between the rules is the policy, ready to publish at
`https://hatchzip.dev/privacy.html` as a plain HTML page in the site's style.
Google requires "a standard, non-editable webpage (not a PDF or downloadable
file)" on "an active, publicly accessible URL"
([Prepare your app for review](https://support.google.com/googleplay/android-developer/answer/9859455),
read 2026-12-11), linked from the store listing and from inside the app.

It is written for milestone 1. Replace it with the milestone 2 version below
before any build with Play Billing reaches testers.

---

## HatchZip privacy policy

Last updated: (date of publishing)

This policy covers the HatchZip app for Android (`dev.hatchzip.app`), from
Google Play, GitHub or F-Droid.

**What the app reads.** HatchZip opens only the archive you pick in Android's
file picker. It has no storage permission and no access to your other files.

**What the app writes.** It writes the extracted files to the
`Download/HatchZip` folder on your phone, or to a folder you choose in
Android's folder picker, and keeps a small record of each
extraction in its own private storage so it can continue after a restart. As
it extracts, it shrinks the archive you picked and deletes it once it is
empty, which is what the app is for. Uninstalling the app removes its private
storage; the extracted files stay where they were written.

**Network.** The app has no internet permission and makes no network
connections. Nothing you extract, and nothing about how you use the app,
leaves your phone.

**What we collect.** Nothing. There are no accounts, no analytics, no crash
reporting, no advertising and no tracking. We do not sell or share any data,
because we do not have any.

**Children.** The app is not directed at children and collects no data from
anyone.

**Google Play.** If you install the app from Google Play, Google handles the
download and updates under its own privacy policy
(https://policies.google.com/privacy). HatchZip receives nothing from Google
about you.

**Changes.** If this policy changes, the new version is published at this
address with a new date, and the change is listed in the app's release notes.

**Contact.** Questions: open an issue at https://github.com/xevrion/hatchzip/issues
or write to (public support address).

The app is open source; the code that backs every statement above is at
https://github.com/xevrion/hatchzip.

---

Published on 2026-12-14 as `site/privacy.html`, with the date and
`hello@hatchzip.dev` (the listing's contact email) filled in, "however it was
installed" in place of "from Google Play, GitHub or F-Droid" (neither the
GitHub APK nor F-Droid exists yet), and a last section saying the page loads
no scripts while the rest of the website counts visits. Change both files
together.

Two claims, checked on the release build of 2026-12-14 ([data-safety.md](data-safety.md) has the `aapt2` output):

- "no storage permission": the merged manifest has no `READ_EXTERNAL_STORAGE`,
  `WRITE_EXTERNAL_STORAGE`, `READ_MEDIA_*` or `MANAGE_EXTERNAL_STORAGE`.
- "no internet permission": no `INTERNET` and no `ACCESS_NETWORK_STATE`.

## Milestone 2: Play Billing

### What the billing library adds to the manifest (checked 2026-12-11)

Google's billing pages say nothing about `INTERNET`. On 2026-12-11 neither
[Integrate the Google Play Billing Library](https://developer.android.com/google/play/billing/integrate)
nor the [release notes](https://developer.android.com/google/play/billing/release-notes)
(latest entry "Google Play Billing Library 9.2.1 Release (2026-12-08)")
mention `INTERNET`, `ACCESS_NETWORK_STATE`, `datatransport` or telemetry.

So the library's own files were read instead, from Google's Maven repository
(`https://dl.google.com/android/maven2/com/android/billingclient/billing/9.2.1/`):

- `billing-9.2.1.aar`, `AndroidManifest.xml`: declares only
  `<uses-permission android:name="com.android.vending.BILLING" />`, plus
  `<queries>` for the Play Store billing service and two
  `ProxyBillingActivity` activities. **No `INTERNET`.**
- `billing-9.2.1.pom` lists compile dependencies including
  `com.google.android.datatransport:transport-backend-cct:3.1.8`,
  `com.google.android.datatransport:transport-runtime:3.1.8`,
  `play-services-base`, `play-services-basement`, `play-services-tasks` and
  `play-services-location:19.0.0`.
- `transport-backend-cct-3.1.8.aar`, `AndroidManifest.xml`:

  ```xml
  <uses-permission android:name="android.permission.ACCESS_NETWORK_STATE" />
  <uses-permission android:name="android.permission.INTERNET" />
  ```

- `transport-runtime-3.1.8.aar` declares `ACCESS_NETWORK_STATE`.
- `play-services-location-19.0.0.aar` declares no permission.

**Result: adding `com.android.billingclient:billing:9.2.1` puts
`android.permission.INTERNET` and `ACCESS_NETWORK_STATE` into the merged
manifest, through `transport-backend-cct`, not through the billing AAR
itself.** `datatransport` is a library for sending events to Google's backend
(the `cct` backend asks for `INTERNET` for that), so with the permission in
place the billing library can send data of its own. What it sends was not
checked.

To re-check with the real build once M2 has a Gradle project: run
`./gradlew :app:processReleaseMainManifest` and read
`app/build/intermediates/merged_manifest/release/AndroidManifest.xml`, or
`aapt2 dump permissions` on the release APK.

### The two ways to keep the promise

1. **Remove the permissions** in `android/app/src/main/AndroidManifest.xml`:

   ```xml
   <uses-permission android:name="android.permission.INTERNET" tools:node="remove" />
   <uses-permission android:name="android.permission.ACCESS_NETWORK_STATE" tools:node="remove" />
   ```

   The purchase itself goes through the Play Store app (the library binds to
   `com.android.vending.billing.InAppBillingService.BIND`), which does its
   own networking, so the purchase should still work. That is inferred from
   the manifest, not confirmed by Google: a real purchase on a phone with the
   permissions removed is the proof, and the `android.yml` check that
   refuses `INTERNET` then stays as it is. With this route the policy text
   above stays true; only add the Purchases paragraph below.

2. **Keep `INTERNET`**, and change the policy, the listing's "No internet
   permission" line, the README and the site. The app would then still make
   no connections of its own, but the billing library could.

Route 1 keeps the promise as written; it is the one to try first.

Route 1 is what the `play` build does (2026-12-14):
`android/app/src/play/AndroidManifest.xml` removes both permissions, and
[data-safety.md](data-safety.md#milestone-2-what-changes) has the merged
permission list and what the library's logging does without them.

### Paragraphs to add to the policy for M2

Add after **Network**:

> **Purchases.** HatchZip Pro is a one-time purchase through Google Play.
> Google Play handles the payment and keeps the record of your purchase,
> under Google's privacy policy. The app asks the Play Store app on your
> phone whether Pro was bought and keeps only a note on the phone that it was,
> so Pro works offline.
> HatchZip never sees your payment details. The GitHub and F-Droid builds
> contain no billing code.

If route 2 is chosen, replace **Network** with:

> **Network.** HatchZip itself makes no network connections. The app has the
> internet permission only because Google's Play Billing Library, used for
> the Pro purchase, includes it. Nothing you extract, and no file names or
> folder names, are sent anywhere. Google's billing library may send
> diagnostic information about purchases to Google under Google's privacy
> policy. The GitHub and F-Droid builds have no billing code and no internet
> permission.

That last sentence assumes the GitHub and F-Droid builds leave billing out
(a separate Gradle flavor). F-Droid does not take apps with proprietary
libraries, and the billing library is one; confirm in F-Droid's inclusion
policy when the F-Droid build is prepared.
