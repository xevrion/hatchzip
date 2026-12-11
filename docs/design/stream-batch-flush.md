# Batched flushes for `extract -`

Status: design for review, fourth revision. No code yet. Section 7 scopes the first code change.

`hatchzip extract -` (`crates/core/src/stream.rs`) writes each tar entry to `NAME.hatchzip-pipe`, calls `sync_all` on it, then renames it with no-replace. On macOS `sync_all` is `F_FULLFSYNC`, so 2,000 files of 100 B take about 8.5 s. Batching the flush took that to 0.43 to 0.87 s with identical output, measured in #351's history (release builds, macOS 27.0, `.verify-artifacts/2026-12-11-pipe-bench/measurements.txt`, sections 5 to 7). #351 shipped without batching because each concurrency design tried there opened new holes. This document fixes the model first and adds batching last. Only the command line calls `extract -`; the Android app does not.

## 1. The guarantee

1. **Whole under its final name.** After a crash, a kill or a power cut, every file under an entry's final name has all of its bytes and the mode and time the archive gives it.
2. **Nothing a person has is removed or replaced.** A run removes or renames only files it created itself during that run, and only where nothing else can have replaced them (the trust boundary in section 2). It never removes anything another run left. Anything else at a path it needs is kept and listed, as `extract -` does today.
3. **Bounded, visible leftovers.** Where the system allows it, a killed run leaves nothing. Elsewhere its leftovers are confined to a staging folder of its own. Later runs list them with their size and never remove them.

**States after a crash.** For each entry the run had reached, exactly one of these holds:
- the final name is absent;
- the final name holds the whole file.

Leftovers may also remain in the run's staging folders. Which final names survive is not a prefix of the batch or of the stream: a power cut can keep any subset of the names a run published, since folders are not flushed. No name has to be durable for guarantees 1 and 2. The exception is Windows, which flushes each new name as main does (section 3). A rerun handles any subset: it keeps every whole file already there and writes the rest. Hard links are weaker; see section 5.

**FAT32** has no journal. After a power cut, the guarantee covers what the file system's own repair (`fsck`, `chkdsk`) restores. A file is flushed in full before its name exists, so a repaired volume cannot show a short file under a final name, but the repair may drop names.

## 2. Model: nothing shared, publish through the file

Concurrent runs into one folder are allowed on volumes where a run can publish without replacing, atomically. A run that cannot do that on a volume refuses that volume (R0). No run can reach another run's work in progress, so correctness needs neither detection nor a lock.

**The output folder.** The path the person gives is resolved once, at start, following any symlinks in it, as `extract -` does today. The folder it names is opened and kept:
- Linux: `O_PATH | O_DIRECTORY`, which needs only search permission, so a 0300 output works;
- macOS: `O_SEARCH | O_DIRECTORY` where the SDK defines it, otherwise `O_RDONLY | O_DIRECTORY`, in which case a folder without read permission is refused with a message (a 0300 test confirms which case applies);
- Windows: a handle with `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT`.

Nothing below that folder is ever followed through a link.

**Pinned folders.** Every folder below the output is reached one component at a time from the output's descriptor (`openat` or `mkdirat` with `O_NOFOLLOW`, using the same flags as above; `NtCreateFile` with `RootDirectory` on Windows). Every create, publish and link is relative to a pinned folder, never to a path, so a folder retargeted, renamed or replaced later does not redirect the run. This replaces `link_on_the_way` for `extract -`.
- The run keeps at most 64 folder descriptors, evicting the least recently used.
- A folder opened again is walked again from the output's descriptor. Its device and inode must match what was recorded; otherwise the run stops with an error.

**R0. Strict no-replace publish, or refuse.** `extract -` never uses `rename_no_replace_fallback` (`unix.rs`): no check followed by a rename, and no falling through on a failed `link()`. The first file on a volume selects a publisher. If none is available, the run stops before publishing anything there, with: `<folder> is on a volume that cannot refuse an existing name when a file is renamed into place (exFAT on macOS, for example), so extracting a stream into it could replace a file of yours. Extract into a folder on another volume.` Exit status 1.
- **Decided (Yash, 2026-12-12):** `extract -` refuses exFAT on macOS. Measured on macOS 27.0 with throwaway images: exFAT returns `ENOTSUP` for `RENAME_EXCL` and has no hard links or clones. FAT32 (`msdos`) honors `RENAME_EXCL`.
- A FUSE server without `rename2` or `link` is refused the same way.

