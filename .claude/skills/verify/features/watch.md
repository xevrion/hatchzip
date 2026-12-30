# Watch a download folder

Watch skips a ZIP with a download marker, extracts it when ready and remembers the result after restart.

## Sub-features

- `watch-marker` waits for the companion file to disappear.
- `watch-once` keeps the archive and writes one receipt across runs.

## How to get to it (user POV)

Run `hatchzip watch FOLDER` continuously or with `--once` on a timer.

## Driving it with hatchzip-ctl

Preconditions:

- Run `hatchzip-ctl launch` and check `hatchzip-ctl doctor`.
- Run `hatchzip-ctl drive watch` for the following checks.

1. **Pending download.** With `sample.zip.part` present, `hatchzip watch . --once --settle 0 --keep-free 1MB` leaves no output.
2. **Completed download.** Remove the marker and repeat the command. Compare `sample/` with the source tree byte for byte.
3. **Restart.** Repeat the command again. Check that the original ZIP is unchanged, progress files are gone and the log holds just one receipt.

## Gotchas

- The driver writes a complete ZIP before the first scan. A zero settle time is unsafe with active downloads.
