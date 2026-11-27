fn main() {
    println!(
        "build-script-cargo-env ok: {}, homepage {:?}",
        env!("TOOL_VERSIONS"),
        env!("CARGO_PKG_HOMEPAGE")
    );
}