**Publishers:**

- **P1. Anonymous file, linked through its descriptor (Linux; Android where the probe confirms it).**
  - The file is created with `openat(dir_fd, ".", O_TMPFILE | O_RDWR, 0600)`, written, given its mode and time through the descriptor, and flushed (section 3).
  - It is published with `linkat(AT_FDCWD, "/proc/self/fd/N", dir_fd, name, AT_SYMLINK_FOLLOW)`. The source is the inode the run holds and the destination is the pinned folder. `EEXIST` makes it an atomic no-replace.
  - A killed run leaves nothing.
  - If `O_TMPFILE` fails (`EOPNOTSUPP`, `EISDIR`, `EINVAL`), the volume uses P3.
  - The first real publish is the probe. If `linkat` fails with anything but `EEXIST`, the bytes are read back from the descriptor into a new P3 file, which gets its mode and time and its own full flush before it is published. The rest of that volume uses P3.
- **P2. Staged handle, renamed through the handle (Windows; step 2).**
  - Baseline: the part is created in the run's staging folder with `CREATE_NEW`, `DELETE` and write access, and share mode `FILE_SHARE_READ`. That denies other writers, deleters and renamers while the run holds it.
  - It is flushed with `FlushFileBuffers` on that handle, then renamed with `NtSetInformationFile(FileRenameInformation)`, `RootDirectory` = the pinned destination folder, `ReplaceIfExists = FALSE`. The native call is used because `SetFileInformationByHandle`'s documentation does not promise to honour `RootDirectory`; a test proves the native call does.
  - The new name is then flushed with `FlushFileBuffers` on the same handle. A failure there is reported as an error and never deletes the final name: the handle carries no delete disposition after the rename.
  - If the name is taken, the run sets `FileDispositionInformation` (delete) on its own handle and closes it.
  - Delete-on-close, so a killed process leaves nothing, is a later addition, validated on each Windows file system first. Its extra states are a death between clearing delete-on-close and the rename, or between a failed rename and re-arming the delete. Both leave a named part in the staging folder, which counts as a staging leftover.
  - Until step 2, Windows keeps main's behavior unchanged (section 7).
- **PM. Unnamed file, cloned through its descriptor (macOS, APFS; step 2, after evidence).**
  - The file is created in the staging folder, unlinked at once, written, given its mode and time, and flushed. It is then published with `fclonefileat(fd, dir_fd, name, 0)`.
  - Checked on APFS, macOS 27.0:
    - a clone of a file with no name (link count 0) succeeds, with identical content;
    - `EEXIST` leaves an existing name untouched;
    - mode 0444 and the modified time carry over;
    - **mode `000` fails with `EACCES`**, so a file whose mode lacks owner read goes through P3.
  - Not yet proven: that a power cut cannot keep the clone's name without durable metadata, since the full flush covered the source before the clone existed. Until there is evidence, PM is not used. Evidence means Apple's documented crash protection for APFS metadata plus a power-loss test on real hardware: a USB SSD unplugged mid-run, many rounds, no short final file. Without it, macOS uses P3, which flushes the file itself before its name exists.
- **P3. Private staged rename (macOS, Linux without `O_TMPFILE`).**
  - The part is created with `openat(stage_fd, n, O_CREAT | O_EXCL | O_NOFOLLOW | O_RDWR, 0600)` in the run's staging folder, given its mode and time through the descriptor, and flushed.
  - It is published with `renameat2(stage_fd, n, dir_fd, name, RENAME_NOREPLACE)` on Linux, or `renameatx_np(stage_fd, n, dir_fd, name, RENAME_EXCL)` on macOS. Where only `linkat(stage_fd, n, dir_fd, name, 0)` exists, the run links and then unlinks its staged name.
  - **Trust boundary.** P3 renames by name inside the staging folder, so it is correct only if nothing but this run modifies that folder while it runs. This is enforced against other users by mode `0700`, on volumes that enforce POSIX permissions per folder: APFS, HFS+, ext4, xfs, btrfs, f2fs, tmpfs. It is assumed against the person's own processes: HatchZip's staging folders are its private working space, like any program's temporary files. If one of those processes writes inside the folder anyway, the run's identity checks (`fstatat` against `fstat`, before and after the rename) stop it with an error. They cannot stop the replacement from being published.
  - **Volumes that do not enforce it** are refused for P3 under R0, with the same kind of message: FAT32 and VFAT, where permissions come from mount options, and Android FUSE, where they are synthetic. Proof for those (a test that another account cannot enter a `0700` folder there) would lift this per volume type. The effect is that `extract -` into a FAT32 USB drive on macOS is refused, an open question for Yash.

