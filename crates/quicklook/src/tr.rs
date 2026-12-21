//! The page's text in the system's language, from gettext catalogs under
//! `translations/` built into the program. The app's own catalogs live with
//! its Slint windows; these hold only the preview's messages, many of them
//! worded and translated as the app words them.
//!
//! The app's Settings can pick another language than the system's, but the
//! sandbox keeps the settings file out of reach, so the preview follows the
//! system.

use std::collections::HashMap;

/// Every catalog, by folder name, as `crates/gui/translations` names them.
pub const CATALOGS: &[(&str, &str)] = &[
    (
        "ar",
        include_str!("../translations/ar/LC_MESSAGES/hatchzip-preview.po"),
    ),
    (
        "es",
        include_str!("../translations/es/LC_MESSAGES/hatchzip-preview.po"),
    ),
    (
        "hi",
        include_str!("../translations/hi/LC_MESSAGES/hatchzip-preview.po"),
    ),
    (
        "id",
        include_str!("../translations/id/LC_MESSAGES/hatchzip-preview.po"),
    ),
    (
        "ko",
        include_str!("../translations/ko/LC_MESSAGES/hatchzip-preview.po"),
    ),
    (
        "ru",
        include_str!("../translations/ru/LC_MESSAGES/hatchzip-preview.po"),
    ),
    (
        "sv",
        include_str!("../translations/sv/LC_MESSAGES/hatchzip-preview.po"),
    ),
    (
        "tr",
        include_str!("../translations/tr/LC_MESSAGES/hatchzip-preview.po"),
    ),
    (
        "zh_CN",
        include_str!("../translations/zh_CN/LC_MESSAGES/hatchzip-preview.po"),
    ),
];

/// One message of a catalog: its source text and, for a plural, the source
/// plural, with the translated forms.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Message {
    pub id: String,
    pub plural: Option<String>,
    pub forms: Vec<String>,
}

/// Reads a `.po` file: `msgid`, `msgid_plural`, `msgstr` and `msgstr[n]`,
/// each possibly continued on following quoted lines. Comments and flags
/// are skipped; the header is the message with an empty id.
pub fn parse(po: &str) -> Vec<Message> {
    let mut out = Vec::new();
    let mut cur = Message::default();
    // Which string the next quoted line continues.
    enum Into {
        Id,
        Plural,
        Form(usize),
        Nothing,
    }
    let mut into = Into::Nothing;
    let mut started = false;
    for line in po.lines().map(str::trim) {
        let (key, rest) = if line.starts_with('"') {
            ("", line)
        } else if let Some((k, r)) = line.split_once(' ') {
            (k, r.trim())
        } else {
            continue;
        };
        if line.starts_with('#') {
            continue;
        }
        match key {
            "msgid" => {
                if started {
                    out.push(std::mem::take(&mut cur));
                }
                started = true;
                into = Into::Id;
            }
            "msgid_plural" => {
                cur.plural = Some(String::new());
                into = Into::Plural;
            }
            "msgstr" => {
                cur.forms = vec![String::new()];
                into = Into::Form(0);
            }
            k if k.starts_with("msgstr[") => {
                let n: usize = k[7..k.len() - 1].parse().unwrap_or(0);
                if cur.forms.len() <= n {
                    cur.forms.resize(n + 1, String::new());
                }
                into = Into::Form(n);
            }
            "" => {}
            _ => continue,
        }
        let text = unquote(rest);
        match into {
            Into::Id => cur.id.push_str(&text),
            Into::Plural => cur.plural.get_or_insert_default().push_str(&text),
            Into::Form(n) => cur.forms[n].push_str(&text),
            Into::Nothing => {}
        }
    }
    if started {
        out.push(cur);
    }
    out
}

fn unquote(s: &str) -> String {
    let s = s.strip_prefix('"').and_then(|s| s.strip_suffix('"'));
    let mut out = String::new();
    let mut chars = s.unwrap_or_default().chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

/// Which plural form a count takes, by the rule the catalog's
/// `Plural-Forms` header names. `every_catalog_is_complete` checks each
/// header against [`plural_header`].
pub fn plural_form(language: &str, n: u64) -> usize {
    match language {
        "ar" => match n % 100 {
            _ if n == 0 => 0,
            _ if n == 1 => 1,
            _ if n == 2 => 2,
            3..=10 => 3,
            11..=99 => 4,
            _ => 5,
        },
        "ru" => {
            if n % 10 == 1 && n % 100 != 11 {
                0
            } else if (2..=4).contains(&(n % 10)) && !(10..20).contains(&(n % 100)) {
                1
            } else {
                2
            }
        }
        "id" | "ko" | "zh_CN" => 0,
        _ => usize::from(n != 1),
    }
}

/// The `Plural-Forms` header each language's catalog must carry, as the
/// app's catalogs carry it.
#[cfg(test)]
pub fn plural_header(language: &str) -> &'static str {
    match language {
        "ar" => {
            "nplurals=6; plural=(n==0 ? 0 : n==1 ? 1 : n==2 ? 2 : n%100>=3 && n%100<=10 ? 3 : n%100>=11 ? 4 : 5);"
        }
        "ru" => {
            "nplurals=3; plural=(n%10==1 && n%100!=11 ? 0 : n%10>=2 && n%10<=4 && (n%100<10 || n%100>=20) ? 1 : 2);"
        }
        "id" | "ko" | "zh_CN" => "nplurals=1; plural=0;",
        _ => "nplurals=2; plural=(n != 1);",
    }
}

