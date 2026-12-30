//! Archives put together by hand, with layouts no ordinary tool writes,
//! aimed at what in-place extraction relies on. Each one is either extracted
//! whole or refused before anything is touched.

mod common;

use std::fs;
use std::path::Path;

use common::*;
use tempfile::TempDir;

/// 7z's variable-length numbers, for the values these tests need.
fn number(out: &mut Vec<u8>, n: u64) {
    if n < 0x80 {
        out.push(n as u8);
    } else if n < 0x4000 {
        out.extend([0x80 | (n >> 8) as u8, n as u8]);
    } else {
        out.push(0xFF);
        out.extend(n.to_le_bytes());
    }
}

/// A 7z header for blocks of one packed stream each, with a Copy coder.
/// `packs` are the packed stream sizes, which may list more streams than
/// there are blocks; `blocks` the files of each block with their sizes;
/// `dirs` folders, which have no data.
fn header(packs: &[u64], blocks: &[&[(&str, u64)]], dirs: &[&str]) -> Vec<u8> {
    header_with_methods(packs, blocks, dirs, &vec![COPY; blocks.len()])
}

const COPY: &[u8] = &[0x00];

/// The same, with the method ID of each block's single coder, so a test can
/// name a coder the decoders don't have.
fn header_with_methods(
    packs: &[u64],
    blocks: &[&[(&str, u64)]],
    dirs: &[&str],
    methods: &[&[u8]],
) -> Vec<u8> {
    let streams: Vec<Vec<u64>> = blocks
        .iter()
        .map(|b| b.iter().map(|f| f.1).collect())
        .collect();
    let sizes: Vec<u64> = streams.iter().map(|s| s.iter().sum()).collect();
    let files: Vec<&str> = blocks.iter().flat_map(|b| b.iter().map(|f| f.0)).collect();
    header_of(packs, methods, &sizes, &streams, &files, dirs, &[])
}

/// The same with every part given on its own, so they need not agree: what
/// each block unpacks to, the streams it says that is, and the names of the
/// files with a stream, of folders and of files without one.
fn header_of(
    packs: &[u64],
    methods: &[&[u8]],
    sizes: &[u64],
    streams: &[Vec<u64>],
    files: &[&str],
    dirs: &[&str],
    empty: &[&str],
) -> Vec<u8> {
    assert_eq!(methods.len(), sizes.len());
    assert_eq!(streams.len(), sizes.len());
    // Header, main streams info, pack info at position 0.
    let mut h = vec![0x01, 0x04, 0x06, 0x00];
    number(&mut h, packs.len() as u64);
    h.push(0x09);
    for &p in packs {
        number(&mut h, p);
    }
    h.push(0x00);

    // Unpack info: one coder per block, then each block's size.
    h.extend([0x07, 0x0B]);
    number(&mut h, sizes.len() as u64);
    h.push(0x00);
    for method in methods {
        h.push(0x01);
        h.push(method.len() as u8);
        h.extend(*method);
    }
    h.push(0x0C);
    for &size in sizes {
        number(&mut h, size);
    }
    h.push(0x00);

    // Sub-streams: how many files each block holds, and the size of all
    // but its last one.
    h.extend([0x08, 0x0D]);
    for block in streams {
        number(&mut h, block.len() as u64);
    }
    h.push(0x09);
    for block in streams {
        for &size in block.iter().take(block.len().saturating_sub(1)) {
            number(&mut h, size);
        }
    }
    h.extend([0x00, 0x00]);

    // Files: those of the blocks in order, then the folders, then the files
    // without data.
    let names = [files, dirs, empty].concat();
    h.push(0x05);
    number(&mut h, names.len() as u64);
    let mut property = |id: u8, count: usize, set: std::ops::Range<usize>| {
        if set.is_empty() {
            return;
        }
        let mut bits = vec![0u8; count.div_ceil(8)];
        for i in set {
            bits[i / 8] |= 0x80 >> (i % 8);
        }
        h.push(id);
        number(&mut h, bits.len() as u64);
        h.extend(bits);
    };
    // Which have no stream, and which of those are files.
    property(0x0E, names.len(), files.len()..names.len());
    let without = dirs.len() + empty.len();
    property(0x0F, without, dirs.len()..without);
    let mut utf16 = vec![0x00];
    for n in &names {
        for c in n.encode_utf16().chain([0]) {
            utf16.extend(c.to_le_bytes());
        }
    }
    h.push(0x11);
    number(&mut h, utf16.len() as u64);
    h.extend(utf16);
    h.extend([0x00, 0x00]);
    h
}

