# Batched flushes for `extract -`

Status: design for review, fifth revision. No code yet. Section 7 scopes the first code change to Linux anonymous files (P1) only.

`hatchzip extract -` (`crates/core/src/stream.rs`) writes each tar entry to `NAME.hatchzip-pipe`, calls `sync_all` on it, then renames it with no-replace. On macOS `sync_all` is `F_FULLFSYNC`, so 2,000 files of 100 B take about 8.5 s. Batching the flush took that to 0.43 to 0.87 s with identical output, measured in #351's history (release builds, macOS 27.0, `.verify-artifacts/2026-12-11-pipe-bench/measurements.txt`, sections 5 to 7). #351 shipped without batching because each concurrency design tried there opened new holes. This document fixes the model first, lands it in small steps, and adds batching last. Only the command line calls `extract -`; the Android app does not.

## 1. The guarantee

For files published by the new publishers (P1 in step 1; P2, P3 and PM later):

1. **Whole under its final name.** After a crash, a kill or a power cut, every file under an entry's final name has all of its bytes and the mode and modified time the archive gives it.
2. **Nothing a person has is removed or replaced.** A run removes or renames only files it created itself during that run. It never removes anything another run left. Anything else at a path it needs is kept and listed, as `extract -` does today.
3. **No leftovers where the system allows it.** A killed P1 run leaves nothing. Later publishers confine leftovers to a staging folder of their own, which is listed and never removed (section 4).

**States after a crash.** For each entry the run had reached, exactly one of these holds:
- the final name is absent;
- the final name holds the whole file, with its mode and time.

Which final names survive is not a prefix of the stream: a power cut can keep any subset of the names a run published, since folders are not flushed. No name has to be durable for guarantees 1 and 2. A rerun keeps every whole file already there and writes the rest. Hard links are weaker; see section 5.

Files written through main's path, which every volume without a new publisher keeps until its step lands, have main's guarantees and limits, unchanged.

## 2. Model: nothing shared, publish through the file

Concurrent runs into one folder are allowed on volumes where a run can publish without replacing, atomically. No run can reach another run's work in progress, so correctness needs neither detection nor a lock.

**The output folder.** The path the person gives is resolved once, at start, following any symlinks in it, as `extract -` does today. The folder it names is opened with `O_PATH | O_DIRECTORY` on Linux, which needs only search permission, so a 0300 output works. Nothing below that folder is ever followed through a link.

**Pinned folders.** Every folder below the output is reached one component at a time from the output's descriptor: `openat(parent_fd, name, O_PATH | O_DIRECTORY | O_NOFOLLOW)`, or `mkdirat` then that `openat` for a missing one. Every create, publish and link is relative to a pinned folder, never to a path. A folder retargeted, renamed or replaced later does not redirect the run. This replaces `link_on_the_way` for files P1 writes.

- **Identity.** Each pinned folder's identity is recorded with `statx` on its descriptor (`AT_EMPTY_PATH`): device, inode and birth time (`STATX_BTIME`). Birth time changes when an inode number is reused.
- **Budget.** The run keeps at most 64 folder descriptors, evicting the least recently used. A folder opened again is walked again from the output's descriptor and must match its recorded identity, or the run stops with an error. Where the file system does not report a birth time, an evicted folder is not reopened by identity: anything still to do in it stops the run with an error, which fails closed. Step 1 holds no other long-lived descriptors: one P1 file at a time and no staging folders.

