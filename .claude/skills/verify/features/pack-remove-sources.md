# Pack and remove sources

`hatchzip pack --remove-sources` packs a folder into a ZIP and removes each file only after its bytes are in the archive, flushed, read back and compared. It destroys the folder's files, so the only copy afterwards is the archive.

## Sub-features

- `pack-check` prints what would be packed and writes nothing.
- `pack-remove` packs the folder and removes its files.
- `pack-readable` leaves a ZIP that independent readers accept.
- `pack-roundtrip` has every packed file equal to the removed original.

## How to get to it (user POV)

- Run `hatchzip pack --check --remove-sources <folder>` (`--check` alone exits 1: one of `--keep-source` and `--remove-sources` is required).
- Run `hatchzip pack --remove-sources -y <folder> -o <archive>` (needs `-y` outside a terminal).

## Driving it with hatchzip-ctl

Preconditions:

- `hatchzip-ctl doctor` reports `"ok": true`.
- The run directory is on a local filesystem the command accepts (not FAT, network or cloud-synced). The default temp directory on macOS and Linux qualifies.

- **Generate.** Run `hatchzip-ctl drive pack-remove-sources`. The helper builds a folder of 16 files and keeps a pristine copy for comparison.
- **Check.** `hatchzip pack --check --remove-sources <folder>` exits 0, no archive appears and all 16 files are still in the folder.
- **Pack.** `hatchzip pack --remove-sources -y --keep-free 1MB <folder> -o <archive>` exits 0.
- **Prove removal.** No regular file is left in the folder and no `.hatchzip-pack*` file is left next to the archive.
- **Prove the archive.** `unzip -t` (when installed) and Python's `zipfile` (`testzip`, then `extractall`) read the archive; every extracted file equals the pristine copy byte for byte.

## Gotchas

- This is the one feature that deletes a folder. The helper only ever packs its own generated folder.
- `--keep-free` defaults to 2GB, which refuses a small scratch disk with exit 3.
- The archive must not be inside the folder; the helper writes it next to it.
- The crash matrix is `cargo test -p hatchzip -j2 --test pack_remove`; this drive does not crash the pack.
