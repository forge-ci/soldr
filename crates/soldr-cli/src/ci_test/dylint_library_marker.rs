//! Input-keyed stage-skip marker for the `dylint-libraries` domain (soldr#2349).
//!
//! Follows the same atomic marker discipline as `dylint_cook.rs`: a hit
//! requires both a matching semantic hash marker next to the target tree and
//! the expected cdylib payload on disk.
//!
//! ## Hashed inputs
//!
//! Each lint's `src/**`, `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`,
//! and `.cargo/config.toml` (which carries `-C linker=dylint-link`), plus
//! nightly compiler identity, [`relevant_environment`] (identical to
//! `dylint_cook.rs::semantic_input_hash`), and best-effort Dylint driver
//! identity. `dylints/*/ui/**` fixtures are excluded ([`visit_semantic_files`])
//! because they are compiled by `dylint-test-*`, not the library build.
//!
//! ## Opt-in policy (soldr#3132)
//!
//! `SOLDR_DYLINT_LIBRARY_SKIP=on` enables skipping; absent or unrecognised
//! values leave it OFF ([`crate::core::flag_value`]). With zccache and the
//! UI-test cook warm, library builds take seconds, whereas skipping them pulls
//! Dylint UI-test work forward into Fresh Nextest's resident-memory peak.
//! The marker is still written on every run so opt-in hits immediately.

use crate::core::{SoldrError, SoldrPaths};
use crate::dylint_toolchain::DylintToolchainPlan;
use kernal_api::hash::Sha256Hasher;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const SCHEMA_VERSION: u32 = 2;
const MARKER_NAME: &str = ".soldr-dylint-library-marker-v2.json";
const WRAPPER_IDENTITY: &str = "soldr-ci-test-dylint-library-marker-v2";

/// `SOLDR_DYLINT_LIBRARY_SKIP=on` enables the stage skip. Absent, or any
/// value that is not a recognised soldr-owned "on" spelling, keeps the library
/// build stage running -- the default-off shape of
/// [`crate::core::flag_value`] (soldr#2740). See the module docs for why
/// this stays off (soldr#3132).
pub(crate) const SKIP_ENV_VAR: &str = "SOLDR_DYLINT_LIBRARY_SKIP";