**Folder metadata.** Mode and time are applied only to folders this run created, never to one that was already there. They are applied at the end, deepest first, through a descriptor:
- The run creates its folders with `mkdirat(..., 0700)`, so it can open them.
- At the end it reopens each one from its pinned parent with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW`, checks the recorded identity, and calls `fchmod` and `futimens`.
- A folder whose identity no longer matches is not touched, and is listed in the run's error.

This replaces the path-based `folders::apply` for `extract -`.

**R0. Strict no-replace publish, or the volume's older path.** A file is published only through a publisher whose publish refuses an existing name atomically. `rename_no_replace_fallback` (`unix.rs`, a check followed by a rename) is never used by the new publishers.
- The publisher is chosen per volume when the first file is written there.
- Folders and symbolic links are made before that, through pinned folders with `mkdirat` and `symlinkat`. Neither can replace anything, so R0 does not govern them.
- Step 1: a Linux or Android volume where `O_TMPFILE` works uses P1. Every other volume keeps main's path unchanged. That covers macOS, Windows, Linux FAT32, VFAT and exFAT, and Android shared storage if `O_TMPFILE` fails there.
- **Decided (Yash, 2026-12-12), from step 2:**
  - `extract -` refuses exFAT on macOS. Measured on macOS 27.0 with throwaway images: exFAT returns `ENOTSUP` for `RENAME_EXCL` and has no hard links or clones. The error, with exit status 1: `<folder> is on a volume that cannot refuse an existing name when a file is renamed into place (exFAT on macOS, for example), so extracting a stream into it could replace a file of yours. Extract into a folder on another volume.`
  - FAT32 and VFAT are allowed for P3 only when the mount itself guarantees that only the mounting user can write to it. That is the macOS `msdos` default for USB drives: the mounting user owns the volume and others cannot write. Every other FAT volume is refused with the same kind of message.
  - Open point for that rule: the image `hdiutil` attached for this document showed `noowners` in its mount flags, which may mean ownership is ignored. Step 2 confirms with a second account before relying on it.

**Publishers:**

- **P1. Anonymous file, linked through its descriptor (Linux and Android where it works; step 1).**
  - The file is created with `openat(dir_fd, ".", O_TMPFILE | O_RDWR, 0600)`. It is written, then gets its mode and time through the descriptor (`fchmod`, `futimens`), and *then* `fsync` (section 3).
  - It is published with `linkat(AT_FDCWD, "/proc/self/fd/N", dir_fd, name, AT_SYMLINK_FOLLOW)`. The source is the inode the run holds and the destination is the pinned folder. `EEXIST` makes it an atomic no-replace.
  - A killed run leaves nothing.
  - **Capability errors only** change the path:
    - `O_TMPFILE` failing with `EOPNOTSUPP`, `EISDIR` or `EINVAL` sends that volume to main's path before any bytes are written.
    - `linkat` failing with `ENOENT` (no `/proc`), `EPERM`, `EOPNOTSUPP` or `EXDEV` sends this file to main's path: its bytes are copied from the descriptor into main's part, which gets its own mode, time and `fsync` before main's rename. The rest of the volume uses main's path too.
    - `ENOSPC` and `EDQUOT` stay a `NoSpace`; `EIO` and other errors stay errors. None of them changes the path.
- **P2. Staged handle, renamed through the handle (Windows; step 2).** The baseline: a part in the run's staging folder, opened with `CREATE_NEW`, `DELETE` and write access, and share mode `FILE_SHARE_READ`. It is flushed with `FlushFileBuffers`, then renamed with `NtSetInformationFile(FileRenameInformation)`, with `RootDirectory` = the pinned folder and `ReplaceIfExists = FALSE`; a test proves that `RootDirectory` is honoured. The new name is flushed on the same handle. A failure there is reported and never deletes the final name. Delete-on-close is a later addition; its kill windows leave staging leftovers.
- **PM. Unnamed file, cloned through its descriptor (macOS APFS; step 2 or later, after evidence).** Checked on APFS, macOS 27.0:
  - `fclonefileat` from a file with no name (link count 0) succeeds, with identical content;
  - it returns `EEXIST` without touching an existing name;
  - mode 0444 and the modified time carry over;
  - mode `000` fails with `EACCES`.
  Not used until there is power-loss evidence: Apple's documented APFS crash protection plus an unplug test on real hardware.
- **P3. Private staged rename (macOS and other volumes without P1; step 2).** A part in a `0700` staging folder, published with `renameat2(..., RENAME_NOREPLACE)` or `renameatx_np(..., RENAME_EXCL)` between pinned folders. Entry criteria before any P3 code:
  - **Owning the stage.** Between `mkdirat` and `openat`, someone who can rename entries in the parent could put their own folder in its place, and `O_NOFOLLOW` would accept it.
    - The stage is created and removed only where the parent itself is protected: its owner, mode, ACLs and mount policy must leave renames in it to the current user.
    - The run checks this on the parent's descriptor before `mkdirat`, and refuses P3 where it can't establish it.
    - `EEXIST` on `mkdirat` is a collision: the run picks another id and never adopts an existing folder.
    - Tests substitute a folder at the create step and at the remove step.
  - **Trust boundary.** Under that protection, nothing but the current user can change the stage. The person's own processes are trusted not to write inside HatchZip's staging folders. Identity checks before and after the rename turn a violation into an error, but cannot stop it.
  - **FAT32 and VFAT** follow the decided mount policy above.

**Rules for every publisher**

- **R1. A run touches only what it created.** P1 files are discarded by closing their descriptor.
- **R2. Durable, then named.** A file is published only after a flush that started after its last data *and* metadata change (mode, time) has returned. Every fallback copy is a new inode with its own mode, time and flush.
- **R3. Taken means kept.** If the final name exists at publish time, the existing file stays, the run discards its own copy, and the path is listed as kept. Any other failure is an error.
- **R4. Counted when published.** `files` and `bytes` grow at publish, not at staging. A kept file is counted only as kept.
- **R5. Archive names.** Entries whose component ends in `.hatchzip-pipe` (any case) stay refused, as now. An entry or hard-link source with a component matching the staging pattern `.hatchzip-pipe-<16 hex>` (any case) is read past and listed as skipped. `engine::writing_suffix` is not changed, so in-place extraction and `pack` behave as now.
- **R6. No lock file and no state folder.**

**Two runs into one folder (P1):**
- They extract the same name: whichever `linkat` comes first wins. The other gets `EEXIST`, keeps the winner's file, which is whole by R2, and closes its own.
- A run is killed: it leaves nothing.
- Neither run ever removes a file.

This closes, on P1 volumes, a hole main has: a rerun's leftover cleanup can unlink a live `NAME.hatchzip-pipe`, and the other run's rename by path then publishes a partial file.

**Each #351 finding against this model**

| Finding | Why it cannot happen here |
|---|---|
| Lock file in the output deleted a person's file at that name | No lock file, and no run removes anything another run left. |
| Symlinked output retargeted mid-run splits writes from cleanup | The output is resolved once; everything is relative to pinned folders. |
| Android `File::try_lock` returns `Unsupported` | Correctness needs no lock. |
| A tar hard link to the lock name or to a live part | No lock; P1 files have no name; link sources must be files this run published (section 5). |
| 0555 output root with a writable subfolder | Nothing is created in the root unless an entry is there; the root is opened with search permission only. |
| Different state folders; `$HOME` default; Windows legacy file index | No state folder; Windows is unchanged until step 2, which renames through handles. |
| `report.hatchzip-pipe-backup` deleted by pattern cleanup | No run removes anything another run left. |
| Races between the locked file and the path renamed or unlinked | P1 publishes through the descriptor into a pinned folder. |
| Unix rename fallback replaces a late arrival | Never used by the new publishers (R0). |
| Hard-link copy fallback and Windows symlink text share `NAME.hatchzip-part` | The copy is a new P1 file (section 5); Windows is unchanged until step 2. |
| 0444 copies and leftovers | Files are created `0600` and get their mode through the descriptor; P1 leaves nothing. |
| A longer suffix broke 240-byte names | P1 files have no name until published. |

## 3. Making files durable

**Step 1** flushes each P1 file on its own, after its data, mode and time are set and before `linkat`. That is one `fsync` per file on Linux, as on main.

**Step 3** adds batching only where a measurement shows a gain. Linux stays per file by default, and f2fs stays off any allowlist.
- **Batches.** A batch holds at most 64 files, the size measured in #351, and a byte limit to be set from measurement. On `EMFILE` the batch is committed early and the limit halves.
- **Ownership.** `stream::extract` takes any `Read`, so cancellation belongs to the CLI. The CLI reads stdin on its own thread into a bounded channel and hands core a reader that waits with a timeout and checks a stop flag. Core's stream thread owns the file it is writing, and the committer thread owns finished files and their descriptors until each is published or discarded.
- **Failures.** A committer failure sets a shared error and the stop flag. The stream thread's next read or hand-off sees it and returns that error. On stop, the stream thread discards its unfinished file, and the CLI exits without waiting for its blocked stdin thread.
- **The anchor** is the first file the batch flush covers.

| System | Stage per file | Batch flush | Flushed alone instead |
|---|---|---|---|
| macOS | `fsync` | One `F_FULLFSYNC` on the anchor. Apple's `fcntl(2)`: "data that had been fsync'd on the same device before is guaranteed to be persisted when this call returns" | Not APFS or HFS+, or not the anchor's device (`macos.rs::covered`) |
| Linux | Nothing | `syncfs` on the anchor, opened before the batch's writes (errors reported on 5.8 and later) | Off by default; on only for ext4, xfs and btrfs if the Linux timing, including a busy disk, shows a gain |
| Windows | Nothing | `FlushFileBuffers` on each held handle, several at a time | Per file in any case; parallel only if measured faster |
| Android | `sync_all` | None | Every file in shared storage; see below |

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
- **App-private storage** (ext4 or f2fs; the summary line does not say which) favors one `syncfs`: 25,993/s against 11,375/s for `each` on the OnePlus. Parallel flushes were slower for 1 MiB files: 534 against 871.
- **Android follows the Linux rule in step 1:** P1 wherever `O_TMPFILE` works (expected in app-private storage), and main's path elsewhere. The probe gains checks for `O_TMPFILE` and `linkat` through `/proc/self/fd` in both storages, which tell which path a phone takes.

## 4. Staging folders and leftovers (step 2)

Step 1 has no staging folders. P1 leaves nothing, and main's path keeps its own leftover rule on the volumes that use it. For P2 and P3:

- **The staging folder** is `.hatchzip-pipe-<16 hex>`, with a random id per run, created under the protection rule in P3's entry criteria. The run then:
  1. opens it separately with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW` and checks its identity against the `mkdirat` result;
  2. takes `flock(LOCK_EX)` on that descriptor;
  3. writes the marker `.hatchzip-run`.

  On Windows the run holds a handle without `FILE_SHARE_DELETE`. Staging locks count toward the 64-descriptor budget. A run retires each stage once its destination folder is done: it removes its own staged files, then the folder, through the protected parent.
