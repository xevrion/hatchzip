use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Plain archive extensions that never take part in a split set.
const PLAIN_EXTENSIONS: &[&str] = &[
    "7z", "tar", "tgz", "gz", "tbz2", "tbz", "bz2", "txz", "xz", "zst", "tzst",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lookup {
    Missing,
    Unique,
    Ambiguous,
    NonFile,
}

/// Snapshot of one folder's entries, indexed by exact and folded file names.
#[derive(Debug, Default)]
struct DirIndex {
    /// Whether this folder distinguishes file name case.
    case_sensitive: bool,
    /// Exact regular file names in the folder.
    exact: HashSet<String>,
    /// Regular files in the folder: folded name -> exact file names.
    files: HashMap<String, Vec<String>>,
    /// Exact non-regular entries (directories, symlinks, unreadable entries).
    exact_non_files: HashSet<String>,
    /// Folded non-regular entries.
    non_files: HashSet<String>,
    /// Any entry (file or directory) ending in `.hatchzip`, folded.
    journals: HashSet<String>,
}

/// Case-folds a file name for case-insensitive lookup without conflating
/// code points that NTFS `$UpCase` keeps distinct (`K`, `İ`, `ẞ`, `ß`/`ss`).
fn fold_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        match c {
            '\u{212A}' | '\u{0130}' | '\u{1E9E}' => out.push(c),
            _ => {
                for lc in c.to_lowercase() {
                    out.push(lc);
                }
            }
        }
    }
    out
}

fn flip_first_ascii_letter(name: &str) -> Option<String> {
    let pos = name.bytes().position(|b| b.is_ascii_alphabetic())?;
    let mut bytes = name.as_bytes().to_vec();
    bytes[pos] ^= b'a' ^ b'A';
    String::from_utf8(bytes).ok()
}

impl DirIndex {
    fn from_dir(dir: &Path) -> Option<Self> {
        let mut index = Self::default();
        let read = fs::read_dir(dir).ok()?;
        for entry in read {
            let Ok(entry) = entry else {
                continue;
            };
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let folded = fold_name(&name);
            if folded.ends_with(".hatchzip") {
                index.journals.insert(folded.clone());
            }
            match entry.file_type() {
                Ok(ft) if ft.is_file() => {
                    index.exact.insert(name.clone());
                    index.files.entry(folded).or_default().push(name);
                }
                _ => {
                    index.exact_non_files.insert(name);
                    index.non_files.insert(folded);
                }
            }
        }
        index.case_sensitive = index.detect_case_sensitivity(dir);
        Some(index)
    }

    fn detect_case_sensitivity(&self, dir: &Path) -> bool {
        if self.files.values().any(|names| names.len() > 1) {
            return true;
        }
        for name in self.exact.iter().chain(self.exact_non_files.iter()) {
            let Some(flipped) = flip_first_ascii_letter(name) else {
                continue;
            };
            if self.exact.contains(&flipped) || self.exact_non_files.contains(&flipped) {
                return true;
            }
            return dir.join(flipped).symlink_metadata().is_err();
        }
        true
    }

    #[cfg(test)]
    fn from_names(files: &[&str], non_files: &[&str], case_sensitive: bool) -> Self {
        let mut index = Self {
            case_sensitive,
            ..Self::default()
        };
        for &name in files {
            let folded = fold_name(name);
            if folded.ends_with(".hatchzip") {
                index.journals.insert(folded.clone());
            }
            index.exact.insert(name.to_owned());
            index.files.entry(folded).or_default().push(name.to_owned());
        }
        for &name in non_files {
            let folded = fold_name(name);
            if folded.ends_with(".hatchzip") {
                index.journals.insert(folded.clone());
            }
            index.exact_non_files.insert(name.to_owned());
            index.non_files.insert(folded);
        }
        index
    }

