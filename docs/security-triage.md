# Security triage

How security findings reach HatchZip, how they are handled, and a log of the ones that are fixed and published. The reporting policy and threat model are in [SECURITY.md](../SECURITY.md).

## Where findings come from

| Source | What it runs | Where findings go |
|---|---|---|
| Private reports | [Private vulnerability reporting](https://github.com/xevrion/hatchzip/security/advisories/new) | A draft security advisory |
| Fuzzing | cargo-fuzz with libFuzzer and AddressSanitizer on the parsers and decoders (`fuzz/`, [fuzz.yml](../.github/workflows/fuzz.yml)): nightly, and on every push to `main` that changes `crates/core` or `fuzz/`. The `rar` target builds UnRAR's C++ code with clang under AddressSanitizer and libFuzzer's coverage hooks, so memory errors in it are found too; the salvage and checksums targets are run locally | A failed run with the crashing input as an artifact |
| Static analysis | CodeQL on the Rust code and the workflows ([codeql.yml](../.github/workflows/codeql.yml)), nightly and on every push to `main` | Security, Code scanning |
| Dependencies | `cargo deny` against the RustSec advisory database on every pull request that changes Rust code or [deny.toml](../deny.toml); Dependabot alerts and security updates | A failed check, or a Dependabot pull request |
| Repository practices | OpenSSF Scorecard ([scorecard.yml](../.github/workflows/scorecard.yml)) | Security, Code scanning |

## How a finding is handled

1. **Confirm.** Reproduce it with a minimal crafted archive, never a real download. A scanner finding that is not reachable in HatchZip is closed with the reason.
2. **Keep it private.** A confirmed finding that is in scope of the threat model stays in a draft advisory and its temporary private fork until a release fixes it. Fuzz inputs that crash are not attached to public issues.
3. **Fix.** The fix comes with a regression test, using the crafted archive or the fuzz input where possible, and runs on Linux, macOS and Windows in CI.
4. **Release.** The fix ships in the next release.
5. **Publish.** The advisory is published with the fixed version and credits the reporter unless they prefer otherwise. It is then added to the log below.

A first response goes out within seven days of a report.

## Log of published advisories

| Advisory | Published | Severity | Fixed in | Summary |
|---|---|---|---|---|
| [GHSA-4cc7-h3c8-3xm8](https://github.com/xevrion/hatchzip/security/advisories/GHSA-4cc7-h3c8-3xm8) | 2026-11-28 | Medium | 0.1.11 | A planted progress file can make "Extract to folder" truncate the archive and overwrite files in its output folder |
| [GHSA-rrfc-2x66-j7xh](https://github.com/xevrion/hatchzip/security/advisories/GHSA-rrfc-2x66-j7xh) | 2026-11-10 | Medium | 0.1.10 | Names a filesystem folds differently from `to_lowercase` overwrite each other, with the archive consumed |
| [GHSA-wvr2-58h7-r4f2](https://github.com/xevrion/hatchzip/security/advisories/GHSA-wvr2-58h7-r4f2) | 2026-11-05 | Medium | 0.1.9 | Archive entries can overwrite resume state and bypass existing-file collision checks |
| [GHSA-rhvf-79m9-6j2g](https://github.com/xevrion/hatchzip/security/advisories/GHSA-rhvf-79m9-6j2g) | 2026-11-05 | Medium | 0.1.9 | Default extraction directory traversal through crafted archive filenames |
| [GHSA-hr29-vhvr-xfx9](https://github.com/xevrion/hatchzip/security/advisories/GHSA-hr29-vhvr-xfx9) | 2026-11-05 | High | 0.1.9 | Denial of service in the RAR5 parser |
| [GHSA-m6m5-qcjx-55gv](https://github.com/xevrion/hatchzip/security/advisories/GHSA-m6m5-qcjx-55gv) | 2026-10-27 | Medium | 0.1.6 | Progress files supplied with an archive let a resume replace files in the default output folder |
| [GHSA-cq63-4gv9-w2gc](https://github.com/xevrion/hatchzip/security/advisories/GHSA-cq63-4gv9-w2gc) | 2026-10-27 | High | 0.1.6 | A link at a file's `.hatchzip-part` name lets an extraction write outside the output folder |
| [GHSA-446w-m5mg-2f58](https://github.com/xevrion/hatchzip/security/advisories/GHSA-446w-m5mg-2f58) | 2026-10-25 | High | 0.1.5 | Untrusted resume sidecars allow arbitrary file truncation, deletion and link creation |
| [GHSA-6rh6-c2xg-gj28](https://github.com/xevrion/hatchzip/security/advisories/GHSA-6rh6-c2xg-gj28) | 2026-10-25 | High | 0.1.3 | Link entry below another link entry writes outside the destination folder |

The full list, with details and credits, is on the [Security advisories](https://github.com/xevrion/hatchzip/security/advisories) page.
