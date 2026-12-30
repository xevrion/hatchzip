# Extract on a NAS

Run HatchZip on the NAS that holds the archive. A laptop can start the job over SSH without reading the archive and sending the extracted files back over SMB. The Linux image runs on x86-64 and Arm64. The CLI makes no network connections. Once the image is built or pulled, it can run with `--network none`.

## Choose a local folder

Mount one local folder read-write at `/data` and keep the archive, all its parts and the output there. Local ext4, Btrfs, XFS and ZFS volumes work. Use a folder on the same filesystem for output so space released by the archive is available to the extracted files. Snapshots and clones can keep blocks allocated.

Do not use SMB or NFS mounts for in-place work. Passing a network mount through Docker still leaves a network filesystem. A flush can depend on the server's cache, and a second read can return cached data. HatchZip refuses `pack --remove-sources` on these mounts and stops if `--skip-damaged` cannot confirm damage by reading past the cache. Ordinary `extract` does not reject every network mount. Check the host path before starting.

## Get the image

Publishing to GHCR is off by default. Until a release image is available, build from the repository root on the NAS or another Docker host of the same architecture. The local tag lets the commands below work unchanged.

```sh
docker build -f packaging/docker/Dockerfile -t ghcr.io/xevrion/hatchzip .
```

The image includes the release CLI's RAR decoder. [UnRAR's license](../LICENSE-UNRAR) permits extraction and prohibits using its code to build a RAR-compatible archiver. The license is included at `/usr/share/doc/hatchzip/LICENSE-UNRAR`.

## Check space and extract

Run these commands on the NAS as a non-root account that can write to the downloads folder and the archive. Mount a private folder at `/tmp/state` for the record of which output folder you chose. Keep it outside the downloads folder so anyone supplying an archive cannot also supply that record. Without this mount the record disappears when the container is removed.

The image defaults to UID and GID 65534. Override them with the account's numeric IDs so it can create files and remove the archive.

```sh
mkdir -p -m 700 "$HOME/.hatchzip-nas"

docker run --rm --network none -v /volume1/downloads:/data --user "$(id -u):$(id -g)" \
  -v "$HOME/.hatchzip-nas:/tmp/state" ghcr.io/xevrion/hatchzip check /data/big.zip -o /data/out

docker run --rm -it --network none -v /volume1/downloads:/data --user "$(id -u):$(id -g)" \
  -v "$HOME/.hatchzip-nas:/tmp/state" ghcr.io/xevrion/hatchzip extract /data/big.zip -o /data/out
```

`check` changes nothing. It includes a default reserve of 2 GB. To leave more room for other NAS jobs, add the same option, such as `--keep-free 10GB`, to both commands after the image name.

**Confirming extraction deletes the archive as the files come out.** Wait for the download to finish and stop any program still writing to it. To keep the original, add `--keep-archive` to both commands and allow space for the full output.

## Set up a one-time job

Use the same image, user IDs and both mounts as above. Leave the entrypoint alone, disable automatic restarts and run `check /data/big.zip -o /data/out` first. Review the log. For a job without a terminal, use `extract /data/big.zip -o /data/out --yes` only when ready to delete the archive. The container exits when the command finishes.

- **Synology Container Manager**. In a project, bind the shared folder's local path, such as `/volume1/downloads`, to `/data`. Set the Compose `user` to the account's numeric `UID:GID` and put the arguments in `command`.
- **Unraid**. In the Docker template, add a read-write path to `/data`. Use the actual disk or pool directory, such as `/mnt/disk1/downloads`, avoiding the pooled FUSE view at `/mnt/user`. Set `--user UID:GID` in Extra Parameters and the arguments in Post Arguments.
- **TrueNAS SCALE**. For a custom app, mount the dataset's host path, such as `/mnt/tank/downloads`, at `/data`. Give the app's user write access in the dataset ACL and supply the arguments as the container command.

## Resume after a reboot

Wait for the original volume to mount. Leave the partial archive, the output and all `.hatchzip*` progress files beside the archive in place. Run the same extraction again with the same image, user, private state folder and data paths. HatchZip reads the journal and continues. The container can be removed between runs because the progress is on the NAS.
