//! Entries extracted under another name, where the output's system refuses
//! the archive's own: on Android, a name with `: ? * " | \ < >` or a control
//! character, one ending in a dot, or one too long (`platform::safe_name`). Other systems rename
//! nothing and refuse such names before the archive is touched, as before.
//!
//! The names are chosen once, from every entry of the whole archive, when an
//! extraction begins, and the journal keeps them: a tar no longer lists the
//! entries it has extracted, so choosing again on resume could number a
//! clash differently, and a restore must find each file where it was put.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use anyhow::{Result, bail};

use crate::archive::{Kind, Unit};
use crate::fsutil::fold_name;
use crate::platform;

/// Whether an entry may have `name` as one part of its path: the output
/// takes it as it is, or the platform gives it one the output takes.
pub(crate) fn takes(name: &str) -> bool {
    platform::name_problem(name).is_none() || platform::safe_name(name, 1).is_some()
}

/// For each path in the archive whose last name the output can't hold, the
/// name it gets instead. A path below a renamed folder is not listed unless
/// its own name changes too; [`Renames::path`] maps every folder on the way.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Renames(BTreeMap<PathBuf, String>);

impl Renames {
    /// Names for every entry of `units` that the platform renames. Names in
    /// one folder that the output takes as they are keep them; each renamed
    /// one is numbered `name (2)`, `name (3)` and on, if it would otherwise
    /// be one of them or another renamed one, compared without case, since
    /// shared storage may fold it.
    pub(crate) fn plan(units: &[Unit]) -> Self {
        // Where the platform renames nothing, as on the desktop, there is
        // nothing to look at.
        if platform::safe_name("x.", 1).is_none() {
            return Self::default();
        }
        Self::plan_with(
            units,
            |n| platform::name_problem(n).is_some(),
            platform::safe_name,
        )
    }

    fn plan_with(
        units: &[Unit],
        refused: impl Fn(&str) -> bool,
        safe_name: impl Fn(&str, u32) -> Option<String>,
    ) -> Self {
        let mut children: BTreeMap<PathBuf, BTreeSet<OsString>> = BTreeMap::new();
        let items = units.iter().flat_map(|u| &u.items);
        for path in items.map(|i| i.path.as_path()) {
            let mut parent = PathBuf::new();
            for part in path.iter() {
                children
                    .entry(parent.clone())
                    .or_default()
                    .insert(part.to_os_string());
                parent.push(part);
            }
        }
        let mut names = BTreeMap::new();
        for (parent, inside) in children {
            let lossy = |n: &OsString| n.to_string_lossy().into_owned();
            let refused = |n: &OsString| refused(&lossy(n));
            let mut taken: HashSet<String> = inside
                .iter()
                .filter(|n| !refused(n))
                .map(|n| fold_name(&lossy(n)))
                .collect();
            for name in inside.iter().filter(|n| refused(n)) {
                let mut n = 1;
                let safe = loop {
                    let Some(safe) = safe_name(&lossy(name), n) else {
                        break None;
                    };
                    if taken.insert(fold_name(&safe)) {
                        break Some(safe);
                    }
                    n += 1;
                };
                // Refused when the units are checked.
                let Some(safe) = safe else { continue };
                names.insert(parent.join(name), safe);
            }
        }
        Self(names)
    }

    /// Names a journal recorded. It is a file anyone could have written, so
    /// each must be one plain name for a path of plain names; whether the
    /// output takes it is checked with every other name, once applied.
    pub(crate) fn recorded(pairs: &[(PathBuf, String)]) -> Result<Self> {
        let plain = |p: &Path| {
            p.components().next().is_some()
                && p.components().all(|c| matches!(c, Component::Normal(_)))
        };
        let mut names = BTreeMap::new();
        for (from, to) in pairs {
            if !plain(from) || Path::new(to).components().count() != 1 || !plain(Path::new(to)) {
                bail!("the journal records a name that is not a plain name: '{to}'");
            }
            names.insert(from.clone(), to.clone());
        }
        Ok(Self(names))
    }

    /// What a journal keeps.
    pub(crate) fn pairs(&self) -> Vec<(PathBuf, String)> {
        self.0.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }

    /// How long the journal's list of these is, at most.
    pub(crate) fn json_len(&self) -> u64 {
        self.0
            .iter()
            .map(|(path, name)| {
                let path = serde_json::to_vec(path).map_or(path.as_os_str().len() * 6, |b| b.len());
                (path + name.len() * 6 + 16) as u64
            })
            .sum()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Every renamed entry or folder, as the archive names it and where it
    /// goes, in the archive's order of names.
    pub fn changes(&self) -> impl Iterator<Item = (&Path, PathBuf)> {
        self.0
            .keys()
            .map(|k| (k.as_path(), self.path(k).into_owned()))
    }

    /// Where the entry at `path` goes, relative to the output. A path that
    /// is already the renamed one maps to itself: no renamed name is ever a
    /// name the output refuses, so it is never a key.
    pub fn path<'a>(&self, path: &'a Path) -> Cow<'a, Path> {
        if self.0.is_empty() {
            return Cow::Borrowed(path);
        }
        let mut from = PathBuf::new();
        let mut to = PathBuf::new();
        let mut changed = false;
        for part in path.iter() {
            from.push(part);
            match self.0.get(&from) {
                Some(name) => {
                    to.push(name);
                    changed = true;
                }
                None => to.push(part),
            }
        }
        if changed {
            Cow::Owned(to)
        } else {
            Cow::Borrowed(path)
        }
    }

    /// The archive's path for `path`, a path [`Renames::path`] gave. A
    /// new name is never one a name left as it is has in the same folder,
    /// nor another new one, so each maps back to one name only.
    pub(crate) fn original(&self, path: &Path) -> PathBuf {
        let mut from = PathBuf::new();
        for part in path.iter() {
            let back = self.0.iter().find(|(k, v)| {
                k.parent() == Some(from.as_path()) && Path::new(v.as_str()) == Path::new(part)
            });
            match back {
                Some((k, _)) => from = k.clone(),
                None => from.push(part),
            }
        }
        from
    }

    /// Gives every entry of `units`, and the target of every hard link, the
    /// path it is extracted at.
    pub(crate) fn apply(&self, units: &mut [Unit]) {
        if self.0.is_empty() {
            return;
        }
        for item in units.iter_mut().flat_map(|u| &mut u.items) {
            item.path = self.path(&item.path).into_owned();
            if let Kind::HardLink(target) = &mut item.kind {
                *target = self.path(target).into_owned();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::Item;

    fn units(names: &[&str]) -> Vec<Unit> {
        let items = names
            .iter()
            .map(|n| Item {
                path: PathBuf::from(n),
                size: 1,
                kind: Kind::File,
                mode: None,
                mtime: None,
            })
            .collect();
        vec![Unit {
            start: 0,
            key: 0,
            items,
            encrypted: false,
        }]
    }

    #[test]
    fn plain_names_are_left_alone() {
        let plan = Renames::plan(&units(&["a.txt", "dir/b.txt"]));
        assert!(plan.is_empty());
        assert_eq!(plan.path(Path::new("a.txt")), Path::new("a.txt"));
        // Where the platform renames nothing, a refused name stays as it is,
        // for the check of the units to refuse.
        let none = Renames::plan_with(&units(&["a:b"]), |_| true, |_, _| None);
        assert!(none.is_empty());
    }

    /// With a rule of its own, so it runs the same on every system: `:`
    /// and a trailing dot are refused, and renamed the way Android does.
    #[test]
    fn refused_names_get_numbered_names_without_case_clashes() {
        let refused = |n: &str| n.contains(':') || n.contains('|') || n.ends_with('.');
        let safe = |n: &str, k: u32| {
            let n = n.replace(':', "\u{ff1a}").replace('|', "\u{ff5c}");
            let n = n.trim_end_matches('.');
            Some(match (k, n.rsplit_once('.')) {
                (1, _) => n.to_string(),
                (k, Some((stem, ext))) => format!("{stem} ({k}).{ext}"),
                (k, None) => format!("{n} ({k})"),
            })
        };
        // Not `a:b.txt`: on Windows that is drive `a:`, a path
        // `archive::safe_path` refuses there, so no entry ever has it.
        let mut all = units(&[
            "AB\u{ff1a}C.txt",
            "ab:c.txt",
            "a|b.txt",
            "dir./x.txt",
            "dir./y.txt",
            "dir/z.txt",
        ]);
        let plan = Renames::plan_with(&all, refused, safe);
        plan.apply(&mut all);
        let got: Vec<_> = all[0].items.iter().map(|i| i.path.clone()).collect();
        let want: Vec<PathBuf> = [
            "AB\u{ff1a}C.txt",
            "ab\u{ff1a}c (2).txt",
            "a\u{ff5c}b.txt",
            "dir (2)/x.txt",
            "dir (2)/y.txt",
            "dir/z.txt",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        assert_eq!(got, want);
        for (from, to) in ["ab:c.txt", "dir./x.txt"].iter().zip([&want[1], &want[3]]) {
            assert_eq!(plan.original(to), Path::new(from));
        }
        assert_eq!(
            plan.original(Path::new("dir/z.txt")),
            Path::new("dir/z.txt")
        );
        // Applying again changes nothing, and a journal gives the same map.
        assert_eq!(plan.path(&want[1]), want[1]);
        assert_eq!(Renames::recorded(&plan.pairs()).unwrap(), plan);
    }

    #[test]
    fn a_recorded_name_must_be_one_plain_name() {
        for to in ["a/b", "..", "", "/x"] {
            assert!(
                Renames::recorded(&[("a:b".into(), to.into())]).is_err(),
                "{to}"
            );
        }
        assert!(Renames::recorded(&[("../a:b".into(), "x".into())]).is_err());
    }
}
