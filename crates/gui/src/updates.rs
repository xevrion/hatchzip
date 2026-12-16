//! What the app says about its own version: the What's new window after an
//! update, and the reminder once this build is old. Both are decided from
//! the version, the release notes and the source date built into the app,
//! and the times saved in the settings. Nothing here touches the network.

use std::cmp::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The reminder starts once the build is this old.
pub const OLD_AFTER_DAYS: u64 = 60;

/// ... and comes back at most this often.
pub const REMIND_EVERY_DAYS: u64 = 14;

const DAY: u64 = 24 * 60 * 60;

/// This version's lines from CHANGELOG.md, picked by `build.rs`.
const HIGHLIGHTS: &str = include_str!(concat!(env!("OUT_DIR"), "/highlights.txt"));

pub fn highlights() -> Vec<&'static str> {
    HIGHLIGHTS.lines().filter(|l| !l.is_empty()).collect()
}

/// When the source of this build was committed, in Unix seconds, or `None`
/// for a build that could not tell.
pub fn source_date() -> Option<u64> {
    option_env!("HATCHZIP_SOURCE_DATE").and_then(|d| d.parse().ok())
}

pub fn release_notes_url() -> String {
    format!("https://github.com/xevrion/hatchzip/releases/tag/v{VERSION}")
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// How this start relates to the last version that ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// Nothing ran before: no settings file and no version saved.
    FirstRun,
    /// A newer version than the one saved, or than one from before the
    /// version was saved, which left a settings file without it.
    Upgraded,
    /// The same version, an older one, or a saved version this one can't
    /// read. Only a newer version is saved, so going back and forth
    /// between two versions shows the newer one's notes once.
    Other,
}

pub fn start(last: Option<&str>, had_settings: bool, current: &str) -> Start {
    match last {
        None if had_settings => Start::Upgraded,
        None => Start::FirstRun,
        Some(last) => match (Version::parse(last), Version::parse(current)) {
            (Some(last), Some(current)) if current > last => Start::Upgraded,
            _ => Start::Other,
        },
    }
}

/// Whether `current` should replace the saved version.
pub fn should_save(last: Option<&str>, current: &str) -> bool {
    match (last.and_then(Version::parse), Version::parse(current)) {
        (Some(last), Some(current)) => current > last,
        (None, Some(_)) => true,
        (_, None) => false,
    }
}

/// How many whole months old this build is, when the reminder is due: the
/// source is at least [`OLD_AFTER_DAYS`] old and the reminder was last shown
/// [`REMIND_EVERY_DAYS`] ago or more. A clock set before the build counts
/// as not due.
pub fn old_version_months(source: Option<u64>, last_shown: Option<u64>, now: u64) -> Option<u64> {
    let source = source?;
    let age = now.checked_sub(source)?;
    if age < OLD_AFTER_DAYS * DAY {
        return None;
    }
    // A time in the future, saved while the clock ran ahead, would keep it
    // quiet until then, so it counts as never shown.
    if let Some(last) = last_shown.filter(|&last| last <= now)
        && now - last < REMIND_EVERY_DAYS * DAY
    {
        return None;
    }
    Some(age / (30 * DAY))
}

/// `1.2.3`, `1.2.3-rc.1` and `1.2.3+build`, as Cargo versions are written.
#[derive(Debug, PartialEq, Eq)]
struct Version<'a> {
    core: [u64; 3],
    pre: Option<&'a str>,
}

impl<'a> Version<'a> {
    fn parse(text: &'a str) -> Option<Self> {
        let text = text.trim();
        let text = text.split_once('+').map_or(text, |(v, _)| v);
        let (core, pre) = match text.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (text, None),
        };
        let mut parts = core.split('.');
        let mut number = || parts.next()?.parse::<u64>().ok();
        let core = [number()?, number()?, number()?];
        if parts.next().is_some() || pre.is_some_and(str::is_empty) {
            return None;
        }
        Some(Self { core, pre })
    }
}

impl Ord for Version<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.core
            .cmp(&other.core)
            .then_with(|| match (self.pre, other.pre) {
                (None, None) => Ordering::Equal,
                // A release comes after its own release candidates.
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => pre_release(a, b),
            })
    }
}

