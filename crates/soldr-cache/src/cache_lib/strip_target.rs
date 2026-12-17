//! Strip cargo-recreatable noise from a cargo `target/` directory.
//!
//! Complement to [`super::prune_target`]: where `prune_target` deletes
//! orphan hash-suffixed siblings, this module removes whole categories
//! of files that cargo can rebuild cheaply from cached artifacts. The
//! intent is to shrink a `target/` snapshot before it is tarred up for
//! transport across CI runners, so the rehydrate ships dramatically
//! fewer bytes.
//!
//! Every rule is opt-in. Default `StripTargetOptions::none()` produces
//! a no-op walk. Callers select rules explicitly.
//!
//! Categories
//! ----------
//!
//! - **Large build-script stderr** (`target/<profile>/build/*/stderr` in the
//!   legacy layout and `target/<profile>/build/<pkg>/<hash>/run/stderr` in
//!   Cargo's `build-dir` layout, above [`STDERR_KEEP_BELOW_BYTES`]). Crates
//!   like `ring`, `bindgen`, `aws-lc-sys` dump tens of MB of inline-asm
//!   logspam here. Cargo never reads it. Files below the threshold are
//!   preserved so a human can still grep them.
//! - **Build-script-build binaries** (`target/<profile>/build/*/build-script-build*`
//!   in the legacy layout, `target/<profile>/build/<pkg>/<hash>/out/build_script_*`
//!   in Cargo's `build-dir` layout, and their `.exe`/`.pdb`/`.dSYM` siblings;
//!   soldr#4910). Cargo recompiles these from cached `.rlib`s in seconds.
//! - **Profile subdirs** (`target/<profile>/{examples,doc,tests}/`).
//!   Useful for local dev, dead weight for CI cache archives.
//! - **Debug sidecars** (`.dwo`, `.pdb`, `.dSYM/` under
//!   `target/<profile>/deps/`). Cargo regenerates these on the next
//!   build that asks for debuginfo.
//! - **Incremental dirs** (`target/<profile>/incremental/`). Cargo's
//!   incremental compilation state. Tied to specific source files;
//!   downstream builds against different sources discard it anyway.
//!   Safe to drop from snapshot tarballs (cook output, CI caches).
//! - **Stub binaries** (top-level executables at `target/<profile>/`).
//!   Cargo-chef builds a synthetic stub project whose executable lands
//!   here; the downstream user's real binary has a different name and
//!   this artifact is dead weight in a cook tarball. Use sparingly:
//!   only enable in contexts where you know the only top-level
//!   binary is the stub (e.g. cook output).
//!
//! Before scanning or deleting, this module probes and holds every
//! `.cargo-lock` sentinel under `target_dir` via [`super::cargo_lock::probe`]
//! (soldr#4487) so stripping can never race a live Cargo build.

use std::{
    fs,
    path::{Path, PathBuf},
};
use thiserror::Error;

/// Build-script `stderr` files **strictly larger** than this many bytes
/// are eligible for stripping. The threshold (128 KiB) keeps small
/// "no warnings" stubs around for grep-debuggability.
pub const STDERR_KEEP_BELOW_BYTES: u64 = 128 * 1024;

/// Top-level profile subdir names that the
/// `strip_examples_doc_tests` rule clears wholesale.
pub const EXAMPLES_DOC_TESTS_SUBDIRS: &[&str] = &["examples", "doc", "tests"];

