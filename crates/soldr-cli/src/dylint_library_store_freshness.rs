//! Source-content-digest freshness guard for shared Dylint library build trees
//! (soldr#5642).
//!
//! Sibling worktrees sharing a closure store (`~/.soldr/dylint/libraries/<key>`)
//! alias `<crate>-<16-hex>` onto one canonical `<crate>/` target directory so
//! they reuse the ~255 MiB dependency graph (soldr#5243). Because Cargo records
//! package-root-relative source paths in `dep-lib-<crate>` and compares their
//! mtimes against `invoked.timestamp`, a worktree with older checkout mtimes
//! would silently reuse a newer sibling worktree's compiled `.so` unless stale
//! crate-scoped fingerprints and outputs are invalidated when source bytes
//! differ.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use kernal_api::hash::Sha256Hasher;

use super::hash_input;

const SOURCE_DIGEST_PREFIX: &str = ".soldr-source-digest-";
const SOURCE_DIGEST_DOMAIN: &[u8] = b"soldr-dylint-library-source-v1\0";
const MAX_PATH_DEP_DEPTH: usize = 8;

pub(super) fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_dir() && !crate::platform::fs::links::is_link_or_reparse(&meta))
}

/// Outcome of checking a target directory against a lint library's current
/// source tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReconcileOutcome {
    /// Target directory already matches the current source content digest.
    Fresh,
    /// Recorded digest was missing or differed; stale crate outputs and
    /// fingerprints were removed so Cargo rebuilds cleanly.
    Invalidated,
    /// Target directory was absent, not a real directory, or did not match the
    /// manifest being built.
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct LibraryCrateNames {
    pkg_name: String,
    lib_name: String,
}

impl LibraryCrateNames {
    fn dir_variants(&self) -> Vec<String> {
        let mut names = BTreeSet::new();
        names.insert(self.pkg_name.clone());
        names.insert(self.pkg_name.replace('-', "_"));
        names.insert(self.pkg_name.replace('_', "-"));
        names.insert(self.lib_name.clone());
        names.into_iter().collect()
    }
}

struct LibrarySourceIdentity {
    root: LibraryCrateNames,
    path_deps: Vec<LibraryCrateNames>,
    digest: String,
}

/// Reconcile every declared lint library's target directories inside `store`
/// before a publishing (`!skip_build`) Dylint invocation runs, returning
/// pending post-build freshness stamps for invalidated or not-yet-created
/// target directories (LINT-03, LINT-04, LINT-06 / soldr#5767).
pub(super) fn reconcile_store_libraries(
    store: &Path,
    libraries: &[PathBuf],
    channel: &str,
    host_triple: &str,
) -> Vec<PendingFreshnessStamp> {
    let channel = super::normalize_store_channel(channel, host_triple);
    let shared_dir = store.join(super::SHARED_TARGET_DIR);
    let legacy_dir = store.join(format!("{channel}-{host_triple}"));
    let real_variant_dirs: Vec<PathBuf> = std::fs::read_dir(store)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            is_real_dir(path)
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(crate::cache_lib::dylint_libraries_gc::variant_crate_name)
                    .is_some()
        })
        .collect();

    let mut pending = Vec::new();
    for library_dir in libraries {
        let Some(identity) = compute_source_identity(library_dir) else {
            continue;
        };
        let mut candidates = BTreeSet::new();
        candidates.insert(shared_dir.clone());
        candidates.insert(store.join(&identity.root.pkg_name));
        candidates.insert(store.join(&identity.root.lib_name));
        candidates.insert(legacy_dir.clone());
        for variant_dir in &real_variant_dirs {
            if let Some(crate_name) = variant_dir
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(crate::cache_lib::dylint_libraries_gc::variant_crate_name)
            {
                let norm = crate_name.replace('-', "_");
                if norm == identity.root.pkg_name.replace('-', "_")
                    || norm == identity.root.lib_name.replace('-', "_")
                {
                    candidates.insert(variant_dir.clone());
                }
            }
        }
        for target_dir in candidates {
            let needs_stamp = if is_real_dir(&target_dir) {
                reconcile_target_dir(&target_dir, &identity) == ReconcileOutcome::Invalidated
            } else {
                std::fs::symlink_metadata(&target_dir).is_err()
            };
            if needs_stamp {
                pending.push(PendingFreshnessStamp {
                    target_dir,
                    pkg_name: identity.root.pkg_name.clone(),
                    lib_name: identity.root.lib_name.clone(),
                    digest: identity.digest.clone(),
                });
            }
        }
    }
    pending
}

