# Batched flushes for `extract -`

Status: design for review, third revision. No code yet.

`hatchzip extract -` (`crates/core/src/stream.rs`) writes each tar entry to `NAME.hatchzip-pipe`, calls `sync_all` on it, then renames it with no-replace. On macOS `sync_all` is `F_FULLFSYNC`, so 2,000 files of 100 B take about 8.5 s. Batching the flush took that to 0.43 to 0.87 s with identical output, measured in #351's history (release builds, macOS 27.0, `.verify-artifacts/2026-12-11-pipe-bench/measurements.txt`, sections 5 to 7). #351 shipped without batching because each concurrency design tried there opened new holes. This document picks a model first. Only the command line calls `extract -`; the Android app does not.

## 1. The guarantee

1. **Whole under its final name.** After a crash, a kill or a power cut, every file under an entry's final name has all of its bytes and the mode and time the archive gives it.
2. **Nothing a person has is removed or replaced.** A run removes or renames only what it created itself during that run, or what a dead run of HatchZip provably left in its own staging folder (section 4). Anything else at a path the run needs is kept and listed, as `extract -` does today.
3. **No unbounded leftovers.** Where the system allows it, a killed run leaves nothing. Elsewhere its leftovers are confined to a staging folder of its own, which the next run into that folder removes once it can prove the folder is HatchZip's and its run is dead. Anything it cannot prove is listed and never removed.

**States after a crash.** For each entry the run had reached, exactly one of these holds:
- the final name is absent;
- the final name holds the whole file.

In addition, leftovers may remain in the run's staging folders (section 4). Which final names survive is not a prefix of the batch or of the stream. A power cut can keep any subset of the names a batch published, because names are not flushed in order and folders are not flushed at all. No name has to be durable for guarantees 1 and 2, so no folder is flushed. The one exception is Windows, which flushes a new name as main does (section 3). A rerun handles any subset: it keeps every whole file already there and writes the rest.

**FAT and exFAT** have no journal. After a power cut, the guarantee covers what the file system's own repair (`fsck`, `chkdsk`) restores. A file is flushed in full before its name exists, so a repaired volume cannot show a short file under a final name, but the repair itself may drop names.

## 2. Concurrency model: nothing shared, publish through the file

Concurrent runs into one folder are allowed on volumes where a run can publish without replacing, atomically. A run that cannot do that on a volume refuses that volume (rule R0). No run can reach another run's work in progress, so nothing is detected and no lock is needed for correctness.

**Pinned folders.** At start the run opens the output folder once (`O_DIRECTORY | O_NOFOLLOW`; on Windows, a handle with `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT`). It reaches every folder below it one component at a time from that descriptor (`openat` or `mkdirat`, each with `O_NOFOLLOW`; `NtCreateFile` with `RootDirectory` on Windows), and keeps the descriptors of folders it writes into. Every create, publish, link and removal is relative to a pinned folder, never to a path. A folder retargeted, renamed or replaced after it was opened does not redirect the run. This replaces `link_on_the_way` for `extract -`.

**R0. Strict no-replace publish, or refuse.** `extract -` never uses `rename_no_replace_fallback` (`unix.rs`): no check followed by a rename, and no falling through on a failed `link()`. The first file on a volume selects a publisher below. If none is available, the run stops with an error before publishing anything on that volume. The error says the volume cannot refuse an existing name atomically and asks for an output on another volume. That is a behavior change from main.
- Measured on macOS 27.0 with throwaway images: exFAT returns `ENOTSUP` for `RENAME_EXCL` and has no hard links or clones, so `extract -` into exFAT on macOS is refused.
- FAT32 (`msdos`) honors `RENAME_EXCL` and is served by P3.
- A FUSE server without `rename2` or `link` is refused likewise.

**Publishers**, in order of preference:

- **P1. Anonymous file, linked through its descriptor (Linux, Android where the probe confirms it).**
  - The file is created with `openat(dir_fd, ".", O_TMPFILE | O_RDWR, 0600)`. It is written, gets its mode and time through the descriptor, and is flushed with its batch (section 3).
  - It is published with `linkat(AT_FDCWD, "/proc/self/fd/N", dir_fd, name, AT_SYMLINK_FOLLOW)`. The source is the inode the run holds, the destination is the pinned folder, and `EEXIST` makes it an atomic no-replace.
  - A killed run leaves nothing.
  - The first real publish on a volume is the probe. If `linkat` fails with anything but `EEXIST` (no `/proc`, `EPERM`, `EOPNOTSUPP`), the file's bytes are copied from its descriptor into a P3 file, and the rest of that volume uses P3. Nothing is lost and no probe name is ever created.
  - If `O_TMPFILE` fails (`EOPNOTSUPP`, `EISDIR`, `EINVAL`), the volume uses P3.