**Rules for every publisher**

- **R1. A run touches only what it created,** and removes by name only inside its own staging folder, under the trust boundary. P1 and PM files are discarded by closing them; P2 parts by a disposition on their own handle.
- **R2. Durable, then named.** A file is published only after a flush that started after its last write has returned. Every fallback copy (P1 to P3, the hard-link copy) is a new inode and gets its own mode, time and full flush.
- **R3. Taken means kept.** If the final name exists at publish time, the existing file stays, the run discards its own copy, and the path is listed as kept. Any other failure is an error.
- **R4. Counted when published.** `files` and `bytes` grow at publish, not at staging. A kept file is counted only as kept. A failed flush adds nothing.
- **R5. Archive names.** Entries whose component ends in `.hatchzip-pipe` (any case) stay refused, as now. An entry or hard-link source with a component matching the staging pattern `.hatchzip-pipe-<16 hex>` (any case) is read past and listed as skipped. `engine::writing_suffix` is not changed, so in-place extraction and `pack` behave as now.
- **R6. No lock file and no state folder.** Staging folders go only in folders the archive writes into.

**Two runs into one folder**

- They extract the same name: whichever publishes first wins. The other gets `EEXIST` (or `ERROR_ALREADY_EXISTS`) and keeps the winner's file, which is whole by R2.
- A run is killed: P1 and PM leave nothing; P2 and P3 leave a staging folder no other run enters.
- This closes a hole main has today. On main, a rerun's leftover cleanup can unlink a live `NAME.hatchzip-pipe`, and the other run's rename by path then publishes a partial file.

**Each #351 finding against this model**

| Finding | Why it cannot happen here |
|---|---|
| Lock file in the output deleted a person's file at that name | No lock file, and nothing another run left is ever removed. |
| Symlinked output retargeted mid-run splits writes from cleanup | The output is resolved once; everything is relative to pinned folders. |
| Android `File::try_lock` returns `Unsupported` | Correctness needs no lock. |
| A tar hard link to the lock name or to a live part | No lock. P1 and PM files have no name, P2 parts deny sharing, P3 parts sit in a `0700` folder, and R5 skips sources in the staging pattern. Sources are opened beneath pinned folders and verified (section 5). |
| 0555 output root with a writable subfolder | Staging folders go in the entry's own folder; the root is opened with search permission only. |
| Different state folders; `$HOME` default; Windows legacy file index | No state folder. Windows renames and links through handles. |
| `report.hatchzip-pipe-backup` deleted by pattern cleanup | No run removes anything another run left. |
| Races between the locked file and the path renamed or unlinked | Publishing goes through the descriptor or handle (P1, P2, PM), or by name inside a folder under the stated trust boundary (P3). |
| Unix rename fallback replaces a late arrival | Not used by `extract -` (R0). |
| Hard-link copy fallback and Windows symlink text share `NAME.hatchzip-part` | Both go through the volume's publisher (section 5). |
| 0444 copies and leftovers | Files are created `0600` and get their mode through the descriptor; leftovers stay in a `0700` folder and are never removed by a later run. |
| A longer suffix broke 240-byte names | Staged files have counter names. `check_name` checks `len(folder) + 1 + 31 + 1 + 20` against `MAX_PATH_LEN`. |

## 3. Making a batch durable (step 3)

Until step 3, every file is flushed on its own before it is published, as on main. Batching is added only where a measurement shows a gain. Linux stays per file by default, and f2fs stays off its allowlist.

A batch holds at most 64 files, the size measured in #351, and a byte limit to be set from measurement. A file over a size threshold is flushed on its own. If opening a file fails with `EMFILE` or `ENFILE`, the batch is committed early and the limit halves; it is not an error.

