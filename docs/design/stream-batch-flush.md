# Batched flushes for `extract -`

Status: design for review, second revision. No code yet.

`hatchzip extract -` (`crates/core/src/stream.rs`) writes each tar entry to `NAME.hatchzip-pipe`, calls `sync_all` on it, then renames it with no-replace. On macOS `sync_all` is `F_FULLFSYNC`, so 2,000 files of 100 B take about 8.5 s. Batching the flush took that to 0.43 to 0.87 s with identical output, measured in #351's history (release builds, macOS 27.0, `.verify-artifacts/2026-12-11-pipe-bench/measurements.txt`, sections 5 to 7). #351 shipped without batching because each concurrency design tried there opened new holes. This document picks a model first. Only the command line calls `extract -`; the Android app does not.

## 1. The guarantee

1. **Whole under its final name.** After a crash, a kill or a power cut, every file under an entry's final name has all of its bytes. A name may be missing after a power cut; a rerun writes it again.
2. **Nothing a person has is removed or replaced.** A run removes or renames only what it created itself during that run. Anything else at a path it needs is kept and listed, as `extract -` does today.
3. **No unbounded leftovers.** Where the system allows it, a killed run leaves nothing at all. Elsewhere it leaves at most one batch plus the file being written, under names only HatchZip uses. They are listed with their size when a run stops, and removed only when the person asks.

Guarantees 1 and 2 hold against another `extract -` running at the same time, provided the output volume has an atomic no-replace publish (section 2, "Volumes without one"). They hold against a person's own files with one stated exception, the Unix fallback window in section 2.

## 2. Concurrency model: nothing shared, nothing named where possible

Concurrent runs into one folder are allowed. No run can reach another run's work in progress, so nothing has to be detected and nothing is locked. A file's bytes reach their final name through one of three publishers. Each run picks one per volume, on the first file it writes there.

**P1. Anonymous file (Linux, Android where available).** The file is created with `open(folder, O_TMPFILE | O_WRONLY, 0600)`, so it has no name. It is written, its mode and time are set through the descriptor, and the batch is flushed (section 3). It is then published with `linkat(AT_FDCWD, "/proc/self/fd/N", AT_FDCWD, final, AT_SYMLINK_FOLLOW)`, the form `open(2)` documents for `O_TMPFILE`.
- `linkat` refuses an existing name (`EEXIST`), so it is an atomic no-replace publish.
- A killed run's files disappear when its descriptors close.
- No other process can name, swap or link the file before it is published.
- The run uses P1 for a volume if the first `O_TMPFILE` open succeeds there and `/proc/self/fd` resolves. `EOPNOTSUPP`, `EISDIR` or `EINVAL` (FUSE without support, VFAT, exFAT, some network file systems) selects P3 for that volume.
- A `linkat` failure other than `EEXIST` stops the run with an error. A rerun reads the stream again.

**P2. Delete-on-close part, published through its handle (Windows).**
- The part `.hatchzip-pipe-<16 hex>` is created with `CREATE_NEW` and `DELETE` access. Its share mode is `FILE_SHARE_READ` only, so no other process can write, delete or rename it while the run holds it.
- Right after creation the run sets its disposition to delete on close: `SetFileInformationByHandle(FileDispositionInfoEx, FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_ON_CLOSE)`. A killed run's parts disappear when the system closes its handles.
- To publish, the run first clears that flag (`FILE_DISPOSITION_FLAG_ON_CLOSE` without `DELETE`). It then renames through the handle (`FileRenameInfo`, `ReplaceIfExists = FALSE`).
- On `ERROR_ALREADY_EXISTS` the run sets the flag again and closes the handle, and the part is gone.
- If the flag can't be set when the part is created, for example on a file system that lacks `FileDispositionInfoEx`, that volume uses P3 with the same share mode and rename through the handle. Windows CI confirms which file systems support the flag (NTFS, ReFS, FAT32, exFAT) before this is relied on.
- A kill between clearing the flag and the rename leaves one named part. That window is one call long.

