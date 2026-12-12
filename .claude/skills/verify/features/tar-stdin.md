# Extract a tar from standard input

`hatchzip extract -` reads a tar, `.tar.gz`, `.tar.bz2`, `.tar.xz` or `.tar.zst` from a pipe and writes each entry as it arrives, so the archive is never on disk. A pipe cannot be resumed: a rerun reads the stream again, keeps every file already in the output folder and adds only what is missing. A ZIP or 7z, whose index is at the end, is refused with nothing written.

## Sub-features

- `stdin-formats` extracts every tar format from `cat FILE | hatchzip extract -`, byte for byte.
- `stdin-kill-rerun` kills a run while a `.hatchzip-pipe` part file exists; the same command then finishes without touching any file that was there, including one the person put there first.
- `stdin-zip-refused` refuses a ZIP on standard input, says to save it to a file, and writes nothing.
- `stdin-oversized-header` refuses a GNU long-name, long-link, pax or global pax record over 1 MiB before reading its data, with a small peak memory.

## How to get to it (user POV)

- Run `curl -L URL | hatchzip extract - -o <dir>`, or `cat <archive> | hatchzip extract - -o <dir>`.
- Run it again after it stopped.

## Driving it with hatchzip-ctl

Preconditions:

- `hatchzip-ctl doctor` reports `"ok": true`. No external tool is needed: Python's `tarfile` writes every format (`w:zst` needs Python 3.14 or newer; on an older one the `.tar.zst` step is skipped and noted) and `zip` or Python's `zipfile` the ZIP.

- **Generate.** Run `hatchzip-ctl drive tar-stdin`.
- **Every format.** `sh -c 'cat "$1" | "$2" extract - -o "$3" --keep-free 1MB'` for `.tar.gz`, `.tar`, `.tar.bz2`, `.tar.xz`, `.tar.zst`. Exit 0, the archive file's sha256 unchanged, every output file equal to its source (`filecmp`), no `.hatchzip-pipe` left.
- **Kill mid-file.** A file of the person's is planted at `src/main.rs`. The `.tar.gz` is fed 16 KiB every 30 ms and the process is SIGKILLed as soon as `data/random1.bin` is whole and a `.hatchzip-pipe` part file exists. Exit -9; the whole files equal their sources; the planted file is unchanged. `partial-output-manifest.txt` records the part file and its size, and the inode, mtime_ns, size and sha256 of every whole file.
- **Rerun.** The same pipeline again. Exit 0; every file recorded after the kill has the same inode, mtime_ns, size and sha256; stdout lists the kept files, `src/main.rs` among them; no part file is left; every file equals its source except the planted one.
- **ZIP refused.** `cat sample.zip | hatchzip extract -` exits 1, stderr says "ZIP archive" and "Save it to a file first", and the output folder does not exist.
- **Oversized header record.** For each of a GNU long-name, a long-link, a pax and a global pax record claiming 1 GiB, followed by a file `f.txt`, generated in 1 MiB pieces and never on disk: exit 1, stderr says "exceed 1 MiB", the process's peak RSS (from `wait4`) is under 64 MiB, it read fewer than 64 KiB from the pipe, and no `f.txt` or part file exists. The bytes read are what was written into the pipe less what was still in it when the process ended, counted from the driver's own copy of the read end, since up to a pipe buffer of written bytes can sit unread. Each run's RSS and bytes read are in `result.json` as `peak_rss_bytes` and `consumed_bytes`.

## Gotchas

- The kill is timed on a slow feed, not a crash knob: there is no journal to crash after. If the machine is so loaded that the part file is never seen before the feed ends, the kill check fails; rerun the drive rather than loosen it.
- `--keep-free 1MB` keeps the per-file space check from refusing on a nearly full scratch disk; without a space plan, a refusal comes at the first file that does not fit, with status 3.
- The kept list on stdout is cut at ten names; this tree keeps two, so both are listed.
