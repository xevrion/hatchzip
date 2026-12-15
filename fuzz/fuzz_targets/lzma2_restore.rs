#![no_main]

use std::io::Read;

use libfuzzer_sys::fuzz_target;
use lzma_rust2::Lzma2Reader;

/// The dictionary size the seeds were taken with; a snapshot for another
/// size is refused before anything else is read.
const DICT: u32 = 4096;

/// How much a restored reader and the one it came from are compared over.
const COMPARE: usize = 256 * 1024;

// An LZMA2 decoder restored from a snapshot (the patched lzma-rust2 in
// vendor/lzma-rust2): the input is a 4-byte little-endian snapshot length,
// the snapshot, then the stream from that point. Restoring may refuse and
// decoding may fail; neither may panic. At the first chunk boundary the
// reader reaches, a reader restored from a fresh snapshot must decode what
// follows exactly as the reader that went on, and fail where it fails.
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
            let left: &[u8] = reader.inner();
            let mut restored = Lzma2Reader::restore(left, DICT, &again)
                .expect("a snapshot just taken restores");
            assert_eq!(decode(&mut restored), decode(&mut reader));
            return;
        }
    }
});

/// Up to [`COMPARE`] bytes, and whether decoding failed before that.
fn decode(reader: &mut Lzma2Reader<&[u8]>) -> (Vec<u8>, bool) {
    let mut out = vec![0u8; COMPARE];
    let mut n = 0;
    while n < COMPARE {
        match reader.read(&mut out[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(_) => {
                out.truncate(n);
                return (out, true);
            }
        }
    }
    out.truncate(n);
    (out, false)
}
