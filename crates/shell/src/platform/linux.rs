//! Dolphin service menus, GNOME Files scripts, Nemo actions, COSMIC Files
//! and Thunar custom actions, and file manager actions for Caja and PCManFM-Qt.
//! COSMIC Files and Thunar share their action lists with the user.
//! Folders get one entry in each, [`PACK`], outside the HatchZip submenu.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::ops::Range;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, anyhow};

use crate::{ACTIONS, Dirs, EXTENSIONS, PACK};

#[cfg(not(feature = "rar"))]
const MIME_TYPES: &str = "application/zip;application/x-zip-compressed;application/x-7z-compressed;\
                          application/x-tar;application/x-compressed-tar;\
                          application/x-bzip2-compressed-tar;application/x-bzip-compressed-tar;\
                          application/x-xz-compressed-tar;application/zstd;\
                          application/x-zstd-compressed-tar;";
#[cfg(feature = "rar")]
const MIME_TYPES: &str = "application/zip;application/x-zip-compressed;application/x-7z-compressed;\
                          application/x-tar;application/x-compressed-tar;\
                          application/x-bzip2-compressed-tar;application/x-bzip-compressed-tar;\
                          application/x-xz-compressed-tar;application/zstd;\
                          application/x-zstd-compressed-tar;application/vnd.rar;\
                          application/x-rar;application/x-rar-compressed;";
const MARK: &str = "Added by HatchZip; `hatchzip-gui --unregister-shell` removes it.";

pub fn current_dirs() -> Result<Dirs> {
    dirs_from(|name| std::env::var_os(name), std::env::home_dir())
}

/// The XDG base directory spec says a relative path in any of these
/// variables is invalid and must be ignored. Taken as is, it would put the
/// menu entries under whatever folder the app was started from.
fn dirs_from(var: impl Fn(&str) -> Option<OsString>, home: Option<PathBuf>) -> Result<Dirs> {
    let absolute = |name: &str| var(name).map(PathBuf::from).filter(|p| p.is_absolute());
    let home = || {
        home.clone()
            .ok_or_else(|| anyhow!("no home folder to install the menu into"))
    };
    let data = match absolute("XDG_DATA_HOME") {
        Some(d) => d,
        None => home()?.join(".local/share"),
    };
    let config = match absolute("XDG_CONFIG_HOME") {
        Some(d) => d,
        None => home()?.join(".config"),
    };
    let system_config: Vec<PathBuf> = var("XDG_CONFIG_DIRS")
        .map(|v| {
            std::env::split_paths(&v)
                .filter(|p| p.is_absolute())
                .collect()
        })
        .unwrap_or_default();
    let system_config = if system_config.is_empty() {
        vec![PathBuf::from("/etc/xdg")]
    } else {
        system_config
    };
    Ok(Dirs {
        data,
        config,
        system_config,
    })
}

fn kde_file(dirs: &Dirs) -> PathBuf {
    dirs.data.join("kio/servicemenus/hatchzip.desktop")
}

fn kde_pack_file(dirs: &Dirs) -> PathBuf {
    dirs.data.join("kio/servicemenus/hatchzip-pack.desktop")
}

/// GNOME Files shows every script on every selection, so the folder entry
/// is named for what it does rather than grouped under "HatchZip - ".
fn nautilus_pack_file(dirs: &Dirs) -> PathBuf {
    dirs.data.join("nautilus/scripts").join(PACK.label)
}

fn nautilus_file(dirs: &Dirs, label: &str) -> PathBuf {
    dirs.data
        .join("nautilus/scripts")
        .join(format!("HatchZip - {label}"))
}

fn nemo_file(dirs: &Dirs, id: &str) -> PathBuf {
    dirs.data
        .join("nemo/actions")
        .join(format!("hatchzip-{id}.nemo_action"))
}

/// Caja (through caja-actions) and PCManFM-Qt (through libfm-qt) both read
/// the FreeDesktop file manager actions draft (DES-EMA) from
/// `$XDG_DATA_HOME/file-manager/actions`, so one set of files serves both.
/// caja-actions: `CADP_DESKTOP_PROVIDER_SUBDIRS` in
/// `src/io-desktop/cadp-desktop-provider.h`; libfm-qt: `load_all_actions`
/// in `src/customactions/fileaction.cpp`.
fn fm_action_file(dirs: &Dirs, id: &str) -> PathBuf {
    dirs.data
        .join("file-manager/actions")
        .join(format!("hatchzip-{id}.desktop"))
}

fn fm_action_files(dirs: &Dirs) -> impl Iterator<Item = PathBuf> + '_ {
    ACTIONS
        .iter()
        .chain([&PACK])
        .map(move |a| fm_action_file(dirs, a.id))
}

/// One action, its conditions in a profile, the way both readers look for
/// them. Both read `Exec` with GKeyFile, which undoes `\\` and `\n`, expand
/// its `%` codes, and split it with `g_shell_parse_argv`, so the program is
/// shell quoted, a literal `%` doubled and the result escaped for GKeyFile.
fn fm_action(gui: &Path, name: &str, icon: &str, flag: &str, condition: &str) -> String {
    let program = sh_quote(gui).replace('%', "%%");
    let exec = format!("{program} {flag} %F")
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\r', "\\r");
    format!(
        "# {MARK}\n[Desktop Entry]\nType=Action\nName={name}\nIcon={icon}\nProfiles=main;\n\
         \n[X-Action-Profile main]\nExec={exec}\nSelectionCount=>0\n{condition}"
    )
}

fn thunar_file(dirs: &Dirs) -> PathBuf {
    dirs.config.join("Thunar/uca.xml")
}

const THUNAR_ID_PREFIX: &str = "hatchzip-";
const THUNAR_EMPTY: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<actions>\n</actions>\n";

/// What Thunar reads today. It reads only the first `uca.xml` it finds, the
/// user's before the system's, so a user file holding only HatchZip's actions
/// would hide the defaults such as "Open Terminal Here". They are copied in.
/// The `bool` says whether the user had a file of their own, and the path is
/// the file the text came from.
fn thunar_current(dirs: &Dirs) -> Result<(String, bool, PathBuf)> {
    let own = thunar_file(dirs);
    if let Some(text) = read_if_there(&own)? {
        return Ok((text, true, own));
    }
    for d in &dirs.system_config {
        let system = d.join("Thunar/uca.xml");
        if let Some(text) = read_if_there(&system)? {
            return Ok((text, false, system));
        }
    }
    Ok((THUNAR_EMPTY.to_owned(), false, own))
}

