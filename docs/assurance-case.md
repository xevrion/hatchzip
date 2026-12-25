# Assurance case

Why HatchZip's security requirements are met. Each claim is broken into arguments, and each argument points at the code, tests or process that backs it. The requirements, the threat model and what is in and out of scope are in [SECURITY.md](../SECURITY.md); this document does not repeat them. How findings are handled is in [security-triage.md](security-triage.md).

## Top-level claim

HatchZip can be given an archive from anywhere and the person's data stays safe: nothing is written outside the chosen output folder, nothing is lost that has not been made durable first, and the program does nothing beyond the local files it was given.

## Trust boundaries

| Boundary | Untrusted side | Trusted side |
|---|---|---|
| Archive bytes | Headers, sizes, entry names, link targets, modes and times in the archive | The parsers and the engine in `crates/core` |
| Files next to the archive | A journal, saved tail or checksum file that arrived with a download | A run started on this computer, recorded in the user's profile |
| Output folder | Files and links already in it | Files HatchZip created in this run |
| Release pipeline | Anything between the build and the person's computer | The release workflow on a version tag |

Code running as the same user is out of scope, as SECURITY.md states.

## Claims and arguments

### C1. Nothing is written outside the output folder

| Argument | Evidence |
|---|---|
| Entry names are checked before anything is written: absolute paths, `..`, drive and root prefixes, and names of the archive's own or progress files are refused | [crafted.rs](../crates/cli/tests/crafted.rs) (`a_name_of_dots_never_extracts_outside_its_own_folder`, `entries_on_the_archives_own_files_are_refused`, `entries_named_like_progress_files_are_refused`); `the_fallback_still_refuses_roots_drives_and_traversal` in [zip.rs](../crates/core/src/archive/zip.rs) |
| Links in the archive are made at the end, never followed while writing, and a link below another link entry is refused | `tar_links_are_made_after_their_targets` in [formats.rs](../crates/cli/tests/formats.rs); `a_link_is_not_followed_or_extracted` in [nested.rs](../crates/cli/tests/nested.rs); `check_name_refuses_a_path_that_resolves_outside_through_a_link` in [stream.rs](../crates/core/src/stream.rs) |
| Files HatchZip creates (`.hatchzip-part`, journal and tail temporaries) are created only where nothing exists, never through a link; hard links are made through folder descriptors | `a_hard_link_is_never_made_through_a_link` in [platform/unix.rs](../crates/core/src/platform/unix.rs); `apply_refuses_a_folder_reached_through_a_link` in [folders.rs](../crates/core/src/folders.rs) |
| Setuid, setgid and sticky bits are not restored | `restores_symlinks_and_permissions_but_not_setuid` in [extract.rs](../crates/cli/tests/extract.rs) |

### C2. Nothing is lost that has not been made durable

