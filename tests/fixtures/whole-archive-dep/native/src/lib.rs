unsafe extern "C" {
    fn native_answer() -> std::ffi::c_int;
}

pub fn answer() -> i32 {
    unsafe { native_answer() }
}
