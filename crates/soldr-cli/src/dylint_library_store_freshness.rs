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

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use kernal_api::hash::Sha256Hasher;

use super::{gc, hash_input, CompilerAbiIdentity};

const SOURCE_DIGEST_PREFIX: &str = ".soldr-source-digest-";
const SOURCE_DIGEST_DOMAIN: &[u8] = b"soldr-dylint-library-source-v2\0";
const MAX_PATH_DEP_DEPTH: usize = 8;

pub(super) fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_dir() && !crate::platform::fs::links::is_link_or_reparse(&meta))
}

/// Proof witness that a Dylint library build completed successfully and its
/// outputs were verified (`ADV5-05`).
///
/// [`PendingFreshnessStamp`] can NEVER be committed from `Drop`; callers MUST
/// present a [`BuildSucceededWitness`] alongside a [`StoreWriteProof`].
#[derive(Debug)]
pub(crate) struct BuildSucceededWitness {
    _private: (),
}

impl BuildSucceededWitness {
    /// Construct a witness from a verified exit-0 Cargo build output.
    #[expect(
        dead_code,
        reason = "strong-type constructor for external exit-0 callers"
    )]
    pub(crate) fn from_successful_build<T>(_ok: &crate::core::SuccessfulBuildOutput<T>) -> Self {
        Self { _private: () }
    }

    /// Construct a witness when `LeaseHandoff` verified that `take_over`
    /// validated and published all `expected_libraries` cdylibs.
    pub(super) fn from_verified_handoff(
        copied_libraries: usize,
        expected_libraries: usize,
    ) -> Option<Self> {
        (expected_libraries > 0 && copied_libraries >= expected_libraries)
            .then_some(Self { _private: () })
    }

    /// Internal witness for `NestedLibraryBuildGuard::commit_freshness_stamps`,
    /// which is called exclusively inside `run_finish.rs`'s exit-0
    /// `SuccessfulBuildOutput` block.
    fn for_verified_nested_build() -> Self {
        Self { _private: () }
    }

    #[cfg(test)]
    pub(super) fn for_test() -> Self {
        Self { _private: () }
    }
}

/// Exclusive write lock proof required to mutate target directories or commit
/// `.soldr-source-digest-*` markers (`ST-14`).
#[derive(Clone, Copy)]
pub(super) enum StoreWriteProof<'a> {
    Exclusive(
        #[expect(dead_code, reason = "compile-time lock-ownership witness (ST-14)")]
        &'a gc::ExclusiveKeyLock,
    ),
    NestedUnderParent(
        #[expect(dead_code, reason = "compile-time nested-build lock witness (ST-14)")]
        &'a gc::NestedBuildLock,
    ),
}

/// Owned write lock held by a nested Dylint library build (`ST-14`, `ADV5-04`).
pub(super) enum NestedStoreWriteLock {
    Direct(gc::ExclusiveKeyLock),
    UnderParent(gc::NestedBuildLock),
}

impl NestedStoreWriteLock {
    pub(super) fn as_write_proof(&self) -> StoreWriteProof<'_> {
        match self {
            Self::Direct(lock) => StoreWriteProof::Exclusive(lock),
            Self::UnderParent(lock) => StoreWriteProof::NestedUnderParent(lock),
        }
    }
}

/// Cargo output profile directory name (`release`, `debug`, or a validated
/// custom `--profile <name>` directory) (`ADV5-05`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CargoProfileDir(String);

impl CargoProfileDir {
    pub(super) fn release() -> Self {
        Self("release".to_owned())
    }

    pub(super) fn from_cargo_args(args: &[String]) -> Self {
        let mut iter = args.iter();
        let mut profile: Option<String> = None;
        while let Some(arg) = iter.next() {
            if arg == "--" {
                break;
            }
            if arg == "--release" || arg == "-r" {
                profile = Some("release".to_owned());
            } else if arg == "--profile" {
                if let Some(value) = iter.next() {
                    profile = Some(normalize_profile_dir_name(value));
                }
            } else if let Some(value) = arg.strip_prefix("--profile=") {
                profile = Some(normalize_profile_dir_name(value));
            }
        }
        Self(profile.unwrap_or_else(|| "debug".to_owned()))
    }

