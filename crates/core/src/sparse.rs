//! Sparse output for one compressed file. The space plan still allows
//! every byte to need disk space, even after the first successful hole.

use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::path::Path;

use crate::platform;

#[derive(Default)]
pub(crate) struct Image {
    unit: usize,
    // The decoder can split a unit between two reads. On resume, never
    // assume the bytes before the restart point were zeros.
    zero_prefix: bool,
    // Only a contiguous run of whole zero units punched on this open
    // handle, or on resume the hole the filesystem reports the file ending
    // in. Never infer a hole from a journal offset.
    trailing: Option<std::ops::Range<u64>>,
    repunch: bool,
}

impl Image {
    /// `done` is the length the file is resumed at, 0 for a new file.
    pub(crate) fn new(dir: &Path, file: &File, done: u64) -> io::Result<Option<Self>> {
        let Some(unit) = platform::output_unit(dir, file) else {
            return Ok(None);
        };
        let mut image = Self {
            unit,
            repunch: platform::REPUNCH_AFTER_APPEND,
            ..Self::default()
        };
        if image.repunch && done > 0 {
            let hole = platform::hole_before(file, done)?;
            if let Some(hole) = hole {
                image.resumed(hole, done);
            }
            // What the allocation tests print when a resumed image is
            // bigger than its data.
            if cfg!(debug_assertions) {
                eprintln!(
                    "hatchzip: resumed sparse image at {done}, unit {unit}, hole from {hole:?}, \
                     reclaiming {:?}",
                    image.trailing
                );
            }
        }
        Ok(Some(image))
    }

    /// A point on a unit boundary can end the file in a hole the crashed
    /// run punched. The first append here backs all of that hole with
    /// blocks again, so it is reclaimed then like a run punched on this
    /// handle. At any other point the partial unit before it was written
    /// as data, so the filesystem reports no hole and nothing is taken.
    /// Only whole units inside what the filesystem reports as unallocated
    /// before the journaled point are taken: they read as zeros and
    /// nothing writes there again.
    fn resumed(&mut self, hole: u64, done: u64) {
        let unit = self.unit as u64;
        let run = hole.next_multiple_of(unit)..done / unit * unit;
        if !run.is_empty() {
            self.trailing = Some(run);
        }
    }

    /// Leave any partial unit covered by the journal alone, just as on resume.
    pub(crate) fn claimed(&mut self) {
        self.zero_prefix = false;
    }

    pub(crate) fn write(&mut self, file: &mut File, offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.write_with(file, offset, bytes, platform::punch_unit)
    }

    fn append(
        &mut self,
        file: &mut File,
        data: &[u8],
        punch: &mut impl FnMut(&File, u64, u64) -> io::Result<bool>,
    ) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        file.write_all(data)?;
        // An append on APFS can back the end of the preceding hole with
        // blocks again. Free it once the data beyond it is in place. It
        // already reads as zeros, so a refusal needs no rewrite.
        if let Some(run) = self.trailing.take()
            && !punch(file, run.start, run.end - run.start).unwrap_or(false)
        {
            self.unit = 0;
        }
        Ok(())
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
            self.append(file, &bytes[sent..pos], &mut punch)?;
            if self.unit == 0 {
                return file.write_all(&bytes[pos..]);
            }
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
                self.trailing = None;
                return file.write_all(&bytes[pos..]);
            }
            if self.repunch {
                self.trailing.get_or_insert(start..next).end = next;
            }
            file.seek(SeekFrom::Start(next))?;
            sent = end;
            pos = end;
        }
        self.append(file, &bytes[sent..], &mut punch)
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
            ..Image::default()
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
    fn an_append_reclaims_only_the_preceding_zero_run() {
        let mut file = tempfile::tempfile().unwrap();
        let mut image = Image {
            unit: 4,
            repunch: true,
            ..Image::default()
        };
        let mut seen = Vec::new();
        let mut punch = |file: &File, start, len| {
            seen.push((file.metadata()?.len(), start, len));
            Ok(true)
        };
        image
            .write_with(&mut file, 0, b"data\0\0\0\0", &mut punch)
            .unwrap();
        image.write_with(&mut file, 8, &[0; 4], &mut punch).unwrap();
        image.claimed();
        image
            .write_with(&mut file, 12, b"next\0\0\0\0!", &mut punch)
            .unwrap();
        assert_eq!(
            seen,
            [(8, 4, 4), (12, 8, 4), (16, 4, 8), (20, 16, 4), (21, 16, 4)]
        );
        file.rewind().unwrap();
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"data\0\0\0\0\0\0\0\0next\0\0\0\0!");
    }

    #[test]
    fn a_resumed_file_reclaims_the_hole_it_ends_in() {
        // The crashed run's hole from 4 on, cut back at the point, which is
        // mid-unit (14) or on a unit (12).
        for (done, data, want) in [
            (14, b"\0\0tail".as_slice(), [(4, 8)].as_slice()),
            (12, b"\0\0\0\0\0\0\0\0x", &[(12, 8), (4, 16)]),
        ] {
            let mut file = tempfile::tempfile().unwrap();
            file.write_all(b"data").unwrap();
            file.set_len(done).unwrap();
            file.seek(SeekFrom::End(0)).unwrap();
            let mut image = Image {
                unit: 4,
                repunch: true,
                ..Image::default()
            };
            image.resumed(4, done);
            let mut seen = Vec::new();
            image
                .write_with(&mut file, done, data, |_, start, len| {
                    seen.push((start, len));
                    Ok(true)
                })
                .unwrap();
            assert_eq!(seen, want, "resumed at {done}");
            file.rewind().unwrap();
            let mut got = Vec::new();
            file.read_to_end(&mut got).unwrap();
            let mut expect = b"data".to_vec();
            expect.resize(done as usize, 0);
            expect.extend_from_slice(data);
            assert_eq!(got, expect);
        }
    }

    #[test]
    fn a_hole_before_a_point_is_only_what_the_filesystem_reports() {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&[1; 4096]).unwrap();
        let end = 4096 + (1 << 20);
        file.set_len(end).unwrap();
        file.seek(SeekFrom::Start(77)).unwrap();
        let hole = |at| platform::hole_before(&file, at).unwrap();
        // Where the system can't say, the resumed run reclaims nothing.
        if !platform::punch_hole(&file, 4096, 1 << 20).unwrap() || hole(end).is_none() {
            return;
        }
        assert_eq!(hole(end), Some(4096));
        assert_eq!(hole(4096), Some(4096));
        assert_eq!(hole(4000), Some(4000));
        // The writer goes on from where the file was.
        assert_eq!(file.stream_position().unwrap(), 77);
    }

    #[test]
    fn a_failed_reclaim_never_rewrites_the_hole_or_the_append() {
        let mut file = tempfile::tempfile().unwrap();
        let mut image = Image {
            unit: 4,
            repunch: true,
            ..Image::default()
        };
        let data = b"\0\0\0\0next\0\0\0\0tail";
        let mut calls = 0;
        image
            .write_with(&mut file, 0, data, |_, start, len| {
                assert_eq!((start, len), (0, 4));
                calls += 1;
                Ok(calls == 1)
            })
            .unwrap();
        assert_eq!(calls, 2);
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
                ..Image::default()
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
