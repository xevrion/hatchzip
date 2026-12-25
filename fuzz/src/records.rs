//! The targets for the files a run leaves for the next one to read back: the
//! journals of `pack --remove-sources` and `convert`, the record of an
//! extraction whose volumes were picked from several folders, and the
//! progress files of an archive handed over open.
//!
//! Each input is a few little-endian `u16` lengths, then the files, the
//! archive in the rest. The paths, file numbers and checksums a run would
//! have written differ per process or are ones a mutation would almost never
//! get right, so placeholders such as `@DIR@` stand for them.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use hatchzip_core::archive::storage::Reads;
use hatchzip_core::convert;
use hatchzip_core::engine::Progress;
use hatchzip_core::journal::{Journal, Paths};
use hatchzip_core::pack::remove as pack;
use hatchzip_core::pack::{Method, Password};
use hatchzip_core::replace;
use hatchzip_core::session::{self, Output, State};
use serde_json::{Value, json};

use crate::{
    DIR, FOLDERS_CRC, MAX_INPUT, PASSWORD, TAIL_CRC, decode, folder, remove, short_enough,
    state_folder,
};

/// Stands for the bytes of the archive's own path, as a JSON list, which a
/// record names the archive by.
const KEY: &str = "@KEY@";
/// Stands for the file number of the archive, or of the ZIP it became.
const FILE: &str = "@FILE@";
/// Stand for the file number and volume number of the folder a pack or a
/// conversion works on, and the file number of the one it is in.
const FOLDER_FILE: &str = "@FOLDER_FILE@";
const FOLDER_VOLUME: &str = "@FOLDER_VOLUME@";
const BESIDE: &str = "@BESIDE@";

/// Splits `data` after `N` lengths into that many pieces and the rest.
pub(crate) fn pieces<const N: usize>(data: &[u8]) -> Option<([&[u8]; N], &[u8])> {
    let mut rest = data.get(2 * N..)?;
    let pieces = std::array::from_fn(|i| {
        let len = usize::from(u16::from_le_bytes([data[2 * i], data[2 * i + 1]]));
        let (piece, after) = rest.split_at(len.min(rest.len()));
        rest = after;
        piece
    });
    Some((pieces, rest))
}

/// `text` with each placeholder replaced. The rest of it stays as it is,
/// UTF-8 or not: a pack's journal is only text up to its first newline.
pub(crate) fn filled(text: &[u8], values: &[(&str, String)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text;
    while let Some((&byte, after)) = rest.split_first() {
        let here = values.iter().find(|v| rest.starts_with(v.0.as_bytes()));
        if let Some((placeholder, value)) = here {
            out.extend_from_slice(value.as_bytes());
            rest = &rest[placeholder.len()..];
        } else {
            out.push(byte);
            rest = after;
        }
    }
    out
}

/// `path` as it is written inside a JSON string.
pub(crate) fn quoted(path: &Path) -> String {
    let text = json!(path.to_string_lossy()).to_string();
    text[1..text.len() - 1].to_owned()
}

/// A fresh, empty folder for one input, and none of the last one's records.
fn fresh() -> PathBuf {
    let dir = folder().join("run");
    remove(&dir);
    fs::create_dir_all(&dir).expect("creating the folder for the input");
    remove(&state_folder(folder()));
    dir
}

fn write(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().expect("a file has a folder")).expect("creating a folder");
    fs::write(path, bytes).expect("writing a fuzz file");
}

/// Everything below `dir`: each file's bytes, each link's target and each
/// folder, by path.
///
/// A restore gives a file or folder the mode its journal names, which can be
/// one its owner can't read, such as 0000. The owner gets read access back
/// first, so what was restored is still compared by its bytes.
fn tree(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn allow(path: &Path, bits: u32) {
        let mode = fs::symlink_metadata(path)
            .expect("reading a fuzz file")
            .mode();
        if mode & bits != bits {
            fs::set_permissions(path, fs::Permissions::from_mode((mode | bits) & 0o7777))
                .expect("giving the owner access to a fuzz file");
        }
    }
    fn add(dir: &Path, found: &mut BTreeMap<PathBuf, Vec<u8>>) {
        allow(dir, 0o500);
        for entry in fs::read_dir(dir).expect("listing a fuzz folder") {
            let path = entry.expect("listing a fuzz folder").path();
            let kind = fs::symlink_metadata(&path).expect("reading a fuzz file");
            let held = if kind.is_dir() {
                add(&path, found);
                b"a folder".to_vec()
            } else if kind.is_symlink() {
                let to = fs::read_link(&path).expect("reading a fuzz link");
                to.into_os_string().into_encoded_bytes()
            } else {
                allow(&path, 0o400);
                fs::read(&path).expect("reading a fuzz file")
            };
            found.insert(path, held);
        }
    }
    let mut found = BTreeMap::new();
    if dir.exists() {
        add(dir, &mut found);
    }
    found
}

