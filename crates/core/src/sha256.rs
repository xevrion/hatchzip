//! Compare the archive with a SHA-256 the person has, before anything is
//! modified: the one a download page lists, to tell a whole file from a
//! partial or different one. A checksum file next to the archive may list
//! SHA-512 instead, which is told apart by the length of the hash.

use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::Ordering;

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256, Sha512};

use crate::archive::storage::{Storage, split_suffix, split_zip_last};
use crate::fsutil::text_of;

/// A SHA-256 digest, written as 64 hex digits in either case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sha256Sum([u8; 32]);

impl FromStr for Sha256Sum {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        Ok(Self(from_hex(text, "SHA-256")?))
    }
}

impl fmt::Display for Sha256Sum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(f, &self.0)
    }
}

/// A SHA-512 digest, written as 128 hex digits in either case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sha512Sum([u8; 64]);

impl FromStr for Sha512Sum {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        Ok(Self(from_hex(text, "SHA-512")?))
    }
}

impl fmt::Display for Sha512Sum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(f, &self.0)
    }
}

fn from_hex<const N: usize>(text: &str, kind: &str) -> Result<[u8; N]> {
    let text = text.trim();
    if text.len() != 2 * N || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        // A SHA-512 where a SHA-256 was asked for is a common mix-up, and
        // the checksum file next to the archive takes either.
        let sha512 = N == 32 && text.len() == 128 && text.bytes().all(|b| b.is_ascii_hexdigit());
        let hint = if sha512 {
            ". It is a SHA-512, which is checked when saved next to the archive \
             as ARCHIVE.sha512 (the archive's name followed by .sha512)"
        } else {
            ""
        };
        bail!(
            "a {kind} is {} hexadecimal digits, and \"{text}\" is not{hint}",
            2 * N
        );
    }
    let mut sum = [0u8; N];
    for (byte, pair) in sum.iter_mut().zip(text.as_bytes().chunks(2)) {
        // Every character was checked above.
        *byte = u8::from_str_radix(std::str::from_utf8(pair)?, 16)?;
    }
    Ok(sum)
}

fn write_hex(f: &mut fmt::Formatter<'_>, bytes: &[u8]) -> fmt::Result {
    bytes.iter().try_for_each(|b| write!(f, "{b:02x}"))
}

/// A hash a checksum file lists: SHA-256 or SHA-512, by its length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Checksum {
    Sha256(Sha256Sum),
    Sha512(Sha512Sum),
}

impl Checksum {
    /// The algorithm's name as people write it, `SHA-256` or `SHA-512`.
    pub fn algorithm(&self) -> &'static str {
        match self {
            Self::Sha256(_) => "SHA-256",
            Self::Sha512(_) => "SHA-512",
        }
    }

    /// A hex string of either length, or `None` for any other text.
    fn from_hex(text: &str) -> Option<Self> {
        match text.len() {
            64 => text.parse().ok().map(Self::Sha256),
            128 => text.parse().ok().map(Self::Sha512),
            _ => None,
        }
    }

    fn hasher(&self) -> Hasher {
        match self {
            Self::Sha256(_) => Hasher::Sha256(Sha256::new()),
            Self::Sha512(_) => Hasher::Sha512(Sha512::new()),
        }
    }
}

impl fmt::Display for Checksum {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sha256(sum) => sum.fmt(f),
            Self::Sha512(sum) => sum.fmt(f),
        }
    }
}

impl From<Sha256Sum> for Checksum {
    fn from(sum: Sha256Sum) -> Self {
        Self::Sha256(sum)
    }
}

impl From<Sha512Sum> for Checksum {
    fn from(sum: Sha512Sum) -> Self {
        Self::Sha512(sum)
    }
}

/// Hashes with whichever algorithm the expected hash is in.
enum Hasher {
    Sha256(Sha256),
    Sha512(Sha512),
}

impl Hasher {
    fn update(&mut self, bytes: &[u8]) {
        match self {
            Self::Sha256(h) => h.update(bytes),
            Self::Sha512(h) => h.update(bytes),
        }
    }

