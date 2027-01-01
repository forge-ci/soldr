#![crate_type = "proc-macro"]

extern crate proc_macro;
use proc_macro::TokenStream;

#[proc_macro]
pub fn whole_environment(_input: TokenStream) -> TokenStream {
    let _ = std::env::vars().count();
    let _ = std::env::vars_os().count();
    TokenStream::new()
}
