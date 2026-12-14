//! The saved password list: passwords the person chose to keep, tried in
//! turn on an archive that needs one before anyone is asked. Each is proven
//! the way a typed one is ([`crate::engine::Job::check_password`]) before
//! anything is touched, so a list is never more than a quicker way to type.
//!
//! The list lives only in the system's secret store: the login Keychain on
//! macOS, Credential Manager on Windows and the Secret Service on Linux. It
//! is never written to the settings file, the journal or a log. A store item
//! holds at most 2560 bytes on Windows, so the list is kept as JSON split
//! over as many items as it needs, `saved-passwords`, `saved-passwords-1`
//! and so on.

use std::fmt;
use std::sync::Arc;

use keyring_core::{CredentialStore, Entry};

/// The name the items are kept under.
const SERVICE: &str = "io.github.xevrion.hatchzip";
const USER: &str = "saved-passwords";
/// Bytes per item, under Windows' 2560.
const PART: usize = 2048;
/// Every saved password may be tried on an archive, and a 7z derives its
/// key from each in a fraction of a second; a longer list would make an
/// archive none of them opens slow to reach the prompt.
pub const MAX_PASSWORDS: usize = 100;
/// Longer than any password anyone types.
pub const MAX_LEN: usize = 1024;
/// Written in front of the JSON, so a later layout can tell this one apart.
const VERSION: &str = "1\n";

/// What went wrong with the list, for a front end to word in its own
/// language. `Display` is the English the command line prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    /// No secret store answered: no Secret Service running on Linux, or the
    /// store refused for a reason of its own.
    Unavailable,
    /// The program runs in a Flatpak or snap that keeps it from the store.
    Sandboxed,
    /// The store is locked, or the person turned down the request to open it.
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

/// Where the list's parts are kept: the system's store, or a stand-in.
pub trait Vault: Send + Sync {
    /// Part `n`, or `None` when there is no such part.
    fn get(&self, n: usize) -> Result<Option<Vec<u8>>>;
    fn set(&self, n: usize, bytes: &[u8]) -> Result<()>;
    /// Whether there was a part `n` to delete.
    fn delete(&self, n: usize) -> Result<bool>;
}

/// The saved password list. Every call reads the store again, so two
/// programs changing the list at once lose at most one change.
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
        let mut bytes = Vec::new();
        let mut n = 0;
        while let Some(part) = self.vault.get(n)? {
            bytes.extend(part);
            n += 1;
        }
        if bytes.is_empty() {
            return Ok(Vec::new());
        }
        let damaged = || Error::new(Problem::Damaged, String::new());
        let text = std::str::from_utf8(&bytes).map_err(|_| damaged())?;
        let json = text.strip_prefix(VERSION).ok_or_else(damaged)?;
        serde_json::from_str(json).map_err(|_| damaged())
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
        self.delete_from(0)?;
        Ok(count)
    }

    fn store(&self, list: &[String]) -> Result<()> {
        if list.is_empty() {
            return self.delete_from(0);
        }
        let json = serde_json::to_string(list).expect("strings serialize");
        let bytes = [VERSION.as_bytes(), json.as_bytes()].concat();
        let parts: Vec<&[u8]> = bytes.chunks(PART).collect();
        for (n, part) in parts.iter().enumerate() {
            self.vault.set(n, part)?;
        }
        // A shorter list leaves parts of the longer one behind.
        self.delete_from(parts.len())
    }

    fn delete_from(&self, first: usize) -> Result<()> {
        let mut n = first;
        while self.vault.delete(n)? {
            n += 1;
        }
        Ok(())
    }
}

fn user(n: usize) -> String {
    match n {
        0 => USER.to_string(),
        n => format!("{USER}-{n}"),
    }
}

struct Keychain(Arc<CredentialStore>);

impl Keychain {
    fn entry(&self, n: usize) -> Result<Entry> {
        Entry::new_in_store(&self.0, SERVICE, &user(n)).map_err(Error::from_store)
    }
}

impl Vault for Keychain {
    fn get(&self, n: usize) -> Result<Option<Vec<u8>>> {
        match self.entry(n)?.get_secret() {
            Ok(bytes) => Ok(Some(bytes)),
            Err(keyring_core::Error::NoEntry) => Ok(None),
            Err(e) => Err(Error::from_store(e)),
        }
    }

    fn set(&self, n: usize, bytes: &[u8]) -> Result<()> {
        self.entry(n)?.set_secret(bytes).map_err(Error::from_store)
    }

    fn delete(&self, n: usize) -> Result<bool> {
        match self.entry(n)?.delete_credential() {
            Ok(()) => Ok(true),
            Err(keyring_core::Error::NoEntry) => Ok(false),
            Err(e) => Err(Error::from_store(e)),
        }
    }
}

