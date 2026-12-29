//! One central store for built Dylint lint libraries (soldr#4030).
//!
//! `cargo-dylint` builds every declared lint library into
//! `<target>/dylint/libraries/<toolchain>-<host>/`. That tree holds the whole
//! `rustc_private` + `clippy_utils` dependency graph, roughly 350 MB, and it
//! was rebuilt from scratch in every worktree of the same repository.
//!
//! Soldr now points `<target>/dylint/libraries` at
//! `~/.soldr/dylint/libraries/<toolchain>-<key>/` with a directory link. The
//! key hashes the toolchain and the dependency-shaping sources of every
//! declared library (`Cargo.toml`, resolved dependency closure, `rust-toolchain[.toml]`), so
//! worktrees whose lints share a dependency graph share one build. Edits to a
//! lint's own `src/` deliberately stay out of the key: Cargo rebuilds just
//! that small crate inside the shared tree instead of minting another 350 MB
//! copy per edit. Concurrent worktrees are serialized by Cargo's own build
//! directory lock.
//!
//! Everything here is best effort: when the link cannot be made, the run keeps
//! cargo-dylint's per-worktree default.

use std::path::{Path, PathBuf};

use kernal_api::hash::Sha256Hasher;
use serde::{Deserialize, Serialize};

/// Closure caches live in the shared store root, one file per fingerprint, so
/// every target dir (push lint gives each cross target its own) and every
/// concurrent worker reuses one `cargo metadata` resolution (soldr#4570).
const CLOSURE_CACHE_DIR: &str = ".closures-v2";

/// Single shared Cargo target directory inside a closure store so every lint
/// library in the closure shares one compiled dependency graph instead of
/// duplicating `rustc_private`/`clippy_utils`/registry deps N times (LINT-04 /
/// soldr#5767).
pub(super) const SHARED_TARGET_DIR: &str = "shared";

/// Default number of newest Dylint library closure stores retained by
/// opportunistic and CLI GC so multi-repo workstations do not thrash active
/// repositories (LINT-06 / soldr#5767).
pub(super) const DEFAULT_STORE_KEEP: usize = 12;

/// Normalize a Dylint channel to its single-triple-free canonical identity
/// before hashing or naming `<channel>-<triple>-<key>` store directories
/// (LINT-03 / soldr#5767).
pub(super) fn normalize_store_channel<'a>(channel: &'a str, triple: &str) -> &'a str {
    let stripped = channel
        .strip_suffix(triple)
        .and_then(|prefix| prefix.strip_suffix('-'))
        .filter(|prefix| !prefix.is_empty())
        .unwrap_or(channel);
    if crate::dylint_libraries::is_dated_nightly(stripped) {
        crate::dylint_libraries::canonical_channel(stripped)
    } else {
        stripped
    }
}

#[cfg(test)]
use types::normalize_store_channel_segment;
use types::{
    normalize_store_triple_segment, CargoTargetOutputName, CompilerAbiIdentity,
    DylintStoreEntryDir, LockedIdleDir, WorktreeTargetDir,
};

#[derive(Serialize, Deserialize)]
struct ClosureCache {
    fingerprint: String,
    closure: String,
}

/// A standalone lint with a lockfile containing only itself as a path package
/// has a stable dependency graph until one of its dependency inputs changes.
/// Other workspace shapes continue through graph resolution on every run.
fn closure_fingerprint(workspace_root: &Path, libraries: &[PathBuf]) -> Option<String> {
    let mut hasher = Sha256Hasher::new();
    for name in KEY_FILES {
        hash_input(
            &mut hasher,
            name.as_bytes(),
            &std::fs::read(workspace_root.join(name)).unwrap_or_default(),
        );
    }
    for library in libraries {
        let manifest_path = library.join(KEY_FILES[0]);
        let manifest = std::fs::read(&manifest_path).ok()?;
        let parsed: toml::Value = toml::from_str(std::str::from_utf8(&manifest).ok()?).ok()?;
        parsed.get("workspace").and_then(toml::Value::as_table)?;
        let lock = std::fs::read(manifest_path.with_extension("lock")).ok()?;
        let parsed_lock: toml::Value = toml::from_str(std::str::from_utf8(&lock).ok()?).ok()?;
        let packages = parsed_lock.get("package")?.as_array()?;
        let path_packages: Vec<_> = packages
            .iter()
            .filter(|package| package.get("source").is_none())
            .collect();
        if path_packages.len() != 1
            || path_packages[0].get("name")?.as_str()? != library.file_name()?.to_str()?
        {
            return None;
        }
        let library_rel = match library.strip_prefix(workspace_root) {
            Ok(rel) => crate::core::WorkspaceRelPath::parse(rel).ok()?,
            Err(_) => crate::core::WorkspaceRelPath::parse(library.file_name()?).ok()?,
        };
        hash_input(
            &mut hasher,
            b"library",
            library_rel.as_portable_str().as_bytes(),
        );
        hash_input(&mut hasher, b"manifest", &manifest);
        hash_input(&mut hasher, b"lock", &lock);
        for ancestor in library.ancestors() {
            for name in [".cargo/config", ".cargo/config.toml"] {
                let config_path = ancestor.join(name);
                let label_bytes = match config_path.strip_prefix(workspace_root) {
                    Ok(rel) => {
                        let rel = crate::core::WorkspaceRelPath::parse(rel).ok()?;
                        format!("workspace:{}", rel.as_portable_str()).into_bytes()
                    }
                    Err(_) => crate::core::NormalizedPath::new(&config_path)
                        .key_bytes()
                        .to_vec(),
                };
                hash_cargo_config(&mut hasher, &config_path, &label_bytes)?;
            }
        }
        for name in &KEY_FILES[1..] {
            hash_input(
                &mut hasher,
                name.as_bytes(),
                &std::fs::read(library.join(name)).unwrap_or_default(),
            );
        }
    }
    for root in [
        crate::core::toolchain_homes::ToolchainEnv::from_process()
            .cargo_home
            .map(PathBuf::from),
        crate::core::EnvKey::Home
            .get_os()
            .map(|home| PathBuf::from(home).join(".cargo")),
    ]
    .into_iter()
    .flatten()
    {
        for name in ["config", "config.toml"] {
            let config_path = root.join(name);
            let normalized = crate::core::NormalizedPath::new(&config_path);
            hash_cargo_config(&mut hasher, &config_path, normalized.key_bytes())?;
        }
    }
    hash_closure_environment(&mut hasher);
    Some(hasher.finalize().to_hex())
}

