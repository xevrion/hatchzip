//! Everything that differs between operating systems. Each file provides the
//! same items; nothing outside this module may use `cfg(target_os)`.
//! Android, whose kernel is Linux, takes `linux.rs` and replaces the items
//! that differ in `android.rs`.

use std::fs;
use std::path::{Path, PathBuf};

/// An inherited Linux ACL can grant access as soon as the name exists.
/// Mode 0600 masks all named entries until the inherited ACL is removed.
#[cfg(unix)]
pub(crate) fn create_edit_file(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    linux::clear_edit_acl(&file)?;
    Ok(file)
}

#[cfg(windows)]
pub(crate) use windows::create_new_no_follow as create_edit_file;

/// NTFS tunneling can give a renamed file the prior occupant's creation
/// time. On Windows, rely on the volume, file ID and edit token or digest.
pub(crate) fn edit_creation_matches(
    file: &fs::File,
    recorded: Option<std::time::SystemTime>,
) -> bool {
    cfg!(windows) || recorded == file.metadata().ok().and_then(|m| m.created().ok())
}

pub(crate) const TEXT_LINKS: bool = cfg!(windows);

/// Unix advisory locks alone miss downloaders that never take a lock.
/// Ask before opening the file ourselves, so a Linux lease can succeed.
pub(crate) fn watch_open(path: &Path) -> std::io::Result<Option<fs::File>> {
    #[cfg(unix)]
    if matches!(open_elsewhere(path)?, OpenElsewhere::Yes(_)) {
        return Ok(None);
    }
    match open_source(path) {
        Err(e) if watch_busy(&e) => Ok(None),
        other => other.map(Some),
    }
}

fn watch_busy(e: &std::io::Error) -> bool {
    #[cfg(windows)]
    if windows::is_held(e) {
        return true;
    }
    e.kind() == std::io::ErrorKind::WouldBlock
}

pub(crate) type FileId = [u64; 2];

/// Only whole allocation units of an output file may become holes. On
/// NTFS a sparse range also has to cover whole 64 KiB units.
pub(crate) fn output_unit(dir: &Path, _file: &fs::File) -> Option<usize> {
    let unit = allocation_unit(dir).ok()?;
    if !unit.is_power_of_two() {
        return None;
    }
    #[cfg(windows)]
    let unit = unit.max(windows::PUNCH_UNIT);
    // F_PUNCHHOLE rounds inwards using fstatfs on this file, even if
    // statvfs reported a smaller allocation unit for the directory.
    #[cfg(target_os = "macos")]
    let unit = {
        let block = macos::block_size(_file).ok()?;
        if !block.is_power_of_two() {
            return None;
        }
        unit.max(block)
    };
    usize::try_from(unit).ok()
}

/// On APFS an append can allocate the tail of a hole at the old EOF.
pub(crate) const REPUNCH_AFTER_APPEND: bool = cfg!(target_os = "macos");

/// [`punch_hole`] for a range on whole units from [`output_unit`] for
/// `file`. On macOS that skips the `fstatfs` the rounding needs.
pub(crate) fn punch_unit(file: &fs::File, offset: u64, len: u64) -> std::io::Result<bool> {
    #[cfg(target_os = "macos")]
    return macos::punch_blocks(file, offset, len);
    #[cfg(not(target_os = "macos"))]
    punch_hole(file, offset, len)
}

/// Whether [`open_exclusive`] keeps every other program from writing to the
/// file. Elsewhere its lock is advisory, and only the file's times tell.
#[cfg(debug_assertions)]
pub(crate) const EXCLUDES_WRITERS: bool = cfg!(windows);

/// Whether the in-place lab runs here. It needs [`data_ranges`].
#[cfg(debug_assertions)]
pub(crate) const INPLACE_LAB: bool = cfg!(any(target_os = "linux", windows));

/// Where the hole `file` ends in at `end` begins, on the systems where
/// [`REPUNCH_AFTER_APPEND`] holds. Only a range the filesystem itself
/// reports as unallocated, so it reads as zeros. An error means the file's
/// position may have moved.
pub(crate) fn hole_before(_file: &fs::File, _end: u64) -> std::io::Result<Option<u64>> {
    #[cfg(target_os = "macos")]
    return macos::hole_before(_file, _end);
    #[cfg(not(target_os = "macos"))]
    Ok(None)
}

