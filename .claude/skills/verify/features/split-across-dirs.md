# Extract a split archive whose parts are on several drives

A user whose split archive did not fit on one drive passes its parts with `--parts`, in any order. HatchZip finds the parts not given next to the first part or next to a part given, frees each part on its own drive as the extraction passes it, and counts only the space freed on the destination's drive. A part it can't find stops the run before anything is touched.

## Sub-features

- `parts-7z` extracts a `.7z.001` set whose later half is on a second drive, and removes every part from both.
- `parts-split-zip` does the same for a native split ZIP (`.z01`, ..., `.zip`) written by Info-ZIP `zip -s`.
- `parts-space` shows a larger space need in `check --json` when half the parts are on another drive than when they are all on the destination's.
- `parts-crash` leaves the journal next to the first part after a kill, with every part past what it still needs already freed, and finishes with the same command.
- `parts-missing` refuses a set with a part found nowhere, in `check` and `extract`, naming the part and leaving every part byte for byte as it was.

## How to get to it (user POV)

- `hatchzip extract --parts C:\Dl\game.7z.001 E:\More\game.7z.003 -o D:\Games`, and `hatchzip check --parts ...` for the plan.
- After an interruption, the same command again. A resume uses the parts the journal recorded, so `hatchzip extract C:\Dl\game.7z.001` alone also continues it.

## Driving it with hatchzip-ctl

Preconditions:

- A debug binary from `hatchzip-ctl launch` (the crash knobs need it), `7zz` (or `7z`, `7za`) and Info-ZIP `zip` on PATH.
- On macOS the second drive is a 32 MB disk image the helper attaches with `hdiutil attach -nobrowse` (no root, no Finder window) and detaches when the drive ends. Elsewhere it is a folder on the same drive, `second_drive_is_a_separate_filesystem` is false, and the space check is not compared.

- **Generate.** Run `hatchzip-ctl drive split-across-dirs`. For each scenario it writes a fresh set from the 16-file tree in `work/drive-a/<scenario>-a/`: `7zz a -t7z -ms=256k -mx=1 -v512k` (five parts) or `zip -r -s 512k`, then moves the later half to `drive-b/<scenario>-b/`.
- **Space.** `check --json --parts -o <out> <first> <first part on drive B>` exits 0 and leaves every part's sha256 as it was. The same set copied into two folders of drive A is checked too; `needed_bytes` must be larger when half the parts are on drive B.
- **Extract.** `extract --parts -o <out> -y --keep-free 1MB <first> <first part on drive B>` exits 0, no part is left in either folder, no `.hatchzip*` file is left next to the first part, and the output equals the source byte for byte. Same for the split ZIP.
- **Crash.** The same extract with `HATCHZIP_BATCH_ENTRIES=2 HATCHZIP_CRASH_AT=after-extract HATCHZIP_CRASH_AFTER=2` aborts in its third batch. The journal is next to the first part, records the parts at their paths on both drives, and every part wholly past its `committed_len` is already gone (`crash_parts_freed_before_resume`). The same command without the crash knobs exits 0 with the same checks as Extract.
- **Missing.** One part on drive B is moved out of every folder the run looks in. `check --parts` and `extract --parts` with the first and last parts both exit 1, say `<name> is missing` and `Nothing was modified`; every other part's sha256 is unchanged, no progress file is written and no output folder made.
- **Evidence.** `<kind>-check.json`, `7z-check-same-drive.json`, `*-parts-before.txt` and `*-parts-after*.txt` (sha256 or `GONE` per part), `journal-after-crash.json`, and the output manifests.

## Gotchas

- RAR volumes go through the same code but are not driven here: there is no `rar` writer on the machine and the default build has no RAR. `cargo test -p hatchzip-core --features rar --test kept_rar_volumes` covers them.
- At `after-journal` the commit is journaled but the archive is cut only afterwards, by the same run or by the resume, so parts past `committed_len` can still be there. The freed check therefore crashes at `after-extract` of the next batch.
- A numbered set (`.001`) does not say how many parts it has. A list that stops short is caught when the archive does not read whole, and the error names the next part.
- The test matrix (every crash point, restore, refusals) is `cargo test -p hatchzip -j2 --test across_folders`.