**P3. Private named part (macOS, other Unix, and fallbacks).**
- The part is `.hatchzip-pipe-<16 lowercase hex>` in the entry's own folder. The id is random per file, the name is a fixed 31 bytes, and the part is created with `O_EXCL | O_NOFOLLOW` and mode `0600`. If the name is taken, the run picks another id and never removes what is there.
- The run holds `flock(LOCK_EX | LOCK_NB)` on the part's own descriptor while it exists, so `hatchzip clean` can tell a live part from a dead one. A part on a volume without `flock`, such as Android FUSE (#355's probe: `ENOSYS`), is simply unlockable.
- Publishing is `rename_no_replace`. Just before the rename, the run compares `lstat(part)` with `fstat(fd)`; just after, it compares `lstat(final)` with `fstat(fd)`.
- **This is detection, not prevention.** If something outside HatchZip swaps the part between the check and the rename, such as `rm .hatchzip-*`, `find -delete`, a sync client or an indexer, the swapped-in file is published and the run then fails with an error naming both paths. On FAT-family volumes `st_ino` is synthesized and is only meaningful while the file is open, which is the case here; it is still weaker than on APFS or ext4. P1 and P2 have no such window, which is why they are used wherever they exist.

**Rules for every publisher**

- **R1. A run touches only what it created.** Parts and descriptors are tracked in memory from creation to publish or removal. Nothing is matched by pattern. The current rule that a rerun removes a leftover `NAME.hatchzip-pipe` goes away.
- **R2. Durable, then named.** A file is published only after a flush that started after its last write has returned (section 3).
- **R3. Taken means kept.** If the final name exists at publish time, the existing file stays, the run discards its own copy, and the path is listed as kept. Any other failure is an error. This includes Windows' flush of the new name after the rename: the data was flushed first, so the file is whole, but the run reports the error.
- **R4. Counted when published.** `files` and `bytes` grow when a file is published, not when it is staged. A file that ends up kept is counted only as kept. A batch whose flush failed adds nothing.
- **R5. Archive names.** Entries whose component ends in `.hatchzip-pipe` (any case) stay refused, as now. An entry whose name matches the part pattern `.hatchzip-pipe-<16 hex>` (compared case-insensitively, since default APFS, NTFS and FAT ignore case) is read past and listed as "skipped, a HatchZip part file". So does a hard link whose target matches. This way a folder that was archived with a dead part in it still extracts. `engine::writing_suffix` is not changed, so in-place extraction (`check_layout`) and `pack` behave as now. `pack` keeping dead parts out of new archives is a separate change.
- **R6. Nothing outside the files.** No lock file, no state folder, no file in the output root unless the archive puts one there.

**Two runs into one folder, on a volume with an atomic publish**

- They extract the same name: each has its own unnamed or private file, and whichever publishes first wins. The other gets `EEXIST` (or `ERROR_ALREADY_EXISTS`) and keeps the winner's file, which is whole by R2.
- A is killed: under P1 and P2 nothing of A's is left. Under P3, A's parts stay under names B never opens (R1).
- B starts while A has a file waiting for its batch flush: B cannot reach it.

This closes a hole main has today. On main, B's leftover cleanup can unlink A's `NAME.hatchzip-pipe` while A is writing it, and A's rename by path then publishes B's partial file.

**Volumes without one.** `rename_no_replace` falls back to `link()` and then to a check followed by a rename (`unix.rs::rename_no_replace_fallback`). Measured for this document on macOS 27.0 with throwaway images: FAT32 (`msdos`) honors `RENAME_EXCL` (`EEXIST`), while exFAT returns `ENOTSUP` and has no hard links, so it reaches check-then-rename. FUSE servers without `rename2` and some network file systems reach the same step.
- There, two runs extracting the same name can each pass the check, and the later rename replaces the earlier run's published file. Both files are whole, but R3 does not hold.
- A person's file created between the check and the rename is replaced. Main has the same window, and batching does not widen it, because the check still comes right before each rename.
- Concurrent runs are therefore supported only where `linkat`, `RENAME_EXCL`, `RENAME_NOREPLACE` or rename through a handle is available. The platform reports when it used check-then-rename. The run then warns once: "this volume has no atomic no-replace rename, so run one extraction into it at a time and leave it alone until the run ends".

