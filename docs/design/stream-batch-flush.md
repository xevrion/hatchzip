# Batched flushes for `extract -`

Status: design for review, sixth revision. No code yet. Section 7 scopes the first code change to Linux anonymous files (P1) only.

`hatchzip extract -` (`crates/core/src/stream.rs`) writes each tar entry to `NAME.hatchzip-pipe`, calls `sync_all` on it, then renames it with no-replace. On macOS `sync_all` is `F_FULLFSYNC`, so 2,000 files of 100 B take about 8.5 s. Batching the flush took that to 0.43 to 0.87 s with identical output, measured in #351's history (release builds, macOS 27.0, `.verify-artifacts/2026-12-11-pipe-bench/measurements.txt`, sections 5 to 7). #351 shipped without batching because each concurrency design tried there opened new holes. This document fixes the model first, lands it in small steps, and adds batching last. Only the command line calls `extract -`; the Android app does not.

## 1. The guarantee

For files published by the new publishers (P1 in step 1; P2, P3 and PM later):

1. **Whole under its final name.** After a crash, a kill or a power cut, every file under an entry's final name has all of its bytes and the mode and modified time the archive gives it.
2. **Nothing a person has is removed or replaced.** A run removes or renames only files it created itself during that run. It never removes anything another run left, and never changes the mode or time of a folder it did not create. Anything else at a path it needs is kept and listed, as `extract -` does today.
3. **No leftovers where the system allows it.** A killed P1 run leaves no staged files. Folders it created and entries it already published remain. Later publishers confine leftovers to a staging folder of their own, which is listed and never removed (section 4).

**States after a crash.** For each entry the run had reached, exactly one of these holds:
- the final name is absent;
- the final name holds the whole file, with its mode and time.

Which final names survive is not a prefix of the stream: a power cut can keep any subset of the names a run published, since folders are not flushed. No name has to be durable for guarantees 1 and 2. A rerun keeps every whole file already there and writes the rest. Hard links are weaker; see section 5.

A run on main's path, which every mount without a new publisher keeps until its step lands, has main's guarantees and limits, unchanged.

## 2. Model: nothing shared, publish through the file

Concurrent runs into one folder are allowed on mounts where a run can publish without replacing, atomically. No run can reach another run's work in progress, so correctness needs neither detection nor a lock.

**The output folder.** The path the person gives is resolved once, at start, following any symlinks in it, as `extract -` does today. The folder it names is opened with `O_PATH | O_DIRECTORY` on Linux, which needs only search permission, so a 0300 output works. Nothing below that folder is ever followed through a link.

**R0. Which path a run takes, decided once, before anything is created.** `extract -` creates the output folder first if it does not exist, as today. Then, before reading the first entry, the run probes the output's mount: it opens `openat(out_fd, ".", O_TMPFILE | O_RDWR, 0600)` and closes it at once. That creates no name and changes nothing visible. The probe also needs `/proc/self/fd` on procfs, checked with `statfs` (`PROC_SUPER_MAGIC`).
- **Main's path:** only on a *positively identified* lack of support:
  - `O_TMPFILE` fails with `EOPNOTSUPP` or `EISDIR` (the kernel or file system has none);
  - `/proc` is not procfs;
  - `statx` fails with `ENOSYS` (Linux 3.11 to 4.10 have `O_TMPFILE` but not `statx`) or `EPERM` (a sandbox that forbids it).
