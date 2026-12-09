//! Owned native temporary files with atomic rename-into-place publication.

use std::{
    fmt,
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use super::temporary::validate_prefix;

/// A newly created, exclusively owned regular file that is deleted on drop.
///
/// Creation uses the private temporary-file backend: the file is created
/// exclusively (never overwriting a live entry) with a 16-character generated
/// suffix, at most 65536 collision attempts, and owner-only `0600`
/// permissions on Unix (subject to umask). The open handle stays readable,
/// writable and seekable through [`Self::as_file`], [`Self::as_file_mut`] or
/// the `Read`/`Write`/`Seek` implementations.
///
/// [`Self::persist`] renames the file over a destination atomically on Linux,
/// macOS and Windows; [`Self::keep`] transfers the path to the caller without
/// renaming. Dropping the guard removes the file best-effort; use
/// [`Self::close`] to observe the removal error.
///
/// The selected parent must be trusted. This is not a filesystem sandbox, and
/// temporary names are collision avoidance, not security tokens.
pub struct TemporaryFile {
    inner: tempfile::NamedTempFile,
}

impl fmt::Debug for TemporaryFile {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TemporaryFile")
            .field("path", &self.path())
            .finish_non_exhaustive()
    }
}

impl TemporaryFile {
    /// Create under the operating system's temporary directory.
    ///
    /// # Errors
    /// Reports native creation failures. No existing file is overwritten.
    pub fn new() -> io::Result<Self> {
        Self::in_directory(&std::env::temp_dir(), "kernal-")
    }

    /// Create under an existing directory, with the default prefix.
    pub fn new_in(parent: impl AsRef<Path>) -> io::Result<Self> {
        Self::in_directory(parent.as_ref(), "kernal-")
    }

    /// Create directly under an existing caller-selected parent, so a later
    /// [`Self::persist`] stays a same-filesystem rename. Relative parents
    /// become absolute at creation. Prefix rules match
    /// [`super::TemporaryDirectory::in_directory`]: UTF-8, at most 128 bytes,
    /// no separators, NUL, control characters or Windows filename/drive
    /// metacharacters. Empty prefixes are allowed.
    ///
    /// # Errors
    /// Invalid prefixes fail with `InvalidInput` before any filesystem
    /// operation. Native errors, including a missing parent, are returned
    /// unchanged.
    pub fn in_directory(parent: &Path, prefix: &str) -> io::Result<Self> {
        Self::builder().prefix(prefix).in_directory(parent)
    }

    /// Start a [`TemporaryFileBuilder`], for a fixed prefix and suffix
    /// around the random name, e.g.
    /// `TemporaryFile::builder().prefix("state-").suffix(".json").in_directory(dir)`.
    pub fn builder() -> TemporaryFileBuilder {
        TemporaryFileBuilder::new()
    }

    /// Create an anonymous temporary file under the operating system's
    /// temporary directory. See [`temporary_file`].
    ///
    /// # Errors
    /// Reports native creation failures.
    pub fn anonymous() -> io::Result<File> {
        temporary_file()
    }

    /// Create an anonymous temporary file directly under `parent`. See
    /// [`temporary_file`] for the per-host removal guarantee.
    ///
    /// # Errors
    /// Reports native creation failures, including a missing parent.
    pub fn anonymous_in_directory(parent: &Path) -> io::Result<File> {
        tempfile::tempfile_in(parent)
    }

    /// The absolute owned file path. Do not replace or rename it while this
    /// guard owns cleanup.
    pub fn path(&self) -> &Path {
        self.inner.path()
    }

    /// The open read/write handle.
    pub fn as_file(&self) -> &File {
        self.inner.as_file()
    }

    /// The open read/write handle, mutably.
    pub fn as_file_mut(&mut self) -> &mut File {
        self.inner.as_file_mut()
    }

    /// Reopen the same file with an independent file position.
    pub fn reopen(&self) -> io::Result<File> {
        self.inner.reopen()
    }

    /// Rename the file to `dest`, atomically replacing an existing regular
    /// file there: `rename(2)` on Linux and macOS, `MoveFileExW` with
    /// `MOVEFILE_REPLACE_EXISTING` on Windows. Readers observe either the old
    /// or the new contents, never a partial file. `dest` must be on the same
    /// filesystem; create the guard with [`Self::in_directory`] beside it.
    /// The returned handle refers to the published file. Flush or
    /// `sync_all` before persisting if durability matters.
    ///
    /// # Errors
    /// On failure the guard is returned inside the error, still owning
    /// cleanup, so the caller can retry or drop it.
    pub fn persist(self, dest: impl AsRef<Path>) -> Result<File, TemporaryFilePersistError> {
        self.inner
            .persist(dest)
            .map_err(|failure| TemporaryFilePersistError {
                error: failure.error,
                file: Self {
                    inner: failure.file,
                },
            })
    }