/// Post-build freshness stamp recorded during pre-build reconciliation and
/// committed ONLY after Cargo succeeds and a built `.so`/`.dylib`/`.dll`
/// artifact is verified present (soldr#5667).
#[derive(Debug, Clone)]
pub(super) struct PendingFreshnessStamp {
    target_dir: PathBuf,
    pkg_name: String,
    lib_name: String,
    digest: String,
}

impl PendingFreshnessStamp {
    pub(super) fn commit_if_artifact_present(&self) -> bool {
        if !is_real_dir(&self.target_dir)
            || !has_compiled_cdylib_artifact(&self.target_dir, &self.lib_name)
        {
            return false;
        }
        let marker_path = digest_marker_path(&self.target_dir, &self.pkg_name);
        if std::fs::read_to_string(&marker_path)
            .ok()
            .is_some_and(|recorded| recorded.trim() == self.digest)
        {
            return true;
        }
        write_digest_marker(&self.target_dir, &marker_path, &self.digest).is_ok()
    }
}

/// Active per-store locks and deferred freshness stamps held across a nested
/// Dylint lint-library Cargo build (soldr#5667).
///
/// The locks stay held until `PreparedCargo` drops (after build + artifact
/// pre-placement + post-build digest stamping) so concurrent worktrees cannot
/// unlink `fingerprint/*` or `.so`/`.rlib` outputs mid-compile or mid-`dlopen`.
pub(crate) struct NestedLibraryBuildGuard {
    freshness_stamps: Vec<PendingFreshnessStamp>,
    _store_locks: Vec<super::gc::LockFile>,
}

impl NestedLibraryBuildGuard {
    pub(super) fn new(
        freshness_stamps: Vec<PendingFreshnessStamp>,
        store_locks: Vec<super::gc::LockFile>,
    ) -> Self {
        Self {
            freshness_stamps,
            _store_locks: store_locks,
        }
    }

    /// Whether this guard carries pending post-build freshness stamps or held
    /// per-store locks.
    pub(super) fn has_work(&self) -> bool {
        !self.freshness_stamps.is_empty() || !self._store_locks.is_empty()
    }

    /// Write pending `.soldr-source-digest-<pkg>` markers after a successful
    /// Cargo build, verifying that each target directory contains a compiled
    /// `.so`/`.dylib`/`.dll` artifact before stamping.
    pub(crate) fn commit_freshness_stamps(&self) -> usize {
        self.freshness_stamps
            .iter()
            .filter(|stamp| stamp.commit_if_artifact_present())
            .count()
    }
}

/// Reconcile a canonical `<closure>/<crate>` target directory for a nested
/// `cargo build` invocation.
///
/// Does NOT write `.soldr-source-digest-<pkg>` pre-build: when invalidated,
/// returns a [`PendingFreshnessStamp`] for the caller to commit only after
/// Cargo exits 0 and the built cdylib artifact is verified present (soldr#5667).
pub(super) fn reconcile_nested_build(
    canonical_dir: &Path,
    args: &[String],
) -> (ReconcileOutcome, Option<PendingFreshnessStamp>) {
    let Some(library_dir) = resolve_manifest_dir(args) else {
        return (ReconcileOutcome::Skipped, None);
    };
    let Some(identity) = compute_source_identity(&library_dir) else {
        return (ReconcileOutcome::Skipped, None);
    };
    if !is_valid_library_target_dir(canonical_dir, &identity.root) {
        return (ReconcileOutcome::Skipped, None);
    }
    let outcome = reconcile_target_dir(canonical_dir, &identity);
    let stamp = (outcome == ReconcileOutcome::Invalidated).then(|| PendingFreshnessStamp {
        target_dir: canonical_dir.to_path_buf(),
        pkg_name: identity.root.pkg_name,
        lib_name: identity.root.lib_name,
        digest: identity.digest,
    });
    (outcome, stamp)
}