    fn lookup(&self, name: &str) -> Lookup {
        let folded = fold_name(name);
        if self.case_sensitive {
            if self.exact_non_files.contains(name) {
                return Lookup::NonFile;
            }
            if !self.exact.contains(name) {
                return Lookup::Missing;
            }
            if self.non_files.contains(&folded) {
                return Lookup::Ambiguous;
            }
            match self.files.get(&folded).map(Vec::len) {
                Some(1) => Lookup::Unique,
                _ => Lookup::Ambiguous,
            }
        } else {
            if self.non_files.contains(&folded) {
                return Lookup::NonFile;
            }
            match self.files.get(&folded).map(Vec::len) {
                None | Some(0) => Lookup::Missing,
                Some(1) => Lookup::Unique,
                Some(_) => Lookup::Ambiguous,
            }
        }
    }

    fn any_present(&self, name: &str) -> bool {
        if self.case_sensitive {
            self.exact.contains(name) || self.exact_non_files.contains(name)
        } else {
            let folded = fold_name(name);
            self.files.contains_key(&folded) || self.non_files.contains(&folded)
        }
    }

    fn has_journal(&self, first_volume_name: &str) -> bool {
        let mut key = fold_name(first_volume_name);
        key.push_str(".hatchzip");
        self.journals.contains(&key)
    }
}

/// Validates Explorer selections against the folders they live in, caching
/// directory listings across a multi-file selection.
#[derive(Debug, Default)]
pub(super) struct Checker {
    dirs: HashMap<PathBuf, Option<DirIndex>>,
}

impl Checker {
    /// Whether `path` names a standalone archive or a member of one
    /// unambiguous split set on disk that contains `path`.
    pub(super) fn is_archive(&mut self, path: &Path) -> bool {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            return false;
        };
        if PLAIN_EXTENSIONS.iter().any(|e| ext.eq_ignore_ascii_case(e)) {
            return path
                .symlink_metadata()
                .ok()
                .is_some_and(|m| m.file_type().is_file());
        }
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let dir = self
            .dirs
            .entry(parent.to_path_buf())
            .or_insert_with(|| DirIndex::from_dir(parent));
        let Some(dir) = dir.as_ref() else {
            return false;
        };
        accepts_in_dir(name, dir)
    }
}

fn accepts_in_dir(name: &str, dir: &DirIndex) -> bool {
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    if stem.is_empty() || ext.is_empty() {
        return false;
    }
    if dir.lookup(name) != Lookup::Unique {
        return false;
    }
    if PLAIN_EXTENSIONS.iter().any(|e| ext.eq_ignore_ascii_case(e)) {
        return true;
    }
    if ext.eq_ignore_ascii_case("zip") {
        return accept_zip_tail(stem, ext, dir);
    }
    if ext.eq_ignore_ascii_case("rar") {
        return accept_rar_file(stem, ext, dir);
    }
    if let Some((digits, n)) = parse_numbered_ext(ext) {
        return accept_numbered(stem, digits, n, dir);
    }
    if let Some((n, is_two_digit)) = parse_zip_or_rar_z_ext(ext) {
        return accept_z_segment(stem, ext, n, is_two_digit, dir);
    }
    if let Some(index) = parse_old_rar_r_to_y(ext) {
        let upper = !ext.chars().any(|c| c.is_ascii_lowercase());
        return accept_old_rar_continuation(stem, upper, index, dir);
    }
    false
}

/// Numbered extension `.001`, `.002`, `.1000` (at least 3 ASCII digits, > 0).
fn parse_numbered_ext(ext: &str) -> Option<(&str, u64)> {
    let bytes = ext.as_bytes();
    if bytes.len() < 3 || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let n = ext.parse::<u64>().ok()?;
    (n >= 1).then_some((ext, n))
}

/// `.z00`..`.z99` or `.z100`+ (no leading zero past 2 digits). Returns the
/// numeric value and whether the digit run is exactly two digits (`.z00`..`.z99`,
/// which can also be an old-style RAR volume).
fn parse_zip_or_rar_z_ext(ext: &str) -> Option<(usize, bool)> {
    let bytes = ext.as_bytes();
    let [b'z' | b'Z', digits @ ..] = bytes else {
        return None;
    };
    if digits.len() < 2 || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    if digits.len() > 2 && digits[0] == b'0' {
        return None;
    }
    let n = std::str::from_utf8(digits).ok()?.parse::<usize>().ok()?;
    Some((n, digits.len() == 2))
}