    /// Publish the file at `dest` only if nothing exists there, atomically:
    /// readers see the complete file or nothing, and an existing entry is
    /// never replaced. Linux uses the raw `renameat2(RENAME_NOREPLACE)`
    /// syscall, macOS `renamex_np(RENAME_EXCL)`, Windows `MoveFileExW`
    /// without `MOVEFILE_REPLACE_EXISTING`. Of concurrent publishers to one
    /// `dest`, exactly one wins.
    ///
    /// On a Unix filesystem without a no-replace rename (`EINVAL`/`ENOSYS`)
    /// this falls back to `link` then `unlink`: still no-clobber, but for a
    /// moment the published file has two links, which a concurrent
    /// `nlink == 1` check can observe. `dest` must be on the same
    /// filesystem. The returned handle refers to the published file.
    ///
    /// # Errors
    /// An existing `dest` fails with `AlreadyExists`. On any failure the
    /// guard is returned inside the error, still owning cleanup, exactly as
    /// with [`Self::persist`].
    pub fn persist_noclobber(
        self,
        dest: impl AsRef<Path>,
    ) -> Result<File, TemporaryFilePersistError> {
        let (file, path) = self.inner.into_parts();
        match crate::fs_rename_noclobber(&path, dest.as_ref()) {
            Ok(()) => {
                let mut path = path;
                path.disable_cleanup(true);
                drop(path);
                Ok(file)
            }
            Err(error) => Err(TemporaryFilePersistError {
                error,
                file: Self {
                    inner: tempfile::NamedTempFile::from_parts(file, path),
                },
            }),
        }
    }

    /// Close the handle but keep delete-on-drop for the path, e.g. to run
    /// or reopen the file by name (Windows cannot while it is open here).
    pub fn into_temp_path(self) -> TemporaryPath {
        TemporaryPath {
            inner: self.inner.into_temp_path(),
        }
    }

    /// Close the handle and transfer the existing path to the caller,
    /// disabling automatic cleanup.
    ///
    /// # Errors
    /// On failure the guard is returned inside the error, still owning
    /// cleanup.
    pub fn keep(self) -> Result<PathBuf, TemporaryFilePersistError> {
        match self.inner.keep() {
            Ok((file, path)) => {
                drop(file);
                Ok(path)
            }
            Err(failure) => Err(TemporaryFilePersistError {
                error: failure.error,
                file: Self {
                    inner: failure.file,
                },
            }),
        }
    }

    /// Close the handle and remove the file, reporting native errors.
    ///
    /// # Errors
    /// Reports filesystem removal errors.
    pub fn close(self) -> io::Result<()> {
        self.inner.close()
    }
}

impl AsRef<Path> for TemporaryFile {
    fn as_ref(&self) -> &Path {
        self.path()
    }
}

impl Read for TemporaryFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.as_file_mut().read(buf)
    }
}

impl Write for TemporaryFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.as_file_mut().write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.as_file_mut().flush()
    }
}

impl Seek for TemporaryFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.as_file_mut().seek(pos)
    }
}

/// A failed [`TemporaryFile::persist`] or [`TemporaryFile::keep`]: the native
/// error plus the guard, which still owns cleanup.
#[derive(Debug)]
pub struct TemporaryFilePersistError {
    /// The native error.
    pub error: io::Error,
    /// The guard that was not published; dropping it removes the file.
    pub file: TemporaryFile,
}

impl fmt::Display for TemporaryFilePersistError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "failed to persist temporary file {}: {}",
            self.file.path().display(),
            self.error
        )
    }
}

impl std::error::Error for TemporaryFilePersistError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

impl From<TemporaryFilePersistError> for io::Error {
    fn from(failure: TemporaryFilePersistError) -> Self {
        failure.error
    }
}

/// Options for a [`TemporaryFile`]: a fixed prefix and suffix around the
/// 16-character random name. Created files get the same exclusive creation
/// and owner-only `0600` Unix mode as [`TemporaryFile::in_directory`].
#[derive(Debug, Clone)]
pub struct TemporaryFileBuilder {
    prefix: String,
    suffix: String,
    permissions: Option<std::fs::Permissions>,
}

impl Default for TemporaryFileBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl TemporaryFileBuilder {
    /// Prefix `kernal-`, no suffix.
    pub fn new() -> Self {
        Self {
            prefix: "kernal-".to_owned(),
            suffix: String::new(),
            permissions: None,
        }
    }

    /// The fixed text before the random name. Validated at creation with the
    /// [`TemporaryFile::in_directory`] prefix rules; may be empty.
    pub fn prefix(&mut self, prefix: &str) -> &mut Self {
        prefix.clone_into(&mut self.prefix);
        self
    }

    /// The fixed text after the random name, such as `.json` or `.exe`.
    /// Same rules as the prefix; may be empty.
    pub fn suffix(&mut self, suffix: &str) -> &mut Self {
        suffix.clone_into(&mut self.suffix);
        self
    }

    /// Choose creation permissions. By default the file is private.
    pub fn permissions(&mut self, permissions: std::fs::Permissions) -> &mut Self {
        self.permissions = Some(permissions);
        self
    }

