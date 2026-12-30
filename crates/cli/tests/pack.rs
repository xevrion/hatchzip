//! `hatchzip pack`: a folder or file that extracts back in place byte for byte,
//! and refusals that write nothing.

mod common;

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::time::{Duration, SystemTime};

use tempfile::TempDir;

use common::{Node, assert_ok, extract, hatchzip, manifest, sample, set_mtime};

/// These runs keep the source, and say so every time.
fn pack(args: &[&str], env: &[(&str, &str)]) -> std::process::Output {
    let mut all = vec!["pack", "--keep-source"];
    all.extend_from_slice(args);
    hatchzip(&all, env)
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

/// Pack, extract in place, compare. The archive is gone afterwards and the
/// source untouched; its bytes are returned for a closer look.
fn round_trip(extra: &[&str], env: &[(&str, &str)]) -> Vec<u8> {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    let before = manifest(&src);
    let archive = tmp.path().join("site.zip");
    let mut args = vec![s(&src), "-o", s(&archive)];
    args.extend_from_slice(extra);
    assert_ok(&pack(&args, env));
    assert_eq!(manifest(&src), before, "the source changed");

    // Every entry decodes through a reader that is not HatchZip's writer.
    let bytes = fs::read(&archive).unwrap();
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).unwrap();
    for i in 0..zip.len() {
        let mut data = Vec::new();
        zip.by_index(i).unwrap().read_to_end(&mut data).unwrap();
    }

    let back = tmp.path().join("back");
    assert_ok(&extract(&archive, &back, &[]));
    assert!(!archive.exists(), "extraction in place removes the archive");
    assert_eq!(manifest(&back), before, "the round trip changed the tree");
    bytes
}

#[test]
fn deflate_round_trip_is_byte_identical() {
    round_trip(&[], &[]);
}

#[test]
fn keep_source_reports_skipped_files_after_pack() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("site");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("changed"), b"original").unwrap();
    fs::write(src.join("sibling"), b"unchanged").unwrap();
    let archive = tmp.path().join("site.zip");
    let out = pack(
        &[s(&src), "-o", s(&archive), "--store"],
        &[("HATCHZIP_PACK_TOUCH", "listed:grow:changed")],
    );
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("Packed 1 file"),
        "{out:?}"
    );
    let warning = String::from_utf8_lossy(&out.stderr);
    assert!(
        warning.contains("1 file was not packed and is still in the folder"),
        "{out:?}"
    );
    assert!(
        warning.contains("changed: it changed since the folder was listed"),
        "{out:?}"
    );
    assert_eq!(
        fs::read(src.join("changed")).unwrap(),
        b"originalgrown while packing"
    );
    assert_eq!(fs::read(src.join("sibling")).unwrap(), b"unchanged");
    let back = tmp.path().join("back");
    assert_ok(&extract(&archive, &back, &[]));
    assert_eq!(fs::read(back.join("sibling")).unwrap(), b"unchanged");
    assert!(!back.join("changed").exists());
}

#[test]
fn stored_round_trip_is_byte_identical() {
    let bytes = round_trip(&["--store"], &[]);
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    for i in 0..zip.len() {
        assert_eq!(
            zip.by_index_raw(i).unwrap().compression(),
            zip::CompressionMethod::Stored
        );
    }
}

#[test]
fn level_nine_round_trip_is_byte_identical() {
    round_trip(&["--level", "9"], &[]);
}

#[test]
fn invalid_thread_counts_are_refused_before_packing() {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    let before = manifest(&src);
    for n in ["0", "17"] {
        let out = hatchzip(
            &["pack", s(&src), "--remove-sources", "--yes", "--threads", n],
            &[],
        );
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert_eq!(manifest(&src), before);
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }
}

