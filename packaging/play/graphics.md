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

What exists: `assets/icon/png/hatchzip-512.png`, 512 x 512 RGBA, 3 KB,
rendered from `assets/icon/hatchzip.svg` by `assets/icon/build.py`. It meets
the size and format, but not the shape: the desktop icon fills the whole
canvas edge to edge with a transparent background around the lid, and the
lid's ends sit in the top corners. Play rounds the corners with a radius of
30% of 512 px (about 154 px), which would cut off the ends of the lid and the
bottom corners of the box, and the transparent parts would show Play's
background.

Made: [graphics/icon-512.png](graphics/icon-512.png), 512 x 512, 32-bit PNG
(RGBA, fully opaque), 2 KB, rendered by [make-icon.sh](make-icon.sh). A
full square with an opaque background and the launcher icon's drawing inset
so nothing falls in the rounded corners:

- Background `#fafafa`, the background of `site/img/og.png`, so the yellow
  lid and the dark box both stand out. (`#1a1a1a` would hide the box;
  `#f2b705` would hide the lid.)
- The 16 px drawing at 20x (320 px), centred, so it keeps the grid's whole
  pixel edges; it starts 96 px in from each side. The rounded corner's
  circle has its centre at (154, 154), about 82 px from (96, 96), so the
  drawing's corners stay inside the mask.
- Render it the way `packaging/msstore/make-assets.py` renders the Store
  logos: a small script in this folder that wraps the SVG on a filled
  square and calls `rsvg-convert`. Commit the PNG, so nothing in packaging
  needs librsvg.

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

- `#fafafa` background, the icon at 12x (so its edges stay on whole pixels),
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
- `ic_launcher_foreground.xml`: `assets/icon/hatchzip.svg` at 2.75 dp a grid
  unit, 44 dp square, centred on the 108 dp canvas. That is 11 px a unit at
  xxxhdpi, so the edges stay on whole pixels there, and the drawing's corners
  are 31 dp from the centre, inside the 66 dp circle every launcher mask
  keeps.
- `ic_launcher_monochrome.xml`: the same shape in one colour with the letters
  cut out, for themed icons on Android 13 and later.

minSdk is 30, so `anydpi-v26` covers every device and there are no PNG
mipmaps. The notification icon, `res/drawable/ic_stat_hatchzip.xml`, is
`assets/icon/hatchzip-24.svg` in white with the letters cut out.
