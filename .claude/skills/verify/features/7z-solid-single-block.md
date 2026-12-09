# Free space inside one 7z solid block

7-Zip at its default settings on 4 or more threads writes one solid LZMA2 block with a dictionary reset every 128 MiB of output. HatchZip extracts such a block front to back and punches away the archive bytes behind the last reset it has journaled, so a crash in the middle leaves freed space behind it and the same command continues from that reset. This feature builds such an archive, kills the run right after the first point is punched, checks what is on disk in between, resumes and compares every byte.

## Sub-features

- `7z-stream-point` journals a 7z resume point (journal version 15) at the block's first dictionary reset.
- `7z-stream-punch` frees the archive bytes from the block's start to that reset, without cutting the archive.
- `7z-stream-resume` continues from the point with the same command and finishes the block.
- `7z-stream-consumed` removes the archive and its progress files at the end.

## How to get to it (user POV)

- Run `hatchzip extract <archive>.7z -o <dir> -y` on a disk that can punch holes (APFS, NTFS, ext4, XFS, btrfs). A block of 512 MiB of output or more that does not fit whole in the free space is streamed.
- Interrupt it and run the same command again.

## Driving it with hatchzip-ctl

Preconditions:

- `7zz` on PATH (7-Zip's own encoder; p7zip's `7z` is not accepted). Without it the drive exits 2 with `"blocked"`; report the feature as not verified.
- A debug binary from `hatchzip-ctl launch`: the knobs below exist only there.
- About 700 MB free in the scratch dir (290 MiB of source, a 100 MB archive and the output).

- **Generate.** Run `hatchzip-ctl drive 7z-solid-single-block`. The helper writes about 290 MiB (a third random bytes, the rest text, an empty file, a symlink) and runs `7zz a -t7z -mmt4 -snl` at the default level. `7zz l -slt` must say `Blocks = 1`, and the helper's own walk of the LZMA2 chunk headers (`lzma2-chunks.json`) must find at least 2 dictionary resets after the block's start: at 128 and 256 MiB of output.
- **Look without touching.** `check --json` with `HATCHZIP_STREAM_STEP=1048576` (so a 290 MiB block counts as large) reports the same number of restart points and leaves the archive as it was.
- **Crash.** `HATCHZIP_STREAM_STEP=1048576 HATCHZIP_CRASH_AT=stream-after-punch hatchzip extract <archive> -o <out> -y --keep-free 1MB`. Exit is nonzero: the process aborts right after the first point is punched.
- **Between the crash and the resume.** `journal-after-crash.json` has version 15 and a resume point of kind `7z` at the first reset's archive byte and output offset. The archive is as long as the journal's `committed_len`, every byte from the point on is unchanged, the punched range reads as zeros, and `stat-after-crash.json` shows its allocated size down by that range. The file the point lies in has a part file, and every finished file equals its source.
- **Resume.** The same command, without knobs, exits 0.
- **Prove.** The archive and every `.hatchzip*` file are gone, every output file equals its source byte for byte, and the symlink is a symlink to the same target.

## Gotchas

- 7-Zip on 1 to 3 threads writes the block in one piece, with no reset to restart at. `-mmt4` is what makes this a test; keep it.
- `HATCHZIP_STREAM_STEP` makes every unit of 2 MiB or more stream, whatever the free space. Without it a 290 MiB block is far below the 512 MiB threshold and is extracted whole.
- The freed-space check needs a filesystem that punches holes. On one that does not (FAT32, exFAT, HFS+), the block is extracted whole, the crash knob never fires, and the drive fails "the run was killed". That is the right answer there, not a bug to work around.
- This proves one crash point. The matrix (every step of a point, several points, the verify pass, both commits, damage before and after a point, planted points, restore, `--keep-archive`, no punching) is `cargo test -p hatchzip -j2 --test sevenz_stream`.
