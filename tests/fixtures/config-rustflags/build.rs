fn main() {
    println!("cargo::rustc-check-cfg=cfg(schnee_flag)");
    assert!(std::env::var_os("CARGO_CFG_SCHNEE_FLAG").is_some());
    assert_eq!(
        std::env::var("CARGO_ENCODED_RUSTFLAGS").unwrap(),
        "--cfg\x1fschnee_flag"
    );
}
