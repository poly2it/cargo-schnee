//! Cargo names the configured linker to a build script as `RUSTC_LINKER`.
fn main() {
    let linker = std::env::var("RUSTC_LINKER").expect("RUSTC_LINKER is set");
    assert!(linker.ends_with("clang"), "RUSTC_LINKER is {linker}");
}
