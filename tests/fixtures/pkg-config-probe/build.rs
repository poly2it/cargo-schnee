//! Asks pkg-config for each module `PROBE_MODULES` names, as a `-sys`
//! crate's build script does.
fn main() {
    let modules = std::env::var("PROBE_MODULES").expect("PROBE_MODULES");
    for module in modules.split_whitespace() {
        let out = std::process::Command::new("pkg-config")
            .args(["--cflags", "--libs", module])
            .output()
            .expect("pkg-config runs");
        assert!(
            out.status.success(),
            "pkg-config {module}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
