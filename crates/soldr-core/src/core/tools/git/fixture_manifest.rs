//! Test-only Git write/setup manifest (`soldr#5728`).
//!
//! All fixture Git argv assembly lives exclusively in this `ToolManifest`
//! implementation; `fixture.rs` executes every request asynchronously via
//! `crate::core::tools::execute_async`.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use super::{Config, History};
use crate::core::tools::ToolManifest;
use crate::core::{ChildEnvPolicy, CommandEnvExt as _, EnvKey, ManagedCommand};

pub(super) enum Request<'a> {
    Init,
    Configure(Config, &'a str),
    StageAll,
    StagePaths(&'a [&'a str]),
    RemovePaths(&'a [&'a str]),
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
    RemoteAdd {
        name: &'a str,
        url: &'a str,
    },
    WorktreeAddBranch {
        branch: &'a str,
        dest: &'a Path,
    },
    WorktreeAddDetached {
        dest: &'a Path,
        target: &'a str,
    },
    TagAnnotated {
        name: &'a str,
        message: &'a str,
    },
    PushBranch {
        dest: &'a Path,
        branch: &'a str,
    },
    CloneBare {
        dest: &'a Path,
    },
    SubmoduleAdd {
        source: &'a Path,
        dest: &'a str,
    },
    Head,
    Tree,
    Message,
    Clone {
        branch: &'a str,
        dest: &'a Path,
        history: History,
    },
}

pub(super) struct FixtureManifest<'a> {
    root: &'a Path,
}

impl<'a> FixtureManifest<'a> {
    pub(super) fn new(root: &'a Path) -> Self {
        Self { root }
    }
}

impl FixtureManifest<'_> {
    fn append_request(&self, cmd: &mut Command, request: Request<'_>) {
        match request {
            Request::Init => cmd.args(["init", "-q", "-b", "main"]),
            Request::Configure(Config::AutoCrlf, value) => {
                cmd.args(["config", "--local", "core.autocrlf", value])
            }
            Request::Configure(Config::EndOfLine, value) => {
                cmd.args(["config", "--local", "core.eol", value])
            }
            Request::StageAll => cmd.args(["add", "-A"]),
            Request::StagePaths(paths) => cmd.args(["add", "--"]).args(paths),
            Request::RemovePaths(paths) => cmd.args(["rm", "-q", "--"]).args(paths),
            Request::Commit(message) => cmd.args(["commit", "-qm", message]),
            Request::EmptyCommit(message) => {
                cmd.args(["commit", "-q", "--allow-empty", "-m", message])
            }
            Request::Amend(message) => cmd.args(["commit", "--amend", "-qm", message]),
            Request::Branch(name) => cmd.args(["switch", "-q", "-c", name]),
            Request::BranchFrom(name, start) => cmd.args(["switch", "-q", "-c", name, start]),
            Request::Switch(name) => cmd.args(["switch", "-q", name]),
            Request::Detach(target) => cmd.args(["switch", "-q", "--detach", target]),
            Request::RestoreFile(path) => cmd.args(["checkout", "--", path]),
            Request::UpdateRef(ref_name, target) => cmd.args(["update-ref", ref_name, target]),
            Request::Move(from, to) => cmd.args(["mv", "--", from, to]),
            Request::RemoteAdd { name, url } => cmd.args(["remote", "add", name, url]),
            Request::WorktreeAddBranch { branch, dest } => {
                cmd.args(["worktree", "add", "-q", "-b", branch]).arg(dest)
            }
            Request::WorktreeAddDetached { dest, target } => cmd
                .args(["worktree", "add", "-q", "--detach"])
                .arg(dest)
                .arg(target),
            Request::TagAnnotated { name, message } => cmd.args(["tag", "-a", name, "-m", message]),
            Request::PushBranch { dest, branch } => cmd.args(["push", "-q"]).arg(dest).arg(branch),
            Request::CloneBare { dest } => {
                cmd.args(["clone", "-q", "--bare"]).arg(self.root).arg(dest)
            }
            Request::SubmoduleAdd { source, dest } => cmd
                .args(["-c", "protocol.file.allow=always", "submodule", "add"])
                .arg(source)
                .arg(dest),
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
                cmd.arg(format!("file://{}", self.root.display())).arg(dest)
            }
        };
    }
}

