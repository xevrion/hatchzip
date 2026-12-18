//! The saved password list: passwords the person chose to keep, tried in
//! turn on an archive that needs one before anyone is asked. Each is proven
//! the way a typed one is ([`crate::engine::Job::check_password`]) before
//! anything is touched, so a list is never more than a quicker way to type.
//!
//! The list lives only in the system's secret store: the login Keychain on
//! macOS, Credential Manager on Windows and the Secret Service on Linux. It
//! is never written to the settings file, the journal or a log.
//!
//! A store item holds at most 2560 bytes on Windows, so the list is JSON
//! split over as many items as it needs, and no store writes several items
//! at once. The parts go into one of two slots, `saved-passwords-a-0`,
//! `-a-1` and so on, or `saved-passwords-b-...`; the item
//! `saved-passwords`, written last, is the commit: which slot, how many
//! parts and their SHA-256. A run that stops part way leaves the old list
//! whole, and a list whose parts do not match their commit, as when two
//! programs save at the same moment, reads as damaged, never as some other
//! list.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use keyring_core::{CredentialStore, Entry};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

/// The name the items are kept under.
const SERVICE: &str = "io.github.xevrion.hatchzip";
const COMMIT: &str = "saved-passwords";
/// Bytes per item, under Windows' 2560.
const PART: usize = 2048;
/// Every saved password may be tried on an archive, and a 7z derives its
/// key from each in a fraction of a second; a longer list would make an
/// archive none of them opens slow to reach the prompt.
pub const MAX_PASSWORDS: usize = 100;
/// Longer than any password anyone types.
pub const MAX_LEN: usize = 1024;
/// The first line of the commit, so a later layout can tell this one apart.
const VERSION: &str = "2";
/// How long a store may take to answer. A locked Secret Service asks to be
/// unlocked in a prompt that nobody sees over SSH, and would wait forever.
const ANSWER_WITHIN: Duration = Duration::from_secs(120);

/// What went wrong with the list, for a front end to word in its own
/// language. `Display` is the English the command line prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    /// No secret store answered: no Secret Service running on Linux, or the
    /// store refused for a reason of its own.
    Unavailable,
    /// The program runs in a Flatpak or snap that keeps it from the store.
    Sandboxed,
    /// The store is locked, or the person turned down the request to open
    /// it, or it did not answer in time.
    Denied,
    /// What is stored is not a list this version can read.
    Damaged,
    /// [`MAX_PASSWORDS`] are saved already.
    Full,
    /// Longer than [`MAX_LEN`], or empty.
    BadPassword,
}

#[derive(Debug)]
pub struct Error {
    pub problem: Problem,
    /// The store's own words, English or the system's language, for the
    /// command line. Never holds a password.
    detail: String,
    sandbox: Option<&'static str>,
}

impl Error {
    fn new(problem: Problem, detail: impl Into<String>) -> Self {
        Self {
            problem,
            detail: detail.into(),
            sandbox: None,
        }
    }

    fn damaged() -> Self {
        Self::new(Problem::Damaged, String::new())
    }

