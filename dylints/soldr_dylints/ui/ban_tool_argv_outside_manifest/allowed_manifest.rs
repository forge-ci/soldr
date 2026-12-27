use std::process::Command;

fn main() {
    let mut cmd = Command::new("git");
    cmd.arg("--no-optional-locks").args(["status", "--porcelain"]);
    let _ = cmd;
}