/// When the item at `path` was made, in microseconds since 1970, on the one
/// system that gives a new folder the file number of a deleted one. `None`
/// elsewhere, and where the file system keeps no such time.
pub(crate) fn made_at(_path: &Path) -> Option<u64> {
    #[cfg(target_os = "linux")]
    return linux::made_at(_path);
    #[cfg(not(target_os = "linux"))]
    None
}

#[cfg(unix)]
mod unix;
#[cfg(all(test, unix))]
pub use unix::link_folder;

#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(target_os = "android")]
mod android;
#[cfg(target_os = "android")]
pub use android::*;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

#[cfg(unix)]
pub(crate) use unix::create_symlink_new as create_salvaged_symlink;

#[cfg(not(windows))]
pub use fs4::available_space;

/// The total size of the file system holding `path`, zero when it can't be
/// read. On Windows the query goes through a directory handle, as
/// `allocation_unit` does, so it resolves the destination itself.
pub(crate) fn total_space(path: &Path) -> u64 {
    #[cfg(windows)]
    if let Ok((_, total)) = windows::directory_space(path) {
        return total;
    }
    fs4::total_space(path).unwrap_or(0)
}

/// `path` as text with `/` between components, so a Windows path compares
/// with the `/`-separated names a journal records.
pub(crate) fn forward_slashes(path: &Path) -> String {
    let text = path.to_string_lossy();
    #[cfg(windows)]
    return text.replace('\\', "/");
    #[cfg(not(windows))]
    text.into_owned()
}

/// What is at a path inside a [`PipeTree`], without following a link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lookup {
    Missing,
    Folder,
    Other,
}

/// A folder, inside the output, whose file system can't create a file with
/// no name, met after the run had chosen to write files that way. Only
/// Linux makes one.
#[derive(Debug)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct NoUnnamedFiles(pub PathBuf);

impl std::fmt::Display for NoUnnamedFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "'{}' is on a file system that cannot create a file without a name",
            self.0.display()
        )
    }
}

impl std::error::Error for NoUnnamedFiles {}

/// What [`PipeTree::set_folder`] did with a folder's mode and time. Only
/// Linux makes one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub enum FolderMeta {
    Set,
    /// The run created it, but its parent lets someone else rename entries
    /// in it, so the folder there now may not be the one it made.
    NotOwned,
    /// It is gone, or another folder is in its place.
    Changed,
}

/// `extract -` writes into the output through a [`PipeTree`] only on Linux,
/// where a file can be created with no name and linked into place once it
/// is whole. Everywhere else it keeps writing `NAME.hatchzip-pipe` and
/// renaming it, so the tree is never opened.
#[cfg(not(target_os = "linux"))]
pub use no_pipe_tree::{PipeSource, PipeTree};

#[cfg(not(target_os = "linux"))]
mod no_pipe_tree {
    use std::fs::File;
    use std::io;
    use std::path::{Path, PathBuf};

    use super::{FolderMeta, Lookup};

    /// Never made: [`PipeTree::open`] always answers `None` here.
    pub enum PipeTree {}

    pub enum PipeSource {}

    impl PipeTree {
        pub fn open(_out: &Path) -> io::Result<Option<Self>> {
            Ok(None)
        }

        pub fn lookup(&mut self, _rel: &Path) -> io::Result<Lookup> {
            match *self {}
        }

        pub fn make_folders(&mut self, _rel: &Path) -> io::Result<Vec<PathBuf>> {
            match *self {}
        }

        pub fn new_file(&mut self, _folder: &Path) -> io::Result<File> {
            match *self {}
        }

        pub fn publish(&mut self, _file: &File, _rel: &Path) -> io::Result<()> {
            match *self {}
        }

        pub fn symlink(&mut self, _target: &Path, _rel: &Path) -> io::Result<()> {
            match *self {}
        }

        pub fn source(&mut self, _rel: &Path) -> io::Result<Option<PipeSource>> {
            match *self {}
        }

        pub fn hard_link(&mut self, _source: &PipeSource, _rel: &Path) -> io::Result<bool> {
            match *self {}
        }

        pub fn read(&self, _source: &PipeSource) -> io::Result<File> {
            match *self {}
        }

        pub fn set_folder(
            &mut self,
            _rel: &Path,
            _mode: Option<u32>,
            _mtime: Option<(i64, u32)>,
        ) -> io::Result<FolderMeta> {
            match *self {}
        }

        pub fn default_mode(&self) -> Option<u32> {
            match *self {}
        }

        pub fn folder_header(&mut self, _rel: &Path) {
            match *self {}
        }

