//! The update feed: one file per release, `hatchzip-update.json`, holding
//! the release's description and a minisign signature over it.
//!
//! ```json
//! {"feed": "<the description, as a JSON string>", "signature": "<minisign signature of it>"}
//! ```
//!
//! The description is kept as the exact bytes that were signed, so nothing
//! is re-encoded between signing and checking. It lists every desktop
//! download with its size, SHA-256 and its own minisign signature, so a
//! download is checked against the same key without fetching anything else.

use minisign_verify::Signature;
use serde::{Deserialize, Serialize};

use crate::version::Version;
use crate::{Error, Keys};

/// Written into every feed and checked, so a file signed with the same key
/// for something else is not taken for a HatchZip release.
pub const PRODUCT: &str = "hatchzip";

/// Far more than a feed with every download and long notes needs.
pub const MAX_FEED_BYTES: u64 = 1 << 20;

/// The largest download the feed may describe. The biggest today, the
/// dmg, is about 30 MB.
pub const MAX_ASSET_BYTES: u64 = 1 << 30;

/// How far ahead of this computer's clock a feed's `published` may be.
pub const MAX_CLOCK_SKEW: u64 = 24 * 60 * 60;

#[derive(Debug, Serialize, Deserialize)]
pub struct Envelope {
    pub feed: String,
    pub signature: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Feed {
    pub product: String,
    pub version: String,
    /// When the release was published, in Unix seconds. A feed older than
    /// one already accepted is refused, so an old signed feed served again
    /// can't hide a newer release.
    pub published: u64,
    /// The release notes, Markdown, as on the release page.
    pub notes: String,
    pub assets: Vec<Asset>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Asset {
    pub name: String,
    pub size: u64,
    /// Lowercase hex.
    pub sha256: String,
    /// The download's own minisign signature, as `minisign -S` writes it.
    pub signature: String,
}

/// A feed whose signature checked out and whose fields are sane.
#[derive(Debug, Clone)]
pub struct Verified {
    pub feed: Feed,
    pub version: Version,
}

impl Verified {
    pub fn asset(&self, name: &str) -> Option<&Asset> {
        self.feed.assets.iter().find(|a| a.name == name)
    }
}

/// Checks the signature first and reads the description only after, so
/// nothing an unsigned file says is ever acted on.
pub fn open(bytes: &[u8], keys: &Keys) -> Result<Verified, Error> {
    let envelope: Envelope = serde_json::from_slice(bytes)
        .map_err(|e| Error::Malformed(format!("the update file is not valid: {e}")))?;
    let signature = Signature::decode(&envelope.signature)
        .map_err(|e| Error::Signature(format!("the update file's signature is not valid: {e}")))?;
    keys.verify(envelope.feed.as_bytes(), &signature)
        .map_err(|e| Error::Signature(format!("the update file is not signed by HatchZip: {e}")))?;
    let feed: Feed = serde_json::from_str(&envelope.feed).map_err(|e| {
        Error::Malformed(format!("the signed update description is not valid: {e}"))
    })?;
    check(feed)
}

fn check(feed: Feed) -> Result<Verified, Error> {
    if feed.product != PRODUCT {
        return Err(Error::Malformed(format!(
            "the update file is for {:?}, not HatchZip",
            feed.product
        )));
    }
    let version = Version::parse(&feed.version).ok_or_else(|| {
        Error::Malformed(format!(
            "the update file names no valid version: {:?}",
            feed.version
        ))
    })?;
    for asset in &feed.assets {
        if !safe_name(&asset.name) {
            return Err(Error::Malformed(format!(
                "the update file names a download that can't be one: {:?}",
                asset.name
            )));
        }
        if asset.size == 0 || asset.size > MAX_ASSET_BYTES {
            return Err(Error::Malformed(format!(
                "the update file gives {} an impossible size",
                asset.name
            )));
        }
        if asset.sha256.len() != 64
            || !asset
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(Error::Malformed(format!(
                "the update file gives {} no valid SHA-256",
                asset.name
            )));
        }
        Signature::decode(&asset.signature).map_err(|e| {
            Error::Malformed(format!(
                "the signature for {} is not valid: {e}",
                asset.name
            ))
        })?;
    }
    Ok(Verified { feed, version })
}

/// A file name with nothing that could leave the release's download folder
/// or the folder it is saved to.
pub fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

/// What a verified feed means for the running version.
#[derive(Debug)]
pub enum Decision {
    /// Nothing newer. `published` is saved by the caller and passed back
    /// as `seen` next time.
    Current {
        published: u64,
    },
    Update(Verified),
}

/// `seen` is the `published` time of the newest feed accepted before. A
/// feed older than that is refused: it can only be an old file served
/// again. A version not newer than the running one is never offered, so
/// nothing can be downgraded, and a release candidate is offered only to
/// someone already running one.
///
/// `now` is the clock, in Unix seconds. A feed published more than a day
/// after it is refused: kept as `seen`, it would make every real feed look
/// replayed until that time came.
pub fn decide(
    feed: Verified,
    current: &Version,
    seen: Option<u64>,
    now: u64,
) -> Result<Decision, Error> {
    if feed.feed.published > now.saturating_add(MAX_CLOCK_SKEW) {
        return Err(Error::Malformed(format!(
            "the update file says it was published at {}, later than this computer's clock allows",
            feed.feed.published
        )));
    }
    if let Some(seen) = seen
        && feed.feed.published < seen
    {
        return Err(Error::Stale {
            published: feed.feed.published,
            seen,
        });
    }
    let candidate_for_a_release = feed.version.is_pre_release() && !current.is_pre_release();
    if feed.version > *current && !candidate_for_a_release {
        Ok(Decision::Update(feed))
    } else {
        Ok(Decision::Current {
            published: feed.feed.published,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::safe_name;

    #[test]
    fn download_names() {
        for good in [
            "HatchZip-x64-setup.exe",
            "HatchZip-x64.msi",
            "HatchZip-aarch64.dmg",
            "HatchZip-0.2.1-x86_64.AppImage",
        ] {
            assert!(safe_name(good), "{good}");
        }
        for bad in [
            "",
            ".hidden",
            "..",
            "a/b",
            "a\\b",
            "C:x",
            "x?y=1",
            "name with space",
            "%2e%2e",
        ] {
            assert!(!safe_name(bad), "{bad}");
        }
    }
}
