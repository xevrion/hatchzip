//! The patched ruzstd (vendor/ruzstd) saves a zstd frame decoder between two
//! blocks and restores it. A one-frame .tar.zst is freed as it extracts only
//! if a decoder restored from any such point decodes the rest exactly as the
//! decoder it came from: these tests restore at every block boundary of
//! frames written with several levels and windows and compare the rest byte
//! for byte.

use std::io::Read;

use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};

/// Text-like runs, random bytes zstd stores as raw blocks, and zeros it
/// writes as RLE blocks, so a frame has every kind of block and matches
/// that reach back across block boundaries.
fn sample(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let words: [&[u8]; 8] = [
        b"archive ",
        b"extract ",
        b"block ",
        b"frame ",
        b"window ",
        b"in place ",
        b"\n",
        b"tar ",
    ];
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        let run = 1 + (next() % 300_000) as usize;
        match next() % 4 {
            0 | 1 => {
                let end = (out.len() + run).min(len);
                while out.len() < end {
                    out.extend_from_slice(words[(next() % 8) as usize]);
                }
            }
            2 => out.extend((0..run / 2).map(|_| next() as u8)),
            _ => out.resize(out.len() + run, 0),
        }
    }
    out.truncate(len);
    out
}

/// Words drawn evenly from a few, with a letter now and then: literals
/// whose statistics stay the same from block to block, so libzstd reuses
/// the previous block's Huffman table (a treeless literals section).
fn steady_text(len: usize) -> Vec<u8> {
    let mut x = 9u64;
    let words: [&[u8]; 8] = [
        b"archive ",
        b"extract ",
        b"block ",
        b"frame ",
        b"window ",
        b"in place ",
        b"\n",
        b"tar ",
    ];
    let mut out = Vec::with_capacity(len + 16);
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend_from_slice(words[(x % 8) as usize]);
        if x.is_multiple_of(5) {
            out.push(b'a' + (x >> 8) as u8 % 26);
        }
    }
    out
}

/// One frame from libzstd at `level`, with a window of `1 << window_log`
/// (0 for the level's own), with or without its checksum. `pledged` puts
/// the content size in the header, which for a small input makes a
/// single-segment frame whose window is the content.
fn compress(data: &[u8], level: i32, window_log: u32, checksum: bool, pledged: bool) -> Vec<u8> {
    let mut e = zstd::stream::write::Encoder::new(Vec::new(), level).unwrap();
    if window_log != 0 {
        e.window_log(window_log).unwrap();
    }
    e.include_checksum(checksum).unwrap();
    if pledged {
        e.set_pledged_src_size(Some(data.len() as u64)).unwrap();
    }
    std::io::Write::write_all(&mut e, data).unwrap();
    e.finish().unwrap()
}

/// What a frame is made of, from its block headers and the sections inside
/// its compressed blocks, so a test can check it covered what it meant to.
#[derive(Default, Debug)]
struct Kinds {
    raw: usize,
    rle: usize,
    compressed: usize,
    treeless: usize,
    /// Sequence table modes seen in any of the three tables: predefined,
    /// RLE, FSE-compressed and repeat.
    modes: [usize; 4],
}

fn kinds(frame: &[u8]) -> Kinds {
    let mut k = Kinds::default();
    let d = frame[4];
    let single = d & 0x20 != 0;
    let fcs = match d >> 6 {
        0 => usize::from(single),
        1 => 2,
        2 => 4,
        _ => 8,
    };
    let mut at = 5 + usize::from(!single) + [0, 1, 2, 4][usize::from(d & 3)] + fcs;
    loop {
        let h = u32::from_le_bytes([frame[at], frame[at + 1], frame[at + 2], 0]);
        at += 3;
        let size = (h >> 3) as usize;
        match (h >> 1) & 3 {
            0 => {
                k.raw += 1;
                at += size;
            }
            1 => {
                k.rle += 1;
                at += 1;
            }
            _ => {
                k.compressed += 1;
                section_kinds(&frame[at..at + size], &mut k);
                at += size;
            }
        }
        if h & 1 != 0 {
            return k;
        }
    }
}

