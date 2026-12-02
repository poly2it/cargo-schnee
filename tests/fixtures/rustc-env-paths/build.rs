//! Hands rustc paths through `cargo::rustc-env`, as a string that ends up
//! in the crate, as wgpu's doc URLs do, and as paths rustc reads, as
//! Slint's generated code is included.
fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let out = std::env::var("OUT_DIR").unwrap();
    std::fs::write(
        format!("{out}/generated.rs"),
        "pub const GENERATED: &str = \"generated\";\n",
    )
    .unwrap();
    println!("cargo::rustc-env=DOC_BASE=file://{dir}/data");
    println!("cargo::rustc-env=GREETING_FILE={dir}/data/greeting.txt");
    println!("cargo::rustc-env=GENERATED_FILE={out}/generated.rs");
}
