//! `hatchzip-updater`: the one HatchZip program that uses the network, and
//! only when the person turned update checks on. The extractor, the command
//! line tool and the desktop app stay without networking; the app starts
//! this program and reads what it prints.
//!
//! It makes two kinds of request, both plain HTTPS GETs to GitHub with no
//! query string, cookie or identifier: the signed feed of the latest
//! release, and, when the person clicks Update, the one download that
//! replaces this install. Both are checked against the public key built
//! into this program before anything uses them.

pub mod feed;
pub mod fetch;
pub mod version;

use std::fmt;

use minisign_verify::PublicKey;

pub const REPO: &str = "https://github.com/xevrion/hatchzip";

/// The feed's file name among each release's downloads.
pub const FEED_NAME: &str = "hatchzip-update.json";

/// The release key's public half, in minisign's `.pub` format. Until a key
/// is made (updater/README.md) the file holds only its comment line, and
/// this program reports that it is turned off.
const PUBLIC_KEY_FILE: &str = include_str!("../hatchzip-update.pub");

pub fn public_key() -> Option<PublicKey> {
    parse_public_key(PUBLIC_KEY_FILE)
}

fn parse_public_key(file: &str) -> Option<PublicKey> {
    let line = file
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("untrusted comment:"))?;
    PublicKey::from_base64(line).ok()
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
    #[test]
    fn a_key_file_without_a_key_turns_updates_off() {
        assert!(super::parse_public_key("untrusted comment: no key yet\n").is_none());
        assert!(super::parse_public_key("").is_none());
        assert!(super::parse_public_key("untrusted comment: x\nnot base64!\n").is_none());
    }

    #[test]
    fn reads_a_minisign_public_key_file() {
        let file = "untrusted comment: minisign public key 7A0AD2CC0E9CD4CE\n\
                    RWTO1JwOzNIKelGOVq5Vt7hvS32OXEBpb9tHZJwuMYfhUMfa4NP6GGGW\n";
        assert!(super::parse_public_key(file).is_some());
    }
}
