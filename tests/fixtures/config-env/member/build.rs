use std::env;
use std::path::Path;

fn main() {
    assert_eq!(env::var("SCHNEE_PLAIN").as_deref(), Ok("plain"));
    assert_eq!(env::var("CARGO_PKG_NAME").as_deref(), Ok("config-env"));
    let data = env::var("SCHNEE_DATA").unwrap();
    assert!(Path::new(&data).join("greeting.txt").is_file(), "{data}");
}