- **PM. Unnamed file, cloned through its descriptor (macOS, APFS).**
  - The file is created in the run's staging folder, then immediately unlinked, so it has no name while it is written. It gets its mode and time through the descriptor and is flushed with its batch.
  - It is published with `fclonefileat(fd, dir_fd, name, 0)`.
  - Checked for this document on APFS, macOS 27.0:
    - a clone from a descriptor whose file has no name (link count 0) succeeds, with identical content;
    - `EEXIST` leaves an existing name untouched;
    - the mode (0444) and modified time set through the descriptor carry over.
  - The clone shares the flushed blocks, so it costs no space and no second write.
  - A killed run leaves nothing.
  - Open for review: that APFS commits a clone's name, inode and extents in one transaction, so a power cut cannot show the name without its extents. A test on a disk image detached mid-run covers what can be tested.
- **P2. Delete-on-close part, renamed through its handle (Windows).**
  - The part is created in the run's staging folder with `CREATE_NEW` and `FILE_FLAG_DELETE_ON_CLOSE` from the start. It has `DELETE` and write access, and share mode `FILE_SHARE_READ` only.
  - To publish, the run clears delete-on-close (`FileDispositionInfoEx` with `FILE_DISPOSITION_FLAG_ON_CLOSE` and not `FILE_DISPOSITION_FLAG_DELETE`). It then renames through the handle (`FileRenameInfo`, `RootDirectory` = the pinned destination folder, `ReplaceIfExists = FALSE`), and flushes the new name with `FlushFileBuffers` on the same handle (section 3).
  - If the rename finds the name taken, the run sets an ordinary delete disposition (`FileDispositionInfo`, `DeleteFile = TRUE`) and closes the handle.
  - A killed process's parts are deleted when the system closes its handles.
  - After a power cut no handle is closed, so parts stay in the staging folder, which the next run removes (section 4).
  - Before this is relied on, Windows CI checks on NTFS, ReFS, FAT32 and exFAT that clearing delete-on-close works. Where it does not, the part is created without the flag, and only the staging folder bounds the leftovers.
  - Nothing else can write, delete or rename the part while the run holds it.
- **P3. Private staged rename (HFS+, FAT32 on macOS, Linux without `O_TMPFILE`, Android shared storage).**
  - The part is created with `openat(stage_fd, n, O_CREAT | O_EXCL | O_NOFOLLOW | O_RDWR, 0600)` in the run's staging folder (mode `0700`). It gets its mode and time through the descriptor and is flushed with its batch.
  - It is published with `renameat2(stage_fd, n, dir_fd, name, RENAME_NOREPLACE)` on Linux, or `renameatx_np(..., RENAME_EXCL)` on macOS.
  - Where neither is supported but `linkat` is, the run uses `linkat(stage_fd, n, dir_fd, name, 0)` and then `unlinkat(stage_fd, n)`.
  - Otherwise, R0 applies.
  - **The one window left.** The rename goes by name inside the staging folder. A process running as the same user that replaces an entry inside that `0700` folder, between the run's `fstatat(stage_fd, n)` check against `fstat(fd)` and the rename, gets its file published. The run then sees the mismatch on `fstatat(dir_fd, name)` and stops with an error naming the path.
    - Deleting the part (`rm`, `find -delete`) only makes the rename fail with `ENOENT`, so nothing is published.
    - No other user can enter the folder.
    - P1, PM and P2 have no such window, so P3 is used only where none of them is available.
  - On FAT-family volumes `st_ino` is only meaningful while the file is open, which it is.

**Rules for every publisher**