#[derive(Debug, Error)]
pub enum StripError {
    #[error("active cargo lock at {path}; refusing to strip")]
    ActiveCargoLock { path: PathBuf },
    #[error("io error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

#[derive(Debug, Clone)]
#[expect(clippy::struct_excessive_bools, reason = "baseline, soldr#5136")]
pub struct StripTargetOptions {
    /// Path to a cargo `target/` directory to scan. Subdirectories
    /// matching profile-shaped layouts (`target/<profile>/`) are
    /// walked; everything else is left alone.
    pub target_dir: PathBuf,
    /// When `true`, no entries are deleted. The returned report still
    /// describes the would-be action.
    pub dry_run: bool,
    /// Strip build-script `stderr` files larger than
    /// [`STDERR_KEEP_BELOW_BYTES`].
    pub strip_large_stderr: bool,
    /// Strip `build-script-build*` binaries and their `.pdb` siblings.
    pub strip_build_script_binaries: bool,
    /// Strip `examples/`, `doc/`, `tests/` profile subdirs.
    pub strip_examples_doc_tests: bool,
    /// Strip `.dwo`, `.pdb`, `.dSYM/` debug sidecars under
    /// `target/<profile>/deps/`.
    pub strip_debug_sidecars: bool,
    /// Strip `target/<profile>/incremental/` entirely. Cargo's
    /// incremental cache is invalidated by downstream source changes,
    /// so it has no value in a snapshot tarball.
    pub strip_incremental: bool,
    /// Strip top-level executable files at `target/<profile>/<name>`
    /// (and their `.pdb`/`.dSYM/` siblings). Only safe in contexts
    /// where the only top-level binary is a synthetic stub — e.g.
    /// `soldr cook` output, where cargo-chef builds an `app`-style
    /// stub project but the downstream consumer's real binary has a
    /// different name.
    pub strip_stub_binaries: bool,
}

impl StripTargetOptions {
    /// All rules off — dry-run by default. Use this and flip the
    /// rules you want; mirrors `PruneTargetOptions::new`.
    pub fn none(target_dir: PathBuf) -> Self {
        Self {
            target_dir,
            dry_run: true,
            strip_large_stderr: false,
            strip_build_script_binaries: false,
            strip_examples_doc_tests: false,
            strip_debug_sidecars: false,
            strip_incremental: false,
            strip_stub_binaries: false,
        }
    }

    /// Every legacy rule on; dry-run by default. The CI-profile preset
    /// for `cache trim-target`.
    ///
    /// `strip_incremental` and `strip_stub_binaries` are intentionally
    /// left off here. The incremental rule is functionally covered by
    /// the inline `remove_incremental_dirs` call inside the
    /// `cache trim-target` pipeline, and stub-binary stripping is only
    /// safe in cook-output contexts; callers that know either
    /// invariant enable them explicitly.
    pub fn all(target_dir: PathBuf) -> Self {
        Self {
            target_dir,
            dry_run: true,
            strip_large_stderr: true,
            strip_build_script_binaries: true,
            strip_examples_doc_tests: true,
            strip_debug_sidecars: true,
            strip_incremental: false,
            strip_stub_binaries: false,
        }
    }