/// The same folder gives the same bytes however many threads compress it,
/// a file in many pieces included, and that archive extracts in place.
#[test]
fn the_number_of_cores_does_not_change_the_archive() {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    // Longer than one piece of a ZIP entry, and it compresses.
    let log: Vec<u8> = (0..150_000u32)
        .flat_map(|i| format!("{i} {:x}\n", i.wrapping_mul(0x9E37_79B1)).into_bytes())
        .collect();
    assert!(log.len() > 2 << 20);
    fs::write(src.join("deep/large.log"), &log).unwrap();
    let zip_tree = manifest(&src);
    let seven_src = tmp.path().join("seven");
    fs::create_dir(&seven_src).unwrap();
    for i in 0..12usize {
        fs::write(
            seven_src.join(format!("{i:02}")),
            &log[i * 1000..i * 20_000 + 5000],
        )
        .unwrap();
    }
    let seven_tree = manifest(&seven_src);
    for (src, tree, format) in [(&src, zip_tree, "zip"), (&seven_src, seven_tree, "7z")] {
        let mut first: Option<Vec<u8>> = None;
        for cores in ["1", "2", "7"] {
            let archive = tmp.path().join(format!("{cores}.{format}"));
            assert_ok(&pack(
                &[
                    s(src),
                    "--format",
                    format,
                    "-o",
                    s(&archive),
                    "--threads",
                    cores,
                ],
                &[("HATCHZIP_CORES", "7")],
            ));
            let bytes = fs::read(&archive).unwrap();
            let same = *first.get_or_insert_with(|| bytes.clone()) == bytes;
            assert!(same, "{format} differs on {cores} cores");
            let back = tmp.path().join(format!("back-{format}-{cores}"));
            assert_ok(&extract(&archive, &back, &[]));
            assert!(!archive.exists());
            assert_eq!(manifest(&back), tree, "{format} on {cores} cores");
        }
    }
}

#[test]
fn zst_frames_are_sized_checked_and_independently_decodable() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("dump.sql");
    let archive = tmp.path().join("dump.sql.zst");
    let mut data = b"dump-row".repeat(4 << 20);
    data.extend_from_slice(b"short final frame");
    fs::write(&src, &data).unwrap();
    assert_ok(&pack(&[s(&src), "--format", "zst"], &[]));
    assert!(fs::read(&src).unwrap() == data, "the source changed");

    let bytes = fs::read(&archive).unwrap();
    let mut rest = bytes.as_slice();
    let mut expected = data.as_slice();
    let mut frames = 0;
    while !rest.is_empty() {
        let n = zstd::zstd_safe::find_frame_compressed_size(rest).unwrap();
        let (frame, next) = rest.split_at(n);
        assert_ne!(frame[4] & 4, 0, "missing content checksum");
        let plain = zstd::stream::decode_all(frame).unwrap();
        assert_eq!(
            zstd::zstd_safe::get_frame_content_size(frame).unwrap(),
            Some(plain.len() as u64)
        );
        expected = expected.strip_prefix(plain.as_slice()).unwrap();
        rest = next;
        frames += 1;
    }
    assert!(frames > 1 && expected.is_empty());
    match std::process::Command::new("zstd")
        .arg("-t")
        .arg(&archive)
        .output()
    {
        Ok(out) => assert_ok(&out),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => eprintln!("SKIPPED zstd -t"),
        Err(e) => panic!("running zstd -t: {e}"),
    }
    let back = tmp.path().join("back");
    assert_ok(&extract(&archive, &back, &[]));
    assert!(fs::read(back.join("dump.sql")).unwrap() == data);
    common::assert_consumed(&archive);
}

#[test]
fn zst_checks_without_writing_and_round_trips_an_empty_file() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("empty");
    fs::write(&src, []).unwrap();
    let archive = tmp.path().join("other.zst");
    let args = [s(&src), "--format", "zst", "-o", s(&archive)];
    let before = listing(tmp.path());
    let mut check = args.to_vec();
    check.push("--check");
    assert_ok(&pack(&check, &[]));
    assert_eq!(listing(tmp.path()), before);
    assert_ok(&pack(&args, &[]));
    assert_refused(tmp.path(), &args, &[], "already exists");
    let back = tmp.path().join("back");
    assert_ok(&extract(&archive, &back, &[]));
    assert_eq!(fs::read(back.join("other")).unwrap(), b"");
    assert_eq!(fs::read(src).unwrap(), b"");
}

