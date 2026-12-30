//! Compile-fail fixture: test fixture helper modules outside `*_manifest.rs`
//! (e.g. `tools/git/fixture.rs`) must route argv construction through
//! `fixture_manifest.rs` rather than calling `Command::new` / `.arg()` / `.args()`.

use std::process::Command;

struct GitFixture;

impl GitFixture {
    fn init(&self) {
        let mut cmd = Command::new("git");
        cmd.arg("init").args(["--initial-branch", "main"]);
    }
}

fn main() {
    GitFixture.init();
}
