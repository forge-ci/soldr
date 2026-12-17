//! `~/.soldr/` layout, `SoldrConfig` (`config.toml`), and the
//! `resolve_cargo_home` / `resolve_rustup_home` helpers.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;
use thiserror::Error;

use super::SoldrError;
use super::{home_dir, non_empty_env_path, soldr_root_from_env_var};

pub const SOLDR_CACHE_DIR_ENV_VAR: &str = "SOLDR_CACHE_DIR";
/// Optional override for the host-shared content-addressed toolchain store
/// (soldr#4516). When unset or empty, [`SoldrPaths::toolchain_store`] anchors
/// at `~/.soldr/toolchain-store` independent of `SOLDR_CACHE_DIR`.
pub const SOLDR_TOOLCHAIN_STORE_ENV_VAR: &str = "SOLDR_TOOLCHAIN_STORE";
/// Explicit location of the soldr-managed rustup home (soldr#4850).
pub const SOLDR_RUSTUP_HOME_ENV_VAR: &str = "SOLDR_RUSTUP_HOME";

/// Why the managed rustup home is where it is (soldr#4850).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RustupHomeAnchor {
    /// `SOLDR_RUSTUP_HOME`.
    Override,
    /// `~/.soldr/rustup`, shared by every `SOLDR_CACHE_DIR` root.
    Shared,
    /// `<root>/rustup`: scoped and synthetic roots, a lower-backed run, or a
    /// host with no home directory.
    Root,
}
/// Optional override for the host-shared immutable tools/SDK root (soldr#4744).
/// When unset or empty, [`SoldrPaths::shared_tools_root`] anchors at `~/.soldr`
/// independent of `SOLDR_CACHE_DIR` so distinct cache roots reuse stamped `bin/`
/// and `sdk/` trees and share verified extracted trees via hardlinks. Set to
/// `off` or `0` to disable host-level sharing and keep tools isolated per root.
pub const SOLDR_SHARED_TOOLS_DIR_ENV_VAR: &str = "SOLDR_SHARED_TOOLS_DIR";
const CARGO_ABORT_LOG_FILE: &str = "cargo-aborts.jsonl";
/// Persistent record of every small-tool probe (soldr#3389).
pub const SMALL_TOOL_LOG_FILE: &str = "small-tools.jsonl";

/// The home-anchored default root name: `~/.soldr`, for every build.
///
/// soldr#1597 once sent dev/manual builds to a separate `~/.soldr-dev` so a
/// locally built daemon could not collide with a managed one on the shared
/// state. That isolation now lives where it belongs: daemon routes, route
/// claims and the root-owner lock are keyed per daemon-image generation
/// (soldr#3374), so two builds share one root without stomping each other.
/// The separate root only cost a second, always-cold compile cache -- a source
/// build installed for daily use hit nothing the release build had cached.
/// An explicit `SOLDR_CACHE_DIR` still wins.
fn default_home_dir_name() -> &'static str {
    ".soldr"
}

/// The home-anchored default root (`~/.soldr`), ignoring `SOLDR_CACHE_DIR`
/// and `SOLDR_SCOPE`. Host-level bookkeeping about *other* roots (the private
/// root registry, soldr#4828) lives here.
pub fn default_root() -> Result<PathBuf, SoldrError> {
    home_dir().map(|home| home.join(default_home_dir_name()))
}

