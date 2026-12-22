// `cfg(lzma_snapshot)`: the lzma-rust2 being built is the workspace's patched
// copy (vendor/lzma-rust2), which can save an LZMA2 decoder between two
// chunks and restore it. That copy's build script says so through its
// `links` metadata. A build against the crates.io copy, as `cargo install`
// does, sees nothing, leaves the snapshot code out and refuses a one-block
// .tar.xz in place, as before.
//
// `cfg(zstd_snapshot)`: the same for ruzstd (vendor/ruzstd), which can save
// a zstd frame decoder between two blocks. Without it a one-frame .tar.zst
// is refused in place, as before.
//
// `cfg(rar_snapshot)`: the same for UnRAR (vendor/unrar-ng-sys), which can
// save the decoder of a solid RAR 5 archive between two files.
fn main() {
    println!("cargo::rustc-check-cfg=cfg(lzma_snapshot)");
    println!("cargo::rustc-check-cfg=cfg(zstd_snapshot)");
    println!("cargo::rustc-check-cfg=cfg(rar_snapshot)");
    println!("cargo::rerun-if-env-changed=DEP_LZMA_RUST2_SNAPSHOT_API");
    println!("cargo::rerun-if-env-changed=DEP_RUZSTD_SNAPSHOT_API");
    println!("cargo::rerun-if-env-changed=DEP_UNRAR_NG_SYS_SNAPSHOT_API");
    if std::env::var_os("DEP_LZMA_RUST2_SNAPSHOT_API").is_some() {
        println!("cargo::rustc-cfg=lzma_snapshot");
    }
    if std::env::var_os("DEP_RUZSTD_SNAPSHOT_API").is_some() {
        println!("cargo::rustc-cfg=zstd_snapshot");
    }
    if std::env::var_os("DEP_UNRAR_NG_SYS_SNAPSHOT_API").is_some() {
        println!("cargo::rustc-cfg=rar_snapshot");
    }
}
