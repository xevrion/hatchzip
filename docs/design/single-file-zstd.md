# Packing one file in place with Zstandard

Status: proposal for [#858](https://github.com/xevrion/hatchzip/issues/858). The [CLI writer](../../crates/core/src/pack/zst.rs) in [#860](https://github.com/xevrion/hatchzip/pull/860) keeps its source. This proposal changes no defaults. A debug-only [lab](single-file-zstd-lab.md) implements it, with measurements and what still blocks release.

A folder pack can remove a file once the archive holds it. A single disk image may be larger than all the free space on the volume. Write it as independent Zstandard frames with content sizes and checksums. The [existing reader](../../crates/core/src/archive/tarzst.rs) can decode these in order. A completed file needs no sidecar to open.

## 1. What the user sees

Keep `pack dump.sql --format zst --keep-source` unchanged. A proposed `pack dump.sql --format zst --remove-sources` would require confirmation that the source will become unreadable during the run. With `--check`, report the space needed to start and whether the volume supports release, without changing the input. Passing the check cannot promise completion. Even incompressible data can expand.

Print the working names and the command to resume before the first release. Resume must be explicit and identify the original run, even if a new file now has the original name. Never interpret a request to start a new pack as permission to discard an interrupted one. The exact CLI spelling is open for review.

## 2. What survives a stop

Let `s` be the number of input bytes committed and `a` the end of the last committed frame. Initially both are zero. At every checkpoint:

- Decoding archive bytes `[0, a)` yields precisely the original bytes `[0, s)`. No later write may change that archive prefix.
- The source still holds its original bytes from `s` to EOF, at their original offsets. Some or all of the preceding range may still be allocated.
- The two pieces together recover the entire file. Neither working file is disposable. A stop leaves both names and the checkpoint, and tells the user how to resume.

This covers file contents only. A raw `.zst` does not carry permissions, alternate streams or extended attributes. Refuse inputs whose extra data would be lost. Keep the source when that cannot be established.

## 3. Before the first release

Limit the first implementation to a single regular file and a new sibling output on a supported local filesystem. Refuse links, multiple names for the file, existing destinations and conflicting work. Hold the parent and both files by identity without following links. Require exclusive control of writes, including existing handles and mappings. Advisory locks alone cannot ensure this. Where the platform cannot guarantee it, offer only the source-keeping mode.

Probe hole punching on a scratch file with `fsutil::can_punch`. Budget for the worst encoded size of the next frame, allocation rounding, both generations of the checkpoint and the free-space reserve. Check the maximum output file size. Recheck actual space before every write. Shared blocks, snapshots and pre-existing holes can return less space than expected. Report a safe stopping point if the next frame no longer fits. Never count on the input shrinking.

Use distinct, run-specific names for the working source and partial archive. Never reuse `.hatchzip-pack-part`. The keep-source writer may remove such a file on retry, whereas this partial archive can hold the only copy of released bytes. Reserve the new names in other pack, extraction and cleanup paths.

Create the partial archive exclusively. Record the original length and a digest of the complete input while holding the file stable. This costs an extra read but lets a resume check the reconstructed file before changing anything. Persist the initial state before renaming the source to a unique working name without replacement. Flush all required names before punching anything. A crash during setup leaves the original intact under one of its names.

## 4. Commit one frame

Use the writer's existing frame format, including a valid empty frame for empty input. A checkpoint needs a phase in addition to offsets, since committing the empty frame advances only the archive offset.

1. Read from `s`. Choose whole punch units for interior boundaries. Append one independent frame at `a`, then flush the archive.
2. Read back exactly that frame from the file, decode it, check its size and checksum and compare the bytes with the held source range. Recheck file identities.
3. Durably advance the checkpoint with both new offsets. A flush or replacement error stops the run before any release. Reopen and validate the state on resume.
4. Only now call `platform::punch_hole` on whole units contained in the committed input range. Sync the source. Leave a partial final unit until cleanup. If a release fails, preserve the committed frame and stop.

Use the platform durability rules in [How it works](../how-it-works.md#operating-systems). The ordering is required for both file data and directory entries. In particular, a no-op directory flush cannot by itself establish durable publication. A platform with no proven ordering for these operations stays disabled.

## 5. Who may resume

Use the local profile trust boundary of [chosen.rs](../../crates/core/src/chosen.rs). A proposed separate, versioned profile record holds the run ID, file and directory identities, names, original length and digest, encoding parameters, phase and latest committed offsets. Store each generation by durable atomic replacement. Hold a separate run lock across record replacements. Locking only the old record would let a second process lock the replacement. A record next to the archive is untrusted and cannot authorize deletion, a punch or a truncation. A checksum detects a torn record but cannot establish who wrote it.

Before any recovery write, reacquire the handles, validate identities, lengths, offset bounds and complete frame boundaries, then hash the decoded prefix followed by the untouched source suffix. Require the original length and digest. Refuse unexpected changes in the released region, allowing only original bytes and holes permitted by the last checkpoint. A missing, corrupt, stale or ambiguous record stops destructive recovery. Never silently fall back to an older checkpoint.

If a crash leaves an uncommitted tail that cannot be reproduced, recovery to a separate file is still possible when the committed prefix and source suffix validate. Never truncate a tail merely because the decoder rejects it.

| Interrupted operation | Recovery after validation |
|---|---|
| Frame write, sync or comparison | Keep the committed prefix. Discard an uncommitted tail only if it matches a prefix of the next frame re-encoded from the intact source with the same encoder. Otherwise preserve it and stop. |
| Checkpoint replacement | Use the valid durable generation. The old generation still has the input for the new frame. The new one already has its output. |
| Range release | Verify the last range against its decoded bytes and the permitted holes. Repeat the release for that range. Releasing the same whole units twice must leave the suffix untouched. |
| Publication | Recognize the partial or final archive by identity. Refuse a conflicting name and keep the work. |
| Cleanup | Verify the published archive before removing any remaining owned work. Remove the profile record last. |

## 6. Finish or recover

At EOF, verify the entire archive against the original digest, flush it and publish it without replacement. Make the final name durable and record publication before removing the held source work file. If the original path has been reused, leave its new occupant alone.

A pause keeps the run resumable. Once a range is released, cancelling cannot simply rename the working source back. A separate recovery operation could write the decoded prefix and untouched suffix to a new, explicitly chosen file, verify it and publish it without replacement. It needs space for the full restored file and must leave both pieces alone on failure. A partial archive must never be presented as the complete input.

## 7. Decisions for review

- Should the first implementation use the existing `--remove-sources` spelling, or require a dedicated flag for single-file release?
- Which local filesystem can first meet both the exclusion and durability requirements? Prove handle lifetime, writable mapping exclusion and rename durability separately on each platform.
- Is the extra full read for a source digest acceptable? It allows a resume to detect edits to a suffix it has never encoded.

## 8. Evidence needed before enabling release

- Kill and restart at each write, flush, checkpoint, release, rename and cleanup boundary. Include partial writes, a half-released range and repeated interruptions in one run. Compare every restored byte with regenerated input.
- Inject short writes, full disks, I/O and sync errors. Exercise lost or replayed state, changed paths, concurrent writers, aliases and a destination created during publication. Check that refusals preserve both pieces and unrelated files.
- Test incompressible and compressible data, exact and partial frame boundaries, snapshots and unsupported mounts. Measure allocation and free space on each target filesystem. Decode with HatchZip and the reference Zstandard CLI.
- Test power loss separately on disposable volumes. A process kill leaves the operating system and storage caches running. The [prototype results](https://github.com/xevrion/hatchzip/issues/858) cover process interruption only.
