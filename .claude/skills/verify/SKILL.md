---
name: verify
description: Prove a HatchZip change works with real evidence. HatchZip is a Rust CLI and desktop app that extracts archives in place and deletes the archive as it goes. Use this to build the CLI once, generate throwaway archives, run the real binary on them, compare the output byte for byte and keep the proof, or to pick the narrowest tests for a change. Reach for it before calling any change to extraction, the journal, storage, pack or a format "done".
---

# Verify HatchZip

The surface is the `hatchzip` command (`crates/cli`). The engine is `crates/core`; the desktop app (`crates/gui`, Slint) sits on the same engine. Read `AGENTS.md` first; its rule applies here: a behavior is not finished until it ran for real, a real archive extracted, the output compared byte for byte, the crash tests passing.

**Never run `extract` on an archive you cannot recreate. It deletes it.** The helper below only works on archives it generates in a scratch dir, and has no argument that takes a path from you. Do not hand-run `hatchzip extract` on anything else.

All helper paths are relative to the repo root (or worktree root). Run them as `.claude/skills/verify/bin/hatchzip-ctl <subcommand>`. Every subcommand prints one JSON object, has `--help`, and the ones that remove things have `--dry-run`.

## Launch

For a CLI there is no server. Launch builds the binary once; each drive starts its own process in its own scratch dir.

```sh
export CARGO_TARGET_DIR=<scratch dir outside the repo>/hz-target   # keeps target/ out of the repo and out of other agents' way
.claude/skills/verify/bin/hatchzip-ctl launch            # cargo build -p hatchzip -j2 (debug)
```

- Ready means JSON with `"ok": true` and a `binary` path. It is a debug build on purpose: the crash and batch knobs (`HATCHZIP_CRASH_AT`, `HATCHZIP_BATCH_ENTRIES`, ...) only exist in debug builds.
- The repo pins Rust 1.95 in `rust-toolchain.toml`. A `cargo` on PATH can be a plain symlink to the stable toolchain, which ignores the pin (on one machine it built with 1.99.1). The helper puts the pinned toolchain first on PATH itself (`rustup which cargo` run in the repo) and reports `rustc` in the launch JSON. For hand-run `cargo` commands, git hooks and commits, do the same: `export PATH="$(dirname "$(rustup which cargo)"):$PATH"` from inside the repo.
- Build only once per change. Rerun `launch` after you edit `crates/core/src` or `crates/cli/src`; `doctor` tells you when the binary is stale.
- The machine is often heavily loaded. `-j2` is the default and stays. Do not build the GUI crate just to verify engine work.
- Teardown: see Cleanup. `launch --dry-run` shows the command and paths without building.
- The desktop app: `launch --gui` builds `crates/gui/examples/pack_drive.rs`, `parts_drive.rs` and `names_drive.rs` instead, which runs the real main window on Slint's testing backend, so no window opens. The `gui-*` features drive it; the CLI binary is not needed for them.
- An archive handed over open: `launch --held` builds `crates/core/examples/held_drive.rs`, which the `held-*` features drive in place of the CLI.

## Doctor

Read-only. Run it first, and again whenever something looks off.

```sh
.claude/skills/verify/bin/hatchzip-ctl doctor
```

It checks: binary exists and runs, binary is newer than every `.rs` source, target dir is outside the repo, Rust 1.95 is the active toolchain, git HEAD, `zip` / `7zz` / `unzip` availability, free temp space, machine load, leftover run dirs. Exit 0 means worth driving. A missing `7zz` makes only the 7z features unavailable (reported as blocked, exit 2), not the others.

## Drive

```sh
.claude/skills/verify/bin/hatchzip-ctl drive <feature>
```

Features (recipes in `features/`, index in `features/README.md`):

