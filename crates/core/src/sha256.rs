//! Compare the archive with a SHA-256 the person has, before anything is
//! modified: the one a download page lists, to tell a whole file from a
//! partial or different one.

use std::fmt;
use std::fs::File;
use std::io::Read;
use std::str::FromStr;
use std::sync::atomic::Ordering;

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use crate::archive::storage::Storage;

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
    storage.expect_reads(storage.parts().iter().map(|part| part.len).sum());
    let reads = storage.reads();
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    for part in storage.parts() {
        let mut file = File::open(&part.path).with_context(|| {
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
            hasher.update(&buf[..n]);
            left -= n as u64;
            reads.done.fetch_add(n as u64, Ordering::Relaxed);
        }
    }
    let found = Sha256Sum(hasher.finalize().into());
    if found != *expected {
        let joined = if storage.parts().len() > 1 {
            ", taken over all volumes joined in order"
        } else {
            ""
        };
        bail!(
            "the archive's SHA-256 does not match: a partial or different download? \
             Expected {expected}, found {found}{joined}. Nothing was modified"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
