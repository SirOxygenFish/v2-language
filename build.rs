//! Tells the crate its own target triple: compiled blocks' cache key holds it (INTERNALS 15.6).

fn main() {
    println!("cargo:rustc-env=V2_TARGET={}", std::env::var("TARGET").expect("cargo sets TARGET"));
    println!("cargo:rerun-if-changed=build.rs");
}
