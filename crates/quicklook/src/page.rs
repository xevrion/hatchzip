//! The preview as one HTML page, which Quick Look shows in its own web view.
//! Self-contained: no script, no link to load, so nothing reaches past the
//! page even if a name in the archive looks like markup.

use std::fmt::Write;

use hatchzip_core::human;

use crate::preview::{Folder, Listed, Preview, Space};
use crate::tr::Tr;

/// Rows of the tree written out. Past this the page says how many more
/// there are: a page of every name in an archive of a million entries would
/// take longer to show than the preview is worth.
pub const MAX_ROWS: usize = 2000;

/// Every message the page shows, for the catalog test in `tr`: `(id,
/// plural)`. A test reads this file for the strings passed to `.tr(`,
/// `.trn(` and the notices' `Some(`, so a translated string must be written
/// as a literal right there, never built or held in a variable.
#[cfg(test)]
pub const MESSAGES: &[(&str, Option<&str>)] = &[
    ("Sufficient disk space", None),
    ("Insufficient disk space. {} more is required.", None),
    ("Required: {}. Available: {}.", None),
    ("There is also enough space to keep the archive.", None),
    ("{} entry", Some("{} entries")),
    ("Name", None),
    ("Size", None),
    ("{} once extracted", None),
    (
        "Extracted in place into a folder next to the archive. Space reserved in HatchZip's settings is not counted.",
        None,
    ),
    (
        "This archive can only be extracted while it is kept, so it needs space for all of its files.",
        None,
    ),
    (
        "Some entries are encrypted. Extracting them needs the password.",
        None,
    ),
    (
        "HatchZip cannot extract this archive. Open it in HatchZip to see why.",
        None,
    ),
    (
        "The names in this archive are encrypted. Open it in HatchZip and enter the password to see its contents.",
        None,
    ),
    (
        "This is part of a split archive. Open it in HatchZip to see the contents of all its parts.",
        None,
    ),
    (
        "This archive is partially extracted. Open it in HatchZip to finish or restore it.",
        None,
    ),
    (
        "This archive is too large to list here. Open it in HatchZip to see its contents.",
        None,
    ),
    (
        "HatchZip cannot read this archive. It may be damaged or in a format HatchZip does not support.",
        None,
    ),
    ("{} more entry not shown", Some("{} more entries not shown")),
];

const STYLE: &str = r#"
:root {
  color-scheme: light dark;
  --text: #1d1d1f; --dim: #6e6e73; --line: #e5e5ea; --bg: #ffffff;
  --row: #f5f5f7; --ok: #1a7f37; --ok-bg: #e9f6ec; --bad: #b42318; --bad-bg: #fdecea;
}
@media (prefers-color-scheme: dark) {
  :root {
    --text: #f5f5f7; --dim: #98989d; --line: #38383a; --bg: #1e1e1e;
    --row: #2a2a2c; --ok: #5bd17a; --ok-bg: #16301e; --bad: #ff8a80; --bad-bg: #3a1c1a;
  }
}
* { box-sizing: border-box; }
html, body { margin: 0; background: var(--bg); color: var(--text);
  font: 13px/1.45 -apple-system, BlinkMacSystemFont, "Helvetica Neue", sans-serif; }
main { padding: 20px 24px 28px; }
h1 { font-size: 17px; font-weight: 600; margin: 0 0 2px; overflow-wrap: anywhere; }
.meta { color: var(--dim); margin: 0 0 16px; font-variant-numeric: tabular-nums;
  display: flex; flex-wrap: wrap; column-gap: 14px; }
.verdict { border-radius: 8px; padding: 10px 14px; margin: 0 0 6px; }
.verdict.ok { background: var(--ok-bg); }
.verdict.bad { background: var(--bad-bg); }
.verdict b { display: block; font-weight: 600; }
.verdict.ok b { color: var(--ok); }
.verdict.bad b { color: var(--bad); }
.verdict span { font-variant-numeric: tabular-nums; }
.note { color: var(--dim); margin: 6px 0 0; }
.notice { border-radius: 8px; padding: 12px 14px; background: var(--row); margin: 0; }
.head { display: flex; color: var(--dim); font-size: 11px; font-weight: 600;
  border-bottom: 1px solid var(--line); padding: 18px 0 4px; margin-bottom: 2px; }
