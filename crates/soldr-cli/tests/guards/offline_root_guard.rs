//! soldr#5310: a command takes a root only as an offline holder, which a
//! starting daemon waits for. A bare `RootOwnershipGuard` in command code looks
//! like a daemon and makes the next one exit on the spot.

use std::path::Path;

use crate::common;

/// Taking the root directly, or renaming the guard so a later take is hidden.
fn takes_a_bare_root(source: &str) -> bool {
    source.contains("RootOwnershipGuard::try_acquire") || source.contains("RootOwnershipGuard as ")
}

#[test]
fn the_guard_sees_aliases() {
    assert!(takes_a_bare_root(
        "use soldr_daemon::daemon::lifecycle::RootOwnershipGuard as Owner;"
    ));
    assert!(takes_a_bare_root("RootOwnershipGuard::try_acquire(paths)"));
    assert!(!takes_a_bare_root("OfflineRootGuard::try_acquire(paths)"));

    let after_early_cfg_test = crate::cfg_test_strip::strip_cfg_test_items(
        "#[cfg(test)]\nmod tests;\nfn prod() { RootOwnershipGuard::try_acquire(paths); }\n",
    );
    assert!(takes_a_bare_root(&after_early_cfg_test));

    let only_in_tests = crate::cfg_test_strip::strip_cfg_test_items(
        "#[cfg(test)]\nfn helper() { RootOwnershipGuard::try_acquire(paths); }\n\
         #[cfg(test)]\nmod tests { fn t() { RootOwnershipGuard::try_acquire(paths); } }\n",
    );
    assert!(!takes_a_bare_root(&only_in_tests));
}

fn offenders(dir: &Path, found: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        // The module that defines both guards.
        if path.ends_with("daemon/lifecycle") {
            continue;
        }
        if path.is_dir() {
            offenders(&path, found);
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".rs") || name.ends_with("_tests.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("read source");
        let production = crate::cfg_test_strip::strip_cfg_test_items(&text);
        if takes_a_bare_root(&production) {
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
        "crates/soldr-daemon/src",
    ] {
        offenders(&root.join(dir), &mut found);
    }
    assert!(found.is_empty(), "use OfflineRootGuard in: {found:#?}");
}
