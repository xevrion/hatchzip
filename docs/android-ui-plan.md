# HatchZip for Android: UI and UX plan

Status: plan, not built yet. It redesigns the screens of milestone 1 ([android.md](android.md)) without changing what the app does: the engine, the journal, the grants, the service and the space rules stay as they are. Everything here is presentation, navigation and motion, plus two numbers the bridge already has and doesn't pass on.

## Why

The milestone 1 app works, but it reads like a debug tool. Tried on a phone, the reaction was that nothing explains itself and nothing looks like a normal Android app. The audit below, from the release APK on an API 36 emulator, agrees:

| Screen | What it shows today | Problem |
|---|---|---|
| Start | A title, one paragraph, a "Pick an archive" button, then empty space | Nothing shows what "in place" means. Three quarters of the screen is blank. "About" is a text link. |
| Check | Ten label/value lines: Size, Output (a raw `/storage/emulated/0/...` path), Space needed, Free, then "Fits" in blue text | The one number that sells the app (how much less space it needs than another extractor) is not shown. "Fits" looks like a link. "Back" duplicates system back. |
| Extracting | A 4 dp bar and four lines of text | The archive shrinking, the whole point, is one line: "12 MB freed". Running, paused, finished and failed are the same layout with a different word under it. |
| Finished | The running screen with "Finished" in blue and a "Done" button; the title still says "Extracting" | No "Open folder", no "the archive was deleted", no space-got-back figure. |
| Paused | One long sentence and "Done" | "Done" sounds like the run ended. |
| Error | "HatchZip can't do this with this archive." then the core's English message starting in lower case | Reads as a crash log. |
| Unfinished runs | A card with "34 MB of 34 MB out (99%)" and two buttons | No progress bar, no hint of which to choose. |
| Restore refused | A dialog of five sentences | Too long to read on a phone. |

What already works and stays: dynamic colour and dark theme, edge-to-edge, TalkBack headings and live regions, the notification, rotation, and every state and rule the view models hold.

Screenshots of every state are in the pull request that adds this file (see "Evidence" at the end).

## Information architecture

Four destinations, one task flow. No bottom navigation: the app does one thing.

```
 Start ------------------> Check ------------> Extracting -----> Done
  |  pick archive            |  Extract           |  (same screen,  |
  |  Open with / share  ---->|                    |   new state)    |
  |  Continue run  --------->|                    |                 |
  |                          |<-- back            |-- Pause --> Paused (Start lists it)
  |                                               |-- error --> Stopped
  +--> About --> Licence texts
```

The flow the screens tell, in order: **pick** the archive, **see** what will happen (how much space, where the files go), **extract** and watch the archive shrink, **see** where the files are and how much space came back.

- The Check and Extracting screens show the same archive "crate" at the top, which carries across the transition (shared element), so the person sees one object move through the flow.
- Back from Extracting goes to Start; the run keeps going in the service, and Start shows it as a live card.
- The in-screen "Back" buttons go. Every screen but Start gets a top app bar with a back arrow, and system back (with predictive back) does the same.

## Visual language

### Colour

- Dynamic colour (Android 12 and later) stays the default.
- Brand fallback, and the colours of the screenshot tests: a Material 3 scheme generated from the launcher icon's lid amber `#F2B705` as the seed, with the icon's `#1A1A1A` as the dark surface tone. Generated once with the Material theme builder, stored in `ui/Color.kt`, light and dark.
- Semantic roles: `primary` for actions and progress, `tertiary` for "space you get back", `error` for refusals and shortfalls. No hard-coded colours in screens.

### Type