- **No write permission.** The kernel checks write permission before it checks for support, so `EACCES` or `EPERM` from the probe says nothing about support. The run then decides by the output's file system type (`fstatfs`): one of the known local types (ext4, xfs, btrfs, f2fs, tmpfs, overlayfs, zfs, bcachefs) means P1, and anything else (NFS, CIFS, FUSE, FAT) means main's path.
- **P1 run:** every other probe result, success or any other error (`EDQUOT`, `ENOSPC`, `EROFS`, `EIO`). The error is not reported by the probe. It comes back only when an operation actually needs to write in that folder. So a 0555 output root with a writable subfolder works, and a rerun that only keeps existing files still completes when there is no space or inode quota left. A folder below whose file system still refuses `O_TMPFILE` stops the run with the separate-volume error.
- The choice covers the whole run, whatever the stream turns out to hold: files, only folders, only links, or nothing. A P1 run never switches to main's path, and once a run is on P1, every publish failure other than `EEXIST` is an error. So a run never falls back mid-stream onto main's path, which re-resolves paths and removes `NAME.hatchzip-pipe` leftovers.
- **Other mounts below the output.** A P1 run that reaches a folder on another mount probes that mount the same way, before creating anything in it. It detects another mount by `STATX_MNT_ID`, or by the device number where the kernel does not report a mount id (before 5.8). Only a positive lack of support counts as failing. If the probe fails, the run stops with an error naming the folder: `<folder> is a separate volume that HatchZip cannot extract a stream into safely together with <output>. Extract into it separately.` Files already published stay whole. That is a behavior change for this rare layout.
- **Android** keeps main's path in step 1. Its SELinux policy may deny `linkat` through `/proc`, which a P1 run would then report as an error on every run. The #355 probe gains `O_TMPFILE` and `linkat` checks first, and Android moves to P1 only on that evidence.
- **Decided (Yash, 2026-12-12), from step 2:**
  - `extract -` refuses exFAT on macOS. Measured on macOS 27.0 with throwaway images: exFAT returns `ENOTSUP` for `RENAME_EXCL` and has no hard links or clones. The error, with exit status 1: `<folder> is on a volume that cannot refuse an existing name when a file is renamed into place (exFAT on macOS, for example), so extracting a stream into it could replace a file of yours. Extract into a folder on another volume.`
  - FAT32 and VFAT are allowed for P3 only when the mount itself guarantees that only the mounting user can write to it (the macOS `msdos` default for USB drives). Every other FAT volume is refused with the same kind of message.
  - Open point: the image `hdiutil` attached for this document showed `noowners` in its mount flags, which may mean ownership is ignored. Step 2 confirms with a second account before relying on it.

**Pinned folders (P1 runs).** Every folder below the output is reached one component at a time from the output's descriptor, with `openat(parent_fd, name, O_PATH | O_DIRECTORY | O_NOFOLLOW)`. A missing folder is made with `mkdirat` first. Every create, publish, link and existence check is relative to a pinned folder, never to a path. A folder retargeted, renamed or replaced later does not redirect the run. This replaces `link_on_the_way` in P1 runs.
- **Identity.** Each pinned folder's identity is recorded with `statx` on its descriptor (`AT_EMPTY_PATH`): device, inode and birth time. The run checks `stx_mask & STATX_BTIME` first; a file system that does not return a birth time is recorded without one.
- **Budget.** The output's descriptor is held for the whole run and is never evicted. It counts toward a total of 64 descriptors, along with up to two transient descriptors used while walking a path and the one P1 file being written. The remaining 60 hold pinned folders, evicted least recently used.
- **Reopening an evicted folder.** It is walked again from the output's descriptor and must match its recorded identity, birth time included, or the run stops with an error. Where there is no birth time, every folder this run created is never evicted, so the pin is kept rather than failing. That includes implicit parents, whose own header can arrive later in the stream. If that exceeds the budget, the run raises its soft `RLIMIT_NOFILE` toward the hard limit, and stops with an error only if that is not enough.

**Folders the run creates.** Missing parents above the output get the usual `mkdir -p` permissions. The Linux probe creates the output itself with mode `0755` before the process umask. A P1 run uses the same mode below it so that other users cannot rename entries while the run sets folder metadata. An existing output keeps its permissions.

After making links, the run applies archived modes and times deepest first. It then restores the usual `0777 & !umask` permissions on folders without a header, also deepest first, and finally on the output if it created it. An archived mode that removes the owner's search permission waits for the second pass so the run can still reopen an evicted child.

The run reads the octal `Umask` field in `/proc/self/status` without changing the process umask. If the probe chooses the part-file path, it restores a new output's permissions before handing it over. Restoring the default preserves the setgid bit inherited from the parent. If the mask is unavailable or the mount refuses the default mode, the folder keeps its creation permissions.

