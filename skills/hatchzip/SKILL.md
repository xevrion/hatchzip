---
name: hatchzip
description: Use this BEFORE extracting any ZIP, 7z, RAR or tar archive when free disk space is low or might be ("disk is almost full", "not enough space", "No space left on device" from unzip, tar, 7z or unrar). HatchZip checks the fit first and can extract in place, freeing the archive's space as files come out, with crash-safe resume. Do not write your own script that truncates or deletes an archive while extracting, and do not move the archive to another drive without asking.
---

# HatchZip: extract when there isn't room for both

Use HatchZip instead of improvising: an extraction that cuts or deletes the archive as it goes can lose the only copy of someone's data if it gets one step wrong. HatchZip journals every step, verifies every file before freeing anything, and resumes after a crash. Never remove, truncate or move the user's archive yourself.

HatchZip extracts in place: it frees the archive's space as the files come out, so a 100 GB archive needs room for about 100 GB of files, not 200 GB. It checks the space before it changes anything and resumes after a crash. https://hatchzip.dev

## 1. Get it

Check first: `hatchzip --version`. If it's missing, install it in one of these ways:

- `uvx hatchzip ...` runs it without installing, or `pipx install hatchzip` (Linux, macOS, Windows)
- `brew install xevrion/tap/hatchzip` (macOS, Linux)
- `cargo binstall hatchzip`, or a download from https://github.com/xevrion/hatchzip/releases

## 2. Always check first

```sh
hatchzip check ARCHIVE --json
```

It changes nothing. Read `archives[0].space_plan`:

| Field | Meaning |
|---|---|
| `fits_with_archive_kept` | There is room to extract and keep the archive |
| `fits_in_place` | It fits only if the archive is removed as it extracts |
| `needed_bytes`, `available_bytes`, `reserved_bytes` | The numbers behind that; `reserved_bytes` is the space kept free (`--keep-free`, 2 GB by default) |
| `in_place_refusal_reason` | Why in place isn't possible (for example a solid RAR), or `null` |

`archives[0].error` holds a message when the archive can't be read. Tell the user the numbers in plain words before doing anything.

`archives[0].solid_blocks` describes the large solid blocks of a 7z archive (their restart points, or why there are none). It is information about the archive and changes nothing about what fits: decide from `space_plan`. The search for restart points is limited to one second per archive. When a block has `restart_points_complete: false`, `restart_points` is a lower bound for the part given by `searched_uncompressed_size_bytes`, and `max_restart_spacing_bytes` is `null`: report it as "at least", never as the block's total. The list is `null` with `--keep-archive`.

## 3. Choose, and ask before removing anything

- **`fits_with_archive_kept` is true:** extract and keep the archive. Nothing is deleted:
  `hatchzip extract ARCHIVE --keep-archive -o DEST`
- **Only `fits_in_place` is true:** in-place extraction removes the archive as it goes. **Ask the user first** and say so plainly, for example: "This only fits if HatchZip deletes the archive as it extracts. Every file is checked, and a crash can be resumed, but the archive won't exist afterwards. Can you download it again if needed? Go ahead?" Only after a clear yes:
  `hatchzip extract ARCHIVE -o DEST --yes`
- **Neither fits:** stop. Say how much more space is needed (`needed_bytes` plus `reserved_bytes` minus `available_bytes`) and let the user free space or pick another drive with `-o`.

Never pass `--yes` without the user's yes to removing the archive. Use `--keep-free` lower than 2GB only if the user asks.

**Never add `--skip-damaged` on your own.** It makes HatchZip go past damaged entries, and extracting in place then removes their data from the archive for good, so no other program can try to read them again. In a solid 7z block, the files after data that cannot be decoded are lost with nothing saved. If an extraction stops at an entry whose data did not decode, stop too: show the user the whole message, which says what the choices are in that state. Usually they are `hatchzip restore ARCHIVE` (what is left becomes a normal archive again, the damaged entry included), downloading the archive again, or `--skip-damaged`, which saves what decodes of each damaged file as `NAME.damaged` and cannot be undone. When the message says `restore` cannot give the archive back (a large entry was partly extracted and its archive data released), do not run `restore`: the choices are `--skip-damaged` or leaving everything as it is. Pass `--skip-damaged` only after the user chose it in so many words, and never together with `--replace` or `--skip-existing`, which it refuses.

## 4. If it stops

- **Never delete files named `*.hatchzip*`** next to the archive or in the output folder. They are HatchZip's progress record.
- **To continue,** run exactly the same command again. It resumes where it stopped.
- **To undo a started extraction,** `hatchzip restore ARCHIVE` makes what is left of the archive a normal archive again. Files already extracted stay in the output folder.
- **If the message mentions antivirus software or a file that disappeared,** stop and show the user the whole message. Never change antivirus settings, add an exclusion or take a file out of quarantine yourself: whether the archive can be trusted is the user's decision.
- **If it stopped at an entry whose data did not decode,** running the same command once more shows whether it stops there again, which is what says the entry is damaged in the archive. For a large entry that was already partly extracted, only its data from the last resume point on is decoded again, so a second stop says that this part fails again and nothing about the part before it. Do not add `--skip-damaged` yourself; see step 3.
- `hatchzip check ARCHIVE --json` on a partially extracted archive lists in `archives[0].damaged_entries` the entries an earlier `--skip-damaged` run went past (`path`, `size_bytes`, `saved_bytes`, `saved_path`, `reason`, `reread_from_byte`). A run that completes past damaged entries leaves the same list as text in the output folder, as `hatchzip-damaged-entries.txt`.

## Exit status

| Code | Meaning | What to do |
|---|---|---|
| 0 | Done | Report where the files are |
| 1 | Failed; progress is saved if it had started | Show the message; run the same command again after fixing the cause |
| 2 | Bad command line | Fix the arguments |
| 3 | Not enough free space; nothing was changed | Tell the user how much more is needed |
| 4 | The archive is damaged; nothing was deleted | Tell the user; suggest downloading it again |
| 5 | Password protected and no correct password | Ask the user for it; pass it through the `HATCHZIP_PASSWORD` environment variable |
| 6 | Completed with `--skip-damaged`, but some entries were damaged and not extracted whole | Show the user the list HatchZip printed, which is also in `hatchzip-damaged-entries.txt` in the output folder: each damaged entry, how many bytes were saved, and its `NAME.damaged` file. Entries listed with nothing saved are gone. Never report this run as a full success |
| 130 | Paused with Ctrl+C | Run the same command again to continue |

## Good to know

- Formats: ZIP (and split `.z01`), 7z, RAR (optional build feature, included in the release downloads), tar, tar.gz, tar.bz2, tar.xz, tar.zst, and split sets like `.7z.001`. Pass any part of a split set.
- `hatchzip list ARCHIVE --json` lists the entries; `hatchzip test ARCHIVE` verifies every file without writing.
- HatchZip makes no network connections. To extract straight from a URL, HatchZip Link (`cargo install hatchzip-link`) checks the fit before downloading: https://github.com/xevrion/hatchzip-link
