use std::process::Command as ProcCmd;

fn main() {
    let mut cmd = ProcCmd::new("git");
    cmd.arg("-c");
    cmd.args(["status", "--porcelain"]);
    ProcCmd::arg(&mut cmd, "--no-optional-locks");
}