/// The language the page is shown in: `""` for the English source text.
pub struct Tr {
    language: String,
    messages: HashMap<String, Vec<String>>,
}

impl Tr {
    pub fn english() -> Self {
        Self {
            language: String::new(),
            messages: HashMap::new(),
        }
    }

    /// The catalog for `language`, a folder name, or English for any other.
    pub fn new(language: &str) -> Self {
        let Some((_, po)) = CATALOGS.iter().find(|(l, _)| *l == language) else {
            return Self::english();
        };
        let messages = parse(po)
            .into_iter()
            .filter(|m| !m.id.is_empty())
            .map(|m| (m.id, m.forms))
            .collect();
        Self {
            language: language.to_string(),
            messages,
        }
    }

    /// The catalog for the system's preferred languages.
    #[cfg(target_os = "macos")]
    pub fn system() -> Self {
        let languages: Vec<&str> = CATALOGS.iter().map(|(l, _)| *l).collect();
        Self::new(&pick(sys_locale::get_locales(), &languages))
    }

    pub fn language(&self) -> &str {
        &self.language
    }

    /// Whether the language is written right to left.
    pub fn rtl(&self) -> bool {
        self.language == "ar"
    }

    /// `id` translated, with each `{}` (or numbered `{0}`) filled from
    /// `args` in order.
    pub fn tr(&self, id: &str, args: &[&str]) -> String {
        let text = self
            .messages
            .get(id)
            .and_then(|f| f.first())
            .filter(|t| !t.is_empty())
            .map_or(id, String::as_str);
        fill(text, args)
    }

    /// The form of a plural message for `n`, filled like [`Tr::tr`].
    pub fn trn(&self, one: &str, many: &str, n: u64, args: &[&str]) -> String {
        let translated = self
            .messages
            .get(one)
            .and_then(|f| f.get(plural_form(&self.language, n)))
            .filter(|t| !t.is_empty());
        let text = match translated {
            Some(t) => t.as_str(),
            None if n == 1 => one,
            None => many,
        };
        fill(text, args)
    }
}

/// Fills `{}` in order and `{0}`, `{1}` by position, as Slint's `@tr` does.
pub fn fill(text: &str, args: &[&str]) -> String {
    let mut out = String::new();
    let mut next = 0;
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            out.push_str(&rest[open..]);
            return out;
        };
        let inside = &after[..close];
        let index = if inside.is_empty() {
            next += 1;
            Some(next - 1)
        } else {
            inside.parse::<usize>().ok()
        };
        match index.and_then(|i| args.get(i)) {
            Some(arg) => out.push_str(arg),
            None => out.push_str(&rest[open..open + close + 2]),
        }
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    out
}