**Dead parts (P3 only, and P2's one-call window)**

- **Signals:** `SIGINT`, `SIGTERM` and `SIGHUP` all stop the run between reads. It publishes what is whole and removes its own parts. A second signal exits at once. Windows' console close event is handled the same way. `SIGKILL`, the OOM killer and power loss cannot be handled; P1 and P2 cover them, P3 does not.
- **On any error exit,** including `NoSpace`, the run names every part it could not remove, with the total size.
- **When the space check fails,** the run looks for dead parts in the folders it was writing to: exact pattern, regular file, one link, lock obtainable. It names them and their total size in the `NoSpace` message, so a space-tight rerun says why it is short.
- **`hatchzip clean DIR`** is opt-in. It lists dead parts under `DIR` without following links. A dead part means the exact pattern, a regular file, link count 1, owned by the current user, lock obtainable (live parts hold theirs), and unchanged for at least 10 minutes. It also lists `NAME.hatchzip-pipe` files left by older releases, with the same tests except the lock. `--remove` removes what it listed through a descriptor to the folder (`unlinkat`), after taking the lock and checking `fstat` against `lstat` again. On a volume without `flock`, only the age test applies, and the listing says so.
- `a_leftover_part_file_is_replaced` (`stdin.rs`) changes to `a_leftover_part_file_is_left_alone`. Its expectation changes, so it is flagged for approval.

**Each #351 finding against this model**

| Finding | Why it cannot happen here |
|---|---|
| Lock file in the output deleted a person's file at that name | No lock file (R6). Nothing is removed unless this run created it (R1). |
| Symlinked output retargeted mid-run splits writes from cleanup | No cleanup of shared names. P1 and P2 use descriptors and handles. A P3 part's private name does not exist in the retargeted folder, so its rename or removal fails and the run reports an error. |
| Android `File::try_lock` returns `Unsupported` | No run depends on a lock. P3's `flock` only informs `clean`. |
| A tar hard link to the lock name or to a live part | No lock. P1 has no name. P2's share mode blocks it. A P3 id is random and unknown to the archive, and R5 skips links to the part pattern. |
| 0555 output root with a writable subfolder | Files are created in the entry's own folder, never in the root unless the entry is there. |
| Different state folders; `$HOME` default; Windows legacy file index | No state folder and no identity used as a key (R6). Windows never compares identities: it renames through the handle. |
| `report.hatchzip-pipe-backup` deleted by pattern cleanup | No automatic cleanup (R1). `clean` matches only the exact 31-byte pattern, lists before it removes, and only on request. |
| Races between the locked file and the path renamed or unlinked | P1 and P2 publish through the descriptor or handle. P3 keeps a detected window, as stated above. |
| Unix rename fallback replaces a late arrival | Documented in "Volumes without one": warned at run time, and concurrent runs are unsupported there. |
| Hard-link copy fallback and Windows symlink text share `NAME.hatchzip-part` | `extract -` writes both through its publisher (section 4). The in-place engine's `make_link` is not used. |
| 0444 copies and leftovers | Files are created `0600` and get their mode through the descriptor before publishing. A copy does not use `fs::copy`. Windows parts carry no read-only attribute (`apply_mode` sets none). |
| A longer suffix broke 240-byte names | The part name is 31 bytes whatever the entry's name is. `check_name` also checks `len(folder) + 1 + 31` against `MAX_PATH_LEN`. |

## 3. Making a batch durable

A batch holds at most 64 files, the size measured in #351, and a byte limit to be set from measurement. A file over a size threshold is flushed on its own. If opening a file fails with `EMFILE` or `ENFILE`, the batch is committed early and the limit halves for the rest of the run; it is not an error. A batch is committed when it is full, before links and folder metadata at the end, before any error is reported, on a stop signal, and between entries once its oldest file has waited longer than a set time. A stream stalled inside one entry still holds finished files back until that entry ends. Those files are invisible until then and are not yet counted (R4).

**The anchor** is the first file in the batch that the batch flush covers: on macOS, a file on APFS or HFS+; on Linux, a file on an allowlisted file system. Its descriptor stays open until the batch is published. A file the anchor's flush does not cover is flushed in full on its own when it is finished: another device, another file system type, or a mount below the output. A batch where no file is covered has no anchor and no batch flush.

Commit, in order:
1. Each file is written, gets its mode and time through its descriptor, and is staged.
2. The batch flush runs through the anchor. If it fails, the batch is discarded: P1 descriptors are closed, P2 parts are closed with the flag still set, and P3 parts are removed. The run stops with an error.
3. Each file is published (P1, P2 or P3).

Names are never flushed and folders are never opened, as on main: the guarantee needs whole data before a name, not a durable name. So a 0300 (write and search only) output works, and so does a 0555 root with writable subfolders.

| System | Stage per file | Batch flush | Flushed alone instead |
|---|---|---|---|
| macOS | `fsync` | One `F_FULLFSYNC` on the anchor. Apple's `fcntl(2)`: "data that had been fsync'd on the same device before is guaranteed to be persisted when this call returns" | Not APFS or HFS+, or not the anchor's device (`macos.rs::covered`): exFAT, FAT, FUSE, network, or a mount below the output |
| Linux | Nothing | `syncfs` on the anchor, which was opened before any of the batch's writes, so writeback errors since then are reported (Linux 5.8 and later) | Not on the allowlist (ext4, xfs and btrfs; f2fs is an open question), not the anchor's device, or a kernel older than 5.8. Before this is turned on, the 2,000-file timing is measured on Linux. If `fsync` per file is close, Linux stays per file. `syncfs` also waits for unrelated dirty data on the same file system; the measurement includes a busy-disk case |
| Windows | Nothing | `FlushFileBuffers` on each held handle, several at a time as `platform::flush_files` does | Per file in any case. The only gain is parallel flushes, measured before this is turned on |
| Android | `sync_all` | None | Every file in shared storage, as now (`android.rs::SYNC_EACH_FILE`); see below |

FUSE, exFAT and VFAT get a full flush per file on every system, which is today's behavior, through whichever publisher the volume allows.

**Measured on a phone.** The #355 flush bench ran on a OnePlus 15 (CPH2747, Android 16, build `08c4357`, on battery). Summary lines are in [comment 7627659152](https://github.com/xevrion/hatchzip/pull/355#issuecomment-7627659152) and the raw file in [comment 7627789278](https://github.com/xevrion/hatchzip/pull/355#issuecomment-7627789278). Numbers are files per second.

| Mode | Shared storage (FUSE), 2,000 × 100 B | Shared, 200 × 1 MiB | App-private, 2,000 × 100 B | App-private, 200 × 1 MiB |
|---|---|---|---|---|
| `each`: write, flush, close, next (today) | 437 | 168 | 11,375 | 871 |
| `deferred`: write all, then reopen and flush each | 212 | 144 | 15,578 | 1,105 |
| `parallel`: deferred, flushed on 4 threads | 420 | 195 | 23,585 | 534 |
| `parallel_each`: 4 threads, each writing and flushing its share | 345 | 325 | 26,992 | 687 |
| `end`: no flush per file, one `syncfs` | 365 (not durable, see below) | 231 (not durable) | 25,993 | 1,192 |

The same bench on a Samsung Galaxy S25 (SM-S931U, Android 17, build `08c4357`, on battery): [comment 7628802651](https://github.com/xevrion/hatchzip/pull/355#issuecomment-7628802651). `syncfs` failed (`ENOENT`) in every shared-storage `end` run.

| Mode | Shared storage (FUSE), 2,000 × 100 B | Shared, 200 × 1 MiB | App-private, 2,000 × 100 B | App-private, 200 × 1 MiB |
|---|---|---|---|---|
| `each` | 346 | 210 | 10,734 | 603 |
| `deferred` | 219 | 269 | 10,418 | 1,088 |
| `parallel` | 295 | 323 | 18,726 | 995 |
| `parallel_each` | 295 | 472 | 25,668 | 819 |
| `end` | 275 (not durable) | 347 (not durable) | 25,512 | 1,189 |

Both phones agree. On FUSE, flushing each file is fastest for small files. Parallel writers roughly double the rate for large files. `syncfs` cannot make a batch durable there.

- **Shared storage stays per file.** Deferring flushes there is slower: 212/s against 437/s for small files. The time goes into creating each file (4.3 to 6.6 s for 2,000 files across modes, per the comment), not into the flush.
- **`syncfs` cannot make a batch durable on Android FUSE.** It failed in every `end` run in shared storage (`syncfs_ok: false`, `ENOENT` or `EACCES`). This is measured.
- **App-private storage** (ext4 or f2fs; the summary line does not say which) matches the Linux plan. One `syncfs` reached 25,993/s against 11,375/s for `each`. Parallel flushes were slower for 1 MiB files: 534 against 871.
- **The probe gains one check before P1 is used on Android:** `O_TMPFILE` plus `linkat` through `/proc/self/fd`, in shared and app-private storage.

## 4. Links and leftovers

- **Unix symbolic links:** `symlink()` refuses an existing name, and `EEXIST` means kept. There is no data to flush.
- **Hard links:** `link()` refuses an existing name. The target must not end inside a link (`link_on_the_way`, as now), and a target matching the part pattern is skipped (R5). Links are made after the last batch is published, so a target this run wrote is already whole.
- **Hard-link copy fallback** (no hard links, or `EXDEV`): `extract -` writes the copy as a file through the volume's publisher. It opens the target no-follow and copies into a new file created `0600`, sets the mode through the descriptor, flushes it on its own, then publishes it. It never uses `NAME.hatchzip-part`.
- **Second names:** where `rename_no_replace_fallback` publishes with `link()` and then removes the part's name, a failed removal is no longer ignored. The run lists that path as a second name of a published file. `clean` skips it because its link count is 2.
- **Windows symlinks**, which are stored as a text file: `extract -` writes the text as a file through P2. A new platform item returns the text Windows stores for a target, so the format stays in `platform/`. `create_symlink` in the in-place engine is unchanged.
- **After a kill:** no file under a final name is short. Under P1 and P2 nothing is left. Under P3, at most one batch plus one file is left, and a rerun keeps every final name already there.
- **Leftovers from older releases** (`NAME.hatchzip-pipe`) are no longer removed automatically. `clean` lists them.

## 5. Proof

Each test for a hole listed in section 2 also runs against main and against #351's reverted heads (`fec8576`, `60a1753`, `0ae307f`), to show it catches what it is for.

**Ordering, which a kill cannot test.** After a `SIGKILL` the page cache survives, so a run that published before flushing would still pass a kill test. In debug builds, the publishers and flushes go through a commit layer that records events: write end of file i, flush start, flush end, publish i. A checker asserts that every publish i follows the end of a flush that started after write end i. Unit tests drive it with injected failures:
- the batch flush fails, so nothing is published and every part is gone;
- one publish fails with `EEXIST`, so that file is kept, not counted, and its part is gone;
- a later publish in the batch fails with another error, so the run stops and the files already published stay;
- a stage `fsync` fails;
- `EMFILE` on open, so the batch shrinks and the run continues.
On Linux CI (root is available on GitHub's runners), an optional job replays the stream test on ext4 over `dm-log-writes` and checks every recorded crash state with no short final file. LazyFS is FUSE, so it only exercises the per-file path.

**`crates/cli/tests/stdin.rs`:**
1. **People's files survive:** `x.hatchzip-pipe`, `report.hatchzip-pipe-backup`, `.hatchzip-pipe-0123456789abcdef` and `.HATCHZIP-PIPE-0123456789ABCDEF`, in the root and in an entry's folder. They are unchanged byte for byte with the same inode after an empty tar, a normal tar, and a tar killed mid-batch then rerun.
2. **Two runs, one folder:** two slow pipes of the same archive, plus the same race with two archives that share names. A debug knob pauses a run before its batch flush. Both exit 0, every final file equals one source whole, and `kept` lists exactly the names the other run won. Repeated 20 times, on P1 (Linux) and P3 (macOS, and Linux with P1 disabled by a debug knob).
3. **A live part is untouched:** run A is paused after staging its batch, run B runs to completion, then A resumes and publishes. A's files keep their inodes.
4. **Signals:** `SIGINT`, `SIGTERM` and `SIGHUP` mid-batch end with whole files published, nothing of the run left, and the exit code for a stop. `SIGKILL` mid-batch leaves no short final file. On P1 nothing is left; on P3 the parts are left and their names are printed by a later failure or by `clean`.
5. **Detection window (P3):** a debug knob swaps the part *between* the pre-rename check and the rename. The test asserts that the swapped file was published *and* that the run then exits with an error naming both paths. A second knob swaps it before the check and asserts nothing was published. On Windows CI, the same swap attempt fails on the share mode.
6. **Part permissions:** while paused, a P3 part is `0600` and a P1 file has no name. A `0444` entry is `0444` once published.
7. **R5:** an archive holding a dead part, and a hard link to one, both extract. The part and the link are listed as skipped, and any case variant is handled the same. `x.hatchzip-pipe` is still refused.
8. **Counts:** with an existing name, `files` and `bytes` exclude it and `kept` includes it. With a failed batch flush (knob), the counts exclude the batch.
9. **Batch time limit:** a stream that pauses between entries publishes the waiting files within the limit.
10. **Copy fallback** (forced by a knob) **and Windows symlink text** (Windows CI): with the link path taken, it is kept unchanged; without, the copy equals its target and nothing is left.
11. **Folders:** a 0300 output, a 0555 root with a writable subfolder, on Linux and macOS.
12. **Long names:** a 240-byte name extracts, and a path within 31 bytes of the limit is refused up front.
13. **`hatchzip clean`:** it lists only exact-pattern, single-link, unlocked, old-enough files, and never a live part (a paused run's part). A person's `report.hatchzip-pipe-backup` is never listed. `--remove` removes only what it listed.

**Platform unit tests (`platform::`):** `covered` on macOS; the Linux allowlist and the 5.8 gate; P1 selection falling back on a `tmpfs` or loop-mounted VFAT; the Windows on-close flag set, cleared and set again on NTFS, plus the fallback where setting it fails; `syncfs` and `F_FULLFSYNC` errors returned through the anchor (knob).

**Drive steps (`tar-stdin` in `.claude/skills/verify`):**
- **Kill mid-file** (updated): `SIGKILL`, then a rerun. Every whole file and the planted file are unchanged. On macOS (P3), the dead parts are listed by `hatchzip clean` with their sizes, and the rerun did not touch them.
- **Two runs** (new): two `extract -` into one folder at once from slow pipes. Output is identical and no part is left.
- **exFAT** (new, macOS image attached with `-nobrowse -mountpoint`): one run gives identical output and prints the one-at-a-time warning. Two runs give whole files only; the run reports that kept files could not be guaranteed there.
- **Mount below the output:** an exFAT image at a subfolder on macOS, and tmpfs on Linux CI. These check per-file flush and identical output.
- **Timing:** 2,000 files of 100 B, release builds, main against the branch, three rounds each on macOS, which must stay near #351's 0.4 to 0.9 s. Numbers from Linux and Windows runners decide whether batching is turned on there.

Not provable here: a real power cut. The ordering checker, `dm-log-writes` crash states on Linux, and the flush order above are the evidence.

## Open questions for review

- Is P2's delete-on-close flag reliable on every Windows file system HatchZip writes to, or should P2 be NTFS and ReFS only, with P3 elsewhere?
- Should Linux batch at all, and should f2fs be on its allowlist?
- The byte cap, the large-file threshold, the waiting-batch time limit and `clean`'s 10-minute age are left to measurement or review.
- Is `hatchzip clean` worth a command of its own, or should it be `hatchzip extract --clean-parts DIR`?

## Later, not part of this change

- **Parallel file writers on FUSE.** Four threads, each writing and flushing its own 1 MiB files, nearly doubled shared-storage throughput on the OnePlus 15: 325/s against 168/s (#355). This is separate from batching. A stream decodes on one thread, so it would need entries handed to writer threads in order. It applies to the in-place engine first.
- **`pack` and dead parts.** `pack` could skip or warn about `.hatchzip-pipe-<hex>` files in its sources.
