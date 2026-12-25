# Read ZIP names in another encoding from the app

A ZIP made on Japanese, Chinese, Korean, Russian or Turkish Windows stores its names in the system's code page without the UTF-8 flag. The desktop app's contents view shows "File name encoding" under the archive's name for such a ZIP, set to what the engine detected ("Japanese (Shift JIS / CP932)", or "Western, DOS (CP437)" when unsure). Choosing another entry reads the archive again with it, so the tree shows the names as they will be written, and Extract, Extract selected and a drag out use that choice. A partially extracted archive shows the encoding its journal records, with the list disabled and a line saying why. A ZIP whose names are flagged as UTF-8 shows no list.

## Sub-features

- `gui-names-detected` a CP932 ZIP opens with "Japanese (Shift JIS / CP932)", a CP437 one with "Western, DOS (CP437)", a CP857 one with "Turkish, DOS (CP857)".
- `gui-names-pick` choosing another encoding reads the names again; the tree's rows change.
- `gui-names-extract` the extraction writes the names the tree showed, each file equal to its entry.
- `gui-names-selected` after a pick, a drag of a row takes it as picked and Extract selected… writes the picked name into the folder, keeping the archive.
- `gui-names-flagged` a ZIP with UTF-8 flagged names shows no list.
- `gui-names-resume` a partially extracted archive shows its journal's encoding, locked (covered by `cargo test -p hatchzip-gui --test ui`, `names_flow`).
- `gui-names-guards` while a pick's reading is under way, Extract, Extract selected…, a drag and a new plan all wait; a folder answered after the names changed does nothing; Back after a paused run follows the journal; a reading that fails for another reason (a cancelled password) says that reason (covered by the `ui` test, `names_guards_flow`).

## How to get to it (user POV)

- Open a ZIP (File > Open, the Open button, a drop on the window, or the right-click menu's Open in HatchZip).
- In the contents view, the "File name encoding" list under the archive's name.

## Driving it with hatchzip-ctl

Preconditions:

- `hatchzip-ctl launch --gui` built `target/debug/examples/names_drive` (and `pack_drive`). The CLI binary is not needed.
- The run directory is on a local filesystem the engine accepts.

- **Generate.** Run `hatchzip-ctl drive gui-name-encoding`. The helper writes, byte by byte and without the UTF-8 flag, `japanese.zip` (four CP932 names, one in a folder), `western.zip` (three CP437 names with accented letters), `turkish.zip` (three CP857 names, one in a folder) and `hint.zip` (one name, `あ.txt` in CP932, too little to detect), and `flagged.zip` with Python's `zipfile`, which flags its name as UTF-8.
- **Open and extract as detected.** `names_drive <archive> <screens>` drops each archive on the window, saves `<stem>-opened.png` and presses Extract. Its JSON line has `"detected"`: "Japanese (Shift JIS / CP932)" for `japanese.zip`, "Western, DOS (CP437)" for `western.zip`, "Turkish, DOS (CP857)" for `turkish.zip`, `null` for `flagged.zip`.
- **Pick and extract.** `names_drive hint.zip <screens> "Japanese (Shift JIS / CP932)"` opens the list, clicks the entry, waits for the names to be read again, saves `hint-picked.png` and presses Extract. The JSON has `"before": ["éá.txt"]`, `"after": ["あ.txt"]`.
- **Pick, drag and Extract selected.** `names_drive chosen.zip <screens> "Japanese (Shift JIS / CP932)" <folder>` picks Japanese, drags the first row with the drag watched, chooses it and extracts it into `<folder>`. The JSON has `"after": ["あ.txt"]` and `"dragged": ["あ.txt"]`; the folder holds `あ.txt` byte for byte and the archive's sha256 is unchanged.
- **Prove the result.** Every run ends with `"phase": "Done"`, the archive is gone, and the output folder holds exactly the expected names, each file equal to its entry byte for byte.

## Gotchas

- No window opens: `names_drive` runs the real main window on Slint's testing backend with the software renderer.
- The list is a ComboBox: the driver clicks it, waits for the popup and clicks the entry by its accessible label, as a person would. Labels are the English ones.
- The resume case needs a journal begun with a chosen encoding; it is in `names_flow` of the `ui` test, not in this drive.
- macOS keeps names as written (NFC from the decoder); a filesystem that normalizes names could make the name comparison differ.
