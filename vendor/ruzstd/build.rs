// HatchZip: this copy has `FrameDecoder::snapshot` and `restore`. A crate
// that depends on it directly sees `DEP_RUZSTD_SNAPSHOT_API=1` in its own
// build script; the copy on crates.io has no build script, so a build
// against it sees nothing and leaves the snapshot code out.
fn main() {
    println!("cargo::metadata=api=1");
}
