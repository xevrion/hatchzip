//! The service drives the batch loop on its IO dispatcher. Each detached
//! descriptor has exactly one owner even when a later open fails.
use super::*;
use anyhow::bail;
use hatchzip_core::pack::remove::held::{Pack, Request};
use serde_json::{Value, json};

pub(super) struct Active {
    pack: Pack,
    batch: Vec<(String, File)>,
}

impl Bridge {
    pub fn pack(&self, operation: &str, arg: &str, file: Option<File>) -> BridgeResult<Value> {
        if let Some(f) = &file {
            check_descriptor(f)?;
        }
        core(self.dispatch_pack(operation, arg, file))
    }

    fn dispatch_pack(&self, operation: &str, arg: &str, file: Option<File>) -> Result<Value> {
        match operation {
            "packTail" => return Ok(json!(serde_json::from_str::<Request>(arg)?.tail()?)),
            "packHash" => {
                let (_, size, prefix): (String, u64, u64) = serde_json::from_str(arg)?;
                return Ok(json!(hatchzip_core::pack::remove::held::source_hash(
                    &file.context("missing source descriptor")?,
                    size,
                    prefix
                )?));
            }
            "packPlan" => return Ok(json!(serde_json::from_str::<Request>(arg)?.plan()?)),
            "packPause" => {
                self.pause_pack.store(true, Ordering::Relaxed);
                return Ok(Value::Null);
            }
            _ => {}
        }
        let mut slot = lock(&self.packing);
        match operation {
            "packStart" | "packSettle" => {
                if slot.is_some() {
                    bail!("A pack is already running");
                }
                self.pause_pack.store(false, Ordering::Relaxed);
                let request = serde_json::from_str::<Request>(arg)?;
                let pack = request.start(operation == "packSettle")?;
                *slot = Some(Active {
                    pack,
                    batch: vec![],
                });
                return Ok(Value::Null);
            }
            "packClose" => {
                *slot = None;
                return Ok(Value::Null);
            }
            "packFinish" | "packRestore" => {
                let active = slot.take().context("no current pack")?;
                let into = (operation == "packRestore").then(|| Path::new(arg));
                return Ok(json!(active.pack.finish(into, &self.pause_pack)?));
            }
            _ => {}
        }
        let active = slot.as_mut().context("no current pack")?;
        let pack = &mut active.pack;
        match operation {
            "packNeeds" => Ok(json!({"names":pack.needs()?,"report":pack.report()})),
            "packFeed" => {
                active
                    .batch
                    .push((arg.to_owned(), file.context("missing source descriptor")?));
                Ok(Value::Null)
            }
            "packRemovable" => {
                pack.feed(std::mem::take(&mut active.batch), &self.pause_pack)?;
                Ok(json!(pack.removable()))
            }
            "packMatches" => Ok(json!(
                pack.matches(arg, &file.context("reopen the document first")?)?
            )),
            "packRemoved" => {
                pack.removed(serde_json::from_str(arg)?)?;
                Ok(Value::Null)
            }
            _ => bail!("Unknown pack operation"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, SeekFrom};

    fn request(dir: &Path, remove: bool) -> Value {
        let source = dir.join("Camera");
        fs::create_dir(&source).unwrap();
        let path = source.join("a.jpg");
        fs::write(&path, b"original photo").unwrap();
        let m = path.metadata().unwrap();
        json!({"id":"12345678901234567890123456789012","source":source,"archive":dir.join("Camera.zip"),
        "compress":!remove,"remove":remove,"resume":false,"documents":[{
            "name":"a.jpg","directory":false,"present":true,"size":m.len(),"inode":m.ino(),
            "modified":m.mtime()*1000+m.mtime_nsec()/1_000_000
        }]})
    }

    fn feed(b: &Bridge, src: &Path) -> Value {
        let names = b.pack("packNeeds", "", None).unwrap();
        assert_eq!(names["names"], json!(["a.jpg"]));
        let mut provider = File::open(src).unwrap();
        provider.seek(SeekFrom::Start(4)).unwrap();
        b.pack("packFeed", "a.jpg", Some(provider.try_clone().unwrap()))
            .unwrap();
        let names = b.pack("packRemovable", "", None).unwrap();
        assert_eq!(provider.stream_position().unwrap(), 4);
        names
    }

    #[test]
    fn committed_sources_are_compared_again_and_replacements_stay() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let src = dir.join("Camera/a.jpg");
        let mut req = request(dir, true);
        let b = Bridge::new(dir.join("state"));
        b.pack("packStart", &req.to_string(), None).unwrap();
        assert_eq!(feed(&b, &src), json!(["a.jpg"]));
        assert!(dir.join("Camera.zip.hatchzip-pack").is_file());
        assert!(!dir.join("Camera.zip").exists());
        drop(b);
        req["resume"] = json!(true);
        let b = Bridge::new(dir.join("state"));
        b.pack("packStart", &req.to_string(), None).unwrap();
        assert_eq!(feed(&b, &src), json!(["a.jpg"]));
        let matches = || {
            b.pack("packMatches", "a.jpg", Some(File::open(&src).unwrap()))
                .unwrap()
        };
        assert_eq!(matches(), true);
        fs::rename(&src, dir.join("old")).unwrap();
        fs::write(&src, b"original photo").unwrap();
        assert_eq!(matches(), false);
        b.pack("packRemoved", r#"["changed"]"#, None).unwrap();
        let report = b.pack("packFinish", "", None).unwrap();
        assert_eq!(report["kept"], json!([["a.jpg", "changed"]]));
        assert!(src.exists());
        check_zip(dir);
    }

    fn check_zip(dir: &Path) {
        let mut zip = zip::ZipArchive::new(File::open(dir.join("Camera.zip")).unwrap()).unwrap();
        let mut data = vec![];
        zip.by_name("a.jpg")
            .unwrap()
            .read_to_end(&mut data)
            .unwrap();
        assert_eq!(data, b"original photo");
    }

    #[test]
    fn keep_sources_never_offers_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let req = request(dir, false);
        let b = Bridge::new(dir.join("state"));
        b.pack("packPlan", &req.to_string(), None).unwrap();
        assert!(!dir.join("Camera.zip.hatchzip-packing").exists());
        b.pack("packStart", &req.to_string(), None).unwrap();
        assert_eq!(feed(&b, &dir.join("Camera/a.jpg")), json!([]));
        b.pack("packFinish", "", None).unwrap();
        check_zip(dir);
    }

    #[test]
    fn restore_after_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let src = dir.join("Camera/a.jpg");
        let mut req = request(dir, true);
        let b = Bridge::new(dir.join("state"));
        b.pack("packStart", &req.to_string(), None).unwrap();
        assert_eq!(feed(&b, &src), json!(["a.jpg"]));
        assert_eq!(
            b.pack("packMatches", "a.jpg", Some(File::open(&src).unwrap()))
                .unwrap(),
            true
        );
        fs::remove_file(&src).unwrap();
        b.pack("packRemoved", "[null]", None).unwrap();
        b.pack("packClose", "", None).unwrap();
        req["resume"] = json!(true);
        req["documents"][0]["present"] = json!(false);
        b.pack("packSettle", &req.to_string(), None).unwrap();
        b.pack("packRestore", dir.join("Camera").to_str().unwrap(), None)
            .unwrap();
        assert_eq!(fs::read(src).unwrap(), b"original photo");
    }

