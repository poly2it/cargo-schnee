fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    assert!(dir.ends_with("crates/foo"), "CARGO_MANIFEST_DIR is {dir}");
}
