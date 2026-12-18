//! Picks a release's highlights out of CHANGELOG.md. `build.rs` runs this
//! to embed only the running version's, so the app carries a few lines
//! instead of the whole file; the unit tests run it on samples.

/// The lead of each bullet under `## [version]`, in order, at most `max`,
/// as plain text. Empty when the file has no section for that version.
pub fn highlights(changelog: &str, version: &str, max: usize) -> Vec<String> {
    let heading = format!("## [{version}]");
    let mut lines = changelog.lines();
    // `## [0.2.0] - 2026-12-15`, never `## [0.2.0-rc.1]`.
    if !lines.any(|l| {
        l.strip_prefix(&heading)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
    }) {
        return Vec::new();
    }
    lines
        .take_while(|l| !l.starts_with("## "))
        // Only top-level bullets: an indented line continues the one above.
        .filter_map(|l| l.strip_prefix("- "))
        .map(lead)
        .filter(|l| !l.is_empty())
        .take(max)
        .collect()
}

/// A bullet's bold lead, which the changelog writes as its summary, or
/// its first sentence when the lead is only a name such as a flag.
fn lead(bullet: &str) -> String {
    let bold = bullet
        .strip_prefix("**")
        .and_then(|rest| rest.split_once("**"))
        .map(|(lead, _)| lead)
        .filter(|lead| lead.split_whitespace().count() >= 3);
    let text = match bold {
        Some(lead) => lead.to_string(),
        None => first_sentence(&bullet.replace("**", "")).to_string(),
    };
    let text = without_pull_requests(&plain(&text));
    let text = text.trim_end_matches([',', ':', ';', ' ']);
    if text.is_empty() || text.ends_with(['.', '!', '?']) {
        text.to_string()
    } else {
        format!("{text}.")
    }
}

fn first_sentence(text: &str) -> &str {
    match text.find(". ") {
        Some(end) => &text[..=end],
        None => text.trim_end(),
    }
}

/// Without backticks, and links as their text.
fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if c == '['
            && let Some(close) = rest.find("](")
            && let Some(end) = rest[close..].find(')')
        {
            out.push_str(&rest[1..close]);
            rest = &rest[close + end + 1..];
            continue;
        }
        if c != '`' {
            out.push(c);
        }
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// Drops a trailing `(#123)` or `(#1, #2, thanks @name)`.
fn without_pull_requests(text: &str) -> String {
    let trimmed = text.trim_end();
    if trimmed.ends_with(')')
        && let Some(open) = trimmed.rfind(" (#")
    {
        return trimmed[..open].to_string();
    }
    trimmed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "# Changelog

## [Unreleased]

### Added

- **Not released yet.** (#9)

## [0.3.0-rc.1] - 2027-01-02

- **A release candidate.**

## [0.3.0] - 2027-01-10

### Added

- **Extract ar, .deb and ISO images in place**, with resume. (#607, thanks @someone)
- **`--progress-json`** (with `--yes`) writes one JSON object per line. More follows.
- **Ask for support, once in a while.** After an extraction that frees 5 GB.
  This line continues the bullet above.
- **Each release carries [CycloneDX](https://cyclonedx.org) SBOMs** for the tools. (#691)

### Fixed

- A plain bullet without a bold lead. And a second sentence.

## [0.2.0] - 2026-12-15

- **Older.**
";

    #[test]
    fn takes_the_leads_of_one_version_only() {
        assert_eq!(
            highlights(SAMPLE, "0.3.0", 10),
            [
                "Extract ar, .deb and ISO images in place.",
                "--progress-json (with --yes) writes one JSON object per line.",
                "Ask for support, once in a while.",
                "Each release carries CycloneDX SBOMs.",
                "A plain bullet without a bold lead.",
            ]
        );
    }

    #[test]
    fn stops_at_the_limit() {
        assert_eq!(highlights(SAMPLE, "0.3.0", 2).len(), 2);
    }

    #[test]
    fn a_version_without_a_section_has_none() {
        assert!(highlights(SAMPLE, "0.4.0", 10).is_empty());
        // A prefix of another version's heading is not its section.
        assert!(highlights(SAMPLE, "0.3", 10).is_empty());
        assert_eq!(
            highlights(SAMPLE, "0.3.0-rc.1", 10),
            ["A release candidate."]
        );
    }

    #[test]
    fn the_newest_release_reads_as_plain_text() {
        // The newest released section, whatever the version: between a
        // version bump and its section being written, the running version
        // has none, and the app then shows no window for it.
        let text = include_str!("../../../CHANGELOG.md");
        let version = text
            .lines()
            .filter_map(|l| l.strip_prefix("## ["))
            .filter_map(|l| l.split_once(']'))
            .map(|(v, _)| v)
            .find(|v| *v != "Unreleased")
            .expect("CHANGELOG.md has a released section");
        let found = highlights(text, version, 8);
        assert!(!found.is_empty(), "the {version} section has no bullets");
        for line in found {
            assert!(!line.contains("**") && !line.contains('`'), "{line}");
        }
    }
}
