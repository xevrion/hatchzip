//! Signs a release's downloads and writes its update feed. Run by the
//! release workflow, with the secret key in `HATCHZIP_UPDATE_KEY`:
//!
//! ```text
//! cargo run --release --example release-feed -- --tag v0.2.1 --notes notes.md --dist dist
//! ```
//!
//! Every download in `dist` gets a `<name>.minisig` next to it, and the
//! desktop downloads (`HatchZip-*`) go into `dist/hatchzip-update.json`,
//! except for a release candidate, which gets no feed.
//! The key must be the one in `updater/hatchzip-update.pub`, the key the
//! updater is built with, and the written feed is checked with that key
//! before this returns, so a release can't publish a feed its own updater
//! refuses.

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use hatchzip_updater::feed::{self, Asset, Envelope, Feed, PRODUCT};
use hatchzip_updater::version::Version;
use minisign::{PublicKey, SecretKey, SecretKeyBox};
use sha2::{Digest, Sha256};

fn main() {
    if let Err(e) = run() {
        eprintln!("release-feed: {e}");
        std::process::exit(1);
    }
}

fn arg(args: &[String], name: &str) -> Result<String, String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
        .ok_or_else(|| format!("{name} is required"))
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let tag = arg(&args, "--tag")?;
    let notes = fs::read_to_string(arg(&args, "--notes")?).map_err(|e| format!("notes: {e}"))?;
    let dist = PathBuf::from(arg(&args, "--dist")?);
    let version = tag.strip_prefix('v').unwrap_or(&tag);
    let parsed = Version::parse(version).ok_or_else(|| format!("{tag} is not a version tag"))?;

    let secret = std::env::var("HATCHZIP_UPDATE_KEY")
        .map_err(|_| "HATCHZIP_UPDATE_KEY is not set".to_string())?;
    let sk = SecretKeyBox::from_string(&secret)
        .and_then(|b| b.into_unencrypted_secret_key())
        .map_err(|e| {
            format!("HATCHZIP_UPDATE_KEY is not an unencrypted minisign secret key: {e}")
        })?;
    let pk = PublicKey::from_secret_key(&sk).map_err(|e| e.to_string())?;
    let built_in = hatchzip_updater::public_key().ok_or(
        "HATCHZIP_UPDATE_KEY is set, but updater/hatchzip-update.pub has no key: add its public half",
    )?;
    let built_in_b64 = include_str!("../hatchzip-update.pub")
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("untrusted comment:"))
        .unwrap_or_default();
    if pk.to_base64() != built_in_b64 {
        return Err(
            "HATCHZIP_UPDATE_KEY is not the key in updater/hatchzip-update.pub, so the updater would refuse this release"
                .into(),
        );
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs();
    let mut names: Vec<String> = fs::read_dir(&dist)
        .map_err(|e| format!("{}: {e}", dist.display()))?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| {
            !n.ends_with(".sha256")
                && !n.ends_with(".minisig")
                && !n.ends_with(".intoto.jsonl")
                && n != hatchzip_updater::FEED_NAME
        })
        .collect();
    names.sort();

    let mut assets = Vec::new();
    for name in &names {
        let path = dist.join(name);
        let data = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let signature = sign(
            &pk,
            &sk,
            &data,
            &format!("timestamp:{now}\tfile:{name}\thashed"),
        )?;
        fs::write(dist.join(format!("{name}.minisig")), &signature)
            .map_err(|e| format!("{name}.minisig: {e}"))?;
        if name.starts_with("HatchZip-") {
            if !feed::safe_name(name) {
                return Err(format!("{name} can't be named in the feed"));
            }
            assets.push(Asset {
                name: name.clone(),
                size: data.len() as u64,
                sha256: Sha256::digest(&data)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect(),
                signature,
            });
        }
    }
    if assets.is_empty() {
        return Err(format!("no HatchZip-* downloads in {}", dist.display()));
    }
    // GitHub calls whatever was published last the latest release, a
    // release candidate included, and the updater fetches the latest's
    // feed. With no feed in a candidate's release, nobody on a release is
    // offered it; they keep the previous feed's answer until the next one.
    if parsed.is_pre_release() {
        println!("{version} is a release candidate: downloads signed, no update feed");
        return Ok(());
    }

    let feed = Feed {
        product: PRODUCT.into(),
        version: version.into(),
        published: now,
        notes: notes.trim().to_owned(),
        assets,
    };
    let text = serde_json::to_string_pretty(&feed).map_err(|e| e.to_string())?;
    let signature = sign(
        &pk,
        &sk,
        text.as_bytes(),
        &format!(
            "timestamp:{now}\tfile:{}\thashed",
            hatchzip_updater::FEED_NAME
        ),
    )?;
    let envelope = serde_json::to_vec_pretty(&Envelope {
        feed: text,
        signature,
    })
    .map_err(|e| e.to_string())?;
    let out = dist.join(hatchzip_updater::FEED_NAME);
    fs::write(&out, &envelope).map_err(|e| format!("{}: {e}", out.display()))?;

    // What the updater will do with it.
    let verified = feed::open(&fs::read(&out).map_err(|e| e.to_string())?, &built_in)
        .map_err(|e| format!("the written feed does not verify: {e}"))?;
    for asset in &verified.feed.assets {
        check_asset(&dist.join(&asset.name), asset, &built_in)?;
        println!("{} {} bytes", asset.name, asset.size);
    }
    println!(
        "{} for {version}, {} downloads",
        out.display(),
        verified.feed.assets.len()
    );
    Ok(())
}

fn sign(pk: &PublicKey, sk: &SecretKey, data: &[u8], trusted: &str) -> Result<String, String> {
    minisign::sign(Some(pk), sk, Cursor::new(data), Some(trusted), None)
        .map(|s| s.into_string())
        .map_err(|e| e.to_string())
}

fn check_asset(path: &Path, asset: &Asset, key: &minisign_verify::PublicKey) -> Result<(), String> {
    let data = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let signature =
        minisign_verify::Signature::decode(&asset.signature).map_err(|e| e.to_string())?;
    let mut verifier = key.verify_stream(&signature).map_err(|e| e.to_string())?;
    verifier.update(&data);
    verifier
        .finalize()
        .map_err(|e| format!("{} does not verify: {e}", asset.name))
}
