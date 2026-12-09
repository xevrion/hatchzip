# Extract a ZIP in place

Extract in place unpacks a ZIP into a folder from the last entry to the first, truncating the ZIP behind itself, and removes the archive and its progress files when every entry is out. The output must equal the original files byte for byte.

## Sub-features

- `zip-list` lists the entries as JSON without modifying the archive.
- `zip-check` prints the space plan as JSON without modifying the archive.
- `zip-test` verifies every entry and writes nothing.
- `zip-extract` extracts all entries to the output folder.
- `zip-consumed` removes the archive and its `.hatchzip*` files at the end.

## How to get to it (user POV)

- Run `hatchzip extract <archive> -o <dir> -y` in a terminal (alias `x`).
- Run `hatchzip list --json <archive>`, `hatchzip check --json <archive>` or `hatchzip test <archive>` first.
- Open the archive in the desktop app (not driven here).

## Driving it with hatchzip-ctl

Preconditions:

- `hatchzip-ctl doctor` reports `"ok": true`.
- `zip` is on PATH for an independent writer; without it the helper falls back to Python's `zipfile` and says so in `notes`.

- **Generate.** Run `hatchzip-ctl drive zip-extract`. The helper writes about 3.5 MB in 16 files with `zip -r` and records the archive's sha256 and size.
- **Look without touching.** The helper runs `hatchzip list --json`, `hatchzip check --json --keep-free 1MB -o <out>` and `hatchzip test`, each exit 0, then checks the archive's sha256 is unchanged.
- **Extract.** The helper runs `hatchzip extract <archive> -o <out> -y --keep-free 1MB`. Exit 0.
- **Prove.** The archive path no longer exists, no `<archive>.hatchzip*` file remains, and every file under the output folder equals its source (`result.json` check "output equals the generating files byte for byte"). `output-manifest.txt` matches `source-manifest.txt`.

## Gotchas

- Running `extract` by hand on a file you care about deletes it. Only the helper's generated archive is safe.
- `--keep-free` defaults to 2GB; without lowering it a small scratch disk is refused with exit 3.
- Do not hardcode entry or unit counts in new checks; assert invariants.
- A passing macOS run says nothing about Linux `syncfs` or Windows flushing.
