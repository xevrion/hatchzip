# Play Console: App content answers

Answers for the **Policy and programs**, **App content** page of Play Console
for `dev.hatchzip.app`, milestone 1. Every Google quote below was read on
2026-12-11 at the URL given; none of the pages showed a "last updated" date.
Re-read the pages before submitting, since Google changes them without
notice.

The answers rest on what milestone 1 does (see [docs/android.md](../../docs/android.md)):
it opens only the archive the person picks through the system picker, writes
only to `Download/HatchZip/` or a folder the person chooses in the system
folder picker, keeps its journal in app-private storage, and its
manifest has no `INTERNET` permission (the planned `android.yml` fails the
build if it ever appears). Check the merged manifest of the release build
before answering: `aapt2 dump permissions` on the APK, or the
`processReleaseMainManifest` output. If anything beyond
`FOREGROUND_SERVICE`, `FOREGROUND_SERVICE_DATA_SYNC`, `POST_NOTIFICATIONS`,
`WAKE_LOCK`, `RECEIVE_BOOT_COMPLETED` (the notification after a restart,
`BootReceiver.kt`) and the app's own
`dev.hatchzip.app.DYNAMIC_RECEIVER_NOT_EXPORTED_PERMISSION` shows up, these
answers are wrong and must be redone.

`aapt2 dump permissions` on the release APK built from `main` (848f1761 plus
the `restoreWith` check fix, android release run 49264473377), 2026-12-14:

```
package: dev.hatchzip.app
uses-permission: name='android.permission.FOREGROUND_SERVICE'
uses-permission: name='android.permission.FOREGROUND_SERVICE_DATA_SYNC'
uses-permission: name='android.permission.POST_NOTIFICATIONS'
uses-permission: name='android.permission.WAKE_LOCK'
uses-permission: name='android.permission.RECEIVE_BOOT_COMPLETED'
permission: dev.hatchzip.app.DYNAMIC_RECEIVER_NOT_EXPORTED_PERMISSION
uses-permission: name='dev.hatchzip.app.DYNAMIC_RECEIVER_NOT_EXPORTED_PERMISSION'
```

The AAB's manifest (`bundletool dump manifest`) lists the same six. No
`INTERNET`, `ACCESS_NETWORK_STATE` or storage permission.

## Data safety

Source: [Provide information for Google Play's Data safety section](https://support.google.com/googleplay/android-developer/answer/10787469).

What counts as collection:

> "Collect" means transmitting data from your app off a user's device.

> User data accessed by your app that is only processed locally on the user's
> device [...] does **not** need to be disclosed

HatchZip reads the picked archive and writes files on the phone. With no
network permission nothing can leave the device, so there is nothing to
collect or share in Google's sense.

The form, question by question:

| Question | Answer |
|---|---|
| Does your app collect or share any of the required user data types? | **No** |
| Is all of the user data collected by your app encrypted in transit? | Not asked after No. |
| Do you provide a way for users to request that their data is deleted? | Not asked after No. |

From the same page: "If your app collects or shares any of the required user
data types, select **Yes**. If not, select **No**." The encryption and
deletion questions are under the step that applies "If you selected Yes".

The form is still required, with a privacy policy:

> Even developers with apps that do not collect any user data must complete
> this form and provide a link to their privacy policy.

The store listing then shows "No data collected" and "No data shared with
third parties" (Play generates that summary from the No answer; check the
preview in the console).