fn section_kinds(block: &[u8], k: &mut Kinds) {
    let b = |i: usize| usize::from(block[i]);
    let kind = b(0) & 3;
    let format = (b(0) >> 2) & 3;
    let (header, content) = match kind {
        0 | 1 => {
            let (header, regen) = match format {
                0 | 2 => (1, b(0) >> 3),
                1 => (2, (b(0) >> 4) + (b(1) << 4)),
                _ => (3, (b(0) >> 4) + (b(1) << 4) + (b(2) << 12)),
            };
            (header, if kind == 0 { regen } else { 1 })
        }
        _ => {
            if kind == 3 {
                k.treeless += 1;
            }
            let v = (0..5).fold(0u64, |v, i| {
                v | (block.get(i).copied().unwrap_or(0) as u64) << (8 * i)
            });
            match format {
                0 | 1 => (3, ((v >> 14) & 0x3FF) as usize),
                2 => (4, ((v >> 18) & 0x3FFF) as usize),
                _ => (5, ((v >> 22) & 0x3FFFF) as usize),
            }
        }
    };
    let seq = &block[header + content..];
    let (count, used) = match seq[0] {
        0 => return,
        n if n < 128 => (usize::from(n), 1),
        255 => (usize::from(seq[1]) + (usize::from(seq[2]) << 8) + 0x7F00, 3),
        n => (((usize::from(n) - 128) << 8) + usize::from(seq[1]), 2),
    };
    if count == 0 {
        return;
    }
    let modes = seq[used];
    for shift in [6, 4, 2] {
        k.modes[usize::from((modes >> shift) & 3)] += 1;
    }
}

/// Counts what the decoder takes from the frame, so a restored decoder can
/// be started where the snapshot was taken.
struct Counting<'a> {
    data: &'a [u8],
    at: usize,
}

impl Read for Counting<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = (&self.data[self.at..]).read(buf)?;
        self.at += n;
        Ok(n)
    }
}

/// Reads out everything the decoder lets go of now.
fn read_out(d: &mut FrameDecoder, out: &mut Vec<u8>) {
    let mut buf = [0u8; 8192];
    loop {
        let n = d.read(&mut buf).unwrap();
        if n == 0 {
            return;
        }
        out.extend_from_slice(&buf[..n]);
    }
}

/// The rest of the frame from `d`, whose source is `src`.
fn decode_rest(d: &mut FrameDecoder, src: &mut impl Read) -> Vec<u8> {
    let mut out = Vec::new();
    while !d.is_finished() {
        d.decode_blocks(&mut *src, BlockDecodingStrategy::UptoBlocks(1))
            .unwrap();
        read_out(d, &mut out);
    }
    read_out(d, &mut out);
    out
}

/// Decodes `frame`, whose content is `data`, a block at a time; at every
/// block boundary a decoder restored from a snapshot must save back to the
/// same snapshot and decode the rest of the frame exactly as `data` has
/// it. How many points were checked.
fn every_boundary(data: &[u8], frame: &[u8], max_window: u64) -> usize {
    let mut src = Counting { data: frame, at: 0 };
    let mut d = FrameDecoder::new();
    d.set_max_window_size(max_window);
    d.reset(&mut src).unwrap();
    let mut out = Vec::new();
    let mut points = 0;
    loop {
        assert!(
            d.can_snapshot(),
            "at a block boundary with nothing past the window"
        );
        let snap = d.snapshot().unwrap();
        let mut restored = FrameDecoder::restore(&snap, max_window).unwrap();
        assert_eq!(restored.snapshot().as_deref(), Some(&snap[..]));
        let rest = decode_rest(&mut restored, &mut &frame[src.at..]);
        assert_eq!(
            out.len() + rest.len(),
            data.len(),
            "point {points}: {} bytes out",
            out.len()
        );
        assert!(rest == data[out.len()..], "point {points}");
        if frame[4] & 0x04 != 0 {
            assert_eq!(
                restored.get_checksum_from_data(),
                Some(u32::from_le_bytes(
                    frame[frame.len() - 4..].try_into().unwrap()
                ))
            );
        }
        points += 1;
        d.decode_blocks(&mut src, BlockDecodingStrategy::UptoBlocks(1))
            .unwrap();
        read_out(&mut d, &mut out);
        if d.is_finished() {
            assert!(!d.can_snapshot() && d.snapshot().is_none());
            assert_eq!(out, data);
            assert_eq!(src.at, frame.len());
            return points;
        }
    }
}

