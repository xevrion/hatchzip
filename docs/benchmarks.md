# Benchmarks

Wall time and peak disk use of HatchZip against the tools macOS ships or Homebrew installs, extracting the same archives on one Mac. The point of HatchZip is the disk: how much free space an extraction needs while it runs. Time is reported next to it so the cost is visible.

For warm-cache runs on macOS or Linux, see the [local fixture benchmark](#local-fixture-benchmark) below. It includes tiny files, highly compressible text, simulated photos and incompressible data.

For a quick comparison of two HatchZip builds, including on Windows, use
the [ZIP command benchmark](../bench/zip-bench/README.md). It generates
small ZIPs locally and times `check` and `extract` with a warm cache.
The cold-cache measurements use the separate macOS procedure.

## Reproduce

The scripts are in [`bench/`](../bench/bench.py). They need Python 3 (standard library only), `hdiutil`, and the tools being compared: `zip`, `unzip`, `bsdtar`, `gzip` (all part of macOS), and `7zz`, `xz`, `zstd`, `pzstd` (`brew install sevenzip xz zstd`). All data is generated locally; nothing is downloaded.

```sh
cargo build --release -p hatchzip
W=/some/scratch/dir                                  # about 25 GB free while it runs
python3 bench/bench.py gen    $W                     # 2.3 GB tree and a 1 GiB disk image, about 12 s
python3 bench/bench.py pack   $W                     # 7 archives, about 8 minutes
python3 bench/bench.py run    $W target/release/hatchzip   # 3 cold runs of everything, about an hour
python3 bench/bench.py report $W                     # the tables below
rm -rf $W
```

`ONLY=tree.zip,tree.7z` limits `pack` and `run` to some archives, `TOOLS="hatchzip,unzip"` to some tools, and `RUNS=5` changes the count. A run waits until the 1-minute load average is at most `LOAD_LIMIT`, by default half the cores (see [Machine](#machine) for the limit these results were taken with). `TIGHT_SLACK` is explained under [Tight disk](#tight-disk). `SCALE=0.2` makes `gen` write a fifth of the data (2,800 small files, 30 photos, 3 videos of 51 MiB, a 128 MiB VM disk and a 205 MiB image, about 460 MB in the tree), for quicker comparisons; times measured at one scale are not comparable with another's. The raw results behind this page are in [`bench/results/2026-12-13-apple-m6.jsonl`](../bench/results/2026-12-13-apple-m6.jsonl), and those of the `tree.zip` table, measured again on 15 December, in [`bench/results/2026-12-15-apple-m6-zip.jsonl`](../bench/results/2026-12-15-apple-m6-zip.jsonl); `python3 bench/bench.py report $W <file>` prints the tables from them.

### How a run is measured

1. The archive is copied into an empty 10 GB APFS disk image (`hdiutil create -type SPARSE -fs APFS`, attached with `-nobrowse`, Spotlight kept out with `.metadata_never_index`).
2. The image is detached and attached again, so none of the archive is in the page cache: every run starts cold. `purge` was not used, since it needs root.
3. The command runs inside the image. A thread reads the volume's free space with `statvfs`, as `df` does, every 100 ms, and keeps the lowest value.
4. After the command, `sync` runs and is timed separately, since the other tools return before their writes reach the disk and HatchZip flushes as it goes.
5. The output is checked: every file's path, size and SHA-256, and every folder, must match the source tree, so a misplaced, missing, extra or changed file fails the run; the archive must be removed or kept as the mode says. The CPU time of the command and everything it starts (user plus system) is recorded beside the wall time.

The results on this page were taken before step 5's path and hash comparison and the CPU time were added, except the `tree.zip` table: the others' output check compared only the number of files and the total size, and they have no CPU time.

Each tool runs once per round, in turn, three rounds, so drift in the machine's load hits all of them alike.

Columns:

- **Wall time**: median of 3 runs, with the fastest and slowest in brackets.
- **Peak extra disk**: free space at the start minus the lowest free space seen during the run, median and range. The archive is already on the disk at the start and is not counted here.
- **Peak disk with archive**: the archive's size plus the median peak extra: the most disk the archive and its files took at once. This is what has to be free before the archive is downloaded.
- **Net after**: free space at the start minus free space at the end. For a run that removes its archive, the output minus the archive.

## Machine

| | |
|---|---|
| Computer | MacBook Pro, Mac18,1 |
| Chip | Apple M6, 12 cores (2 Super, 4 Performance, 6 Efficiency) |
| Memory | 32 GB |
| Disk | APPLE SSD AP1024Z, 1 TB, internal, APFS; runs in an APFS disk image on it |
| System | macOS 27.0 (26A8425) |
| HatchZip | release build of commit `b72140fd` (reports 0.1.14); the `tree.zip` table, commit `99fdae2d` with the batch read-ahead of [How it works](how-it-works.md#one-batch) added (reports 0.2.0) |
| Other tools | UnZip 6.00 (Apple), bsdtar 3.5.3 (libarchive 3.7.4), 7-Zip 26.06, XZ Utils 5.8.4, zstd and pzstd 1.6.0, Apple gzip 487.0.1 |

Other builds were running on the machine at the same time. These results were taken with the script's load limit at 24, which on 12 cores never held a run back: the 1-minute load average at the start of each run was between 8.5 and 23.3, median 12.0. The limit now defaults to half the cores (`LOAD_LIMIT`), and CPU time is recorded, for later runs. The `tree.zip` table was measured again with `LOAD_LIMIT=12`, other builds still running: the load at the start of each run was between 9.5 and 11.9, median 10.6. The disk figures repeat to within a few MB; the times vary by up to nearly 3 times between runs of the same command, so compare medians and read the ranges.

## Test data

A tree of 14,154 files, 2,313,791,755 bytes (2.3 GB):

- 14,000 text and source-like files of 64 B to 256 KiB, sizes spread evenly on a log scale, in 1,000 folders;
- 150 "photos" of 1 to 4 MiB and 3 "videos" of 256 MiB, all random bytes, like media that is already compressed;
- a 640 MiB VM-disk-like file: 1 MiB blocks, 55% zeros, 25% text, 20% random, written out in full (no holes).

The single stream is a 1 GiB disk image made the same way, compressed with `xz -T0 -6`. The text is generated from a fixed seed; the random parts are not, so sizes repeat between machines but the bytes do not.

| Archive | Made with | Size |
|---|---|---|
| `tree.zip` | `zip -r -X` (Info-ZIP 3.0, deflate level 6) | 1,574 MB |
| `tree.7z` | `7zz a -m0=lzma2 -mx5 -mmt=on`: one solid block of 2.3 GB with 17 restart points | 1,401 MB |
| `tree.tar.zst` | `bsdtar -cf - \| zstd -T0 -3`: one zstd frame | 1,547 MB |
| `tree-pzstd.tar.zst` | `bsdtar -cf - \| pzstd -p 12 -3`: independent frames | 1,548 MB |
| `tree.tar.xz` | `bsdtar -cf - \| xz -T0 -6`: independent blocks | 1,474 MB |
| `tree.tar.gz` | `bsdtar -cf - \| gzip -6` | 1,566 MB |
| `disk.img.xz` | `xz -T0 -6` | 288 MB |

## Results

`hatchzip` is `hatchzip extract -y ARCHIVE -o out`, which removes the archive; `--keep-archive` keeps it. The other tools always keep the archive; `xz -d` removes it, but only once the output is complete. The volume had 8.9 to 9.1 GB free at the start of each tree run, much more than any run needed.

### tree.zip (1,574 MB)

| Tool | Archive | Wall time | CPU time | Then `sync` | Peak extra disk | Peak disk with archive | Net after | Runs OK |
|---|---|---|---|---|---|---|---|---|
| hatchzip | removed | 13.3 s (8.8 to 16.1) | 8.5 s | 0.1 s | 1,900 MB (1,888 to 1,907) | 3,475 MB | 809 MB | 3/3 |
| hatchzip (tight disk) | removed | 84.2 s (69.8 to 88.7) | 9.9 s | 0.1 s | 791 MB (786 to 792) | 2,366 MB | 790 MB | 3/3 |
| hatchzip --keep-archive | kept | 12.0 s (9.8 to 17.8) | 6.9 s | 0.1 s | 2,375 MB (2,365 to 2,393) | 3,949 MB | 2,373 MB | 3/3 |
| unzip | kept | 18.0 s (15.2 to 20.7) | 13.6 s | 0.5 s | 2,382 MB (2,380 to 2,406) | 3,956 MB | 2,381 MB | 3/3 |
| bsdtar | kept | 7.3 s (6.6 to 17.7) | 4.8 s | 0.2 s | 2,365 MB (2,358 to 2,369) | 3,939 MB | 2,364 MB | 3/3 |
| 7zz | kept | 9.4 s (7.7 to 9.7) | 6.0 s | 0.1 s | 2,372 MB (2,358 to 2,374) | 3,946 MB | 2,371 MB | 3/3 |

Measured on 15 December, after the space plan began to count each file's blocks ([#610](https://github.com/xevrion/hatchzip/pull/610)) and with the batch read-ahead. On 13 December, without either, the median in place was 20.7 s (11.7 to 26.8), keeping the archive 12.5 s (11.8 to 27.1), and `bsdtar` 9.4 s (6.6 to 11.0); the tight-disk runs stopped short of the end, see [Tight disk](#tight-disk). The two days' loads differ, so those figures are not a measure of the change on their own.

### tree.7z (1,401 MB)

| Tool | Archive | Wall time | Then `sync` | Peak extra disk | Peak disk with archive | Net after | Runs OK |
|---|---|---|---|---|---|---|---|
| hatchzip | removed | 16.8 s (9.8 to 16.9) | 0.4 s | 2,358 MB (2,357 to 2,358) | 3,759 MB | 956 MB | 3/3 |
| hatchzip (tight disk) | removed | 36.9 s (32.2 to 38.3) | 0.3 s | 1,011 MB (1,003 to 1,016) | 2,412 MB | 966 MB | 3/3 |
| hatchzip --keep-archive | kept | 16.5 s (9.9 to 17.0) | 0.2 s | 2,358 MB (2,358 to 2,358) | 3,759 MB | 2,357 MB | 3/3 |
| 7zz | kept | 14.0 s (11.0 to 14.4) | 0.2 s | 2,358 MB (2,358 to 2,358) | 3,759 MB | 2,357 MB | 3/3 |
| bsdtar | kept | 18.0 s (8.2 to 19.0) | 0.1 s | 2,370 MB (2,365 to 2,370) | 3,771 MB | 2,370 MB | 3/3 |

### tree.tar.zst, one frame (1,547 MB)

| Tool | Archive | Wall time | Then `sync` | Peak extra disk | Peak disk with archive | Net after | Runs OK |
|---|---|---|---|---|---|---|---|
| hatchzip | refused | 5.7 s (5.6 to 6.6) | 0.1 s | 0 MB (0 to 0) | 1,547 MB | 0 MB | 0/3 |
| hatchzip (tight disk) | refused | 13.8 s (11.3 to 13.9) | 0.2 s | 0 MB (0 to 0) | 1,547 MB | 0 MB | 0/3 |
| hatchzip --keep-archive | kept | 17.0 s (15.5 to 20.4) | 0.4 s | 2,359 MB (2,358 to 2,359) | 3,905 MB | 2,358 MB | 3/3 |
| bsdtar | kept | 10.8 s (7.9 to 11.0) | 0.1 s | 2,358 MB (2,358 to 2,367) | 3,905 MB | 2,357 MB | 3/3 |
| zstd -dc \| bsdtar | kept | 8.0 s (7.7 to 9.8) | 0.1 s | 2,358 MB (2,357 to 2,358) | 3,904 MB | 2,357 MB | 3/3 |

`zstd -T0` writes the whole tar as one frame. The build measured here could free nothing of it before the end, and refused to extract it in place with "the archive's whole tar is inside one zstd frame", changing nothing. Since [#738](https://github.com/xevrion/hatchzip/pull/738) such an archive is freed from inside its frame ([Inside one xz block or zstd frame](how-it-works.md#inside-one-xz-block-or-zstd-frame)); it has not been measured again. It took 5.6 to 6.6 s to find that out in the plain runs, and 11.3 to 13.9 s in the tight-disk runs, which started at loads of 18.4 to 22.6 against 11.1 to 14.5. `--keep-archive` extracts it.

### tree-pzstd.tar.zst, independent frames (1,548 MB)

| Tool | Archive | Wall time | Then `sync` | Peak extra disk | Peak disk with archive | Net after | Runs OK |
|---|---|---|---|---|---|---|---|
| hatchzip | removed | 33.0 s (26.9 to 33.4) | 0.2 s | 875 MB (866 to 879) | 2,423 MB | 822 MB | 3/3 |
| hatchzip (tight disk) | removed | 24.6 s (19.1 to 25.1) | 0.4 s | 873 MB (863 to 877) | 2,421 MB | 820 MB | 3/3 |
| hatchzip --keep-archive | kept | 22.5 s (14.5 to 27.2) | 0.1 s | 2,358 MB (2,358 to 2,359) | 3,906 MB | 2,358 MB | 3/3 |
| bsdtar | kept | 14.3 s (12.7 to 19.4) | 0.3 s | 2,368 MB (2,368 to 2,388) | 3,916 MB | 2,368 MB | 3/3 |
| zstd -dc \| bsdtar | kept | 11.1 s (9.6 to 11.5) | 0.2 s | 2,365 MB (2,358 to 2,375) | 3,913 MB | 2,365 MB | 3/3 |

### tree.tar.xz (1,474 MB)

| Tool | Archive | Wall time | Then `sync` | Peak extra disk | Peak disk with archive | Net after | Runs OK |
|---|---|---|---|---|---|---|---|
| hatchzip | removed | 33.0 s (30.7 to 38.7) | 0.3 s | 915 MB (915 to 918) | 2,389 MB | 891 MB | 3/3 |
| hatchzip (tight disk) | removed | 65.3 s (64.5 to 70.6) | 0.2 s | 943 MB (939 to 952) | 2,417 MB | 919 MB | 3/3 |
| hatchzip --keep-archive | kept | 30.8 s (27.0 to 33.3) | 0.2 s | 2,374 MB (2,365 to 2,376) | 3,847 MB | 2,373 MB | 3/3 |
| bsdtar | kept | 11.9 s (11.0 to 19.6) | 0.1 s | 2,366 MB (2,361 to 2,368) | 3,840 MB | 2,366 MB | 3/3 |
| xz -T0 -dc \| bsdtar | kept | 17.6 s (8.6 to 20.3) | 0.2 s | 2,365 MB (2,359 to 2,365) | 3,839 MB | 2,365 MB | 3/3 |

### tree.tar.gz (1,566 MB)

| Tool | Archive | Wall time | Then `sync` | Peak extra disk | Peak disk with archive | Net after | Runs OK |
|---|---|---|---|---|---|---|---|
| hatchzip | removed | 14.5 s (13.8 to 21.9) | 0.1 s | 876 MB (860 to 878) | 2,443 MB | 807 MB | 3/3 |
| hatchzip (tight disk) | removed | 20.9 s (20.7 to 21.0) | 0.2 s | 876 MB (876 to 877) | 2,442 MB | 807 MB | 3/3 |
| hatchzip --keep-archive | kept | 14.7 s (14.6 to 20.6) | 0.2 s | 2,363 MB (2,359 to 2,375) | 3,929 MB | 2,363 MB | 3/3 |
| bsdtar | kept | 9.6 s (8.6 to 17.8) | 0.1 s | 2,366 MB (2,360 to 2,369) | 3,932 MB | 2,366 MB | 3/3 |

### disk.img.xz, a single 1 GiB stream (288 MB)

| Tool | Archive | Wall time | Then `sync` | Peak extra disk | Peak disk with archive | Net after | Runs OK |
|---|---|---|---|---|---|---|---|
| hatchzip | removed | 10.2 s (10.0 to 11.7) | 0.1 s | 856 MB (847 to 860) | 1,143 MB | 794 MB | 3/3 |
| hatchzip (tight disk) | removed | 27.9 s (26.8 to 28.0) | 0.1 s | 848 MB (848 to 852) | 1,136 MB | 787 MB | 3/3 |
| hatchzip --keep-archive | kept | 11.3 s (10.9 to 11.6) | 0.1 s | 1,080 MB (1,078 to 1,080) | 1,368 MB | 1,080 MB | 3/3 |
| xz -d -T0 | removed at the end | 1.3 s (1.0 to 1.7) | 0.1 s | 562 MB (433 to 671) | 850 MB | 295 MB | 3/3 |
| xz -dk -T0 | kept | 1.5 s (1.0 to 2.0) | 0.1 s | 607 MB (492 to 809) | 895 MB | 607 MB | 3/3 |

`xz -d` writes runs of zeros as holes, so its 1 GiB output takes about 600 MB of disk; the build measured here wrote them out (1,080 MB), filed as [#604](https://github.com/xevrion/hatchzip/issues/604). Since [#662](https://github.com/xevrion/hatchzip/pull/662) HatchZip leaves holes for them too, which has not been measured again. On this file `xz` needs less disk than HatchZip in place, and is about 8 times faster; `xz -T0` decodes the stream's blocks in parallel.

## Tight disk

HatchZip sizes each batch to the free space at that moment ([The space check](how-it-works.md#the-space-check)), so with gigabytes to spare it uses them, and the plain `hatchzip` rows above show its peak on a roomy disk, not the least it needs: the 7z run peaked at the full output, as `7zz` does, and the ZIP run at 1,900 MB.

The tight-disk rows simulate a nearly full disk. Before the run, `hatchzip check --json` gives the space the plan needs (`needed_bytes`), and `--keep-free` is set to the free space minus that minus 16 MB, so the run can use only what the plan asked for plus 16 MB.

- 7z, tar.gz, tar.xz, pzstd tar.zst and the disk image all finished within the plan. For the four tree archives, peak disk with the archive was 2.41 to 2.44 GB for 2.31 GB of output, against 3.76 to 3.93 GB for the other tools on the same archives.
- The ZIP, measured again on 15 December, finished within the plan too, in 69.8 to 88.7 s, with 2,366 MB of disk in use at the most, archive included, against 3.94 to 3.96 GB for the other tools.
- On 13 December the ZIP did not: the three runs stopped after 12,990, 13,464 and 14,128 of its 14,154 files, after 164 to 220 s, each with "N KB more is required. Progress is saved; free up space and resume the extraction" (N from 5.4 to 38.2). The plan asked for 777,855,782 bytes of extra space; the runs that finished, given 100 MB over the plan (`TIGHT_SLACK=100000000`), peaked at 805 to 834 MB, 27 to 56 MB more. The ZIP has 14,000 small files, and APFS gives each at least a 4 KiB block, which the plan does not appear to count, filed as [#603](https://github.com/xevrion/hatchzip/issues/603) and fixed by [#610](https://github.com/xevrion/hatchzip/pull/610), which the 15 December runs include. The tar archives hold the same files and stayed within their plans. A separate series given 100 MB over the plan (`TIGHT_SLACK=100000000`), only on the ZIP, finished in 26.1 s (23.8 to 67.3), peaking at 805 to 834 MB; it is in the 13 December results file under its own label.
- A tight disk costs time: HatchZip then frees space a few units at a time and flushes each batch, so 7z took 37 s instead of 17 s, and tar.xz 65 s instead of 33 s.
- Where the ZIP's tight-disk time goes, measured on 15 December with a build that timed each step, `TIGHT_SLACK=20000000`: about 3,000 commits, nearly all of one entry, since the last 64 MiB of growth leaves room for one unit at a time (see [The space check](how-it-works.md#the-space-check)). Decoding took 7.7 to 15.4 s of a run. Each commit took 34.2 to 41.2 ms from its flush to its cut, nearly all of it two or three `F_FULLFSYNC`, and 22.8 to 30.3 ms once the journal's flush stood in for the batch's ([Flushing a batch on macOS](how-it-works.md#flushing-a-batch-on-macos)); three runs each, load 3.0 to 10.6. Whole tight-disk runs could not be compared: four of those six, and four of eight more with the default 16 MB slack, stopped short of the end for want of 3.2 to 175.2 KB, with either build.
- The three ZIP tight-disk runs of 15 December above, 69.8 to 88.7 s, happened to finish: in 14 more runs on 15 December, with #610 in, the ZIP tight-disk case stopped short of the end 8 times (default 16 MB slack, and 20 MB in some), needing 3.2 to 175.2 KB more. APFS kept up to 14.7 MB of extra blocks on each of the four files of 256 MiB and more for the rest of the run, which the plan did not count, nor the journal ([#715](https://github.com/xevrion/hatchzip/issues/715), [The space check](how-it-works.md#the-space-check)). Counting them, `check` asks 880,770,557 bytes for `tree.zip`, 84.1 MB more than the 796,625,479 before, and four tight-disk runs with the default slack all finished, in 7.1 to 7.5 s, peaking at 786 to 788 MB (load 5.6 to 6.9). The plan's extra room also lets the end of the run take several entries a batch, which is why those runs took seconds where earlier ones took minutes.

## Summary

- Peak disk, nearly full disk: HatchZip extracted 2.31 GB of files from a 1.4 to 1.6 GB archive with 2.37 to 2.44 GB of disk in use at the most, archive included. `unzip`, `bsdtar`, `7zz` and the stream pipes needed 3.76 to 3.97 GB, the archive plus all of its output.
- Peak disk, roomy disk: HatchZip uses the room it is given; ZIP peaked at 3.48 GB and 7z at 3.76 GB, the same as `7zz`.
- Time: HatchZip was slower than the fastest system tool on every format here. Medians against the fastest other tool: ZIP 13.3 s in place and 12.0 s keeping the archive, against 7.3 s for `bsdtar` (measured on 15 December); 7z 16.8 s against 14.0 s for `7zz`; tar.gz 14.5 s against 9.6 s; tar.xz 33.0 s against 11.9 s; pzstd tar.zst 33.0 s against 11.1 s; the single `.xz` 10.2 s against 1.3 s for `xz -T0`.
- A tar.zst made by `zstd -T0` (one frame) was refused in place by the build measured here, before anything changed. Since [#738](https://github.com/xevrion/hatchzip/pull/738) it is extracted in place. The cold-cache procedure has not been repeated for that case.

## Not measured in the cold-cache runs

- A warm page cache: every run here starts cold.
- Hard disks, USB drives, network shares, other file systems, Linux and Windows. The runs are in an APFS disk image on the internal SSD, and were not compared with runs on the SSD's own volume.
- A machine with nothing else running: other builds ran at the same time (load average above).
- Peak memory.

## Local fixture benchmark

Run [fixtures.py](../bench/fixtures.py) from the checkout on macOS or Linux with Python 3.9 or newer. The script uses the standard library, generates the data locally and never takes an existing archive as input. Build the release binary first so the version measured matches the checkout.

```sh
cargo build --release --locked -p hatchzip
export PATH="${CARGO_TARGET_DIR:-$PWD/target}/release:$PATH"
python3 bench/fixtures.py --size small --output small.csv
python3 bench/fixtures.py --size medium --case photos --format 7z --output medium.csv
python3 bench/fixtures.py --size full --output full.csv
```

The small run uses 96 MiB each for a single pseudorandom file, a single repetitive text file and a mix of simulated photos, plus a separate tree of 2,000 tiny files. Medium uses 512 MiB and 12,500 files. Full uses 4 GiB and 100,000 files. The photo mix pairs variable-sized random files with small text sidecars. It models already compressed data and contains no real images. The generator uses a fixed seed. Archive metadata such as timestamps can vary.

Select one or more fixtures with repeated `--case random|text|tiny|photos` and formats with `--format deflate|store|7z|tar.zst|tar.xz`. Python writes ZIPs with deflate or store and streams tar into `zstd` or `xz`. Solid 7z uses LZMA2 with `7zz` or `7z`. Missing programs are reported and skipped. Extraction errors or a different output stop the run. Each verified row is saved immediately. Choose a new CSV name for each run.

Use `--work DIR` to select an existing directory on the disk to measure. Allow room for one source tree, one archive, one extracted tree and HatchZip's working files and free-space reserve. The script removes each output before the next command and cleans up its temporary directory on exit. In-place extraction runs last so no archive copy shares its blocks. Caches are left warm, order is fixed and every command runs once. Repeat on an idle machine before comparing small differences.

### Reading the CSV

- `size`, `case`, `format` and `tool` identify the run. `files`, `output_bytes` and `archive_bytes` count regular files, their total logical size and the packed size.
- `seconds` measures wall time from launching the extractor through exit. Packing, cleanup and checking the output are outside the timer. `sha256=pass` means the set of relative file paths, lengths and SHA-256 hashes matched. Permissions and timestamps are outside this check.
- `rss_bytes` is peak resident memory from `wait4`. `written_bytes` is the extractor's disk write counter from macOS `proc_pid_rusage` or Linux `/proc/PID/io`, blank when unavailable. It excludes separate helper processes and can differ from the output size because of buffering and filesystem accounting.
- `start_free` and `min_free` are bytes available before launch and the lowest observed during extraction, sampled every 5 ms and at exit. `extra_bytes` is their difference, the observed extra space used with the archive already present. Short peaks can be missed. Other activity on the volume can move the reading in either direction. A zero can mean no drop was observed. This cannot establish the minimum space at which a rerun will succeed. HatchZip adapts batches to available space and reserves a margin. Use `hatchzip check` for a specific disk.
- `pack` records the Python packing method or packer command and `command` the extractor invocation in the scratch directory with an empty `out` folder. `os`, `cpu`, `disk`, `filesystem`, `commit` (checkout HEAD) and `versions` describe the environment.

### Why extraction can slow near the end

HatchZip can be slower than a conventional extractor. Before releasing archive bytes it flushes output, reads it back to check the data and saves a durable journal update. On macOS this includes `fsync` calls and a drive flush. A final batch can spend time on these steps while the output byte count barely moves. Keeping the archive skips the destructive path's read-back check.

Tiny files require many opens, renames and metadata updates per MiB. A solid 7z block shares decoder history across files, so the last files may depend on earlier ones. A block without usable restart points must finish before its space can be released. The single-threaded 7z pack command exercises this case. A whole-run average cannot confirm an instantaneous rate at the end of a particular extraction.

### Local results on 30 December 2026

Wall seconds on an Apple M6, macOS 27.0, internal APFS SSD, release build of [546a1983](https://github.com/xevrion/hatchzip/commit/546a1983d53bac5a440c9b6fa6319469e6d1d927). Other builds ran at the same time, so both timing and volume-wide free space include noise. Each cell is one run. Empty cells are combinations outside the comparison. The [small CSV](../bench/results/2026-12-30-small.csv) and [medium CSV](../bench/results/2026-12-30-medium.csv) include all counters, commands and versions. Only the solid 7z photo case ran at medium size. The full suite was not run.

| Size | Fixture | Format | In place | Keep | bsdtar | unzip | ditto | 7zz |
|---|---|---|---:|---:|---:|---:|---:|---:|
| small | random | deflate | 0.117 | 0.128 | 0.086 | 0.575 | 0.074 | 0.084 |
| small | random | store | 0.121 | 0.149 | 0.083 | 0.482 | 0.032 | 0.062 |
| small | random | 7z | 0.163 | 0.146 | 0.089 |  |  | 0.154 |
| small | random | tar.zst | 0.190 | 0.151 | 0.128 |  |  |  |
| small | random | tar.xz | 0.241 | 0.239 | 0.159 |  |  |  |
| small | text | deflate | 0.106 | 0.108 | 0.083 | 0.509 | 0.055 | 0.134 |
| small | text | store | 0.117 | 0.105 | 0.106 | 0.648 | 0.038 | 0.052 |
| small | text | 7z | 0.157 | 0.142 | 0.100 |  |  | 0.080 |
| small | text | tar.zst | 0.192 | 0.148 | 0.110 |  |  |  |
| small | text | tar.xz | 0.194 | 0.182 | 0.193 |  |  |  |
| small | tiny | deflate | 0.545 | 0.301 | 0.244 | 0.232 | 0.508 | 0.304 |
| small | tiny | store | 0.391 | 0.261 | 0.280 | 0.350 | 0.636 | 0.247 |
| small | tiny | 7z | 0.641 | 0.473 | 0.242 |  |  | 0.189 |
| small | tiny | tar.zst | 0.748 | 0.573 | 0.273 |  |  |  |
| small | tiny | tar.xz | 0.764 | 0.662 | 0.240 |  |  |  |
| small | photos | deflate | 0.129 | 0.141 | 0.119 | 0.586 | 0.093 | 0.125 |
| small | photos | store | 0.117 | 0.163 | 0.107 | 0.566 | 0.051 | 0.109 |
| small | photos | 7z | 0.121 | 0.150 | 0.104 |  |  | 0.080 |
| small | photos | tar.zst | 0.243 | 0.221 | 0.151 |  |  |  |
| small | photos | tar.xz | 1.223 | 1.041 | 1.314 |  |  |  |
| medium | photos | 7z | 1.616 | 2.027 | 1.155 |  |  | 1.105 |
