//! Linux `posix_fadvise(POSIX_FADV_DONTNEED)` implementation (soldr#4704).

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;

pub(crate) fn drop_page_cache_range(file: &File, offset: u64, len: u64) -> io::Result<()> {
    let off = libc::off_t::try_from(offset).unwrap_or(libc::off_t::MAX);
    let length = libc::off_t::try_from(len).unwrap_or(0);
    // SAFETY: `file.as_raw_fd()` is a live open file descriptor owned by `file`,
    // and `posix_fadvise` only advises kernel page-cache eviction with no
    // pointer dereferences.
    let rc =
        unsafe { libc::posix_fadvise(file.as_raw_fd(), off, length, libc::POSIX_FADV_DONTNEED) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(rc))
    }
}
