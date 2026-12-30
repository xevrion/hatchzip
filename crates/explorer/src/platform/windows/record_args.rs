// Stand-in for hatchzip-gui.exe in the DLL test. Publish only complete records.
fn main() {
    let exe = std::env::current_exe()
        .unwrap()
        .with_file_name(std::process::id().to_string());
    let args = std::env::args().skip(1).collect::<Vec<_>>().join("\n");
    std::fs::write(exe.with_extension("tmp"), args).unwrap();
    std::fs::rename(exe.with_extension("tmp"), exe.with_extension("txt")).unwrap();
}