| Feature | What it proves |
|---|---|
| `zip-extract` | ZIP written by Info-ZIP `zip`, extracted in place, archive gone, output identical |
| `7z-solid-extract` | 7z with several solid blocks (`-ms=1m`), same checks |
| `tar-extract` | tar, same checks |
| `resume-after-crash` | Process aborted after the journal write, same command resumes, output identical |
| `pack-remove-sources` | `pack --remove-sources` removes the folder's files only after they are in a ZIP that independent readers accept |
| `pack-7z-password` | `pack --format 7z --keep-source --encrypt` hides names and data behind the password; 7-Zip and HatchZip open it with the password only, and missing or wrong passwords leave the archive untouched |
| `split-across-dirs` | `--parts`: a `.7z.001` set and a split ZIP with half their parts on a second drive (a disk image on macOS) are extracted, every part freed on its own drive, the space check counts only the destination's drive; a crash resumes; a missing part leaves every part untouched |
| `tar-stdin` | `cat a.tar.gz \| hatchzip extract -` (and .tar, .tar.bz2, .tar.xz, .tar.zst) output identical; a run killed mid-file is rerun and touches no file that was there; a piped ZIP is refused with nothing written; a long-name or pax record over 1 MiB is refused before it is read, with a small peak RSS |
| `gui-pack-resume` | The desktop app's Pack screen, removing files: killed after a batch is journaled, opened again, continued into a ZIP that `unzip -t` reads with every byte matching. Needs `launch --gui` |
| `gui-split-parts` | The desktop app asks for the part of a `.7z.001` set and of a split ZIP kept on a second drive, uses the one picked, frees every part, counts space per drive; a cancelled dialog and a stray part leave every file untouched; a run killed partway resumes without asking. Needs `launch --gui` |
| `gui-name-encoding` | The desktop app's contents view shows the encoding a ZIP's unflagged names were read in (CP932, CP437), a pick reads them again, the extraction writes those names byte for byte, and UTF-8 names show no list. Needs `launch --gui` |
| `rar-skip-damaged` | `--skip-damaged` on a RAR 5 file and volume set the helper writes: the damaged file saved as `.damaged` and listed, the rest byte for byte, exit 6, a stopped run continued with the flag, crashes before and at the damaged file's commit resumed, and the same save with no stable file numbers (content-based volume identity). Needs `launch --features rar` |
| `7z-solid-single-block` | A default `7zz -mmt4` archive of one LZMA2 block is streamed: killed after the first punched point, the journal, the freed space and the untouched rest are checked, then the same command resumes and every byte is compared |
| `tar-links-and-stray-part` | A tar hard link made as a copy (`HATCHZIP_NO_HARD_LINKS=1`, the FAT32 and exFAT path) leaves a file already at its `.hatchzip-part` name as it was and stops; replaces an unfinished copy there and makes the link once that file is moved; a `.tar.001` set with an unrelated `.005` is refused untouched, then extracted without it |
| `rar-extract` | A stored RAR 5 file and a set of 1 MB volumes the helper writes, extracted in place, every volume gone, output identical. Needs `launch --features rar` |
| `rar-solid` | A solid RAR 5 set RAR writes is freed from the front: killed after its third punched point, the journal, the freed space, each volume's first headers and the untouched rest are checked, then the same command resumes and every byte is compared. Needs `launch --features rar` and `rar` |
| `tar-compressed-extract` | `.tar.gz`, `.tar.bz2`, `.tar.xz` (1 MiB blocks) and `.tar.zst` (1 MiB frames), same checks; a format whose `xz` or `zstd` is missing is skipped and named |
| `cleanup-report` | `cleanup` on a ZIP, a 7z and a tar extracted by `unzip`, 7-Zip and `tar`: each is identical, each is different once one byte of a file is changed, and no file is changed by looking |
| `held-extract` | An archive opened, renamed away at once and extracted through the open file (`session::open_held`, as Android does): kept byte for byte, and in place, emptied through the handle; a run killed in place is refused when handed a copy, with nothing touched, and resumed when handed the same file, with a decoy at the old name untouched. Needs `launch --held` |
| `convert` | `convert` turns a ZIP, a 7z in solid blocks, a `.tar.gz` and (with `launch --features rar`) a RAR set into a ZIP that `unzip -t` and Python's `zipfile` read, every file byte for byte, nothing else left; a kill between the halves and one inside the pack resume; `--restore` after a kill in the pack gives every file back |

