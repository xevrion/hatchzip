# Store graphics plan

What Play asks for, what the repo already has, and what still has to be
made. Google's sizes are quoted from
[Add preview assets to showcase your app](https://support.google.com/googleplay/android-developer/answer/9866151)
and the [Google Play icon design specifications](https://developer.android.com/distribute/google-play/resources/icon-design-specifications),
both read on 2026-12-11.

## Summary

| Asset | Required | Have | Status |
|---|---|---|---|
| App icon, 512 x 512 | Yes | `assets/icon/png/hatchzip-512.png` | Needs a full-square variant |
| Feature graphic, 1024 x 500 | Yes | `feature-graphic.png` from `feature-graphic.svg` | Made; check in the console preview |
| Phone screenshots, 2 to 8 | Yes | `screenshots.sh`, run by the play screenshots workflow | Captured as an artifact, not committed |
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

To make: `packaging/play/icon-512.png`, a full square with an opaque
background and the existing drawing inset so nothing falls in the rounded
corners. Proposed, to decide on sight:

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

Plan: **four portrait screenshots, 1080 x 1920, PNG**, from the test build on
an emulator set to a 1080 x 1920 screen (a phone's own 20:9 screen would not
be 9:16):

1. **Start**: "Pick an archive", with a paused run listed under Continue and
   Restore.
2. **Check**: a fitting archive, the space plan and "Fits".
3. **Progress**: progress bar, file count and bytes freed.
4. **Done**: the finished run with "Open folder".

Optional fifth: the Check screen for an archive that does not fit ("Needs X
more"), which shows the point of the app. Not captured yet.

How it is done: [screenshots.sh](screenshots.sh), which the **play
screenshots** workflow (`.github/workflows/play-screenshots.yml`) runs on an
Android 16 emulator, on demand (workflow_dispatch) only.

- It sets the screen to 1080 x 1920 at 420 dpi and puts the status bar in
  demo mode (10:00, full battery, no notification icons).
- It stages `photos-2024.zip` (1,200 MiB of zeros) in
  `Download/hatchzip-verify` and runs the instrumented `WalkTest` on it,
  which picks it through the real system picker and takes the Start, Check
  and finished screens. The script catches the Progress screen itself, a few
  seconds into the run.
- The debug build runs FakeEngine, so the Progress numbers are the fake's,
  not a measurement. The Start screen shows no paused run.
- It removes the alpha channel and checks each file is 1080 x 1920. The
  workflow uploads them as the `play-screenshots` artifact, named
  `phoneScreenshots/01-start-en-light.png` and so on, with the feature
  graphic. They are not committed.
- Captions or frames around the screenshots: none. Plain screens, like the
  Microsoft Store set.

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
