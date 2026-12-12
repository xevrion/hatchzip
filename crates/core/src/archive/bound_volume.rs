use std::fs::File;
use std::io;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::platform;

const PREFIX_LEN: usize = 64;
const SAMPLE_LEN: usize = 64 * 1024;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Fingerprint {
    len: usize,
    sha256: [u8; 32],
}

/// The prefix survives truncation. Longer fingerprints also let a new run
/// recognize that prefix after the filesystem gives the volume a new ID.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct VolumeBinding {
    id: platform::FileId,
    prefix: Vec<u8>,
    fingerprints: Vec<Fingerprint>,
    #[serde(skip)]
    checked_id: OnceLock<platform::FileId>,
}

impl PartialEq for VolumeBinding {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.prefix == other.prefix
            && self.fingerprints == other.fingerprints
    }
}

impl Eq for VolumeBinding {}

impl VolumeBinding {
    pub(crate) fn capture(file: &File) -> io::Result<Self> {
        let len = file.metadata()?.len();
        if len == 0 {
            return Err(io::Error::other("the original volume is empty"));
        }
        check_link_count(file)?;
        let mut sample = vec![0; len.min(SAMPLE_LEN as u64) as usize];
        read_into(file, &mut sample)?;
        let prefix = sample[..sample.len().min(PREFIX_LEN)].to_vec();
        let mut fingerprints = Vec::new();
        let mut sha = Sha256::new();
        let mut covered = 0;
        for end in std::iter::successors(Some(PREFIX_LEN * 2), |n| Some(n * 2))
            .take_while(|&n| n < sample.len())
            .chain(std::iter::once(sample.len()))
        {
            sha.update(&sample[covered..end]);
            fingerprints.push(Fingerprint {
                len: end,
                sha256: sha.clone().finalize().into(),
            });
            covered = end;
        }
        Ok(Self {
            id: platform::file_id(file)?,
            prefix,
            fingerprints,
            checked_id: OnceLock::new(),
        })
    }

    /// During restore only bytes below the append point are original.
    pub(crate) fn matches(&self, file: &File, unchanged: u64) -> io::Result<bool> {
        let available = file.metadata()?.len().min(unchanged);
        if available == 0 || !(1..=PREFIX_LEN).contains(&self.prefix.len()) {
            return Ok(false);
        }
        let mut prefix = [0; PREFIX_LEN];
        let count = available.min(self.prefix.len() as u64) as usize;
        read_into(file, &mut prefix[..count])?;
        if !self.prefix.starts_with(&prefix[..count]) {
            return Ok(false);
        }
        if self.fingerprints.is_empty() || !self.check_fingerprint(file, available)? {
            return Ok(false);
        }
        check_link_count(file)?;
        Ok(true)
    }

    /// Whether `file` is the volume itself, cut to nothing by the run.
    /// Nothing is left to compare, so it is known by its identity, and
    /// removing an empty file loses no data.
    /// A file whose identity can't be read is not taken for the volume.
    pub(crate) fn emptied(&self, file: &File) -> io::Result<bool> {
        Ok(file.metadata()?.len() == 0
            && platform::file_id(file).is_ok_and(|id| id == self.id)
            && platform::file_link_count(file)? == 1)
    }

    /// The most of a file's start a binding looks at.
    pub(crate) const SAMPLED: usize = SAMPLE_LEN;

    /// [`Self::matches`] on the first bytes of a file, read already: those
    /// still as they were when this was captured, up to [`Self::SAMPLED`].
    /// Links are not looked at.
    pub(crate) fn matches_start(&self, start: &[u8]) -> bool {
        if start.is_empty() || !(1..=PREFIX_LEN).contains(&self.prefix.len()) {
            return false;
        }
        let count = start.len().min(self.prefix.len());
        if !self.prefix.starts_with(&start[..count]) {
            return false;
        }
        match self
            .fingerprints
            .iter()
            .rev()
            .find(|f| f.len <= start.len())
        {
            Some(f) => <[u8; 32]>::from(Sha256::digest(&start[..f.len])) == f.sha256,
            None => !self.fingerprints.is_empty(),
        }
    }

