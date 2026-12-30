//! Link publication across the renames that put existing files back.
use super::*;
use crate::journal::{Publication, Published, Replace};

fn identity(out: &Path, rel: &Path) -> Result<Option<platform::Identity>> {
    if let Some(via) = link_on_the_way(out, rel) {
        bail!(
            "{} is a link. Move it away and resume extraction",
            out.join(via).display()
        );
    }
    let path = out.join(rel);
    match platform::path_identity(&path) {
        Ok(id) => Ok(Some(id)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("checking {}", path.display())),
    }
}

fn required(out: &Path, rel: &Path) -> Result<platform::Identity> {
    identity(out, rel)?.with_context(|| {
        format!(
            "{} is missing. Put it back and resume extraction",
            out.join(rel).display()
        )
    })
}

pub(super) fn record(out: &Path, links: &[Link], r: &Replace) -> Result<Published> {
    let both: HashSet<_> = r.both.iter().collect();
    let mut files = Published::new();
    let mut reserved = HashSet::new();
    for link in links {
        for rel in std::iter::once(&link.path).chain(link.hard.then_some(&link.target)) {
            if files.contains_key(rel) {
                continue;
            }
            let id = required(out, rel)?;
            let beside = if both.contains(rel) && replace::set_aside_holds(out, rel) {
                let dest = replace::free_name_avoiding(&out.join(rel), |p| reserved.contains(p))?;
                reserved.insert(dest.clone());
                Some(dest.strip_prefix(out)?.to_owned())
            } else {
                None
            };
            files.insert(rel.clone(), Publication { id, beside });
        }
    }
    Ok(files)
}

fn legacy() -> anyhow::Error {
    anyhow!(
        "The journal does not identify the published links. Finish this with the HatchZip version that started it, or use hatchzip restore"
    )
}

pub(super) fn check_legacy(links: &[Link], r: &Replace) -> Result<()> {
    let chosen = |p: &PathBuf| r.both.contains(p) || r.keep.contains(p);
    if links
        .iter()
        .any(|l| chosen(&l.path) || l.hard && chosen(&l.target))
    {
        return Err(legacy());
    }
    Ok(())
}

// The only two possible locations are the recorded names. A rename changes
// ctime, and adding or removing a hard link changes it for every other name.
fn location(out: &Path, rel: &Path, saved: &Publication) -> Result<PathBuf> {
    if let Some(beside) = &saved.beside {
        if let Some(id) = identity(out, beside)? {
            saved.check(beside, id)?;
            return Ok(beside.clone());
        }
        if !replace::set_aside_holds(out, rel) {
            return Ok(beside.clone());
        }
    }
    Ok(rel.to_owned())
}

pub(super) fn recover(journal: &mut Journal, paths: &Paths, out: &Path) -> Result<()> {
    let r = journal.replace.as_ref().ok_or_else(legacy)?;
    for mut link in as_made(&journal.links) {
        let saved = journal.published.get(&link.path).ok_or_else(legacy)?;
        if r.keep.contains(&link.path) && !replace::set_aside_holds(out, &link.path) {
            // Skip deliberately replaced the link with the saved original.
            continue;
        }
        let original = link.path.clone();
        link.path = location(out, &original, saved)?;
        if let Some(id) = identity(out, &link.path)? {
            saved.check(&link.path, id)?;
            continue;
        }
        if link.hard {
            let target = journal.published.get(&link.target).ok_or_else(legacy)?;
            link.target = location(out, &link.target, target)?;
            target.check(&link.target, required(out, &link.target)?)?;
            if !fs::symlink_metadata(out.join(&link.target))
                .with_context(|| format!("checking {}", link.target.display()))?
                .is_file()
            {
                bail!(
                    "{} is no longer a regular file. Put the extracted file back and resume",
                    link.target.display()
                );
            }
        }
        make_final_links(std::slice::from_ref(&link), out, false)?;
        // A fallback copy or a recreated symbolic link gets its own file ID.
        let id = required(out, &link.path)?;
        if saved.check(&link.path, id).is_err() {
            journal.published.get_mut(&original).unwrap().id = id;
            journal.save(paths)?;
        }
    }
    Ok(())
}
