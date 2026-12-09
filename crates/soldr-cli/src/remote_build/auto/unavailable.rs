//! Negative cache for "no usable Forge CI worker" (soldr#4311).
//!
//! When discovery or the probe finds no usable worker, soldr records the time
//! in `~/.soldr/forge-ci-worker-unavailable`. Every process (CLI, daemon,
//! parallel agents) reads the same file, so builds within [`TTL`] skip
//! discovery and start locally with no network round trip. The first build
//! after the TTL expires probes again. A successful `soldr pair` clears the
//! record, and `SOLDR_REMOTE_BUILD_REPROBE=1` ignores it for one invocation.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(crate) const TTL: Duration = Duration::from_secs(10 * 60);
pub(crate) const REPROBE_ENV: &str = "SOLDR_REMOTE_BUILD_REPROBE";
const FILE: &str = "forge-ci-worker-unavailable";

pub(crate) fn path_in(root: &Path) -> PathBuf {
    root.join(FILE)
}

fn default_path() -> Option<PathBuf> {
    crate::core::SoldrPaths::new()
        .ok()
        .map(|paths| path_in(&paths.root))
}

fn unix(now: SystemTime) -> u64 {
    now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Is a still-fresh "unavailable" record present at `path`?
pub(crate) fn is_fresh(path: &Path, now: SystemTime, ttl: Duration) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(recorded) = text.trim().parse::<u64>() else {
        return false;
    };
    let now = unix(now);
    recorded <= now && now - recorded < ttl.as_secs()
}

pub(crate) fn record(path: &Path, now: SystemTime) -> io::Result<()> {
    let parent = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut file = kernal_api::fs::TemporaryFile::new_in(parent)?;
    writeln!(file, "{}", unix(now))?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}

pub(crate) fn clear_in(root: &Path) {
    let _ = std::fs::remove_file(path_in(root));
}

/// Skip discovery because a recent probe found no usable worker?
pub(crate) fn skip_discovery() -> bool {
    !crate::core::flag(REPROBE_ENV)
        && default_path().is_some_and(|path| is_fresh(&path, SystemTime::now(), TTL))
}

/// Remember that no usable worker is available. Best effort.
pub(crate) fn mark() {
    if let Some(path) = default_path() {
        let _ = record(&path, SystemTime::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_is_fresh_until_the_ttl_expires() {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let path = path_in(dir.path());
        let t0 = UNIX_EPOCH + Duration::from_secs(1_000_000);
        assert!(!is_fresh(&path, t0, TTL));
        record(&path, t0).unwrap();
        assert!(is_fresh(&path, t0, TTL));
        assert!(is_fresh(&path, t0 + TTL - Duration::from_secs(1), TTL));
        assert!(!is_fresh(&path, t0 + TTL, TTL));
        clear_in(dir.path());
        assert!(!is_fresh(&path, t0, TTL));
    }

    #[test]
    fn garbage_or_future_records_are_not_fresh() {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let path = path_in(dir.path());
        std::fs::write(&path, "nope").unwrap();
        assert!(!is_fresh(&path, SystemTime::now(), TTL));
        let t0 = UNIX_EPOCH + Duration::from_secs(1_000_000);
        record(&path, t0 + Duration::from_secs(60)).unwrap();
        assert!(!is_fresh(&path, t0, TTL));
    }
}