/// The soldr version segment used by per-version `~/.soldr/v<X.Y.Z>/**`
/// state. Source of truth for `SoldrPaths::versioned_root` and
/// `SoldrPaths::versioned_shims_dir`. See zackees/soldr#743 for the
/// layout RFC and zackees/soldr#742 for the first consumer.
///
/// Lives in `core` (not `fetch`, its historical home) so that `core`
/// has no upward edge into `fetch` (#1490 Phase 0, edge E1);
/// `fetch::MANAGED_SHIM_VERSION` remains as a re-export.
pub const MANAGED_SHIM_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone)]
pub struct SoldrPaths {
    pub root: PathBuf,
    unscoped_root: PathBuf,
    /// Home-anchored `~/.soldr` root when this instance came from an explicit
    /// unscoped `SOLDR_CACHE_DIR` pointing outside `~/.soldr` (soldr#4489 §4).
    /// Always `None` for the default `~/.soldr`, `with_root`, and `scoped`.
    global_home_root: Option<PathBuf>,
    pub bin: PathBuf,
    /// Directory holding the pinned-zccache install (issue #426). Lives at
    /// the user's home-anchored `~/.soldr/bin/` independent of
    /// `SOLDR_CACHE_DIR`, so a pin registered against the default cache dir
    /// remains visible to builds that re-root with `SOLDR_CACHE_DIR=/x`.
    /// For synthetic-root construction (`SoldrPaths::with_root`, used by
    /// tests) this collapses into `bin` so test isolation is preserved.
    pub pinned_bin: PathBuf,
    /// Directory holding the content-addressed toolchain store (soldr#4516).
    /// Resolves to `$SOLDR_TOOLCHAIN_STORE` when set and non-empty, otherwise
    /// anchored at the user's `~/.soldr/toolchain-store` independent of
    /// `SOLDR_CACHE_DIR`, so builds across cache roots share toolchain objects
    /// via hardlinks. Falls back to `root.join("toolchain-store")` only when no
    /// home directory exists. For synthetic-root construction
    /// (`SoldrPaths::with_root`, used by tests) and scoped roots
    /// (`SoldrPaths::scoped`, soldr#4308), this collapses to
    /// `root.join("toolchain-store")` so isolated runs never share writable
    /// state or write under `~/.soldr`.
    pub toolchain_store: PathBuf,
    /// The soldr-managed rustup home (soldr#4850). `$SOLDR_RUSTUP_HOME` when
    /// set and non-empty, otherwise `~/.soldr/rustup` independent of
    /// `SOLDR_CACHE_DIR`, so every private root reuses one set of installed
    /// toolchains instead of downloading its own. `<root>/rustup` for
    /// `with_root`, `scoped`, a run with `SOLDR_TOOLCHAIN_LOWER` set (its
    /// links are per root), and a host with no home directory. Concurrent
    /// users are serialized by the home lock (`rustup_home_lock`).
    rustup_home: PathBuf,
    rustup_home_anchor: RustupHomeAnchor,
    /// Host-shared root for immutable fetched `bin/`, `sdk/`, and verified
    /// extracted-tree caches (soldr#4744). Resolves to `$SOLDR_SHARED_TOOLS_DIR`
    /// when set and non-empty (with `off`/`0` collapsing to `root`), otherwise
    /// anchored at `~/.soldr` independent of `SOLDR_CACHE_DIR` (falling back to
    /// `root` when no home directory exists). For synthetic-root construction
    /// (`SoldrPaths::with_root`, used by tests) and scoped roots
    /// (`SoldrPaths::scoped`, soldr#4308), this collapses to `root` so isolated
    /// runs never share writable state or touch `~/.soldr`.
    pub shared_tools_root: PathBuf,
    pub cache: PathBuf,
    pub config_file: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SharedToolsOverride {
    Default,
    Disabled,
    Explicit(PathBuf),
}

fn shared_tools_override_from_env(value: Option<&OsStr>) -> SharedToolsOverride {
    match non_empty_env_path(value) {
        None => SharedToolsOverride::Default,
        Some(path)
            if path
                .to_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("off") || s == "0") =>
        {
            SharedToolsOverride::Disabled
        }
        Some(path) => SharedToolsOverride::Explicit(path),
    }
}

impl SoldrPaths {
    pub fn new() -> Result<Self, SoldrError> {
        Self::from_env_values_with_shared(
            crate::core::EnvKey::SoldrCacheDir.get_os().as_deref(),
            crate::core::EnvKey::SoldrToolchainStore.get_os().as_deref(),
            crate::core::EnvKey::SoldrSharedToolsDir.get_os().as_deref(),
        )
        .map(|paths| {
            paths.with_rustup_home_env(
                crate::core::EnvKey::SoldrRustupHome.get_os().as_deref(),
                crate::core::EnvKey::SoldrToolchainLower.get_os().as_deref(),
            )
        })
    }

    /// Apply `SOLDR_RUSTUP_HOME` and the lower rule to an unscoped instance.
    /// A scoped instance is left on its private `<root>/rustup`.
    fn with_rustup_home_env(
        mut self,
        rustup_home_value: Option<&OsStr>,
        lower_value: Option<&OsStr>,
    ) -> Self {
        if self.root != self.unscoped_root {
            return self;
        }
        if let Some(explicit) = non_empty_env_path(rustup_home_value) {
            self.rustup_home = explicit;
            self.rustup_home_anchor = RustupHomeAnchor::Override;
        } else if non_empty_env_path(lower_value).is_some() {
            self.rustup_home = self.root.join("rustup");
            self.rustup_home_anchor = RustupHomeAnchor::Root;
        }
        self
    }

    #[cfg(test)]
    fn from_env_values(
        cache_dir_value: Option<&OsStr>,
        toolchain_store_value: Option<&OsStr>,
    ) -> Result<Self, SoldrError> {
        Self::from_env_values_with_shared(cache_dir_value, toolchain_store_value, None)
    }

    fn from_env_values_with_shared(
        cache_dir_value: Option<&OsStr>,
        toolchain_store_value: Option<&OsStr>,
        shared_tools_value: Option<&OsStr>,
    ) -> Result<Self, SoldrError> {
        let env_root = soldr_root_from_env_var(cache_dir_value).transpose()?;
        let env_toolchain_store = non_empty_env_path(toolchain_store_value);
        let env_shared_tools = shared_tools_override_from_env(shared_tools_value);
        let paths = Self::from_env_root_and_home_with_stores(
            env_root,
            home_dir().map(|h| h.join(default_home_dir_name())),
            env_toolchain_store,
            env_shared_tools,
        )?;
        Ok(match super::scope::current_scope() {
            Some(scope) => paths.scoped(&scope),
            None => paths,
        })
    }