    fn from_store(e: keyring_core::Error) -> Self {
        use keyring_core::Error as K;
        let sandbox = crate::platform::keychain_sandbox();
        let problem = match &e {
            _ if sandbox.is_some() => Problem::Sandboxed,
            K::NoStorageAccess(_) => Problem::Denied,
            K::BadEncoding(_) | K::BadDataFormat(..) | K::BadStoreFormat(_) => Problem::Damaged,
            _ => Problem::Unavailable,
        };
        Self {
            problem,
            // The variants that carry bytes would print them; the bytes may
            // be the list itself.
            detail: match e {
                K::BadEncoding(_) | K::BadDataFormat(..) => String::new(),
                e => e.to_string(),
            },
            sandbox,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.problem {
            Problem::Unavailable => write!(
                f,
                "the system's password store could not be opened ({}). On Linux, saved \
                 passwords need a Secret Service such as GNOME Keyring or KWallet running",
                self.detail
            ),
            Problem::Sandboxed => write!(
                f,
                "this {} package cannot reach the system's password store ({}), so saved \
                 passwords are not available. Install HatchZip from the release page, or give \
                 the package access to the Secret Service",
                self.sandbox.unwrap_or("sandboxed"),
                self.detail
            ),
            Problem::Denied => write!(
                f,
                "the system's password store is locked or access was refused ({}). Unlock it \
                 and try again",
                self.detail
            ),
            Problem::Damaged => write!(
                f,
                "the saved password list cannot be read{}. Run `hatchzip passwords clear` to \
                 start a new one",
                if self.detail.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", self.detail)
                }
            ),
            Problem::Full => write!(
                f,
                "{MAX_PASSWORDS} passwords are saved already, the most the list holds. Remove \
                 one first"
            ),
            Problem::BadPassword => write!(
                f,
                "a saved password must be between 1 and {MAX_LEN} bytes long"
            ),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

/// Where the list's items are kept, by name: the system's store, or a
/// stand-in.
pub trait Vault: Send + Sync {
    /// The item `name`, or `None` when there is none.
    fn get(&self, name: &str) -> Result<Option<Vec<u8>>>;
    fn set(&self, name: &str, bytes: &[u8]) -> Result<()>;
    /// Whether there was an item `name` to delete.
    fn delete(&self, name: &str) -> Result<bool>;
}

/// Which slot a commit names, and how many parts of it hold the list.
struct Commit {
    slot: char,
    parts: usize,
    hash: String,
}

impl Commit {
    fn parse(bytes: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(bytes).ok()?;
        let mut lines = text.lines();
        if lines.next()? != VERSION {
            return None;
        }
        let slot = match lines.next()? {
            "a" => 'a',
            "b" => 'b',
            _ => return None,
        };
        let parts = lines.next()?.parse().ok()?;
        let hash = lines.next()?.to_string();
        Some(Self { slot, parts, hash })
    }

    fn bytes(&self) -> Vec<u8> {
        format!("{VERSION}\n{}\n{}\n{}\n", self.slot, self.parts, self.hash).into_bytes()
    }
}

fn part(slot: char, n: usize) -> String {
    format!("{COMMIT}-{slot}-{n}")
}

fn hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The saved password list. Every call reads the store again, so two
/// programs changing the list at once lose at most one change, or leave
/// it damaged when both save at the same moment.
pub struct SavedPasswords {
    vault: Box<dyn Vault>,
}

impl SavedPasswords {
    /// The list in the system's secret store. Debug builds take a folder
    /// from `HATCHZIP_FAKE_KEYCHAIN` instead, so tests never touch the real
    /// one.
    pub fn system() -> Result<Self> {
        if cfg!(debug_assertions)
            && let Some(dir) = std::env::var_os("HATCHZIP_FAKE_KEYCHAIN")
        {
            return Ok(Self::with_vault(Box::new(FolderVault(dir.into()))));
        }
        let store = crate::platform::keychain().map_err(Error::from_store)?;
        Ok(Self::with_vault(Box::new(Keychain(store))))
    }

    pub fn with_vault(vault: Box<dyn Vault>) -> Self {
        Self { vault }
    }

    /// The passwords, most recently added first.
    pub fn load(&self) -> Result<Vec<String>> {
        let Some(commit) = self.vault.get(COMMIT)? else {
            return Ok(Vec::new());
        };
        let commit = Commit::parse(&commit).ok_or_else(Error::damaged)?;
        let mut bytes = Zeroizing::new(Vec::new());
        for n in 0..commit.parts {
            let piece = Zeroizing::new(
                self.vault
                    .get(&part(commit.slot, n))?
                    .ok_or_else(Error::damaged)?,
            );
            bytes.extend_from_slice(&piece);
        }
        if hash(&bytes) != commit.hash {
            return Err(Error::damaged());
        }
        serde_json::from_slice(&bytes).map_err(|_| Error::damaged())
    }

    pub fn count(&self) -> Result<usize> {
        self.load().map(|l| l.len())
    }

    /// Puts `password` first in the list. Returns whether it was new; one
    /// already saved moves to the front.
    pub fn add(&self, password: &str) -> Result<bool> {
        if password.is_empty() || password.len() > MAX_LEN {
            return Err(Error::new(Problem::BadPassword, String::new()));
        }
        let mut list = self.load()?;
        let had = list.iter().position(|p| p == password);
        if let Some(i) = had {
            if i == 0 {
                return Ok(false);
            }
            list.remove(i);
        } else if list.len() >= MAX_PASSWORDS {
            return Err(Error::new(Problem::Full, String::new()));
        }
        list.insert(0, password.to_string());
        self.store(&list)?;
        Ok(had.is_none())
    }

    /// Whether `password` was in the list.
    pub fn remove(&self, password: &str) -> Result<bool> {
        let mut list = self.load()?;
        let before = list.len();
        list.retain(|p| p != password);
        if list.len() == before {
            return Ok(false);
        }
        self.store(&list)?;
        Ok(true)
    }

    /// Removes every password, a damaged list included. Returns how many
    /// there were, 0 when the list could not be read.
    pub fn clear(&self) -> Result<usize> {
        let count = self.count().unwrap_or(0);
        // The commit first: from then on the list reads as empty, whatever
        // is left of the parts.
        self.vault.delete(COMMIT)?;
        self.delete_slot('a', 0)?;
        self.delete_slot('b', 0)?;
        Ok(count)
    }

    fn store(&self, list: &[String]) -> Result<()> {
        if list.is_empty() {
            return self.clear().map(|_| ());
        }
        // The slot the commit does not name, so the list it names stays
        // whole until the new commit replaces it.
        let old = self
            .vault
            .get(COMMIT)?
            .and_then(|c| Commit::parse(&c))
            .map(|c| c.slot);
        let slot = if old == Some('a') { 'b' } else { 'a' };
        let json = Zeroizing::new(serde_json::to_vec(list).expect("strings serialize"));
        let mut parts = 0;
        for (n, piece) in json.chunks(PART).enumerate() {
            self.vault.set(&part(slot, n), piece)?;
            parts = n + 1;
        }
        // Parts of an earlier list in this slot past the new one's end.
        self.delete_slot(slot, parts)?;
        let commit = Commit {
            slot,
            parts,
            hash: hash(&json),
        };
        self.vault.set(COMMIT, &commit.bytes())?;
        match old {
            Some(old) => self.delete_slot(old, 0),
            None => self.delete_slot(if slot == 'a' { 'b' } else { 'a' }, 0),
        }
    }

    /// Deletes a slot's parts from `first` on, the last first. Every save
    /// writes a slot's parts from 0 up without a gap, and this deletes from
    /// the top down, so a delete that stops part way, as when the program is
    /// killed or the store fails, still leaves one run from 0: the first
    /// part missing past `first` is always the end of what is there, and
    /// the next save or clear finds the rest.
    fn delete_slot(&self, slot: char, first: usize) -> Result<()> {
        let mut end = first;
        while self.vault.get(&part(slot, end))?.is_some() {
            end += 1;
        }
        for n in (first..end).rev() {
            self.vault.delete(&part(slot, n))?;
        }
        Ok(())
    }
}

/// Runs a store call on a thread of its own, so one that never answers
/// ends with an error instead of holding the program. The call itself
/// cannot be stopped: if the store answers later, while the program still
/// runs, the change can still be made, so the error says to look again.
/// Each save writes its commit last, so whatever lands is a whole list.
fn within<T: Send + 'static>(
    call: impl FnOnce() -> keyring_core::Result<T> + Send + 'static,
) -> Result<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(call());
    });
    match rx.recv_timeout(ANSWER_WITHIN) {
        Ok(answer) => answer.map_err(Error::from_store),
        Err(_) => Err(Error::new(
            Problem::Denied,
            "it did not answer within 2 minutes; a locked store may be waiting for an unlock \
             prompt that is not on screen, as over SSH. A change asked for may still be made \
             if it answers later; check with `hatchzip passwords list`",
        )),
    }
}

