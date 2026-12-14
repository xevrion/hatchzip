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
file's contents as is. Lengths on 2026-12-12, counted without the final
newline:

| Field | File | Characters | Limit |
|---|---|---|---|
| App name | `title.txt` | 26 | 30 |
| Short description | `short_description.txt` | 74 | 80 |
| Full description | `full_description.txt` | 2,047 | 4,000 |

Count again after any change:

```sh
for f in packaging/play/listing/en-US/*.txt; do printf '%s %s\n' "$(tr -d '\n' < "$f" | wc -m)" "$f"; done
```

Changes from the first draft of this file:

- The 20 GB / 24 GB example is gone. It was arithmetic, not a measured run,
  and the repo's rule is that every number is measured. Put a measured run
  from the test build back in if one is at hand.
- "The same app is free to download from GitHub, and will be on F-Droid" is
  gone: neither exists yet. Add each back, with its link, once it does.

Before pasting, check against the build being uploaded:

- [ ] In-place extraction is on in that build (`IN_PLACE` in
  `crates/android/src/bridge.rs`). On 2026-12-12 it is `false`, and the
  build extracts with the archive kept. The whole description is about
  extracting in place, so it is wrong for any build with it off.
- [ ] The formats line. The picker (`MainActivity.kt`) asks for
  `application/zip`, `application/x-7z-compressed`, `application/x-tar` and
  `application/octet-stream`; pick a `.tar.gz`, `.tar.bz2`, `.tar.xz` and
  `.tar.zst` in the test build, and drop any it greys out or refuses.
- [ ] Continue, Restore and Pause each work in that build.
- [ ] The notification line: Android 13 and later ask for
  `POST_NOTIFICATIONS`, which the manifest has on 2026-12-12. If the app
  stops asking, cut the line.

## Milestone 2: what changes when Pro is added

Pro (a one-time purchase, about ₹149 / $2.99, decided 2026-12-11) unlocks
batch extraction, Open with and the share sheet, and themes. When it ships:

- Remove the matching lines from "What this version does not do yet", and add:

  ```
  HatchZip Pro, a one-time purchase in the app, adds extracting several archives in a row, Open with and Share from other apps, and themes. Everything else is free. There is no subscription.
  ```

- Once they exist, say in the last paragraph that the GitHub and F-Droid
  builds are free.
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
