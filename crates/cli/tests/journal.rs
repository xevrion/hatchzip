//! The progress files lie next to the archive, where whoever supplied the
//! archive could have put their own. Whatever a journal says, a resume may
//! only touch the archive's own volumes and the folder the person chose.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use common::*;
use tempfile::TempDir;

fn files() -> Files {
    let mut files = Files::new();
    files.insert("one.txt".into(), noise(20_000, 1));
    files.insert("sub/two.txt".into(), noise(20_000, 2));
    files.insert("three.txt".into(), noise(20_000, 3));
    files
}

fn crash() -> [(&'static str, &'static str); 2] {
    [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_CRASH_AT", "after-journal"),
    ]
}

/// Extracts into the default folder, next to the archive.
fn extract_here(archive: &Path, env: &[(&str, &str)]) -> Output {
    let a = archive.to_str().unwrap();
    hatchzip(&["extract", a, "--keep-free", "0", "--yes"], env)
}

/// A tar of `files()` in `dir`, crashed after its first batch.
fn half_extracted(dir: &Path) -> PathBuf {
    let archive = tar_of(dir, "game.tar", &files());
    assert!(!extract_here(&archive, &crash()).status.success());
    assert!(side_files(&archive)[0].exists());
    archive
}

fn edit_journal(archive: &Path, edit: impl FnOnce(&mut serde_json::Value)) {
    let path = &side_files(archive)[0];
    let mut journal: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    edit(&mut journal);
    fs::write(path, serde_json::to_vec(&journal).unwrap()).unwrap();
}

fn assert_refused(run: &Output, says: &str) {
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(!run.status.success(), "should have been refused");
    assert!(stderr.contains(says), "{stderr}");
}

/// The journal of a crashed run resumes into the default folder with no
/// options, as before.
#[test]
fn an_ordinary_crash_resumes() {
    let tmp = TempDir::new().unwrap();
    let archive = half_extracted(tmp.path());
    assert_ok(&extract_here(&archive, &[]));
    let out = tmp.path().join("game");
    for (name, data) in files() {
        assert_eq!(fs::read(out.join(&name)).unwrap(), data, "{name}");
    }
    assert_consumed(&archive);
}

/// A journal that names some other file as the archive must not get it
/// truncated or deleted.
#[test]
fn a_journal_for_another_file_is_refused() {
    let tmp = TempDir::new().unwrap();
    let victim = tmp.path().join("victim.txt");
    fs::write(&victim, vec![b'v'; 100]).unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files());
    let before = fs::read(&archive).unwrap();
    let [journal, tail] = side_files(&archive);
    fs::write(&tail, b"").unwrap();
    fs::write(
        &journal,
        serde_json::json!({
            "version": 3, "format": "tar", "parts": [[victim, 100]], "tail_start": 100,
            "tail_crc": 0, "output": tmp.path().join("game"), "total_size": 0,
            "committed_len": 10, "links": []
        })
        .to_string(),
    )
    .unwrap();

    for run in [extract_here(&archive, &[]), restore(&archive, None)] {
        assert_refused(&run, "does not belong to");
    }
    assert_eq!(fs::read(&victim).unwrap(), vec![b'v'; 100]);
    assert_eq!(fs::read(&archive).unwrap(), before);
}

/// A journal that sends the output to a folder this computer has no record
/// of is not followed, even when the person names that folder.
#[test]
fn a_journal_output_elsewhere_is_refused() {
    let tmp = TempDir::new().unwrap();
    let archive = half_extracted(tmp.path());
    let before = fs::read(&archive).unwrap();
    let elsewhere = tmp.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    edit_journal(&archive, |j| j["output"] = serde_json::json!(elsewhere));

    assert_refused(&extract_here(&archive, &[]), "no record of starting it");
    assert_refused(&restore(&archive, None), "no record of starting it");
    assert_refused(
        &extract(&archive, &elsewhere, &[]),
        "no record of starting it",
    );
    assert_refused(
        &restore(&archive, Some(elsewhere.as_path())),
        "no record of starting it",
    );
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
    assert_eq!(fs::read(&archive).unwrap(), before);
    // Looking changes nothing, so it needs no folder.
    assert_ok(&hatchzip(&["check", archive.to_str().unwrap()], &[]));
}

