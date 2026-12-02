//! A library, a binary and an integration test that all share the name
//! `dup`, so each test binary Cargo builds is named after it.
pub mod marker;

#[test]
fn lib_tests_run() {
    marker::mark("lib");
}
