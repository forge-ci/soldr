//! Compile-fail fixture: helper indirection wrapping `.arg(...)` / `.args(...)`
//! on `&mut std::process::Command` inside a client module must be caught.

use std::process::Command;

fn push_arg<'a>(cmd: &'a mut Command, a: &str) -> &'a mut Command {
    cmd.arg(a)
}

fn push_args<'a>(cmd: &'a mut Command, extra: &[&str]) -> &'a mut Command {
    cmd.args(extra)
}

fn main() {
    let _ = (push_arg, push_args);
}