    /// soldr#4308: move every writable path under `<root>/scopes/<id>/`.
    /// `pinned_bin`, `toolchain_store`, and `shared_tools_root` all follow the
    /// scope root: a scope never sees another scope's writable state or writes
    /// under `~/.soldr`.
    #[must_use]
    pub fn scoped(&self, scope: &super::scope::ScopeId) -> Self {
        let mut paths = Self::with_root(scope.apply_to_root(&self.root));
        paths.pinned_bin = paths.bin.clone();
        paths.unscoped_root = self.unscoped_root.clone();
        paths
    }

    /// The soldr-managed rustup home: shared across roots by default, see
    /// the `rustup_home` field (soldr#4839, soldr#4850).
    pub fn managed_rustup_home(&self) -> PathBuf {
        self.rustup_home.clone()
    }

    /// Why [`Self::managed_rustup_home`] is where it is.
    pub fn rustup_home_anchor(&self) -> RustupHomeAnchor {
        self.rustup_home_anchor
    }

    /// The soldr-managed cargo home of this root (soldr#4842).
    pub fn managed_cargo_home(&self) -> PathBuf {
        self.root.join("cargo")
    }

    /// Root for public caches shared by scopes.
    pub fn unscoped_root(&self) -> &Path {
        &self.unscoped_root
    }

    /// Home `~/.soldr` root for global private-root registration (soldr#4489 §4).
    ///
    /// Returns `Some(home_soldr_root)` only when constructed via env with an
    /// explicit `SOLDR_CACHE_DIR` pointing outside `~/.soldr` and NOT under a
    /// scope. Always `None` for `SoldrPaths::with_root`, `SoldrPaths::scoped`,
    /// and the default `~/.soldr` root so synthetic/scoped runs never touch
    /// `~/.soldr/state.sqlite3`.
    pub fn global_registration_home_root(&self) -> Option<&Path> {
        self.global_home_root.as_deref()
    }

    /// Default extracted-tree cache directory (`<dir>/proxy/trees`).
    ///
    /// For unscoped runs this anchors at `shared_tools_root/proxy/trees`
    /// (`~/.soldr/proxy/trees` or `$SOLDR_SHARED_TOOLS_DIR/proxy/trees`,
    /// collapsing to `root/proxy/trees` for `SoldrPaths::with_root`), so
    /// distinct `SOLDR_CACHE_DIR` roots share verified extracted trees via
    /// hardlinks (soldr#4744). For scoped runs (`SoldrPaths::scoped`), it
    /// stays under `unscoped_root/proxy/trees` (preserving soldr#4322
    /// intra-root scope sharing without touching `$HOME/.soldr` when
    /// `SOLDR_CACHE_DIR` is set).
    #[must_use]
    pub fn default_extract_cache_dir(&self) -> PathBuf {
        if self.root != self.unscoped_root {
            self.unscoped_root.join("proxy/trees")
        } else {
            self.shared_tools_root.join("proxy/trees")
        }
    }

    /// Inner constructor split out so tests can inject explicit `env_root`
    /// and `home_root` values without mutating the process env. Other tests
    /// in this binary read HOME / USERPROFILE too, so global env mutation
    /// in a unit test races with parallel cases.
    #[cfg(test)]
    fn from_env_root_and_home(
        env_root: Option<PathBuf>,
        home_root: Result<PathBuf, SoldrError>,
    ) -> Result<Self, SoldrError> {
        Self::from_env_root_and_home_with_store(env_root, home_root, None)
    }

    #[cfg(test)]
    fn from_env_root_and_home_with_store(
        env_root: Option<PathBuf>,
        home_root: Result<PathBuf, SoldrError>,
        toolchain_store_override: Option<PathBuf>,
    ) -> Result<Self, SoldrError> {
        Self::from_env_root_and_home_with_stores(
            env_root,
            home_root,
            toolchain_store_override,
            SharedToolsOverride::Default,
        )
    }

