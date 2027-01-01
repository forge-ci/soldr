#![crate_type = "proc-macro"]

extern crate proc_macro;
use proc_macro::TokenStream;

// A function reference hides the name from the lint, so it is always rejected.
#[proc_macro]
pub fn referenced(_input: TokenStream) -> TokenStream {
    let read: fn(&'static str) -> Result<String, std::env::VarError> = std::env::var;
    let _ = read("CARGO_PKG_NAME");
    let _ = ["CARGO_PKG_NAME"].map(std::env::var_os);
    TokenStream::new()
}
