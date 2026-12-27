//! Atomic promotion of staged tool directories into the final bin slot.
//!
//! Extracted from `fetch/archive.rs` to keep production source files within
//! the 1,000-line ceiling (soldr#5496).

use std::path::Path;

use crate::core::SoldrError;

fn is_rename_collision(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::AlreadyExists
            | std::io::ErrorKind::DirectoryNotEmpty
            | std::io::ErrorKind::NotADirectory
    )
}

/// Promote a completely verified sibling directory while preserving an
/// existing installation if the final rename fails. Handles dangling symlinks,
/// stray files, and concurrent promotion races without failing with `EEXIST` /
/// `ENOTEMPTY` / `ENOTDIR` (soldr#3683, soldr#5476).
pub(crate) fn promote_staged_tool_dir(
    staging: &Path,
    destination: &Path,
) -> Result<(), SoldrError> {
    const PROMOTE_ATTEMPTS: usize = 16;
    let parent = destination
        .parent()
        .ok_or_else(|| SoldrError::Archive("tool install path has no parent".into()))?;
    let mut last_error: Option<std::io::Error> = None;

    for attempt in 0..PROMOTE_ATTEMPTS {
        match std::fs::symlink_metadata(destination) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::rename(staging, destination) {
                    Ok(()) => return Ok(()),
                    Err(error) if is_rename_collision(&error) && attempt + 1 < PROMOTE_ATTEMPTS => {
                        last_error = Some(error);
                        std::thread::yield_now();
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            Ok(meta) if crate::platform::fs::links::is_link_or_reparse(&meta) || !meta.is_dir() => {
                if crate::platform::fs::links::is_link_or_reparse(&meta) {
                    crate::platform::fs::links::remove_if_exists(destination)?;
                } else if let Err(error) = std::fs::remove_file(destination) {
                    if error.kind() != std::io::ErrorKind::NotFound {
                        return Err(error.into());
                    }
                }
            }
            Ok(_) => {
                // Collision-proof backup slot inside a unique temporary dir
                // so concurrent promotions never collide on `.previous-*`.
                let backup_holder =
                    kernal_api::fs::TemporaryDirectory::in_directory(parent, ".previous-")?;
                let backup = backup_holder.path().join("entry");
                match std::fs::rename(destination, &backup) {
                    Ok(()) => {}
                    Err(error)
                        if error.kind() == std::io::ErrorKind::NotFound
                            && attempt + 1 < PROMOTE_ATTEMPTS =>
                    {
                        last_error = Some(error);
                        std::thread::yield_now();
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                }
                match std::fs::rename(staging, destination) {
                    Ok(()) => {
                        let _ = backup_holder.close();
                        return Ok(());
                    }
                    Err(error) => {
                        let _ = std::fs::rename(&backup, destination);
                        if is_rename_collision(&error) && attempt + 1 < PROMOTE_ATTEMPTS {
                            last_error = Some(error);
                            std::thread::yield_now();
                        } else {
                            return Err(error.into());
                        }
                    }
                }
            }
            Err(error) => return Err(error.into()),
        }
    }

    Err(last_error
        .unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "staged tool promotion exhausted collision retries",
            )
        })
        .into())
}
