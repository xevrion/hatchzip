//! Read-only ZIP recovery, separate from a journaled extraction.
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::Path;

use anyhow::{Context, Result};
use hatchzip_core::archive::{
    DamageFound, Damaged, DamagedData, MissingVolume, MovedVolume, PasswordNeeded, WrongPassword,
};
use hatchzip_core::salvage::{Loss, Lost, Salvaged, salvage_zip};
use hatchzip_core::session;

use crate::task::Task;
use crate::text::{count, plural_count};
use crate::{Messages, Phase, TaskView};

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

pub fn run(path: &Path, keep_free: u64, suffix: &str) -> Result<Salvaged> {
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
            Ok(()) => return salvage_zip(&archive, Some(out), keep_free),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| out.display().to_string()),
        }
    }
    unreachable!()
}

fn line(lost: &Lost, m: &Messages) -> String {
    let name = lost.name.as_str().into();
    match &lost.why {
        Loss::Cut => m.invoke_cut(name),
        Loss::Checksum => m.invoke_checksum(name),
        Loss::Decode => m.invoke_decode(name),
        Loss::Encrypted => m.invoke_encrypted(name),
        Loss::Method(method) => m.invoke_method(name, i32::from(*method)),
        Loss::Name(_) => m.invoke_invalid_name(name),
        Loss::Exists | Loss::PartLeft(_) => m.invoke_taken(name),
        Loss::Link(_) => m.invoke_link_failed(name),
        Loss::Unreadable { len } => {
            m.invoke_unreadable(lost.at.to_string().into(), len.to_string().into())
        }
    }
    .to_string()
}

pub fn localize(view: &mut TaskView, task: &Task, m: &Messages) {
    view.heading = m.invoke_recover_title(task.name().into());
    view.busy = m.invoke_recover_busy();
    if view.phase == Phase::Failed {
        view.reason = view.message.clone();
        view.message = m.invoke_recover_failed();
    }
    let Some(done) = &task.recovery else { return };
    let n = done.files as usize;
    view.message = m.invoke_recovered(plural_count(n), count(n).into());
    let skipped = done
        .lost
        .iter()
        .filter(|l| !matches!(l.why, Loss::Unreadable { .. }))
        .count();
    view.damaged_summary = m.invoke_skipped(plural_count(skipped), count(skipped).into());
    view.damaged_list = done
        .lost
        .iter()
        .map(|lost| line(lost, m))
        .collect::<Vec<_>>()
        .join("\n")
        .into();
    if !done.index_reached {
        view.damaged_where = m.invoke_missing_index();
    }
    if let Some(warning) = &done.warning {
        view.warning = warning.as_str().into();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
