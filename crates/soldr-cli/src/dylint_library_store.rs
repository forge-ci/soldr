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
        let library_label = match library.strip_prefix(workspace_root) {
            Ok(rel) => rel.to_string_lossy().replace('\\', "/"),
            Err(_) => library.file_name()?.to_string_lossy().into_owned(),
        };
        hash_input(&mut hasher, b"library", library_label.as_bytes());
        hash_input(&mut hasher, b"manifest", &manifest);
        hash_input(&mut hasher, b"lock", &lock);
        for ancestor in library.ancestors() {
            for name in [".cargo/config", ".cargo/config.toml"] {
                let config_path = ancestor.join(name);
                let label = match config_path.strip_prefix(workspace_root) {
                    Ok(rel) => format!("workspace:{}", rel.to_string_lossy().replace('\\', "/")),
                    Err(_) => config_path.to_string_lossy().into_owned(),
                };
                hash_cargo_config(&mut hasher, &config_path, label.as_bytes())?;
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
            hash_cargo_config(
                &mut hasher,
                &config_path,
                config_path.as_os_str().as_encoded_bytes(),
            )?;
        }
    }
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
            name.starts_with("CARGO_") || name.starts_with("RUSTUP_")
        })
        .collect();
    variables.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, value) in variables {
        hash_input(
            &mut hasher,
            name.as_encoded_bytes(),
            value.as_encoded_bytes(),
        );
    }
    Some(hasher.finalize().to_hex())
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
    hasher.update(rel.to_portable_string().as_bytes());
}

/// Files whose content decides what a lint library's build tree contains.
const KEY_FILES: &[&str] = &["Cargo.toml", "rust-toolchain", "rust-toolchain.toml"];

/// The store directory for `workspace_root`'s declared libraries under
/// `channel`, or `None` when the workspace declares no path libraries.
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

