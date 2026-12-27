//! Test-only repository setup. Never linked into production binaries.
use std::path::Path;

#[path = "fixture_manifest.rs"]
mod manifest;
use manifest::Request;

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
    fn run(&self, request: Request<'_>) -> String {
        let mut command = manifest::render(self.0, request);
        let out = crate::platform::wait::output_for(&mut command, crate::platform::wait::PROBE)
            .expect("run Git fixture");
        assert!(
            out.status.success(),
            "Git fixture {command:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    pub fn init(&self) {
        self.run(Request::Init);
    }
    pub fn configure(&self, key: Config, value: &str) {
        self.run(Request::Configure(key, value));
    }
    pub fn commit(&self, message: &str) {
        self.run(Request::StageAll);
        self.run(Request::Commit(message));
    }
    pub fn empty_commit(&self, message: &str) {
        self.run(Request::EmptyCommit(message));
    }
    pub fn amend(&self, message: &str) {
        self.run(Request::Amend(message));
    }
    pub fn branch(&self, name: &str) {
        self.run(Request::Branch(name));
    }
    pub fn branch_from(&self, name: &str, start_point: &str) {
        self.run(Request::BranchFrom(name, start_point));
    }
    pub fn switch(&self, name: &str) {
        self.run(Request::Switch(name));
    }
    pub fn detach(&self, target: &str) {
        self.run(Request::Detach(target));
    }
    pub fn restore_file(&self, path: &str) {
        self.run(Request::RestoreFile(path));
    }
    pub fn update_ref(&self, ref_name: &str, target: &str) {
        self.run(Request::UpdateRef(ref_name, target));
    }
    pub fn move_file(&self, from: &str, to: &str) {
        self.run(Request::Move(from, to));
    }
    pub fn head(&self) -> String {
        self.run(Request::Head)
    }
    pub fn tree(&self) -> String {
        self.run(Request::Tree)
    }
    pub fn message(&self) -> String {
        self.run(Request::Message)
    }
    pub fn clone_branch(&self, branch: &str, dest: &Path, history: History) {
        self.run(Request::Clone {
            branch,
            dest,
            history,
        });
    }
}
