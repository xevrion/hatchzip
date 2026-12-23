# Extract a RAR in place

A RAR 5 archive, as one file or as a set of volumes, is extracted from its last file to its first, and each volume is removed once nothing in it is still needed. The output must equal the original files byte for byte, and no volume or progress file may be left.

## Sub-features

- `rar-single` extracts a one-volume `sample.rar` and removes it.
- `rar-set` extracts a set of 1 MB volumes (`sample.part1.rar` to `part4`), with files running from one volume into the next, and removes every volume.

## How to get to it (user POV)

- Run `hatchzip extract <archive>.rar -o <dir> -y`.
- Run `hatchzip extract <name>.part1.rar -o <dir> -y` for a set (any volume name of the set works).
- Run `hatchzip list --json`, `check --json` and `test` on either.

## Driving it with hatchzip-ctl

Preconditions:

- A debug binary built with RAR support: `hatchzip-ctl launch --features rar` (needs a C++ compiler for UnRAR). Without it the drive is reported as blocked.
- No `rar` is needed. The helper writes stored RAR 5 archives itself (`make_rar5`), with the real CRC-32s, which UnRAR reads like any other.

- **Generate.** Run `hatchzip-ctl drive rar-extract`. The helper writes the usual 16-file tree once as `sample.rar` and once as a set of 1 MB volumes.
- **Look without touching.** For each, `list --json`, `check --json` and `test` on the first volume exit 0, and the sha256 of every volume is unchanged.
- **Extract.** `hatchzip extract <first volume> -o <out> -y --keep-free 1MB`. Exit 0.
- **Prove.** Every volume is gone, no `.hatchzip*` file remains, and every output file equals its source.

## Gotchas

- These archives are stored. Compressed RAR, and encrypted RAR 5, are covered by `cargo test -p hatchzip --features rar --test rar` on the fixtures RAR wrote; the refusal of encrypted RAR 4 is there too. Solid RAR is `rar-solid`.
- The set must have more than one volume for the drive to mean anything; the driver checks that instead of hardcoding four, since a change to `make_tree` moves the count.
- Damaged data and `--skip-damaged` are `rar-skip-damaged`, not this feature.
