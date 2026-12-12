//! Compare the archive with a SHA-256 the person has, before anything is
//! modified: the one a download page lists, to tell a whole file from a
//! partial or different one.

use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::Ordering;

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use crate::archive::storage::{Storage, split_suffix};
use crate::fsutil::text_of;

/// A SHA-256 digest, written as 64 hex digits in either case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sha256Sum([u8; 32]);

impl FromStr for Sha256Sum {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let text = text.trim();
        if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("a SHA-256 is 64 hexadecimal digits, and {text:?} is not");
        }
        let mut sum = [0u8; 32];
        for (byte, pair) in sum.iter_mut().zip(text.as_bytes().chunks(2)) {
            // Every character was checked above.
            *byte = u8::from_str_radix(std::str::from_utf8(pair)?, 16)?;
        }
        Ok(Self(sum))
    }
}

impl fmt::Display for Sha256Sum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
    }
}

/// Reads the archive's volumes in order, as one stream, and compares their
/// SHA-256 with `expected`. For a single file that is the file's hash; for a
/// split set it is the hash of the volumes joined, which is what `cat` of
/// them gives. Reading is counted in `storage.reads()` for a progress bar,
/// and `cancelled` is asked before every chunk.
pub fn check_sha256(
    storage: &Storage,
    expected: &Sha256Sum,
    cancelled: &dyn Fn() -> bool,
) -> Result<()> {
    check(storage, Some(expected), &[], None, cancelled)
}