#[test]
fn zst_refuses_unsupported_inputs_without_touching_the_source() {
    let tmp = TempDir::new().unwrap();
    let folder = sample(tmp.path());
    let src = folder.join("index.html");
    let other = folder.join("empty.txt");
    let archive = tmp.path().join("two.zst");
    let wrong = tmp.path().join("wrong.zip");
    let before = listing(tmp.path());
    for args in [
        &[s(&src)][..],
        &["--remove-sources", "--yes", s(&src)],
        &["--keep-source", s(&src), "-o", s(&wrong)],
        &["--keep-source", s(&folder)],
        &["--keep-source", s(&src), s(&other), "-o", s(&archive)],
        &["--keep-source", s(&src), "--store"],
        &["--keep-source", s(&src), "--level", "9"],
        &["--keep-source", s(&src), "--encrypt", "--password", "test"],
    ] {
        let mut cmd = vec!["pack", "--format", "zst"];
        cmd.extend_from_slice(args);
        let out = hatchzip(&cmd, &[]);
        assert!(!out.status.success(), "should be refused: {cmd:?}");
        assert_eq!(listing(tmp.path()), before, "a refusal wrote something");
    }
}

#[test]
fn zst_refuses_a_link_to_a_regular_file() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("source");
    let link = tmp.path().join("link");
    fs::write(&src, b"original").unwrap();
    fs::write(tmp.path().join("source.zst"), b"existing").unwrap();
    if common::dangling_link(&src, &link) {
        assert_refused(
            tmp.path(),
            &[s(&link), "--format", "zst"],
            &[],
            "regular file",
        );
    }

    let dir = tmp.path().join("folder");
    fs::create_dir(&dir).unwrap();
    fs::write(tmp.path().join("folder.zst"), b"existing").unwrap();
    assert_refused(
        tmp.path(),
        &[s(&dir), "--format", "zst"],
        &[],
        "regular file",
    );

    let trailing = format!("{}{}", src.display(), std::path::MAIN_SEPARATOR);
    assert_refused(
        tmp.path(),
        &[&trailing, "--format", "zst"],
        &[],
        "regular file",
    );

    let other = tmp.path().join("other");
    fs::write(&other, b"other").unwrap();
    assert_refused(
        tmp.path(),
        &[s(&src), s(&other), "--format", "zst"],
        &[],
        "--format zst takes one file",
    );
}

#[test]
fn seven_z_writes_one_block_per_non_empty_file() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("site.v1");
    fs::create_dir_all(src.join("nested/empty")).unwrap();
    let empty = src.join("empty.txt");
    fs::write(&empty, []).unwrap();
    fs::write(src.join("nested/日本.txt"), b"compress me".repeat(2048)).unwrap();
    fs::write(src.join("noise"), common::noise(170_000, 619)).unwrap();
    let original = fs::metadata(&empty).unwrap().permissions();
    let mut readonly = original.clone();
    readonly.set_readonly(true);
    fs::set_permissions(&empty, readonly).unwrap();
    let before = manifest(&src);
    let archive = tmp.path().join("site.v1.7z");
    let out = pack(&[s(&src), "--format", "7z", "--check"], &[]);
    assert_ok(&out);
    assert!(String::from_utf8_lossy(&out.stdout).contains("LZMA2"));
    assert!(!archive.exists());
    assert_ok(&pack(&[s(&src), "--format", "7z"], &[]));
    assert_eq!(manifest(&src), before);
    let index =
        sevenz_rust2::ArchiveReader::new(fs::File::open(&archive).unwrap(), Default::default())
            .unwrap();
    for entry in &index.archive().files {
        assert_eq!(
            entry.windows_attributes() & 1 != 0,
            entry.name() == "empty.txt",
            "{}",
            entry.name()
        );
    }
    assert!(!index.archive().is_solid);
    let blocks = &index.archive().blocks;
    assert_eq!(
        blocks.len(),
        index
            .archive()
            .files
            .iter()
            .filter(|e| e.size() > 0)
            .count()
    );
    for block in blocks {
        assert_eq!(block.coders.len(), 1);
        assert_eq!(
            block.coders[0].encoder_method_id(),
            sevenz_rust2::EncoderMethod::ID_LZMA2
        );
    }
    drop(index);
    if let Some(seven) = common::seven_zip() {
        assert_ok(
            &std::process::Command::new(seven)
                .arg("t")
                .arg(&archive)
                .output()
                .unwrap(),
        );
    } else {
        eprintln!("SKIPPED 7z t: neither 7zz nor 7z is available");
    }
    let back = tmp.path().join("back");
    assert_ok(&extract(&archive, &back, &[]));
    assert_eq!(manifest(&back), before);
    assert!(!archive.exists());
    fs::set_permissions(&empty, original).unwrap();
}