/// Makes the journal look like one a release before 0.1.6 wrote: those had
/// no folder list, and recorded no default folder.
fn as_before_records(archive: &Path) {
    edit_journal(archive, |j| {
        let j = j.as_object_mut().unwrap();
        j.remove("folders");
        j.remove("folders_left");
        j.insert("version".into(), serde_json::json!(3));
    });
}

/// A planted journal can claim an old format just as easily, so one without
/// a record is refused whatever its format, the folder named or not, and
/// the refusal offers no command that would follow it.
#[test]
fn a_journal_in_an_old_format_without_its_record_is_refused() {
    let tmp = TempDir::new().unwrap();
    let archive = half_extracted(tmp.path());
    let elsewhere = tmp.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    edit_journal(&archive, |j| j["output"] = serde_json::json!(elsewhere));
    as_before_records(&archive);
    let before = fs::read(&archive).unwrap();

    let run = extract_here(&archive, &[]);
    assert_refused(&run, "no record of starting it");
    assert_refused(&run, "If you did not start this extraction, delete");
    assert!(!String::from_utf8_lossy(&run.stderr).contains(" -o "));
    assert_refused(
        &extract(&archive, &elsewhere, &[]),
        "no record of starting it",
    );
    assert_refused(
        &restore(&archive, Some(elsewhere.as_path())),
        "no record of starting it",
    );
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
    assert_eq!(fs::read(&archive).unwrap(), before);
    assert!(side_files(&archive)[0].exists());
}