What every drive does: creates `<scratch>/runs/<feature>-<stamp>-<pid>/` (marker file inside), generates a deterministic source tree (text, random bytes, zeros, an empty file, nested folders, 16 files, about 3.5 MB) and an archive from it, runs the real binary on that archive, compares every output file with its source using `filecmp` (not hashes alone), and checks the archive and its `.hatchzip*` progress files are gone. Runs set `HATCHZIP_STATE_DIR` into the run dir so your real profile record is never touched.

The helper covers the happy paths and one crash. For a new format, a new crash point or a new refusal, add a feature file and a driver in `bin/hatchzip-ctl` rather than hand-running commands. If the change area is not covered by any feature, say so in your report; do not claim a neighbouring feature proves it. A skipped feature is reported as skipped, with the unmet precondition.

When a drive fails: read `evidence_dir/transcript.txt`, which has every command, its environment knobs, exit code, stdout and stderr. Do not retry until the cause is understood.

## Evidence

Every drive writes to `<repo>/.verify-artifacts/<YYYY-MM-DD>-<feature>/` (gitignored; a repeat run the same day gets `-2`, `-3`):

- `result.json`: pass/fail, every check with its detail, every command with exit code, stdout, stderr and the environment knobs used, HEAD and binary version.
- `transcript.txt`: the same commands as a readable log.
- `source-manifest.txt` and `output-manifest.txt`: sha256 of every file before and after.
- `list.json` and `check.json` (extract features): `hatchzip list --json` and `check --json` of the generated archive.
- `journal-after-crash.json` and `partial-output-manifest.txt` (resume feature): the saved state between the crash and the resume.

Proof standards:

- Exercise the real command path. No test-only endpoints; the only non-user inputs are the documented debug-build env knobs, and a crash proof records which ones.
- Capture the action and the resulting state: the command, its exit code, the output tree and the archive's disappearance, not just "exit 0".
- Verify side effects: the archive and its `.hatchzip`, `.hatchzip-tail`, `.hatchzip-folders` files are gone after a clean finish, and present after a crash.
- Compare byte for byte against the files the archive was generated from. A count of files is not proof.
- State what you did not verify. Windows and Linux behavior (`syncfs`, hole punching, mandatory locks) is not covered by a macOS run, and only CI runs those.
- `hatchzip-ctl evidence` lists the proof directories with their pass counts; paste the `result.json` checks into your report or PR.

## Cleanup

```sh
.claude/skills/verify/bin/hatchzip-ctl cleanup --dry-run
.claude/skills/verify/bin/hatchzip-ctl cleanup --build      # also removes the cargo target dir launch built
```

- Removes only run dirs that hold the helper's marker file, and with `--build` only a directory containing `CACHEDIR.TAG` that is not the repo or a parent of it. It never touches `.verify-artifacts/`.
- There is no server to stop. If you started a background build yourself, kill it by PID, never `pkill -f`.
- When you are done, `rm -rf` the exact scratch `CARGO_TARGET_DIR` you used if `cleanup --build` did not (disk is tight; the build is rebuildable).
- After cleanup, run `hatchzip-ctl evidence` and confirm your proof directory is still listed.

## Helpers

- `bin/hatchzip-ctl launch | doctor | drive <feature> | evidence | cleanup`: the only helper. Env: `CARGO_TARGET_DIR` (build dir), `HATCHZIP_VERIFY_SCRATCH` (scratch root, default `$TMPDIR/hatchzip-verify-<uid>`). Needs Python 3.9 or newer. Standard library only.
- Exit codes: 0 ok, 1 failed check or error (JSON `error` and `next` say what to do), 2 blocked by a missing tool.
- HatchZip's own exit codes (from `hatchzip --help`): 0 ok, 1 failure with progress saved, 2 bad command line, 3 not enough space, 4 damaged archive, 5 password, 6 finished past damaged entries, 130 paused.

## Test budget

