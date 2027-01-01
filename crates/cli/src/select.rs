//! Wildcards in `--only` and `--exclude`. They are matched here, against
//! the entries the archive lists, and turned into the plain paths
//! [`hatchzip_core::engine::Job::select`] takes, so the journal records a
//! selection as it always has and a resume needs no patterns.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use hatchzip_core::engine::{self, Job};
use hatchzip_core::journal::Journal;

/// One `--only` or `--exclude` value, split at `/` as `list` prints paths.
pub struct Pattern {
    given: String,
    parts: Vec<String>,
}

impl Pattern {
    pub fn new(given: &Path) -> Result<Self> {
        // Checked as a path first: `./docs/` is `docs`, and `..` or an
        // absolute path is refused as for a plain --only.
        let path = engine::selection_path(given)?;
        let parts = path
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        Ok(Self {
            given: given.to_string_lossy().into_owned(),
            parts,
        })
    }

    /// Whether `path` is what this names, or lies inside a folder it names.
    pub(crate) fn picks(&self, path: &[String]) -> bool {
        (1..=path.len()).any(|n| matches(&self.parts, &path[..n]))
    }
}

/// Whether any value has a wildcard. Without one, `--only` takes the plain
/// path it always took.
pub fn has_wildcard(given: &[PathBuf]) -> bool {
    given.iter().any(|g| {
        let g = g.to_string_lossy();
        g.contains('*') || g.contains('?')
    })
}

fn matches(pattern: &[String], path: &[String]) -> bool {
    let (mut pi, mut si) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while si < path.len() {
        match pattern.get(pi) {
            Some(p) if p == "**" => {
                star = Some((pi, si));
                pi += 1;
            }
            Some(p) if component(p, &path[si]) => {
                pi += 1;
                si += 1;
            }
            _ => match star {
                Some((sp, ss)) => {
                    pi = sp + 1;
                    si = ss + 1;
                    star = Some((sp, si));
                }
                None => return false,
            },
        }
    }
    pattern[pi..].iter().all(|p| p == "**")
}