impl PartialOrd for Version<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Dot by dot, numbers as numbers (`rc.10` after `rc.2`) and before words.
fn pre_release(a: &str, b: &str) -> Ordering {
    let mut a = a.split('.');
    let mut b = b.split('.');
    loop {
        match (a.next(), b.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => {
                let order = match (x.parse::<u64>(), y.parse::<u64>()) {
                    (Ok(x), Ok(y)) => x.cmp(&y),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    (Err(_), Err(_)) => x.cmp(y),
                };
                if order != Ordering::Equal {
                    return order;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn newer(a: &str, b: &str) -> bool {
        Version::parse(a).unwrap() > Version::parse(b).unwrap()
    }

    #[test]
    fn versions_compare_by_number_not_text() {
        assert!(newer("0.2.1", "0.2.0"));
        assert!(newer("0.10.0", "0.9.9"));
        assert!(newer("1.0.0", "0.99.99"));
        assert!(!newer("0.2.0", "0.2.0"));
        assert!(newer("0.3.0", "0.3.0-rc.2"));
        assert!(newer("0.3.0-rc.10", "0.3.0-rc.2"));
        assert!(newer("0.3.0-rc.1", "0.3.0-beta.5"));
        assert!(newer("0.3.0-rc.1.1", "0.3.0-rc.1"));
        assert!(!newer("0.2.0+abc", "0.2.0"));
        for bad in ["", "1.2", "1.2.3.4", "1.x.3", "1.2.3-", "v1.2.3"] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn notes_show_only_after_an_upgrade() {
        // A first install has nothing to compare with.
        assert_eq!(start(None, false, "0.2.1"), Start::FirstRun);
        // Settings from a version before this one saved its own.
        assert_eq!(start(None, true, "0.2.1"), Start::Upgraded);
        assert_eq!(start(Some("0.2.0"), true, "0.2.1"), Start::Upgraded);
        assert_eq!(start(Some("0.2.1"), true, "0.2.1"), Start::Other);
        // Going back to an older version shows nothing and keeps the newer
        // one saved, so returning to it shows nothing either.
        assert_eq!(start(Some("0.3.0"), true, "0.2.1"), Start::Other);
        assert!(!should_save(Some("0.3.0"), "0.2.1"));
        assert_eq!(start(Some("garbage"), true, "0.2.1"), Start::Other);
        assert!(should_save(Some("garbage"), "0.2.1"));
        assert!(should_save(None, "0.2.1"));
        assert!(should_save(Some("0.2.0"), "0.2.1"));
        assert!(!should_save(Some("0.2.1"), "0.2.1"));
    }

    #[test]
    fn the_reminder_waits_sixty_days_then_fourteen() {
        let built = 1_800_000_000;
        assert_eq!(old_version_months(None, None, built + 400 * DAY), None);
        assert_eq!(
            old_version_months(Some(built), None, built + 59 * DAY),
            None
        );
        assert_eq!(
            old_version_months(Some(built), None, built + 60 * DAY),
            Some(2)
        );
        assert_eq!(
            old_version_months(Some(built), None, built + 200 * DAY),
            Some(6)
        );
        let shown = built + 60 * DAY;
        assert_eq!(
            old_version_months(Some(built), Some(shown), shown + 13 * DAY),
            None
        );
        assert_eq!(
            old_version_months(Some(built), Some(shown), shown + 14 * DAY),
            Some(2)
        );
        // A clock set before the build.
        assert_eq!(old_version_months(Some(built), None, built - DAY), None);
        // A reminder saved in the future, once the clock is right again.
        assert_eq!(
            old_version_months(Some(built), Some(built + 900 * DAY), shown),
            Some(2)
        );
    }

    #[test]
    fn this_build_has_a_sane_date_and_notes() {
        // A build without git or SOURCE_DATE_EPOCH has no date, and a
        // version bumped before its CHANGELOG section has no notes; both
        // only turn the notices off, so neither fails here.
        if let Some(date) = source_date() {
            assert!(date <= now(), "{date} is in the future");
        }
        assert!(highlights().len() <= 8);
        assert!(highlights().iter().all(|l| !l.trim().is_empty()));
        assert!(release_notes_url().ends_with(&format!("/tag/v{VERSION}")));
    }
}