.row { display: flex; align-items: baseline; gap: 12px; padding: 2px 0; }
.name { flex: 1; min-width: 0; display: flex; white-space: nowrap; }
.name .text { display: flex; min-width: 0; white-space: pre; unicode-bidi: isolate; }
.name .start { min-width: 0; overflow: hidden; text-overflow: ellipsis; }
.name .end { flex: none; }
.size { color: var(--dim); font-variant-numeric: tabular-nums; white-space: nowrap; text-align: end; }
details > summary { list-style: none; cursor: default; }
details > summary::-webkit-details-marker { display: none; }
details > summary .name::before { content: "\25B8"; display: inline-block; width: 1em; color: var(--dim); }
details[open] > summary .name::before { content: "\25BE"; }
[dir=rtl] details > summary .name::before { content: "\25C2"; }
[dir=rtl] details[open] > summary .name::before { content: "\25BE"; }
.file .name { padding-inline-start: 1em; }
.folder > summary .name { font-weight: 500; }
.kids { padding-inline-start: 14px; }
.more { color: var(--dim); padding: 8px 0 0; }
"#;

/// The page for `preview` of the archive called `name`.
pub fn render(name: &str, preview: &Preview, tr: &Tr) -> String {
    let mut body = String::new();
    let _ = write!(body, "<h1>{}</h1>", esc(name));
    let notice = match preview {
        Preview::Listed(listed) => {
            write_listed(&mut body, listed, tr);
            None
        }
        Preview::PartlyExtracted => Some(
            "This archive is partially extracted. Open it in HatchZip to finish or restore it.",
        ),
        Preview::SplitPart => Some(
            "This is part of a split archive. Open it in HatchZip to see the contents of all its parts.",
        ),
        Preview::NamesEncrypted => Some(
            "The names in this archive are encrypted. Open it in HatchZip and enter the password to see its contents.",
        ),
        Preview::TooLarge => {
            Some("This archive is too large to list here. Open it in HatchZip to see its contents.")
        }
        Preview::Refused => {
            Some("HatchZip cannot extract this archive. Open it in HatchZip to see why.")
        }
        Preview::Unreadable => Some(
            "HatchZip cannot read this archive. It may be damaged or in a format HatchZip does not support.",
        ),
    };
    if let Some(id) = notice {
        let _ = write!(body, "<p class=\"notice\">{}</p>", esc(&tr.tr(id, &[])));
    }
    let lang = match tr.language() {
        "" => "en".to_string(),
        l => l.replace('_', "-"),
    };
    let dir = if tr.rtl() { "rtl" } else { "ltr" };
    format!(
        "<!DOCTYPE html><html lang=\"{lang}\" dir=\"{dir}\"><head><meta charset=\"utf-8\">\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'\">\
         <title>{}</title><style>{STYLE}</style></head><body><main>{body}</main></body></html>",
        esc(name)
    )
}

fn write_listed(out: &mut String, l: &Listed, tr: &Tr) {
    let count = l.entries.to_string();
    let _ = write!(
        out,
        "<p class=\"meta\"><span>{}</span><span>{}</span></p>",
        esc(&tr.trn("{} entry", "{} entries", l.entries as u64, &[&count])),
        esc(&tr.tr("{} once extracted", &[&human(l.size)])),
    );
    if l.refused {
        let _ = write!(
            out,
            "<p class=\"notice\">{}</p>",
            esc(&tr.tr(
                "HatchZip cannot extract this archive. Open it in HatchZip to see why.",
                &[]
            ))
        );
    } else if let Some(space) = l.space {
        write_space(out, space, tr);
    }
    if l.encrypted {
        let _ = write!(
            out,
            "<p class=\"note\">{}</p>",
            esc(&tr.tr(
                "Some entries are encrypted. Extracting them needs the password.",
                &[]
            ))
        );
    }
    let _ = write!(
        out,
        "<div class=\"head\"><span class=\"name\">{}</span><span class=\"size\">{}</span></div>",
        esc(&tr.tr("Name", &[])),
        esc(&tr.tr("Size", &[])),
    );
    let mut shown = 0;
    let total = rows(&l.tree);
    write_folder(out, &l.tree, 0, &mut shown);
    if shown < total {
        let more = (total - shown) as u64;
        let _ = write!(
            out,
            "<p class=\"more\">{}</p>",
            esc(&tr.trn(
                "{} more entry not shown",
                "{} more entries not shown",
                more,
                &[&more.to_string()]
            ))
        );
    }
}

fn write_space(out: &mut String, s: Space, tr: &Tr) {
    let (class, head) = if s.fits {
        ("ok", tr.tr("Sufficient disk space", &[]))
    } else {
        let short = human(s.needed.saturating_sub(s.free));
        (
            "bad",
            tr.tr("Insufficient disk space. {} more is required.", &[&short]),
        )
    };
    let numbers = tr.tr(
        "Required: {}. Available: {}.",
        &[&human(s.needed), &human(s.free)],
    );
    let _ = write!(
        out,
        "<div class=\"verdict {class}\"><b>{}</b><span>{}</span></div>",
        esc(&head),
        esc(&numbers)
    );
    let mut notes = vec![if s.kept {
        tr.tr(
            "This archive can only be extracted while it is kept, so it needs space for all of its files.",
            &[],
        )
    } else {
        tr.tr(
            "Extracted in place into a folder next to the archive. Space reserved in HatchZip's settings is not counted.",
            &[],
        )
    }];
    if s.keeping_fits {
        notes.push(tr.tr("There is also enough space to keep the archive.", &[]));
    }
    // One paragraph each: translated sentences are never joined.
    for note in notes {
        let _ = write!(out, "<p class=\"note\">{}</p>", esc(&note));
    }
}

