//! `hatchzip-updater`: the one HatchZip program that uses the network, and
//! only when the person turned update checks on. The extractor, the command
//! line tool and the desktop app stay without networking; the app starts
//! this program and reads what it prints.
//!
//! It makes two kinds of request, both plain HTTPS GETs to GitHub with no
//! query string, cookie or identifier: the signed feed of the latest
//! release, and, when the person clicks Update, the one download that
//! replaces this install. Both are checked against the public keys built
//! into this program before anything uses them.

pub mod feed;
pub mod fetch;
pub mod install;
pub mod platform;
pub mod version;

use std::fmt;

use minisign_verify::{PublicKey, Signature, StreamVerifier};

pub const REPO: &str = "https://github.com/xevrion/hatchzip";

/// The feed's file name among each release's downloads.
pub const FEED_NAME: &str = "hatchzip-update.json";

/// The release keys' public halves, in minisign's `.pub` format, one after
/// the other. Normally one; during a change of key, the new one is added
/// here a release before it starts signing, so updaters already installed
/// accept both (updater/README.md). Until a key is made the file holds
/// only a comment line, and this program reports that it is turned off.
pub const PUBLIC_KEY_FILE: &str = include_str!("../hatchzip-update.pub");

/// The keys a signature may be made with.
pub struct Keys(Vec<PublicKey>);

impl Keys {
    pub fn new(keys: Vec<PublicKey>) -> Self {
        Self(keys)
    }

    /// The keys built into this program, or `None` before any was made.
    pub fn built_in() -> Option<Self> {
        let keys = parse_public_keys(PUBLIC_KEY_FILE);
        (!keys.is_empty()).then_some(Self(keys))
    }

    /// Checks with the key the signature names. A signature can only be
    /// checked by the key whose id it carries, so trying each is cheap.
    pub fn verify(&self, data: &[u8], signature: &Signature) -> Result<(), minisign_verify::Error> {
        let mut last = minisign_verify::Error::UnexpectedKeyId;
        for key in &self.0 {
            match key.verify(data, signature, false) {
                Ok(()) => return Ok(()),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    pub fn stream<'a>(
        &'a self,
        signature: &'a Signature,
    ) -> Result<StreamVerifier<'a>, minisign_verify::Error> {
        let mut last = minisign_verify::Error::UnexpectedKeyId;
        for key in &self.0 {
            match key.verify_stream(signature) {
                Ok(v) => return Ok(v),
                Err(e) => last = e,
            }
        }
        Err(last)
    }
}

/// Every key line in a `.pub` file, comments skipped. A line that is not a
/// key is skipped too, so a mangled file turns updates off rather than on
/// with a key nobody holds.
pub fn parse_public_keys(file: &str) -> Vec<PublicKey> {
    file.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("untrusted comment:"))
        .filter_map(|l| PublicKey::from_base64(l).ok())
        .collect()
}

#[derive(Debug)]
pub enum Error {
    Network(String),
    Signature(String),
    Malformed(String),
    /// A feed older than one already accepted.
    Stale {
        published: u64,
        seen: u64,
    },
    Download(String),
    Io(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Network(m)
            | Error::Signature(m)
            | Error::Malformed(m)
            | Error::Download(m)
            | Error::Io(m) => f.write_str(m),
            Error::Stale { published, seen } => write!(
                f,
                "the update file is older ({published}) than one already seen ({seen}), so it was refused"
            ),
        }
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::parse_public_keys;

    #[test]
    fn a_key_file_without_a_key_turns_updates_off() {
        assert!(parse_public_keys("untrusted comment: no key yet\n").is_empty());
        assert!(parse_public_keys("").is_empty());
        assert!(parse_public_keys("untrusted comment: x\nnot base64!\n").is_empty());
    }

    #[test]
    fn reads_one_or_more_keys() {
        let one = "untrusted comment: minisign public key 7A0AD2CC0E9CD4CE\n\
                   RWTO1JwOzNIKelGOVq5Vt7hvS32OXEBpb9tHZJwuMYfhUMfa4NP6GGGW\n";
        assert_eq!(parse_public_keys(one).len(), 1);
        let two = format!(
            "{one}untrusted comment: next key\nRWS8lv4sgFnDDGJ2Gdvmvs2GEA0vtJsN0/fhBtz2Dwwkc7sua2xUtu2G\n"
        );
        assert_eq!(parse_public_keys(&two).len(), 2);
    }
}
