//! Test-only write operations. Neither the serializer nor credentials are shipped.
use super::{Config, History};
use crate::core::{ChildEnvPolicy, ManagedCommand};
use std::path::Path;

pub(super) enum Request<'a> {
    Init,
    Configure(Config, &'a str),
    StageAll,
    Commit(&'a str),
    EmptyCommit(&'a str),
    Amend(&'a str),
    Branch(&'a str),
    BranchFrom(&'a str, &'a str),
    Switch(&'a str),
    Detach(&'a str),
    RestoreFile(&'a str),
    UpdateRef(&'a str, &'a str),
    Move(&'a str, &'a str),
    Head,
    Tree,
    Message,
    Clone {
        branch: &'a str,
        dest: &'a Path,
        history: History,
    },
}

pub(super) fn render(root: &Path, request: Request<'_>) -> std::process::Command {
    let mut cmd = ManagedCommand::new("git", ChildEnvPolicy::Probe).into_command();
    cmd.current_dir(root).args([
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "-c",
        "commit.gpgsign=false",
    ]);
    match request {
        Request::Init => cmd.args(["init", "-q", "-b", "main"]),
        Request::Configure(key, value) => {
            let name = match key {
                Config::AutoCrlf => "core.autocrlf",
                Config::EndOfLine => "core.eol",
            };
            cmd.args(["config", "--local", name, value])
        }
        Request::StageAll => cmd.args(["add", "."]),
        Request::Commit(message) => cmd.args(["commit", "-qm", message]),
        Request::EmptyCommit(message) => cmd.args(["commit", "-q", "--allow-empty", "-m", message]),
        Request::Amend(message) => cmd.args(["commit", "--amend", "-qm", message]),
        Request::Branch(name) => cmd.args(["switch", "-q", "-c", name]),
        Request::BranchFrom(name, start_point) => {
            cmd.args(["switch", "-q", "-c", name, start_point])
        }
        Request::Switch(name) => cmd.args(["switch", "-q", name]),
        Request::Detach(target) => cmd.args(["switch", "-q", "--detach", target]),
        Request::RestoreFile(path) => cmd.args(["checkout", "--", path]),
        Request::UpdateRef(ref_name, target) => cmd.args(["update-ref", ref_name, target]),
        Request::Move(from, to) => cmd.args(["mv", "--", from, to]),
        Request::Head => cmd.args(["rev-parse", "HEAD"]),
        Request::Tree => cmd.args(["rev-parse", "HEAD^{tree}"]),
        Request::Message => cmd.args(["log", "-1", "--format=%B"]),
        Request::Clone {
            branch,
            dest,
            history,
        } => {
            cmd.args(["clone", "-q", "--branch", branch]);
            if matches!(history, History::Shallow) {
                cmd.args(["--depth", "1", "--no-single-branch"]);
            }
            cmd.arg(format!("file://{}", root.display())).arg(dest)
        }
    };
    cmd
}
