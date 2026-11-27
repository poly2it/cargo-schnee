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
    for unset in ["RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER", "RUSTC_LINKER"] {
        assert!(env::var_os(unset).is_none(), "{unset} is set");
    }
    let rustdoc = version("RUSTDOC");
    let cargo = version("CARGO");
    println!("cargo:rustc-env=TOOL_VERSIONS={rustdoc}, {cargo}");
}