/// Where a run notes the folder of the extraction it starts.
fn records(archive: &Path) -> Vec<PathBuf> {
    let mut keys = vec![
        crc32fast::hash(archive.as_os_str().as_encoded_bytes()),
        crc32fast::hash(archive.to_string_lossy().to_lowercase().as_bytes()),
    ];
    // The record is keyed on the archive as the disk resolves it, which
    // on macOS spells the temp folder /private/var rather than /var.
    if let Ok(c) = fs::canonicalize(archive) {
        keys.push(crc32fast::hash(
            c.to_string_lossy().to_lowercase().as_bytes(),
        ));
        keys.push(crc32fast::hash(c.as_os_str().as_encoded_bytes()));
    }
    let mut out = Vec::new();
    for k in keys {
        let p = state_dir().join(format!("{k:08x}.json"));
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

#[test]
fn a_run_resumes_and_restores_when_archive_path_case_differs() {
    let tmp = TempDir::new().unwrap();
    let archive = half_extracted(tmp.path());
    let alt = tmp.path().join("GAME.TAR");
    if !alt.exists() {
        return;
    }
    assert_ok(&extract_here(&alt, &[]));
    let out = tmp.path().join("game");
    for (name, data) in files() {
        assert_eq!(fs::read(out.join(&name)).unwrap(), data, "{name}");
    }
    assert_consumed(&archive);
    assert!(records(&archive).iter().all(|p| !p.exists()));

    let tmp = TempDir::new().unwrap();
    let archive = half_extracted(tmp.path());
    let alt = tmp.path().join("GAME.TAR");
    assert_ok(&restore(&alt, None));
    assert!(records(&archive).iter().all(|p| !p.exists()));
}

#[test]
fn a_record_for_one_case_does_not_vouch_for_another_on_a_case_sensitive_folder() {
    let tmp = TempDir::new().unwrap();
    let upper = tar_of(tmp.path(), "Game.tar", &files());
    if tmp.path().join("game.tar").exists() {
        return;
    }
    assert!(!extract_here(&upper, &crash()).status.success());
    let out_upper = tmp.path().join("Game");
    assert!(!out_upper.join("one.txt").exists());

    let lower = tar_of(tmp.path(), "game.tar", &files());
    let before_lower = fs::read(&lower).unwrap();
    let [upper_journal, upper_tail] = side_files(&upper);
    let [lower_journal, lower_tail] = side_files(&lower);
    let upper_folders = folders_file(&upper);
    let lower_folders = folders_file(&lower);
    fs::copy(&upper_tail, &lower_tail).unwrap();
    if upper_folders.exists() {
        fs::copy(&upper_folders, &lower_folders).unwrap();
    }
    let mut j: serde_json::Value =
        serde_json::from_slice(&fs::read(&upper_journal).unwrap()).unwrap();
    j["parts"][0][0] = serde_json::json!(lower);
    fs::write(&lower_journal, serde_json::to_vec(&j).unwrap()).unwrap();
    fs::write(out_upper.join("one.txt"), b"a file of the person's").unwrap();

    assert_refused(&extract_here(&lower, &[]), "no record of starting it");
    assert_refused(&restore(&lower, None), "no record of starting it");
    assert_refused(
        &extract(&lower, &out_upper, &[]),
        "no record of starting it",
    );
    assert_eq!(
        fs::read(out_upper.join("one.txt")).unwrap(),
        b"a file of the person's"
    );
    assert_eq!(fs::read(&lower).unwrap(), before_lower);

    fs::remove_file(out_upper.join("one.txt")).unwrap();
    fs::remove_file(&lower_journal).unwrap();
    fs::remove_file(&lower_tail).unwrap();
    let _ = fs::remove_file(&lower_folders);
    assert!(!extract_here(&lower, &crash()).status.success());
    assert_ok(&extract_here(&upper, &[]));
    assert_ok(&extract_here(&lower, &[]));
    assert_consumed(&upper);
    assert_consumed(&lower);
    for out in [&out_upper, &tmp.path().join("game")] {
        for (name, data) in files() {
            assert_eq!(fs::read(out.join(&name)).unwrap(), data, "{name}");
        }
    }
}

/// A journal this computer has no record of, such as one that came with
/// the archive, is not used even for the default folder, named or not. A
/// resume deletes what it finds at the paths of the entries left, and there
/// those may be the person's own files.
#[test]
fn a_journal_for_the_default_folder_without_its_record_is_refused() {
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files());
    // Crashed under another profile, as on another computer or by a
    // release that did not record the default folder.
    let elsewhere = tmp.path().join("state");
    let env = [
        crash().as_slice(),
        &[("HATCHZIP_STATE_DIR", elsewhere.to_str().unwrap())],
    ]
    .concat();
    assert!(!extract_here(&archive, &env).status.success());
    assert!(records(&archive).iter().all(|p| !p.exists()));
    // Extraction runs from the end, so `one.txt` is not extracted yet.
    let out = tmp.path().join("game");
    assert!(!out.join("one.txt").exists());
    fs::write(out.join("one.txt"), b"a file of the person's").unwrap();
    let before = fs::read(&archive).unwrap();

    let run = extract_here(&archive, &[]);
    assert_refused(&run, "no record of starting it");
    assert_refused(&run, "Nothing was modified");
    assert_refused(&run, "If you did not start this extraction, delete");
    assert_refused(&restore(&archive, None), "no record of starting it");
    assert_refused(&extract(&archive, &out, &[]), "no record of starting it");
    assert_refused(
        &restore(&archive, Some(out.as_path())),
        "no record of starting it",
    );
    assert_eq!(
        fs::read(out.join("one.txt")).unwrap(),
        b"a file of the person's"
    );
    assert_eq!(fs::read(&archive).unwrap(), before);
    assert!(side_files(&archive)[0].exists());
}

/// Restore removes the record with the progress files, so it can't vouch
/// for a journal that turns up next to an archive at that path later.
#[test]
fn restore_removes_the_record() {
    let tmp = TempDir::new().unwrap();
    let archive = half_extracted(tmp.path());
    let rec = records(&archive)
        .into_iter()
        .find(|p| p.exists())
        .expect("record should exist");
    assert_ok(&restore(&archive, None));
    assert!(!rec.exists());
}

/// A run the person started with `-o` resumes without it on the same
/// computer, as the app resumes one, and the record goes when the run ends.
#[test]
fn a_chosen_output_resumes_without_naming_it() {
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files());
    let out = tmp.path().join("chosen");
    assert!(!extract(&archive, &out, &crash()).status.success());
    let record = records(&archive)
        .into_iter()
        .find(|p| p.exists())
        .expect("record should exist");

    assert_ok(&extract_here(&archive, &[]));
    assert_tree_without_dir(&out);
    assert_consumed(&archive);
    assert!(!record.exists(), "the record should be gone");
}