/// The name of the file the record about `archive` is kept under.
fn record_name(archive: &Path) -> String {
    format!(
        "{:08x}.json",
        crc32fast::hash(archive.as_os_str().as_encoded_bytes())
    )
}

/// Set in the first byte of a `pack_journal` input: the archive already has
/// its own name, as it does once it is complete.
const NAMED: u8 = 0x80;
/// The lines after the journal's first are the records of its log, each still
/// to be framed by its length and CRC-32. Without it they are the log as it
/// is on the disk, where a mutation only ever makes a record a torn one.
const FRAMED: u8 = 0x40;

/// Takes `data` as a pack that removes its sources cut short: how it goes on
/// in the first byte, the length of the journal in the next two, then the
/// journal and the archive written so far. A drive moved to another computer
/// brings such a pair along, and anyone can put one next to a folder, so
/// `pack --finish` and `pack --restore --into` take them without a record of
/// the pack. Neither may delete, write over or change anything in a folder:
/// the target puts files in the folder the pack took its own from, and in
/// the one the files go back to, and checks they are all as they were. What
/// comes back lands in that folder and nowhere else.
///
/// The same pair with a record that vouches for it is planned as a resume,
/// which writes nothing at all.
pub fn pack_journal(data: &[u8]) {
    if data.len() > crate::MAX_SALVAGE_INPUT {
        return;
    }
    let Some((&how, data)) = data.split_first() else {
        return;
    };
    let Some(([journal], archive)) = pieces::<1>(data) else {
        return;
    };
    let dir = fresh();
    let (source, into) = (dir.join("source"), dir.join("into"));
    let zip = dir.join("p.zip");
    // The seeds pack files of these names too, so some are in the way.
    for folder in [&source, &into] {
        write(&folder.join("z.txt"), b"the person's own");
        write(&folder.join("sub/two.txt"), b"the person's own too");
    }
    let of = fs::metadata(&source).expect("reading the packed folder");
    let journal = filled(
        journal,
        &[
            (DIR, quoted(&dir)),
            (FOLDER_FILE, of.ino().to_string()),
            (FOLDER_VOLUME, of.dev().to_string()),
            (BESIDE, inode(&dir)),
        ],
    );
    let suffixed = |suffix: &str| {
        let mut name = zip.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    };
    let journal = if how & FRAMED != 0 {
        framed(&journal)
    } else {
        journal
    };
    write(&suffixed(pack::JOURNAL_SUFFIX), &journal);
    let work = suffixed(pack::WORK_SUFFIX);
    write(if how & NAMED != 0 { &zip } else { &work }, archive);

    // What looks at the journal without following it.
    let before = tree(&dir);
    let _ = pack::restoring(&zip);
    let _ = pack::protected(&zip);
    let _ = pack::packs_from(&zip, &source);
    let stop = AtomicBool::new(false);
    let how = how & !(NAMED | FRAMED);
    let mut unfinished = false;
    match how {
        0 => {
            let id = serde_json::from_slice::<Value>(first_line(&journal))
                .ok()
                .and_then(|j| Some(j.get("id")?.as_str()?.to_owned()));
            let record = json!({ "archive": zip, "source": source, "id": id });
            let at = state_folder(folder()).join("outputs/packs");
            write(&at.join(record_name(&zip)), record.to_string().as_bytes());
            let _ = pack::interrupted(&source);
            let options = pack::Options {
                method: Method::Store,
                encrypt: false,
                keep_free: 0,
                keep_hard_links: true,
                drop_metadata: true,
                allow_sparse: true,
            };
            let _ = pack::plan(&source, &zip, &options);
            assert_eq!(tree(&dir), before, "planning a resume changed a file");
        }
        1 => {
            let _ = pack::finish(&zip, None, &stop);
        }
        _ => {
            let password = Password::new(PASSWORD).expect("the password is a valid one");
            let password = Some(&password);
            let done = pack::restore(&zip, Some(&into), password, 0, &stop, &mut progress);
            unfinished = done.is_err();
        }
    }
    let after = tree(&dir);
    for (path, held) in before.iter().filter(|(p, _)| !is_beside(p, &zip)) {
        // A file in the way of an entry waits here until the run is complete,
        // which puts it back.
        let aside = path.strip_prefix(&into).ok().filter(|_| unfinished);
        let aside = aside.map(|p| into.join(replace::FOLDER).join(p));
        assert!(
            after.get(path) == Some(held)
                || aside.is_some_and(|aside| after.get(&aside) == Some(held)),
            "{} was in the folder before and is not as it was",
            path.display()
        );
    }
    let restores = how > 1;
    for path in after.keys().filter(|p| !before.contains_key(*p)) {
        assert!(
            is_beside(path, &zip) || (restores && path.starts_with(&into)),
            "{} appeared outside the folder the files go back to",
            path.display()
        );
    }
}

