# Google Play: Yash's steps only

Everything else is ready in this folder (checked 2026-12-14). Do these in
order. Details and Google's own words are in [RELEASE.md](RELEASE.md); this is
the short version.

Ready for you: privacy policy live at https://hatchzip.dev/privacy.html,
listing text in [listing/en-US/](listing/en-US/), icon and screenshots in
[graphics/](graphics/), feature graphic [feature-graphic.png](feature-graphic.png),
the `android-signing` environment on GitHub (only `v*` tags may use it,
created 2026-12-14, no secrets yet).

Not done for you, and not yours either (a session can do each):

- The tag build is off: `# push: {tags: ['v*']}` in
  `.github/workflows/android-release.yml` ([signing.md](signing.md#4-turn-on-the-tag-build)).

## The rule you are racing (re-read 2026-12-14)

From [App testing requirements for new personal developer accounts](https://support.google.com/googleplay/android-developer/answer/14151465),
read 2026-12-14:

> Developers with personal accounts created after November 13, 2023, must run
> a closed test for their app with a minimum of 12 testers who have been
> opted in continuously for at least 14 days.

> At least 12 testers must be opted in to your closed test when you apply for
> production access, and they must have been opted in continuously for the
> preceding 14 days.

> If a tester opts out and opts back in later, the 14 days must be consecutive
> to count toward the minimum requirement of 12 continuous opted-in testers.

So start the closed test as early as possible, aim for about 20 testers, and
tell them not to leave.

## 1. Developer account (about 30 minutes, then Google's checks)

1. https://play.google.com/console/signup with your personal Google account
   (not the college one; Chrome opens that one by default).
2. Account type: **Personal**. Developer name shown on Play: `HatchZip` (or
   your name; it is public).
3. Pay US$25. Verify identity with your government ID.
4. Install **Google Play Console** on your Android phone and verify the
   device there when the console asks.
5. Contact email it asks for (public on the listing): `hello@hatchzip.dev`.

## 2. Upload key (10 minutes, on your Mac)

```sh
keytool -genkeypair -v -storetype PKCS12 \
  -keystore hatchzip-play-upload.p12 -alias upload \
  -keyalg RSA -keysize 4096 -validity 10000
```

Back the `.p12` and its password up offline, twice. Never in the repo. Then:

```sh
base64 -i hatchzip-play-upload.p12 | gh secret set ANDROID_UPLOAD_KEYSTORE_BASE64 --env android-signing --repo xevrion/hatchzip
gh secret set ANDROID_UPLOAD_KEYSTORE_PASSWORD --env android-signing --repo xevrion/hatchzip
gh secret set ANDROID_UPLOAD_KEY_PASSWORD --env android-signing --repo xevrion/hatchzip
gh secret set ANDROID_UPLOAD_KEY_ALIAS --env android-signing --repo xevrion/hatchzip --body upload
```

The two password prompts take the same password. The GitHub release key is
a separate key ([signing.md](signing.md#1-make-the-keys)) and never goes to CI.

## 3. Create the app

**Home**, **Create app**:

| Field | Value |
|---|---|
| App name | `HatchZip: Extract in Place` |
| Default language | English (United States) - en-US |
| App or game | App |
| Free or paid | Free |
| Declarations | Tick both |

If Home offers **Android developer verification**, register `dev.hatchzip.app`
there too (RELEASE.md, step 2).

## 4. App content (Policy and programs, App content)

| Item | Answer |
|---|---|
| Privacy policy | `https://hatchzip.dev/privacy.html` |
| Ads | No |
| App access | All functionality is available without any access restrictions |
| Content rating | Email `hello@hatchzip.dev`; category for utilities/tools ("All Other App Types"); No to every question (violence, sexuality, language, drugs, gambling, user interaction, location sharing, digital purchases, unrestricted internet) |
| Target audience | 13-15, 16-17, 18 and over. Appeals to children: No |
| Data safety | Collects or shares user data: **No** |
| Government apps | No |
| Financial features | None |
| Health | None |
| News | No |
| Foreground service | See below |

Foreground service (type `dataSync`), paste:

- Description:

  ```
  HatchZip extracts an archive the user picked into Download/HatchZip on the device. The extraction is started by the user tapping Extract, runs in a dataSync foreground service with a progress notification and a Pause action, and stops when the archive is fully extracted or the user pauses it. No network is used.
  ```

- Impact if deferred or interrupted:

  ```
  The extraction stops part way. Because the archive is shrunk as files come out, a stopped run leaves a half-extracted archive until the user opens the app and continues or restores it. Long extractions (several GB) take minutes, so the user would have to keep the app open with the screen on the whole time.
  ```

- Video: upload [graphics/fgs-demo.mp4](graphics/fgs-demo.mp4) to YouTube as
  **Unlisted** and paste its link.
- Use case: **Local processing: import or export** (or "other" if that does
  not fit the wording you see).

## 5. Store listing (Grow users, Store presence, Main store listing)

Paste each file as is:

| Field | File |
|---|---|
| App name | [listing/en-US/title.txt](listing/en-US/title.txt) |
| Short description | [listing/en-US/short_description.txt](listing/en-US/short_description.txt) |
| Full description | [listing/en-US/full_description.txt](listing/en-US/full_description.txt) |
| App icon | [graphics/icon-512.png](graphics/icon-512.png) |
| Feature graphic | [feature-graphic.png](feature-graphic.png) |
| Phone screenshots | Every file in [graphics/phone/](graphics/phone/), in name order |

**Store settings**: App, category **Tools**, email `hello@hatchzip.dev`,
website `https://hatchzip.dev`, phone empty.

Look at the preview once: the icon's corners are rounded by Play.

## 6. First build to Play

1. Tag the release (`vX.Y.Z`, no `-rc`) once the tag build is on (top of
   this file). Wait for its **android release** run and download the
   `android-play-bundle` artifact (`hatchzip-android.aab`).
2. **Test and release**, **Testing**, **Internal testing**, **Create new
   release**. Keep Google's app signing key (the default, don't click
   **Change key**). Upload the `.aab`, release notes from the GitHub
   release, roll out to yourself. Install from Play on your phone and
   extract one archive.
3. **Closed testing**, **Create track** (or the default "Closed testing -
   Alpha"), **Create new release**, **Add from library**, the same bundle,
   then **Send for review**.

## 7. Testers (start the day the closed test is published)

1. Make a Google Group: https://groups.google.com/my-groups, **Create
   group**, name `HatchZip testers`, email `hatchzip-testers`, **Who can
   join group**: Anyone can join, **Who can view members**: Group managers.
2. Closed testing, **Testers**, **Google Groups**: `hatchzip-testers@googlegroups.com`.
   Feedback URL or email: `hello@hatchzip.dev`. Save.
3. Once the release shows **Published**, copy the **opt-in link** from the
   same Testers tab ("The opt-in link displays only when an app status is
   'Published'").
4. Send the message below to: #117 on GitHub, @Xnick417x (OnePlus 15 and
   Samsung S25), friends with Android phones, an X post. Each tester is one
   Google account.
5. Keep a private list of who joined and when (not in the repo). Day 15 at
   the earliest with 12 or more still in: step 8.

Message to testers (paste as is, fill the two links):

```
HatchZip for Android is in a closed test on Google Play, and I need testers for 14 days.

1. Join the group: https://groups.google.com/g/hatchzip-testers
2. Open the opt-in link with the same Google account and tap "Become a tester": <opt-in link>
3. Install HatchZip from the Play Store link on that page.

Please stay opted in and keep the app installed for 14 days in a row. Google only counts testers who stay the whole time.

What to try: extract a big ZIP, 7z or tar.gz you have a copy of (HatchZip deletes the archive as it extracts), pause it, swipe the app away mid-run, open it again and Continue. Report anything odd at https://github.com/xevrion/hatchzip/issues or hello@hatchzip.dev.
```

## 8. Apply for production (day 15 or later)

**Dashboard**, **Apply for production**. Three parts: about your closed test,
about your app, about your production readiness. Answer from what testers
really reported and link the PRs that changed something. Google: "Review
usually takes seven days or less".

## 9. Production

Promote the tested release to **Production**, all countries, staged rollout
20%, then 100% after a few days with no crashes in Android vitals. Then tell
a session: Play link into the README, `site/android.html`, `llms.txt`,
sitemap, IndexNow, and the app signing fingerprints from **App integrity**
into the README.

## 10. HatchZip Pro (milestone 2, after the app is live)

The app side is in the `play` build (see [docs/android.md](../../docs/android.md),
"Two builds"). What Pro unlocks is `Pro.unlocks` in
`android/app/src/main/java/dev/hatchzip/app/Pro.kt`: themes today.

1. **Monetize**, **Payments profile**: set one up if the console asks; it is
   needed before the first in-app product.
2. Upload an AAB with Play Billing (any `play` build from this point) to
   **Internal testing**. Play offers in-app products only once a build with
   the `com.android.vending.BILLING` permission is uploaded.
3. **Monetize**, **Products**, **In-app products** (one-time products),
   **Create product**:
   - Product ID: `pro`, exactly (it can't be changed later, and the app asks
     for that id).
   - Name: `HatchZip Pro`.
   - Description: `Themes and the extras to come. One-time purchase, no subscription.`
   - Price: ₹149 for India, then US$2.99 for the US; check the prices Play
     fills in for the other countries.
   - Activate it.
4. **Setup**, **License testing**: add the testers' Google accounts, license
   response `RESPOND_NORMALLY`.
5. On a phone signed in as a tester, install from the internal track and try:
   buy with "Test card, always approves" (Pro unlocks); Restore purchase on a
   second phone; a slow test card approved and declined (the Pro screen says
   pending, then unlocks or not); a refund from **Order management** (Pro
   goes on the next start).
6. **App content**: content rating, answer Yes to digital purchases.
   Data safety stays "No data collected"; why is in
   [data-safety.md](data-safety.md#milestone-2-what-changes).
7. Decide whether Open with and Share stay free (they are today); see
   [listing.md](listing.md).
