#![no_main]

use std::io::{Cursor, Read, Seek, SeekFrom};

use libfuzzer_sys::fuzz_target;

/// No format detection uses the UDIF reader yet, so it is compiled here by
/// path, as crates/core/tests/dmg.rs does. See docs/dmg.md.
#[allow(dead_code)]
#[path = "../../crates/core/src/archive/dmg.rs"]
mod dmg;

/// Disks that declare more are read only at their start and end: a few bytes
/// can declare gigabytes of zeros.
const MAX_DISK: u64 = 16 << 20;

// The trailer, the property list and its chunk tables, then the disk they
// describe, read whole from its start and once more from its middle.
fuzz_target!(|data: &[u8]| {
    if data.len() > hatchzip_fuzz::MAX_INPUT {
        return;
    }
    let Ok(mut disk) = dmg::Disk::open(Cursor::new(data)) else {
        return;
    };
    let len = disk.len();
    let sectors: u64 = disk.chunks().iter().map(|c| c.sector_count).sum();
    assert_eq!(sectors * 512, len, "the chunks do not cover the disk");
    let read = |disk: &mut dmg::Disk<_>, from: u64| {
        disk.seek(SeekFrom::Start(from)).expect("seeking the disk");
        let mut out = Vec::new();
        let done = disk.by_ref().take(MAX_DISK).read_to_end(&mut out);
        done.ok().map(|_| out)
    };
    let whole = read(&mut disk, 0);
    let half = read(&mut disk, len / 2);
    if len > MAX_DISK {
        let _ = read(&mut disk, len - 1);
    } else if let Some(whole) = whole {
        assert_eq!(whole.len() as u64, len, "the disk ends early");
        let half = half.expect("a disk that reads whole reads from its middle");
        assert_eq!(
            whole[(len / 2) as usize..],
            half,
            "a seek reads other bytes"
        );
    }
});