fn store_dir_for_target(
    store_root: &Path,
    workspace_root: &Path,
    channel: &str,
    triple: &str,
) -> Option<PathBuf> {
    let inputs = StoreInputs::resolve(workspace_root)?;
    Some(inputs.store_dir(store_root, channel, triple))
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

    fn store_dir(&self, store_root: &Path, channel: &str, triple: &str) -> PathBuf {
        let Self { libraries, closure } = self;
        let mut hasher = Sha256Hasher::new();
        hasher.update(b"soldr-dylint-libraries-v2\0");
        hasher.update(channel.as_bytes());
        hasher.update(b"\0target\0");
        hasher.update(triple.as_bytes());
        hasher.update(closure.as_bytes());
        for library in libraries {
            // The key names the library by its portable relative directory name
            // via `WorkspaceRelPath`, never by its checkout-absolute path: a
            // subtree worker roots the repository one level down (`sub/dylints/one`
            // instead of `dylints/one`), and the bytes are identical, so keying
            // on an absolute path made it rebuild the whole 350 MB tree for a
            // layout difference alone. Two libraries in one workspace can never
            // share a directory name.
            let name = library.file_name().unwrap_or_else(|| library.as_os_str());
            if let Ok(rel) = crate::core::WorkspaceRelPath::parse(name) {
                hash_workspace_rel_path(&mut hasher, &rel);
            } else {
                hasher.update(b"\0lib\0");
                hasher.update(name.to_string_lossy().replace('\\', "/").as_bytes());
            }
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
        store_root.join(format!("{channel}-{triple}-{key}"))
    }
}

/// Link `<target_dir>/dylint/libraries` to `store`. Any pre-existing real
/// directory is discarded rather than adopted so foreign libraries never
/// pollute a keyed shared store (soldr#4938).
pub(crate) fn link_libraries_dir(target_dir: &Path, store: &Path) -> std::io::Result<()> {
    let link = target_dir.join("dylint").join("libraries");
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
            std::fs::remove_dir_all(&link)?;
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

/// Active per-key coordination lease for a shared Dylint library store entry
/// (soldr#4488).
///
/// Held across the `cargo-dylint` run so publication (including Cargo's build,
/// Soldr's atomic suffixed-library pre-placement, and upstream's post-build
/// `copy_library` check) and library loading stay coordinated per key while
/// unrelated keys run independently.
pub(crate) struct LibraryStoreKeyLease {
    _lock: gc::LockFile,
    store: PathBuf,
}

impl LibraryStoreKeyLease {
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

/// Prepare `--target-dir` arguments for a nested `cargo` invocation inside an
/// active Dylint scope (soldr#5243).
///
/// Upstream `cargo-dylint` 6.6+ builds each path lint library into
/// `<libraries_dir>/<pkg>-<16-hex>/`, where the 16-hex suffix hashes the
/// worktree's canonical absolute path. When `<libraries_dir>` points into a
/// Soldr-managed shared closure (`~/.soldr/dylint/libraries/<closure>/`),
/// every worktree otherwise mints a brand-new ~146 MiB build tree.
///
/// For nested `cargo build` invocations targeting a non-existent (or already
/// aliased) `<closure>/<crate>-<16-hex>`, this creates one canonical
/// `<closure>/<crate>/` directory, links `<closure>/<crate>-<16-hex>` ->
/// `<crate>` with a relative directory link, and rewrites `--target-dir` to
/// `<closure>/<crate>` so Cargo and zccache reuse one build tree across all
/// worktrees while `cargo-dylint` still locates its built `.so` via the link.
/// Pre-existing real variant directories are left untouched for GC to drain.
pub(crate) fn prepare_nested_library_target_args(
    paths: &crate::core::SoldrPaths,
    args: &[String],
    is_cargo_build: bool,
    in_dylint_scope: bool,
) -> Option<Vec<String>> {
    let building_libraries = crate::core::EnvKey::DylintBuildingLibraries
        .var()
        .is_ok_and(|value| crate::core::flag_value(&value));
    if !(is_cargo_build && (in_dylint_scope || building_libraries)) {
        return building_libraries
            .then(|| crate::dylint_library_cache::canonical_target_args(args));
    }

    let mut rewritten = args.to_vec();
    let mut changed = false;
    let mut index = 0;
    while index < rewritten.len() {
        if rewritten[index] == "--" {
            break;
        }
        if rewritten[index] == "--target-dir" {
            if let Some(value) = rewritten.get_mut(index + 1) {
                if let Some(aliased) = alias_variant_target_dir(paths, value) {
                    *value = aliased;
                    changed = true;
                }
            }
            index += 2;
        } else if let Some(value) = rewritten[index].strip_prefix("--target-dir=") {
            if let Some(aliased) = alias_variant_target_dir(paths, value) {
                rewritten[index] = format!("--target-dir={aliased}");
                changed = true;
            }
            index += 1;
        } else {
            index += 1;
        }
    }

    if building_libraries {
        Some(crate::dylint_library_cache::canonical_target_args(
            &rewritten,
        ))
    } else if changed {
        Some(rewritten)
    } else {
        None
    }
}

fn alias_variant_target_dir(paths: &crate::core::SoldrPaths, raw_target: &str) -> Option<String> {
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

    let variant_path = canonical_parent.join(entry_name);
    let canonical_dir = canonical_parent.join(crate_name);
    match std::fs::symlink_metadata(&canonical_dir) {
        Ok(meta) if !meta.is_dir() || crate::platform::fs::links::is_link_or_reparse(&meta) => {
            return None;
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }

    match std::fs::symlink_metadata(&variant_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let created_canonical = !canonical_dir.exists();
            std::fs::create_dir_all(&canonical_dir).ok()?;
            match crate::platform::fs::links::create(crate_name, &variant_path, true) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    return verify_existing_variant_alias(
                        &variant_path,
                        &canonical_dir,
                        crate_name,
                    );
                }
                Err(_) => {
                    if created_canonical {
                        let _ = std::fs::remove_dir(&canonical_dir);
                    }
                    return None;
                }
            }
            let resolved_canonical = canonical_dir.canonicalize().ok()?;
            if resolved_canonical.parent() != Some(canonical_parent.as_path())
                || variant_path.canonicalize().ok().as_ref() != Some(&resolved_canonical)
            {
                let _ = crate::platform::fs::links::remove(&variant_path);
                if created_canonical {
                    let _ = std::fs::remove_dir(&canonical_dir);
                }
                return None;
            }
            Some(resolved_canonical.to_string_lossy().into_owned())
        }
        Ok(meta) if crate::platform::fs::links::is_link_or_reparse(&meta) => {
            verify_existing_variant_alias(&variant_path, &canonical_dir, crate_name)
        }
        Ok(_) | Err(_) => None,
    }
}

fn verify_existing_variant_alias(
    variant_path: &Path,
    canonical_dir: &Path,
    crate_name: &str,
) -> Option<String> {
    let meta = std::fs::symlink_metadata(variant_path).ok()?;
    if !crate::platform::fs::links::is_link_or_reparse(&meta) {
        return None;
    }
    if std::fs::read_link(variant_path).ok().as_deref() == Some(Path::new(crate_name))
        && !canonical_dir.is_dir()
    {
        std::fs::create_dir_all(canonical_dir).ok()?;
    }
    let canonical_meta = std::fs::symlink_metadata(canonical_dir).ok()?;
    if !canonical_meta.is_dir() || crate::platform::fs::links::is_link_or_reparse(&canonical_meta) {
        return None;
    }
    let resolved_canonical = canonical_dir.canonicalize().ok()?;
    if variant_path.canonicalize().ok().as_ref() == Some(&resolved_canonical) {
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
        let store = inputs.store_dir(&store_root, channel, host_triple);
        // Per-key lock (soldr#4318, soldr#4488): other keys proceed in
        // parallel, and contention waits rather than falling back to a local
        // rebuild. Retain the lock across `cargo-dylint` (shared for
        // `--no-build` readers, exclusive for publishers) so the upstream
        // post-build `copy_library` step and driver loading stay coordinated.
        let key_lock = gc::lock_key(&store)?;
        let link_targets: Vec<PathBuf> = std::iter::once(target_dir.to_path_buf())
            .chain(targets.into_iter().map(|triple| target_dir.join(triple)))
            .collect();
        let any_local_tree = link_targets.iter().any(|target| {
            std::fs::symlink_metadata(target.join("dylint/libraries")).is_ok_and(|metadata| {
                metadata.is_dir() && !crate::platform::fs::links::is_link_or_reparse(&metadata)
            })
        });
        if !any_local_tree {
            if let Err(error) =
                seed::seed_store(&store_root, &store, channel, host_triple, &inputs.libraries)
            {
                eprintln!(
                    "soldr: could not seed Dylint library store ({error}); sharing without a seed"
                );
            }
        }
        for target in &link_targets {
            link_libraries_dir(target, &store)?;
            gc::register_link(target, &store)?;
        }
        if let Err(error) = seed::record_libraries(&store, &inputs.libraries) {
            eprintln!("soldr: could not record Dylint library inventory ({error})");
        }
        // Opportunistic: skipped when another prune holds the store lock.
        gc::prune(&store_root, 4, false)?;
        let retained_lock = if dylint_args_skip_library_build(args) {
            drop(key_lock);
            gc::lock_key_shared(&store)?
        } else {
            key_lock
        };
        Ok(Some(LibraryStoreKeyLease {
            _lock: retained_lock,
            store,
        }))
    })();
    match result {
        Ok(lease) => lease,
        Err(error) => {
            eprintln!(
                "soldr: could not share Dylint library builds ({error}); building locally instead"
            );
            None
        }
    }
}

