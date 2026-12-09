# Resume after a crash

If extraction stops (Ctrl+C, a crash, a full disk) the user runs the same command and it continues from the journal. The archive holds only the entries not yet extracted, with its index saved next to it. After the second run the output is complete and equals the originals.

## Sub-features

- `crash-journal` leaves `<archive>.hatchzip` and a truncated archive after an abort.
- `crash-resume` completes the extraction with the same command.
- `crash-consumed` removes the archive and every progress file after the resume.

## How to get to it (user POV)

- Interrupt `hatchzip extract <archive> -o <dir> -y`, then run the identical command again.
- To fake the interruption in a debug build, set `HATCHZIP_BATCH_ENTRIES=2 HATCHZIP_CRASH_AT=after-journal HATCHZIP_CRASH_AFTER=2` on the first run.

## Driving it with hatchzip-ctl

Preconditions:

- A debug binary from `hatchzip-ctl launch`. A release build ignores the knobs and the run would just finish, which the drive reports as a failed check.

- **Generate.** Run `hatchzip-ctl drive resume-after-crash`. The helper writes a ZIP of 16 files.
- **Crash.** It runs the extract command with the three knobs above. Exit is nonzero (the process aborts). The archive and `sample.zip.hatchzip` exist and the archive is still non-empty.
- **Snapshot.** `journal-after-crash.json` and `partial-output-manifest.txt` are saved to the evidence directory.
- **Resume.** The same command, with only `HATCHZIP_BATCH_ENTRIES=2`, exits 0.
- **Prove.** The archive and every `.hatchzip*` file are gone, and the output equals the source byte for byte.

## Gotchas

- This proves one crash point. The test suite runs the matrix: `cargo test -p hatchzip -j2 --test extract resumes_after_a_crash_at_any_point`. A new journal step needs a new crash point.
- Crash knobs are read in debug builds only.
- If the crash never fires (a very fast batch plan), the first run exits 0 and the drive fails "the run was killed". Do not weaken that check; lower `HATCHZIP_CRASH_AFTER` instead.