fn hash_closure_environment(hasher: &mut Sha256Hasher) {
    let mut variables: Vec<_> = crate::core::snapshot_vars_os()
        .filter(|(name, _)| {
            let name = name.to_string_lossy();
            if name.starts_with("CARGO_TARGET_")
                || matches!(
                    name.as_ref(),
                    "CARGO_ENCODED_RUSTFLAGS"
                        | "CARGO_TARGET_DIR"
                        | "CARGO_BUILD_TARGET"
                        | "CARGO_BUILD_TARGET_DIR"
                        | "CARGO_BUILD_JOBS"
                        | "RUSTFLAGS"
                )
            {
                return false;
            }
            name.starts_with("CARGO_")
                || name.starts_with("RUSTUP_")
                || name == "PKG_CONFIG"
                || name.starts_with("PKG_CONFIG_")
                || name.starts_with("HOST_PKG_CONFIG_")
                || matches!(
                    name.as_ref(),
                    "SOLDR_GNU_LINUX_SYSROOT" | "SOLDR_MUSL_LINUX_SYSROOT"
                )
        })
        .collect();
    variables.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, value) in variables {
        hash_input(hasher, name.as_encoded_bytes(), value.as_encoded_bytes());
    }
}

fn write_closure_cache(path: &Path, cache: &ClosureCache) -> std::io::Result<()> {
    let parent = path.parent().expect("closure cache has a parent");
    std::fs::create_dir_all(parent)?;
    let mut staged = kernal_api::fs::TemporaryFile::new_in(parent)?;
    serde_json::to_writer(&mut staged, cache)?;
    staged.persist(path)?;
    Ok(())
}

fn hash_cargo_config(hasher: &mut Sha256Hasher, path: &Path, label: &[u8]) -> Option<()> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(()),
        Err(_) => return None,
    };
    let config: toml::Table = toml::from_str(&content).ok()?;
    if ["include", "patch", "paths"]
        .iter()
        .any(|key| config.contains_key(*key))
    {
        return None;
    }
    hash_input(hasher, label, content.as_bytes());
    Some(())
}

fn hash_input(hasher: &mut Sha256Hasher, name: &[u8], bytes: &[u8]) {
    hasher.update((name.len() as u64).to_le_bytes());
    hasher.update(name);
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

/// Portable cache-key path hasher: accepts ONLY [`crate::core::WorkspaceRelPath`]
/// so checkout-absolute paths cannot leak into shared store keys (soldr#4238,
/// soldr#5135).
fn hash_workspace_rel_path(hasher: &mut Sha256Hasher, rel: &crate::core::WorkspaceRelPath) {
    hasher.update(b"\0lib\0");
    hasher.update(rel.as_portable_str().as_bytes());
}

/// Files whose content decides what a lint library's build tree contains.
const KEY_FILES: &[&str] = &["Cargo.toml", "rust-toolchain", "rust-toolchain.toml"];

/// The store directory for `workspace_root`'s declared libraries under
/// `channel`, or `None` when the workspace declares no path libraries.
#[cfg(test)]
pub(crate) fn store_dir(
    store_root: &Path,
    workspace_root: &Path,
    channel: &str,
) -> Option<PathBuf> {
    store_dir_for_target(
        store_root,
        workspace_root,
        channel,
        crate::pyo3_detect::host_triple(),
    )
}

#[cfg(test)]
fn store_dir_for_target(
    store_root: &Path,
    workspace_root: &Path,
    channel: &str,
    triple: &str,
) -> Option<PathBuf> {
    let inputs = StoreInputs::resolve(workspace_root)?;
    inputs.store_dir(store_root, channel, triple)
}

/// The target-independent half of a store key: the lint libraries and
/// their resolved dependency closure. Resolving the closure runs `cargo
/// metadata` once for the workspace and once per standalone library, so a
/// run that keys several targets resolves it once and reuses it.
struct StoreInputs {
    libraries: Vec<PathBuf>,
    closure: String,
}

impl StoreInputs {
    #[cfg(test)]
    fn resolve(workspace_root: &Path) -> Option<Self> {
        let libraries = crate::dylint_libraries::library_directories(workspace_root).ok()?;
        if libraries.is_empty() {
            return None;
        }
        let closure = metadata::dependency_closure(workspace_root, &libraries).ok()?;
        Some(Self { libraries, closure })
    }

    fn resolve_cached(workspace_root: &Path, store_root: &Path) -> Option<Self> {
        let libraries = crate::dylint_libraries::library_directories(workspace_root).ok()?;
        if libraries.is_empty() {
            return None;
        }
        let fingerprint = closure_fingerprint(workspace_root, &libraries);
        let cache_path = fingerprint.as_ref().map(|fingerprint| {
            store_root
                .join(CLOSURE_CACHE_DIR)
                .join(format!("{fingerprint}.json"))
        });
        let cached =
            fingerprint
                .as_ref()
                .zip(cache_path.as_ref())
                .and_then(|(fingerprint, cache_path)| {
                    let bytes = std::fs::read(cache_path).ok()?;
                    let cache: ClosureCache = serde_json::from_slice(&bytes).ok()?;
                    (cache.fingerprint == *fingerprint).then_some(cache)
                });
        if let Some(cache) = cached {
            return Some(Self {
                libraries,
                closure: cache.closure,
            });
        }
        let closure = metadata::dependency_closure(workspace_root, &libraries).ok()?;
        if let Some(fingerprint) = fingerprint.filter(|before| {
            closure_fingerprint(workspace_root, &libraries).as_ref() == Some(before)
        }) {
            let cache = ClosureCache {
                fingerprint,
                closure: closure.clone(),
            };
            if let Some(cache_path) = &cache_path {
                let _ = write_closure_cache(cache_path, &cache);
            }
        }
        Some(Self { libraries, closure })
    }

    #[cfg(test)]
    fn store_dir(&self, store_root: &Path, channel: &str, triple: &str) -> Option<PathBuf> {
        let abi = CompilerAbiIdentity::resolve(channel, triple);
        self.store_dir_with_abi(store_root, &abi, triple)
    }

    fn store_dir_with_abi(
        &self,
        store_root: &Path,
        abi: &CompilerAbiIdentity,
        triple: &str,
    ) -> Option<PathBuf> {
        let Self { libraries, closure } = self;
        let chan_seg = abi.channel_segment.as_str();
        let triple_seg = normalize_store_triple_segment(triple);
        let mut hasher = Sha256Hasher::new();
        hasher.update(b"soldr-dylint-libraries-v2\0");
        hasher.update(chan_seg.as_bytes());
        if let Some(release) = abi.release.as_deref() {
            hasher.update(b"\0abi-release\0");
            hasher.update(release.as_bytes());
        }
        if let Some(commit) = abi.commit.as_deref() {
            hasher.update(b"\0abi-commit\0");
            hasher.update(commit.as_bytes());
        }
        hasher.update(b"\0target\0");
        hasher.update(triple.as_bytes());
        hasher.update(closure.as_bytes());
        // ADV5-06: fold CARGO_PROFILE_*_RUSTFLAGS into the store key so
        // divergent profile rustflags never collide in one shared closure store.
        let mut profile_rustflags: Vec<_> = crate::core::snapshot_vars_os()
            .filter(|(name, _)| {
                let name = name.to_string_lossy();
                name.starts_with("CARGO_PROFILE_") && name.ends_with("_RUSTFLAGS")
            })
            .collect();
        profile_rustflags.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, value) in profile_rustflags {
            hash_input(
                &mut hasher,
                name.as_encoded_bytes(),
                value.as_encoded_bytes(),
            );
        }
        for library in libraries {
            // soldr#4238 / soldr#5600: portable library names MUST parse as
            // `WorkspaceRelPath`; invalid, non-UTF-8, or ambiguous names
            // decline shared-store reuse rather than falling back to raw bytes.
            let name = library.file_name().unwrap_or_else(|| library.as_os_str());
            let rel = match crate::core::WorkspaceRelPath::parse(name) {
                Ok(rel) => rel,
                Err(error) => {
                    eprintln!(
                        "soldr: declining shared Dylint library store for non-portable library path {} ({error})",
                        library.display()
                    );
                    return None;
                }
            };
            hash_workspace_rel_path(&mut hasher, &rel);
            for name in KEY_FILES {
                hasher.update(b"\0file\0");
                hasher.update(name.as_bytes());
                if let Ok(bytes) = std::fs::read(library.join(name)) {
                    hasher.update(b"\0present\0");
                    hasher.update(&bytes);
                }
            }
        }
        let digest = hasher.finalize();
        let key: String = digest.as_bytes()[..8]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        Some(store_root.join(format!("{chan_seg}-{triple_seg}-{key}")))
    }
}

