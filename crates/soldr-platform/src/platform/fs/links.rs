//! Link/reparse classification, symlink creation/removal, and archive
//! link materialization.

use std::path::{Component, Path, PathBuf};

pub use crate::platform_imp::fs::links::{
    create, exchange, hard_link_count, is_link_or_reparse, remove, replace, unpack_archive_entries,
    REPLACE_IS_ATOMIC,
};

/// Remove a symlink or reparse point at `path`, treating `NotFound` as
/// success so concurrent callers racing to delete the same link do not fail
/// with `ENOENT` (RUST-036, soldr#4686, soldr#4694).
///
/// On NTFS, a concurrent delete can briefly report `PermissionDenied`
/// (`STATUS_DELETE_PENDING`) while the sibling handle closes; retry briefly
/// before surfacing a real permission error.
pub fn remove_if_exists(path: &Path) -> std::io::Result<()> {
    const MAX_ATTEMPTS: usize = 20;

    for attempt in 0..MAX_ATTEMPTS {
        match remove(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error)
                if error.kind() == std::io::ErrorKind::PermissionDenied
                    && attempt + 1 < MAX_ATTEMPTS =>
            {
                if attempt < 4 {
                    std::thread::yield_now();
                } else {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Create a symlink at `dest` pointing at `target`, succeeding when a
/// concurrent caller has already created an identical symlink at `dest`
/// (RUST-036, soldr#4686, soldr#4694).
///
/// If `dest` already exists as a non-symlink or as a symlink pointing at a
/// different target, the original `AlreadyExists` error is returned so
/// conflicting filesystem entries are never silently masked.
pub fn create_idempotent(target: &str, dest: &Path, is_dir: bool) -> std::io::Result<()> {
    const MAX_ATTEMPTS: usize = 32;

    let first_err = match create(target, dest, is_dir) {
        Ok(()) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => error,
        Err(error) => return Err(error),
    };

    for attempt in 0..MAX_ATTEMPTS {
        match classify_existing_link(dest, target, is_dir) {
            ExistingLinkState::Matches => return Ok(()),
            ExistingLinkState::Conflict => return Err(first_err),
            ExistingLinkState::Absent => match create(target, dest, is_dir) {
                Ok(()) => return Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            },
            ExistingLinkState::Pending => {}
        }
        if attempt + 1 < MAX_ATTEMPTS {
            if attempt < 4 {
                std::thread::yield_now();
            } else {
                std::thread::sleep(std::time::Duration::from_millis(4));
            }
        }
    }

    Err(first_err)
}

#[derive(Debug, PartialEq, Eq)]
enum ExistingLinkState {
    Matches,
    Conflict,
    Absent,
    Pending,
}

fn classify_existing_link(dest: &Path, expected: &str, is_dir: bool) -> ExistingLinkState {
    let meta = match std::fs::symlink_metadata(dest) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return ExistingLinkState::Absent;
        }
        Err(_) => return ExistingLinkState::Pending,
    };
    if !is_link_or_reparse(&meta) {
        // NTFS `CreateSymbolicLinkW` is two-phase: it creates an empty
        // placeholder file/directory before attaching the symlink reparse
        // point (`FSCTL_SET_REPARSE_POINT`). Treat that exact shape as
        // transiently pending so a racing caller retries instead of failing
        // with `AlreadyExists` mid-creation; non-empty files and mismatched
        // entry types fail immediately as conflicts.
        let maybe_in_flight =
            (is_dir && meta.is_dir()) || (!is_dir && meta.is_file() && meta.len() == 0);
        return if maybe_in_flight {
            ExistingLinkState::Pending
        } else {
            ExistingLinkState::Conflict
        };
    }
    let Ok(actual) = std::fs::read_link(dest) else {
        return ExistingLinkState::Pending;
    };
    if actual == Path::new(expected) {
        return ExistingLinkState::Matches;
    }
    // Windows converts `/` separators in `create` to `\`, so compare
    // separator-normalized strings as well.
    if actual
        .to_str()
        .is_some_and(|actual_str| actual_str.replace('\\', "/") == expected.replace('\\', "/"))
    {
        ExistingLinkState::Matches
    } else {
        ExistingLinkState::Conflict
    }
}

/// A unique sibling path for staging a link that [`replace`] renames over
/// `dest`; the same directory keeps the rename on one filesystem.
pub fn staged_link_path(dest: &Path) -> std::io::Result<PathBuf> {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let name = dest
        .file_name()
        .ok_or_else(|| std::io::Error::other("link path has no file name"))?;
    let count = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut staged = std::ffi::OsString::from(".");
    staged.push(name);
    staged.push(format!(".{}.{count}.link-tmp", std::process::id()));
    Ok(dest.with_file_name(staged))
}

/// Lexically resolve a symlink `target` (as stored in an archive,
/// `/`-separated and usually relative) against the link's parent
/// directory, refusing absolute targets and any result that escapes
/// `dest`. Returns the absolute on-disk path the link points at.
///
/// Used by the Windows replay path to decide the NTFS link flavor and as
/// the source of the copy fallback — it deliberately never resolves
/// outside the extraction root, so a hostile archive cannot make the
/// copy fallback read arbitrary host files. Kept cfg-free so the
/// containment logic is compiled and verified on every host.
#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
pub fn resolve_link_target(dest: &Path, link_path: &Path, target: &Path) -> Option<PathBuf> {
    let link_rel = link_path.strip_prefix(dest).ok()?;
    let mut stack: Vec<std::ffi::OsString> = Vec::new();
    for component in link_rel.components() {
        match component {
            Component::Normal(part) => stack.push(part.to_os_string()),
            Component::CurDir => {}
            _ => return None,
        }
    }
    // Drop the link's own file name; targets are relative to its parent.
    stack.pop()?;
    for component in target.components() {
        match component {
            Component::Normal(part) => stack.push(part.to_os_string()),
            Component::CurDir => {}
            Component::ParentDir => {
                stack.pop()?;
            }
            // Absolute targets (RootDir / Prefix) never resolve inside dest.
            _ => return None,
        }
    }
    let mut resolved = dest.to_path_buf();
    for part in stack {
        resolved.push(part);
    }
    Some(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_targets_resolve_inside_the_root() {
        let dest = Path::new("/sdk");
        let link = Path::new("/sdk/usr/lib");
        // `usr/lib -> lib64` (same parent) and `usr/lib -> ../lib64`
        // (up one, back inside the root).
        assert_eq!(
            resolve_link_target(dest, link, Path::new("lib64")),
            Some(PathBuf::from("/sdk/usr/lib64"))
        );
        assert_eq!(
            resolve_link_target(dest, link, Path::new("../lib64")),
            Some(PathBuf::from("/sdk/lib64"))
        );
    }

    #[test]
    fn absolute_and_escaping_targets_never_resolve() {
        let dest = Path::new("/sdk");
        let link = Path::new("/sdk/usr/lib");
        assert_eq!(
            resolve_link_target(dest, link, Path::new("/etc/passwd")),
            None
        );
        // Two ups from usr/ is already outside the root.
        assert_eq!(
            resolve_link_target(dest, link, Path::new("../../lib64")),
            None
        );
        assert_eq!(
            resolve_link_target(dest, link, Path::new("../../../etc/passwd")),
            None
        );
    }

    #[test]
    fn remove_if_exists_tolerates_missing_path_and_removes_link() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let target = dir.path().join("target.txt");
        std::fs::write(&target, b"hello").expect("write target");
        let link = dir.path().join("link.txt");

        // Absent path succeeds.
        remove_if_exists(&link).expect("removing absent link must succeed");

        create("target.txt", &link, false).expect("create link");
        assert!(std::fs::symlink_metadata(&link).is_ok());

        remove_if_exists(&link).expect("removing existing link must succeed");
        assert!(std::fs::symlink_metadata(&link).is_err());

        // Second remove is idempotent.
        remove_if_exists(&link).expect("second remove must succeed");
    }

    #[test]
    fn create_idempotent_tolerates_matching_link_and_rejects_conflicts() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let target_a = dir.path().join("a.txt");
        let target_b = dir.path().join("b.txt");
        std::fs::write(&target_a, b"a").expect("write a");
        std::fs::write(&target_b, b"b").expect("write b");

        let link = dir.path().join("same-link");
        create_idempotent("a.txt", &link, false).expect("initial create");
        create_idempotent("a.txt", &link, false).expect("identical create is idempotent");

        // Different target must fail with AlreadyExists.
        let err = create_idempotent("b.txt", &link, false)
            .expect_err("different link target must not be silently accepted");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);

        // Regular file at destination must fail with AlreadyExists.
        let regular = dir.path().join("regular.txt");
        std::fs::write(&regular, b"file").expect("write regular");
        let err = create_idempotent("a.txt", &regular, false)
            .expect_err("regular file must not be treated as a matching link");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    }

    #[test]
    fn create_idempotent_and_remove_if_exists_survive_concurrent_callers() {
        use std::sync::Arc;

        const ROUNDS: usize = 8;
        const THREADS: usize = 8;

        for round in 0..ROUNDS {
            let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
            let target = dir.path().join("target.txt");
            std::fs::write(&target, b"data").expect("write target");
            let link = dir.path().join("raced-link");

            let barrier = Arc::new(crate::platform::wait::Barrier::new(THREADS));
            let mut handles = Vec::with_capacity(THREADS);
            for _ in 0..THREADS {
                let link = link.clone();
                let barrier = Arc::clone(&barrier);
                handles.push(std::thread::spawn(move || {
                    barrier
                        .wait_for(crate::platform::wait::HELPER_JOIN)
                        .expect("barrier wait");
                    create_idempotent("target.txt", &link, false)
                }));
            }
            for handle in handles {
                crate::platform::wait::join_for(handle, crate::platform::wait::HELPER_JOIN)
                    .expect("join creator")
                    .unwrap_or_else(|e| panic!("round {round}: create_idempotent failed: {e}"));
            }
            assert!(std::fs::symlink_metadata(&link).is_ok());

            let barrier = Arc::new(crate::platform::wait::Barrier::new(THREADS));
            let mut handles = Vec::with_capacity(THREADS);
            for _ in 0..THREADS {
                let link = link.clone();
                let barrier = Arc::clone(&barrier);
                handles.push(std::thread::spawn(move || {
                    barrier
                        .wait_for(crate::platform::wait::HELPER_JOIN)
                        .expect("barrier wait");
                    remove_if_exists(&link)
                }));
            }
            for handle in handles {
                crate::platform::wait::join_for(handle, crate::platform::wait::HELPER_JOIN)
                    .expect("join remover")
                    .unwrap_or_else(|e| panic!("round {round}: remove_if_exists failed: {e}"));
            }
            assert!(std::fs::symlink_metadata(&link).is_err());
        }
    }
}