    pub(super) fn as_str(&self) -> &str {
        &self.0
    }
}

fn normalize_profile_dir_name(profile: &str) -> String {
    match profile.trim() {
        "" | "dev" | "test" => "debug".to_owned(),
        "bench" => "release".to_owned(),
        other if !other.contains(['/', '\\', '\0']) && other != "." && other != ".." => {
            other.to_owned()
        }
        _ => "debug".to_owned(),
    }
}

/// Why [`compute_source_identity`] could not produce a complete source digest
/// (`ADV5-06`). Any `Err(FreshnessUnknownReason)` MUST fail closed by
/// invalidating stale markers/outputs rather than returning `Skipped`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FreshnessUnknownReason {
    ManifestUnreadable,
    PathDepDepthExceeded,
    UnreadableSymlink,
    UnreadableTreeEntry,
    NonPortablePath,
}

/// Outcome of checking a target directory against a lint library's current
/// source tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReconcileOutcome {
    /// Target directory already matches the current source content digest.
    Fresh,
    /// Recorded digest was missing or differed (or identity could not be
    /// computed fail-closed); stale crate outputs and fingerprints were
    /// removed so Cargo rebuilds cleanly.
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

pub(super) struct LibrarySourceIdentity {
    root: LibraryCrateNames,
    path_deps: Vec<LibraryCrateNames>,
    pub(super) digest: String,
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
    abi: &CompilerAbiIdentity,
    write_proof: StoreWriteProof<'_>,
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
    let expected_profile = CargoProfileDir::release();
    let expected_suffix = format!("@{channel}-{host_triple}");

    let mut pending = Vec::new();
    for library_dir in libraries {
        let identity = match compute_source_identity(library_dir, &[], Some(abi)) {
            Ok(identity) => identity,
            Err(_) => {
                // ADV5-06 fail-closed: when source identity cannot be computed
                // (e.g. broken symlink, unreadable file, path-dep depth
                // overflow), invalidate all candidate target dirs and do NOT
                // emit a freshness stamp so Cargo rebuilds cleanly.
                let fallback_names = parse_manifest_crate(library_dir).map(|(n, _)| n);
                for dir in std::iter::once(&shared_dir)
                    .chain(std::iter::once(&legacy_dir))
                    .chain(real_variant_dirs.iter())
                {
                    if is_real_dir(dir) {
                        invalidate_unknown_identity_target_dir(
                            dir,
                            fallback_names.as_ref(),
                            &expected_profile,
                            write_proof,
                        );
                    }
                }
                continue;
            }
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
                reconcile_target_dir(
                    &target_dir,
                    &identity,
                    &expected_profile,
                    Some(expected_suffix.as_str()),
                    write_proof,
                ) == ReconcileOutcome::Invalidated
            } else {
                std::fs::symlink_metadata(&target_dir).is_err()
            };
            if needs_stamp {
                pending.push(PendingFreshnessStamp {
                    target_dir,
                    pkg_name: identity.root.pkg_name.clone(),
                    lib_name: identity.root.lib_name.clone(),
                    digest: identity.digest.clone(),
                    expected_profile: expected_profile.clone(),
                    expected_suffix: Some(expected_suffix.clone()),
                });
            }
        }
    }
    pending
}

/// Post-build freshness stamp recorded during pre-build reconciliation and
/// committed ONLY when presented with both a [`BuildSucceededWitness`] and a
/// [`StoreWriteProof`] after a verified `.so`/`.dylib`/`.dll` artifact is
/// present in the exact expected profile directory (`ADV5-05`, `ST-14`).
#[derive(Debug, Clone)]
pub(super) struct PendingFreshnessStamp {
    target_dir: PathBuf,
    pkg_name: String,
    lib_name: String,
    digest: String,
    expected_profile: CargoProfileDir,
    expected_suffix: Option<String>,
}

