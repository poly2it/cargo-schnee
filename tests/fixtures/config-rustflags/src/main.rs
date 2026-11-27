#[cfg(not(schnee_flag))]
compile_error!("rustc did not get the configured rustflags");

fn main() {
    println!("config-rustflags ok");
}