/// Link `<target_dir>/dylint/libraries` to `store`. Any pre-existing real
/// directory is discarded rather than adopted so foreign libraries never
/// pollute a keyed shared store (soldr#4938).
#[cfg(test)]
pub(crate) fn link_libraries_dir(target_dir: &Path, store: &Path) -> std::io::Result<()> {
    link_libraries_dir_typed(
        WorktreeTargetDir::new(target_dir),
        DylintStoreEntryDir::new(store),
    )
}

fn link_libraries_dir_typed(
    target_dir: WorktreeTargetDir<'_>,
    store: DylintStoreEntryDir<'_>,
) -> std::io::Result<()> {
    let target_dir = target_dir.as_path();
    let store = store.as_path();
    let link = target_dir.join("dylint").join("libraries");
    // Different store keys can publish to the same link. Serialize with cleanup
    // by destination, always taking this lock after any store lock.
    let _publication = gc::lock_key(&link)?;
    // soldr#4308: the link target is relative, so compare what it resolves to.
    let resolves_to_store = std::fs::read_link(&link).is_ok_and(|current| {
        current == store
            || link
                .parent()
                .is_some_and(|parent| parent.join(&current) == store)
    });
    if resolves_to_store && store.is_dir() {
        return Ok(());
    }
    if let Some(parent) = store.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match std::fs::symlink_metadata(&link) {
        // soldr#4400: an existing link is swapped in place below, never
        // removed first, so a concurrent reader never sees it missing.
        Ok(metadata) if crate::platform::fs::links::is_link_or_reparse(&metadata) => {}
        Ok(metadata) if metadata.is_dir() => {
            // soldr#4938: never rename an unverified local directory into the
            // keyed shared store; drop it so the store builds cleanly from its
            // declared workspace library set.
            crate::cache_lib::artifact_lease::remove_dir_all_exclusive(&link)?;
        }
        Ok(_) => std::fs::remove_file(&link)?,
        Err(_) => {}
    }
    std::fs::create_dir_all(store)?;
    if let Some(parent) = link.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // soldr#4308: soldr writes relative link targets only. Without a common
    // prefix (another Windows drive) no relative spelling exists; fall back
    // to the absolute store path rather than losing the shared build tree.
    let target = crate::core::scope::relative_link_target(&link, store)
        .unwrap_or_else(|| store.to_path_buf());
    crate::platform::fs::links::replace(&target.to_string_lossy(), &link, true)
}

/// Typed exclusivity mode for [`LibraryStoreKeyLease`] (`ST-14`).
enum KeyLeaseMode {
    Publisher {
        lock: gc::ExclusiveKeyLock,
        pending_stamps: Vec<freshness::PendingFreshnessStamp>,
    },
    Reader {
        _lock: gc::SharedKeyLock,
    },
}

/// Active per-key coordination lease for a shared Dylint library store entry
/// (soldr#4488).
///
/// Held while `cargo-dylint` publishes (Cargo's build, Soldr's atomic
/// suffixed-library pre-placement, and upstream's post-build `copy_library`
/// check) and until the check loads its own copies of the libraries
/// ([`LeaseHandoff`], soldr#5338). Unrelated keys run independently.
///
/// Dropping this lease NEVER commits pending freshness stamps (`ADV5-05`):
/// callers must explicitly present a [`freshness::BuildSucceededWitness`] via
/// [`Self::commit_freshness`].
pub(crate) struct LibraryStoreKeyLease {
    mode: KeyLeaseMode,
    /// How many lint libraries this store entry is published for.
    pub(super) libraries: usize,
    store: PathBuf,
}

