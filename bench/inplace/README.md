# In-place experiments

Use a debug HatchZip binary and either Python 3.14 with `compression.zstd` or an independent `zstd` executable supplied with `--zstd`. The scripts create disposable fixtures. A failed experiment preserves its lab or disk image and prints its path.

## Space pressure

On Linux, `sudo bash bench/inplace/volume.sh IMAGE_PARENT CLI mixed [ZSTD]` creates an ext4 loop image and a 10,000,000,000-byte fixture. Repeat with `noise`. The image parent needs enough space for the image; root and loop-mount support are required. The script prints the actual image filesystem capacity and available space.

Run `large.py --cli PATH --scratch-parent DIR --fixture mixed --size BYTES` directly on a selected volume. Without `--size`, it fills the volume until approximately 480 MB remains. `--pressure` requires the fixture to leave 400 to 500 MB. `--keep-free BYTES` passes a reserve to packing. `--kills 0.05,0.15,0.30` kills the run each time the archive reaches that fraction of the input size; an empty value disables kills. Results are JSON, including decoder version, frame count, timings, system and sampled free space. Sampling can miss a lower value between checks. `ntfs.py` provides the same options on Windows.

## Write failures

`sudo python3 bench/inplace/shortwrite.py --scratch-parent DIR --image-parent DIR --cli PATH` exercises `RLIMIT_FSIZE` and a full disposable ext4 image, then resumes and compares the extracted bytes. The size limit cuts the second frame short, after the first was released. Root and loop-mount support are required for the full disk case.

## Device errors

`sudo python3 bench/inplace/ioerror.py --image-parent DIR --cli PATH [--trials N]` puts ext4 on a `dm-flakey` device and makes every write fail at a random moment of a run. It then unmounts, lets writes through again, mounts, checks that nothing committed or unreleased is missing, and resumes. Root, loop devices and the `dm-flakey` module are required.

## Image-copy recovery

`sudo python3 bench/inplace/powercut.py --image-parent DIR --cli PATH [--zstd PATH]` copies mounted ext4 images after injected aborts, mounts each copy and checks recovery. Copying a live image through the page cache may include dirty data. This is not proof of hardware power-loss behavior.

Results are in [the lab's notes](../../docs/design/single-file-zstd-lab.md#measured).
