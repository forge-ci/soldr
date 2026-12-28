//! soldr#5368: a unit test that needs a `PATH` of its own runs in a child
//! process. Writing the shared one fails every test that spawns meanwhile.

use crate::core::{CommandEnvExt as _, EnvKey};

/// Run the calling test again in a child whose `PATH` is `path`. True in the
/// parent, which must return at once; false in the child, which goes on.
pub(crate) fn rerun_with_search_path(path: &str) -> bool {
    if std::env::args_os().any(|arg| arg == CHILD_MARKER) {
        return false;
    }
    let thread = std::thread::current();
    let name = thread.name().expect("libtest names the test thread");
    // Hold the shared process-env/cwd lock across child spawn so the isolated
    // test binary never inherits a sibling test's temporary CwdGuard or env
    // mutation (e.g. RUSTUP_HOME / SOLDR_TEST_RUSTUP_BIN).
    let _env_lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut command = std::process::Command::new(std::env::current_exe().expect("test binary"));
    command
        .args(["--exact", name, "--nocapture", CHILD_MARKER])
        .env_key(EnvKey::Path, path);
    let output =
        crate::platform::wait::output_for(&mut command, crate::platform::wait::HELPER_JOIN)
            .expect("run the isolated test within the helper deadline");
    let stdout = String::from_utf8_lossy(&output.stdout);
    // A filter that matches nothing also succeeds, so look for the one pass.
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{name} failed in its child:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    true
}

// An exact, nonexistent libtest skip filter marks the child without changing PATH.
const CHILD_MARKER: &str = "--skip=__soldr_search_path_child__";

#[test]
fn matching_inherited_path_still_uses_a_child() {
    let path = EnvKey::Path.var().expect("test PATH");
    let child = std::env::args_os().any(|arg| arg == CHILD_MARKER);
    assert_eq!(rerun_with_search_path(&path), !child);
}
