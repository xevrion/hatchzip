//! Check archive volumes against an `.sfv` (Simple File Verification) file
//! next to the archive before extraction starts, and stop before modifying
//! anything if a volume is missing or damaged.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::archive::storage::{Reads, Storage, split_zip_last};
use crate::fsutil::text_of;

/// An entry parsed from an `.sfv` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SfvEntry {
    pub(crate) file_name: String,
    pub(crate) crc32: u32,
}

/// Parses the contents of an `.sfv` file.
///
/// Lines starting with `;` and blank lines are ignored.
/// Data lines take the format `<filename> <crc32>`, where the CRC-32 is an 8-character
/// hex string at the end of the line.
pub(crate) fn parse_sfv(content: &str) -> Vec<SfvEntry> {
    let mut entries = Vec::new();
    for line in content.lines() {
        // Notepad and PowerShell start a file with a byte order mark.
        let trimmed = line.trim_start_matches('\u{feff}').trim();
        if trimmed.is_empty() || trimmed.starts_with(';') {
            continue;
        }
        let Some((name_part, crc_part)) = trimmed.rsplit_once([' ', '\t']) else {
            continue;
        };
        let crc_str = crc_part.trim();
        if crc_str.len() != 8 || !crc_str.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let Ok(crc32) = u32::from_str_radix(crc_str, 16) else {
            continue;
        };
        let name_str = name_part.trim().trim_matches('"');
        if name_str.is_empty() {
            continue;
        }
        // RapidCRC and TeraCopy write `sub\game.7z.001` for a file in a
        // folder. `Path::file_name` splits on `\` only on Windows, so
        // elsewhere the whole line named no volume and was skipped. Both
        // separators count on every system, as in a SHA-256 list.
        let file_name = name_str.rsplit(['/', '\\']).next().unwrap_or(name_str);
        if file_name.is_empty() {
            continue;
        }
        let file_name = file_name.to_string();

        entries.push(SfvEntry { file_name, crc32 });
    }
    entries
}

