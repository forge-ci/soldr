//! Test-only async Git repository setup (`soldr#5728`).
//!
//! Exposed without `#[cfg(test)]` so downstream workspace crates and
//! integration tests (`crates/*/tests/**`) share one typed async fixture
//! without splitting Cargo's unified workspace feature graph (`soldr#5471`).
//! Production imports outside `#[cfg(test)]` / `tests/` are rejected by
//! `indirect_launch_guard.rs`.

use std::path::Path;

use crate::core::tools::async_transport::AsyncCommandPolicy;
use crate::core::tools::{execute_async, ToolManifest as _};

#[path = "fixture_manifest.rs"]
mod manifest;
use manifest::{FixtureManifest, Request};

pub enum History {
    Shallow,
    Full,
}

pub enum Config {
    AutoCrlf,
    EndOfLine,
}

pub struct Fixture<'a>(pub &'a Path);

impl Fixture<'_> {
    async fn run(&self, request: Request<'_>) -> String {
        let manifest = FixtureManifest::new(self.0);
        let policy = AsyncCommandPolicy::new(manifest.deadline());
        let out = execute_async(&manifest, request, &policy)
            .await
            .expect("run Git fixture");
        assert!(
            out.status.success(),
            "Git fixture in {} failed ({}): {}",
            self.0.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    pub async fn init(&self) {
        self.run(Request::Init).await;
    }

    pub async fn configure(&self, key: Config, value: &str) {
        self.run(Request::Configure(key, value)).await;
    }

    pub async fn stage_all(&self) {
        self.run(Request::StageAll).await;
    }

    pub async fn stage_paths(&self, paths: &[&str]) {
        self.run(Request::StagePaths(paths)).await;
    }

    pub async fn remove_paths(&self, paths: &[&str]) {
        self.run(Request::RemovePaths(paths)).await;
    }

    pub async fn commit_staged(&self, message: &str) {
        self.run(Request::Commit(message)).await;
    }

    pub async fn commit(&self, message: &str) {
        self.run(Request::StageAll).await;
        self.run(Request::Commit(message)).await;
    }

    pub async fn commit_paths(&self, paths: &[&str], message: &str) {
        self.run(Request::StagePaths(paths)).await;
        self.run(Request::Commit(message)).await;
    }

    pub async fn empty_commit(&self, message: &str) {
        self.run(Request::EmptyCommit(message)).await;
    }

    pub async fn amend(&self, message: &str) {
        self.run(Request::Amend(message)).await;
    }

    pub async fn branch(&self, name: &str) {
        self.run(Request::Branch(name)).await;
    }

    pub async fn branch_from(&self, name: &str, start_point: &str) {
        self.run(Request::BranchFrom(name, start_point)).await;
    }

    pub async fn switch(&self, name: &str) {
        self.run(Request::Switch(name)).await;
    }

    pub async fn detach(&self, target: &str) {
        self.run(Request::Detach(target)).await;
    }

    pub async fn restore_file(&self, path: &str) {
        self.run(Request::RestoreFile(path)).await;
    }

    pub async fn update_ref(&self, ref_name: &str, target: &str) {
        self.run(Request::UpdateRef(ref_name, target)).await;
    }

    pub async fn move_file(&self, from: &str, to: &str) {
        self.run(Request::Move(from, to)).await;
    }

    pub async fn remote_add(&self, name: &str, url: &str) {
        self.run(Request::RemoteAdd { name, url }).await;
    }

    pub async fn worktree_add_branch(&self, branch: &str, dest: &Path) {
        self.run(Request::WorktreeAddBranch { branch, dest }).await;
    }

    pub async fn worktree_add_detached(&self, dest: &Path, target: &str) {
        self.run(Request::WorktreeAddDetached { dest, target })
            .await;
    }

    pub async fn tag_annotated(&self, name: &str, message: &str) {
        self.run(Request::TagAnnotated { name, message }).await;
    }

    pub async fn push_branch(&self, dest: &Path, branch: &str) {
        self.run(Request::PushBranch { dest, branch }).await;
    }

    pub async fn clone_bare(&self, dest: &Path) {
        self.run(Request::CloneBare { dest }).await;
    }

    pub async fn submodule_add(&self, source: &Path, dest: &str) {
        self.run(Request::SubmoduleAdd { source, dest }).await;
    }

    pub async fn head(&self) -> String {
        self.run(Request::Head).await
    }

    pub async fn tree(&self) -> String {
        self.run(Request::Tree).await
    }

    pub async fn message(&self) -> String {
        self.run(Request::Message).await
    }

    pub async fn clone_branch(&self, branch: &str, dest: &Path, history: History) {
        self.run(Request::Clone {
            branch,
            dest,
            history,
        })
        .await;
    }
}