#[test]
fn seven_z_with_no_entries_round_trips() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("empty");
    fs::create_dir(&src).unwrap();
    assert_ok(&pack(&[s(&src), "--format", "7z"], &[]));
    let archive = tmp.path().join("empty.7z");
    let back = tmp.path().join("back");
    assert_ok(&extract(&archive, &back, &[]));
    assert!(manifest(&back).is_empty());
    assert!(manifest(&src).is_empty());
    common::assert_consumed(&archive);
}

#[test]
fn seven_z_without_data_streams_round_trips() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("empty");
    fs::create_dir_all(src.join("folder")).unwrap();
    fs::write(src.join("zero"), []).unwrap();
    let out = tmp.path().join("out");
    fs::create_dir(&out).unwrap();
    assert_ok(&pack(&[s(&src), "--format", "7z", "-o", s(&out)], &[]));
    let back = tmp.path().join("back");
    assert_ok(&extract(&out.join("empty.7z"), &back, &[]));
    assert_eq!(manifest(&back), manifest(&src));
}

#[test]
fn seven_z_refuses_unsupported_options_before_writing() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("file"), b"keep").unwrap();
    for options in [&["--level", "9"][..], &["--store"]] {
        let mut args = vec![s(&src), "--format", "7z"];
        args.extend_from_slice(options);
        assert_refused(tmp.path(), &args, &[], "require ZIP");
    }
    let before = listing(tmp.path());
    for option in ["--remove-sources", "--finish", "--restore"] {
        let out = hatchzip(&["pack", s(&src), "--format", "7z", option, "--yes"], &[]);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("--keep-source"));
        assert_eq!(listing(tmp.path()), before);
    }
    let wrong = tmp.path().join("wrong.zip");
    assert_refused(
        tmp.path(),
        &[s(&src), "--format", "7z", "-o", s(&wrong)],
        &[],
        "wrong.7z",
    );
    for option in [&["--yes"][..], &["--keep-free", "0"]] {
        let mut args = vec![s(&src), "--format", "7z"];
        args.extend_from_slice(option);
        assert_refused(tmp.path(), &args, &[], "removal options");
    }
}

#[test]
fn seven_z_retries_an_interrupted_pack_and_never_overwrites() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("a"), b"first").unwrap();
    fs::write(src.join("b"), b"second").unwrap();
    let before = manifest(&src);
    let archive = tmp.path().join("output.7z");
    let temp = tmp.path().join("output.7z.hatchzip-pack-part");
    let args = [s(&src), "--format", "7z", "-o", s(&archive)];
    let crash = pack(&args, &[("HATCHZIP_PACK_CRASH_AFTER", "1")]);
    assert!(common::aborted(&crash));
    assert!(!archive.exists());
    assert!(temp.is_file());
    assert_eq!(manifest(&src), before);
    assert_ok(&pack(&args, &[]));
    assert!(!temp.exists());
    assert_refused(tmp.path(), &args, &[], "already exists");
    assert_ok(&extract(&archive, &tmp.path().join("back"), &[]));
    assert_eq!(manifest(&tmp.path().join("back")), before);
    fs::write(temp, b"some other file").unwrap();
    assert_refused(tmp.path(), &args, &[], "already exists");
}

