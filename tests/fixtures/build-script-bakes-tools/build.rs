//! Writes the tools Cargo names to the script into the crate, as the
//! `built` crate does.
fn main() {
    let rustc = std::env::var("RUSTC").unwrap();
    let rustdoc = std::env::var("RUSTDOC").unwrap();
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(
        format!("{out}/tools.rs"),
        format!("pub const RUSTC: &str = {rustc:?};\npub const RUSTDOC: &str = {rustdoc:?};\n"),
    )
    .unwrap();
    // Cargo resolves bare names through `PATH`, so the script can run them.
    let status = std::process::Command::new(&rustc)
        .arg("--version")
        .status()
        .unwrap();
    assert!(status.success());
}
