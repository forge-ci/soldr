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
/// Held while `cargo-dylint` publishes (Cargo's build, Soldr's atomic
/// suffixed-library pre-placement, and upstream's post-build `copy_library`
/// check) and until the check loads its own copies of the libraries
/// ([`LeaseHandoff`], soldr#5338). Unrelated keys run independently.
pub(crate) struct LibraryStoreKeyLease {
    _lock: gc::LockFile,
    /// How many lint libraries this store entry is published for.
    libraries: usize,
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

static RETIRING_VARIANT_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Prepare `--target-dir` arguments for a nested `cargo` invocation inside an
/// active Dylint scope (soldr#5202, soldr#5243).
///
/// Upstream `cargo-dylint` 6.6+ builds each path lint library into
/// `<libraries_dir>/<pkg>-<16-hex>/`, where the 16-hex suffix hashes the
/// worktree's canonical absolute path. When `<libraries_dir>` points into a
/// Soldr-managed shared closure (`~/.soldr/dylint/libraries/<closure>/`),
/// every worktree otherwise mints a brand-new ~146 MiB build tree.
///
/// For nested `cargo build` invocations targeting `<closure>/<crate>-<16-hex>`,
/// this converges every worktree onto one canonical `<closure>/<crate>/`
/// directory (creating it, promoting an idle pre-existing real variant dir, or
/// retiring an idle duplicate real variant dir), links
/// `<closure>/<crate>-<16-hex>` -> `<crate>` with a relative directory link,
/// and rewrites `--target-dir` to `<closure>/<crate>` so Cargo and zccache
/// share one build tree across all worktrees while `cargo-dylint` still locates
/// its built `.so` via the link. Active real variant dirs holding `.cargo-lock`
/// and symlinked canonical targets escaping `<closure>` are left untouched.
pub(crate) fn prepare_nested_library_target_args(
    paths: &crate::core::SoldrPaths,
    args: &[String],
    in_dylint_scope: bool,
) -> Option<Vec<String>> {
    let building_libraries = crate::dylint_library_cache::explicit_building_libraries_env();
    if !crate::dylint_library_cache::is_nested_library_build_with_scope(args, in_dylint_scope) {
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
    if !sanitize_canonical_dir(&canonical_parent, &canonical_dir) {
        return None;
    }

    match std::fs::symlink_metadata(&variant_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            create_variant_alias(&canonical_parent, &variant_path, &canonical_dir, crate_name)
        }
        Ok(meta) if crate::platform::fs::links::is_link_or_reparse(&meta) => {
            verify_existing_variant_alias(
                &canonical_parent,
                &variant_path,
                &canonical_dir,
                crate_name,
            )
        }
        Ok(meta) if meta.is_dir() => migrate_real_variant_dir(
            &canonical_parent,
            &variant_path,
            &canonical_dir,
            entry_name,
            crate_name,
        ),
        Ok(_) | Err(_) => None,
    }
}

/// Ensure `<closure>/<crate>` is either absent or a real directory inside
/// `canonical_parent`. Escaping symlinks (including multi-hop escaping or
/// looping chains) and non-directory files are rejected untouched. Broken or
/// strictly-internal relative symlinks whose entire chain stays inside
/// `canonical_parent` are unlinked (link-only) so the canonical directory can
/// be created cleanly.
fn sanitize_canonical_dir(canonical_parent: &Path, canonical_dir: &Path) -> bool {
    match std::fs::symlink_metadata(canonical_dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
        Ok(meta) if meta.is_dir() && !crate::platform::fs::links::is_link_or_reparse(&meta) => true,
        Ok(meta) if crate::platform::fs::links::is_link_or_reparse(&meta) => {
            if !is_strictly_internal_link_chain(canonical_parent, canonical_dir) {
                return false;
            }
            crate::platform::fs::links::remove(canonical_dir).is_ok()
        }
        Ok(_) => false,
    }
}

enum LinkWalkSegment {
    Normal(std::ffi::OsString),
    Parent,
}

/// Walk `start_link` component-by-component under `canonical_parent` with a
/// bounded hop cap. Returns `true` only when every resolved hop is relative,
/// stays inside `canonical_parent`, avoids non-`NotFound` metadata errors, and
/// terminates within the hop limit.
fn is_strictly_internal_link_chain(canonical_parent: &Path, start_link: &Path) -> bool {
    const MAX_HOPS: usize = 16;
    let Ok(initial_rel) = start_link.strip_prefix(canonical_parent) else {
        return false;
    };
    let mut pending = std::collections::VecDeque::new();
    for component in initial_rel.components() {
        match component {
            std::path::Component::Normal(part) => {
                pending.push_back(LinkWalkSegment::Normal(part.to_os_string()));
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => return false,
        }
    }
    if pending.is_empty() {
        return false;
    }

    let mut resolved_parts: Vec<std::ffi::OsString> = Vec::new();
    let mut missing_depth = 0usize;
    let mut hops = 0usize;

    while let Some(segment) = pending.pop_front() {
        match segment {
            LinkWalkSegment::Parent => {
                if resolved_parts.pop().is_none() {
                    return false;
                }
                missing_depth = missing_depth.saturating_sub(1);
            }
            LinkWalkSegment::Normal(part) => {
                resolved_parts.push(part);
                if missing_depth > 0 {
                    missing_depth += 1;
                    continue;
                }
                let mut current = canonical_parent.to_path_buf();
                for segment in &resolved_parts {
                    current.push(segment);
                }
                match std::fs::symlink_metadata(&current) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        missing_depth = 1;
                    }
                    Err(_) => return false,
                    Ok(meta) if crate::platform::fs::links::is_link_or_reparse(&meta) => {
                        hops += 1;
                        if hops > MAX_HOPS {
                            return false;
                        }
                        let Ok(raw_target) = std::fs::read_link(&current) else {
                            return false;
                        };
                        resolved_parts.pop();
                        let mut target_segments = Vec::new();
                        for component in raw_target.components() {
                            match component {
                                std::path::Component::Normal(part) => {
                                    target_segments
                                        .push(LinkWalkSegment::Normal(part.to_os_string()));
                                }
                                std::path::Component::CurDir => {}
                                std::path::Component::ParentDir => {
                                    target_segments.push(LinkWalkSegment::Parent);
                                }
                                std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                                    return false
                                }
                            }
                        }
                        for next in target_segments.into_iter().rev() {
                            pending.push_front(next);
                        }
                    }
                    Ok(_) => {}
                }
            }
        }
    }
    true
}