/// Old-style RAR continuation `.r00`..`.y99` (indices 1..=800; `.z00`..`.z99`
/// are handled by `parse_zip_or_rar_z_ext` because they overlap split ZIP).
fn parse_old_rar_r_to_y(ext: &str) -> Option<usize> {
    #[cfg(not(feature = "rar"))]
    {
        let _ = ext;
        None
    }
    #[cfg(feature = "rar")]
    {
        let [first, d1, d2] = *ext.as_bytes() else {
            return None;
        };
        let lower = first.to_ascii_lowercase();
        if !(b'r'..=b'y').contains(&lower) || !d1.is_ascii_digit() || !d2.is_ascii_digit() {
            return None;
        }
        let n =
            usize::from(lower - b'r') * 100 + usize::from(d1 - b'0') * 10 + usize::from(d2 - b'0');
        Some(n + 1)
    }
}

fn has_inner_extension(stem: &str) -> bool {
    Path::new(stem)
        .extension()
        .is_some_and(|inner| !inner.is_empty())
}

fn accept_numbered(stem: &str, digits: &str, clicked_n: u64, dir: &DirIndex) -> bool {
    if !has_inner_extension(stem) {
        // Bare `foo.001` (no dot in stem) is treated as a standalone single
        // file by `storage::split_suffix`, matching `EXTENSIONS` ("001").
        return digits == "001" && !stem.contains('.');
    }
    let width = digits.len();
    // If the clicked number has no leading zero and is wider than 3 digits
    // (e.g. `.1000`), a narrower first volume (`.001`) makes the set ambiguous
    // or disagrees with fixed-width resolution.
    if digits.as_bytes()[0] != b'0' && width > 3 {
        for narrow in 3..width {
            let first = format!("{stem}.{:0narrow$}", 1u64);
            if dir.any_present(&first) {
                return false;
            }
        }
    }
    let mut max_contig = 0u64;
    loop {
        let Some(next_n) = max_contig.checked_add(1) else {
            return false;
        };
        let part = format!("{stem}.{next_n:0width$}");
        match dir.lookup(&part) {
            Lookup::Unique => max_contig = next_n,
            Lookup::Missing => break,
            Lookup::Ambiguous | Lookup::NonFile => return false,
        }
    }
    max_contig > 0 && clicked_n <= max_contig
}

fn zip_segment_name(stem: &str, disk_one_based: usize) -> String {
    format!("{stem}.z{disk_one_based:02}")
}

fn rar_hijacks_z_names(stem: &str, dir: &DirIndex) -> bool {
    // `storage::rar_naming` runs even without the `rar` feature, so `.rar` +
    // `.y99` claims `.zNN` and breaks `.zip` split resolution in all builds.
    let has_rar =
        dir.any_present(&format!("{stem}.rar")) || dir.any_present(&format!("{stem}.RAR"));
    let has_y99 =
        dir.any_present(&format!("{stem}.y99")) || dir.any_present(&format!("{stem}.Y99"));
    has_rar && has_y99
}

/// Checks whether `<stem>.z01`..`<stem>.zNN` + `<stem>.zip` form a contiguous,
/// unambiguous native split ZIP set and returns the number of `.zNN` segments.
fn split_zip_contiguous_segments(stem: &str, upper: bool, dir: &DirIndex) -> Option<usize> {
    let tail = if upper {
        format!("{stem}.ZIP")
    } else {
        format!("{stem}.zip")
    };
    if dir.lookup(&tail) != Lookup::Unique {
        return None;
    }
    let seg_name = |disk: usize| {
        if upper {
            format!("{stem}.Z{disk:02}")
        } else {
            zip_segment_name(stem, disk)
        }
    };
    let mut count = 0usize;
    loop {
        let next = count.checked_add(1)?;
        match dir.lookup(&seg_name(next)) {
            Lookup::Unique => count = next,
            Lookup::Missing => break,
            Lookup::Ambiguous | Lookup::NonFile => return None,
        }
    }
    if count == 0 {
        return None;
    }
    // Reject if a higher `.zNN` exists past a gap (e.g. `.z01` + `.z03` + `.zip`).
    let stem_prefix = format!("{}.z", fold_name(stem));
    let has_beyond = dir.files.keys().chain(dir.non_files.iter()).any(|lower| {
        let Some(rest) = lower.strip_prefix(&stem_prefix) else {
            return false;
        };
        if rest.len() < 2
            || !rest.bytes().all(|b| b.is_ascii_digit())
            || (rest.len() > 2 && rest.as_bytes()[0] == b'0')
        {
            return false;
        }
        rest.parse::<usize>().is_ok_and(|n| n > count)
    });
    if has_beyond {
        return None;
    }
    Some(count)
}

