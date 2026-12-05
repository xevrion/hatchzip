//! LZMA2 chunk headers, followed without decoding anything.
//!
//! An LZMA2 stream is a list of chunks and a zero byte. Every chunk's header
//! gives its packed and unpacked length, so the list can be followed with one
//! small read per chunk. A chunk that resets the dictionary borrows nothing
//! from the output before it: a fresh decoder started there gives the bytes
//! one that came from the stream's start would give. Those chunks are the
//! only places inside a 7z solid block where decoding can restart with
//! nothing saved, and [`map`] finds them. It only reads.
//!
//! The bytes come from an archive nobody vouches for. Sizes are added with
//! checks, a [`Budget`] caps how many headers are followed, and the points
//! kept in memory are capped as well.

use std::fmt;
use std::io::{self, Read, Seek, SeekFrom};

/// The most chunk headers one [`Budget`] covers. A chunk holds at most 2 MiB
/// of output and 64 KiB packed, so this covers at most 256 GiB of packed
/// data; 7-Zip 26.05 wrote a chunk per 48 KB of data that does not compress,
/// about 200 GB in all. A stream of the smallest chunks the format allows
/// reaches it in 16 MiB, which is what it is for.
pub const MAX_CHUNKS: u64 = 1 << 22;

/// The most restart points kept for one stream: 16 MiB of them. Left to
/// choose the spacing, 7-Zip 26.05 put them 1 MiB of output apart at its
/// lowest level and 128 MiB apart at its default.
pub const MAX_POINTS: usize = 1 << 20;

/// How many more chunk headers may be read. One budget is shared by every
/// stream of an archive, so many blocks cannot multiply the work.
#[derive(Debug)]
pub struct Budget(u64);

impl Default for Budget {
    fn default() -> Self {
        Self(MAX_CHUNKS)
    }
}

impl Budget {
    pub fn of(chunks: u64) -> Self {
        Self(chunks)
    }

    fn take(&mut self) -> bool {
        match self.0.checked_sub(1) {
            Some(left) => {
                self.0 = left;
                true
            }
            None => false,
        }
    }
}

/// A chunk that resets the dictionary, other than the one a stream starts
/// with. Both offsets count from the stream's start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Point {
    /// Where the chunk's control byte lies in the packed stream.
    pub packed: u64,
    /// Where its output begins in the stream's output.
    pub output: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Map {
    /// In stream order. Empty when the only dictionary reset is the one at
    /// the start, which every stream has.
    pub points: Vec<Point>,
    pub chunks: u64,
    pub packed_len: u64,
    pub output_len: u64,
}

impl Map {
    /// The longest stretch of output that must be decoded in one go: between
    /// two neighbouring points, before the earliest one, or after the last
    /// one.
    pub fn widest(&self) -> u64 {
        let mut from = 0;
        let mut widest = 0;
        for end in self
            .points
            .iter()
            .map(|p| p.output)
            .chain([self.output_len])
        {
            widest = widest.max(end.saturating_sub(from));
            from = end;
        }
        widest
    }
}

#[derive(Debug)]
pub enum Error {
    /// The archive could not be read.
    Read(io::Error),
    /// The bytes are not an LZMA2 stream of the length and output given.
    Invalid(&'static str),
    /// More chunks or restart points than are followed.
    TooLong,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Read(e) => write!(f, "reading the LZMA2 chunk headers: {e}"),
            Error::Invalid(what) => write!(f, "the LZMA2 data is not valid: {what}"),
            Error::TooLong => f.write_str("the LZMA2 data has more chunks than are followed"),
        }
    }
}

impl std::error::Error for Error {}

/// The dictionary size a 7z LZMA2 coder's property byte names, as the xz
/// format defines it: one bit of mantissa, five of exponent.
pub fn dict_size(props: u8) -> Option<u32> {
    match u32::from(props) {
        40 => Some(u32::MAX),
        bits @ 0..40 => Some((2 | (bits & 1)) << (bits / 2 + 11)),
        _ => None,
    }
}

/// Whether a chunk's LZMA properties byte (`lc`, `lp`, `pb`) is one an LZMA2
/// decoder accepts: `lc + lp` may not exceed 4.
fn props_valid(props: u8) -> bool {
    if props > (4 * 5 + 4) * 9 + 8 {
        return false;
    }
    let rest = props % (9 * 5);
    rest / 9 + rest % 9 <= 4
}

/// The longest chunk header: control, two sizes, properties.
const HEADER: usize = 6;

