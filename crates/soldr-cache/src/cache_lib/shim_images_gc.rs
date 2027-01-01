//! Retirement of `<root>/v<X.Y.Z>/shims/images/<blake3>` directories.
//!
//! Every distinct soldr binary materializes its wrapper shims into its own
//! image directory, so a machine that rebuilds soldr under one version number
//! collects them without bound. An image goes only when it is older than the
//! grace period, is not among the most recently used, holds no lease, and no
//! live process mentions its digest.

use crate::cache_lib::artifact_lease::{delete_artifact, DeleteOutcome, Recheck};
use crate::cache_lib::path_safety::{is_link_or_reparse, validate_owned_directory};
use crate::cache_lib::retired_versions_gc::parse_version_dir;
use crate::core::{NormalizedPath, SoldrPaths};
use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Images kept besides the most recently used one, for switching between
/// builds.
pub const KEEP_OTHERS: usize = 3;
/// Grace period in the ordinary maintenance pass.
pub const MAX_AGE: Duration = crate::cache_lib::gc_policy::STALENESS_GATE;
/// Grace period under disk pressure.
pub const PRESSURE_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Refreshed each time a wrapper is resolved from an image.
const STAMP: &str = "last-used";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShimImagesReport {
    pub removed: usize,
    pub retained: usize,
    pub failed: usize,
    /// Bytes of files that had no other hard link.
    pub bytes_reclaimed: u64,
}

type Mentioned<'a> = &'a dyn Fn(&[String]) -> Option<Vec<bool>>;

/// Record that `image` is being resolved.
pub fn stamp_use(image: &Path) -> io::Result<()> {
    fs::create_dir_all(image)?;
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    fs::write(stamp_path(image).as_path(), seconds.to_string())
}

fn stamp_path(image: &Path) -> NormalizedPath {
    NormalizedPath::new(image).join(STAMP)
}

/// Every version's `shims/images` directory under the soldr root.
pub fn images_dirs(root: &Path) -> Vec<NormalizedPath> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| parse_version_dir(name).is_some())
        })
        .map(|entry| {
            let version = NormalizedPath::new(root).join(entry.file_name());
            version.join("shims").join("images")
        })
        .filter(|images| {
            fs::symlink_metadata(images.as_path())
                .is_ok_and(|meta| meta.is_dir() && !is_link_or_reparse(&meta))
        })
        .collect()
}

/// Remove unused images older than `max_age`. `protected` are paths of
/// executables known to be in use.
pub fn sweep(
    paths: &SoldrPaths,
    now: SystemTime,
    max_age: Duration,
    protected: &[NormalizedPath],
) -> ShimImagesReport {
    sweep_with(
        paths,
        now,
        max_age,
        protected,
        &crate::platform::process::metadata::mentioned_by_processes,
    )
}

struct Image {
    path: NormalizedPath,
    digest: String,
    last_used: SystemTime,
}

fn sweep_with(
    paths: &SoldrPaths,
    now: SystemTime,
    max_age: Duration,
    protected: &[NormalizedPath],
    mentioned: Mentioned<'_>,
) -> ShimImagesReport {
    let mut report = ShimImagesReport::default();
    // The running soldr's own image is covered by the process check.
    let protected: Vec<String> = protected
        .iter()
        .map(|path| path.as_path().to_string_lossy().into_owned())
        .collect();
    let mut candidates = Vec::new();
    for directory in images_dirs(&paths.root) {
        let mut images = read_images(&paths.root, directory.as_path());
        images.sort_by(|a, b| b.last_used.cmp(&a.last_used).then(a.digest.cmp(&b.digest)));
        for image in images.into_iter().skip(KEEP_OTHERS + 1) {
            let old = now
                .duration_since(image.last_used)
                .is_ok_and(|age| age >= max_age);
            if old && !protected.iter().any(|path| path.contains(&image.digest)) {
                candidates.push(image);
            } else {
                report.retained += 1;
            }
        }
    }
    if candidates.is_empty() {
        return report;
    }
    let digests: Vec<String> = candidates
        .iter()
        .map(|image| image.digest.clone())
        .collect();
    let Some(in_use) = mentioned(&digests) else {
        report.retained += candidates.len();
        return report;
    };
    for (image, in_use) in candidates.into_iter().zip(in_use) {
        if in_use {
            report.retained += 1;
            continue;
        }
        let bytes = unshared_bytes(image.path.as_path());
        // Under the exclusive lease, both checks are made again: it may have
        // been resolved, or handed to a process, since (soldr#5330).
        let outcome = delete_artifact(image.path.as_path(), |path| {
            Ok(if last_used(path)? > image.last_used {
                Recheck::Keep("used again".to_string())
            } else if mentioned(std::slice::from_ref(&image.digest)) != Some(vec![false]) {
                Recheck::Keep("in use".to_string())
            } else {
                Recheck::Delete(())
            })
        });
        match outcome {
            DeleteOutcome::Deleted => {
                report.removed += 1;
                report.bytes_reclaimed = report.bytes_reclaimed.saturating_add(bytes);
            }
            DeleteOutcome::DeletedWithLeftover { .. } => report.failed += 1,
            DeleteOutcome::Missing => {}
            DeleteOutcome::Kept(_) => report.retained += 1,
        }
    }
    report
}

/// The image directories under `directory`. Anything else is left alone.
fn read_images(root: &Path, directory: &Path) -> Vec<Image> {
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let digest = entry.file_name().to_str()?.to_string();
            if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return None;
            }
            let path = NormalizedPath::new(directory).join(entry.file_name());
            let meta = fs::symlink_metadata(path.as_path()).ok()?;
            if !meta.is_dir()
                || is_link_or_reparse(&meta)
                || validate_owned_directory(root, path.as_path()).is_err()
            {
                return None;
            }
            // Unknown age means in use.
            let last_used = last_used(path.as_path()).ok()?;
            Some(Image {
                path,
                digest,
                last_used,
            })
        })
        .collect()
}

fn last_used(image: &Path) -> io::Result<SystemTime> {
    let directory = fs::symlink_metadata(image)?.modified()?;
    Ok(match fs::symlink_metadata(stamp_path(image).as_path()) {
        Ok(stamp) => directory.max(stamp.modified()?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => directory,
        Err(error) => return Err(error),
    })
}

fn unshared_bytes(image: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(image) else {
        return 0;
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            let path = NormalizedPath::new(image).join(entry.file_name());
            let file = fs::File::open(path.as_path()).ok()?;
            let links = crate::platform::fs::links::hard_link_count(&file).ok()?;
            (meta.is_file() && links == 1).then_some(meta.len())
        })
        .sum()
}

#[cfg(test)]
#[path = "shim_images_gc_tests.rs"]
mod tests;
