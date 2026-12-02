const fn eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

const _: () = assert!(eq(env!("SCHNEE_PLAIN"), "plain"));
const _: () = assert!(eq(env!("CARGO_PKG_NAME"), "config-env"));

fn main() {
    print!(
        "{}",
        include_str!(concat!(env!("SCHNEE_DATA"), "/greeting.txt"))
    );
}
