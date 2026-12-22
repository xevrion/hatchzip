# Find archives that are already extracted

Cleanup looks through a folder for archives whose contents are already on disk, extracted by any program, and lists an archive as identical only when every entry, decoded, equals its file byte for byte. It changes nothing.

## Sub-features

- `cleanup-identical` lists an archive extracted by another tool as identical and removable.
- `cleanup-different` finds one changed byte in a file of the same length.
- `cleanup-read-only` leaves every file in the folder as it was.
- `cleanup-json` prints one object per archive.

## How to get to it (user POV)

- Run `hatchzip cleanup <folder>` in a terminal, or `hatchzip cleanup` in the folder.
- Run `hatchzip cleanup <archive> --into <folder>` for one archive extracted somewhere else.

## Driving it with hatchzip-ctl

Preconditions:

- `hatchzip-ctl doctor` reports `"ok": true`.
- `7zz`, `7z` or `7za` on PATH for the 7z; without it that archive is left out and named in `notes`.

- **Generate.** Run `hatchzip-ctl drive cleanup-report`. The helper writes a ZIP, a 7z and a tar of the same tree and extracts each into a folder named after it with `unzip`, 7-Zip and `tar`.
- **Look.** The helper runs `hatchzip cleanup <folder> --json`. Exit 0, every archive has `status` `identical` and `removable` `true`, and a SHA-256 of every file is what it was.
- **Change one byte.** The helper flips one bit in one extracted file of each and looks again. Every archive is `different` with `entries_different` 1.

## Gotchas

- An archive modified within the last minute is skipped as `recent`, so the helper dates its archives a day back.
- On a Mac, `tar` and `ditto` add `._` files to an archive, and it is then reported as `mac_metadata` once an Apple program extracted it. The helper writes its tar with Python.
- Cloud placeholders cannot be made by hand on macOS; the tests use the debug knob `HATCHZIP_PLACEHOLDER`.
