/// The directory the build script named, as a doc attribute and a string.
#[doc = concat!("See ", env!("DOC_BASE"), "/image.webp")]
pub const DOC_BASE: &str = env!("DOC_BASE");

const GREETING: &str = include_str!(env!("GREETING_FILE"));

include!(env!("GENERATED_FILE"));

fn main() {
    println!(
        "{} {} {GENERATED}",
        DOC_BASE.ends_with("/data"),
        GREETING.trim()
    );
}
