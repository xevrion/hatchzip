#![no_main]

use std::io::Read;

use libfuzzer_sys::fuzz_target;
use lzma_rust2::Lzma2Reader;

/// The dictionary size the seeds were taken with; a snapshot for another
/// size is refused before anything else is read.
const DICT: u32 = 4096;

// An LZMA2 decoder restored from a snapshot (the patched lzma-rust2 in
// vendor/lzma-rust2): the input is a 4-byte little-endian snapshot length,
// the snapshot, then the stream from that point. Restoring may refuse and
// decoding may fail; neither may panic, and a restored reader that decodes
// must stop at a chunk boundary with a snapshot it can take again.
fuzz_target!(|data: &[u8]| {
    let Some((len, rest)) = data.split_first_chunk::<4>() else {
        return;
    };
    let len = u32::from_le_bytes(*len) as usize;
    if len > rest.len() {
        return;
    }
    let (snapshot, stream) = rest.split_at(len);
    let Ok(mut reader) = Lzma2Reader::restore(stream, DICT, snapshot) else {
        return;
    };
    let mut buf = vec![0u8; 64 * 1024];
    let mut out = 0usize;
    while out < 4 << 20 {
        let want = match reader.chunk_remaining() {
            0 => 1,
            left => left.min(buf.len()),
        };
        match reader.read(&mut buf[..want]) {
            Ok(0) | Err(_) => return,
            Ok(n) => out += n,
        }
        if reader.at_chunk_boundary() {
            let again = reader.snapshot().expect("a snapshot at a chunk boundary");
            assert!(Lzma2Reader::restore(&[][..], DICT, &again).is_ok());
        }
    }
});