    fn from_env_root_and_home_with_stores(
        env_root: Option<PathBuf>,
        home_root: Result<PathBuf, SoldrError>,
        toolchain_store_override: Option<PathBuf>,
        shared_tools_override: SharedToolsOverride,
    ) -> Result<Self, SoldrError> {
        let root = match (&env_root, &home_root) {
            (Some(env), _) => {
                reject_nested_cache_dir(env, home_root.as_deref().ok())?;
                env.clone()
            }
            (None, Ok(home)) => home.clone(),
            (None, Err(_)) => return Err(SoldrError::NoHomeDir),
        };
        // The pin must NOT move when SOLDR_CACHE_DIR overrides the rest of
        // the install root (issue #426 — pinned binaries are a machine-level
        // user preference, not per-cache-dir state). When no $HOME / no
        // USERPROFILE is available — e.g. a headless CI sandbox that relies
        // entirely on SOLDR_CACHE_DIR — fall back to the env-rooted bin/ so
        // the pin lives somewhere accessible; that env does lose the
        // cross-SOLDR_CACHE_DIR survival property, but it matches today's
        // behavior so nothing regresses.
        let pinned_bin = match &home_root {
            Ok(home) => home.join("bin"),
            Err(_) => root.join("bin"),
        };
        // soldr#4850: the managed rustup home is host-anchored too, so a
        // private SOLDR_CACHE_DIR root reuses installed toolchains.
        let (rustup_home, rustup_home_anchor) = match &home_root {
            Ok(home) => (home.join("rustup"), RustupHomeAnchor::Shared),
            Err(_) => (root.join("rustup"), RustupHomeAnchor::Root),
        };
        // Same host-anchoring rule for the toolchain store (soldr#4516),
        // with an explicit `SOLDR_TOOLCHAIN_STORE` override taking priority.
        let toolchain_store = match (toolchain_store_override, &home_root) {
            (Some(explicit), _) => explicit,
            (None, Ok(home)) => home.join("toolchain-store"),
            (None, Err(_)) => root.join("toolchain-store"),
        };
        let global_home_root = match (&env_root, &home_root) {
            (Some(env), Ok(home)) if !same_root_path(env, home) => Some(home.clone()),
            _ => None,
        };
        // Same host-anchoring rule for immutable fetched bin/ & sdk/ tools and
        // verified extracted trees (soldr#4744), with `SOLDR_SHARED_TOOLS_DIR`
        // override (or `off`/`0` opt-out).
        let shared_tools_root = match (shared_tools_override, &home_root) {
            (SharedToolsOverride::Disabled, _) => root.clone(),
            (SharedToolsOverride::Explicit(explicit), _) => explicit,
            (SharedToolsOverride::Default, Ok(home)) => home.clone(),
            (SharedToolsOverride::Default, Err(_)) => root.clone(),
        };
        Ok(Self {
            bin: root.join("bin"),
            pinned_bin,
            toolchain_store,
            rustup_home,
            rustup_home_anchor,
            shared_tools_root,
            cache: root.join("cache"),
            config_file: root.join("config.toml"),
            unscoped_root: root.clone(),
            global_home_root,
            root,
        })
    }

    pub fn with_root(root: PathBuf) -> Self {
        let bin = root.join("bin");
        Self {
            bin: bin.clone(),
            // Tests use synthetic roots and rely on the pin, toolchain store,
            // and shared tools root landing inside the test workspace. Collapse
            // them into `root` so isolation works; production goes through
            // `from_env_values_with_shared` which anchors them at the user's home.
            pinned_bin: bin,
            toolchain_store: root.join("toolchain-store"),
            rustup_home: root.join("rustup"),
            rustup_home_anchor: RustupHomeAnchor::Root,
            shared_tools_root: root.clone(),
            cache: root.join("cache"),
            config_file: root.join("config.toml"),
            unscoped_root: root.clone(),
            global_home_root: None,
            root,
        }
    }

    pub fn ensure_dirs(&self) -> Result<(), SoldrError> {
        std::fs::create_dir_all(&self.bin)?;
        std::fs::create_dir_all(&self.pinned_bin)?;
        std::fs::create_dir_all(&self.cache)?;
        super::spotlight::ensure_excluded(&self.cache);
        // soldr#4308: mount the read-only lower only when one is configured,
        // so the default layout is untouched.
        if let Some(lower) = super::scope::toolchain_lower() {
            super::scope::mount_lower_toolchains(&self.root, &self.managed_rustup_home(), &lower)?;
        }
        Ok(())
    }

    /// `<root>/logs/small-tools.jsonl` (soldr#3389).
    pub fn small_tool_log(&self) -> PathBuf {
        self.root.join("logs").join(SMALL_TOOL_LOG_FILE)
    }

    pub fn cargo_abort_log(&self) -> PathBuf {
        self.root.join("logs").join(CARGO_ABORT_LOG_FILE)
    }

    /// Per-version state root — `<root>/v<MANAGED_SHIM_VERSION>/`.
    ///
    /// Reserved for the layout RFC tracked at zackees/soldr#743 (per-soldr-version
    /// isolation of `shims/`, future `bin/`, `cache/`, `state.sqlite3`, etc.).
    /// This PR only exposes the accessor; existing top-level subdirs
    /// (`bin`, `cache`, `config_file`) are NOT migrated here. The first
    /// real consumer is `versioned_shims_dir` (zackees/soldr#742).
    pub fn versioned_root(&self) -> PathBuf {
        self.root.join(format!("v{}", MANAGED_SHIM_VERSION))
    }