    /// Preset for `soldr cook` post-build trim (issue #459). Strips
    /// cargo-recreatable noise that does not participate in dependency
    /// freshness — incremental state, the synthetic stub binary, large stderr
    /// blobs, debug sidecars, and the per-profile `examples/`, `doc/`, `tests/`
    /// subdirs. Build-script executables are deliberately retained: Cargo
    /// requires them as part of a fully rematerialized dependency closure.
    ///
    /// Dry-run defaults to `false` because the caller is `cook` —
    /// the trim is part of the cook contract, not a manual audit.
    pub fn cook(target_dir: PathBuf) -> Self {
        Self {
            target_dir,
            dry_run: false,
            strip_large_stderr: true,
            strip_build_script_binaries: false,
            strip_examples_doc_tests: true,
            strip_debug_sidecars: true,
            strip_incremental: true,
            strip_stub_binaries: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StripCategory {
    LargeStderr,
    BuildScriptBinary,
    ExamplesDocTests,
    DebugSidecar,
    IncrementalDir,
    StubBinary,
}

impl From<StripCategory> for &'static str {
    fn from(category: StripCategory) -> Self {
        match category {
            StripCategory::LargeStderr => "large_stderr",
            StripCategory::BuildScriptBinary => "build_script_binary",
            StripCategory::ExamplesDocTests => "examples_doc_tests",
            StripCategory::DebugSidecar => "debug_sidecar",
            StripCategory::IncrementalDir => "incremental_dir",
            StripCategory::StubBinary => "stub_binary",
        }
    }
}

impl From<&StripCategory> for &'static str {
    fn from(category: &StripCategory) -> Self {
        (*category).into()
    }
}

impl StripCategory {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

#[derive(Debug, Clone)]
pub struct StripEntry {
    pub path: PathBuf,
    pub category: StripCategory,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Default)]
pub struct StripReport {
    /// Number of profile dirs walked.
    pub profiles_scanned: usize,
    /// Number of entries deleted (or that would be deleted in dry-run).
    pub deleted: usize,
    /// Bytes reclaimed (or reclaimable) by the deletions.
    pub reclaimed_bytes: u64,
    /// Every entry the scan classified for deletion, in walk order.
    pub entries: Vec<StripEntry>,
}

/// Walk a cargo `target/` directory and strip the categories enabled
/// in `opts`.
///
/// Idempotent: a second run on the same directory finds nothing because
/// the targeted files no longer exist.
pub fn strip_target(opts: &StripTargetOptions) -> Result<StripReport, StripError> {
    let target_dir = &opts.target_dir;
    let metadata = fs::metadata(target_dir).map_err(|source| StripError::Io {
        path: target_dir.clone(),
        source,
    })?;
    if !metadata.is_dir() {
        return Err(StripError::Io {
            path: target_dir.clone(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "strip-target requires a directory",
            ),
        });
    }

    // soldr#4487: enforce `.cargo-lock` OS flock liveness (including nested
    // `<target>/<triple>/<profile>/.cargo-lock`) inside `strip_target` itself
    // and hold the guard across all deletions so no caller can race a live build.
    let _cargo_locks =
        match super::cargo_lock::probe(target_dir).map_err(|source| StripError::Io {
            path: target_dir.clone(),
            source,
        })? {
            super::cargo_lock::CargoLockProbe::Idle(guard) => guard,
            super::cargo_lock::CargoLockProbe::Active(path) => {
                return Err(StripError::ActiveCargoLock { path });
            }
        };

    let profiles = read_profile_dirs(target_dir).map_err(|source| StripError::Io {
        path: target_dir.clone(),
        source,
    })?;

    let mut entries: Vec<StripEntry> = Vec::new();
    let mut profiles_scanned = 0usize;

    for profile in &profiles {
        profiles_scanned += 1;
        if opts.strip_large_stderr || opts.strip_build_script_binaries {
            collect_build_subdir(profile, opts, &mut entries)?;
        }
        if opts.strip_examples_doc_tests {
            collect_profile_subdirs(profile, EXAMPLES_DOC_TESTS_SUBDIRS, &mut entries)?;
        }
        if opts.strip_debug_sidecars {
            collect_debug_sidecars_under_deps(profile, &mut entries)?;
        }
        if opts.strip_incremental {
            collect_incremental_dir(profile, &mut entries)?;
        }
        if opts.strip_stub_binaries {
            collect_stub_binaries(profile, &mut entries)?;
        }
    }

    let mut report = StripReport {
        profiles_scanned,
        ..StripReport::default()
    };

    if !opts.dry_run {
        for entry in &entries {
            delete_entry(&entry.path).map_err(|source| StripError::Io {
                path: entry.path.clone(),
                source,
            })?;
        }
    }

    report.deleted = entries.len();
    for entry in &entries {
        report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(entry.size_bytes);
    }
    report.entries = entries;
    Ok(report)
}

/// Enumerate `target/<profile>/` dirs. Skips dotted entries
/// (`.fingerprint` is one of cargo's own state dirs at the top level,
/// not a profile).
fn read_profile_dirs(target_dir: &Path) -> Result<Vec<PathBuf>, std::io::Error> {
    let mut out = Vec::new();
    let read = match fs::read_dir(target_dir) {
        Ok(it) => it,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(err) => return Err(err),
    };
    for entry in read.flatten() {
        let ft = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        if !ft.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(|s| s.to_string()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        out.push(entry.path());
    }
    Ok(out)
}

fn collect_build_subdir(
    profile: &Path,
    opts: &StripTargetOptions,
    entries: &mut Vec<StripEntry>,
) -> Result<(), StripError> {
    let build = profile.join("build");
    let read = match fs::read_dir(&build) {
        Ok(it) => it,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(StripError::Io {
                path: build,
                source,
            })
        }
    };
    for unit in read.flatten() {
        let unit_path = unit.path();
        if !unit.file_type().map(|ft| ft.is_dir()).unwrap_or(false) {
            continue;
        }
        collect_build_unit(&unit_path, opts, entries);
    }
    Ok(())
}

fn collect_build_unit(unit_path: &Path, opts: &StripTargetOptions, entries: &mut Vec<StripEntry>) {
    let Ok(unit_read) = fs::read_dir(unit_path) else {
        return;
    };
    for child in unit_read.flatten() {
        let child_path = child.path();
        let Some(name) = child_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let is_dir = child.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
        if is_dir {
            // Cargo build-dir layout (`target/<profile>/build/<pkg>/<hash>/{out,run}`;
            // soldr#4910): `unit_path` is `<pkg>` and `child_path` is `<hash>`.
            // Legacy layout also has `out/` directly under `<pkg>-<hash>/`,
            // which holds generated `OUT_DIR` files and never has `out/` or
            // `run/` children unless it is a `<hash>` unit dir.
            if name != "out" {
                collect_build_dir_hash_unit(&child_path, opts, entries);
            }
            continue;
        }
        maybe_push_build_stderr(&child_path, name, opts, entries);
        maybe_push_build_script_entry(&child_path, name, false, opts, entries);
    }
}

fn collect_build_dir_hash_unit(
    hash_dir: &Path,
    opts: &StripTargetOptions,
    entries: &mut Vec<StripEntry>,
) {
    if opts.strip_large_stderr {
        let stderr = hash_dir.join("run").join("stderr");
        if stderr.is_file() {
            maybe_push_build_stderr(&stderr, "stderr", opts, entries);
        }
    }
    if opts.strip_build_script_binaries {
        let out_dir = hash_dir.join("out");
        if let Ok(out_read) = fs::read_dir(&out_dir) {
            for item in out_read.flatten() {
                let item_path = item.path();
                let Some(name) = item_path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                let is_dir = item.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
                maybe_push_build_script_entry(&item_path, name, is_dir, opts, entries);
            }
        }
    }
}

fn maybe_push_build_stderr(
    path: &Path,
    name: &str,
    opts: &StripTargetOptions,
    entries: &mut Vec<StripEntry>,
) {
    if opts.strip_large_stderr && name == "stderr" {
        let len = file_len(path).unwrap_or(0);
        if len > STDERR_KEEP_BELOW_BYTES {
            entries.push(StripEntry {
                path: path.to_path_buf(),
                category: StripCategory::LargeStderr,
                size_bytes: len,
            });
        }
    }
}

fn maybe_push_build_script_entry(
    path: &Path,
    name: &str,
    is_dir: bool,
    opts: &StripTargetOptions,
    entries: &mut Vec<StripEntry>,
) {
    if !opts.strip_build_script_binaries || !is_build_script_binary(name) {
        return;
    }
    if is_dir && !name.ends_with(".dSYM") {
        return;
    }
    let len = if is_dir {
        directory_size(path)
    } else {
        file_len(path).unwrap_or(0)
    };
    entries.push(StripEntry {
        path: path.to_path_buf(),
        category: StripCategory::BuildScriptBinary,
        size_bytes: len,
    });
}

/// Matches Cargo compiled build-script binary artifacts (and their `.exe`,
/// `.pdb`, `.d`, `.dSYM` siblings) in both the legacy layout
/// (`build-script-build*`) and Cargo's `build-dir` layout (`build_script_*`,
/// including `build_script_build` and custom `build_script_<name>`; soldr#4910).
pub fn is_build_script_binary(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    stem == "build-script-build"
        || stem.starts_with("build-script-build-")
        || stem
            .strip_prefix("build_script_")
            .is_some_and(|rest| !rest.is_empty())
}

fn collect_profile_subdirs(
    profile: &Path,
    subdirs: &[&str],
    entries: &mut Vec<StripEntry>,
) -> Result<(), StripError> {
    for sub in subdirs {
        let path = profile.join(sub);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(source) => return Err(StripError::Io { path, source }),
        };
        if !metadata.is_dir() {
            continue;
        }
        let size = directory_size(&path);
        entries.push(StripEntry {
            path,
            category: StripCategory::ExamplesDocTests,
            size_bytes: size,
        });
    }
    Ok(())
}

fn collect_debug_sidecars_under_deps(
    profile: &Path,
    entries: &mut Vec<StripEntry>,
) -> Result<(), StripError> {
    let deps = profile.join("deps");
    let read = match fs::read_dir(&deps) {
        Ok(it) => it,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(StripError::Io { path: deps, source }),
    };
    for entry in read.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let ft = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        if ft.is_dir() {
            if name.ends_with(".dSYM") {
                let size = directory_size(&path);
                entries.push(StripEntry {
                    path,
                    category: StripCategory::DebugSidecar,
                    size_bytes: size,
                });
            }
            continue;
        }
        if name.ends_with(".dwo") || name.ends_with(".pdb") {
            let size = file_len(&path).unwrap_or(0);
            entries.push(StripEntry {
                path,
                category: StripCategory::DebugSidecar,
                size_bytes: size,
            });
        }
    }
    Ok(())
}

