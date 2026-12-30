# Store graphics plan

What Play asks for, what the repo already has, and what still has to be
made. Google's sizes are quoted from
[Add preview assets to showcase your app](https://support.google.com/googleplay/android-developer/answer/9866151)
and the [Google Play icon design specifications](https://developer.android.com/distribute/google-play/resources/icon-design-specifications),
both read on 2026-12-11.

## Summary

| Asset | Required | Have | Status |
|---|---|---|---|
| App icon, 512 x 512 | Yes | [graphics/icon-512.png](graphics/icon-512.png) by [make-icon.sh](make-icon.sh) | Made 2026-12-14; check in the console preview |
| Feature graphic, 1024 x 500 | Yes | `feature-graphic.png` from `feature-graphic.svg` | Made; check in the console preview |
| Phone screenshots, 2 to 8 | Yes | [graphics/phone/](graphics/phone/), from the release build (real engine) | Made 2026-12-14; see [Phone screenshots](#phone-screenshots) |
| Tablet / Chromebook screenshots | No | None | Skip for milestone 1 |
| Launcher icon inside the app (adaptive) | For the app, not the listing | `android/app/src/main/res/mipmap-anydpi-v26/` | Made |

## App icon

Google's rules:

- "Final size: 512px x 512px"
- "Format: 32-bit PNG", "Color space: sRGB", "Max file size: 1024KB"
- "Shape: Full square -- Google Play dynamically handles masking. Radius
  will be equivalent to 30% of icon size."
- "Shadow: None -- Google Play dynamically handles shadows."
- "Don't use text or graphic elements to indicate ranking", or to promote
  deals, or to show a Play program.

[graphics/icon-512.png](graphics/icon-512.png) is a fully opaque 32-bit PNG.
[make-icon.sh](make-icon.sh) centres the master SVG on the launcher's
`#fafafa` background. Run it before regenerating the feature graphic.

Check the result in Play Console's listing preview, which shows the mask.

## Feature graphic

Google's rules: "JPEG or 24-bit PNG (no alpha)", "Dimensions: 1024px by
500px".

What exists: `site/img/og.png`, the site's social card, 1200 x 630 (ratio
1.90; Play's is 2.05). It cannot be cropped or scaled to fit: its content
fills the height, and it says "cargo install hatchzip" and "Windows, macOS and
Linux", which is wrong for the Android listing. No source file for it is in
the repo.

Made: [feature-graphic.png](feature-graphic.png), 1024 x 500, 24-bit PNG
without alpha, rendered from [feature-graphic.svg](feature-graphic.svg) by
[make-feature-graphic.sh](make-feature-graphic.sh) (`rsvg-convert` and
ImageMagick):

- `#fafafa` background, the Play icon,
  the word HatchZip, and one line under it: "Extract archives in place, on
  your phone."
- The text is set in the system's Helvetica or Arial; `og.png` has no source
  in the repo, so its font could not be matched exactly.
- Check the listing preview in Play Console before publishing.

## Phone screenshots

Google's rules:

- "Upload between 2 and 8 phone screenshots (PNG or JPEG, up to 8 MB each,
  with each side between 320 px and 3,840 px)."
- "Include 9:16 portrait screenshots, 16:9 landscape screenshots, or both".
- "JPEG or 24-bit PNG (no alpha)".
- The long side may be at most 2.3 times the short side.
- To be eligible for featuring (recommended): at least four screenshots of at
  least 1080 px; portrait minimum 1080 x 1920.

Made: **four portrait screenshots, 1080 x 1920, 24-bit PNG without alpha**,
in [graphics/phone/](graphics/phone/), taken on 2026-12-14 from the release
build (real engine, not FakeEngine) built from `main` 848f1761 plus the
`restoreWith` check fix (android release run 49264473377, the
throwaway-signed APK), on the `hz36` Android 16 emulator, headless:

1. `01-home.png`: the Home screen with "Pick an archive".
2. `02-check.png`: `02-many-files.zip` (12 MB, 1,500 files) picked through
   the system picker: "Fits", HatchZip needs 1.5 MB, another app would need
   14 MB.
3. `03-progress.png`: the same run at 17%, 258 of 1500 files.
4. `04-finished.png`: 1500 files, "The archive was removed".

The 1,500 extracted files were compared with the generator's SHA-256 list
(`~/Downloads/hatchzip-android-test/archives/SHA256SUMS-contents.txt`): all
identical.

How they were taken: screen set with `wm size 1080x1920` and `wm density
420`, status bar in demo mode (10:00, no notification icons), `adb exec-out
screencap -p`, then `magick <in> -background white -alpha remove -alpha off
-strip PNG24:<out>` and `oxipng -o 4 --nc` (`--nc` keeps them 24-bit). The
test archive is a copy; extracting it on the emulator deletes it.

[screenshots.sh](screenshots.sh) and the **play screenshots** workflow take
the same screens from the debug build, whose numbers come from FakeEngine;
use those only when a screen changes and no release build is at hand.

Optional fifth: the Check screen for an archive that does not fit ("Needs X
more"), which shows the point of the app. Not captured yet.

## Tablet and Chromebook

"For Chromebook and tablets, you can add a minimum of 4 screenshots",
"between 1,080 and 7,680px", 16:9 or 9:16. Not required. The app is
phone-first in milestone 1, so leave these out; add them if the app gets a
tablet layout.

## Launcher icon inside the app

Not a listing asset, but the same drawing, and the same `#fafafa`
background the Play icon above and the feature graphic use, so the three
match. The app's icon is an Android adaptive icon,
`android/app/src/main/res/mipmap-anydpi-v26/ic_launcher.xml` (and
`ic_launcher_round.xml`, the same layers), made of vector drawables in
`res/drawable/`:

- `ic_launcher_background.xml`: `#fafafa`.
- `ic_launcher_foreground.xml` uses the paths and gradients from
  `assets/icon/hatchzip.svg`, centred in the 66 dp safe circle.
- `ic_launcher_monochrome.xml`: the same shape in one colour with the letters
  cut out, for themed icons on Android 13 and later.

minSdk is 30, so `anydpi-v26` covers every device and there are no PNG
mipmaps. The notification icon, `res/drawable/ic_stat_hatchzip.xml`, is
the same silhouette in white with the letters cut out.