impl LibraryStoreKeyLease {
    pub(super) fn is_exclusive(&self) -> bool {
        matches!(self.mode, KeyLeaseMode::Publisher { .. })
    }

    pub(super) fn store_path(&self) -> &Path {
        &self.store
    }

    /// Commit pending freshness stamps ONLY when presented with a verified
    /// [`freshness::BuildSucceededWitness`] while still holding the exclusive
    /// key lock (`ADV5-05`, `ST-14`).
    pub(crate) fn commit_freshness(&mut self, witness: &freshness::BuildSucceededWitness) -> usize {
        match &mut self.mode {
            KeyLeaseMode::Publisher {
                lock,
                pending_stamps,
            } => {
                let proof = freshness::StoreWriteProof::Exclusive(lock);
                let committed = pending_stamps
                    .iter()
                    .filter(|stamp| stamp.commit_with_proof(witness, proof))
                    .count();
                pending_stamps.clear();
                committed
            }
            KeyLeaseMode::Reader { .. } => 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn store(&self) -> &Path {
        &self.store
    }
}

/// Whether `cargo dylint ...` passed `--no-build` before the `--` separator,
/// making this invocation a pure library reader/loader rather than a publisher.
pub(crate) fn dylint_args_skip_library_build(args: &[String]) -> bool {
    let before_sep = match args.iter().position(|arg| arg == "--") {
        Some(pos) => &args[..pos],
        None => args,
    };
    before_sep.iter().any(|arg| arg == "--no-build")
}

static RETIRING_VARIANT_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Prepare `--target-dir` arguments, per-store locks, and post-build freshness
/// stamps for a nested `cargo` invocation inside an active Dylint scope
/// (soldr#5202, soldr#5243, soldr#5642, soldr#5667).
///
/// Acquires the per-store lock (`gc::lock_key`) around aliasing,
/// `reconcile_nested_build`, and the Cargo build itself unless the parent
/// `soldr cargo dylint` already holds an exclusive lease on that store.
pub(crate) fn prepare_nested_library_build(
    paths: &crate::core::SoldrPaths,
    args: &[String],
    in_dylint_scope: bool,
) -> Option<(Vec<String>, NestedLibraryBuildGuard)> {
    let building_libraries = crate::dylint_library_cache::explicit_building_libraries_env();
    if !crate::dylint_library_cache::is_nested_library_build_with_scope(args, in_dylint_scope) {
        return building_libraries.then(|| {
            (
                crate::dylint_library_cache::canonical_target_args(args),
                NestedLibraryBuildGuard::new(Vec::new(), Vec::new()),
            )
        });
    }

    let mut rewritten = args.to_vec();
    let mut changed = false;
    let mut locked_stores: Vec<PathBuf> = Vec::new();
    let mut store_locks: Vec<freshness::NestedStoreWriteLock> = Vec::new();
    let mut stamps: Vec<freshness::PendingFreshnessStamp> = Vec::new();
    let mut index = 0;
    while index < rewritten.len() {
        if rewritten[index] == "--" {
            break;
        }
        if rewritten[index] == "--target-dir" {
            if let Some(value) = rewritten.get_mut(index + 1) {
                if let Some((aliased, stamp)) = alias_variant_target_dir(
                    paths,
                    value,
                    args,
                    &mut locked_stores,
                    &mut store_locks,
                )
                .or_else(|| {
                    reconcile_non_aliased_store_target_dir(
                        paths,
                        value,
                        args,
                        &mut locked_stores,
                        &mut store_locks,
                    )
                }) {
                    if *value != aliased {
                        *value = aliased;
                        changed = true;
                    }
                    stamps.extend(stamp);
                }
            }
            index += 2;
        } else if let Some(value) = rewritten[index].strip_prefix("--target-dir=") {
            if let Some((aliased, stamp)) =
                alias_variant_target_dir(paths, value, args, &mut locked_stores, &mut store_locks)
                    .or_else(|| {
                        reconcile_non_aliased_store_target_dir(
                            paths,
                            value,
                            args,
                            &mut locked_stores,
                            &mut store_locks,
                        )
                    })
            {
                let next_arg = format!("--target-dir={aliased}");
                if rewritten[index] != next_arg {
                    rewritten[index] = next_arg;
                    changed = true;
                }
                stamps.extend(stamp);
            }
            index += 1;
        } else {
            index += 1;
        }
    }

    let guard = NestedLibraryBuildGuard::new(stamps, store_locks);
    if building_libraries {
        Some((
            crate::dylint_library_cache::canonical_target_args(&rewritten),
            guard,
        ))
    } else if changed || guard.has_work() {
        Some((rewritten, guard))
    } else {
        None
    }
}

#[cfg(test)]
pub(crate) fn prepare_nested_library_target_args(
    paths: &crate::core::SoldrPaths,
    args: &[String],
    in_dylint_scope: bool,
) -> Option<Vec<String>> {
    prepare_nested_library_build(paths, args, in_dylint_scope).map(|(args, _)| args)
}

fn acquire_nested_store_write_lock_if_needed(
    canonical_parent: &Path,
    locked_stores: &[PathBuf],
) -> Option<Option<freshness::NestedStoreWriteLock>> {
    if locked_stores.iter().any(|p| p == canonical_parent) {
        return Some(None);
    }
    let lock = if handoff::parent_holds_exclusive_store_lock(canonical_parent) {
        // ADV5-04: serialize concurrent nested builds under the same parent
        // `exclusive-store` via a dedicated sub-lock that never deadlocks with
        // the parent's `ExclusiveKeyLock`.
        freshness::NestedStoreWriteLock::UnderParent(gc::lock_nested_build(canonical_parent).ok()?)
    } else {
        freshness::NestedStoreWriteLock::Direct(gc::lock_key(canonical_parent).ok()?)
    };
    Some(Some(lock))
}

fn write_proof_for<'a>(
    canonical_parent: &Path,
    locked_stores: &[PathBuf],
    store_locks: &'a [freshness::NestedStoreWriteLock],
    acquired: &'a Option<freshness::NestedStoreWriteLock>,
) -> Option<freshness::StoreWriteProof<'a>> {
    if let Some(lock) = acquired.as_ref() {
        return Some(lock.as_write_proof());
    }
    locked_stores
        .iter()
        .position(|p| p == canonical_parent)
        .and_then(|pos| store_locks.get(pos))
        .map(freshness::NestedStoreWriteLock::as_write_proof)
}

