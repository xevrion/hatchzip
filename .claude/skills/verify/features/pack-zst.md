# Compress one file with Zstandard

Run `hatchzip pack dump.sql --format zst --keep-source` to create `dump.sql.zst`.
Add `--check` to see the plan without writing.

## Driving it with hatchzip-ctl

After `hatchzip-ctl doctor` passes, run `hatchzip-ctl drive pack-zst`.
The driver checks that the plan writes nothing, the original stays unchanged
and HatchZip extracts the same bytes. It also runs `zstd -t` when available.