- **Leftovers are listed, never removed,** by any later run or command.
  - The listing gives the folder and, when it can tell, the size, plus a status: "in use" only when its own `flock(LOCK_EX | LOCK_NB)` fails with `EWOULDBLOCK`, or the Windows `DELETE` open fails with a sharing violation; "not in use" when the lock is taken; "unknown" for any other error, an unreadable folder, or a lockless volume.
  - A stage seen in the short time between its creation and its creator taking the lock shows as "not in use". That is harmless, because the listing removes nothing.
  - A run that read an empty stream has created no stage.
- `a_leftover_part_file_is_replaced` (`stdin.rs`) expects main's removal of a leftover `NAME.hatchzip-pipe`. On a P1 volume, as in Linux CI's temp folder, the run never touches that file. The test changes to `a_leftover_part_file_is_left_alone` for P1 volumes and keeps its current expectation where main's path is used. Its expectation changes, so it is flagged for approval.

## 5. Links

- **Symbolic links:** `symlinkat(target, dir_fd, name)` refuses an existing name, and `EEXIST` means kept.
- **Eligible hard-link sources: only files this run published and flushed through P1.** The run records each published file's pinned folder, name, and its identity by `statx` on its own descriptor before closing it: device, inode, birth time, size, modification and change time.
  - A source that is a kept or pre-existing file, a folder, a link, or anything not published by this run is not eligible. The link is not made, and it is listed as "not linked: its source was not written by this run". Main links to such files, so this is a behavior change.
  - Copying from archive data instead would need the stream to give the bytes again, which it cannot.
