#![no_main]

use std::io::Read;

use libfuzzer_sys::fuzz_target;
use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};

/// The largest window a snapshot may name, as the core caps it on a phone.
/// Kept small here so a mutated header cannot allocate much.
const MAX_WINDOW: u64 = 1 << 20;

/// How much a restored decoder and the one it came from are compared over.
const COMPARE: usize = 256 * 1024;

// A zstd frame decoder restored from a snapshot (the patched ruzstd in
// vendor/ruzstd): the input is a 4-byte little-endian snapshot length, the
// snapshot, then the frame from that point. Restoring may refuse and
// decoding may fail; neither may panic. At the first block boundary the
// decoder reaches, a decoder restored from a fresh snapshot must decode
// what follows exactly as the decoder that went on, and fail where it
// fails.
fuzz_target!(|data: &[u8]| {
    let Some((len, rest)) = data.split_first_chunk::<4>() else {
        return;
    };
    let len = u32::from_le_bytes(*len) as usize;
    if len > rest.len() {
        return;
    }
    let (snapshot, mut stream) = rest.split_at(len);
    let Ok(mut decoder) = FrameDecoder::restore(snapshot, MAX_WINDOW) else {
        return;
    };
    let mut out = Vec::new();
    if decoder
        .decode_blocks(&mut stream, BlockDecodingStrategy::UptoBlocks(1))
        .is_err()
    {
        assert!(!decoder.can_snapshot() && decoder.snapshot().is_none());
        return;
    }
    read_out(&mut decoder, &mut out);
    if decoder.is_finished() {
        return;
    }
    let again = decoder.snapshot().expect("a snapshot at a block boundary");
    let mut restored =
        FrameDecoder::restore(&again, MAX_WINDOW).expect("a snapshot just taken restores");
    assert_eq!(restored.snapshot().as_deref(), Some(&again[..]));
    assert_eq!(decode(&mut restored, stream), decode(&mut decoder, stream));
});

fn read_out(d: &mut FrameDecoder, out: &mut Vec<u8>) {
    let mut buf = [0u8; 4096];
    while let Ok(n) = d.read(&mut buf) {
        if n == 0 {
            return;
        }
        out.extend_from_slice(&buf[..n]);
    }
}

/// Up to [`COMPARE`] bytes of output, whether decoding failed before
/// that, and the checksum the frame carries if it was reached.
fn decode(d: &mut FrameDecoder, mut src: &[u8]) -> (Vec<u8>, bool, Option<u32>) {
    let mut out = Vec::new();
    while out.len() < COMPARE && !d.is_finished() {
        if d.decode_blocks(&mut src, BlockDecodingStrategy::UptoBlocks(1))
            .is_err()
        {
            return (out, true, None);
        }
        read_out(d, &mut out);
    }
    read_out(d, &mut out);
    out.truncate(COMPARE);
    (out, false, d.get_checksum_from_data())
}
