# Pack a folder from the app, interrupted and continued

The desktop app's Pack screen (File > Pack a folder…, the "Pack a folder…" button on the start screen, or a folder dropped on the window) packs a folder into a ZIP next to it. The folder is kept by default. With "Remove files from the folder as they are packed" ticked, the app asks for the folder's name before anything starts, then hands the run to the engine's `pack::remove::run`, which removes each file only after it is in the archive, flushed, compared and journaled. Opening the same folder after an interruption shows "Continue packing" and "Put the files back" instead of a fresh plan.

## Sub-features

- `gui-pack-confirm` the run starts only once the folder's name is typed into the prompt.
- `gui-pack-crash` the app killed right after a batch is journaled leaves the journal, the partial archive and the unremoved files.
- `gui-pack-resume` the folder opened again shows the interrupted pack, and Continue packing finishes it without asking again.
- `gui-pack-readable` the result is a ZIP that `unzip -t` and Python's `zipfile` read, every file equal to the original.

## How to get to it (user POV)

- File > Pack a folder…, or "Pack a folder…" on the start screen, then pick the folder.
- Drop a folder on the main window.
- Tick "Remove files from the folder as they are packed", press "Pack and remove files…", type the folder's name, press "Remove and pack".
- After an interruption, open the same folder again and press "Continue packing".

## Driving it with hatchzip-ctl

Preconditions:

- `hatchzip-ctl launch --gui` built `target/debug/examples/pack_drive` (a debug build, so the crash knobs work). It does not need `launch` without `--gui`.
- The run directory is on a local filesystem the engine accepts (not FAT, network or cloud-synced).

- **Generate.** Run `hatchzip-ctl drive gui-pack-resume`. The helper builds a folder of 16 files and keeps a pristine copy.
- **Pack and crash.** `pack_drive <folder> remove` with `HATCHZIP_BATCH_ENTRIES=2 HATCHZIP_CRASH_AT=pack-after-journal HATCHZIP_CRASH_AFTER=2` drops the folder on the window, ticks the box, presses the button, types the name and presses Remove and pack. The engine aborts the process (exit -6, SIGABRT) after the third batch is journaled and before its files go.
- **Prove the crash state.** Some files are gone and some are still in the folder; `tofu.zip.hatchzip-pack` and `tofu.zip.hatchzip-packing` are next to it. The journal is saved as `journal-after-crash.json`, what is left as `folder-after-crash.txt`.
- **Continue.** `pack_drive <folder> continue` drops the folder again; its last JSON line has `"resuming": true` and `"phase": "Done"`, exit 0.
- **Prove the result.** No regular file is left in the folder, no `tofu.zip.*` file is left, `unzip -t` exits 0, `zipfile.testzip()` finds nothing, and every extracted file equals the pristine copy byte for byte.

## Gotchas

- No window opens: `pack_drive` runs the real main window on Slint's testing backend with the software renderer. Do not run the app itself to verify this.
- The driver sets the reserve to 0 and reads no settings file, so a small scratch disk is not refused.
- Keep-source and Cancel are proved by `cargo test -p hatchzip-gui --test ui` (`pack_flow`), which also saves the screens as PNGs with `HATCHZIP_GUI_SHOTS=<dir>`. This drive covers only the removing path through a crash.
- The resume needs the record of the pack the first run left in `HATCHZIP_STATE_DIR`; the helper keeps it in the run directory for both runs. A record that is lost makes the app refuse the journal, as the command line does.
