//! Writes the environment this test is compiled and run with to the file
//! `ENV_PARITY_OUT` names, for `env-parity` to compare.
const RUSTC_ENV: &str = dump::dump!();

#[test]
fn dump_runtime_env() {
    let mut vars: Vec<String> = std::env::vars().map(|(k, v)| format!("{k}={v}")).collect();
    vars.sort();
    let text = format!(
        "### app-test-rustc\n{RUSTC_ENV}\n### app-test-runtime\n{}\n",
        vars.join("\n")
    );
    let out = std::env::var("ENV_PARITY_OUT").expect("ENV_PARITY_OUT");
    std::fs::write(out, text).unwrap();
}
