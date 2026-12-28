//! Compile-fail fixture: renamed module imports and type aliases for
//! `std::process::Command` must be caught via HIR DefId resolution.

use std::process as proc_mod;
use std::process::Command as Proc;

fn main() {
    let mut cmd = Proc::new("git");
    let _ = proc_mod::Command::arg(&mut cmd, "--no-optional-locks");
    let _ = proc_mod::Command::args(&mut cmd, ["rev-parse", "HEAD"]);
}