    #[test]
    fn settle_without_the_source_tree() {
        for restore in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let mut req = request(dir, true);
            let b = Bridge::new(dir.join("state"));
            b.pack("packStart", &req.to_string(), None).unwrap();
            feed(&b, &dir.join("Camera/a.jpg"));
            b.pack("packClose", "", None).unwrap();
            fs::rename(dir.join("Camera"), dir.join("unavailable")).unwrap();
            req["resume"] = json!(true);
            req["unlisted"] = json!(true);
            b.pack("packSettle", &req.to_string(), None).unwrap();
            if restore {
                let out = dir.join("restored");
                b.pack("packRestore", out.to_str().unwrap(), None).unwrap();
                assert_eq!(fs::read(out.join("a.jpg")).unwrap(), b"original photo");
            } else {
                b.pack("packFinish", "", None).unwrap();
                check_zip(dir);
            }
        }
    }

    #[test]
    fn a_saved_listing_cannot_authorize_cutting_an_unexplained_tail() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut req = request(dir, true);
        let b = Bridge::new(dir.join("state"));
        let journal = dir.join("Camera.zip.hatchzip-pack");
        let work = dir.join("Camera.zip.hatchzip-packing");
        let src = dir.join("Camera/a.jpg");
        b.pack("packStart", &req.to_string(), None).unwrap();
        let stale = fs::read(&journal).unwrap();
        feed(&b, &src);
        fs::remove_file(src).unwrap();
        b.pack("packClose", "", None).unwrap();
        let only_copy = fs::read(&work).unwrap();
        fs::write(&journal, stale).unwrap();
        req["resume"] = json!(true);
        req["unlisted"] = json!(true);
        assert!(b.pack("packSettle", &req.to_string(), None).is_err());
        assert_eq!(fs::read(work).unwrap(), only_copy);
    }

    #[test]
    fn restore_counts_numbered_copies() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let src = dir.join("Camera/a.jpg");
        let req = request(dir, false);
        let b = Bridge::new(dir.join("state"));
        b.pack("packStart", &req.to_string(), None).unwrap();
        feed(&b, &src);
        fs::write(&src, b"new photo").unwrap();
        let report = b
            .pack("packRestore", dir.join("Camera").to_str().unwrap(), None)
            .unwrap();
        assert_eq!(report["both"], 1);
        assert_eq!(fs::read(src).unwrap(), b"new photo");
    }

    #[test]
    fn a_corrupt_committed_entry_stops_before_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let src = dir.join("Camera/a.jpg");
        let mut req = request(dir, true);
        let b = Bridge::new(dir.join("state"));
        b.pack("packStart", &req.to_string(), None).unwrap();
        feed(&b, &src);
        let work = dir.join("Camera.zip.hatchzip-packing");
        let mut bytes = fs::read(&work).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(&work, bytes).unwrap();
        assert!(
            b.pack("packMatches", "a.jpg", Some(File::open(&src).unwrap()))
                .is_err()
        );
        b.pack("packClose", "", None).unwrap();
        req["resume"] = json!(true);
        assert!(
            b.pack("packStart", &req.to_string(), None)
                .unwrap_err()
                .message
                .contains("a.jpg")
        );
        assert_eq!(fs::read(src).unwrap(), b"original photo");
    }

    #[test]
    fn journal_must_still_be_ours_at_commit() {
        for change in ["replace", "truncate", "rewrite"] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let req = request(dir, true);
            let src = dir.join("Camera/a.jpg");
            let b = Bridge::new(dir.join("state"));
            b.pack("packStart", &req.to_string(), None).unwrap();
            let path = dir.join("Camera.zip.hatchzip-pack");
            let modified = path.metadata().unwrap().modified().unwrap();
            let mut bytes = fs::read(&path).unwrap();
            match change {
                "replace" => fs::rename(&path, dir.join("old")).unwrap(),
                "truncate" => bytes.clear(),
                _ => *bytes.last_mut().unwrap() ^= 1,
            }
            fs::write(&path, &bytes).unwrap();
            File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(modified)
                .unwrap();
            b.pack("packFeed", "a.jpg", Some(File::open(&src).unwrap()))
                .unwrap();
            assert!(b.pack("packRemovable", "", None).is_err(), "{change}");
            assert_eq!(fs::read(path).unwrap(), bytes);
            assert_eq!(fs::read(src).unwrap(), b"original photo");
        }
    }

    #[test]
    fn never_cut_a_replacement_even_with_the_same_prefix() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut req = request(dir, true);
        let b = Bridge::new(dir.join("state"));
        b.pack("packStart", &req.to_string(), None).unwrap();
        feed(&b, &dir.join("Camera/a.jpg"));
        b.pack("packClose", "", None).unwrap();
        let work = dir.join("Camera.zip.hatchzip-packing");
        let mut replacement = fs::read(&work).unwrap();
        replacement.resize(1000, 42);
        fs::rename(&work, dir.join("old")).unwrap();
        fs::write(&work, &replacement).unwrap();
        req["resume"] = json!(true);
        assert!(b.pack("packStart", &req.to_string(), None).is_err());
        assert_eq!(fs::read(work).unwrap(), replacement);
    }

    #[test]
    fn damage_after_removal_prevents_finish_and_resume() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut req = request(dir, true);
        let src = dir.join("Camera/a.jpg");
        let b = Bridge::new(dir.join("state"));
        b.pack("packStart", &req.to_string(), None).unwrap();
        assert_eq!(feed(&b, &src), json!(["a.jpg"]));
        fs::remove_file(src).unwrap();
        b.pack("packRemoved", "[null]", None).unwrap();
        let work = dir.join("Camera.zip.hatchzip-packing");
        let mut bytes = fs::read(&work).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(&work, &bytes).unwrap();
        req["resume"] = json!(true);
        req["documents"][0]["present"] = json!(false);
        for op in ["packFinish", "packStart", "packSettle"] {
            assert!(
                b.pack(op, &req.to_string(), None)
                    .unwrap_err()
                    .message
                    .contains("a.jpg")
            );
            assert!(dir.join("Camera.zip.hatchzip-pack").is_file());
            assert_eq!(fs::read(&work).unwrap(), bytes);
        }
    }

    #[test]
    fn selection_identity_matters_even_before_first_feed() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let req = request(dir, true);
        let src = dir.join("Camera/a.jpg");
        let modified = src.metadata().unwrap().modified().unwrap();
        fs::rename(&src, dir.join("old")).unwrap();
        fs::write(&src, b"different shot").unwrap();
        File::options()
            .write(true)
            .open(&src)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let b = Bridge::new(dir.join("state"));
        b.pack("packStart", &req.to_string(), None).unwrap();
        assert_eq!(feed(&b, &src), json!([]));
        assert_eq!(
            b.pack("packNeeds", "", None).unwrap()["report"]["kept"],
            json!([["a.jpg", "changed"]])
        );
        assert!(src.exists());
    }

    #[test]
    fn selection_alone_cannot_settle_and_temp_is_never_claimed() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut req = request(dir, true);
        let b = Bridge::new(dir.join("state"));
        let path = dir.join("Camera.zip.hatchzip-pack.tmp");
        fs::write(&path, b"unrelated").unwrap();
        assert!(b.pack("packSettle", &req.to_string(), None).is_err());
        req["resume"] = json!(true);
        assert!(b.pack("packStart", &req.to_string(), None).is_err());
        assert!(!dir.join("Camera.zip.hatchzip-packing").exists());
        req["resume"] = json!(false);
        b.pack("packStart", &req.to_string(), None).unwrap();
        assert_eq!(fs::read(path).unwrap(), b"unrelated");
    }

    #[test]
    fn finish_here_does_not_request_or_remove_the_remaining_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut req = request(dir, true);
        let src = dir.join("Camera/a.jpg");
        let b = Bridge::new(dir.join("state"));
        b.pack("packStart", &req.to_string(), None).unwrap();
        feed(&b, &src);
        b.pack("packClose", "", None).unwrap();
        req["resume"] = json!(true);
        b.pack("packSettle", &req.to_string(), None).unwrap();
        assert_eq!(b.pack("packNeeds", "", None).unwrap()["names"], json!([]));
        b.pack("packFinish", "", None).unwrap();
        check_zip(dir);
        assert_eq!(fs::read(src).unwrap(), b"original photo");
    }

    #[test]
    fn rollback_with_a_new_photo_at_the_same_name_never_cuts_the_only_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut req = request(dir, true);
        let b = Bridge::new(dir.join("state"));
        let journal = dir.join("Camera.zip.hatchzip-pack");
        let work = dir.join("Camera.zip.hatchzip-packing");
        let src = dir.join("Camera/a.jpg");
        b.pack("packStart", &req.to_string(), None).unwrap();
        let stale = fs::read(&journal).unwrap();
        feed(&b, &src);
        fs::remove_file(&src).unwrap();
        b.pack("packRemoved", "[null]", None).unwrap();
        b.pack("packClose", "", None).unwrap();
        let only_copy = fs::read(&work).unwrap();
        fs::write(&journal, stale).unwrap();
        fs::write(&src, b"a new photo").unwrap();
        req["resume"] = json!(true);
        for op in ["packStart", "packSettle"] {
            assert!(b.pack(op, &req.to_string(), None).is_err());
            assert_eq!(fs::read(&work).unwrap(), only_copy);
            assert_eq!(fs::read(&src).unwrap(), b"a new photo");
        }
    }

    #[cfg(debug_assertions)]
    fn interrupted_finish(restore: bool, test: &str) -> (tempfile::TempDir, Value) {
        use std::os::unix::process::ExitStatusExt;
        const CHILD: &str = "HATCHZIP_INTERRUPTED_FINISH";
        if let Ok(arg) = std::env::var(CHILD) {
            let dir = std::env::current_dir().unwrap();
            let b = Bridge::new(dir.join("state"));
            b.pack("packSettle", &arg, None).unwrap();
            b.pack(
                if restore { "packRestore" } else { "packFinish" },
                dir.join("restored").to_str().unwrap(),
                None,
            )
            .unwrap();
            panic!("missed the crash point");
        }
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut req = request(dir, true);
        let b = Bridge::new(dir.join("state"));
        let src = dir.join("Camera/a.jpg");
        b.pack("packStart", &req.to_string(), None).unwrap();
        fs::copy(dir.join("Camera.zip.hatchzip-pack"), dir.join("initial")).unwrap();
        feed(&b, &src);
        fs::remove_file(&src).unwrap();
        b.pack("packRemoved", "[null]", None).unwrap();
        b.pack("packClose", "", None).unwrap();
        req["resume"] = json!(true);
        req["documents"][0]["present"] = json!(false);
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg(format!("bridge::pack::tests::{test}"))
            .arg("--exact")
            .current_dir(dir)
            .env(CHILD, req.to_string())
            .env(
                "HATCHZIP_CRASH_AT",
                if restore {
                    "pack-restore-marked"
                } else {
                    "pack-after-done"
                },
            )
            .status()
            .unwrap();
        assert_eq!(status.signal(), Some(libc::SIGABRT));
        (tmp, req)
    }

    #[test]
    #[cfg(debug_assertions)]
    fn marked_restore_refuses_another_valid_zip() {
        let (tmp, req) = interrupted_finish(true, "marked_restore_refuses_another_valid_zip");
        let dir = tmp.path();
        let work = dir.join("Camera.zip.hatchzip-packing");
        let out = dir.join("restored");
        let b = Bridge::new(dir.join("state"));
        let mut bytes = fs::read(&work).unwrap();
        let start = bytes
            .windows(14)
            .position(|w| w == b"original photo")
            .unwrap();
        bytes[start..start + 14].copy_from_slice(b"different shot");
        let crc = crc32fast::hash(b"different shot").to_le_bytes();
        bytes[14..18].copy_from_slice(&crc);
        let index = bytes.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
        bytes[index + 16..index + 20].copy_from_slice(&crc);
        fs::rename(&work, dir.join("old")).unwrap();
        fs::write(&work, &bytes).unwrap();
        let restore = || {
            b.pack("packSettle", &req.to_string(), None)
                .and_then(|_| b.pack("packRestore", out.to_str().unwrap(), None))
        };
        assert!(restore().is_err());
        assert_eq!(fs::read(&work).unwrap(), bytes);
        assert!(!out.join("a.jpg").exists());
        fs::rename(dir.join("old"), &work).unwrap();
        // Overwriting the original in place preserves its file number.
        let original = fs::read(&work).unwrap();
        fs::write(&work, &bytes).unwrap();
        assert!(restore().is_err());
        assert_eq!(fs::read(&work).unwrap(), bytes);
        fs::write(&work, original).unwrap();
        restore().unwrap();
        assert_eq!(fs::read(out.join("a.jpg")).unwrap(), b"original photo");
    }

    #[test]
    #[cfg(debug_assertions)]
    fn finish_rechecks_the_completed_index() {
        let (tmp, req) = interrupted_finish(false, "finish_rechecks_the_completed_index");
        let dir = tmp.path();
        let work = dir.join("Camera.zip.hatchzip-packing");
        let b = Bridge::new(dir.join("state"));
        let mut bytes = fs::read(&work).unwrap();
        let index = bytes.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
        bytes[index] = 0;
        fs::write(&work, &bytes).unwrap();
        assert!(
            b.pack("packSettle", &req.to_string(), None)
                .and_then(|_| b.pack("packFinish", "", None))
                .is_err()
        );
        assert!(dir.join("Camera.zip.hatchzip-pack").is_file());
        assert_eq!(fs::read(&work).unwrap(), bytes);
        assert!(!dir.join("Camera.zip").exists());
        bytes[index] = b'P';
        fs::write(&work, bytes).unwrap();
        b.pack("packSettle", &req.to_string(), None).unwrap();
        b.pack("packFinish", "", None).unwrap();
        check_zip(dir);
    }

    #[test]
    fn a_damaged_header_does_not_end_a_tail_walk() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut req = request(dir, true);
        let b = Bridge::new(dir.join("state"));
        let journal = dir.join("Camera.zip.hatchzip-pack");
        let work = dir.join("Camera.zip.hatchzip-packing");
        let src = dir.join("Camera/a.jpg");
        b.pack("packStart", &req.to_string(), None).unwrap();
        let initial = fs::read(&journal).unwrap();
        feed(&b, &src);
        fs::remove_file(src).unwrap();
        b.pack("packRemoved", "[null]", None).unwrap();
        b.pack("packClose", "", None).unwrap();
        fs::write(&journal, &initial).unwrap();
        let mut bytes = fs::read(&work).unwrap();
        bytes[0] ^= 1;
        fs::write(&work, &bytes).unwrap();
        req["resume"] = json!(true);
        req["documents"][0]["present"] = json!(false);
        assert!(b.pack("packSettle", &req.to_string(), None).is_err());
        assert_eq!(fs::read(work).unwrap(), bytes);
        assert_eq!(fs::read(journal).unwrap(), initial);
    }

    #[test]
    fn a_matching_file_number_and_time_cannot_confirm_different_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut req = request(dir, true);
        let b = Bridge::new(dir.join("state"));
        let journal = dir.join("Camera.zip.hatchzip-pack");
        let work = dir.join("Camera.zip.hatchzip-packing");
        let src = dir.join("Camera/a.jpg");
        let alias = dir.join("alias");
        fs::hard_link(&src, &alias).unwrap();
        let time = src.metadata().unwrap().modified().unwrap();
        b.pack("packStart", &req.to_string(), None).unwrap();
        let initial = fs::read(&journal).unwrap();
        feed(&b, &src);
        fs::remove_file(&src).unwrap();
        b.pack("packRemoved", "[null]", None).unwrap();
        b.pack("packClose", "", None).unwrap();
        fs::rename(alias, &src).unwrap();
        fs::write(&src, b"different shot").unwrap();
        File::options()
            .write(true)
            .open(&src)
            .unwrap()
            .set_modified(time)
            .unwrap();
        fs::write(&journal, &initial).unwrap();
        let bytes = fs::read(&work).unwrap();
        req["resume"] = json!(true);
        req["documents"][0]["confirmed"] = json!(true);
        assert!(b.pack("packStart", &req.to_string(), None).is_err());
        assert_eq!(fs::read(work).unwrap(), bytes);
        assert_eq!(fs::read(journal).unwrap(), initial);
    }

    #[test]
    #[cfg(debug_assertions)]
    fn restore_checks_the_journal_again_after_settle() {
        let (tmp, req) = interrupted_finish(false, "restore_checks_the_journal_again_after_settle");
        let dir = tmp.path();
        let b = Bridge::new(dir.join("state"));
        let journal = dir.join("Camera.zip.hatchzip-pack");
        let work = dir.join("Camera.zip.hatchzip-packing");
        let bytes = fs::read(&work).unwrap();
        b.pack("packSettle", &req.to_string(), None).unwrap();
        let initial = fs::read(dir.join("initial")).unwrap();
        fs::write(&journal, &initial).unwrap();
        fs::write(dir.join("Camera/a.jpg"), b"new photo").unwrap();
        assert!(
            b.pack("packRestore", dir.join("Camera").to_str().unwrap(), None)
                .is_err()
        );
        assert_eq!(fs::read(work).unwrap(), bytes);
        assert_eq!(fs::read(journal).unwrap(), initial);
    }

    #[test]
    #[cfg(debug_assertions)]
    fn killed_during_a_held_batch() {
        use std::os::unix::process::ExitStatusExt;
        const CHILD: &str = "HATCHZIP_HELD_PACK_REQUEST";
        if let Ok(arg) = std::env::var(CHILD) {
            let dir = std::env::current_dir().unwrap();
            let b = Bridge::new(dir.join("state"));
            b.pack("packStart", &arg, None).unwrap();
            feed(&b, &dir.join("Camera/a.jpg"));
            panic!("missed the crash point");
        }
        for point in [
            "partial",
            "pack-before-patch",
            "pack-after-compress",
            "pack-after-flush",
            "pack-after-verify",
            "pack-checkpoint-prepared",
            "pack-torn-record",
            "pack-checkpoint-written",
            "pack-after-journal",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            let src = dir.join("Camera/a.jpg");
            let mut req = request(dir, true);
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("bridge::pack::tests::killed_during_a_held_batch")
                .arg("--exact")
                .current_dir(dir)
                .env(CHILD, req.to_string())
                .env(
                    "HATCHZIP_CRASH_AT",
                    if point == "partial" {
                        "pack-before-patch"
                    } else {
                        point
                    },
                )
                .status()
                .unwrap();
            assert_eq!(status.signal(), Some(libc::SIGABRT), "{point}");
            assert_eq!(fs::read(&src).unwrap(), b"original photo");
            assert_eq!(
                src.metadata().unwrap().ino(),
                req["documents"][0]["inode"].as_u64().unwrap()
            );
            req["documents"][0]["confirmed"] = json!(true);
            req["resume"] = json!(true);
            let b = Bridge::new(dir.join("state"));
            if point == "partial" {
                let f = File::options()
                    .write(true)
                    .open(dir.join("Camera.zip.hatchzip-packing"))
                    .unwrap();
                f.set_len(f.metadata().unwrap().len() - 6).unwrap();
            }
            let tail = b.pack("packTail", &req.to_string(), None).unwrap();
            if point == "partial" {
                assert_eq!(tail, json!([["a.jpg", 14, 8]]));
            }
            if !tail.as_array().unwrap().is_empty() {
                assert_eq!(tail[0][0], "a.jpg");
                // A fresh descriptor for the same inode and size still
                // has to match the data that would be dropped.
                let work = dir.join("Camera.zip.hatchzip-packing");
                let bytes = fs::read(&work).unwrap();
                let time = src.metadata().unwrap().modified().unwrap();
                let replace = |data: &[u8]| {
                    fs::write(&src, data).unwrap();
                    File::options()
                        .write(true)
                        .open(&src)
                        .unwrap()
                        .set_modified(time)
                        .unwrap();
                };
                replace(b"different shot");
                req["hashes"]["a.jpg"] = b
                    .pack(
                        "packHash",
                        &tail[0].to_string(),
                        Some(File::open(&src).unwrap()),
                    )
                    .unwrap();
                assert!(b.pack("packStart", &req.to_string(), None).is_err());
                assert_eq!(fs::read(work).unwrap(), bytes);
                replace(b"original photo");
                req["hashes"]["a.jpg"] = b
                    .pack(
                        "packHash",
                        &tail[0].to_string(),
                        Some(File::open(&src).unwrap()),
                    )
                    .unwrap();
            }
            b.pack("packStart", &req.to_string(), None).unwrap();
            assert_eq!(feed(&b, &src), json!(["a.jpg"]));
            assert_eq!(
                b.pack("packMatches", "a.jpg", Some(File::open(&src).unwrap()))
                    .unwrap(),
                true
            );
            fs::remove_file(&src).unwrap();
            b.pack("packRemoved", "[null]", None).unwrap();
            b.pack("packFinish", "", None).unwrap();
            check_zip(dir);
        }
    }
}
