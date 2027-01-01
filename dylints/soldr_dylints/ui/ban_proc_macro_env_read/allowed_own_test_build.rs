// compile-flags: --test

#![crate_type = "proc-macro"]

extern crate proc_macro;
use proc_macro::TokenStream;

// Documented limit: a macro crate's own `--test` build is an ordinary
// executable, so it is not checked. Its normal build is.
#[test]
fn reads() {
    let _ = std::env::var("MY_SETTING");
    let _: Option<TokenStream> = None;
}