/// The file's text, `None` when there is no such file. Any other failure,
/// such as a file that isn't UTF-8, is an error naming the file.
fn read_if_there(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => Err(not_an_actions_file(path)),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Where the parts HatchZip edits sit in a Thunar actions file.
struct Uca {
    /// The root's start tag.
    root_open: Range<usize>,
    /// `<actions/>`, with no end tag to add to.
    self_closing: bool,
    /// Where `</actions>` starts.
    root_close: usize,
    /// Each element directly under the root named `action`, start to end, and
    /// whether its own `<unique-id>` child names it as HatchZip's.
    actions: Vec<(Range<usize>, bool)>,
}

/// Reads just enough XML to know where the root and its actions are. Comments,
/// processing instructions, CDATA and the doctype are skipped, so a
/// `</actions>` inside a comment is not mistaken for the real one. `None` for
/// anything that isn't a well formed `<actions>` document, since writing into
/// a broken file would only break it further.
fn parse_uca(xml: &str) -> Option<Uca> {
    let mut stack: Vec<(&str, usize, usize)> = Vec::new();
    let mut root: Option<(Range<usize>, bool)> = None;
    let mut root_close = None;
    let mut actions = Vec::new();
    let mut ours = false;
    let mut i = 0;
    while let Some(off) = xml[i..].find('<') {
        let at = i + off;
        // Outside the root only whitespace is allowed, and a leading BOM,
        // which GMarkup skips.
        let gap = &xml[i..at];
        let gap = if i == 0 {
            gap.strip_prefix('\u{feff}').unwrap_or(gap)
        } else {
            gap
        };
        if stack.is_empty() && !gap.trim().is_empty() {
            return None;
        }
        // Thunar's parser refuses a bare `&`, and would then drop the file.
        if !entities_ok(&xml[i..at]) {
            return None;
        }
        let rest = &xml[at..];
        // Markup that holds no elements.
        if rest.starts_with("<!--") {
            i = at + rest.find("-->")? + 3;
            continue;
        }
        if rest.starts_with("<![CDATA[") {
            if stack.is_empty() {
                return None;
            }
            i = at + rest.find("]]>")? + 3;
            continue;
        }
        if rest.starts_with("<?") {
            i = at + rest.find("?>")? + 2;
            continue;
        }
        if rest.starts_with("<!DOCTYPE") {
            if root.is_some() {
                return None;
            }
            i = at + doctype_len(rest)?;
            continue;
        }
        // An element's start or end tag.
        let end = at + tag_len(rest)?;
        let tag = &xml[at + 1..end - 1];
        if !entities_ok(tag) {
            return None;
        }
        if let Some(name) = tag.strip_prefix('/') {
            let (open, start, content) = stack.pop()?;
            if open != name.trim_end() {
                return None;
            }
            match stack.len() {
                0 => root_close = Some(at),
                1 if open == "action" => actions.push((start..end, ours)),
                // Only the action's own id counts, not text elsewhere in it.
                2 if open == "unique-id" && stack[1].0 == "action" => {
                    ours = xml[content..at].trim().starts_with(THUNAR_ID_PREFIX);
                }
                _ => {}
            }
        } else {
            let self_closing = tag.ends_with('/');
            let name = tag
                .trim_end_matches('/')
                .split(|c: char| c.is_whitespace())
                .next()
                .unwrap_or("");
            if name.is_empty() {
                return None;
            }
            if stack.is_empty() {
                if root.is_some() || name != "actions" {
                    return None;
                }
                root = Some((at..end, self_closing));
                if self_closing {
                    root_close = Some(end);
                }
            }
            if stack.len() == 1 && name == "action" {
                ours = false;
            }
            if !self_closing {
                stack.push((name, at, end));
            } else if stack.len() == 1 && name == "action" {
                actions.push((at..end, false));
            }
        }
        i = end;
    }
    if !stack.is_empty() || !xml[i..].trim().is_empty() {
        return None;
    }
    let (root_open, self_closing) = root?;
    Some(Uca {
        root_open,
        self_closing,
        root_close: root_close?,
        actions,
    })
}

/// Whether every `&` starts a reference like `&amp;` or `&#38;`. Thunar's
/// file has no doctype entities of its own, so only XML's five are known.
fn entities_ok(text: &str) -> bool {
    text.split('&').skip(1).all(|after| {
        let Some(semi) = after.find(';') else {
            return false;
        };
        let name = &after[..semi];
        match name.strip_prefix('#') {
            Some(n) => match n.strip_prefix('x') {
                Some(h) => !h.is_empty() && h.chars().all(|c| c.is_ascii_hexdigit()),
                None => !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()),
            },
            None => matches!(name, "amp" | "lt" | "gt" | "quot" | "apos"),
        }
    })
}

/// Length of a tag up to and including its `>`, which may sit in a quoted
/// attribute value.
fn tag_len(rest: &str) -> Option<usize> {
    let mut quote = None;
    for (i, c) in rest.char_indices() {
        match (quote, c) {
            (None, '"' | '\'') => quote = Some(c),
            (Some(q), c) if c == q => quote = None,
            (None, '>') => return Some(i + 1),
            (None, '<') if i > 0 => return None,
            _ => {}
        }
    }
    None
}

/// Length of `<!DOCTYPE ...>`, whose internal subset holds `>` of its own.
fn doctype_len(rest: &str) -> Option<usize> {
    let gt = rest.find('>')?;
    match rest.find('[') {
        Some(lb) if lb < gt => {
            let rb = lb + rest[lb..].find(']')?;
            Some(rb + rest[rb..].find('>')? + 1)
        }
        _ => Some(gt + 1),
    }
}

/// The file with HatchZip's `<action>` blocks taken out, together with the
/// whitespace they sat on. Everything else stays byte for byte, including
/// actions the user wrote and whatever Thunar added when it saved the file.
fn thunar_without_ours(xml: &str, uca: &Uca) -> String {
    let mut out = String::with_capacity(xml.len());
    let mut from = 0;
    for (r, _) in uca.actions.iter().filter(|(_, ours)| *ours) {
        let line = xml[..r.start].rfind('\n').map_or(0, |i| i + 1).max(from);
        let indent_only = xml[line..r.start].trim().is_empty();
        out.push_str(&xml[from..if indent_only { line } else { r.start }]);
        from = r.end;
        if indent_only && xml[from..].starts_with('\n') {
            from += 1;
        }
    }
    out.push_str(&xml[from..]);
    out
}

fn not_an_actions_file(path: &Path) -> anyhow::Error {
    anyhow!(
        "{} is not a Thunar actions file HatchZip can edit; it was left as it is. \
         Fix it or move it away, then try again",
        path.display()
    )
}

/// Left by a register that created the user's `uca.xml`, so unregister knows
/// the file is HatchZip's to remove. Its content alone can't tell: the user
/// may keep an empty file on purpose, to hide the system's actions. It holds
/// [`content_hash`] of what the file was made from, so a file the user has
/// changed since is kept.
fn thunar_created_mark(dirs: &Dirs) -> PathBuf {
    dirs.config.join("hatchzip/thunar-uca-created")
}

