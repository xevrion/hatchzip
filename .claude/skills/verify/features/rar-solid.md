# Free a solid RAR as it is extracted

A solid RAR 5 archive decodes only from its front, every file with the files before it. HatchZip frees it behind the decoder, between two files, with the decoder's state in a snapshot file, so a crash leaves a set that is partly holes and the same command goes on from the last point. This feature has RAR write such a set, kills the run right after a point is punched, checks what is on disk, resumes and compares every byte.

## Sub-features

- `rar-solid-point` journals a RAR point (journal version 20) with its snapshot file.
- `rar-solid-punch` frees what lies before it in every volume, except each volume's own first headers.
- `rar-solid-resume` goes on from the point with the same command.
- `rar-solid-consumed` removes the volumes and the progress files at the end.

## How to get to it (user POV)

- Run `hatchzip extract <first volume> -o <dir> -y` on a disk that can punch holes. A set of 512 MiB of output or more that does not fit next to its archive is freed as it goes; a smaller one, or one that fits, is extracted whole first.
- Interrupt it and run the same command again.

## Driving it with hatchzip-ctl

Preconditions:

- A debug binary built with RAR support: `hatchzip-ctl launch --features rar`.
- `rar` on PATH, since only RAR writes solid archives (Ubuntu has it in multiverse). Without it the drive exits 2 with `"blocked"`; report the feature as not verified.

- **Generate.** Run `hatchzip-ctl drive rar-solid`. The helper writes the usual 16-file tree and runs `rar a -r -ma5 -s -m3 -md256k -v1000000b`.
- **Look without touching.** `check --json` exits 0 and leaves every volume as it was.
- **Crash.** `HATCHZIP_STREAM_STEP=400000 HATCHZIP_CRASH_AT=stream-after-punch HATCHZIP_CRASH_AFTER=2`. Exit is nonzero.
- **Between the crash and the resume.** `journal-after-crash.json` has version 20 and a point of kind `rar`. Every volume has its length, its first headers and every byte from the point on; what the journal records as freed reads as zeros and takes no space; the snapshot has the recorded length.
- **Resume.** The same command, without knobs, exits 0.
- **Prove.** The folder of the set is empty and every output file equals its source byte for byte.

## Gotchas

- `HATCHZIP_STREAM_STEP` makes a set this small stream, whether it fits or not. Without it the set is extracted whole and the crash knob never fires.
- This proves one crash point. Every step of a point, volumes of another set, a lost snapshot, damage, less memory and the refusals are `cargo test -p hatchzip --features rar --test rar solid_in_place`.
