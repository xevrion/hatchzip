# Extract a compressed tar in place

A `.tar.gz`, `.tar.bz2`, `.tar.xz` or `.tar.zst` is extracted from the front through a resumable decoder while the compressed bytes behind it are freed. The output must equal the original files byte for byte, and the archive and its progress files must be gone at the end.

## Sub-features

- `targz-extract` extracts a `.tar.gz` written by Python's `tarfile`.
- `tarbz2-extract` extracts a `.tar.bz2` written by Python's `tarfile`.
- `tarxz-extract` extracts a `.tar.xz` of 1 MiB blocks written by `xz --block-size=1MiB`.
- `tarzst-extract` extracts a `.tar.zst` of 1 MiB frames, each written by `zstd --check`.

## How to get to it (user POV)

- Run `hatchzip extract <archive>.tar.gz -o <dir> -y` (or `.tar.bz2`, `.tar.xz`, `.tar.zst`).
- Run `hatchzip list --json`, `check --json` and `test` on the same file.

## Driving it with hatchzip-ctl

Preconditions:

- `hatchzip-ctl doctor` reports `"ok": true`.
- `xz` and `zstd` on PATH. Without one, its format is skipped and named in the run's `notes` and `comparison` as not verified; the other formats still run.

- **Generate.** Run `hatchzip-ctl drive tar-compressed-extract`. The helper writes the usual 16-file tree as a PAX tar, packed four ways, each in its own folder.
- **Look without touching.** For each, `list --json`, `check --json` and `test` exit 0 and the archive's sha256 is unchanged.
- **Extract.** `hatchzip extract <archive> -o <out> -y --keep-free 1MB`. Exit 0.
- **Prove.** The archive is gone, no `.hatchzip*` file remains, and every output file equals its source.

## Gotchas

- A whole tar in one xz block or one zstd frame (what plain `xz`, `zstd` and Python's `w:xz` write) is refused in place with exit 1, because nothing can be freed before the end. The driver writes blocks and frames on purpose; do not switch it to `tarfile`'s `w:xz` or `w:zst`.
- The zstd CLI writes one frame per input, so the driver compresses each 1 MiB of the tar alone and concatenates the frames. Frames without `--check` are refused in place.
- Reading the same formats from a pipe (`extract -`) is `tar-stdin`, a different code path.
- Crash points inside a compressed stream are covered by `cargo test -p hatchzip -j2 --test targz` (and `tarbz2`, `tarxz`, `tarzst`), not by this drive.
