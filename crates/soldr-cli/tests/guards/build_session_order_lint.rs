//! Regression guard for soldr#1667: the build session must not start until
//! every fallible pre-cargo preparation step has succeeded.
//!
//! Calling `begin_build_activity_lease` before a step that returns `Err` leaves
//! an unfinished session and `build_active` flag in the daemon, suppressing
//! daemon maintenance until another session or idle timeout clears it.
//!
//! Enforces statically that every entry in [`FALLIBLE_PRE_SPAWN_STEPS`] appears
//! before `begin_build_activity_lease` (add new fallible preflight steps there,
//! or give post-start steps explicit error cleanup), and that both post-cargo
//! exit arms clear the active flag and emit a terminal record.

use std::fs;
use std::path::{Path, PathBuf};

use crate::common;

/// Marks the start of the build session: acquires the activity lease,
/// sets `build_active`, and publishes `BuildSessionStart`.
const SESSION_START: &str = "begin_build_activity_lease(paths, session_id";

/// Fallible preparation the front door performs before cargo runs.
/// Every one of these must appear *above* [`SESSION_START`].
///
/// Each entry is `(needle, what it is)`. The needles are deliberately
/// specific call fragments rather than bare function names, so an
/// unrelated mention in a comment or `use` item does not satisfy the check.
const FALLIBLE_PRE_SPAWN_STEPS: &[(&str, &str)] = &[
    (
        "pyo3_plan.materialize_compatibility(spec.paths).await?",
        "PyO3 compatibility materialization",
    ),
    // The call spans lines since soldr#3483 threaded `dylint_active`
    // through it (rustfmt one-arg-per-line), so the needle matches the
    // call opener rather than its first two arguments.
    ("target::apply_linker_override(", "linker override setup"),
    // Extracted into `run_prepare_checks.rs` in soldr#5503; the call sites
    // below stay above `SESSION_START` in `run_prepare.rs` and their bodies
    // are checked in `RUN_PREPARE_CHECK_STEPS`.
    (
        "let cache_plan = finalize_child_cache_plan(",
        "cache-plan finalization and application",
    ),
    (
        "let capture_cargo_artifacts = run_pre_spawn_checks(",
        "pre-spawn checks including no-cache ownership detachment",
    ),
];

/// Fallible steps delegated to `cargo_front_door/run_prepare_checks.rs`
/// (called from `run_prepare.rs` via `finalize_child_cache_plan` and
/// `run_pre_spawn_checks` before [`SESSION_START`]).
const RUN_PREPARE_CHECK_STEPS: &[(&str, &str)] = &[
    (
        "CargoCachePlan::finalize(cache_enabled_for_cargo",
        "cache-plan finalization",
    ),
    (
        "cache_plan.apply_to_command(command",
        "cache-plan application",
    ),
    (
        "detach_target_for_unmediated_build(",
        "pre-spawn no-cache detach call",
    ),
    (
        "no_cache_detach::prepare_target_for_unmediated_build(",
        "no-cache ownership detachment",
    ),
];

/// Read the front-door source, or `None` when it is not on disk.
///
/// The `target-run` / `Linux x64` lanes execute a **pre-built test archive**
/// on a machine with no source tree, so a source-reading lint cannot run
/// there and skips instead of failing — the same tolerance
/// `no_timed_test_guard`'s `rust_sources` has for directories it cannot read.
///
/// soldr#2008: the path is resolved at *runtime* via `workspace_root()`.
/// `CARGO_MANIFEST_DIR` is baked in at compile time and points at whichever
/// machine built the archive, which is exactly what
/// `test_archived_source_tests_use_only_runtime_workspace_resolution`
/// forbids — and this file was violating it.
///
/// The lint still enforces everywhere it can: the `Lint` lane and any
/// local `cargo test`, both of which build and run in the checkout.
fn expand_local_includes(path: &Path) -> std::io::Result<String> {
    let text = fs::read_to_string(path)?;
    let mut expanded = String::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(relative) = trimmed
            .strip_prefix("include!(\"")
            .and_then(|rest| rest.strip_suffix("\");"))
        {
            expanded.push_str(&expand_local_includes(
                &path
                    .parent()
                    .expect("source file has a parent")
                    .join(relative),
            )?);
        } else {
            expanded.push_str(line);
            expanded.push('\n');
        }
    }
    Ok(expanded)
}

fn front_door_source() -> Option<(PathBuf, String)> {
    let path = common::workspace_root()
        .join("crates")
        .join("soldr-cli")
        .join("src")
        .join("cargo_front_door")
        .join("mod.rs");
    match expand_local_includes(&path) {
        Ok(text) => Some((path, text)),
        Err(_) => {
            eprintln!(
                "build_session_order_lint: skipping — {} is not present, so this \
                 run is executing a pre-built test archive away from the source \
                 tree. The lint enforces on the Lint lane and locally.",
                path.display(),
            );
            None
        }
    }
}

