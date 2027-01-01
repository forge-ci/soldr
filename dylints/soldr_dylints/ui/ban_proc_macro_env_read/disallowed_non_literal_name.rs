#![crate_type = "proc-macro"]

extern crate proc_macro;
use proc_macro::TokenStream;

const NAME: &str = "CARGO_PKG_NAME";

// The lint must see the name at the call, so a constant or a computed name is
// rejected even when its value would be approved.
#[proc_macro]
pub fn computed(input: TokenStream) -> TokenStream {
    let _ = std::env::var(NAME);
    let _ = std::env::var(input.to_string());
    let _ = std::env::var_os(format!("CARGO_PKG_{}", "NAME"));
    TokenStream::new()
}