/// ZIP64 records and fields on every entry, forced by a debug knob, still
/// extract back in place to the same tree.
#[test]
fn forced_zip64_round_trip_is_byte_identical() {
    for method in [&[][..], &["--store"][..]] {
        let bytes = round_trip(method, &[("HATCHZIP_PACK_ZIP64", "1")]);
        // The ZIP64 end of central directory record and its locator.
        assert!(bytes.windows(4).any(|w| w == [0x50, 0x4b, 0x06, 0x06]));
        assert!(bytes.windows(4).any(|w| w == [0x50, 0x4b, 0x06, 0x07]));
    }
}

/// A real file past 4 GiB: about 4.3 GB written and read twice, so run it
/// by hand with `--ignored`.
#[test]
#[ignore]
fn a_file_over_4_gib_round_trips() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("big");
    fs::create_dir_all(&src).unwrap();
    let f = fs::File::create(src.join("zeros.bin")).unwrap();
    f.set_len((4u64 << 30) + 12_345).unwrap();
    drop(f);
    let before = manifest(&src);
    let archive = tmp.path().join("big.zip");
    assert_ok(&pack(&[s(&src), "-o", s(&archive), "--level", "1"], &[]));
    fs::remove_dir_all(&src).unwrap();
    assert_ok(&extract(&archive, &src, &[]));
    assert_eq!(manifest(&src), before);
}

#[test]
fn an_empty_folder_packs_and_comes_back() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("nothing");
    fs::create_dir_all(src.join("only/empty/folders")).unwrap();
    let before = manifest(&src);
    let archive = tmp.path().join("nothing.zip");
    assert_ok(&pack(&[s(&src), "-o", s(&archive)], &[]));
    let back = tmp.path().join("back");
    assert_ok(&extract(&archive, &back, &[]));
    assert_eq!(manifest(&back), before);
}

/// Without `-o`, the archive is the folder's name plus `.zip`, next to it.
#[test]
fn the_default_archive_sits_next_to_the_folder() {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    assert_ok(&pack(&[s(&src)], &[]));
    assert!(tmp.path().join("site.zip").is_file());
}

/// Everything in a directory, by name, to show a run wrote nothing.
fn listing(dir: &Path) -> BTreeMap<String, Node> {
    manifest(dir)
}

#[test]
fn check_writes_nothing() {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    let before = listing(tmp.path());
    let archive = tmp.path().join("site.zip");
    let out = pack(&[s(&src), "-o", s(&archive), "--check"], &[]);
    assert_ok(&out);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("required at most"), "{text}");
    assert!(text.contains("Nothing was written"), "{text}");
    assert_eq!(listing(tmp.path()), before);

    // Too little room: exit status 3, still nothing written.
    let out = pack(
        &[s(&src), "-o", s(&archive), "--check"],
        &[("HATCHZIP_FREE", "1000")],
    );
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(listing(tmp.path()), before);
}

/// Each refusal leaves the folder and its surroundings exactly as they were.
fn assert_refused(tmp: &Path, args: &[&str], env: &[(&str, &str)], says: &str) {
    let before = listing(tmp);
    let out = pack(args, env);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "should be refused: {args:?}");
    assert!(err.contains(says), "expected '{says}' in:\n{err}");
    assert_eq!(listing(tmp), before, "a refusal wrote something");
}

#[test]
fn an_archive_inside_the_folder_is_refused() {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    let inside = src.join("deep/site.zip");
    assert_refused(
        tmp.path(),
        &[s(&src), "-o", s(&inside)],
        &[],
        "inside the folder being packed",
    );
    // Reached through `..`, the same folder.
    let sneaky = src.join("deep/../site.zip");
    assert_refused(
        tmp.path(),
        &[s(&src), "-o", s(&sneaky)],
        &[],
        "inside the folder being packed",
    );
}

#[test]
fn an_existing_archive_is_never_overwritten() {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    let archive = tmp.path().join("site.zip");
    fs::write(&archive, b"someone's file").unwrap();
    assert_refused(
        tmp.path(),
        &[s(&src), "-o", s(&archive)],
        &[],
        "already exists",
    );
    assert_eq!(fs::read(&archive).unwrap(), b"someone's file");
}

