#[cxx::bridge]
mod ffi {
    unsafe extern "C++" {
        include!("cxx-bridge/src/answer.h");
        fn answer() -> i32;
    }
}

fn main() {
    println!("{}", ffi::answer());
}
