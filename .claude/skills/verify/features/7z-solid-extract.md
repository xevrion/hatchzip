# Extract a 7z with solid blocks

A 7z archive is freed one solid block at a time, so block size sets how much extra space an in-place extraction needs. This feature extracts a 7z whose data is split into several blocks and checks the output byte for byte.

## Sub-features

- `7z-list` lists the entries as JSON without modifying the archive.
- `7z-check` prints the space plan, which names the largest unit.
- `7z-extract` extracts every block from the last to the first.
- `7z-consumed` removes the archive and its progress files at the end.

## How to get to it (user POV)

- Run `hatchzip extract <archive>.7z -o <dir> -y`.
- Run `hatchzip check <archive>.7z` to see the space plan before extracting.

## Driving it with hatchzip-ctl

Preconditions:

- `7zz`, `7z` or `7za` is on PATH. `hatchzip-ctl doctor` lists it as optional. Without it the drive exits 2 with `"blocked"`; report the feature as not verified.

- **Generate.** Run `hatchzip-ctl drive 7z-solid-extract`. The helper runs `7zz a -t7z -ms=1m -mx=1` on the generated tree, so the archive has several solid blocks of about 1 MiB.
- **Look without touching.** `list --json`, `check --json` and `test` exit 0 and leave the archive's sha256 unchanged. `check.json` holds the plan.
- **Extract.** `hatchzip extract <archive> -o <out> -y --keep-free 1MB`. Exit 0.
- **Prove.** The archive and progress files are gone, and every output file equals its source.

## Gotchas

- 7-Zip's default settings can put the whole archive in one solid block, which in-place extraction frees only at the end. The `-ms=<size>` option is what makes this a real test; keep it.
- Empty files and directories form an extra unit of their own; do not assert unit counts.
- Test 7z with `-ms=` archives as well as defaults when changing the 7z code, and note that this drive only does the former.
