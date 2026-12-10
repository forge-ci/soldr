//! Typed skip reasons for Cargo `target/` garbage collection (soldr#3978,
//! soldr#4489 Spec §5).
//!
//! Every target directory skipped during `soldr gc`, `soldr gc purge`,
//! `soldr gc list`, `soldr gc status`, or background auto-GC carries one of
//! these typed reasons alongside its human-readable detail string so summary
//! lines and JSON payloads never report opaque skip counts.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

/// Typed reason a registered `target/` directory was skipped by GC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GcSkipReason {
    /// Effective age is below the active `older_than` threshold.
    Young,
    /// On-disk size is below the active `larger_than` threshold.
    Small,
    /// Protected by a `.soldr-gc-pin` marker in the target or workspace root.
    Pinned,
    /// Workspace `Cargo.lock` was modified within the staleness window.
    RecentCargoLock,
    /// An active Cargo build lock (`.cargo-lock`) is held or failed closed.
    ActiveLease,
    /// Path sits outside every configured `gc.allowlist_roots` entry.
    OutsideAllowlist,
    /// Directory lacks Cargo target markers (`CACHEDIR.TAG`, `debug/`, etc.).
    NotTargetDir,
    /// Registered path no longer exists on disk.
    Missing,
    /// Entry has a taxonomy kind not eligible for this purge pass.
    UnknownKind,
    /// Fallback for any other unclassified guard outcome.
    Unknown,
}

impl GcSkipReason {
    /// Stable snake_case identifier emitted in human summaries and JSON output.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Young => "young",
            Self::Small => "small",
            Self::Pinned => "pinned",
            Self::RecentCargoLock => "recent_cargo_lock",
            Self::ActiveLease => "active_lease",
            Self::OutsideAllowlist => "outside_allowlist",
            Self::NotTargetDir => "not_target_dir",
            Self::Missing => "missing",
            Self::UnknownKind => "unknown_kind",
            Self::Unknown => "unknown",
        }
    }
}

impl fmt::Display for GcSkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Group skip reasons deterministically: highest count first, then reason
/// name ascending so summary lines stay stable across runs.
pub fn group_skip_reasons<I>(reasons: I) -> Vec<(GcSkipReason, usize)>
where
    I: IntoIterator<Item = GcSkipReason>,
{
    let mut counts: BTreeMap<GcSkipReason, usize> = BTreeMap::new();
    for reason in reasons {
        *counts.entry(reason).or_insert(0) += 1;
    }
    let mut grouped: Vec<(GcSkipReason, usize)> = counts.into_iter().collect();
    grouped.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.as_str().cmp(b.0.as_str())));
    grouped
}

/// Group skip reasons into a stable map keyed by snake_case reason name for
/// JSON payloads.
pub fn skip_reason_counts_map<I>(reasons: I) -> BTreeMap<String, usize>
where
    I: IntoIterator<Item = GcSkipReason>,
{
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for reason in reasons {
        *counts.entry(reason.as_str().to_string()).or_insert(0) += 1;
    }
    counts
}

/// Format grouped skip reasons as `"young=82, pinned=4, active_lease=2"`.
pub fn format_skip_reason_breakdown(counts: &[(GcSkipReason, usize)]) -> String {
    counts
        .iter()
        .map(|(reason, count)| format!("{}={count}", reason.as_str()))
        .collect::<Vec<_>>()
        .join(", ")
}
