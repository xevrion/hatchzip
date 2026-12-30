//! An archive whose data a copy shares gives none of that space back when it
//! is cut, so the plan has to count it. `fs::copy` makes such a copy on APFS,
//! and on btrfs and XFS. Where the temporary folder shares nothing the tests
//! have nothing to check, and pass. On macOS, where it is on APFS, and with
//! `HATCHZIP_EXPECT_REFLINK` set they fail instead.

mod common;

use std::fs;
use std::path::Path;
use std::process::Output;

use common::*;
use serde_json::Value;

const SHARES: &str = "shares its data";

fn files() -> Files {
    let mut files = Files::new();
    for i in 0..6u64 {
        files.insert(format!("photos/{i}.jpg"), noise(500_000, i + 1));
    }
    files
}

fn said(run: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    )
}

fn space_plan(archive: &Path) -> Value {
    let archive = archive.to_str().unwrap();
    let run = hatchzip(&["check", "--json", archive, "--keep-free", "0"], &[]);
    let json: Value = serde_json::from_slice(&run.stdout).unwrap();
    json["archives"][0]["space_plan"].clone()
}

fn bytes(plan: &Value, field: &str) -> u64 {
    plan[field]
        .as_u64()
        .unwrap_or_else(|| panic!("{field}: {plan}"))
}

/// Copies `from`, and says whether the copy shares its blocks.
fn clone(from: &Path, to: &Path, archive: &Path) -> bool {
    fs::copy(from, to).unwrap();
    let shares = bytes(&space_plan(archive), "archive_shared_bytes") > 0;
    let expected =
        std::env::consts::OS == "macos" || std::env::var_os("HATCHZIP_EXPECT_REFLINK").is_some();
    assert!(shares || !expected, "the copy shares nothing");
    shares
}

