//! Linux links: symlink classification, creation/removal, and archive
//! extraction (tar handles symlinks natively here).

use std::io::Read;
use std::path::Path;

/// True for symlinks. Destructive collectors must not follow them.
pub fn is_link_or_reparse(metadata: &std::fs::Metadata) -> bool {
    metadata.file_type().is_symlink()
}

/// Hard-link count for an open file.
pub fn hard_link_count(file: &std::fs::File) -> std::io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    Ok(file.metadata()?.nlink())
}

/// Create a symlink at `dest` pointing at `target`.
pub fn create(target: &str, dest: &Path, is_dir: bool) -> std::io::Result<()> {
    let _ = is_dir;
    std::os::unix::fs::symlink(target, dest)
}

/// True when [`replace`] swaps a link atomically: readers of `dest` always
/// see either the old or the new link, never a missing path.
pub const REPLACE_IS_ATOMIC: bool = true;

/// Point the symlink at `dest` to `target`, creating it when absent. A
/// staged link beside `dest` is renamed over it, so `dest` never
/// disappears for a concurrent reader (soldr#4400).
pub fn replace(target: &str, dest: &Path, is_dir: bool) -> std::io::Result<()> {
    let staged = crate::platform::fs::links::staged_link_path(dest)?;
    let _ = std::fs::remove_file(&staged);
    create(target, &staged, is_dir)?;
    std::fs::rename(&staged, dest).inspect_err(|_| {
        let _ = std::fs::remove_file(&staged);
    })
}

/// Atomically swap the entries at `a` and `b` (`RENAME_EXCHANGE`), so
/// neither path is ever missing. Fails on filesystems without the flag,
/// overlayfs among them.
pub fn exchange(a: &Path, b: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    const RENAME_EXCHANGE: libc::c_uint = 2;
    let siblings = a != b && a.parent() == b.parent();
    let a = std::ffi::CString::new(a.as_os_str().as_bytes())?;
    let b = std::ffi::CString::new(b.as_os_str().as_bytes())?;
    // SAFETY: both pointers are NUL-terminated strings that outlive the call.
    let status = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            a.as_ptr(),
            libc::AT_FDCWD,
            b.as_ptr(),
            RENAME_EXCHANGE,
        )
    };
    if status == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    // For distinct siblings, EINVAL can mean the filesystem lacks RENAME_EXCHANGE.
    match error.raw_os_error() {
        Some(libc::ENOSYS) => Err(std::io::ErrorKind::Unsupported.into()),
        Some(libc::EINVAL) if siblings => Err(std::io::ErrorKind::Unsupported.into()),
        _ => Err(error),
    }
}

/// Remove a symlink itself (never its target).
pub fn remove(path: &Path) -> std::io::Result<()> {
    std::fs::remove_file(path)
}

/// Unpack `archive` into `dest`. Tar creates symlinks natively on Linux;
/// the `filter` (when present) skips matching entries.
pub fn unpack_archive_entries<R, F>(
    archive: &mut kernal_api::archive::streaming::TarArchive<R>,
    dest: &Path,
    mut filter: Option<F>,
) -> std::io::Result<()>
where
    R: Read,
    F: FnMut(&Path) -> std::io::Result<bool>,
{
    match filter.as_mut() {
        None => archive.unpack(dest),
        Some(filter) => {
            for entry in archive.entries()? {
                let mut entry = entry?;
                let path = entry.path()?.into_owned();
                if filter(&path)? {
                    std::io::copy(&mut entry, &mut std::io::sink())?;
                    continue;
                }
                entry.unpack_in(dest)?;
            }
            Ok(())
        }
    }
}