        pub fn restore_root(&mut self) -> io::Result<()> {
            match *self {}
        }
    }
}

/// `s` in the system's legacy code page (the "ANSI" one on Windows), or
/// `None` when that is the same as UTF-8 or some character has no exact
/// form there. 7-Zip on Windows decrypts ZIP entries with a password in it.
#[cfg(not(windows))]
pub fn ansi_bytes(_s: &str) -> Option<Vec<u8>> {
    None
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    windows
)))]
compile_error!("HatchZip has no platform module for this system yet; add one in src/platform/");

/// Whether a debug build was told to apply Android's name and symbolic link
/// rules on this system, so that the tests reach them on a host that has
/// neither limit. Release builds ignore it.
pub(crate) fn android_rules_forced() -> bool {
    cfg!(debug_assertions) && std::env::var_os("HATCHZIP_ANDROID_RULES").is_some()
}

/// Why Windows can't create a file or folder with this name, if it can't.
/// Kept in the shared module so unit tests on every OS can check how
/// trailing-space/dot renaming interacts with Windows' own name rules.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub(crate) fn windows_name_problem(name: &str) -> Option<&'static str> {
    // Windows also treats the superscript digits as port numbers, and the
    // console and clock devices are reserved the same way; zip refuses them
    // too, so a name it refused is never accepted here.
    const RESERVED: &[&str] = &[
        "CON",
        "PRN",
        "AUX",
        "NUL",
        "COM1",
        "COM2",
        "COM3",
        "COM4",
        "COM5",
        "COM6",
        "COM7",
        "COM8",
        "COM9",
        "COM\u{b9}",
        "COM\u{b2}",
        "COM\u{b3}",
        "LPT1",
        "LPT2",
        "LPT3",
        "LPT4",
        "LPT5",
        "LPT6",
        "LPT7",
        "LPT8",
        "LPT9",
        "LPT\u{b9}",
        "LPT\u{b2}",
        "LPT\u{b3}",
        "CONIN$",
        "CONOUT$",
        "CLOCK$",
        "CONFIG$",
    ];
    // `CON.txt` is just as reserved as `CON`.
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    if RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem)) {
        return Some("it is a reserved device name on Windows");
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Some("Windows removes a trailing dot or space from names");
    }
    if name
        .chars()
        .any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') || (c as u32) < 32)
    {
        return Some("it contains a character that Windows does not allow in names");
    }
    // A name too long for the `.hatchzip-part` a file is first written
    // under gets a shorter part name; see `engine::working_path`.
    if name.encode_utf16().count() > 255 {
        return Some("the name is longer than Windows allows");
    }
    None
}

/// What Windows builds the short name of a long one from, in upper case:
/// `Documents list.doc` becomes `DOCUME~1.DOC`, or `DO33C8~1.DOC` once four
/// others begin alike.
#[derive(PartialEq, Eq, Hash)]
pub(crate) struct ShortStem {
    base: String,
    /// `base` is at most two characters and a checksum of the long name
    /// follows it, whose value is not worked out here.
    checksum: bool,
    extension: String,
}

/// What `name` can be the short name of: nothing unless it is written the
/// way Windows writes one. `DEFACE~1` may stand for a name that begins with
/// `deface` or, with a checksum, for one that begins with `de`.
pub(crate) fn stems_behind(name: &str) -> Vec<ShortStem> {
    if !fits_short_name(name) {
        return Vec::new();
    }
    let (stem, extension) = name.split_once('.').unwrap_or((name, ""));
    let Some((base, number)) = stem.rsplit_once('~') else {
        return Vec::new();
    };
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return Vec::new();
    }
    let stem = |base: &str, checksum| ShortStem {
        base: base.to_ascii_uppercase(),
        checksum,
        extension: extension.to_ascii_uppercase(),
    };
    let mut stems = vec![stem(base, false)];
    if let Some(at @ 0..=2) = base.len().checked_sub(4)
        && base[at..].bytes().all(|b| b.is_ascii_hexdigit())
    {
        stems.push(stem(&base[..at], true));
    }
    stems
}