#[test]
fn the_home_folder_and_system_folders_are_refused() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(home.join("docs")).unwrap();
    fs::write(home.join("docs/a.txt"), b"a").unwrap();
    let archive = tmp.path().join("home.zip");
    let env = [("HOME", s(&home)), ("USERPROFILE", s(&home))];
    assert_refused(
        tmp.path(),
        &[s(&home), "-o", s(&archive)],
        &env,
        "home folder",
    );
    // Holding the home folder is the same.
    let outer = TempDir::new().unwrap();
    let all = outer.path().join("all.zip");
    let out = pack(&[s(tmp.path()), "-o", s(&all)], &env);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("holds"));
    assert!(!all.exists());
    // A folder inside it is fine.
    assert_ok(&pack(
        &[s(&home.join("docs")), "-o", s(&archive), "--check"],
        &env,
    ));

    #[cfg(unix)]
    for system in ["/", "/usr"] {
        let out = pack(&[system, "-o", s(&archive), "--check"], &[]);
        assert!(!out.status.success(), "{system} should be refused");
        assert!(!archive.exists());
    }
}

#[test]
fn names_extraction_would_refuse_are_refused() {
    for name in ["old.zip.hatchzip", "x.hatchzip-part", "y.zip.hatchzip-pack"] {
        let tmp = TempDir::new().unwrap();
        let src = sample(tmp.path());
        fs::write(src.join("deep").join(name), b"x").unwrap();
        assert_refused(
            tmp.path(),
            &[s(&src), "-o", s(&tmp.path().join("site.zip"))],
            &[],
            name,
        );
    }
}

/// Links out of the folder are stored as they are and listed, never
/// followed, and come back as the same links. An absolute link to a path
/// inside the folder is not listed as outside.
#[cfg(unix)]
#[test]
fn links_out_of_the_folder_are_stored_and_listed() {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    assert_refused(
        tmp.path(),
        &[s(&src), "--format", "7z"],
        &[],
        "symbolic link",
    );
    let secret = tmp.path().join("secret.txt");
    fs::write(&secret, b"not in the folder").unwrap();
    std::os::unix::fs::symlink(&secret, src.join("absolute")).unwrap();
    std::os::unix::fs::symlink("../../secret.txt", src.join("deep/relative")).unwrap();
    let canonical = fs::canonicalize(&src).unwrap();
    std::os::unix::fs::symlink(canonical.join("index.html"), src.join("absolute-inside")).unwrap();
    let before = manifest(&src);
    let archive = tmp.path().join("site.zip");
    let out = pack(&[s(&src), "-o", s(&archive)], &[]);
    assert_ok(&out);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("2 symbolic links point outside"), "{err}");
    assert!(err.contains("absolute ->"), "{err}");
    assert!(err.contains("deep/relative ->"), "{err}");
    assert!(!err.contains("absolute-inside"), "{err}");
    let mut zip = zip::ZipArchive::new(fs::File::open(&archive).unwrap()).unwrap();
    for name in ["absolute", "deep/relative", "absolute-inside"] {
        assert!(zip.by_name(name).unwrap().is_symlink(), "{name}");
    }
    for i in 0..zip.len() {
        let mut data = Vec::new();
        zip.by_index(i).unwrap().read_to_end(&mut data).unwrap();
        assert!(data != b"not in the folder", "a link was followed");
    }
    drop(zip);
    let back = tmp.path().join("back");
    assert_ok(&extract(&archive, &back, &[]));
    assert_eq!(manifest(&back), before);
}

/// Names that are fine here but that HatchZip's reader would take apart
/// (a backslash is a separator to it, a colon a drive) are refused, since
/// the archive would not come back to the same tree.
#[cfg(unix)]
#[test]
fn names_that_would_come_back_different_are_refused() {
    for name in ["..\\evil.txt", "a\\b.txt", "x:y.txt", "c:z.txt"] {
        let tmp = TempDir::new().unwrap();
        let src = sample(tmp.path());
        fs::write(src.join("deep").join(name), b"x").unwrap();
        let archive = tmp.path().join("site.zip");
        assert_refused(tmp.path(), &[s(&src), "-o", s(&archive)], &[], name);
        assert!(!archive.exists(), "{name}");
    }
}