**Committer and cancellation.** `stream::extract` takes any `Read`, so it cannot cancel a read itself; cancellation belongs to the CLI.
- The CLI reads stdin on its own thread into a bounded channel of 1 MiB chunks. It hands core a reader that waits on the channel with a timeout and checks a stop flag; when the flag is set, the read returns a "stopped" error.
- Core's stream thread owns the file it is writing. When the file is finished, the stream thread hands it to the committer thread, which owns it until it is published or discarded.
- The committer commits when the batch is full, when its oldest file has waited longer than a set time, at the end, on an error, and on stop.
- On stop, the stream thread discards its unfinished file and the committer publishes what is whole. Core then returns, and the CLI exits without waiting for its blocked stdin thread.
- `SIGINT`, `SIGTERM`, `SIGHUP` and the Windows console close set the flag; a second signal exits at once. On Windows a console close allows only a few seconds, so cleanup there is best effort.

**The anchor** is the first file in the batch that the batch flush covers: on macOS, a file on APFS or HFS+; on Linux, a file on an allowlisted file system. Its descriptor stays open until the batch is published. A file the anchor's flush does not cover is flushed in full on its own. A batch where no file is covered has no batch flush.

Commit, in order:
1. Each file was written, got its mode and time, and was staged.
2. The batch flush runs through the anchor. If it fails, the batch is discarded (R1) and the run stops.
3. Each file is published.

Folders are never flushed and never opened for reading. Windows flushes each new name through the run's own handle (P2).

| System | Stage per file | Batch flush | Flushed alone instead |
|---|---|---|---|
| macOS | `fsync` | One `F_FULLFSYNC` on the anchor. Apple's `fcntl(2)`: "data that had been fsync'd on the same device before is guaranteed to be persisted when this call returns" | Not APFS or HFS+, or not the anchor's device (`macos.rs::covered`) |
| Linux | Nothing | `syncfs` on the anchor, opened before any of the batch's writes, so writeback errors since then are reported (Linux 5.8 and later) | Off by default. Turned on only for ext4, xfs and btrfs, on 5.8 or later, if the Linux 2,000-file timing, including a busy-disk case, shows a gain over `fsync` per file |
| Windows | Nothing | `FlushFileBuffers` on each held handle, several at a time as `platform::flush_files` does | Per file in any case; parallel flushes only if measured faster |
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
- **The probe gains checks:** `O_TMPFILE`, `linkat` through `/proc/self/fd`, `renameat2` with `RENAME_NOREPLACE`, and whether a `0700` folder keeps another account out, in shared and app-private storage. Until then, Android shared storage has neither P1 nor P3 and is refused under R0.

## 4. Staging folders and leftovers

**A staging folder** is `.hatchzip-pipe-<16 hex>`, with a random id per run. A run makes one in each destination folder it writes into with P2, P3 or PM:
1. `mkdirat(dir_fd, ..., 0700)`.
2. A separately opened descriptor (`O_RDONLY | O_DIRECTORY | O_NOFOLLOW`, not `O_PATH`) on which the run takes `flock(LOCK_EX)`.
3. The marker `.hatchzip-run`, created only after the lock is held, holding the folder's id.

On Windows the run holds a handle to the folder opened without `FILE_SHARE_DELETE`. Staged files have counter names (`0`, `1`, ...).

At the end the run removes its own staged files and the marker by name, under the trust boundary. It removes the folder with `unlinkat(dir_fd, name, AT_REMOVEDIR)`, which only succeeds on an empty folder.

**Leftovers are listed, never removed,** by any later run or command. A marker and a lock show that a run is not active, not who made each file in the folder: a copied staging folder, or a file moved into a real one, would otherwise be deleted.
- A run lists any staging folder it finds in the folders it writes into, with its total size and whether it is in use. On Unix, in use means the listing's own `flock(LOCK_EX | LOCK_NB)` on a separately opened descriptor fails. On Windows, it means a `DELETE` open of the folder fails with a sharing violation.
- The same list goes in the error of any failed run and in a `NoSpace` message, so a space-tight rerun says why it is short.
- `NAME.hatchzip-pipe` files left by older releases are listed the same way.
- The person deletes what they choose. A `hatchzip clean DIR` that lists a whole tree is later work.