/// What Windows would build a short name for `name` from: nothing for a name
/// that is short already, which gets none. Spaces, further dots and
/// characters outside ASCII are left out.
pub(crate) fn stems_of(name: &str) -> Vec<ShortStem> {
    if fits_short_name(name) {
        return Vec::new();
    }
    let kept = |part: &str, len| -> String {
        part.chars()
            .filter(|c| c.is_ascii() && !matches!(c, ' ' | '.'))
            .map(|c| match c {
                '+' | ',' | ';' | '=' | '[' | ']' => '_',
                c => c.to_ascii_uppercase(),
            })
            .take(len)
            .collect()
    };
    let name = name.trim_start_matches('.');
    let (base, extension) = name.rsplit_once('.').unwrap_or((name, ""));
    let extension = kept(extension, 3);
    let mut stems = vec![ShortStem {
        base: kept(base, 2),
        checksum: true,
        extension: extension.clone(),
    }];
    let base = kept(base, 6);
    if base.len() > 2 {
        stems.push(ShortStem {
            base,
            checksum: false,
            extension,
        });
    }
    stems
}

/// Whether `name` needs no short name beside it: up to eight characters and
/// an extension of up to three, all of them allowed in one.
fn fits_short_name(name: &str) -> bool {
    let (base, extension) = name.split_once('.').unwrap_or((name, ""));
    (1..=8).contains(&base.len())
        && extension.len() <= 3
        && name.is_ascii()
        && !extension.contains('.')
        && !name.contains([' ', '+', ',', ';', '=', '[', ']'])
}

/// Whether files made in `dir` may get a short name besides their own. Only
/// Windows gives them one.
pub(crate) fn gives_short_names(_dir: &Path) -> bool {
    #[cfg(windows)]
    return windows::gives_short_names(_dir);
    #[cfg(not(windows))]
    false
}

/// Flushes a link's copy, or the text a Windows symbolic link is written
/// as, before it takes the link's name. A debug build can be told to fail
/// it, so the tests can show that an unflushed copy never takes the name.
pub(crate) fn flush_link_copy(file: &fs::File) -> std::io::Result<()> {
    if crate::engine::test_knob("HATCHZIP_FAIL_LINK_COPY_FLUSH").is_some() {
        return Err(std::io::Error::other("simulated link copy flush failure"));
    }
    file.sync_all()
}

/// The archive [`open_exclusive`] opened, held for the whole run. Where the
/// storage can't lock the archive, as Android's shared storage can't, it
/// also holds a lock taken in the state folder in its place; both are let go
/// together when this drops, or by the system if the process dies.
pub struct Exclusive {
    file: fs::File,
    _stand_in: Option<fs::File>,
    /// Lets go of a lock that closing this handle alone would not, where
    /// another handle to the same open file stays with the caller.
    release: Option<fn(&fs::File)>,
}

impl Exclusive {
    pub(crate) fn new(file: fs::File, stand_in: Option<fs::File>) -> Self {
        Self {
            file,
            _stand_in: stand_in,
            release: None,
        }
    }

    pub(crate) fn released_by(mut self, release: fn(&fs::File)) -> Self {
        self.release = Some(release);
        self
    }
}

impl Drop for Exclusive {
    fn drop(&mut self) {
        if let Some(release) = self.release {
            release(&self.file);
        }
    }
}

/// A file opened only to read needs no lock.
impl From<fs::File> for Exclusive {
    fn from(file: fs::File) -> Self {
        Self::new(file, None)
    }
}

impl std::ops::Deref for Exclusive {
    type Target = fs::File;

    fn deref(&self) -> &fs::File {
        &self.file
    }
}

/// What tells whether a file is still the one that was read: its size, its
/// modification and change times, and which file on which volume it is.
/// Pack compares it before it removes anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Identity {
    pub size: u64,
    /// Seconds and nanoseconds from 1970 on Unix; 100 ns ticks since 1601
    /// and zero on Windows. Only ever compared with another one made here.
    pub mtime: (i64, u32),
    /// The time of the last change to the file or its attributes.
    pub ctime: (i64, u32),
    /// The inode number, or the file ID on Windows.
    pub file: u64,
    /// The device, or the volume's serial number on Windows.
    pub volume: u64,
}

/// What of a file's space freeing its bytes would not give back, because
/// something other than the file holds the same blocks: a clone, as a copy
/// made on the same volume of APFS, btrfs or XFS often is, or a snapshot.
/// Freeing them succeeds all the same, and the file's allocated size falls,
/// so only asking beforehand or watching the free space tells.
///
/// No system gives every answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum Held {
    /// This many bytes, zero if freeing the file gives all of it back.
    Bytes(u64),
    /// This many bytes, by snapshots alone, which the system normally
    /// deletes by itself when space runs short.
    Snapshot(u64),
    /// Nothing is known to hold any of it, but the volume can have shadow
    /// copies, which Windows lists only for an administrator.
    Unlisted,
    /// The file system shares blocks, or may, and cannot be asked.
    Unknown,
}

