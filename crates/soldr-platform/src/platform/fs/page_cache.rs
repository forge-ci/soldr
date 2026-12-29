//! Page-cache eviction hints for streaming `.tar.zst` archives (soldr#4704).
//!
//! Streaming gigabytes of archive bytes through Linux page cache evicts hot
//! `target/` and compiler pages. Calling [`drop_page_cache_range`] every
//! [`ARCHIVE_FADVISE_WINDOW_BYTES`] (16 MiB) and [`drop_page_cache_file`] on
//! close issues `posix_fadvise(POSIX_FADV_DONTNEED)` on Linux and is a no-op
//! on macOS and Windows.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

/// Evict streamed archive pages after every 16 MiB window (soldr#4704).
pub const ARCHIVE_FADVISE_WINDOW_BYTES: u64 = 16 * 1024 * 1024;

/// Return `true` when `path` resides on a Linux Btrfs filesystem
/// (`BTRFS_SUPER_MAGIC = 0x9123_683E`). Always returns `false` on non-Linux
/// platforms or if the filesystem cannot be probed.
#[must_use]
pub fn is_btrfs_path(path: &Path) -> bool {
    crate::platform_imp::fs::page_cache::is_btrfs_path(path)
}

/// Best-effort Linux `FS_IOC_SETFLAGS` (`FS_NOCOW_FL = 0x0080_0000`, `chattr +C`)
/// for a newly created directory or empty (0-byte) file on Btrfs (soldr#5833).
///
/// Prevents 10–100x CoW write amplification and 4 KiB extent fragmentation for
/// SQLite WAL databases and Fjall KV journals on Btrfs volumes. No-op
/// returning `false` on ext4, tmpfs, symlinks, non-empty regular files,
/// non-Linux platforms, or any kernel/permission error.
#[must_use]
pub fn try_set_nocow_on_empty_dir_or_file(path: &Path) -> bool {
    crate::platform_imp::fs::page_cache::try_set_nocow_on_empty_dir_or_file(path)
}

/// Advise the OS kernel that the byte range `[offset, offset + len)` of `file`
/// is no longer needed in the page cache (`len == 0` means through EOF).
///
/// Linux invokes `posix_fadvise(..., POSIX_FADV_DONTNEED)`; macOS and Windows
/// return `Ok(())`.
pub fn drop_page_cache_range(file: &File, offset: u64, len: u64) -> io::Result<()> {
    crate::platform_imp::fs::page_cache::drop_page_cache_range(file, offset, len)
}

/// Advise the OS kernel to drop the entire file's range from page cache.
pub fn drop_page_cache_file(file: &File) -> io::Result<()> {
    drop_page_cache_range(file, 0, 0)
}

/// Wraps a [`File`] for streaming archive I/O, calling
/// [`drop_page_cache_range`] every [`ARCHIVE_FADVISE_WINDOW_BYTES`] and
/// [`drop_page_cache_file`] on drop so archival reads/writes do not pollute
/// the host page cache.
pub struct PageCacheFile {
    file: File,
    window_bytes: u64,
    cursor: u64,
    last_evicted: u64,
}

impl PageCacheFile {
    /// Wrap `file` with the default 16 MiB eviction window.
    #[must_use]
    pub fn new(file: File) -> Self {
        Self::with_window(file, ARCHIVE_FADVISE_WINDOW_BYTES)
    }

    /// Wrap `file` with an explicit eviction window (useful in tests).
    #[must_use]
    pub fn with_window(file: File, window_bytes: u64) -> Self {
        Self {
            file,
            window_bytes: window_bytes.max(4096),
            cursor: 0,
            last_evicted: 0,
        }
    }

    /// Borrow the underlying [`File`].
    #[must_use]
    pub fn as_file(&self) -> &File {
        &self.file
    }

    /// Drop any remaining pages and unwrap the inner [`File`].
    #[must_use]
    pub fn into_inner(self) -> File {
        let _ = drop_page_cache_file(&self.file);
        // Prevent double-drop by extracting via ManuallyDrop.
        let manual = std::mem::ManuallyDrop::new(self);
        // SAFETY: `manual` is never dropped and we read `file` once to move it out.
        unsafe { std::ptr::read(&manual.file) }
    }

    fn maybe_evict_window(&mut self) {
        let pending = self.cursor.saturating_sub(self.last_evicted);
        if pending >= self.window_bytes {
            let _ = drop_page_cache_range(&self.file, self.last_evicted, pending);
            self.last_evicted = self.cursor;
        }
    }
}

impl Read for PageCacheFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.file.read(buf)?;
        self.cursor = self.cursor.saturating_add(n as u64);
        self.maybe_evict_window();
        Ok(n)
    }
}

impl Write for PageCacheFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.file.write(buf)?;
        self.cursor = self.cursor.saturating_add(n as u64);
        self.maybe_evict_window();
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl Drop for PageCacheFile {
    fn drop(&mut self) {
        let _ = drop_page_cache_file(&self.file);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drop_page_cache_range_and_wrapper_succeed_on_regular_file() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let path = dir.path().join("archive.bin");

        {
            let file = File::create(&path).expect("create");
            let mut writer = PageCacheFile::with_window(file, 4096);
            writer.write_all(&vec![0x5Au8; 16 * 1024]).expect("write");
            writer.flush().expect("flush");
            drop_page_cache_range(writer.as_file(), 0, 8192).expect("drop range");
        }

        {
            let file = File::open(&path).expect("open");
            let mut reader = PageCacheFile::with_window(file, 4096);
            let mut out = Vec::new();
            reader.read_to_end(&mut out).expect("read");
            assert_eq!(out.len(), 16 * 1024);
            drop_page_cache_file(reader.as_file()).expect("drop whole file");
        }
    }
}
