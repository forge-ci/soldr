//! Linux: route bounded runs through kernal-api's spawn helper (soldr#4309).

/// Become the spawn helper if this process was launched as one. Call first
/// in `main`, before any thread starts. Never returns in the helper.
pub fn run_if_requested() {
    kernal_api::spawn_helper::run_if_requested();
}

/// Start the helper from this executable. Failure keeps bounded runs on the
/// in-process spawn.
pub fn enable_current_exe() -> std::io::Result<()> {
    kernal_api::spawn_helper::enable_current_exe()
}

#[cfg(test)]
#[path = "spawn_helper_tests.rs"]
mod tests;
