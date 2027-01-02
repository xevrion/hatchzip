# HatchZip for Android: design

Extraction and Pack are implemented in `crates/android` and `android/app`. The first public test build has yet to ship, and Pack still needs device verification. Support for `Android/data` and `Android/obb` is in design. Discussion is on [#117](https://github.com/xevrion/hatchzip/issues/117).

The Android app is a focused extractor, not a file manager. The person picks an archive (later also through "Open with" or the share sheet), the app checks the space, extracts in place into a folder of its own in `Download`, and continues where it stopped if Android kills the app or the phone restarts. Browsing and managing files is left to other apps.

The app asks for no storage permission. It does not use All files access (`MANAGE_EXTERNAL_STORAGE`), and it has no network permission, like the desktop app.

Read [how-it-works.md](how-it-works.md) first: the journal, the batch commit and the invariant below apply unchanged.

> The journal never claims a file before it is durable, and the archive is never truncated past an entry the journal doesn't claim.

## What the design starts from

Everything below rests on the storage probe in `android/probe` ([#222](https://github.com/xevrion/hatchzip/pull/222)), run on two phones by @Xnick417x and reported on #117. Neither phone had All files access.

| Finding | OnePlus 15, Android 16 | Samsung S25, Android 17 | Consequence |
|---|---|---|---|
| `ftruncate` shrink and `PUNCH_HOLE` on a document picked through the system picker | Work, blocks freed | Work, blocks freed | In-place extraction is possible through the Storage Access Framework (SAF), without All files access. |
| `flock` on shared storage (FUSE) | `ENOSYS` | `ENOSYS` | The lock is a file in app-private storage. |
| `st_dev` across a reboot | Changed | Stayed the same | An archive is never identified by its device number. |
| `st_ino` across a reboot | Stayed the same | Stayed the same | The inode is one part of the identity, never all of it. |
| Hard links and symbolic links on shared storage | Refused (`EACCES`) | Refused | Archives holding links are refused up front. |
| Names with `: ? * " \| \` | Refused (`EPERM`) | Refused | Refused up front. |
| Names with `< >`, a tab or another control character | Refused (`EPERM`) | | Refused up front. |
| A name ending in a dot | | Created, then neither listed as written nor deletable by name | Refused up front. |
| `Download` folder and case | | Case-insensitive (`a.txt` and `A.TXT` are one file) | Shared storage is treated as case-insensitive. |
| Persisted SAF grants | 600 taken, 512 kept, the oldest dropped silently | 512 kept | Each grant is released when its run ends. |
| Reopening a SAF descriptor through `/proc/self/fd/N` | `EACCES` | `EACCES` | A library that only takes a path cannot read a picked document; UnRAR is patched to take the descriptor (see [RAR](#rar)). |
| A small file on shared storage | About 3.8 to 4.8 ms flushed, 0.1 ms in app-private storage | About 3 ms with or without a flush (2,000 files: 6.0 s flushed, 6.9 s not) | The per-file cost is FUSE itself; journal commits go to app-private storage, and file flushes are grouped per batch. |
| App-private folder | Plain f2fs, `flock` works | Same | Journal, records and the lock live there. |

The Android 11 emulator in the probe's CI has a FUSE daemon without `fallocate`, so on Android 11 hole punching can be refused. The engine already handles a filesystem that cannot punch (`platform::punch_hole` returns `Ok(false)`, and the space plan asks for more room).

What is already on `main`:

- `crates/core/src/platform/android.rs`: Android takes `linux.rs` and replaces the lock, the name rule, the flush rule and hole punching.
- [#285](https://github.com/xevrion/hatchzip/pull/285): the first volume is read and written through the handle the run holds, never reopened by name.
- [#286](https://github.com/xevrion/hatchzip/pull/286): symbolic links and Android's unusable names are refused before extracting (`unix::android_name_problem`, `SYMLINKS = false`).
- [#303](https://github.com/xevrion/hatchzip/pull/303): `session::set_state_dir`, and a stand-in lock in the state folder when `flock` answers `ENOSYS`.
- `ci.yml` lints the core for `aarch64-linux-android`, `armv7-linux-androideabi` and `x86_64-linux-android`, without RAR and with it.

## Prior work: Hatch by @Xnick417x

[Hatch](https://github.com/Xnick417x/hatchzip-android) ([#165](https://github.com/xevrion/hatchzip/issues/165)) is an unofficial Android port built on HatchZip's engine: a Material 3 file manager with in-place extraction, compression, FTP and SFTP. It showed early that the engine runs on Android, and its Android platform code flushes each file and folder on its own instead of relying on `syncfs`, which the official design keeps.

The two differ in scope and in how they reach storage:

| | Hatch | This design |
|---|---|---|
| Scope | File manager, archive creation, network | Extractor only |
| Storage access | All files access, real paths | SAF, no storage permission |
| Journal | Next to the archive | App-private storage |
| Bridge | JNI passing JSON (`crates/hatch-android`, package `hatch-android`; `crates/driver`) | JNI with a small typed surface (see below) |
| RAR | Included in its Full flavor, through All files access | Included, read through the picked document's descriptor (see [RAR](#rar)) |

Hatch's workspace declares `MIT OR Apache-2.0`, the same as HatchZip. This design copies no code from it. Any later reuse of a file from Hatch is checked against that licence first, keeps its notice, and credits @Xnick417x in the commit and in the app's About screen.

## Architecture

```
Kotlin UI (Activity, 3 screens)
        |
  ExtractionService (foreground service, owns the run)
        |
  Native.kt  (the only class with external functions)
        |
  crates/android  (cdylib libhatchzip_android.so, JNI, about 10 functions)
        |
  crates/core  (session, engine, journal, platform/android.rs)
```

### JNI, not uniffi

The bridge is written by hand with the `jni` crate.

- The surface is small: open, plan, start, progress, cancel, finish, list runs, release. About ten functions, none called in a tight loop.
- The archive arrives as a raw file descriptor (`ParcelFileDescriptor.detachFd()`), an `int` that JNI passes as is.
- uniffi's Kotlin bindings load the library through JNA, which adds a runtime dependency and its own native library per ABI, and a code generator to the build. Neither is needed for ten functions.
- Progress is polled, not pushed: the engine runs on its own Rust thread and Kotlin reads a progress snapshot every 250 ms. Rust never calls into the JVM, so no Rust thread is ever attached to it.
- Every exported function runs inside `catch_unwind` and turns an error into a typed result (an error kind plus the core's English message), so a panic never crosses into the JVM.

### Crates

- `crates/core` stays the engine. Android-specific behaviour stays in `platform/android.rs`; the rule of no `cfg(target_os)` outside `platform/` holds.
- `crates/android` (new): the JNI functions and nothing else. It is a workspace member with `publish = false`, built only for Android targets. Its `rar` feature, off by default so `--workspace` builds keep testing the core without RAR, is on in the app's build.
- `android/app` (new): the Gradle project, Kotlin only.

### Kotlin side

Three screens and a service:

1. **Start**: a "Pick an archive" button, and any half-done run with "Continue" and "Restore".
2. **Check**: the archive's name and size, the space plan, refused names if any, and "Extract".
3. **Progress**: progress bar, file count, bytes freed, "Pause". When done: "Open folder" (an `ACTION_VIEW` on the output folder, which the system's Files app handles).
4. `ExtractionService`: the foreground service that owns the native run (see below).

The screens use Jetpack Compose with Material 3. The first build pull request measures how much it adds to the APK.

The application ID is `dev.hatchzip.app`, next to the probe's `dev.hatchzip.probe`.

## Storage Access Framework flow

### Picking

1. `ACTION_OPEN_DOCUMENT` with `CATEGORY_OPENABLE` and the MIME types `application/zip`, `application/x-7z-compressed`, `application/x-tar` and `application/octet-stream`, since many providers report archives as the latter.
2. `takePersistableUriPermission(uri, READ | WRITE)`. A run can only continue after a restart if the grant persists.
3. `contentResolver.openFileDescriptor(uri, "rw")`, then `detachFd()`. The descriptor goes to Rust, which owns it from then on.
4. Before anything is written, Rust checks that the descriptor is a regular file (`fstat`) opened read and write (`fcntl(F_GETFL)`). For an extraction in place only, it then checks that `ftruncate` to the current length succeeds, before anything is recorded; an archive that is kept is never written to, not even that way. A provider that hands out a pipe or a cached copy (cloud storage) fails one of these and is refused.

### Grants and their release

Android keeps at most 512 persisted grants per app and drops the oldest silently. The app keeps one grant per unfinished run, two when the person chose its output folder, one per archive a queue has not finished, and none otherwise:

- A grant is released (`releasePersistableUriPermission`) when its run ends: finished, restored, or abandoned by the person.
- On every start the app compares `persistedUriPermissions` with its run records and the saved queue, and releases any grant neither names. A grant left by a crash between "run ended" and "grant released" is cleaned up this way.
- One run goes at a time. Without a queue the app holds at most two grants: the document's, or for a split set its folder's, and the output folder's when one was chosen. A queue holds one per archive left in it, and never takes more than leave the app at 500 in all ([Queue](#queue)).
- A grant a screen or the watched run is using, which the engine's run records can't show yet, is counted in `GrantsInUse`, and nothing releases it while the count is above zero.

### Output folder

The output goes to `Download/HatchZip/<archive name>/`, created by path. Keeping every extraction under one `HatchZip` folder keeps `Download` itself tidy and makes the app's output easy to find. The probe confirmed that an app can create a folder in `Download` by path with no permission. If the folder exists and was not made by an earlier run of this archive, the name gets a number (`photos (2)`), as on the desktop. The same `session` checks that refuse an output folder holding a file where the archive has a folder apply unchanged.

The path comes from `Environment.getExternalStoragePublicDirectory(DIRECTORY_DOWNLOADS)`, never a hard-coded `/sdcard`.

The app chooses the folder (`OutputFolder.kt`) and passes it to the engine's `plan` and `start`, which check it as `session` checks a folder the desktop was given. An unfinished run's folder counts as taken for other archives even before it exists, compared without case.

#### A folder the person chooses

The Check screen of a new run offers "Choose another folder", which opens `ACTION_OPEN_DOCUMENT_TREE`. The output then goes to `<chosen folder>/<archive name>/`, numbered the same way, and "Use Download/HatchZip" goes back to the default. A run being continued keeps the folder it began in and offers no choice.

1. The app takes a persisted grant on the tree (`Documents.takeFolder`). The engine writes by path, so only a folder of the phone's own storage provider (`com.android.externalstorage.documents`) is accepted: its tree document ID `primary:<path>` is `/storage/emulated/0/<path>`, and `<volume>:<path>` is `/storage/<volume>/<path>` on an SD card or USB drive (`treeFolderPath`). A folder from any other provider has no path.
2. Scoped storage lets an app create files by path in some shared folders (`Download`, `Documents`) and not in others, and the grant does not change that. So the app creates and deletes a probe file in the folder. A folder with no path, or one that refuses the probe, gives back the grant modes the choice took, and the Check screen says the output stayed where it was.
3. The plan is made again for the new folder. `session` runs the same checks as for `Download/HatchZip`: free space on that folder's file system, case-insensitive names and the destination check. The core's FAT rules for an output (the largest file FAT allows) apply where `fstatfs` says FAT; through FUSE it says FUSE, so on an SD card they may not, which is to be measured. A folder the engine refuses keeps the folder there was and shows the engine's words.
4. `start` records the tree URI in the run's `record.json` (`output_tree`), and `listRuns` returns it as `outputTreeUri`. The startup sweep keeps every grant a record names, so after the app is killed the run continues through the same grant, into the same folder. The person can revoke a grant in Settings, and the engine would still write by path, so before a continued run starts the Check screen checks that the tree is still in `persistedUriPermissions`. If it is not, nothing starts and the journal is not touched: the screen asks for that same folder again (any other is refused) or a restore from the Start screen.
5. The grant goes when the run ends (finished, restored, or dropped), through `releaseUnlessARunHolds`, as the document's does. While the Check screen or the watched run uses it, `GrantsInUse` holds it. Leaving the Check screen without a run gives back the modes the choice took.

An output on another volume than the archive is allowed only as far as the engine allows it: cutting the archive frees nothing there, so the bridge keeps the archive and the plan says so (`keptForOtherVolume`); the space needed is then room for every file. The app decides "another volume" by `StorageVolume`, not by device numbers: a chosen folder is on the phone's own storage when its tree document ID starts with `primary:`, and the archive when `StorageVolume.isPrimary`. Device numbers can't be compared, since the provider opens a document on the lower file system while an output path goes through FUSE, so the two differ on the same storage. The default folder in `Download/HatchZip` is never judged by volume and plans exactly as before. A kept run's record remembers why (`kept_for_other_volume`), so the plan of a continued run says it again. Which shared folders on an SD card accept files by path is to be measured on both phones.

Files created by path do not show up in other apps right away: on Hatch, Google Photos refused to open a photo it had just written until it was scanned (from @Xnick417x's notes on #117). So when a run finishes, the app passes every file in its output folder to `MediaScannerConnection.scanFile`. Once the app deletes an emptied archive, it scans the archive's old path too, so MediaStore drops its row instead of keeping a stale one.

### Deleting the emptied archive

The engine deletes the archive by name at the end of a run on the desktop. A SAF document has no name the app can delete, so on Android the engine stops at "archive emptied" and records that in the journal; the app then calls `DocumentsContract.deleteDocument` (confirmed working by the probe) and the run record is removed after that. If the app is killed in between, the next start finishes the run without touching the archive again and the app deletes the document: past the last commit nothing is left of the archive to tell it from another file closely enough to cut it. No API deletes a document through a descriptor, so the app checks the file number and the empty length on a descriptor it holds open, right before `deleteDocument`; only another file moved onto the archive's exact name between that check and the provider's unlink would be deleted instead.

### Split archives

A split set (`game.7z.001`, `game.7z.002`, ..., `game.zip.001`, ..., or a split ZIP `game.z01`, `game.z02`, ..., `game.zip`) is extracted through one grant on its folder, never one per volume: each volume picked on its own would cost a grant against the cap of 512.

1. The person picks any volume but a split ZIP's `.zip`, which is opened as a whole archive. A name the core counts as a numbered volume or a `.zNN` segment (`isSplitSetPart`) makes the app give back that document's grant and ask for its folder with `ACTION_OPEN_DOCUMENT_TREE`, starting in the picked document's folder. A `.z00` or `.z001`, which no tool writes, is refused by name (`splitNameProblem`).
   On Android 11 and later the folder picker grants neither the root of a storage volume nor `Download` itself, nor `Android/data` and `Android/obb` ([`ACTION_OPEN_DOCUMENT_TREE` access restrictions](https://developer.android.com/training/data-storage/shared/documents-files#document-tree-access-restrictions)), and most downloads land in the root of `Download`. So before the picker opens, the app reads where the picked document is (`sharedPath`), and for one of those folders (`folderThePickerRefuses`) it asks the person to move every part into a folder of its own inside `Download`, such as `Download/game`, and pick a part from there.
2. The app takes a persisted grant on the tree and lists its children. The bridge's `volumeNames` (`storage::held_volume_names` in the core) finds the set among those names, first to last, as the desktop finds volumes next to the first one. A volume missing before the last one found, or a split ZIP's `.zip`, is refused with the desktop's words (`game.7z.002 is missing. Put every volume in one folder and try again. Nothing was modified`); a `.7z.001` set that just ends early reads as damaged and says which next part was not found.
3. Every volume is opened `"rw"` through its tree document URI and handed over with `openSet`. The core's `Storage::open_held_parts` keeps a descriptor per volume and reads, cuts and punches each through it; nothing is opened by a name.
4. As on the desktop, a volume the run is done with is emptied, through its descriptor here. Each progress snapshot names the volumes the engine emptied so far (`partsEmptied`, from `Storage::emptied_volumes`), only ever ones its identity check accepted, and the app deletes each document while it is still that file (same file number, empty), as it deletes the first volume at the end. From then on the volume is the app's: the run never cuts it again, which shared storage would answer with `EIO` once the document is deleted (seen on the API 36 emulator).
5. The run's record keeps the tree URI and the volume names. After the app is killed, continuing lists the folder again and hands over every volume still there; one the app deleted once it was emptied is handed over as missing. The held identity records each later volume's file number and first bytes: a volume the run still needs must be there and be that file, and one it emptied already is left alone when it is missing or another file now.
6. The tree grant is released when the run ends (finished, restored, or dropped), unless another recorded run names the same folder: two sets in one folder share its grant (`releaseUnlessARunHolds`).

A split set extracted in place is not restored: its emptied volumes are gone, and a split ZIP's index would need a new file in the folder. Restore says so and the run can be continued or dropped. A split set extracted while kept is dropped as a single kept archive is.

### Queue

Several archives picked at once (`OpenMultipleDocuments`) or shared at once (`ACTION_SEND_MULTIPLE`) make a queue (`Queue.kt`, `QueueController.kt`). Starting a queue of more than one archive is HatchZip Pro (`ProFeature.Batch`); one archive goes to the Check screen as before, and continuing a paused queue is never locked.

1. Picking takes a persisted grant on each document without opening it (`DocumentOpener.hold`). A document another app shared without a persistable grant is kept on a one-time grant and opened read only, so its archive is kept. Grants already held are counted first, and archives past 500 in all are left out of the queue and counted on the Queue screen, so a queue never pushes an unfinished run's grant out of Android's 512.
2. The Queue screen lists them. Extract starts the foreground service, then each archive in turn goes through what the Check screen does, without asking anything: open, plan into `Download/HatchZip/<name>`, and start only if it fits. An archive that is not an archive by name, one volume of a split set, encrypted, refused by the engine, or bigger than the free space is skipped with the reason, and the next one starts.
3. Each run is an ordinary run: `RunController` watches it, deletes the emptied archive and settles it. The queue waits for it to settle before it opens the next. A run that fails is skipped and stays on the Start screen to continue or restore, with its grant.
4. One notification for the whole queue, with "3 of 12" as its subtext and Pause. A queue's runs post no end notification each; the queue posts one when its last archive has ended.
5. Pause, Android's 6 hour limit and a refused service pause the queue with its run, at the run's batch boundary. Continue goes on with that same run (the item records its run ID), then the rest. The check that the queue still goes and no other run does is made under the same lock as Pause and Stop, right before the engine starts a run, so a pause while the next archive is opened or planned starts nothing; Stop waits until that archive is let go. The lock is held for that check only, never across the engine's start, which reads the archive again: Pause comes from the main thread. A pause during the start pauses the new run as soon as it is adopted. A run of the person's own that began during the start can't be watched in place of the one going, so the queue's new run is cancelled at once, stops at its first batch boundary and waits, paused, with its run ID: the queue stays working (and the service up) until the engine reports it stopped, for 3 minutes at most, and Continue, once the other run has ended, goes on with it. One that finished or failed within that first batch, before it saw the stop, is settled as a watched run is. One still reported running after the 3 minutes keeps its archive handle open, in memory, and Continue waits for it again: if it ended meanwhile, it is settled then, its emptied document deleted while that handle still pins the file. An extracted item whose run's end could not be recorded shows the error under it. Anything thrown while an archive is opened, planned or started skips that archive with the error as its reason, its handle released, and the queue goes on.
6. The queue is written to `queue.json` in the no-backup folder after every change, with the reason for every skip. After the process dies or the phone restarts, it comes back paused, never going on unseen, and the boot notice is posted for it too. A run of the queue continued, restored or dropped from the Start screen meanwhile is not started again: its item says so.
7. Stop queue (paused) and Done (finished) let go of the archives that never started, with their grants.

## Journal, state and lock

### Where state lives

`session::set_state_dir(context.filesDir / "hatchzip")` is called once, before anything else, from `Application.onCreate`. Everything the engine keeps goes under it, on app-private f2fs, where a flushed file costs about 0.1 ms:

```
files/hatchzip/
  runs/<run-id>/
    run.json      the document URI, display name, output folder, archive identity
    journal       the engine's journal (.hatchzip on the desktop)
    tail          the saved end of the archive (.hatchzip-tail)
    folders       folder metadata (.hatchzip-folders)
  locks/<dev>-<ino>   the stand-in lock from #303
  outputs/            the engine's records of output folders
```

`<run-id>` is random, chosen when the run starts. On the desktop `journal::Paths::for_archive` puts these files next to the archive, and a journal in a folder of its own is never resumed (`Paths::beside_archive`). Milestone 1 adds a second kind of `Paths` for a held archive, kept in the state folder and resumable, whose record in `chosen` names the run. That is core work, tested on Linux CI like the rest of the journal.

Uninstalling the app deletes `files/`, and with it the journal of any unfinished run. The half-extracted archive and the files already out stay in `Download`. This is shown on the Progress screen while a run is paused.

### Identifying the archive without `st_dev`

A run is matched to its archive by, in order:

1. The document URI in `run.json`, reopened through the persisted grant.
2. `st_ino`, which stayed the same across a reboot on both phones.
3. The length, which must lie between the journal's committed length and the archive's original length: a crash between a journal save and the cut that follows leaves it longer than the committed length, never shorter. A run that keeps the archive needs the original length exactly.
4. The journal's volume binding (`archive/bound_volume.rs`): a saved prefix of the archive and SHA-256 fingerprints of samples. It is built to survive truncation and to recognise a volume after the file system gives it a new ID, which is the case here. Only bytes nothing has changed are compared: below the committed length, and below the unit being streamed.
5. A SHA-256 of 16 KiB near where the run has got to: just below the committed length, or just past a stream's resume point, sampled again before every journal save that moves either. It covers what the prefix cannot: a compressed tar half streamed from its first byte, a run whose last unit is smaller than the prefix's first fingerprint, and another version of the file that shares its first 64 KiB.

The file must also have one link. `st_dev` is recorded but not compared. A mismatch in any field refuses to continue and says which, as on the desktop. A writable run checks the file once before it takes the lock and again after, before anything is cut.

A run past its last commit has nothing left to compare in fields 4 and 5, so the engine finishes it (links, folder times, progress files) without cutting or emptying the archive; the app deletes the document.

FAT and exFAT, as on most SD cards, have no inode numbers: the kernel makes them up and can give the same file another one after a remount, which would strand a half-cut archive with nothing able to continue or restore it. So an extraction in place of a held archive needs storage known to keep file numbers. The engine refuses it where `fstatfs` says FAT or exFAT, and also where it says FUSE, which is how Android serves both its own shared storage and SD cards: there it goes ahead only if the bridge calls `Storage::vouch_file_numbers` for a document on primary storage (`StorageVolume.isPrimary`). Elsewhere the archive is kept. To be measured on both phones in milestone 1: what `fstatfs` reports for a document on an SD card, and for one on primary storage.

In the core, `journal::Paths::held(name, runs/<run-id>)` names the progress files, with the identity record of fields 2, 4 and 5 in `runs/<run-id>/identity`, written before the journal. `session::open_held` checks it and resumes or finishes the run; `restore::restore_held` gives back a half-extracted archive through the same checks; `session::discard_held` drops the progress of a run whose document is gone, putting back the files it replaced. Field 1 is the app's.

The bridge keys a run by its document URI, and the same file can be reached through more than one (Download is served both as `downloads.documents` and as `externalstorage` `primary:Download/...`). So before it treats an archive as new, it compares it with every unfinished run by file: a run of this process by the device and file number of the descriptor it holds, a recorded one by file number and length first, then by the core's check of fields 2 to 5. A match is refused, naming the run, so a second run never starts on an archive the first has cut, and each run keeps the one URI its record and grant name.

### Lock

Shared storage answers `ENOSYS` to `flock`, so `platform::open_exclusive` falls back to locking `locks/<dev>-<ino>` in the state folder (#303). The device number is stable for the life of the process, which is all a lock needs. The app also runs one extraction at a time.

## Names and case

Shared storage refuses some names other systems take (`unix::android_name_problem`): a name containing `: ? * " | \ < >` or a control character, one ending in a dot, and one longer than 255 bytes minus the `.hatchzip-part` suffix. An entry with such a name, or inside a folder with one, is extracted under a name shared storage takes (`platform::safe_name`, `renames.rs`):

- each refused character becomes its full-width form (`： ？ ＊ ＂ ｜ ＼ ＜ ＞`), and a control character its Control Picture (a tab becomes `␉`), which reads the same and keeps `a:b` and `a?b` apart, where `_` would merge them;
- trailing dots are dropped;
- a name still too long is cut on a character boundary, keeping its extension;
- a new name that matches another name in the same folder, ignoring case, is numbered `name (2).ext`, `name (3).ext` and on. Names that need no change keep theirs.

The names are chosen once, from every entry of the archive, when the extraction begins, and the journal records them (`renamed`). A resume and a restore use the recorded names, never ones chosen again: a tar no longer lists the entries it has extracted, so choosing again could number a clash differently. Non-`leave_archive` journals with `renamed` are written as version 20 so older builds refuse them; `leave_archive` runs keep version 16 (or 18 with an inside resume point), and older builds without renaming refuse the original names when they open the archive, before anything is modified. The Check screen says how many names will be changed and lists the first five, old to new.

By default the desktop keeps refusing such names before the archive is touched, and Android renames them automatically; on the desktop `--rename-trailing` opts in to replacing trailing spaces and dots with `_`. `HATCHZIP_ANDROID_RULES` turns the Android renaming on in a debug build, as it does the rest of the Android rules.

Before the archive is touched, the engine still refuses an archive with a symbolic or hard link (`SYMLINKS = false`; shared storage refuses both).

Shared storage is treated as case-insensitive on every phone, since Samsung's `Download` is and others may be. Two entries that differ only in case are handled the way the desktop handles them on a case-insensitive folder (`session::case_sensitive` answers false). Milestone 1 makes `platform::android::case_sensitive` answer false for shared storage instead of relying on the ext4 casefold check in `linux.rs`, which cannot see through FUSE.

## Encrypted archives

Password-protected ZIP (ZipCrypto and AES), 7z and RAR archives, including 7z and RAR with encrypted names, open as on the desktop.

- `plan` and `start` take the password; `Native` passes `""` for none. Without one the bridge answers `PasswordNeeded`, and with one that doesn't open the archive `WrongPassword`. Both come from the core's `PasswordNeeded` and `WrongPassword` errors, not from the message.
- The bridge proves the password with `Job::check_password` in both `plan` and `start`, before the record or the journal is written and before anything is cut, so a wrong password never leaves a run behind.
- The Check screen shows a password field on either error and asks again on a wrong one. The field's text lives in a `remember`, never a `rememberSaveable`, and the ViewModel keeps the password in memory only until `start` succeeds.
- The password is never written down: not in `record.json`, not in the journal, not in `SharedPreferences` or the saved instance state, and never logged. Only the run's thread holds it, inside the core's `Job`. A run continued after the app was killed or the phone restarted goes through the Check screen again, whose plan asks for the password again.
- Restore asks for the archive's password when it needs it to check a file an encrypted entry was extracted to before removing it (`Native.restoreWith`), as the desktop app and the command line do; nothing keeps the password after the app is closed. Its message says how many files were left as they are and names the first few. A 7z with encrypted names can be continued, not restored, after a partial extraction, as everywhere.

## RAR

RAR archives are extracted in place as on the desktop, single files and volume sets in either naming (`game.part1.rar`, `game.part2.rar`, ...; `game.rar`, `game.r00`, ...), free like every other format. The core parses the headers in Rust (`archive/rar.rs`); UnRAR, built from `unrar-ng-sys` 0.7.7 (UnRAR 7.21), only decodes.

UnRAR opens archives only by name. A SAF document has no path the app may open, and `/proc/self/fd/N` cannot be reopened (`EACCES` on both phones). So UnRAR is patched to read a volume from a descriptor the app already holds:

- The core gives UnRAR the name `\x01held\x01/` followed by the volume's file name (`rar::held_name`). The patched `Archive::Open`, through which UnRAR opens every volume, asks the callback the core already passes for such a name (`UCM_OPENHELDW`), and the core answers with a copy of that volume's descriptor (`rar::held_descriptor`), or -1 for one it does not hold. UnRAR names each later volume from the one before, so `\x01held\x01/game.part1.rar` leads to `\x01held\x01/game.part2.rar` and the core finds that volume among the ones the app handed over, by its file name.
- The copy shares its read position with the descriptor the run holds. UnRAR is the only reader that uses it: the core reads every volume by offset (`pread`), so the patch sets the position to 0 when it takes the copy, as `open()` would.
- Nothing else in UnRAR looks at the name. A volume that was not handed over, as when the app deleted it once an earlier run emptied it, comes back as -1, which UnRAR treats as a file that is not there, as the desktop does. One emptied during this run is still handed over, now empty: no file still to extract lies in it, so UnRAR never needs to read it.
- The core's checks that a volume's name still names the file it opened do not apply: the descriptors are the files, and no rename can swap them. `rar::volumes_read`, which reads a damaged file's pieces again before calling it damaged, reads through the same descriptors by offset.
- No path a desktop build passes starts with `\x01held\x01/`, and a callback that does not answer the message gets the name opened as a path, so desktop builds open volumes exactly as before. The hook is in UnRAR's Unix code only; on Windows a held RAR is refused before anything is touched, as before (`platform::RAR_HELD`).

The patched crate is carried as a copy in `vendor/unrar-ng-sys`, used by every build through `[patch.crates-io]` in the root `Cargo.toml`, with its changes, this hook and a way to save the decoder of a solid RAR 5 archive ([design](design/solid-rar.md), not used by the app yet), listed in `vendor/unrar-ng-sys/HATCHZIP.md` and kept as `hatchzip.patch` beside it. Of the three ways to carry it, this is the one with the least upkeep: a patch applied by a build script would have to rewrite another crate's sources in the cargo registry at build time, which cargo does not support and which breaks offline and vendored builds; upstreaming the hook to `unrar-ng-sys` is the goal, but would leave the app waiting on another project's release. An update is a copy of the new version and `git apply` of the patch (steps in `HATCHZIP.md`), needed only when UnRAR is updated, which already needs a reading of its licence and a new `deny.toml` hash.

The UnRAR licence allows distributing modified UnRAR source if the full text of its second paragraph is in the licence or documentation and in the source comments of the result. The paragraph is in a comment at the top of each changed or added file (`archive.cpp`, `file.cpp`, `file.hpp`, `dll.cpp`, `dll.hpp`, `extract.hpp`, `unpack.cpp`, `unpack.hpp`, `unpackstate.cpp`) and in `HATCHZIP.md`, and the whole licence is in `LICENSE-UNRAR`, in `vendor/unrar-ng-sys/vendor/unrar/license.txt` and on the app's Licences screen (`assets/licenses.txt`, made by `ci/licenses.py`). The UnRAR licence forbids using the code to make a RAR compatible archiver; HatchZip only extracts.

The NDK compiles UnRAR's C++ for `arm64-v8a`, `armeabi-v7a` and `x86_64` and links it with its static libc++, so the bridge still needs only the system's C libraries (`android.yml` checks its `NEEDED` entries). Bionic has no `libpthread`, so the patched `build.rs` links none on Android.

The picker offers RAR's types (`application/vnd.rar` and the older ones), "Open with" takes `.rar` and `.r00`, and a picked `.partN.rar` or `.rNN` opens its set through a grant on its folder, as a split 7z does. A plain `.rar` is opened as one file: one that turns out to be the first volume of a set in the old naming says that the set goes on in its `.r00`, which the person picks instead (`error_missing_rar_volume`).

Not changed from the desktop: a solid RAR is extracted only while the archive is kept, and a compressed file has no resume point inside it, so a pause goes back to the last file committed.

F-Droid treats UnRAR as non-free, so an F-Droid build would build the bridge without the `rar` feature (`build.gradle.kts`) and leave RAR out.

## Foreground service and resume

### While running

- The run lives in `ExtractionService`, a foreground service of type `dataSync`, never in an Activity or ViewModel. It holds a partial wake lock while the engine runs, so the screen turning off does not stall it.
- The notification shows progress and a "Pause" action. Its channel ("progress") is at default importance with no sound or vibration: OxygenOS collapses low-importance channels into a silent section where the action is hidden, and default importance never pops up over the screen. Pause sets the engine's cancel flag; the engine stops at the next batch boundary, after the journal commit, as on the desktop.
- Android 15 and later allow `dataSync` services 6 hours in 24, then call `Service.onTimeout`. The service treats that exactly like Pause and calls `stopSelf` within the few seconds allowed. The run continues the next time the person opens the app, which resets the timer.

### After the app is killed or the phone restarts

Nothing restarts on its own. Android 15 does not allow a `BOOT_COMPLETED` receiver to start a `dataSync` service, and a run that resumes without the person seeing it is not wanted for a tool that destroys its input. Instead:

1. On start, the app lists `runs/`. A run whose journal exists is shown on the Start screen with "Continue" and "Restore".
2. "Continue" reopens the URI through the grant, checks the identity above, deletes files a crashed batch wrote but never committed (as the desktop does before its space check), runs the space plan again, and starts the service.
3. "Restore" uses the engine's existing restore (`crates/core/src/restore.rs`), which turns the half-extracted archive back into a normal one with what is left in it.

After a restart, `BootReceiver` shows one notification, "An extraction is paused. Tap to continue", when a run in `runs/` has both its record and its journal (`runs/<run-id>/record.json` and `journal`); a finished run waiting to be settled has no journal and is not counted. It only looks for the file and never loads the native engine or starts the service. It posts nothing without `POST_NOTIFICATIONS` or with the app's notifications turned off. The notification has a low-importance channel of its own ("Paused extractions"), and tapping it opens the Start screen, where the run is listed. `RECEIVE_BOOT_COMPLETED` is a normal permission and is on the manifest allowlist.

## Space check

The Check screen shows `session::plan` for the picked archive and the output folder:

- **Free space**: `statvfs` on the output folder, minus files an earlier crashed batch left. `StorageManager.getAllocatableBytes` is shown next to it when it is larger, since Android can clear other apps' caches; the run is never planned on that larger figure.
- **Needed**: `SpacePlan::in_place_needs` plus `keep_free`, a reserve like the desktop app's.
- **Verdict**: "Fits" or "Needs X more". When `solid_block_bound` is set, the screen says one large block can only be freed once it is fully out. When `archive_kept_whole` is set (a compressed stream on storage that cannot punch, as on Android 11), it says the archive stays whole until the end.
- `reclaims` is false when the output is on another volume than the archive: an archive on an SD card with the output on internal storage, or the reverse with a chosen folder on an SD card. The archive is kept then: an archive off primary storage always is, and for a chosen folder on another `StorageVolume` the bridge keeps it (`Plan::kept_for_other_volume`) and the screen says why. The run goes ahead only if every file fits.

All numbers come from the engine, so the app and the command line never disagree.

## Flushes on FUSE

The probe showed about 3 ms per small file on shared storage on the S25 with or without a flush, so the cost is the FUSE layer, not the flush. Batching cannot remove it, but it keeps flushes from adding to it:

- `platform::android::SYNC_EACH_FILE` stays true: `syncfs` does not reach the disk through FUSE.
- Each file is flushed as it is written (`DEFER_FILE_SYNC` stays false, as on Linux), not at the end of each batch as on Windows. Measured on both phones, deferring was slower for small files (OnePlus 15: 212 files a second deferred against 437 flushed each; S25: 219 against 346) and mixed for 1 MiB files (S25: 269 against 210, faster; OnePlus 15: 144 against 168, slower), from @Xnick417x's notes on #117. Hatch flushes each file too.
- Each output folder is flushed once per batch, not once per file.
- Files of 1 MiB or more that one decoder hands over in turn (a solid 7z block, or a compressed tar) are written by 4 threads, each creating, writing, flushing and naming its own files, when the output is on the primary shared storage (`/storage/emulated`, FUSE; SD cards and USB drives were not measured) ([Several writers](how-it-works.md#several-writers)). The flush bench measured four threads at 325 files of 1 MiB a second against 168 on one on the OnePlus 15, and 472 against 210 on the S25; with 100 byte files four threads were slower on both, so smaller files stay on the decoder's thread. Each resume point of a compressed tar waits for them first.
- The journal, the tail and the folder records are in app-private storage, so a commit costs a few 0.1 ms flushes, not FUSE ones.
- Batches keep the engine's limits (512 units or 2 GiB).

The Progress screen shows the file count as well as bytes, since an archive of many small files is slow for a reason the person can see. The bridge counts a file as out once the bytes written reach its end, in the order the run writes them, so a compressed tar, one unit from front to back, counts as it goes. The Unfinished card on the Start screen shows the same "out" as the Progress screen: output bytes of the archive's whole content. The journal can't give that (it records archive bytes, and a kept archive or an uncut solid block frees none while files come out), so the bridge writes the run's count to `runs/<run-id>/out.json` when the run pauses, before the app sees it paused (not when it fails: its last batch may be past its last commit, and Continue would start from less). It is read only while it is newer than the journal: after a kill, or once a continued run has committed again, the card shows the journal's archive bytes instead. Space given back is shown on its own line, from the journal: the units past `committed_len`, and of a unit being streamed, its bytes up to the last resume point. A run without `out.json` (recorded by an earlier version) shows those archive bytes as before.

## Build and CI

### Toolchain

- Rust 1.95 from `rust-toolchain.toml`, built with [cargo-ndk](https://github.com/bbqsrc/cargo-ndk) from a Gradle task, into `android/app/src/main/jniLibs`.
- The Android Gradle plugin, Kotlin, Compose, Paparazzi and `compileSdk` are pinned in `android/app/build.gradle.kts`, with the reason for any that is held back. The Gradle version is `gradle-version` in `android.yml`, `android-release.yml` and `play-screenshots.yml`; the repository has no Gradle wrapper. It must be at least what the Android Gradle plugin needs and within [the range Kotlin supports](https://kotlinlang.org/docs/gradle-configure-project.html).
- `compileSdk` follows what Compose needs and can be ahead of `targetSdk`.
- The NDK is the newest one on the CI runner (`ANDROID_NDK_LATEST_HOME`), r28 or later. Native libraries are linked with `-z max-page-size=16384` for 16 KB page devices, as the probe already is.
- `minSdk` 30 (Android 11), the oldest version the probe and the core's Android lint target. `targetSdk` follows Play's current requirement.
- Release profile: `opt-level = 3`, `lto = "thin"`, `strip = true`, `panic = "unwind"` (the bridge catches panics).

### ABIs

- `arm64-v8a`: every current phone.
- `armeabi-v7a`: older and Android Go phones, which run a 32-bit system.
- `x86_64`: the CI emulator and Chromebooks.

On `armeabi-v7a` the C library's `off_t` is 32 bits, so every call that takes a file offset uses its 64-bit form: the standard library's `File::set_len`, `read_at` and `write_at` call `ftruncate64`, `pread64` and `pwrite64`, and `platform/android.rs` calls `fallocate64` and `posix_fadvise64`. A test in `platform/linux.rs` (`android_offsets_are_64_bit`) fails if the Android code or the bridge calls the 32-bit form. No `armeabi-v7a` build has run on a phone or an emulator yet; CI builds it and checks the APK holds its library.

### APK size

The `APK and library sizes` step of `android.yml` prints the measured size of each ABI's library and of the APK on every run, and the README quotes those figures only. The APK carries all three ABIs, so `armeabi-v7a` adds its library's size to it; the APKs Play installs from the bundle carry one ABI each.

### CI

A new workflow, `android.yml`, on pull requests touching `android/app`, `crates/android` or `crates/core`:

1. **Build**: `cargo clippy` and `cargo test` for `crates/android` on the host, then the debug and release APKs through Gradle. A step fails the build if the manifest asks for any permission beyond `FOREGROUND_SERVICE`, `FOREGROUND_SERVICE_DATA_SYNC`, `POST_NOTIFICATIONS` and `WAKE_LOCK`, in the way the probe's build refuses any permission at all. `INTERNET` and `MANAGE_EXTERNAL_STORAGE` are never allowed.
2. **Emulator**: see [Emulator in CI](#emulator-in-ci).

Engine changes for Android keep being tested on Linux in `ci.yml`, with `HATCHZIP_ANDROID_RULES` forcing Android's name rules in debug builds.

### Two builds: `play` and `free`

`android/app/build.gradle.kts` has two product flavors of the same app:

- `play`, the build on Google Play. It sells HatchZip Pro, a one-time
  purchase (product id `pro`), through the Play Billing Library, which only
  this flavor depends on (`src/play`). The library's `datatransport`
  dependency declares `INTERNET` and `ACCESS_NETWORK_STATE`;
  `src/play/AndroidManifest.xml` removes both, so this build has no network
  permission either. It asks for `com.android.vending.BILLING`, which
  `ci/check-permissions.sh --play` allows for it alone.
- `free`, the GitHub and F-Droid build. No billing library, and everything
  Pro unlocks is on from the start (`src/free`).

What Pro unlocks is one list, `Pro.unlocks` in
`src/main/java/dev/hatchzip/app/Pro.kt`; every gate calls `Pro.allows`.
Ownership is cached on the phone and checked with Play on each start
(`ProBilling` in `src/play`), so Pro works offline and a refund takes it away
on the next start. `crates/core` knows nothing of either. The AAB is built
from `play`; the GitHub release APK from `free`.

### Signing and distribution

- Milestone 1 ships as a signed APK in a GitHub release marked as a test build, for the testers on #117. Not on any store.
- The release key is new, used only for Android, and held offline by the maintainer. It is never given to CI: `android-release.yml` builds the release APK unsigned, the maintainer signs it with `apksigner` offline, and attaches the signed APK and its checksum to the release. The only key CI may hold is the Play upload key, in the `android-signing` environment that only `v*` tags can use; with it CI signs the AAB. Pull requests sign both files with a throwaway key made in the job. The tag build is off until the app runs the real engine. [packaging/play/signing.md](../packaging/play/signing.md) has the steps.
- **Google Play** later: Play App Signing with an upload key. The app needs no restricted permission, so no All files access review. The `dataSync` foreground service needs a declaration in the Play Console, and the Data safety form states that no data is collected.
- **F-Droid** later: built without the `rar` feature, the app has no non-free dependency (see [RAR](#rar)). The build is made reproducible, so F-Droid rebuilds it, checks it matches the maintainer-signed APK, and ships that signature. The GitHub and F-Droid APKs then carry the same signature and update each other. The Play build is signed by Play App Signing, so moving between it and the others still needs an uninstall.

## Verification plan

The rule from `AGENTS.md` applies: a behaviour is not finished until it ran for real, with a real archive extracted, the output compared byte for byte, and the crash tests passing.

### Engine tests on Linux CI

Every core change in milestone 1 comes with tests in `crates/core`, run on Linux, macOS and Windows in `ci.yml`:

- opening from a held descriptor whose path is gone (the archive renamed away after opening);
- crash and resume with `HATCHZIP_CRASH_AT` and `HATCHZIP_CRASH_AFTER` with the journal in the state folder;
- resume refused when the inode, length or volume binding does not match, and accepted when only the device number changed;
- the "emptied, not deleted" end state, and a kill between it and the deletion;
- Android names and case handling with `HATCHZIP_ANDROID_RULES` and `HATCHZIP_IGNORE_CASE`.

### Emulator in CI

The emulator job runs the app's instrumented tests on API 30 and API 36, the two levels the probe already measures in CI: API 30 because its FUSE has no `fallocate`, so it exercises the path without hole punching, and API 36 as the current target.

An emulator can prove:

- the SAF flow end to end: pick, persist the grant, open `"rw"`, extract, delete the document, release the grant;
- kill and resume through the real app process;
- the names shared storage refuses, since the emulator's shared storage is FUSE too;
- byte-for-byte output.

It cannot prove:

- vendor behaviour, such as Samsung's case-insensitive `Download` (forced in tests with `HATCHZIP_IGNORE_CASE` instead);
- timing on real flash, including the per-file FUSE cost;
- power loss: killing a process leaves the page cache intact, a power cut does not;
- vendor background killers that stop foreground services more eagerly than stock Android.

### Probe-backed tests on real phones

The app's instrumented tests start with the probe checks the design depends on, run on the device under test against a throwaway file: `PUNCH_HOLE` and `ftruncate` through SAF, `flock` answering `ENOSYS`, the six refused characters, and reopening a persisted grant. A phone that breaks an assumption fails these before any archive is extracted, and the result names the check.

Phones for milestone 1: the maintainer's phone, and the OnePlus 15 and Samsung S25 the probe ran on, with @Xnick417x invited to review this design and run the test build on them. Testers run the driver below only on archives it generates.

### `hatchzip-android-ctl`

The app's counterpart of `.claude/skills/verify/bin/hatchzip-ctl`, in `android/app/verify/`. Same rules: it only works on archives it generates, every subcommand prints one JSON object, and evidence goes to `.verify-artifacts/`. It drives a phone or emulator over `adb`:

1. **generate**: makes ZIP, 7z (default and `-ms=<size>`) and tar archives on the host from random files, with the same generators as `hatchzip-ctl`, and pushes them to `Download/hatchzip-verify/`.
2. **open**: hands the archive to the debug build through the real SAF path: the driver picks the file in the system picker through UiAutomator (the instrumented `WalkTest`). On the API 30 and API 36 emulators (`GrantRoutesTest`, run by `android.yml`), the shell cannot hand the app a grant on a shared file: `am start` with the grant flags fails with "UID 2000 does not have permission", and the same through `su 0` is refused by the system ("cannot issue a Uri permission grant"). A documents provider in the test APK can grant its own private files, which is no use for archives in `Download`. The picker returns a `com.android.providers.downloads.documents` URI when the file is reached through Downloads. Not yet checked on the test phones.
3. **extract**: confirms the Check screen and starts the run.
4. **kill**: kills the app process mid-run, either at a random time or at a chosen point through the engine's crash knobs (`HATCHZIP_CRASH_AT`, `HATCHZIP_CRASH_AFTER`), which the debug build passes to the engine from an intent extra.
5. **resume**: starts the app, taps "Continue", repeats kill and resume a given number of times.
6. **compare**: pulls the output folder and compares every file with the generated sources byte for byte, checks that the archive document is gone, and that the app holds no persisted grant afterwards.

### How each milestone 1 pull request proves its part

| Pull request | Proof |
|---|---|
| Core: open from a held descriptor | Linux tests above; `hatchzip-ctl drive resume-after-crash` still passes. |
| Core: journal in the state folder for a held archive, identity without `st_dev` | Linux crash and resume tests; refusal tests for each identity field. |
| Core: "emptied" end state for front ends that delete the archive themselves | Linux tests including a kill before the deletion. |
| Core: Android case handling | Linux tests with the knobs. Per-file flushes stay on Android: deferring them was measured slower for small files on both phones (see [Flushes on FUSE](#flushes-on-fuse)). |
| `crates/android` and the `android/app` skeleton | CI builds the APKs; host tests for the bridge; the manifest permission check; the measured APK and library sizes in the description. |
| Picker, grants, output folder, Check screen | Emulator job; screenshots of the Check screen for a fitting and a non-fitting archive. |
| Foreground service, Pause, `onTimeout`, resume on start | Emulator job with kill and resume; `onTimeout` forced with `adb shell cmd activity` on API 36 if the image allows it, otherwise stated as not verified. |
| Notification after a restart | `PausedRunsTest` on the JVM; `BootTest` on the emulator, with `BOOT_COMPLETED` sent by `adb shell am broadcast` as root: nothing without a paused run, and with one a notification whose tap lists the run on the Start screen. |
| `hatchzip-android-ctl` and the emulator workflow | The workflow's own run, with its evidence uploaded as an artifact. |
| Test build | `hatchzip-android-ctl` runs on at least two real phones, results attached to #117. |

## Milestone 1

In:

- Pick one archive through the system picker.
- Split sets (`.7z.001`, `.zip.001`, `.z01` ... `.zip`), through one folder grant.
- ZIP, 7z and tar, plus the compressed tars the engine already extracts in place.
- Password-protected ZIP and 7z archives (see [Encrypted archives](#encrypted-archives)).
- Space check screen.
- In-place extraction into `Download/HatchZip/<archive name>/`, or into a folder the person chooses through one folder grant, an SD card included where the engine's rules allow it.
- Pause, and continue after the app is killed or the phone restarts.
- Restore a half-extracted archive.
- Deleting the emptied archive and releasing the grant.
- The screens and notifications in English, Spanish, Hindi, Russian, Swedish, Turkish and Simplified Chinese (`android/app/src/main/res/values-*`), in the desktop catalogs' terms. `StringsTest` fails if a language misses a string or changes a placeholder. Engine errors are shown in the app's language from their kind and, for the core's typed errors (no space, password, missing part, damaged, refused name, unsupported), a detail code the bridge adds; the core's English message goes on a line under them (`ui/Messages.kt`).
- `arm64-v8a` and `x86_64`.
- A signed test APK in a GitHub release.

Out:

- "Open with" and the share sheet (`Incoming.kt`). A document from Android's own providers (`com.android.externalstorage.documents`, `com.android.providers.downloads.documents`) is opened like a picked one when its grant can be made persistable and writable. Anything else (chat apps, mail attachments, browsers), or that failing, is opened read only and extracted with the archive kept, which the Check screen says in one line. The core takes a read-only descriptor for a kept run only: `session::begin` refuses one in place before anything is written, and the storage stays protected. Nothing is copied into private storage. Only `content://` URIs are taken, and the name (or, without one, the type) must be a zip, 7z, RAR or tar archive.
- Extracting several archives at once, added after milestone 1 as a [queue](#queue) (Pro).
- Google Play and F-Droid.

## Milestone 2: Pack

Status: implemented for primary storage, pending emulator and phone verification. Pack on Android is `hatchzip pack --remove-sources` for a folder on the phone, usually a camera folder: it writes a ZIP and removes each file once it is safely in the archive, so a gallery larger than the free space can still be packed. The invariant from `AGENTS.md` holds unchanged: no file is removed before its bytes are in the archive, flushed, compared with the file and journaled.

The engine is `crates/core/src/pack/remove.rs` as it is on the desktop: batches of at most 512 files or 2 GiB, sized to the free space; each batch written after the last committed byte, flushed, read back and compared byte for byte with its source read again, journaled, and only then removed. Resume cuts the archive back to the journal's committed length and compares every committed entry whose source is still there before removing it. `finish` closes the archive with what is in it; `restore` finishes it and extracts it back into the folder. What changes on Android is how sources are listed, read and removed.

### Implementation and verification

The Check screen keeps originals by default. Enabling removal shows the permanent deletion warning and changes the confirmation button. The Play build checks Pro when opening the picker and starting a new pack. One pack can be unfinished at a time.

`PackController` saves the original document IDs, file numbers, sizes, times, grant URIs, options and a random run ID in app-private storage. A new listing on Continue is intersected with that selection. Files added later are never requested. The IO dispatcher drives the native calls through `Native.pack`. A paused batch releases its descriptors. The core in `pack/remove/held.rs` uses the same writer, comparison, journal format and index checks as the desktop. Only the Android provider removes documents. Resume checks the unfinished file number and a SHA-256 digest of each committed region before cutting the tail. The first ZIP local header carries a generation and SHA-256 digest for journal continuity. For each complete file in an interrupted batch, the service reopens the selected document and compares its file number, size, modification time and SHA-256 digest with the selection and the decoded ZIP data before the tail can be cut. For a partial final entry it checks the full source size and compares the digest of the decoded prefix with the same range of the reopened document. Finish checks each entry again, including its CRC. Before publishing a previously completed ZIP or starting extraction for Restore, the engine verifies the archive identity, committed entries and complete index. Once extraction has started, its own journal governs recovery. Restore probes both final and temporary file extensions in the original folder and records the chosen restore destination before extraction.

The host bridge tests cover interrupted batches and file replacement. `NativePackTest` in the emulator job uses a shell-owned throwaway file and checks the ZIP contents after deletion. Phone measurements, power loss, gallery behavior and access after reinstall remain unverified. The private record does not survive uninstall. Keep both adjacent files for desktop recovery with `hatchzip pack --finish`.

### Picking the folder

- `ACTION_OPEN_DOCUMENT_TREE`, opening at `DCIM` (`EXTRA_INITIAL_URI`). Android 11 and later refuse the root of a volume, `Download` itself, `Android/data` and `Android/obb` here (see [Split archives](#split-archives)); `DCIM`, `DCIM/Camera`, `Pictures` and folders inside `Download` are allowed. Which of these the picker grants on API 30, 34 and 36 is the first thing the probe checks.
- One persisted grant on the source tree and one for an optional destination, released when the pack ends, as for a split set (`releaseUnlessARunHolds`, the startup sweep, `GrantsInUse`). New grants use the same capacity limit as the queue.
- Only `com.android.externalstorage.documents` trees on primary storage (`primary:` document IDs) in the first version. The archive and its sources must be on one volume for removing a source to make room for the archive, and the archive is written by path (below), which an SD card may refuse. SD cards are measured on the phones before they are allowed.
- MediaStore is not used. Listing other apps' photos through it needs `READ_MEDIA_IMAGES` and `READ_MEDIA_VIDEO`, which Play allows only to apps whose core function is broad photo access, with a declaration ([Play's photo and video permissions policy](https://support.google.com/googleplay/android-developer/answer/16935362)); Android 14's partial access would hand the app a subset the person chose in another screen. Deleting them through `MediaStore.createDeleteRequest` shows a system dialog for each request, and the dialog has been reported to crash with about 10,000 URIs ([issue 202984438](https://issuetracker.google.com/issues/202984438)). `MANAGE_MEDIA` skips the dialog but needs the read permission too. A tree grant needs none of this, and deleting a document in a granted tree asks nothing.

### Reading and removing through the grant

Scoped storage does not let the app read other apps' files in `DCIM` by path, and the tree grant is not expected to change that (the probe checks; if it does, the desktop path code applies almost as is). So the plan is descriptor based, like a split set:

1. Kotlin lists the tree with `DocumentsContract.buildChildDocumentsUriUsingTree`, recursively: document ID, display name, MIME type, size, last modified, and `FLAG_SUPPORTS_DELETE`. The listing goes to the bridge as one array; `pack::remove::plan` works from it instead of walking a path. A file without `FLAG_SUPPORTS_DELETE` is listed in the plan and left out.
2. Rust never calls into the JVM, so the run asks for its sources: the progress snapshot names the next batch's documents (`packNeeds`), the service opens each `"r"`, detaches the descriptor and hands the batch over (`packFeed`). At most one batch of descriptors is open, 512 at most.
3. Rust packs and compares through those descriptors (`pread` from the start, as `compare` reads a path today), records each source's `st_ino`, size and modification time with its journal entry, and commits.
4. The snapshot then names the batch's committed documents (`packRemovable`). The service reopens each, checks the file number, size and time on that descriptor, and calls `DocumentsContract.deleteDocument`. As for the emptied archive in milestone 1, only another file moved onto the exact name between that check and the provider's unlink would be removed instead. The service reports what it removed and why it kept the rest (`packRemoved`), which goes in the report as on the desktop (`Removal::Kept`).
5. A removal that never happened is harmless: the file is committed, so resume compares it again and offers it again.

`deleteDocument` removes the file for good; it does not go to the system's trash. The Check screen says so.

Left out of every pack and never touched: `.trashed-*` and `.pending-*` files (MediaStore's trash and unfinished captures), `.thumbnails`, and `.nomedia`. The plan lists how many.

### Where the archive goes

`Download/HatchZip/<folder name>.zip`, numbered on a clash (`Camera (2).zip`), created by path as milestone 1's output folder is. It is written as `<name>.zip.hatchzip-packing` and renamed when complete, exactly as the desktop does (`name_archive`). Same volume as the sources, so every removal frees room for the next batch. A folder the person chooses works as in [A folder the person chooses](#a-folder-the-person-chooses), primary storage only.

The pack journal stays where the desktop puts it, next to the archive (`<name>.zip.hatchzip-pack`), not in app-private storage. It is saved once per batch, so the FUSE cost of a flush (about 3 to 5 ms) does not matter, and it survives an uninstall: with app-private state, uninstalling mid-pack would strand photos that exist only in an archive with no central directory. With it beside the archive, the app reinstalled, or `hatchzip pack --finish` on a computer over USB, can close the archive. The lock and the run record (tree URI, document IDs of the removals pending) stay in app-private storage, the lock through #303's stand-in since `flock` answers `ENOSYS`.

### Store, not deflate

Camera files are already compressed. On 35 media files on an Apple M6 (2026-12-15, zlib level 6, raw deflate, one core), deflate saved 0.24% of 337 MiB of MP4, 2.89% of 32 MiB of JPEG and 0.02% of 4.5 MiB of HEIC, at 48 to 66 MiB/s; these were files on a Mac, not straight from a phone camera, and the phone numbers come from the probe. So the default is `Method::Store`, with a "Compress" switch on the Check screen, off by default, for folders of documents. Store means the run's speed is FUSE's: every byte is read from its source twice (pack, compare), written once into the archive, flushed and read back once, and each file costs a `deleteDocument`. How fast that is on a phone is measured by the probe before the README or the app quotes any figure.

### Space plan

`pack::remove::plan` unchanged: free space on the archive's volume must hold the largest file still to pack plus the reserve for the index and journal (`needed`), plus `keep_free`. Batches are sized to what is free when each starts, so a nearly full phone packs in small batches. The Check screen shows free space, needed, and the verdict, as the extraction's does, and "Fits" never depends on `getAllocatableBytes`. Whether space freed by `deleteDocument` shows in `statvfs` at once, or after MediaProvider catches up, is measured: the next batch is sized on it.

### What the gallery shows

- Each batch's photos disappear from gallery apps when the batch is removed: the deletion goes through FUSE, and MediaProvider drops their rows. The archive shows in Files, not in the gallery.
- Google Photos keeps whatever it already backed up. A photo not backed up exists only in the archive afterwards; the Check screen says this in one line.
- What a gallery app knows beyond the file (favourites, albums, edits kept in its own database) is not in the file and is lost. EXIF stays inside each photo. `NEVER_KEPT` applies: the fraction of a second of each modification time is not kept.
- After a restore the files come back owned by HatchZip, with a new `DATE_ADDED`. Galleries that sort by `DATE_TAKEN` (from EXIF) should keep the order; videos and screenshots without it may move. Gallery ordering still needs checking on both phones.
- The camera keeps writing into `DCIM/Camera` during a run. New files are not in the plan, so they stay, as on the desktop.

### Kill, reboot, resume

The run lives in a foreground service of type `dataSync`, as an extraction does, with the same Pause, `onTimeout` and wake lock. Nothing restarts on its own; the Start screen lists the unfinished pack and `BootReceiver` posts the same "paused" notification for it. Continuing:

1. Checks the tree grant is still in `persistedUriPermissions`; if not, it asks for the same folder again, as an extraction's chosen folder does.
2. Lists the tree again. `plan` resumes from the journal: the archive is cut back to the committed length, and every committed entry whose source is still listed is reopened, compared again and offered for removal.
3. Packs the rest.

### Finish and restore

The Start card for an unfinished pack has three actions:

- **Continue**, above.
- **Finish here**: `pack::remove::finish`. The archive becomes a complete ZIP of what is packed; everything still in the folder stays.
- **Restore**: `pack::remove::restore`. The archive is finished, then extracted in place by milestone 1's engine back into the folder. Writing into `DCIM` by path without a permission works for images and video only, so if the probe finds the folder refuses a file the archive holds, the restore goes to `Download/HatchZip/<folder name>/` and the screen says where. Grants and records go as for an extraction.

### Failure cases

| Case | What happens |
|---|---|
| A file changes, grows or is replaced while packed | A change detected through the last descriptor check keeps the document (`Changed`). SAF deletes by document ID. Another app replacing the document between that check and `deleteDocument` can cause the replacement to be deleted. |
| A file changes between comparison and the final descriptor check | The service keeps it and lists it in the report. |
| `deleteDocument` fails | Kept, in both places, listed. |
| Grant revoked mid-run | The next `packFeed` fails to open; the run stops at the batch boundary, journal intact. Continue asks for the folder. Finish and Restore can recover committed entries without the source grant. If an uncommitted tail might hold the only copy, reconnect the folder before cutting it. |
| Disk full | `NoSpace` pauses the run with the numbers, as on the desktop. |
| App killed or phone restarted | Resume above. Power loss is the one case the emulator can't test. |
| The person deletes the `.hatchzip-packing` file in a Files app | The files already removed are gone with it. Continue refuses and names them. Nothing prevents this; the Progress screen and notification name the file. |
| App uninstalled mid-pack | Keep the journal and unfinished archive together and finish on a computer. The private selection is gone. |
| A file the provider can't open (cloud placeholder, no `FLAG_SUPPORTS_DELETE`) | Left out, listed by the plan. |

### Screens

1. **Start**: a second button, "Pack a folder", next to "Pick an archive". In the Play build without Pro it opens the Pro screen.
2. **Folder picker**: the system's, at `DCIM`.
3. **Check**: folder name, file count and size, the archive's name and place, Store or Compress, the space plan, files left out and why, and in plain words: "Each file is removed from this phone once it is in the archive. Gallery apps stop showing it. Removed files do not go to the trash." Button: "Pack and remove".
4. **Progress**: files packed, bytes freed, the archive's name, Pause.
5. **Done**: the archive's size, files packed and removed, files kept and why, "Open folder".

Strings in all seven languages from the start, as `StringsTest` requires.

### Pro

`ProFeature.Pack` already exists (#659). Starting a new pack joins `Pro.unlocks` in the Play build; the free build has it on. Continue, Finish here and Restore of a pack already started are never gated: a refund or a cache miss must not keep anyone from their own files.

### Measured first

A probe in `android/probe` before any product code, run in its CI emulator job on API 30 and 36, then on the OnePlus 15 and the Samsung S25:

- which folders `ACTION_OPEN_DOCUMENT_TREE` grants (`DCIM`, `DCIM/Camera`, `Pictures`) on each API level;
- whether the tree grant allows reading, listing or unlinking `DCIM` files by path without a permission (expected: no), with media made by another owner (`adb push`);
- listing 10,000 files through the tree, opening each `"r"`, and `deleteDocument` each: time per file;
- read and write throughput through FUSE for large files, and the whole store pack of a generated gallery in MiB/s;
- `statvfs` before and after a batch of `deleteDocument`;
- whether a deleted file's MediaStore row is gone at once, and whether any OEM sends it to a trash (Samsung, OnePlus);
- `st_ino`, size and time through a tree descriptor, stable across reopen and reboot;
- which file types the app may create by path in `DCIM` (for restore);
- on the phones only: real camera files' deflate gain, the gallery apps' view after a pack and a restore, and an SD card `DCIM`.

### Pull requests

| # | Pull request | Size |
|---|---|---|
| 1 | Probe: the checks above, results posted on #117 | S, about 300 lines |
| 2 | Core: `pack::remove` over a held source (a listing and descriptors instead of a path walk; the front end removes, as with the emptied archive), resume, finish and restore through it; skipped names; Linux tests with a fake held source and the crash knobs | L, about 1,200 lines with tests |
| 3 | Bridge: `packPlan`, `packStart`, `packNeeds`, `packFeed`, `packRemovable`, `packRemoved`, `packFinish`, `packRestore`; host tests | M, about 600 lines |
| 4 | App: folder pick, Check, Progress and Done screens, the service's pack loop and removal, Pro gate, strings | L, about 1,500 lines |
| 5 | Resume, Finish here and Restore from the Start screen, boot notification; `hatchzip-android-ctl pack` with kill, resume and compare | M, about 700 lines |
| 6 | README, site, `llms.txt` | S |

Each needs a fresh review; 2, 4 and 5 remove files, so they get two.

### Decisions

Taken by the maintainer on 2026-12-15:

1. Starting a pack is Pro in the Play build. Continue, Finish here and Restore are never locked.
2. The journal goes next to the archive in `Download/HatchZip/`.
3. Store by default, with a "Compress" switch that is off by default.
4. Primary storage only; SD cards come later, after the phones are measured.

## Milestone 2: Android/data and obb

Status: design approved on 2026-12-15, nothing built; it comes after Pack. The most-voted complaint in a study of ZArchiver's and RAR's Play reviews (34 reviews, 4,959 "helpful" votes) is that they cannot extract into `Android/data` and `Android/obb`, which is where game ports, mods and OBB files go. HatchZip can do it only through [Shizuku](https://shizuku.rikka.app/), which the person installs and starts. Without Shizuku nothing changes.

### What Android allows

| Route | Android 11 and 12 | Android 13 | Android 14 to 16 |
|---|---|---|---|
| SAF (`ACTION_OPEN_DOCUMENT_TREE` on `Android/data`) | Refused by design ([Android 11 storage changes](https://developer.android.com/about/versions/11/privacy/storage#file-directory-restrictions)); a picker workaround worked until the Files app update of September 2023 and the security patch of March 2024 ([ZArchiver's notes](https://zdevs.ru/en/za/android_data_obb.html)) | Only per-package folders, and only until that patch | Refused |
| Paths as the app (`/storage/emulated/0/Android/data/<other app>`) | Refused: "apps can no longer access files in any other app's dedicated, app-specific directory" ([same page](https://developer.android.com/about/versions/11/privacy/storage#other-app-specific-dirs)); MediaProvider's FUSE daemon answers `ENOENT` or `EACCES` ([`isDirAccessAllowedForFuse`](https://android.googlesource.com/platform/packages/providers/MediaProvider/+/master/src/com/android/providers/media/MediaProvider.java)) | Same | Same |
| All files access (`MANAGE_EXTERNAL_STORAGE`) | Excludes `Android/data` and most of `/sdcard/Android` ([Manage all files](https://developer.android.com/training/data-storage/manage-all-files#operations-allowed-manage-external-storage)) | Same | Same |
| Installer access to `obb` (`MOUNT_MODE_EXTERNAL_INSTALLER`) | For app installers (MediaProvider's `isCallingIdentityAllowedInstallerAccess`); not an extractor's role, not used | Same | Same |
| Shell (uid 2000) through Shizuku | Works | Works | Works, per FV File Explorer's listing ("Access /Android/data and /Android/obb on Android 14 via Shizuku") and [its notes](https://folderv.com/2023/11/24/access-Android-data-and-Android-obb-on-Android-14/) (Android 11 to 16) |
| Root (Shizuku as root, or [Sui](https://github.com/RikkaApps/Sui)) | Works | Works | Works |

What the others do:

- **ZArchiver** (Play): SAF grants on Android 11 and 12, per-package grants on 13, and Shizuku or root for "full access", set in Settings > ROOT > Type of root access > Shizuku ([ZArchiver](https://zdevs.ru/en/za/android_data_obb.html)).
- **FV File Explorer** (Play, 1M+): an "Open Android with Shizuku" button. It now tells people to use community forks of Shizuku, because Shizuku 13.6.0 broke its user service on some devices ([FV](https://folderv.com/2025/09/22/AndroidDataObbShizukuissues)).
- **MT Manager** (not on Play): a Shizuku user service, seen in the logs on [Shizuku #1171](https://github.com/RikkaApps/Shizuku/issues/1171) (`unable to start service bin.mt.plus/...`).

### Shizuku in short

Shizuku is an app ([Play](https://play.google.com/store/apps/details?id=moe.shizuku.privileged.api), 10M+, or GitHub) that starts a server as shell through wireless debugging, or as root. Apps talk to it through [Shizuku-API](https://github.com/RikkaApps/Shizuku-API) (MIT). Two ways to use it:

- **Remote binder calls**: system services called as shell. No file access.
- **User service**: a class from HatchZip's own APK, started by Shizuku in a separate process as uid 2000 (or 0 under root). It can load native code through JNI. It is not an Android app process: no `ContentResolver`, no receivers.

Two facts shape the design. Shizuku must be started again after every reboot on a phone without root ([Shizuku-API README](https://github.com/RikkaApps/Shizuku-API#shizuku)). And the latest release, 13.6.0 (25 May 2025, the last commit was 18 June 2025), fails to start user services on some MediaTek and HyperOS phones when the app's network security config differs from the system's ([#1171](https://github.com/RikkaApps/Shizuku/issues/1171), open). HatchZip has no network security config, so it should not hit this; the phones check it.

### Does in-place extraction work there

Yes, on paper: `Android/data`, `Android/obb` and `Download` are all on the primary volume, so every byte cut from an archive in `Download` makes room in `Android/data`.

**Design: the engine runs inside the user service.** The service class (`ShellEngine`, an AIDL interface mirroring `Native.kt`'s ten calls) loads `libhatchzip_android.so` and runs the unchanged engine as shell:

1. The app picks the archive through SAF exactly as in milestone 1 and passes its descriptor to the service as a `ParcelFileDescriptor` over binder. Truncation and hole punching happen on that descriptor, which the probe already showed works for the app; whether it also works from the shell process holding the same open file is probe item 2.
2. The output folder is a real path (`/storage/emulated/0/Android/data/<package>/...`), written by the shell through FUSE.
3. The run's state (journal, records, the stand-in lock from #303) goes in `Android/data/dev.hatchzip.app/files/shell-state/`: the shell can write there through FUSE, the app can read it as its own folder, and Android removes it on uninstall. The app-private folder is not used because the shell cannot reach it. The app never writes there while a service runs; it reads runs through the service.
4. Progress is polled as in milestone 1, through the AIDL call instead of JNI. Rust still never calls into the JVM.
5. The foreground service `ExtractionService` still owns the run, binds the user service with `daemon(false)`, and holds the wake lock. If the app dies, the user service must stop too (probe item 8 checks that `daemon(false)` does it; otherwise the service stops itself when the app's binder dies), and the run resumes the milestone 1 way.

**Rejected: the app runs the engine and asks the shell to open each file.** It would need every path operation in `platform/` (create, rename, folder flush, times, delete) behind an opener, for every OS. The user service needs no core change.

**Where the output goes.** Game data has to land in a fixed layout, so this mode extracts into a chosen folder, not into `<folder>/<archive name>/`:

- The Check screen offers `Android/data/<package>` or `Android/obb/<package>`, the package picked from the folders that exist and from installed packages, both listed by the service as shell (the app does not need `QUERY_ALL_PACKAGES`).
- If the archive's top folder is the package name, or `Android/data/<package>` or `Android/obb/<package>`, that prefix is matched to the chosen folder, so both common layouts land in the right place. The plan shows the first few destination paths.
- Existing files are the norm here (updating a game's data), so the Check screen asks once per run, when the plan finds any: replace all, skip existing, or keep both (the engine's `replace`, `skip_existing` and `keep_both` options). There is no preselected answer, and the run does not ask again per file.
- Android 13 and later refuse folders in `Android/data` named after no installed package ([ZArchiver](https://zdevs.ru/en/za/android_data_obb.html)); the plan refuses that up front.
- A single large entry (a 3 GB `.obb` inside a zip) needs its own size free, as on the desktop; the space plan says so.

### Play policy

No Play policy names Shizuku. The relevant one is [Device and Network Abuse](https://support.google.com/googleplay/android-developer/answer/16559646): no access "in an unauthorized manner" to the device or other apps, and no apps that "circumvent security protections" or "download executable code ... from a source other than Google Play". The user service is code from HatchZip's own APK, run with privileges the person granted on their own phone through developer options, which is the line Shizuku itself (10M+ on Play), ZArchiver and FV File Explorer stand on with listings that name the feature. The risk is a reviewer reading "bypass" into it, so:

- The listing and the app say "with Shizuku, which you set up", never "bypass" or "unlock".
- Nothing is done as shell beyond file work in `Android/data`, `Android/obb` and the app's own state folder; no other system service is called.
- If Play rejects it, the feature leaves the `play` flavour and stays in GitHub and F-Droid. Shizuku-API's MIT licence allows both.

Risk: low to medium. There is no Play statement to cite either way; a rejection costs one release.

### Permissions

- No `INTERNET`, no `MANAGE_EXTERNAL_STORAGE`, no `QUERY_ALL_PACKAGES`, no `REQUEST_INSTALL_PACKAGES`.
- Shizuku's own permission, asked at run time through `Shizuku.requestPermission`. The manifest gains `rikka.shizuku.ShizukuProvider`, exported but guarded by `INTERACT_ACROSS_USERS_FULL`, which normal apps cannot hold.
- The PR that adds `dev.rikka.shizuku:api` and `:provider` checks the merged manifest, as #362 did for billing; anything they add beyond the provider is removed or the PR stops.
- Wireless debugging needs Wi-Fi to pair Shizuku. That is Shizuku's connection, not HatchZip's.

### Setting up Shizuku (optional)

The screen that offers `Android/data` explains it in four steps and links Shizuku's [guide](https://shizuku.rikka.app/guide/setup/):

1. Install Shizuku from Play or GitHub.
2. Turn on Developer options, then Wireless debugging (Android 11 and later; older phones need a computer and `adb`).
3. In Shizuku, pair with the code Android shows, then Start.
4. Back in HatchZip, allow it when Shizuku asks.

After a restart Shizuku must be started again (step 3, without pairing). Rooted phones use Shizuku as root or Sui, with nothing to repeat. HatchZip detects Shizuku's state (`pingBinder`, `checkSelfPermission`, `getUid`) and shows one line for each: not installed, not running, not allowed, ready.

### Failure cases

| Case | What happens |
|---|---|
| Shizuku not installed, not running or not allowed | The `Android/data` choice shows the setup steps. Nothing is touched. |
| Shizuku stops mid-run (reboot, wireless debugging off, Shizuku killed) | The binder dies; the user service dies with it. The journal is intact on disk; the run is paused. Continue asks for Shizuku again. |
| User service fails to start (#1171) | Shown with the Shizuku version, and a pointer to its releases. Nothing is touched. |
| Shell can list but not write (reported on HyperOS for MT Manager and FV, [Zhihu](https://www.zhihu.com/question/654756375)) | The service writes and removes a test file in the destination before the archive is touched; if that fails, the run is refused. |
| MediaProvider aborts in `pf_setattr` while the shell changes files in another app's `Android/data` ([report](https://github.com/ccch1mneyyy/dsh-go/issues/2331)) | The FUSE daemon restarts, open files fail with `ENOTCONN`. The engine treats it like a crash: resume from the journal. Probe item 7 tries to reproduce it. |
| The game app deletes or rewrites its folder during the run | Files the journal claims may be gone; `check` reports them, as on the desktop. The Check screen asks to close the game. |
| The target package is uninstalled mid-run | Android removes its folder; the run fails at the next write and pauses. Restore puts the archive back. |
| Shizuku 13.6.0 is on Play and auto-updates people from 13.5.4 | Same as a failed start. |

Continue, Pause and Restore of such a run need Shizuku running. Restore without Shizuku is not possible, since the files to read back are in `Android/data`; the Start card says so and names the archive's state.

### Measured first

A probe in `android/probe`, no product code. Most of it runs as `adb shell` on the CI emulators, which is the same uid 2000 Shizuku gives, on API 30, 33, 34 and 36; then through a real Shizuku user service on the emulator (Shizuku started with the `adb` command it shows); then on the OnePlus 15 and the Samsung S25.

1. As shell, in `Android/data/<other package>/files` and `Android/obb/<other package>`: create folders and files, write, `fsync`, rename, unlink, `utimensat`, `fchmod`, `fstat` (`st_ino` stable), and the name rules from milestone 1 (are the same characters refused, is it case-insensitive).
2. `ftruncate` and `PUNCH_HOLE` from the shell process on a SAF descriptor the app passed over binder; and on a file inside `Android/data` (an archive downloaded there).
3. Whether the owning app reads, rewrites and deletes files the shell made (a small test app with its own `Android/data` folder), and whether its storage total counts them.
4. `statvfs` from shell and from the app: same volume, same free space, and how fast freed blocks show.
5. Small and large file throughput as shell through FUSE, against the milestone 1 numbers.
6. State in `Android/data/dev.hatchzip.app/files` written by the shell and read by the app afterwards: same bytes, stand-in lock works.
7. Ten thousand truncates and renames in another app's folder, watching `logcat` for a MediaProvider abort.
8. Kill Shizuku mid-run, and kill the app mid-run: what the journal holds, that the user service stops with the app, and that resume works once Shizuku is back.
9. The merged manifest with `dev.rikka.shizuku:api` and `:provider`.

On the phones only: Shizuku 13.5.4 against 13.6.0, a real game port's zip into `Android/data`, and a real `.obb` into `Android/obb`, with the game started afterwards.

### Pro

A new `ProFeature.AppData`. Starting an extraction into `Android/data` or `Android/obb` joins `Pro.unlocks` in the Play build; the free build has it on. Continue, Pause and Restore of a run already started are never gated, as for Pack.

### Pull requests

| # | Pull request | Size |
|---|---|---|
| 1 | Probe: the checks above, results posted on #117 | M, about 500 lines |
| 2 | Bridge: `ShellEngine` AIDL and user service around the existing JNI calls, state folder in `Android/data/dev.hatchzip.app`; host tests with a fake binder | M, about 600 lines |
| 3 | Core, only if the probe finds shell's FUSE differs from the app's (name rules, flush): `platform/android.rs` | S, about 150 lines |
| 4 | App: Shizuku dependency and provider, state detection, setup screen, destination picker, prefix match, replace or skip choice, Pro gate, strings in seven languages | L, about 1,400 lines |
| 5 | Pause, resume and restore with Shizuku, binder death, the Start card; `hatchzip-android-ctl` drives a run as shell on the emulator with kill, resume and compare | M, about 700 lines |
| 6 | README, site, `llms.txt`, Play listing text | S |

Each needs a fresh review. 2, 4 and 5 truncate archives from a new process, so they get two.

### Decisions

Taken by the maintainer on 2026-12-15:

1. Starting an extraction into `Android/data` or `Android/obb` is Pro in the Play build. Continue, Pause and Restore are never locked.
2. It ships in the `play` flavour from the first release that has it. If Play objects, it is removed from that flavour only and stays in the GitHub and F-Droid builds.
3. Existing files in the destination: asked once per run (replace all, skip existing, keep both).
4. Built after Pack on Android. The probe does not start before Pack's pull requests are in.