/// Computes the CRC-32 of a file by reading it in 128 KiB chunks.
fn file_crc32(
    mut file: impl Read,
    path: &Path,
    reads: &Reads,
    cancelled: &dyn Fn() -> bool,
) -> Result<u32> {
    let mut hasher = crc32fast::Hasher::new();
    let mut buf = [0u8; 128 * 1024];
    loop {
        if cancelled() {
            bail!("SFV verification cancelled. Nothing was modified");
        }
        let n = file
            .read(&mut buf)
            .with_context(|| format!("reading {}. Nothing was modified", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        reads
            .done
            .fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
    }
    Ok(hasher.finalize())
}

pub(crate) struct Manifest {
    path: PathBuf,
    checksums: HashMap<String, Option<u32>>,
    // The first volume outside the open set may be on disk after a gap.
    unopened: Option<String>,
}

/// Locates a matching `.sfv` file next to the archive, if one exists.
pub(crate) fn find_sfv(storage: &Storage) -> Option<Manifest> {
    // An archive handed over open has a name, not a folder to look in.
    if storage.is_held() {
        return None;
    }
    let primary = storage.primary();
    let parts = storage.parts();
    let dir = primary.parent().unwrap_or(Path::new("."));

    // Only consider SFV paths derived from this archive's name. A folder-wide
    // scan could mistake an unrelated set's manifest for this one.
    let mut candidates = Vec::new();
    if let Some(name) = primary.file_name() {
        candidates.push(dir.join(format!("{}.sfv", name.to_string_lossy())));
    }
    candidates.push(primary.with_extension("sfv"));
    if let Some(last) = split_zip_last(primary)
        && let Some(name) = last.file_name()
    {
        candidates.push(dir.join(format!("{}.sfv", name.to_string_lossy())));
    }

    if let Some(stem) = primary.file_name().and_then(|n| n.to_str())
        && let Some((base, _)) = stem.rsplit_once('.')
        && let Some((root, _)) = base.rsplit_once('.')
    {
        candidates.push(dir.join(format!("{root}.sfv")));
    }

    for path in candidates {
        let Some(Ok(bytes)) = crate::sha256::read_small(&path) else {
            continue;
        };
        // Index just the open volumes. An SFV can list many other files,
        // and scanning it again for each part makes large sets quadratic.
        let mut checksums: HashMap<_, _> = parts
            .iter()
            .filter_map(|part| part.path.file_name())
            .map(|name| (name.to_string_lossy().to_ascii_lowercase(), None))
            .collect();
        let primary_name = primary.file_name().unwrap_or_default().to_string_lossy();
        let mut unopened = None;
        for entry in parse_sfv(&text_of(&bytes)) {
            if let Some(slot) = checksums.get_mut(&entry.file_name.to_ascii_lowercase()) {
                // Keep the first checksum, even when the case changes.
                slot.get_or_insert(entry.crc32);
            } else if unopened.is_none() && same_volume_set(&primary_name, &entry.file_name) {
                unopened = Some(entry.file_name);
            }
        }
        if checksums.values().any(Option::is_some) {
            return Some(Manifest {
                path,
                checksums,
                unopened,
            });
        }
    }
    None
}

/// Checks the archive's volumes against an `.sfv` file next to it, if present.
///
/// Returns `Ok(Some(sfv_path))` if an `.sfv` file was found and verified,
/// `Ok(None)` if no `.sfv` file exists next to the archive, or an error if a volume
/// fails its CRC-32 check or is missing.
pub(crate) fn check_volumes(storage: &Storage) -> Result<Option<PathBuf>> {
    check_volumes_cancellable(storage, &|| false)
}

/// Checks each chunk for cancellation before reading it.
pub(crate) fn check_volumes_cancellable(
    storage: &Storage,
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<PathBuf>> {
    if storage.sfv_checked() {
        return Ok(None);
    }

    let Some(sfv) = find_sfv(storage) else {
        return Ok(None);
    };

    let sfv_path = sfv.path;
    let dir = storage.primary().parent().unwrap_or(Path::new("."));
    let sfv_display = sfv_path
        .file_name()
        .unwrap_or(sfv_path.as_os_str())
        .to_string_lossy();

    // Check if any volume listed in the SFV for this set is missing on disk.
    if let Some(name) = sfv.unopened {
        let volume_path = dir.join(&name);
        if !volume_path.exists() {
            bail!(
                "{} listed in {} is missing. Nothing was modified",
                name,
                sfv_display
            );
        }
        // On disk but out of reach: a volume before it is gone, since
        // discovery stops at the first gap. Going on would claim every
        // checksum matched without reading this one.
        let missing =
            crate::archive::storage::missing_volume(storage.primary(), storage.parts().len())
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
        match missing {
            Some(missing) => bail!(
                "{} listed in {} comes after {}, which is missing. Nothing was modified",
                name,
                sfv_display,
                missing
            ),
            None => bail!(
                "{} listed in {} comes after a missing volume. Nothing was modified",
                name,
                sfv_display
            ),
        }
    }

    // Check coverage before reading any bytes, in archive order.
    let mut expected = Vec::with_capacity(storage.parts().len());
    for part in storage.parts() {
        let name = part.path.file_name().unwrap_or_default().to_string_lossy();
        let Some(&Some(crc32)) = sfv.checksums.get(&name.to_ascii_lowercase()) else {
            bail!("{name} has no checksum in {sfv_display}. Nothing was modified. {NEXT_STEP}");
        };
        expected.push(crc32);
    }
    let total = storage.parts().iter().map(|part| part.len).sum();
    storage.expect_reads(total);
    let reads = storage.reads();

    // Verify CRC-32 for each volume that was found when the archive opened.
    for (i, (part, crc32)) in storage.parts().iter().zip(expected).enumerate() {
        let file = storage.checksum_reader(i).with_context(|| {
            format!(
                "opening {} to verify CRC-32. Nothing was modified",
                part.path.display()
            )
        })?;
        let computed = file_crc32(file, &part.path, &reads, cancelled)?;
        if computed != crc32 {
            bail!(
                "{} does not match its CRC-32 in {} (expected {:08x}, computed {:08x}). Nothing was modified. {}",
                part.path.file_name().unwrap_or_default().to_string_lossy(),
                sfv_display,
                crc32,
                computed,
                NEXT_STEP
            );
        }
    }

    storage.mark_sfv_checked();
    Ok(Some(sfv_path))
}

/// What to do when a volume and the `.sfv` next to it disagree. Nothing
/// skips the check, so the fix is in the folder.
const NEXT_STEP: &str = "Download that volume again, or, if the .sfv file belongs to \
    another copy of the archive, move it out of the folder and run again";

// Recognise numbered volumes, not arbitrary files sharing an archive prefix.
fn same_volume_set(primary: &str, candidate: &str) -> bool {
    let primary = primary.to_ascii_lowercase();
    let candidate = candidate.to_ascii_lowercase();
    if primary == candidate {
        return true;
    }
    let Some((stem, ext)) = primary.rsplit_once('.') else {
        return false;
    };
    if ext.len() >= 3 && ext.bytes().all(|b| b.is_ascii_digit()) && stem.contains('.') {
        return candidate.rsplit_once('.').is_some_and(|(s, e)| {
            s == stem
                && e.bytes().all(|b| b.is_ascii_digit())
                && (e.len() == ext.len() || (e.len() > ext.len() && !e.starts_with('0')))
        });
    }
    if ext == "z01" && !stem.is_empty() {
        return candidate
            .rsplit_once('.')
            .is_some_and(|(s, e)| s == stem && (e == "zip" || is_split_zip_part(e)));
    }
    if ext == "rar" {
        if let Some((base, digits)) = stem.rsplit_once(".part")
            && !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_digit())
        {
            return candidate
                .strip_suffix(".rar")
                .and_then(|s| s.rsplit_once(".part"))
                .is_some_and(|(s, n)| {
                    s == base && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
                });
        }
        return candidate.rsplit_once('.').is_some_and(|(s, e)| {
            let b = e.as_bytes();
            s == stem
                && b.len() == 3
                && (b'r'..=b'z').contains(&b[0])
                && b[1..].iter().all(u8::is_ascii_digit)
        });
    }
    false
}

fn is_split_zip_part(ext: &str) -> bool {
    let Some(digits) = ext.strip_prefix('z') else {
        return false;
    };
    digits.len() >= 2
        && digits.bytes().all(|b| b.is_ascii_digit())
        && !(digits.len() > 2 && digits.starts_with('0'))
        && digits.bytes().any(|b| b != b'0')
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn sfv_errors_say_what_to_do_next() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("lone.zip");
        fs::write(&archive, b"data").unwrap();
        let sfv = dir.path().join("lone.sfv");

        fs::write(&sfv, "lone.zip 00000000\n").unwrap();
        let storage = Storage::open(&archive, false).unwrap();
        let mismatch = check_volumes(&storage).unwrap_err().to_string();
        assert!(
            mismatch.contains("lone.zip does not match its CRC-32 in lone.sfv"),
            "{mismatch}"
        );

        let first = dir.path().join("set.7z.001");
        fs::write(&first, b"one").unwrap();
        fs::write(dir.path().join("set.7z.002"), b"two").unwrap();
        fs::write(
            dir.path().join("set.sfv"),
            format!("set.7z.001 {:08X}\n", crc32fast::hash(b"one")),
        )
        .unwrap();
        let storage = Storage::open(&first, false).unwrap();
        let unlisted = check_volumes(&storage).unwrap_err().to_string();
        assert!(
            unlisted.contains("set.7z.002 has no checksum in set.sfv"),
            "{unlisted}"
        );

        for error in [mismatch, unlisted] {
            assert!(
                error.ends_with(
                    "Nothing was modified. Download that volume again, or, if the .sfv \
                     file belongs to another copy of the archive, move it out of the \
                     folder and run again"
                ),
                "{error}"
            );
        }
    }

    #[test]
    fn parses_sfv_lines_and_ignores_comments() {
        let content = "\
; Generated by WIN-SFV32 v1.0
; (compatible: Total Commander)
;
game.7z.001 94E5D4B2
game.7z.002 4F3D612A
\"My Game.7z.003\" a1b2c3d4
";
        let entries = parse_sfv(content);
        assert_eq!(entries.len(), 3);
        assert_eq!(
            entries[0],
            SfvEntry {
                file_name: "game.7z.001".into(),
                crc32: 0x94E5D4B2,
            }
        );
        assert_eq!(
            entries[1],
            SfvEntry {
                file_name: "game.7z.002".into(),
                crc32: 0x4F3D612A,
            }
        );
        assert_eq!(
            entries[2],
            SfvEntry {
                file_name: "My Game.7z.003".into(),
                crc32: 0xA1B2C3D4,
            }
        );
    }

    /// A name with a folder in it counts by its last part, whichever
    /// separator the program that wrote the .sfv used, on every system.
    #[test]
    fn a_name_with_a_folder_counts_by_its_last_part() {
        let content = "sub\\game.7z.001 94E5D4B2\r\n\
                       \"My Files\\sub/game.7z.002\" 4F3D612A\n\
                       sub/game.7z.003 A1B2C3D4\n\
                       sub\\ 01234567\n";
        let names: Vec<_> = parse_sfv(content)
            .into_iter()
            .map(|e| (e.file_name, e.crc32))
            .collect();
        assert_eq!(
            names,
            [
                ("game.7z.001".to_string(), 0x94E5D4B2),
                ("game.7z.002".to_string(), 0x4F3D612A),
                ("game.7z.003".to_string(), 0xA1B2C3D4),
            ]
        );
    }

    #[test]
    fn computes_crc32_matching_expected() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("test.bin");
        fs::write(&file, b"123456789").unwrap();
        // Standard check value for ASCII "123456789" is 0xCBF43926
        let reads = Reads::default();
        let storage = Storage::from_parts(&[(file.clone(), 4)], false).unwrap();
        let volume = storage.checksum_reader(0).unwrap();
        let crc = file_crc32(volume, &file, &reads, &|| false).unwrap();
        assert_eq!(crc, 0xCBF43926);
        assert_eq!(reads.done.load(Ordering::Relaxed), 9);
    }

    #[test]
    fn held_volume_sfv_survives_rename_and_replacement() {
        for replace in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("game.zip");
            let sfv = dir.path().join("game.sfv");
            let manifest = |bytes: &[u8]| format!("game.zip {:08X}\n", crc32fast::hash(bytes));
            fs::write(&path, b"held").unwrap();
            // The writable handle allows renames even on Windows.
            let storage = Storage::open(&path, true).unwrap();
            fs::rename(&path, dir.path().join("moved.zip")).unwrap();
            if replace {
                fs::write(&path, b"swap").unwrap();
                fs::write(&sfv, manifest(b"swap")).unwrap();
                let error = check_volumes(&storage).unwrap_err();
                assert!(error.to_string().contains("does not match its CRC-32"));
                assert!(!storage.sfv_checked());
            }
            fs::write(&sfv, manifest(b"held")).unwrap();
            assert_eq!(check_volumes(&storage).unwrap(), Some(sfv));
            assert!(storage.sfv_checked());
        }
    }

    #[test]
    fn ignores_unrelated_sfv_files_in_the_archive_directory() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("game.7z.001");
        fs::write(&archive, b"volume bytes").unwrap();
        fs::write(
            dir.path().join("other-set.sfv"),
            format!("game.7z.001 {:08X}\n", crc32fast::hash(b"volume bytes")),
        )
        .unwrap();
        let storage = Storage::open(&archive, false).unwrap();

        assert!(find_sfv(&storage).is_none());
    }

    #[test]
    fn only_a_manifest_listing_an_open_volume_counts() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("game.7z.001");
        fs::write(&first, b"one").unwrap();
        fs::write(dir.path().join("game.7z.002"), b"two").unwrap();
        // The first candidate names the same set but none of its open parts.
        fs::write(dir.path().join("game.7z.001.sfv"), "game.7z.003 00000000\n").unwrap();
        let sfv = dir.path().join("game.7z.sfv");
        fs::write(
            &sfv,
            format!(
                "notes.txt 00000000\nGAME.7Z.002 {:08X}\ngame.7z.002 00000000\ngame.7z.001 {:08X}\n",
                crc32fast::hash(b"two"),
                crc32fast::hash(b"one"),
            ),
        )
        .unwrap();

        let storage = Storage::open(&first, false).unwrap();
        assert_eq!(check_volumes(&storage).unwrap(), Some(sfv));
        assert_eq!(storage.reads().done.load(Ordering::Relaxed), 6);
    }

    #[test]
    fn volume_check_counts_bytes_for_progress() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("game.7z.001");
        let later = archive.with_extension("002");
        fs::write(&archive, b"first").unwrap();
        fs::write(&later, b"second").unwrap();
        fs::write(
            dir.path().join("game.7z.sfv"),
            format!(
                "game.7z.001 {:08X}\ngame.7z.002 {:08X}\n",
                crc32fast::hash(b"first"),
                crc32fast::hash(b"second")
            ),
        )
        .unwrap();
        let storage = Storage::open(&archive, false).unwrap();

        check_volumes(&storage).unwrap();

        let reads = storage.reads();
        assert_eq!(reads.done.load(Ordering::Relaxed), 11);
        assert_eq!(reads.total.load(Ordering::Relaxed), 11);

        let storage = Storage::open(&archive, false).unwrap();
        fs::remove_file(&later).unwrap();
        let error = check_volumes(&storage).unwrap_err();
        assert!(error.to_string().contains("game.7z.002 to verify CRC-32"));
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::NotFound
        );
        assert_eq!(storage.reads().done.load(Ordering::Relaxed), 5);
        assert!(!storage.sfv_checked());
    }
    #[test]
    fn incomplete_manifest_is_refused_before_reading() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("game.7z.001");
        fs::write(&first, b"one").unwrap();
        fs::write(first.with_extension("002"), b"two").unwrap();
        fs::write(
            dir.path().join("game.7z.sfv"),
            format!("game.7z.001 {:08X}\n", crc32fast::hash(b"one")),
        )
        .unwrap();
        let storage = Storage::open(&first, false).unwrap();
        let error = check_volumes(&storage).unwrap_err().to_string();
        assert!(error.contains("game.7z.002 has no checksum"));
        assert!(!storage.sfv_checked());
        assert_eq!(storage.reads().done.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn unrelated_entries_with_same_prefix_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("game.zip");
        fs::write(&archive, b"archive").unwrap();
        fs::write(
            dir.path().join("game.sfv"),
            format!(
                "game.zip {:08X}\ngame-notes.txt 12345678\n",
                crc32fast::hash(b"archive")
            ),
        )
        .unwrap();
        let storage = Storage::open(&archive, false).unwrap();
        assert!(check_volumes(&storage).unwrap().is_some());
        assert!(storage.sfv_checked());
    }

    #[test]
    fn cancellation_between_chunks_does_not_mark_verified() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("game.zip");
        let bytes = vec![42; 256 * 1024];
        fs::write(&archive, &bytes).unwrap();
        fs::write(
            dir.path().join("game.sfv"),
            format!("game.zip {:08X}\n", crc32fast::hash(&bytes)),
        )
        .unwrap();
        let storage = Storage::open(&archive, false).unwrap();
        let reads = storage.reads();
        let error = check_volumes_cancellable(&storage, &|| reads.done.load(Ordering::Relaxed) > 0)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("cancelled. Nothing was modified")
        );
        assert_eq!(reads.done.load(Ordering::Relaxed), 128 * 1024);
        assert!(!storage.sfv_checked());
        assert_eq!(fs::read(&archive).unwrap(), bytes);
        assert!(check_volumes(&storage).unwrap().is_some());
    }

    #[test]
    fn volume_names_match_only_the_same_set() {
        for (first, next) in [
            ("game.7z.001", "game.7z.003"),
            ("game.7z.0001", "game.7z.0002"),
            ("game.7z.001", "game.7z.1000"),
            ("game.z01", "game.z02"),
            ("game.z01", "game.z100"),
            ("game.z01", "game.zip"),
            ("GAME.Z01", "GAME.ZIP"),
            ("game.part01.rar", "game.part02.rar"),
            ("game.rar", "game.r00"),
        ] {
            assert!(same_volume_set(first, next), "{first} vs {next}");
        }
        for (first, other) in [
            ("game.zip", "game-notes.txt"),
            ("game.zip", "game.z01"),
            ("game.7z.001", "game.7z.notes"),
            ("game.7z.001", "game.7z.0002"),
            ("notes.001", "notes.002"),
            ("game.z01", "game.z00"),
            ("game.z01", "game.z001"),
            ("game.z01", "game-other.zip"),
            ("game.rar", "game-extra.r00"),
        ] {
            assert!(!same_volume_set(first, other), "{first} vs {other}");
        }
    }

    #[test]
    fn ignores_non_eight_digit_or_signed_crc_tokens() {
        let content = "\
game.zip 1234
game.zip +1234567
Archive version 2
game.zip 123456789
valid.zip 0A1B2C3D
";
        assert_eq!(
            parse_sfv(content),
            vec![SfvEntry {
                file_name: "valid.zip".into(),
                crc32: 0x0A1B2C3D,
            }]
        );
    }

    /// Notepad and PowerShell start a file with a byte order mark. It is not
    /// part of the first name, so that volume keeps its checksum.
    #[test]
    fn a_byte_order_mark_is_not_part_of_the_first_name() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("game.7z.001");
        fs::write(&first, b"one").unwrap();
        fs::write(first.with_extension("002"), b"two").unwrap();
        let sfv = dir.path().join("game.7z.sfv");
        fs::write(
            &sfv,
            format!(
                "\u{feff}game.7z.001 {:08X}\r\ngame.7z.002 {:08X}\r\n",
                crc32fast::hash(b"one"),
                crc32fast::hash(b"two")
            ),
        )
        .unwrap();
        let storage = Storage::open(&first, false).unwrap();
        assert_eq!(check_volumes(&storage).unwrap(), Some(sfv));

        // A single archive whose one line has the mark is still checked.
        let archive = dir.path().join("lone.zip");
        fs::write(&archive, b"damaged").unwrap();
        fs::write(dir.path().join("lone.sfv"), "\u{feff}lone.zip 00000000\r\n").unwrap();
        let storage = Storage::open(&archive, false).unwrap();
        let error = check_volumes(&storage).unwrap_err().to_string();
        assert!(
            error.contains("lone.zip does not match its CRC-32"),
            "{error}"
        );
    }

    /// Windows PowerShell 5.1 saves `>` and `Out-File` output as UTF-16.
    /// Read as UTF-8 nothing in it matched, so the volumes went unchecked.
    #[test]
    fn a_utf16_sfv_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("lone.zip");
        fs::write(&archive, b"damaged").unwrap();
        let bytes: Vec<u8> = [0xff, 0xfe]
            .into_iter()
            .chain(
                "lone.zip 00000000\r\n"
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes),
            )
            .collect();
        fs::write(dir.path().join("lone.sfv"), bytes).unwrap();
        let storage = Storage::open(&archive, false).unwrap();
        let error = check_volumes(&storage).unwrap_err().to_string();
        assert!(
            error.contains("lone.zip does not match its CRC-32"),
            "{error}"
        );
    }

    #[test]
    fn missing_split_zip_part_in_zip_sfv_is_refused_before_reading() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("game.z01");
        let last = dir.path().join("game.zip");
        fs::write(&first, b"part1").unwrap();
        fs::write(&last, b"index").unwrap();
        fs::write(
            dir.path().join("game.zip.sfv"),
            format!(
                "game.z01 {:08X}\ngame.z02 12345678\ngame.zip {:08X}\n",
                crc32fast::hash(b"part1"),
                crc32fast::hash(b"index")
            ),
        )
        .unwrap();
        let storage = Storage::open(&first, false).unwrap();
        let error = check_volumes(&storage).unwrap_err().to_string();
        assert!(error.contains("game.z02 listed in game.zip.sfv is missing"));
        assert!(!storage.sfv_checked());
        assert_eq!(storage.reads().done.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn missing_four_digit_numbered_part_is_refused_before_reading() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("game.7z.0001");
        fs::write(&first, b"part1").unwrap();
        fs::write(
            dir.path().join("game.7z.sfv"),
            format!(
                "game.7z.0001 {:08X}\ngame.7z.0002 12345678\n",
                crc32fast::hash(b"part1")
            ),
        )
        .unwrap();
        let storage = Storage::open(&first, false).unwrap();
        let error = check_volumes(&storage).unwrap_err().to_string();
        assert!(error.contains("game.7z.0002 listed in game.7z.sfv is missing"));
        assert!(!storage.sfv_checked());
        assert_eq!(storage.reads().done.load(Ordering::Relaxed), 0);
    }
    #[test]
    fn a_split_zip_volume_after_a_gap_names_the_segment_not_the_zip() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("game.z01");
        let later = dir.path().join("game.z03");
        let last = dir.path().join("game.zip");
        fs::write(&first, b"part1").unwrap();
        fs::write(&later, b"part3").unwrap();
        fs::write(&last, b"index").unwrap();
        fs::write(
            dir.path().join("game.zip.sfv"),
            format!(
                "game.z01 {:08X}\ngame.z03 {:08X}\ngame.zip {:08X}\n",
                crc32fast::hash(b"part1"),
                crc32fast::hash(b"part3"),
                crc32fast::hash(b"index")
            ),
        )
        .unwrap();
        let storage = Storage::open(&first, false).unwrap();
        let error = check_volumes(&storage).unwrap_err().to_string();
        assert!(
            error
                .contains("game.z03 listed in game.zip.sfv comes after game.z02, which is missing"),
            "{error}"
        );
        assert!(!storage.sfv_checked());
        assert_eq!(storage.reads().done.load(Ordering::Relaxed), 0);
    }

    fn entry(file_name: &str, crc32: u32) -> SfvEntry {
        SfvEntry {
            file_name: file_name.into(),
            crc32,
        }
    }

    #[test]
    fn a_byte_order_mark_and_crlf_are_not_part_of_names() {
        let content = "\u{feff}; comment\r\n\u{feff}a.zip 0A1B2C3D\r\nb.zip 11111111\r\n\r\n";
        assert_eq!(
            parse_sfv(content),
            [entry("a.zip", 0x0A1B2C3D), entry("b.zip", 0x11111111)]
        );
    }

    /// The checksum is the last word, so every space before it belongs to
    /// the name, and a tab or a run of spaces separates it as well as one.
    #[test]
    fn names_keep_their_spaces() {
        let content = "My Game  v2.zip 0A1B2C3D\nTabbed name.zip\t11111111\n\
                       wide.zip     22222222\n  lead.zip 33333333  \n";
        assert_eq!(
            parse_sfv(content),
            [
                entry("My Game  v2.zip", 0x0A1B2C3D),
                entry("Tabbed name.zip", 0x11111111),
                entry("wide.zip", 0x22222222),
                entry("lead.zip", 0x33333333),
            ]
        );
    }

    /// An asterisk is not a binary marker in an `.sfv`, which has none: it is
    /// part of the name, and matches no volume called without it.
    #[test]
    fn an_asterisk_is_part_of_the_name() {
        assert_eq!(
            parse_sfv("*a.zip 0A1B2C3D\n"),
            [entry("*a.zip", 0x0A1B2C3D)]
        );
    }

    /// Bytes that are not UTF-8 in one name don't hide the lines around it.
    #[test]
    fn a_name_that_is_not_utf8_leaves_the_other_lines() {
        let bytes = b"caf\xe9.zip 0A1B2C3D\n\xff\xff 11111111\nb.zip 22222222\n";
        assert_eq!(
            parse_sfv(&text_of(bytes)),
            [
                entry("caf\u{fffd}.zip", 0x0A1B2C3D),
                entry("\u{fffd}\u{fffd}", 0x11111111),
                entry("b.zip", 0x22222222),
            ]
        );
    }

    /// A volume listed twice is checked against its first checksum, as a
    /// SHA-256 file's first hash for a name is the one kept.
    #[test]
    fn the_first_checksum_of_a_volume_listed_twice_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("game.zip");
        fs::write(&archive, b"archive").unwrap();
        let right = crc32fast::hash(b"archive");
        let wrong = right ^ 1;
        let sfv = dir.path().join("game.zip.sfv");

        fs::write(
            &sfv,
            format!("game.zip {right:08X}\nGAME.ZIP {wrong:08X}\n"),
        )
        .unwrap();
        let storage = Storage::open(&archive, false).unwrap();
        assert_eq!(check_volumes(&storage).unwrap(), Some(sfv.clone()));

        fs::write(
            &sfv,
            format!("game.zip {wrong:08X}\ngame.zip {right:08X}\n"),
        )
        .unwrap();
        let storage = Storage::open(&archive, false).unwrap();
        let error = check_volumes(&storage).unwrap_err().to_string();
        assert!(
            error.contains("game.zip does not match its CRC-32"),
            "{error}"
        );
        assert!(!storage.sfv_checked());
    }

    #[test]
    fn very_long_lines_are_read_or_passed_over_whole() {
        let name = format!("{}.zip", "n".repeat(64 * 1024));
        let content = format!(
            "{}\n{name} 0A1B2C3D\n{} 11111111\nb.zip 22222222\n",
            "x".repeat(1 << 20),
            "1".repeat(1 << 20),
        );
        assert_eq!(
            parse_sfv(&content),
            [
                entry(&name, 0x0A1B2C3D),
                entry(&"1".repeat(1 << 20), 0x11111111),
                entry("b.zip", 0x22222222),
            ]
        );
    }

    #[test]
    fn oversized_sfv_file_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("game.zip");
        fs::write(&archive, b"data").unwrap();
        let sfv = dir.path().join("game.sfv");
        let f = fs::File::create(&sfv).unwrap();
        f.set_len((4 << 20) + 1).unwrap();
        drop(f);
        let storage = Storage::open(&archive, false).unwrap();
        assert!(find_sfv(&storage).is_none());
    }
}