fn is_valid_library_target_dir(canonical_dir: &Path, crate_names: &LibraryCrateNames) -> bool {
    if canonical_dir.file_name() == Some(std::ffi::OsStr::new(super::SHARED_TARGET_DIR))
        || dir_matches_crate(canonical_dir, crate_names)
    {
        return true;
    }
    canonical_dir
        .parent()
        .is_some_and(|parent| parent.join(".soldr-libraries").is_dir())
}

fn dir_matches_crate(canonical_dir: &Path, crate_names: &LibraryCrateNames) -> bool {
    let Some(dir_name) = canonical_dir.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let normalized = dir_name.replace('-', "_");
    normalized == crate_names.pkg_name.replace('-', "_")
        || normalized == crate_names.lib_name.replace('-', "_")
}

fn resolve_manifest_dir(args: &[String]) -> Option<PathBuf> {
    let mut index = 0;
    while index < args.len() {
        if args[index] == "--" {
            break;
        }
        if args[index] == "--manifest-path" {
            let value = args.get(index + 1)?;
            return manifest_parent(Path::new(value));
        }
        if let Some(value) = args[index].strip_prefix("--manifest-path=") {
            return manifest_parent(Path::new(value));
        }
        index += 1;
    }
    std::env::current_dir().ok()
}

fn manifest_parent(manifest_path: &Path) -> Option<PathBuf> {
    let parent = manifest_path.parent()?;
    if parent.as_os_str().is_empty() {
        std::env::current_dir().ok()
    } else if parent.is_relative() {
        Some(std::env::current_dir().ok()?.join(parent))
    } else {
        Some(parent.to_path_buf())
    }
}

fn compute_source_identity(library_dir: &Path) -> Option<LibrarySourceIdentity> {
    let (root_names, root_dep_paths) = parse_manifest_crate(library_dir)?;
    let mut visited = BTreeSet::new();
    if let Ok(canon) = library_dir.canonicalize() {
        visited.insert(canon);
    }
    let mut deps: Vec<(LibraryCrateNames, PathBuf)> = Vec::new();
    collect_path_deps(&root_dep_paths, 0, &mut visited, &mut deps);
    deps.sort_by(|a, b| a.0.cmp(&b.0));

    let mut hasher = Sha256Hasher::new();
    hasher.update(SOURCE_DIGEST_DOMAIN);
    hash_crate_tree(&mut hasher, library_dir, "root")?;
    for (dep_names, dep_dir) in &deps {
        let label = format!("dep:{}", dep_names.pkg_name);
        hash_crate_tree(&mut hasher, dep_dir, &label)?;
    }

    Some(LibrarySourceIdentity {
        root: root_names,
        path_deps: deps.into_iter().map(|(names, _)| names).collect(),
        digest: hasher.finalize().to_hex(),
    })
}

