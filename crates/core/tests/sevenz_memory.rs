//! How much memory decoding a large LZMA2 7z block takes. Its own test
//! binary, since it counts every allocation the process makes.

use std::alloc::{GlobalAlloc, Layout, System};
use std::fs;
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use hatchzip_core::archive::storage::Storage;
use hatchzip_core::archive::{self, Item, Sink};

struct Counting;

static NOW: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            let now = NOW.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        p
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        unsafe { System.dealloc(p, layout) };
        NOW.fetch_sub(layout.size(), Ordering::Relaxed);
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// Reads every file to its end, a megabyte at a time, and keeps nothing.
struct Discard(u64);

impl Sink for Discard {
    fn item(&mut self, _item: &Item, data: &mut dyn Read) -> anyhow::Result<()> {
        let mut buf = vec![0; 1 << 20];
        loop {
            match data.read(&mut buf)? {
                0 => return Ok(()),
                n => self.0 += n as u64,
            }
        }
    }
}

/// 256 MiB of zeros in one LZMA2 block, written by 7-Zip on one thread (no
/// restart point) and on four (a dictionary reset every 4 MiB), each
/// decoded by a worker given four threads: more memory than
/// `platform::DECODE_AHEAD_BYTES` allows, so the block is decoded on one
/// thread and takes little more than its 1 MiB dictionary. Decoded on
/// four, lzma-rust2 held most of the block's output at once.
#[test]
fn a_large_lzma2_block_is_decoded_in_bounded_memory() {
    for (name, bytes) in [
        (
            "zeros-one-piece",
            &include_bytes!("../src/archive/fixtures/7z/zeros-one-piece.7z")[..],
        ),
        (
            "zeros-blocks",
            &include_bytes!("../src/archive/fixtures/7z/zeros-blocks.7z")[..],
        ),
    ] {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("a.7z");
        fs::write(&path, bytes).unwrap();
        let storage = Arc::new(Storage::open(&path, false).unwrap());
        let opened = archive::open(&storage, None, None, None).unwrap();
        let mut worker = opened.format.worker(4).unwrap();
        let mut sink = Discard(0);
        let before = NOW.load(Ordering::Relaxed);
        PEAK.store(before, Ordering::Relaxed);
        for unit in opened.units.iter().rev() {
            worker.extract(unit, &mut sink).unwrap();
        }
        let peak = PEAK.load(Ordering::Relaxed) - before;
        assert_eq!(sink.0, 256 << 20, "{name}");
        assert!(peak < 32 << 20, "{name}: {peak} bytes at once");
    }
}
