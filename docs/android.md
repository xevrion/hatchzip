# HatchZip for Android: design

Status: design for milestone 1, not built yet. Discussion is on [#117](https://github.com/xevrion/hatchzip/issues/117).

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

Android keeps at most 512 persisted grants per app and drops the oldest silently. The app keeps one grant per unfinished run, two when the person chose its output folder, and none otherwise:

- A grant is released (`releasePersistableUriPermission`) when its run ends: finished, restored, or abandoned by the person.
- On every start the app compares `persistedUriPermissions` with its run records and releases any grant no record names. A grant left by a crash between "run ended" and "grant released" is cleaned up this way.
- Milestone 1 allows one run at a time, so the app holds at most two grants: the document's, or for a split set its folder's, and the output folder's when one was chosen.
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

The names are chosen once, from every entry of the archive, when the extraction begins, and the journal records them (`renamed`). A resume and a restore use the recorded names, never ones chosen again: a tar no longer lists the entries it has extracted, so choosing again could number a clash differently. Older builds ignore the field and refuse the original names when they open the archive, before anything is modified. The Check screen says how many names will be changed and lists the first five, old to new.

The desktop keeps refusing such names before the archive is touched; only Android renames. `HATCHZIP_ANDROID_RULES` turns the renaming on in a debug build, as it does the rest of the Android rules.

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

The patched crate is carried as a copy in `vendor/unrar-ng-sys`, used by every build through `[patch.crates-io]` in the root `Cargo.toml`, with the change listed in `vendor/unrar-ng-sys/HATCHZIP.md` and kept as `hatchzip.patch` beside it. Of the three ways to carry it, this is the one with the least upkeep: a patch applied by a build script would have to rewrite another crate's sources in the cargo registry at build time, which cargo does not support and which breaks offline and vendored builds; upstreaming the hook to `unrar-ng-sys` is the goal, but would leave the app waiting on another project's release. An update is a copy of the new version and `git apply` of the patch (steps in `HATCHZIP.md`), needed only when UnRAR is updated, which already needs a reading of its licence and a new `deny.toml` hash.

The UnRAR licence allows distributing modified UnRAR source if the full text of its second paragraph is in the licence or documentation and in the source comments of the result. The paragraph is in a comment at the top of each patched file (`archive.cpp`, `file.cpp`, `file.hpp`, `dll.hpp`) and in `HATCHZIP.md`, and the whole licence is in `LICENSE-UNRAR`, in `vendor/unrar-ng-sys/vendor/unrar/license.txt` and on the app's Licences screen (`assets/licenses.txt`, made by `ci/licenses.py`). The UnRAR licence forbids using the code to make a RAR compatible archiver; HatchZip only extracts.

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

The Progress screen shows the file count as well as bytes, since an archive of many small files is slow for a reason the person can see. The bridge counts a file as out once the bytes written reach its end, in the order the run writes them, so a compressed tar, one unit from front to back, counts as it goes. The Unfinished card on the Start screen reads how far a run got from its journal: the units past `committed_len`, and of a unit being streamed, its bytes up to the last resume point.

## Build and CI

### Toolchain

- Rust 1.95 from `rust-toolchain.toml`, built with [cargo-ndk](https://github.com/bbqsrc/cargo-ndk) from a Gradle task, into `android/app/src/main/jniLibs`.
- The NDK version is pinned in `android/app/build.gradle.kts`. Native libraries are linked with `-z max-page-size=16384` for 16 KB page devices, as the probe already is.
- `minSdk` 30 (Android 11), the oldest version the probe and the core's Android lint target. `targetSdk` follows Play's current requirement.
- Release profile: `opt-level = 3`, `lto = "thin"`, `strip = true`, `panic = "unwind"` (the bridge catches panics).

### ABIs

- `arm64-v8a`: every current phone.
- `armeabi-v7a`: older and Android Go phones, which run a 32-bit system.
- `x86_64`: the CI emulator and Chromebooks.

On `armeabi-v7a` the C library's `off_t` is 32 bits, so every call that takes a file offset uses its 64-bit form: the standard library's `File::set_len`, `read_at` and `write_at` call `ftruncate64`, `pread64` and `pwrite64`, and `platform/android.rs` calls `fallocate64` and `posix_fadvise64`. A test in `platform/linux.rs` (`android_offsets_are_64_bit`) fails if the Android code or the bridge calls the 32-bit form. No `armeabi-v7a` build has run on a phone or an emulator yet; CI builds it and checks the APK holds its library.

### APK size

Not measured yet: nothing is built during the design phase. The first build pull request reports the measured size of each ABI's library and of the APK, and the README quotes those figures only. The `APK and library sizes` step of `android.yml` prints them on every run. The APK carries all three ABIs, so `armeabi-v7a` adds its library's size to it; the APKs Play installs from the bundle carry one ABI each.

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
- Extracting several archives at once.
- Google Play and F-Droid.
