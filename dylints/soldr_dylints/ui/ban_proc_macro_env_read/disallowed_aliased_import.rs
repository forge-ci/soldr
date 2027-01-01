#![crate_type = "proc-macro"]

extern crate proc_macro;
use proc_macro::TokenStream;

use std::env as environment;
use std::env::{var as read, vars_os as everything};

#[proc_macro]
pub fn aliased(_input: TokenStream) -> TokenStream {
    let _ = read("MY_SETTING");
    let _ = environment::var_os("MY_SETTING");
    let _ = everything().count();
    TokenStream::new()
}