/// Is the opt-in skip switch on? Pure, taking the raw value rather than
/// reading the process environment, so the default can be unit-tested
/// without `std::env::set_var` (which is `unsafe` and racy across the
/// parallel test threads in this binary).
pub(crate) fn skip_enabled(value: Option<&str>) -> bool {
    value.is_some_and(crate::core::flag_value)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct DylintLibraryMarker {
    schema_version: u32,
    cache_key: String,
    compiler_commit: String,
    target_directory: String,
}

/// Everything [`evaluate`] needs, gathered once by the executor
/// (`execute.rs`) so a second call never re-probes the Dylint driver.
#[derive(Debug, Clone)]
pub(crate) struct LibraryMarkerInputs {
    pub(crate) root: PathBuf,
    pub(crate) target_directory: PathBuf,
    pub(crate) toolchain: DylintToolchainPlan,
    pub(crate) driver_identity: Option<String>,
}

impl LibraryMarkerInputs {
    pub(crate) fn for_plan(
        plan: &super::model::CiTestPlan,
        toolchain: &DylintToolchainPlan,
    ) -> Self {
        Self {
            root: PathBuf::from(&plan.workspace_root),
            target_directory: PathBuf::from(&plan.dylint_target_trees.libraries),
            toolchain: toolchain.clone(),
            driver_identity: driver_identity(toolchain),
        }
    }
}

/// The result of comparing the current inputs against the marker on disk.
/// Carries the freshly computed marker so [`record`] writes exactly what was
/// checked, rather than recomputing after the six library stages have run
/// (which could silently fold in an edit made mid-run).
pub(crate) struct LibraryMarkerDecision {
    inputs: LibraryMarkerInputs,
    marker: DylintLibraryMarker,
    pub(crate) skip: bool,
}

/// Reads the opt-in switch from the process environment and delegates to
/// [`evaluate_with_skip_enabled`]. The marker is computed either way, so a
/// run with the skip off still *records* an accurate marker and a later
/// opt-in run can hit it.
pub(crate) fn evaluate(inputs: LibraryMarkerInputs) -> Result<LibraryMarkerDecision, SoldrError> {
    let raw = crate::core::EnvKey::SoldrDylintLibrarySkip.var().ok();
    evaluate_with_skip_enabled(inputs, skip_enabled(raw.as_deref()))
}

/// A skip requires ALL THREE of: the opt-in switch on
/// (`SOLDR_DYLINT_LIBRARY_SKIP=on`, default off), marker equality (inputs
/// unchanged), and the libraries target tree actually holding a built
/// `release/` payload -- a marker with no payload (a fresh checkout, or a
/// tree wiped by GC between runs) must never read as a hit.
pub(crate) fn evaluate_with_skip_enabled(
    inputs: LibraryMarkerInputs,
    skip_enabled: bool,
) -> Result<LibraryMarkerDecision, SoldrError> {
    let marker = compute_marker(&inputs)?;
    let skip = skip_enabled
        && read_marker(&marker_path(&inputs)).as_ref() == Some(&marker)
        && target_has_library_payload(&inputs.target_directory);
    if skip {
        eprintln!(
            "soldr ci-test: Dylint library marker hit; skipping the lint library build stage ({SKIP_ENV_VAR}=on is set; unset it to rebuild)"
        );
    }
    Ok(LibraryMarkerDecision {
        inputs,
        marker,
        skip,
    })
}

/// Write the marker after the library build stage has completed
/// successfully on a miss. Writes the same marker [`evaluate`] computed
/// before those stages ran, never a fresh recomputation.
pub(crate) fn record(decision: &LibraryMarkerDecision) -> Result<(), SoldrError> {
    let path = marker_path(&decision.inputs);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    write_marker(&path, &decision.marker)
}

/// Executor entry point (soldr#2349 review finding 3): builds the marker
/// inputs from the frozen plan and resolved toolchain and evaluates them,
/// so `execute.rs`'s call site is one line instead of constructing
/// [`LibraryMarkerInputs`] inline.
pub(crate) fn decide(
    plan: &super::model::CiTestPlan,
    toolchain: &DylintToolchainPlan,
) -> Result<LibraryMarkerDecision, SoldrError> {
    evaluate(LibraryMarkerInputs::for_plan(plan, toolchain))
}

/// Executor entry point for the post-stage half of the marker lifecycle
/// (soldr#2349 review finding 4): writes the marker on a miss, does nothing
/// on a hit.
///
/// Deliberately does not propagate a write error as a run failure.
/// `dylint_cook.rs::record`'s caller does propagate (`?`), because there the
/// marker write *is* the command's entire product; here it is a cache
/// side-effect of a validation run whose six library stages have already
/// succeeded by the time this runs. A missing marker only costs a rebuild
/// on the *next* `ci-test` invocation -- never a correctness risk -- so
/// failing an otherwise-green run over cache bookkeeping is the wrong
/// trade. A write failure is logged as a warning and the run's exit code is
/// left alone.
pub(crate) fn finish(decision: &LibraryMarkerDecision) {
    if decision.skip {
        return;
    }
    if let Err(error) = record(decision) {
        eprintln!(
            "warning: soldr ci-test: failed to write Dylint library marker (next run will run the lint library build stage instead of skipping): {error}"
        );
    }
}

/// Executor entry point: the skip-branch banner printed when
/// `DylintBranch::compilation_from_plan` (execute.rs) fast-forwards past the
/// lint library build stage on a marker hit. Lives beside the module's
/// other marker-hit messaging rather than inline in the executor.
pub(crate) fn announce_skip(library_stage_names: &[&str]) {
    eprintln!(
        "soldr ci-test: skipping stages [{}] (Dylint library marker hit)",
        library_stage_names.join(", ")
    );
}

fn marker_path(inputs: &LibraryMarkerInputs) -> PathBuf {
    inputs.target_directory.join(MARKER_NAME)
}

fn compute_marker(inputs: &LibraryMarkerInputs) -> Result<DylintLibraryMarker, SoldrError> {
    let mut digest = Sha256Hasher::new();
    digest.update(b"soldr-ci-test-dylint-library-marker-v2\0");
    hash_field(&mut digest, inputs.toolchain.channel.as_bytes());
    hash_field(&mut digest, inputs.toolchain.compiler_release.as_bytes());
    hash_field(&mut digest, inputs.toolchain.compiler_commit.as_bytes());
    hash_field(
        &mut digest,
        inputs
            .driver_identity
            .as_deref()
            .unwrap_or("<dylint driver unreachable>")
            .as_bytes(),
    );
    hash_field(&mut digest, semantic_input_hash(&inputs.root)?.as_bytes());
    hash_field(
        &mut digest,
        environment_input_hash(crate::core::snapshot_vars())?.as_bytes(),
    );
    hash_field(&mut digest, WRAPPER_IDENTITY.as_bytes());
    let cache_key = digest.finalize().to_hex();
    Ok(DylintLibraryMarker {
        schema_version: SCHEMA_VERSION,
        cache_key,
        compiler_commit: inputs.toolchain.compiler_commit.clone(),
        target_directory: inputs.target_directory.display().to_string(),
    })
}

fn hash_field(digest: &mut Sha256Hasher, bytes: &[u8]) {
    digest.update((bytes.len() as u64).to_le_bytes());
    digest.update(bytes);
}

/// Best-effort: the driver is expected to be reachable by the time this runs
/// (`prepare_dylint` already ensured it), but a missing/unresolvable driver
/// must never fail marker evaluation -- it only means the marker folds in a
/// fixed placeholder instead of the driver's identity, so a subsequent run
/// with a real driver misses and rebuilds rather than silently trusting a
/// stale tree.
///
/// Keyed on content, not mtime: the CI workflow restores the driver from an
/// `actions/cache` tar and may re-fetch it, which changes mtime while the
/// binary is byte-identical. A content hash costs one SHA-256 pass over a
/// single binary -- trivial next to six cdylib builds -- and keeps this
/// library marker decoupled from the driver cache's storage mechanics.
fn driver_identity(toolchain: &DylintToolchainPlan) -> Option<String> {
    let paths = SoldrPaths::new().ok()?;
    let driver_path = crate::dylint_driver::require_prebuilt_driver(toolchain, &paths).ok()?;
    hash_driver_file(&driver_path)
}

/// Extracted from [`driver_identity`] for tests: path + length + content
/// hash, deliberately no mtime, so identity is stable across a re-fetch
/// that reproduces the same bytes and changes only when the bytes do.
fn hash_driver_file(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let mut digest = Sha256Hasher::new();
    digest.update(&bytes);
    Some(format!(
        "{}|{}|{}",
        path.display(),
        bytes.len(),
        digest.finalize().to_hex()
    ))
}

/// The built-library payload lives under `<target_directory>/release/`
/// (`--profile release` in the frozen plan's library stage command).
///
/// soldr#5656: requires at least one validated compiled cdylib (`.so`/`.dylib`/`.dll`)
/// exporting `dylint_version` — never counts `.soldr-fallback-output-scrub-v1`,
/// arbitrary files, empty files, or symbol-less stub dylibs as a valid payload.
fn target_has_library_payload(target_directory: &Path) -> bool {
    fn contains_valid_cdylib(directory: &Path) -> bool {
        let Ok(entries) = std::fs::read_dir(directory) else {
            return false;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() && contains_valid_cdylib(&path) {
                return true;
            }
            let is_cdylib_ext = matches!(
                path.extension().and_then(|ext| ext.to_str()),
                Some("so" | "dylib" | "dll")
            );
            if path.is_file()
                && is_cdylib_ext
                && crate::core::ValidatedDylintLibrary::validate(&path).is_ok()
            {
                return true;
            }
        }
        false
    }
    contains_valid_cdylib(&target_directory.join("release"))
}

/// Deciding environment predicate for the Dylint library build stage.
/// Includes compiler/profile/target vars plus `PKG_CONFIG*` and Soldr sysroot
/// selection vars (`SOLDR_GNU_LINUX_SYSROOT`, `SOLDR_MUSL_LINUX_SYSROOT`,
/// soldr#5656) so environment changes never reuse a stale marker.
fn relevant_environment(vars: impl Iterator<Item = (String, String)>) -> BTreeMap<String, String> {
    let mut environment = BTreeMap::new();
    for (key, value) in vars {
        if matches!(
            key.as_str(),
            "RUSTFLAGS"
                | "CARGO_ENCODED_RUSTFLAGS"
                | "CARGO_BUILD_TARGET"
                | "SOLDR_RUSTC_WRAPPER"
                | "PKG_CONFIG"
                | "SOLDR_GNU_LINUX_SYSROOT"
                | "SOLDR_MUSL_LINUX_SYSROOT"
        ) || key.starts_with("CARGO_PROFILE_")
            || key.starts_with("CARGO_TARGET_")
            || key.starts_with("PKG_CONFIG_")
            || key.starts_with("HOST_PKG_CONFIG_")
        {
            environment.insert(key, value);
        }
    }
    environment
}

fn environment_input_hash(
    vars: impl Iterator<Item = (String, String)>,
) -> Result<String, SoldrError> {
    let environment = relevant_environment(vars);
    let mut digest = Sha256Hasher::new();
    hash_field(
        &mut digest,
        &serde_json::to_vec(&environment).map_err(|error| {
            SoldrError::Other(format!(
                "soldr ci-test: Dylint library marker environment encoding failed: {error}"
            ))
        })?,
    );
    Ok(digest.finalize().to_hex())
}

fn semantic_input_hash(root: &Path) -> Result<String, SoldrError> {
    let mut entries = BTreeMap::<crate::core::WorkspaceRelPath, Vec<u8>>::new();
    visit_semantic_files(root, &mut |path, bytes| {
        // soldr#5600: reject paths outside `root` or invalid/non-UTF-8/
        // literal-backslash relative paths instead of silently dropping inputs
        // or colliding through lossy conversion.
        let stripped = path.strip_prefix(root).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "soldr ci-test: Dylint input {} escapes workspace root {}",
                    path.display(),
                    root.display()
                ),
            )
        })?;
        let rel = crate::core::WorkspaceRelPath::parse(stripped).map_err(|error| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "soldr ci-test: non-portable Dylint input path {}: {error}",
                    path.display()
                ),
            )
        })?;
        entries.insert(rel, bytes.to_vec());
        Ok(())
    })?;
    let mut digest = Sha256Hasher::new();
    for (path, bytes) in entries {
        hash_field(&mut digest, path.as_portable_str().as_bytes());
        hash_field(&mut digest, &bytes);
    }
    Ok(digest.finalize().to_hex())
}

