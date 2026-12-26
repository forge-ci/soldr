//! soldr#5364: `cargo_front_door` unit tests must not replace the process PATH.
//!
//! They share one process with tests that spawn `git`, `chmod` and shell shims,
//! so a swapped PATH fails those with `NotFound`. A lock does not help: the
//! readers never take it. Code under test takes the search path as an argument.

use std::fs;
use std::path::Path;

use crate::common;

const PATH_WRITES: &[&str] = &[
    "EnvKey::Path.set_var",
    "EnvKey::Path.remove_var",
    "EnvVarGuard::set(crate::core::EnvKey::Path,",
    "EnvVarGuard::remove(crate::core::EnvKey::Path)",
];

fn collect_offenders(dir: &Path, out: &mut Vec<String>) {
    let entries = fs::read_dir(dir).expect("read cargo_front_door sources");
    for entry in entries {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            collect_offenders(&path, out);
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        for (index, line) in text.lines().enumerate() {
            if PATH_WRITES.iter().any(|write| line.contains(write)) {
                out.push(format!("  {}:{}", path.display(), index + 1));
            }
        }
    }
}

#[test]
fn cargo_front_door_never_replaces_the_process_path() {
    let dir = common::workspace_root().join("crates/soldr-cli/src/cargo_front_door");
    if !dir.is_dir() {
        // The pre-built test-archive lanes run away from the checkout.
        eprintln!("front_door_path_guard: skipping — {} absent", dir.display());
        return;
    }
    let mut offenders = Vec::new();
    collect_offenders(&dir, &mut offenders);
    offenders.sort();
    assert!(
        offenders.is_empty(),
        "soldr#5364: pass the search path to the code under test instead of \
         writing the process PATH:\n{}",
        offenders.join("\n")
    );
}
