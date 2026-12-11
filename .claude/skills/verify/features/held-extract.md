# Extract an archive held open

A front end that is handed an archive as an open file, as Android hands over a document picked through the system picker, extracts it through `session::open_held`: every read, cut and punch goes through that handle, and nothing opens, reads or deletes a file by the archive's name. The run's progress files are in a folder of their own (`Paths::held`), with an `identity` file recording the archive's file number and first bytes. A later run handed a file takes the extraction up only if that file matches; the device number is not compared.

## Sub-features

- `held-keep` extracts the held archive, renamed away right after it was opened, keeps it byte for byte, and leaves nothing next to its old name.
- `held-in-place` extracts it in place: the file is cut from the end through the handle and emptied at the end, never deleted by name.
- `held-crash-resume` takes up an in-place run killed mid-way when handed the same file, with a stranger's file at the old name untouched.
- `held-identity-refused` refuses a run handed a copy of the cut archive (another file number), with the archive, the copy, the journal and the output untouched.

## How to get to it (user POV)

- No command line entry point: the Android app is the user of this path. `crates/core/examples/held_drive.rs` stands in for it: `held_drive <archive> <moved-to> <progress folder> <output folder> [--in-place]` opens `<archive>`, renames it to `<moved-to>`, and extracts the open file. Run again, it opens `<moved-to>` and goes on with the extraction in the progress folder. It prints `{"ok":true,"state":"fresh"|"resumed"|"finished"}`.
- To fake the interruption in a debug build, set `HATCHZIP_BATCH_ENTRIES=2 HATCHZIP_CRASH_AT=after-journal HATCHZIP_CRASH_AFTER=2` on the first run.

## Driving it with hatchzip-ctl

Preconditions:

- A debug build of the driver from `hatchzip-ctl launch --held`. The CLI binary is not used.

- **Generate.** Run `hatchzip-ctl drive held-extract`. The helper writes three ZIPs of the same 16 files, one per step.
- **Keep.** `held_drive sample-clean.zip moved-away-clean.bin progress-clean out-clean` exits 0. `sample-clean.zip` does not exist, `moved-away-clean.bin` has the archive's sha256, no progress file is left and the output equals the source byte for byte.
- **In place.** The same on `sample-in-place.zip` with `--in-place` exits 0; `moved-away-in-place.bin` is 0 bytes and the output equals the source.
- **Crash.** `sample-crash.zip` in place with the three knobs above exits nonzero. The journal and `identity` are in `progress-crash/` and nowhere next to the name, and the held file is shorter than the archive was. `journal-after-crash.json` and `identity-after-crash.json` are saved. A decoy is written at `sample-crash.zip`.
- **Refused.** A copy of the cut file is handed over as `<moved-to>`: it exits nonzero saying it `is not the file this extraction began on` and naming the file number; the archive, the copy, the decoy, the journal and the output are unchanged.
- **Resume.** Handed the real file again, it exits 0 with `"state":"resumed"`; the file is 0 bytes, the decoy is untouched, no progress file is left and the output equals the source.

## Gotchas

- `cargo test -p hatchzip-core -j2 --test held` covers the rest: crash and resume at every commit and streaming step for ZIP, tar and `.tar.gz`, kept runs, a finish past the last commit (never cut), a refusal per identity field (file number, link count, length both ways, first bytes, the sample near the cut), the checks under the lock, FAT, unknown and vouched storage (`HATCHZIP_HELD_FILE_NUMBERS`), a handle that can't cut (`HATCHZIP_HELD_CUT_FAILS`), a changed device number accepted, `restore_held` (also of a 7z killed mid-restore), `discard_held` and its lock, split-set names, checksum files by name, the archive lock, read-only and appending handles, RAR.
- The punch probe for a held archive runs in the output folder, and only when that is on the archive's file system.
- On Windows the lock is a byte-range lock at the top of the offset range; a macOS or Linux run says nothing about it. On Android shared storage it is the stand-in lock in the state folder, which only the app's tests reach.