/// A folder standing in for the store in debug builds: one file per part.
/// Only the tests use it.
struct FolderVault(std::path::PathBuf);

impl FolderVault {
    fn io(e: std::io::Error) -> Error {
        Error::new(Problem::Unavailable, e.to_string())
    }
}

impl Vault for FolderVault {
    fn get(&self, n: usize) -> Result<Option<Vec<u8>>> {
        match std::fs::read(self.0.join(user(n))) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Self::io(e)),
        }
    }

    fn set(&self, n: usize, bytes: &[u8]) -> Result<()> {
        std::fs::create_dir_all(&self.0).map_err(Self::io)?;
        std::fs::write(self.0.join(user(n)), bytes).map_err(Self::io)
    }

    fn delete(&self, n: usize) -> Result<bool> {
        match std::fs::remove_file(self.0.join(user(n))) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(Self::io(e)),
        }
    }
}

/// A store in memory, for tests of the list and of the front ends.
#[derive(Default, Clone)]
pub struct MemoryVault(Arc<std::sync::Mutex<std::collections::BTreeMap<usize, Vec<u8>>>>);

impl MemoryVault {
    /// How many parts are stored.
    pub fn parts(&self) -> usize {
        self.0.lock().unwrap().len()
    }
}

impl Vault for MemoryVault {
    fn get(&self, n: usize) -> Result<Option<Vec<u8>>> {
        Ok(self.0.lock().unwrap().get(&n).cloned())
    }

    fn set(&self, n: usize, bytes: &[u8]) -> Result<()> {
        self.0.lock().unwrap().insert(n, bytes.to_vec());
        Ok(())
    }

    fn delete(&self, n: usize) -> Result<bool> {
        Ok(self.0.lock().unwrap().remove(&n).is_some())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list() -> (SavedPasswords, MemoryVault) {
        let vault = MemoryVault::default();
        (SavedPasswords::with_vault(Box::new(vault.clone())), vault)
    }

    #[test]
    fn an_empty_store_is_an_empty_list() {
        let (saved, _) = list();
        assert_eq!(saved.load().unwrap(), Vec::<String>::new());
        assert_eq!(saved.count().unwrap(), 0);
        assert!(!saved.remove("x").unwrap());
        assert_eq!(saved.clear().unwrap(), 0);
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
        assert_eq!(vault.parts(), 1);
        assert!(saved.remove("only").unwrap());
        assert_eq!(vault.parts(), 0);
    }

    /// Windows holds 2560 bytes an item; a long list spreads over several,
    /// and shrinking it deletes the parts it no longer needs.
    #[test]
    fn a_long_list_spans_parts_and_shrinks_back() {
        let (saved, vault) = list();
        let long: Vec<String> = (0..20)
            .map(|i| format!("{i:02}{}", "é".repeat(200)))
            .collect();
        for p in &long {
            saved.add(p).unwrap();
        }
        assert!(vault.parts() > 2, "{} parts", vault.parts());
        for i in 0..vault.parts() {
            assert!(vault.get(i).unwrap().unwrap().len() <= PART);
        }
        let mut expected = long.clone();
        expected.reverse();
        assert_eq!(saved.load().unwrap(), expected);
        for p in &long[1..] {
            saved.remove(p).unwrap();
        }
        assert_eq!(vault.parts(), 1);
        assert_eq!(saved.load().unwrap(), [long[0].clone()]);
    }

    #[test]
    fn clear_empties_the_store() {
        let (saved, vault) = list();
        for i in 0..30 {
            saved.add(&format!("{i}{}", "x".repeat(300))).unwrap();
        }
        assert_eq!(saved.clear().unwrap(), 30);
        assert_eq!(vault.parts(), 0);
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

    /// A store item someone else wrote, or a list cut short, is reported,
    /// never read as passwords, and clear still removes it.
    #[test]
    fn a_damaged_list_is_refused_and_can_be_cleared() {
        let (saved, vault) = list();
        vault.set(0, b"not a list").unwrap();
        let e = saved.load().unwrap_err();
        assert_eq!(e.problem, Problem::Damaged);
        assert!(!e.to_string().contains("not a list"), "{e}");
        assert_eq!(saved.add("x").unwrap_err().problem, Problem::Damaged);
        assert_eq!(saved.clear().unwrap(), 0);
        assert_eq!(vault.parts(), 0);
        saved.add("x").unwrap();
        assert_eq!(saved.load().unwrap(), ["x"]);
    }

    #[test]
    fn no_error_message_holds_a_password() {
        let e = Error::from_store(keyring_core::Error::BadEncoding(b"hunter2".to_vec()));
        assert!(!e.to_string().contains("hunter2"), "{e}");
    }
}