fn alias_variant_target_dir(
    paths: &crate::core::SoldrPaths,
    raw_target: &str,
    args: &[String],
    locked_stores: &mut Vec<PathBuf>,
    store_locks: &mut Vec<freshness::NestedStoreWriteLock>,
) -> Option<(String, Option<freshness::PendingFreshnessStamp>)> {
    let target_path = Path::new(raw_target);
    let entry_name = target_path.file_name()?.to_str()?;
    let crate_name = crate::cache_lib::dylint_libraries_gc::variant_crate_name(entry_name)?;
    let parent = target_path.parent()?;
    let canonical_parent = parent.canonicalize().ok()?;
    let canonical_store_root = paths
        .root
        .join("dylint")
        .join("libraries")
        .canonicalize()
        .ok()?;
    if canonical_parent.parent() != Some(canonical_store_root.as_path())
        || !canonical_parent.join(".soldr-libraries").is_dir()
    {
        return None;
    }

    // ST-14: acquire exclusive write proof BEFORE mutating aliases or dirs,
    // and only retain it in `store_locks` if aliasing actually succeeds.
    let acquired_lock =
        acquire_nested_store_write_lock_if_needed(&canonical_parent, locked_stores)?;
    let write_proof = write_proof_for(
        &canonical_parent,
        locked_stores,
        store_locks,
        &acquired_lock,
    )?;

    let variant_path = canonical_parent.join(entry_name);
    let canonical_dir = canonical_parent.join(SHARED_TARGET_DIR);
    if !sanitize_canonical_dir(&canonical_parent, &canonical_dir, write_proof) {
        return None;
    }

    let aliased = match std::fs::symlink_metadata(&variant_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => create_variant_alias(
            &canonical_parent,
            &variant_path,
            &canonical_dir,
            SHARED_TARGET_DIR,
            write_proof,
        ),
        Ok(meta) if crate::platform::fs::links::is_link_or_reparse(&meta) => {
            verify_existing_variant_alias(
                &canonical_parent,
                &variant_path,
                &canonical_dir,
                crate_name,
                write_proof,
            )
        }
        Ok(meta) if meta.is_dir() => migrate_real_variant_dir(
            &canonical_parent,
            &variant_path,
            &canonical_dir,
            entry_name,
            SHARED_TARGET_DIR,
            write_proof,
        ),
        Ok(_) | Err(_) => None,
    }?;
    let (_, stamp) = freshness::reconcile_nested_build(Path::new(&aliased), args, write_proof);
    if let Some(lock) = acquired_lock {
        locked_stores.push(canonical_parent);
        store_locks.push(lock);
    }
    Some((aliased, stamp))
}

/// Reconcile a non-variant target dir inside a closure store (such as
/// `<store>/shared`, `<store>/<crate>`, or legacy `<store>/<channel>-<host>`)
/// so nested builds acquire the per-store lock and commit post-build
/// `.soldr-source-digest-<pkg>` stamps (LINT-06 / soldr#5767).
fn reconcile_non_aliased_store_target_dir(
    paths: &crate::core::SoldrPaths,
    raw_target: &str,
    args: &[String],
    locked_stores: &mut Vec<PathBuf>,
    store_locks: &mut Vec<freshness::NestedStoreWriteLock>,
) -> Option<(String, Option<freshness::PendingFreshnessStamp>)> {
    let target_path = Path::new(raw_target);
    let entry_name = target_path.file_name()?.to_str()?;
    if entry_name.starts_with('.')
        || crate::cache_lib::dylint_libraries_gc::variant_crate_name(entry_name).is_some()
    {
        return None;
    }
    let canonical_parent = target_path.parent()?.canonicalize().ok()?;
    let canonical_store_root = paths
        .root
        .join("dylint")
        .join("libraries")
        .canonicalize()
        .ok()?;
    if canonical_parent.parent() != Some(canonical_store_root.as_path())
        || !canonical_parent.join(".soldr-libraries").is_dir()
    {
        return None;
    }
    // ST-14: acquire exclusive write lock BEFORE creating `canonical_target`,
    // and retain it in `store_locks` only on success.
    let acquired_lock =
        acquire_nested_store_write_lock_if_needed(&canonical_parent, locked_stores)?;
    let write_proof = write_proof_for(
        &canonical_parent,
        locked_stores,
        store_locks,
        &acquired_lock,
    )?;
    let canonical_target = canonical_parent.join(entry_name);
    match std::fs::symlink_metadata(&canonical_target) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(&canonical_target).ok()?;
        }
        Ok(meta) if meta.is_dir() && !crate::platform::fs::links::is_link_or_reparse(&meta) => {}
        Ok(_) | Err(_) => return None,
    }
    let (_, stamp) = freshness::reconcile_nested_build(&canonical_target, args, write_proof);
    if let Some(lock) = acquired_lock {
        locked_stores.push(canonical_parent);
        store_locks.push(lock);
    }
    Some((canonical_target.to_string_lossy().into_owned(), stamp))
}