/// A junction is not followed and not taken for a link: it is refused, as
/// a mounted drive would be.
#[cfg(windows)]
#[test]
fn junctions_are_refused() {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    let target = tmp.path().join("elsewhere");
    fs::create_dir_all(&target).unwrap();
    let made = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(src.join("junction"))
        .arg(&target)
        .status()
        .unwrap();
    assert!(made.success());
    assert_refused(
        tmp.path(),
        &[s(&src), "-o", s(&tmp.path().join("site.zip"))],
        &[],
        "junction",
    );
}

/// Without --keep-source nothing is written: removing sources is not in
/// this release, and plain `pack` is kept for it.
#[test]
fn pack_needs_keep_source() {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    let before = listing(tmp.path());
    let archive = tmp.path().join("site.zip");
    for extra in [&[][..], &["--check"][..]] {
        let mut args = vec!["pack", s(&src), "-o", s(&archive)];
        args.extend_from_slice(extra);
        let out = hatchzip(&args, &[]);
        assert!(!out.status.success());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("--keep-source"), "{err}");
        assert_eq!(listing(tmp.path()), before);
    }
}

/// A file at the temporary name that is not a ZIP pack started is not
/// removed: it may be someone's.
#[test]
fn a_foreign_file_at_the_temporary_name_is_kept() {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    let temp = tmp.path().join("site.zip.hatchzip-pack-part");
    fs::write(&temp, b"someone's notes").unwrap();
    let archive = tmp.path().join("site.zip");
    assert_refused(
        tmp.path(),
        &[s(&src), "-o", s(&archive)],
        &[],
        "is not an archive HatchZip was writing",
    );
    assert_eq!(fs::read(&temp).unwrap(), b"someone's notes");
}

/// 65,536 entries need the ZIP64 end records by count alone, with nothing
/// forcing them; the zip crate and HatchZip's `test` both read the result.
/// Extracting them back would take minutes on macOS, which flushes each
/// file on its own; pack already read the index back as extraction does.
#[test]
fn zip64_by_entry_count_reads_back() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("many");
    for d in 0..64 {
        let dir = src.join(format!("d{d:02}"));
        fs::create_dir_all(&dir).unwrap();
        for f in 0..1024 {
            fs::write(dir.join(format!("{f:04}")), b"").unwrap();
        }
    }
    let before = manifest(&src);
    let archive = tmp.path().join("many.zip");
    assert_ok(&pack(&[s(&src), "-o", s(&archive), "--store"], &[]));
    let bytes = fs::read(&archive).unwrap();
    assert!(bytes.windows(4).any(|w| w == [0x50, 0x4b, 0x06, 0x06]));
    let zip = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).unwrap();
    assert_eq!(zip.len(), 64 + 64 * 1024);
    drop(zip);
    assert_ok(&hatchzip(&["test", s(&archive)], &[]));
    assert_eq!(manifest(&src), before);
}

#[cfg(unix)]
#[test]
fn pipes_are_refused() {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    let made = std::process::Command::new("mkfifo")
        .arg(src.join("deep/pipe"))
        .status()
        .unwrap();
    assert!(made.success());
    assert_refused(
        tmp.path(),
        &[s(&src), "-o", s(&tmp.path().join("site.zip"))],
        &[],
        "pipe",
    );
}

/// A crash mid-write leaves no archive under its name, only the temporary
/// file, which the next run removes before packing again.
#[test]
fn a_crash_never_leaves_a_partial_archive() {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    let before = manifest(&src);
    let archive = tmp.path().join("site.zip");
    let temp = tmp.path().join("site.zip.hatchzip-pack-part");
    let out = pack(
        &[s(&src), "-o", s(&archive)],
        &[("HATCHZIP_PACK_CRASH_AFTER", "5")],
    );
    assert!(!out.status.success(), "the knob should have crashed it");
    assert!(!archive.exists(), "a partial archive has the final name");
    assert!(temp.is_file());
    assert_eq!(manifest(&src), before);

    let out = pack(&[s(&src), "-o", s(&archive)], &[]);
    assert_ok(&out);
    assert!(String::from_utf8_lossy(&out.stdout).contains("earlier run"));
    assert!(!temp.exists());
    let back = tmp.path().join("back");
    assert_ok(&extract(&archive, &back, &[]));
    assert_eq!(manifest(&back), before);
}

