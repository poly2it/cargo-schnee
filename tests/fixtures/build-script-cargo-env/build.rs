use std::env;
use std::process::Command;

/// Run `tool --version`, which fails when the sandbox lacks its closure.
fn version(var: &str) -> String {
    let tool = env::var(var).unwrap_or_else(|e| panic!("{var}: {e}"));
    let out = Command::new(&tool)
        .arg("--version")
        .output()
        .unwrap_or_else(|e| panic!("{var}={tool}: {e}"));
    assert!(out.status.success(), "{var}={tool} --version failed");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn main() {
    let rustflags = env::var("CARGO_ENCODED_RUSTFLAGS").expect("CARGO_ENCODED_RUSTFLAGS");
    assert_eq!(rustflags, "");
    // The manifest sets none of these fields, and Cargo still sets each one.
    for empty in [
        "CARGO_PKG_DESCRIPTION",
        "CARGO_PKG_HOMEPAGE",
        "CARGO_PKG_REPOSITORY",
        "CARGO_PKG_LICENSE",
        "CARGO_PKG_LICENSE_FILE",
        "CARGO_PKG_RUST_VERSION",
        "CARGO_PKG_README",
    ] {
        assert_eq!(env::var(empty).as_deref(), Ok(""), "{empty}");
    }
    assert_eq!(
        env::var("CARGO_CFG_FEATURE").as_deref(),
        Ok("default,two-words")
    );
    // Cargo names the crate only to rustc, not to the script it runs.
    for unset in [
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "RUSTC_LINKER",
        "CARGO_CRATE_NAME",
    ] {
        assert!(env::var_os(unset).is_none(), "{unset} is set");
    }
    let rustdoc = version("RUSTDOC");
    let cargo = version("CARGO");
    println!("cargo:rustc-env=TOOL_VERSIONS={rustdoc}, {cargo}");
    // Cargo passes a name Bash could not export on to rustc as well.
    println!("cargo:rustc-env=SCHNEE-HYPHENATED=1");
}
