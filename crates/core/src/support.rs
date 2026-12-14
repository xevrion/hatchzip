//! The one line the front ends may show after a run that freed a lot of
//! space, asking for support. It never touches the network: the line is
//! decided from the bytes freed and a timestamp in the state folder, and the
//! link only opens when the person clicks it.
//!
//! The numbers and pages here mirror `site/support.json`, which the website
//! reads too; a test keeps the two the same.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// A run has to free at least this much before the line is shown.
pub const MIN_FREED: u64 = 5_000_000_000;

/// The line is shown at most once in this many days, across the app and the
/// command line.
pub const EVERY_DAYS: u64 = 30;

const EVERY_SECS: u64 = EVERY_DAYS * 24 * 60 * 60;

const PAGE_EN: &str = "https://hatchzip.dev/sponsor.html";
const PAGE_ZH: &str = "https://hatchzip.dev/zh-sponsor.html";

/// The sponsor page for a language tag or locale (`zh_CN`, `zh-Hant`,
/// `en_US.UTF-8`, `""`), marked with where the visit came from so the site's
/// analytics can tell the app's line from other links.
pub fn page(language: &str, source: &str) -> String {
    let base = if language.to_ascii_lowercase().starts_with("zh") {
        PAGE_ZH
    } else {
        PAGE_EN
    };
    format!("{base}?utm_source={source}")
}

/// Whether a run that freed `freed` bytes earns the line, when it was last
/// shown at `last` (Unix seconds) and it is `now`. A clock set back counts
/// as not yet due.
pub fn due(freed: u64, last: Option<u64>, now: u64) -> bool {
    freed >= min_freed() && last.is_none_or(|t| now >= t && now - t >= EVERY_SECS)
}

fn file() -> Option<PathBuf> {
    record("support-shown")
}

/// A file named `name` in the state folder.
fn record(name: &str) -> Option<PathBuf> {
    // The same switch that keeps the tests' extraction records away from
    // the person running them keeps this one away too.
    if cfg!(debug_assertions)
        && let Some(d) = std::env::var_os("HATCHZIP_STATE_DIR")
    {
        return Some(PathBuf::from(d).join(name));
    }
    Some(crate::chosen::state_dir()?.join(name))
}

/// Whether the command line has yet to print its note on what happens after
/// a crash, before the first extraction that removes its archive. Without a
/// state folder it says no: better never shown than shown on every run.
pub fn safety_note_due() -> bool {
    record("safety-note-shown").is_some_and(|f| !f.exists())
}

/// Records that the note was printed and the run it came before went
/// ahead, so a run turned down at the question can show it again.
pub fn safety_note_seen() {
    let Some(file) = record("safety-note-shown") else {
        return;
    };
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&file, now().to_string());
}

/// [`MIN_FREED`], which debug builds let the tests lower, since they can't
/// extract 5 GB to see the line.
fn min_freed() -> u64 {
    if cfg!(debug_assertions)
        && let Some(min) = std::env::var("HATCHZIP_SUPPORT_MIN")
            .ok()
            .and_then(|v| v.parse().ok())
    {
        return min;
    }
    MIN_FREED
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Decides whether to show the line after a run that freed `freed` bytes,
/// and if so records that it was shown, so the next one waits
/// [`EVERY_DAYS`]. Without a state folder, or when the record can't be
/// written, the line is not shown: better silent than shown on every run.
pub fn claim(freed: u64) -> bool {
    // The common case reads nothing from disk.
    if freed < min_freed() {
        return false;
    }
    let Some(file) = file() else {
        return false;
    };
    let last = std::fs::read_to_string(&file)
        .ok()
        .and_then(|s| s.trim().parse().ok());
    let now = now();
    if !due(freed, last, now) {
        return false;
    }
    if let Some(dir) = file.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    std::fs::write(&file, now.to_string()).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 24 * 60 * 60;

    #[test]
    fn only_a_large_run_is_due() {
        assert!(!due(MIN_FREED - 1, None, 1_000));
        assert!(due(MIN_FREED, None, 1_000));
    }

    #[test]
    fn waits_thirty_days_between_lines() {
        let t = 1_800_000_000;
        assert!(!due(MIN_FREED, Some(t), t + 29 * DAY));
        assert!(due(MIN_FREED, Some(t), t + 30 * DAY));
        // A clock moved back is not a reason to show it again.
        assert!(!due(MIN_FREED, Some(t), t - DAY));
    }

    #[test]
    fn chinese_locales_get_the_chinese_page() {
        for zh in ["zh_CN", "zh-Hant-TW", "zh_TW.UTF-8", "ZH"] {
            assert!(page(zh, "app").starts_with(PAGE_ZH), "{zh}");
        }
        for en in ["", "en_US.UTF-8", "hi", "C"] {
            assert!(page(en, "cli").starts_with(PAGE_EN), "{en}");
        }
        assert_eq!(page("", "cli"), format!("{PAGE_EN}?utm_source=cli"));
    }

    /// `site/support.json` is the one place the numbers are set; the
    /// published crate has no site folder, so the check runs only in the
    /// repository.
    #[test]
    fn matches_the_site_config() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../site/support.json");
        let Ok(text) = std::fs::read_to_string(&path) else {
            return;
        };
        let config: serde_json::Value = serde_json::from_str(&text).expect("support.json parses");
        assert_eq!(config["app"]["min_freed_bytes"], MIN_FREED);
        assert_eq!(config["app"]["every_days"], EVERY_DAYS);
        assert_eq!(config["pages"]["en"]["url"], PAGE_EN);
        assert_eq!(config["pages"]["zh"]["url"], PAGE_ZH);
    }
}