fn parse_manifest_crate(crate_dir: &Path) -> Option<(LibraryCrateNames, Vec<PathBuf>)> {
    let text = std::fs::read_to_string(crate_dir.join("Cargo.toml")).ok()?;
    let value: toml::Value = toml::from_str(&text).ok()?;
    let pkg_name = value
        .get("package")?
        .get("name")?
        .as_str()?
        .trim()
        .to_string();
    if pkg_name.is_empty() || pkg_name.contains(['/', '\\']) || pkg_name.contains("..") {
        return None;
    }
    let lib_name = value
        .get("lib")
        .and_then(|lib| lib.get("name"))
        .and_then(toml::Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| pkg_name.replace('-', "_"));

    let mut dep_paths = Vec::new();
    collect_dep_table_paths(crate_dir, value.get("dependencies"), &mut dep_paths);
    collect_dep_table_paths(crate_dir, value.get("build-dependencies"), &mut dep_paths);
    if let Some(targets) = value.get("target").and_then(toml::Value::as_table) {
        for cfg_table in targets.values() {
            collect_dep_table_paths(crate_dir, cfg_table.get("dependencies"), &mut dep_paths);
            collect_dep_table_paths(
                crate_dir,
                cfg_table.get("build-dependencies"),
                &mut dep_paths,
            );
        }
    }
    Some((LibraryCrateNames { pkg_name, lib_name }, dep_paths))
}

fn collect_dep_table_paths(crate_dir: &Path, table: Option<&toml::Value>, out: &mut Vec<PathBuf>) {
    let Some(entries) = table.and_then(toml::Value::as_table) else {
        return;
    };
    for spec in entries.values() {
        if let Some(rel) = spec.get("path").and_then(toml::Value::as_str) {
            out.push(crate_dir.join(rel));
        }
    }
}

fn collect_path_deps(
    dep_dirs: &[PathBuf],
    depth: usize,
    visited: &mut BTreeSet<PathBuf>,
    out: &mut Vec<(LibraryCrateNames, PathBuf)>,
) {
    if depth >= MAX_PATH_DEP_DEPTH {
        return;
    }
    for dir in dep_dirs {
        let Ok(canon) = dir.canonicalize() else {
            continue;
        };
        if !visited.insert(canon.clone()) {
            continue;
        }
        let Some((names, nested)) = parse_manifest_crate(&canon) else {
            continue;
        };
        out.push((names, canon));
        collect_path_deps(&nested, depth + 1, visited, out);
    }
}

fn hash_crate_tree(hasher: &mut Sha256Hasher, root: &Path, label: &str) -> Option<()> {
    hash_input(hasher, b"crate", label.as_bytes());
    let mut entries = Vec::new();
    collect_tree_entries(root, root, &mut entries)?;
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    for (rel, path, is_link) in entries {
        let rel_bytes = rel.as_portable_str().as_bytes();
        if is_link {
            let target = std::fs::read_link(&path).ok()?;
            hash_input(hasher, b"link", rel_bytes);
            hash_input(
                hasher,
                b"link-target",
                crate::core::NormalizedPath::new(&target).key_bytes(),
            );
        } else {
            let bytes = std::fs::read(&path).ok()?;
            hash_input(hasher, b"file", rel_bytes);
            hash_input(hasher, b"bytes", &bytes);
        }
    }
    Some(())
}

fn collect_tree_entries(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(crate::core::WorkspaceRelPath, PathBuf, bool)>,
) -> Option<()> {
    let read_dir = std::fs::read_dir(dir).ok()?;
    for entry in read_dir {
        let entry = entry.ok()?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(name_str.as_ref(), "target" | ".git") || name_str.starts_with(".soldr-") {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        // soldr#5600: enforce typed `WorkspaceRelPath` rather than lossy
        // `to_string_lossy().replace('\\', "/")`; ambiguous/non-UTF-8 paths
        // decline freshness caching.
        let rel = crate::core::WorkspaceRelPath::parse(path.strip_prefix(root).ok()?).ok()?;
        if crate::platform::fs::links::is_link_or_reparse(&meta) {
            out.push((rel, path, true));
        } else if meta.is_dir() {
            collect_tree_entries(root, &path, out)?;
        } else if meta.is_file() {
            out.push((rel, path, false));
        }
    }
    Some(())
}

fn digest_marker_path(target_dir: &Path, pkg_name: &str) -> PathBuf {
    target_dir.join(format!("{SOURCE_DIGEST_PREFIX}{pkg_name}"))
}

fn has_compiled_cdylib_artifact(target_dir: &Path, lib_name: &str) -> bool {
    for profile in ["release", "debug"] {
        let profile_dir = target_dir.join(profile);
        if !is_real_dir(&profile_dir) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&profile_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !is_cdylib_artifact_file(&name, lib_name) {
                continue;
            }
            let path = entry.path();
            if std::fs::symlink_metadata(&path).is_ok_and(|meta| {
                meta.is_file() && !crate::platform::fs::links::is_link_or_reparse(&meta)
            }) && crate::core::ValidatedDylintLibrary::validate(&path).is_ok()
            {
                return true;
            }
        }
    }
    false
}

