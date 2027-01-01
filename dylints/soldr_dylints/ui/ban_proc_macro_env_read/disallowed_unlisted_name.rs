#![crate_type = "proc-macro"]

extern crate proc_macro;
use proc_macro::TokenStream;

use std::env;

#[proc_macro]
pub fn unlisted(_input: TokenStream) -> TokenStream {
    let _ = std::env::var("MY_SETTING");
    let _ = env::var_os("MY_SETTING");
    // Close to approved names, but not on the list.
    let _ = env::var("CARGO_PKGNAME");
    let _ = env::var("CARGO_CRATE_NAME_EXTRA");
    TokenStream::new()
}