    /// Per-version shim directory — `<versioned_root>/shims/`.
    ///
    /// Owned and populated by the `soldr shims` verb (zackees/soldr#742).
    /// Holds multicall `soldr` shims (hardlinked/copied under each tool
    /// name) for THIS soldr version. Multi-version soldr installs coexist
    /// cleanly because each version has its own subdir.
    pub fn versioned_shims_dir(&self) -> PathBuf {
        self.versioned_root().join("shims")
    }

    /// Load the soldr config from `config.toml` if it exists.
    ///
    /// A missing file intentionally keeps the historical default behavior,
    /// but an unreadable or malformed file is an error. Cleanup callers must
    /// never mistake a broken config for an absent one.
    // Cold path (config load happens once); boxing the error is not worth it.
    #[allow(clippy::result_large_err)]
    pub fn load_config(&self) -> Result<SoldrConfig, SoldrConfigLoadError> {
        SoldrConfig::load(&self.config_file)
    }
}

// ---------------------------------------------------------------------------
// Nested SOLDR_CACHE_DIR guard (soldr#4745)
// ---------------------------------------------------------------------------

/// Reject `SOLDR_CACHE_DIR` when it points to the `cache/` subdirectory of the
/// default `~/.soldr` root or of another existing soldr root (soldr#4745).
///
/// Confusing the env var name `SOLDR_CACHE_DIR` with the `cache/` subdir inside
/// a soldr root silently materializes a complete duplicate root
/// (`bin/`, `rustup/`, `cache/`, `state.sqlite3`, ...) inside `cache/`.
fn reject_nested_cache_dir(env_root: &Path, home_root: Option<&Path>) -> Result<(), SoldrError> {
    let normalized_env = absolutize_and_normalize(env_root);
    let canon_env = best_effort_canonicalize(&normalized_env);

    if let Some(home_root) = home_root {
        let home_cache = absolutize_and_normalize(&home_root.join("cache"));
        if normalized_env == home_cache || canon_env == best_effort_canonicalize(&home_cache) {
            return Err(nested_cache_dir_error(env_root, home_root));
        }
    }

    if is_cache_leaf(&normalized_env) {
        if let Some(parent) = normalized_env.parent() {
            if looks_like_soldr_root(parent) {
                return Err(nested_cache_dir_error(env_root, parent));
            }
        }
    }

    if is_cache_leaf(&canon_env) {
        if let Some(parent) = canon_env.parent() {
            if normalized_env.parent() != Some(parent) && looks_like_soldr_root(parent) {
                return Err(nested_cache_dir_error(env_root, parent));
            }
        }
    }

    Ok(())
}

fn nested_cache_dir_error(env_root: &Path, parent_root: &Path) -> SoldrError {
    let (env, parent) = (env_root.display(), parent_root.display());
    SoldrError::NestedCacheDir {
        message: format!(
            "{SOLDR_CACHE_DIR_ENV_VAR} points to '{env}', which is the cache/ subdirectory of the \
             soldr root '{parent}'; set {SOLDR_CACHE_DIR_ENV_VAR} to '{parent}' (or unset it) instead to avoid \
             nesting a duplicate soldr root"
        ),
    }
}

fn is_cache_leaf(path: &Path) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.eq_ignore_ascii_case("cache"))
}

fn absolutize_and_normalize(path: &Path) -> PathBuf {
    if path.is_absolute() {
        normalize_lexical(path)
    } else if let Ok(cwd) = std::env::current_dir() {
        normalize_lexical(&cwd.join(path))
    } else {
        normalize_lexical(path)
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !matches!(
                    out.components().next_back(),
                    Some(Component::RootDir | Component::Prefix(_))
                ) {
                    out.push(component.as_os_str());
                }
            }
            other @ (Component::Prefix(_) | Component::RootDir | Component::Normal(_)) => {
                out.push(other.as_os_str())
            }
        }
    }
    out
}

fn best_effort_canonicalize(normalized: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(normalized) {
        return canon;
    }
    let mut suffix = Vec::new();
    let mut cursor = normalized;
    while let (Some(parent), Some(name)) = (cursor.parent(), cursor.file_name()) {
        suffix.push(name);
        if let Ok(canon_parent) = std::fs::canonicalize(parent) {
            let mut result = canon_parent;
            for part in suffix.into_iter().rev() {
                result.push(part);
            }
            return result;
        }
        cursor = parent;
    }
    normalized.to_path_buf()
}

fn looks_like_soldr_root(dir: &Path) -> bool {
    if dir.join("state.sqlite3").is_file()
        || dir.join("builds.sqlite3").is_file()
        || dir.join("events.sqlite3").is_file()
        || dir.join("targets.sqlite3").is_file()
        || dir.join("config.toml").is_file()
        || dir.join("root-owner.lock").is_file()
        || dir.join("build-leases").is_dir()
    {
        return true;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        is_versioned_soldr_dir(&entry.file_name()) && entry.file_type().is_ok_and(|ft| ft.is_dir())
    })
}