fn is_cdylib_artifact_file(file_name: &str, lib_name: &str) -> bool {
    let is_cdylib_ext = matches!(
        Path::new(file_name)
            .extension()
            .and_then(|ext| ext.to_str()),
        Some("so" | "dylib" | "dll")
    );
    if !is_cdylib_ext {
        return false;
    }
    let stem = file_name.strip_prefix("lib").unwrap_or(file_name);
    stem.strip_prefix(lib_name)
        .is_some_and(|rest| rest.starts_with('.') || rest.starts_with('@'))
}

fn reconcile_target_dir(target_dir: &Path, identity: &LibrarySourceIdentity) -> ReconcileOutcome {
    if !is_real_dir(target_dir) {
        return ReconcileOutcome::Skipped;
    }
    let marker_path = digest_marker_path(target_dir, &identity.root.pkg_name);
    if std::fs::read_to_string(&marker_path)
        .ok()
        .is_some_and(|recorded| recorded.trim() == identity.digest)
        && has_compiled_cdylib_artifact(target_dir, &identity.root.lib_name)
    {
        return ReconcileOutcome::Fresh;
    }

    // Crash-safe ordering: drop any old marker and scrub stale crate outputs
    // before Cargo runs. The new digest marker is ONLY written post-build via
    // `PendingFreshnessStamp::commit_if_artifact_present` after Cargo exits 0
    // and the built `.so`/`.dylib`/`.dll` is verified on disk (soldr#5667).
    let _ = std::fs::remove_file(&marker_path);

    for crate_names in std::iter::once(&identity.root).chain(identity.path_deps.iter()) {
        invalidate_crate_in_target_dir(target_dir, crate_names);
    }

    ReconcileOutcome::Invalidated
}

fn write_digest_marker(target_dir: &Path, marker_path: &Path, digest: &str) -> std::io::Result<()> {
    let mut staged = kernal_api::fs::TemporaryFile::new_in(target_dir)?;
    std::io::Write::write_all(&mut staged, digest.as_bytes())?;
    staged.persist(marker_path)?;
    Ok(())
}

fn invalidate_crate_in_target_dir(target_dir: &Path, crate_names: &LibraryCrateNames) {
    let dir_variants = crate_names.dir_variants();
    for profile in ["release", "debug"] {
        let profile_dir = target_dir.join(profile);
        if !is_real_dir(&profile_dir) {
            continue;
        }
        invalidate_build_dir_layout(&profile_dir, &dir_variants, &crate_names.lib_name);
        invalidate_legacy_fingerprint_layout(&profile_dir, &dir_variants);
        invalidate_profile_outputs(&profile_dir, &crate_names.lib_name);
        invalidate_deps_outputs(&profile_dir, &crate_names.lib_name);
    }
}

