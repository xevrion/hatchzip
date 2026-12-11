# Batched flushes for `extract -`

Status: design for review. No code yet.

`hatchzip extract -` (`crates/core/src/stream.rs`) writes each tar entry to `NAME.hatchzip-pipe`, calls `sync_all` on it, then renames it with no-replace. On macOS `sync_all` is `F_FULLFSYNC`, so 2,000 files of 100 B take about 8.5 s. Batching the flush took that to 0.43 to 0.87 s with identical output, measured in #351's history (release builds, macOS 27.0, `.verify-artifacts/2026-12-11-pipe-bench/measurements.txt`, sections 5 to 7). #351 shipped without batching because each concurrency design tried there opened new holes. This document picks a model first.

## 1. The guarantee

1. **Whole under its final name.** After a crash, a kill or a power cut, every file under an entry's final name has all of its bytes. A name may be missing after a power cut; a rerun writes it again.
2. **Nothing a person has is removed or replaced.** A run removes or renames only paths it created itself during that run. Anything else at a path it needs is kept and listed, as `extract -` does today.

Both hold whatever else is writing to the output folder at the same time: another `extract -`, an older HatchZip, or a person.

## 2. Concurrency model: own names only

Concurrent runs into one folder are allowed. Two runs cannot interfere, because neither can see or reach the other's work in progress. Nothing has to be detected, and nothing is locked.

**Rules**