fn collect_incremental_dir(
    profile: &Path,
    entries: &mut Vec<StripEntry>,
) -> Result<(), StripError> {
    let path = profile.join("incremental");
    let metadata = match fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(source) => return Err(StripError::Io { path, source }),
    };
    if !metadata.is_dir() {
        return Ok(());
    }
    let size = directory_size(&path);
    entries.push(StripEntry {
        path,
        category: StripCategory::IncrementalDir,
        size_bytes: size,
    });
    Ok(())
}

fn collect_stub_binaries(profile: &Path, entries: &mut Vec<StripEntry>) -> Result<(), StripError> {
    // The synthetic stub binary cargo-chef produces lives at the
    // top of `target/<profile>/<name>(.exe)`, alongside `.pdb` and
    // `.dSYM/` debug siblings. Cargo's own state files start with
    // `.` (e.g. `.fingerprint`, `.cargo-lock`) and the deps/build
    // siblings are directories — so we only delete *files* at the
    // profile root, plus `.dSYM/` dirs (Apple debuginfo bundles).
    let read = match fs::read_dir(profile) {
        Ok(it) => it,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(StripError::Io {
                path: profile.to_path_buf(),
                source,
            })
        }
    };
    for entry in read.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let ft = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        if ft.is_dir() {
            if name.ends_with(".dSYM") {
                let size = directory_size(&path);
                entries.push(StripEntry {
                    path,
                    category: StripCategory::StubBinary,
                    size_bytes: size,
                });
            }
            continue;
        }
        if !ft.is_file() {
            continue;
        }
        let size = file_len(&path).unwrap_or(0);
        entries.push(StripEntry {
            path,
            category: StripCategory::StubBinary,
            size_bytes: size,
        });
    }
    Ok(())
}

fn file_len(path: &Path) -> Option<u64> {
    fs::metadata(path).ok().map(|m| m.len())
}

fn directory_size(path: &Path) -> u64 {
    let mut total: u64 = 0;
    let mut stack: Vec<PathBuf> = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let read = match fs::read_dir(&dir) {
            Ok(it) => it,
            Err(_) => continue,
        };
        for entry in read.flatten() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.is_dir() {
                stack.push(entry.path());
            } else if metadata.is_file() {
                total = total.saturating_add(metadata.len());
            }
        }
    }
    total
}

fn delete_entry(path: &Path) -> Result<(), std::io::Error> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if metadata.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

#[cfg(test)]
#[path = "strip_target_tests.rs"]
mod tests;
