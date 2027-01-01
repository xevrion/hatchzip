# Watching downloads

```sh
hatchzip watch /srv/downloads -o /srv/unpacked
```

Watch scans the top level of the folder every two seconds while idle. It handles one archive at a time. A download named `photos.tar.gz` goes into `/srv/unpacked/photos/`. Without `-o`, it goes into `/srv/downloads/photos/`. The parent folder supplied with `-o` may be a symbolic link. Watch never follows a link at the child folder it computes from the archive name. Existing files are never replaced. Use separate names for archives that would share an output folder.

Watch recognizes ZIP, 7z, tar, compressed tar, ISO, DEB and RPM by name, and RAR with a RAR build. Keep all volumes together. A gap, a missing final ZIP segment or a numbered set whose index cannot yet be read leaves the set waiting for a change. A corrupt split set can look incomplete. Use `hatchzip test` to diagnose it.

## When a download is ready

The first scan records each part's size and modification time. The set must stay unchanged for `--settle` seconds (default 30). A new part restarts the wait. Names and companion files with `.part`, `.crdownload`, `.!qB` or `.tmp` markers block extraction, as do companion files ending in `.aria2`, `.st`, `.partial` or `.download`. A name that ends in an archive extension, such as `Movie.Part.1.zip`, is not a marker. Watch skips links and checks for conflicting locks. Windows also checks for open writers. On Unix, watch also waits when it can see another process holding the file open, including readers. Some writers are invisible to the watcher, and network shares can delay updates. A pause or a preallocated file can look like a finished download. For reliable handoff, have the downloader rename completed files into a trusted folder on the same filesystem. Use `--settle 0` only for files known to be complete.

**Watch always keeps the archive.** A downloader can pause after writing a readable prefix, so a successful extraction can still be incomplete. For in-place extraction, keep the download outside the watched folder and run `hatchzip extract` manually after confirming the download is complete. The normal space checks apply, including `--keep-free`.

Watch never prompts for a password or reads one from the environment. Use `--password-file PATH` or `--saved-passwords` to try the account's saved list. Keep password files outside the download folder. Restrict access to the service account.

## Scheduling and recovery

`hatchzip watch /srv/downloads --once` records observations, runs ready jobs and exits without sleeping. Schedule it repeatedly with cron or a systemd timer. A newly seen file normally waits until a later invocation. A scan that encounters a new extraction failure exits with status 1. Continuous watch goes on to the next archive.

Watch needs write access to the download folder. It atomically replaces `.hatchzip-watch.json` with the latest observations and outcomes. A completed or failed set is skipped until a part changes in size, modification time or file identity. Invalid state is moved into a `.hatchzip-invalid-*` folder with a warning. Watch then starts fresh and may revisit previous downloads. To retry after fixing a password or freeing space, run `hatchzip extract` manually with the same output and keep settings. Leave any progress files in place. The `.hatchzip-watch.jsonl` log records the archive name, result, failure reason, file and byte totals from the index (zero if unavailable), and elapsed milliseconds. At 8 MiB the log is copied to `.hatchzip-watch.jsonl.1` before the next receipt, replacing the previous copy. Keep the log in place while watch holds its lock.

Ctrl+C stops after the current archive. After a kill, rerun the same command with the same account, paths and options. Watch resumes its interrupted extraction using the normal journal. If the download changed or the matching journal is unavailable, watch records a failure and leaves the progress files untouched. To process a replacement while the old progress files remain, give the replacement a different name. Watch skips progress files from unrelated extractions.

## systemd service

Create a user named `downloads` with access to both folders. Save this unit as `/etc/systemd/system/hatchzip-watch.service` and adjust the executable path to match the installation.

```ini
[Unit]
Description=Extract completed downloads
RequiresMountsFor=/srv/downloads /srv/unpacked

[Service]
User=downloads
ExecStart=/usr/local/bin/hatchzip watch /srv/downloads -o /srv/unpacked
Restart=on-failure
KillSignal=SIGINT
SuccessExitStatus=130
TimeoutStopSec=infinity

[Install]
WantedBy=multi-user.target
```

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now hatchzip-watch.service
```

## Docker

Place a Linux musl build of `hatchzip` for the container's architecture beside this Dockerfile. The example keeps the container and mounts its state so the same service can resume after a restart.

```dockerfile
FROM alpine:3
COPY --chmod=755 hatchzip /usr/local/bin/hatchzip
STOPSIGNAL SIGINT
ENTRYPOINT ["/usr/local/bin/hatchzip", "watch", "/downloads", "-o", "/unpacked"]
```

```sh
mkdir -p downloads unpacked state
docker build -t hatchzip-watch .
docker run -d --name hatchzip-watch --restart unless-stopped \
  --user "$(id -u):$(id -g)" -e XDG_STATE_HOME=/state \
  -v "$PWD/downloads:/downloads" -v "$PWD/unpacked:/unpacked" \
  -v "$PWD/state:/state" hatchzip-watch
```

Use `docker stop --timeout -1 hatchzip-watch` to let the current extraction finish.
