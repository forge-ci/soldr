//! soldr#5368: a unit test that needs a `PATH` of its own runs in a child
//! process. Writing the shared one fails every test that spawns meanwhile.

use crate::core::{CommandEnvExt as _, EnvKey};

/// Run the calling test again in a child whose `PATH` is `path`. True in the
/// parent, which must return at once; false in the child, which goes on.
pub(crate) fn rerun_with_search_path(path: &str) -> bool {
    if EnvKey::Path.get_os().unwrap_or_default() == path {
        return false;
    }
    let thread = std::thread::current();
    let name = thread.name().expect("libtest names the test thread");
    let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args(["--exact", name, "--nocapture"])
        .env_key(EnvKey::Path, path)
        .output()
        .expect("spawn the test binary");
    let stdout = String::from_utf8_lossy(&output.stdout);
    // A filter that matches nothing also succeeds, so look for the one pass.
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{name} failed in its child:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    true
}
