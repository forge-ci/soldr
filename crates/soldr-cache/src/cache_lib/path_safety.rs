//! Exact-root validation shared by destructive cache collectors.

use std::fs::Metadata;
use std::io;
use std::path::{Component, Path, PathBuf};

/// Proof that `directory` was validated as a real directory strictly beneath
/// `boundary` with no link or reparse-point components in between (soldr#5134).
#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedOwnedDir {
    boundary: PathBuf,
    directory: PathBuf,
    canonical: PathBuf,
}

impl ValidatedOwnedDir {
    /// Original validated directory path.
    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.directory
    }

    /// Canonicalized directory path proven to sit inside the canonical boundary.
    #[must_use]
    pub fn canonical_path(&self) -> &Path {
        &self.canonical
    }

    /// Product boundary under which this directory was validated.
    #[must_use]
    pub fn boundary(&self) -> &Path {
        &self.boundary
    }

    /// Enumerate entries inside this validated owned directory.
    pub fn read_dir(&self) -> io::Result<std::fs::ReadDir> {
        std::fs::read_dir(&self.directory)
    }

    /// Remove this validated owned directory once it is empty.
    pub fn remove_empty_dir(&self) -> io::Result<()> {
        std::fs::remove_dir(&self.directory)
    }
}

impl AsRef<Path> for ValidatedOwnedDir {
    fn as_ref(&self) -> &Path {
        &self.directory
    }
}

/// True for Unix/Windows symbolic links and Windows reparse points such as
/// directory junctions.  Destructive collectors must not follow any of them.
pub fn is_link_or_reparse(metadata: &Metadata) -> bool {
    crate::platform::fs::links::is_link_or_reparse(metadata)
}

/// Validate that `directory` is a real directory beneath the exact selected
/// product `boundary`, with no link/reparse component between them, returning
/// a [`ValidatedOwnedDir`] witness token.
pub fn validate_owned_directory(
    boundary: &Path,
    directory: &Path,
) -> io::Result<ValidatedOwnedDir> {
    let relative = directory.strip_prefix(boundary).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "destructive root {} escapes selected product root {}",
                directory.display(),
                boundary.display()
            ),
        )
    })?;
    validate_real_directory(boundary)?;
    let mut current = boundary.to_path_buf();
    for component in relative.components() {
        let Component::Normal(component) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "unsafe destructive path component in {}",
                    directory.display()
                ),
            ));
        };
        current.push(component);
        validate_real_directory(&current)?;
    }
    let canonical_boundary = std::fs::canonicalize(boundary)?;
    let canonical_directory = std::fs::canonicalize(directory)?;
    if !canonical_directory.starts_with(&canonical_boundary) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "resolved destructive root {} escapes selected product root {}",
                canonical_directory.display(),
                canonical_boundary.display()
            ),
        ));
    }
    Ok(ValidatedOwnedDir {
        boundary: boundary.to_path_buf(),
        directory: directory.to_path_buf(),
        canonical: canonical_directory,
    })
}

fn validate_real_directory(path: &Path) -> io::Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_dir() || is_link_or_reparse(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a real directory", path.display()),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_directory_rejects_linked_collection_root() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let boundary = temp.path().join("owned");
        let external = temp.path().join("external");
        std::fs::create_dir_all(&boundary).unwrap();
        std::fs::create_dir_all(&external).unwrap();
        let linked = boundary.join("linked");
        // Unix: a plain symlink. Windows: a directory junction via
        // `cmd mklink /J` (junctions need no Developer Mode).
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            let status = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(&linked)
                .arg(&external)
                .status()
                .unwrap();
            assert!(status.success(), "create test junction");
        } else {
            crate::platform::fs::links::create(&external.to_string_lossy(), &linked, true).unwrap();
        }
        assert!(validate_owned_directory(&boundary, &linked).is_err());
    }
}
