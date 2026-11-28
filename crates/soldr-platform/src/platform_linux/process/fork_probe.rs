//! Linux copy-on-write fork probe: a 4 KiB-page anonymous ballast plus
//! `getrusage` minor-fault accounting.

/// A private anonymous ballast in small pages. Transparent huge pages would
/// turn one fault per page into one per 2 MiB and hide the per-page cost.
pub struct ForkProbe {
    ptr: *mut u8,
    len: usize,
    page: usize,
}

// SAFETY: the mapping is exclusively owned by this value.
unsafe impl Send for ForkProbe {}

impl ForkProbe {
    /// Map `len` bytes of small-page ballast.
    pub fn new(len: usize) -> Option<Self> {
        // SAFETY: sysconf has no preconditions.
        let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
        // SAFETY: a fresh private anonymous mapping, checked for failure.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return None;
        }
        // SAFETY: advises the mapping just created.
        unsafe { libc::madvise(ptr, len, libc::MADV_NOHUGEPAGE) };
        let mut probe = Self {
            ptr: ptr.cast(),
            len,
            page,
        };
        probe.touch(1);
        Some(probe)
    }

    /// Number of pages in the ballast.
    pub fn pages(&self) -> u64 {
        (self.len / self.page) as u64
    }

    /// Write every page so it is resident and exclusively owned.
    pub fn arm(&mut self) {
        self.touch(2);
    }

    /// Write every page again and return the minor faults that took. After a
    /// fork this is about [`Self::pages`]; after a fork-free spawn about 0.
    pub fn rewrite_faults(&mut self) -> u64 {
        let before = minor_faults();
        self.touch(3);
        minor_faults().saturating_sub(before)
    }

    fn touch(&mut self, value: u8) {
        for offset in (0..self.len).step_by(self.page) {
            // SAFETY: `offset < len` inside a live writable mapping.
            unsafe { self.ptr.add(offset).write_volatile(value) };
        }
    }
}

impl Drop for ForkProbe {
    fn drop(&mut self) {
        // SAFETY: unmaps exactly the mapping created in `new`.
        unsafe { libc::munmap(self.ptr.cast(), self.len) };
    }
}

fn minor_faults() -> u64 {
    // SAFETY: getrusage only writes the provided struct.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    u64::try_from(usage.ru_minflt).unwrap_or(0)
}

/// Open descriptors of this process.
pub fn open_fd_count() -> Option<usize> {
    std::fs::read_dir("/proc/self/fd")
        .ok()
        .map(|dir| dir.count())
}