/// Whether anything but this process has a file open.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum OpenElsewhere {
    /// Nothing the system tells this user about.
    No,
    /// Something has it, with the names of the programs the system gave,
    /// which can be none.
    Yes(Vec<String>),
    /// The system cannot tell.
    Unknown,
}

/// Why pack removes no files on a network file system, in the words each
/// system's `unreliable_filesystem` gives.
pub const NETWORK: &str =
    "a network file system, where HatchZip cannot rely on a flush having reached the disk";
pub const FUSE: &str =
    "a FUSE file system, where HatchZip cannot rely on a flush having reached the disk";
/// What a file system that could not be asked what it is gets: nothing can
/// be relied on there either.
pub const UNKNOWN_FS: &str = "a file system HatchZip could not identify, so it cannot rely on a flush having reached the \
     disk";
/// And on FAT and exFAT: a file's time is kept to two seconds there and no
/// time of change at all, so a file another program wrote to cannot be told
/// from one nobody touched, and neither keeps a log that holds a rename and
/// the removals after it in order across a power cut.
pub const FAT: &str = "a FAT file system, which keeps a file's time to two seconds and no time \
                       of change, so a file that changed cannot be told from one that did not";
pub const EXFAT: &str = "an exFAT file system, which keeps no time of change for a file and no \
                         log of its own, so a file that changed cannot be told from one that \
                         did not";

/// One thing an item carries that a ZIP made by pack does not bring back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lost {
    /// What kind of thing, for a count over many items: `Finder tags`.
    pub kind: &'static str,
    /// The same for one item, for a refusal: `Finder tags (Red, Work)`.
    pub detail: String,
}

impl Lost {
    pub fn of(kind: &'static str) -> Self {
        Self {
            kind,
            detail: kind.to_owned(),
        }
    }
}

/// An absolute environment variable as a path. Relative values are ignored,
/// so a crafted variable cannot send profile state into the archive's folder.
/// Android's state folder comes from the app, never from the environment.
#[cfg(not(target_os = "android"))]
pub fn absolute_env(name: &str) -> Option<std::path::PathBuf> {
    std::env::var_os(name)
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// Why a file a run wrote and flushed could not be opened or read again,
/// just before the archive bytes it came from are freed. Each system's
/// `unread_cause` tells them apart by the error it got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
// Only Windows has an error for each of them.
#[cfg_attr(not(windows), allow(dead_code))]
pub enum Unread {
    /// The system says antivirus software refused the read or deleted the
    /// file.
    Blocked,
    /// The file went, or is being deleted, between being looked at and
    /// being opened.
    Removed,
    /// Another program still had it open or locked after every try.
    Held,
    /// Anything else; the system's own text has to say what.
    Other,
}

/// How long a read back waits, try after try, for a file another program
/// has open or locked: 2 s in all. A scanner, an indexer or a sync client
/// that opens a new file lets go of it within moments.
#[cfg(any(windows, test))]
const HELD_WAITS_MS: [u64; 5] = [100, 200, 400, 600, 700];

/// Runs `op` again while it fails with an error `held` takes for another
/// program holding the file, waiting through `HELD_WAITS_MS`. The last
/// failure is returned as it is.
#[cfg(any(windows, test))]
fn retry_held<T>(
    held: impl Fn(&std::io::Error) -> bool,
    mut wait: impl FnMut(std::time::Duration),
    mut op: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    for ms in HELD_WAITS_MS {
        match op() {
            Err(e) if held(&e) => wait(std::time::Duration::from_millis(ms)),
            done => return done,
        }
    }
    op()
}

/// Path bytes for record hashing and comparison; folds case only when the
/// folder ignores it. The folder is resolved against what is on disk before
/// it is keyed, so two spellings of one archive through a linked or shortened folder give
/// one key and a run started through one resumes through the other. The last
/// name stays as written, so a link at the archive itself is a different
/// file.
pub fn path_key(path: &Path) -> Vec<u8> {
    let resolved = resolved(path);
    let dir = resolved
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(crate::fsutil::existing_ancestor)
        .unwrap_or_else(|| crate::fsutil::existing_ancestor(&resolved));
    path_key_with(&resolved, ignores_case(&dir))
}

/// The same without resolving, which is what records written before paths
/// were resolved are keyed on, so they are still found and removed.
pub(crate) fn lexical_path_key(path: &Path) -> Vec<u8> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(crate::fsutil::existing_ancestor)
        .unwrap_or_else(|| crate::fsutil::existing_ancestor(path));
    path_key_with(path, ignores_case(&dir))
}

