//! Compile-fail fixture: `ManagedCommand::{new, arg, args}` (direct, UFCS,
//! and fn-ptr aliases) and `running_process::CommandSpec::{Argv, Shell, new}`
//! outside `manifest.rs` / `*_manifest.rs` must be caught via HIR DefId.

mod managed_command {
    pub struct ManagedCommand;

    impl ManagedCommand {
        pub(super) fn new(_program: &str) -> Self {
            Self
        }

        pub(super) fn arg(&mut self, _arg: &str) -> &mut Self {
            self
        }

        pub(super) fn args(&mut self, _args: &[&str]) -> &mut Self {
            self
        }
    }
}

mod running_process {
    pub enum CommandSpec {
        Shell(String),
        Argv(Vec<String>),
    }

    impl CommandSpec {
        #[allow(ban_tool_argv_outside_manifest)]
        pub(super) fn new(argv: Vec<String>) -> Self {
            Self::Argv(argv)
        }
    }
}

use managed_command::ManagedCommand;
use running_process::CommandSpec;

fn main() {
    let mut cmd = ManagedCommand::new("git");
    cmd.arg("-c");
    cmd.args(&["status", "--porcelain"]);
    ManagedCommand::arg(&mut cmd, "--no-optional-locks");
    ManagedCommand::args(&mut cmd, &["--short"]);

    let ctor: fn(&str) -> ManagedCommand = ManagedCommand::new;
    let mut aliased = ctor("git");
    let push_arg: for<'a> fn(&'a mut ManagedCommand, &'static str) -> &'a mut ManagedCommand =
        ManagedCommand::arg;
    let _ = push_arg(&mut aliased, "--version");
    let push_args: for<'a> fn(&'a mut ManagedCommand, &[&'static str]) -> &'a mut ManagedCommand =
        ManagedCommand::args;
    let _ = push_args(&mut aliased, &["rev-parse", "HEAD"]);

    let _spec_argv = CommandSpec::Argv(vec!["gdb".to_owned(), "-batch".to_owned()]);
    let _spec_shell = CommandSpec::Shell("echo hi".to_owned());
    let _spec_new = CommandSpec::new(vec!["git".to_owned()]);
}