- **R1. A run touches only what it created,** plus dead staging folders it can prove are HatchZip's (section 4). Files, staging folders and descriptors are tracked in memory. Nothing is matched by pattern outside staging folders.
- **R2. Durable, then named.** A file is published only after a flush that started after its last write has returned (section 3).
- **R3. Taken means kept.** If the final name exists at publish time, the existing file stays, the run discards its own copy, and the path is listed as kept. Any other failure is an error.
- **R4. Counted when published.** `files` and `bytes` grow when a file is published, not when it is staged. A file that ends up kept is counted only as kept. A batch whose flush failed adds nothing.
- **R5. Archive names.** Entries whose component ends in `.hatchzip-pipe` (any case) stay refused, as now.
  - An entry or hard-link target with a component matching the staging pattern `.hatchzip-pipe-<16 hex>` (compared case-insensitively) is read past and listed as "skipped, HatchZip working files". So a folder archived with a dead staging folder in it still extracts, and an archive can never create something that looks like a staging folder.
  - `engine::writing_suffix` is not changed, so in-place extraction (`check_layout`) and `pack` behave as now.
- **R6. Nothing outside the files.** No lock file and no state folder. Staging folders are created only in folders the archive already writes into, never in the output root unless an entry is there.

**Two runs into one folder**

- They extract the same name: each has its own unnamed, delete-on-close or staged file, and whichever publishes first wins. The other gets `EEXIST` (or `ERROR_ALREADY_EXISTS`) and keeps the winner's file, which is whole by R2.
- A is killed: under P1, PM and P2 nothing of A's is left. Under P3, A's parts stay in A's staging folder. B never enters it unless B can prove A is dead (section 4).
- B starts while A has a file waiting for its batch flush: B cannot reach it.

This closes a hole main has today. On main, B's leftover cleanup can unlink A's `NAME.hatchzip-pipe` while A is writing it, and A's rename by path then publishes B's partial file.

**Each #351 finding against this model**

| Finding | Why it cannot happen here |
|---|---|
| Lock file in the output deleted a person's file at that name | No lock file (R6). Removal happens only inside a staging folder proven to be HatchZip's (section 4). |
| Symlinked output retargeted mid-run splits writes from cleanup | Every operation is relative to folders pinned at start. |
| Android `File::try_lock` returns `Unsupported` | Correctness needs no lock. Without `flock`, dead staging folders are listed, never removed. |
| A tar hard link to the lock name or to a live part | No lock. P1 and PM files have no name, P2 parts deny sharing, P3 parts sit in a `0700` folder, and R5 skips links into the staging pattern. Link sources are opened beneath pinned folders and verified (section 5). |
| 0555 output root with a writable subfolder | Staging folders go in the entry's own folder. |
| Different state folders; `$HOME` default; Windows legacy file index | No state folder. Windows never compares identities: it renames and links through handles. |
| `report.hatchzip-pipe-backup` deleted by pattern cleanup | Nothing outside a proven staging folder is ever removed. |
| Races between the locked file and the path renamed or unlinked | Publishing goes through the descriptor or handle (P1, PM, P2), or within pinned folders with a stated window (P3). |
| Unix rename fallback replaces a late arrival | Not used by `extract -` (R0). |
| Hard-link copy fallback and Windows symlink text share `NAME.hatchzip-part` | Both go through the volume's publisher (section 5). |
| 0444 copies and leftovers | Files are created `0600` and get their mode through the descriptor. Leftovers sit in a `0700` staging folder, and removal is a folder operation. |
| A longer suffix broke 240-byte names | Staged files have short counter names. `check_name` checks `len(folder) + 1 + 31 + 1 + 20` against `MAX_PATH_LEN`. |

## 3. Making a batch durable

A batch holds at most 64 files, the size measured in #351, and a byte limit to be set from measurement. A file over a size threshold is flushed on its own. If opening a file fails with `EMFILE` or `ENFILE`, the batch is committed early and the limit halves for the rest of the run; it is not an error.

**Committer thread.** The stream thread hands each finished file to a committer thread and goes on reading. The committer commits a batch:
- when it is full;
- when its oldest file has waited longer than a set time;
- when the stream thread reports the end or an error;
- when a stop signal arrives.

A read blocked on the pipe therefore never delays a commit, and a file finished before a stall is published within the time limit. The stream thread only blocks when the batch is full and the commit is still running.

**The anchor** is the first file in the batch that the batch flush covers: on macOS, a file on APFS or HFS+; on Linux, a file on an allowlisted file system. Its descriptor stays open until the batch is published. A file the anchor's flush does not cover is flushed in full on its own when it is finished: another device, another file system type, or a mount below the output. A batch where no file is covered has no anchor and no batch flush.

