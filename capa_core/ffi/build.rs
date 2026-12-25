fn main() {
    println!("cargo:rustc-cdylib-link-arg=-Wl,-soname,libcapa_ffi.so");
}
