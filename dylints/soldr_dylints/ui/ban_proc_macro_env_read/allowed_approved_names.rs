#![crate_type = "proc-macro"]

extern crate proc_macro;
use proc_macro::TokenStream;

use std::env;
use std::env::var as read;

#[proc_macro]
pub fn approved(_input: TokenStream) -> TokenStream {
    let _ = std::env::var("CARGO_PKG_NAME");
    let _ = env::var_os("CARGO_PKG_VERSION");
    let _ = env::var("CARGO_CRATE_NAME");
    let _ = env::var("CARGO_BIN_NAME");
    let _ = env::var_os("CARGO_PRIMARY_PACKAGE");
    let _ = read("CARGO_PKG_RUST_VERSION");
    TokenStream::new()
}