/// Elsewhere, such as on another computer, the journal is not followed,
/// and the refusal does not hand out a command that would follow it.
#[test]
fn a_chosen_output_without_its_record_is_refused() {
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files());
    let out = tmp.path().join("chosen");
    let elsewhere = tmp.path().join("state");
    let crashed = hatchzip(
        &[
            "extract",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "--yes",
        ],
        &[
            crash().as_slice(),
            &[("HATCHZIP_STATE_DIR", elsewhere.to_str().unwrap())],
        ]
        .concat(),
    );
    assert!(!crashed.status.success());

    let run = extract_here(&archive, &[]);
    assert_refused(&run, "no record of starting it");
    assert!(!String::from_utf8_lossy(&run.stderr).contains(" -o "));
    assert_refused(&extract(&archive, &out, &[]), "no record of starting it");
    assert!(side_files(&archive)[0].exists());
}

/// A resume cuts what the last run committed off the archive only once the
/// journal, its saved index and the folder all check out. Here the saved
/// index matches its journal but is not the archive's, so the archive can't
/// be read, and it must stay exactly as it was.
#[test]
fn a_resume_that_fails_to_open_leaves_the_archive_as_it_was() {
    let tmp = TempDir::new().unwrap();
    let archive = zip_of(tmp.path(), "game.zip", &files());
    // Stopped after committing a batch, before cutting it off.
    assert!(!extract_here(&archive, &crash()).status.success());
    let [journal, tail] = side_files(&archive);
    let j: serde_json::Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
    let committed = j["committed_len"].as_u64().unwrap();
    let before = fs::read(&archive).unwrap();
    assert!(before.len() as u64 > committed, "a cut should be pending");

    let zeros = vec![0u8; fs::metadata(&tail).unwrap().len() as usize];
    fs::write(&tail, &zeros).unwrap();
    edit_journal(&archive, |j| {
        j["tail_crc"] = serde_json::json!(crc32fast::hash(&zeros));
    });
    assert!(!extract_here(&archive, &[]).status.success());
    assert_eq!(fs::read(&archive).unwrap(), before);
}

/// A volume that is a link would have the file it points to cut off.
#[cfg(unix)]
#[test]
fn a_linked_volume_is_refused() {
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files());
    let first = split_up(&archive, 2);
    let second = first.with_extension("002");
    let victim = tmp.path().join("victim.bin");
    fs::rename(&second, &victim).unwrap();
    std::os::unix::fs::symlink(&victim, &second).unwrap();
    let before = fs::read(&victim).unwrap();

    assert_refused(&extract_here(&first, &[]), "is a link");
    assert_eq!(fs::read(&victim).unwrap(), before);
}

fn assert_tree_without_dir(out: &Path) {
    for (name, data) in files() {
        assert_eq!(fs::read(out.join(&name)).unwrap(), data, "{name}");
    }
}

