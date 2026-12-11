# Extract an archive held open

A front end that is handed an archive as an open file, as Android hands over a document picked through the system picker, extracts it through `session::open_held`: every read goes through that handle, and nothing opens, reads or deletes a file by the archive's name. Until the journal can tell that a file handed over is the one a run began on, a held archive is only opened fresh and only extracted while it is kept, with its progress files in a folder of their own; a run that stopped is refused when run again, and an extraction in place is refused.

## Sub-features

- `held-keep` extracts the held archive, renamed away right after it was opened, keeps it byte for byte, and leaves nothing next to its old name.
- `held-crash-refused` leaves the journal only in the run's progress folder after an abort; running again is refused with a reason, and the archive, the journal, the output and a stranger's file at the old name are untouched.
- `held-in-place-refused` refuses an extraction in place before anything is written.

## How to get to it (user POV)

- No command line entry point: the Android app is the user of this path. `crates/core/examples/held_drive.rs` stands in for it: `held_drive <archive> <moved-to> <progress folder> <output folder> [--in-place]` opens `<archive>`, renames it to `<moved-to>`, and extracts the open file, keeping it. Run again, it opens `<moved-to>`.
- To fake the interruption in a debug build, set `HATCHZIP_BATCH_ENTRIES=2 HATCHZIP_CRASH_AT=after-journal HATCHZIP_CRASH_AFTER=2` on the first run.

## Driving it with hatchzip-ctl

Preconditions:

- A debug build of the driver from `hatchzip-ctl launch --held`. The CLI binary is not used.

- **Generate.** Run `hatchzip-ctl drive held-extract`. The helper writes three ZIPs of the same 16 files, one per step.
- **Keep.** `held_drive sample-clean.zip moved-away-clean.bin progress-clean out-clean` exits 0. `sample-clean.zip` does not exist, `moved-away-clean.bin` has the archive's sha256, no journal is left and the output equals the source byte for byte.
- **Crash.** The same on `sample-crash.zip` with the three knobs above exits nonzero. The journal is in `progress-crash/` and nowhere next to the name, and the held archive is unchanged. `journal-after-crash.json` is saved.
- **Refused.** A decoy is written at `sample-crash.zip` and the command is run again: it exits nonzero saying it `cannot yet continue`, and the archive, the decoy, the journal and the output are unchanged.
- **In place.** `--in-place` on `sample-in-place.zip` exits nonzero saying it extracts only `while keeping it`; the archive is unchanged and no journal was written.

## Gotchas

- Continuing a stopped held run, restoring one, and extracting a held archive in place arrive with the journal's identity checks (C2 in `docs/android.md`). Until then this feature proves the refusals.
- `cargo test -p hatchzip-core -j2 --test held` covers the rest: several crash points, split-set names, checksum files by name, the lock on a copy of the same descriptor, read-only and appending handles, RAR.
- On Windows the lock is a byte-range lock at the top of the offset range; a macOS or Linux run says nothing about it. On Android shared storage it is the stand-in lock in the state folder, which only the app's tests reach.
