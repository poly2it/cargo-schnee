include!(concat!(env!("OUT_DIR"), "/tools.rs"));

fn main() {
    println!("{RUSTC} {RUSTDOC}");
}