struct Keychain(Arc<CredentialStore>);

impl Keychain {
    fn entry(&self, name: &str) -> Result<Entry> {
        let modifiers = crate::platform::keychain_modifiers()
            .iter()
            .copied()
            .collect();
        Entry::new_in_store_with_modifiers(&self.0, SERVICE, name, &modifiers)
            .map_err(Error::from_store)
    }
}

impl Vault for Keychain {
    fn get(&self, name: &str) -> Result<Option<Vec<u8>>> {
        let entry = self.entry(name)?;
        within(move || match entry.get_secret() {
            Ok(bytes) => Ok(Some(bytes)),
            Err(keyring_core::Error::NoEntry) => Ok(None),
            Err(e) => Err(e),
        })
    }

    fn set(&self, name: &str, bytes: &[u8]) -> Result<()> {
        let entry = self.entry(name)?;
        let bytes = Zeroizing::new(bytes.to_vec());
        within(move || entry.set_secret(&bytes))
    }

    fn delete(&self, name: &str) -> Result<bool> {
        let entry = self.entry(name)?;
        within(move || match entry.delete_credential() {
            Ok(()) => Ok(true),
            Err(keyring_core::Error::NoEntry) => Ok(false),
            Err(e) => Err(e),
        })
    }
}

/// A folder standing in for the store in debug builds: one file per item.
/// Only the tests use it.
struct FolderVault(std::path::PathBuf);