#[test]
fn restores_at_every_block_boundary() {
    let mixed = sample(3 << 20, 7);
    let text = steady_text(2 << 20);
    let mut seen = Kinds::default();
    // Windows smaller than the output, so the decoder lets go of output and
    // matches reach back across blocks into what a snapshot holds; the
    // level's own window; and checksums on and off.
    for (data, level, window_log, checksum) in [
        (&mixed, 1, 18, true),
        (&mixed, 3, 19, true),
        (&mixed, 19, 20, false),
        (&mixed, 3, 0, true),
        (&mixed, 19, 0, true),
        (&mixed, -5, 17, true),
        (&text, 3, 17, true),
        (&text, 19, 0, true),
    ] {
        let frame = compress(data, level, window_log, checksum, false);
        let k = kinds(&frame);
        let points = every_boundary(data, &frame, 1 << 27);
        assert_eq!(points, k.raw + k.rle + k.compressed, "-{level}");
        seen.raw += k.raw;
        seen.rle += k.rle;
        seen.compressed += k.compressed;
        seen.treeless += k.treeless;
        for (s, m) in seen.modes.iter_mut().zip(k.modes) {
            *s += m;
        }
    }
    // Every kind of block, literals that reuse the Huffman table, and every
    // sequence table mode.
    assert!(
        seen.raw > 0 && seen.rle > 0 && seen.compressed > 0 && seen.treeless > 0,
        "{seen:?}"
    );
    assert!(seen.modes.iter().all(|m| *m > 0), "{seen:?}");
}

#[test]
fn restores_a_single_segment_frame() {
    // The content size in the header and a window no larger than it.
    let data = sample(700_000, 3);
    let frame = compress(&data, 3, 0, true, true);
    assert_ne!(frame[4] & 0x20, 0, "a single-segment frame");
    assert!(every_boundary(&data, &frame, 1 << 27) > 1);
}

#[test]
fn restores_sequence_tables_in_rle_mode() {
    // Short repeats of one length at one offset: a table of a single
    // symbol, which libzstd writes as RLE.
    let mut data = Vec::new();
    for i in 0..60_000u32 {
        data.extend_from_slice(b"abcdabcd");
        data.push((i % 251) as u8);
    }
    let frame = compress(&data, 1, 17, true, false);
    let k = kinds(&frame);
    assert!(k.modes[1] > 0, "{k:?}");
    every_boundary(&data, &frame, 1 << 27);
}

#[test]
fn an_empty_frame_has_only_its_start_to_restore() {
    let frame = compress(&[], 3, 0, true, false);
    assert_eq!(every_boundary(&[], &frame, 1 << 27), 1);
}

#[test]
fn no_snapshot_after_a_failed_read() {
    let data = sample(1 << 20, 11);
    let frame = compress(&data, 3, 17, true, false);
    // Cut short in the second block's header.
    let mut src = Counting {
        data: &frame,
        at: 0,
    };
    let mut d = FrameDecoder::new();
    d.reset(&mut src).unwrap();
    d.decode_blocks(&mut src, BlockDecodingStrategy::UptoBlocks(1))
        .unwrap();
    let at = src.at;
    let mut short = &frame[at..at + 2];
    assert!(
        d.decode_blocks(&mut short, BlockDecodingStrategy::UptoBlocks(1))
            .is_err()
    );
    let mut sink = Vec::new();
    read_out(&mut d, &mut sink);
    assert!(!d.can_snapshot() && d.snapshot().is_none());
    // A fresh frame clears it.
    d.reset(&mut &frame[..]).unwrap();
    assert!(d.can_snapshot());
}

/// A snapshot from the middle of a frame, and the frame from that point.
fn one_point() -> (Vec<u8>, Vec<u8>) {
    let data = sample(1 << 20, 5);
    let frame = compress(&data, 19, 17, true, false);
    let mut src = Counting {
        data: &frame,
        at: 0,
    };
    let mut d = FrameDecoder::new();
    d.reset(&mut src).unwrap();
    let mut out = Vec::new();
    for _ in 0..4 {
        d.decode_blocks(&mut src, BlockDecodingStrategy::UptoBlocks(1))
            .unwrap();
        read_out(&mut d, &mut out);
    }
    (d.snapshot().unwrap(), frame[src.at..].to_vec())
}

#[test]
fn refuses_a_damaged_snapshot_without_panicking() {
    let (snap, rest) = one_point();
    // Every length but the whole is refused.
    for len in 0..snap.len() {
        assert!(
            FrameDecoder::restore(&snap[..len], 1 << 27).is_err(),
            "{len}"
        );
    }
    let mut longer = snap.clone();
    longer.push(0);
    assert!(FrameDecoder::restore(&longer, 1 << 27).is_err());
    // A window over the limit the decoder is given.
    assert!(FrameDecoder::restore(&snap, 1 << 16).is_err());
    // Every byte before the window held flipped: refused, or a decoder
    // that decodes or fails, never a panic. The window is last, after its
    // length.
    let u64_at = |p: usize| u64::from_le_bytes(snap[p..p + 8].try_into().unwrap()) as usize;
    let held = (0..snap.len() - 8)
        .rev()
        .map(|p| snap.len() - p - 8)
        .find(|&h| u64_at(snap.len() - h - 8) == h)
        .unwrap();
    assert!(held > 0);
    for i in 0..snap.len() - held {
        for flip in [1u8, 0x80, 0xFF] {
            let mut bad = snap.clone();
            bad[i] ^= flip;
            if let Ok(mut d) = FrameDecoder::restore(&bad, 1 << 27) {
                let mut src = &rest[..];
                while !d.is_finished() {
                    if d.decode_blocks(&mut src, BlockDecodingStrategy::UptoBlocks(1))
                        .is_err()
                    {
                        break;
                    }
                    let mut sink = Vec::new();
                    read_out(&mut d, &mut sink);
                }
            }
        }
    }
}