Commit, in order:
1. Each file was written, got its mode and time through its descriptor, and was staged.
2. The batch flush runs through the anchor. If it fails, the batch is discarded: P1 and PM descriptors are closed, P2 parts are closed with delete-on-close still set, and P3 parts are removed from the run's staging folder. The run stops with an error.
3. Each file is published.

Folders are never flushed and never opened for reading, so a 0300 (write and search only) output works, and so does a 0555 root with writable subfolders. Windows flushes each new name, as main's `rename_no_replace` does through `flush_renamed`. Under P2 that flush is `FlushFileBuffers` on the run's own writable handle after the rename. `flush_renamed` is not called, because it reopens the file for writing, which the part's share mode refuses.

| System | Stage per file | Batch flush | Flushed alone instead |
|---|---|---|---|
| macOS | `fsync` | One `F_FULLFSYNC` on the anchor. Apple's `fcntl(2)`: "data that had been fsync'd on the same device before is guaranteed to be persisted when this call returns" | Not APFS or HFS+, or not the anchor's device (`macos.rs::covered`): FAT, FUSE, network, or a mount below the output |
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

- **Shared storage stays per file.** Deferring flushes there is slower: 212/s against 437/s for small files on the OnePlus. The time goes into creating each file (4.3 to 6.6 s for 2,000 files across modes, per the comment), not into the flush.
- **`syncfs` cannot make a batch durable on Android FUSE.** It failed in every `end` run in shared storage on both phones (`syncfs_ok: false`, `ENOENT` or `EACCES`). This is measured.
- **App-private storage** (ext4 or f2fs; the summary line does not say which) matches the Linux plan. One `syncfs` reached 25,993/s against 11,375/s for `each` on the OnePlus. Parallel flushes were slower for 1 MiB files: 534 against 871.
- **The probe gains checks before P1 is used on Android:** `O_TMPFILE`, `linkat` through `/proc/self/fd`, and `renameat2` with `RENAME_NOREPLACE`, in shared and app-private storage. Until then, shared storage uses P3, and R0 refuses it if `renameat2` is missing.

## 4. Staging folders, stops and leftovers

**A staging folder** is `.hatchzip-pipe-<16 hex>`. The id is random per run, so a run creates one per destination folder it writes into, where P2 or P3 is used (PM uses one only to create and unlink).
- It is made with `mkdirat(dir_fd, ..., 0700)` and opened `O_DIRECTORY | O_NOFOLLOW`. It holds a marker `.hatchzip-run`, a regular file containing the folder's own id.
- The run holds `flock(LOCK_EX)` on the folder's descriptor for its whole life. On Windows it holds a handle to the folder without `FILE_SHARE_DELETE`.
- At the end the run removes its staged files and the marker, then removes the folder (`unlinkat(dir_fd, ..., AT_REMOVEDIR)` after checking the folder's identity).
- Staged files have counter names (`0`, `1`, ...), so name length never depends on the entry's name.

**Stops.** `SIGINT`, `SIGTERM`, `SIGHUP` and the Windows console close set a stop flag. The committer publishes what is whole and removes the run's staging folders, then the process exits without waiting for a read blocked on the pipe.
- A second signal exits at once.
- On Windows, a console close gives the process only a few seconds, so this cleanup is best effort. P2's delete-on-close and the next run cover what it misses.
- `SIGKILL`, the OOM killer and power loss cannot be handled. P1 and PM leave nothing; P2 and P3 leave a staging folder.

**Removing a dead run's staging folder.** This is automatic, but only when every one of these holds:
- the folder is reached through a pinned descriptor with `O_NOFOLLOW`;
- it is a folder owned by the current user with mode `0700`;
- its marker is a regular file with one link whose content equals the folder's id;
- `flock(LOCK_EX | LOCK_NB)` on the folder's descriptor succeeds, so no live run holds it;
- the volume's type is on a list where `flock` is known to be local and dependable (APFS, HFS+, ext4, xfs, btrfs, f2fs, tmpfs; NTFS and ReFS through the folder handle's share mode).

Then, while holding that lock, the next run into the folder removes the folder's regular files with `unlinkat(stage_fd, ...)`, whatever their link count. A second name a crash left there is HatchZip's own, and removing it does not touch the published name. It then removes the marker and the folder, and reports what it freed. `hatchzip clean DIR` does the same for a whole tree.