fn is_versioned_soldr_dir(name: &OsStr) -> bool {
    let Some(rest) = name.to_str().and_then(|s| s.strip_prefix('v')) else {
        return false;
    };
    let mut parts = rest.split('.');
    let (Some(major), Some(minor), Some(patch)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let patch_digits = patch.split('-').next().unwrap_or("");
    !major.is_empty()
        && major.bytes().all(|b| b.is_ascii_digit())
        && !minor.is_empty()
        && minor.bytes().all(|b| b.is_ascii_digit())
        && !patch_digits.is_empty()
        && patch_digits.bytes().all(|b| b.is_ascii_digit())
}

// ---------------------------------------------------------------------------
// Config — `~/.soldr/config.toml`
// ---------------------------------------------------------------------------

/// Top-level soldr configuration. Currently carries the `[gc]` section
/// (issue #234), the `[auto_gc]` section (issue #323) and an optional
/// top-level `linker = "..."` field (issue #285); future sections can
/// be added freely.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SoldrConfig {
    #[serde(default)]
    pub gc: GcConfig,
    /// Automatic GC under disk pressure (issue #323).
    #[serde(default)]
    pub auto_gc: AutoGcConfig,
    /// User-configured linker choice for `soldr cargo ...`. Mirrors the
    /// `SOLDR_LINKER` env var; the env var wins when both are set.
    /// Accepted values: `default`, `ld`, `mold`, `rust-lld`, `reld`, `fast`.
    /// Unset defaults to `fast`, which resolves to reld (soldr#3262).
    #[serde(default)]
    pub linker: Option<crate::core::LinkerKind>,
    /// Cross-repo shared `soldr cook` artifact cache (issue #578, meta
    /// #579).
    #[serde(default)]
    pub cook: CookConfig,
    /// Per-tool optional manifest pins (issue #861). Keyed by tool name
    /// (`zccache`, `crgx`, `cargo-zigbuild`, ...). When a key is
    /// present, the v6 manifest resolver fetches that exact version
    /// instead of the leaf's `latest`. Missing keys = track `latest`.
    ///
    /// ```toml
    /// [pins]
    /// zccache = "1.12.5"
    /// crgx    = "0.1.0"
    /// ```
    #[serde(default)]
    pub pins: PinsConfig,
    /// Compile-concurrency limit (issue #1761). See
    /// [`crate::core::jobs`] for the full precedence chain.
    #[serde(default)]
    pub jobs: crate::core::jobs::JobsConfig,
    /// zccache cache-hit delivery mode (soldr#3407). See
    /// [`crate::core::materialization_mode`] for the precedence chain.
    #[serde(default)]
    pub zccache: crate::core::materialization_mode::ZccacheModeConfig,
    /// `soldr install` source-cache retention knobs (soldr#2310).
    #[serde(default)]
    pub install: InstallConfig,
    /// Eager background `prune-target --keep-latest` settings (soldr#3809).
    #[serde(default)]
    pub prune: PruneConfig,
}

/// `prune` section of `config.toml` (soldr#3809).
///
/// ```toml
/// [prune]
/// enabled   = true  # opt-out; on by default
/// idle_secs = 3600  # prune targets idle for at least 1 hour
/// ```
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PruneConfig {
    /// Whether the daemon eagerly runs keep-latest pruning on idle Cargo
    /// `target/` directories. Defaults to `true` (opt-out).
    #[serde(default = "PruneConfig::default_enabled")]
    pub enabled: bool,
    /// Minimum idle duration (in seconds since last build) before a target
    /// directory becomes eligible for eager keep-latest pruning.
    #[serde(default = "PruneConfig::default_idle_secs")]
    pub idle_secs: u64,
}

impl PruneConfig {
    pub const fn default_enabled() -> bool {
        true
    }
    pub const fn default_idle_secs() -> u64 {
        3600
    }
}

impl Default for PruneConfig {
    fn default() -> Self {
        Self {
            enabled: Self::default_enabled(),
            idle_secs: Self::default_idle_secs(),
        }
    }
}

/// `install` section of `config.toml` (soldr#2310).
///
/// ```toml
/// [install]
/// source_ttl_days = 2   # eager TTL for the git source cache
/// source_max_gb   = 5   # soft size cap, coldest-first eviction
/// ```
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct InstallConfig {
    /// Delete source-cache entries whose last-use is older than this,
    /// regardless of disk pressure (disposable cache).
    #[serde(default = "InstallConfig::default_source_ttl_days")]
    pub source_ttl_days: u64,
    /// Soft size cap for the install source cache, in gibibytes.
    #[serde(default = "InstallConfig::default_source_max_gb")]
    pub source_max_gb: u64,
}

impl InstallConfig {
    pub const fn default_source_ttl_days() -> u64 {
        2
    }
    pub const fn default_source_max_gb() -> u64 {
        5
    }
}

impl Default for InstallConfig {
    fn default() -> Self {
        Self {
            source_ttl_days: Self::default_source_ttl_days(),
            source_max_gb: Self::default_source_max_gb(),
        }
    }
}

