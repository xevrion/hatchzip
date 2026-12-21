//! HatchZip's Quick Look preview extension for macOS: press Space on an
//! archive in Finder to see what is inside and whether extracting it in
//! place fits, without opening the app.
//!
//! It only reads. Quick Look runs it in the App Sandbox with no entitlement
//! but the sandbox itself (`packaging/macos/preview.entitlements`), which
//! lets it read the previewed file and nothing else, and write nowhere and
//! reach no network. The page is built in [`page`] from what [`preview`]
//! reads; [`platform`] is the extension's entry point.

// Only the macOS extension uses these; elsewhere they are built for their
// tests.
#[cfg(any(target_os = "macos", test))]
mod page;
mod platform;
#[cfg(any(target_os = "macos", test))]
mod preview;
#[cfg(any(target_os = "macos", test))]
mod tr;

fn main() {
    platform::main();
}
