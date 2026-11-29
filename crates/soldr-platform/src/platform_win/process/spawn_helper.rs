//! No spawn helper on this host: bounded runs spawn in-process (soldr#4309).

/// Nothing to do on this host.
pub fn run_if_requested() {}

/// Nothing to do on this host.
pub fn enable_current_exe() -> std::io::Result<()> {
    Ok(())
}