impl FolderVault {
    fn io(e: std::io::Error) -> Error {
        Error::new(Problem::Unavailable, e.to_string())
    }
}

impl Vault for FolderVault {
    fn get(&self, name: &str) -> Result<Option<Vec<u8>>> {
        match std::fs::read(self.0.join(name)) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Self::io(e)),
        }
    }

    fn set(&self, name: &str, bytes: &[u8]) -> Result<()> {
        std::fs::create_dir_all(&self.0).map_err(Self::io)?;
        std::fs::write(self.0.join(name), bytes).map_err(Self::io)
    }

    fn delete(&self, name: &str) -> Result<bool> {
        match std::fs::remove_file(self.0.join(name)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(Self::io(e)),
        }
    }
}

/// A store in memory, for tests of the list and of the front ends.
#[derive(Default, Clone)]
pub struct MemoryVault(Arc<std::sync::Mutex<std::collections::BTreeMap<String, Vec<u8>>>>);

impl MemoryVault {
    /// The names of the items stored.
    pub fn names(&self) -> Vec<String> {
        self.0.lock().unwrap().keys().cloned().collect()
    }
}

impl Vault for MemoryVault {
    fn get(&self, name: &str) -> Result<Option<Vec<u8>>> {
        Ok(self.0.lock().unwrap().get(name).cloned())
    }

    fn set(&self, name: &str, bytes: &[u8]) -> Result<()> {
        self.0
            .lock()
            .unwrap()
            .insert(name.to_string(), bytes.to_vec());
        Ok(())
    }

