# Android storage probe

A measuring tool. It answers one question with numbers from real devices: what does Android's storage let an in-place extractor do, and in particular, what can an app do **without** All files access?

It is not HatchZip for Android and contains none of `hatchzip-core`. It is not released, not published and not supported. Whether and how an Android app gets built depends on what this measures ([#117](https://github.com/xevrion/hatchzip/issues/117)).

## What is here

| Path | What it is |
|---|---|
| `native/` | The probe, in Rust. A workspace of its own with one dependency (`libc`). It builds a `hatchzip-probe` command and a `libhatchzip_probe.so` with the same checks. |
| `app/` | The probe app (`dev.hatchzip.probe`): one screen, a few buttons and a log. It asks for no permission. It loads the library and runs the checks on what an app can reach. |
| `build.sh` | Builds both for `arm64-v8a`, `armeabi-v7a` and `x86_64` with the SDK's own tools. CI runs it. |
| `ci/emulator.sh` | Runs everything on the emulator that CI starts. |
| `run.sh` | Runs everything on a phone connected over USB. |

Every check prints one JSON object on one line, so results from different devices can be compared with `grep`:

```json
{"v":1,"label":"saf","suite":"fd","check":"punch_hole","ok":true,"errno":0,"ms":1.631,"offset":4194304,"len":8388608,"blocks_before":32776,"fsync_ok":true,"content_ok":true,"blocks_after":16392,"blocks_dropped":true,"freed_bytes":8388608,"size_kept":true}
```

(That line is from the Android 16 emulator in CI, not from a phone.)

`label` says who asked: the same path gives different answers to the shell user and to an app.

| Label | Who | Where |
|---|---|---|
| `adb-shell` | the shell user | `/sdcard/Download/hatchzip-probe`, through Android's FUSE layer |
| `adb-tmp` | the shell user | `/data/local/tmp`, the plain filesystem, as a baseline |
| `app-download` | the app | a folder it creates by path in `Download/` |
| `app-private` | the app | its private folder, where a journal would live |
| `app-external` | the app | its folder under `Android/data` |
| `mediastore` | the app | a descriptor from MediaStore for a file it inserted |
| `saf` | the app | a descriptor opened `"rw"` on a document picked in the system picker |
| `saf-reopen` | the app | the same document, opened again through the persisted grant |
| `app` | the app | what the Android API itself reports (suite `java`) |

## Run it on a phone

Nothing is built on your machine. `run.sh` downloads the latest build from the `android-probe` workflow (a few megabytes) with `gh`, and needs `adb`:

```sh
brew install --cask android-platform-tools   # if adb is missing
android/probe/run.sh
```

It pushes the command to `/data/local/tmp`, runs it, installs the app, creates a throwaway file `hatchzip-probe-pick.bin` in `Download/`, and then tells you which buttons to tap:

1. **Folder checks.** About a minute.
2. **Pick a throwaway file.** Choose `hatchzip-probe-pick.bin`. The file you pick is overwritten and left empty, so never pick anything you want to keep.
3. **Check grants.**

Then restart the phone, unlock it, and run it again:

```sh
android/probe/run.sh --after-reboot
```

Results are written to `android/probe/results/<model>-<android version>.jsonl` (ignored by git, since a result file names the phone it came from). `android/probe/run.sh --clean` removes everything the probe left on the phone.

By default the probe writes one 64 MB file and 2,000 small files per location and deletes them again; `--large-mb` and `--small-files` change that. It refuses to use the full sizes when the phone has too little free space.

The build comes from the latest successful `android-probe` run on any branch. `--branch NAME` takes it from that branch's latest successful run instead, for example to measure a pull request before it is merged. A downloaded build is kept in `android/probe/build/artifact-<run id>`; `--no-download` uses a build already there (the highest run id) without asking GitHub, for a machine with no network. `run.sh --help` lists every option.

### Flush speed only

```sh
android/probe/run.sh --flush
```

No taps: it runs the flush bench over `adb shell`, then starts the app, which runs it again in its `Download/` folder and its private folder. Keep the phone unlocked with the app open; it takes several minutes and writes at most about 200 MB at a time, removed again. It ends with a block of result lines to copy into the pull request or [#117](https://github.com/xevrion/hatchzip/issues/117); every line is in `android/probe/results/<model>-<android version>-flush.jsonl`. With the app already installed and no computer at hand, open it, tap **6. Flush speed**, wait for `flush_bench_done`, and use **Copy log** or **Share log**.

The command can be used on its own: `adb shell /data/local/tmp/hatchzip-probe help`.

## What it leaves alone

- The command only writes inside the folder given with `--dir`, in a `run-...` folder it creates and removes. One small `identity.marker` file stays so that a later run can be compared; `clean` removes it.
- One of the name checks can leave the app with a file in its `Download/` folder that it created and can then neither list nor delete (a name ending in a dot, on the emulators). `run.sh` removes it as the shell user right after the app steps, and reports the app's own `cleanup` as failed, which is the finding.
- A descriptor (`fd --fd N`) is only looked at unless `--write-probe` or `--destructive` is given.
- The app only overwrites a document after you picked it and confirmed.

## The checks and what each answer decides

Descriptor checks (suite `fd`), on a scratch file by path and on the picked document:

| Check | Question | What the answer decides |
|---|---|---|
| `fstat`, `fs`, `proc_link`, `mount` | Is the descriptor a regular file, and is it on FUSE or on the filesystem below? | Which flush and free-space rules apply to an archive opened through the picker. |
| `open_flags` | Was it really opened read and write? | Whether the provider honors `"rw"`. |
| `ftruncate_same` | Does truncating to the current length succeed? | Whether this harmless call works as a pre-flight test before an archive is touched. |
| `ftruncate_shrink`, `ftruncate_zero` | Does the file get shorter, and do its blocks go away? | Whether extraction can free an archive as it goes at all. This is the go or no-go answer. |
| `punch_hole` | Does `fallocate(PUNCH_HOLE \| KEEP_SIZE)` succeed, and does `st_blocks` drop? | Whether space inside a large unit can be freed, or only whole units from the end. |
| `pread`, `read_verify`, `pread_past_end` | Do positioned reads work, and does a read past the end return nothing? | Whether several reader threads can share one descriptor, and whether resuming a ZIP works. |
| `large_write`, `fsync`, `fdatasync` | Megabytes per second including the flush. | What a batch costs through each route (path, MediaStore, picker). |
| `flock`, `flock_conflict` | Does the lock exist, and does it keep a second opener out? | How a second run on the same archive is refused. |
| `proc_fd_reopen_read`, `proc_fd_reopen_write` | Can `/proc/self/fd/N` be opened again? | Whether a library that only takes file names (UnRAR) can read a picked document. |

Folder checks (suite `dir`):

| Check | Question | What the answer decides |
|---|---|---|
| `scratch_folder`, `mkdir`, `create_file` | Can the folder and files be created by plain path? | Whether output can go to an app-made folder in `Download/` with no permission. If not, output needs another design. |
| `rename`, `rename_replace`, `rename_folder`, `rename_into_folder` | Do renames work, including over an existing file? | Whether files can be written under a temporary name and moved into place, and how a journal is replaced. |
| `fsync_file`, `fsync_folder` | Do both flushes succeed, and how long do they take? | Whether a batch can be made durable before the archive is cut. |
| `hard_link`, `symlink` | Are links allowed? | Whether archives with links are refused up front or get a fallback. |
| `chmod`, `set_mtime` | Are permissions and times kept? | What is restored from an archive and what is skipped. |
| `name_case`, `name_*` | Is the folder case-insensitive, and which names does it refuse? | Which archive entries collide or must be refused before extraction starts. |
| `statvfs` | Free space as the kernel reports it. | The figure the space plan uses. |
| `folder_stat`, `marker` | `st_dev`, `st_ino` and the filesystem id. | With `compare`: whether they survive a reboot, so whether an archive can be recognized by them on resume. |
| `delete_file`, `rmdir`, `cleanup` | Can everything be removed again? | Whether a failed run can clean up after itself. |

Speed (suite `bench`): `small_files_fsync` and `small_files_no_fsync` time N small files with and without a flush per file, the case where flushing through FUSE costs most.

Flush speed (suite `flush`, command `flush-bench`, `run.sh --flush`): the same files made durable six ways, to decide how the engine flushes and writes output on Android (`DEFER_FILE_SYNC` and the writer threads, [docs/android.md](../../docs/android.md#flushes-on-fuse)). Each runs on 2,000 files of 100 bytes (`small_*`) and on 200 files of 1 MiB (`large_*`):

| Mode | What it does |
|---|---|
| `each` | Write a file, flush it, close it, then the next. What the engine does on Android now. |
| `deferred` | Write and close every file, then reopen each by name and flush it, as `DEFER_FILE_SYNC` does at the end of a batch. |
| `parallel` | As `deferred`, with the flushes spread over 4 threads (`--threads`). |
| `parallel_each` | 4 threads, each writing and flushing its share one file at a time, like the engine's worker threads. |
| `parallel_each_wide` | The same on 8 threads (`--wide`), as the engine's worker threads write a batch on a phone with 8 cores. Against `each`, whether many threads are slower than one for small files on FUSE. |
| `end` | No flush per file, one `syncfs` at the end. Not durable through FUSE; the floor for the others. |

Every mode ends with one flush of the folder. A line gives `files_per_s`, `ms`, `write_ms` (including per-file flushes in the `*each` modes) and `flush_ms`; the `summary` line has `files_per_s` for every mode on one line.

Then one file of 64 MiB (`--one-size`, 0 leaves it out) is written in 1 MiB chunks and flushed once, two ways: `one_serial`, the chunks one after another on one thread, and `one_parallel`, each chunk written at its offset (`pwrite`) by one of 4 threads (`--threads`), thread `t` taking every 4th chunk. Their lines give `mb_per_s`, `write_ms` and `flush_ms`, and the `summary` line `one_serial_mb_per_s` and `one_parallel_mb_per_s`. This decides whether the engine should split a single large file between its writer threads. It runs as the shell user (`adb-shell` in shared storage, `adb-tmp` without FUSE) and in the app (`app-download`, `app-private`).

App checks (suite `java`):

| Check | Question | What the answer decides |
|---|---|---|
| `download_mkdir`, `mediastore_insert` | Can the app make its folder in `Download/` by path, or only through MediaStore? | Where output can go. |
| `picked`, `open_rw` | Which provider served the picked document, and does `"rw"` open? | Which document providers can be supported. |
| `take_persistable`, `persisted_grants`, `grant_reopen` | Is the grant kept, also after a reboot? | Whether an interrupted extraction can be resumed after a restart without asking again. |
| `grant_limit` | How many persisted grants can one app hold? | How many volumes a split archive may have. |
| `delete_document` | Does `DocumentsContract.deleteDocument` remove the emptied file? | How a finished archive is deleted without All files access. |
| `space_download`, `space_private` | `getAllocatableBytes` next to `statvfs`. | How much more Android could free, and how much to keep free. |

Pack checks (suite `java`, `pack_*`, and suite `pack` from the shell), for [Pack on Android](../../docs/android.md#milestone-2-pack). `run.sh --pack` makes `DCIM/hatchzip-probe-pack` as the shell user, 10,000 random files of 32 KiB named `IMG_<n>.jpg` and 4 of 64 MiB named `VID_<n>.mp4`, so the app did not create them; step 7 takes a folder grant on it and refuses any other folder. Step 8 reads a folder the person picks and changes nothing.

| Check | Question | What the answer decides |
|---|---|---|
| `pack_tree` | Does the folder picker grant a folder inside `DCIM`, and does the grant persist? | Whether Pack can start from a camera folder at all. |
| `pack_list` | Time to list every file through the grant, and how many say `FLAG_SUPPORTS_DELETE`. | The wait before the Check screen, and which files can be removed. |
| `pack_path_list`, `pack_path_stat`, `pack_path_read`, `pack_path_unlink` | Does the grant open the same files to plain paths? | Descriptor-based sources (expected) or the desktop's path code. |
| `pack_open`, `pack_identity_reopen` | Time to open each file `"r"`, and are inode, size and time the same on a second open? | The cost per file of handing a batch to the engine, and the check before each removal. |
| `pack_store_copy` | Every file read through its descriptor, appended to one file in `Download/`, flushed, read back and compared. | How fast a stored pack can be on this phone (`mib_per_s_x100`). Not a ZIP; the reads and writes only. |
| `pack_create_by_path` | Which file types the app may create by path in a `DCIM` folder (0, or the errno). | Whether a restore can put files back where they were. |
| `pack_delete`, `pack_space_freed` | Time per `deleteDocument`, and how soon `statvfs` shows the space. | The cost of removing a batch, and when the next batch can be sized. |
| `pack_left_by_path`, `media_rows_before`, `after_delete` | Are the files gone, or kept as `.trashed-*`, and are MediaStore's rows gone? | Whether a removal goes to a trash, and what gallery apps show. |
| `pack_kept_reopen` | After a restart, does the grant hold and is the kept file the same file? | Resume after a reboot. |
| `pack_real_list`, `pack_real_deflate` | A real folder's size and listing time, and what deflate level 6 saves on a sample of its JPEG, HEIC and MP4 files. | Whether storing by default is right for real camera files. |

`hatchzip-probe compare BEFORE AFTER` prints, for every check in both files, whether the result and the identity fields are the same. `run.sh --after-reboot` does this for the two runs.

## What it does not measure

It does not extract anything, so it says nothing about HatchZip's speed on a phone, about crash safety or about power loss. It measures the calls an extractor depends on, one at a time, on the device in front of it. Results from one phone do not carry over to another vendor's.

## Building it yourself

```sh
ANDROID_HOME=... ANDROID_NDK_HOME=... android/probe/build.sh
```

The versions it expects (build-tools 36.0.0, platform `android-36`) are the ones on GitHub's `ubuntu-24.04` runner; `ANDROID_BUILD_TOOLS` and `ANDROID_PLATFORM` override them. The Rust part alone builds and tests on Linux and macOS with `cargo test` in `native/`; checks that need a Linux kernel report themselves as skipped on macOS.
