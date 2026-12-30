//! Compile-pass fixture: `*_manifest.rs` owns process construction,
//! `ManagedCommand::{new,arg,args}`, and `-> std::process::Command` rendering.

use std::process::Command;

struct ManagedCommand(Command);

impl ManagedCommand {
    fn new(program: &str) -> Self {
        Self(Command::new(program))
    }

    fn arg(&mut self, arg: &str) -> &mut Self {
        self.0.arg(arg);
        self
    }

    fn args(&mut self, args: &[&str]) -> &mut Self {
        self.0.args(args);
        self
    }

    fn into_command(self) -> Command {
        self.0
    }
}

pub fn render_git_status() -> Command {
    let mut cmd = ManagedCommand::new("git");
    cmd.arg("--no-optional-locks").args(&["status", "--porcelain"]);
    cmd.into_command()
}

fn main() {
    let _ = render_git_status();
}