    fn delete(&self, name: &str) -> Result<bool> {
        Ok(self.0.lock().unwrap().remove(name).is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list() -> (SavedPasswords, MemoryVault) {
        let vault = MemoryVault::default();
        (SavedPasswords::with_vault(Box::new(vault.clone())), vault)
    }

    /// Passwords long enough that a few of them need several parts.
    fn long(i: usize) -> String {
        format!("{i:02}{}", "é".repeat(400))
    }

    #[test]
    fn an_empty_store_is_an_empty_list() {
        let (saved, vault) = list();
        assert_eq!(saved.load().unwrap(), Vec::<String>::new());
        assert_eq!(saved.count().unwrap(), 0);
        assert!(!saved.remove("x").unwrap());
        assert_eq!(saved.clear().unwrap(), 0);
        assert!(vault.names().is_empty());
    }

    #[test]
    fn the_newest_comes_first_and_a_repeat_moves_to_the_front() {
        let (saved, _) = list();
        assert!(saved.add("one").unwrap());
        assert!(saved.add("two").unwrap());
        assert!(saved.add("three").unwrap());
        assert_eq!(saved.load().unwrap(), ["three", "two", "one"]);
        assert!(!saved.add("one").unwrap());
        assert_eq!(saved.load().unwrap(), ["one", "three", "two"]);
        assert!(!saved.add("one").unwrap());
        assert_eq!(saved.count().unwrap(), 3);
    }

    #[test]
    fn remove_takes_only_that_password() {
        let (saved, _) = list();
        for p in ["a", "b", "c"] {
            saved.add(p).unwrap();
        }
        assert!(saved.remove("b").unwrap());
        assert!(!saved.remove("b").unwrap());
        assert!(!saved.remove("B").unwrap());
        assert_eq!(saved.load().unwrap(), ["c", "a"]);
    }

    #[test]
    fn removing_the_last_leaves_nothing_in_the_store() {
        let (saved, vault) = list();
        saved.add("only").unwrap();
        assert!(saved.remove("only").unwrap());
        assert!(vault.names().is_empty(), "{:?}", vault.names());
    }

    /// Windows holds 2560 bytes an item; a long list spreads over several,
    /// each save moves to the other slot, and the old slot is emptied.
    #[test]
    fn a_long_list_spans_parts_and_leaves_one_slot() {
        let (saved, vault) = list();
        let all: Vec<String> = (0..20).map(long).collect();
        for p in &all {
            saved.add(p).unwrap();
        }
        let names = vault.names();
        assert!(names.len() > 3, "{names:?}");
        for name in &names {
            assert!(vault.get(name).unwrap().unwrap().len() <= PART);
        }
        // The commit and the parts of one slot only.
        let slots: std::collections::BTreeSet<_> = names
            .iter()
            .filter(|n| *n != COMMIT)
            .map(|n| n.split('-').nth(2).unwrap().to_string())
            .collect();
        assert_eq!(slots.len(), 1, "{names:?}");
        let mut expected = all.clone();
        expected.reverse();
        assert_eq!(saved.load().unwrap(), expected);
        for p in &all[1..] {
            saved.remove(p).unwrap();
        }
        assert_eq!(vault.names().len(), 2, "{:?}", vault.names());
        assert_eq!(saved.load().unwrap(), [all[0].clone()]);
    }

    #[test]
    fn clear_empties_the_store() {
        let (saved, vault) = list();
        for i in 0..30 {
            saved.add(&long(i)).unwrap();
        }
        assert_eq!(saved.clear().unwrap(), 30);
        assert!(vault.names().is_empty(), "{:?}", vault.names());
        assert_eq!(saved.count().unwrap(), 0);
    }

    #[test]
    fn the_list_has_a_limit() {
        let (saved, _) = list();
        for i in 0..MAX_PASSWORDS {
            saved.add(&i.to_string()).unwrap();
        }
        let e = saved.add("one more").unwrap_err();
        assert_eq!(e.problem, Problem::Full);
        // One already there still moves to the front.
        assert!(!saved.add("5").unwrap());
        assert_eq!(saved.load().unwrap()[0], "5");
        assert_eq!(saved.add("").unwrap_err().problem, Problem::BadPassword);
        assert_eq!(
            saved.add(&"x".repeat(MAX_LEN + 1)).unwrap_err().problem,
            Problem::BadPassword
        );
    }

    /// A vault that fails every write after the first `writes`, as a
    /// program killed part way through a save leaves the store.
    struct Stops {
        inner: MemoryVault,
        writes: std::sync::atomic::AtomicUsize,
    }

    impl Vault for Stops {
        fn get(&self, name: &str) -> Result<Option<Vec<u8>>> {
            self.inner.get(name)
        }
        fn set(&self, name: &str, bytes: &[u8]) -> Result<()> {
            let left = self.writes.load(std::sync::atomic::Ordering::SeqCst);
            if left == 0 {
                return Err(Error::new(Problem::Unavailable, "stopped"));
            }
            self.writes
                .store(left - 1, std::sync::atomic::Ordering::SeqCst);
            self.inner.set(name, bytes)
        }
        fn delete(&self, name: &str) -> Result<bool> {
            self.inner.delete(name)
        }
    }

    /// A save that stops after any number of parts leaves the list it
    /// replaced whole, and the next save leaves no part of it behind.
    #[test]
    fn a_save_cut_short_leaves_the_old_list() {
        let vault = MemoryVault::default();
        let saved = SavedPasswords::with_vault(Box::new(vault.clone()));
        let before: Vec<String> = (0..12).map(long).collect();
        for p in before.iter().rev() {
            saved.add(p).unwrap();
        }
        let mut grown = before.clone();
        grown.insert(0, long(99));
        let parts = serde_json::to_vec(&grown).unwrap().len().div_ceil(PART);
        for writes in 0..=parts {
            let cut = SavedPasswords::with_vault(Box::new(Stops {
                inner: vault.clone(),
                writes: writes.into(),
            }));
            assert!(cut.add(&long(99)).is_err(), "{writes}");
            assert_eq!(saved.load().unwrap(), before, "after {writes} writes");
        }
        saved.add(&long(99)).unwrap();
        assert_eq!(saved.load().unwrap(), grown);
        saved.remove(&long(99)).unwrap();
        assert_eq!(saved.load().unwrap(), before);
        // The commit and one slot, with nothing left of the cut saves.
        let count = vault.names().len();
        assert_eq!(
            count,
            1 + serde_json::to_vec(&before).unwrap().len().div_ceil(PART)
        );
    }

    /// A vault whose deletes fail after the first `deletes`, as a program
    /// killed while it clears or empties a slot leaves the store.
    struct StopsDeleting {
        inner: MemoryVault,
        deletes: std::sync::atomic::AtomicUsize,
    }

    impl Vault for StopsDeleting {
        fn get(&self, name: &str) -> Result<Option<Vec<u8>>> {
            self.inner.get(name)
        }
        fn set(&self, name: &str, bytes: &[u8]) -> Result<()> {
            self.inner.set(name, bytes)
        }
        fn delete(&self, name: &str) -> Result<bool> {
            let left = self.deletes.load(std::sync::atomic::Ordering::SeqCst);
            if left == 0 {
                return Err(Error::new(Problem::Unavailable, "stopped"));
            }
            self.deletes
                .store(left - 1, std::sync::atomic::Ordering::SeqCst);
            self.inner.delete(name)
        }
    }

    /// A clear or a save that stops after any number of deletes leaves
    /// nothing the next clear misses: no password stays in the store after
    /// a clear that succeeds.
    #[test]
    fn a_delete_cut_short_is_finished_by_the_next_clear() {
        for deletes in 0..12 {
            let vault = MemoryVault::default();
            let saved = SavedPasswords::with_vault(Box::new(vault.clone()));
            for i in 0..12 {
                saved.add(&long(i)).unwrap();
            }
            let cut = |deletes: usize| {
                SavedPasswords::with_vault(Box::new(StopsDeleting {
                    inner: vault.clone(),
                    deletes: deletes.into(),
                }))
            };
            let _ = cut(deletes).clear();
            assert_eq!(saved.clear().map(|_| ()).ok(), Some(()), "{deletes}");
            assert!(vault.names().is_empty(), "{deletes}: {:?}", vault.names());

            // The same for a save, which empties the old slot after its
            // commit.
            for i in 0..12 {
                saved.add(&long(i)).unwrap();
            }
            let _ = cut(deletes).remove(&long(5));
            saved.clear().unwrap();
            assert!(vault.names().is_empty(), "{deletes}: {:?}", vault.names());
        }
    }

    /// Parts of two lists mixed in one slot, as two programs saving at the
    /// same moment leave them, read as damaged and never as a list.
    #[test]
    fn mixed_parts_read_as_damaged() {
        let (saved, vault) = list();
        for i in 0..12 {
            saved.add(&long(i)).unwrap();
        }
        let commit = Commit::parse(&vault.get(COMMIT).unwrap().unwrap()).unwrap();
        let first = part(commit.slot, 1);
        let mut bytes = vault.get(&first).unwrap().unwrap();
        bytes[10] ^= 1;
        vault.set(&first, &bytes).unwrap();
        assert_eq!(saved.load().unwrap_err().problem, Problem::Damaged);
        vault.delete(&first).unwrap();
        assert_eq!(saved.load().unwrap_err().problem, Problem::Damaged);
    }

    /// A store item someone else wrote, or a list cut short, is reported,
    /// never read as passwords, and clear still removes it.
    #[test]
    fn a_damaged_list_is_refused_and_can_be_cleared() {
        let (saved, vault) = list();
        vault.set(COMMIT, b"not a list").unwrap();
        vault.set(&part('a', 0), b"stray").unwrap();
        let e = saved.load().unwrap_err();
        assert_eq!(e.problem, Problem::Damaged);
        assert!(!e.to_string().contains("not a list"), "{e}");
        assert_eq!(saved.add("x").unwrap_err().problem, Problem::Damaged);
        assert_eq!(saved.clear().unwrap(), 0);
        assert!(vault.names().is_empty(), "{:?}", vault.names());
        saved.add("x").unwrap();
        assert_eq!(saved.load().unwrap(), ["x"]);
    }

    #[test]
    fn no_error_message_holds_a_password() {
        let e = Error::from_store(keyring_core::Error::BadEncoding(b"hunter2".to_vec()));
        assert!(!e.to_string().contains("hunter2"), "{e}");
    }
}