fn accept_zip_tail(stem: &str, ext: &str, dir: &DirIndex) -> bool {
    let upper = !ext.chars().any(|c| c.is_ascii_lowercase());
    let first = if upper {
        format!("{stem}.Z01")
    } else {
        zip_segment_name(stem, 1)
    };
    if !dir.any_present(&first) && !dir.has_journal(&first) {
        return true;
    }
    if rar_hijacks_z_names(stem, dir) {
        return false;
    }
    split_zip_contiguous_segments(stem, upper, dir).is_some()
}

fn accept_z_segment(stem: &str, ext: &str, n: usize, is_two_digit: bool, dir: &DirIndex) -> bool {
    let upper = !ext.chars().any(|c| c.is_ascii_lowercase());
    let rar_claims = is_two_digit && rar_hijacks_z_names(stem, dir);
    if n == 0 {
        // `.z00` is never a native split ZIP segment; only old-style RAR index 801.
        if !rar_claims {
            return false;
        }
        return accept_old_rar_continuation(stem, upper, 801, dir);
    }
    if rar_claims {
        // If a split ZIP tail also exists, `.zNN` is ambiguous between old RAR
        // and native split ZIP.
        if dir.any_present(&format!("{stem}.zip")) || dir.any_present(&format!("{stem}.ZIP")) {
            return false;
        }
        return accept_old_rar_continuation(stem, upper, 801 + n, dir);
    }
    split_zip_contiguous_segments(stem, upper, dir).is_some_and(|count| n <= count)
}

fn accept_rar_file(stem: &str, ext: &str, dir: &DirIndex) -> bool {
    #[cfg(not(feature = "rar"))]
    {
        let _ = (stem, ext, dir);
        false
    }
    #[cfg(feature = "rar")]
    {
        let upper = !ext.chars().any(|c| c.is_ascii_lowercase());
        let lower = stem.to_ascii_lowercase();
        if let Some((before_lower, digits)) = lower.rsplit_once(".part")
            && !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_digit())
        {
            let before = &stem[..before_lower.len()];
            if before.is_empty() {
                return false;
            }
            let Ok(clicked_n) = digits.parse::<u64>() else {
                return false;
            };
            if clicked_n == 0 {
                return false;
            }
            let width = digits.len();
            let part_name = |n: u64, w: usize| {
                let suffix = format!(".part{n:0w$}.rar");
                if upper {
                    format!("{before}{}", suffix.to_uppercase())
                } else {
                    format!("{before}{suffix}")
                }
            };
            if digits.as_bytes()[0] != b'0' && width > 1 {
                for narrow in 1..width {
                    if dir.any_present(&part_name(1, narrow)) {
                        return false;
                    }
                }
            }
            let mut max_contig = 0u64;
            loop {
                let Some(next_n) = max_contig.checked_add(1) else {
                    return false;
                };
                match dir.lookup(&part_name(next_n, width)) {
                    Lookup::Unique => max_contig = next_n,
                    Lookup::Missing => break,
                    Lookup::Ambiguous | Lookup::NonFile => return false,
                }
            }
            return max_contig > 0 && clicked_n <= max_contig;
        }
        // Plain `<stem>.rar`: standalone unless `<stem>.r00` exists next to it.
        let r00 = old_rar_volume_name(stem, upper, 1).unwrap();
        if !dir.any_present(&r00) {
            return true;
        }
        old_rar_max_contiguous(stem, upper, dir).is_some()
    }
}

