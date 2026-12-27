//! Compile-fail fixture: lookalike module re-exporting `std::process::Command`
//! and leaking a raw `Command` builder out of a client function.

mod lookalike_manifest {
    pub use std::process::Command as ToolCmd;
}

pub fn leaked_builder() -> std::process::Command {
    let mut cmd = lookalike_manifest::ToolCmd::new("git");
    cmd.arg("status");
    cmd
}

fn main() {
    let _ = leaked_builder();
}