#[test]
fn a_journal_link_outside_the_output_is_refused() {
    let tmp = TempDir::new().unwrap();
    let archive = half_extracted(tmp.path());
    let outside = tmp.path().join("outside");
    for (path, target, hard) in [
        (outside.to_str().unwrap(), "one.txt", false),
        ("../escaped", "one.txt", true),
        ("fine", outside.to_str().unwrap(), true),
    ] {
        let original = fs::read(&side_files(&archive)[0]).unwrap();
        edit_journal(&archive, |j| {
            j["links"] = serde_json::json!([{"path": path, "target": target, "hard": hard}]);
        });
        assert_refused(
            &extract_here(&archive, &[]),
            "a link outside the output folder",
        );
        fs::write(&side_files(&archive)[0], original).unwrap();
    }
    assert!(!outside.exists());
    assert!(!tmp.path().join("escaped").exists());
}

/// A link someone else put in the output folder is not followed by the
/// files a resume deletes and writes again.
#[cfg(unix)]
#[test]
fn a_link_on_the_way_in_the_output_is_refused() {
    let tmp = TempDir::new().unwrap();
    let archive = half_extracted(tmp.path());
    let out = tmp.path().join("game");
    let outside = tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("two.txt"), b"precious").unwrap();
    let _ = fs::remove_dir_all(out.join("sub"));
    std::os::unix::fs::symlink(&outside, out.join("sub")).unwrap();

    assert_refused(
        &extract_here(&archive, &[]),
        "would be extracted through it",
    );
    assert_eq!(fs::read(outside.join("two.txt")).unwrap(), b"precious");
}

/// A link where the default output folder goes would send every file
/// wherever it points.
#[cfg(unix)]
#[test]
fn a_link_at_the_default_output_is_refused() {
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files());
    let outside = tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, tmp.path().join("game")).unwrap();

    assert_refused(&extract_here(&archive, &[]), "is a link");
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    assert!(archive.exists());
}

fn restore(archive: &Path, out: Option<&Path>) -> Output {
    let mut args = vec!["restore", archive.to_str().unwrap()];
    if let Some(o) = out {
        args.extend(["-o", o.to_str().unwrap()]);
    }
    hatchzip(&args, &[])
}

/// The journal goes before the tail when the side files are cleaned up. A
/// crash between the two leaves a tail nothing reads again, while the
/// other order left a journal without its tail, which no later command
/// could load.
#[test]
fn a_crash_while_cleaning_up_takes_the_journal_first() {
    let tmp = TempDir::new().unwrap();
    let archive = half_extracted(tmp.path());
    let [journal, tail] = side_files(&archive);
    let run = extract_here(&archive, &[("HATCHZIP_CRASH_AT", "removed-journal")]);
    assert!(!run.status.success(), "should have crashed in the cleanup");
    // The extraction itself finished; only the cleanup was cut short, and
    // every file is out.
    let out = tmp.path().join("game");
    for (name, data) in files() {
        assert_eq!(fs::read(out.join(&name)).unwrap(), data, "{name}");
    }
    assert!(
        !archive.exists(),
        "the archive was fully extracted and cut away"
    );
    assert!(!journal.exists(), "the journal must be the first to go");
    assert!(
        tail.exists(),
        "the tail is never read again once the journal is gone"
    );
}

/// A saved tail past what any index can hold is refused before it is read:
/// journals are read before anything proves where they came from, and
/// loading a huge one would take the memory first. The bound is the same
/// the engine keeps, so the test lowers it through the engine's knob
/// instead of writing a gigabyte.
#[test]
fn a_tail_past_the_index_bound_is_refused_unread() {
    let tmp = TempDir::new().unwrap();
    let archive = zip_of(tmp.path(), "game.zip", &files());
    let out = tmp.path().join("out");
    assert!(!extract(&archive, &out, &crash()).status.success());
    let [journal, tail] = side_files(&archive);

    let run = extract(&archive, &out, &[("HATCHZIP_MAX_TAIL", "16")]);
    let stderr = String::from_utf8_lossy(&run.stderr);
    assert!(!run.status.success());
    assert!(stderr.contains("larger than any saved index"), "{stderr}");
    assert!(journal.exists() && tail.exists(), "nothing was removed");
}