| Argument | Evidence |
|---|---|
| The invariant: the journal never claims a file before it is durable, and the archive is never cut past an entry the journal doesn't claim. `storage.rs` is the only code that shrinks archive bytes | [AGENTS.md](../AGENTS.md#correctness); [how-it-works.md](how-it-works.md); [storage.rs](../crates/core/src/archive/storage.rs) |
| Headers, names, sizes and space are checked before the archive is touched; the space check counts the file system's blocks. Entry data is checked as it is decoded, unless `--verify-first` decodes everything first; it is off by default | [exit_codes.rs](../crates/cli/tests/exit_codes.rs), [small_disk.rs](../crates/cli/tests/small_disk.rs) |
| Each file is flushed, then read back and compared, before the journal claims it and the archive is cut. A large file whose archive bytes are freed while it is written is read back only past its last durable resume point. The read-back catches a file removed or changed before its bytes are cut, not after | [flush.rs](../crates/cli/tests/flush.rs); `a_file_changed_before_its_bytes_are_cut_stops_the_run_and_is_extracted_again` in [extract.rs](../crates/cli/tests/extract.rs) |
| Crash tests abort the process at each step of a batch (`HATCHZIP_CRASH_AT`) and check that the same command resumes to byte-identical output, on Linux, macOS and Windows | [CONTRIBUTING.md, Test knobs](../CONTRIBUTING.md#test-knobs); [journal.rs](../crates/cli/tests/journal.rs); [pack_remove.rs](../crates/cli/tests/pack_remove.rs) for `pack --remove-sources`; [ci.yml](../.github/workflows/ci.yml) |
| `restore` turns what is left of a half-extracted archive back into a normal archive of the entries not yet extracted, and leaves alone files the person changed. It refuses once a large file's archive bytes were freed while it was written, or a compressed tar passed a resume point, since those bytes no longer exist. On Android, a split set extracted in place is not restored | [restore.rs](../crates/cli/tests/restore.rs); [docs/android.md](android.md#split-archives) |

### C3. Untrusted input cannot corrupt memory or exhaust the machine unnoticed

| Argument | Evidence |
|---|---|
| The engine is Rust; the decoders in C and C++ (UnRAR, zstd) are reached only through their crates | [Cargo.toml](../crates/core/Cargo.toml) |
| Parsers and decoders are fuzzed with libFuzzer and AddressSanitizer: a target for every archive format, for split sets, encrypted archives, piped tars and salvage, and for every journal and record a run reads back, all run nightly and on every push to main that changes `crates/core`. The targets that read RAR compile UnRAR's C++ with AddressSanitizer and coverage hooks too | [fuzz.yml](../.github/workflows/fuzz.yml); [fuzz/README.md](../fuzz/README.md) |
| Header sizes and memory are bounded: tar long-name and pax records are capped at 1 MiB; a solid LZMA2 block too large for memory is decoded on one thread; fuzzing limits a single allocation to just above 4 GiB | `an_oversized_header_record_is_refused_before_it_is_read` in [stdin.rs](../crates/cli/tests/stdin.rs); [sevenz_memory.rs](../crates/core/tests/sevenz_memory.rs); [fuzz.yml](../.github/workflows/fuzz.yml) |
| Declared sizes that disagree with the data are refused before anything is cut | [crafted.rs](../crates/cli/tests/crafted.rs) (`a_7z_whose_sizes_overflow_is_refused`, `a_tar_entry_past_the_end_of_the_file_is_refused`); [damaged.rs](../crates/cli/tests/damaged.rs) |

### C4. Files next to an archive cannot steer a run

| Argument | Evidence |
|---|---|
| A resume uses a journal or saved tail only when the user's profile records that archive and output folder; an output folder named again must also match the journal's. A resume acts only on the archive's own volumes and the output folder | [SECURITY.md, threat model](../SECURITY.md#threat-model); [progress_files.rs](../crates/cli/tests/progress_files.rs) |
| A journal written for another file or another output folder is refused instead of trusted | `a_journal_for_another_file_is_refused`, `a_journal_output_elsewhere_is_refused` in [journal.rs](../crates/cli/tests/journal.rs) |
| A checksum file next to the archive can only stop a run, never start or widen one | [checksum_file.rs](../crates/cli/tests/checksum_file.rs) |

### C5. The program makes no network connections

| Argument | Evidence |
|---|---|
| No networking crate can enter the dependency tree: `cargo deny` bans HTTP, TLS and socket crates and fails CI | [deny.toml](../deny.toml) (`[bans]`) |
| Release binaries for Windows and macOS are checked to import no networking library or socket function before publishing | [no-network.py](../.github/scripts/no-network.py) |
| The Android app requests no `INTERNET` permission; the Play build removes the one its billing library declares, and CI fails a built APK that asks for a permission outside the allow list | [src/play/AndroidManifest.xml](../android/app/src/play/AndroidManifest.xml); [check-permissions.sh](../android/app/ci/check-permissions.sh) |

### C6. A release file is what the release workflow built

| Argument | Evidence |
|---|---|
| Every release file has a Sigstore build provenance attestation, checkable with `gh attestation verify` | [release.yml](../.github/workflows/release.yml); [SECURITY.md, Verifying a download](../SECURITY.md#verifying-a-download) |
| macOS files are signed with a Developer ID and notarized | [SECURITY.md](../SECURITY.md#verifying-a-download) |
| Rust dependencies come only from crates.io, are checked against RustSec, and wait out a cooldown before Dependabot proposes them; actions are pinned to commit SHAs | [deny.toml](../deny.toml) (`[sources]`, `[advisories]`); [dependabot.yml](../.github/dependabot.yml); [OpenSSF Scorecard](https://scorecard.dev/viewer/?uri=github.com/xevrion/hatchzip) |
| Workflow tokens have the least permissions each job needs | Scorecard's Token-Permissions check |

## Secure design principles

- **Economy of mechanism.** One module (`storage.rs`) shrinks archive bytes, and one module (`platform/`) holds everything that differs per system, so each is reviewed in one place.
- **Fail-safe defaults.** Headers, names, sizes and space are checked before the archive is touched. Entry data is checked as it is decoded, unless `--verify-first` decodes everything first; it is off by default.
- **Complete mediation.** HatchZip's own files are created with `O_EXCL` and `O_NOFOLLOW`, so nothing at their name is replaced or followed, and hard links are made through folder descriptors.
- **Least privilege.** The Windows setup installs per user without administrator rights; the Android app has no network or all-files permission; workflow tokens are scoped per job.
- **Open design.** The source, the threat model, the advisories and this document are public.
- **Psychological acceptability.** The space check says what a run needs before it starts, and `restore` stops a run, leaving the rest as a normal archive.

## Known limits

- The guarantees hold against a crafted archive and files delivered with it. They do not hold against another program running as the same user and changing files during a run; SECURITY.md lists this as out of scope.
- Without `--verify-first`, a damaged download is found only when the damaged entry is reached; the entries before it are already extracted and their archive bytes gone. `--skip-damaged` removes damaged entries' data for good.
- Fuzzing finds what its targets reach. Extraction itself, which deletes its input, is covered by the end-to-end tests rather than by fuzzing.
- Test coverage is not measured as a percentage.
- The Windows files are not code-signed yet.