**Listed only, never removed:** staging folders on any other volume type (Android FUSE, network, FUSE), folders that fail any check, and `NAME.hatchzip-pipe` files left by older releases. The run lists them with their total size:
- on any error exit;
- in a `NoSpace` message, so a space-tight rerun says why it is short;
- in `hatchzip clean DIR`, which on those only lists.

A person who copies a dead staging folder somewhere, marker and all, has made one that passes these checks; that is the one case where something a person made is removed.

`a_leftover_part_file_is_replaced` (`stdin.rs`) changes to `a_leftover_part_file_is_left_alone`. Its expectation changes, so it is flagged for approval.

## 5. Links

- **Unix symbolic links:** `symlinkat(target, dir_fd, name)` refuses an existing name, and `EEXIST` means kept. There is no data to flush.
- **Resolving a hard link's source.** The source is reached from the pinned output folder one component at a time with `O_NOFOLLOW`. Its last component is opened with `O_NOFOLLOW` (`O_PATH` on Linux; a handle with `FILE_FLAG_OPEN_REPARSE_POINT` on Windows) and must be a regular file by `fstat`. A source matching the staging pattern is skipped (R5). Links are made after the last batch is published, so a source this run wrote is already whole.
- **Linking the verified file:**
  - On Linux: `linkat(AT_FDCWD, "/proc/self/fd/N", dir_fd, name, AT_SYMLINK_FOLLOW)`, which links exactly the inode that was verified.
  - On Windows: `FileLinkInformation` on the verified handle, with `RootDirectory` = the pinned destination folder and `ReplaceIfExists = FALSE`.
  - On macOS and other Unix, where no link by descriptor exists: `linkat(src_dir_fd, src_name, dir_fd, name, 0)`, then `fstatat(dir_fd, name)` is compared with the verified descriptor. On a mismatch the run removes the name it just made (`unlinkat(dir_fd, name)` after a second identity check) and stops with an error. A same-user process acting inside both checks is the window P3 also has.
- **Copy fallback** (no hard links, or `EXDEV`): the bytes are copied from the verified descriptor into a new file published by the volume's publisher. It never uses `NAME.hatchzip-part`.
- **Windows symlinks**, which are stored as a text file: the text is written as a file through P2. A new platform item returns the text Windows stores for a target, so the format stays in `platform/`. `create_symlink` in the in-place engine is unchanged.
- **Leftovers from older releases** (`NAME.hatchzip-pipe`) are listed, never removed.

## 6. Proof

Each test for a hole listed in sections 2 and 4 also runs against main and against #351's reverted heads (`fec8576`, `60a1753`, `0ae307f`), to show it catches what it is for.

**Ordering, which a kill cannot test.** After a `SIGKILL` the page cache survives, so a run that published before flushing would still pass a kill test. In debug builds, publishers and flushes go through a commit layer that records events: write end of file i, flush start, flush end, publish i. A checker asserts that every publish i follows the end of a flush that started after write end i. Unit tests drive it with injected failures:
- the batch flush fails, so nothing is published and the batch is gone;
- `EEXIST` on publish, so that file is kept, not counted, and gone;
- a later publish fails with another error, so the run stops and the files already published stay;
- a stage `fsync` fails;
- `EMFILE` on open, so the batch shrinks and the run continues.