/// `pins` section of `config.toml` (issue #861).
///
/// A flat `tool -> version` table that the v6 manifest resolver
/// consults before falling back to the leaf's `latest`. Stored
/// case-sensitively; soldr's tool keys are lowercased by convention.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct PinsConfig {
    pub tools: std::collections::HashMap<String, String>,
}

impl PinsConfig {
    /// Look up the pinned version for `tool`, returning `None` when
    /// the tool is not pinned (track `latest`) or the pin is empty.
    pub fn pin_for(&self, tool: &str) -> Option<&str> {
        match self.tools.get(tool) {
            Some(v) if !v.is_empty() => Some(v.as_str()),
            _ => None,
        }
    }

    /// True when no pins are declared.
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }
}

/// `cook` section of `config.toml` (issue #578).
///
/// ```toml
/// [cook]
/// auto_hydrate     = true   # default ON
/// max_total_gb     = 10
/// max_age_days     = 30
/// keep_per_origin  = 3
/// zstd_level       = 9
/// zstd_long_window = 27
/// ```
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CookConfig {
    /// Whether `soldr cargo ...` should pre-flight `CookLookup` against
    /// the daemon and hydrate `target/` on hit. The env var
    /// `SOLDR_COOK_AUTO_HYDRATE` and `rust-toolchain.toml`'s
    /// `[soldr.cook] auto_hydrate` setting override this. Default
    /// `true` (opt-out).
    #[serde(default = "CookConfig::default_auto_hydrate")]
    pub auto_hydrate: bool,
    /// Auto-GC size cap for `~/.soldr/cache/cook/`, in gibibytes.
    #[serde(default = "CookConfig::default_max_total_gb")]
    pub max_total_gb: u64,
    /// Auto-GC time bound; entries older than this are evicted unless
    /// protected by `keep_per_origin`.
    #[serde(default = "CookConfig::default_max_age_days")]
    pub max_age_days: u64,
    /// Auto-GC per-origin protection: the N newest entries for each
    /// normalized `origin_url` are always retained, even under size
    /// pressure.
    #[serde(default = "CookConfig::default_keep_per_origin")]
    pub keep_per_origin: u32,
    /// zstd compression level for cook artifacts. The default matches
    /// `cache_lib::cook_archive::COOK_ZSTD_LEVEL`. Surface here lets
    /// power users tune the trade-off; PR 3 reads the constant.
    #[serde(default = "CookConfig::default_zstd_level")]
    pub zstd_level: i32,
    /// zstd `--long=N` window log. The default matches
    /// `cache_lib::cook_archive::COOK_ZSTD_LONG_WINDOW`.
    #[serde(default = "CookConfig::default_zstd_long_window")]
    pub zstd_long_window: u32,
}

impl CookConfig {
    pub const fn default_auto_hydrate() -> bool {
        true
    }
    pub const fn default_max_total_gb() -> u64 {
        10
    }
    pub const fn default_max_age_days() -> u64 {
        30
    }
    pub const fn default_keep_per_origin() -> u32 {
        3
    }
    pub const fn default_zstd_level() -> i32 {
        3
    }
    pub const fn default_zstd_long_window() -> u32 {
        27
    }
}

impl Default for CookConfig {
    fn default() -> Self {
        Self {
            auto_hydrate: Self::default_auto_hydrate(),
            max_total_gb: Self::default_max_total_gb(),
            max_age_days: Self::default_max_age_days(),
            keep_per_origin: Self::default_keep_per_origin(),
            zstd_level: Self::default_zstd_level(),
            zstd_long_window: Self::default_zstd_long_window(),
        }
    }
}

/// `gc` section of `config.toml`.
///
/// ```toml
/// [gc]
/// allowlist_roots = ["~/dev", "/work/repos"]
/// ```
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GcConfig {
    /// Roots that `soldr gc` will consider for reclamation. If unset
    /// (or empty after expansion), callers should fall back to
    /// `~/dev`. `~` is expanded to the user's home directory.
    #[serde(default)]
    pub allowlist_roots: Option<Vec<String>>,
}

