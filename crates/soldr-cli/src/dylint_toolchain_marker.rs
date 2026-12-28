//! Publication and loading of the prepared Dylint toolchain marker.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::{
    non_empty_env, DylintToolchainPlan, NightlyIdentity, DEFAULT_PREPARE_TTL,
    PREPARE_MARKER_SCHEMA, REQUIRED_COMPONENTS,
};
use crate::core::{SoldrError, SoldrPaths};

pub(super) fn prepare_ttl() -> Duration {
    non_empty_env(crate::core::EnvKey::SoldrDylintPrepareTtlSecs)
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_PREPARE_TTL)
}

/// Production entry point for the warm-path marker lookup.
pub(super) fn load_prepared_marker(version: &str) -> Option<DylintToolchainPlan> {
    let base_dir = SoldrPaths::new().ok()?.root;
    let rustup_home = crate::dylint_rustup_home::dylint_rustup_home().ok()?;
    load_prepared_marker_from(
        &base_dir,
        &rustup_home,
        version,
        prepare_ttl(),
        SystemTime::now(),
    )
}

/// Testable core of the warm-path marker lookup.
pub(super) fn load_prepared_marker_from(
    base_dir: &Path,
    rustup_home: &Path,
    version: &str,
    ttl: Duration,
    now: SystemTime,
) -> Option<DylintToolchainPlan> {
    if ttl.is_zero() {
        return None;
    }
    let path = prepared_marker_path(base_dir, version);
    let metadata = std::fs::metadata(&path).ok()?;
    let modified = metadata.modified().ok()?;
    let age = now.duration_since(modified).ok()?;
    if age > ttl {
        return None;
    }
    let contents = std::fs::read_to_string(&path).ok()?;
    let plan = parse_marker_identity(contents.lines().next()?)?;
    if !crate::dylint_toolchain_readiness::required_components_ready_on_disk(
        rustup_home,
        &plan.channel,
        REQUIRED_COMPONENTS,
    ) {
        return None;
    }
    Some(plan)
}

/// Parse `<channel>|<rustc_release>|<commit_hash>` back into a plan.
pub(super) fn parse_marker_identity(line: &str) -> Option<DylintToolchainPlan> {
    let mut parts = line.splitn(3, '|');
    let channel = parts.next()?.to_string();
    let compiler_release = parts.next()?.to_string();
    let compiler_commit = parts.next()?.to_string();
    if parts.next().is_some() || channel.is_empty() {
        return None;
    }
    let identity =
        NightlyIdentity::from_observed(&channel, compiler_release, compiler_commit).ok()?;
    Some(DylintToolchainPlan::identity(
        channel,
        identity.rustc_release,
        identity.rustc_commit_hash,
    ))
}

/// `<soldr_root>/dylint/prepared/<PREPARE_MARKER_SCHEMA>/<sanitized version>.identity`
pub(super) fn prepared_marker_path(base_dir: &Path, version: &str) -> PathBuf {
    base_dir
        .join("dylint")
        .join("prepared")
        .join(PREPARE_MARKER_SCHEMA)
        .join(format!("{}.identity", sanitize_marker_key(version)))
}

/// Replace any character that is not filesystem-safe across every
/// soldr-supported host with `_`. `version` is normally a plain
/// `major.minor` string, but this also tolerates an explicit channel
/// string being threaded through in the future without risking path
/// traversal or reserved-character issues on Windows.
pub(super) fn sanitize_marker_key(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Production entry point for persisting the warm-path marker after a
/// successful cold-path prepare. Best-effort by contract — callers must
/// not fail the run on a write error, only log it.
pub(super) fn write_prepared_marker(
    version: &str,
    plan: &DylintToolchainPlan,
    preserve_existing: bool,
) -> Result<(), SoldrError> {
    let base_dir = SoldrPaths::new()?.root;
    write_prepared_marker_at(&base_dir, version, plan, preserve_existing)
}

pub(super) fn write_prepared_marker_at(
    base_dir: &Path,
    version: &str,
    plan: &DylintToolchainPlan,
    preserve_existing: bool,
) -> Result<(), SoldrError> {
    use std::io::Write as _;

    let path = prepared_marker_path(base_dir, version);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let contents = format!("{}\n", plan.cache_identity());
    if preserve_existing {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(mut file) => file.write_all(contents.as_bytes())?,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    } else {
        std::fs::write(path, contents)?;
    }
    Ok(())
}