- **R1. Private part names.** A run picks a random 64-bit id at start. A file is written to `.hatchzip-pipe-<16 hex digits>` (a fresh id per file, from the run's random generator) in the folder its entry goes to. The part is created with `create_new_no_follow` (`O_EXCL`, no link followed). If the name is taken, the run picks another id; it never removes what is there. The name is fixed at 31 bytes and does not grow with the entry's name.
- **R2. A run touches only its own paths.** Every part's path and open handle is kept in memory from creation until it is renamed or removed. A run never removes, renames or opens for writing any path it did not create in this run. Nothing is matched by pattern. The rule that a rerun removes a leftover `NAME.hatchzip-pipe` goes away.
- **R3. Durable, then named.** A part gets its final name only after the flush that covers it has returned (section 3). Publishing uses `rename_no_replace`. If the name is taken (`AlreadyExists`), the entry is kept: the existing file stays as it is, the run removes its own part, and the path is listed with the kept ones. Any other rename failure is an error, not a keep. This includes Windows' flush of the new name after `MoveFileExW`: the data was already flushed, so the file is whole, but the run reports the error.
- **R4. The handle is the file.** On Windows the rename goes through the open handle (`SetFileInformationByHandle`, `FileRenameInfo`, `ReplaceIfExists = FALSE`; the part is opened with `DELETE` access). On Unix there is no rename by descriptor. Just before the rename, the run compares `lstat(part)` with `fstat(fd)` (device and inode), and again on the final name just after. A mismatch stops the run with an error naming both paths. That only happens if something outside HatchZip replaced a hidden part file.
- **R5. Reserved names stay refused.** An archive entry is refused, as now, when a component ends in `.hatchzip-pipe`. It is now also refused when a component starts with `.hatchzip-pipe-`. The same check applies to a hard link's *target*, so an entry cannot link to another run's part.
- **R6. Nothing outside the output.** No lock file, no state folder, no file in the output root unless the archive puts one there.

**Two runs, A and B, into one folder**

- They extract the same name: each writes its own part, and whichever renames first wins. The other gets `AlreadyExists` and keeps the winner's file, which is whole by R3.
- A is killed: A's parts stay under their private names. B never opens or removes them (R2), and writes its own.
- B starts while A has a closed part that is waiting for its batch flush: B cannot know that part's name and does not look for it. A's rename moves A's inode. This closes a hole main still has today: B's leftover cleanup can unlink A's `NAME.hatchzip-pipe` while A is writing it, and A's path-based rename then publishes B's partial file.

**A run and a person**

- A file the person already has at an entry's path is kept. One that appears before the rename makes the rename fail with `AlreadyExists`, and it is kept. Files the person has with HatchZip-like names (`x.hatchzip-pipe`, `report.hatchzip-pipe-backup`, `.hatchzip-pipe-0123456789abcdef`) are never opened or removed.
- A person who replaces a hidden part during the moment between flush and rename is outside the guarantee. R4 turns that into an error instead of silence. On Windows it cannot happen, because the rename goes by handle.

**What this costs: leftovers stay**

A run that is SIGKILLed or loses power leaves its unfinished parts behind: at most one batch of files plus the one being written (section 3 caps a batch). Later runs never remove them, because no run can tell another run's live part from a dead one without a lock, and locks are what failed in #351. To keep this rare and visible:

- On any error the run flushes and publishes its finished files, then removes all of its own parts. The cut-stream and no-space paths already do this for one part.
- `extract -` gets a Ctrl+C handler, as `pack` and the other commands have. The first Ctrl+C stops between reads, publishes what is whole and removes the run's own parts. A second Ctrl+C exits at once.
- The docs (README, `docs/formats.md`) name the pattern and say leftover parts are safe to delete when no `extract -` is running. Parts start with a dot, so they are hidden on Unix. This is a behavior change: `stdin.rs::a_leftover_part_file_is_replaced` becomes `a_leftover_part_file_is_left_alone`, and it is flagged in the PR for approval because it changes a test's expectation.

**Each #351 finding against this model**

| Finding | Why it cannot happen here |
|---|---|
| Lock file in the output deleted a person's file at that name | No lock file (R6). Nothing is removed unless this run created it (R2). |
| Symlinked output retargeted mid-run, so cleanup removed another run's lock or part | Nothing is locked. Cleanup removes only paths this run created, by exact name with a random id. Through a retargeted link that name does not exist, so the removal or rename fails with `NotFound` and the run reports an error. Writes follow the path as given, as on main. |
| Android `File::try_lock` returns `Unsupported` | No locks on any system. |
| A tar hard link to the lock name, or to a live part | Nothing is locked. Link targets go through R5, and a part's id is random and unknown to the archive. |
| 0555 output root with a writable subfolder | Parts go in the entry's own folder. Nothing is created in the root unless the archive has a file there, which fails on main too. |
| Different state folders bypass the lock; `$HOME` default puts the lock under the output; Windows legacy file index | No state folder and no file identity used as a key (R6). On Windows the rename goes by handle (R4), so no identity check is needed there. |
| `report.hatchzip-pipe-backup` deleted by pattern cleanup | No pattern cleanup (R2). |
| Races between the locked file and the path that gets renamed or unlinked | No locks. The path is private (R1, R2), the rename goes by handle on Windows and is checked on Unix (R4). |
| Unix rename fallback replaces a late arrival | Not caused by runs: two runs publish only whole files (R3). The remaining case is a person's file on a volume with no atomic no-replace rename; see "Limit" below. |
| The hard-link copy fallback and Windows symlink text share `NAME.hatchzip-part` | `extract -` writes both through R1 to R3 (section 4). The in-place engine's `make_link` is not used by `extract -`. |
| 0444 copies and leftovers | A part is created owner-writable, and the entry's mode is set through the descriptor. A copy does not use `fs::copy`, so it carries no read-only attribute from its target. Only the run that made a part removes it, and that is a folder operation on Unix. On Windows `apply_mode` sets nothing. |
| A longer suffix broke 240-byte names | The part name is 31 bytes whatever the entry's name is, under every system's 255-byte limit. `check_name` also checks `len(folder) + 1 + 31` against `MAX_PATH_LEN`. |

**Limit: volumes without an atomic no-replace rename.** `rename_no_replace` falls back to `link()` and then to check-then-rename (`unix.rs::rename_no_replace_fallback`). The last step can replace a file a person creates in the instant between the check and the rename. On macOS 27.0, measured for this document on throwaway images: FAT32 (`msdos`) honors `RENAME_EXCL` (`EEXIST`), while exFAT returns `ENOTSUP`, so exFAT reaches check-then-rename. Main has the same window, and batching does not widen it, because the check still happens right before each rename. This design keeps the window and documents it; it does not claim to close it.

## 3. Making a batch durable

A batch holds at most 64 files (the size measured in #351) and an upper byte limit to be set from measurement. A file above a size threshold is flushed on its own, since batching saves nothing on large files. A batch is committed when it is full, before links and folder metadata at the end, before any error is reported, on Ctrl+C, and between entries once its oldest file has waited more than a set time. That last rule bounds the delay on a slow stream. A stream stalled inside one entry still holds the batch until that entry finishes or fails.

Commit, in order:

1. Each file is written, its mode and time set through its handle, and *staged* (below) as it is finished.
2. One *batch flush*. A failure removes every part of the batch and stops the run.
3. Each part is renamed (R3, R4).

Names are never flushed, and folders are never opened, which matches main. The guarantee needs whole data before a name, not a durable name. So a 0300 (write and search only) output works, and so does a 0555 root with writable subfolders.

| System | Stage per file | Batch flush | Falls back to a full flush per file when |
|---|---|---|---|
| macOS | `fsync` on the file's descriptor | One `F_FULLFSYNC` on the descriptor of a part in the batch, held open | The file's volume is not APFS or HFS+, or not the anchor's device (`macos.rs::covered`, already used by in-place extraction): exFAT, FAT, FUSE, network, or a mount below the output |
| Linux | Nothing | `syncfs` on the batch's first part, opened before any of the batch's writes, so the writeback-error sequence reports a failed write in the batch (Linux 5.8 and later) | The file's `fstatfs` type is outside an allowlist (ext4, xfs and btrfs, to be confirmed against kernel source), or its device differs from the anchor's (a mount below the output), or the kernel is older than 5.8. Before batching is enabled on Linux, the 2,000-file timing is measured there; if `fsync` per file is close, Linux stays per file |
| Windows | Nothing | `FlushFileBuffers` on each held handle, several at a time as `platform::flush_files` does | Always per file; the gain is only parallel flushes, and it is measured before it is turned on |
| Android | `sync_all` | None | Always per file in shared storage, as now (`android.rs::SYNC_EACH_FILE`). Measured, not assumed; see "Measured on a phone" below |

- **FUSE**, exFAT and VFAT get a full flush per file on every system. That is today's behavior, with R1 to R4 still applied.

**Measured on a phone.** The #355 flush bench ran on a OnePlus 15 (CPH2747, Android 16, build `08c4357`, on battery), summary lines in [comment 7627659152](https://github.com/xevrion/hatchzip/pull/355#issuecomment-7627659152), raw file in [comment 7627789278](https://github.com/xevrion/hatchzip/pull/355#issuecomment-7627789278). Numbers are files per second; the S25 run is still to come.

| Mode | Shared storage (FUSE), 2,000 × 100 B | Shared, 200 × 1 MiB | App-private, 2,000 × 100 B | App-private, 200 × 1 MiB |
|---|---|---|---|---|
| `each`: write, flush, close, next (today) | 437 | 168 | 11,375 | 871 |
| `deferred`: write all, then reopen and flush each | 212 | 144 | 15,578 | 1,105 |
| `parallel`: deferred, flushed on 4 threads | 420 | 195 | 23,585 | 534 |
| `parallel_each`: 4 threads, each writing and flushing its share | 345 | 325 | 26,992 | 687 |
| `end`: no flush per file, one `syncfs` | 365 (not durable, see below) | 231 (not durable) | 25,993 | 1,192 |

- **Shared storage stays per file.** Deferring flushes there is slower: 212/s against 437/s for small files. The time goes into creating each file (4.3 to 6.6 s for 2,000 files across modes, per the comment), not into the flush, so batching has nothing to save.
- **`syncfs` cannot make a batch durable on Android FUSE.** It failed in every `end` run in shared storage (`syncfs_ok: false`, `ENOENT` or `EACCES`). This is measured, not inferred from `SYNC_EACH_FILE`.
- **App-private storage** (ext4 or f2fs; the summary line does not say which) behaves like the Linux plan above. One `syncfs` (`end`, 25,993/s) is 2.3 times `each` (11,375/s) for small files. Parallel flushes are slower than `each` for 1 MiB files (534 against 871). `extract -` does not write there, but it supports enabling `syncfs` batching on Linux ext4 and f2fs, subject to the Linux measurement.
- **Other mounts below the output** are judged per file, by the file's own descriptor. A file that the anchor's flush does not cover is flushed alone before its rename.
- **Open descriptors**: a batch holds up to 64 plus the anchor, well under macOS's default soft limit of 256 (`launchctl limit maxfiles` on macOS 27.0; a shell may raise its own).

## 4. Links and leftovers

- **Unix symbolic links**: `symlink()` refuses an existing name. `AlreadyExists` means kept. There is no data to flush.
- **Hard links**: `link()` refuses an existing name. The target must pass R5 and must not end inside a link (`link_on_the_way`, as now). Links are made after the last batch is committed, so a target this run wrote is already whole.
- **Hard-link copy fallback** (no hard links, or `EXDEV`): `extract -` writes the copy as a file through R1 to R4. It opens the target no-follow, copies into its own part, sets the mode through the descriptor, flushes it on its own with `sync_all`, then renames it with no-replace. It never uses `NAME.hatchzip-part` and never removes a leftover.
- **Windows symlinks**, which are stored as a text file: `extract -` writes the text through the same file path as any entry (R1 to R4, flushed). A new platform item returns the text Windows stores for a target, so the format stays in `platform/`. `create_symlink` in the in-place engine is unchanged.
- **After a kill**: no file under a final name is short. Parts of the killed run remain (section 2). A rerun reads the stream again and keeps every final name already there.
- **Leftovers from older releases** (`NAME.hatchzip-pipe`) are no longer removed either. Names ending in `.hatchzip-pipe` stay refused in archives, so an entry never collides with one.

## 5. Proof

Tests (`crates/cli/tests/stdin.rs` unless noted). Each test for a hole listed in section 2 also runs against main and against #351's reverted heads (`fec8576`, `60a1753`, `0ae307f`), to show it catches what it is for.

1. **People's files survive**: `x.hatchzip-pipe`, `report.hatchzip-pipe-backup`, `.hatchzip-pipe-0123456789abcdef` and a regular `.hatchzip-pipe` in the root and in an entry's folder. Byte for byte and same inode after an empty tar, a normal tar, and a tar killed mid-batch then rerun.
2. **Two runs, one folder**: two slow pipes of the same archive started together (a debug knob pauses a run before its batch flush), plus the same race with two different archives that share names. Both exit 0. Every final file equals one source whole, and nothing is left at a part name. Repeated 20 times.
3. **A live part is untouched**: run A is paused after staging its batch; run B runs to completion; A resumes and publishes. The inode of each of A's files is unchanged.
4. **Kill mid-batch** (SIGKILL at debug crash points: after staging, after the batch flush, between two renames): no final name holds a short file. The rerun exits 0 and leaves the killed run's parts as they were.
5. **Ctrl+C**: SIGINT mid-batch exits with whole files published and no part of the run left.
6. **R4**: a debug knob swaps the part before the rename. The run errors and the swapped-in file is not published (Unix), and the same test passes on Windows CI through the handle rename.
7. **R5**: a hard link to `.hatchzip-pipe-0123456789abcdef` or `x.hatchzip-pipe` is refused with exit 1 before anything is written.
8. **Copy fallback** (a debug knob forces it) and **Windows symlink text** (Windows CI): with the link path already taken, the link is kept and the person's file is unchanged. Without it, the copy equals its target and no part remains.
9. **Folders**: a 0300 output, a 0555 root with a writable subfolder, and entries of mode 0444, on Linux and macOS.
10. **Long names**: a 240-byte name extracts, and a path within 31 bytes of the limit is refused up front.
11. **Classification unit tests** (`platform::`): `covered` on macOS, the Linux type allowlist, and the per-file fallback for a file on another device.
12. **Mount below the output**: on macOS, an exFAT image attached with `-nobrowse -mountpoint` at a subfolder; on Linux CI, a tmpfs mounted there. Both check per-file flush and identical output.

Drive steps (`tar-stdin` in `.claude/skills/verify`):

- **Kill mid-file** (updated): after the rerun, the killed run's parts are still present, unchanged by name and size, and every whole file and the planted file are unchanged.
- **Two runs** (new): two `extract -` into one folder at once from slow pipes; identical output and no parts left.
- **Timing**: 2,000 files of 100 B, release builds, main against the branch, three rounds each on macOS (must stay near #351's 0.4 to 0.9 s). Linux and Windows numbers from CI runners decide whether batching is turned on there.
- **Bench folder on exFAT** (macOS image): output identical, time recorded.

Not provable here: a real power cut. Process kills at the crash points, plus the flush order above, are the evidence, as for in-place extraction.

## Open questions for review

- Is leaving dead parts in place, with Ctrl+C cleanup and documentation, acceptable, or must a rerun clean them? Any cleanup needs a liveness signal (a lock), which this model removes on purpose.
- Linux: turn batching on only if measurement shows a gain, or never?
- The byte cap, the large-file threshold and the time limit for a waiting batch are left to measurement.
- Should the Linux allowlist include f2fs? The phone's app-private numbers point that way.

## Later, not part of this change

- **Parallel file writers on FUSE.** Four threads, each writing and flushing its own 1 MiB files, nearly doubled shared-storage throughput on the OnePlus 15: 325/s against 168/s (#355). This is a separate idea from batching. A stream decodes on one thread, so it would need entries handed to writer threads in order. It applies to the in-place engine first.