/// How much is read at once. Real chunks lie tens of KiB apart, so each
/// costs one read whatever this is; it only matters for a stream of tiny
/// chunks, which is then read in pieces of this size instead of a few bytes
/// at a time.
const WINDOW: usize = 4096;

/// The stream's bytes around the last header read.
struct Window {
    buf: [u8; WINDOW],
    /// Offset in the stream of `buf[0]`.
    at: u64,
    have: usize,
}

impl Window {
    /// The `want` bytes at `pos`. The caller has checked that they lie
    /// inside the stream, which is `len` bytes from `start` in `reader`.
    fn bytes<R: Read + Seek>(
        &mut self,
        reader: &mut R,
        start: u64,
        len: u64,
        pos: u64,
        want: usize,
    ) -> Result<&[u8], Error> {
        let held = pos
            .checked_sub(self.at)
            .filter(|skip| skip.saturating_add(want as u64) <= self.have as u64);
        if held.is_none() {
            let fill = (len - pos).min(WINDOW as u64) as usize;
            let from = start
                .checked_add(pos)
                .ok_or(Error::Invalid("it lies past the end of any file"))?;
            reader.seek(SeekFrom::Start(from)).map_err(Error::Read)?;
            self.have = 0;
            self.at = pos;
            while self.have < fill {
                match reader.read(&mut self.buf[self.have..fill]) {
                    Ok(0) => break,
                    Ok(n) => self.have += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(Error::Read(e)),
                }
            }
            if self.have < want {
                return Err(Error::Invalid("the archive ends before it does"));
            }
        }
        let skip = (pos - self.at) as usize;
        Ok(&self.buf[skip..skip + want])
    }
}

