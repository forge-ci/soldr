//! Local verdict store (soldr#3894 §5).
//!
//! ```text
//! <soldr root>/verdicts/        (or $SOLDR_VERDICT_DIR)
//!   records/<key>.json          verdicts this machine may replay
//!   spool/<key>.json            verdicts recorded this session, for an
//!                               uploader (setup-soldr's post step) to publish
//!   seen.jsonl                  every gated invocation, hit or miss, so an
//!                               uploader can predict the next run's keys
//! ```
//!
//! The store never talks to a network. Remote tiers restore records into
//! `records/` before checks run and publish `spool/` after; trust policy
//! (who may publish) belongs to them.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::record::Record;

/// Records kept by `gc`, newest first.
pub const DEFAULT_MAX_RECORDS: usize = 512;

/// `seen.jsonl` restarts beyond this size.
pub const MAX_SEEN_BYTES: u64 = 1024 * 1024;

pub const VERDICT_DIR_ENV: &str = "SOLDR_VERDICT_DIR";

#[derive(Clone, Debug)]
pub struct Store {
    root: PathBuf,
}

/// One gated invocation, appended to `seen.jsonl`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seen {
    /// The adapter, or empty for an ungated front-door run (a build, a
    /// cook, a check that could not be keyed): work a remote tier must not
    /// predict away, because it needs the toolchain and build caches.
    pub tool: String,
    /// The original (un-normalized) cargo argv, so a re-key can replay the
    /// exact invocation.
    pub args: Vec<String>,
    pub cwd: String,
    pub key: String,
    pub hit: bool,
    /// The selected environment the key used. A re-key derives with it, not
    /// with the environment of the step that predicts (soldr#3907); absent
    /// on lines from older soldr and on ungated runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
}

impl Store {
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// `$SOLDR_VERDICT_DIR`, else `<soldr root>/verdicts`.
    pub fn default_location() -> Option<Self> {
        if let Some(dir) = crate::core::EnvKey::SoldrVerdictDir
            .get_os()
            .filter(|v| !v.is_empty())
        {
            return Some(Self::at(dir));
        }
        crate::core::SoldrPaths::new()
            .ok()
            .map(|paths| Self::at(paths.root.join("verdicts")))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn records_dir(&self) -> PathBuf {
        self.root.join("records")
    }

    pub fn spool_dir(&self) -> PathBuf {
        self.root.join("spool")
    }

    pub fn seen_path(&self) -> PathBuf {
        self.root.join("seen.jsonl")
    }

    fn record_path(&self, key: &str) -> PathBuf {
        self.records_dir().join(format!("{key}.json"))
    }

    /// A valid record for `key`, if one is stored.
    pub fn lookup(&self, key: &str) -> Option<Record> {
        let text = std::fs::read_to_string(self.record_path(key)).ok()?;
        Record::parse_for(&text, key)
    }

    /// The newest stored record for `tool` that carries component digests, so
    /// a miss can explain which input(s) changed (soldr#4952).
    pub fn nearest_for_tool(&self, tool: &str) -> Option<Record> {
        self.list()
            .into_iter()
            .map(|(_, record)| record)
            .find(|record| record.tool == tool && !record.components.is_empty())
    }

    /// Store a record and spool it for upload. Atomic per file.
    pub fn put(&self, record: &Record) -> std::io::Result<()> {
        let text = serde_json::to_string(record)?;
        write_atomic(&self.record_path(&record.key), text.as_bytes())?;
        write_atomic(
            &self.spool_dir().join(format!("{}.json", record.key)),
            text.as_bytes(),
        )
    }

    /// Append one line to `seen.jsonl`. The log is a per-job prediction
    /// input, not history: past [`MAX_SEEN_BYTES`] it rotates atomically via
    /// a temp-file swap so concurrent writers never collide on `remove_file`
    /// or observe a missing file (soldr#5669 VR-01).
    pub fn note_seen(&self, seen: &Seen) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.root)?;
        let path = self.seen_path();
        let mut line = serde_json::to_string(seen)?;
        line.push('\n');
        if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_SEEN_BYTES) {
            match write_atomic(&path, line.as_bytes()) {
                Ok(()) => return Ok(()),
                // On Windows a concurrent handle without FILE_SHARE_DELETE can
                // fail MoveFileExW with PermissionDenied; degrade to append
                // instead of unlinking or dropping the record.
                Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {}
                Err(err) => return Err(err),
            }
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?
            .write_all(line.as_bytes())
    }

    /// Every stored record, newest first.
    pub fn list(&self) -> Vec<(PathBuf, Record)> {
        let Ok(entries) = std::fs::read_dir(self.records_dir()) else {
            return Vec::new();
        };
        let mut found: Vec<(std::time::SystemTime, PathBuf, Record)> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let path = entry.path();
                let key = path.file_stem()?.to_str()?.to_string();
                let text = std::fs::read_to_string(&path).ok()?;
                let record = Record::parse_for(&text, &key)?;
                let mtime = entry.metadata().ok()?.modified().ok()?;
                Some((mtime, path, record))
            })
            .collect();
        found.sort_by_key(|entry| std::cmp::Reverse(entry.0));
        found.into_iter().map(|(_, p, r)| (p, r)).collect()
    }

    /// Fast-path bounded GC for hot write paths: skips reading/parsing record
    /// files when the directory already holds at most `max` entries, and when
    /// over capacity evicts the oldest files by mtime alone (soldr#4519).
    pub fn gc_if_over_limit(&self, max: usize) -> usize {
        let Ok(entries) = std::fs::read_dir(self.records_dir()) else {
            return 0;
        };
        let mut paths: Vec<PathBuf> = entries.filter_map(Result::ok).map(|e| e.path()).collect();
        if paths.len() <= max {
            return 0;
        }
        let mut dated: Vec<(std::time::SystemTime, PathBuf)> = paths
            .drain(..)
            .map(|path| {
                let mtime = std::fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                (mtime, path)
            })
            .collect();
        dated.sort_by_key(|entry| std::cmp::Reverse(entry.0));
        let mut removed = 0;
        for (_, path) in dated.into_iter().skip(max) {
            if std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        removed
    }

    /// Keep the newest `max` records; drop the rest and any unreadable
    /// record file. Returns the number removed.
    pub fn gc(&self, max: usize) -> usize {
        let keep: std::collections::HashSet<PathBuf> =
            self.list().into_iter().take(max).map(|(p, _)| p).collect();
        let Ok(entries) = std::fs::read_dir(self.records_dir()) else {
            return 0;
        };
        let mut removed = 0;
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if !keep.contains(&path) && std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        removed
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("record path has no parent"))?;
    std::fs::create_dir_all(dir)?;
    let mut tmp = kernal_api::fs::TemporaryFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.persist(path).map_err(|err| err.error)?;
    Ok(())
}
