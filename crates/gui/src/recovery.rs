//! Read-only ZIP recovery, separate from a journaled extraction.
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use hatchzip_core::archive::{
    DamageFound, Damaged, DamagedData, MissingVolume, MovedVolume, PasswordNeeded, WrongPassword,
};
use hatchzip_core::salvage::{Loss, Lost, Salvaged, salvage_zip_until};
use hatchzip_core::session;

use crate::task::Task;
use crate::text::{count, plural_count};
use crate::{LossKind, Messages, Phase, RecoveryLine, TaskView};

pub fn offered(path: &Path, error: &anyhow::Error) -> bool {
    if error.is::<MissingVolume>()
        || error.is::<MovedVolume>()
        || error.is::<PasswordNeeded>()
        || error.is::<WrongPassword>()
        || !(error.is::<Damaged>() || error.is::<DamageFound>() || error.is::<DamagedData>())
    {
        return false;
    }
    let Ok((primary, paths)) = session::locate(path) else {
        return false;
    };
    if paths.exists() || !primary.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return false;
    }
    // detect() requires an index. Look for a local ZIP header instead,
    // allowing the split marker before it, as the ZIP opener does.
    let mut head = [0; 30];
    if fs::File::open(primary)
        .and_then(|mut f| f.read_exact(&mut head))
        .is_err()
    {
        return false;
    }
    head.starts_with(b"PK\x03\x04")
        || (matches!(&head[..4], b"PK\x07\x08" | b"PK00") && head[4..].starts_with(b"PK\x03\x04"))
}

pub fn run(path: &Path, keep_free: u64, suffix: &str, stop: &dyn Fn() -> bool) -> Result<Report> {
    let (archive, _) = session::locate(path)?;
    let mut base = session::default_output(&archive).into_os_string();
    base.push(" ");
    base.push(suffix);
    // Reserve the name atomically. Even a previous recovery of this ZIP
    // stays separate, so every file in the result belongs to this run.
    for i in 1u64.. {
        let mut name = base.clone();
        if i > 1 {
            name.push(format!(" ({i})"));
        }
        let out = Path::new(&name);
        match fs::create_dir(out) {
            Ok(()) => return salvage_zip_until(&archive, Some(out), keep_free, stop).map(preview),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| out.display().to_string()),
        }
    }
    unreachable!()
}

pub struct Report {
    pub output: PathBuf,
    files: usize,
    skipped: usize,
    more: usize,
    lines: Vec<RecoveryLine>,
    list: Option<PathBuf>,
    cancelled: bool,
    missing_index: bool,
    mark_failed: bool,
}

// The worker keeps the full report on disk. Only the bounded preview
// crosses to Slint, which translates each row in the current language.
fn preview(done: Salvaged) -> Report {
    const LIMIT: usize = 100;
    let skipped = done
        .lost
        .iter()
        .filter(|l| !matches!(l.why, Loss::Unreadable { .. }))
        .count();
    Report {
        output: done.output,
        files: done.files as usize,
        skipped,
        more: done.lost.len().saturating_sub(LIMIT),
        lines: done.lost.into_iter().take(LIMIT).map(line).collect(),
        list: done.list,
        cancelled: done.cancelled,
        missing_index: !done.cancelled && !done.index_reached,
        mark_failed: done.warning.is_some(),
    }
}

fn line(lost: Lost) -> RecoveryLine {
    let mut row = RecoveryLine {
        unnamed: lost.unnamed,
        ..Default::default()
    };
    let mut name = lost.name.chars().take(256).collect::<String>();
    if name.len() < lost.name.len() {
        name.push('…');
    }
    row.name = name.into();
    row.kind = match lost.why {
        Loss::Cut => LossKind::Cut,
        Loss::Checksum => LossKind::Checksum,
        Loss::Decode => LossKind::Decode,
        Loss::Encrypted => LossKind::Encrypted,
        Loss::Method(method) => {
            row.method = method.into();
            LossKind::Method
        }
        Loss::Name(_) => LossKind::InvalidName,
        Loss::Exists | Loss::PartLeft(_) => LossKind::Taken,
        Loss::Link(_) => LossKind::Link,
        Loss::Unreadable { len } => {
            row.offset = lost.at.to_string().into();
            row.length = len.to_string().into();
            LossKind::Unreadable
        }
    };
    row
}

pub fn localize(view: &mut TaskView, task: &Task, m: &Messages) {
    view.heading = m.invoke_recover_title(task.name().into());
    view.busy = m.invoke_recover_busy();
    if view.phase == Phase::Failed {
        view.reason = view.message.clone();
        view.message = m.invoke_recover_failed();
    }
    let Some(done) = &task.recovery else { return };
    let n = done.files;
    view.message = m.invoke_recovered(plural_count(n), count(n).into());
    if done.cancelled {
        view.message = m.invoke_joined(m.invoke_cancelled_recovery(), view.message.clone());
    }
    if done.mark_failed {
        view.message = m.invoke_joined(view.message.clone(), m.invoke_mark_failed());
    }
    view.damaged_summary = m.invoke_skipped(plural_count(done.skipped), count(done.skipped).into());
    view.recovery_lines = slint::ModelRc::new(slint::VecModel::from(done.lines.clone()));
    if done.more > 0 {
        view.damaged_summary = m.invoke_joined(
            view.damaged_summary.clone(),
            m.invoke_more_lost(plural_count(done.more), count(done.more).into()),
        );
    }
    if done.missing_index {
        view.damaged_where = m.invoke_missing_index();
    }
    if let Some(name) = done.list.as_deref().and_then(Path::file_name) {
        let saved = m.invoke_damaged_list_saved(name.to_string_lossy().as_ref().into());
        view.damaged_where = if view.damaged_where.is_empty() {
            saved
        } else {
            m.invoke_joined(view.damaged_where.clone(), saved)
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_preview_is_limited() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("many.zip");
        let mut zip = zip::ZipWriter::new(fs::File::create(&archive).unwrap());
        for i in 0..105 {
            zip.start_file(
                format!("../outside-{i}"),
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            zip.write_all(b"skipped").unwrap();
        }
        drop(zip.finish().unwrap());
        let report = run(&archive, 0, "(recovered)", &|| false).unwrap();
        assert_eq!(report.skipped, 105);
        assert_eq!(report.lines.len(), 100);
        assert_eq!(report.more, 5);
        let full = fs::read_to_string(report.list.unwrap()).unwrap();
        assert!(full.contains("outside-104"));
        assert!(!dir.path().join("outside-104").exists());
    }

    #[test]
    fn recovery_needs_zip_damage_and_no_extraction_in_progress() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("broken.zip");
        let damage = anyhow::Error::new(Damaged(anyhow::anyhow!("index")));
        fs::write(&archive, [0; 64]).unwrap();
        assert!(!offered(&archive, &damage));
        let mut head = [0; 64];
        head[..4].copy_from_slice(b"PK\x03\x04");
        fs::write(&archive, head).unwrap();
        assert!(offered(&archive, &damage));
        assert!(!offered(&archive, &WrongPassword.into()));
        assert!(!offered(&archive, &PasswordNeeded.into()));
        assert!(!offered(&archive, &anyhow::anyhow!("damaged ZIP")));
        let (_, paths) = session::locate(&archive).unwrap();
        fs::write(paths.journal, b"saved").unwrap();
        assert!(!offered(&archive, &damage));
    }
}