/// FNV-1a, which stays the same across Rust releases, unlike the standard
/// library's hasher.
fn content_hash(text: &str) -> String {
    let hash = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{hash:016x}\n")
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn thunar_actions(gui: &Path) -> String {
    // Thunar expands `%` codes in the command and then splits it the way a
    // shell would, so the program is shell quoted and a literal `%` doubled.
    let program = sh_quote(gui).replace('%', "%%");
    // Thunar matches patterns case-sensitively, and cameras and old Windows
    // tools write `.ZIP`.
    let patterns = EXTENSIONS
        .iter()
        .flat_map(|e| {
            let upper = e.to_uppercase();
            let both = [format!("*.{e}"), format!("*.{upper}")];
            both.into_iter().take(if upper == *e { 1 } else { 2 })
        })
        .collect::<Vec<_>>()
        .join(";");
    let mut out = String::new();
    for a in ACTIONS {
        out.push_str(&format!(
            "  <action>\n    <icon>archive-extract</icon>\n    <name>{}</name>\n    \
             <submenu>HatchZip</submenu>\n    <unique-id>hatchzip-{}</unique-id>\n    \
             <command>{}</command>\n    <description>{} with HatchZip</description>\n    \
             <patterns>{patterns}</patterns>\n    <other-files/>\n  </action>\n",
            xml_escape(a.label),
            a.id,
            xml_escape(&format!("{program} {} %F", a.flag)),
            xml_escape(a.label),
        ));
    }
    // Folders only: `<directories/>` with no file kinds, and `*` because an
    // empty pattern matches nothing.
    out.push_str(&format!(
        "  <action>\n    <icon>package-x-generic</icon>\n    <name>{}</name>\n    \
         <submenu></submenu>\n    <unique-id>hatchzip-{}</unique-id>\n    \
         <command>{}</command>\n    <description>Pack the folder into an archive with \
         HatchZip</description>\n    <patterns>*</patterns>\n    <directories/>\n  </action>\n",
        xml_escape(PACK.label),
        PACK.id,
        xml_escape(&format!("{program} {} %F", PACK.flag)),
    ));
    out
}

/// Writes through a temporary file, so Thunar or a crash never sees half of
/// the user's actions. A symlinked `uca.xml`, as dotfile managers make, stays
/// a link and its target is written, keeping the file's permissions.
fn write_atomic(path: &Path, contents: &str) -> Result<()> {
    let is_link = fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
    let target = if is_link {
        fs::canonicalize(path).with_context(|| format!("following {}", path.display()))?
    } else {
        path.to_owned()
    };
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut name = target.file_name().unwrap_or_default().to_owned();
    // Unique per call, so two HatchZips registering at once never write
    // into the same temporary file.
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    name.push(format!(".{}-{n}.hatchzip-tmp", std::process::id()));
    let tmp = target.with_file_name(name);
    let written = (|| {
        let mut file = fs::File::create(&tmp)?;
        io::Write::write_all(&mut file, contents.as_bytes())?;
        if let Ok(meta) = fs::metadata(&target) {
            file.set_permissions(meta.permissions())?;
        }
        // On disk before the rename, or a crash could leave an empty file.
        file.sync_all()
    })();
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("writing {}", tmp.display()));
    }
    fs::rename(&tmp, &target).with_context(|| format!("writing {}", target.display()))
}

fn thunar_register(dirs: &Dirs, gui: &Path) -> Result<()> {
    let (current, own, source) = thunar_current(dirs)?;
    let uca = parse_uca(&current).ok_or_else(|| not_an_actions_file(&source))?;
    let current_had_ours = uca.actions.iter().any(|(_, ours)| *ours);
    let mut xml = thunar_without_ours(&current, &uca);
    let uca = parse_uca(&xml).ok_or_else(|| not_an_actions_file(&source))?;
    let ours = thunar_actions(gui);
    if uca.self_closing {
        let open = &xml[uca.root_open.clone()];
        let open = open[..open.len() - 1].trim_end_matches('/').trim_end();
        let replaced = format!("{open}>\n{ours}</actions>");
        xml.replace_range(uca.root_open, &replaced);
    } else {
        xml.insert_str(uca.root_close, &ours);
    }
    write_atomic(&thunar_file(dirs), &xml)?;
    let mark = thunar_created_mark(dirs);
    if !own {
        write(&mark, &content_hash(&current), false)?;
    } else if !current_had_ours {
        // A file HatchZip made would still hold its actions, so a mark next to
        // one without them is left from a file the user deleted since.
        remove_mark(&mark)?;
    }
    Ok(())
}

fn thunar_unregister(dirs: &Dirs) -> Result<()> {
    // Only the user's own file can hold HatchZip's actions.
    let own = thunar_file(dirs);
    let mark = thunar_created_mark(dirs);
    let current = match read_if_there(&own)? {
        Some(text) if text.contains(THUNAR_ID_PREFIX) => text,
        _ => return remove_mark(&mark),
    };
    let uca = parse_uca(&current).ok_or_else(|| not_an_actions_file(&own))?;
    if !uca.actions.iter().any(|(_, ours)| *ours) {
        return remove_mark(&mark);
    }
    let left = thunar_without_ours(&current, &uca);
    // A file HatchZip created goes away with its last action when nothing
    // else in it changed, so Thunar falls back to what it read before.
    let made_from = fs::read_to_string(&mark).ok();
    let unchanged =
        made_from.is_some_and(|h| h == content_hash(&left) || same_as_system(dirs, &left));
    if unchanged {
        fs::remove_file(thunar_file(dirs))
            .with_context(|| format!("removing {}", thunar_file(dirs).display()))?;
    } else {
        write_atomic(&thunar_file(dirs), &left)?;
    }
    remove_mark(&mark)
}

/// Whether `left` holds the same actions as the system file it was copied
/// from. Thunar rewrites the copy when it loads it (its own layout, and an id
/// for any action that lacked one), so the bytes no longer match even though
/// the user changed nothing.
fn same_as_system(dirs: &Dirs, left: &str) -> bool {
    let system = dirs
        .system_config
        .iter()
        .find_map(|d| fs::read_to_string(d.join("Thunar/uca.xml")).ok());
    let (Some(system), Some(a)) = (system, parse_uca(left)) else {
        return false;
    };
    let Some(b) = parse_uca(&system) else {
        return false;
    };
    action_set(left, &a) == action_set(&system, &b)
}

/// Every action that isn't HatchZip's, as sorted [`action_fingerprint`]s.
fn action_set(xml: &str, uca: &Uca) -> Vec<Vec<(String, String)>> {
    let mut set: Vec<_> = uca
        .actions
        .iter()
        .filter(|(_, ours)| !*ours)
        .map(|(r, _)| action_fingerprint(&xml[r.clone()]))
        .collect();
    set.sort();
    set
}

/// Elements Thunar writes for every action, empty or not, so an empty one
/// says the same as none. The rest, such as `<directories/>`, are flags that
/// count by being there.
const THUNAR_TEXT_FIELDS: &[&str] = &[
    "icon",
    "name",
    "submenu",
    "unique-id",
    "command",
    "description",
    "range",
    "patterns",
];