/// A whole 7z: the start header, then `body`, whose header is the `len`
/// bytes found `at` bytes in.
fn sevenz(body: &[u8], at: usize, len: usize) -> Vec<u8> {
    let mut start = Vec::with_capacity(20);
    start.extend((at as u64).to_le_bytes());
    start.extend((len as u64).to_le_bytes());
    start.extend(crc32fast::hash(&body[at..at + len]).to_le_bytes());
    let mut out = b"7z\xBC\xAF\x27\x1C\x00\x04".to_vec();
    out.extend(crc32fast::hash(&start).to_le_bytes());
    out.extend(start);
    out.extend(body);
    out
}

/// The packed streams in order, with the header right after them, as 7-Zip
/// lays an archive out.
fn sevenz_with_header_last(packs: &[&[u8]], header: &[u8]) -> Vec<u8> {
    let mut body = packs.concat();
    let at = body.len();
    body.extend(header);
    sevenz(&body, at, header.len())
}

fn refused(archive: &Path, out: &Path, says: &str) {
    refused_env(archive, out, says, &[]);
}

fn refused_env(
    archive: &Path,
    out: &Path,
    says: &str,
    env: &[(&str, &str)],
) -> std::process::Output {
    let before = fs::read(archive).unwrap();
    let run = extract(archive, out, env);
    assert!(!run.status.success(), "the archive should be refused");
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains(says), "{stderr}");
    assert_eq!(fs::read(archive).unwrap(), before);
    assert_no_side_files(archive);
    run
}

/// A 7z block can say it holds no files. What it unpacks to is then no
/// file's. One that says it holds more than are listed is not opened.
#[test]
fn cleanup_does_not_vouch_for_a_7z_block_that_is_not_all_files() {
    let hidden = noise(3_000, 5);
    let text = &b"text"[..];
    let look = |packs: &[&[u8]], streams: &[Vec<u64>], files: &[&str], dirs, empty: &[&str]| {
        let sizes: Vec<u64> = packs.iter().map(|p| p.len() as u64).collect();
        let methods = vec![COPY; packs.len()];
        let h = header_of(&sizes, &methods, &sizes, streams, files, dirs, empty);
        let tmp = TempDir::new().unwrap();
        let archive = tmp.path().join("a.7z");
        fs::write(&archive, sevenz_with_header_last(packs, &h)).unwrap();
        set_mtime(&archive, 1_700_000_000);
        fs::write(tmp.path().join("a.txt"), text).unwrap();
        fs::write(tmp.path().join("empty"), b"").unwrap();
        fs::create_dir(tmp.path().join("folder")).unwrap();
        cleanup_verdict(tmp.path())
    };
    let (file, none) = (vec![4], vec![]);
    let cases = [
        (
            "every block a file's",
            look(
                &[text],
                std::slice::from_ref(&file),
                &["a.txt"],
                &["folder"],
                &["empty"],
            ),
            "identical",
        ),
        (
            "a block of no files after the file's",
            look(
                &[text, &hidden],
                &[file.clone(), none.clone()],
                &["a.txt"],
                &[],
                &[],
            ),
            "unlisted",
        ),
        (
            "a block of no files before the file's",
            look(
                &[&hidden, text],
                &[none.clone(), file],
                &["a.txt"],
                &[],
                &[],
            ),
            "unlisted",
        ),
        (
            "a block of no files beside an empty file",
            look(
                &[&hidden],
                std::slice::from_ref(&none),
                &[],
                &[],
                &["empty"],
            ),
            "unlisted",
        ),
        (
            "a block of no files beside a folder",
            look(&[&hidden], &[none], &[], &["folder"], &[]),
            "unlisted",
        ),
        (
            "a block of two files, one of them listed",
            look(
                &[&[text, &hidden].concat()],
                &[vec![4, 3_000]],
                &["a.txt"],
                &["folder"],
                &[],
            ),
            "unreadable",
        ),
    ];
    assert_verdicts(&cases.map(|(what, said, right)| (what.to_string(), said, right)));
}

