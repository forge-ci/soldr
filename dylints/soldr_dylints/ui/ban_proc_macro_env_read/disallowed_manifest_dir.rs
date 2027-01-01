#![crate_type = "proc-macro"]

extern crate proc_macro;
use proc_macro::TokenStream;

// Visible to compiles but absent from the cache key on untracked reads.
#[proc_macro]
pub fn manifest_dir(_input: TokenStream) -> TokenStream {
    let _ = std::env::var("CARGO_MANIFEST_DIR");
    let _ = std::env::var_os("CARGO_MANIFEST_DIR");
    TokenStream::new()
}