`a_leftover_part_file_is_replaced` (`stdin.rs`) changes to `a_leftover_part_file_is_left_alone`. Its expectation changes, so it is flagged for approval.

## 5. Links

- **Unix symbolic links:** `symlinkat(target, dir_fd, name)` refuses an existing name, and `EEXIST` means kept.
- **Resolving a hard link's source:** from the pinned output folder one component at a time with `O_NOFOLLOW`. The last component is opened with `O_NOFOLLOW` and must be a regular file by `fstat`.
  - On Linux it is opened `O_PATH` to link.
  - On other systems, and for any copy, it is opened `O_RDONLY`, which needs read permission. A source whose mode denies that (mode `000`, for example) cannot be copied, and that link is refused with an error naming it.
  - A source matching the staging pattern is skipped (R5).
  - Links are made after every file is published.
- **Linking the verified file:**
  - On Linux: `linkat(AT_FDCWD, "/proc/self/fd/N", dir_fd, name, AT_SYMLINK_FOLLOW)`, which links exactly the verified inode.
  - On Windows (step 2): `FileLinkInformation` on the verified handle through `NtSetInformationFile`, with `RootDirectory` = the pinned destination folder and `ReplaceIfExists = FALSE`.
  - On macOS and other Unix, with no link by descriptor: **a copy, not a hard link.** The bytes are copied from the verified `O_RDONLY` descriptor into a new file published by the volume's publisher, with its own mode, time and full flush (R2), and the path is listed as "copied, not linked". Today's `extract -` makes real hard links on macOS, so this is a behavior change.
- **Copy fallback** (no hard links, or `EXDEV`): the same descriptor-based copy.
- **Topology after a power cut.** Names are not flushed, so a power cut after both names were published can keep alias `b` and lose source `a`. A rerun then writes `a` as a new file, and `a` and `b` are two files with identical content instead of one file with two names. Both are whole, and nothing is short. This weaker outcome is documented rather than paid for with folder flushes.
- **Windows symlinks** (a text file): the text is written as a file through P2. A new platform item returns the text Windows stores for a target, so the format stays in `platform/`.

## 6. Proof

Each test for a hole in sections 2, 4 and 5 also runs against main and against #351's reverted heads (`fec8576`, `60a1753`, `0ae307f`), to show it catches what it is for.

**Ordering, which a kill cannot test.** After a `SIGKILL` the page cache survives, so a publish before its flush would still pass a kill test. In debug builds, publishers and flushes go through a commit layer that records events: write end of file i, flush start, flush end, publish i. A checker asserts that every publish i follows the end of a flush that started after write end i, including fallback copies. Unit tests inject failures:
- a flush fails;
- `EEXIST` on publish;
- a later publish fails;
- a fallback copy is not flushed (the checker must catch it);
- `EMFILE` (step 3).

On Linux CI, an optional job replays the stream test on ext4 over `dm-log-writes` and checks every recorded crash state for no short final file.

**`crates/cli/tests/stdin.rs`:**
1. **People's files survive:** `x.hatchzip-pipe`, `report.hatchzip-pipe-backup`, a person's folder `.hatchzip-pipe-0123456789abcdef`, a copied staging folder with its marker, and case variants. All are unchanged after an empty tar, a normal tar, and a killed run rerun, and the copied staging folder is listed, not removed.
2. **Two runs, one folder:** two slow pipes of the same archive, plus two archives sharing names. Both exit 0, every final file equals one source whole, and `kept` lists exactly the names the other run won. Repeated 20 times per publisher available to the runner.
3. **A live staging folder is untouched,** and listed as in use, by a second run into the same folders.
4. **Swaps.**
   - P1, P2 and PM: a knob tries to replace the file between flush and publish, and the final name still holds the run's bytes.
   - P3: the swap lands inside the trust boundary, between check and rename. The test asserts the stated outcome: the file is published and the run stops with an error naming it. A swap by deletion publishes nothing.