/// A block with no packed bytes starts where the next block does. Committed
/// on its own, it would truncate that block's data before it was extracted;
/// its empty file is made with the folders instead.
#[test]
fn a_7z_block_without_packed_bytes_does_not_cut_off_the_next() {
    let tmp = TempDir::new().unwrap();
    let data = noise(3000, 1);
    let last = noise(500, 2);
    let h = header(
        &[0, 3000, 500],
        &[
            &[("empty.txt", 0)],
            &[("data.bin", 3000)],
            &[("last.bin", 500)],
        ],
        &[EMPTY_DIR],
    );
    let archive = tmp.path().join("shared.7z");
    fs::write(&archive, sevenz_with_header_last(&[&data, &last], &h)).unwrap();
    let out = tmp.path().join("out");

    assert_ok(&extract(&archive, &out, &[("HATCHZIP_BATCH_ENTRIES", "1")]));
    let mut files = Files::new();
    files.insert("empty.txt".into(), Vec::new());
    files.insert("data.bin".into(), data);
    files.insert("last.bin".into(), last);
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// The same block claiming data it has no bytes for is damage.
#[test]
fn a_7z_block_without_packed_bytes_but_with_data_is_refused() {
    let tmp = TempDir::new().unwrap();
    let data = noise(3000, 1);
    let h = header(
        &[0, 3000],
        &[&[("ghost.bin", 10)], &[("data.bin", 3000)]],
        &[],
    );
    let archive = tmp.path().join("ghost.7z");
    fs::write(&archive, sevenz_with_header_last(&[&data], &h)).unwrap();
    refused(
        &archive,
        &tmp.path().join("out"),
        "header is inconsistent, so the archive is damaged. Copy or download it again; 7-Zip",
    );
}

/// A last packed stream no block uses would be truncated with the block
/// before it, and could hold the header.
#[test]
fn a_7z_with_packed_data_no_block_uses_is_refused() {
    let tmp = TempDir::new().unwrap();
    let (a, b) = (noise(1000, 1), noise(1000, 2));
    let h = header(
        &[1000, 1000, 300],
        &[&[("a.bin", 1000)], &[("b.bin", 1000)]],
        &[],
    );
    let archive = tmp.path().join("unused.7z");
    fs::write(&archive, sevenz_with_header_last(&[&a, &b, &[0; 300]], &h)).unwrap();
    refused(&archive, &tmp.path().join("out"), "no block uses");
}

/// The header doubles as the data of the last block. Committing that block
/// would truncate the header, which every resume and restore reads again.
#[test]
fn a_7z_whose_header_is_inside_a_block_is_refused() {
    let tmp = TempDir::new().unwrap();
    let victim = noise(1000, 1);
    let h = header(
        &[1000, 400],
        &[&[("victim.bin", 1000)], &[("carrier.bin", 400)]],
        &[],
    );
    let mut carrier = h.clone();
    carrier.resize(400, 0);
    let archive = tmp.path().join("inside.7z");
    let body = [victim, carrier].concat();
    fs::write(&archive, sevenz(&body, 1000, h.len())).unwrap();
    refused(
        &archive,
        &tmp.path().join("out"),
        "lies among its packed data",
    );
}

/// The same with an encoded header, whose packed data is the inside of a
/// block while the encoded header itself sits at the end.
#[test]
fn a_7z_whose_encoded_header_data_is_inside_a_block_is_refused() {
    let tmp = TempDir::new().unwrap();
    let victim = noise(1000, 1);
    let h = header(
        &[1000, 400],
        &[&[("victim.bin", 1000)], &[("carrier.bin", 400)]],
        &[],
    );
    let mut carrier = h.clone();
    carrier.resize(400, 0);
    // Encoded header, pack info: the raw header, stored where the carrier's
    // data begins. Unpack info: one Copy coder of the same size.
    let mut encoded = vec![0x17, 0x06];
    number(&mut encoded, 1000);
    encoded.extend([0x01, 0x09]);
    number(&mut encoded, h.len() as u64);
    encoded.extend([0x00, 0x07, 0x0B, 0x01, 0x00, 0x01, 0x01, 0x00, 0x0C]);
    number(&mut encoded, h.len() as u64);
    encoded.extend([0x00, 0x00]);
    let archive = tmp.path().join("encoded.7z");
    let body = [victim, carrier, encoded.clone()].concat();
    fs::write(&archive, sevenz(&body, 1400, encoded.len())).unwrap();
    refused(
        &archive,
        &tmp.path().join("out"),
        "lies among its packed data",
    );
}

/// Two files of 2^63 bytes each add up to zero in 64 bits, so the space
/// check would count nothing for them.
#[test]
fn a_7z_whose_sizes_overflow_is_refused() {
    let tmp = TempDir::new().unwrap();
    let half = 1u64 << 63;
    let h = header(&[16, 16], &[&[("a.bin", half)], &[("b.bin", half)]], &[]);
    let archive = tmp.path().join("huge.7z");
    fs::write(&archive, sevenz_with_header_last(&[&[1; 16], &[2; 16]], &h)).unwrap();
    refused(
        &archive,
        &tmp.path().join("out"),
        "more than any disk can hold",
    );
    let check = hatchzip(&["check", archive.to_str().unwrap()], &[]);
    assert_eq!(check.status.code(), Some(4), "reported as damaged");
}

/// The last block's coder takes no input, so it has no packed stream, and
/// its start would be looked up one past the last stream. sevenz-rust2
/// 0.24.1 allows that for a block holding no files and HatchZip's own checks
/// refuse it; 0.24.2 refuses it while reading the header, which HatchZip
/// reports the same way.
#[test]
fn a_7z_block_without_packed_streams_is_refused() {
    let tmp = TempDir::new().unwrap();
    let mut h = header(&[16], &[&[("a.bin", 16)], &[]], &[]);
    // The second block's one coder becomes Copy with zero inputs and one
    // output: after its coder count, flags with the complex bit, the method
    // id, then the stream counts.
    let at = h.windows(2).position(|w| w == [0x07, 0x0B]).unwrap() + 8;
    h.splice(at..at + 2, [0x11, 0x00, 0x00, 0x01]);
    let archive = tmp.path().join("noinput.7z");
    fs::write(&archive, sevenz_with_header_last(&[&[1; 16]], &h)).unwrap();
    refused(
        &archive,
        &tmp.path().join("out"),
        "header is inconsistent, so the archive is damaged. Copy or download it again; 7-Zip",
    );
}

/// A coder this build has no decoder for is found while decoding, which is
/// too late: the block behind it was already extracted, committed, and its
/// bytes freed. Refused up front, the archive stays whole.
#[test]
fn a_7z_with_an_unsupported_method_is_refused_before_it_is_touched() {
    const LZS: &[u8] = &[0x04, 0xF7, 0x11, 0x05];
    let tmp = TempDir::new().unwrap();
    let (first, second) = (noise(16, 1), noise(16, 2));
    let h = header_with_methods(
        &[16, 16],
        &[&[("alpha.bin", 16)], &[("beta.bin", 16)]],
        &[],
        &[LZS, COPY],
    );
    let archive = tmp.path().join("lzs.7z");
    fs::write(&archive, sevenz_with_header_last(&[&first, &second], &h)).unwrap();

    // One unit per batch, so the Copy block would be committed on its own
    // before the LZS one is reached.
    let run = refused_env(
        &archive,
        &tmp.path().join("out"),
        "uses the LZS compression method",
        &[("HATCHZIP_BATCH_ENTRIES", "1")],
    );
    assert_eq!(run.status.code(), Some(1), "unsupported, not damaged");
}

/// A tar entry whose data runs past the end of the file, the last thing in
/// the archive, as a cut-off download leaves it.
fn tar_cut_off(kind: tar::EntryType) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_size(4);
    h.set_mode(0o644);
    b.append_data(&mut h, "first.txt", &b"data"[..]).unwrap();
    let mut bytes = b.into_inner().unwrap();
    bytes.truncate(1024);
    let mut last = tar::Header::new_gnu();
    last.set_entry_type(kind);
    last.set_path("last").unwrap();
    last.set_mode(0o755);
    last.set_size(1_000_000);
    last.set_cksum();
    bytes.extend(last.as_bytes());
    bytes
}

