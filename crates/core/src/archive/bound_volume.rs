use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

use serde::{Deserialize, Serialize};

use crate::platform;

const PREFIX_LEN: usize = 64;

/// A volume's filesystem identity and a few bytes that remain stable as
/// extraction shortens it. A filesystem can reuse a removed file's ID.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct VolumeBinding {
    id: platform::FileId,
    prefix: Vec<u8>,
}

impl VolumeBinding {
    #[cfg(any(feature = "rar", test))]
    pub(crate) fn capture(file: &File) -> io::Result<Self> {
        let len = file.metadata()?.len();
        if len == 0 {
            return Err(io::Error::other("the original volume is empty"));
        }
        check_link_count(file)?;
        Ok(Self {
            id: platform::file_id(file)?,
            prefix: read_prefix(file, len)?,
        })
    }

    /// During restore only bytes below the append point are original.
    pub(crate) fn matches(&self, file: &File, unchanged: u64) -> io::Result<bool> {
        if platform::file_id(file)? != self.id {
            return Ok(false);
        }
        let len = file.metadata()?.len();
        if len == 0 || unchanged == 0 || !(1..=PREFIX_LEN).contains(&self.prefix.len()) {
            return Ok(false);
        }
        let mut prefix = [0; PREFIX_LEN];
        let count = len.min(unchanged).min(self.prefix.len() as u64) as usize;
        read_into(file, &mut prefix[..count])?;
        if !self.prefix.starts_with(&prefix[..count]) {
            return Ok(false);
        }
        check_link_count(file)?;
        Ok(true)
    }
}

fn check_link_count(file: &File) -> io::Result<()> {
    if platform::file_link_count(file)? != 1 {
        return Err(io::Error::other("the archive volume has another hard link"));
    }
    Ok(())
}

#[cfg(any(feature = "rar", test))]
fn read_prefix(file: &File, len: u64) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; len.min(PREFIX_LEN as u64) as usize];
    read_into(file, &mut bytes)?;
    Ok(bytes)
}

fn read_into(mut file: &File, bytes: &mut [u8]) -> io::Result<()> {
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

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
        assert!(!binding.matches(file, u64::MAX).unwrap());

        file.seek(SeekFrom::Start(0)).unwrap();
        file.write_all(&[3]).unwrap();
        assert!(!binding.matches(file, 17).unwrap());
    }
}
