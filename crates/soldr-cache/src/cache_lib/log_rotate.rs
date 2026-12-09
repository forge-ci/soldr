//! Bounded size-based log rotation for flat telemetry logs (`daemon-spawn.log`,
//! `daemon-bringup.jsonl`, etc.) (soldr#4703).
//!
//! Keeps at most two files per log path: the active file `<name>` and one
//! rotated backup `<name>.1`, each capped at [`TELEMETRY_LOG_MAX_BYTES`]
//! (5 MiB, so ≤10 MiB total on disk).

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

/// Maximum bytes per telemetry log file before rotating to `<name>.1`
/// (5 MiB × 2 files = 10 MiB ceiling, soldr#4703).
pub const TELEMETRY_LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;

/// Path of the single rotated backup file (`<name>.1`).
pub fn rotated_backup_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".1");
    PathBuf::from(os)
}

/// Rotate `path` to `<path>.1` if its current size is at least `max_bytes`.
///
/// Overwrites any prior `<path>.1` so at most two files ever exist. Returns
/// `Ok(true)` when a rotation happened and `Ok(false)` when the file was
/// absent or still below the limit.
pub fn rotate_log_if_over(path: &Path, max_bytes: u64) -> std::io::Result<bool> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if meta.len() < max_bytes {
        return Ok(false);
    }
    let backup = rotated_backup_path(path);
    // Remove any existing backup first so `rename` succeeds on Windows too.
    let _ = std::fs::remove_file(&backup);
    std::fs::rename(path, &backup)?;
    Ok(true)
}

/// Create parent directories, rotate `path` if it reached `max_bytes`, and
/// open `path` in create+append mode.
///
/// Rotation is best-effort: if another live process still holds the file on
/// Windows, opening for append still succeeds rather than failing daemon
/// startup or diagnostics.
pub fn open_append_rotated(path: &Path, max_bytes: u64) -> std::io::Result<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let _ = rotate_log_if_over(path, max_bytes);
    OpenOptions::new().create(true).append(true).open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn rotation_caps_at_two_files_and_replaces_old_backup() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let log = dir.path().join("daemon-spawn.log");
        let backup = rotated_backup_path(&log);
        assert_eq!(backup, dir.path().join("daemon-spawn.log.1"));

        // Below cap: no rotation.
        {
            let mut file = open_append_rotated(&log, 64).expect("open 1");
            file.write_all(&[b'a'; 32]).expect("write 1");
        }
        assert!(!backup.exists());

        // Cross cap and reopen: rotates active -> .1 and opens fresh active.
        {
            let mut file = open_append_rotated(&log, 64).expect("open 2");
            file.write_all(&[b'b'; 40]).expect("write 2");
        }
        assert!(!backup.exists());
        {
            let mut file = open_append_rotated(&log, 64).expect("open 3");
            file.write_all(b"gen2").expect("write 3");
        }
        assert!(backup.exists(), "backup .1 must be created on rotation");
        assert_eq!(std::fs::metadata(&backup).expect("backup meta").len(), 72);
        assert_eq!(std::fs::read(&log).expect("active"), b"gen2");

        // Second rotation overwrites .1 (never creates .2).
        {
            let mut file = open_append_rotated(&log, 64).expect("open 4");
            file.write_all(&[b'c'; 70]).expect("write 4");
        }
        {
            let mut file = open_append_rotated(&log, 64).expect("open 5");
            file.write_all(b"gen3").expect("write 5");
        }
        assert_eq!(std::fs::read(&log).expect("active"), b"gen3");
        assert_eq!(std::fs::metadata(&backup).expect("backup meta").len(), 74);
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .expect("read_dir")
            .filter_map(Result::ok)
            .collect();
        assert_eq!(entries.len(), 2, "must keep at most 2 files (active + .1)");
    }
}
