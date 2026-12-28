//! Compile-fail fixture: function item / function pointer aliases to
//! `std::process::Command::{new, arg, args}` must still be caught via HIR DefId.

use std::process::Command;

fn main() {
    let ctor = Command::new::<&str>;
    let mut cmd = ctor("git");
    let add_arg: for<'a> fn(&'a mut Command, &'static str) -> &'a mut Command = Command::arg;
    let _ = add_arg(&mut cmd, "--no-optional-locks");
    let add_args: for<'a> fn(&'a mut Command, [&'static str; 2]) -> &'a mut Command = Command::args;
    let _ = add_args(&mut cmd, ["status", "--porcelain"]);
}