/// A run started through one spelling of the archive's path resumes
/// through another. The record that vouches for the journal is keyed on
/// the archive itself, not on how its folder was written: a shortened
/// form was refused with advice to delete the journal, the only index
/// that could rebuild the archive.
#[test]
fn a_run_resumes_through_another_spelling_of_the_path() {
    let tmp = TempDir::new().unwrap();
    let real = tmp.path().join("real");
    fs::create_dir(&real).unwrap();
    fs::create_dir(tmp.path().join("x")).unwrap();
    let archive = tar_of(&real, "game.tar", &files());

    let shortened = tmp.path().join("x/../real/game.tar");
    assert!(!extract_here(&shortened, &crash()).status.success());
    let out = real.join("game");
    assert!(!out.join("one.txt").exists(), "the run barely started");

    assert_ok(&extract_here(&archive, &[]));
    for (name, data) in files() {
        assert_eq!(fs::read(out.join(&name)).unwrap(), data, "{name}");
    }
    assert_consumed(&archive);
}

/// The same through a symlinked folder, which is how `/tmp` reaches
/// `/private/tmp` on macOS.
#[cfg(unix)]
#[test]
fn a_run_resumes_through_a_symlinked_folder() {
    let tmp = TempDir::new().unwrap();
    let real = tmp.path().join("real");
    fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, tmp.path().join("via")).unwrap();
    let archive = tar_of(&real, "game.tar", &files());

    assert!(
        !extract_here(&tmp.path().join("via/game.tar"), &crash())
            .status
            .success()
    );
    assert_ok(&extract_here(&archive, &[]));
    let out = real.join("game");
    for (name, data) in files() {
        assert_eq!(fs::read(out.join(&name)).unwrap(), data, "{name}");
    }
    assert_consumed(&archive);
}

/// The other direction: a run started in the real folder resumes through a
/// link to it, so the last name stays as written while the folder resolves.
#[cfg(unix)]
#[test]
fn a_run_started_in_the_real_folder_resumes_through_a_link_to_it() {
    let tmp = TempDir::new().unwrap();
    let real = tmp.path().join("real");
    fs::create_dir(&real).unwrap();
    let archive = tar_of(&real, "game.tar", &files());
    assert!(!extract_here(&archive, &crash()).status.success());
    std::os::unix::fs::symlink(&real, tmp.path().join("via")).unwrap();

    assert_ok(&extract_here(&tmp.path().join("via/game.tar"), &[]));
    let out = real.join("game");
    for (name, data) in files() {
        assert_eq!(fs::read(out.join(&name)).unwrap(), data, "{name}");
    }
    assert_consumed(&archive);
}

/// A link at the archive's own name is a different file, whatever it
/// points at. A journal next to it must not take the archive behind it for
/// this one and cut it away.
#[cfg(unix)]
#[test]
fn a_link_at_the_archive_path_is_not_taken_for_the_archive() {
    let tmp = TempDir::new().unwrap();
    let archive = half_extracted(tmp.path());
    let before = fs::read(&archive).unwrap();
    let link = tmp.path().join("link.tar");
    std::os::unix::fs::symlink(&archive, &link).unwrap();
    let [journal, tail] = side_files(&archive);
    let [link_journal, link_tail] = side_files(&link);
    fs::copy(&journal, &link_journal).unwrap();
    fs::copy(&tail, &link_tail).unwrap();
    if folders_file(&archive).exists() {
        fs::copy(folders_file(&archive), folders_file(&link)).unwrap();
    }

    assert_refused(&extract_here(&link, &[]), "does not belong to");
    assert_refused(&restore(&link, None), "does not belong to");
    assert_eq!(fs::read(&archive).unwrap(), before);
    assert!(link_journal.exists());
    assert!(side_files(&archive)[0].exists());
}