/// Ensure `<closure>/<crate>` is either absent or a real directory inside
/// `canonical_parent`. Escaping symlinks (including multi-hop escaping or
/// looping chains) and non-directory files are rejected untouched. Broken or
/// strictly-internal relative symlinks whose entire chain stays inside
/// `canonical_parent` are unlinked (link-only) so the canonical directory can
/// be created cleanly.
fn sanitize_canonical_dir(
    canonical_parent: &Path,
    canonical_dir: &Path,
    _write_proof: freshness::StoreWriteProof<'_>,
) -> bool {
    match std::fs::symlink_metadata(canonical_dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
        Ok(meta) if meta.is_dir() && !crate::platform::fs::links::is_link_or_reparse(&meta) => true,
        Ok(meta) if crate::platform::fs::links::is_link_or_reparse(&meta) => {
            // soldr#5286: a promotion that died before its exchange leaves a
            // link to itself here.
            let self_link = std::fs::read_link(canonical_dir)
                .is_ok_and(|target| canonical_dir.file_name() == Some(target.as_os_str()));
            if !self_link && !swap::is_strictly_internal_link_chain(canonical_parent, canonical_dir)
            {
                return false;
            }
            crate::platform::fs::links::remove(canonical_dir).is_ok()
        }
        Ok(_) => false,
    }
}

fn create_variant_alias(
    canonical_parent: &Path,
    variant_path: &Path,
    canonical_dir: &Path,
    crate_name: &str,
    write_proof: freshness::StoreWriteProof<'_>,
) -> Option<String> {
    let created_canonical = !canonical_dir.exists();
    std::fs::create_dir_all(canonical_dir).ok()?;
    match crate::platform::fs::links::create(crate_name, variant_path, true) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return verify_existing_variant_alias(
                canonical_parent,
                variant_path,
                canonical_dir,
                crate_name,
                write_proof,
            );
        }
        Err(_) => {
            if created_canonical {
                let _ = std::fs::remove_dir(canonical_dir);
            }
            return None;
        }
    }
    let resolved_canonical = canonical_dir.canonicalize().ok()?;
    if resolved_canonical.parent() != Some(canonical_parent)
        || variant_path.canonicalize().ok().as_ref() != Some(&resolved_canonical)
    {
        let _ = crate::platform::fs::links::remove(variant_path);
        if created_canonical {
            let _ = std::fs::remove_dir(canonical_dir);
        }
        return None;
    }
    Some(resolved_canonical.to_string_lossy().into_owned())
}

fn migrate_real_variant_dir(
    canonical_parent: &Path,
    variant_path: &Path,
    canonical_dir: &Path,
    entry_name: &str,
    crate_name: &str,
    write_proof: freshness::StoreWriteProof<'_>,
) -> Option<String> {
    // ST-13: keep `CargoLockGuard` alive continuously across promotion /
    // retirement instead of dropping it immediately inside `matches!`.
    let variant_idle = LockedIdleDir::try_acquire(variant_path)?;
    if !canonical_dir.exists() {
        promote_real_variant_dir(
            canonical_parent,
            variant_path,
            canonical_dir,
            crate_name,
            &variant_idle,
            write_proof,
        )
    } else {
        retire_duplicate_real_variant_dir(
            canonical_parent,
            variant_path,
            canonical_dir,
            entry_name,
            crate_name,
            variant_idle,
            write_proof,
        )
    }
}

fn promote_real_variant_dir(
    canonical_parent: &Path,
    variant_path: &Path,
    canonical_dir: &Path,
    crate_name: &str,
    variant_idle: &LockedIdleDir<'_>,
    _write_proof: freshness::StoreWriteProof<'_>,
) -> Option<String> {
    let alias = swap::AliasTargetName::parse(crate_name).ok()?;
    let parked = swap::park_variant(
        swap::VariantDirPath::new(variant_path),
        swap::ParkDestinationPath::new(canonical_dir),
        alias,
        variant_idle,
    )
    .ok()?;
    let resolved_canonical = canonical_dir.canonicalize().ok();
    let valid = resolved_canonical.as_ref().is_some_and(|resolved| {
        resolved.parent() == Some(canonical_parent)
            && variant_path.canonicalize().ok().as_ref() == Some(resolved)
    });
    if !valid {
        parked.restore();
        return None;
    }
    let committed = parked.commit();
    scrub_promoted_build_script_fingerprints(committed);
    resolved_canonical.map(|resolved| resolved.to_string_lossy().into_owned())
}

fn retire_duplicate_real_variant_dir(
    canonical_parent: &Path,
    variant_path: &Path,
    canonical_dir: &Path,
    entry_name: &str,
    crate_name: &str,
    variant_idle: LockedIdleDir<'_>,
    _write_proof: freshness::StoreWriteProof<'_>,
) -> Option<String> {
    // ST-13: hold `canonical_idle` continuously across retirement.
    let _canonical_idle = LockedIdleDir::try_acquire(canonical_dir)?;
    let alias = swap::AliasTargetName::parse(crate_name).ok()?;
    let nonce = RETIRING_VARIANT_NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let retired = canonical_parent.join(format!(
        "{}{entry_name}-{}-{nonce}",
        crate::cache_lib::dylint_libraries_gc::RETIRING_VARIANT_PREFIX,
        std::process::id(),
    ));
    let parked = swap::park_variant(
        swap::VariantDirPath::new(variant_path),
        swap::ParkDestinationPath::new(&retired),
        alias,
        &variant_idle,
    )
    .ok()?;
    let resolved_canonical = canonical_dir.canonicalize().ok();
    let valid = resolved_canonical.as_ref().is_some_and(|resolved| {
        resolved.parent() == Some(canonical_parent)
            && variant_path.canonicalize().ok().as_ref() == Some(resolved)
    });
    if !valid {
        parked.restore();
        return None;
    }
    let committed_retired = parked.commit();
    // On Windows open lock handles inside `retired` prevent deletion; on Unix
    // `variant_idle` stays alive across the swap and can be released once
    // `retired` is unreachable from `variant_path`.
    drop(variant_idle);
    let _ = crate::cache_lib::artifact_lease::remove_dir_all_exclusive(committed_retired);
    resolved_canonical.map(|resolved| resolved.to_string_lossy().into_owned())
}