/// Line number (1-based) of the first line containing `needle`.
fn line_of(text: &str, needle: &str) -> Option<usize> {
    text.lines()
        .position(|line| line.contains(needle))
        .map(|idx| idx + 1)
}

#[test]
fn build_session_starts_after_every_fallible_setup_step() {
    let Some((path, text)) = front_door_source() else {
        return;
    };

    let start_line = line_of(&text, SESSION_START).unwrap_or_else(|| {
        panic!(
            "{}: could not find the build-session start ({SESSION_START:?}).\n\
             This lint guards soldr#1667. If the call was renamed or moved, \
             update SESSION_START in {}.",
            path.display(),
            file!(),
        )
    });

    let mut violations = Vec::new();
    for (needle, description) in FALLIBLE_PRE_SPAWN_STEPS {
        match line_of(&text, needle) {
            Some(step_line) if step_line > start_line => {
                violations.push(format!(
                    "  {description} (line {step_line}) runs AFTER the build session \
                     starts (line {start_line})"
                ));
            }
            Some(_) => {}
            None => {
                violations.push(format!(
                    "  {description}: needle {needle:?} no longer appears — the lint \
                     cannot see this step any more, so update {} rather than deleting \
                     the entry",
                    file!(),
                ));
            }
        }
    }

    let checks_path = path
        .parent()
        .expect("cargo_front_door/mod.rs has a parent")
        .join("run_prepare_checks.rs");
    match fs::read_to_string(&checks_path) {
        Ok(checks_text) => {
            for (needle, description) in RUN_PREPARE_CHECK_STEPS {
                if line_of(&checks_text, needle).is_none() {
                    violations.push(format!(
                        "  {description} in {}: needle {needle:?} no longer appears — \
                         update {} rather than deleting the entry",
                        checks_path.display(),
                        file!(),
                    ));
                }
            }
        }
        Err(err) => {
            violations.push(format!("  failed to read {}: {err}", checks_path.display()));
        }
    }

    assert!(
        violations.is_empty(),
        "soldr#1667: fallible pre-cargo setup must complete before the build \
         session starts, otherwise an Err exits before the paired \
         BuildSessionEnd and leaves the daemon holding an unfinished record \
         plus an active flag that suppresses its maintenance passes.\n\
         In {}:\n{}\n\n\
         Move the step above `begin_build_activity_lease`, or — if it genuinely \
         must run later — give it explicit cleanup on the error path and \
         document that here.",
        path.display(),
        violations.join("\n"),
    );
}

#[test]
fn both_post_session_exit_paths_clear_the_active_flag() {
    // The other half of soldr#1667: once the session *has* started, the
    // cargo-run-error arm and the normal-completion tail must each clear
    // `build_active` and emit a terminal session record. `BuildActivityLease`
    // only releases its file lock on drop — it does not touch the flag or
    // notify the daemon — so these calls cannot be dropped in favour of RAII
    // without moving that work into the guard first.
    let Some((path, text)) = front_door_source() else {
        return;
    };

    let start_line = line_of(&text, SESSION_START).expect("session start present");

    let clears: Vec<usize> = text
        .lines()
        .enumerate()
        .filter(|(_, line)| line.contains("build_active::set(false)"))
        .map(|(idx, _)| idx + 1)
        .filter(|line| *line > start_line)
        .collect();
    assert!(
        clears.len() >= 2,
        "soldr#1667: expected the cargo-error arm and the completion tail to \
         each clear `build_active` after the session starts, found {} such \
         call(s) in {}. If cleanup moved into a Drop guard, rewrite this \
         assertion to check that instead of deleting it.",
        clears.len(),
        path.display(),
    );

    // Both arms end the session through one helper (soldr#4633), which sends
    // `BuildSessionEnd` and falls back to direct finalization. Count the
    // helper's call sites, and check the helper itself still sends the RPC.
    let ends: Vec<usize> = text
        .lines()
        .enumerate()
        .filter(|(_, line)| line.contains("end_build_session(paths"))
        .map(|(idx, _)| idx + 1)
        .filter(|line| *line > start_line)
        .collect();
    assert!(
        ends.len() >= 2,
        "soldr#1667: expected a terminal BuildSessionEnd on both the \
         cargo-error arm and the completion tail, found {} in {}.",
        ends.len(),
        path.display(),
    );
    let helper = text
        .split("fn end_build_session(")
        .nth(1)
        .and_then(|rest| rest.split("\n}\n").next())
        .unwrap_or_else(|| {
            panic!(
                "soldr#1667: `fn end_build_session` not found in {}.",
                path.display()
            )
        });
    assert!(
        helper.contains("client::build_session_end(")
            && helper.contains("persist_build_session_end_fallback("),
        "soldr#1667: `end_build_session` in {} must send BuildSessionEnd and \
         fall back to direct finalization.",
        path.display(),
    );
}