/// One pass over the volumes for both kinds of hash: `whole` is of all of
/// them joined, `volumes[i]` of volume `i` alone. A volume nothing asks
/// about is not read. `listed_in` names the file the hashes came from, for
/// the message.
fn check(
    storage: &Storage,
    whole: Option<&Sha256Sum>,
    volumes: &[Option<Sha256Sum>],
    listed_in: Option<&str>,
    cancelled: &dyn Fn() -> bool,
) -> Result<()> {
    let own = |i: usize| volumes.get(i).copied().flatten();
    let wanted = |i: usize| whole.is_some() || own(i).is_some();
    let parts = storage.parts();
    storage.expect_reads(
        (0..parts.len())
            .filter(|&i| wanted(i))
            .map(|i| parts[i].len)
            .sum(),
    );
    let reads = storage.reads();
    let source = listed_in.map_or(String::new(), |file| format!(", as {file} lists it"));
    let mut joined = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    for (i, part) in parts.iter().enumerate() {
        if !wanted(i) {
            continue;
        }
        let mut alone = Sha256::new();
        let mut file = storage.checksum_reader(i).with_context(|| {
            format!(
                "opening {} to check its SHA-256. Nothing was modified",
                part.path.display()
            )
        })?;
        // A volume longer than it was when the archive was opened is not
        // the one that was asked about.
        let mut left = part.len;
        while left > 0 {
            if cancelled() {
                bail!("the SHA-256 check was cancelled. Nothing was modified");
            }
            let want = left.min(buf.len() as u64) as usize;
            let n = file.read(&mut buf[..want]).with_context(|| {
                format!(
                    "reading {} to check its SHA-256. Nothing was modified",
                    part.path.display()
                )
            })?;
            if n == 0 {
                bail!(
                    "{} is shorter than it was when it was opened, so its SHA-256 cannot match. \
                     Nothing was modified",
                    part.path.display()
                );
            }
            if whole.is_some() {
                joined.update(&buf[..n]);
            }
            if own(i).is_some() {
                alone.update(&buf[..n]);
            }
            left -= n as u64;
            reads.done.fetch_add(n as u64, Ordering::Relaxed);
        }
        if let Some(expected) = own(i) {
            let found = Sha256Sum(alone.finalize().into());
            if found != expected {
                bail!(
                    "the SHA-256 of {} does not match: a partial or different download? \
                     Expected {expected}{source}, found {found}. Nothing was modified",
                    file_name(&part.path)
                );
            }
        }
    }
    if let Some(expected) = whole {
        let found = Sha256Sum(joined.finalize().into());
        if found != *expected {
            let joined = if parts.len() > 1 {
                ", taken over all volumes joined in order"
            } else {
                ""
            };
            bail!(
                "the archive's SHA-256 does not match: a partial or different download? \
                 Expected {expected}{source}, found {found}{joined}. Nothing was modified"
            );
        }
    }
    Ok(())
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// A checksum file found next to the archive that lists it: `SHA256SUMS`,
/// `sha256sums.txt` or `<archive>.sha256`, as `sha256sum` writes them. It
/// can only stop a run. Anyone who can change the archive can change the
/// file next to it, so a match proves nothing more than a whole download.
#[derive(Debug)]
pub struct ChecksumFile {
    path: PathBuf,
    whole: Option<Sha256Sum>,
    volumes: Vec<Option<Sha256Sum>>,
}

/// Larger than any list of hashes for one folder, and small enough to read
/// whole without thinking about it.
const LARGEST_CHECKSUM_FILE: u64 = 4 << 20;

impl ChecksumFile {
    /// The first of the checksum files next to the archive that has a hash
    /// for it, by file name: for the archive itself, for a split set under
    /// the name its volumes join to (`game.7z` for `game.7z.001`), or for
    /// single volumes.
    pub fn find(storage: &Storage) -> Option<Self> {
        // An archive handed over open has a name, not a folder to look in.
        if storage.is_held() {
            return None;
        }
        let primary = storage.primary();
        let dir = primary.parent().unwrap_or(Path::new(""));
        let parts: Vec<String> = storage
            .parts()
            .iter()
            .map(|part| file_name(&part.path))
            .collect();
        // Only numbered volumes join to a name of their own. Every name of
        // a RAR set or a split ZIP is one of its volumes.
        let joined = (parts.len() > 1)
            .then(|| split_suffix(primary))
            .flatten()
            .map(|(base, ..)| file_name(&base));

        // A hash alone on a line names no file, so it is only taken from
        // the file named after the one it is of.
        let mut candidates = vec![(format!("{}.sha256", file_name(primary)), parts.first())];
        if let Some(joined) = &joined {
            candidates.push((format!("{joined}.sha256"), Some(joined)));
        }
        for name in [
            "SHA256SUMS",
            "sha256sums.txt",
            "SHA256SUMS.txt",
            "sha256sums",
        ] {
            candidates.push((name.to_string(), None));
        }

        for (name, bare) in candidates {
            let path = dir.join(name);
            // Not a folder, a pipe that would never end, or something too
            // large to be a list of hashes.
            let small_file = fs::metadata(&path)
                .is_ok_and(|meta| meta.is_file() && meta.len() <= LARGEST_CHECKSUM_FILE);
            if !small_file {
                continue;
            }
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let mut whole = None;
            let mut volumes = vec![None; parts.len()];
            let sums = parse(&text_of(&bytes), bare.map(String::as_str));
            // Names spelled exactly as on disk first, so a file that lists
            // both game.zip and GAME.zip gives each its own hash. Ignoring
            // case only fills what is still missing.
            for exact in [true, false] {
                for (listed, sum) in &sums {
                    let named = |name: &String| {
                        if exact {
                            name == listed
                        } else {
                            name.eq_ignore_ascii_case(listed)
                        }
                    };
                    // The first hash a name has is the one kept.
                    let slot = if joined.as_ref().is_some_and(named)
                        || (parts.len() == 1 && named(&parts[0]))
                    {
                        &mut whole
                    } else if let Some(i) = parts.iter().position(named) {
                        &mut volumes[i]
                    } else {
                        continue;
                    };
                    slot.get_or_insert(*sum);
                }
            }
            if whole.is_some() || volumes.iter().any(Option::is_some) {
                return Some(Self {
                    path,
                    whole,
                    volumes,
                });
            }
        }
        None
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The hash the file has for the whole archive, if it has one.
    pub fn whole(&self) -> Option<&Sha256Sum> {
        self.whole.as_ref()
    }

    /// How many of the archive's volumes the file has a hash for.
    pub fn volumes(&self) -> usize {
        self.volumes.iter().flatten().count()
    }

    /// Compares the archive with every hash the file has for it, reading
    /// each volume once. `storage` is the one the file was found for.
    pub fn check(&self, storage: &Storage, cancelled: &dyn Fn() -> bool) -> Result<()> {
        check(
            storage,
            self.whole.as_ref(),
            &self.volumes,
            Some(&file_name(&self.path)),
            cancelled,
        )
    }
}

/// The lines `sha256sum` writes: the hash, a space, then a space (text) or a
/// `*` (binary) and the name. Lines of anything else are passed over, and so
/// are names in another folder. `bare` is the name a hash alone on its line
/// is given.
fn parse(content: &str, bare: Option<&str>) -> Vec<(String, Sha256Sum)> {
    let mut sums = Vec::new();
    for line in content.lines() {
        // Notepad and PowerShell start a file with a byte order mark.
        let line = line.trim_start_matches('\u{feff}').trim_end();
        let Some((hex, rest)) = line.split_at_checked(64) else {
            continue;
        };
        let Ok(sum) = hex.parse::<Sha256Sum>() else {
            continue;
        };
        if rest.is_empty() {
            if let Some(name) = bare {
                sums.push((name.to_string(), sum));
            }
            continue;
        }
        let Some(rest) = rest.strip_prefix([' ', '\t']) else {
            continue;
        };
        // Written by hand, the second character is often left out.
        let name = rest.strip_prefix([' ', '*']).unwrap_or(rest);
        let name = name.strip_prefix("./").unwrap_or(name);
        if name.is_empty() || name.contains(['/', '\\']) {
            continue;
        }
        sums.push((name.to_string(), sum));
    }
    sums
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn held_volume_sha256_survives_rename_and_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("game.zip");
        fs::write(&path, b"held").unwrap();
        // The writable handle allows renames even on Windows.
        let storage = Storage::open(&path, true).unwrap();
        fs::rename(&path, dir.path().join("moved.zip")).unwrap();
        let held = Sha256Sum(Sha256::digest(b"held").into());
        let renamed = check_sha256(&storage, &held, &|| false);

        fs::write(&path, b"swap").unwrap();
        let replacement = Sha256Sum(Sha256::digest(b"swap").into());
        let wrong = check_sha256(&storage, &replacement, &|| false);
        let right = check_sha256(&storage, &held, &|| false);

        assert!(wrong.unwrap_err().to_string().contains("does not match"));
        right.unwrap();
        renamed.unwrap();
    }

    #[test]
    fn split_sha256_counts_bytes_in_order_and_reports_a_missing_volume() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("game.zip.001");
        let second = first.with_extension("002");
        fs::write(&first, b"first").unwrap();
        fs::write(&second, b"second").unwrap();
        let storage = Storage::open(&first, false).unwrap();
        let expected = Sha256Sum(Sha256::digest(b"firstsecond").into());
        let reads = storage.reads();
        check_sha256(&storage, &expected, &|| false).unwrap();
        assert_eq!(reads.done.load(Ordering::Relaxed), 11);
        assert_eq!(reads.total.load(Ordering::Relaxed), 11);

        fs::remove_file(&second).unwrap();
        let error = check_sha256(&storage, &expected, &|| false).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("game.zip.002 to check its SHA-256")
        );
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::NotFound
        );
        assert_eq!(reads.done.load(Ordering::Relaxed), 5);
    }

    #[test]
    fn sha256_checks_only_the_recorded_length_and_refuses_early_eof() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("game.zip");
        fs::write(&path, b"abc").unwrap();

        let prefix = Storage::from_parts(&[(path.clone(), 2)], false).unwrap();
        let expected = Sha256Sum(Sha256::digest(b"ab").into());
        check_sha256(&prefix, &expected, &|| false).unwrap();
        assert_eq!(prefix.reads().done.load(Ordering::Relaxed), 2);

        let short = Storage::from_parts(&[(path, 4)], false).unwrap();
        let error = check_sha256(&short, &expected, &|| false).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("shorter than it was when it was opened")
        );
        assert_eq!(short.reads().done.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn parses_hex_in_either_case() {
        let lower = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let a: Sha256Sum = lower.parse().unwrap();
        let b: Sha256Sum = lower.to_uppercase().parse().unwrap();
        assert_eq!(a, b);
        assert_eq!(a.to_string(), lower);
    }

    #[test]
    fn refuses_bad_hex() {
        for bad in ["", "abc", &"g".repeat(64), &"a".repeat(63), &"a".repeat(65)] {
            assert!(bad.parse::<Sha256Sum>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn reads_the_lines_sha256sum_writes() {
        let (a, b) = ("a".repeat(64), "B".repeat(64));
        let content = format!(
            "\u{feff}{a}  text.zip\r\n{b} *binary.zip\n{a} ./one space.zip\n\
             # a comment\n{a}  sub/elsewhere.zip\n{a}\nSHA256 (bsd.zip) = {a}\nshort  x.zip\n"
        );
        let names = |bare| -> Vec<String> {
            parse(&content, bare)
                .into_iter()
                .map(|(name, _)| name)
                .collect()
        };
        assert_eq!(names(None), ["text.zip", "binary.zip", "one space.zip"]);
        assert_eq!(
            names(Some("game.zip")),
            ["text.zip", "binary.zip", "one space.zip", "game.zip"]
        );
        assert_eq!(parse(&content, None)[1].1, b.parse().unwrap());
    }

    fn sum_of(bytes: &[u8]) -> Sha256Sum {
        Sha256Sum(Sha256::digest(bytes).into())
    }

    fn names(content: &str) -> Vec<String> {
        parse(content, Some("bare.zip"))
            .into_iter()
            .map(|(name, _)| name)
            .collect()
    }

    #[test]
    fn a_byte_order_mark_and_crlf_are_not_part_of_names() {
        let a = "a".repeat(64);
        assert_eq!(
            names(&format!(
                "\u{feff}{a}  one.zip\r\n\u{feff}{a}\r\n{a} *two.zip\r\n"
            )),
            ["one.zip", "bare.zip", "two.zip"]
        );
    }

    /// `sha256sum -b` writes ` *` before the name and text mode two spaces,
    /// so a name that itself starts with `*` or a space keeps it.
    #[test]
    fn the_binary_marker_is_taken_once() {
        let a = "a".repeat(64);
        assert_eq!(
            names(&format!(
                "{a} **star.zip\n{a}  *star.zip\n{a}   lead.zip\n{a}\t*tab.zip\n"
            )),
            ["*star.zip", "*star.zip", " lead.zip", "tab.zip"]
        );
    }

    #[test]
    fn names_keep_their_spaces() {
        let a = "a".repeat(64);
        assert_eq!(
            names(&format!("{a}  My Game  v2.zip\n{a} *trailing.zip   \n")),
            ["My Game  v2.zip", "trailing.zip"]
        );
    }

    /// Bytes that are not UTF-8 in one name don't hide the lines around it,
    /// and a line cut inside a character at the 64th byte is passed over.
    #[test]
    fn a_name_that_is_not_utf8_leaves_the_other_lines() {
        let a = "a".repeat(64);
        let mut bytes = format!("{a}  caf").into_bytes();
        bytes.extend_from_slice(b"\xe9.zip\n");
        bytes.extend_from_slice(&a.as_bytes()[..63]);
        bytes.extend_from_slice("\u{e9}  cut.zip\n".as_bytes());
        bytes.extend_from_slice(format!("{a}  b.zip\n").as_bytes());
        assert_eq!(
            names(&crate::fsutil::text_of(&bytes)),
            ["caf\u{fffd}.zip", "b.zip"]
        );
    }

    /// A name listed twice keeps its first hash, and one spelled exactly as
    /// on disk wins over one that only matches ignoring case.
    #[test]
    fn the_first_hash_of_a_name_listed_twice_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("game.zip");
        fs::write(&archive, b"archive").unwrap();
        let (right, wrong) = (sum_of(b"archive"), sum_of(b"other"));
        let sums = dir.path().join("SHA256SUMS");
        let storage = Storage::open(&archive, false).unwrap();

        fs::write(&sums, format!("{right}  game.zip\n{wrong}  game.zip\n")).unwrap();
        let file = ChecksumFile::find(&storage).unwrap();
        assert_eq!(file.whole(), Some(&right));
        file.check(&storage, &|| false).unwrap();

        fs::write(&sums, format!("{wrong}  GAME.ZIP\n{right}  game.zip\n")).unwrap();
        assert_eq!(ChecksumFile::find(&storage).unwrap().whole(), Some(&right));

        fs::write(&sums, format!("{wrong}  game.zip\n{right}  game.zip\n")).unwrap();
        let file = ChecksumFile::find(&storage).unwrap();
        let error = file.check(&storage, &|| false).unwrap_err().to_string();
        assert!(error.contains("does not match"), "{error}");
    }

    #[test]
    fn very_long_lines_are_read_or_passed_over_whole() {
        let a = "a".repeat(64);
        let name = format!("{}.zip", "n".repeat(64 * 1024));
        let content = format!(
            "{}\n{a}{}\n{a}  {name}\n{a}  b.zip\n",
            "x".repeat(1 << 20),
            "a".repeat(1 << 20),
        );
        assert_eq!(names(&content), [name.as_str(), "b.zip"]);
    }
}