/// Whether `path` is the archive `zip` or one of the files next to it that
/// are named after it.
fn is_beside(path: &Path, zip: &Path) -> bool {
    let name = zip.file_name().expect("an archive has a name");
    path.parent() == zip.parent()
        && path
            .file_name()
            .is_some_and(|n| n.as_encoded_bytes().starts_with(name.as_encoded_bytes()))
}

fn inode(path: &Path) -> String {
    let meta = fs::metadata(path).expect("reading a fuzz file");
    meta.ino().to_string()
}

/// `journal` with each line after the first as a record of the log.
fn framed(journal: &[u8]) -> Vec<u8> {
    let mut lines = journal.split(|&b| b == b'\n');
    let mut out = lines.next().unwrap_or_default().to_vec();
    out.push(b'\n');
    for record in lines {
        out.extend_from_slice(&(record.len() as u32).to_le_bytes());
        out.extend_from_slice(&crc32fast::hash(record).to_le_bytes());
        out.extend_from_slice(record);
    }
    out
}

fn first_line(bytes: &[u8]) -> &[u8] {
    bytes.split(|&b| b == b'\n').next().unwrap_or_default()
}

fn progress() -> Progress {
    Progress {
        on_bytes: Box::new(|_| {}),
        on_commit: Box::new(|_| {}),
    }
}

/// Takes `data` as a conversion cut short: the length of its journal, the
/// journal, and the archive. The journal is read as the next `hatchzip
/// convert` reads it, with a record that vouches for its id, since one
/// without is refused right after it parses, and is asked everything that run
/// asks before it goes on in either half. None of that writes anything.
pub fn convert_journal(data: &[u8]) {
    if data.len() > MAX_INPUT {
        return;
    }
    let Some(([journal], archive)) = pieces::<1>(data) else {
        return;
    };
    let dir = fresh();
    let places = convert::Places::new(&dir.join("a.7z"), &dir.join("a.zip"));
    write(&places.archive, archive);
    // What the archive of every seed holds, so its extraction is complete.
    write(&places.work.join("d/one.txt"), b"extracted");
    // A journal that knows the ZIP of a finished pack finds one there.
    let has_zip = journal.windows(FILE.len()).any(|w| w == FILE.as_bytes());
    if has_zip {
        write(&places.out, archive);
    }
    let of = fs::metadata(&places.work).expect("reading the work folder");
    let journal = filled(
        journal,
        &[
            (DIR, quoted(&dir)),
            (FOLDER_FILE, of.ino().to_string()),
            (FOLDER_VOLUME, of.dev().to_string()),
            (BESIDE, inode(&dir)),
            (
                FILE,
                if has_zip {
                    inode(&places.out)
                } else {
                    String::new()
                },
            ),
        ],
    );
    write(&places.journal, &journal);
    let id = serde_json::from_slice::<Value>(&journal)
        .ok()
        .and_then(|j| Some(j.get("id")?.as_str()?.to_owned()))
        .filter(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()));
    if let Some(id) = id {
        let record = json!({ "archive": places.archive, "out": places.out, "id": id });
        let at = state_folder(folder()).join("outputs/converts");
        write(
            &at.join(format!("{id}.json")),
            record.to_string().as_bytes(),
        );
    }

    let before = tree(&dir);
    if let Ok(Some(journal)) = convert::Journal::load(&places) {
        let _ = journal.made_work();
        let _ = journal.method();
        let _ = journal.zip(&places);
        let _ = journal.restoring(&places);
        let _ = journal.check_work(&places);
        let _ = journal.all_extracted(&places);
        let _ = journal.check_unpacked(&places);
        let _ = journal.check_extracted(&places);
        if let Ok(job) = crate::open(&places.archive, None) {
            let _ = journal.planned.check(&job);
        }
    }
    assert_eq!(tree(&dir), before, "reading a conversion changed a file");
}

