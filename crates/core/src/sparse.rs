//! Sparse output for one compressed file. The space plan still allows
//! every byte to need disk space, even after the first successful hole.

use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::path::Path;

use crate::platform;

pub(crate) struct Image {
    unit: usize,
    // The decoder can split a unit between two reads. On resume, never
    // assume the bytes before the restart point were zeros.
    zero_prefix: bool,
}

impl Image {
    pub(crate) fn new(dir: &Path) -> Option<Self> {
        let unit = platform::output_unit(dir)?;
        Some(Self {
            unit,
            zero_prefix: false,
        })
    }

    /// Leave any partial unit covered by the journal alone, just as on resume.
    pub(crate) fn claimed(&mut self) {
        self.zero_prefix = false;
    }

    pub(crate) fn write(&mut self, file: &mut File, offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.write_with(file, offset, bytes, platform::punch_hole)
    }

    fn write_with(
        &mut self,
        file: &mut File,
        offset: u64,
        bytes: &[u8],
        mut punch: impl FnMut(&File, u64, u64) -> io::Result<bool>,
    ) -> io::Result<()> {
        if self.unit == 0 {
            return file.write_all(bytes);
        }
        let mut sent = 0;
        let mut pos = 0;
        while pos < bytes.len() {
            let at = offset + pos as u64;
            let prefix = (at % self.unit as u64) as usize;
            let n = (self.unit - prefix).min(bytes.len() - pos);
            self.zero_prefix = (prefix == 0 || self.zero_prefix) && zeros(&bytes[pos..pos + n]);
            if !self.zero_prefix || prefix + n < self.unit {
                pos += n;
                continue;
            }

            // Write the data before this run in one go. A split unit's
            // zero prefix was already written by the preceding call.
            file.write_all(&bytes[sent..pos])?;
            let start = at - prefix as u64;
            let mut end = pos + n;
            while bytes.len() - end >= self.unit && zeros(&bytes[end..end + self.unit]) {
                end += self.unit;
            }
            // Seeking alone would lose trailing zeros at EOF or at a
            // journal point. Extend first, before the usual flush and read back.
            let next = offset + end as u64;
            if file.set_len(next).is_err() || !punch(file, start, next - start).unwrap_or(false) {
                self.unit = 0;
                return file.write_all(&bytes[pos..]);
            }
            file.seek(SeekFrom::Start(next))?;
            sent = end;
            pos = end;
        }
        file.write_all(&bytes[sent..])
    }
}

fn zeros(bytes: &[u8]) -> bool {
    const ZERO: [u8; 4096] = [0; 4096];
    bytes.chunks(ZERO.len()).all(|b| b == &ZERO[..b.len()])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn only_whole_zero_units_even_across_reads() {
        let mut file = tempfile::tempfile().unwrap();
        let mut image = Image {
            unit: 4,
            zero_prefix: false,
        };
        let mut ranges = Vec::new();
        let mut data = [0; 31];
        data[4] = 1;
        data[19] = 2;
        for (i, bytes) in data.chunks(3).enumerate() {
            image
                .write_with(&mut file, (i * 3) as u64, bytes, |_, start, len| {
                    ranges.push((start, len));
                    Ok(true)
                })
                .unwrap();
        }
        assert_eq!(ranges, [(0, 4), (8, 4), (12, 4), (20, 4), (24, 4)]);
        file.rewind().unwrap();
        let mut got = Vec::new();
        file.read_to_end(&mut got).unwrap();
        assert_eq!(got, data);
    }

    #[test]
    fn a_refused_or_failed_punch_continues_with_plain_writes() {
        for fail in [false, true] {
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(b"ab").unwrap();
            let mut image = Image {
                unit: 4,
                zero_prefix: false,
            };
            let data = b"\0\0\0\0\0\0\0\0\0\0data";
            let mut tried = false;
            image
                .write_with(&mut file, 2, data, |_, start, len| {
                    // The first unit began before the restart point.
                    assert_eq!((start, len), (4, 8));
                    tried = true;
                    if fail {
                        Err(io::ErrorKind::Other.into())
                    } else {
                        Ok(false)
                    }
                })
                .unwrap();
            assert!(tried);
            image
                .write_with(&mut file, 16, &[0; 8], |_, _, _| panic!("retried"))
                .unwrap();
            file.rewind().unwrap();
            let mut got = Vec::new();
            file.read_to_end(&mut got).unwrap();
            assert_eq!(got, [b"ab".as_slice(), data, &[0; 8]].concat());
        }
    }
}