impl ToolManifest for FixtureManifest<'_> {
    type Request<'a> = Request<'a>;

    fn deadline(&self) -> Duration {
        crate::platform::wait::PROBE
    }

    fn context(&self) -> &'static str {
        "Git test fixture"
    }

    fn render(&self, request: Request<'_>) -> Command {
        let mut cmd = ManagedCommand::new("git", ChildEnvPolicy::Probe).into_command();
        cmd.current_dir(self.root)
            .env_key(EnvKey::GitConfigNosystem, "1")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ]);
        self.append_request(&mut cmd, request);
        cmd
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    const IDENTITY_PREFIX: [&str; 6] = [
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "-c",
        "commit.gpgsign=false",
    ];

    fn tail_args(cmd: &Command) -> Vec<std::ffi::OsString> {
        let all: Vec<_> = cmd.get_args().map(OsStr::to_os_string).collect();
        assert_eq!(
            &all[..IDENTITY_PREFIX.len()],
            &IDENTITY_PREFIX.map(std::ffi::OsString::from),
            "expected test identity config prefix"
        );
        all[IDENTITY_PREFIX.len()..].to_vec()
    }

    #[test]
    fn fixture_manifest_renders_golden_argv_for_all_core_operations() {
        let root = Path::new("/tmp/repo with spaces");
        let manifest = FixtureManifest::new(root);

        let init = manifest.render(Request::Init);
        assert_eq!(init.get_program(), "git");
        assert_eq!(init.get_current_dir(), Some(root));
        assert!(init
            .get_envs()
            .any(|(k, v)| k == "GIT_CONFIG_NOSYSTEM" && v == Some(OsStr::new("1"))));
        assert_eq!(tail_args(&init), ["init", "-q", "-b", "main"]);

        assert_eq!(
            tail_args(&manifest.render(Request::Configure(Config::AutoCrlf, "true"))),
            ["config", "--local", "core.autocrlf", "true"]
        );
        assert_eq!(
            tail_args(&manifest.render(Request::Configure(Config::EndOfLine, "lf"))),
            ["config", "--local", "core.eol", "lf"]
        );
        assert_eq!(
            tail_args(&manifest.render(Request::StageAll)),
            ["add", "-A"]
        );
        assert_eq!(
            tail_args(
                &manifest.render(Request::StagePaths(&["-weird.txt", "dir with space/a.rs"]))
            ),
            ["add", "--", "-weird.txt", "dir with space/a.rs"]
        );
        assert_eq!(
            tail_args(&manifest.render(Request::RemovePaths(&["-old.txt"]))),
            ["rm", "-q", "--", "-old.txt"]
        );
        assert_eq!(
            tail_args(&manifest.render(Request::Commit("initial"))),
            ["commit", "-qm", "initial"]
        );
        assert_eq!(
            tail_args(&manifest.render(Request::EmptyCommit("empty"))),
            ["commit", "-q", "--allow-empty", "-m", "empty"]
        );
        assert_eq!(
            tail_args(&manifest.render(Request::Amend("amended"))),
            ["commit", "--amend", "-qm", "amended"]
        );
        assert_eq!(
            tail_args(&manifest.render(Request::Branch("feature"))),
            ["switch", "-q", "-c", "feature"]
        );
        assert_eq!(
            tail_args(&manifest.render(Request::BranchFrom("topic", "main"))),
            ["switch", "-q", "-c", "topic", "main"]
        );
        assert_eq!(
            tail_args(&manifest.render(Request::Switch("main"))),
            ["switch", "-q", "main"]
        );
        assert_eq!(
            tail_args(&manifest.render(Request::Detach("HEAD~1"))),
            ["switch", "-q", "--detach", "HEAD~1"]
        );
        assert_eq!(
            tail_args(&manifest.render(Request::RestoreFile("-dash.rs"))),
            ["checkout", "--", "-dash.rs"]
        );
        assert_eq!(
            tail_args(&manifest.render(Request::UpdateRef("refs/remotes/origin/main", "HEAD"))),
            ["update-ref", "refs/remotes/origin/main", "HEAD"]
        );
        assert_eq!(
            tail_args(&manifest.render(Request::Move("-from.txt", "to with spaces.txt"))),
            ["mv", "--", "-from.txt", "to with spaces.txt"]
        );
    }

    #[test]
    fn fixture_manifest_renders_golden_argv_for_worktrees_remotes_and_tags() {
        let root = Path::new("/tmp/repo with spaces");
        let dest = Path::new("/tmp/dest dir");
        let manifest = FixtureManifest::new(root);

        assert_eq!(
            tail_args(&manifest.render(Request::RemoteAdd {
                name: "origin",
                url: "https://example.invalid/repo.git",
            })),
            [
                "remote",
                "add",
                "origin",
                "https://example.invalid/repo.git"
            ]
        );
        assert_eq!(
            tail_args(&manifest.render(Request::WorktreeAddBranch {
                branch: "wt2",
                dest,
            })),
            ["worktree", "add", "-q", "-b", "wt2", "/tmp/dest dir"]
        );
        assert_eq!(
            tail_args(&manifest.render(Request::WorktreeAddDetached {
                dest,
                target: "HEAD",
            })),
            ["worktree", "add", "-q", "--detach", "/tmp/dest dir", "HEAD"]
        );
        assert_eq!(
            tail_args(&manifest.render(Request::TagAnnotated {
                name: "v1",
                message: "release v1",
            })),
            ["tag", "-a", "v1", "-m", "release v1"]
        );
        assert_eq!(
            tail_args(&manifest.render(Request::PushBranch {
                dest,
                branch: "main",
            })),
            ["push", "-q", "/tmp/dest dir", "main"]
        );
    }

    #[test]
    fn fixture_manifest_renders_golden_argv_for_submodules_queries_and_clones() {
        let root = Path::new("/tmp/repo with spaces");
        let dest = Path::new("/tmp/dest dir");
        let manifest = FixtureManifest::new(root);

        assert_eq!(
            tail_args(&manifest.render(Request::CloneBare { dest })),
            [
                "clone",
                "-q",
                "--bare",
                "/tmp/repo with spaces",
                "/tmp/dest dir"
            ]
        );
        assert_eq!(
            tail_args(&manifest.render(Request::SubmoduleAdd {
                source: Path::new("/tmp/sub repo"),
                dest: "crates/reld/tests/bins",
            })),
            [
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "/tmp/sub repo",
                "crates/reld/tests/bins",
            ]
        );
        assert_eq!(
            tail_args(&manifest.render(Request::Head)),
            ["rev-parse", "HEAD"]
        );
        assert_eq!(
            tail_args(&manifest.render(Request::Tree)),
            ["rev-parse", "HEAD^{tree}"]
        );
        assert_eq!(
            tail_args(&manifest.render(Request::Message)),
            ["log", "-1", "--format=%B"]
        );
        assert_eq!(
            tail_args(&manifest.render(Request::Clone {
                branch: "pr",
                dest,
                history: History::Shallow,
            })),
            [
                "clone",
                "-q",
                "--branch",
                "pr",
                "--depth",
                "1",
                "--no-single-branch",
                "file:///tmp/repo with spaces",
                "/tmp/dest dir",
            ]
        );
        assert_eq!(
            tail_args(&manifest.render(Request::Clone {
                branch: "pr",
                dest,
                history: History::Full,
            })),
            [
                "clone",
                "-q",
                "--branch",
                "pr",
                "file:///tmp/repo with spaces",
                "/tmp/dest dir",
            ]
        );
    }
}
