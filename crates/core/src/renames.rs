//! Entries extracted under another name:
//!
//! - On Android, names shared storage refuses (`: ? * " | \ < >`, control
//!   characters, trailing dots, or names over 255 bytes) are renamed
//!   automatically (`platform::safe_name`).
//! - On any system, opting in (`--rename-trailing`) replaces trailing spaces
//!   and dots in each path component with `_`, refusing any clash before the
//!   archive is touched.
//!
//! The names are chosen once, from every entry of the whole archive, when an
//! extraction begins, and the journal keeps them: a tar no longer lists the
//! entries it has extracted, so choosing again on resume could change them,
//! and a restore must find each file where it was put.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use anyhow::{Result, anyhow, bail};

use crate::archive::{Kind, NameRefused, Unit};
use crate::fsutil::fold_name;
use crate::{one_line, platform};

/// Which names [`crate::archive::zip`] lets past its Windows component check
/// so [`Renames`] can map them before [`crate::engine::check_units`] checks
/// every resulting name.
#[derive(Clone, Copy)]
pub(crate) enum RenameRule<'a> {
    /// Only what the platform renames on its own (Android).
    Default,
    /// Trailing spaces and dots in each path component will become `_`.
    Trailing,
    /// Resuming or restoring with names a journal recorded.
    Recorded(&'a Renames),
}

impl RenameRule<'_> {
    /// Whether every component of `path` is one this system can create once
    /// the rule is applied.
    pub(crate) fn accepts(self, path: &Path) -> bool {
        match self {
            Self::Default => path.iter().all(|part| takes(&part.to_string_lossy())),
            Self::Trailing => path
                .iter()
                .all(|part| takes_with(&part.to_string_lossy(), true)),
            Self::Recorded(recorded) => recorded
                .path(path)
                .iter()
                .all(|part| takes(&part.to_string_lossy())),
        }
    }
}

/// Replaces each trailing space or dot in `name` with `_`, returning
/// `Some(renamed)` when at least one character changed. Replacing each
/// trailing character keeps the byte and UTF-16 length unchanged and keeps
/// names like `dir ` and `dir  ` apart.
pub(crate) fn rename_trailing(name: &str) -> Option<String> {
    let trimmed = name.trim_end_matches([' ', '.']);
    let trailing = name.len() - trimmed.len();
    if trailing == 0 {
        return None;
    }
    let mut out = String::with_capacity(name.len());
    out.push_str(trimmed);
    for _ in 0..trailing {
        out.push('_');
    }
    Some(out)
}

/// Whether any component of `path` ends in a space or a dot.
pub(crate) fn has_trailing(path: &Path) -> bool {
    path.iter().any(|part| {
        let s = part.to_string_lossy();
        s.ends_with(' ') || s.ends_with('.')
    })
}

/// Whether an entry may have `name` as one part of its path: the output
/// takes it as it is, or the platform gives it one the output takes.
pub(crate) fn takes(name: &str) -> bool {
    platform::name_problem(name).is_none() || platform::safe_name(name, 1).is_some()
}

/// [`takes`], also accepting a component whose trailing spaces and dots
/// become `_` when `rename_trailing` is enabled.
pub(crate) fn takes_with(name: &str, rename_trailing: bool) -> bool {
    takes(name)
        || (rename_trailing && self::rename_trailing(name).is_some_and(|renamed| takes(&renamed)))
}

/// Returns the first platform refusal reason for `path` once `rule` is
/// applied, paired with whether passing `--rename-trailing` would clear
/// every component of `path`.
pub(crate) fn path_problem(path: &Path, rule: RenameRule<'_>) -> Option<(&'static str, bool)> {
    path_problem_with(path, rule, platform::name_problem)
}

