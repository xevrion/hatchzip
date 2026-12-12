# Extract a tar in place

A plain tar has no index. In-place extraction treats each entry as a unit, cuts the file behind itself and reads the zeroed region as the end of the archive. The output must equal the original files byte for byte.

## Sub-features

- `tar-list` lists the entries as JSON.
- `tar-extract` extracts every entry from the last to the first.
- `tar-consumed` removes the archive and its progress files at the end.

## How to get to it (user POV)

- Run `hatchzip extract <archive>.tar -o <dir> -y`.
- Run `hatchzip list --json <archive>.tar`.

## Driving it with hatchzip-ctl

Preconditions:

- `hatchzip-ctl doctor` reports `"ok": true`. No external tool is needed: the helper writes the tar with Python's `tarfile` in PAX format.

- **Generate.** Run `hatchzip-ctl drive tar-extract`.
- **Look without touching.** `list --json`, `check --json`, `test` exit 0, archive sha256 unchanged.
- **Extract.** `hatchzip extract <archive> -o <out> -y --keep-free 1MB`. Exit 0.
- **Prove.** The archive is gone, no progress files remain, every output file equals its source.

## Gotchas

- Compressed tars (`.tar.gz`, `.tar.xz`, `.tar.bz2`, `.tar.zst`) extract from the front through resumable decoders and are covered by `tar-compressed-extract`, not here.
- An empty file in the tree is part of the comparison: it must exist in the output with length 0.
