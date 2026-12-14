//! The UDIF reader spike in `src/archive/dmg.rs`, which no format detection
//! uses yet, so it is compiled here by path rather than into the library.
//! Its own unit tests run as part of this binary; the test below checks it
//! against images `hdiutil` makes.

#[path = "../src/archive/dmg.rs"]
mod dmg;

/// A UDZO image decoded by the reader matches the same image converted to
/// UDRW by `hdiutil`, which stores the disk as is. HFS+ and APFS lay out
/// their metadata differently; both are checked.
#[cfg(target_os = "macos")]
#[test]
fn udzo_decodes_to_the_same_disk_as_hdiutil() {
    use std::fs::{self, File};
    use std::io::{Read, Seek, SeekFrom};
    use std::path::Path;
    use std::process::Command;

    // hdiutil on the CI runners now and then fails a create that works a
    // moment later, so a failure is tried again a few times, and `-ov` lets
    // a retry replace whatever a failed attempt left at the target. No
    // `-quiet`: it hides the error message along with the progress.
    fn hdiutil(args: &[&str]) {
        let mut stderr = String::new();
        for attempt in 1..=4 {
            let out = Command::new("hdiutil")
                .args(args)
                .output()
                .expect("run hdiutil");
            if out.status.success() {
                return;
            }
            stderr = String::from_utf8_lossy(&out.stderr).into_owned();
            eprintln!("hdiutil {args:?} failed (attempt {attempt}): {stderr}");
            if attempt < 4 {
                std::thread::sleep(std::time::Duration::from_secs(2 * attempt));
            }
        }
        panic!("hdiutil {args:?} failed 4 times; last stderr: {stderr}");
    }

    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    fs::create_dir(&src).unwrap();
    // Incompressible bytes, which hdiutil stores as raw chunks, text, which
    // it compresses, and a small file.
    let mut x = 0x2545_f491_4f6c_dd1du64;
    let noise: Vec<u8> = (0..1_500_000)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect();
    fs::write(src.join("noise.bin"), &noise).unwrap();
    fs::write(
        src.join("text.txt"),
        "a line of text in a disk image\n".repeat(40_000),
    )
    .unwrap();
    fs::create_dir(src.join("sub")).unwrap();
    fs::write(src.join("sub/small.txt"), "small").unwrap();

    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_owned();
    for fs_name in ["HFS+", "APFS"] {
        let (udzo, udrw) = (path("image.dmg"), path("image-rw.dmg"));
        let _ = fs::remove_file(&udzo);
        let _ = fs::remove_file(&udrw);
        hdiutil(
            &[
                "create", "-ov", "-fs", fs_name, "-volname", "Spike", "-format", "UDZO",
            ]
            .into_iter()
            .chain(["-srcfolder", src.to_str().unwrap(), &udzo])
            .collect::<Vec<_>>(),
        );
        hdiutil(&["convert", "-ov", &udzo, "-format", "UDRW", "-o", &udrw]);
        assert!(fs::metadata(&udzo).unwrap().len() < 8 << 20);

        let mut disk = dmg::Disk::open(File::open(&udzo).unwrap()).unwrap();
        let kinds = |k| disk.chunks().iter().filter(|c| c.kind == k).count();
        let (zero, raw, zlib) = (
            kinds(dmg::Kind::Zero),
            kinds(dmg::Kind::Raw),
            kinds(dmg::Kind::Zlib),
        );
        assert!(
            raw > 0 && zlib > 0,
            "{fs_name}: {zero} zero, {raw} raw, {zlib} zlib chunks"
        );

        let expected = fs::read(&udrw).unwrap();
        assert_eq!(disk.len(), expected.len() as u64, "{fs_name}");
        let mut decoded = Vec::new();
        disk.read_to_end(&mut decoded).unwrap();
        if let Some(at) = decoded.iter().zip(&expected).position(|(a, b)| a != b) {
            let sector = at as u64 / 512;
            let chunk = disk
                .chunks()
                .iter()
                .find(|c| c.first_sector <= sector && sector < c.first_sector + c.sector_count);
            panic!(
                "{fs_name}: decoded disk differs from hdiutil's UDRW at byte {at}, in {chunk:?}"
            );
        }

        // Random access: odd-sized reads from the back of the disk forward.
        let mut at = expected.len() as u64;
        while at > 0 {
            let start = at.saturating_sub(300_007);
            disk.seek(SeekFrom::Start(start)).unwrap();
            let mut piece = vec![0; (at - start) as usize];
            disk.read_exact(&mut piece).unwrap();
            assert!(
                piece == expected[start as usize..at as usize],
                "{fs_name} at {start}"
            );
            at = start;
        }
        eprintln!(
            "{fs_name}: {} bytes, {zero} zero, {raw} raw, {zlib} zlib chunks",
            expected.len()
        );
    }

    // A codec the spike doesn't decode is refused when opened.
    let udbz = path("image-bz.dmg");
    hdiutil(&[
        "convert",
        "-ov",
        &path("image.dmg"),
        "-format",
        "UDBZ",
        "-o",
        &udbz,
    ]);
    let err = dmg::Disk::open(File::open(&udbz).unwrap())
        .err()
        .expect("refused");
    assert!(
        format!("{err:#}").contains("bzip2 compression, which is not supported yet"),
        "{err:#}"
    );
    drop(dir);
    assert!(!Path::new(&udbz).exists());
}
