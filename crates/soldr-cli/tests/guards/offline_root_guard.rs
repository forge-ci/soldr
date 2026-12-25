//! soldr#5310: a command takes a root only as an offline holder, which a
//! starting daemon waits for. A bare `RootOwnershipGuard` in command code looks
//! like a daemon and makes the next one exit on the spot.

use std::path::Path;

use crate::common;

fn offenders(dir: &Path, found: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            offenders(&path, found);
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".rs") || name.ends_with("_tests.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("read source");
        let production = text.split("#[cfg(test)]\nmod ").next().unwrap_or(&text);
        if production.contains("RootOwnershipGuard::try_acquire") {
            found.push(path.display().to_string());
        }
    }
}

#[test]
fn command_code_takes_a_root_only_as_an_offline_holder() {
    let root = common::workspace_root();
    let mut found = Vec::new();
    for dir in [
        "crates/soldr-cli/src",
        "crates/soldr-cli-build/src",
        "crates/soldr-cli-diagnostics/src",
        "crates/soldr-cli-remote/src",
    ] {
        offenders(&root.join(dir), &mut found);
    }
    assert!(found.is_empty(), "use OfflineRootGuard in: {found:#?}");
}
