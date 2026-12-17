//! Compiles the `.slint` files with the built-in style that looks most at
//! home on the target system, and on Windows embeds the icon and version
//! into the executable. Both depend on the target, not the build machine,
//! so this reads the target from Cargo instead of `cfg`. It also embeds this
//! version's highlights from CHANGELOG.md and the date of the source it is
//! built from, for the notices in `src/updates.rs`.

use std::path::{Path, PathBuf};
use std::process::Command;

#[path = "src/changelog.rs"]
mod changelog;

/// How many of the release's changes the What's new window lists.
const HIGHLIGHTS: usize = 8;

/// Nothing of HatchZip is older than this (2025-01-01). An earlier date is
/// a placeholder, such as the 1980 that Nix sets SOURCE_DATE_EPOCH to, and
/// would make every build look years old.
const EARLIEST: u64 = 1_735_689_600;

fn main() {
    embed_highlights();
    embed_source_date();

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let style = match target_os.as_str() {
        "windows" => "fluent",
        "macos" => "cupertino",
        // Fluent is the most neutral of the rest next to GNOME and KDE, and
        // the only one besides Qt that ships a polished table and menus.
        _ => "fluent",
    };
    // SLINT_STYLE still wins, to preview another style without editing this.
    let style = std::env::var("SLINT_STYLE").unwrap_or_else(|_| style.to_string());
    println!("cargo:rerun-if-env-changed=SLINT_STYLE");
    // GUI tests locate controls by their accessibility labels, independent of
    // platform-specific layout. Release builds do not need this debug data.
    let config = slint_build::CompilerConfiguration::new()
        .with_style(style)
        .with_debug_info(std::env::var("PROFILE").as_deref() == Ok("debug"))
        .with_bundled_translations("translations")
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);
    slint_build::compile_with_config("ui/app.slint", config).expect("compiling the UI");

    if target_os == "windows" {
        // Explorer, the Start menu, "Open with" and the right-click entries
        // all show icon 0 of the exe; the installer reads ProductVersion.
        let icon = "../../assets/icon/hatchzip.ico";
        println!("cargo:rerun-if-changed={icon}");
        let mut res = winresource::WindowsResource::new();
        res.set_icon(icon)
            .set("ProductName", "HatchZip")
            .set("FileDescription", "HatchZip")
            .set("CompanyName", "HatchZip")
            .set("LegalCopyright", "MIT OR Apache-2.0");
        res.compile()
            .expect("embedding the Windows icon and version");
    }
}

fn embed_highlights() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let path = manifest.join("../../CHANGELOG.md");
    // A missing path would rerun this script on every build.
    if path.exists() {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    let version = std::env::var("CARGO_PKG_VERSION").unwrap();
    // A source tree without the file builds, with nothing to show.
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let lines = changelog::highlights(&text, &version, HIGHLIGHTS);
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("highlights.txt");
    std::fs::write(out, lines.join("\n")).expect("writing the release highlights");
}

/// The date of the source, not of the build machine's clock, so the same
/// commit always builds the same binary: SOURCE_DATE_EPOCH when the builder
/// sets it, otherwise the last commit's date. Left out when neither is
/// known, which turns the reminder off for that build.
fn embed_source_date() {
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let date = std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&d| d >= EARLIEST)
        .or_else(|| commit_date(&manifest));
    if let Some(date) = date {
        println!("cargo:rustc-env=HATCHZIP_SOURCE_DATE={date}");
    }
}

fn commit_date(dir: &Path) -> Option<u64> {
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    // A source tarball unpacked inside some other repository would get that
    // repository's date; only HatchZip's own checkout counts.
    let root = std::fs::canonicalize(dir.join("../..")).ok()?;
    let top = std::fs::canonicalize(git(&["rev-parse", "--show-toplevel"])?).ok()?;
    if top != root {
        return None;
    }
    // HEAD's log changes with every commit and checkout, in a worktree too.
    if let Some(log) = git(&[
        "rev-parse",
        "--path-format=absolute",
        "--git-path",
        "logs/HEAD",
    ]) && Path::new(&log).exists()
    {
        println!("cargo:rerun-if-changed={log}");
    }
    git(&["log", "-1", "--format=%ct"])?
        .parse()
        .ok()
        .filter(|&d| d >= EARLIEST)
}