/// Takes `data` as an extraction cut short whose second volume was picked
/// from another folder: the lengths of the journal, of this computer's record
/// of the run, of the saved index and of the first volume, then those and the
/// second volume. Only the record says where such a volume is and how to know
/// it, so the two are read together, as a resume without write access does.
pub fn volumes(data: &[u8]) {
    if data.len() > MAX_INPUT {
        return;
    }
    let Some(([journal, record, tail, first], second)) = pieces::<4>(data) else {
        return;
    };
    let dir = fresh();
    let primary = dir.join("a.zip.001");
    let picked = dir.join("elsewhere/a.zip.002");
    write(&primary, first);
    write(&picked, second);
    let paths = Paths::for_archive(&primary);
    let values = [
        (DIR, quoted(&dir)),
        (
            KEY,
            json!(primary.as_os_str().as_encoded_bytes()).to_string(),
        ),
        (TAIL_CRC, crc32fast::hash(tail).to_string()),
    ];
    write(&paths.journal, &filled(journal, &values));
    write(&paths.tail, tail);
    let records = state_folder(folder()).join("outputs");
    write(
        &records.join(record_name(&primary)),
        &filled(record, &values),
    );

    if Journal::load(&paths).is_ok_and(|(j, _)| !short_enough(&j)) {
        return;
    }
    let before = tree(&dir);
    let opened = session::open(
        &primary,
        &paths,
        Output::Default,
        None,
        false,
        None,
        &Arc::new(Reads::default()),
    );
    resumed(opened);
    assert_eq!(tree(&dir), before, "looking at a run changed a file");
}

/// Takes `data` as an extraction cut short of an archive handed over open, as
/// Android hands one over: the lengths of the journal, the saved index, the
/// folders file and the record of which file it was, then those and the
/// archive. The run goes on only with a file that record matches, which is
/// checked against bytes at offsets the record gives.
pub fn held(data: &[u8]) {
    if data.len() > MAX_INPUT {
        return;
    }
    let Some(([journal, tail, folders, identity], archive)) = pieces::<4>(data) else {
        return;
    };
    // The app deletes the archive itself, and goes on only with its own runs.
    session::front_end_deletes_archives();
    let dir = fresh();
    // Nothing is at the name the archive was given, which nothing may open.
    let archive_at = dir.join("handed-over");
    write(&archive_at, archive);
    let name = dir.join("a.zip");
    let paths = Paths::held(&name, &dir.join("progress"));
    let values = [
        (DIR, quoted(&dir)),
        (TAIL_CRC, crc32fast::hash(tail).to_string()),
        (FOLDERS_CRC, crc32fast::hash(folders).to_string()),
        (FILE, inode(&archive_at)),
    ];
    write(&paths.journal, &filled(journal, &values));
    write(&paths.tail, tail);
    write(&paths.folders, folders);
    let at = paths.identity.as_ref().expect("a held run has a record");
    write(at, &filled(identity, &values));

    if Journal::load(&paths).is_ok_and(|(j, _)| !short_enough(&j)) {
        return;
    }
    let before = tree(&dir);
    let file = fs::File::open(&archive_at).expect("opening the archive");
    let opened = session::open_held(
        &file,
        &name,
        &paths,
        Output::Named(dir.join("out")),
        None,
        false,
        None,
        &Arc::new(Reads::default()),
    );
    resumed(opened);
    assert_eq!(tree(&dir), before, "looking at a run changed a file");
}

