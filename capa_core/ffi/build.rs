// Linked by name, so a consumer's DT_NEEDED is the name and not the build path.
fn main() {
    println!("cargo:rustc-cdylib-link-arg=-Wl,-soname,libcapa_ffi.so");
}
