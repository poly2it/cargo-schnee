pub const BS_ENV: &str = include_str!(concat!(env!("OUT_DIR"), "/env.txt"));
pub const LIB_ENV: &str = dump::dump!();