/// Plans and decodes what is left of a run the progress files describe. They
/// are there, so a fresh extraction would mean they were passed over.
fn resumed(opened: anyhow::Result<State>) {
    match opened {
        Ok(State::Fresh(..)) => panic!("the progress of a run was passed over for a fresh one"),
        Ok(State::Resume(job, _)) => {
            let _ = job.in_place_refusal();
            let _ = decode(&job);
        }
        _ => {}
    }
}

/// Numbers where sums and products of offsets and lengths stop fitting, and
/// ones a run writes for nothing.
const EDGES: [&str; 14] = [
    "0",
    "1",
    "-1",
    "512",
    "65535",
    "4294967295",
    "4294967296",
    "4611686018427387904",
    "9223372036854775807",
    "9223372036854775808",
    "18446744073709547520",
    "18446744073709551104",
    "18446744073709551614",
    "18446744073709551615",
];

/// Texts that are no path a run writes, or another format's name.
const TEXTS: [&str; 16] = [
    "",
    ".",
    "..",
    "a/../b",
    "/",
    "a/",
    "\\u0000",
    "zip",
    "split-zip",
    "7z",
    "tar",
    "tar.gz",
    "tar.xz",
    "tar.zst",
    "iso",
    "ar",
];

/// Makes the next input of a journal target from `data[..size]`: half the
/// time as libFuzzer does, and otherwise by giving one value of the JSON in
/// it another. A mutation of bytes almost never writes a number of twenty
/// digits, which is what the sums a journal's numbers go into have to survive.
/// `head` bytes and `N` lengths come before the pieces, of which `texts` are
/// JSON.
pub fn mutate<const N: usize>(
    data: &mut [u8],
    size: usize,
    max_size: usize,
    seed: u32,
    head: usize,
    texts: &[usize],
) -> usize {
    let mut state = u64::from(seed) | 1 << 32;
    let mut pick = |n: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % n as u64) as usize
    };
    let json = (pick(2) == 0)
        .then(|| {
            let (first, rest) = data[..size].split_at_checked(head)?;
            let (pieces, archive) = pieces::<N>(rest)?;
            let at = texts[pick(texts.len())];
            let values = values(pieces[at]);
            let value = values.get(pick(values.len().max(1)))?.clone();
            let old = &pieces[at][value.clone()];
            let new = match old.first()? {
                b'"' => format!("\"{}\"", TEXTS[pick(TEXTS.len())]),
                b't' => "false".to_owned(),
                b'f' | b'n' => "true".to_owned(),
                _ => EDGES[pick(EDGES.len())].to_owned(),
            };
            let mut text = pieces[at].to_vec();
            text.splice(value, new.into_bytes());
            let mut pieces = pieces;
            pieces[at] = &text;
            let mut out = first.to_vec();
            for piece in &pieces {
                out.extend_from_slice(&u16::try_from(piece.len()).ok()?.to_le_bytes());
            }
            out.extend(pieces.concat());
            out.extend_from_slice(archive);
            (out.len() <= max_size.min(data.len())).then_some(out)
        })
        .flatten();
    let Some(json) = json else {
        return libfuzzer_sys::fuzzer_mutate(data, size, max_size);
    };
    data[..json.len()].copy_from_slice(&json);
    json.len()
}

/// Where each value in `text` that is no list or object lies: JSON, but for
/// the placeholders in it.
fn values(text: &[u8]) -> Vec<std::ops::Range<usize>> {
    let mut found = Vec::new();
    let mut at = 0;
    while at < text.len() {
        let start = at;
        if text[at] == b'"' {
            at += 1;
            while at < text.len() && text[at] != b'"' {
                at += 1 + usize::from(text[at] == b'\\');
            }
            at = (at + 1).min(text.len());
            // A member's name is no value.
            if text.get(at) != Some(&b':') {
                found.push(start..at);
            }
        } else if b"{}[]:, \n".contains(&text[at]) {
            at += 1;
        } else {
            while at < text.len() && !b"{}[]:, \n\"".contains(&text[at]) {
                at += 1;
            }
            found.push(start..at);
        }
    }
    found
}
