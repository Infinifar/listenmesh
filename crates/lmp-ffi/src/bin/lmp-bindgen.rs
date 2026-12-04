//! Generate foreign-language source bindings from the built ListenMesh library.
#![forbid(unsafe_code)]

fn main() {
    uniffi::uniffi_bindgen_main();
}
