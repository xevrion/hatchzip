# Pull-the-plug test

These scripts check, on a real machine, the promise HatchZip makes about crashes: an in-place extraction can be cut off at any moment, by a killed process, a power cut or a pulled USB cable, and running the same command again finishes it without losing or damaging a single file.

1. `make-fixture` generates a large test archive from random data and, before packing it, writes a manifest of every file: path, size and SHA-256.
2. `run` copies the archive, starts `hatchzip extract <archive> -o <out> --yes`, kills it after a random delay, runs the same command again, and repeats until the extraction completes. For a power cut or a USB pull, it starts the extraction and lets you cut it by hand.
3. At the end, every extracted file is checked against the manifest, and the archive and every HatchZip progress file must be gone.

Nothing is downloaded. The archives hold only data the scripts generate, so anyone can make the same files again from the same settings.

The test suite in `crates/cli/tests` already kills debug builds at exact points with `HATCHZIP_CRASH_AT`. These scripts test the release build you installed, on your own disk, with cuts at points nobody chose.

## Requirements

| | macOS | Linux | Windows |
|---|---|---|---|
| Shell | bash 3.2 or later (built in) | bash | Windows PowerShell 5.1 or PowerShell 7 |
| Scripts | `make-fixture.sh`, `run.sh` | `make-fixture.sh`, `run.sh` | `make-fixture.ps1`, `run.ps1` |
| ZIP | built in | `zip` or `python3` | built in |
| 7z (optional) | `7zz` or `7z` (`brew install sevenzip`) | `7z` or `7za` (p7zip) | 7-Zip |
| tar.zst (optional) | `zstd` | `zstd` | `tar.exe` (built in) and `zstd.exe` |

`openssl` is needed on macOS and Linux, where it is always installed. HatchZip itself: `hatchzip` on PATH, or pass its path with `--hatchzip` (`-HatchZip`).

Free space: making a fixture needs its size once for the files and once more for each archive format. A run needs the archive size twice, for the copy and its extraction.

## Quick start

macOS and Linux:

```sh
cd scripts/pull-the-plug
./make-fixture.sh --size-mb 4000 ~/plug-fixture
./run.sh --fixture ~/plug-fixture --kills 20
```

Windows (PowerShell):

```powershell
cd scripts\pull-the-plug
powershell -ExecutionPolicy Bypass -File .\make-fixture.ps1 -SizeMB 4000 D:\plug-fixture
powershell -ExecutionPolicy Bypass -File .\run.ps1 -Fixture D:\plug-fixture -Kills 20
```

## Making the fixture

`make-fixture.sh [options] DIR` (or `make-fixture.ps1 -Option value DIR`) creates DIR, which must not exist or be empty, and writes:

- `manifest.tsv`: one line per file, `path<TAB>size<TAB>sha256`, sorted, written before anything is packed
- `fixture.zip`, and with `--formats` also `fixture.7z`, `fixture.tar` and `fixture.tar.zst`
- `fixture.info`: the settings and the manifest's own SHA-256

| Option (sh / ps1) | Default | Meaning |
|---|---|---|
| `--size-mb` / `-SizeMB` | 2000 | Total size of the files, in MB of 1,000,000 bytes. 2,000 to 20,000 is a good range for a real test |
| `--seed` / `-Seed` | `hatchzip` | Seed for every file's size and contents |
| `--big` / `-Big` | 3 | Number of large files. They share what the small files leave, at least 60% of the total |
| `--max-files` / `-MaxFiles` | 20000 | Most small files. They take up to 40% of the total: most under 16 KB, some up to 1 MB, a few up to 16 MB. A 480 MB fixture has 764 files in all |
| `--formats` / `-Formats` | `zip` | `zip`, `7z`, `tar`, `tar.zst`, or `all` for every format whose tool is installed |
| `--keep-source` / `-KeepSource` | off | Keep the unpacked files in `DIR/src` |

