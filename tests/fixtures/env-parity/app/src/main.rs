//! Prints the environment of every build script and rustc process of the
//! workspace, one `### <unit>` section each, for `env-parity` to compare.
const BIN_ENV: &str = dump::dump!();

fn main() {
    for (name, body) in [
        ("sys-build-script", sys::BS_ENV),
        ("sys-lib-rustc", sys::LIB_ENV),
        ("app-build-script", app::BS_ENV),
        ("app-lib-rustc", app::LIB_ENV),
        ("app-bin-rustc", BIN_ENV),
        ("bare-lib-rustc", bare::LIB_ENV),
    ] {
        println!("### {name}\n{body}");
    }
}