/// Modification times come back to the second, including before 1980,
/// where the MS-DOS time can't go.
#[test]
fn old_times_survive() {
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("old");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("1975.txt"), b"x").unwrap();
    set_mtime(&src.join("1975.txt"), 170_000_000);
    let archive = tmp.path().join("old.zip");
    assert_ok(&pack(&[s(&src), "-o", s(&archive)], &[]));
    let back = tmp.path().join("back");
    assert_ok(&extract(&archive, &back, &[]));
    let got = fs::metadata(back.join("1975.txt"))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(
        got,
        SystemTime::UNIX_EPOCH + Duration::from_secs(170_000_000)
    );
}

/// `--allow-sparse`, `--drop-metadata` and `--keep-hard-links` only change
/// what a pack that removes its sources refuses. With `--keep-source` they
/// would do nothing, so clap refuses them, with its own error and exit
/// code 2, and nothing is written.
fn refused_with_keep_source(flag: &str, prepare: impl Fn(&Path)) {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    prepare(&src);
    let archive = tmp.path().join("flag.zip");
    let before = listing(tmp.path());
    let out = pack(&[s(&src), "-o", s(&archive), flag], &[]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{flag}: {out:?}");
    assert!(err.contains("cannot be used with"), "{flag}: {err}");
    assert!(err.contains(flag) && err.contains("--keep-source"), "{err}");
    assert!(!archive.exists(), "{flag}: an archive was written");
    assert_eq!(
        listing(tmp.path()),
        before,
        "{flag}: a refusal wrote something"
    );
}

#[test]
fn allow_sparse_is_refused_with_keep_source() {
    refused_with_keep_source("--allow-sparse", |src| {
        let f = fs::File::create(src.join("disk.img")).unwrap();
        f.set_len(8 << 20).unwrap();
    });
}

#[test]
fn drop_metadata_is_refused_with_keep_source() {
    refused_with_keep_source("--drop-metadata", |_| {});
}

#[test]
fn keep_hard_links_is_refused_with_keep_source() {
    refused_with_keep_source("--keep-hard-links", |src| {
        fs::write(src.join("one.txt"), b"one file under two names").unwrap();
        fs::hard_link(src.join("one.txt"), src.join("twin.txt")).unwrap();
    });
}

/// `-o` naming a folder puts `<folder name>.zip` inside it; a name that is
/// not a ZIP's, or a folder that is not there, is refused before anything is
/// written.
#[test]
fn the_output_given_with_o_is_checked() {
    let tmp = TempDir::new().unwrap();
    let src = sample(tmp.path());
    let out = tmp.path().join("out");
    fs::create_dir(&out).unwrap();
    assert_ok(&pack(&[s(&src), "-o", s(&out)], &[]));
    assert!(out.join("site.zip").is_file());

    let with_slash = format!("{}{}", s(&out), std::path::MAIN_SEPARATOR);
    assert_refused(
        tmp.path(),
        &[s(&src), "-o", &with_slash],
        &[],
        "already exists",
    );
    assert_refused(
        tmp.path(),
        &[s(&src), "-o", s(&tmp.path().join("out.7z"))],
        &[],
        "pack writes a ZIP archive; name it out.zip",
    );
    let missing = format!(
        "{}{}",
        s(&tmp.path().join("site2")),
        std::path::MAIN_SEPARATOR
    );
    assert_refused(
        tmp.path(),
        &[s(&src), "-o", &missing],
        &[],
        "does not exist. Create it first",
    );
    let nodir = tmp.path().join("nodir").join("x.zip");
    let before = listing(tmp.path());
    let run = pack(&[s(&src), "-o", s(&nodir)], &[]);
    let err = String::from_utf8_lossy(&run.stderr);
    assert!(!run.status.success());
    assert!(err.contains("does not exist. Create it first"), "{err}");
    assert!(!err.contains("os error"), "{err}");
    assert_eq!(listing(tmp.path()), before);
}