/// `path` with its folder resolved against what is on disk: the nearest part
/// that exists is canonicalized and the rest, which may not, is appended as
/// it is written. The last name stays as written, so a link there is never
/// followed. What cannot be resolved keeps the plain absolute form.
fn resolved(path: &Path) -> PathBuf {
    use std::path::Component;

    let Ok(plain) = std::path::absolute(path) else {
        return path.to_path_buf();
    };
    // A link at the last name is a different file. Following it would let a
    // journal planted next to the link take the archive behind it for this
    // one and cut it away, so only the folder is resolved.
    let Some(name) = plain.file_name() else {
        return fs::canonicalize(&plain).unwrap_or(plain);
    };
    let parent = plain.parent().unwrap_or(Path::new("/"));
    // A `..` over a part that is not there cannot be resolved from what
    // is on disk; comparing the plain form is the honest answer.
    if parent
        .components()
        .any(|c| matches!(c, Component::ParentDir))
        && fs::canonicalize(parent).is_err()
    {
        return plain;
    }
    let mut folder = match fs::canonicalize(parent) {
        Ok(c) => c,
        Err(_) => nearest_existing(parent),
    };
    folder.push(name);
    folder
}

/// The folder `path` names or the nearest folder above it that exists,
/// canonicalized, with what is missing appended as written.
fn nearest_existing(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut missing = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name().map(|n| n.to_os_string()) else {
            break;
        };
        if !existing.pop() {
            break;
        }
        missing.push(name);
    }
    match fs::canonicalize(&existing) {
        Ok(mut c) => {
            for name in missing.iter().rev() {
                c.push(name);
            }
            c
        }
        Err(_) => path.to_path_buf(),
    }
}

fn path_key_with(path: &Path, fold: bool) -> Vec<u8> {
    if fold {
        path.to_string_lossy().to_lowercase().into_bytes()
    } else {
        path.as_os_str().as_encoded_bytes().to_vec()
    }
}

/// Only Linux and Windows can tell a file's holes; the lab refuses the rest.
#[cfg(all(debug_assertions, not(any(target_os = "linux", windows))))]
pub(crate) fn data_ranges(
    _file: &std::fs::File,
    _start: u64,
    _end: u64,
) -> std::io::Result<Vec<(u64, u64)>> {
    Err(std::io::Error::other(
        "in-place lab is unsupported on this platform",
    ))
}

#[cfg(all(test, debug_assertions, any(target_os = "linux", windows)))]
mod range_tests {
    #[test]
    fn data_ranges_leave_out_a_punched_hole() {
        const MIB: u64 = 1 << 20;
        let dir = tempfile::tempdir().unwrap();
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.path().join("file"))
            .unwrap();
        super::write_all_at(&file, &vec![1; 4 * MIB as usize], 0).unwrap();
        file.sync_all().unwrap();
        let covered = |ranges: &[(u64, u64)]| ranges.iter().map(|(lo, hi)| hi - lo).sum::<u64>();
        let all = super::data_ranges(&file, 0, 4 * MIB).unwrap();
        assert_eq!(covered(&all), 4 * MIB, "{all:?}");
        assert!(super::punch_hole(&file, MIB, 2 * MIB).unwrap());
        file.sync_all().unwrap();
        let left = super::data_ranges(&file, 0, 4 * MIB).unwrap();
        assert_eq!(left, [(0, MIB), (3 * MIB, 4 * MIB)]);
        assert_eq!(super::data_ranges(&file, MIB, 3 * MIB).unwrap(), []);
    }
}

/// The overlap is what the next punch steps back to free the block the last
/// one kept, so it can never exceed the margin the space estimate reserves.
#[cfg(test)]
mod punch_tests {
    #[test]
    fn the_overlap_fits_inside_the_margin() {
        let dir = std::env::temp_dir();
        let margin = super::punch_margin(&dir);
        let overlap = super::punch_overlap(&dir);
        assert!(overlap > 0, "the overlap is {overlap}");
        assert!(overlap <= margin, "overlap {overlap} > margin {margin}");
    }

