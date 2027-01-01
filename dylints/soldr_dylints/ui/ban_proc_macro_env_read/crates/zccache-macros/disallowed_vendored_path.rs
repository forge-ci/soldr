#![crate_type = "proc-macro"]

extern crate proc_macro;
use proc_macro::TokenStream;

// Vendored zccache paths skip most lints; this one must still run there.
#[proc_macro]
pub fn vendored(_input: TokenStream) -> TokenStream {
    let _ = std::env::var("MY_SETTING");
    TokenStream::new()
}
