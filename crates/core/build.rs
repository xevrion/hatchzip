// `cfg(lzma_snapshot)`: the lzma-rust2 being built is the workspace's patched
// copy (vendor/lzma-rust2), which can save an LZMA2 decoder between two
// chunks and restore it. That copy's build script says so through its
// `links` metadata. A build against the crates.io copy, as `cargo install`
// does, sees nothing, leaves the snapshot code out and refuses a one-block
// .tar.xz in place, as before.
fn main() {
    println!("cargo::rustc-check-cfg=cfg(lzma_snapshot)");
    println!("cargo::rerun-if-env-changed=DEP_LZMA_RUST2_SNAPSHOT_API");
    if std::env::var_os("DEP_LZMA_RUST2_SNAPSHOT_API").is_some() {
        println!("cargo::rustc-cfg=lzma_snapshot");
    }
}
