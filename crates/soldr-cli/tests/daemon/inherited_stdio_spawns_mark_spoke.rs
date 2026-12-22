//! Source guard ensuring exit-bearing paths that spawn children with inherited
//! stdio call `exit_guard::mark_spoke()` near the spawn (soldr#2718,
//! soldr#2726).
//!
//! Without `mark_spoke()`, a child's non-zero exit triggers `exit_guard`'s
//! "soldr emitted no diagnostic and ran no child process" fault banner even
//! though the child already printed its error to inherited stdio. Enforced as
//! a curated allowlist of proven call sites (rather than a blanket spawn grep)
//! because paths that capture output or do not drive process exit do not need
//! it, and `mark_spoke()` is a process-global one-way latch.

use crate::common;

/// `(file, spawn token, what it spawns)` — every path proven to need the mark.
///
/// The spawn token is load-bearing. Checking only "does this file mention
/// `mark_spoke`" is too weak for `lint_cmd.rs`, which already marked on the
/// `lint ci` path while the `lint deps` spawn beside it did not: the exact
/// soldr#2726 bug passes such a guard. The mark has to be *near the spawn*,
/// not merely somewhere in the file.
const MUST_MARK: &[(&str, &str, &str)] = &[
    (
        "crates/soldr-cli/src/docker_cross.rs",
        "let status = kernal_api::rt::tokio::process::Command::new(",
        "`docker run` for the Windows -> Linux delegation (soldr#2718)",
    ),
    (
        "crates/soldr-cli/src/lint_cmd.rs",
        "let child = command.spawn()",
        "the parallel `lint deps` children (soldr#2726)",
    ),
];

/// How many non-comment lines before the spawn the mark may sit.
///
/// Small on purpose: the point is that a reader of the spawn sees the mark.
const MARK_WINDOW_LINES: usize = 6;

#[test]
fn every_inherited_stdio_spawn_marks_the_invocation_as_having_spoken() {
    for (relative, spawn_token, what) in MUST_MARK {
        // Runtime resolution, not `CARGO_MANIFEST_DIR` -- the nextest-archive
        // replay remaps the workspace onto a different host.
        let path = common::workspace_root().join(relative);
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));

        // The rationale comments name `mark_spoke` too, so only non-comment
        // lines count as the call.
        let code: Vec<&str> = source
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect();

        let spawn_line = code
            .iter()
            .position(|line| line.contains(spawn_token))
            .unwrap_or_else(|| {
                panic!(
                    "{relative} no longer contains the spawn this guard watches \
                     ({spawn_token}). If it moved or was rewritten, update this \
                     entry -- do not delete it: the mark is still required \
                     wherever {what} is spawned."
                )
            });

        let window = &code[spawn_line.saturating_sub(MARK_WINDOW_LINES)..spawn_line];
        assert!(
            window
                .iter()
                .any(|line| line.contains("exit_guard::mark_spoke()")),
            "{relative} spawns {what} with inherited stdio, so \
             `exit_guard::mark_spoke()` must appear within {MARK_WINDOW_LINES} \
             lines before the spawn. Without it, an ordinary failure on that \
             path is annotated \"soldr emitted no diagnostic and ran no child \
             process ... this is a fault in soldr itself\", telling the user to \
             file a bug for their own build. A mark elsewhere in the file does \
             not count -- that is exactly how soldr#2726 hid, with `lint ci` \
             marked and `lint deps` not."
        );
    }
}