impl PendingFreshnessStamp {
    pub(super) fn commit_with_proof(
        &self,
        _witness: &BuildSucceededWitness,
        _write_proof: StoreWriteProof<'_>,
    ) -> bool {
        if !is_real_dir(&self.target_dir)
            || !has_compiled_cdylib_artifact(
                &self.target_dir,
                &self.lib_name,
                &self.expected_profile,
                self.expected_suffix.as_deref(),
            )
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
    store_locks: Vec<NestedStoreWriteLock>,
}

impl NestedLibraryBuildGuard {
    pub(super) fn new(
        freshness_stamps: Vec<PendingFreshnessStamp>,
        store_locks: Vec<NestedStoreWriteLock>,
    ) -> Self {
        Self {
            freshness_stamps,
            store_locks,
        }
    }

    /// Whether this guard carries pending post-build freshness stamps or held
    /// per-store locks.
    pub(super) fn has_work(&self) -> bool {
        !self.freshness_stamps.is_empty() || !self.store_locks.is_empty()
    }

    /// Write pending `.soldr-source-digest-<pkg>` markers after a successful
    /// Cargo build, verifying that each target directory contains a compiled
    /// `.so`/`.dylib`/`.dll` artifact in the expected profile before stamping.
    pub(crate) fn commit_freshness_stamps(&self) -> usize {
        let Some(write_proof) = self
            .store_locks
            .first()
            .map(NestedStoreWriteLock::as_write_proof)
        else {
            return 0;
        };
        let witness = BuildSucceededWitness::for_verified_nested_build();
        self.freshness_stamps
            .iter()
            .filter(|stamp| stamp.commit_with_proof(&witness, write_proof))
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
    write_proof: StoreWriteProof<'_>,
) -> (ReconcileOutcome, Option<PendingFreshnessStamp>) {
    let expected_profile = CargoProfileDir::from_cargo_args(args);
    let Some(library_dir) = resolve_manifest_dir(args) else {
        if is_real_dir(canonical_dir) {
            invalidate_unknown_identity_target_dir(
                canonical_dir,
                None,
                &expected_profile,
                write_proof,
            );
            return (ReconcileOutcome::Invalidated, None);
        }
        return (ReconcileOutcome::Skipped, None);
    };
    let abi = CompilerAbiIdentity::from_active_env();
    let identity = match compute_source_identity(&library_dir, args, abi.as_ref()) {
        Ok(identity) => identity,
        Err(_) => {
            // ADV5-06 fail-closed: never leave stale digest markers or `.so`
            // artifacts intact when source identity cannot be computed.
            if is_real_dir(canonical_dir) {
                let fallback_names = parse_manifest_crate(&library_dir).map(|(n, _)| n);
                invalidate_unknown_identity_target_dir(
                    canonical_dir,
                    fallback_names.as_ref(),
                    &expected_profile,
                    write_proof,
                );
                return (ReconcileOutcome::Invalidated, None);
            }
            return (ReconcileOutcome::Skipped, None);
        }
    };
    if !is_valid_library_target_dir(canonical_dir, &identity.root) {
        return (ReconcileOutcome::Skipped, None);
    }
    let outcome = reconcile_target_dir(
        canonical_dir,
        &identity,
        &expected_profile,
        None,
        write_proof,
    );
    let stamp = (outcome == ReconcileOutcome::Invalidated).then(|| PendingFreshnessStamp {
        target_dir: canonical_dir.to_path_buf(),
        pkg_name: identity.root.pkg_name,
        lib_name: identity.root.lib_name,
        digest: identity.digest,
        expected_profile,
        expected_suffix: None,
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

/// Find the enclosing Cargo workspace root (nearest ancestor whose `Cargo.toml`
/// declares `[workspace]`), returning `(workspace_root, parsed_toml)`.
fn find_workspace_root(crate_dir: &Path) -> Option<(PathBuf, toml::Value)> {
    for ancestor in crate_dir.ancestors() {
        let manifest_path = ancestor.join("Cargo.toml");
        let Ok(text) = std::fs::read_to_string(&manifest_path) else {
            continue;
        };
        let Ok(value) = toml::from_str::<toml::Value>(&text) else {
            continue;
        };
        if value
            .get("workspace")
            .and_then(toml::Value::as_table)
            .is_some()
        {
            return Some((ancestor.to_path_buf(), value));
        }
    }
    None
}

fn workspace_dependency_paths(
    workspace_root: &Path,
    workspace_toml: &toml::Value,
) -> BTreeMap<String, PathBuf> {
    let mut out = BTreeMap::new();
    let Some(deps) = workspace_toml
        .get("workspace")
        .and_then(|ws| ws.get("dependencies"))
        .and_then(toml::Value::as_table)
    else {
        return out;
    };
    for (name, spec) in deps {
        if let Some(rel) = spec.get("path").and_then(toml::Value::as_str) {
            out.insert(name.clone(), workspace_root.join(rel));
        }
    }
    out
}

fn hash_build_flags_and_env(
    hasher: &mut Sha256Hasher,
    args: &[String],
    abi: Option<&CompilerAbiIdentity>,
    extra_env: &[(String, String)],
) {
    if let Some(abi) = abi {
        hash_input(hasher, b"abi-channel", abi.channel_segment.as_bytes());
        if let Some(release) = abi.release.as_deref() {
            hash_input(hasher, b"abi-release", release.as_bytes());
        }
        if let Some(commit) = abi.commit.as_deref() {
            hash_input(hasher, b"abi-commit", commit.as_bytes());
        }
    }
    // Hash profile/feature-affecting CLI flags.
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--" {
            break;
        }
        if matches!(
            arg,
            "--release" | "-r" | "--all-features" | "--no-default-features"
        ) {
            hash_input(hasher, b"arg", arg.as_bytes());
        } else if matches!(arg, "--features" | "-F" | "--profile") {
            hash_input(hasher, b"arg", arg.as_bytes());
            if let Some(val) = args.get(index + 1) {
                hash_input(hasher, b"arg-val", val.as_bytes());
            }
            index += 1;
        } else if arg.starts_with("--features=")
            || arg.starts_with("-F")
            || arg.starts_with("--profile=")
        {
            hash_input(hasher, b"arg", arg.as_bytes());
        }
        index += 1;
    }
    // ADV5-06: hash RUSTFLAGS / CARGO_ENCODED_RUSTFLAGS / CARGO_PROFILE_*_RUSTFLAGS
    // and CARGO_PROFILE_* settings that affect compiled lint cdylibs.
    let mut env_vars: Vec<(std::ffi::OsString, std::ffi::OsString)> =
        crate::core::snapshot_vars_os()
            .filter(|(name, _)| {
                let name = name.to_string_lossy();
                matches!(name.as_ref(), "RUSTFLAGS" | "CARGO_ENCODED_RUSTFLAGS")
                    || name.starts_with("CARGO_PROFILE_")
            })
            .collect();
    for (k, v) in extra_env {
        env_vars.push((std::ffi::OsString::from(k), std::ffi::OsString::from(v)));
    }
    env_vars.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, value) in env_vars {
        hash_input(hasher, b"env-name", name.as_encoded_bytes());
        hash_input(hasher, b"env-val", value.as_encoded_bytes());
    }
}

fn compute_source_identity(
    library_dir: &Path,
    args: &[String],
    abi: Option<&CompilerAbiIdentity>,
) -> Result<LibrarySourceIdentity, FreshnessUnknownReason> {
    compute_source_identity_with_extra_env(library_dir, args, abi, &[])
}

pub(super) fn compute_source_identity_with_extra_env(
    library_dir: &Path,
    args: &[String],
    abi: Option<&CompilerAbiIdentity>,
    extra_env: &[(String, String)],
) -> Result<LibrarySourceIdentity, FreshnessUnknownReason> {
    let workspace = find_workspace_root(library_dir);
    let workspace_deps = workspace
        .as_ref()
        .map(|(root, toml)| workspace_dependency_paths(root, toml))
        .unwrap_or_default();
    let (root_names, root_dep_paths) =
        parse_manifest_crate_with_workspace(library_dir, &workspace_deps)
            .ok_or(FreshnessUnknownReason::ManifestUnreadable)?;
    let mut visited = BTreeSet::new();
    if let Ok(canon) = library_dir.canonicalize() {
        visited.insert(canon);
    }
    let mut deps: Vec<(LibraryCrateNames, PathBuf)> = Vec::new();
    collect_path_deps(&root_dep_paths, 0, &workspace_deps, &mut visited, &mut deps)?;
    deps.sort_by(|a, b| a.0.cmp(&b.0));

    let mut hasher = Sha256Hasher::new();
    hasher.update(SOURCE_DIGEST_DOMAIN);
    hash_build_flags_and_env(&mut hasher, args, abi, extra_env);
    // ADV5-06: hash enclosing workspace root manifest & toolchain files so
    // `[profile.*]` / `[workspace.dependencies]` / toolchain edits invalidate.
    if let Some((ws_root, _)) = &workspace {
        let same_dir = ws_root.canonicalize().ok() == library_dir.canonicalize().ok();
        if !same_dir {
            for name in ["Cargo.toml", "rust-toolchain", "rust-toolchain.toml"] {
                let path = ws_root.join(name);
                if let Ok(bytes) = std::fs::read(&path) {
                    hash_input(&mut hasher, b"ws-file", name.as_bytes());
                    hash_input(&mut hasher, b"ws-bytes", &bytes);
                }
            }
        }
    }
    hash_crate_tree(&mut hasher, library_dir, "root")?;
    for (dep_names, dep_dir) in &deps {
        let label = format!("dep:{}", dep_names.pkg_name);
        hash_crate_tree(&mut hasher, dep_dir, &label)?;
    }

    Ok(LibrarySourceIdentity {
        root: root_names,
        path_deps: deps.into_iter().map(|(names, _)| names).collect(),
        digest: hasher.finalize().to_hex(),
    })
}

fn parse_manifest_crate(crate_dir: &Path) -> Option<(LibraryCrateNames, Vec<PathBuf>)> {
    let workspace = find_workspace_root(crate_dir);
    let workspace_deps = workspace
        .as_ref()
        .map(|(root, toml)| workspace_dependency_paths(root, toml))
        .unwrap_or_default();
    parse_manifest_crate_with_workspace(crate_dir, &workspace_deps)
}

fn parse_manifest_crate_with_workspace(
    crate_dir: &Path,
    workspace_deps: &BTreeMap<String, PathBuf>,
) -> Option<(LibraryCrateNames, Vec<PathBuf>)> {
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
    collect_dep_table_paths(
        crate_dir,
        value.get("dependencies"),
        workspace_deps,
        &mut dep_paths,
    );
    collect_dep_table_paths(
        crate_dir,
        value.get("build-dependencies"),
        workspace_deps,
        &mut dep_paths,
    );
    if let Some(targets) = value.get("target").and_then(toml::Value::as_table) {
        for cfg_table in targets.values() {
            collect_dep_table_paths(
                crate_dir,
                cfg_table.get("dependencies"),
                workspace_deps,
                &mut dep_paths,
            );
            collect_dep_table_paths(
                crate_dir,
                cfg_table.get("build-dependencies"),
                workspace_deps,
                &mut dep_paths,
            );
        }
    }
    Some((LibraryCrateNames { pkg_name, lib_name }, dep_paths))
}

fn collect_dep_table_paths(
    crate_dir: &Path,
    table: Option<&toml::Value>,
    workspace_deps: &BTreeMap<String, PathBuf>,
    out: &mut Vec<PathBuf>,
) {
    let Some(entries) = table.and_then(toml::Value::as_table) else {
        return;
    };
    for (dep_key, spec) in entries {
        if let Some(rel) = spec.get("path").and_then(toml::Value::as_str) {
            out.push(crate_dir.join(rel));
        } else if spec
            .get("workspace")
            .and_then(toml::Value::as_bool)
            .unwrap_or(false)
        {
            // ADV5-06: resolve `{ workspace = true }` path dependencies from
            // the enclosing `[workspace.dependencies]` table.
            let lookup_key = spec
                .get("package")
                .and_then(toml::Value::as_str)
                .unwrap_or(dep_key.as_str());
            if let Some(ws_path) = workspace_deps.get(lookup_key) {
                out.push(ws_path.clone());
            }
        }
    }
}

fn collect_path_deps(
    dep_dirs: &[PathBuf],
    depth: usize,
    workspace_deps: &BTreeMap<String, PathBuf>,
    visited: &mut BTreeSet<PathBuf>,
    out: &mut Vec<(LibraryCrateNames, PathBuf)>,
) -> Result<(), FreshnessUnknownReason> {
    if dep_dirs.is_empty() {
        return Ok(());
    }
    if depth >= MAX_PATH_DEP_DEPTH {
        // ADV5-06: fail closed on depth overflow instead of silently truncating.
        return Err(FreshnessUnknownReason::PathDepDepthExceeded);
    }
    for dir in dep_dirs {
        let canon = dir
            .canonicalize()
            .map_err(|_| FreshnessUnknownReason::ManifestUnreadable)?;
        if !visited.insert(canon.clone()) {
            continue;
        }
        let (names, nested) = parse_manifest_crate_with_workspace(&canon, workspace_deps)
            .ok_or(FreshnessUnknownReason::ManifestUnreadable)?;
        out.push((names, canon));
        collect_path_deps(&nested, depth + 1, workspace_deps, visited, out)?;
    }
    Ok(())
}

fn hash_crate_tree(
    hasher: &mut Sha256Hasher,
    root: &Path,
    label: &str,
) -> Result<(), FreshnessUnknownReason> {
    hash_input(hasher, b"crate", label.as_bytes());
    let mut entries = Vec::new();
    collect_tree_entries(root, root, &mut entries)?;
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    for (rel, path, is_link) in entries {
        let rel_bytes = rel.as_portable_str().as_bytes();
        if is_link {
            let target =
                std::fs::read_link(&path).map_err(|_| FreshnessUnknownReason::UnreadableSymlink)?;
            // ADV5-06: hash BOTH symlink target AND target file bytes; fail
            // closed on broken, unreadable, or directory symlinks so edits
            // behind a symlink can never bypass freshness invalidation.
            let target_meta =
                std::fs::metadata(&path).map_err(|_| FreshnessUnknownReason::UnreadableSymlink)?;
            if !target_meta.is_file() {
                return Err(FreshnessUnknownReason::UnreadableSymlink);
            }
            let target_bytes =
                std::fs::read(&path).map_err(|_| FreshnessUnknownReason::UnreadableSymlink)?;
            hash_input(hasher, b"link", rel_bytes);
            hash_input(
                hasher,
                b"link-target",
                crate::core::NormalizedPath::new(&target).key_bytes(),
            );
            hash_input(hasher, b"link-bytes", &target_bytes);
        } else {
            let bytes =
                std::fs::read(&path).map_err(|_| FreshnessUnknownReason::UnreadableTreeEntry)?;
            hash_input(hasher, b"file", rel_bytes);
            hash_input(hasher, b"bytes", &bytes);
        }
    }
    Ok(())
}

fn collect_tree_entries(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(crate::core::WorkspaceRelPath, PathBuf, bool)>,
) -> Result<(), FreshnessUnknownReason> {
    let read_dir =
        std::fs::read_dir(dir).map_err(|_| FreshnessUnknownReason::UnreadableTreeEntry)?;
    for entry in read_dir {
        let entry = entry.map_err(|_| FreshnessUnknownReason::UnreadableTreeEntry)?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(name_str.as_ref(), "target" | ".git") || name_str.starts_with(".soldr-") {
            continue;
        }
        let path = entry.path();
        // ADV5-06: fail closed on unreadable `symlink_metadata` instead of skipping.
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|_| FreshnessUnknownReason::UnreadableTreeEntry)?;
        // soldr#5600: enforce typed `WorkspaceRelPath` rather than lossy
        // `to_string_lossy().replace('\\', "/")`; ambiguous/non-UTF-8 paths
        // fail closed.
        let stripped = path
            .strip_prefix(root)
            .map_err(|_| FreshnessUnknownReason::NonPortablePath)?;
        let rel = crate::core::WorkspaceRelPath::parse(stripped)
            .map_err(|_| FreshnessUnknownReason::NonPortablePath)?;
        if crate::platform::fs::links::is_link_or_reparse(&meta) {
            out.push((rel, path, true));
        } else if meta.is_dir() {
            collect_tree_entries(root, &path, out)?;
        } else if meta.is_file() {
            out.push((rel, path, false));
        }
    }
    Ok(())
}

fn digest_marker_path(target_dir: &Path, pkg_name: &str) -> PathBuf {
    target_dir.join(format!("{SOURCE_DIGEST_PREFIX}{pkg_name}"))
}

fn has_compiled_cdylib_artifact(
    target_dir: &Path,
    lib_name: &str,
    expected_profile: &CargoProfileDir,
    expected_suffix: Option<&str>,
) -> bool {
    let profile_dir = target_dir.join(expected_profile.as_str());
    if !is_real_dir(&profile_dir) {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(&profile_dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !is_cdylib_artifact_file(&name, lib_name, expected_suffix) {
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
    false
}

fn is_cdylib_artifact_file(file_name: &str, lib_name: &str, expected_suffix: Option<&str>) -> bool {
    let Some(ext) = Path::new(file_name)
        .extension()
        .and_then(|ext| ext.to_str())
    else {
        return false;
    };
    if !matches!(ext, "so" | "dylib" | "dll") {
        return false;
    }
    let stem = file_name.strip_prefix("lib").unwrap_or(file_name);
    let Some(rest) = stem.strip_prefix(lib_name) else {
        return false;
    };
    match expected_suffix {
        Some(suffix) => rest
            .strip_prefix(suffix)
            .is_some_and(|tail| tail == format!(".{ext}")),
        None => rest.starts_with('.') || rest.starts_with('@'),
    }
}

fn invalidate_unknown_identity_target_dir(
    target_dir: &Path,
    fallback_names: Option<&LibraryCrateNames>,
    expected_profile: &CargoProfileDir,
    _write_proof: StoreWriteProof<'_>,
) {
    if let Ok(entries) = std::fs::read_dir(target_dir) {
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(SOURCE_DIGEST_PREFIX))
            {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    if let Some(names) = fallback_names {
        invalidate_crate_in_target_dir(target_dir, names, expected_profile);
    }
}

fn reconcile_target_dir(
    target_dir: &Path,
    identity: &LibrarySourceIdentity,
    expected_profile: &CargoProfileDir,
    expected_suffix: Option<&str>,
    _write_proof: StoreWriteProof<'_>,
) -> ReconcileOutcome {
    if !is_real_dir(target_dir) {
        return ReconcileOutcome::Skipped;
    }
    let marker_path = digest_marker_path(target_dir, &identity.root.pkg_name);
    if std::fs::read_to_string(&marker_path)
        .ok()
        .is_some_and(|recorded| recorded.trim() == identity.digest)
        && has_compiled_cdylib_artifact(
            target_dir,
            &identity.root.lib_name,
            expected_profile,
            expected_suffix,
        )
    {
        return ReconcileOutcome::Fresh;
    }

    // Crash-safe ordering: drop any old marker and scrub stale crate outputs
    // before Cargo runs. The new digest marker is ONLY written post-build via
    // `PendingFreshnessStamp::commit_with_proof` after Cargo exits 0 and the
    // built `.so`/`.dylib`/`.dll` is verified on disk (`ADV5-05`).
    let _ = std::fs::remove_file(&marker_path);

    for crate_names in std::iter::once(&identity.root).chain(identity.path_deps.iter()) {
        invalidate_crate_in_target_dir(target_dir, crate_names, expected_profile);
    }

    ReconcileOutcome::Invalidated
}

fn write_digest_marker(target_dir: &Path, marker_path: &Path, digest: &str) -> std::io::Result<()> {
    let mut staged = kernal_api::fs::TemporaryFile::new_in(target_dir)?;
    std::io::Write::write_all(&mut staged, digest.as_bytes())?;
    staged.persist(marker_path)?;
    Ok(())
}

fn invalidate_crate_in_target_dir(
    target_dir: &Path,
    crate_names: &LibraryCrateNames,
    expected_profile: &CargoProfileDir,
) {
    let dir_variants = crate_names.dir_variants();
    let mut profiles = BTreeSet::new();
    profiles.insert("release".to_owned());
    profiles.insert("debug".to_owned());
    profiles.insert(expected_profile.as_str().to_owned());
    for profile in profiles {
        let profile_dir = target_dir.join(&profile);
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