/// The catalog for a list of preferred locales, most preferred first:
/// the app's rule (`crates/gui/src/locale.rs`), so the preview speaks the
/// language the app shows when it follows the system. `""` is English.
pub fn pick(preferred: impl IntoIterator<Item = String>, available: &[&str]) -> String {
    let mut traditional_seen = false;
    for locale in preferred {
        let locale = locale.to_ascii_lowercase().replace('_', "-");
        let locale = locale.split(['.', '@']).next().unwrap_or_default();
        let mut parts = locale.split('-');
        let language = parts.next().unwrap_or_default();
        if matches!(language, "en" | "c" | "posix") {
            return String::new();
        }
        if language == "zh" {
            let rest: Vec<&str> = parts.collect();
            let traditional = rest.contains(&"hant")
                || (!rest.contains(&"hans")
                    && (rest.iter().any(|p| matches!(*p, "tw" | "hk" | "mo"))
                        || (rest.is_empty() && traditional_seen)));
            traditional_seen |= traditional;
            let wanted = if traditional { "zh_TW" } else { "zh_CN" };
            if available.contains(&wanted) {
                return wanted.to_string();
            }
            continue;
        }
        if let Some(found) = available
            .iter()
            .find(|a| a.split(['_', '-']).next() == Some(language))
        {
            return (*found).to_string();
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn first(locales: &[&str]) -> String {
        let available: Vec<&str> = CATALOGS.iter().map(|(l, _)| *l).collect();
        pick(locales.iter().map(|l| (*l).to_string()), &available)
    }

    #[test]
    fn languages_are_picked_as_the_app_picks_them() {
        assert_eq!(first(&["es-MX"]), "es");
        assert_eq!(first(&["zh-Hans-CN"]), "zh_CN");
        assert_eq!(first(&["zh-Hant-TW", "ko-KR"]), "ko");
        assert_eq!(first(&["en-GB", "es"]), "");
        assert_eq!(first(&["fr-FR"]), "");
    }

    #[test]
    fn fill_takes_arguments_in_order_or_by_number() {
        assert_eq!(fill("{} of {}", &["1", "2"]), "1 of 2");
        assert_eq!(fill("{1} / {0}", &["1", "2"]), "2 / 1");
        assert_eq!(fill("no {braces", &["x"]), "no {braces");
    }

    #[test]
    fn plural_rules_match_the_headers() {
        assert_eq!(plural_form("ar", 0), 0);
        assert_eq!(plural_form("ar", 2), 2);
        assert_eq!(plural_form("ar", 105), 3);
        assert_eq!(plural_form("ar", 111), 4);
        assert_eq!(plural_form("ar", 100), 5);
        assert_eq!(plural_form("ru", 21), 0);
        assert_eq!(plural_form("ru", 22), 1);
        assert_eq!(plural_form("ru", 12), 2);
        assert_eq!(plural_form("es", 1), 0);
        assert_eq!(plural_form("es", 0), 1);
        assert_eq!(plural_form("ko", 7), 0);
    }

    #[test]
    fn po_files_are_read_with_continuations_and_plurals() {
        let po = "# c\nmsgid \"\"\nmsgstr \"\"\n\"Language: es\\n\"\n\nmsgid \"a \"\n\"b\"\nmsgstr \"x \\\"y\\\"\"\n\nmsgid \"{} file\"\nmsgid_plural \"{} files\"\nmsgstr[0] \"{} archivo\"\nmsgstr[1] \"{} archivos\"\n";
        let m = parse(po);
        assert_eq!(m.len(), 3);
        assert_eq!(m[0].forms[0], "Language: es\n");
        assert_eq!(m[1].id, "a b");
        assert_eq!(m[1].forms, ["x \"y\""]);
        assert_eq!(m[2].plural.as_deref(), Some("{} files"));
        assert_eq!(m[2].forms, ["{} archivo", "{} archivos"]);
    }

    /// The rules of `crates/gui/translations/README.md`, for these catalogs.
    #[test]
    fn every_catalog_is_complete() {
        let wanted = crate::page::MESSAGES;
        let mut problems = Vec::new();
        for (lang, po) in CATALOGS {
            // The runtime does not skip fuzzy entries, so none may ship.
            if po.contains("#, fuzzy") || po.contains(", fuzzy") {
                problems.push(format!("{lang}: has a fuzzy entry"));
            }
            let messages = parse(po);
            let header = &messages[0];
            let plural = format!("Plural-Forms: {}\n", plural_header(lang));
            if !header.id.is_empty() || !header.forms[0].contains(&plural) {
                problems.push(format!("{lang}: header must say {plural:?}"));
            }
            if !header.forms[0].contains(&format!("Language: {lang}\n")) {
                problems.push(format!("{lang}: header must name the language"));
            }
            let nplurals = (0..1000).map(|n| plural_form(lang, n)).max().unwrap() + 1;
            for (id, many) in wanted {
                let Some(m) = messages.iter().find(|m| m.id == *id) else {
                    problems.push(format!("{lang}: missing {id:?}"));
                    continue;
                };
                if m.plural.as_deref() != *many {
                    problems.push(format!("{lang}: {id:?} has the wrong plural"));
                }
                let forms = if many.is_some() { nplurals } else { 1 };
                if m.forms.len() != forms {
                    problems.push(format!("{lang}: {id:?} needs {forms} forms"));
                }
                let args = id.matches("{}").count();
                for (i, f) in m.forms.iter().enumerate() {
                    let used = f.matches('{').count();
                    // Earlier plural forms may leave the number out.
                    let last = i + 1 == m.forms.len();
                    if f.trim().is_empty() || (used != args && (last || used > args)) {
                        problems.push(format!("{lang}: {id:?} form {i} is {f:?}"));
                    }
                    if f.starts_with(' ') != id.starts_with(' ')
                        || f.ends_with(' ') != id.ends_with(' ')
                    {
                        problems.push(format!("{lang}: {id:?} spaces differ"));
                    }
                }
            }
            for m in &messages[1..] {
                if !wanted.iter().any(|(id, _)| *id == m.id) {
                    problems.push(format!("{lang}: {:?} is not used", m.id));
                }
            }
        }
        assert!(problems.is_empty(), "{}", problems.join("\n"));
    }

    #[test]
    fn the_catalogs_are_the_apps_languages() {
        let ours: Vec<&str> = CATALOGS.iter().map(|(l, _)| *l).collect();
        let mut apps: Vec<String> =
            std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../gui/translations"))
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| e.path().is_dir())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
        apps.sort();
        assert_eq!(ours, apps);
    }
}