/// Walks `dylints/<lint>/**` for every declared lint, deterministically
/// (lint directories are sorted before iteration; the final ordering is
/// owned by the `BTreeMap` in [`semantic_input_hash`] regardless). Only
/// `src/**`, plus a fixed set of per-lint top-level files, are visited:
///
/// * `src/**` -- the compiled cdylib sources.
/// * `Cargo.toml`, `Cargo.lock` -- dependency/version identity. `Cargo.lock`
///   in particular is a known blind spot in the current `actions/cache` key.
/// * `rust-toolchain.toml` -- the pinned nightly for this one lint.
/// * `.cargo/config.toml` (and the extensionless `.cargo/config`) -- carries
///   `-C linker=dylint-link`; also missing from the current cache key.
///
/// `dylints/*/ui/**` is intentionally never visited: those are UI-test
/// fixtures consumed by the separate `dylint-test-*` stages and do not affect
/// the built library, so a change there must not invalidate this marker.
/// `target/` under each lint (local build output) is likewise never visited
/// because nothing here descends into it.
type SemanticFileVisitor<'a> = dyn FnMut(&Path, &[u8]) -> Result<(), SoldrError> + 'a;

fn visit_semantic_files(
    root: &Path,
    callback: &mut SemanticFileVisitor<'_>,
) -> Result<(), SoldrError> {
    let dylints_dir = root.join("dylints");
    let mut lint_dirs: Vec<PathBuf> = match std::fs::read_dir(&dylints_dir) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .map(|entry| entry.path())
            .collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => {
            return Err(SoldrError::Other(format!(
                "soldr ci-test: cannot read {}: {error}",
                dylints_dir.display()
            )))
        }
    };
    lint_dirs.sort();
    for lint_dir in lint_dirs {
        for name in ["Cargo.toml", "Cargo.lock", "rust-toolchain.toml"] {
            include_file(&lint_dir.join(name), callback)?;
        }
        for name in ["config.toml", "config"] {
            include_file(&lint_dir.join(".cargo").join(name), callback)?;
        }
        let src_dir = lint_dir.join("src");
        if src_dir.is_dir() {
            visit_directory_recursive(&src_dir, callback)?;
        }
    }
    Ok(())
}