/// An action's child elements and their text, sorted, leaving out what
/// Thunar changes on its own when it saves the file: the `<unique-id>`, text
/// fields left empty, and the translations (`xml:lang`) of the name and
/// description, which it keeps only for the locale it runs in. `<range/>`
/// and `<range></range>` are the same element.
fn action_fingerprint(action: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut keep = |tag: &str, text: &str| {
        let mut words = tag.split_whitespace();
        let name = words.next().unwrap_or("");
        let localized = words.any(|w| w.starts_with("xml:lang"));
        let filled_in = text.is_empty() && THUNAR_TEXT_FIELDS.contains(&name);
        if !localized && !filled_in && name != "unique-id" {
            let key = tag.split_whitespace().collect::<Vec<_>>().join(" ");
            out.push((key, text.to_owned()));
        }
    };
    let mut depth = 0;
    let mut open: Option<(&str, usize)> = None;
    let mut i = 0;
    while let Some(off) = action[i..].find('<') {
        let at = i + off;
        let rest = &action[at..];
        if rest.starts_with("<!--") {
            i = at + rest.find("-->").map_or(rest.len(), |e| e + 3);
            continue;
        }
        let Some(len) = tag_len(rest) else { break };
        let tag = &action[at + 1..at + len - 1];
        if tag.starts_with('/') {
            depth -= 1;
            if depth == 1
                && let Some((tag, from)) = open.take()
            {
                keep(tag, action[from..at].trim());
            }
        } else if let Some(tag) = tag.strip_suffix('/') {
            if depth == 1 {
                keep(tag, "");
            }
        } else {
            depth += 1;
            if depth == 2 {
                open = Some((tag, at + len));
            }
        }
        i = at + len;
    }
    out.sort();
    out
}

fn remove_mark(mark: &Path) -> Result<()> {
    match fs::remove_file(mark) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("removing {}", mark.display()))
        }
        _ => Ok(()),
    }
}

/// Desktop entry `Exec` keys want the program quoted with `"`, `` ` ``, `$`
/// and `\` escaped, literal `%` doubled, and the result escaped for the
/// key file reader (GKeyFile / KConfig) that unescapes it first.
fn exec_quote(path: &Path) -> String {
    let mut quoted = String::from("\"");
    for c in path.to_string_lossy().chars() {
        match c {
            '"' | '`' | '$' | '\\' => {
                quoted.push('\\');
                quoted.push(c);
            }
            '%' => quoted.push_str("%%"),
            _ => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
        .replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

fn sh_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

fn write(path: &Path, contents: &str, executable: bool) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, contents).with_context(|| format!("writing {}", path.display()))?;
    // Dolphin ignores service menus in a user's folder unless they are
    // executable, and GNOME Files only runs executable scripts.
    let mode = if executable { 0o755 } else { 0o644 };
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

// COSMIC Files reads one RON list, not a directory of desktop entries.
// Insert at the front so the user's last action needs no trailing comma.
// Keep the original text, including comments and fields we don't know.
const COSMIC_KEY: &str = "cosmic/com.system76.CosmicFiles/v1/context_actions";
const COSMIC_START: &str = "\n// HatchZip actions ";
const COSMIC_END: &str = "// End HatchZip actions\n";

fn cosmic_actions(gui: &Path) -> Result<String> {
    anyhow::ensure!(
        gui.to_str().is_some(),
        "COSMIC Files needs a UTF-8 program path"
    );
    // exec_to_command splits the step with shlex and expands field codes
    // only in arguments. A percent in the program itself stays literal.
    let program = sh_quote(gui);
    let mut block = String::new();
    for a in ACTIONS.iter().chain([&PACK]) {
        let (name, selection) = if a.id == PACK.id {
            (a.label.to_owned(), "Folders")
        } else {
            (format!("HatchZip: {}", a.label), "Files")
        };
        // Files matches every file type. Ask before a shortcut that can
        // remove its input, even if clicked on the wrong selection.
        let confirm = matches!(a.id, "extract-here" | "extract-to" | "extract-files");
        let step = format!("{program} {} %F", a.flag);
        block.push_str(&format!(
            "    (name: {name:?}, selection: {selection}, confirm: {confirm}, steps: [{step:?}]),\n"
        ));
    }
    Ok(format!(
        "{COSMIC_START}{}{block}{COSMIC_END}",
        content_hash(&block)
    ))
}

// A new user key would hide presets supplied by the distribution.
fn cosmic_default(dirs: &Dirs) -> Option<PathBuf> {
    let paths = std::env::var_os("XDG_DATA_DIRS")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    std::iter::once(dirs.data.clone())
        .chain(std::env::split_paths(&paths).filter(|p| p.is_absolute()))
        .map(|base| base.join(COSMIC_KEY))
        .find(|key| key.is_file())
}

// Distribution presets can start with a comment explaining the list.
fn cosmic_list(text: &str) -> &str {
    let mut rest = text.trim_start();
    while let Some(comment) = rest.strip_prefix("//") {
        rest = comment
            .split_once('\n')
            .map_or("", |(_, tail)| tail.trim_start());
    }
    rest
}

fn cosmic_update(dirs: &Dirs, gui: Option<&Path>) -> Result<()> {
    let path = &dirs.config.join(COSMIC_KEY);
    // Distinguish a new file from a user's existing empty list.
    const CREATED: &str = "// Created by HatchZip\n";
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if gui.is_none() {
                return Ok(());
            }
            if let Some(default) = cosmic_default(dirs) {
                fs::read_to_string(&default)
                    .with_context(|| format!("reading {}", default.display()))?
            } else {
                format!("{CREATED}[]\n")
            }
        }
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    if gui.is_none() && !text.contains(COSMIC_START) {
        return Ok(());
    }
    let edited = || {
        anyhow!(
            "check the actions in {} before trying again",
            path.display()
        )
    };
    let trimmed = cosmic_list(&text);
    if !trimmed.starts_with('[') || !trimmed.trim_end().ends_with(']') {
        return Err(edited());
    }
    let (head, rest) = text.split_at(text.len() - trimmed.len() + 1);
    let tail = if let Some(actions) = rest.strip_prefix(COSMIC_START) {
        let (hash, actions) = actions.split_once('\n').ok_or_else(edited)?;
        let (ours, tail) = actions.split_once(COSMIC_END).ok_or_else(edited)?;
        // A user may have inserted an action between ours.
        if content_hash(ours).trim_end() != hash {
            return Err(edited());
        }
        tail
    } else {
        rest
    };
    if tail.contains(COSMIC_START) || tail.contains(COSMIC_END) {
        return Err(edited());
    }
    if let Some(gui) = gui {
        write_atomic(path, &format!("{head}{}{tail}", cosmic_actions(gui)?))
    } else if head == format!("{CREATED}[") && tail == "]\n" && !path.is_symlink() {
        fs::remove_file(path).with_context(|| format!("removing {}", path.display()))
    } else {
        write_atomic(path, &format!("{head}{tail}"))
    }
}

pub fn register(dirs: &Dirs, gui: &Path) -> Result<Vec<String>> {
    let exec = exec_quote(gui);

    let mut kde = format!(
        "# {MARK}\n[Desktop Entry]\nType=Service\nMimeType={MIME_TYPES}\nActions={}\n\
         X-KDE-Submenu=HatchZip\nIcon=archive-extract\n",
        ACTIONS.iter().map(|a| a.id).collect::<Vec<_>>().join(";") + ";"
    );
    // Every selected archive goes to one window, which works through them
    // one after another, checking the space for each just before it starts.
    for a in ACTIONS {
        kde.push_str(&format!(
            "\n[Desktop Action {}]\nName={}\nIcon=archive-extract\nExec={exec} {} %F\n",
            a.id, a.label, a.flag
        ));
    }
    write(&kde_file(dirs), &kde, true)?;
    // A file of its own: the archive one is a submenu limited to archive
    // types, and this entry sits at the top level on folders.
    let kde_pack = format!(
        "# {MARK}\n[Desktop Entry]\nType=Service\nMimeType=inode/directory;\nActions={id};\n\
         \n[Desktop Action {id}]\nName={}\nIcon=package-x-generic\nExec={exec} {} %F\n",
        PACK.label,
        PACK.flag,
        id = PACK.id,
    );
    write(&kde_pack_file(dirs), &kde_pack, true)?;

    for a in ACTIONS {
        // GNOME Files hands over every selected path, one per line. Split on
        // newlines only, with globbing off, so spaces and stars in names
        // survive.
        let script = format!(
            "#!/bin/sh\n# {MARK}\n[ -n \"$NAUTILUS_SCRIPT_SELECTED_FILE_PATHS\" ] || exit 0\n\
             IFS='\n'\nset -f\nexec {} {} $NAUTILUS_SCRIPT_SELECTED_FILE_PATHS\n",
            sh_quote(gui),
            a.flag
        );
        write(&nautilus_file(dirs, a.label), &script, true)?;

        let nemo = format!(
            "# {MARK}\n[Nemo Action]\nName={} with HatchZip\nIcon-Name=archive-extract\n\
             Exec={exec} {} %F\nSelection=notnone\nExtensions={};\n",
            a.label,
            a.flag,
            EXTENSIONS.join(";")
        );
        write(&nemo_file(dirs, a.id), &nemo, false)?;

        // The same names and conditions as Nemo's. libfm-qt reads a missing
        // `Matchcase` as true unlike the draft, so it is spelled out.
        let action = fm_action(
            gui,
            &format!("{} with HatchZip", a.label),
            "archive-extract",
            a.flag,
            &format!(
                "Basenames={};\nMatchcase=false\n",
                EXTENSIONS
                    .iter()
                    .map(|e| format!("*.{e}"))
                    .collect::<Vec<_>>()
                    .join(";")
            ),
        );
        write(&fm_action_file(dirs, a.id), &action, false)?;
    }
    // GNOME Files can't limit a script to folders; the GUI refuses anything
    // else it is handed with `--pack`.
    let script = format!(
        "#!/bin/sh\n# {MARK}\n[ -n \"$NAUTILUS_SCRIPT_SELECTED_FILE_PATHS\" ] || exit 0\n\
         IFS='\n'\nset -f\nexec {} {} $NAUTILUS_SCRIPT_SELECTED_FILE_PATHS\n",
        sh_quote(gui),
        PACK.flag
    );
    write(&nautilus_pack_file(dirs), &script, true)?;
    let nemo = format!(
        "# {MARK}\n[Nemo Action]\nName={}\nIcon-Name=package-x-generic\n\
         Exec={exec} {} %F\nSelection=notnone\nExtensions=dir;\n",
        PACK.label, PACK.flag,
    );
    write(&nemo_file(dirs, PACK.id), &nemo, false)?;
    let action = fm_action(
        gui,
        PACK.label,
        "package-x-generic",
        PACK.flag,
        "MimeTypes=inode/directory;\n",
    );
    write(&fm_action_file(dirs, PACK.id), &action, false)?;

    Ok(vec![
        match cosmic_update(dirs, Some(gui)) {
            Ok(()) => format!("COSMIC Files: {}", dirs.config.join(COSMIC_KEY).display()),
            Err(e) => format!("COSMIC Files: skipped, {e:#}"),
        },
        format!("Dolphin: {}", kde_file(dirs).display()),
        format!(
            "GNOME Files: {}",
            dirs.data.join("nautilus/scripts").display()
        ),
        format!("Nemo: {}", dirs.data.join("nemo/actions").display()),
        format!(
            "Caja and PCManFM-Qt: {}",
            dirs.data.join("file-manager/actions").display()
        ),
        // A Thunar file HatchZip can't edit costs only the Thunar menu.
        match thunar_register(dirs, gui) {
            Ok(()) => format!(
                "Thunar: {} (run `thunar -q` so a running Thunar reads it)",
                thunar_file(dirs).display()
            ),
            Err(e) => format!("Thunar: skipped, {e:#}"),
        },
    ])
}

/// Returns a line for each menu that was skipped, such as a Thunar file
/// HatchZip can't edit; the others are still removed.
pub fn unregister(dirs: &Dirs) -> Result<Vec<String>> {
    let mut paths = vec![
        kde_file(dirs),
        kde_pack_file(dirs),
        nautilus_pack_file(dirs),
        nemo_file(dirs, PACK.id),
    ];
    for a in ACTIONS {
        paths.push(nautilus_file(dirs, a.label));
        paths.push(nemo_file(dirs, a.id));
    }
    paths.extend(fm_action_files(dirs));
    for p in paths {
        match fs::remove_file(&p) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("removing {}", p.display()));
            }
            _ => {}
        }
    }
    let mut skipped = Vec::new();
    if let Err(e) = thunar_unregister(dirs) {
        skipped.push(format!("Thunar: skipped, {e:#}"));
    }
    if let Err(e) = cosmic_update(dirs, None) {
        skipped.push(format!("COSMIC Files: skipped, {e:#}"));
    }
    Ok(skipped)
}