    fn check_fingerprint(&self, file: &File, available: u64) -> io::Result<bool> {
        let id = platform::file_id(file)?;
        if self.checked_id.get() == Some(&id) {
            return Ok(true);
        }
        // Truncation can leave a shorter prefix than the original sample.
        // Check the longest fingerprint that still fits. Smaller prefixes
        // than the first checkpoint are checked against their recorded bytes.
        if let Some(sample) = self
            .fingerprints
            .iter()
            .rev()
            .find(|sample| sample.len as u64 <= available)
        {
            let mut bytes = vec![0; sample.len];
            read_into(file, &mut bytes)?;
            if <[u8; 32]>::from(Sha256::digest(&bytes)) != sample.sha256 {
                return Ok(false);
            }
            let _ = self.checked_id.set(id);
        }
        Ok(true)
    }
}

/// A kept volume never shrinks, so both ends remain available. Small
/// volumes are hashed in full and large ones require only bounded reads.
pub(crate) fn kept_sample(file: &File, len: u64) -> io::Result<[u8; 32]> {
    if file.metadata()?.len() != len {
        return Err(io::Error::other("the original volume length changed"));
    }
    let prefix = len.min(SAMPLE_LEN as u64) as usize;
    let suffix = (len - prefix as u64).min(SAMPLE_LEN as u64) as usize;
    let mut bytes = vec![0; prefix];
    read_into(file, &mut bytes)?;
    let mut digest = Sha256::new();
    digest.update(&bytes);
    platform::read_exact_at(file, &mut bytes[..suffix], len - suffix as u64)?;
    digest.update(&bytes[..suffix]);
    Ok(digest.finalize().into())
}

fn check_link_count(file: &File) -> io::Result<()> {
    if platform::file_link_count(file)? != 1 {
        return Err(io::Error::other("the archive volume has another hard link"));
    }
    Ok(())
}

/// Positional, because the first volume's handle is shared with the
/// archive's readers.
fn read_into(file: &File, bytes: &mut [u8]) -> io::Result<()> {
    platform::read_exact_at(file, bytes, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};

    #[test]
    fn checks_only_the_recorded_bytes_that_survived_a_cut() {
        let named = tempfile::NamedTempFile::new().unwrap();
        let mut file = named.as_file();
        file.write_all(&[1; 80]).unwrap();
        let binding = VolumeBinding::capture(file).unwrap();
        file.set_len(17).unwrap();
        assert!(binding.matches(file, u64::MAX).unwrap());

        file.seek(SeekFrom::End(0)).unwrap();
        file.write_all(&[2; 70]).unwrap();
        assert!(binding.matches(file, 17).unwrap());
        let reopened: VolumeBinding =
            serde_json::from_slice(&serde_json::to_vec(&binding).unwrap()).unwrap();
        assert!(!reopened.matches(file, u64::MAX).unwrap());

        file.seek(SeekFrom::Start(0)).unwrap();
        file.write_all(&[3]).unwrap();
        assert!(!binding.matches(file, 17).unwrap());
    }

    #[test]
    fn verifies_a_copied_volume_and_checks_beyond_the_small_prefix() {
        let original = tempfile::NamedTempFile::new().unwrap();
        let mut source = original.as_file();
        let mut data = vec![b'a'; SAMPLE_LEN];
        source.write_all(&data).unwrap();
        let binding = VolumeBinding::capture(source).unwrap();

        let copy = tempfile::NamedTempFile::new().unwrap();
        let mut destination = copy.as_file();
        assert_ne!(
            platform::file_id(source).unwrap(),
            platform::file_id(destination).unwrap()
        );
        data[4096] = b'b';
        destination.write_all(&data).unwrap();
        assert!(!binding.matches(destination, u64::MAX).unwrap());

        data[4096] = b'a';
        destination.seek(SeekFrom::Start(0)).unwrap();
        destination.write_all(&data).unwrap();
        destination.set_len(20 * 1024).unwrap();
        assert!(binding.matches(destination, u64::MAX).unwrap());
    }
}