/// With room for the plan of an archive nothing shares, one with a clone is
/// refused with nothing touched. Without the clone the same command runs.
#[test]
fn a_cloned_archive_is_refused_before_anything_is_touched() {
    let tmp = tempfile::tempdir().unwrap();
    let files = files();
    let archive = zip_of_stored(tmp.path(), "photos.zip", &files);
    let len = fs::metadata(&archive).unwrap().len();
    let alone = space_plan(&archive);
    assert_eq!(bytes(&alone, "archive_shared_bytes"), 0);

    let copy = tmp.path().join("copy.zip");
    if !clone(&archive, &copy, &archive) {
        return;
    }
    let with_copy = space_plan(&archive);
    assert_eq!(alone["fit"]["freed_bytes"], len);
    assert_eq!(with_copy["fit"]["freed_bytes"], 0);
    let shared = bytes(&with_copy, "archive_shared_bytes");
    assert!(shared >= len, "{shared} of {len}");
    let kept = bytes(&with_copy, "archive_kept_needed_bytes");
    assert_eq!(kept, bytes(&alone, "archive_kept_needed_bytes"));
    // Nothing comes back, so it costs what keeping the archive does.
    assert_eq!(bytes(&with_copy, "in_place_needed_bytes"), kept);

    let free = bytes(&alone, "in_place_needed_bytes").to_string();
    let tight = [("HATCHZIP_FREE", free.as_str())];
    let before = snapshot(&archive);
    let out = tmp.path().join("out");
    let run = extract(&archive, &out, &tight);
    assert_eq!(run.status.code(), Some(3), "{}", said(&run));
    assert!(
        said(&run).contains("does not free that space"),
        "{}",
        said(&run)
    );
    assert!(
        said(&run).contains("extract to another drive"),
        "{}",
        said(&run)
    );
    assert_unchanged(&before);
    assert_no_side_files(&archive);
    assert!(!out.exists());

    fs::remove_file(&copy).unwrap();
    assert_ok(&extract(&archive, &out, &tight));
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// What only a snapshot holds that the system deletes by itself is named and
/// not counted, so a disk with room for the plain plan is enough.
#[test]
fn a_snapshot_alone_is_named_and_not_counted() {
    let tmp = tempfile::tempdir().unwrap();
    let files = files();
    let archive = zip_of_stored(tmp.path(), "photos.zip", &files);
    let len = fs::metadata(&archive).unwrap().len();
    let alone = space_plan(&archive);
    let free = bytes(&alone, "in_place_needed_bytes").to_string();
    let env = [
        ("HATCHZIP_FREE", free.as_str()),
        ("HATCHZIP_SNAPSHOT_ONLY", "1"),
    ];

    let name = archive.to_str().unwrap();
    let check = hatchzip(&["check", "--json", name, "--keep-free", "0"], &env);
    let json: Value = serde_json::from_slice(&check.stdout).unwrap();
    let plan = &json["archives"][0]["space_plan"];
    assert_eq!(bytes(plan, "archive_shared_bytes"), len);
    assert_eq!(
        plan["in_place_needed_bytes"],
        alone["in_place_needed_bytes"]
    );
    assert_eq!(plan["fits_in_place"], true);

    let out = tmp.path().join("out");
    let run = extract(&archive, &out, &env);
    assert_ok(&run);
    assert!(
        said(&run).contains("macOS normally deletes it by itself"),
        "{}",
        said(&run)
    );
    assert!(
        !said(&run).contains("does not free that space"),
        "{}",
        said(&run)
    );
    assert_tree(&out, &files);
    assert_consumed(&archive);
}

/// With room for every file, a clone stops nothing and keeps its bytes.
#[test]
fn a_cloned_archive_with_enough_room_is_extracted() {
    let tmp = tempfile::tempdir().unwrap();
    let files = files();
    let archive = zip_of_stored(tmp.path(), "photos.zip", &files);
    let copy = tmp.path().join("copy.zip");
    if !clone(&archive, &copy, &archive) {
        return;
    }
    let whole = fs::read(&archive).unwrap();
    let free = bytes(&space_plan(&archive), "in_place_needed_bytes").to_string();
    let out = tmp.path().join("out");
    let run = extract(&archive, &out, &[("HATCHZIP_FREE", &free)]);
    assert_ok(&run);
    assert!(
        said(&run).contains("does not free that space"),
        "{}",
        said(&run)
    );
    assert_tree(&out, &files);
    assert_consumed(&archive);
    assert!(fs::read(&copy).unwrap() == whole, "the copy changed");
}

/// Every part of a set is asked, not only the first.
#[test]
fn a_clone_of_one_part_counts_that_part() {
    let tmp = tempfile::tempdir().unwrap();
    let archive = zip_of_stored(tmp.path(), "photos.zip", &files());
    let first = split_up(&archive, 3);
    let alone = space_plan(&first);
    let second = tmp.path().join("photos.zip.002");
    if !clone(&second, &tmp.path().join("elsewhere"), &first) {
        return;
    }
    let plan = space_plan(&first);
    let len = fs::metadata(&second).unwrap().len();
    assert_eq!(
        bytes(&plan, "archive_shared_bytes"),
        len.next_multiple_of(4096)
    );
    assert!(bytes(&plan, "in_place_needed_bytes") > bytes(&alone, "in_place_needed_bytes"));
}

/// A run that stops for want of space names the clone, and only then.
#[test]
fn a_stop_for_space_names_the_clone() {
    let tmp = tempfile::tempdir().unwrap();
    let files = files();
    let full = [("HATCHZIP_FULL_ABOVE", "0")];

    let archive = zip_of_stored(tmp.path(), "alone.zip", &files);
    let run = extract(&archive, &tmp.path().join("alone"), &full);
    assert!(
        said(&run).contains("not enough disk space to continue"),
        "{}",
        said(&run)
    );
    assert!(!said(&run).contains(SHARES), "{}", said(&run));

    let archive = zip_of_stored(tmp.path(), "photos.zip", &files);
    if !clone(&archive, &tmp.path().join("copy.zip"), &archive) {
        return;
    }
    let out = tmp.path().join("out");
    let run = extract(&archive, &out, &full);
    assert!(!run.status.success());
    assert!(
        said(&run).contains("not enough disk space to continue"),
        "{}",
        said(&run)
    );
    assert!(said(&run).contains(SHARES), "{}", said(&run));
    assert_ok(&extract(&archive, &out, &[]));
    assert_tree(&out, &files);
}

/// A pack names what only a snapshot holds of its files, and goes ahead.
#[test]
fn a_pack_names_a_snapshot_and_goes_ahead() {
    let tmp = tempfile::tempdir().unwrap();
    let site = tmp.path().join("site");
    fs::create_dir(&site).unwrap();
    for i in 0..6u64 {
        fs::write(site.join(format!("{i}.jpg")), noise(500_000, i + 1)).unwrap();
    }
    let archive = tmp.path().join("site.zip");
    let (from, to) = (site.to_str().unwrap(), archive.to_str().unwrap());
    let mut args = vec!["pack", from, "-o", to, "--remove-sources"];
    args.extend(["--yes", "--store", "--keep-free", "0"]);
    // Room for the largest file four times over, and not for all six.
    let env = [
        ("HATCHZIP_FREE", "2000000"),
        ("HATCHZIP_SNAPSHOT_ONLY", "1"),
    ];
    let run = hatchzip(&args, &env);
    assert_ok(&run);
    assert!(
        said(&run).contains("a snapshot holds 3.0 MB of these files' data"),
        "{}",
        said(&run)
    );
    assert!(archive.exists() && !site.exists());
}

/// `pack --remove-sources` counts on the space of the files it removes.
#[test]
fn a_pack_counts_cloned_sources() {
    let tmp = tempfile::tempdir().unwrap();
    let site = tmp.path().join("site");
    fs::create_dir(&site).unwrap();
    for i in 0..6u64 {
        fs::write(site.join(format!("{i}.jpg")), noise(500_000, i + 1)).unwrap();
    }
    let archive = tmp.path().join("site.zip");
    let pack = |extra: &[&str], env: &[(&str, &str)]| {
        let (site, archive) = (site.to_str().unwrap(), archive.to_str().unwrap());
        let mut args = vec!["pack", site, "-o", archive, "--remove-sources"];
        args.extend(["--yes", "--store", "--keep-free", "0"]);
        args.extend(extra);
        hatchzip(&args, env)
    };
    // Room for the largest file four times over, and for half of them all.
    let tight = [("HATCHZIP_FREE", "2000000")];
    assert_ok(&pack(&["--check"], &tight));

    // A probe says whether the folder's file system clones.
    let probe = zip_of_stored(tmp.path(), "probe.zip", &files());
    if !clone(&probe, &tmp.path().join("probe-copy.zip"), &probe) {
        return;
    }
    let copies = tmp.path().join("copies");
    fs::create_dir(&copies).unwrap();
    for i in 0..6 {
        let name = format!("{i}.jpg");
        fs::copy(site.join(&name), copies.join(&name)).unwrap();
    }
    let run = pack(&[], &tight);
    assert_eq!(run.status.code(), Some(3), "{}", said(&run));
    assert!(
        said(&run).contains("does not free that space"),
        "{}",
        said(&run)
    );
    assert_eq!(fs::read_dir(&site).unwrap().count(), 6);
    assert!(!archive.exists());

    assert_ok(&pack(&[], &[]));
    assert!(archive.exists());
}
