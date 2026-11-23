use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn run(program: &str, args: &[String]) {
    let status = Command::new(program).args(args).status().unwrap();
    assert!(status.success(), "{program} {args:?} failed");
}

/// Links its archive whole, as `libduckdb-sys` links its extension
/// autoregistration, so a second copy of the archive in a dependent's link
/// is a duplicate definition rather than an unused member.
fn main() {
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    let out_str = out.to_string_lossy().to_string();
    fs::write(out.join("native.c"), "int native_answer(void) { return 42; }\n").unwrap();
    run(
        "cc",
        &[
            "-c".into(),
            "-fPIC".into(),
            format!("{out_str}/native.c"),
            "-o".into(),
            format!("{out_str}/native.o"),
        ],
    );
    run(
        "ar",
        &[
            "rcs".into(),
            format!("{out_str}/libnative.a"),
            format!("{out_str}/native.o"),
        ],
    );
    println!("cargo:rustc-link-search=native={out_str}");
    println!("cargo:rustc-link-lib=static:+whole-archive=native");
}