The system font (Roboto, or the phone's own), so Hindi and Chinese render with the phone's fonts and the APK grows by nothing. The Material 3 type scale, with three uses:

- `displaySmall` for the one big number per screen (space needed, percent done, space got back), with tabular figures (`fontFeatureSettings = "tnum"`) so counting digits don't jitter.
- `headlineSmall` for the archive name.
- `bodyLarge`/`bodyMedium` for everything else.

### Shape and layout

- Medium (12 dp) corners on cards, large (28 dp) on the bottom action bar and sheets.
- 16 dp gutters, 24 dp between sections, content no wider than 600 dp (centred on tablets and in landscape).
- One primary action per screen, in a bottom bar that sits above the navigation bar, so the thumb always finds it in the same place.

### Icons

About ten Material Symbols (rounded, weight 400) copied as vector drawables into `res/drawable`, not the whole `material-icons-extended` artifact: `folder_zip`, `folder_open`, `unarchive`, `pause`, `play_arrow`, `check_circle`, `error`, `info`, `sd_storage`, `restore`, `arrow_back`, `drive_file_rename_outline`. Their licence (Apache-2.0) is added to the About list. Icons always sit next to text, or carry a `contentDescription` when alone.

### The shrinking archive

The visual the app is built around: two bars of the same scale, stacked.

```
  Archive   [##########################..........]  12 MB  -> shrinks
  Files     [##########..........................]   3 MB  -> grows
            |<------------- storage used ----------->|
```

- On Check it is static and explains the plan: the archive at full size, the files at zero, and a ghost bar showing what another extractor would need (archive plus files).
- On Extracting the archive bar shrinks as `bytesFreed` grows and the files bar grows with `bytesDone`, animated with a spring between engine ticks. The sum of the two never exceeds the peak shown on Check, which is the claim in one picture.
- On Done the archive bar collapses to nothing and the crate icon above it fades out, with "Archive deleted" under it.

## Screens

The mockups below are for a 411 dp wide phone in English. The bottom bar is the primary action.

### Start, empty

```
+------------------------------------------+
| HatchZip                          (i)    |  top app bar, (i) = About
|                                          |
|   [ crate ] ==>  [ files ]               |  explainer illustration:
|   12 GB          12 GB                   |  the crate empties into a
|                                          |  folder, the total stays flat
| Extract without the extra space          |  headlineSmall
| The archive shrinks while the files come |
| out, so you only need room for the files.|  bodyLarge
|                                          |
| zip, 7z, tar and compressed tar          |  supported formats, small
|                                          |
|                                          |
| +--------------------------------------+ |
| |  [folder_zip]  Pick an archive       | |  large filled button,
| +--------------------------------------+ |  bottom bar
+------------------------------------------+
```

- The illustration loops once on first show (about 2 s: the crate drains into the folder), then holds. It does not loop forever, and with animations off it is a still image.
- "Open with" and the share sheet land straight on Check, as today.

### Start, with unfinished runs

```
+------------------------------------------+
| HatchZip                          (i)    |
| Unfinished                               |  titleMedium, heading
| +--------------------------------------+ |
| | [crate] 02-many-files.zip   Paused   | |  status chip
| | [######..........] 54%, 821 of 1500  | |  progress bar + files
| | [ Continue ]        [ Restore ]      | |  filled + text button
| +--------------------------------------+ |
| | [crate] game.7z           Extracting | |  the live run, if any:
| | [##########......] 63%               | |  tap opens Extracting
| +--------------------------------------+ |
|                                          |
| +--------------------------------------+ |
| |  [folder_zip]  Pick an archive       | |
| +--------------------------------------+ |
+------------------------------------------+
```

- The illustration shrinks into a one-line header when runs are listed, so the runs come first.
- "Restore" gets a one-line explanation in a bottom sheet before it runs: "Puts the rest back into an archive. The files already out stay." The current dialogs ("can't be restored", forget) become bottom sheets with a short first line and the rest behind "More".

### Check, fits

```
+------------------------------------------+
| <-  Check                                |
| +--------------------------------------+ |
| | [crate] 02-many-files.zip            | |  shared element with
| |         ZIP, 12 MB, 1,500 files      | |  Extracting's header
| +--------------------------------------+ |
|                                          |
|  [check_circle] Fits                     |  verdict chip, primary
|  Needs 12 MB free. You have 9.2 GB.      |  displaySmall number
|                                          |
|  Archive  [#####################]        |  the two bars, static
|  Files    [.....................]        |
|  Another app would need 24 MB  (ghost)   |  from normal_needs
|                                          |
|  [folder] Saves to                       |  list item, tap = choose
|           Download > HatchZip >          |  another folder
|           02-many-files            [>]   |  path shown as breadcrumbs
|                                          |
|  [info] The archive is deleted as it     |  notes, one list item each
|         empties.                         |  with an icon
|                                          |
| +--------------------------------------+ |
| |  [unarchive]  Extract                | |  bottom bar
| +--------------------------------------+ |
+------------------------------------------+
```

- The path is shown as breadcrumbs from the storage root ("Download > HatchZip > 02-many-files"), with the full path as the content description and on long press.
- "Choose another folder" becomes the trailing action of the "Saves to" row; "Use Download/HatchZip" appears in the same row once another is chosen.
- Every note the screen shows today (solid block, kept whole, kept for another volume, shared read only, renamed names, grant lost, folder unwritable) becomes a list item with an icon and one sentence, the existing strings reused.

### Check, does not fit

```
|  [error] Needs 18 MB more                |  verdict chip, error
|  Needs 34 MB free. You have 15 MB.       |
|  Archive  [#####################]        |
|  Files    [.....................]        |
|  Free     [#########|..........]  short  |  free space marker on the
|                                          |  same scale, gap in error
|  [info] One large block in this archive  |
|         can only be freed once it is     |
|         fully out.                       |
| +--------------------------------------+ |
| |  Free up space            (disabled  | |  opens Android's storage
| |  Extract)                            | |  settings, Extract disabled
| +--------------------------------------+ |
```

"Free up space" opens `Settings.ACTION_INTERNAL_STORAGE_SETTINGS`, which needs no permission. On return the plan is checked again.

### Check, refused

```
| <-  Check                                |
| [crate] 08-has-links.zip                 |
|                                          |
|  [error] Can't extract this archive      |  headlineSmall
|  Android's shared storage can't hold     |  the translated reason,
|  links, and this archive has 1.          |  first
|  Nothing was changed.                    |  reassurance, own line
|                                          |
|  Details                          [v]    |  the core's English text,
|                                          |  collapsed
| +--------------------------------------+ |
| |  Pick another archive                | |
| +--------------------------------------+ |
```

The password prompt keeps its behaviour (a `remember`, never saved) and moves into the same layout: crate header, a lock icon, the field, and "Unlock" in the bottom bar.

### Extracting

```
+------------------------------------------+
| <-  Extracting                           |  back = Start, run goes on
| +--------------------------------------+ |
| | [crate] 02-many-files.zip            | |  shared element
| +--------------------------------------+ |
|                                          |
|            54%                           |  displaySmall, tabular
|  [~~~~~~~~~~~~~~~~~..............]       |  wavy progress (M3)
|  821 of 1,500 files . 2.1 MB/s . 3 s left|  speed and time from the
|                                          |  last 5 s of ticks
|  Archive  [###########.........]  5.5 MB |  shrinking
|  Files    [##########..........]  6.7 MB |  growing
|  4.3 MB freed so far                     |  tertiary
|                                          |
|  Saves to Download > HatchZip > 02-...   |
| +--------------------------------------+ |
| |  [pause]  Pause                      | |  tonal button
| +--------------------------------------+ |
+------------------------------------------+
```

- Progress, bars and counts animate with springs between engine updates, so the screen moves smoothly even when the engine reports in batches.
- TalkBack hears the percent every 10%, not every tick (a throttled live region), and the visual counters are hidden from it in favour of one merged description.

### Paused

The same screen, the wave goes flat, the header shows a "Paused" chip, and the bottom bar shows **Continue** (filled) and **Leave for later** (text). The uninstall warning moves into an info row: "Keep HatchZip installed until this finishes. Uninstalling it loses the record of this extraction."

### Done

```
+------------------------------------------+
| <-  Done                                 |
|                                          |
|              (check)                     |  check mark draws in,
|                                          |  one haptic tick
|   02-many-files is out                   |  headlineSmall
|   1,500 files, 12 MB                     |
|                                          |
|   You got 12 MB back                     |  count-up, tertiary
|   The archive was deleted as it emptied. |
|                                          |
| +--------------------------------------+ |
| |  [folder_open]  Open folder          | |  filled
| +--------------------------------------+ |
|    Extract another                       |  text button
+------------------------------------------+
```

- "Open folder" sends `ACTION_VIEW` on the output's document URI (`com.android.externalstorage.documents`, type `vnd.android.document/directory`), which opens the Files app in that folder on the API 36 emulator (sent from `adb`; to be checked from the app and on both phones). Where nothing handles it, the button copies the path and says so in a snackbar.
- A run that kept the archive (shared read only, another volume) says "The archive was kept" and shows no space-got-back figure.
- The `archiveLeft` and split-set cases keep their current messages, in the info row style.

### Stopped (error)

```
|  [error] Stopped                         |
|  HatchZip can't write to the output      |  the translated message
|  folder.                                 |
|  What is already out is kept. Continue   |
|  or restore it from the start screen.    |
|  Details                          [v]    |  the core's English text,
| +--------------------------------------+ |  collapsed
| |  Back to start                       | |
| +--------------------------------------+ |
```

## Motion

All durations and curves come from the Material 3 motion scheme (`MaterialTheme.motionScheme`, standard springs), not hand-picked numbers. With "Remove animations" on (animator scale 0) every transition becomes a cut and the illustration a still image.

| Moment | Motion |
|---|---|
| Start to Check, Check to Extracting | Shared axis forward (slide and fade, 30 dp), the crate header as a shared element (`SharedTransitionLayout`, `sharedBounds`) |
| Unfinished card to Check (Continue), live card to Extracting | Container transform: the card grows into the screen |
| Back, and predictive back | The top screen follows the finger (scale to 90%, edge corner radius), the screen below shows through; release completes or cancels |
| Verdict on Check | The chip fades and scales in once the plan arrives; the bars grow from zero |
| Progress | Spring-animated fraction and bar widths; wavy indicator while running, flat when paused |
| Numbers | Changing digits roll (`AnimatedContent` per digit) |
| Done | The crate fades and shrinks to nothing, the check mark draws in, "You got X back" counts up over 600 ms, one `CONFIRM` haptic |
| Notes and errors appearing | Expand vertically with fade, never a jump |

Navigation stays the app's own back stack (`Navigation` in `MainActivity.kt`), which already owns each screen's view models and survives rotation. It is rendered through `AnimatedContent` driven by a `SeekableTransitionState`, with `PredictiveBackHandler` feeding the gesture's progress into it, inside one `SharedTransitionLayout`. Navigation 3 would give the same, but moving the stack and its view model scoping to it is a larger change than the redesign needs.

## States

| State | Where | Design |
|---|---|---|
| Loading a plan | Check | Crate header and skeleton bars (shimmer off with animations off), not a lone spinner |
| Opening a picked archive | Start | The pick button shows a progress indicator and is disabled |
| No archive app result (picker cancelled) | Start | Nothing; no snackbar |
| Empty Start | Start | Illustration and explainer, above |
| Unfinished runs | Start | Cards with progress, above |
| Fits / doesn't fit / refused / password | Check | Above |
| Running / paused / done / stopped | Extracting | Above |
| Resume after the process died | Start, then Check | The run's card says "Stopped when Android closed the app" when it was not paused by the person; Continue goes to Check as today |
| Grant lost, folder unwritable | Check | Error list items in the "Saves to" section, existing strings |

## Edge to edge, large screens, orientation

- Edge to edge stays on. Top app bars take the status bar inset; the bottom action bar takes the navigation bar inset; lists pad by both.
- Width 600 dp and up (tablets, foldables open, landscape phones): Check and Extracting become two panes, the crate and bars on the start side and the details and action on the end side. Start centres its content at 600 dp.
- Rotation keeps state, as now.

## Accessibility and languages

- Every interactive element is at least 48 dp. Text contrast is at least 4.5:1 in both brand schemes, checked when the scheme is generated; dynamic schemes are Material's own.
- TalkBack: the headings and live regions that exist today stay. The bars and illustration are one merged node each with a sentence ("Archive 5.5 MB of 12 MB left, files 6.7 MB out"). Decorative icons have no description.
- Font scale 200%: bottom bars and chips wrap, nothing truncates; a screenshot test at 2.0 covers it.
- RTL: layouts use start/end only; the bars fill from the start edge; the breadcrumb separator mirrors. No shipped language is RTL today (the app ships English, Spanish, Hindi, Russian, Swedish, Turkish and Simplified Chinese), so RTL is covered by screenshot tests with `LayoutDirection.Rtl` rather than a language.
- Every new string goes into `values/strings.xml` and all six translations in the same pull request, drafted from each catalog's existing terms and flagged for a native speaker's check in the pull request. `StringsTest` keeps passing.

## Findings from the release build

The QA pass on the release build found six things the screens must handle. The functional fixes (folder permissions on FUSE, the space plan, the grant message, the single-block hint) are QA's; the states below are how the screens show them.

### Removed or kept, said every time

Neither Check nor Done says what happens to the archive. Both get one row that always says it:

| Case | Check | Done |
|---|---|---|
| In place | "The archive is removed as it empties, so its space comes back." | "The archive was removed, 12 MB back." |
| Kept (shared read only, another volume, can't shrink as it goes) | "The archive is kept as it is." plus the reason | "The archive was kept." |

The crate on Check is drawn whole with a small lock badge when the archive is kept, so the kept case looks different before anyone reads it.

### An archive that can't shrink as it goes

A `.tar.xz` of one xz block or a `.tar.zst` of one frame can't free anything until it ends, so it is kept, and today that shows only as "0 B freed". Check gets a kept state for it: the verdict still says whether it fits, the "HatchZip needs" bar equals "another app would need" (the ghost bar merges into it), and an info row gives the reason in one sentence with the message QA adds. Extracting shows the archive bar staying full instead of shrinking, and Done says "The archive was kept."

### Notifications

One notification per state, on the same id, so a new one replaces the old instead of piling up in a group:

| State | Notification | Actions |
|---|---|---|
| Running | Ongoing, determinate progress, the archive's name, percent and files | Pause |
| Paused | Not ongoing, the progress where it stopped | Resume (opens Check for that run) |
| Finished | "12 MB back", the folder name | Open folder |
| Stopped | The translated first line of the error | Open HatchZip |

- The running notification is posted the moment the service starts (`startForeground` before the first engine poll), with `setForegroundServiceBehavior(FOREGROUND_SERVICE_IMMEDIATE)`, so it doesn't wait about 10 s and its Pause is never folded into a group.
- Finished and stopped replace the run's own notification; a new run cancels any finished or paused one from earlier runs.
- The boot-time "paused" notification is cancelled when that run is continued, restored or forgotten, and on startup when its run no longer exists.

### Pick the archive again

After a reboot soon after picking, the grant can be gone, and Continue shows a raw "Permission Denial" snackbar. The run card gets a state of its own instead: an error-tinted card with "HatchZip lost access to this archive" (QA's message), a primary **Pick it again** button that opens the picker in the archive's folder, and Restore left as it is. A pick of any other document is refused with the reason.

### A refusal with a next step

The Readme/README case clash (and any refused name) gets the refused layout with a next step under the reason: the clashing names listed (first five), then "Extract it on a computer, or choose a folder on storage that keeps upper and lower case apart" with **Choose another folder** as the bottom action when the app can offer one, else **Pick another archive**.

### Totals after Continue

Done after a continued run counts only that session's files and space. Done shows the run's totals: files as "1,804 files" from `filesTotal`, and the space back from the archive's size where the run's whole size is known. Until the engine reports whole-run figures, Done leaves out the files-so-far count rather than show a wrong one.

## Tests

- `ScreenshotTest` (Paparazzi) grows from 6 to about 20 goldens: each screen state above, in light and dark, plus RTL and font scale 2.0 for Check and Extracting. Goldens are re-recorded deliberately in the pull request that changes a screen, and the diff images are attached to it.
- The emulator tests (`WalkTest`, `CheckTest`, `LaunchTest`, `AboutTest`, `TalkBackTest`) find elements by text. Texts they use ("Pick an archive", "Extract", "Fits", "Finished", "Done", "Into ...", the `/storage/` path) either stay or the test moves to the new text in the same pull request. "Back" buttons go, so those steps use system back.
- Each pull request is also driven on an emulator with the release APK, and its pull request lists the screenshots taken.

## What the bridge has to add

The redesign needs two numbers the core already computes and the bridge drops: `SpacePlan::normal_needs` (what another extractor would need, for the ghost bar) and `free_after`. Both go into the plan JSON in `crates/android` and `SpacePlan` in `Engine.kt`. The Extracting screen also needs the archive's size, which `StartedRun` gains from `OpenedArchive`. Nothing else in the engine changes.

## Pull requests

Each one small, with its goldens and emulator screenshots, in this order:

1. **feat(android): brand colours, type scale and icons**: `Color.kt`, `Type.kt`, the theme, the vector icons and their licence entry. Screens change only in colour. Goldens re-recorded.
2. **feat(android): animated navigation with predictive back**: the back stack rendered through `AnimatedContent` and `SharedTransitionLayout`, `PredictiveBackHandler`, top app bars with a back arrow, the in-screen Back buttons removed, tests moved to system back.
3. **feat(android): pass the normal-extractor figure to the app**: `normal_needs` and `free_after` through the bridge, `SpacePlan` fields, unit tests on both sides.
4. **feat(android): redesign the Start screen**: the explainer illustration, the pick button in a bottom bar, run cards with progress and status, bottom sheets for restore and forget.
5. **feat(android): redesign the Check screen**: crate header, verdict, the space bars, the "Saves to" row, notes as list items, refused and password layouts, "Free up space".
6. **feat(android): show the archive shrinking while it extracts**: the Extracting screen, wavy progress, speed and time left, the two animated bars, throttled TalkBack announcements.
7. **feat(android): done, paused and stopped states**: the success animation, "Open folder", space got back, the removed or kept row, run totals after Continue, the paused and stopped layouts, error details collapsed.
8. **feat(android): one notification per run state**: running with Pause posted at once, paused with Resume, finished with Open folder, stale ones cancelled (`ExtractionService`, `BootReceiver`; coordinated with QA, who may touch the same files).
9. **feat(android): pick the archive again, and refusals with a next step**: the lost-grant run card and the refused layouts, once QA's messages are in.
10. **feat(android): two panes on wide screens, RTL and font-scale tests**: the 600 dp layouts and the extra goldens.

Pull requests 1 and 3 are independent of the rest; 2 lands before 4 to 7, which can then go in any order.

## Out of scope

- New features: a history of finished extractions, settings, extracting several archives at once.
- Arabic or any other new language. Adding one is a separate decision; this plan only keeps RTL working.

## Evidence

The audit was driven on an emulator (Pixel 6 profile, API 36, `google_apis` arm64 image) with the release test APK and the phone test archives. Resume after killing the process mid-run was checked: `02-many-files.zip` killed during extraction, continued from Start, finished with all 1,500 files byte-identical to the manifest's hashes.
