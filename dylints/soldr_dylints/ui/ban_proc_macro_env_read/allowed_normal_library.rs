#![crate_type = "lib"]

// Not a proc-macro crate: every form is fine here. This is also the lint's
// known gap, as a helper library called by a macro looks exactly like this.
use std::env::var as read;

pub fn reads(name: &str) {
    let _ = std::env::var("MY_SETTING");
    let _ = std::env::var_os("CARGO_MANIFEST_DIR");
    let _ = read(name);
    let _ = std::env::vars().count();
    let _ = std::env::vars_os().count();
    let _ = ["A"].map(std::env::var_os);
}
