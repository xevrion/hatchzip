# Embedding HatchZip

This page is for programs that run the `hatchzip` command for their users: game launchers, repack installers, download managers. It covers which build to ship, how to check that an archive fits, how to run an extraction and follow its progress, what the exit statuses mean, and how to continue after a crash, including a crash of the program that started it.

HatchZip extracts an archive in place: it removes the archive's data as it goes, so the disk needs room for the output only. The archive is destroyed by a successful extraction. Ask the user before extracting in place an archive they cannot download again, or pass `--keep-archive` when there is room for both.

## Which build to ship

Each [release](https://github.com/xevrion/hatchzip/releases) has a command line build for each system, holding `hatchzip` (`hatchzip.exe` on Windows) and its licence files:

| System | File |
|---|---|
| Windows x64 | `hatchzip-x86_64-windows.zip` |
| macOS Apple silicon | `hatchzip-aarch64-macos.tar.gz` |
| macOS Intel | `hatchzip-x86_64-macos.tar.gz` |
| Linux x64 | `hatchzip-x86_64-linux.tar.gz` |
| Linux ARM64 | `hatchzip-aarch64-linux.tar.gz` |

The Linux builds are static and need no libraries. Every file has a `.sha256` next to it, and from 0.1.3 on signed build provenance, which `gh attestation verify <file> --repo xevrion/hatchzip` checks.

- **Pin a version.** Ship one release and update it on purpose. Run `hatchzip --version` once at startup if you need to tell builds apart.
- **Don't depend on the text.** What `hatchzip` prints on standard error is for people and changes between releases. Read the [progress stream](#the-progress-stream), the [JSON of `check` and `list`](../README.md#machine-readable-output-json) and the [exit status](#exit-status) instead.
- **No network.** HatchZip never opens a network connection; your program does the downloading.

### Licences

HatchZip is licensed under MIT or Apache-2.0, at your option. Ship `LICENSE-MIT` or `LICENSE-APACHE` with it.

The release builds decode RAR with the UnRAR source code, which is freeware under its own licence, `LICENSE-UNRAR`, included in every release download. It allows using the code to extract RAR archives, and forbids using it to build a RAR compatible archiver. If you ship a release build, ship `LICENSE-UNRAR` with it.

To ship nothing under the UnRAR licence, build HatchZip without the `rar` feature (`cargo build --release -p hatchzip`). That build refuses RAR archives before touching them, with exit status 1.

## Will it fit

Before a download, nothing can tell how much room an in-place extraction needs: that depends on the archive's layout (the size of its largest entry or solid block), and ZIP and 7z keep their index at the end of the file. What is known up front is that the download itself needs the archive's size free.

Once the archive is on disk, and before anything is extracted, run:

```sh
hatchzip check game.zip --json -o "<destination>"
```

The `space_plan` object answers for both ways of extracting:

| Field | Meaning |
|---|---|
| `in_place_needed_bytes` | Free space needed while the archive is removed as it is extracted |
| `archive_kept_needed_bytes` | Free space needed while the archive is kept (`--keep-archive`) |
| `archive_shared_bytes` | Bytes of the archive that a copy or a snapshot shares, which removing the archive does not free. Counted in `in_place_needed_bytes`, except where only a macOS snapshot holds them, which macOS normally deletes by itself when space runs short. `0` when the system does not tell |
| `available_bytes` | Free space on the destination's drive |
| `reserved_bytes` | Space left free on top (`--keep-free`, 2 GB by default) |
| `fits_in_place`, `fits_with_archive_kept` | Whether `available_bytes` is at least the needed amount plus `reserved_bytes` |

A mode that cannot be used is `null`: in place for an archive that cannot be extracted that way, such as a solid RAR (`in_place_refusal_reason` says why), and the other mode for an extraction that has started. The [README](../README.md#machine-readable-output-json) documents every field. `check` reads the archive but never changes it. Pass the same `-o` and `--keep-free` as the extraction will have.

When the destination is on another drive than the archive, removing the archive frees nothing there, and the two amounts are close.

## Running an extraction

```sh
hatchzip extract game.zip -o "<destination>" --yes --progress-json
```

- `--yes` is required with `--progress-json`: the stream never waits for an answer. Close or redirect standard input.
- `-o` names the output folder. Without it, files go to a folder named after the archive, next to it. The folder may hold other files, but none at the paths the archive extracts to: that is refused before anything is touched, unless `--replace`, `--skip-existing` or `--keep-both` is given.
- `--keep-archive` extracts without removing anything.
- `--keep-free <size>` changes the reserve, for example `--keep-free 500MB`.
- `--wait-for-space` makes a run whose disk fills (because something else wrote to it) wait for room and continue, instead of exiting with status 1. It sends `waiting_for_space` while it waits.
- `--sha256 <hex>` checks the download first and stops with nothing modified if it differs. A `SHA256SUMS` or `<archive>.sha256` file next to the archive is checked the same way unless `--no-checksum-file` is given.

Several archives can be given in one command; they are extracted one after another and the first one that does not complete stops the run. Each event names its archive.

Standard output then carries only the progress stream. Standard error carries the same text a person would see; log it, show it in a details view if you like, but don't parse it.

## The progress stream

Each line of standard output is one JSON object, written and flushed as it happens. Every object has:

| Field | Meaning |
|---|---|
| `schema` | `1`. The version of this stream |
| `event` | The event type, one of those below |

Within schema 1, new event types and new fields may be added. Ignore event types and fields you don't know. A field is never removed, renamed or given another meaning without a new `schema` number.

Byte counts are integers. Paths are strings, with any name that is not valid Unicode shown with U+FFFD. `archive` is the archive as it was given, or its first volume for a split set.

An extraction sends `planned`, then any `checking`, then `extracting` (at least twice: once at the start, then at most every 250 ms, and once at the end), then `done` or `error`. A run that waits for space, with `--wait-for-space` or for a macOS snapshot, sends `waiting_for_space`, and when room is free it starts again from its progress files, with another `planned` (`state: "resuming"`) and `extracting` from there; `planned` can therefore come more than once for one archive. An archive whose earlier run extracted everything but stopped before cleaning up sends only `done`: nothing is left to plan or extract.

The last line is `exit`. It is missing only when the process was killed, or after a second Ctrl+C when another line was being written and did not end within 200 ms.

#### `planned`

The space plan, once the archive is opened and before anything is changed. If in-place extraction is refused, the plan describes keeping the archive. A request to remove it still ends with an error even if that alternative fits. If the alternative also runs short, the progress stream reports `no_space` and exits with status 3. The preview includes `available_after_bytes` when the plan fits and `null` otherwise. Check `fit.in_place_refusal_reason` for the reason.

| Field | Meaning |
|---|---|
| `archive` | The archive |
| `state` | `fresh`, or `resuming` for an extraction an earlier run started |
| `format` | `zip`, `split-zip`, `7z`, `tar`, `tar.gz`, `tar.bz2`, `tar.xz`, `tar.zst`, `xz`, `zst`, `gz`, `bz2`, `rar`, `ar` (also for a `.deb`), `iso` (also for a UDF image), `rpm`, or another format a later version adds |
| `total_bytes` | Uncompressed size of everything the extraction writes, including what an earlier run already wrote |
| `remaining_bytes` | Uncompressed size still to write |
| `available_bytes` | Free space on the destination's drive |
| `reserved_bytes` | `--keep-free` |
| `needed_bytes` | Free space this run needs at its peak, in the mode it runs in |
| `in_place_needed_bytes` | Same, for extracting in place; `null` when that mode cannot be used |
| `archive_kept_needed_bytes` | Same, for keeping the archive; `null` when that mode cannot be used |
| `archive_shared_bytes` | Bytes of the archive that a copy or a snapshot shares, which removing the archive does not free. Counted in `in_place_needed_bytes`, except where only a macOS snapshot holds them, which macOS normally deletes by itself when space runs short. `0` when the system does not tell |
| `fit` | The same [fit preview](../README.md#machine-readable-output-json) as `check --json` reports in `space_plan.fit` |
| `archive_kept` | Whether the preview keeps the archive |
| `fits` | Whether `available_bytes` is at least `needed_bytes` plus `reserved_bytes`. When `false`, an `error` with `no_space` follows and this run changed nothing; a resumed run that waits for space sends `waiting_for_space` instead |

#### `checking`

The archive is read in full before anything is changed. Can take as long as reading the archive.

| Field | Meaning |
|---|---|
| `archive` | The archive |
| `what` | `sha256` (`--sha256`), `checksum_file` (a checksum file found next to the archive), `sfv` (an `.sfv` file found next to it) or `verify` (`--verify-first`) |

#### `extracting`

| Field | Meaning |
|---|---|
| `archive` | The archive |
| `activity` | Optional current operation. Only the final sample of a successful extraction has `activity: null`. On error or Ctrl+C, the last sample retains the last activity. |
| `bytes_done` | Uncompressed bytes written so far, counting earlier runs. Never more than `total_bytes` |
| `total_bytes` | As in `planned` |
| `archive_bytes_left` | Bytes of the archive still on disk. The archive's size when it is kept |
| `archive_bytes_freed` | Bytes of the archive removed so far, by this run and earlier ones. `0` when it is kept |

The current `activity` can be `preparing`, `checking_stream` (checking a compressed stream before freeing its data), `decoding_and_writing`, `flushing`, `checking_files` (checking file types and sizes), `reading_back`, `saving_progress`, `rolling_back` (removing uncommitted files after the disk fills up), `freeing_space`, `making_links`, `setting_folders` (times and permissions) or `finishing`. Decoding and writing can overlap. Samples continue while the byte counts stand still. Short operations can fall between samples. Ignore unknown values and accept older builds that omit the field. Wait for `done` or `error` even if all bytes have been decoded.

`bytes_done` counts data as it is decoded, and the archive is freed in batches behind it, so `archive_bytes_freed` moves in steps. A run that resumes mid-file may count some bytes again; `bytes_done` is for a progress bar, not for accounting.

#### `waiting_for_space`

With `--wait-for-space`, the disk filled and the run waits for room. Without it, this is sent only on macOS, when a run that found the archive's data held by a snapshot alone runs short: it then waits up to 60 seconds for macOS to give that space back. Sent once per wait. An `extracting` follows when it resumes, or an `error` when it gives up or is paused.

| Field | Meaning |
|---|---|
| `archive` | The archive |
| `more_bytes` | How much more free space is needed, or `null` when unknown |
| `timeout_seconds` | How long it waits before giving up |

#### `warning`

The extraction completed, with something the user should know, such as folder times that could not be set.

| Field | Meaning |
|---|---|
| `archive` | The archive |
| `message` | One line of English text |

#### `done`

The archive was extracted.

| Field | Meaning |
|---|---|
| `archive` | The archive |
| `output` | The output folder, as an absolute path |
| `archive_kept` | Whether the archive is still there. When `false` it is gone, with its progress files |
| `damaged_entries` | Entries that `--skip-damaged` went past, saved as `NAME.damaged` and listed in `hatchzip-damaged-entries.txt` in the output folder. `0` without that option |

#### `error`

The archive did not complete.

| Field | Meaning |
|---|---|
| `archive` | The archive, or `null` for an error before any archive was opened, such as options that cannot be combined |
| `exit_code` | The exit status this ends with, see [Exit status](#exit-status) |
| `kind` | The name of that status |
| `message` | The error as printed on standard error, in English, or `null`. For people and logs: don't match on it |
| `progress_saved` | Whether progress files hold a started extraction. When `true`, running the same command continues it |

#### `exit`

The last line.

| Field | Meaning |
|---|---|
| `exit_code` | The process's exit status |
| `kind` | The name of that status |

### Example

A ZIP of 20,006 bytes of files (a 20,000-byte random file and a 6-byte text file), extracted in place on macOS with HatchZip 0.2.0 built from source. The output folder, which is given as an absolute path, is shortened here:

```json
{"schema":1,"event":"planned","archive":"game.zip","state":"fresh","format":"zip","total_bytes":20006,"remaining_bytes":20006,"available_bytes":579302068224,"reserved_bytes":2000000000,"needed_bytes":29961,"in_place_needed_bytes":29961,"archive_kept_needed_bytes":35081,"archive_kept":false,"fits":true}
{"schema":1,"event":"extracting","archive":"game.zip","activity":"preparing","bytes_done":0,"total_bytes":20006,"archive_bytes_left":20478,"archive_bytes_freed":0}
{"schema":1,"event":"extracting","archive":"game.zip","activity":null,"bytes_done":20006,"total_bytes":20006,"archive_bytes_left":0,"archive_bytes_freed":20478}
{"schema":1,"event":"done","archive":"game.zip","output":"/Users/me/demo/game","archive_kept":false,"damaged_entries":0}
{"schema":1,"event":"exit","exit_code":0,"kind":"success"}
```

## Exit status

The exit status is the answer; the stream's `exit` repeats it.

| Code | `kind` | Meaning | What to do |
|---|---|---|---|
| 0 | `success` | Extracted | |
| 1 | `failure` | Anything else, including a disk that filled during the run | If `progress_saved`, run the same command again once the cause is fixed |
| 2 | | Invalid command line. Printed by the argument parser before the stream starts, so there is no `exit` line | Fix the command |
| 3 | `no_space` | Not enough free space. Nothing was changed by this run | Free `needed_bytes + reserved_bytes - available_bytes`, then run again |
| 4 | `damaged` | The archive is damaged, or its checksum does not match. Nothing was deleted | Download it again |
| 5 | `password` | Password protected, and no correct password was given | Pass one with `--password-stdin` or `HATCHZIP_PASSWORD` |
| 6 | `skipped_damaged` | Completed, but `--skip-damaged` went past damaged entries | |
| 130 | `paused` | Stopped by the user (Ctrl+C, see below), progress saved | Run the same command to continue |

With several archives, the status is that of the first one that did not complete.

## Stopping, crashes and resuming

HatchZip writes every file under a temporary name, flushes it to the disk, renames it, flushes again, and records it in its progress files before it removes the archive data it came from. At every step, a crash, a power cut or a killed process leaves a state the next run continues from; the test suite kills the process at each of those steps and compares every file afterwards. There is no step, the final renames included, where stopping it loses data.

- **To pause**, send it what Ctrl+C sends: `SIGINT` on Linux and macOS, or on Windows `CTRL_BREAK_EVENT` with `GenerateConsoleCtrlEvent` to a process started with `CREATE_NEW_PROCESS_GROUP` in a console it shares with you. It finishes the files it is writing, saves, sends `error` with `paused` and exits with 130. A second signal exits at once, which is also safe; it still writes the `exit` line with `paused`, though no `error` line.
- **To stop at once**, kill it (`SIGKILL`, `TerminateProcess`, `Process.Kill`). The files being written when it stopped are written again by the next run.
- **To continue**, after any of these or after your own program crashed, run the same command again. `planned` then has `state: "resuming"`. `hatchzip check <archive> --json` shows the same without changing anything.
- **To give up**, run `hatchzip restore <archive>`: what is left becomes a normal archive of the entries not yet extracted, which other programs open. The extracted files stay.

What not to do while an extraction is unfinished:

- Don't delete or move the progress files next to the archive: `<archive>.hatchzip`, `<archive>.hatchzip-tail` and `<archive>.hatchzip-folders`. They hold the archive's index, which is no longer in the archive. Don't delete the archive either: what is left of it is the only copy of the entries not yet extracted.
- Don't write into the output folder, or run a second extraction of the same archive.
- Resume as the same user on the same computer. Each extraction notes its output folder in the user's profile, and progress files without that note are refused, since anyone who supplies an archive could also supply progress files. The notes are kept in:

| System | Folder |
|---|---|
| Windows | `%LOCALAPPDATA%\HatchZip` |
| macOS | `~/Library/Application Support/HatchZip` |
| Linux | `$XDG_STATE_HOME/hatchzip`, or `~/.local/state/hatchzip` |

A resume needs the same archive path, so keep the archive where the extraction started until it is done. The output folder is read from the progress files, so `-o` can be left out on a resume.

## Examples

Both run one extraction, show its progress, and return the exit status. They read standard output line by line and ignore what they don't know.

### Python

```python
import json
import subprocess

def extract(hatchzip, archive, output):
    proc = subprocess.Popen(
        [hatchzip, "extract", archive, "-o", output, "--yes", "--progress-json"],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        text=True,
        encoding="utf-8",
    )
    for line in proc.stdout:
        event = json.loads(line)
        if event.get("schema") != 1:
            continue
        kind = event["event"]
        if kind == "planned" and not event["fits"]:
            short = event["needed_bytes"] + event["reserved_bytes"] - event["available_bytes"]
            print(f"needs {short} more bytes free")
        elif kind == "extracting" and event["total_bytes"]:
            print(f"{100 * event['bytes_done'] // event['total_bytes']}%")
        elif kind == "error":
            print(f"{event['kind']}: {event['message']}, resumable: {event['progress_saved']}")
    return proc.wait()
```

HatchZip inherits the launcher's standard error. To save diagnostics, pass an open log file as `stderr`. If a pipe is needed, read it while processing standard output so HatchZip can keep writing to both streams.

### C#

```csharp
using System.Diagnostics;
using System.Text.Json;

static int Extract(string hatchzip, string archive, string output)
{
    var start = new ProcessStartInfo(hatchzip)
    {
        RedirectStandardOutput = true,
        RedirectStandardError = true,
        RedirectStandardInput = true,
        UseShellExecute = false,
        CreateNoWindow = true,
        StandardOutputEncoding = System.Text.Encoding.UTF8,
    };
    foreach (var arg in new[] { "extract", archive, "-o", output, "--yes", "--progress-json" })
        start.ArgumentList.Add(arg);

    using var proc = Process.Start(start)!;
    proc.StandardInput.Close();
    proc.ErrorDataReceived += (_, e) => { if (e.Data != null) Log(e.Data); };
    proc.BeginErrorReadLine();

    string? line;
    while ((line = proc.StandardOutput.ReadLine()) != null)
    {
        using var doc = JsonDocument.Parse(line);
        var ev = doc.RootElement;
        if (ev.GetProperty("schema").GetInt32() != 1) continue;
        switch (ev.GetProperty("event").GetString())
        {
            case "extracting":
                long done = ev.GetProperty("bytes_done").GetInt64();
                long total = ev.GetProperty("total_bytes").GetInt64();
                if (total > 0) ReportProgress(done * 100 / total);
                break;
            case "error":
                Log($"{ev.GetProperty("kind").GetString()}: {ev.GetProperty("message")}");
                break;
        }
    }
    proc.WaitForExit();
    return proc.ExitCode;
}
```

`Log` and `ReportProgress` stand for your own code. To cancel, `proc.Kill()` is safe; run the same command later to continue.