    fn finish(self) -> Checksum {
        match self {
            Self::Sha256(h) => Checksum::Sha256(Sha256Sum(h.finalize().into())),
            Self::Sha512(h) => Checksum::Sha512(Sha512Sum(h.finalize().into())),
        }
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
    check(
        storage,
        Some(&Checksum::Sha256(*expected)),
        &[],
        None,
        cancelled,
    )
}

/// One pass over the volumes for both kinds of hash: `whole` is of all of
/// them joined, `volumes[i]` of volume `i` alone. A volume nothing asks
/// about is not read. `listed_in` names the file the hashes came from, for
/// the message.
fn check(
    storage: &Storage,
    whole: Option<&Checksum>,
    volumes: &[Option<Checksum>],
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
    // What the messages call the check before any hash is compared. A file
    // that mixes both kinds still names one.
    let kind = whole
        .or(volumes.iter().flatten().next())
        .map_or("SHA-256", Checksum::algorithm);
    let mut joined = whole.map(Checksum::hasher);
    let mut buf = vec![0u8; 1 << 20];
    for (i, part) in parts.iter().enumerate() {
        if !wanted(i) {
            continue;
        }
        let mut alone = own(i).as_ref().map(Checksum::hasher);
        let mut file = storage.checksum_reader(i).with_context(|| {
            format!(
                "opening {} to check its {kind}. Nothing was modified",
                part.path.display()
            )
        })?;
        // A volume longer than it was when the archive was opened is not
        // the one that was asked about.
        let mut left = part.len;
        while left > 0 {
            if cancelled() {
                bail!("the {kind} check was cancelled. Nothing was modified");
            }
            let want = left.min(buf.len() as u64) as usize;
            let n = file.read(&mut buf[..want]).with_context(|| {
                format!(
                    "reading {} to check its {kind}. Nothing was modified",
                    part.path.display()
                )
            })?;
            if n == 0 {
                bail!(
                    "{} is shorter than it was when it was opened, so its {kind} cannot match. \
                     Nothing was modified",
                    part.path.display()
                );
            }
            if let Some(h) = &mut joined {
                h.update(&buf[..n]);
            }
            if let Some(h) = &mut alone {
                h.update(&buf[..n]);
            }
            left -= n as u64;
            reads.done.fetch_add(n as u64, Ordering::Relaxed);
        }
        if let (Some(expected), Some(h)) = (own(i), alone) {
            let found = h.finish();
            if found != expected {
                bail!(
                    "the {} of {} does not match: a partial or different download? \
                     Expected {expected}{source}, found {found}. Nothing was modified",
                    expected.algorithm(),
                    file_name(&part.path)
                );
            }
        }
    }
    if let (Some(expected), Some(h)) = (whole, joined) {
        let found = h.finish();
        if found != *expected {
            let joined = if parts.len() > 1 {
                ", taken over all volumes joined in order"
            } else {
                ""
            };
            bail!(
                "the archive's {} does not match: a partial or different download? \
                 Expected {expected}{source}, found {found}{joined}. Nothing was modified",
                expected.algorithm()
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
/// `sha256sums.txt` or `<archive>.sha256`, as `sha256sum` writes them, or
/// the same for SHA-512 (`SHA512SUMS`, `<archive>.sha512`). Each hash is
/// read as SHA-256 or SHA-512 by its length, whatever the file is named. It
/// can only stop a run. Anyone who can change the archive can change the
/// file next to it, so a match proves nothing more than a whole download.
#[derive(Debug)]
pub struct ChecksumFile {
    path: PathBuf,
    whole: Option<Checksum>,
    volumes: Vec<Option<Checksum>>,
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
        let Candidates {
            parts,
            joined,
            files,
        } = Candidates::of(storage)?;
        for (path, bare) in files {
            let Some(Ok(bytes)) = read_small(&path) else {
                continue;
            };
            let mut whole = None;
            let mut volumes = vec![None; parts.len()];
            let sums = parse(&text_of(&bytes), bare.as_deref());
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

    /// The first checksum file next to the archive, by the names
    /// [`Self::find`] looks for, that `find` passed over without a word:
    /// one that could not be read, or one with no line in a format it
    /// reads, neither a hash followed by a name as `sha256sum` writes them
    /// nor a hash alone in the file named after the archive. A front end
    /// says so instead of leaving it unmentioned. A list of hashes that
    /// only names other files, in this folder or another, was read, and is
    /// not one.
    pub fn unread(storage: &Storage) -> Option<Unread> {
        Candidates::of(storage)?
            .files
            .into_iter()
            .find_map(|(path, bare)| match read_small(&path)? {
                Err(e) => Some(Unread::Failed(path, e)),
                Ok(bytes) => (!parse_lines(&text_of(&bytes), bare.as_deref()).1)
                    .then_some(Unread::NoLine(path)),
            })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The hash the file has for the whole archive, if it has one.
    pub fn whole(&self) -> Option<&Checksum> {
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

/// A checksum file [`ChecksumFile::find`] passed over; see
/// [`ChecksumFile::unread`].
#[derive(Debug)]
pub enum Unread {
    /// None of its lines is in a format HatchZip reads.
    NoLine(PathBuf),
    /// Reading it failed.
    Failed(PathBuf, std::io::Error),
}

impl Unread {
    pub fn path(&self) -> &Path {
        match self {
            Unread::NoLine(path) | Unread::Failed(path, _) => path,
        }
    }
}

/// The checksum files [`ChecksumFile::find`] looks for, in order, each with
/// the name a hash alone on one of its lines is given, and the names of the
/// archive they are matched against.
struct Candidates {
    parts: Vec<String>,
    joined: Option<String>,
    files: Vec<(PathBuf, Option<String>)>,
}

impl Candidates {
    fn of(storage: &Storage) -> Option<Self> {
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

        let last = (parts.len() > 1)
            .then(|| split_zip_last(primary))
            .flatten()
            .map(|p| file_name(&p));

        // A hash alone on a line names no file, so it is only taken from
        // the file named after the one it is of.
        let mut files = Vec::new();
        for ext in ["sha256", "sha512"] {
            let name = format!("{}.{ext}", file_name(primary));
            files.push((dir.join(name), parts.first().cloned()));
            if let Some(last) = &last {
                files.push((dir.join(format!("{last}.{ext}")), Some(last.clone())));
            }
            if let Some(joined) = &joined {
                files.push((dir.join(format!("{joined}.{ext}")), Some(joined.clone())));
            }
        }
        for bits in ["256", "512"] {
            for name in ["SHA{}SUMS", "sha{}sums.txt", "SHA{}SUMS.txt", "sha{}sums"] {
                files.push((dir.join(name.replace("{}", bits)), None));
            }
        }
        Some(Self {
            parts,
            joined,
            files,
        })
    }
}

/// The bytes of `path` if it is a file small enough to be a list of hashes:
/// not a folder, a pipe that would never end, or something too large. Only
/// for such a file is a failed read given back.
pub(crate) fn read_small(path: &Path) -> Option<std::io::Result<Vec<u8>>> {
    let small_file =
        fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() <= LARGEST_CHECKSUM_FILE);
    small_file.then(|| fs::read(path))
}

/// The lines `sha256sum` and `sha512sum` write: the hash, a space, then a
/// space (text) or a `*` (binary) and the name. Or the tagged lines of
/// `sha256sum --tag`, BSD's `sha256` and `openssl`: `SHA256 (name) = hash`.
/// Lines of anything else are passed over, and so are names in another
/// folder. `bare` is the name a hash alone on its line is given.
fn parse(content: &str, bare: Option<&str>) -> Vec<(String, Checksum)> {
    parse_lines(content, bare).0
}

/// [`parse`], and whether any line was in its format, including the lines
/// it passes over for naming a file in another folder.
fn parse_lines(content: &str, bare: Option<&str>) -> (Vec<(String, Checksum)>, bool) {
    let mut sums = Vec::new();
    let mut formatted = false;
    for line in content.lines() {
        // Notepad and PowerShell start a file with a byte order mark.
        let line = line.trim_start_matches('\u{feff}').trim_end();
        let (name, sum) = if let Some(tagged) = parse_tagged(line) {
            tagged
        } else {
            // Hex digits are ASCII, so this is a character boundary.
            let digits = line.bytes().take_while(u8::is_ascii_hexdigit).count();
            let (hex, rest) = line.split_at(digits);
            let Some(sum) = Checksum::from_hex(hex) else {
                continue;
            };
            if rest.is_empty() {
                if let Some(name) = bare {
                    formatted = true;
                    sums.push((name.to_string(), sum));
                }
                continue;
            }
            let Some(rest) = rest.strip_prefix([' ', '\t']) else {
                continue;
            };
            // Written by hand, the second character is often left out.
            (rest.strip_prefix([' ', '*']).unwrap_or(rest), sum)
        };
        let name = name
            .strip_prefix("./")
            .or_else(|| name.strip_prefix(".\\"))
            .unwrap_or(name);
        if name.is_empty() {
            continue;
        }
        formatted = true;
        if name.contains(['/', '\\']) {
            continue;
        }
        sums.push((name.to_string(), sum));
    }
    (sums, formatted)
}

/// The name and hash of a tagged line. The tag has to name the algorithm the
/// hash's length says, since SHA3-256 or BLAKE2s hashes are as long. OpenSSL
/// writes no space before the name, and `SHA2-256` for the tag since 3.0.
fn parse_tagged(line: &str) -> Option<(&str, Checksum)> {
    let (tag, rest) = line.split_once('(')?;
    // A name may hold a parenthesis; the hash never does.
    let (name, hex) = rest.rsplit_once(')')?;
    let sum = Checksum::from_hex(hex.trim_start().strip_prefix('=')?.trim_start())?;
    let tags = match sum {
        Checksum::Sha256(_) => ["SHA256", "SHA2-256"],
        Checksum::Sha512(_) => ["SHA512", "SHA2-512"],
    };
    tags.contains(&tag.trim_end()).then_some((name, sum))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_hex_is_quoted_plainly() {
        let error = "abc".parse::<Sha256Sum>().unwrap_err().to_string();
        assert_eq!(
            error,
            "a SHA-256 is 64 hexadecimal digits, and \"abc\" is not"
        );
        let error = "a\\b".parse::<Sha512Sum>().unwrap_err().to_string();
        assert_eq!(
            error,
            "a SHA-512 is 128 hexadecimal digits, and \"a\\b\" is not"
        );
    }

    #[test]
    fn a_sha512_given_as_sha256_points_to_the_sidecar() {
        let sha512 = "ab".repeat(64);
        let error = sha512.parse::<Sha256Sum>().unwrap_err().to_string();
        assert_eq!(
            error,
            format!(
                "a SHA-256 is 64 hexadecimal digits, and \"{sha512}\" is not. It is a \
                 SHA-512, which is checked when saved next to the archive as \
                 ARCHIVE.sha512 (the archive's name followed by .sha512)"
            )
        );
        // Not every 128 characters are a SHA-512.
        let error = "z"
            .repeat(128)
            .parse::<Sha256Sum>()
            .unwrap_err()
            .to_string();
        assert!(!error.contains("SHA-512"), "{error}");
        // A SHA-512 is what Sha512Sum wants.
        sha512.parse::<Sha512Sum>().unwrap();
    }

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
             # a comment\n{a}  sub/elsewhere.zip\n{a}\nSHA3-256 (other.zip) = {a}\nshort  x.zip\n"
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
        assert_eq!(
            parse(&content, None)[1].1,
            Checksum::Sha256(b.parse().unwrap())
        );
    }

    fn sum_of(bytes: &[u8]) -> Checksum {
        Checksum::Sha256(Sha256Sum(Sha256::digest(bytes).into()))
    }

    fn sha512_of(bytes: &[u8]) -> Checksum {
        Checksum::Sha512(Sha512Sum(Sha512::digest(bytes).into()))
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

    #[test]
    fn parses_sha512_hex_in_either_case() {
        let lower = "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce\
                     47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e";
        let a: Sha512Sum = lower.parse().unwrap();
        let b: Sha512Sum = lower.to_uppercase().parse().unwrap();
        assert_eq!(a, b);
        assert_eq!(a.to_string(), lower);
        assert_eq!(Checksum::Sha512(a), sha512_of(b""));
        for bad in [&"a".repeat(64), &"a".repeat(127), &"a".repeat(129)] {
            assert!(bad.parse::<Sha512Sum>().is_err(), "{bad:?}");
        }
    }

    /// The length of the hash says which algorithm it is, in any file, and
    /// SHA-512 lines follow the same rules as SHA-256 ones.
    #[test]
    fn reads_tagged_lines() {
        let (a, b) = ("a".repeat(64), "b".repeat(128));
        let content = format!(
            "\u{feff}SHA256 (coreutils.zip) = {a}\r\nSHA512 (big (1).zip) = {b}\n\
             SHA256(openssl.zip)= {a}\nSHA2-512(openssl 3.zip)= {b}\nSHA256 (./here.zip) = {a}\n\
             SHA256 (sub/elsewhere.zip) = {a}\nSHA3-256 (sha3.zip) = {a}\nBLAKE2s256 (blake.zip) = {a}\n\
             SHA512 (short.zip) = {a}\nMD5 (md5.zip) = {}\nSHA256 () = {a}\n{a}  plain (2).zip\n",
            "a".repeat(32),
        );
        let sums = parse(&content, Some("bare.zip"));
        let names: Vec<&str> = sums.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "coreutils.zip",
                "big (1).zip",
                "openssl.zip",
                "openssl 3.zip",
                "here.zip",
                "plain (2).zip"
            ]
        );
        assert_eq!(sums[1].1, Checksum::Sha512(b.parse().unwrap()));
        // Read, though it names nothing here; an MD5 line alone is not.
        assert!(parse_lines(&format!("SHA256 (sub/a.zip) = {a}"), None).1);
        assert!(!parse_lines(&format!("MD5 (a.zip) = {}", "a".repeat(32)), None).1);
    }

    #[test]
    fn reads_the_lines_sha512sum_writes() {
        let (a, b) = ("a".repeat(128), "B".repeat(128));
        let short = "c".repeat(64);
        let content = format!(
            "\u{feff}{a}  text.zip\r\n{b} *binary.zip\r\n{a}  My Game  v2.zip\n\
             {a}\t*tab.zip\n{short}  short.zip\n{a}  sub/elsewhere.zip\n\
             {}  odd.zip\n{}  long.zip\n{a}\r\n",
            "a".repeat(96),
            "a".repeat(129),
        );
        let sums = parse(&content, Some("bare.zip"));
        let names: Vec<&str> = sums.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "text.zip",
                "binary.zip",
                "My Game  v2.zip",
                "tab.zip",
                "short.zip",
                "bare.zip"
            ]
        );
        let kinds: Vec<&str> = sums.iter().map(|(_, sum)| sum.algorithm()).collect();
        assert_eq!(
            kinds,
            [
                "SHA-512", "SHA-512", "SHA-512", "SHA-512", "SHA-256", "SHA-512"
            ]
        );
        assert_eq!(sums[1].1, Checksum::Sha512(b.parse().unwrap()));
    }

    #[test]
    fn a_sha512_sidecar_matches_and_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("game.zip");
        fs::write(&archive, b"archive").unwrap();
        let storage = Storage::open(&archive, false).unwrap();
        let sidecar = dir.path().join("game.zip.sha512");

        fs::write(&sidecar, format!("{}  game.zip\n", sha512_of(b"archive"))).unwrap();
        let file = ChecksumFile::find(&storage).unwrap();
        assert_eq!(file.path(), sidecar);
        assert_eq!(file.whole(), Some(&sha512_of(b"archive")));
        file.check(&storage, &|| false).unwrap();

        // The hash alone, as some download pages give it.
        fs::write(&sidecar, format!("{}\n", sha512_of(b"other"))).unwrap();
        let file = ChecksumFile::find(&storage).unwrap();
        let error = file.check(&storage, &|| false).unwrap_err().to_string();
        assert!(
            error.contains("the archive's SHA-512 does not match"),
            "{error}"
        );
        assert!(error.contains("as game.zip.sha512 lists it"), "{error}");
        assert!(
            error.contains(&sha512_of(b"archive").to_string()),
            "{error}"
        );
    }

    /// `<archive>.sha256` comes first, then `.sha512`, then the lists, and a
    /// file that does not name the archive is passed over.
    #[test]
    fn sha512_files_are_found_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("game.zip");
        fs::write(&archive, b"archive").unwrap();
        let storage = Storage::open(&archive, false).unwrap();
        let line = format!("{}  game.zip\n", sha512_of(b"archive"));

        // Only names that differ in more than case, for macOS and Windows.
        for name in ["SHA512SUMS", "sha512sums.txt"] {
            let path = dir.path().join(name);
            fs::write(&path, &line).unwrap();
            let found = ChecksumFile::find(&storage).unwrap();
            assert_eq!(found.path(), path);
            found.check(&storage, &|| false).unwrap();
            fs::remove_file(&path).unwrap();
        }

        fs::write(
            dir.path().join("SHA256SUMS"),
            format!("{}  else.zip\n", sum_of(b"x")),
        )
        .unwrap();
        fs::write(dir.path().join("SHA512SUMS"), &line).unwrap();
        assert!(
            ChecksumFile::find(&storage)
                .unwrap()
                .path()
                .ends_with("SHA512SUMS")
        );

        fs::write(dir.path().join("game.zip.sha512"), &line).unwrap();
        assert!(
            ChecksumFile::find(&storage)
                .unwrap()
                .path()
                .ends_with("game.zip.sha512")
        );

        fs::write(
            dir.path().join("game.zip.sha256"),
            format!("{}\n", sum_of(b"archive")),
        )
        .unwrap();
        let found = ChecksumFile::find(&storage).unwrap();
        assert!(found.path().ends_with("game.zip.sha256"));
        assert_eq!(found.whole().unwrap().algorithm(), "SHA-256");
    }

    /// Volumes of a split set may each have a hash of either kind, and the
    /// joined name its own, all checked in one read.
    #[test]
    fn split_sets_mix_sha256_and_sha512() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("game.7z.001");
        fs::write(&first, b"first").unwrap();
        fs::write(first.with_extension("002"), b"second").unwrap();
        let storage = Storage::open(&first, false).unwrap();
        let sums = dir.path().join("SHA512SUMS");

        fs::write(
            &sums,
            format!(
                "{}  game.7z\n{}  game.7z.001\n{}  game.7z.002\n",
                sha512_of(b"firstsecond"),
                sum_of(b"first"),
                sha512_of(b"second")
            ),
        )
        .unwrap();
        let file = ChecksumFile::find(&storage).unwrap();
        assert_eq!(file.volumes(), 2);
        file.check(&storage, &|| false).unwrap();
        assert_eq!(storage.reads().done.load(Ordering::Relaxed), 11);

        fs::write(&sums, format!("{}  game.7z.002\n", sha512_of(b"other"))).unwrap();
        let error = ChecksumFile::find(&storage)
            .unwrap()
            .check(&storage, &|| false)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("the SHA-512 of game.7z.002 does not match"),
            "{error}"
        );
    }

    #[test]
    fn split_zip_finds_last_segment_checksum_and_dot_backslash_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let z01 = dir.path().join("game.z01");
        let zip = dir.path().join("game.zip");
        fs::write(&z01, b"part1").unwrap();
        fs::write(&zip, b"index").unwrap();
        let storage = Storage::open(&z01, false).unwrap();

        let sums = dir.path().join("game.zip.sha256");
        fs::write(&sums, format!("{}\n", sum_of(b"index"))).unwrap();
        let file = ChecksumFile::find(&storage).unwrap();
        assert_eq!(file.path, sums);
        file.check(&storage, &|| false).unwrap();

        fs::write(&sums, format!("{}  .\\game.z01\n", sum_of(b"part1"))).unwrap();
        let file = ChecksumFile::find(&storage).unwrap();
        file.check(&storage, &|| false).unwrap();
    }
}