fn create_variant_alias(
    canonical_parent: &Path,
    variant_path: &Path,
    canonical_dir: &Path,
    crate_name: &str,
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
) -> Option<String> {
    if !matches!(
        crate::cache_lib::cargo_lock::probe(variant_path),
        Ok(crate::cache_lib::cargo_lock::CargoLockProbe::Idle(_))
    ) {
        return None;
    }
    if !canonical_dir.exists() {
        promote_real_variant_dir(canonical_parent, variant_path, canonical_dir, crate_name)
    } else {
        retire_duplicate_real_variant_dir(
            canonical_parent,
            variant_path,
            canonical_dir,
            entry_name,
            crate_name,
        )
    }
}

fn promote_real_variant_dir(
    canonical_parent: &Path,
    variant_path: &Path,
    canonical_dir: &Path,
    crate_name: &str,
) -> Option<String> {
    std::fs::rename(variant_path, canonical_dir).ok()?;
    if crate::platform::fs::links::create(crate_name, variant_path, true).is_err() {
        let _ = std::fs::rename(canonical_dir, variant_path);
        return None;
    }
    let resolved_canonical = canonical_dir.canonicalize().ok();
    let valid = resolved_canonical.as_ref().is_some_and(|resolved| {
        resolved.parent() == Some(canonical_parent)
            && variant_path.canonicalize().ok().as_ref() == Some(resolved)
    });
    if !valid {
        let _ = crate::platform::fs::links::remove(variant_path);
        let _ = std::fs::rename(canonical_dir, variant_path);
        return None;
    }
    scrub_promoted_build_script_fingerprints(canonical_dir);
    resolved_canonical.map(|resolved| resolved.to_string_lossy().into_owned())
}

