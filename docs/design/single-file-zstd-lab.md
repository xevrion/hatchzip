# In-place Zstandard packing: the debug lab

This describes the experiment in [`pack/inplace.rs`](../../crates/core/src/pack/inplace.rs), which implements the [design](single-file-zstd.md) for one file. It is compiled only into debug builds and runs only on Linux and Windows, in a folder that is named by an environment variable and holds a marker file. It is not ready for users: see [What blocks release](#what-blocks-release).

## Running it

```sh
mkdir -p /scratch/lab/state   # put a file you can recreate in /scratch/lab
touch /scratch/lab/hatchzip-inplace-lab   # says that everything here can be lost
HATCHZIP_INPLACE_LAB=/scratch/lab HATCHZIP_STATE_DIR=/scratch/lab/state \
  target/debug/hatchzip pack /scratch/lab/disk.img --format zst --remove-sources --yes
```

The source is destroyed as it is packed. After a stop, the same command with `--resume` continues. A run without `--resume` never touches an interrupted one. Both are refused without the marker file, and on other systems. The names, for a source `disk.img`:

| Name | What it is |
|---|---|
| `disk.img.hatchzip-inplace-source` | The source while it is packed |
| `disk.img.zst.hatchzip-inplace-part` | The archive until it is complete |
| `disk.img.zst` | The finished archive |
| `state/inplace.json` | The checkpoint, replaced atomically |
| `state/inplace.lock` | Held by the running process |

After a stop, both the working source and the partial archive are needed. Neither holds the whole file.

## Archive layout

Each 32 MiB of input is one Zstandard frame with its content size and checksum. A skippable frame pads every frame but the last to a multiple of 4096 bytes, so that an append does not write to a 4096-byte block that holds a committed frame. Standard decoders skip the padding.

## Order of one frame

1. Read the input range and compare it with the SHA-256 taken when the run started or resumed.
2. Check the free space for the worst encoded size, two checkpoints and allocation rounding.
3. Write the frame and flush the archive.
4. Read the frame back past the system's cache, decode it, compare it with the input held in memory, then read the input again and compare that.
5. Check that both files are still the same objects at their names, and save the checkpoint.
6. Release the input range and flush the source.

No step releases input before step 5 has returned. An error in any step stops the run and keeps every file.

## Recovery

A resume validates before it changes anything. It checks the identities of both files and the folder, decodes every committed frame, compares it with whatever is still allocated in the released range, and requires the SHA-256 of decoded prefix plus remaining source to equal the one recorded at the start.

| Stopped at | What a resume does |
|---|---|
| Before the source is renamed | Finishes the setup, or starts again if no checkpoint exists |
| Frame written but not in the checkpoint | Discards it only if it is a prefix of the same frame encoded again |
| Checkpoint saved, input not released | Flushes both files and the checkpoint again, then repeats the release |
| Archive renamed | Verifies the whole archive, then removes the working source |
| Working source removed | Verifies the whole archive, then removes the checkpoint |

Anything else, such as a changed file, a damaged checkpoint or an archive under both names, is refused with every file kept.

## Measured

Debug builds on 2026-12-26, Windows 11 26300 and its WSL2 (Linux 6.18). The `mixed` fixture compresses to about half and `noise` does not compress. Every run was killed from outside three times. The restored file was compared with the generated input byte for byte and by SHA-256, once through an independent decoder (libzstd 1.5.7 on Linux, the zstd 1.6.0 command on Windows) and once through `hatchzip extract`. "Lowest free" is sampled about every 10 ms and covers packing; on D: it also covers the extraction.

| File system | Input | Archive | Free at start | Lowest free | Input committed at each kill |
|---|---|---|---|---|---|
| ext4, loop image, `mixed` | 10,000,000,000 | 5,001,224,255 | 467,243,008 | 366,903,296 | 503,316,480, 1,509,949,440, 3,019,898,880 |
| ext4, loop image, `noise` | 10,000,000,000 | 10,001,220,639 | 467,243,008 | 197,566,464 | 503,316,480, 1,509,949,440, 3,019,898,880 |
| NTFS, D:, `noise` | 3,685,709,824 | 3,686,156,950 | 479,997,952 | 210,923,520 | 201,326,592, 570,425,344, 1,107,296,256 |
| NTFS, E:, `mixed` | 10,000,000,000 | 5,001,224,255 | 21,169,012,736 | 21,068,079,104 | 973,078,528, 2,986,344,448, 5,972,688,896 |

The NTFS run with 10,000,000,000 bytes had plenty of free space. The NTFS run under space pressure used a smaller file, because the volume holds 9.8 GiB. **A 10,000,000,000-byte input with at most 500,000,000 bytes free has been measured on ext4 only.**

Faults, all with every byte recovered:

| Test | ext4 | NTFS |
|---|---|---|
| Abort at each step, during recovery, repeatedly in one run, and inside a checkpoint save | Yes | Yes |
| Injected error at each step | Yes | Yes |
| Every device write failing with an I/O error at a random moment (`dm-flakey`), then unmount and mount again | 60 of 60 | Not run |
| Image of the mounted volume copied after an abort, then its journal replayed | 46 of 46 | Not run |
| Write cut short by a file size limit, and a full disk | Yes | Not run |
| Another program holding the checkpoint open as it is replaced | Not applicable | Stopped once at 1,442,840,576 bytes committed, then resumed |

The scripts are in [`bench/inplace`](../../bench/inplace/README.md) and the tests in [`pack_inplace.rs`](../../crates/cli/tests/pack_inplace.rs).

**No test cut the power.** Failing every write leaves only what the device had accepted, but says nothing about a drive that loses or reorders what it acknowledged.

## What blocks release

These can lose data:

- **Other writers on Linux.** The locks are advisory. A program that ignores them can change a committed frame after its input is gone, or the input between the last comparison and the release. The change is detected, but too late to undo.
- **Trust in the checkpoint.** Its checksum finds damage, not forgery. Someone who can write to the lab can make a checkpoint and an archive that replace the content.
- **Deletion of the finished archive.** Another program can delete it between the last check and the removal of the working source.
- **Replaceable folders.** The state folder, the lock and the temporary checkpoint are opened by path, so another program can swap them.
- **Reading back on Linux.** The kernel is asked to drop its cached pages first, but does not prove that the read came from the disk.
- **Physical write size.** A drive that rewrites units larger than 4096 bytes could damage a committed frame if power fails during an append.
- **Metadata that cannot be listed.** Linux reports `EPERM` for some extended attributes, which is read as having none.
- **File owner on Windows.** It is not checked, so a file owned by another user is not refused.

These can stop a resume with both files kept:

- **An interrupted tail that is not a prefix of the frame encoded again.** This includes zeros after a power loss and a different zstd version.
- **A changed device number** after a volume is mounted again.
- **The order of renames on NTFS** across a power loss, which nothing here establishes.
- **An ext4 volume with a lower file size limit** than the 1 TiB input limit, such as a block-mapped one with 1 KiB blocks. The run stops when the archive meets that limit.
- **A program that has the checkpoint open on Windows** as it is replaced. The run stops, and a resume continues it.

An empty leftover partial archive is reused without proof that this program made it.