pub(crate) fn path_problem_with(
    path: &Path,
    rule: RenameRule<'_>,
    problem: impl Fn(&str) -> Option<&'static str>,
) -> Option<(&'static str, bool)> {
    let effective: Cow<'_, Path> = match rule {
        RenameRule::Default => Cow::Borrowed(path),
        RenameRule::Trailing => {
            let mut out = PathBuf::new();
            for part in path.iter() {
                let s = part.to_string_lossy();
                match rename_trailing(&s) {
                    Some(r) => out.push(r),
                    None => out.push(part),
                }
            }
            Cow::Owned(out)
        }
        RenameRule::Recorded(recorded) => recorded.path(path),
    };
    let why = effective
        .iter()
        .find_map(|part| problem(&part.to_string_lossy()))?;
    let hint = matches!(rule, RenameRule::Default)
        && path.iter().all(|part| {
            let s = part.to_string_lossy();
            problem(&s).is_none()
                || rename_trailing(&s).is_some_and(|renamed| problem(&renamed).is_none())
        });
    Some((why, hint))
}

/// Planned renames together with any case-only pairs introduced by trailing
/// space/dot renaming, which [`crate::engine::CaseClashes`] checks against
/// the destination folder.
pub(crate) struct Planned {
    pub(crate) renames: Renames,
    pub(crate) case_pairs: Vec<(PathBuf, PathBuf)>,
}

/// Maps `path` through `names` without cloning the map.
fn map_with(names: &BTreeMap<PathBuf, String>, path: &Path) -> PathBuf {
    let mut from = PathBuf::new();
    let mut to = PathBuf::new();
    for part in path.iter() {
        from.push(part);
        match names.get(&from) {
            Some(name) => to.push(name),
            None => to.push(part),
        }
    }
    to
}

/// For each path in the archive whose last name the output can't hold, the
/// name it gets instead. A path below a renamed folder is not listed unless
/// its own name changes too; [`Renames::path`] maps every folder on the way.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Renames(BTreeMap<PathBuf, String>);

impl Renames {
    /// Plans renames for `units`: Android's automatic renaming, and when
    /// `rename_trailing` is set, replacing trailing spaces and dots with `_`
    /// while refusing any clash before the archive is touched.
    pub(crate) fn plan_for(units: &[Unit], rename_trailing: bool) -> Result<Planned> {
        if !rename_trailing {
            return Ok(Planned {
                renames: Self::plan(units),
                case_pairs: Vec::new(),
            });
        }
        Self::plan_trailing_with(
            units,
            |n| platform::name_problem(n).is_some(),
            platform::safe_name,
        )
    }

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