/// `auto_gc` section of `config.toml` (issue #323 — automatic GC under
/// disk pressure).
///
/// ```toml
/// [auto_gc]
/// enabled = true            # opt-out; on by default
/// trigger_free_gb = 20      # absolute floor (default also scales to 10%)
/// target_free_gb  = 30      # absolute floor (default also scales to 15%)
/// min_age_secs    = 3600    # never touch files modified in this window
/// ```
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AutoGcConfig {
    /// Whether soldr should automatically reclaim disk space when free
    /// space on a soldr-relevant volume drops below `trigger_free_gb`.
    /// Defaults to `true` (opt-out).
    #[serde(default = "AutoGcConfig::default_enabled")]
    pub enabled: bool,
    /// Absolute trigger floor in GiB. The default also scales to 10% of
    /// capacity; non-default values stay absolute unless a percentage is set.
    #[serde(default = "AutoGcConfig::default_trigger_free_gb")]
    pub trigger_free_gb: u64,
    /// Absolute target floor in GiB. The default also scales to 15% of
    /// capacity; non-default values stay absolute unless a percentage is set.
    #[serde(default = "AutoGcConfig::default_target_free_gb")]
    pub target_free_gb: u64,
    /// Optional percentage headroom, combined with the GiB floor. When
    /// absent, the default GiB threshold scales to 10% of capacity; a
    /// custom GiB threshold stays absolute. `0` selects absolute-only.
    #[serde(default)]
    pub trigger_free_percent: Option<u8>,
    /// Target percentage headroom. Like the trigger, an absent value
    /// scales the default GiB threshold (to 15%), preserving custom GiB
    /// thresholds. The effective target is never below the trigger.
    #[serde(default)]
    pub target_free_percent: Option<u8>,
    /// Floor applied uniformly to every age-based filter used by
    /// auto-GC. Files / directories modified within this many seconds
    /// of "now" are never touched.
    #[serde(default = "AutoGcConfig::default_min_age_secs")]
    pub min_age_secs: u64,
    /// Age-based eviction of idle workspace `target/` directories
    /// (soldr#4031, soldr#4489 §2). When non-zero, the background sweeper
    /// deletes every registered or discovered `target/` (under the GC
    /// allowlist roots) that has not been built for this many days,
    /// regardless of free space. Defaults to 3; `0` disables the pass.
    #[serde(default = "AutoGcConfig::default_stale_target_days")]
    pub stale_target_days: u64,
    /// Content-addressed dedupe of immutable `target/` artifacts across
    /// worktrees (soldr#4033): byte-identical `deps/*.rlib|rmeta` and
    /// build-script `out/` files are collapsed into one stored copy
    /// (reflink, or read-only hardlink for `deps/`). Runs in the same
    /// daily background pass as stale-target eviction. Defaults to `true`.
    #[serde(default = "AutoGcConfig::default_dedupe_targets")]
    pub dedupe_targets: bool,
    /// Optional GiB cap for Soldr-managed state (cache, targets, SDKs, broker copies; `0` = off; soldr#4579).
    #[serde(default)]
    pub max_total_gb: u64,
}

impl AutoGcConfig {
    pub const fn default_enabled() -> bool {
        true
    }
    pub const fn default_trigger_free_gb() -> u64 {
        20
    }
    pub const fn default_target_free_gb() -> u64 {
        30
    }
    pub const fn default_min_age_secs() -> u64 {
        3600
    }
    pub const fn default_stale_target_days() -> u64 {
        3
    }
    pub const fn default_dedupe_targets() -> bool {
        true
    }
}

impl Default for AutoGcConfig {
    fn default() -> Self {
        Self {
            enabled: Self::default_enabled(),
            trigger_free_gb: Self::default_trigger_free_gb(),
            target_free_gb: Self::default_target_free_gb(),
            trigger_free_percent: None,
            target_free_percent: None,
            min_age_secs: Self::default_min_age_secs(),
            stale_target_days: Self::default_stale_target_days(),
            dedupe_targets: Self::default_dedupe_targets(),
            max_total_gb: 0,
        }
    }
}

impl SoldrConfig {
    // Cold path (config load happens once); boxing the error is not worth it.
    #[allow(clippy::result_large_err)]
    pub fn load(path: &Path) -> Result<Self, SoldrConfigLoadError> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default())
            }
            Err(source) => {
                return Err(SoldrConfigLoadError::Read {
                    path: path.to_path_buf(),
                    source,
                })
            }
        };
        toml::from_str(&text).map_err(|source| SoldrConfigLoadError::Parse {
            path: path.to_path_buf(),
            source,
        })
    }
}

#[derive(Debug, Error)]
pub enum SoldrConfigLoadError {
    #[error("failed to read soldr config {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse soldr config {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
}

/// Resolve `$CARGO_HOME` if set and non-empty, otherwise `~/.cargo`.
pub fn resolve_cargo_home() -> Option<PathBuf> {
    let env = super::toolchain_homes::ToolchainEnv::from_process();
    if let Some(path) = non_empty_env_path(env.cargo_home.as_deref()) {
        return Some(path);
    }
    home_dir().ok().map(|home| home.join(".cargo"))
}

/// Resolve `$RUSTUP_HOME` if set and non-empty, otherwise `~/.rustup`.
pub fn resolve_rustup_home() -> Option<PathBuf> {
    let env = super::toolchain_homes::ToolchainEnv::from_process();
    if let Some(path) = non_empty_env_path(env.rustup_home.as_deref()) {
        return Some(path);
    }
    home_dir().ok().map(|home| home.join(".rustup"))
}

fn same_root_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    matches!(
        (std::fs::canonicalize(a), std::fs::canonicalize(b)),
        (Ok(ca), Ok(cb)) if ca == cb
    )
}

#[cfg(test)]
#[path = "paths_tests.rs"]
mod tests;
