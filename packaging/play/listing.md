# Google Play listing draft

Text to paste into Play Console, **Grow users**, **Store presence**, **Main
store listing**, for the HatchZip Android app (`dev.hatchzip.app`). It
describes milestone 1 as designed in [docs/android.md](../../docs/android.md).
Before the submission, check every line against the build being uploaded
and cut anything it does not do (the list under [The text](#the-text)).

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

## The text

The text itself is in [listing/en-US/](listing/en-US/), one file per Play
field, in the layout fastlane's `supply` and F-Droid read
(`title.txt`, `short_description.txt`, `full_description.txt`). Paste each
file's contents as is. Lengths on 2026-12-14, counted with newlines, without the final one:

| Field | File | Characters | Limit |
|---|---|---|---|
| App name | `title.txt` | 26 | 30 |
| Short description | `short_description.txt` | 74 | 80 |
| Full description | `full_description.txt` | 2,424 | 4,000 |

Count again after any change:

```sh
python3 -c "import glob; [print(len(open(f, encoding='utf-8').read().rstrip(chr(10))), f) for f in sorted(glob.glob('packaging/play/listing/en-US/*.txt'))]"
```

Changes from the first draft of this file:

- The 20 GB / 24 GB example is gone. It was arithmetic, not a measured run,
  and the repo's rule is that every number is measured. Put a measured run
  from the test build back in if one is at hand.
- "The same app is free to download from GitHub, and will be on F-Droid" is
  gone: neither exists yet. Add each back, with its link, once it does.

Checked against `main` on 2026-12-14 (after #654), from the code and the
release build on an Android 16 emulator:

- [x] In-place extraction is on: `IN_PLACE` in `crates/android/src/bridge.rs`
  is `true`.
- [x] Open with and Share: the manifest's `VIEW` and `SEND` filters and
  `Incoming.kt` (#405). Moved from "Not in this version" to "How it works".
- [x] Languages: `res/values-es`, `-hi`, `-ru`, `-sv`, `-tr` and `-zh-rCN`
  hold every translatable string (#395). "Languages other than English" was
  removed from "Not in this version" and a Languages section added.
- [x] Split archives (`.7z.001`, `.zip.001`, `.z01`): `Native.openSet` and the
  split folder screen ([docs/android.md](../../docs/android.md#split-archives)).
  Added to Formats.
- [x] An archive on an SD card is extracted with the archive kept
  ([docs/android.md](../../docs/android.md), `kept_for_other_volume` and
  primary storage only). Added to "Not in this version".
- [x] One run at a time: kept under "Not in this version".
- [x] The formats line: the picker and the `VIEW` filter take zip, 7z, tar
  and the gzip, bzip2, xz and zstd tar types (`Incoming.SUFFIXES`).
- [x] Notification line: the merged manifest has `POST_NOTIFICATIONS`.
- [x] Permissions line: the release APK's `aapt2 dump permissions` lists no
  storage and no network permission ([data-safety.md](data-safety.md) has the output).
- [x] Words Play forbids ("Best", "#1", "Top", "New", "Discount", "Sale"): none.
  No emoji, ASCII only.

Before each later upload, check the same lines against that build.

## Milestone 2: what changes when Pro is added

Pro (a one-time purchase, about ₹149 / $2.99, decided 2026-12-11) was
planned to unlock batch extraction, Open with and the share sheet, and
themes. What it unlocks in the app is the list in
`android/app/src/main/java/dev/hatchzip/app/Pro.kt` (`Pro.unlocks`): on
2026-12-14 that is themes only, and batch extraction is not built yet. Open
with and Share are in the free build since #405, and this listing says so;
moving them behind Pro later would take a feature away from people who have
it, so decide that before M2. The listing text below must match `Pro.unlocks`
when it ships:

- Remove the matching lines from "What this version does not do yet", and add:

  ```
  HatchZip Pro, a one-time purchase in the app, adds extracting several archives in a row, Open with and Share from other apps, and themes. Everything else is free. There is no subscription.
  ```

- Once they exist, say in the last paragraph that the GitHub and F-Droid
  builds are free.
  Decided 2026-12-11: those builds have everything Pro unlocks, with no
  billing code (the `free` Gradle flavor). The sentence must match.
- The internet line changes if the billing library's `INTERNET` permission
  stays in the manifest. See [privacy-policy.md](privacy-policy.md#milestone-2-play-billing):
  the line must stay true word for word, or be rewritten.
- Play shows "In-app purchases" on the listing by itself once an in-app
  product is active; nothing to write for that.

## Category and contact details

- App or game: App.
- Category: Tools.
- Email: `hello@hatchzip.dev` (routed by Cloudflare Email Routing, checked
  2026-12-14). It is shown on the listing.
- Website: https://hatchzip.dev
- Privacy policy: https://hatchzip.dev/privacy.html (`site/privacy.html`,
  from [privacy-policy.md](privacy-policy.md)).
