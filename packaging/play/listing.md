# Google Play listing draft

Text to paste into Play Console, **Grow users**, **Store presence**, **Main
store listing**, for the HatchZip Android app (`dev.hatchzip.app`). It
describes milestone 1 as designed in [docs/android.md](../../docs/android.md).
Nothing is built yet: before the submission, check every line against the
test build and cut anything it does not do.

Limits, from [Play Console Help: store listing](https://support.google.com/googleplay/android-developer/answer/9859152)
(read 2026-12-11): app name 30 characters, short description 80, full
description 4,000. "Character limits apply to both full-width and half-width
characters." The counts below were made with `wc -m` on the text between the
fences.

Google's rules for these fields, from [Add preview assets to showcase your app](https://support.google.com/googleplay/android-developer/answer/9866151)
(read 2026-12-11): no "Best", "#1", "Top", "New", "Discount", "Sale" and
similar words, and no "emojis, emoticons" or "special characters" in the short
description. [9859152](https://support.google.com/googleplay/android-developer/answer/9859152)
lists "Repetitive or irrelevant keyword usage in your app name, short
description, or full description" as a reason for suspension.

## Default language

English (United States), `en-US`. Milestone 1 is English only.

## App name (26 of 30)

```
HatchZip: Extract in Place
```

## Short description (74 of 80)

```
Extract ZIP, 7z and tar archives in place, when there is no room for both.
```

## Full description (1,983 of 4,000)

```
Extract large archives on your phone without needing room for the archive and its files at the same time.

A 20 GB archive that unpacks to 24 GB normally needs 44 GB free, because the archive and everything extracted from it have to exist together. HatchZip needs a little over 24 GB. It extracts the archive from the end and cuts each finished part off the archive file as it goes, so the space the archive gives back is reused for the next files. When it finishes, only the extracted files are left.

How it works
- Pick an archive with the system file picker.
- HatchZip shows whether the files will fit before it changes anything.
- Tap Extract. The files go into Download/HatchZip, in a folder named after the archive.
- Pause at any time. If Android closes the app or the phone restarts, open HatchZip again and choose Continue to pick up where it stopped, or Restore to turn the half-extracted archive back into a normal archive with what is left in it.

What it reads
- ZIP, 7z and tar, including .tar.gz, .tar.bz2, .tar.xz and .tar.zst.

What this version does not do yet
- RAR, split archives and password-protected archives.
- Extracting to a folder other than Download/HatchZip, or to an SD card.
- Opening an archive from another app through Open with or Share.
- Extracting several archives at once.
- Languages other than English.

Permissions and privacy
- No storage permission and no All files access. HatchZip opens only the archive you pick, through Android's own file picker, and writes only to Download/HatchZip.
- No internet permission. The app cannot connect to any network, so nothing you extract leaves your phone.
- No ads, no accounts, no analytics.
- It asks to show a notification, so you can see progress and pause while the screen is off.

HatchZip is open source (MIT or Apache-2.0). The same app is free to download from GitHub at github.com/xevrion/hatchzip, and will be on F-Droid. The desktop app for Windows, macOS and Linux is at hatchzip.dev.
```

The 20 GB / 24 GB example follows the README's 180 GB / 200 GB one at a
phone's scale; the arithmetic is the same (archive plus output, against
output plus a little). Replace it with a measured run from the test build if
one is at hand.

Before pasting, check:

- [ ] The formats line against the test build. docs/android.md puts "ZIP, 7z
  and tar, plus the compressed tars the engine already extracts in place" in
  milestone 1; drop any compressed tar the build does not handle.
- [ ] "will be on F-Droid": change to "and on F-Droid" with the link once it
  is there, or cut it.
- [ ] The notification line: Android 13 and later ask for
  `POST_NOTIFICATIONS`. If the app ends up not asking, cut the line.
- [ ] Character count of the full description: run
  `awk 'index($0,"## Full description")==1{f=1;next} f&&/^```/{n++;next} f&&n==1' packaging/play/listing.md | wc -m`
  and keep it under 4,000.

## Milestone 2: what changes when Pro is added

Pro (a one-time purchase, about ₹149 / $2.99, decided 2026-12-11) unlocks
batch extraction, Open with and the share sheet, and themes. When it ships:

- Remove the matching lines from "What this version does not do yet", and add:

  ```
  HatchZip Pro, a one-time purchase in the app, adds extracting several archives in a row, Open with and Share from other apps, and themes. Everything else is free. There is no subscription.
  ```

- Keep the last paragraph saying the GitHub and F-Droid builds are free.
  Decide before M2 whether those builds include the Pro extras unlocked (as
  the Microsoft Store listing does: "nothing is held back from the free
  build") or leave them out. The sentence must match what they really do.
- The internet line changes if the billing library's `INTERNET` permission
  stays in the manifest. See [privacy-policy.md](privacy-policy.md#milestone-2-play-billing):
  the line must stay true word for word, or be rewritten.
- Play shows "In-app purchases" on the listing by itself once an in-app
  product is active; nothing to write for that.

## Category and contact details

- App or game: App.
- Category: Tools.
- Email: a public support address (decide which; it is shown on the listing).
- Website: https://hatchzip.dev
- Privacy policy: https://hatchzip.dev/privacy.html (to publish, from
  [privacy-policy.md](privacy-policy.md)).
