//! Guarantee at least one diagnostic line when soldr exits non-zero silently.
//!
//! Soldr cannot count bytes written by a child to inherited stdio, so this
//! module tracks only two knowable facts:
//! 1. soldr emitted a diagnostic through its own reporting path, or
//! 2. soldr handed stdio to a child process.
//!
//! On non-zero exit, [`guarded_exit`] emits an annotation only when neither
//! occurred — adding zero noise to ordinary failing builds. Note that a process
//! dying before `main` (e.g. `STATUS_DLL_INIT_FAILED`) never reaches this guard,
//! so a truly silent non-zero exit isolates pre-`main` OS init failures.

use std::sync::atomic::{AtomicBool, Ordering};

/// Set once soldr has either reported something itself or given a child
/// its stdio. Process-wide because the exit funnel is process-wide.
static SPOKE: AtomicBool = AtomicBool::new(false);

/// Record that this invocation has produced, or delegated, user-visible
/// output. Cheap enough to call on hot paths: one relaxed store.
///
/// Call it wherever soldr prints a diagnostic it considers the explanation
/// for a failure, and wherever it spawns a child that inherits stdio.
/// Over-calling costs only a missed warning; under-calling costs a spurious
/// one, so when in doubt, call it.
pub fn mark_spoke() {
    SPOKE.store(true, Ordering::Relaxed);
}

/// Has anything spoken for this invocation?
pub fn spoke() -> bool {
    SPOKE.load(Ordering::Relaxed)
}

/// Run a child through the installer watchdog after marking output delegated.
///
/// `run_installer_command` pipes and tees the child's stdout/stderr to soldr's
/// own streams, so any failure output comes from the child rather than soldr.
/// [`mark_spoke`] runs *before* spawning: over-calling costs only a missed
/// warning while under-calling produces a spurious soldr-fault annotation if
/// the child exits non-zero before or after writing.
pub fn run_child_command(
    command: &mut std::process::Command,
    context: &str,
    phase: &str,
    config: crate::core::InstallerWatchdogConfig,
) -> Result<std::process::ExitStatus, crate::core::SoldrError> {
    mark_spoke();
    crate::core::run_installer_command(command, context, phase, config)
}

/// Should an exit with `code` be annotated, given whether anything spoke?
///
/// Split out as a pure function so the policy is unit-testable without
/// terminating the test process.
pub fn needs_annotation(code: i32, spoke: bool) -> bool {
    code != 0 && !spoke
}

/// The annotation itself. States only what is actually known — see the
/// module docs on why it does not claim "no output was produced".
pub fn annotation(code: i32) -> String {
    format!(
        "soldr: exiting {code} — soldr emitted no diagnostic and ran no child process, \
         so nothing has explained this failure.\n\
         soldr: this is a fault in soldr itself, not a compile error in your project; \
         please report it with the command you ran (soldr#2024)."
    )
}

/// Run the pre-exit steps of [`guarded_exit`] without terminating the process.
///
/// Split out so unit tests can verify silent-exit annotation and synchronous
/// durability draining (even inside a Tokio runtime, soldr#5567) without
/// calling `std::process::exit`.
fn prepare_guarded_exit(code: i32) {
    if needs_annotation(code, spoke()) {
        eprintln!("{}", annotation(code));
    }
    soldr_platform::durability::flush_before_process_exit();
}

/// Exit the process, first guaranteeing that a non-zero exit is not silent.
///
/// Replaces bare `std::process::exit` at soldr's CLI exit sites. Returns
/// `!` for the same reason `std::process::exit` does — it never comes back.
pub fn guarded_exit(code: i32) -> ! {
    prepare_guarded_exit(code);
    std::process::exit(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_silent_non_zero_exit_is_annotated() {
        assert!(needs_annotation(1, false));
        assert!(needs_annotation(101, false));
        assert!(needs_annotation(-1073741502, false));
    }

    #[test]
    fn success_is_never_annotated() {
        // Nothing to explain, whether or not anything spoke.
        assert!(!needs_annotation(0, false));
        assert!(!needs_annotation(0, true));
    }

    #[test]
    fn a_failure_that_already_spoke_is_left_alone() {
        // The ordinary failing build: cargo ran and printed its own error.
        // Adding a line here would put noise on every red build, which is
        // why the guard is conditional rather than unconditional.
        assert!(!needs_annotation(1, true));
    }

    #[test]
    fn the_annotation_names_the_code_and_disclaims_a_build_error() {
        let text = annotation(1);
        assert!(text.contains("exiting 1"), "{text}");
        assert!(
            text.contains("not a compile error in your project"),
            "the message exists to stop a soldr fault reading as a broken \
             build; without that sentence it does not do its job: {text}"
        );
        assert!(text.contains("soldr#2024"), "{text}");
        // Every line must be attributable to soldr, since it lands in the
        // middle of cargo's output.
        for line in text.lines() {
            assert!(line.starts_with("soldr: "), "unprefixed line: {line:?}");
        }
    }

    #[test]
    fn mark_spoke_is_observable() {
        // The flag is process-wide and this test shares it with the rest of
        // the binary, so it may already be set; assert the transition, not
        // the initial value.
        mark_spoke();
        assert!(spoke());
    }

    #[test]
    fn a_child_that_explained_itself_is_not_blamed_on_soldr() {
        // soldr#2946. `run_installer_command` tees the child's stdout and
        // stderr to soldr's own, so a child that printed its failure has
        // explained it to the terminal *through* soldr. Before
        // `run_child_command` marked, rustup could panic with two lines of
        // its own diagnostic and soldr would still append "emitted no
        // diagnostic and ran no child process ... this is a fault in soldr
        // itself" — sending the reader to file a soldr bug for a corrupted
        // rustup component manifest.
        //
        // 101 specifically, because that is Rust's panic exit code and the
        // exact status the misreported rustup failure carried.
        assert!(!needs_annotation(101, true));
    }

    #[test]
    fn prepare_guarded_exit_flushes_synchronously_inside_tokio_runtime() {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let file = dir.path().join("published-sidecar");
        std::fs::write(&file, b"ok").unwrap();
        soldr_platform::durability::record_published(&file);

        let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            assert!(kernal_api::rt::tokio::runtime::Handle::try_current().is_ok());
            prepare_guarded_exit(0);
        });
    }
}
