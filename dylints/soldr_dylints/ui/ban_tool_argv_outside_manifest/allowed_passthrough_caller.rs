//! Compile-pass fixture: reviewed `PassthroughCommand` caller delegating a
//! pre-finalized argument slice without calling `Command::new`,
//! `ManagedCommand::{new,arg,args}`, or `.arg()`/`.args()`.

#[derive(Clone, Copy, Debug)]
enum PassthroughKind {
    UserExec,
}

struct PassthroughCommand {
    _kind: PassthroughKind,
    _program: &'static str,
}

impl PassthroughCommand {
    fn from_program(kind: PassthroughKind, program: &'static str) -> Self {
        Self {
            _kind: kind,
            _program: program,
        }
    }

    fn execute_strings(&self, forwarded: &[&str]) -> usize {
        forwarded.len()
    }
}

fn main() {
    let cmd = PassthroughCommand::from_program(PassthroughKind::UserExec, "cargo");
    let _ = cmd.execute_strings(&["--version"]);
}