/// `*` and `?` within one name.
fn component(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    let (mut pi, mut ni) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ni < n.len() {
        match p.get(pi) {
            Some('*') => {
                star = Some((pi, ni));
                pi += 1;
            }
            Some(&c) if c == '?' || c == n[ni] => {
                pi += 1;
                ni += 1;
            }
            _ => match star {
                Some((sp, sn)) => {
                    pi = sp + 1;
                    ni = sn + 1;
                    star = Some((sp, sn + 1));
                }
                None => return false,
            },
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

fn split(path: &Path) -> Vec<String> {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect()
}

/// The paths to hand to `Job::select` for a fresh job: every entry an
/// `only` pattern picks (every entry when there is none), less those an
/// `exclude` pattern picks. A folder whose entries are all picked is given
/// as the folder, so a wide pattern over a large archive records a few
/// folders in the journal, not one path per entry.
///
/// An `exclude` pattern that matches nothing is not an error: scripts pass
/// `--exclude '**/Thumbs.db'` to archives that may well have none. Its
/// value comes back in the second list, for a note.
pub fn expand(
    job: &Job,
    name: &str,
    only: &[Pattern],
    exclude: &[Pattern],
) -> Result<(Vec<PathBuf>, Vec<String>)> {
    let all: Vec<(&Path, Vec<String>)> = job
        .units
        .iter()
        .flat_map(|u| &u.items)
        .map(|i| (i.path.as_path(), split(&i.path)))
        .collect();
    for p in only {
        if !all.iter().any(|(_, s)| p.picks(s)) {
            // `docs\*.txt` typed on a system where `\` is part of a name.
            let slashes = if p.given.contains('\\') && !p.given.contains('/') {
                " Paths use / between folders, as `hatchzip list` shows them."
            } else {
                ""
            };
            bail!(
                "'{}' matches no entry in {name}.{slashes} Run `hatchzip list` on it to see its \
                 paths. Nothing was modified",
                p.given
            );
        }
    }
    let unused = exclude
        .iter()
        .filter(|p| !all.iter().any(|(_, s)| p.picks(s)))
        .map(|p| p.given.clone())
        .collect();
    let picked: Vec<bool> = all
        .iter()
        .map(|(_, s)| {
            (only.is_empty() || only.iter().any(|p| p.picks(s)))
                && !exclude.iter().any(|p| p.picks(s))
        })
        .collect();
    // For every folder and entry path: how many entries lie at or under it,
    // and how many of those are picked.
    let mut under: HashMap<PathBuf, (usize, usize)> = HashMap::new();
    for ((path, _), &hit) in all.iter().zip(&picked) {
        for a in path.ancestors().filter(|a| !a.as_os_str().is_empty()) {
            let c = under.entry(a.to_path_buf()).or_default();
            c.0 += 1;
            c.1 += usize::from(hit);
        }
    }
    let mut chosen = BTreeSet::new();
    for ((path, _), _) in all.iter().zip(&picked).filter(|(_, h)| **h) {
        // The outermost folder that is picked whole. A folder entry with
        // something left out inside has none: naming it would select all
        // of it, and it is made anyway above whatever is picked in it.
        let mut ancestors: Vec<&Path> = path
            .ancestors()
            .filter(|a| !a.as_os_str().is_empty())
            .collect();
        ancestors.reverse();
        if let Some(whole) = ancestors
            .into_iter()
            .find(|a| under.get(*a).is_some_and(|(n, hit)| n == hit))
        {
            chosen.insert(whole.to_path_buf());
        }
    }
    // No path chosen lies inside another: an entry inside a folder picked
    // whole finds that same folder first.
    if chosen.is_empty() {
        bail!(
            "every entry of {name} is excluded, so there is nothing to extract. Nothing was modified"
        );
    }
    Ok((chosen.into_iter().collect(), unused))
}

/// A resume goes on with the selection its journal recorded. Patterns given
/// again are checked against it, as plain paths are: each `only` pattern
/// must pick something recorded or left, and no `exclude` pattern may pick
/// an entry still to extract, since that entry would be extracted anyway.
pub fn check_resume(
    job: &Job,
    journal: &Journal,
    only: &[Pattern],
    exclude: &[Pattern],
) -> Result<()> {
    let Some(recorded) = &journal.only else {
        bail!(
            "this archive is partially extracted with every entry selected. Resume it without \
             choosing entries, or run restore first. Nothing was modified"
        );
    };
    let left: Vec<Vec<String>> = job
        .units
        .iter()
        .flat_map(|u| &u.items)
        .map(|i| split(&i.path))
        .collect();
    let recorded: Vec<Vec<String>> = recorded.iter().map(|r| split(r)).collect();
    for p in only {
        if !left.iter().chain(&recorded).any(|s| p.picks(s)) {
            bail!(
                "this archive is partially extracted with other entries selected, and '{}' \
                 matches none of them. Resume it without choosing entries to finish those, or \
                 run restore first. Nothing was modified",
                p.given
            );
        }
    }
    for p in exclude {
        if left.iter().any(|s| p.picks(s)) {
            bail!(
                "this archive is partially extracted with entries selected that '{}' excludes. \
                 Resume it without choosing entries to finish those, or run restore first. \
                 Nothing was modified",
                p.given
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(pattern: &str, path: &str) -> bool {
        Pattern::new(Path::new(pattern))
            .unwrap()
            .picks(&split(Path::new(path)))
    }

    #[test]
    fn wildcards() {
        assert!(m("*.txt", "a.txt"));
        assert!(!m("*.txt", "docs/a.txt"), "* stays within one name");
        assert!(m("**/*.txt", "docs/a.txt"));
        assert!(m("**/*.txt", "a.txt"), "** may be no folder at all");
        assert!(m("docs/**", "docs/x/y/z"));
        assert!(m("docs/**", "docs"));
        assert!(!m("docs/**", "documents/a"));
        assert!(m("file0?.txt", "file07.txt"));
        assert!(!m("file0?.txt", "file7.txt"));
        assert!(
            m("*", "anything/inside"),
            "a folder picked brings its entries"
        );
        assert!(m("d*s", "docs/a"));
        assert!(m("a*b*c", "aXbYbZc"));
        assert!(!m("a*b*c", "aXbYbZ"));
        assert!(m("./docs/", "docs/a"));
        assert!(m("docs", "docs/a"), "a plain path is a path or a folder");
        assert!(!m("doc", "docs/a"));
        assert!(m("naïve*/日本?.txt", "naïve résumé/日本語.txt"));
    }

    #[test]
    fn paths_outside_are_refused() {
        assert!(Pattern::new(Path::new("../*")).is_err());
        assert!(Pattern::new(Path::new("/etc/*")).is_err());
    }

    #[test]
    fn repeated_globstars_do_not_backtrack_exponentially() {
        let pat = ["**"; 12].join("/") + "/nope.txt";
        let path = ["a"; 30].join("/");
        assert!(!m(&pat, &path));
        assert!(m(&(["**"; 12].join("/") + "/a"), &path));
    }
}