/// Rows the whole tree would take, the root aside.
fn rows(f: &Folder) -> usize {
    f.files.len() + f.folders.values().map(|c| 1 + rows(c)).sum::<usize>()
}

fn write_folder(out: &mut String, f: &Folder, depth: usize, shown: &mut usize) {
    let mut folders: Vec<_> = f.folders.iter().collect();
    folders.sort_by_cached_key(|a| crate::preview::sort_key(a.0));
    for (name, child) in folders {
        if *shown >= MAX_ROWS {
            return;
        }
        *shown += 1;
        // The top level starts open, so a single folder at the root, the
        // usual layout, shows what is inside it at once.
        let open = if depth == 0 { " open" } else { "" };
        let _ = write!(
            out,
            "<details class=\"folder\"{open}><summary class=\"row\">{}\
             <span class=\"size\">{}</span></summary><div class=\"kids\">",
            name_span(name),
            human(child.size)
        );
        write_folder(out, child, depth + 1, shown);
        out.push_str("</div></details>");
    }
    for file in &f.files {
        if *shown >= MAX_ROWS {
            return;
        }
        *shown += 1;
        let size = if file.link {
            String::new()
        } else {
            human(file.size)
        };
        let _ = write!(
            out,
            "<div class=\"row file\">{}<span class=\"size\">{size}</span></div>",
            name_span(&file.name)
        );
    }
}

/// Names longer than this lose their middle, not their end, so a long
/// name can't push its real extension out of sight.
const NAME_CHARS: usize = 64;

/// The end of a name that is never cut off, however narrow the pane.
const END_CHARS: usize = 12;

/// An entry's name, shortened in the middle when long, with the whole name
/// as its tooltip. It is two spans: a start the pane may cut short with an
/// ellipsis and an end it never cuts, so the extension always shows. Its
/// direction comes from the name itself.
fn name_span(name: &str) -> String {
    let count = name.chars().count();
    let shown = if count > NAME_CHARS {
        let head: String = name.chars().take(NAME_CHARS - 24).collect();
        let tail: String = name.chars().skip(count - 23).collect();
        format!("{head}\u{2026}{tail}")
    } else {
        name.to_string()
    };
    let split = shown.chars().count().saturating_sub(END_CHARS);
    let start: String = shown.chars().take(split).collect();
    let end: String = shown.chars().skip(split).collect();
    // An empty start would set the row's baseline at its bottom edge.
    let start = if start.is_empty() {
        String::new()
    } else {
        format!("<span class=\"start\">{}</span>", esc(&start))
    };
    format!(
        "<span class=\"name\" title=\"{}\"><span class=\"text\" dir=\"auto\">{start}\
         <span class=\"end\">{}</span></span></span>",
        esc(name),
        esc(&end)
    )
}

fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            // Controls, and the direction overrides and marks that could
            // show "gpj.exe" as "exe.jpg". No catalog uses the marks.
            c if c.is_control()
                || ('\u{202A}'..='\u{202E}').contains(&c)
                || ('\u{2066}'..='\u{2069}').contains(&c)
                || matches!(c, '\u{200E}' | '\u{200F}' | '\u{061C}') =>
            {
                out.push('\u{FFFD}')
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preview::Entry;

    fn listed(tree: Folder, entries: usize, space: Option<Space>) -> Preview {
        Preview::Listed(Box::new(Listed {
            size: tree.size,
            tree,
            entries,
            encrypted: false,
            refused: false,
            space,
        }))
    }

    fn file(name: &str, size: u64) -> Entry {
        Entry {
            name: name.into(),
            size,
            link: false,
        }
    }

    #[test]
    fn a_long_name_keeps_its_end() {
        let name = format!("invoice{}.pdf.exe", "_".repeat(100));
        let mut tree = Folder::default();
        tree.files.push(file(&name, 1));
        let page = render("x.zip", &listed(tree, 1, None), &Tr::english());
        assert!(page.contains(&format!("title=\"{name}\"")));
        assert!(page.contains("\u{2026}"));
        // The end, which the pane never cuts, holds the extension.
        assert!(page.contains("<span class=\"end\">____.pdf.exe</span></span>"));
        assert!(!page.contains(&format!(">{name}<")));
    }

    #[test]
    fn direction_marks_are_replaced() {
        let mut tree = Folder::default();
        tree.files.push(file("a\u{200F}b\u{200E}c\u{061C}d.txt", 1));
        let page = render("x.zip", &listed(tree, 1, None), &Tr::english());
        assert!(page.contains("a\u{FFFD}b\u{FFFD}c\u{FFFD}d.txt"));
    }

    /// Every string the page translates is in [`MESSAGES`], so the catalog
    /// test covers it.
    #[test]
    fn every_translated_string_is_listed() {
        let source = include_str!("page.rs");
        let source = &source[..source.find("#[cfg(test)]\nmod tests").unwrap()];
        let start = source.find("pub const MESSAGES").unwrap();
        let end = start + source[start..].find("\n];").unwrap();
        let source = format!("{}{}", &source[..start], &source[end..]);
        let known: Vec<&str> = MESSAGES
            .iter()
            .flat_map(|(id, plural)| std::iter::once(*id).chain(*plural))
            .collect();
        let mut found = 0;
        for call in [".tr(", ".trn(", "Some("] {
            for (at, _) in source.match_indices(call) {
                let mut rest = source[at + call.len()..].trim_start();
                // trn's id and plural, or one id.
                let literals = if call == ".trn(" { 2 } else { 1 };
                for _ in 0..literals {
                    let Some(body) = rest.strip_prefix('"') else {
                        break;
                    };
                    let close = body.find('"').unwrap();
                    let text = &body[..close];
                    assert!(known.contains(&text), "{text:?} is not in MESSAGES");
                    found += 1;
                    rest = body[close + 1..]
                        .trim_start()
                        .trim_start_matches(',')
                        .trim_start();
                }
            }
        }
        assert!(
            found >= known.len(),
            "found only {found} translated strings"
        );
    }

    #[test]
    fn names_are_escaped() {
        let mut tree = Folder::default();
        tree.files.push(file("<script>alert('x')</script>&.txt", 1));
        let page = render("a\"<b>.zip", &listed(tree, 1, None), &Tr::english());
        assert!(!page.contains("<script>"));
        assert!(!page.contains("<b>.zip"));
        assert!(page.contains("&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt;&amp;.txt"));
        assert!(page.contains("a&quot;&lt;b&gt;.zip"));
        let mut tree = Folder::default();
        tree.files.push(file("a\u{202E}gpj.exe\n", 1));
        let page = render("x.zip", &listed(tree, 1, None), &Tr::english());
        assert!(page.contains("a\u{FFFD}gpj.exe\u{FFFD}"));
    }

    #[test]
    fn the_verdict_says_whether_it_fits() {
        let space = Space {
            needed: 1_200_000_000,
            free: 30_000_000_000,
            fits: true,
            kept: false,
            keeping_fits: true,
        };
        let page = render(
            "a.zip",
            &listed(Folder::default(), 0, Some(space)),
            &Tr::english(),
        );
        assert!(page.contains("Sufficient disk space"));
        assert!(page.contains("Required: 1.2 GB. Available: 30.0 GB."));
        assert!(page.contains("There is also enough space to keep the archive."));
        let short = Space {
            free: 1_000_000_000,
            fits: false,
            keeping_fits: false,
            ..space
        };
        let page = render(
            "a.zip",
            &listed(Folder::default(), 0, Some(short)),
            &Tr::english(),
        );
        assert!(page.contains("Insufficient disk space. 200.0 MB more is required."));
        assert!(!page.contains("keep the archive"));
    }

    #[test]
    fn rows_past_the_limit_are_counted_not_written() {
        let mut tree = Folder::default();
        for i in 0..MAX_ROWS + 5 {
            tree.files.push(file(&format!("f{i}"), 1));
        }
        let page = render("a.zip", &listed(tree, MAX_ROWS + 5, None), &Tr::english());
        assert_eq!(page.matches("class=\"row file\"").count(), MAX_ROWS);
        assert!(page.contains("5 more entries not shown"));
    }

    #[test]
    fn a_translated_page_is_marked_with_its_language_and_direction() {
        let page = render("a.zip", &Preview::Unreadable, &Tr::new("ar"));
        assert!(page.contains("lang=\"ar\" dir=\"rtl\""));
        assert!(!page.contains("HatchZip cannot read this archive"));
        let page = render("a.zip", &Preview::SplitPart, &Tr::new("zh_CN"));
        assert!(page.contains("lang=\"zh-CN\" dir=\"ltr\""));
    }

    #[test]
    fn the_page_loads_nothing() {
        let page = render("a.zip", &Preview::TooLarge, &Tr::english());
        assert!(page.contains("default-src 'none'"));
        assert!(!page.contains("<script"));
        assert!(!page.contains("src="));
        assert!(!page.contains("://"));
    }
}
