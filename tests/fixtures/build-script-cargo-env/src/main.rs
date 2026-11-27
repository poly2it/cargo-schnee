/// Whether `s` ends with `suffix`, evaluated at compile time so that no
/// store path the variables name reaches the binary.
const fn ends_with(s: &str, suffix: &str) -> bool {
    let (s, suffix) = (s.as_bytes(), suffix.as_bytes());
    if suffix.len() > s.len() {
        return false;
    }
    let offset = s.len() - suffix.len();
    let mut i = 0;
    while i < suffix.len() {
        if s[offset + i] != suffix[i] {
            return false;
        }
        i += 1;
    }
    true
}

const _: () = assert!(ends_with(env!("CARGO_BIN_NAME"), "build-script-cargo-env"));
const _: () = assert!(ends_with(env!("CARGO_MANIFEST_PATH"), "/Cargo.toml"));
const _: () = assert!(ends_with(env!("CARGO"), "/cargo"));
const _: () = assert!(ends_with(env!("CARGO_PRIMARY_PACKAGE"), "1"));
const _: () = assert!(ends_with(env!("SCHNEE-HYPHENATED"), "1"));

fn main() {
    println!(
        "build-script-cargo-env ok: {}, homepage {:?}",
        env!("TOOL_VERSIONS"),
        env!("CARGO_PKG_HOMEPAGE")
    );
}