/// Its end lies past the end of the file, and nothing past the end can be
/// truncated or saved.
#[test]
fn a_tar_entry_past_the_end_of_the_file_is_refused() {
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("cut.tar");
    fs::write(&archive, tar_cut_off(tar::EntryType::Regular)).unwrap();
    refused(
        &archive,
        &tmp.path().join("out"),
        "past the end of the file",
    );
}

/// A folder has no data, whatever its size says, so nothing of it is past
/// the end. It was dropped there once and never made.
#[test]
fn a_tar_folder_with_a_size_at_the_end_of_the_file_is_made() {
    let tmp = TempDir::new().unwrap();
    let archive = tmp.path().join("cut.tar");
    fs::write(&archive, tar_cut_off(tar::EntryType::Directory)).unwrap();
    let out = tmp.path().join("out");
    assert_ok(&extract(&archive, &out, &[]));
    assert_eq!(fs::read(out.join("first.txt")).unwrap(), b"data");
    assert!(out.join("last").is_dir());
    assert_consumed(&archive);
}

/// Everything after the last entry is read into memory and kept there for
/// the whole run, so there is a limit to it, lowered here to 4 KB.
#[test]
fn too_much_after_the_last_entry_is_refused() {
    let tmp = TempDir::new().unwrap();
    let mut b = tar::Builder::new(Vec::new());
    let mut h = tar::Header::new_gnu();
    h.set_size(4);
    h.set_mode(0o644);
    b.append_data(&mut h, "first.txt", &b"data"[..]).unwrap();
    let tar = b.into_inner().unwrap();
    let limit = [("HATCHZIP_MAX_TAIL", "4096")];

    let fits = tmp.path().join("fits.tar");
    fs::write(&fits, &tar).unwrap();
    assert_ok(&hatchzip(&["check", fits.to_str().unwrap()], &limit));

    let archive = tmp.path().join("junk.tar");
    fs::write(&archive, [tar, noise(5000, 1)].concat()).unwrap();
    let before = fs::read(&archive).unwrap();
    let run = extract(&archive, &tmp.path().join("out"), &limit);
    assert!(!run.status.success());
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(stderr.contains("after its last entry"), "{stderr}");
    assert_eq!(fs::read(&archive).unwrap(), before);
    assert_no_side_files(&archive);
}