/// Cargo CLI targets override configuration; always retain the host build above.
fn invocation_targets(
    root: &Path,
    args: &[String],
) -> Result<Vec<String>, crate::core::SoldrError> {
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
        return Ok(explicit);
    }
    if let Ok(target) = crate::core::EnvKey::CargoBuildTarget.var() {
        if !target.is_empty() {
            return Ok(vec![target]);
        }
    }
    for ancestor in root.ancestors() {
        let config = ["config", "config.toml"]
            .into_iter()
            .map(|name| ancestor.join(".cargo").join(name))
            .find(|path| path.is_file());
        if let Some(config) = config {
            let text = std::fs::read_to_string(&config)
                .map_err(|e| crate::core::SoldrError::Other(e.to_string()))?;
            let value: toml::Value =
                toml::from_str(&text).map_err(|e| crate::core::SoldrError::Other(e.to_string()))?;
            if let Some(target) = value.get("build").and_then(|v| v.get("target")) {
                return Ok(if let Some(target) = target.as_str() {
                    vec![target.to_string()]
                } else {
                    target
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                });
            }
        }
    }
    Ok(Vec::new())
}

#[path = "dylint_library_store_gc.rs"]
mod gc;
#[path = "dylint_library_store_metadata.rs"]
mod metadata;
#[path = "dylint_library_store_seed.rs"]
mod seed;
pub(crate) use gc::run;

#[cfg(test)]
#[path = "dylint_library_store_tests.rs"]
mod tests;