/// Tables a snapshot holds are rebuilt only from what a block could have
/// left: these are each refused.
#[test]
fn refuses_tables_no_block_could_leave() {
    let (snap, _) = one_point();
    let header = usize::from(snap[4]);
    // Magic, header, three counters and three offsets.
    let huffman = 5 + header + 24 + 12;
    let weights = usize::from(u16::from_le_bytes([snap[huffman], snap[huffman + 1]]));
    let ll = huffman + 2 + weights;
    let refused = |edit: &dyn Fn(&mut Vec<u8>)| {
        let mut bad = snap.clone();
        edit(&mut bad);
        let e = FrameDecoder::restore(&bad, 1 << 27).err().unwrap();
        e.to_string()
    };
    // A repeat offset of 0.
    let why = refused(&|s| s[5 + header + 24..5 + header + 28].fill(0));
    assert!(why.contains("offset"), "{why}");
    // An accuracy log above the literal lengths' 9, and one below 5.
    assert!(snap[ll] != 0, "the literal length table is in use");
    for acc in [10, 4] {
        let why = refused(&|s| s[ll] = acc);
        assert!(why.contains("FSE"), "{why}");
    }
    // A probability below -1.
    let why = refused(&|s| s[ll + 3..ll + 5].copy_from_slice(&(-2i16).to_le_bytes()));
    assert!(why.contains("FSE"), "{why}");
    // A Huffman weight over 11.
    if weights > 0 {
        let why = refused(&|s| s[huffman + 2] = 12);
        assert!(why.contains("Huffman"), "{why}");
    }
}

/// Counters a snapshot from a damaged or planted file names are held to
/// what its blocks could have made, so a restored decoder never overflows
/// one: the fuzz finding had an input counter 256 short of `u64::MAX`,
/// which the next block header pushed past it.
#[test]
fn refuses_counters_a_decoder_would_overflow() {
    let (snap, rest) = one_point();
    let header = usize::from(snap[4]);
    let counters = 5 + header;
    let refused = |at: usize, value: u64| {
        let mut bad = snap.clone();
        bad[at..at + 8].copy_from_slice(&value.to_le_bytes());
        FrameDecoder::restore(&bad, 1 << 27)
            .err()
            .map(|e| e.to_string())
    };
    // Blocks, input read and output, each near the top of its range.
    for (at, value) in [
        (counters, u64::MAX),
        (counters, 1 << 41),
        (counters + 8, u64::MAX - 0xff),
        (counters + 8, 1 << 50),
        (counters + 16, u64::MAX),
    ] {
        let why = refused(at, value).unwrap_or_else(|| panic!("{at}: {value} restored"));
        assert!(why.contains("counters"), "{why}");
    }
    // A repeat offset past the frame's window.
    let mut bad = snap.clone();
    bad[counters + 24..counters + 28].copy_from_slice(&u32::MAX.to_le_bytes());
    let why = FrameDecoder::restore(&bad, 1 << 27)
        .err()
        .unwrap()
        .to_string();
    assert!(why.contains("past its window"), "{why}");
    // The snapshot itself still restores and decodes on.
    let mut d = FrameDecoder::restore(&snap, 1 << 27).unwrap();
    decode_rest(&mut d, &mut &rest[..]);
}

/// The fuzz target's finding, run as the target runs it: the snapshot is
/// refused, or the decoder restored from it fails, and nothing panics.
#[test]
fn the_overflowing_fuzz_input_is_refused() {
    let data = include_bytes!("../../../../fuzz/corpus/zstd_restore/overflowing-input-counter");
    let len = u32::from_le_bytes(data[..4].try_into().unwrap()) as usize;
    let (snapshot, mut stream) = data[4..].split_at(len);
    if let Ok(mut d) = FrameDecoder::restore(snapshot, 1 << 20) {
        while !d.is_finished()
            && d.decode_blocks(&mut stream, BlockDecodingStrategy::UptoBlocks(1))
                .is_ok()
        {
            let mut sink = Vec::new();
            read_out(&mut d, &mut sink);
        }
    }
    assert!(FrameDecoder::restore(snapshot, 1 << 20).is_err());
}