fn retire_duplicate_real_variant_dir(
    canonical_parent: &Path,
    variant_path: &Path,
    canonical_dir: &Path,
    entry_name: &str,
    crate_name: &str,
) -> Option<String> {
    if !matches!(
        crate::cache_lib::cargo_lock::probe(canonical_dir),
        Ok(crate::cache_lib::cargo_lock::CargoLockProbe::Idle(_))
    ) {
        return None;
    }
    let nonce = RETIRING_VARIANT_NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let retired = canonical_parent.join(format!(
        "{}{entry_name}-{}-{nonce}",
        crate::cache_lib::dylint_libraries_gc::RETIRING_VARIANT_PREFIX,
        std::process::id(),
    ));
    std::fs::rename(variant_path, &retired).ok()?;
    if crate::platform::fs::links::create(crate_name, variant_path, true).is_err() {
        let _ = std::fs::rename(&retired, variant_path);
        return None;
    }
    let resolved_canonical = canonical_dir.canonicalize().ok();
    let valid = resolved_canonical.as_ref().is_some_and(|resolved| {
        resolved.parent() == Some(canonical_parent)
            && variant_path.canonicalize().ok().as_ref() == Some(resolved)
    });
    if !valid {
        let _ = crate::platform::fs::links::remove(variant_path);
        let _ = std::fs::rename(&retired, variant_path);
        return None;
    }
    let _ = std::fs::remove_dir_all(&retired);
    resolved_canonical.map(|resolved| resolved.to_string_lossy().into_owned())
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_dir() && !crate::platform::fs::links::is_link_or_reparse(&meta))
}

/// Remove `run-build-script-*` fingerprint entries from a promoted build tree
/// so Cargo re-executes build scripts against the new canonical target path
/// instead of reusing cached absolute donor paths (mirrors
/// `dylint_library_store_seed`). Never follows symlinks or NTFS reparse points.
fn scrub_promoted_build_script_fingerprints(canonical_dir: &Path) {
    let release_dir = canonical_dir.join("release");
    if !is_real_dir(&release_dir) {
        return;
    }
    let fingerprint_root = release_dir.join(".fingerprint");
    if !is_real_dir(&fingerprint_root) {
        return;
    }
    let Ok(packages) = std::fs::read_dir(&fingerprint_root) else {
        return;
    };
    for pkg in packages.flatten() {
        let pkg_path = pkg.path();
        if !is_real_dir(&pkg_path) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&pkg_path) else {
            continue;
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
                    std::fs::remove_dir_all(&path)
                } else {
                    std::fs::remove_file(&path)
                };
            }
        }
    }
}

fn verify_existing_variant_alias(
    canonical_parent: &Path,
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
        // rebuild. The caller keeps the lock (shared for `--no-build` readers,
        // exclusive for publishers) past the upstream post-build
        // `copy_library` step, until the check has its own library copies.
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
        // Opportunistic: skipped when another prune holds the store lock, and
        // a failure to prune never abandons sharing (soldr#5296).
        if let Err(error) = gc::prune(&store_root, 4, false) {
            eprintln!("soldr: could not prune the Dylint library store ({error})");
        }
        let retained_lock = if dylint_args_skip_library_build(args) {
            drop(key_lock);
            gc::lock_key_shared(&store)?
        } else {
            key_lock
        };
        Ok(Some(LibraryStoreKeyLease {
            _lock: retained_lock,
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
    for target in std::iter::once(target_dir.to_path_buf())
        .chain(targets.iter().map(|triple| target_dir.join(triple)))
    {
        let link = target.join("dylint").join("libraries");
        // Avoid creating lock directories for absent targets. A publisher that
        // already owns the destination will repair it; never race its rename.
        if std::fs::symlink_metadata(&link).is_err() {
            continue;
        }
        let _publication = match gc::try_lock_key(&link) {
            Ok(Some(lock)) => lock,
            Ok(None) => continue,
            Err(error) => {
                eprintln!(
                    "soldr: could not lock {} for cleanup: {error}",
                    link.display()
                );
                continue;
            }
        };
        let dangling = std::fs::symlink_metadata(&link)
            .is_ok_and(|meta| crate::platform::fs::links::is_link_or_reparse(&meta))
            && std::fs::metadata(&link)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
        if dangling {
            if let Err(error) = crate::platform::fs::links::remove_if_exists(&link) {
                eprintln!(
                    "soldr: could not remove the dangling Dylint library link {} ({error})",
                    link.display()
                );
            }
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
#[path = "dylint_library_store_handoff.rs"]
mod handoff;
#[path = "dylint_library_store_metadata.rs"]
mod metadata;
#[path = "dylint_library_store_seed.rs"]
mod seed;
pub(crate) use gc::run;
pub(crate) use handoff::{take_over, LeaseHandoff, PublishedLibraries};

#[cfg(test)]
#[path = "dylint_library_store_tests.rs"]
mod tests;