/// Cargo build-dir layout (`<profile>/build/<pkg>/<hash>/{fingerprint,out}`).
fn invalidate_build_dir_layout(profile_dir: &Path, dir_variants: &[String], lib_name: &str) {
    let build_root = profile_dir.join("build");
    if !is_real_dir(&build_root) {
        return;
    }
    for variant in dir_variants {
        let pkg_dir = build_root.join(variant);
        if !is_real_dir(&pkg_dir) {
            continue;
        }
        let Ok(units) = std::fs::read_dir(&pkg_dir) else {
            continue;
        };
        for unit in units.flatten() {
            let unit_path = unit.path();
            if !is_real_dir(&unit_path) {
                continue;
            }
            let fp_dir = unit_path.join("fingerprint");
            if is_real_dir(&fp_dir) {
                remove_all_non_dir_entries(&fp_dir);
            }
            let out_dir = unit_path.join("out");
            if is_real_dir(&out_dir) {
                remove_matching_non_dir_entries(&out_dir, |name| {
                    is_crate_output_file(name, lib_name) || is_crate_dep_output_file(name, lib_name)
                });
            }
        }
    }
}

/// Legacy Cargo layout (`<profile>/.fingerprint/<pkg>-<hash>/*`).
fn invalidate_legacy_fingerprint_layout(profile_dir: &Path, dir_variants: &[String]) {
    let fp_root = profile_dir.join(".fingerprint");
    if !is_real_dir(&fp_root) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(&fp_root) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let matches = dir_variants.iter().any(|variant| {
            name.strip_prefix(variant.as_str())
                .and_then(|rest| rest.strip_prefix('-'))
                .is_some_and(|suffix| {
                    !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_hexdigit())
                })
        });
        if !matches {
            continue;
        }
        let entry_path = entry.path();
        if is_real_dir(&entry_path) {
            remove_all_non_dir_entries(&entry_path);
        }
    }
}

fn invalidate_profile_outputs(profile_dir: &Path, lib_name: &str) {
    remove_matching_non_dir_entries(profile_dir, |name| is_crate_output_file(name, lib_name));
}

fn invalidate_deps_outputs(profile_dir: &Path, lib_name: &str) {
    let deps_dir = profile_dir.join("deps");
    if !is_real_dir(&deps_dir) {
        return;
    }
    remove_matching_non_dir_entries(&deps_dir, |name| {
        is_crate_output_file(name, lib_name) || is_crate_dep_output_file(name, lib_name)
    });
}

fn remove_all_non_dir_entries(dir: &Path) {
    remove_matching_non_dir_entries(dir, |_| true);
}

fn remove_matching_non_dir_entries(dir: &Path, predicate: impl Fn(&str) -> bool) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !predicate(&name) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if crate::platform::fs::links::is_link_or_reparse(&meta) {
            let _ = crate::platform::fs::links::remove(&path);
        } else if meta.is_file() {
            let _ = std::fs::remove_file(&path);
        }
    }
}

fn is_compiled_artifact_ext(file_name: &str) -> bool {
    matches!(
        Path::new(file_name)
            .extension()
            .and_then(|ext| ext.to_str()),
        Some("so" | "dylib" | "dll" | "lib" | "a" | "pdb" | "d" | "rlib" | "rmeta" | "exp")
    )
}

fn is_crate_output_file(file_name: &str, lib_name: &str) -> bool {
    if !is_compiled_artifact_ext(file_name) {
        return false;
    }
    let stem = file_name.strip_prefix("lib").unwrap_or(file_name);
    stem.strip_prefix(lib_name)
        .is_some_and(|rest| rest.starts_with('.') || rest.starts_with('@'))
}

fn is_crate_dep_output_file(file_name: &str, lib_name: &str) -> bool {
    if !is_compiled_artifact_ext(file_name) {
        return false;
    }
    let stem = file_name.strip_prefix("lib").unwrap_or(file_name);
    stem.strip_prefix(lib_name)
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|rest| {
            rest.split_once('.').is_some_and(|(hash, _)| {
                !hash.is_empty() && hash.bytes().all(|b| b.is_ascii_hexdigit())
            })
        })
}

#[cfg(test)]
#[path = "dylint_library_store_freshness_tests.rs"]
mod tests;