    #[test]
    fn path_key_folds_only_when_asked() {
        let p = super::Path::new("/tmp/Game.zip");
        assert_eq!(super::path_key_with(p, true), b"/tmp/game.zip");
        assert_eq!(super::path_key_with(p, false), b"/tmp/Game.zip");
    }
}

#[cfg(test)]
mod short_name_tests {
    use super::{stems_behind, stems_of};

    fn may_be(long: &str, short: &str) -> bool {
        let behind = stems_behind(short);
        stems_of(long).iter().any(|stem| behind.contains(stem))
    }

    #[test]
    fn a_short_name_is_told_from_a_name_that_only_looks_like_one() {
        for (long, short) in [
            ("Documents list.doc", "DOCUME~1.DOC"),
            ("Documents list.doc", "docume~3.doc"),
            ("Documents list 4.doc", "DO33C8~1.DOC"),
            ("a.b.c.txt", "ABC~1.TXT"),
            ("a+b,c;d=e[f].txt", "A_B_C_~1.TXT"),
            ("x.html", "XB885~1.HTM"),
            (".gitignore", "GITIGN~1"),
        ] {
            assert!(may_be(long, short), "{long} {short}");
        }
        for (long, short) in [
            ("Documents list.doc", "DOCUME~1.TXT"),
            ("Documents list.doc", "DOCTOR~1.DOC"),
            ("Documents list.doc", "DOCUME~A.DOC"),
            ("Documents list.doc", "DOCUME~.DOC"),
            ("Documents list.doc", "DOCUMENT.DOC"),
            ("Documents list.doc", "DOCUMENT~1.DOC"),
            // Short already, so Windows gives neither another name.
            ("DOCUME.DOC", "DOCUME~1.DOC"),
            ("DOCUME~2.DOC", "DOCUME~1.DOC"),
        ] {
            assert!(!may_be(long, short), "{long} {short}");
        }
    }
}

#[cfg(test)]
mod held_tests {
    use super::{HELD_WAITS_MS, retry_held};
    use std::io;
    use std::time::Duration;

    fn held(e: &io::Error) -> bool {
        e.kind() == io::ErrorKind::WouldBlock
    }

    /// A file that is let go of after a moment is read on a later try, and
    /// the waits before it are the short ones.
    #[test]
    fn a_file_held_for_a_moment_is_tried_again() {
        let mut waits = Vec::new();
        let mut tries = 0;
        let got = retry_held(
            held,
            |d| waits.push(d),
            || {
                tries += 1;
                match tries {
                    1..=3 => Err(io::ErrorKind::WouldBlock.into()),
                    _ => Ok(tries),
                }
            },
        );
        assert_eq!(got.unwrap(), 4);
        let expected: Vec<_> = HELD_WAITS_MS[..3]
            .iter()
            .map(|ms| Duration::from_millis(*ms))
            .collect();
        assert_eq!(waits, expected);
    }

    /// One that stays held is given up on after every wait, about 2 s, and
    /// the error comes back as the system gave it.
    #[test]
    fn a_file_that_stays_held_is_reported_after_the_last_try() {
        let mut waited = Duration::ZERO;
        let mut tries = 0;
        let got: io::Result<()> = retry_held(
            held,
            |d| waited += d,
            || {
                tries += 1;
                Err(io::ErrorKind::WouldBlock.into())
            },
        );
        assert_eq!(got.unwrap_err().kind(), io::ErrorKind::WouldBlock);
        assert_eq!(tries, HELD_WAITS_MS.len() + 1);
        assert_eq!(waited, Duration::from_millis(2000));
    }

