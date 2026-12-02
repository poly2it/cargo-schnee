use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let greeting = std::fs::read_to_string(manifest_dir.join("../../proto/greeting.txt")).unwrap();
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("greeting.rs");
    std::fs::write(
        out,
        format!("pub const GREETING: &str = {:?};\n", greeting.trim()),
    )
    .unwrap();
}
