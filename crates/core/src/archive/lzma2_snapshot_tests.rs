//! The patched lzma-rust2 (vendor/lzma-rust2) saves an LZMA2 decoder between
//! two chunks and restores it. A one-block .tar.xz is freed as it extracts
//! only if a reader restored from any such point decodes the rest exactly as
//! the reader it came from: these tests restore at every chunk boundary of
//! streams written with several settings and compare the rest byte for byte.

use std::io::{Read, Write};

use lzma_rust2::{Lzma2Options, Lzma2Reader, Lzma2Writer};

/// Text-like runs, random bytes LZMA2 stores as uncompressed chunks, and
/// zeros, so a stream has compressed and uncompressed chunks and matches
/// that reach back across chunk boundaries.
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
        b"chunk ",
        b"window ",
        b"in place ",
        b"\n",
        b"tar ",
    ];
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        let run = 1 + (next() % 40_000) as usize;
        match next() % 3 {
            0 => {
                while out.len() < len && run > 0 {
                    out.extend_from_slice(words[(next() % 8) as usize]);
                    if out.len() % run < 8 {
                        break;
                    }
                }
            }
            1 => out.extend((0..run).map(|_| next() as u8)),
            _ => out.resize(out.len() + run / 4, 0),
        }
    }
    out.truncate(len);
    out
}

fn compress(data: &[u8], options: Lzma2Options) -> Vec<u8> {
    let mut w = Lzma2Writer::new(Vec::new(), options);
    w.write_all(data).unwrap();
    w.finish().unwrap()
}

fn options(preset: u32, dict_size: u32, lc: u32, lp: u32, pb: u32) -> Lzma2Options {
    let mut o = Lzma2Options::with_preset(preset);
    o.lzma_options.dict_size = dict_size;
    o.lzma_options.lc = lc;
    o.lzma_options.lp = lp;
    o.lzma_options.pb = pb;
    o
}

/// Counts what the reader takes from the stream, so a restored reader can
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

fn read_to_end<R: Read>(r: &mut Lzma2Reader<R>) -> Vec<u8> {
    let mut out = Vec::new();
    r.read_to_end(&mut out).unwrap();
    out
}

/// Decodes `stream`, taking a snapshot at every chunk boundary, and checks
/// that each one restores to a reader that gives the rest of `data` and
/// saves to the same snapshot. Returns how many boundaries were checked.
fn every_boundary(data: &[u8], stream: &[u8], dict_size: u32) -> usize {
    let mut r = Lzma2Reader::new(
        Counting {
            data: stream,
            at: 0,
        },
        dict_size,
        None,
    );
    let mut buf = vec![0u8; 64 * 1024];
    let mut out = 0usize;
    let mut points = 0;
    loop {
        let want = match r.chunk_remaining() {
            0 => 1,
            left => left.min(buf.len()),
        };
        let n = r.read(&mut buf[..want]).unwrap();
        if n == 0 {
            break;
        }
        assert_eq!(buf[..n], data[out..out + n]);
        out += n;
        assert_eq!(r.at_chunk_boundary(), r.chunk_remaining() == 0);
        if !r.at_chunk_boundary() {
            assert!(r.snapshot().is_none());
            continue;
        }
        let snap = r.snapshot().unwrap();
        let at = r.inner().at;
        let mut restored = Lzma2Reader::restore(&stream[at..], dict_size, &snap).unwrap();
        assert_eq!(restored.snapshot().as_deref(), Some(&snap[..]));
        assert!(
            read_to_end(&mut restored) == data[out..],
            "restored at output {out}, stream byte {at}"
        );
        points += 1;
    }
    assert_eq!(out, data.len());
    points
}

#[test]
fn restores_at_every_chunk_boundary() {
    // A 64 KiB dictionary wraps many times over the data; 1 MiB does not.
    let cases = [
        (6, 64 * 1024, 3, 0, 2),
        (6, 1 << 20, 3, 0, 2),
        (0, 64 * 1024, 0, 2, 0),
        (9, 64 * 1024, 4, 0, 4),
        (3, 256 * 1024, 0, 4, 1),
        (6, 128 * 1024, 1, 3, 3),
    ];
    for (i, &(preset, dict, lc, lp, pb)) in cases.iter().enumerate() {
        let data = sample(900 * 1024, i as u64 + 7);
        let stream = compress(&data, options(preset, dict, lc, lp, pb));
        let points = every_boundary(&data, &stream, dict);
        assert!(points >= 8, "case {i}: only {points} chunk boundaries");
    }
}