    fn plan_trailing_with(
        units: &[Unit],
        refused: impl Fn(&str) -> bool,
        safe_name: impl Fn(&str, u32) -> Option<String>,
    ) -> Result<Planned> {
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
        let platform_renames = safe_name("x.", 1).is_some();

        // BTreeMap compares PathBuf component-wise, so every ancestor folder
        // is visited before its descendants.
        for (parent, inside) in &children {
            let mapped_parent = map_with(&names, parent);
            let mut exact: HashMap<String, (OsString, bool)> = HashMap::new();
            let mut after_trailing: Vec<(OsString, String, bool)> =
                Vec::with_capacity(inside.len());

            for orig in inside {
                let lossy = orig.to_string_lossy();
                let (next, changed) = match rename_trailing(&lossy) {
                    Some(r) => (r, true),
                    None => (lossy.into_owned(), false),
                };
                if let Some((other, other_changed)) = exact.get(&next)
                    && (*other_changed || changed)
                {
                    let a = parent.join(other);
                    let b = parent.join(orig);
                    let dest = mapped_parent.join(&next);
                    let msg = match (*other_changed, changed) {
                        (true, true) => format!(
                            "'{}' and '{}' would both be renamed to '{}'; extraction refused. \
                             The archive was not modified",
                            one_line(&a),
                            one_line(&b),
                            one_line(&dest),
                        ),
                        (true, false) => format!(
                            "'{}' would be renamed to '{}', which already exists in the archive; \
                             extraction refused. The archive was not modified",
                            one_line(&a),
                            one_line(&dest),
                        ),
                        (false, true) => format!(
                            "'{}' would be renamed to '{}', which already exists in the archive; \
                             extraction refused. The archive was not modified",
                            one_line(&b),
                            one_line(&dest),
                        ),
                        (false, false) => unreachable!(),
                    };
                    return Err(NameRefused(anyhow!(msg), None).into());
                }
                exact.insert(next.clone(), (orig.clone(), changed));
                after_trailing.push((orig.clone(), next, changed));
            }

            let mut taken: HashSet<String> = if platform_renames {
                after_trailing
                    .iter()
                    .filter(|(_, next, _)| !refused(next))
                    .map(|(_, next, _)| fold_name(next))
                    .collect()
            } else {
                HashSet::new()
            };

            for (orig, next, changed) in after_trailing {
                if platform_renames && refused(&next) {
                    let mut n = 1;
                    let safe = loop {
                        let Some(safe) = safe_name(&next, n) else {
                            break None;
                        };
                        if taken.insert(fold_name(&safe)) {
                            break Some(safe);
                        }
                        n += 1;
                    };
                    if let Some(safe) = safe {
                        names.insert(parent.join(&orig), safe);
                        continue;
                    }
                }
                if changed {
                    names.insert(parent.join(&orig), next);
                }
            }
        }

        let renames = Self(names);

        // Any two distinct original paths (folders included) that end up
        // differing only in case when at least one was renamed would merge on
        // a case-insensitive filesystem. Feed those pairs to CaseClashes so
        // case-insensitive destinations refuse them before touching the
        // archive, while case-sensitive ones record them in the journal.
        let mut by_folded: BTreeMap<String, Vec<(PathBuf, bool)>> = BTreeMap::new();
        for (parent, inside) in &children {
            for orig in inside {
                let full = parent.join(orig);
                let mapped = renames.path(&full);
                let changed = matches!(mapped, Cow::Owned(_));
                let dest = mapped.into_owned();
                let key = fold_name(&dest.to_string_lossy());
                by_folded.entry(key).or_default().push((dest, changed));
            }
        }
        let mut case_pairs = Vec::new();
        for group in by_folded.values() {
            if group.len() > 1 && group.iter().any(|(_, changed)| *changed) {
                let first = &group[0].0;
                for (other, _) in &group[1..] {
                    if other != first {
                        case_pairs.push((first.clone(), other.clone()));
                    }
                }
            }
        }

        Ok(Planned {
            renames,
            case_pairs,
        })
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

    #[test]
    fn trailing_spaces_and_dots_become_underscores() {
        for (input, want) in [
            ("videos grandes ", Some("videos grandes_")),
            ("file.", Some("file_")),
            ("file..", Some("file__")),
            ("file  ", Some("file__")),
            ("file . ", Some("file___")),
            ("...", Some("___")),
            ("   ", Some("___")),
            (". ", Some("__")),
            (".. ", Some("___")),
            ("caf\u{e9} ", Some("caf\u{e9}_")),
            ("normal.txt", None),
            (".hidden", None),
            ("a b.txt", None),
            ("a.b", None),
        ] {
            assert_eq!(
                rename_trailing(input).as_deref(),
                want,
                "rename_trailing({input:?})"
            );
        }
    }

    /// Reproduces the Windows rejection from issue #914 and verifies the
    /// renamed component passes Windows' own rules while reserved device names
    /// and disallowed characters still stay refused.
    #[test]
    fn windows_name_rules_accept_renamed_trailing_and_refuse_other_invalid_names() {
        assert_eq!(
            platform::windows_name_problem("videos grandes "),
            Some("Windows removes a trailing dot or space from names")
        );
        let renamed = rename_trailing("videos grandes ").unwrap();
        assert_eq!(renamed, "videos grandes_");
        assert_eq!(platform::windows_name_problem(&renamed), None);

        for (bad, still_refused) in [
            ("CON.txt ", true),
            ("NUL.json.", true),
            ("a:b ", true),
            ("what?. ", true),
            ("file.", false),
            ("file.. ", false),
            ("... ", false),
            (". ", false),
            (".. ", false),
        ] {
            assert!(platform::windows_name_problem(bad).is_some(), "{bad:?}");
            let renamed = rename_trailing(bad).unwrap();
            assert_eq!(
                platform::windows_name_problem(&renamed).is_some(),
                still_refused,
                "{bad:?} -> {renamed:?}"
            );
        }
    }

    #[test]
    fn trailing_plan_maps_takeout_paths_and_round_trips_through_journal() {
        let mut all = units(&[
            "Takeout/Google Fotos/videos grandes /C0319.MP4.supplemental-metadata.json",
            "Takeout/Google Fotos/videos grandes /C0319.MP4",
            "Takeout/Google Fotos/notes. /item..",
            "Takeout/Google Fotos/plain/keep.txt",
        ]);
        let planned = Renames::plan_trailing_with(&all, |_| false, |_, _| None).unwrap();
        assert!(planned.case_pairs.is_empty());
        planned.renames.apply(&mut all);
        let got: Vec<_> = all[0].items.iter().map(|i| i.path.clone()).collect();
        let want: Vec<PathBuf> = [
            "Takeout/Google Fotos/videos grandes_/C0319.MP4.supplemental-metadata.json",
            "Takeout/Google Fotos/videos grandes_/C0319.MP4",
            "Takeout/Google Fotos/notes__/item__",
            "Takeout/Google Fotos/plain/keep.txt",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        assert_eq!(got, want);
        // Applying again is a no-op and `original` maps back cleanly.
        assert_eq!(planned.renames.path(&want[0]), want[0]);
        assert_eq!(
            planned.renames.original(&want[2]),
            Path::new("Takeout/Google Fotos/notes. /item..")
        );
        assert_eq!(
            Renames::recorded(&planned.renames.pairs()).unwrap(),
            planned.renames
        );
    }

    #[test]
    fn trailing_plan_refuses_exact_clashes_and_records_case_clashes() {
        for (label, names) in [
            ("file vs underscore", &["foo ", "foo_"][..]),
            ("space vs dot", &["foo ", "foo."][..]),
            ("dirs different files", &["dir /a.txt", "dir_/b.txt"][..]),
            ("dirs space vs dot", &["dir /a.txt", "dir./b.txt"][..]),
            ("file vs dir", &["foo ", "foo_/a.txt"][..]),
            ("nested ancestor", &["a /b /x.txt", "a /b_/y.txt"][..]),
        ] {
            let err = Renames::plan_trailing_with(&units(names), |_| false, |_, _| None)
                .err()
                .unwrap_or_else(|| panic!("{label}: expected clash error"));
            assert!(
                err.is::<NameRefused>(),
                "{label}: expected NameRefused, got {err:?}"
            );
        }

        // Case-only sibling clashes introduced by renaming are recorded for
        // CaseClashes rather than silently merged.
        let planned = Renames::plan_trailing_with(
            &units(&[
                "Foo /a.txt",
                "foo_/b.txt",
                "DIR/sub /x.txt",
                "dir/sub_/y.txt",
            ]),
            |_| false,
            |_, _| None,
        )
        .unwrap();
        assert!(
            planned
                .case_pairs
                .iter()
                .any(|(a, b)| a == Path::new("Foo_") && b == Path::new("foo_")),
            "{:?}",
            planned.case_pairs
        );
        assert!(
            planned
                .case_pairs
                .iter()
                .any(|(a, b)| a == Path::new("DIR/sub_") && b == Path::new("dir/sub_")),
            "{:?}",
            planned.case_pairs
        );
    }

    #[test]
    fn path_problem_reports_unfixable_component_and_gates_hint() {
        let win = platform::windows_name_problem;
        let takeout = Path::new("Takeout/Google Fotos/videos grandes /ok.json");
        assert_eq!(
            path_problem_with(takeout, RenameRule::Default, win),
            Some(("Windows removes a trailing dot or space from names", true))
        );
        assert_eq!(path_problem_with(takeout, RenameRule::Trailing, win), None);

        // Multi-problem path: neither Default nor Trailing suggests
        // --rename-trailing, and Trailing reports the actual unfixable `:`.
        let multi = Path::new("videos grandes /a:b");
        assert_eq!(
            path_problem_with(multi, RenameRule::Default, win),
            Some(("Windows removes a trailing dot or space from names", false))
        );
        assert_eq!(
            path_problem_with(multi, RenameRule::Trailing, win),
            Some((
                "it contains a character that Windows does not allow in names",
                false
            ))
        );
        let recorded = Renames::recorded(&[(
            PathBuf::from("videos grandes "),
            "videos grandes_".to_string(),
        )])
        .unwrap();
        assert_eq!(
            path_problem_with(multi, RenameRule::Recorded(&recorded), win),
            Some((
                "it contains a character that Windows does not allow in names",
                false
            ))
        );
    }
}