/// An archive named so that only dots are left once the format is taken
/// off gets a folder of its own, not the folder above (`...zip`) or its own
/// folder (`..zip`).
#[test]
fn a_name_of_dots_never_extracts_outside_its_own_folder() {
    for name in ["...zip", "..zip"] {
        let tmp = TempDir::new().unwrap();
        let downloads = tmp.path().join("downloads");
        fs::create_dir(&downloads).unwrap();
        let files = Files::from([("escaped.txt".to_string(), b"x".to_vec())]);
        let archive = zip_of(&downloads, name, &files);
        let a = archive.to_str().unwrap();
        assert_ok(&hatchzip(&["extract", a, "--keep-free", "0", "--yes"], &[]));
        assert_eq!(
            fs::read(downloads.join(format!("{name}-extracted/escaped.txt"))).unwrap(),
            b"x",
            "{name}"
        );
        assert!(!tmp.path().join("escaped.txt").exists(), "{name}");
        assert!(!downloads.join("escaped.txt").exists(), "{name}");
    }
}

/// Entries can't land on the archive's own files, which the output folder
/// holds when it is the archive's folder: a volume would be lost before it
/// was read, and a progress file would be trusted by the next resume.
#[test]
fn entries_on_the_archives_own_files_are_refused() {
    for (entry, says) in [
        ("a.zip.hatchzip", "the progress files of an extraction"),
        ("A.ZIP.HATCHZIP-TAIL", "the progress files of an extraction"),
        ("a.zip", "one of the archive's own files"),
    ] {
        let tmp = TempDir::new().unwrap();
        let files = Files::from([(entry.to_string(), b"planted".to_vec())]);
        let archive = zip_of(tmp.path(), "a.zip", &files);
        refused(&archive, tmp.path(), says);
    }
}