#[cfg(feature = "rar")]
fn old_rar_volume_name(stem: &str, upper: bool, index: usize) -> Option<String> {
    let suffix = if index == 0 {
        ".rar".to_owned()
    } else {
        let n = index - 1;
        let letter = u8::try_from(n / 100)
            .ok()
            .and_then(|l| b'r'.checked_add(l))
            .filter(|l| *l <= b'z')?;
        format!(".{}{:02}", letter as char, n % 100)
    };
    if upper {
        Some(format!("{stem}{}", suffix.to_uppercase()))
    } else {
        Some(format!("{stem}{suffix}"))
    }
}

#[cfg(feature = "rar")]
fn old_rar_max_contiguous(stem: &str, upper: bool, dir: &DirIndex) -> Option<usize> {
    if dir.lookup(&old_rar_volume_name(stem, upper, 0)?) != Lookup::Unique {
        return None;
    }
    let mut max_idx = 0usize;
    while let Some(next_idx) = max_idx.checked_add(1) {
        let Some(name) = old_rar_volume_name(stem, upper, next_idx) else {
            break;
        };
        match dir.lookup(&name) {
            Lookup::Unique => max_idx = next_idx,
            Lookup::Missing => break,
            Lookup::Ambiguous | Lookup::NonFile => return None,
        }
    }
    Some(max_idx)
}