    /// Create under the operating system's temporary directory.
    ///
    /// # Errors
    /// See [`Self::in_directory`].
    pub fn create(&self) -> io::Result<TemporaryFile> {
        self.in_directory(&std::env::temp_dir())
    }

    /// Create `<parent>/<prefix><random><suffix>` exclusively. Relative
    /// parents become absolute.
    ///
    /// # Errors
    /// An invalid prefix or suffix fails with `InvalidInput` before any
    /// filesystem operation; native errors are returned unchanged.
    pub fn in_directory(&self, parent: &Path) -> io::Result<TemporaryFile> {
        validate_prefix(&self.prefix, "invalid temporary-file prefix")?;
        validate_prefix(&self.suffix, "invalid temporary-file suffix")?;
        let parent = std::path::absolute(parent)?;
        let mut builder = tempfile::Builder::new();
        builder
            .prefix(&self.prefix)
            .suffix(&self.suffix)
            .rand_bytes(16);
        if let Some(permissions) = &self.permissions {
            builder.permissions(permissions.clone());
        }
        let inner = builder.tempfile_in(parent)?;
        Ok(TemporaryFile { inner })
    }
}

/// A temporary file's path without its open handle, from
/// [`TemporaryFile::into_temp_path`]. The file is removed best-effort on
/// drop unless kept or persisted.
pub struct TemporaryPath {
    inner: tempfile::TempPath,
}

impl fmt::Debug for TemporaryPath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TemporaryPath")
            .field("path", &self.path())
            .finish_non_exhaustive()
    }
}

impl TemporaryPath {
    /// The absolute owned path.
    pub fn path(&self) -> &Path {
        &self.inner
    }

    /// Rename over `dest`, replacing it, as [`TemporaryFile::persist`].
    ///
    /// # Errors
    /// On failure the guard is returned inside the error, still owning
    /// cleanup.
    pub fn persist(self, dest: &Path) -> Result<(), TemporaryPathPersistError> {
        self.inner
            .persist(dest)
            .map_err(|failure| TemporaryPathPersistError {
                error: failure.error,
                path: Self {
                    inner: failure.path,
                },
            })
    }

    /// Publish at `dest` only if nothing exists there, as
    /// [`TemporaryFile::persist_noclobber`], including its Unix
    /// link-then-unlink fallback.
    ///
    /// # Errors
    /// An existing `dest` fails with `AlreadyExists`; on any failure the
    /// guard is returned inside the error, still owning cleanup.
    pub fn persist_noclobber(self, dest: &Path) -> Result<(), TemporaryPathPersistError> {
        match crate::fs_rename_noclobber(&self.inner, dest) {
            Ok(()) => {
                let mut inner = self.inner;
                inner.disable_cleanup(true);
                Ok(())
            }
            Err(error) => Err(TemporaryPathPersistError { error, path: self }),
        }
    }

    /// Transfer the path to the caller, disabling automatic cleanup.
    ///
    /// # Errors
    /// On failure the guard is returned inside the error, still owning
    /// cleanup.
    pub fn keep(self) -> Result<PathBuf, TemporaryPathPersistError> {
        self.inner
            .keep()
            .map_err(|failure| TemporaryPathPersistError {
                error: failure.error,
                path: Self {
                    inner: failure.path,
                },
            })
    }

    /// Remove the file, reporting native errors.
    ///
    /// # Errors
    /// Reports filesystem removal errors.
    pub fn close(self) -> io::Result<()> {
        self.inner.close()
    }
}

impl AsRef<Path> for TemporaryPath {
    fn as_ref(&self) -> &Path {
        self.path()
    }
}

impl std::ops::Deref for TemporaryPath {
    type Target = Path;

    fn deref(&self) -> &Path {
        self.path()
    }
}

/// A failed [`TemporaryPath`] persist or keep: the native error plus the
/// guard, which still owns cleanup.
#[derive(Debug)]
pub struct TemporaryPathPersistError {
    /// The native error.
    pub error: io::Error,
    /// The guard that was not published; dropping it removes the file.
    pub path: TemporaryPath,
}

impl fmt::Display for TemporaryPathPersistError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "failed to persist temporary path {}: {}",
            self.path.path().display(),
            self.error
        )
    }
}

impl std::error::Error for TemporaryPathPersistError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

impl From<TemporaryPathPersistError> for io::Error {
    fn from(failure: TemporaryPathPersistError) -> Self {
        failure.error
    }
}

/// Create an anonymous temporary file under the operating system's temporary
/// directory. It has no name a caller can rely on and disappears when the
/// last handle closes.
///
/// On Linux it is created with `O_TMPFILE` where the filesystem supports it,
/// otherwise created and unlinked immediately, as on macOS; it never has a
/// visible directory entry after this returns. On Windows a name cannot be
/// removed while open, so the file is opened delete-on-close and the entry
/// lingers until the handle is dropped.
///
/// # Errors
/// Reports native creation failures.
pub fn temporary_file() -> io::Result<File> {
    tempfile::tempfile()
}