/// Follows the chunk headers of the LZMA2 stream that is `len` bytes at
/// `start` in `reader`, and returns where decoding can restart.
///
/// The stream is accepted only if a decoder could accept it too: it starts
/// with a dictionary reset, every reset is followed by new properties before
/// LZMA data, every chunk lies inside the stream, the end marker is its last
/// byte, and the chunks' output adds up to exactly `output`.
pub fn map<R: Read + Seek>(
    reader: &mut R,
    start: u64,
    len: u64,
    output: u64,
    budget: &mut Budget,
) -> Result<Map, Error> {
    // What the next chunk must reset, as 7-Zip's and xz's decoders track it.
    #[derive(PartialEq)]
    enum Need {
        Dictionary,
        Properties,
        Nothing,
    }

    let mut window = Window {
        buf: [0; WINDOW],
        at: 0,
        have: 0,
    };
    let mut points = Vec::new();
    let mut need = Need::Dictionary;
    let (mut pos, mut out, mut chunks) = (0u64, 0u64, 0u64);
    loop {
        if !budget.take() {
            return Err(Error::TooLong);
        }
        let left = len
            .checked_sub(pos)
            .filter(|left| *left > 0)
            .ok_or(Error::Invalid("it has no end marker"))?;
        let want = left.min(HEADER as u64) as usize;
        let mut header = [0u8; HEADER];
        header[..want].copy_from_slice(window.bytes(reader, start, len, pos, want)?);
        let control = header[0];
        if control == 0x00 {
            if left != 1 {
                return Err(Error::Invalid("it goes on after its end marker"));
            }
            break;
        }
        let size = |at: usize| (u64::from(header[at]) << 8) + u64::from(header[at + 1]) + 1;
        let resets_dictionary = control == 0x01 || control >= 0xE0;
        let (header_len, unpacked, packed) = match control {
            0x01 | 0x02 => {
                if control == 0x01 {
                    need = Need::Properties;
                } else if need == Need::Dictionary {
                    return Err(Error::Invalid("it does not start with a dictionary reset"));
                }
                (3, size(1), size(1))
            }
            0x80.. => {
                if !resets_dictionary && need == Need::Dictionary {
                    return Err(Error::Invalid("it does not start with a dictionary reset"));
                }
                let header_len = if control >= 0xC0 {
                    if want == HEADER && !props_valid(header[5]) {
                        return Err(Error::Invalid("a chunk has properties LZMA does not allow"));
                    }
                    6
                } else if need != Need::Nothing {
                    return Err(Error::Invalid(
                        "a chunk after a dictionary reset has no properties",
                    ));
                } else {
                    5
                };
                need = Need::Nothing;
                let unpacked = (u64::from(control & 0x1F) << 16) + size(1);
                (header_len, unpacked, size(3))
            }
            _ => return Err(Error::Invalid("a chunk has a reserved control byte")),
        };
        // Strictly inside: the end marker still has to follow.
        let next = pos
            .checked_add(header_len)
            .and_then(|at| at.checked_add(packed))
            .filter(|next| *next < len)
            .ok_or(Error::Invalid("a chunk runs past its end"))?;
        if resets_dictionary && pos != 0 {
            if points.len() == MAX_POINTS {
                return Err(Error::TooLong);
            }
            points.push(Point {
                packed: pos,
                output: out,
            });
        }
        out = out
            .checked_add(unpacked)
            .filter(|out| *out <= output)
            .ok_or(Error::Invalid("it decodes to more than the block declares"))?;
        pos = next;
        chunks += 1;
    }
    if out != output {
        return Err(Error::Invalid("it decodes to less than the block declares"));
    }
    Ok(Map {
        points,
        chunks,
        packed_len: len,
        output_len: output,
    })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use lzma_rust2::Lzma2Reader;

    use super::*;

    fn noise(len: usize, seed: u64) -> Vec<u8> {
        let mut x = seed;
        (0..len)
            .map(|_| {
                x = (x * 1_103_515_245 + 12_345) & 0x7fff_ffff;
                (x >> 16) as u8
            })
            .collect()
    }

    /// An uncompressed chunk, which a real decoder reads as it stands.
    fn stored(reset: bool, data: &[u8]) -> Vec<u8> {
        let mut chunk = vec![if reset { 0x01 } else { 0x02 }];
        chunk.extend(((data.len() - 1) as u16).to_be_bytes());
        chunk.extend(data);
        chunk
    }

    /// The header of an LZMA chunk and `packed` bytes of anything after it.
    /// The walk reads sizes only, so the body need not decode.
    fn lzma(control: u8, unpacked: u32, packed: u16) -> Vec<u8> {
        let size = unpacked - 1;
        let mut chunk = vec![control | (size >> 16) as u8];
        chunk.extend((size as u16).to_be_bytes());
        chunk.extend((packed - 1).to_be_bytes());
        if control >= 0xC0 {
            chunk.push(0x5D);
        }
        chunk.extend(noise(usize::from(packed), u64::from(control)));
        chunk
    }

    fn walk(stream: &[u8], output: u64) -> Result<Map, Error> {
        map(
            &mut Cursor::new(stream),
            0,
            stream.len() as u64,
            output,
            &mut Budget::default(),
        )
    }

    fn refused(stream: &[u8], output: u64) -> &'static str {
        match walk(stream, output) {
            Err(Error::Invalid(what)) => what,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    /// Five stored pieces, the third and fifth behind a dictionary reset.
    fn sample() -> (Vec<u8>, Vec<u8>, Vec<Point>) {
        let data = noise(9000, 7);
        let cuts = [0, 1500, 3000, 5000, 5001, 9000];
        let mut stream = Vec::new();
        let mut points = Vec::new();
        for (i, piece) in cuts.windows(2).enumerate() {
            let reset = i % 2 == 0;
            if reset && i > 0 {
                points.push(Point {
                    packed: stream.len() as u64,
                    output: piece[0] as u64,
                });
            }
            stream.extend(stored(reset, &data[piece[0]..piece[1]]));
        }
        stream.push(0x00);
        (stream, data, points)
    }

    #[test]
    fn dictionary_sizes_follow_the_format() {
        assert_eq!(dict_size(0), Some(4096));
        assert_eq!(dict_size(1), Some(6144));
        assert_eq!(dict_size(12), Some(256 << 10));
        assert_eq!(dict_size(22), Some(8 << 20));
        assert_eq!(dict_size(39), Some(3 << 30));
        assert_eq!(dict_size(40), Some(u32::MAX));
        assert_eq!(dict_size(41), None);
        assert_eq!(dict_size(0xFF), None);
    }

    #[test]
    fn finds_the_resets_and_a_decoder_agrees() {
        let (stream, data, points) = sample();
        let map = walk(&stream, data.len() as u64).unwrap();
        assert_eq!(map.points, points);
        assert_eq!(map.chunks, 5);
        assert_eq!(map.packed_len, stream.len() as u64);
        assert_eq!(map.widest(), 3999);

        // The claim the map stands for: a fresh decoder at a point gives
        // the same bytes as the decode from the start.
        let mut whole = Vec::new();
        Lzma2Reader::new(&stream[..], 4096, None)
            .read_to_end(&mut whole)
            .unwrap();
        assert_eq!(whole, data);
        for point in &map.points {
            let mut rest = Vec::new();
            Lzma2Reader::new(&stream[point.packed as usize..], 4096, None)
                .read_to_end(&mut rest)
                .unwrap();
            assert_eq!(rest, data[point.output as usize..]);
        }
    }

    #[test]
    fn a_stream_with_one_reset_has_no_points() {
        let data = noise(300, 1);
        let mut stream = stored(true, &data[..100]);
        stream.extend(stored(false, &data[100..]));
        stream.push(0x00);
        let map = walk(&stream, 300).unwrap();
        assert!(map.points.is_empty());
        assert_eq!(map.widest(), 300);

        assert_eq!(walk(&[0x00], 0).unwrap().chunks, 0);
    }

    #[test]
    fn lzma_chunk_sizes_and_classes() {
        let mut stream = lzma(0xE0, 2 << 20, 0xFFFF);
        stream.extend(lzma(0x80, 1, 1));
        stream.extend(lzma(0xA0, 70_000, 300));
        stream.extend(lzma(0xC0, 65_536, 2));
        let second = stream.len() as u64;
        stream.extend(lzma(0xE0, 5, 9));
        stream.extend(stored(false, &[1, 2, 3]));
        stream.push(0x00);
        let output = (2 << 20) + 1 + 70_000 + 65_536 + 5 + 3;
        let map = walk(&stream, output).unwrap();
        assert_eq!(
            map.points,
            [Point {
                packed: second,
                output: output - 8,
            }]
        );
        assert_eq!(map.chunks, 6);
    }

    #[test]
    fn what_a_decoder_would_refuse_is_refused() {
        let (stream, data, _) = sample();
        let output = data.len() as u64;
        let with = |change: &dyn Fn(&mut Vec<u8>)| {
            let mut bytes = stream.clone();
            change(&mut bytes);
            bytes
        };

        let reserved = with(&|s| s[0] = 0x03);
        assert!(refused(&reserved, output).contains("reserved"));
        for opening in [0x02, 0x80, 0xA0, 0xC0] {
            let mut s = lzma(opening, 10, 10);
            if opening == 0x02 {
                s = stored(false, &[0; 10]);
            }
            s.push(0x00);
            assert!(refused(&s, 10).contains("start with a dictionary reset"));
        }
        for after in [0x80, 0xA0] {
            let mut s = stored(true, &[0; 4]);
            s.extend(lzma(after, 10, 10));
            s.push(0x00);
            assert!(refused(&s, 14).contains("no properties"));
        }
        // A reset stays owed across stored chunks until properties arrive.
        let mut owed = stored(true, &[0; 4]);
        owed.extend(stored(false, &[0; 4]));
        owed.extend(lzma(0x80, 10, 10));
        owed.push(0x00);
        assert!(refused(&owed, 18).contains("no properties"));
        let mut paid = stored(true, &[0; 4]);
        paid.extend(stored(false, &[0; 4]));
        paid.extend(lzma(0xC0, 10, 10));
        paid.push(0x00);
        assert!(walk(&paid, 18).unwrap().points.is_empty());
        let mut bad_props = lzma(0xE0, 10, 10);
        bad_props[5] = 225;
        bad_props.push(0x00);
        assert!(refused(&bad_props, 10).contains("properties"));
        let mut lc_lp = lzma(0xE0, 10, 10);
        lc_lp[5] = 4 * 9 + 1;
        lc_lp.push(0x00);
        assert!(refused(&lc_lp, 10).contains("properties"));

        let no_end = &stream[..stream.len() - 1];
        assert!(refused(no_end, output).contains("past its end"));
        let trailing = with(&|s| s.push(0x00));
        assert!(refused(&trailing, output).contains("after its end marker"));
        let early = with(&|s| s[1503] = 0x00);
        assert!(refused(&early, output).contains("after its end marker"));
        assert!(refused(&stream, output + 1).contains("less than"));
        assert!(refused(&stream, output - 1).contains("more than"));
        assert!(refused(&[], 0).contains("no end marker"));
    }

    /// Cut anywhere, the stream is refused, whether the cut is known (a
    /// shorter stream) or not (the file ends inside the stream).
    #[test]
    fn every_truncation_is_refused() {
        let (mut stream, data, _) = sample();
        stream.splice(0..0, lzma(0xE0, 100, 40));
        let output = data.len() as u64 + 100;
        assert!(walk(&stream, output).is_ok());
        for cut in 0..stream.len() {
            assert!(walk(&stream[..cut], output).is_err(), "cut at {cut}");
            let unknown = map(
                &mut Cursor::new(&stream[..cut]),
                0,
                stream.len() as u64,
                output,
                &mut Budget::default(),
            );
            assert!(unknown.is_err(), "file cut at {cut}");
        }
    }

    /// Headers at every position around the edge of what one read holds,
    /// from a reader that hands out a byte at a time.
    #[test]
    fn headers_across_reads() {
        struct Trickle<R>(R);
        impl<R: Read> Read for Trickle<R> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let n = buf.len().min(1);
                self.0.read(&mut buf[..n])
            }
        }
        impl<R: Seek> Seek for Trickle<R> {
            fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
                self.0.seek(to)
            }
        }

        for lead in WINDOW - 12..WINDOW + 4 {
            // 100 bytes of something else in front: the stream need not
            // start where the file does.
            let mut file = vec![0xAA; 100];
            file.extend(stored(true, &noise(lead, 3)));
            let point = (file.len() - 100) as u64;
            file.extend(lzma(0xE0, 77, 30));
            file.extend(stored(false, &[9; 5]));
            file.push(0x00);
            let len = (file.len() - 100) as u64;
            let output = lead as u64 + 77 + 5;
            let map = map(
                &mut Trickle(Cursor::new(&file)),
                100,
                len,
                output,
                &mut Budget::default(),
            )
            .unwrap();
            assert_eq!(
                map.points,
                [Point {
                    packed: point,
                    output: lead as u64,
                }]
            );
        }
    }

    #[test]
    fn the_budget_stops_the_walk() {
        let mut stream = Vec::new();
        for i in 0..1000 {
            stream.extend(stored(i == 0, &[0]));
        }
        stream.push(0x00);
        // 1000 chunks and the end marker.
        let mut exact = Budget::of(1001);
        assert!(map(&mut Cursor::new(&stream), 0, 4001, 1000, &mut exact).is_ok());
        let mut short = Budget::of(1000);
        assert!(matches!(
            map(&mut Cursor::new(&stream), 0, 4001, 1000, &mut short),
            Err(Error::TooLong)
        ));
        // Shared: what one stream used is gone for the next.
        let mut shared = Budget::of(1500);
        assert!(map(&mut Cursor::new(&stream), 0, 4001, 1000, &mut shared).is_ok());
        assert!(matches!(
            map(&mut Cursor::new(&stream), 0, 4001, 1000, &mut shared),
            Err(Error::TooLong)
        ));
    }

    #[test]
    fn offsets_that_overflow_are_refused() {
        let (stream, data, _) = sample();
        for (start, len) in [
            (u64::MAX, stream.len() as u64),
            (u64::MAX - 2, u64::MAX),
            (0, u64::MAX),
            (1 << 63, 1 << 63),
        ] {
            let got = map(
                &mut Cursor::new(&stream),
                start,
                len,
                data.len() as u64,
                &mut Budget::default(),
            );
            assert!(got.is_err(), "start {start}, length {len}");
        }
    }

    /// Damaged and random streams: any answer is fine but a panic, and a
    /// map that comes back describes the bytes it was read from.
    #[test]
    fn damage_never_panics_and_maps_stay_true() {
        let (mut good, data, _) = sample();
        good.splice(0..0, lzma(0xE0, 3000, 500));
        let output = data.len() as u64 + 3000;
        let mut x = 99u64;
        let mut next = |below: usize| {
            x = (x * 1_103_515_245 + 12_345) & 0x7fff_ffff;
            (x >> 8) as usize % below
        };
        for round in 0..20_000 {
            let mut bytes = if round % 4 == 0 {
                noise(next(64) + 1, round)
            } else {
                good.clone()
            };
            for _ in 0..=next(3) {
                let at = next(bytes.len());
                bytes[at] = match next(4) {
                    0 => 0x00,
                    1 => 0x01,
                    2 => 0xE0 | next(32) as u8,
                    _ => next(256) as u8,
                };
            }
            let declared = if next(8) == 0 {
                next(20_000) as u64
            } else {
                output
            };
            let Ok(map) = walk(&bytes, declared) else {
                continue;
            };
            assert_eq!(map.output_len, declared);
            assert_eq!(bytes[bytes.len() - 1], 0x00);
            let mut last = (0, 0);
            for p in &map.points {
                assert!(p.packed > last.0 && p.output > last.1);
                assert!(p.output < declared);
                let control = bytes[p.packed as usize];
                assert!(control == 0x01 || control >= 0xE0);
                last = (p.packed, p.output);
            }
        }
    }
}