/// The record and the journal come from the same run, so the folder is
/// compared as it was written. One spelled through a link was not written
/// by the run the record describes.
#[cfg(unix)]
#[test]
fn a_journal_output_spelled_through_a_link_is_refused() {
    let tmp = TempDir::new().unwrap();
    let archive = half_extracted(tmp.path());
    let before = fs::read(&archive).unwrap();
    std::os::unix::fs::symlink(tmp.path(), tmp.path().join("via")).unwrap();
    let through = tmp.path().join("via").join("game");
    edit_journal(&archive, |j| j["output"] = serde_json::json!(through));

    assert_refused(&extract_here(&archive, &[]), "no record of starting it");
    assert_refused(&restore(&archive, None), "no record of starting it");
    assert_eq!(fs::read(&archive).unwrap(), before);
}

/// A native split set started through one spelling of its `.z01` resumes
/// through another, each segment matched and then named as it was opened.
#[cfg(unix)]
#[test]
fn a_split_set_resumes_through_another_spelling_of_its_path() {
    let tmp = TempDir::new().unwrap();
    let real = tmp.path().join("real");
    fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, tmp.path().join("via")).unwrap();
    let first = split_zip_of(
        &real,
        &files(),
        &Split {
            size: 20_000,
            ..Split::default()
        },
    );
    let through = tmp.path().join("via").join(first.file_name().unwrap());
    assert!(!extract_here(&through, &crash()).status.success());
    assert!(side_files(&first)[0].exists());

    assert_ok(&extract_here(&first, &[]));
    let out = real.join("game");
    assert_tree(&out, &files());
    assert_consumed(&first);
    assert!(split_zip_parts(&first).is_empty(), "segments left");
    assert!(!real.join("game.zip.hatchzip").exists(), "stub left");
}

/// The output folder renamed between a crash and the resume holds the
/// entries already extracted, which the archive no longer has. Making a new
/// folder at the old path would split the extraction in two without a word.
#[test]
fn a_resume_into_a_moved_output_folder_is_refused() {
    let tmp = TempDir::new().unwrap();
    let archive = half_extracted(tmp.path());
    let out = tmp.path().join("game");
    let moved = tmp.path().join("game-renamed");
    fs::rename(&out, &moved).unwrap();
    let journal = fs::read(&side_files(&archive)[0]).unwrap();
    let before = fs::read(&archive).unwrap();

    assert_refused(
        &extract_here(&archive, &[]),
        "If it was moved or renamed, put it back",
    );
    assert!(!out.exists(), "the output folder was made again");
    assert_eq!(fs::read(&archive).unwrap(), before);
    assert_eq!(fs::read(&side_files(&archive)[0]).unwrap(), journal);

    // Put back, the run goes on as if nothing happened.
    fs::rename(&moved, &out).unwrap();
    assert_ok(&extract_here(&archive, &[]));
    for (name, data) in files() {
        assert_eq!(fs::read(out.join(&name)).unwrap(), data, "{name}");
    }
    assert_consumed(&archive);
}

/// A run stopped before its first commit has nothing in the output folder
/// that the archive does not still hold, so a folder that is gone is just
/// made again.
#[test]
fn a_resume_with_nothing_committed_makes_the_folder_again() {
    let tmp = TempDir::new().unwrap();
    let archive = tar_of(tmp.path(), "game.tar", &files());
    let env = [
        ("HATCHZIP_BATCH_ENTRIES", "1"),
        ("HATCHZIP_CRASH_AT", "after-extract"),
    ];
    assert!(!extract_here(&archive, &env).status.success());
    assert!(side_files(&archive)[0].exists());
    let out = tmp.path().join("game");
    fs::remove_dir_all(&out).unwrap();

    assert_ok(&extract_here(&archive, &[]));
    for (name, data) in files() {
        assert_eq!(fs::read(out.join(&name)).unwrap(), data, "{name}");
    }
    assert_consumed(&archive);
}