/// Repair older installations once. Don't keep trying to edit a shared
/// list that COSMIC Files or the user has changed.
pub fn is_registered(dirs: &Dirs) -> bool {
    let kde = kde_file(dirs).exists();
    let fm = fm_action_files(dirs).all(|p| p.exists());
    ((kde && kde_pack_file(dirs).exists())
        || thunar_text(dirs)
            .is_some_and(|xml| xml.contains(&format!("{THUNAR_ID_PREFIX}{}<", PACK.id))))
        && (!kde || (fm && cosmic_registered(dirs)))
}

fn cosmic_registered(dirs: &Dirs) -> bool {
    match fs::read_to_string(dirs.config.join(COSMIC_KEY)) {
        Ok(text) => {
            !cosmic_list(&text).starts_with('[')
                || !text.trim_end().ends_with(']')
                || text.contains(COSMIC_START)
                || text.contains(COSMIC_END)
        }
        Err(e) => e.kind() != io::ErrorKind::NotFound,
    }
}

pub fn has_archive_entries(dirs: &Dirs) -> bool {
    kde_file(dirs).exists()
        || fm_action_file(dirs, ACTIONS[0].id).exists()
        || thunar_text(dirs).is_some()
}

/// The user's Thunar file, when it holds any of HatchZip's actions.
fn thunar_text(dirs: &Dirs) -> Option<String> {
    fs::read_to_string(thunar_file(dirs))
        .ok()
        .filter(|xml| parse_uca(xml).is_some_and(|uca| uca.actions.iter().any(|(_, ours)| *ours)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<OsString> {
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| OsString::from(v))
        }
    }

    #[test]
    fn relative_xdg_paths_are_ignored() {
        let home = Some(PathBuf::from("/home/u"));
        let d = dirs_from(
            env(&[
                ("XDG_DATA_HOME", "rel/data"),
                ("XDG_CONFIG_HOME", "./cfg"),
                ("XDG_CONFIG_DIRS", "rel:/opt/xdg:also/rel"),
            ]),
            home.clone(),
        )
        .unwrap();
        assert_eq!(d.data, Path::new("/home/u/.local/share"));
        assert_eq!(d.config, Path::new("/home/u/.config"));
        assert_eq!(d.system_config, vec![PathBuf::from("/opt/xdg")]);

        let d = dirs_from(env(&[("XDG_CONFIG_DIRS", "rel:other")]), home.clone()).unwrap();
        assert_eq!(d.system_config, vec![PathBuf::from("/etc/xdg")]);

        let d = dirs_from(
            env(&[
                ("XDG_DATA_HOME", "/x/data"),
                ("XDG_CONFIG_HOME", "/x/config"),
                ("XDG_CONFIG_DIRS", "/a:/b"),
            ]),
            None,
        )
        .unwrap();
        assert_eq!(d.data, Path::new("/x/data"));
        assert_eq!(d.config, Path::new("/x/config"));
        assert_eq!(d.system_config, [PathBuf::from("/a"), PathBuf::from("/b")]);

        assert!(dirs_from(env(&[("XDG_DATA_HOME", "rel")]), None).is_err());
        assert!(current_dirs().is_ok_and(|d| d.data.is_absolute() && d.config.is_absolute()));
    }

    fn dirs(tmp: &Path) -> Dirs {
        Dirs {
            data: tmp.join("data"),
            config: tmp.join("config"),
            system_config: vec![tmp.join("xdg")],
        }
    }

    #[test]
    fn cosmic_preserves_other_presets_and_updates_the_launcher() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = dirs(tmp.path());
        let path = dirs.config.join(COSMIC_KEY);
        let mine = "  [\n // my command\n (name: \"Mine\", steps: [\"mine %F\"])\n]\n";
        write(&path, mine, false).unwrap();
        register(&dirs, Path::new("/old")).unwrap();
        fs::write(&path, mine).unwrap();
        assert!(crate::is_outdated(&dirs));
        register(&dirs, Path::new("/old")).unwrap();
        assert!(is_registered(&dirs));
        let gui = Path::new("/opt/It's 100% \"new\".AppImage");
        register(&dirs, gui).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("/old"));
        assert_eq!(text.matches("selection: Files").count(), ACTIONS.len());
        assert!(text.contains("selection: Folders, confirm: false"));
        assert!(text.contains(r#"'/opt/It'\\''s 100% \"new\".AppImage' --pack %F"#));
        for a in ACTIONS {
            assert!(text.contains(&format!("{} %F", a.flag)));
        }
        assert!(text.contains("Extract here\", selection: Files, confirm: true"));
        assert!(unregister(&dirs).unwrap().is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), mine);
    }

    #[test]
    fn cosmic_does_not_hide_distribution_presets() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = dirs(tmp.path());
        let default = dirs.data.join(COSMIC_KEY);
        let presets = "// System actions\n [\n    (name: \"Default\", steps: [\"viewer %F\"])\n]\n";
        write(&default, presets, false).unwrap();
        let path = dirs.config.join(COSMIC_KEY);
        let gui = Path::new("/bin/hatchzip-gui");
        register(&dirs, gui).unwrap();
        let installed = fs::read_to_string(&path).unwrap();
        assert!(installed.contains("viewer %F"));
        assert!(installed.contains("--extract-here %F"));
        assert!(is_registered(&dirs));
        register(&dirs, gui).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), installed);
        assert!(unregister(&dirs).unwrap().is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), presets);
        assert_eq!(fs::read_to_string(&default).unwrap(), presets);
    }

    #[test]
    fn cosmic_leaves_unrecognized_or_edited_actions_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = dirs(tmp.path());
        let path = dirs.config.join(COSMIC_KEY);
        let gui = Path::new("/bin/hatchzip-gui");
        register(&dirs, gui).unwrap();
        let edited = fs::read_to_string(&path)
            .unwrap()
            .replace("--pack", "--mine");
        for text in ["(unknown)", &edited] {
            fs::write(&path, text).unwrap();
            let places = register(&dirs, gui).unwrap();
            assert!(
                places
                    .iter()
                    .any(|p| p.starts_with("COSMIC Files: skipped"))
            );
            assert!(kde_file(&dirs).exists());
            unregister(&dirs).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
    }

    /// The text of each element named `name`, with XML's references undone.
    fn texts(xml: &str, name: &str) -> Vec<String> {
        let (open, close) = (format!("<{name}>"), format!("</{name}>"));
        xml.split(&open)
            .skip(1)
            .map(|s| {
                s[..s.find(&close).unwrap()]
                    .replace("&lt;", "<")
                    .replace("&gt;", ">")
                    .replace("&quot;", "\"")
                    .replace("&apos;", "'")
                    .replace("&amp;", "&")
            })
            .collect()
    }

    fn ours(uca: &Uca) -> usize {
        uca.actions.iter().filter(|(_, ours)| *ours).count()
    }

    #[test]
    fn uca_parser_finds_the_root_and_only_hatchzips_actions() {
        let xml = "\u{feff}<?xml version=\"1.0\"?>\n<!DOCTYPE actions [<!ENTITY x \"y\">]>\n\
                   <!-- </actions> <action><unique-id>hatchzip-x</unique-id></action> -->\n\
                   <actions>\n\
                   <action><unique-id>1-1</unique-id>\
                   <command>hatchzip-gui &amp;&#38;&#x26; <![CDATA[ </action> & ]]></command></action>\n\
                   <action><unique-id> hatchzip-test </unique-id></action>\n\
                   <action><name>no id of its own</name></action>\n\
                   <action><x><unique-id>hatchzip-nested</unique-id></x><unique-id>2-2</unique-id></action>\n\
                   <action><unique-id>3-3</unique-id><x><unique-id>hatchzip-after</unique-id></x></action>\n\
                   <action/>\n\
                   <other><action><unique-id>hatchzip-deep</unique-id></action></other>\n\
                   </actions>\n";
        let uca = parse_uca(xml).unwrap();
        assert!(!uca.self_closing);
        assert!(xml[uca.root_open.clone()] == *"<actions>");
        assert!(xml[uca.root_close..].starts_with("</actions>\n"));
        // Six direct children named `action`; the one under `<other>` and
        // the one in the comment are not.
        let found: Vec<_> = uca.actions.iter().map(|(_, o)| *o).collect();
        assert_eq!(found, [false, true, false, false, false, false]);
        for (r, _) in &uca.actions {
            assert!(xml[r.clone()].starts_with("<action"));
            assert!(xml[r.clone()].ends_with("</action>") || xml[r.clone()].ends_with("/>"));
        }

        let uca = parse_uca("<actions/>").unwrap();
        assert!(uca.self_closing && uca.actions.is_empty());
        assert_eq!(uca.root_close, "<actions/>".len());
    }

    #[test]
    fn uca_parser_refuses_what_thunar_would_drop() {
        for bad in [
            "",
            "text <actions></actions>",
            "<actions></actions> text",
            "<actions></actions><actions></actions>",
            "<other></other>",
            "<actions><action></actions>",
            "<actions></action></actions>",
            "<actions>a & b</actions>",
            "<actions>&nbsp;</actions>",
            "<actions>&#;</actions>",
            "<actions>&#xzz;</actions>",
            "<actions a=\"&\"></actions>",
            "<actions><!-- never closed </actions>",
            "<![CDATA[x]]><actions></actions>",
            "<actions></actions><!DOCTYPE actions>",
            "<actions><action</actions>",
            "<actions><></actions>",
        ] {
            assert!(parse_uca(bad).is_none(), "{bad:?}");
        }
        assert!(entities_ok("&amp;&lt;&gt;&quot;&apos;&#9;&#x1F;"));
        assert_eq!(tag_len("<a b=\"x>y\">z"), Some(11));
        assert_eq!(tag_len("<a b='>'>"), Some(9));
        assert_eq!(tag_len("<a <b>"), None);
        assert_eq!(doctype_len("<!DOCTYPE a [<!ENTITY b \">\">]>x"), Some(30));
        assert_eq!(doctype_len("<!DOCTYPE a>x"), Some(12));
    }

    /// Taking HatchZip's actions out leaves every other byte, including the
    /// user's spacing and an action on the same line as one of HatchZip's.
    #[test]
    fn removing_hatchzips_actions_keeps_every_other_byte() {
        let mine = "<actions>\n\t<action><unique-id>1-1</unique-id></action>\n</actions>\n";
        let with = "<actions>\n\t<action><unique-id>1-1</unique-id></action>\n\
                    \t<action><unique-id>hatchzip-a</unique-id></action>\n\
                    <action><unique-id>hatchzip-b</unique-id></action>\n</actions>\n";
        assert_eq!(thunar_without_ours(with, &parse_uca(with).unwrap()), mine);
        let inline = "<actions><action><unique-id>hatchzip-a</unique-id></action>\
                      <action><unique-id>1-1</unique-id></action></actions>";
        assert_eq!(
            thunar_without_ours(inline, &parse_uca(inline).unwrap()),
            "<actions><action><unique-id>1-1</unique-id></action></actions>"
        );
    }

    #[test]
    fn fingerprints_ignore_what_thunar_rewrites() {
        let a = action_fingerprint(
            "<action><icon></icon><name>N</name><name xml:lang=\"de\">D</name>\
             <unique-id>1-1</unique-id><range/><command>c</command><directories/></action>",
        );
        let b = action_fingerprint(
            "<action>\n  <command>c</command>\n  <name>N</name>\n  <unique-id>9-9</unique-id>\
             \n  <range></range>\n  <directories/>\n</action>",
        );
        assert_eq!(a, b);
        assert_ne!(
            a,
            action_fingerprint("<action><name>N</name><command>c</command></action>"),
            "a flag counts by being there"
        );
    }

    #[test]
    fn paths_are_escaped_for_xml() {
        assert_eq!(
            xml_escape("a&b<c>\"d'e&amp;"),
            "a&amp;b&lt;c&gt;&quot;d'e&amp;amp;"
        );
        let gui = Path::new("/opt/a&b <c>/\"d\" 'e' 100%/hatchzip-gui");
        let xml = thunar_actions(gui);
        let doc = format!("<actions>\n{xml}</actions>\n");
        let uca = parse_uca(&doc).unwrap();
        assert_eq!(ours(&uca), ACTIONS.len() + 1);
        let program = "'/opt/a&b <c>/\"d\" '\\''e'\\'' 100%%/hatchzip-gui'";
        let mut want: Vec<_> = ACTIONS
            .iter()
            .map(|a| format!("{program} {} %F", a.flag))
            .collect();
        want.push(format!("{program} {} %F", PACK.flag));
        assert_eq!(texts(&doc, "command"), want);
        let mut names: Vec<_> = ACTIONS.iter().map(|a| a.label.to_owned()).collect();
        names.push(PACK.label.to_owned());
        assert_eq!(texts(&doc, "name"), names);
    }

    /// Every menu file is written whole each time, and Thunar's file gets
    /// HatchZip's actions once whatever was there.
    #[test]
    fn a_second_register_duplicates_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = dirs(tmp.path());
        let gui = Path::new("/opt/a&b <c>/hatchzip-gui");
        let mut files = vec![kde_file(&dirs), kde_pack_file(&dirs), thunar_file(&dirs)];
        files.extend(ACTIONS.iter().map(|a| nemo_file(&dirs, a.id)));
        files.push(nemo_file(&dirs, PACK.id));
        files.extend(fm_action_files(&dirs));

        register(&dirs, gui).unwrap();
        let first: Vec<_> = files
            .iter()
            .map(|f| fs::read_to_string(f).unwrap())
            .collect();
        register(&dirs, gui).unwrap();
        let second: Vec<_> = files
            .iter()
            .map(|f| fs::read_to_string(f).unwrap())
            .collect();
        assert_eq!(first, second);

        let kde = &second[0];
        for a in ACTIONS {
            let section = format!("[Desktop Action {}]\n", a.id);
            assert_eq!(kde.matches(&section).count(), 1, "{}", a.id);
        }
        assert!(kde.contains("Exec=\"/opt/a&b <c>/hatchzip-gui\" --extract-here %F\n"));
        assert_eq!(
            fs::metadata(&files[0]).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let nemo = fs::read_to_string(nemo_file(&dirs, "test")).unwrap();
        assert!(nemo.contains("\nName=Test archive with HatchZip\n"));
        assert!(nemo.contains("\nExec=\"/opt/a&b <c>/hatchzip-gui\" --test %F\n"));
        assert!(nemo.contains(&format!("\nExtensions={};\n", EXTENSIONS.join(";"))));
        let nemo_pack = fs::read_to_string(nemo_file(&dirs, PACK.id)).unwrap();
        assert!(nemo_pack.contains("\nExtensions=dir;\n"));

        let uca = parse_uca(&second[2]).unwrap();
        assert_eq!(ours(&uca), ACTIONS.len() + 1);
        for a in ACTIONS.iter().chain([&PACK]) {
            let id = format!("<unique-id>hatchzip-{}</unique-id>", a.id);
            assert_eq!(second[2].matches(&id).count(), 1, "{}", a.id);
        }
        assert!(is_registered(&dirs));
    }

    /// Unregister takes out only the actions whose own id is HatchZip's:
    /// not a user action that mentions HatchZip elsewhere, nor one in a
    /// comment.
    #[test]
    fn unregister_leaves_the_users_actions() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = dirs(tmp.path());
        let gui = Path::new("/usr/bin/hatchzip-gui");
        let mine = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
                    <!-- <action><unique-id>hatchzip-test</unique-id></action> -->\n<actions>\n\
                    <action>\n\t<name>Mine &amp; yours</name>\n\t<unique-id>1-1</unique-id>\n\
                    \t<command>hatchzip-gui --test %F</command>\n\
                    \t<description>hatchzip-test</description>\n</action>\n\
                    <action>\n\t<name>Deeper</name>\n\
                    \t<unique-id>2-2</unique-id>\n\t<x><unique-id>hatchzip-test</unique-id></x>\n\
                    </action>\n</actions>\n";
        fs::create_dir_all(thunar_file(&dirs).parent().unwrap()).unwrap();
        fs::write(thunar_file(&dirs), mine).unwrap();

        register(&dirs, gui).unwrap();
        let text = fs::read_to_string(thunar_file(&dirs)).unwrap();
        assert!(text.starts_with(&mine[..mine.len() - "</actions>\n".len()]));
        assert_eq!(ours(&parse_uca(&text).unwrap()), ACTIONS.len() + 1);
        assert!(!thunar_created_mark(&dirs).exists());

        assert!(unregister(&dirs).unwrap().is_empty());
        assert_eq!(fs::read_to_string(thunar_file(&dirs)).unwrap(), mine);
        assert!(!kde_file(&dirs).exists() && !kde_pack_file(&dirs).exists());
        assert!(!nemo_file(&dirs, PACK.id).exists());
        assert!(!is_registered(&dirs));
        // A second unregister changes nothing.
        assert!(unregister(&dirs).unwrap().is_empty());
        assert_eq!(fs::read_to_string(thunar_file(&dirs)).unwrap(), mine);
    }

    /// A user file that is only `<actions/>` hides the system's actions on
    /// purpose, and stays an actions file once HatchZip's are gone.
    #[test]
    fn a_self_closing_root_is_opened_and_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = dirs(tmp.path());
        fs::create_dir_all(thunar_file(&dirs).parent().unwrap()).unwrap();
        fs::write(thunar_file(&dirs), "<actions />\n").unwrap();
        register(&dirs, Path::new("/usr/bin/hatchzip-gui")).unwrap();
        let text = fs::read_to_string(thunar_file(&dirs)).unwrap();
        assert!(text.starts_with("<actions>\n  <action>"), "{text}");
        assert!(text.ends_with("</actions>\n"), "{text}");
        unregister(&dirs).unwrap();
        let left = fs::read_to_string(thunar_file(&dirs)).unwrap();
        let uca = parse_uca(&left).unwrap();
        assert!(uca.actions.is_empty(), "{left}");
    }

    /// GKeyFile's reading of a value: `\\`, `\n`, `\r`, `\t` and `\s`.
    fn key_file_value(text: &str, key: &str) -> String {
        let line = text
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{key}=")))
            .unwrap();
        let mut out = String::new();
        let mut chars = line.chars();
        while let Some(c) = chars.next() {
            if c != '\\' {
                out.push(c);
                continue;
            }
            out.push(match chars.next().unwrap() {
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                's' => ' ',
                c => c,
            });
        }
        out
    }

    /// Caja and PCManFM-Qt: register adds one file per entry in
    /// `$XDG_DATA_HOME/file-manager/actions`, a second register adds none,
    /// and unregister takes out only those, leaving the user's own.
    #[test]
    fn file_manager_actions_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = dirs(tmp.path());
        let folder = dirs.data.join("file-manager/actions");
        fs::create_dir_all(&folder).unwrap();
        let mine = "[Desktop Entry]\nType=Action\nName=Mine\nProfiles=p;\n\
                    \n[X-Action-Profile p]\nExec=hatchzip-gui --test %F\n";
        fs::write(folder.join("mine.desktop"), mine).unwrap();
        fs::write(folder.join("hatchzip-mine.desktop"), mine).unwrap();
        let gui = Path::new("/opt/a\\b 100%/it's\n/hatchzip-gui");

        assert!(!is_registered(&dirs));
        let places = register(&dirs, gui).unwrap();
        assert!(
            places
                .iter()
                .any(|p| p.starts_with("Caja and PCManFM-Qt: "))
        );
        assert!(is_registered(&dirs) && !crate::is_outdated(&dirs));
        let first: Vec<_> = fm_action_files(&dirs)
            .map(|f| fs::read_to_string(f).unwrap())
            .collect();
        register(&dirs, gui).unwrap();
        let second: Vec<_> = fm_action_files(&dirs)
            .map(|f| fs::read_to_string(f).unwrap())
            .collect();
        assert_eq!(first, second);
        let mut names: Vec<_> = fs::read_dir(&folder)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        let mut want: Vec<_> = ACTIONS
            .iter()
            .chain([&PACK])
            .map(|a| format!("hatchzip-{}.desktop", a.id))
            .chain(["hatchzip-mine.desktop".into(), "mine.desktop".into()])
            .collect();
        want.sort();
        assert_eq!(names, want, "one file per entry, nothing duplicated");

        let program = "'/opt/a\\b 100%%/it'\\''s\n/hatchzip-gui'";
        for (a, text) in ACTIONS.iter().zip(&second) {
            assert!(text.contains("\nType=Action\n"), "{text}");
            assert!(text.contains(&format!("\nName={} with HatchZip\n", a.label)));
            assert_eq!(text.matches("[X-Action-Profile main]").count(), 1);
            assert_eq!(
                key_file_value(text, "Exec"),
                format!("{program} {} %F", a.flag)
            );
            let basenames: Vec<_> = EXTENSIONS.iter().map(|e| format!("*.{e}")).collect();
            assert!(text.contains(&format!("\nBasenames={};\n", basenames.join(";"))));
            assert!(text.contains("\nMatchcase=false\n"));
            assert!(!text.contains("MimeTypes="));
        }
        let pack = &second[ACTIONS.len()];
        assert!(pack.contains("\nName=Pack with HatchZip\n"));
        assert!(pack.contains("\nMimeTypes=inode/directory;\n"));
        assert!(!pack.contains("Basenames="));
        assert_eq!(key_file_value(pack, "Exec"), format!("{program} --pack %F"));

        // An install from before these entries existed is outdated.
        fs::remove_file(fm_action_file(&dirs, PACK.id)).unwrap();
        assert!(!is_registered(&dirs) && crate::is_outdated(&dirs));
        register(&dirs, gui).unwrap();
        assert!(is_registered(&dirs));

        assert!(unregister(&dirs).unwrap().is_empty());
        assert!(fm_action_files(&dirs).all(|f| !f.exists()));
        assert_eq!(
            fs::read_to_string(folder.join("mine.desktop")).unwrap(),
            mine
        );
        assert_eq!(
            fs::read_to_string(folder.join("hatchzip-mine.desktop")).unwrap(),
            mine
        );
        assert!(!is_registered(&dirs) && !crate::is_outdated(&dirs));
    }

    #[test]
    fn exec_quote_escapes_for_key_file_and_exec() {
        assert_eq!(
            exec_quote(Path::new("/usr/bin/hatchzip-gui")),
            "\"/usr/bin/hatchzip-gui\""
        );
        let weird = Path::new("/opt/a\\b\"c$d`e 100%\nf\tg/hatchzip-gui");
        let raw = format!("Exec={} %F\n", exec_quote(weird));
        assert_eq!(
            key_file_value(&raw, "Exec"),
            "\"/opt/a\\\\b\\\"c\\$d\\`e 100%%\nf\tg/hatchzip-gui\" %F"
        );
    }
}