    /// Any other failure is no reason to wait.
    #[test]
    fn another_error_is_not_tried_again() {
        let mut tries = 0;
        let got: io::Result<()> = retry_held(
            held,
            |_| panic!("waited for an error that is not a held file"),
            || {
                tries += 1;
                Err(io::ErrorKind::PermissionDenied.into())
            },
        );
        assert_eq!(got.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(tries, 1);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    /// Every filesystem a Linux test run lands on (ext4, XFS, btrfs, tmpfs)
    /// can punch holes, so a probe that says otherwise is broken.
    #[test]
    fn linux_temp_dirs_can_punch() {
        assert!(crate::fsutil::can_punch(&std::env::temp_dir()));
    }

    /// CI runs on ext4, so there a no would be a bug, and the tests that
    /// extract names that differ only in case would quietly test the refusal
    /// instead. A build root on overlayfs or ZFS is rightly unknown.
    #[test]
    fn ci_temp_dirs_keep_case_apart() {
        if std::env::var_os("HATCHZIP_EXPECT_PUNCH").is_some() {
            assert!(super::case_sensitive(&std::env::temp_dir()));
            assert!(!super::ignores_case(&std::env::temp_dir()));
        }
    }
}

/// Whether a finished file with the archive mode `mode` is flushed at its
/// commit or resume point by [`flush_files`], rather than as it is
/// finished. That reopens the file by its name, which a file its owner may
/// not read refuses, so such a file is still flushed as it is finished.
pub fn defers_flush(mode: Option<u32>) -> bool {
    DEFER_FILE_SYNC && !mode_hides(mode)
}

/// How many files [`flush_files`] flushes at once. A flush mostly waits for
/// the drive, and an SSD answers many at a time.
const FLUSH_THREADS: usize = 32;

/// Flushes every file in `files`, reopened by its path with [`flush_open`],
/// several at a time, as [`stage_file`] flushes a file written for `out`.
/// Every file is tried, and only then is the first failure, in the order of
/// `files`, returned with its index.
///
/// The flush goes through a new descriptor. A write error the system met
/// after the writing descriptor was closed, and reported only to that one,
/// may not come back from this flush. Windows has always flushed this way
/// and accepts the same gap. Where the archive is freed, the read back that
/// follows each flush still compares every file's length and content
/// before anything claims it.
pub fn flush_files(files: &[PathBuf], out: &Path) -> Result<(), (usize, std::io::Error)> {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let next = AtomicUsize::new(0);
    let failed: Mutex<Option<(usize, std::io::Error)>> = Mutex::new(None);
    let work = || {
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(path) = files.get(i) else {
                return;
            };
            match flush_open(path).and_then(|f| stage_file(&f, out)) {
                Ok(()) => crate::fsutil::log_step("fsync", path),
                Err(e) => {
                    let mut failed = failed.lock().unwrap_or_else(|e| e.into_inner());
                    if failed.as_ref().is_none_or(|(first, _)| i < *first) {
                        *failed = Some((i, e));
                    }
                }
            }
        }
    };
    std::thread::scope(|s| {
        // A thread the system will not start leaves its share to the
        // others, and this one always takes part.
        for _ in 1..FLUSH_THREADS.min(files.len()) {
            let _ = std::thread::Builder::new()
                .name("hatchzip-flush".into())
                .spawn_scoped(s, work);
        }
        work();
    });
    match failed.into_inner().unwrap_or_else(|e| e.into_inner()) {
        Some(failure) => Err(failure),
        None => Ok(()),
    }
}

#[cfg(test)]
mod open_tests {
    use std::fs;

    /// A child is given the file as its standard input, so it holds it
    /// without having opened it by name.
    #[test]
    fn a_file_another_program_has_open_is_seen() {
        use super::OpenElsewhere;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"data").unwrap();
        // A scanner can hold a new file for a moment.
        let settled = |want: fn(&OpenElsewhere) -> bool| {
            let mut seen = super::open_elsewhere(&path).unwrap();
            for _ in 0..50 {
                if want(&seen) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
                seen = super::open_elsewhere(&path).unwrap();
            }
            seen
        };
        let before = settled(|s| *s == OpenElsewhere::No);
        if before == OpenElsewhere::Unknown {
            return;
        }
        assert_eq!(before, OpenElsewhere::No);

        let mut child = if cfg!(windows) {
            let mut c = std::process::Command::new("ping");
            c.args(["-n", "60", "127.0.0.1"]);
            c
        } else {
            let mut c = std::process::Command::new("sleep");
            c.arg("60");
            c
        }
        .stdin(fs::File::open(&path).unwrap())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
        let during = settled(|s| *s != OpenElsewhere::No);
        // Asked again: the check itself left nothing behind.
        let again = super::open_elsewhere(&path);
        child.kill().unwrap();
        child.wait().unwrap();
        let OpenElsewhere::Yes(names) = during else {
            panic!("{during:?}");
        };
        let program = if cfg!(windows) { "ping" } else { "sleep" };
        assert!(
            names.iter().any(|n| n.to_lowercase().contains(program)),
            "{names:?}"
        );
        assert!(matches!(again.unwrap(), OpenElsewhere::Yes(_)));
        assert_eq!(settled(|s| *s == OpenElsewhere::No), OpenElsewhere::No);
    }
}
