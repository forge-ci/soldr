//! No copy-on-write fork probe on this host.

/// Unavailable on this host; [`ForkProbe::new`] returns `None`.
pub struct ForkProbe(());

impl ForkProbe {
    /// Always `None` on this host.
    pub fn new(_len: usize) -> Option<Self> {
        None
    }

    /// Number of pages in the ballast.
    pub fn pages(&self) -> u64 {
        0
    }

    /// No-op on this host.
    pub fn arm(&mut self) {}

    /// Always 0 on this host.
    pub fn rewrite_faults(&mut self) -> u64 {
        0
    }
}

/// Unavailable on this host.
pub fn open_fd_count() -> Option<usize> {
    None
}