The files are AES-256-CTR keystream with a key taken from the seed, so they are the same, byte for byte, on every machine and in both scripts; the manifest's SHA-256 in `fixture.info` shows it. A third of the small files are text that compresses to about half, so ZIP has both deflated and stored entries; the large `.bin` files are stored. 7z archives use solid blocks of 64 MB, and the `.tar.zst` is written as one zstd frame per 32 MB of tar, since HatchZip frees a `.tar.zst` in place only when it has more than one frame. The archive files themselves can differ between machines, because each packing tool writes its own headers; what is inside them does not.

## Cut 1: killing the process

```sh
./run.sh --fixture DIR [options]
```

This is the automatic mode. The kill is `kill -9` on macOS and Linux and `Process.Kill` (TerminateProcess, as Task Manager's "End task" does) on Windows, so HatchZip gets no chance to clean up.

| Option (sh / ps1) | Default | Meaning |
|---|---|---|
| `--format` / `-Format` | `zip` | Which of the fixture's archives to extract |
| `--kills` / `-Kills` | 10 | How many times to kill it before letting it finish |
| `--min-delay`, `--max-delay` / `-MinDelay`, `-MaxDelay` | 0.5 s, from the size | Each kill comes after a random delay in this range, in seconds. The default maximum spreads the kills over the whole extraction |
| `--batch-mb` / `-BatchMB` | off | Leaves HatchZip only this many MB of free space beyond what `hatchzip check` says it requires, by passing the rest of the free space as `--keep-free`. It then works in many small batches, each one committed before the next, so more kills land between commits. 50 to 200 is a good range: with less, other programs changing the free space can make a resume refuse to start |
| `--keep-free` / `-KeepFree` | HatchZip's | Passed to `hatchzip extract --keep-free` |
| `--work` / `-Work` | `DIR/run` | Folder for the copy of the archive and the output |
| `--seed` / `-Seed` | random | Seed for the delays, to repeat a run |
| `--keep-work` / `-KeepWork` | off | Keep the work folder after a PASS |

Each kill is reported with what it found: `archive down to 325.6 MB on disk` when the run had committed batches and freed part of the archive before the kill, `nothing freed yet in this run` when it was cut during startup or inside its first batch. A batch that was not committed is extracted again on the next run, so kills that come too early in a run only repeat work. On a fast disk, a fixture under 1,000 MB is often extracted before most of the kills; the summary then says how many landed. Use a larger fixture, a lower `--max-delay` or `--batch-mb` to get more of them.

## Cut 2: power off

1. Put the fixture and the work folder on the disk you want to test. Not under `/tmp`, which macOS and many Linux systems empty at boot.
2. Start the run:

   ```sh
   ./run.sh --manual --fixture DIR --work /path/to/plug-run
   ```

   ```powershell
   .\run.ps1 -Manual -Fixture D:\plug-fixture -Work D:\plug-run
   ```

3. Wait until the progress shows a few batches done, then cut the power: hold the power button until the machine is off, or pull the power cord of a desktop (a laptop keeps running on its battery). A virtual machine can be powered off from its host.
4. Start the machine again and run:

   ```sh
   ./run.sh --verify-after-cut --work /path/to/plug-run
   ```

   ```powershell
   .\run.ps1 -VerifyAfterCut -Work D:\plug-run
   ```

   It runs the same extraction command again, which resumes, and then verifies.

To cut the same run more than once, run `--manual` again with the same `--work` instead of `--verify-after-cut`: it continues the extraction and waits for the next cut.

## Cut 3: pulling a USB cable

1. Put the fixture and the work folder on an external drive.
2. Start `--manual` as above, with `--work` on that drive.
3. While it runs, pull the drive's cable. HatchZip stops with a read or write error; if it hangs instead, end it with Ctrl+C, `kill -9` or Task Manager.
4. Plug the drive back in. It must come back at the same path (the same `/Volumes/` name on macOS, mount point on Linux, or drive letter on Windows), because the progress journal records the paths. Then run `--verify-after-cut` as above.

The same manual mode also takes a process kill by hand, from Activity Monitor, `top` or Task Manager, at a moment you pick.

## What PASS means

```
  run 1: killed after 1.20 s, nothing freed yet in this run
  run 2: killed after 1.62 s, nothing freed yet in this run
  run 3: killed after 2.35 s, archive down to 325.6 MB on disk
  run 4: killed after 0.83 s, nothing freed yet in this run
  run 5: killed after 1.13 s, archive down to 286.6 MB on disk
  run 6: finished before its kill at 0.67 s, exit 0
  Only 5 of 10 kills landed; a larger fixture or a lower --max-delay gives more.

pull-the-plug result: PASS
  hatchzip        /opt/homebrew/bin/hatchzip (hatchzip 0.1.12)
  archive         zip, from /path/to/plug-fixture
  cuts            5 kill -9, 6 runs, 5 resumes
                  2 of the kills came after that run had freed part of the archive
  time            9 s in total, 8 s of it extracting
  files           764 of 764 match the manifest (path, size, SHA-256), 478.1 MB
  archive         gone, as an in-place extraction leaves it
  progress files  none left (no *.hatchzip* anywhere in the work folder)
  resume record   removed from the profile folder
```

That is a 480 MB fixture on an Apple Silicon Mac's internal SSD, with `--batch-mb 60 --kills 10 --min-delay 0.3 --max-delay 2.5`.

Every check passed:

- **files**: every path in the manifest exists in the output with the same size and SHA-256, and there is no file the manifest does not list
- **archive**: the archive is gone, as an in-place extraction leaves it
- **progress files**: nothing named `*.hatchzip*` is left (the journal, the saved tail, the saved folders, part files, a `.hatchzip-replaced` folder)
- **resume record**: the record HatchZip keeps in your profile folder to recognize its own journals is removed

The exit status is 0 for PASS, 1 for FAIL, and 2 when the test could not run (a missing tool, too little space, a work folder the script did not make).

## What a failure looks like, and how to report it

```
pull-the-plug result: FAIL
  ...
  files           FAIL: 762 of 764 match; 765 files in the output
  missing         FAIL: 1 file(s):
                    small/000/f00000.dat
  wrong content   FAIL: 1 file(s):
                    big/blob-1.bin: expected 95203409 bytes dbc6c040..., got 95203409 bytes ed18f58f...
  extra files     FAIL: 2 file(s) not in the manifest:
                    small/stray.txt
                    x.hatchzip-part
```

That output came from an extraction whose files were changed by hand afterwards, to show each kind of failure.

The work folder is kept as it was, for a look at what happened. HatchZip stopping on its own with an error, without being killed, is a failure too, and the summary shows the end of its log. A space refusal caused by a `--batch-mb` that is too small is reported as such, with exit status 2, and is not a failure.

- **A file is missing or its content is wrong**: report it privately, as a [security advisory](https://github.com/xevrion/hatchzip/security/advisories/new), not in a public issue, since it means the crash safety failed.
- **Anything else** (a progress file left behind, a resume that refuses or fails, an archive that is not deleted): open an [issue](https://github.com/xevrion/hatchzip/issues).

Attach the summary, `log`, `manifest.tsv` and `actual.tsv` from the work folder, `fixture.info`, and say which system, which file system, which kind of drive (internal, USB stick, USB hard drive, network share) and which cut. For a power cut or a USB pull, also the drive's model: some cheap drives report writes as safely stored while they are still in a volatile cache, and lose them when the power goes, whatever a program does.

## Safety

- Use a separate drive, or at least a folder made only for this test. Never point the scripts at real data.
- `make-fixture` writes only into a new or empty folder it creates. `run` copies the archive into its work folder and extracts it there; it deletes a work folder only when that folder holds its marker file `.pull-the-plug-run`, and refuses any other folder.
- The only thing written outside those folders is HatchZip's own record of the extraction, in `~/Library/Application Support/HatchZip`, `~/.local/state/hatchzip` or `%LOCALAPPDATA%\HatchZip`, which every extraction writes and removes when it completes.
- The fixture's archives are never extracted themselves: each run works on a copy, so one fixture serves many runs. Delete the fixture folder when you are done.
- Cutting the power to a machine can lose unsaved work in other programs. Save and close everything first.