On Linux CI (root is available on GitHub's runners), an optional job replays the stream test on ext4 over `dm-log-writes` and checks every recorded crash state for no short final file. LazyFS is FUSE, so it only exercises the per-file path.

**`crates/cli/tests/stdin.rs`:**
1. **People's files survive:** `x.hatchzip-pipe`, `report.hatchzip-pipe-backup`, a person's own folder `.hatchzip-pipe-0123456789abcdef` (no marker, or mode `0755`), and its case variants. All are unchanged after an empty tar, a normal tar, and a tar killed mid-batch then rerun.
2. **Two runs, one folder:** two slow pipes of the same archive, plus two archives sharing names. A knob pauses a run before its batch flush. Both exit 0, every final file equals one source whole, and `kept` lists exactly the names the other run won. Repeated 20 times on each publisher available to the runner: P1 and P3 on Linux (P1 disabled by a knob), PM and P3 on macOS, and P2 on Windows.
3. **A live staging folder is untouched:** run A is paused with a staged batch, run B runs into the same folders and finishes, then A resumes and publishes. B neither removed nor listed-as-dead A's folder.
4. **Swaps never reach a final name** (P1, PM, P2): a knob tries to replace the file between flush and publish. There is no name to replace under P1 and PM, and the share mode refuses it under P2; the final name holds the run's bytes. Under P3, the swap lands between the identity check and the rename. The test asserts the swapped file was published *and* the run stopped with an error naming it, which is the stated window. A swap by deletion asserts nothing was published.
5. **Signals:** `SIGINT`, `SIGTERM` and `SIGHUP` mid-batch end with whole files published and no staging folder left. `SIGKILL` leaves no short final file and, under P3, one staging folder that the next run removes and reports.
6. **Permissions:** while paused, a P3 staged file is `0600` inside a `0700` folder, and after staging it has the archive's mode, still inside the `0700` folder. A P1 or PM file has no name. A `0444` entry is `0444` once published.
7. **R5:** an archive holding a dead staging folder, and a hard link into one, both extract, with those entries listed as skipped. `x.hatchzip-pipe` is still refused.
8. **Counts:** an existing name is counted only as kept. A failed batch flush (knob) adds nothing.
9. **Batch time limit:** a stream that stalls inside a header read still publishes the files already finished within the limit.
10. **Hard links:** a knob replaces the source's parent folder with a link after it was resolved, and then the source with another file. Each case links the verified file or stops with nothing linked. The copy fallback (knob) and Windows symlink text (Windows CI) keep a taken name and leave nothing behind.
11. **Folders:** a 0300 output, a 0555 root with a writable subfolder, and an output given as a symlink that is retargeted mid-run, on Linux and macOS.
12. **Long names:** a 240-byte name extracts, and a path too long for its staged name is refused up front.
13. **`hatchzip clean`:** it removes a dead staging folder that passes every check, lists one that fails any check or is on a lockless volume, never touches a live run's folder, and never lists a person's file.

**Platform unit tests (`platform::`):** `covered` on macOS; the Linux allowlist and the 5.8 gate; P1 selection and its copy-to-P3 fallback when `linkat` fails (knob); PM on APFS and its absence on HFS+; R0 on an exFAT image on macOS; the Windows delete-on-close flag set, cleared and replaced by a delete disposition, on each file system Windows CI can format; `syncfs` and `F_FULLFSYNC` errors returned through the anchor (knob).

**Drive steps (`tar-stdin` in `.claude/skills/verify`):**
- **Kill mid-file** (updated): `SIGKILL`, then a rerun. Every whole file and the planted file are unchanged. On macOS with PM, nothing was left. With P3 (a FAT32 image), the rerun removes the dead staging folder and reports its size.
- **Two runs** (new): two `extract -` into one folder at once from slow pipes. Output is identical and nothing is left.
- **exFAT on macOS** (new): refused with the R0 message and nothing published.
- **Mount below the output:** a FAT32 image at a subfolder on macOS, and tmpfs on Linux CI. These check per-file flush and identical output.
- **APFS power cut, approximated:** a disk image force-detached mid-batch, then attached again. No short final file.
- **Timing:** 2,000 files of 100 B, release builds, main against the branch, three rounds each on macOS, which must stay near #351's 0.4 to 0.9 s. Numbers from Linux and Windows runners decide whether batching is turned on there.

Not provable here: a real power cut. The ordering checker, `dm-log-writes` crash states on Linux, the image detach on macOS and the flush order above are the evidence.

## Open questions for review

- Is refusing `extract -` into volumes without an atomic no-replace (exFAT on macOS) acceptable? Main extracts there with a replace window.
- That APFS clones are atomic with respect to a power cut (PM), and that Windows can clear delete-on-close on FAT32 and exFAT (P2).
- Is P3's remaining window, a same-user process acting inside a private `0700` folder, acceptable where no descriptor-based publish exists?
- Should Linux batch at all, and should f2fs be on its allowlist?
- The byte cap, the large-file threshold and the waiting-batch time limit are left to measurement.

## Later, not part of this change

- **Parallel file writers on FUSE.** Four threads, each writing and flushing its own 1 MiB files, nearly doubled shared-storage throughput on both phones: 325/s against 168/s on the OnePlus, 472/s against 210/s on the S25 (#355). This is separate from batching. A stream decodes on one thread, so it would need entries handed to writer threads in order. It applies to the in-place engine first.
- **`pack` and staging folders.** `pack` could skip or warn about `.hatchzip-pipe-<hex>` folders in its sources.
- **In-place extraction** uses the same `rename_no_replace_fallback`. Whether it should refuse such volumes the way R0 does is a separate question.
