//! Makes the release key, once. See "The release key" in updater/README.md.
//!
//! ```text
//! cargo run --example keygen -- ~/hatchzip-update.key
//! ```
//!
//! Writes the secret key, unencrypted (the release workflow signs without a
//! person at hand), to the given file, readable only by you, and its public
//! half into `updater/hatchzip-update.pub`. Ed25519, which every minisign
//! version can check. Refuses to overwrite either key.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;

use minisign::{KeyAlgorithm, KeyPair};

fn main() {
    if let Err(e) = run() {
        eprintln!("keygen: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let secret_path = PathBuf::from(
        std::env::args()
            .nth(1)
            .ok_or("usage: keygen <file for the secret key>")?,
    );
    let public_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("hatchzip-update.pub");
    if hatchzip_updater::public_key().is_some() {
        return Err(format!(
            "{} already has a key; a new one would lock out every installed updater",
            public_path.display()
        ));
    }

    let pair =
        KeyPair::generate_unencrypted_keypair(KeyAlgorithm::Ed25519).map_err(|e| e.to_string())?;
    let secret = pair
        .sk
        .to_box(Some("HatchZip update key"))
        .map_err(|e| e.to_string())?
        .into_string();
    let public = pair.pk.to_box().map_err(|e| e.to_string())?.into_string();

    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options
        .open(&secret_path)
        .map_err(|e| format!("{}: {e}", secret_path.display()))?;
    file.write_all(secret.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("{}: {e}", secret_path.display()))?;
    std::fs::write(&public_path, &public).map_err(|e| format!("{}: {e}", public_path.display()))?;

    println!("secret key: {}", secret_path.display());
    println!("public key: {}", public_path.display());
    print!("{public}");
    Ok(())
}
