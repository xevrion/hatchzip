# Go past a damaged file in a RAR

With `--skip-damaged`, a RAR file whose data UnRAR reports as damaged is saved as `NAME.damaged`, listed in `hatchzip-damaged-entries.txt`, and freed like the rest; every other file comes out byte for byte, every volume is removed, and the run exits 6. Without the flag the run stops at the damaged file with it still in the archive.

## Sub-features

- `rar-damaged-single` saves the damaged file of a one-volume RAR 5 whole, with its one wrong byte, and extracts the rest.
- `rar-damaged-stopped` stops a set without the flag, then goes past the damage once the flag is given to the same extraction.
- `rar-damaged-crash` resumes a set killed after an early journal write, and one killed at the damaged file's own batch before its commit, to the same result.
- `rar-damaged-fallback` saves the same damaged file when the file system does not keep file numbers (forced with `HATCHZIP_HELD_FILE_NUMBERS=lost`), using volume content instead of file IDs.

## How to get to it (user POV)

- `hatchzip extract game.part1.rar --skip-damaged` (any volume name of the set works).
- An extraction stopped at damage continues past it when the same command is run with `--skip-damaged`.

## Driving it with hatchzip-ctl

Preconditions:

- A debug binary built with RAR support: `hatchzip-ctl launch --features rar` (needs a C++ compiler for UnRAR). Without it the drive is reported as blocked.
- No `rar` is needed. The helper writes stored RAR 5 archives itself (`make_rar5`), with the real CRC-32s, which UnRAR reads like any other.

- **Generate.** Run `hatchzip-ctl drive rar-skip-damaged`. The helper writes the usual 16-file tree as one `sample.rar`, and three times as a set of 1 MB volumes (`sample.part1.rar` to `part4`), and flips byte 1000 of `data/random1.bin` (1.5 MB, spanning the first two volumes) where the volume stores it.
- **One volume.** `hatchzip extract sample.rar -o out -y --keep-free 1MB --skip-damaged` exits 6. `out` holds every other file byte for byte, `data/random1.bin.damaged` with exactly the source bytes and the flipped one, and the list naming only that file. The volume and every `.hatchzip*` file are gone.
- **Stopped, then the flag.** The set, one file to a batch, without the flag exits 1, names the file and offers `--skip-damaged`; nothing of it is on disk. The same command with the flag exits 6 with the same output as above.
- **Crash.** Fresh sets run with `--skip-damaged` and `HATCHZIP_BATCH_ENTRIES=1`, killed at `after-journal` #1 and at `after-extract` #15 (the damaged file's batch). The journal and the first volume survive; the same command exits 6 with the same output.
- **No stable file numbers.** Another fresh set runs with `HATCHZIP_BATCH_ENTRIES=1 HATCHZIP_HELD_FILE_NUMBERS=lost --skip-damaged`; it exits 6 and leaves the same output, exercising the content-based volume identity fallback used on FAT, exFAT and network mounts.

## Gotchas

- The tree is written in name order and extracted from the last file, so `data/random1.bin` is the last batch. A change to `make_tree` moves the crash point; the driver counts the files rather than hardcoding 16.
- These archives are stored. Compressed RAR, and encrypted RAR 5, are covered by `cargo test -p hatchzip --features rar --test rar` on the fixtures RAR wrote; the refusal of encrypted RAR 4 and solid RAR is there too.
- A stored file in one volume that does not fit the free space is streamed by the engine and never reaches UnRAR. With the space this drive leaves, every file goes through UnRAR.
