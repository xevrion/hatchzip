//! A compressed file that is not a tar and was cut short: the advice for
//! getting its data back writes the tool's output to a file, since a pipe
//! into `tar -x` fails on anything but a tar.

mod common;

use std::fs;
use std::io::Write;

use common::*;
use tempfile::TempDir;

/// Not a tar, and large enough that the cut is well past the first bytes.
fn data() -> Vec<u8> {
    noise(600_000, 7)
        .iter()
        .map(|b| b"0123456789abcdef"[usize::from(b & 15)])
        .collect()
}

fn gz(data: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(6));
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

fn bz2(data: &[u8]) -> Vec<u8> {
    let mut e = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::best());
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

fn xz(data: &[u8]) -> Vec<u8> {
    use lzma_rust2::{XzOptions, XzWriter};

    let mut w = XzWriter::new(Vec::new(), XzOptions::with_preset(6)).unwrap();
    w.write_all(data).unwrap();
    w.finish().unwrap()
}

fn zst(data: &[u8]) -> Vec<u8> {
    let mut e = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
    e.set_parameter(zstd::zstd_safe::CParameter::ChecksumFlag(true))
        .unwrap();
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

type Compress = fn(&[u8]) -> Vec<u8>;

#[test]
fn a_cut_off_single_file_is_recovered_to_a_file_not_through_tar() {
    let data = data();
    let cases: [(&str, &str, Compress); 4] = [
        ("gz", "gzip", gz),
        ("bz2", "bzip2", bz2),
        ("xz", "xz", xz),
        ("zst", "zstd", zst),
    ];
    for (ext, tool, compress) in cases {
        let tmp = TempDir::new().unwrap();
        let whole = compress(&data);
        let cut = whole[..whole.len() / 2].to_vec();
        let archive = tmp.path().join(format!("data.txt.{ext}"));
        fs::write(&archive, &cut).unwrap();
        for command in ["check", "test", "extract"] {
            let out = hatchzip(&[command, archive.to_str().unwrap()], &[]);
            let err = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(4), "{ext} {command}: {err}");
            assert!(
                err.contains(&format!("`{tool} -dc ARCHIVE > NAME` recovers the data")),
                "{ext} {command}: {err}"
            );
            assert!(!err.contains("tar -x"), "{ext} {command}: {err}");
            assert_eq!(fs::read(&archive).unwrap(), cut, "{ext} {command}");
        }
    }
}
