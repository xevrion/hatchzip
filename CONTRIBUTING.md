# Contributing to HatchZip

Thank you for your interest in contributing. HatchZip deletes people's archives while it works, so every change is judged first on whether it can lose data, and only then on whether it is faster or nicer.

## Table of contents

- [Before you start](#before-you-start)
- [Contribution terms](#contribution-terms)
- [Development setup](#development-setup)
- [Project structure](#project-structure)
- [Engineering standards](#engineering-standards)
- [Translations](#translations)
- [Documentation style](#documentation-style)
- [Pull requests](#pull-requests)
- [Reporting bugs](#reporting-bugs)
- [Code of conduct](#code-of-conduct)

## Before you start

- **Small, self-evident fixes** (typos, obvious bugs) can be submitted directly as a pull request.
- **New formats, and any change to the journal, the batch order or truncation,** start with an issue describing the approach, so the crash-safety argument is settled before code is written.
- **Testing on systems CI doesn't cover** is as valuable as code: other filesystems (exFAT and FAT32 drives, ReFS, ZFS, network shares), very large archives, slow USB disks.

## Contribution terms

HatchZip is dual licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at the user's option. Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in HatchZip by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.

## Development setup

You need [Rust](https://rustup.rs). The version is pinned in `rust-toolchain.toml` and installs itself on the first build.

```sh
git clone https://github.com/xevrion/hatchzip.git
cd hatchzip
git config core.hooksPath .githooks
```

| Command | Description |
|---|---|
| `cargo run -p hatchzip -- check <archive>` | Show the space plan for an archive |
| `cargo run -p hatchzip -- extract <archive> -o <dir>` | Extract from source. **This deletes the archive.** Work on a copy. |
| `cargo test` | Run all tests |
| `cargo clippy --all-targets -- -D warnings` | Lint; warnings are errors |
| `cargo fmt --all` | Format |
| `cargo deny check`, and again with `cargo deny --features rar check` | Advisories, licenses, sources and the network ban list in `deny.toml`, as CI runs them. Needs [cargo-deny](https://github.com/EmbarkStudios/cargo-deny). |

### Git hooks

| Hook | Checks |
|---|---|
| `pre-commit` | `cargo fmt --check` |
| `pre-push` | Formatting, and clippy on the crates the push changes (the whole workspace when `crates/core` or `Cargo.toml` changes). The test suite runs in CI; run the tests for what you changed before pushing. |

### Test knobs

Debug builds read these environment variables. Release builds ignore them. `HATCHZIP_PASSWORD` and `HATCHZIP_NO_SUPPORT` are user settings, described in the README (`HATCHZIP_PASSWORD` also in `hatchzip --help`).

| Variable | Effect |
|---|---|
| `HATCHZIP_BATCH_ENTRIES=<n>` | Cap batches at `n` entries, to exercise many commits on a small archive |
| `HATCHZIP_CRASH_AT=after-extract` or `after-journal` | Abort the process at that point of a batch |
| `HATCHZIP_CRASH_AT=before-flush` or `mid-flush` | Abort before the files a batch or a compressed stream finished since the last commit or resume point are flushed, or once half of them are; on Windows those are flushed together there, elsewhere nothing is left to flush |
| `HATCHZIP_CRASH_AT=restore-appended` or `restore-written` | Abort `restore` after it appended the new index, or after it also rewrote the 7z start header |
| `HATCHZIP_CRASH_AT=stream-after-sync`, `stream-after-journal` or `stream-after-punch` | Abort at that step of a resume point while a large file is streamed |
| `HATCHZIP_CRASH_AFTER=<n>` | Let that point pass `n` times before aborting |
| `HATCHZIP_REMOVE_AFTER_EXTRACT=<path>`, `HATCHZIP_TRUNCATE_AFTER_EXTRACT=<path>` or `HATCHZIP_REPLACE_AFTER_EXTRACT=<path>` | Remove that extracted file, cut its last byte off, or put another file of the same length in its place, after it is flushed and before it is read back. The path is relative to the output folder, as the file is named at that moment: a streamed file is `<name>.hatchzip-part` at a resume point |
| `HATCHZIP_REMOVE_BEFORE_FLUSH=<path>` | Remove that finished file, relative to the output folder, before its batch or resume point is flushed |
| `HATCHZIP_CHANGE_AFTER=<n>` | Let that file be read back `n` times before changing it |
| `HATCHZIP_STREAM_STEP=<bytes>` | Make a resume point every `<bytes>` of output instead of 256 MiB, and stream every file of at least twice that, even when it would fit whole |
| `HATCHZIP_MISREAD_ONCE=<offset>` | Have the byte at that archive offset come back changed the one time it is read, and as it is every time after |
| `HATCHZIP_FREE_FILE=<path>` | Read the free space in bytes from that file each time it is asked, so a test can free space while a run waits |
| `HATCHZIP_WAIT_POLL_MS=<ms>` | Poll free space that often while a run waits for it, instead of every 5 seconds |
| `HATCHZIP_SNAPSHOT_ONLY=1` | Take all data of the archive, or of the files `pack --remove-sources` removes, for held by a snapshot that the system deletes by itself, and by nothing else |
| `HATCHZIP_SNAPSHOT_WAIT_MS=<ms>` | Wait that long for the space such a snapshot held, instead of 60 seconds |
| `HATCHZIP_NO_PUNCH=1` | Act as if the filesystem couldn't punch holes, as on FAT32 and exFAT |
| `HATCHZIP_IGNORE_CASE=1` | Act as if no folder were known to keep apart names that differ only in case |
| `HATCHZIP_IGNORE_CASE_AT=<path>` | Act so for that one folder, whatever the ones inside it do |
| `HATCHZIP_NORMALIZE_NAMES=1` | Act as if the system normalized names, as macOS does |
| `HATCHZIP_CRASH_AT=pack-after-record`, `-create`, `-start`, `-piece`, `-entry`, `-compress`, `-flush`, `-verify`, `-journal`, `-remove`, `-folder-flush`, `-index`, `-done`, `-rename` or `-rmdir` | Abort `pack --remove-sources` after that step; `HATCHZIP_CRASH_AFTER` and `HATCHZIP_BATCH_ENTRIES` apply as for extraction |
| `HATCHZIP_CRASH_AT=pack-restore-marked`, `-settled`, `-after-index`, `-after-done`, `-named` or `-extracted` | Abort `pack --restore` after that step |
| `HATCHZIP_PACK_TOUCH=<moment>:<how>:<path>` | Change a source while it is packed: at `listed`, `reading`, `flushed`, `verified` or `committed`, `grow`, `shrink`, `replace` or `delete` the file at that path in the folder |
| `HATCHZIP_PACK_FS=network`, `fuse`, `exfat` or `fat` | Act as if the folder were on such a file system; `fat` only applies its 4 GiB limit |
| `HATCHZIP_PACK_FAIL_SAVE=<n>` | Fail a save of the pack's journal after `n` others, once the new journal is written |
| `HATCHZIP_CRASH_AT=pack-finish-after-index`, `-after-done` or `-named` | Abort `pack --finish` after that step |
| `HATCHZIP_CRASH_AT=pack-restore-begun`, `pack-restore-recorded`, `reconcile-removed` or `reconcile-journaled` | Abort `pack --restore` once its extraction has a journal, once a restore without a record has recorded itself, after a file that equals its entry is removed, and once the files in the way are listed |
| `HATCHZIP_APPEAR=<file name>` | Put a file at that entry's path just before `pack --restore` gives its own file the name |
| `HATCHZIP_SWAP_BEFORE_TAKE=<file name>` | Rename `<file name>.theirs` from the same folder over that entry's file after `pack --restore` compared it with the archive and before it takes the file back to go on streaming it |
| `HATCHZIP_ASK_ANYWAY=1` | Let `pack --remove-sources` ask its question without a terminal |
| `HATCHZIP_PACK_ZIP64=1` | Write every ZIP64 field whether needed or not |
| `HATCHZIP_PACK_PANIC=1` | Panic while compressing a ZIP file after its first piece, to check cleanup |
| `HATCHZIP_PACK_CRASH_AFTER=<n>` | Abort `pack` (without `--remove-sources`) before it writes entry `n` |
| `HATCHZIP_STATE_DIR=<dir>` | Keep the extraction record and the support line's record in that folder instead of the user profile. The `verify` skill sets it for every run |
| `HATCHZIP_CORES=<n>` | Plan decoder threads, and the threads `pack` compresses on, as if the machine had `n` cores, as the CI machines do |
| `HATCHZIP_FREE=<bytes>` | Report that much free space, and a disk of that size, for every folder |
| `HATCHZIP_FULL_ABOVE=<n>` | Fail a batch of more than `n` units with a full disk once its files are written |
| `HATCHZIP_JOURNAL_FULL_ABOVE=<n>` | Fail the journal save after a batch of more than `n` units with a full disk |
| `HATCHZIP_JOURNAL_FULL_AT=create` or `held` | With `HATCHZIP_JOURNAL_FULL_ABOVE`, fail when the temporary journal is created instead of at the rename, or only the record of an archive handed over open |
| `HATCHZIP_MAX_TAIL=<bytes>` | Lower the most an archive may hold after its last unit from 1,000,000,000 bytes |
| `HATCHZIP_RESTART_READS=<n>` | End the search for 7z block restart points after `n` reads instead of at its time limit |
| `HATCHZIP_NO_HARD_LINKS=1` | Act as if the drive had no hard links, as on FAT32 and exFAT, so link entries are copied |
| `HATCHZIP_FAIL_LINK_FLUSH=1`, `HATCHZIP_FAIL_LINK_FOLDER_FLUSH=1` or `HATCHZIP_FAIL_OUTPUT_FOLDER_FLUSH=1` | Fail the flush of a link's name, of the folders holding links, or of the output folders created |
| `HATCHZIP_ANDROID_RULES=1` | Apply Android's name and symbolic link rules on this system |
| `HATCHZIP_MISREAD_CACHED=<offset>` | Have the system's cache hold a changed byte at that archive offset, so only a read that goes to the disk sees the real one |
| `HATCHZIP_CACHE_KEPT=1` | With `HATCHZIP_MISREAD_CACHED`, let no read go past the cache, as on a network share |
| `HATCHZIP_HELD_FILE_NUMBERS=lost` or `unknown` | Act as if the file system of an archive handed over open lost file numbers, or could not say |
| `HATCHZIP_HELD_CUT_FAILS=1` | Act as if what serves an archive handed over open refused to cut it |
| `HATCHZIP_HELD_CHANGE_AFTER_CHECK=<offset>` or `journal` | Between the checks before and after a held archive is locked, turn over the byte at that offset, or move the journal's cut on by one byte |
| `HATCHZIP_RAR_FLIP=<volume file name>:<offset>[:<header>]` | Change one byte of a RAR volume once the archive is opened and checked; with `<header>`, write that RAR 5 header's CRC-32 anew |
| `HATCHZIP_RAR_FLIP_RENAME=1` | With `HATCHZIP_RAR_FLIP`, rename a changed copy over the volume instead of writing it in place |
| `HATCHZIP_RAR_SWAP=<volume file name>` | Replace that RAR volume with a copy of the same bytes after its headers are parsed |
| `HATCHZIP_MEMORY_KIB=<n>` | Act as if the computer had that much memory when a solid RAR is opened, whose resume points hold two dictionaries |
| `HATCHZIP_WRITERS_AUTO=<n>` | Give `--writers auto` `n` writers on a system where it has none |
| `HATCHZIP_WRITER_PANIC=<prefix>` | Make a writer panic at every file whose name starts with that prefix |
| `HATCHZIP_WRITER_DRAG=<file name>` | Slow the writer of that file by 20 ms a chunk |
| `HATCHZIP_WRITER_SLOW=<file name>` | Hold the writer of that file back for 300 ms before it names it |
| `HATCHZIP_WRITER_FULL=<file name>` and `HATCHZIP_WRITER_FULL_AFTER=<n>` | Fail the writer of that file with a full disk after `n` chunks, 0 by default |
| `HATCHZIP_PART_APPEARS=<file name>` | Put another program's file at that file's part name just before its writer creates it |
| `HATCHZIP_PIPE_UNSUPPORTED=1` | Linux, extraction from a pipe: act as if unnamed files could not be made in the output |
| `HATCHZIP_PIPE_UNSUPPORTED_BELOW=<path>` | Linux, from a pipe: treat that folder as a mount below the output that takes no unnamed files |
| `HATCHZIP_PIPE_FAIL_FSYNC=1` | From a pipe: fail the flush of each finished file |
| `HATCHZIP_PIPE_LINK_ERRNO=<errno>` | Linux, from a pipe: fail giving a finished file its name with that error number |
| `HATCHZIP_PIPE_LINK_COPY=1` | Linux, from a pipe: copy hard link entries instead of linking them |
| `HATCHZIP_PIPE_TOUCH_SOURCE=<path>` or `HATCHZIP_PIPE_FIFO_SOURCE=<path>` | Linux, from a pipe: add a byte to the file at that output path, or put a FIFO in its place, before links to it are made |
| `HATCHZIP_PIPE_WRITE_DURING_COPY=1` | Linux, from a pipe: write to a link's source while it is copied |
| `HATCHZIP_PIPE_REPLACE_EVICTED=<path>` | Linux, from a pipe: once that output folder is let go, move it aside and make an empty one in its place |
| `HATCHZIP_PIPE_NO_BTIME=1` | Linux, from a pipe: act as if the file system had no birth times |
| `HATCHZIP_SUPPORT_MIN=<bytes>` | Lower the space a run must free before the CLI prints its support line from 5 GB |
| `HATCHZIP_PLACEHOLDER=<file name>` | Have `cleanup` take files and folders of that name for ones whose data is only in the cloud |
| `HATCHZIP_TOUCH_AFTER_COMPARE=<path>` | Add a byte to that file, absolute or relative to the folder compared with, after `cleanup` compared an archive and before it checks that nothing changed |
| `HATCHZIP_TEST_STDERR_IS_TERMINAL=1` | Let the CLI treat standard error as a terminal for the support line |
| `HATCHZIP_INPLACE_LAB=<dir>` | Allow `pack <file> --format zst --remove-sources --yes` on a file in that folder, with `HATCHZIP_STATE_DIR` set to its `state` folder. The folder must hold a file named `hatchzip-inplace-lab`. **It destroys the file.** See [the lab](docs/design/single-file-zstd-lab.md) |
| `HATCHZIP_INPLACE_FRAME=<bytes>` | Input bytes per frame there, instead of 32 MiB |
| `HATCHZIP_INPLACE_CRASH=<step>:<frame>` or `HATCHZIP_INPLACE_FAIL=<step>:<frame>` | Abort, or fail with an I/O error, at that step of the lab run |
| `HATCHZIP_STEP_CRASH=<step>@<file name>@<n>` | Abort after the `n`th flush or rename of that kind in an atomic save, such as `rename@inplace.json@3` |

`HATCHZIP_NO_READ_BACK=1` is the one switch release builds honour. It turns off the read back of extracted files before the archive is cut, leaving only a check that each file is there with its length, and the CLI warns on every run while it is set. It is for finding out whether the read back is what stops or slows a run, not an option, so no front end offers it. When a file changes on disk after it was written and cannot be put back, the engine's error names it as the way to finish the entry with the changed bytes left in it. [docs/how-it-works.md](docs/how-it-works.md) describes the read back.

The tests themselves read a few more, set by hand or by a test for the child process it starts:

| Variable | Effect |
|---|---|
| `HATCHZIP_EXPECT_PUNCH=1` | Fail the unit tests if the temporary folder cannot punch holes or keep names apart by case, instead of skipping. CI sets it |
| `HATCHZIP_GUI_SHOTS=<dir>` | Save every state the GUI tests pass through as a PNG, in light and dark |
| `HATCHZIP_TRANSLATION_SHOT=<file>`, `HATCHZIP_TRANSLATION_EMPTY_SHOT=<file>` or `HATCHZIP_TRANSLATION_SHOTS=<dir>` | Save the translation tests' windows as PNGs |
| `HATCHZIP_RAR_SAMPLE_DIR=<empty folder>` | Where the ignored test `write_sample_trees` in `crates/cli/tests/rar.rs` writes the trees the RAR fixtures are made from |
| `HATCHZIP_RAR_TEST_OTHER_FILESYSTEM=<dir>` | Run the kept RAR volume tests with a folder on another file system there |

### Testing against a nearly full disk

On Linux, an unprivileged user can create a tiny private filesystem to watch HatchZip work where `unzip` fails:

```sh
mkdir -p /tmp/hz && unshare -rm sh -c '
  mount -t tmpfs -o size=220m tmpfs /tmp/hz &&
  cp big.zip /tmp/hz/ &&
  ./target/release/hatchzip extract /tmp/hz/big.zip --keep-free 5MB -y'
```

## Project structure

The workspace has two crates: `crates/core` (`hatchzip-core`, the engine as a library) and `crates/cli` (`hatchzip`, the command). Front ends only talk to the engine through `session` and `engine`.

| Path | Contents |
|---|---|
| `crates/core/src/session.rs` | Opening an archive fresh or half extracted, the space plan, starting a run; shared by every front end |
| `crates/core/src/extracted.rs` | Finding archives that are already extracted and comparing them byte for byte, for `cleanup` |
| `crates/core/src/restore.rs` | Turning a half-extracted archive back into a normal one, and undoing an interrupted restore |
| `crates/core/src/engine.rs` | Format-independent planning, batch extraction, commit and truncation |
| `crates/core/src/journal.rs` | The journal and the saved tail |
| `crates/core/src/archive/mod.rs` | The `Format`, `Worker` and `Sink` interface every format implements, format detection, path safety |
| `crates/core/src/archive/storage.rs` | One file or a split set, the reader that serves the saved tail, and the only code that shrinks or deletes archive bytes |
| `crates/core/src/archive/{zip,sevenz,tar}.rs` | One file per format: list its units, decode one |
| `crates/core/src/archive/targz.rs` | `.tar.gz`: one unit decoded front to back, the tar parser and its resume points |
| `crates/core/src/archive/resumable.rs` | Decoders that restart mid-stream: stored data, raw deflate, gzip members |
| `crates/core/src/platform/` | Everything that differs between Linux, macOS and Windows |
| `crates/core/src/pack/` | `pack`: the folder walk and its refusals, the ZIP writer, `threads.rs` and `files.rs` for compressing on several threads, and `remove.rs` and `journal.rs` for a pack that removes its sources |
| `crates/core/src/fsutil.rs` | Free space, atomic writes, timestamps |
| `crates/cli/src/cli.rs` | Command line definition, help text and exit codes; also the source of the completions and man page |
| `crates/cli/src/main.rs` | Commands, the space report, confirmation and progress display |
| `crates/cli/tests/extract.rs` | ZIP end to end tests, including the crash tests |
| `crates/cli/tests/formats.rs` | 7z, tar and split archives through the same checks |
| `crates/cli/tests/streaming.rs`, `crates/cli/tests/targz.rs` | Freeing space inside a large file and inside a `.tar.gz`, killed at every step of a resume point |
| `crates/cli/tests/cli.rs` | Exit codes, quiet mode, listing, completions and man page |
| `crates/cli/tests/damaged.rs` | `--skip-damaged`: archives damaged at chosen offsets, with and without the flag, crashed and resumed |
| `crates/cli/tests/wait_for_space.rs` | `--wait-for-space`: waiting, resuming, giving up and Ctrl+C, with the free space faked by a file |
| `crates/cli/tests/restore.rs` | `restore` for every format, checked by independent readers and the real `unzip`, `7z` and `tar` |
| `crates/cli/tests/pack.rs`, `crates/cli/tests/pack_remove.rs` | `pack`: the round trip, and a pack that removes its sources killed at every step, resumed and restored |
| `crates/cli/tests/cleanup.rs` | `cleanup`: identical in every format, and every reason an archive is not vouched for |
| `docs/` | [How it works](docs/how-it-works.md), [format notes](docs/formats.md) |

### Adding a format

A format is one file in `crates/core/src/archive/` that parses the archive into units (each with the offset it starts at and the files it holds) and decodes one unit on request. The engine does everything else: batching, the space check, the journal, crash safety, truncation. A new format needs its own section in `crates/cli/tests/formats.rs`, including `crash_and_resume`, and the archives it is tested with should come from the format's own tools as well as from a Rust writer.

## Engineering standards

### Never lose a file

- The order in [How it works](docs/how-it-works.md#one-batch) is the core invariant: the journal never claims a file before it is durable, and the archive is never truncated past an entry the journal doesn't claim.
- A change that touches extraction, the journal or truncation must keep `resumes_after_a_crash_at_any_point` passing, and must add a crash point if it introduces a new step.
- A pack that removes its sources follows the same rule with a source in the place of the archive: no file is removed before its bytes are compared with the archive and journaled. A change to `pack/remove.rs` must keep `crates/cli/tests/pack_remove.rs` passing, add a crash point for a new step, and never remove a file on a path no test runs.
- Anything that can be refused should be refused before the archive is touched, never halfway through.

### Measured claims

Every figure in the README and docs was measured on real hardware. Changes that affect speed must include before and after numbers in the pull request, with the hardware. "Not measured" is an acceptable entry; an estimate is not.

### Operating systems

- Everything that differs between systems lives in `crates/core/src/platform/`, one file per system providing the same items. No `cfg(target_os)` or `cfg(windows)` outside it.
- CI runs the full test suite on Linux, macOS and Windows.

### Rust

- `cargo clippy --all-targets -- -D warnings` clean and `cargo fmt --all` formatted.
- `anyhow` for errors, with context on anything touching the filesystem. Error messages tell the user what happened and what to do next.
- Comments explain why, not what.

## Translations

Translations of the desktop app are very welcome, and a new language needs no code beyond two lines. [crates/gui/translations/README.md](crates/gui/translations/README.md) walks through adding one: copy a catalog, set its language and plural rule, translate, run `cargo test -p hatchzip-gui --test catalog`, and open a pull request. Fixes to an existing translation are welcome from native speakers too.

When you change the app's text, mark it with `@tr()` and update every catalog in the same pull request; the test lists what's missing. The command line stays in English.

## Documentation style

- Clear, neutral, professional English, sentence case headings, no first person in the README and docs.
- No em dashes and no unicode arrows anywhere: code, comments, commit messages, docs.

## Pull requests

- Commit messages and pull request titles follow [Conventional Commits](https://www.conventionalcommits.org): `fix(journal): ...`, `feat: ...`, `docs: ...`. Pull requests are squash merged, so the title becomes the commit on `main`.
- One logical change per pull request.
- New functionality comes with tests of it in the automated suite that `cargo test` runs: end to end tests in `crates/cli/tests/`, or unit tests next to the code.
- Fill in the pull request template, including how the change was verified.
- Paste the output of the verify skill's drive step (`.claude/skills/verify/SKILL.md`) in the description, or say which feature you could not drive and why.
- Leave [CHANGELOG.md](CHANGELOG.md) alone; the maintainer adds each user-visible change to its Unreleased section.

## Reporting bugs

Use the [bug report form](https://github.com/xevrion/hatchzip/issues/new/choose). If an extraction failed midway, keep the `.hatchzip`, `.hatchzip-tail` and `.hatchzip-folders` files next to the archive: they are needed to resume, and they help diagnose what happened.

## Code of conduct

This project follows its [Code of Conduct](CODE_OF_CONDUCT.md).
