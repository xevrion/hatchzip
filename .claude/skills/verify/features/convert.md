# Convert an archive into a ZIP

`hatchzip convert` extracts an archive in place into a work folder next to the ZIP, then packs that folder with each file removed once it is in the ZIP. The archive is destroyed, and the ZIP is the only copy afterwards.

## Sub-features

- `convert-check` prints the plan and changes nothing.
- `convert-formats` turns a ZIP, a 7z in solid blocks, a `.tar.gz` and a RAR 5 volume set into a ZIP that independent readers accept, holding every file byte for byte.
- `convert-gap` resumes after a kill between the halves, once the extraction removed the archive and its journal and before the convert journal says packing.
- `convert-pack-kill` resumes after a kill inside the pack.
- `convert-restore` stops a conversion killed inside the pack for good and gives every file back in a folder named after the archive.

## How to get to it (user POV)

- Run `hatchzip convert <archive> -o <zip> --check`.
- Run `hatchzip convert <archive> -o <zip> -y` (needs `-y` outside a terminal), and the same command again after a stop.
- Run `hatchzip convert <archive> -o <zip> --restore` to stop for good.

## Driving it with hatchzip-ctl

Preconditions:

- `hatchzip-ctl doctor` reports `"ok": true`.
- `7zz`, `7z` or `7za` on PATH for the 7z archive; without it the drive is blocked.
- RAR only with a binary built by `hatchzip-ctl launch --features rar`; otherwise the RAR part is skipped and named in the notes.
- The run directory is on a local filesystem pack takes files from (not FAT, exFAT, network or cloud-synced). The default temp directory on macOS and Linux qualifies.

- **Generate.** Run `hatchzip-ctl drive convert`. The helper writes the 16-file tree, then `sample.zip` (Info-ZIP), `sample.7z` (`7zz -ms=1m`), `sample.tar.gz` (Python tarfile) and, with RAR support, a stored RAR 5 set of 1 MB volumes, each in a folder of its own.
- **Check.** `hatchzip convert <archive> -o converted.zip --check --keep-free 1MB` exits 0 and every archive file keeps its sha256; no ZIP appears.
- **Kill in the gap (7z).** `HATCHZIP_CRASH_AT=convert-before-packing hatchzip convert ... -y --keep-free 1MB` exits nonzero; the convert journal is saved as evidence with the work folder's manifest.
- **Kill in the pack (.tar.gz).** The same with `HATCHZIP_CRASH_AT=pack-after-journal`.
- **Convert.** `hatchzip convert <archive> -o converted.zip -y --keep-free 1MB` exits 0; every archive file is gone and nothing but `converted.zip` is left in the folder.
- **Prove the ZIP.** `unzip -t` (when installed) and Python's `zipfile` (`testzip`, then `extractall`) read it; every file equals the generating tree byte for byte.
- **Restore.** A `.tar.gz` killed at `pack-after-journal`, then `hatchzip convert ... --restore`: only the folder `sample` is left, and it holds every generating file byte for byte.

## Gotchas

- The archive is destroyed. The helper only ever converts archives it generated.
- `--keep-free` defaults to 2GB, which refuses a small scratch disk with exit 3.
- A ZIP named `sample.zip` would be converted into its own name; the helper always passes `-o converted.zip`.
- The crash matrix (every convert step, kills inside both halves, restores in each phase, every refusal) is `cargo test -p hatchzip -j2 --test convert`; this drive kills only at two points.
