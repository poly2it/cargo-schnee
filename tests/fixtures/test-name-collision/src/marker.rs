/// Leave a marker named `name` where the runner collects them, so the check
/// sees which test binaries ran.
pub fn mark(name: &str) {
    let dir = std::env::var("TEST_MARKER_DIR").expect("TEST_MARKER_DIR");
    std::fs::write(std::path::Path::new(&dir).join(name), "").unwrap();
}
