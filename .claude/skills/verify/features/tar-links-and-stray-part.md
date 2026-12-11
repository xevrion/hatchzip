# Tar hard links made as copies, and a stray part after a split tar

Where a drive has no hard links (FAT32, exFAT), a tar's hard link is made as a copy written under `<name>.hatchzip-part` and renamed. A file already at that name is removed only when it holds the start of the target, which is what a run stopped partway through the copy leaves. Any other file there, such as one another extraction into the same folder is writing, is never removed or written to: the run stops with progress saved and names it. A `.tar.001` set holds only zeros after its last entry, so a file named like a further part that starts there and holds anything else, or more than 1 MiB and 1024 bytes after the last entry, is refused before anything is touched.

## Sub-features

- `tar-link-copy-part-taken` resumes a crashed run with hard links turned off and a file at the link's part name: exit 1, the file unchanged, the link not made.
- `tar-link-copy` resumes again once that file is moved and the start of the target is put there instead, as an unfinished copy: that one is replaced, the link is a copy with its own inode, the output equals the source byte for byte.
- `tar-split-stray-part` refuses `check` and `extract` of a `.tar.001` to `.004` set with a 10 byte `.005` next to it, every file unchanged, then extracts the set once `.005` is moved.

## How to get to it (user POV)

- Extract a tar with hard links onto a FAT32 or exFAT drive: `hatchzip extract <archive>.tar -o <dir> -y`.
- Run `hatchzip check` or `hatchzip extract` on `game.tar.001` with an unrelated `game.tar.005` in the same folder.

## Driving it with hatchzip-ctl

Preconditions:

- `hatchzip-ctl doctor` reports `"ok": true` with a debug build: the copy path is reached on APFS through the debug knob `HATCHZIP_NO_HARD_LINKS=1`, which makes every hard link fail as it does on FAT32.

- **Generate.** Run `hatchzip-ctl drive tar-links-and-stray-part`. The source tree gets a second name for `data/random2.bin`, which Python's `tarfile` stores as a hard link.
- **Crash.** `extract` with `HATCHZIP_BATCH_ENTRIES=2 HATCHZIP_CRASH_AT=after-journal HATCHZIP_CRASH_AFTER=1`. Nonzero exit, archive and journal kept.
- **Take the part name.** Write a file at `out/data/random2.copy.bin.hatchzip-part`, then resume with `HATCHZIP_NO_HARD_LINKS=1`. Exit 1, stderr names the file, its bytes unchanged, no link.
- **Free it.** Move that file away, write the first 300,000 bytes of the target at the part name, resume again. Exit 0, archive gone, the link a copy, no part file, the output identical to the source.
- **Stray part.** Split a tar of the same tree into four `game.tar.00N` parts and write `game.tar.005`. `check` and `extract` exit 1 with "is named as a part" and "holds data after the tar's end"; every sha256 unchanged, no output. Move `.005` away and extract: exit 0, every part gone, output identical.

## Gotchas

- Without `HATCHZIP_NO_HARD_LINKS` the link is a real hard link and the copy path never runs. A release build ignores the knob.
- The link entry is made after every file, so the crash must come before the end for the resume to reach it.
- A part after the last entry that holds only zeros is the tar's end blocks and record padding, and belongs to the set. An empty part holds nothing to lose and is taken too. Only a part with other bytes, or one running more than 1 MiB and 1024 bytes past the last entry, is refused.