/// Progress files are trusted for the archive they are named after, so an
/// archive may not bring any, wherever they would land and whatever the
/// case, and nothing is written.
#[test]
fn entries_named_like_progress_files_are_refused() {
    for entry in [
        "x.zip.hatchzip",
        "sub/x.zip.HatchZip-Tail",
        "x.7z.001.hatchzip-folders",
        "x.hatchzip/readme.txt",
        "X.Zip.HatchZip-Pack",
    ] {
        let tmp = TempDir::new().unwrap();
        let mut files = Files::from([("readme.txt".to_string(), b"hello".to_vec())]);
        files.insert(entry.to_string(), b"{}".to_vec());
        let archive = zip_of(tmp.path(), "bundle.zip", &files);
        let out = tmp.path().join("out");
        let run = refused_env(&archive, &out, "the progress files of an extraction", &[]);
        assert!(
            String::from_utf8_lossy(&run.stderr).contains("Nothing was modified"),
            "{entry}"
        );
        assert!(!out.exists(), "{entry}: nothing should be written");
    }
}

/// An end record that names no entries and points its empty central
/// directory at itself, the way a ZIP comment can hold one.
fn empty_end_record(at: usize) -> Vec<u8> {
    let mut r = 0x0605_4b50u32.to_le_bytes().to_vec();
    r.extend_from_slice(&[0; 8]); // disks and counts
    r.extend_from_slice(&0u32.to_le_bytes()); // central directory size
    r.extend_from_slice(&(at as u32).to_le_bytes());
    r.extend_from_slice(&0u16.to_le_bytes()); // comment length
    r
}

/// `zip` with `comment` as the comment of its end record.
fn with_comment(zip: &Path, comment: &[u8]) {
    let mut b = fs::read(zip).unwrap();
    let real = b.len() - 22;
    assert_eq!(b[real..real + 4], 0x0605_4b50u32.to_le_bytes());
    b[real + 20..real + 22].copy_from_slice(&(comment.len() as u16).to_le_bytes());
    b.extend_from_slice(comment);
    fs::write(zip, b).unwrap();
}

/// A plain ZIP whose comment holds an empty end record reads as an empty
/// archive, as it does to other tools. Extracting it in place would delete
/// every entry with nothing extracted, so that is refused; keeping the
/// archive still reads it as it reads.
#[test]
fn an_empty_end_record_in_the_comment_does_not_delete_the_zip() {
    let tmp = TempDir::new().unwrap();
    let archive = zip_of(tmp.path(), "game.zip", &sample_files());
    let len = fs::metadata(&archive).unwrap().len() as usize;
    with_comment(&archive, &empty_end_record(len));

    let out = tmp.path().join("out");
    refused(&archive, &out, "Nothing was modified");
    assert!(!out.exists(), "nothing should be written");

    let before = fs::read(&archive).unwrap();
    let (a, o) = (archive.to_str().unwrap(), out.to_str().unwrap());
    let kept = hatchzip(
        &["extract", a, "-o", o, "--keep-free", "0", "--keep-archive"],
        &[],
    );
    assert_ok(&kept);
    assert_eq!(fs::read(&archive).unwrap(), before);
}

/// An empty ZIP holds nothing to lose, with or without a comment, and a
/// real ZIP whose comment holds the end record signature in passing is
/// read by its own record: both extract in place as before.
#[test]
fn empty_zips_and_stray_signatures_still_extract() {
    let tmp = TempDir::new().unwrap();
    for (name, comment) in [
        ("bare.zip", &b""[..]),
        ("commented.zip", &b"nothing in here"[..]),
    ] {
        let archive = tmp.path().join(name);
        let mut b = empty_end_record(0);
        b[20..22].copy_from_slice(&(comment.len() as u16).to_le_bytes());
        b.extend_from_slice(comment);
        fs::write(&archive, b).unwrap();
        assert_ok(&extract(
            &archive,
            &tmp.path().join(format!("{name}.out")),
            &[],
        ));
        assert!(!archive.exists(), "{name} should be removed");
    }

    let files = sample_files();
    let archive = zip_of(tmp.path(), "game.zip", &files);
    let mut stray = b"see PK".to_vec();
    stray.extend_from_slice(&[5, 6]);
    stray.extend_from_slice(b" and nothing after it");
    with_comment(&archive, &stray);
    let out = tmp.path().join("out");
    assert_ok(&extract(&archive, &out, &[]));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}