fn include_file(path: &Path, callback: &mut SemanticFileVisitor<'_>) -> Result<(), SoldrError> {
    match std::fs::read(path) {
        Ok(bytes) => callback(path, &bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(SoldrError::Other(format!(
            "soldr ci-test: cannot read {}: {error}",
            path.display()
        ))),
    }
}

fn visit_directory_recursive(
    directory: &Path,
    callback: &mut SemanticFileVisitor<'_>,
) -> Result<(), SoldrError> {
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            visit_directory_recursive(&path, callback)?;
        } else if kind.is_file() {
            let bytes = std::fs::read(&path)?;
            callback(&path, &bytes)?;
        }
    }
    Ok(())
}

fn read_marker(path: &Path) -> Option<DylintLibraryMarker> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn write_marker(path: &Path, marker: &DylintLibraryMarker) -> Result<(), SoldrError> {
    let bytes = serde_json::to_vec(marker).map_err(|error| {
        SoldrError::Other(format!(
            "soldr ci-test: Dylint library marker encoding failed: {error}"
        ))
    })?;
    let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&temporary, bytes)?;
    replace_marker_file(&temporary, path, |from, to| std::fs::rename(from, to))?;
    Ok(())
}

/// Same remove-then-rename fallback as `dylint_cook.rs::replace_marker_file`:
/// Windows `rename` does not replace an existing destination.
fn replace_marker_file(
    temporary: &Path,
    path: &Path,
    mut rename: impl FnMut(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    if let Err(error) = rename(temporary, path) {
        if path.exists() {
            std::fs::remove_file(path)?;
            rename(temporary, path)?;
        } else {
            return Err(error);
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "dylint_library_marker_tests.rs"]
mod tests;
