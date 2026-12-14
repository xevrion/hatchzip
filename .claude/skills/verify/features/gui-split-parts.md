# Pick the parts of a split archive from another drive in the app

The desktop app opens the first part of a split archive (`.7z.001`, `.zip.001`, a native split ZIP's `.z01`, or a RAR volume set) whose later parts are not next to it. For each part it cannot find next to the first part or next to a part already picked, it opens a file dialog titled "Select part <name>". The picked part is used where it is, every part is freed on its own drive, and the space plan counts only what is freed on the destination's drive. A cancelled dialog stops before anything is touched. A run that stopped goes on with the parts where it found them, without asking again.

## Sub-features

- `gui-parts-ask` a 7z `.001` set that ends early asks for the part after the last one found; a split ZIP without its `.zip` asks for the `.zip`.
- `gui-parts-cancel` a cancelled dialog ends on the error screen, every part byte for byte as before, no progress file and no output folder.
- `gui-parts-extract` with the part picked, Extract frees every part on both drives and the output equals the source byte for byte.
- `gui-parts-space` the plan for a set with half its parts on drive B needs more on drive A than the same set with every part on drive A.
- `gui-parts-stray` a file named as the part after the last one, on drive B, is refused on the error screen with every file unchanged.
- `gui-parts-resume` the app killed partway leaves a journal that records the parts on both drives; opening the first part again asks for nothing and Resume extraction finishes.

## How to get to it (user POV)

- Open the first part in the main window (the Open button or a drop on the window), then pick the part in the dialog. The right-click menu's task window does not ask; it refuses such a set as before.
- After an interruption, open the first part again and press Resume extraction.

## Driving it with hatchzip-ctl

Preconditions:

- `hatchzip-ctl launch --gui` built `target/debug/examples/parts_drive` (a debug build, so the crash knobs work).
- `7zz` (or `7z`, `7za`) and Info-ZIP `zip` on PATH; without them the drive reports blocked.
- On macOS the second drive is a 32 MB HFS+ disk image attached with `hdiutil attach -nobrowse`; elsewhere it is a plain folder and the space check is skipped, with a note.

- **Generate.** Run `hatchzip-ctl drive gui-split-parts`. The helper writes `sample.7z.001` ... with `7zz -ms=256k -v512k` and `sample.z01` ... `sample.zip` with `zip -s 512k`, and moves the later half of each set to drive B.
- **Cancel.** `parts_drive <first> - extract <png>` answers the dialog with a cancel. Its JSON has `"asked": ["sample.7z.004"]` (or `["sample.zip"]`) and `"screen": "Error"`, and for the 7z set an `error_detail` with the engine's reason; every part's sha256 is unchanged, and no `.hatchzip*` file or output folder exists.
- **Pick and extract.** `parts_drive <first> <folder on drive B> extract <png>` answers with the file of that name on drive B and presses Extract. Its JSON has the same `asked`, `"opened_mode": "Fresh"`, `"relocated_parts": true` and `"phase": "Done"`; no part is left on either drive and the output equals the source.
- **Space.** The same 7z set opened twice with `open`: half on drive B, then every part on drive A in two folders. `plan_in_place` is larger for the first (3.4 MB against 2.8 MB on the run that added this).
- **Stray.** A file `sample.7z.<last+1>` holding `stale-data` next to the parts on drive B: the error names it as "is named as a part of", every file is unchanged.
- **Crash and resume.** `HATCHZIP_BATCH_ENTRIES=2 HATCHZIP_CRASH_AT=after-extract HATCHZIP_CRASH_AFTER=2` kills the app (exit -6) in the third batch. The journal next to the first part records every part at its path on both drives. `parts_drive <first> - extract <png>` asks for nothing, opens in Resume mode and finishes; every part is gone and the output equals the source.

## Gotchas

- No window opens: `parts_drive` runs the real main window on Slint's testing backend with the software renderer. Each run saves its last screen as `screen-NN-*.png` in the evidence folder.
- The app starts the engine's English sentence with a capital, so match part names without regard to case.
- A 7z `.001` set's names don't say how many parts it has. The app asks for the next part only because the set did not read whole, and only when the name claims an archive format (`notes.txt.001` is refused without a dialog). A cancelled dialog then says the archive does not read whole without that part, with the engine's reason under it, which can be damage.
- Picks are kept only for an open that succeeds: after a cancelled dialog or a failed open, opening the set again asks for every part afresh.
- A compressed tar set (`.tar.gz.001` and the like) is never asked about: its parts can only be extracted from one folder, and the window says so at once.
- A part picked with its name in another case stands for it on Windows and macOS, as it does for `--parts`; on Linux it does not.
- The resume needs the record of the run in `HATCHZIP_STATE_DIR`; the helper keeps it in the run directory for both runs.
- RAR sets are covered by `cargo test -p hatchzip-gui --features rar --test ui` (`rar_volume_flow`), not by this drive; there is no `rar` writer here.