/// Remove `run-build-script-*` fingerprint entries from a promoted build tree
/// (both legacy `.fingerprint/<pkg>/` and Cargo `build-dir-new-layout`
/// `build/<pkg>/<hash>/fingerprint/`) so Cargo re-executes build scripts
/// against the new canonical target path instead of reusing cached absolute
/// donor paths (mirrors `dylint_library_store_seed`). Never follows symlinks
/// or NTFS reparse points.
fn scrub_promoted_build_script_fingerprints(canonical_dir: &Path) {
    let release_dir = canonical_dir.join("release");
    if !freshness::is_real_dir(&release_dir) {
        return;
    }
    let fingerprint_root = release_dir.join(".fingerprint");
    if freshness::is_real_dir(&fingerprint_root) {
        if let Ok(packages) = std::fs::read_dir(&fingerprint_root) {
            for pkg in packages.flatten() {
                let pkg_path = pkg.path();
                if freshness::is_real_dir(&pkg_path) {
                    scrub_run_build_script_entries(&pkg_path);
                }
            }
        }
    }
    let build_root = release_dir.join("build");
    if freshness::is_real_dir(&build_root) {
        if let Ok(packages) = std::fs::read_dir(&build_root) {
            for pkg in packages.flatten() {
                let pkg_path = pkg.path();
                if !freshness::is_real_dir(&pkg_path) {
                    continue;
                }
                let Ok(units) = std::fs::read_dir(&pkg_path) else {
                    continue;
                };
                for unit in units.flatten() {
                    let fp_dir = unit.path().join("fingerprint");
                    if freshness::is_real_dir(&fp_dir) {
                        scrub_run_build_script_entries(&fp_dir);
                    }
                }
            }
        }
    }
}

fn scrub_run_build_script_entries(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("run-build-script-"))
        {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            let _ = if crate::platform::fs::links::is_link_or_reparse(&meta) {
                crate::platform::fs::links::remove(&path)
            } else if meta.is_dir() {
                crate::cache_lib::artifact_lease::remove_dir_all_exclusive(&path)
            } else {
                std::fs::remove_file(&path)
            };
        }
    }
}

fn verify_existing_variant_alias(
    canonical_parent: &Path,
    variant_path: &Path,
    canonical_dir: &Path,
    crate_name: &str,
    _write_proof: freshness::StoreWriteProof<'_>,
) -> Option<String> {
    let meta = std::fs::symlink_metadata(variant_path).ok()?;
    if !crate::platform::fs::links::is_link_or_reparse(&meta) {
        return None;
    }
    let link_target = std::fs::read_link(variant_path).ok();
    // Upgrade legacy per-crate aliases (`<crate>-<hash> -> <crate>`) onto the
    // shared closure target directory (`shared`, LINT-04 / soldr#5767).
    if link_target.as_deref() == Some(Path::new(crate_name)) && crate_name != SHARED_TARGET_DIR {
        std::fs::create_dir_all(canonical_dir).ok()?;
        crate::platform::fs::links::replace(SHARED_TARGET_DIR, variant_path, true).ok()?;
    } else if link_target.as_deref() == Some(Path::new(SHARED_TARGET_DIR))
        && !canonical_dir.is_dir()
    {
        std::fs::create_dir_all(canonical_dir).ok()?;
    }
    let canonical_meta = std::fs::symlink_metadata(canonical_dir).ok()?;
    if !canonical_meta.is_dir() || crate::platform::fs::links::is_link_or_reparse(&canonical_meta) {
        return None;
    }
    let resolved_canonical = canonical_dir.canonicalize().ok()?;
    if resolved_canonical.parent() == Some(canonical_parent)
        && variant_path.canonicalize().ok().as_ref() == Some(&resolved_canonical)
    {
        Some(resolved_canonical.to_string_lossy().into_owned())
    } else {
        None
    }
}

/// Front-door entry point: share the library build tree for this run and return
/// the per-key lease to hold across `cargo-dylint` publication and loading
/// (soldr#4488).
pub(crate) fn share_library_build(
    paths: &crate::core::SoldrPaths,
    workspace_root: &Path,
    target_dir: Option<&Path>,
    channel: &str,
    args: &[String],
) -> Option<LibraryStoreKeyLease> {
    let target_dir = target_dir?;
    if crate::dylint_libraries::library_directories(workspace_root)
        .is_ok_and(|libraries| libraries.is_empty())
    {
        return None;
    }
    let store_root = paths.root.join("dylint").join("libraries");
    let result = (|| -> Result<Option<LibraryStoreKeyLease>, Box<dyn std::error::Error>> {
        let targets = invocation_targets(workspace_root, args)?;
        // ADV5-10: ensure requested cross-target stdlibs BEFORE acquiring
        // `LibraryStoreKeyLease` so the per-key lock is NEVER held across
        // `RustupHomeGuard` / daemon `acquire_resident` / `rustup target add`.
        // Subsequent `dylint_target::ensure_targets` in the front door then
        // hits its lock-free fast path.
        if let Ok(explicit_targets) = crate::dylint_target::requested_targets_for_cargo(args) {
            if !explicit_targets.is_empty() {
                let _ = crate::dylint_target::pre_ensure_targets_if_toolchain_ready(
                    channel,
                    &explicit_targets,
                );
            }
        }
        let Some(inputs) = StoreInputs::resolve_cached(workspace_root, &store_root) else {
            return Ok(None);
        };
        // Dylint lint libraries are always host-native rustc compiler plugins
        // loaded by the host `dylint-driver`, never cross-compiled for the
        // analyzed `--target` triple. Keying the shared library store by the
        // host triple lets host and every cross-target lint pass reuse one
        // compiled set of lint cdylibs instead of rebuilding them N times
        // (soldr#4519 P0.0 S3).
        let host_triple = crate::pyo3_detect::host_triple();
        let abi = CompilerAbiIdentity::resolve(channel, host_triple);
        let Some(store) = inputs.store_dir_with_abi(&store_root, &abi, host_triple) else {
            return Ok(None);
        };
        // Per-key lock (soldr#4318, soldr#4488): other keys proceed in
        // parallel, and contention waits rather than falling back to a local
        // rebuild. The caller keeps the lock (shared for `--no-build` readers,
        // exclusive for publishers) past the upstream post-build
        // `copy_library` step, until the check has its own library copies.
        let key_lock = gc::lock_key(&store)?;
        let link_targets: Vec<PathBuf> = std::iter::once(target_dir.to_path_buf())
            .chain(
                targets
                    .into_iter()
                    .map(|target| target_dir.join(target.dir_segment())),
            )
            .collect();
        let any_local_tree = link_targets.iter().any(|target| {
            std::fs::symlink_metadata(target.join("dylint/libraries")).is_ok_and(|metadata| {
                metadata.is_dir() && !crate::platform::fs::links::is_link_or_reparse(&metadata)
            })
        });
        if !any_local_tree {
            if let Err(error) = seed::seed_store(
                &store_root,
                &store,
                &abi.channel_segment,
                host_triple,
                &inputs.libraries,
                &key_lock,
            ) {
                eprintln!(
                    "soldr: could not seed Dylint library store ({error}); sharing without a seed"
                );
            }
        }
        for target in &link_targets {
            link_libraries_dir_typed(
                WorktreeTargetDir::new(target),
                DylintStoreEntryDir::new(&store),
            )?;
            gc::register_link(target, &store, &key_lock)?;
        }
        if let Err(error) = seed::record_libraries(&store, &inputs.libraries, &key_lock) {
            eprintln!("soldr: could not record Dylint library inventory ({error})");
        }
        // Opportunistic: skipped when another prune holds the store lock, and
        // a failure to prune never abandons sharing (soldr#5296).
        if let Err(error) = gc::prune(&store_root, DEFAULT_STORE_KEEP, false) {
            eprintln!("soldr: could not prune the Dylint library store ({error})");
        }
        let skip_build = dylint_args_skip_library_build(args);
        let mode = if skip_build {
            // ADV5-04: atomically downgrade exclusive lock -> shared lock with
            // zero unlocked window, then verify the store directory still exists.
            let shared = key_lock.downgrade_shared()?;
            if !store.is_dir() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!(
                        "shared Dylint library store {} disappeared during lock downgrade",
                        store.display()
                    ),
                )
                .into());
            }
            KeyLeaseMode::Reader { _lock: shared }
        } else {
            let stamps = freshness::reconcile_store_libraries(
                &store,
                &inputs.libraries,
                &abi.channel_segment,
                host_triple,
                &abi,
                freshness::StoreWriteProof::Exclusive(&key_lock),
            );
            KeyLeaseMode::Publisher {
                lock: key_lock,
                pending_stamps: stamps,
            }
        };
        Ok(Some(LibraryStoreKeyLease {
            mode,
            libraries: inputs.libraries.len(),
            store,
        }))
    })();
    let lease = match result {
        Ok(lease) => lease,
        Err(error) => {
            eprintln!(
                "soldr: could not share Dylint library builds ({error}); building locally instead"
            );
            None
        }
    };
    if lease.is_none() {
        remove_dangling_library_links(workspace_root, target_dir, args);
    }
    lease
}

