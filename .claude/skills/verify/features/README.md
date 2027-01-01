# HatchZip verification map

This directory is the maintained source for verifying the user-facing behavior of the `hatchzip` command. Read the index before driving, then use the matching feature file as the recipe.

## Baseline preconditions

- Build once with `hatchzip-ctl launch`, with `CARGO_TARGET_DIR` pointing at a scratch directory outside the repo.
- Run `hatchzip-ctl doctor` and require `"ok": true`. A stale binary fails it.
- Every drive generates its own source files and archive in `<scratch>/runs/`. Never point `hatchzip extract` at an archive you did not generate in this run: it deletes it.
- Extraction records go to a `HATCHZIP_STATE_DIR` inside the run directory, so the real profile is untouched.

## Driving conventions

- Start every recipe from an empty run directory; the helper makes one per drive.
- Run `hatchzip-ctl drive <feature>`. The helper runs the exact commands each feature file lists.
- Treat flags literally. `--keep-free 1MB` keeps the run small and is required on a nearly full scratch disk.
- Crash proofs use the debug-build knobs `HATCHZIP_BATCH_ENTRIES`, `HATCHZIP_CRASH_AT` and `HATCHZIP_CRASH_AFTER`. Release builds ignore them.
- Do not remove proof artifacts during cleanup.

## Proof and skip reporting

- Capture the command, its exit code, stdout, stderr and the environment knobs used.
- Extraction proof includes the archive's sha256 before, a read-only check that it was untouched by `list`, `check` and `test`, and its absence after.
- Output proof is a byte for byte comparison with the generating files and a sha256 manifest of both trees.
- Record the feature ID with every artifact (it is in the artifact directory name).
- Report an unreachable path with the attempted command and the unmet precondition (for example no `7zz`).
- Do not report a skipped format as verified through a different one.
- State what a macOS run cannot cover: Linux `syncfs` and hole punching, Windows locks and flushes. CI covers those.

## Feature entry contract

Each feature file starts with an H1 title and one paragraph describing the user-visible behavior. It then uses exactly four H2 sections in this order.

1. `Sub-features` lists short IDs with one line for each behavior.
2. `How to get to it (user POV)` lists every user entry point.
3. `Driving it with hatchzip-ctl` starts with `Preconditions:` and uses labeled bullets that pair each user action with an exact command and observable result.
4. `Gotchas` lists traps that can waste or invalidate a verification run.

## Features

- [Extract a DMG](./dmg-extract.md) checks a sealed APFS volume and that the image stays intact.
- [Watch a download folder](./watch.md) covers incomplete downloads, extraction and restart.
- [Edit a ZIP](./zip-edit.md) covers a crash, cleanup, replacement and extraction.
- [Extract a ZIP in place](./zip-extract.md) covers list, check, test, extract and the archive's removal for a ZIP.
- [Extract a 7z with solid blocks](./7z-solid-extract.md) covers a multi-block 7z, the one format where block size sets the space cost.
- [Extract a tar in place](./tar-extract.md) covers a plain tar, which has no index and is cut at its truncation point.
- [Skip after an edit](./skip-existing-edit.md) checks that a resumed extraction preserves both files.
- [Resume after a crash](./resume-after-crash.md) covers a killed extraction continued by running the same command.
- [Pack and remove sources](./pack-remove-sources.md) covers `pack --remove-sources`, which destroys a folder instead of an archive.
- [Compress one file with Zstandard](./pack-zst.md) checks that the source stays intact and extraction reproduces its bytes.
- [Pack an encrypted 7z](./pack-7z-password.md) covers `pack --format 7z --keep-source --encrypt`: hidden names, 7-Zip and HatchZip opening it with the password only, and missing or wrong passwords refused untouched.
- [Split archive across drives](./split-across-dirs.md) covers `--parts`: a `.7z.001` set and a split ZIP with half their parts on a second drive, a crash and resume, and a missing part that leaves everything untouched.
- [Extract a tar from standard input](./tar-stdin.md) covers `extract -` for every tar format, a run killed mid-file and its rerun, and a ZIP refused.
- [Pack a folder from the app, interrupted and continued](./gui-pack-resume.md) covers the desktop app's Pack screen removing files, killed mid-run and continued. Built with `launch --gui`.
- [Pick the parts of a split archive from another drive in the app](./gui-split-parts.md) covers the app asking for a 7z `.001` part and a split ZIP's `.zip` kept on a second drive, a cancelled dialog, the per-drive plan, a stray part, and a run killed and resumed. Built with `launch --gui`.
- [Read ZIP names in another encoding from the app](./gui-name-encoding.md) covers the contents view's File name encoding list: detected, picked, used by the extraction, absent for UTF-8 names. Built with `launch --gui`.
- [Free space inside one 7z solid block](./7z-solid-single-block.md) covers a default 7-Zip archive of one LZMA2 block, streamed, killed after the first punched point, resumed.
- [Go past a damaged file in a RAR](./rar-skip-damaged.md) covers `--skip-damaged` on a RAR 5 file and volume set the helper writes, stopped without the flag, and crashes before and at the damaged file's commit. Built with `launch --features rar`.
- [Tar hard links made as copies, and a stray part after a split tar](./tar-links-and-stray-part.md) covers the copy a hard link becomes without hard links, next to a file at its part name, and a `.tar.001` set with an unrelated `.005`.
- [RAR 5 hard links and file copies](./rar-links.md) checks containment and resumes after both references are journaled.

- [Extract a RAR in place](./rar-extract.md) covers a stored RAR 5 file and a volume set the helper writes, each extracted with every volume removed. Built with `launch --features rar`.
- [Free a solid RAR as it is extracted](./rar-solid.md) covers a solid RAR 5 set RAR writes, killed right after a resume point is punched, what is on disk then, and the resume. Needs `rar`. Built with `launch --features rar`.
- [Extract a compressed tar in place](./tar-compressed-extract.md) covers `.tar.gz`, `.tar.bz2`, `.tar.xz` in blocks and `.tar.zst` in frames, each extracted with the archive removed.
- [Find archives that are already extracted](./cleanup-report.md) covers `cleanup`: archives extracted by other tools found identical, one changed byte found, and nothing on disk changed.
- [Extract an archive held open](./held-extract.md) covers `session::open_held`: an archive renamed away right after opening, extracted through the open file, kept or in place; a stopped run refused for another file and resumed for the same one. Built with `launch --held`.
- [Convert an archive into a ZIP](./convert.md) covers `convert` for a ZIP, a 7z in solid blocks, a `.tar.gz` and a RAR set, a kill between the halves and inside the pack, and `--restore`.

## Not mapped yet

Crashes inside a compressed tar, compressed RAR, split archives in one folder, `--only`, `--skip-damaged` for ZIP and 7z, `--salvage`, `restore`, `pack --restore` and `--finish`, extraction passwords and ZIP pack passwords, and the rest of the desktop app. Their tests are listed in the Test budget of `../SKILL.md`; a change there has no driver yet, so add a feature file and a driver in `bin/hatchzip-ctl` with the change.
