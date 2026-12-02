//! Cargo runs a test in its package's directory with the variables of
//! `cargo test`, and `CARGO_TARGET_TMPDIR` names a writable directory.
use std::env;
use std::path::Path;

fn var(name: &str) -> String {
    env::var(name).unwrap_or_else(|e| panic!("{name}: {e}"))
}

#[test]
fn runs_with_cargo_runtime_environment() {
    let cwd = env::current_dir().unwrap();
    assert!(cwd.ends_with("member"), "{}", cwd.display());
    assert!(Path::new("Cargo.toml").is_file());
    std::fs::write("written-by-test", "x").expect("the package directory is writable");

    let manifest_dir = var("CARGO_MANIFEST_DIR");
    assert!(Path::new(&manifest_dir).join("data/fixture.txt").is_file());
    assert!(Path::new(&var("CARGO_MANIFEST_PATH")).is_file());
    assert_eq!(var("CARGO_PKG_NAME"), "member");
    assert!(Path::new(&var("OUT_DIR")).is_dir());
    assert!(Path::new(&var("CARGO_BIN_EXE_member")).is_file());
    assert_eq!(var("SCHNEE_FROM_BUILD_SCRIPT"), "1");
    // A path the build script hands over resolves while the test runs.
    assert!(
        Path::new(&var("SCHNEE_DATA_DIR"))
            .join("fixture.txt")
            .is_file()
    );
    assert_eq!(var("SCHNEE_CONFIG_ENV"), "from-config");

    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
    std::fs::write(tmp.join("probe"), "x").expect("CARGO_TARGET_TMPDIR is writable");
}