- **Making the link** (P1 volumes):
  1. Open the source beneath its pinned folder with `O_PATH | O_NOFOLLOW`. An `O_PATH` open never blocks, even on a FIFO.
  2. `statx` it. It must be a regular file whose identity matches the record, so it is the same inode, unchanged since it was flushed. On a mismatch the link is not made, and it is listed.
  3. `linkat(AT_FDCWD, "/proc/self/fd/N", dir_fd, name, AT_SYMLINK_FOLLOW)`. `EEXIST` means kept.
- **Copy fallback** (`EXDEV`, `EMLINK`, `EPERM` from `linkat`):
  1. Reopen the same inode for reading through `/proc/self/fd/N` with `O_RDONLY`. That happens only after the regular-file check, so it cannot block.
  2. Check the identity again.
  3. Copy into a new P1 file, which gets the source's mode and time and its own `fsync`, then publish it and list it as "copied, not linked".

  A source whose mode denies reading (mode `000`, for example) cannot be copied, and the link is listed as not made.
- **Topology after a power cut.** Names are not flushed, so a power cut can keep alias `b` and lose source `a`. A rerun then writes `a` as a new file, and `a` and `b` become two whole files with identical content. Nothing is short. This weaker outcome is documented rather than paid for with folder flushes.
- On volumes using main's path, links are made as on main.

## 6. Proof (step 1)

Every crash check compares each surviving final file with its source byte for byte, and checks its mode and modified time. Each test for a hole also runs against main, to show it catches what it is for.

**Ordering checker.** In debug builds, P1 goes through a commit layer that records the events for each inode: last data write, last metadata change (mode, time), flush start, flush end, publish. A checker asserts that every publish comes after the end of a flush that started after both the last write and the last metadata change of that inode. Fallback copies are their own inodes and are checked the same way. Unit tests inject:
- a failing `fsync`;
- `EEXIST` on `linkat`;
- each capability error, which must change the path;
- `ENOSPC`, `EDQUOT` and `EIO`, which must not;
- an unflushed fallback copy, which the checker must catch.

