fn main() {
    cxx_build::bridge("src/main.rs")
        .file("src/answer.cc")
        .std("c++17")
        .compile("cxx-bridge");
}
