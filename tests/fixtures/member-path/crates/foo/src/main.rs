/// Whether `s` ends with `suffix`, at compile time, so no store path
/// reaches the binary.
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

const _: () = assert!(ends_with(env!("CARGO_MANIFEST_DIR"), "crates/foo"));

fn main() {
    println!("member-path ok");
}