An optional Linux CI job replays the stream on ext4 over `dm-log-writes` and checks every recorded crash state for no short or wrong-mode final file.

**`crates/cli/tests/stdin.rs`** (Linux, P1):
1. **People's files survive:** `x.hatchzip-pipe`, `report.hatchzip-pipe-backup`, a person's folder `.hatchzip-pipe-0123456789abcdef`, and case variants. All are unchanged after an empty tar, a normal tar, and a killed run rerun.
2. **Two runs, one folder:** two slow pipes of the same archive, plus two archives sharing names. Both exit 0, every final file equals one source whole, and `kept` lists exactly the names the other run won. Repeated 20 times.
3. **A kill leaves nothing:** `SIGKILL` mid-file, then no new entry exists anywhere in the output, and the rerun completes.
4. **Capability fallback:** a knob forces `O_TMPFILE` to fail on one volume, then `linkat` to fail on one file. Both go through main's path with identical output. `ENOSPC` exits as `NoSpace`.
5. **Permissions:** entries of mode `000`, `0444` and `0755` publish with that mode and their time.
6. **R5:** an archive holding a staging-pattern folder, and a hard link into one, both extract with those entries skipped. `x.hatchzip-pipe` is still refused.
7. **Counts:** a kept file is counted only as kept.
8. **Hard links:**
   - to a file this run published: a real link to the same inode;
   - to a pre-existing source with different bytes: not linked, listed, and the file untouched;
   - a source replaced after publishing (knob): not linked;
   - a source that became a FIFO (knob): validation does not block;
   - `EXDEV` (knob): copied, flushed, listed;
   - a taken alias name: kept.
9. **Folders:**
   - a 0300 output;
   - a 0555 root with a writable subfolder;
   - an output symlink retargeted mid-run;
   - a created folder replaced before its metadata is applied: not touched, and listed;
   - a pre-existing folder's mode and time: never changed.
10. **Descriptor budget:** more than 64 folders: evicted folders are reopened by identity, and one replaced while evicted stops the run.
11. **Mixed volumes:** a tmpfs (P1) and a VFAT image (main's path, if the runner can mount one) below the output, each extracting identically.

**Drive steps (`tar-stdin`):** on Linux CI, the kill-and-rerun step expects nothing left, and a new two-runs step expects identical output and nothing left. On macOS, behavior is unchanged in step 1.

Not provable here: a real power cut. The ordering checker, the `dm-log-writes` crash states and the flush order are the evidence.

## 7. Steps

**Step 1, the first code change: Linux P1 only, no batching.**
- Linux and Android volumes where `O_TMPFILE` works get:
  - the output resolved once, with pinned traversal, identity by `statx` with birth time, and the 64-descriptor budget;
  - descriptor-relative folder metadata, on created folders only;
  - P1 with capability-only fallback to main's path;
  - R0 to R6;
  - hard links only to files this run published, otherwise not made or copied as in section 5;
  - one `fsync` per file.
- Every other volume, including all of macOS and Windows, keeps main's path unchanged.
- Tests: section 6.

**Step 2.** Two parts:
- **macOS and Linux volumes without P1:** P3, once its entry criteria pass. That brings the decided exFAT refusal, the FAT32 mount policy, staging folders and list-only leftovers.
- **Windows:** P2 baseline. PM on APFS once there is evidence.

**Step 3.** The committer, CLI cancellation and signal handling, then batching only where measured.

## Open questions

- The FAT32 mount policy: whether macOS `msdos` USB mounts really keep other users from writing (see the `noowners` note in R0).
- PM's power-loss evidence, and delete-on-close on each Windows file system.
- Batch sizes and timing limits (step 3).

## Later, not part of this change

- **Parallel file writers on FUSE.** Four threads, each writing and flushing its own 1 MiB files, nearly doubled shared-storage throughput on both phones: 325/s against 168/s on the OnePlus, 472/s against 210/s on the S25 (#355). It applies to the in-place engine first.
- **`hatchzip clean DIR`,** listing leftovers across a tree.
- **`pack` and staging folders.** `pack` could skip or warn about `.hatchzip-pipe-<hex>` folders in its sources.
- **In-place extraction** uses the same `rename_no_replace_fallback`. Whether it should refuse such volumes the way R0 does is a separate question.
