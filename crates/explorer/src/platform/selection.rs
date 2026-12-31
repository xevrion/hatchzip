use std::path::Path;

use hatchzip_shell::EXTENSIONS;

/// Whether `path` names an archive or a volume of a split archive that the
/// Explorer menu accepts, by its name alone.
pub(super) fn is_archive(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    if EXTENSIONS.iter().any(|e| ext.eq_ignore_ascii_case(e)) {
        return true;
    }
    let bytes = ext.as_bytes();
    // Numbered split volumes (`game.7z.002`, `game.7z.1000`) require a
    // non-empty extension before the part number, matching `storage::split_suffix`
    // so bare numbered names like `notes.2026` or `foo.002` are not taken for
    // volumes.
    if bytes.len() >= 3
        && bytes.iter().all(u8::is_ascii_digit)
        && bytes.iter().any(|&b| b != b'0')
        && path.file_stem().is_some_and(|stem| {
            Path::new(stem)
                .extension()
                .is_some_and(|inner| !inner.is_empty())
        })
    {
        return true;
    }
    // Native split ZIP segments: `.z01`..`.z99`, `.z100`, ...
    if let [b'z' | b'Z', digits @ ..] = bytes
        && digits.len() >= 2
        && digits.iter().all(u8::is_ascii_digit)
        && !(digits.len() > 2 && digits[0] == b'0')
        && digits.iter().any(|&b| b != b'0')
    {
        return true;
    }
    // Old-style RAR volumes: `.r00`..`.z99`.
    #[cfg(feature = "rar")]
    if let [first, d1, d2] = *bytes
        && (b'r'..=b'z').contains(&first.to_ascii_lowercase())
        && d1.is_ascii_digit()
        && d2.is_ascii_digit()
    {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_archives_and_split_volumes() {
        for name in [
            "game.zip",
            "GAME.ZIP",
            "game.7z.001",
            "game.7z.002",
            "game.tar.gz.002",
            "game.7z.1000",
            "空 & 100%.ZIP.012",
            "game.z01",
            "game.z02",
            "GAME.Z02",
            "game.z99",
            "game.z100",
        ] {
            assert!(is_archive(Path::new(name)), "expected accept for {name}");
        }
    }

    #[test]
    fn rejects_non_archives_and_invalid_volume_names() {
        for name in [
            "README",
            "notes.txt",
            "photo.jpg",
            "foo.002",
            "notes.2026",
            ".hidden.002",
            "..002",
            "...002",
            "a..002",
            "game.000",
            "game.7z.000",
            "game.7z.02",
            "game.z1",
            "game.z001",
            "game.z010",
            "game.r0",
            "game.r000",
            "game.q99",
            ".r01",
            ".z02",
        ] {
            assert!(!is_archive(Path::new(name)), "expected reject for {name}");
        }
    }

    #[test]
    fn rar_volumes_follow_rar_feature() {
        let want = cfg!(feature = "rar");
        for name in [
            "game.rar",
            "Game.Part2.rar",
            "game.part10.RAR",
            "game.r00",
            "game.r01",
            "Game.R01",
            "game.s00",
            "game.y99",
            "game.z00",
        ] {
            assert_eq!(
                is_archive(Path::new(name)),
                want,
                "unexpected result for {name} (rar={want})"
            );
        }
    }
}