/// soldr#5296: the local build cannot create `dylint/libraries` over a link to
/// a removed store. Links that still resolve are left alone.
fn remove_dangling_library_links(workspace_root: &Path, target_dir: &Path, args: &[String]) {
    let targets = invocation_targets(workspace_root, args).unwrap_or_default();
    for target in std::iter::once(target_dir.to_path_buf()).chain(
        targets
            .iter()
            .map(|target| target_dir.join(target.dir_segment())),
    ) {
        let link = target.join("dylint").join("libraries");
        if let Err(error) = gc::remove_dangling_link(&link) {
            eprintln!("soldr: could not clean up {}: {error}", link.display());
        }
    }
}

/// Cargo CLI targets override configuration; always retain the host build above.
fn invocation_targets(
    root: &Path,
    args: &[String],
) -> Result<Vec<CargoTargetOutputName>, crate::core::SoldrError> {
    // Reuse Dylint's parser, considering targets on either side of its separator.
    let flattened: Vec<_> = args
        .iter()
        .filter(|arg| arg.as_str() != "--")
        .cloned()
        .collect();
    let mut forwarded = vec!["--".to_string()];
    forwarded.extend(flattened);
    let explicit = crate::dylint_target::requested_targets(&forwarded)?;
    if !explicit.is_empty() {
        return Ok(explicit
            .into_iter()
            .filter_map(|raw| CargoTargetOutputName::parse(&raw))
            .collect());
    }
    if let Ok(target) = crate::core::EnvKey::CargoBuildTarget.var() {
        if !target.trim().is_empty() {
            return Ok(CargoTargetOutputName::parse(&target).into_iter().collect());
        }
    }
    for ancestor in root.ancestors() {
        let config = ["config", "config.toml"]
            .into_iter()
            .map(|name| ancestor.join(".cargo").join(name))
            .find(|path| path.is_file());
        if let Some(config) = config {
            let text = std::fs::read_to_string(&config)?;
            let value: toml::Value = toml::from_str(&text).map_err(|error| {
                crate::core::SoldrError::InvalidConfiguration {
                    message: format!("failed to parse {}: {error}", config.display()),
                }
            })?;
            if let Some(target) = value.get("build").and_then(|v| v.get("target")) {
                let raw_targets: Vec<&str> = if let Some(target) = target.as_str() {
                    vec![target]
                } else {
                    target
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(toml::Value::as_str)
                        .collect()
                };
                // ADV5-07: validate every `[build].target` entry so an absolute
                // custom target JSON or path escape cannot escape `target_dir`.
                return Ok(raw_targets
                    .into_iter()
                    .filter_map(CargoTargetOutputName::parse)
                    .collect());
            }
        }
    }
    Ok(Vec::new())
}

#[path = "dylint_library_store_freshness.rs"]
mod freshness;
#[path = "dylint_library_store_gc.rs"]
mod gc;
#[path = "dylint_library_store_handoff.rs"]
mod handoff;
#[path = "dylint_library_store_metadata.rs"]
mod metadata;
#[path = "dylint_library_store_seed.rs"]
mod seed;
#[path = "dylint_library_store_swap.rs"]
mod swap;
#[path = "dylint_library_store_types.rs"]
mod types;
pub(crate) use freshness::NestedLibraryBuildGuard;
pub(crate) use gc::run;
pub(crate) use handoff::{take_over, LeaseHandoff, PublishedLibraries};

#[cfg(test)]
#[path = "dylint_library_store_hardening_tests.rs"]
mod hardening_tests;
#[cfg(test)]
#[path = "dylint_library_store_tests.rs"]
mod tests;
