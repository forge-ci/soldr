#![crate_type = "proc-macro"]

extern crate proc_macro;
use proc_macro::TokenStream;

// `env!` and `option_env!` are read when this crate itself is compiled, and
// rustc records them, so they are not hidden reads.
#[proc_macro]
pub fn tracked(_input: TokenStream) -> TokenStream {
    let _ = env!("PATH");
    let _ = option_env!("MY_SETTING");
    let _ = std::env::consts::OS;
    TokenStream::new()
}