Third-party code counts as the app's own: the page says the form covers "data
collected and handled through any third-party libraries or SDKs used in their
apps." Milestone 1 has none that touch the network. That changes in milestone
2; see [below](#milestone-2-what-changes).

## Privacy policy

Source: [Prepare your app for review](https://support.google.com/googleplay/android-developer/answer/9859455).

> You must link to a privacy policy on your store listing and within your app,
> even if your app doesn't access personal or sensitive user data or target
> children.

The policy must be "hosted on an active, publicly accessible URL" and
"displayed on a standard, non-editable webpage (not a PDF or downloadable
file)". Text: [privacy-policy.md](privacy-policy.md), to publish at
`https://hatchzip.dev/privacy.html`. "Within your app" means the About screen
needs a link to it too: the "Privacy policy" button at the bottom of About
opens the URL with `ACTION_VIEW`, which needs no permission in the app
(added 2026-12-14, #659).

Answer: **App content**, **Privacy policy**, **Start declaration**, URL
`https://hatchzip.dev/privacy.html`.

## Ads

Same page (9859455): "You must declare whether your app contains ads."

Answer: **No**. HatchZip has no ads and no ad SDK in any build.

## App access

Answer: **All functionality is available without any access restrictions.**
No account, login or code is needed.

## Content rating

Source: [Content ratings](https://support.google.com/googleplay/android-developer/answer/9898843)
and [Content rating questionnaire](https://support.google.com/googleplay/android-developer/answer/9859655).

> All apps must have a content rating from the IARC to be on Google Play.

> If you make changes to your app content or features that affect the
> responses to the rating questionnaire, you must submit a new content rating
> questionnaire in the Play Console.

Steps from 9859655: enter an email address ("Your email address will be used
for correspondence with" the IARC), "Select a category and click **Next**",
"Complete the questionnaire."

Google's pages do not list the categories or the questions, so the names
below are what to look for in the console, not quotes. Match them to the
wording shown there.

- **Category**: the one for utilities and tools ("All Other App Types" or
  its current name). Not a game, not social or communication, not reference,
  news or education.
- **Violence, fear, sexuality, nudity, profanity or crude humour, drugs,
  alcohol, tobacco, gambling**: No to every one. The app shows only its own
  screens and the names of files inside the archive the person picked.
- **Users can interact or exchange content with other users**: No.
- **Shares the user's current location with others**: No.
- **Allows users to buy digital goods**: **No** in milestone 1. **Yes** once
  Pro is sold in milestone 2, and the questionnaire is submitted again then,
  as 9898843 requires.
- **Unrestricted internet access** (a web browser or search engine): No. The
  app has no network access.

Expected result: the lowest age rating in each region (for example "Everyone"
under ESRB, "PEGI 3"). Note the actual ratings here once assigned.

## Target audience and content

Source: [Target audience and content](https://support.google.com/googleplay/android-developer/answer/9867159).

Age groups offered: "Age 5 and under", "Ages 6-8", "Ages 9-12", "Ages 13-15",
"Ages 16-17", "Ages 18 and over". Choosing any group that includes children
means the app "must comply with Google Play's Families Policy Requirements."

Answer:

- **Target age groups**: Ages 13-15, Ages 16-17, Ages 18 and over. No group
  under 13: the app is a file tool, not made for children, and leaving them
  out keeps the Families policy from applying.
- **Could the app unintentionally appeal to children?** No. No characters,
  no games, no child-oriented art.

The page also notes: "if your app targets any users who are under the age of
21, you must consider if they would be considered children under their local
laws." HatchZip collects nothing, so no age-dependent handling applies. If
Yash prefers to avoid the question, "Ages 18 and over" alone is also a
truthful choice for a tool like this.

Prerequisites from the same page: the ads declaration, app access
instructions and the privacy policy must already be done.

## Foreground service declaration

Source: [Play Console Help: foreground service types](https://support.google.com/googleplay/android-developer/answer/13392821).

The app's `ExtractionService` is a foreground service of type `dataSync`
(docs/android.md). Play asks, for each type:

1. "Provide a description of the app functionality that is using each
   foreground service type."
2. The user impact if the task is deferred or interrupted.
3. "Include a link to a video demonstrating each foreground service feature."
4. "Choose your specific use case for each foreground service type."

Draft answers:

1. Description:

   ```
   HatchZip extracts an archive the user picked into Download/HatchZip on the device. The extraction is started by the user tapping Extract, runs in a dataSync foreground service with a progress notification and a Pause action, and stops when the archive is fully extracted or the user pauses it. No network is used.
   ```

2. Impact if deferred or interrupted:

   ```
   The extraction stops part way. Because the archive is shrunk as files come out, a stopped run leaves a half-extracted archive until the user opens the app and continues or restores it. Long extractions (several GB) take minutes, so the user would have to keep the app open with the screen on the whole time.
   ```

3. Video: [graphics/fgs-demo.mp4](graphics/fgs-demo.mp4), 46 s, 540 x 960,
   1.9 MB, recorded with `adb shell screenrecord` on an Android 16 emulator
   from the release build (real engine) on 2026-12-14: the Check screen,
   the tap on Extract, the progress screen, the notification shade with the
   run's progress notification, and the run finishing. Upload it to YouTube
   as unlisted and paste the link. It does not show Pause (the 12 MB test
   archive finishes in about 10 seconds); record a longer run on a phone if
   review asks for it. Google's rule for the local
   processing cases: "The video must show direct user initiated action, not
   automatic background tasks."
4. Use case: **Local processing: import or export** if the console's wording
   ("Show the user manually triggering an import or export of files locally")
   is judged to fit; otherwise **Local processing: other**. Extraction writes
   files out of an archive the user chose, on the device, started by a tap.

If Play rejects `dataSync` for local extraction, the fallback is the
`shortService` or `specialUse` type. That is a manifest change to make before
submitting, so decide it with the test build, not at review time.

## Other declarations on App content

- **Government apps**: No.
- **Financial features**: None.
- **Health**: None.
- **News app**: No.
- **COVID-19 contact tracing and status apps**: No (if the console still
  asks).
- **Data safety**: as above.

## Milestone 2: what changes

HatchZip Pro adds the Play Billing Library (9.2.1) to the `play` build only
(`android/app/build.gradle.kts`; the `free` build for GitHub and F-Droid has
no billing code). Checked on the built APKs on 2026-12-14.

**Permissions.** Billing's own manifest asks for `com.android.vending.BILLING`
only. Its `datatransport` dependencies (`transport-backend-cct`,
`transport-runtime` 3.1.8) declare `INTERNET` and `ACCESS_NETWORK_STATE`;
`android/app/src/play/AndroidManifest.xml` removes both with
`tools:node="remove"`. `aapt2 dump permissions` on the Play release APK:

```
uses-permission: name='android.permission.FOREGROUND_SERVICE'
uses-permission: name='android.permission.FOREGROUND_SERVICE_DATA_SYNC'
uses-permission: name='android.permission.POST_NOTIFICATIONS'
uses-permission: name='android.permission.WAKE_LOCK'
uses-permission: name='android.permission.RECEIVE_BOOT_COMPLETED'
uses-permission: name='com.android.vending.BILLING'
uses-permission: name='dev.hatchzip.app.DYNAMIC_RECEIVER_NOT_EXPORTED_PERMISSION'
```

The free APK has the same list without `com.android.vending.BILLING`.
`ci/check-permissions.sh --play` fails the build if `INTERNET` or
`ACCESS_NETWORK_STATE` comes back, or if the Play build loses `BILLING`.

**What runs without them.** Billing binds to the Play Store app
(`com.android.vending.billing.InAppBillingService.BIND`) over Binder; the
purchase sheet, payment and purchase records are the Play Store's, which has
its own network access. The library's only use of `datatransport`, read from
`billing-9.2.1.aar` (class `BillingLogger`), is its own usage logging: proto
events under the log source `PLAY_BILLING_LIBRARY` sent through the CCT
backend. Without the permissions those events go nowhere:

- `transport-runtime` schedules its upload job with a network constraint,
  which Android 14 and later refuse from an app without
  `ACCESS_NETWORK_STATE`. Its `DefaultScheduler` catches the exception and
  logs a warning; seen on the API 36 emulator:
  `W TransportRuntime: Error scheduling event ConnectivityService: Neither user 10221 nor current process has android.permission.ACCESS_NETWORK_STATE.`
- Without `INTERNET` an upload could not connect anyway.

Nothing crashed in that run, and the app's own unit and instrumented tests
pass on the Play build. **Not yet verified: a real purchase on a phone with
the Play Store and a licence tester account.** The emulator image
(`google_apis`) has no working Play Store; billing answered
`SERVICE_DISCONNECTED` there and the Pro screen said so.

**Data safety answers with Pro.** Google's guidance on the form
([answer 10787469](https://support.google.com/googleplay/android-developer/answer/10787469),
read 2026-12-14), on payment services:

> If your app uses a payment service such as PayPal, Google Pay, Google
> Play's billing system, or similar services to complete payment
> transactions, you don't need to declare collection of the data that the
> payment service collects in connection with its processing of financial
> transactions, such as a credit card number, if the following conditions
> are met: Your app never accesses this information; and The payment service
> collects this information directly from the user, and collection is
> governed by that service's terms.

> You should also consider whether your app collects other financial
> information, like purchase history [...]

- Payment details: Google Play collects them; the app never sees them.
  Nothing to declare under that rule.
- Purchase history: Google Play keeps the purchase record. The app asks the
  Play Store app whether `pro` was bought (`queryPurchasesAsync`) and keeps
  one flag on the phone (`owned`, in app-private preferences, never backed
  up: `allowBackup="false"`) so Pro works offline. Nothing leaves the phone
  from the app, so by Google's definition ("transmitting data from your app
  off a user's device") HatchZip collects nothing. The answer stays **No**.
- [ ] **Yash**: confirm that reading before submitting; the form's
  "Purchase history" type is the one to leave unticked.
- [ ] Content rating: answer Yes to digital purchases and resubmit.
