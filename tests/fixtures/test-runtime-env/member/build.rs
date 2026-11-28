fn main() {
    println!("cargo::rustc-env=SCHNEE_FROM_BUILD_SCRIPT=1");
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo::rustc-env=SCHNEE_DATA_DIR={dir}/data");
}
