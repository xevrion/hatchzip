//! The two requests: the feed, and the one download an update installs.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use minisign_verify::Signature;
use sha2::{Digest, Sha256};
use ureq::Agent;
use ureq::tls::{RootCerts, TlsConfig};

use crate::feed::{self, Asset, MAX_FEED_BYTES, Verified};
use crate::version::Version;
use crate::{Error, Keys};

pub struct Client {
    agent: Agent,
    base: String,
}

impl Client {
    /// GitHub over HTTPS only, redirects included, with the system's own
    /// certificate checks. No cookies (ureq's cookie support is not built
    /// in), no compression, and a user agent that says nothing about the
    /// person or their system.
    pub fn github() -> Self {
        Self::new(crate::REPO, true)
    }

    /// Plain HTTP to a server on this machine, for the tests.
    #[doc(hidden)]
    pub fn local(base: &str) -> Self {
        assert!(
            base.starts_with("http://127.0.0.1:"),
            "only a local test server may be reached without HTTPS"
        );
        Self::new(base, false)
    }

    fn new(base: &str, https_only: bool) -> Self {
        let tls = TlsConfig::builder()
            .root_certs(RootCerts::PlatformVerifier)
            .unversioned_rustls_crypto_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .build();
        let agent = Agent::config_builder()
            .https_only(https_only)
            .tls_config(tls)
            .user_agent("hatchzip-updater")
            // GitHub sends release downloads on to its download host.
            .max_redirects(5)
            .timeout_connect(Some(Duration::from_secs(20)))
            .timeout_recv_response(Some(Duration::from_secs(30)))
            // A slow line is fine, a stalled one is not.
            .timeout_per_read(Some(Duration::from_secs(60)))
            .build()
            .new_agent();
        Self {
            agent,
            base: base.trim_end_matches('/').to_owned(),
        }
    }

    /// The feed of whichever release GitHub calls the latest. The release
    /// workflow publishes release candidates as prereleases, which GitHub
    /// never calls the latest, and gives them no feed.
    pub fn feed_url(&self) -> String {
        format!(
            "{}/releases/latest/download/{}",
            self.base,
            crate::FEED_NAME
        )
    }

    pub fn asset_url(&self, version: &Version, name: &str) -> String {
        format!("{}/releases/download/v{version}/{name}", self.base)
    }

    pub fn release_page(&self, version: &Version) -> String {
        format!("{}/releases/tag/v{version}", self.base)
    }

    pub fn fetch_feed(&self, keys: &Keys) -> Result<Verified, Error> {
        let url = self.feed_url();
        let mut response = self
            .agent
            .get(&url)
            .config()
            // The feed is small: a minute covers the slowest line, and a
            // check never hangs in the background longer than that.
            .timeout_global(Some(Duration::from_secs(60)))
            .build()
            .call()
            .map_err(|e| Error::Network(format!("could not fetch {url}: {e}")))?;
        let bytes = response
            .body_mut()
            .with_config()
            .limit(MAX_FEED_BYTES)
            .read_to_vec()
            .map_err(|e| Error::Network(format!("could not read {url}: {e}")))?;
        feed::open(&bytes, keys)
    }

    /// Downloads `asset` of `release` to `to`, checking as it goes that it
    /// is no larger than the feed says, and at the end its size, SHA-256
    /// and signature. The file exists at `to` only if every check passed;
    /// a partial or wrong download is removed. `to` should be in a folder
    /// made for this download (`install::work_dir`), so no name in it can
    /// be guessed and prepared beforehand.
    pub fn download(
        &self,
        release: &Verified,
        asset: &Asset,
        keys: &Keys,
        to: &Path,
        mut progress: impl FnMut(u64, u64),
    ) -> Result<(), Error> {
        let partial = to.with_extension("partial");
        self.download_to(release, asset, keys, &partial, &mut progress)?;
        fs::rename(&partial, to).map_err(|e| {
            let _ = fs::remove_file(&partial);
            Error::Io(format!(
                "could not move the download to {}: {e}",
                to.display()
            ))
        })
    }

    fn download_to(
        &self,
        release: &Verified,
        asset: &Asset,
        keys: &Keys,
        path: &Path,
        progress: &mut impl FnMut(u64, u64),
    ) -> Result<(), Error> {
        let signature = Signature::decode(&asset.signature).map_err(|e| {
            Error::Signature(format!(
                "the signature for {} is not valid: {e}",
                asset.name
            ))
        })?;
        let mut verifier = keys.stream(&signature).map_err(|e| {
            Error::Signature(format!(
                "{} is not signed by HatchZip's key: {e}",
                asset.name
            ))
        })?;
        let url = self.asset_url(&release.version, &asset.name);
        let response = self
            .agent
            .get(&url)
            .call()
            .map_err(|e| Error::Network(format!("could not download {url}: {e}")))?;
        let mut body = response
            .into_body()
            .into_with_config()
            .limit(asset.size)
            .reader();
        // A new file only: never one that is already there, or a link
        // someone put in its place. Declared before `file` so `file` closes
        // before Drop removes `path` on error (required on Windows).
        struct Partial<'a>(Option<&'a Path>);
        impl Drop for Partial<'_> {
            fn drop(&mut self) {
                if let Some(path) = self.0 {
                    let _ = fs::remove_file(path);
                }
            }
        }
        let mut cleanup = Partial(None);
        let mut file = File::options()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|e| Error::Io(format!("could not create {}: {e}", path.display())))?;
        cleanup.0 = Some(path);
        let mut sha = Sha256::new();
        let mut done = 0u64;
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = body.read(&mut buf).map_err(|e| {
                Error::Network(format!("the download of {} failed: {e}", asset.name))
            })?;
            if n == 0 {
                break;
            }
            let chunk = &buf[..n];
            sha.update(chunk);
            verifier.update(chunk);
            file.write_all(chunk)
                .map_err(|e| Error::Io(format!("could not write {}: {e}", path.display())))?;
            done += n as u64;
            progress(done, asset.size);
        }
        if done != asset.size {
            return Err(Error::Download(format!(
                "{} has {done} bytes, the update file says {}",
                asset.name, asset.size
            )));
        }
        let sha = hex(&sha.finalize());
        if sha != asset.sha256 {
            return Err(Error::Download(format!(
                "{} does not match the SHA-256 in the update file",
                asset.name
            )));
        }
        verifier.finalize().map_err(|e| {
            Error::Signature(format!(
                "{} is not signed by HatchZip's key: {e}",
                asset.name
            ))
        })?;
        file.sync_all()
            .map_err(|e| Error::Io(format!("could not save {}: {e}", path.display())))?;
        cleanup.0 = None;
        Ok(())
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
