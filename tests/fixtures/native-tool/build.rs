//! Runs a tool the package lists only in `nativeBuildInputs`, found on
//! `PATH` as Cargo's build scripts find it.
fn main() {
    let status = std::process::Command::new("hello")
        .arg("--version")
        .status()
        .expect("hello is on PATH");
    assert!(status.success());
}
