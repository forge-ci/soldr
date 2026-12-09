//! Handle-relative filesystem operations for a caller-selected directory.

use super::ContextPathKind;
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt, OpenOptionsMaybeDirExt};
use std::{ffi::OsString, fs::File, io, path::Path};

/// An open directory that confines relative path resolution to its subtree.
#[derive(Debug)]
pub struct ScopedDirectory(cap_std::fs::Dir);

impl ScopedDirectory {
    /// Open a caller-selected path using the process's ambient permissions.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        cap_std::fs::Dir::open_ambient_dir(path, cap_std::ambient_authority()).map(Self)
    }

    /// Adopt an open directory handle. The caller must verify it is a directory.
    pub fn from_file(file: File) -> Self {
        Self(cap_std::fs::Dir::from_std_file(file))
    }

    /// Duplicate the held handle, preserving the same directory capability.
    pub fn try_clone(&self) -> io::Result<Self> {
        self.0.try_clone().map(Self)
    }

    /// Determine whether the held handle still refers to a directory.
    pub fn is_directory(&self) -> io::Result<bool> {
        Ok(self.0.dir_metadata()?.is_dir())
    }

    /// Inspect a relative path without following its final component as a link.
    pub fn path_kind(&self, path: impl AsRef<Path>) -> io::Result<ContextPathKind> {
        Ok(entry_kind(self.0.symlink_metadata(path)?.file_type()))
    }

    /// Open a relative file with the supplied options.
    pub fn open_with(
        &self,
        path: impl AsRef<Path>,
        options: &ScopedOpenOptions,
    ) -> io::Result<File> {
        self.0
            .open_with(path, &options.0)
            .map(cap_std::fs::File::into_std)
    }

    /// Open a child directory without following a link in the final component.
    pub fn open_dir_nofollow(&self, path: impl AsRef<Path>) -> io::Result<Self> {
        self.0.open_dir_nofollow(path).map(Self)
    }

    /// Iterate the immediate children of the held directory.
    pub fn entries(&self) -> io::Result<impl Iterator<Item = io::Result<ScopedDirectoryEntry>>> {
        Ok(self
            .0
            .entries()?
            .map(|entry| entry.map(ScopedDirectoryEntry)))
    }

    /// Create a directory under this capability.
    pub fn create_dir(&self, path: impl AsRef<Path>) -> io::Result<()> {
        self.0.create_dir(path)
    }

    /// Remove a file under this capability.
    pub fn remove_file(&self, path: impl AsRef<Path>) -> io::Result<()> {
        self.0.remove_file(path)
    }

    /// Rename an entry between two held directory capabilities.
    pub fn rename(
        &self,
        from: impl AsRef<Path>,
        destination: &Self,
        to: impl AsRef<Path>,
    ) -> io::Result<()> {
        self.0.rename(from, &destination.0, to)
    }

    /// Read the stored target of a symbolic link without resolving it.
    pub fn read_link(&self, path: impl AsRef<Path>) -> io::Result<std::path::PathBuf> {
        self.0.read_link_contents(path)
    }

    /// Create a symbolic link under this capability.
    pub fn symlink(&self, target: impl AsRef<Path>, path: impl AsRef<Path>) -> io::Result<()> {
        DirExt::symlink(&self.0, target, path)
    }
}

/// An immediate child yielded by a scoped directory.
pub struct ScopedDirectoryEntry(cap_std::fs::DirEntry);

impl ScopedDirectoryEntry {
    /// The basename of the child.
    pub fn file_name(&self) -> OsString {
        self.0.file_name()
    }

    /// The kind of the child without following it as a link.
    pub fn kind(&self) -> io::Result<ContextPathKind> {
        self.0.file_type().map(entry_kind)
    }
}

fn entry_kind(kind: cap_std::fs::FileType) -> ContextPathKind {
    if kind.is_symlink() {
        ContextPathKind::Symlink
    } else if kind.is_dir() {
        ContextPathKind::Directory
    } else if kind.is_file() {
        ContextPathKind::RegularFile
    } else {
        ContextPathKind::Other
    }
}

/// File-open options for a scoped directory.
#[derive(Debug)]
pub struct ScopedOpenOptions(cap_std::fs::OpenOptions);

impl Default for ScopedOpenOptions {
    fn default() -> Self {
        Self(cap_std::fs::OpenOptions::new())
    }
}

impl ScopedOpenOptions {
    /// Start with no access flags.
    pub fn new() -> Self {
        Self::default()
    }

    /// Enable or disable reading.
    pub fn read(&mut self, enabled: bool) -> &mut Self {
        self.0.read(enabled);
        self
    }

    /// Enable or disable writing.
    pub fn write(&mut self, enabled: bool) -> &mut Self {
        self.0.write(enabled);
        self
    }

    /// Create the file if it is missing.
    pub fn create(&mut self, enabled: bool) -> &mut Self {
        self.0.create(enabled);
        self
    }

    /// Truncate an existing file when opening it for writing.
    pub fn truncate(&mut self, enabled: bool) -> &mut Self {
        self.0.truncate(enabled);
        self
    }

    /// Require exclusive creation of a new file.
    pub fn create_new(&mut self, enabled: bool) -> &mut Self {
        self.0.create_new(enabled);
        self
    }

    /// Refuse to follow a symbolic link in the final path component.
    pub fn no_follow(&mut self) -> &mut Self {
        self.0.follow(FollowSymlinks::No);
        self
    }

    /// Allow the opened handle to refer to a directory.
    pub fn maybe_dir(&mut self, enabled: bool) -> &mut Self {
        self.0.maybe_dir(enabled);
        self
    }
}