Two conditions govern metadata changes below the output:
- **Only folders this run created.** A folder that already existed never gets the archive's mode or time, even when nothing is created inside it.
- **Only where the parent stops substitution.** Between `mkdirat` and the first `openat`, anyone who can rename entries in the parent could put their own folder in that place, and `O_NOFOLLOW` would accept it. So a created folder counts as the run's own only when its parent, checked on the parent's descriptor, allows no one else to rename entries in it. That means all of these:
  - the parent is owned by the current user or by root;
  - it has no group or other write permission, or it has the sticky bit, so others cannot rename a folder the current user owns;
  - it has no POSIX ACL (`system.posix_acl_access`) granting more;
  - the mount type enforces permissions (ext4, xfs, btrfs, f2fs, tmpfs, overlayfs, zfs, bcachefs).

  Where any of these fails, the run still writes into the folder but leaves its permissions and time alone. The warning lists only folders with an archive header. In particular, an existing group-writable output without the sticky bit leaves its immediate children unprotected (#920). A folder whose identity no longer matches at the end is treated the same way.
- **Trust boundary.** These checks keep other users out. A process running as the extracting user can still put its own folder in place before the first open. Such processes are trusted not to change the output tree while a run is in progress. P3's staging folders will use the same boundary.
- **Metadata goes through the pinned handle.** The pinned `O_PATH` descriptor is used with `chmod` and `utimensat` on `/proc/self/fd/N`, which act on the pinned inode. So a folder that is searchable but not readable by its owner (umask `0477`, for example) still gets its mode and time. There is no `O_RDONLY` reopen.
- **Archived modes are masked with `0o777`.** Setuid, setgid and sticky bits from a tar header are never applied to files, copies or folders.

This replaces the path-based `folders::apply` in P1 runs.

**Publishers:**

- **P1. Anonymous file, linked through its descriptor (Linux; step 1).**
  1. Before anything is written, the run checks `fstatat(dir_fd, name, AT_SYMLINK_NOFOLLOW)` on the pinned folder. If something is already at the name, the entry is read past and listed as kept, as today, so a rerun short of space skips existing files without writing them.
  2. The file is created with `openat(dir_fd, ".", O_TMPFILE | O_RDWR, 0600)` and written. SHA-256 is computed over the bytes as they are written, using the `sha2` crate core already depends on; section 5 uses it.
  3. Mode and time are set through the descriptor (`fchmod`, `futimens`), *then* `fsync` (section 3).
  4. The file is published with `linkat(AT_FDCWD, "/proc/self/fd/N", dir_fd, name, AT_SYMLINK_FOLLOW)`. The source is the inode the run holds and the destination is the pinned folder. `EEXIST` makes it an atomic no-replace: the name appeared after the check in step 1, the file is kept, and the run closes its own.
  5. Any other `linkat` failure is an error.

  A killed run leaves nothing. Old `NAME.hatchzip-pipe` files from earlier runs or releases stay in place and keep using space; P1 neither uses nor removes them.
- **P2. Staged handle, renamed through the handle (Windows; step 2).** The baseline: a part in the run's staging folder, opened with `CREATE_NEW`, `DELETE` and write access, and share mode `FILE_SHARE_READ`. It is flushed with `FlushFileBuffers`, then renamed with `NtSetInformationFile(FileRenameInformation)`, with `RootDirectory` = the pinned folder and `ReplaceIfExists = FALSE`; a test proves that `RootDirectory` is honoured. The new name is flushed on the same handle. A failure there is reported and never deletes the final name. Delete-on-close is a later addition; its kill windows leave staging leftovers.
- **PM. Unnamed file, cloned through its descriptor (macOS APFS; step 2 or later, after evidence).** Checked on APFS, macOS 27.0:
  - `fclonefileat` from a file with no name (link count 0) succeeds, with identical content;
  - it returns `EEXIST` without touching an existing name;
  - mode 0444 and the modified time carry over;
  - mode `000` fails with `EACCES`.
  Not used until there is power-loss evidence: Apple's documented APFS crash protection plus an unplug test on real hardware.
- **P3. Private staged rename (macOS and other mounts without P1; step 2).** A part in a `0700` staging folder, published with `renameat2(..., RENAME_NOREPLACE)` or `renameatx_np(..., RENAME_EXCL)` between pinned folders. Entry criteria before any P3 code:
  - The stage is created and removed only under a parent that stops substitution, by the same test as "Folders the run creates" plus the decided FAT mount policy. P3 is refused where that cannot be established.
  - `EEXIST` on `mkdirat` is a collision: the run picks a new id and never adopts an existing folder.
  - Tests substitute a folder at the create step and at the remove step.
  - The person's own processes are trusted not to write inside HatchZip's staging folders. Identity checks before and after the rename turn a violation into an error, but cannot stop it.

**Rules for every publisher**

- **R1. A run touches only what it created.** P1 files are discarded by closing their descriptor.
- **R2. Durable, then named.** A file is published only after a flush that started after its last data and metadata change (mode, time) has returned. Every fallback copy is a new inode with its own mode, time and flush.
- **R3. Taken means kept.** If the final name exists at publish time, the existing file stays, the run discards its own copy, and the path is listed as kept. Any other failure is an error.
- **R4. Counted when published.** `files` and `bytes` grow at publish, not at staging. A kept file is counted only as kept.
- **R5. Archive names.** Entries whose component ends in `.hatchzip-pipe` (any case) stay refused, as now. An entry or hard-link source with a component matching the staging pattern `.hatchzip-pipe-<16 hex>` (any case) is read past and listed as skipped. `engine::writing_suffix` is not changed, so in-place extraction and `pack` behave as now.
- **R6. No lock file and no state folder.**

**Two runs into one folder (P1):**
- They extract the same name: whichever `linkat` comes first wins. The other gets `EEXIST`, keeps the winner's file, which is whole by R2, and closes its own.
- A run is killed: it leaves nothing.
- Neither run ever removes a file.

This closes, on P1 mounts, a hole main has: a rerun's leftover cleanup can unlink a live `NAME.hatchzip-pipe`, and the other run's rename by path then publishes a partial file.

**Each #351 finding against this model**

| Finding | Why it cannot happen here |
|---|---|
| Lock file in the output deleted a person's file at that name | No lock file, and no run removes anything another run left. |
| Symlinked output retargeted mid-run splits writes from cleanup | The output is resolved once; everything is relative to pinned folders; a P1 run never switches paths. |
| Android `File::try_lock` returns `Unsupported` | Correctness needs no lock. Android stays on main's path in step 1. |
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
- **Android stays on main's path in step 1** (R0). The probe gains checks for `O_TMPFILE` and `linkat` through `/proc/self/fd` in both storages, which decide whether it moves to P1.

## 4. Staging folders and leftovers (step 2)

Step 1 has no staging folders. P1 leaves nothing, and main's path keeps its own leftover rule in runs that use it. For P2 and P3:

- **The staging folder** is `.hatchzip-pipe-<16 hex>`, with a random id per run, created under the substitution rule above. The run then:
  1. opens it separately with `O_RDONLY | O_DIRECTORY | O_NOFOLLOW` and checks its identity against the `mkdirat` result;
  2. takes `flock(LOCK_EX)` on that descriptor;
  3. writes the marker `.hatchzip-run`.

  On Windows the run holds a handle without `FILE_SHARE_DELETE`. Staging locks count toward the descriptor budget. A run retires each stage once its destination folder is done: it removes its own staged files, then the folder, through the protected parent.
- **Leftovers are listed, never removed,** by any later run or command.
  - The listing gives the folder and, when it can tell, the size, plus a status: "in use" only when its own `flock(LOCK_EX | LOCK_NB)` fails with `EWOULDBLOCK`, or the Windows `DELETE` open fails with a sharing violation; "not in use" when the lock is taken; "unknown" for any other error, an unreadable folder, or a lockless volume.
  - A stage seen in the short time between its creation and its creator taking the lock shows as "not in use". That is harmless, because the listing removes nothing.
  - A run that read an empty stream has created no stage.

## 5. Links (P1 runs)

- **Symbolic links:** `symlinkat(target, dir_fd, name)` refuses an existing name, and `EEXIST` means kept.
- **Eligible hard-link sources: only files this run published and flushed through P1.** For each published file the run records its pinned folder, its name, its SHA-256, and its identity by `statx` on its own descriptor before closing it: device, inode, birth time if the mask has it, size, modification time.
  - A source that is a kept or pre-existing file, the target of a stopped earlier run, a link entry itself (a chained alias), a folder, or anything not published by this run is not eligible. The alias is not made, and it is listed as "not linked: its source was not written by this run".
  - Copying from archive data instead would need the stream to give the bytes again, which it cannot.
- **Aliases are grouped by source.** Links are made after every file is published. For each source with one or more aliases:
  1. **Pinned at publish.** The source is the published inode itself: after its `linkat`, the run keeps an `O_PATH` descriptor on it (by reopening the name it just made and checking its identity). This lets direct aliases link to that exact inode later.
     - Where the file system reports a birth time, the pin may be dropped to save descriptors, because an identity check with birth time cannot be fooled by inode reuse. The source is then reopened beneath its pinned folder with `O_PATH | O_NOFOLLOW`, which never blocks, even on a FIFO.
     - Without birth time, pins are kept for every published file while the raised descriptor limit allows. A source whose pin was dropped there is never linked directly. It gets the SHA-256-checked copy below, or the alias is listed as not linked.
  2. `statx` once. The file must be regular and match the record; the change time is not compared, since linking changes it. On a mismatch the whole group is listed as not linked.
  3. Make every alias of the group from that one descriptor with `linkat(AT_FDCWD, "/proc/self/fd/N", dir_fd, name, AT_SYMLINK_FOLLOW)`. `EEXIST` means that alias is kept.

  Direct links assume nothing outside the run writes to a file it has just published. Those bytes are the person's from the moment they have a name, and HatchZip does not lock them.
- **Copy fallback** (`EXDEV`, `EMLINK`, `EPERM` from `linkat`):
  1. Reopen the same inode for reading through `/proc/self/fd/N` with `O_RDONLY`. That happens only after the regular-file check, so it cannot block.
  2. Copy into a new P1 file while computing SHA-256 over the copied bytes.
  3. Compare the result with the hash recorded when the source was written. A mismatch means the source changed after it was published: the copy is discarded and the alias is listed as not linked.
  4. Otherwise the copy gets the source's recorded mode (masked `0o777`) and time and its own `fsync`, is published, and is listed as "copied, not linked".

  A source whose mode denies reading (mode `000`, for example) cannot be copied, and the alias is listed as not linked.
- **Topology after a power cut.** Names are not flushed, so a power cut can keep alias `b` and lose source `a`. A rerun then writes `a` as a new file, and `b` is kept, so the two are separate whole files with identical content. Nothing is short. This weaker outcome is documented rather than paid for with folder flushes.
- In runs on main's path, links are made as on main.

## 6. Proof (step 1)

Every crash check compares each surviving final file with its source byte for byte, and checks its mode and modified time. Each test for a hole also runs against main, to show it catches what it is for.

**Ordering checker.** In debug builds, P1 goes through a commit layer that records the events for each inode: last data write, last metadata change (mode, time), flush start, flush end, publish. A checker asserts that every publish comes after the end of a flush that started after both the last write and the last metadata change of that inode. Fallback copies are their own inodes and are checked the same way. Unit tests inject:
- a failing `fsync`;
- `EEXIST` on `linkat`;
- any other `linkat` error, which must stop the run and never switch paths;
- the R0 probe results: `EOPNOTSUPP`, `EISDIR` or no procfs goes to main's path, and every other result (`EACCES`, `EDQUOT`, `ENOSPC`, `EIO`) chooses P1;
- an unflushed fallback copy, which the checker must catch.

An optional Linux CI job replays the stream on ext4 over `dm-log-writes` and checks every recorded crash state for no short or wrong-mode final file.

**`crates/cli/tests/stdin.rs`** (Linux, P1):
1. **People's files survive:** `x.hatchzip-pipe`, `report.hatchzip-pipe-backup`, a person's folder `.hatchzip-pipe-0123456789abcdef`, and case variants. All are unchanged after an empty tar, a normal tar, and a killed run rerun. A planted `big.pak.hatchzip-pipe` stays in place and the entry is extracted.
2. **Two runs, one folder:** two slow pipes of the same archive, plus two archives sharing names. Both exit 0, every final file equals one source whole, and `kept` lists exactly the names the other run won. Repeated 20 times.
3. **A kill leaves no staged file:** `SIGKILL` mid-file. Only published entries and created folders exist; nothing is left under a name the archive does not have. The rerun completes.
4. **R0 dispatch:**
   - a stream of only folders, of only symlinks, and an empty stream each take the path the probe chose and create nothing before it;
   - a knob makes the probe report "unsupported": the whole run uses main's path, with identical output;
   - a knob makes a later `linkat` fail with `EPERM`: the run stops with an error, and no `NAME.hatchzip-pipe` is created or removed;
   - a tmpfs mounted below a P1 output (where the runner allows it) extracts through P1, and a knob reporting it unsupported stops the run before anything is created there.
5. **Space:** a rerun into a folder already holding every file, with too little space for any of them, skips them all as kept and exits 0.
6. **Permissions:** entries of mode `000`, `0444` and `0755` publish with that mode and their time. A setuid, setgid and sticky entry (`07755`) publishes as `0755`. A probe on a 0555 output root with a writable subfolder chooses P1, and the run succeeds. A rerun with a full inode quota that only keeps files succeeds. With umask `0477`, created folders still get their archive mode.
7. **R5:** an archive holding a staging-pattern folder, and a hard link into one, both extract with those entries skipped. `x.hatchzip-pipe` is still refused.
8. **Counts:** a kept file is counted only as kept.
9. **Hard links:**
   - one alias to a file this run published: a real link to the same inode;
   - two and three aliases to one source: all linked;
   - an alias to a pre-existing source with different bytes: not linked, listed, and the source untouched;
   - a chained alias: not linked, listed;
   - a source replaced after publishing (knob): not linked;
   - a source that became a FIFO (knob): validation does not block;
   - `EXDEV` (knob): copied, flushed, listed;
   - a write to the source during the copy fallback (knob): the copy is discarded and the alias is listed as not linked;
   - a taken alias name: kept.
10. **Folders:**
    - a 0300 output, run as an unprivileged user (CI drops to a non-root account);
    - a 0555 root with a writable subfolder;
    - an output symlink retargeted mid-run;
    - a created folder swapped between `mkdirat` and the first `openat` (knob): its metadata is not applied, and it is listed;
    - a created folder under a parent others can write to, without the sticky bit: metadata not applied, listed;
    - with umask `0002`, a new output, its new parents and implicit folders end up at `0775`, and an existing `0755` output stays `0755`;
    - an archive folder entry for a folder that already exists, with nothing created inside it: mode and time unchanged.
11. **Descriptor budget:** an archive with more than 60 folders evicts and reopens folders by identity, and one replaced while evicted stops the run. On a file system without birth time (knob), created folders awaiting metadata stay pinned and the run completes.

**Drive steps (`tar-stdin`):** on Linux CI, the kill-and-rerun step expects nothing left, and a new two-runs step expects identical output and nothing left. On macOS, behavior is unchanged in step 1.

**Timing:** 2,000 files of 100 B and one 1 GiB file, release builds, main against the branch, on Linux, recording what the per-file SHA-256 costs. The copy fallback keeps SHA-256 either way.

Not provable here: a real power cut. The ordering checker, the `dm-log-writes` crash states and the flush order are the evidence.

## 7. Steps

**Step 1, the first code change: Linux P1 only, no batching.**
- **The R0 probe** on the output's mount before the first entry, which picks P1 or main's path for the whole run. Other mounts below a P1 output are probed before use.
- **In P1 runs:**
  - the output resolved once, with pinned traversal, `statx` identity with the birth-time mask checked, and the 64-descriptor budget with the output held outside eviction;
  - the early kept check through the pinned folder;
  - P1 with one `fsync` per file, and no switching after the probe;
  - new folders protected until their children are set, with archive metadata only on folders the run created under a parent that stops substitution;
  - hard links grouped by source, only to files this run published, with the hash-checked copy fallback;
  - R1 to R6.
- **Every other mount,** including all of macOS, Windows and Android, keeps main's path unchanged.
- **Tests:** section 6. On P1 runs, which include Linux CI's temp folder, `a_leftover_part_file_is_replaced` (`stdin.rs`) becomes `a_leftover_part_file_is_left_alone`. It keeps its current expectation on main's path. Its expectation changes, so it is flagged for approval.
- **Behavior changes on Linux, for the doc and the release note:**
  - Aliases to pre-existing or kept files, to files a stopped earlier run left, and chained aliases are not linked; each is listed.
  - An alias whose source cannot be read for the copy fallback is not linked.
  - Old `NAME.hatchzip-pipe` files stay in place and keep using space.
  - Archive paths matching the reserved pattern `.hatchzip-pipe-<16 hex>` are skipped.
  - A folder created under a parent others can rename in keeps its default mode and time instead of the archive's, and is listed.
  - A volume mounted below the output that cannot take P1 stops the run.
  - Without birth time, created folders stay pinned until their metadata is set, which can raise the descriptor limit.

**Step 2.**
- macOS and Linux mounts without P1: P3, once its entry criteria pass, bringing the decided exFAT refusal, the FAT32 mount policy, staging folders and list-only leftovers.
- Windows: the P2 baseline.
- Android: P1, once the probe confirms it.
- APFS: PM once there is evidence.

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