Run the narrowest tests that cover the change, always with `-p <crate>` and `-j2`, and a test-threads cap if the machine is loaded. A guard hook may deny test runners while the load is high: wait and retry, never bypass it. The full suite is for CI and the final pre-merge run only (`cargo test --workspace --locked --no-fail-fast`, plus clippy `cargo clippy --all-targets --locked -- -D warnings` and `cargo fmt --all --check`).

| Change area | Run |
|---|---|
| `crates/core/src/archive/{zip,sevenz,tar,targz,...}.rs`, a format | `cargo test -p hatchzip-core -j2 archive::`, then `cargo test -p hatchzip -j2 --test formats` (and `--test targz`, `--test tarxz`, `--test tarbz2`, `--test tarzst` for those formats, `--test sevenz_stream` for `sevenz.rs`, `sevenz_walk.rs` and `lzma2.rs`). Then `drive` the matching feature. |
| `engine.rs`, `journal.rs`, `session.rs`, `restore.rs`, `archive/storage.rs` (crash safety) | `cargo test -p hatchzip -j2 --test extract` (must keep `resumes_after_a_crash_at_any_point` passing), `--test streaming`, `--test restore`, `--test journal`, `--test keep`, and `cargo test -p hatchzip-core -j2 --test held` for an archive handed over open. Then `drive resume-after-crash`, and `drive held-extract` after `launch --held`. A new step needs a new crash point. |
| `crates/core/src/pack/` (including `remove.rs`) | `cargo test -p hatchzip -j2 --test pack --test pack_remove --test pack_7z_password`. Then `drive pack-remove-sources` and `drive pack-7z-password`. |
| `crates/core/src/convert.rs`, `crates/cli/src/convert.rs` | `cargo test -p hatchzip -j2 --test convert`, and `--test pack_remove` when `pack/remove.rs` changed. Then `drive convert`. |
| `crates/core/src/extracted.rs`, `Job::compare_all`, `Format::accounted` | `cargo test -p hatchzip -j2 --test cleanup`, and `cargo test -p hatchzip -j2 --features rar --test disc_images --test rar --test crafted cleanup`. Then `drive cleanup-report`. |
| `crates/core/src/stream.rs` (`extract -`) | `cargo test -p hatchzip-core -j2 stream::`, then `cargo test -p hatchzip -j2 --test stdin`. Then `drive tar-stdin`. |
| `crates/core/src/platform/` | `cargo test -p hatchzip-core -j2 platform::` on this OS only. The other OSes are CI's. No `cfg(target_os)` outside this folder. |
| `crates/cli/src` (flags, output, exit codes) | `cargo test -p hatchzip -j2 --test cli`, plus the end to end test file for the command you touched. Then `drive` a matching feature. |
| Volumes picked from several folders (`Storage::open_selected_volumes`, `selected_volumes_space`, `--parts`) | `cargo test -p hatchzip-core -j2 archive::storage`, `cargo test -p hatchzip -j2 --test across_folders`, and `cargo test -p hatchzip-core -j2 --features rar --test kept_rar_volumes` for the RAR sets that share the code. Then `drive split-across-dirs`. |
| `crates/gui` (Slint, translations) | `cargo test -p hatchzip-gui -j2 --test catalog` for any `@tr()` change (every catalog in `crates/gui/translations/` must be updated), `--test ui` for UI logic. Do not launch the app window. For the Pack screen (`src/pack.rs`, `ui/pack.slint`), also `launch --gui` and `drive gui-pack-resume`. For the parts prompt (`PartSelection` in `src/main_window.rs`), `--test parts`, then `launch --gui` and `drive gui-split-parts`. |
| Docs, README, site only | No tests. Check numbers were measured and paste the measurement. |

Add `-- --test-threads=2` to any of these when load is above the core count. Before pushing, the repo's pre-push hook runs fmt, clippy and the whole suite; that is the one place the full suite runs locally, and it is slow.

## Land your own work

This skill was written for the repo's PR flow: conventional commit titles (`fix(journal): ...`, `docs: ...`), no em dashes or unicode arrows anywhere, no AI attribution. State in the PR which feature you drove and paste the check list from `result.json`.