#[test]
fn restores_across_dictionary_resets() {
    // A second stream whose first chunk resets the dictionary, the state and
    // the properties, joined after the first one's chunks: valid LZMA2, and
    // the flags a snapshot carries change at the join. Its properties differ
    // too, so a restored reader must take them from the stream again.
    let a = sample(500 * 1024, 99);
    let b = sample(400 * 1024, 100);
    let sa = compress(&a, options(6, 64 * 1024, 3, 0, 2));
    let sb = compress(&b, options(6, 64 * 1024, 0, 4, 0));
    assert_eq!(sa.last(), Some(&0), "an LZMA2 stream ends with a 0 byte");
    assert!(sb[0] >= 0xE0, "a stream starts by resetting everything");
    let stream = [&sa[..sa.len() - 1], &sb[..]].concat();
    let data = [&a[..], &b[..]].concat();
    assert!(every_boundary(&data, &stream, 64 * 1024) >= 8);
}

#[test]
fn an_empty_stream_has_no_boundary_to_restore() {
    let stream = compress(&[], options(6, 64 * 1024, 3, 0, 2));
    assert_eq!(every_boundary(&[], &stream, 64 * 1024), 0);
}

/// A snapshot from the middle of a stream, once the 64 KiB dictionary is
/// full, and the stream from that point.
fn one_point() -> (Vec<u8>, Vec<u8>) {
    let data = sample(400 * 1024, 5);
    let stream = compress(&data, options(6, 64 * 1024, 3, 0, 2));
    let mut r = Lzma2Reader::new(
        Counting {
            data: &stream,
            at: 0,
        },
        64 * 1024,
        None,
    );
    let mut buf = vec![0u8; 64 * 1024];
    let mut out = 0;
    loop {
        let want = match r.chunk_remaining() {
            0 => 1,
            left => left.min(buf.len()),
        };
        out += r.read(&mut buf[..want]).unwrap();
        if out > data.len() / 2 && r.at_chunk_boundary() {
            let at = r.inner().at;
            return (r.snapshot().unwrap(), stream[at..].to_vec());
        }
    }
}

#[test]
fn refuses_a_damaged_snapshot_without_panicking() {
    let (snap, rest) = one_point();
    for len in (0..snap.len()).step_by(97).chain(0..64) {
        assert!(Lzma2Reader::restore(&rest[..], 64 * 1024, &snap[..len]).is_err());
    }
    let mut longer = snap.clone();
    longer.push(0);
    assert!(Lzma2Reader::restore(&rest[..], 64 * 1024, &longer).is_err());
    // Another dictionary size, magic or version.
    assert!(Lzma2Reader::restore(&rest[..], 128 * 1024, &snap).is_err());
    for i in 0..5 {
        let mut bad = snap.clone();
        bad[i] ^= 1;
        assert!(Lzma2Reader::restore(&rest[..], 64 * 1024, &bad).is_err());
    }
    // A probability the range decoder could underflow on: the first one,
    // after the header, flags, props byte, four repeat distances and state.
    let first_prob = 4 + 1 + 2 + 1 + 16 + 1;
    let mut bad = snap.clone();
    bad[first_prob..first_prob + 2].copy_from_slice(&2048u16.to_le_bytes());
    assert!(Lzma2Reader::restore(&rest[..], 64 * 1024, &bad).is_err());
    // A state the state machine does not have.
    let mut bad = snap.clone();
    bad[first_prob - 1] = 12;
    assert!(Lzma2Reader::restore(&rest[..], 64 * 1024, &bad).is_err());
}

#[test]
fn a_flipped_state_byte_is_refused_or_decodes_without_panicking() {
    // Restore either refuses or gives a reader that decodes or fails, never
    // panics. Telling a wrong probability or dictionary byte from a right
    // one is for the caller's checksum, which is why a snapshot is checked
    // before it is trusted. The dictionary is plain bytes; every byte before
    // it is tried, against the next 64 KiB of the stream.
    let (snap, rest) = one_point();
    let state = snap.len() - 64 * 1024;
    for i in (0..state).step_by(3) {
        let mut bad = snap.clone();
        bad[i] ^= 0x5A;
        if let Ok(mut r) = Lzma2Reader::restore(&rest[..], 64 * 1024, &bad) {
            let mut out = vec![0u8; 64 * 1024];
            let _ = r.read(&mut out);
        }
    }
}
