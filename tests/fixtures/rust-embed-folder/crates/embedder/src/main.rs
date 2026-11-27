//! Embeds a folder outside the package, which `rust-embed`'s proc macro
//! reads while the crate compiles.
#[derive(rust_embed::RustEmbed)]
#[folder = "../../assets"]
struct Assets;

fn main() {
    let file = Assets::get("hello.txt").expect("hello.txt is embedded");
    print!("{}", std::str::from_utf8(&file.data).unwrap());
}