fn accept_old_rar_continuation(
    stem: &str,
    upper: bool,
    clicked_index: usize,
    dir: &DirIndex,
) -> bool {
    #[cfg(not(feature = "rar"))]
    {
        let _ = (stem, upper, clicked_index, dir);
        false
    }
    #[cfg(feature = "rar")]
    {
        old_rar_max_contiguous(stem, upper, dir).is_some_and(|max_idx| clicked_index <= max_idx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hatchzip_shell::EXTENSIONS;

    fn touch(dir: &Path, names: &[&str]) -> Vec<PathBuf> {
        names
            .iter()
            .map(|n| {
                let p = dir.join(n);
                fs::write(&p, []).unwrap();
                p
            })
            .collect()
    }

    #[test]
    fn extensions_stay_covered() {
        for &ext in EXTENSIONS {
            let name = match ext {
                "001" => "game.7z.001".to_owned(),
                "z01" => "game.z01".to_owned(),
                "r00" => "game.r00".to_owned(),
                other => format!("game.{other}"),
            };
            let dir = match ext {
                "z01" => DirIndex::from_names(&["game.z01", "game.zip"], &[], false),
                "r00" => DirIndex::from_names(&["game.rar", "game.r00"], &[], false),
                _ => DirIndex::from_names(&[&name], &[], false),
            };
            assert!(
                accepts_in_dir(&name, &dir),
                "extension .{ext} from hatchzip_shell::EXTENSIONS is not handled"
            );
        }
    }

    #[test]
    fn accepts_standalone_and_valid_split_sets_on_disk() {
        let temp = tempfile::tempdir().unwrap();
        let files = touch(
            temp.path(),
            &[
                "game.zip",
                "single.7z",
                "archive.tar.gz",
                "foo.001",
                "pack.7z.001",
                "pack.7z.002",
                "pack.7z.003",
                "wide.zip.0001",
                "wide.zip.0002",
                "空 & 100%.ZIP.001",
                "空 & 100%.ZIP.002",
                "split.z01",
                "split.z02",
                "split.zip",
            ],
        );
        let mut checker = Checker::default();
        for path in &files {
            assert!(
                checker.is_archive(path),
                "expected accept for {}",
                path.display()
            );
        }
    }

    #[test]
    fn rejects_numbered_volume_outside_resolved_set() {
        let temp = tempfile::tempdir().unwrap();
        touch(
            temp.path(),
            &[
                "wide.zip.0001",
                "wide.zip.0002",
                "wide.zip.1000",
                "short.zip.001",
                "short.zip.002",
                "short.zip.008",
                "orphan.7z.002",
                "zero.7z.000",
            ],
        );
        let mut checker = Checker::default();
        assert!(checker.is_archive(&temp.path().join("wide.zip.0001")));
        assert!(checker.is_archive(&temp.path().join("wide.zip.0002")));
        assert!(!checker.is_archive(&temp.path().join("wide.zip.1000")));

        assert!(checker.is_archive(&temp.path().join("short.zip.001")));
        assert!(checker.is_archive(&temp.path().join("short.zip.002")));
        assert!(!checker.is_archive(&temp.path().join("short.zip.008")));

        assert!(!checker.is_archive(&temp.path().join("orphan.7z.002")));
        assert!(!checker.is_archive(&temp.path().join("zero.7z.000")));
    }

    #[test]
    fn rejects_width_ambiguous_numbered_volume() {
        let mut names = vec!["game.zip.001".to_owned(), "game.zip.002".to_owned()];
        for i in 1..=1000u64 {
            names.push(format!("game.zip.{i:04}"));
        }
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let dir = DirIndex::from_names(&refs, &[], false);
        // `.1000` has both `.001` (width 3) and `.0001` (width 4) present.
        assert!(!accepts_in_dir("game.zip.1000", &dir));
        // Unambiguous members of each width remain accepted.
        assert!(accepts_in_dir("game.zip.002", &dir));
        assert!(accepts_in_dir("game.zip.0002", &dir));

        // Without `.001`, `.0001`..`.1000` unambiguously contains `.1000`.
        let only_wide: Vec<&str> = names[2..].iter().map(String::as_str).collect();
        let dir_wide = DirIndex::from_names(&only_wide, &[], false);
        assert!(accepts_in_dir("game.zip.1000", &dir_wide));
    }

    #[test]
    fn rejects_non_archives_and_invalid_volume_names() {
        let temp = tempfile::tempdir().unwrap();
        let files = touch(
            temp.path(),
            &[
                "README",
                "notes.txt",
                "photo.jpg",
                "foo.002",
                "notes.2026",
                ".hidden.001",
                ".hidden.002",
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
                "game.zip.99999999999999999999999",
            ],
        );
        let mut checker = Checker::default();
        for path in &files {
            assert!(
                !checker.is_archive(path),
                "expected reject for {}",
                path.display()
            );
        }
    }

    #[test]
    fn rejects_split_zip_gaps_missing_tail_journal_and_case_variants() {
        // Missing `.zip` tail.
        let no_tail = DirIndex::from_names(&["game.z01", "game.z02"], &[], false);
        assert!(!accepts_in_dir("game.z01", &no_tail));
        assert!(!accepts_in_dir("game.z02", &no_tail));

        // Gap at `.z02`.
        let gap = DirIndex::from_names(&["game.z01", "game.z03", "game.zip"], &[], false);
        assert!(!accepts_in_dir("game.z03", &gap));
        assert!(!accepts_in_dir("game.z01", &gap));
        assert!(!accepts_in_dir("game.zip", &gap));

        // Orphaned `.z01.hatchzip` journal next to `.zip`.
        let journal = DirIndex::from_names(&["game.zip"], &["game.z01.hatchzip"], false);
        assert!(!accepts_in_dir("game.zip", &journal));

        // Case-variant ambiguity (`Game.Zip` + `Game.ZIP`) in a case-sensitive folder.
        let case_conflict = DirIndex::from_names(&["Game.Z01", "Game.Zip", "Game.ZIP"], &[], true);
        assert!(!accepts_in_dir("Game.Z01", &case_conflict));
        assert!(!accepts_in_dir("Game.Zip", &case_conflict));
        assert!(!accepts_in_dir("Game.ZIP", &case_conflict));

        // Case-variant ambiguity in numbered set.
        let num_conflict =
            DirIndex::from_names(&["game.zip.001", "GAME.ZIP.001", "game.zip.002"], &[], true);
        assert!(!accepts_in_dir("game.zip.002", &num_conflict));

        // Case-sensitive folder rejects mismatched sibling casing; case-insensitive accepts it.
        let cs_mismatch = DirIndex::from_names(&["CAFÉ.ZIP.001", "café.zip.002"], &[], true);
        assert!(!accepts_in_dir("café.zip.002", &cs_mismatch));
        let ci_match = DirIndex::from_names(&["CAFÉ.ZIP.001", "café.zip.002"], &[], false);
        assert!(accepts_in_dir("café.zip.002", &ci_match));

        // NTFS `$UpCase` distinct pairs stay distinct even in case-insensitive mode.
        let eszett = DirIndex::from_names(&["straße.zip.001", "STRASSE.ZIP.001"], &[], false);
        assert!(accepts_in_dir("straße.zip.001", &eszett));
        let kelvin = DirIndex::from_names(&["K.zip.001", "\u{212A}.zip.002"], &[], false);
        assert!(!accepts_in_dir("\u{212A}.zip.002", &kelvin));
    }

    #[test]
    fn rejects_directories_spoofing_archives_or_volumes() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join("fake.7z")).unwrap();
        fs::create_dir(temp.path().join("game.7z.001")).unwrap();
        fs::write(temp.path().join("game.7z.002"), []).unwrap();
        fs::create_dir(temp.path().join("split.z01")).unwrap();
        fs::write(temp.path().join("split.zip"), []).unwrap();

        let mut checker = Checker::default();
        assert!(!checker.is_archive(&temp.path().join("fake.7z")));
        assert!(!checker.is_archive(&temp.path().join("game.7z.001")));
        assert!(!checker.is_archive(&temp.path().join("game.7z.002")));
        assert!(!checker.is_archive(&temp.path().join("split.zip")));
    }

    #[test]
    fn rar_volumes_require_unambiguous_containing_set() {
        let want = cfg!(feature = "rar");

        // Standalone `.rar`.
        let standalone = DirIndex::from_names(&["solo.rar"], &[], false);
        assert_eq!(accepts_in_dir("solo.rar", &standalone), want);

        // Old-style `.rar` + `.r00` + `.r01`.
        let old = DirIndex::from_names(&["game.rar", "game.r00", "Game.R01"], &[], false);
        assert_eq!(accepts_in_dir("game.rar", &old), want);
        assert_eq!(accepts_in_dir("game.r00", &old), want);
        assert_eq!(accepts_in_dir("Game.R01", &old), want);

        // Case-sensitive folder rejects mixed-case `.R01` next to lowercase `.rar`/`.r00`.
        let old_cs = DirIndex::from_names(&["game.rar", "game.r00", "Game.R01"], &[], true);
        assert!(!accepts_in_dir("Game.R01", &old_cs));

        // Old-style gap (`.r01` without `.r00`) and lone `.r00`.
        let old_gap = DirIndex::from_names(&["game.rar", "game.r01"], &[], false);
        assert!(!accepts_in_dir("game.r01", &old_gap));
        let lone_r00 = DirIndex::from_names(&["game.r00"], &[], false);
        assert!(!accepts_in_dir("game.r00", &lone_r00));

        // New-style `.partN.rar` valid, gap, zero, empty stem, width ambiguity.
        let part_ok = DirIndex::from_names(&["game.part1.rar", "Game.Part2.rar"], &[], false);
        assert_eq!(accepts_in_dir("Game.Part2.rar", &part_ok), want);

        let part_gap = DirIndex::from_names(
            &["game.part1.rar", "game.part2.rar", "game.part10.rar"],
            &[],
            false,
        );
        assert!(!accepts_in_dir("game.part10.rar", &part_gap));

        let part_zero = DirIndex::from_names(
            &["game.part0.rar", "game.part00.rar", ".part1.rar"],
            &[],
            false,
        );
        assert!(!accepts_in_dir("game.part0.rar", &part_zero));
        assert!(!accepts_in_dir("game.part00.rar", &part_zero));
        assert!(!accepts_in_dir(".part1.rar", &part_zero));

        let mut part_ambig: Vec<String> =
            (1..=10).map(|i| format!("game.part{i:02}.rar")).collect();
        part_ambig.push("game.part1.rar".to_owned());
        let part_ambig_refs: Vec<&str> = part_ambig.iter().map(String::as_str).collect();
        let part_ambig_dir = DirIndex::from_names(&part_ambig_refs, &[], false);
        assert!(!accepts_in_dir("game.part10.rar", &part_ambig_dir));
        assert_eq!(accepts_in_dir("game.part02.rar", &part_ambig_dir), want);

        // RAR `.y99` + `.rar` hijacks `.z01` / `.zip` in both default and `rar` builds.
        let hijacked = DirIndex::from_names(
            &["game.rar", "game.y99", "game.z01", "game.zip"],
            &[],
            false,
        );
        assert!(!accepts_in_dir("game.z01", &hijacked));
        assert!(!accepts_in_dir("game.zip", &hijacked));
    }
}