5. **Signals (step 3):** `SIGINT`, `SIGTERM` and `SIGHUP` mid-batch end with whole files published. `SIGKILL` leaves no short final file.
6. **Permissions:** a staged P3 file is `0600` in a `0700` folder while written, and has the archive's mode after staging, still in `0700`. Entries of mode `000` and `0444` publish with that mode (through P3 on macOS, since PM cannot clone `000`).
7. **R0:** an exFAT image on macOS is refused with the decided message and nothing written. A FAT32 image follows the decision on the open question. A forced `ENOTSUP` from rename on Linux (knob) is refused.
8. **R5:** an archive holding a staging folder, and a hard link into one, both extract with those entries skipped. `x.hatchzip-pipe` is still refused.
9. **Counts:** a kept file is counted only as kept; a failed flush adds nothing.
10. **Hard links:** a knob replaces the source's parent folder with a link after it was resolved, then the source with another file. Each case links or copies the verified file, or stops. On macOS the result is a copy, listed as such. A mode `000` source is refused there.
11. **Folders:** a 0300 output, a 0555 root with a writable subfolder, and an output symlink retargeted mid-run.
12. **Long names:** a 240-byte name extracts, and a path too long for its staged name is refused up front.
13. **Descriptor limit:** an archive with more than 64 folders evicts and reopens folders, and a folder replaced while evicted stops the run.

**Platform tests (`platform::`):** P1's copy-to-P3 fallback when `linkat` fails (knob); `flock` on a staging folder: held, contended, and released after the holder is killed, on Linux and macOS. On Windows, a `DELETE` open conflicting with the run's handle, and released after a kill. Also on Windows: `NtSetInformationFile` honouring `RootDirectory`, and a flush failing after the rename (knob) leaving the final name in place. On macOS: `covered`, and the `000` clone refusal.

**Drive steps (`tar-stdin` in `.claude/skills/verify`):**
- **Kill mid-file:** `SIGKILL`, then a rerun. Every whole file and the planted file are unchanged. On Linux (P1) nothing was left. On macOS (P3) the dead staging folder is listed with its size and left in place.
- **Two runs:** two `extract -` into one folder at once from slow pipes. Output is identical and nothing is left.
- **exFAT on macOS:** refused with the R0 message and nothing written.
- **Timing (step 3):** 2,000 files of 100 B, release builds, main against the branch, on macOS (near #351's 0.4 to 0.9 s). Linux and Windows runners decide whether batching is on there.

Not provable here: a real power cut, except through the PM evidence test. The ordering checker, `dm-log-writes` crash states and the flush order are the evidence.

## 7. Steps

**Step 1, the first code change: correctness without batching.**
- On Linux and macOS, `extract -` gets:
  - the output resolved once, with pinned traversal and the descriptor cap;
  - R0 with its message;
  - Linux P1 with its probe and copy fallback;
  - P3 with staging folders, on volumes that enforce the trust boundary;
  - R1 to R6, with leftovers listed and never removed;
  - hard links as in section 5: Linux through `/proc`, macOS as copies;
  - a flush per file before publishing, everywhere.
- Windows and Android shared storage keep main's code path unchanged until step 2. Android app-private storage gets P1 if the probe passes.
- Tests 1 to 4 (P1 and P3), 6 to 13, the ordering checker, and the kill and two-run drive steps.

**Step 2.** Windows P2 baseline, then delete-on-close. PM on APFS once its power-loss evidence exists.

**Step 3.** The committer, CLI cancellation and signal handling, then batching only where the measurements in section 3 show a gain.

## Open questions

- **FAT32 and VFAT.** P3 is refused there because `0700` is not enforced, so `extract -` into a FAT32 USB drive would be refused, including on macOS where main extracts there. The alternatives: accept that refusal; prove per volume that only the mounting user can write there and treat that as the boundary; or keep main's path on those volumes, outside the concurrency guarantee. Yash's call.
- PM's power-loss evidence, and delete-on-close on each Windows file system.
- The byte cap, large-file threshold and batch wait time (step 3).

## Later, not part of this change

- **Parallel file writers on FUSE.** Four threads, each writing and flushing its own 1 MiB files, nearly doubled shared-storage throughput on both phones: 325/s against 168/s on the OnePlus, 472/s against 210/s on the S25 (#355). It applies to the in-place engine first.
- **`hatchzip clean DIR`,** listing leftovers across a tree.
- **`pack` and staging folders.** `pack` could skip or warn about `.hatchzip-pipe-<hex>` folders in its sources.
- **In-place extraction** uses the same `rename_no_replace_fallback`. Whether it should refuse such volumes the way R0 does is a separate question.
