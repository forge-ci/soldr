// aux-build:env_macros.rs

#![crate_type = "proc-macro"]

extern crate proc_macro;
use proc_macro::TokenStream;

extern crate env_macros;

// A read written by another crate's macro still runs in this proc macro.
#[proc_macro]
pub fn expanded(_input: TokenStream) -> TokenStream {
    let _ = env_macros::read_setting!();
    TokenStream::new()
}
