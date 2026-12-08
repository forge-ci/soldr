//! `SOLDR_SCOPE` and `SOLDR_TOOLCHAIN_LOWER` (soldr#4308).
//!
//! `SOLDR_SCOPE=<id>` moves every writable soldr path under
//! `<root>/scopes/<id>/`: the state root itself, the pinned bin, the broker
//! directory and socket, and the Dylint target lock. Unset (or empty) keeps
//! today's layout byte for byte.
//!
//! `SOLDR_TOOLCHAIN_LOWER=<dir>` names a read-only directory where stamped
//! toolchains and tool bundles (for
//! example the managed LLVM, `<leaf>/.complete`) are found. soldr never
//! writes there: a stamped toolchain
//! (`toolchains/<channel>[-<host>]/.soldr-toolchain-complete`, the layout
//! setup-soldr#715 writes) counts as installed, and a component or
//! target missing from it is a [`ReadOnlyLowerError`] before any rustup call.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

use thiserror::Error;

/// Selects the scope; see the module docs.
pub const SOLDR_SCOPE_ENV_VAR: &str = "SOLDR_SCOPE";
/// Read-only toolchain source; see the module docs.
pub const SOLDR_TOOLCHAIN_LOWER_ENV_VAR: &str = "SOLDR_TOOLCHAIN_LOWER";
/// The scope id soldr hands to the compiler cache.
pub const ZCCACHE_SCOPE_ENV_VAR: &str = "ZCCACHE_SCOPE";
/// The compiler-cache directory soldr hands to the compiler cache.
pub const ZCCACHE_CACHE_DIR_ENV_VAR: &str = "ZCCACHE_CACHE_DIR";
/// Directory under the root that holds every scope.
pub const SCOPES_DIR_NAME: &str = "scopes";
/// Stamp that marks a complete toolchain in the lower (setup-soldr#715).
pub const LOWER_TOOLCHAIN_STAMP: &str = ".soldr-toolchain-complete";

/// A sanitized scope id: only `[A-Za-z0-9._-]`, never `.` or `..`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeId(String);

impl ScopeId {
    /// Sanitize `raw`: every character outside `[A-Za-z0-9._-]` becomes `_`.
    /// Empty input means no scope. An id made only of dots would name the
    /// root or its parent, so it is mapped to underscores too.
    #[must_use]
    pub fn sanitize(raw: &str) -> Option<Self> {
        if raw.is_empty() {
            return None;
        }
        let mut id: String = raw
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        if id.chars().all(|c| c == '.') {
            id = "_".repeat(id.len());
        }
        Some(Self(id))
    }

    /// The sanitized id.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// `<root>/scopes/<id>`. Idempotent: a root that already ends in
    /// `scopes/<id>` (a child soldr that inherited both the scoped
    /// `SOLDR_CACHE_DIR` and `SOLDR_SCOPE`) is returned unchanged.
    #[must_use]
    pub fn apply_to_root(&self, root: &Path) -> PathBuf {
        let mut tail = root.components().rev();
        let leaf = tail.next();
        let parent = tail.next();
        let already_scoped = matches!(
            (leaf, parent),
            (Some(Component::Normal(leaf)), Some(Component::Normal(parent)))
                if leaf == OsStr::new(&self.0) && parent == OsStr::new(SCOPES_DIR_NAME)
        );
        if already_scoped {
            root.to_path_buf()
        } else {
            root.join(SCOPES_DIR_NAME).join(&self.0)
        }
    }
}

/// Parse a raw `SOLDR_SCOPE` value.
#[must_use]
pub fn scope_from_env_value(value: Option<&OsStr>) -> Option<ScopeId> {
    ScopeId::sanitize(&value?.to_string_lossy())
}

/// The process's active scope, if any.
#[must_use]
pub fn current_scope() -> Option<ScopeId> {
    scope_from_env_value(std::env::var_os(SOLDR_SCOPE_ENV_VAR).as_deref())
}

/// The process's read-only toolchain lower, if any.
#[must_use]
pub fn toolchain_lower() -> Option<PathBuf> {
    super::non_empty_env_path(std::env::var_os(SOLDR_TOOLCHAIN_LOWER_ENV_VAR).as_deref())
}

/// The stamped toolchain directory for `channel` inside `lower`, if one is
/// complete. Both `toolchains/<channel>` and rustup's host-qualified
/// `toolchains/<channel>-<host>` spellings are accepted.
#[must_use]
pub fn lower_toolchain_dir_in(lower: &Path, channel: &str, host: &str) -> Option<PathBuf> {
    let toolchains = lower.join("toolchains");
    [
        toolchains.join(channel),
        toolchains.join(format!("{channel}-{host}")),
    ]
    .into_iter()
    .find(|dir| dir.join(LOWER_TOOLCHAIN_STAMP).is_file())
}

/// Is `component` installed in the stamped lower toolchain `dir`? Reads
/// rustup's `lib/rustlib/components` list, whose entries are
/// `<component>-<target>` (or the bare component name).
#[must_use]
pub fn lower_toolchain_has_component(dir: &Path, component: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(dir.join("lib").join("rustlib").join("components"))
    else {
        return false;
    };
    let wanted = component.trim_end_matches("-preview");
    text.lines().map(str::trim).any(|line| {
        line == component
            || line.starts_with(&format!("{component}-"))
            || line == wanted
            || line.starts_with(&format!("{wanted}-"))
    })
}

/// Is the `rust-std` for `target` installed in the stamped lower toolchain?
#[must_use]
pub fn lower_toolchain_has_target(dir: &Path, target: &str) -> bool {
    dir.join("lib").join("rustlib").join(target).is_dir()
}

/// soldr#4308: hand the active scope id to a child (`SOLDR_SCOPE` and
/// `ZCCACHE_SCOPE`). Returns whether a scope is active; a no-op without one,
/// so the unscoped child environment is unchanged.
pub fn apply_scope_id_env(command: &mut std::process::Command) -> bool {
    let Some(scope) = current_scope() else {
        return false;
    };
    command.env(SOLDR_SCOPE_ENV_VAR, scope.as_str());
    command.env(ZCCACHE_SCOPE_ENV_VAR, scope.as_str());
    true
}

/// [`apply_scope_id_env`] plus a per-scope `ZCCACHE_CACHE_DIR` under `paths`,
/// for the daemon that hosts the scope's compiler cache.
pub fn apply_scope_daemon_env(command: &mut std::process::Command, paths: &super::SoldrPaths) {
    if apply_scope_id_env(command) {
        command.env(ZCCACHE_CACHE_DIR_ENV_VAR, paths.cache.join("zccache"));
    }
}

/// A write that would land inside the read-only lower.
#[derive(Debug, Error, PartialEq, Eq)]
#[error(
    "soldr: {what} is missing from the read-only toolchain lower {lower} \
     (toolchain {channel}); soldr never writes into {SOLDR_TOOLCHAIN_LOWER_ENV_VAR}. \
     Add it to the lower image, or unset {SOLDR_TOOLCHAIN_LOWER_ENV_VAR} to install it \
     into a writable root"
)]
pub struct ReadOnlyLowerError {
    /// `component clippy` / `target aarch64-...`.
    pub what: String,
    /// The toolchain channel.
    pub channel: String,
    /// The lower directory.
    pub lower: String,
}

/// Express `target` relative to the directory that will hold the link at
/// `link`. Returns `None` when the two share no common prefix (different
/// Windows drives), in which case no link should be written.
#[must_use]
pub fn relative_link_target(link: &Path, target: &Path) -> Option<PathBuf> {
    let base = link.parent()?;
    let base: Vec<_> = base.components().collect();
    let target_components: Vec<_> = target.components().collect();
    let common = base
        .iter()
        .zip(&target_components)
        .take_while(|(a, b)| a == b)
        .count();
    if common == 0 {
        return None;
    }
    let mut out = PathBuf::new();
    for _ in common..base.len() {
        out.push("..");
    }
    for component in &target_components[common..] {
        out.push(component.as_os_str());
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    Some(out)
}

/// Whether `path` canonicalizes under one of `roots` (already canonical).
fn resolves_under(path: &Path, roots: &[PathBuf]) -> bool {
    std::fs::canonicalize(path).is_ok_and(|real| roots.iter().any(|r| real.starts_with(r)))
}

/// soldr#4308: mount the lower's stamped toolchains into
/// `<rustup_home>/toolchains/` as relative links, so rustup sees them as
/// installed, and drop every link there whose target does not resolve under
/// `root` or the lower (a dangling or foreign link is dropped, never
/// followed). Never writes into the lower.
pub fn mount_lower_toolchains(
    root: &Path,
    rustup_home: &Path,
    lower: &Path,
) -> std::io::Result<()> {
    let toolchains = rustup_home.join("toolchains");
    std::fs::create_dir_all(&toolchains)?;
    let canon_toolchains = std::fs::canonicalize(&toolchains)?;
    let canon_lower = std::fs::canonicalize(lower)?;
    let allowed = [std::fs::canonicalize(root)?, canon_lower.clone()];

    for entry in std::fs::read_dir(&toolchains)?.filter_map(Result::ok) {
        let path = entry.path();
        let is_link = std::fs::symlink_metadata(&path)
            .is_ok_and(|meta| crate::platform::fs::links::is_link_or_reparse(&meta));
        if is_link && !resolves_under(&path, &allowed) {
            match crate::platform::fs::links::remove(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }

    let Ok(entries) = std::fs::read_dir(canon_lower.join("toolchains")) else {
        return Ok(());
    };
    for entry in entries.filter_map(Result::ok) {
        let source = entry.path();
        if !source.join(LOWER_TOOLCHAIN_STAMP).is_file() {
            continue;
        }
        let link = canon_toolchains.join(entry.file_name());
        if std::fs::symlink_metadata(&link).is_ok() {
            continue;
        }
        // Relative only: with no common prefix (another Windows drive) the
        // toolchain is not mounted rather than linked absolutely.
        if let Some(target) = relative_link_target(&link, &source) {
            match crate::platform::fs::links::create(&target.to_string_lossy(), &link, true) {
                Ok(()) => {}
                Err(error)
                    if error.kind() == std::io::ErrorKind::AlreadyExists
                        && std::fs::symlink_metadata(&link).is_ok() => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_keeps_allowed_characters_and_replaces_the_rest() {
        assert_eq!(ScopeId::sanitize("ci-A_1.x").unwrap().as_str(), "ci-A_1.x");
        assert_eq!(ScopeId::sanitize("a/b c").unwrap().as_str(), "a_b_c");
        assert_eq!(ScopeId::sanitize("..").unwrap().as_str(), "__");
        assert_eq!(ScopeId::sanitize("."), Some(ScopeId("_".into())));
        assert_eq!(ScopeId::sanitize(""), None);
        assert_eq!(scope_from_env_value(None), None);
    }

    #[test]
    fn apply_to_root_is_idempotent() {
        let id = ScopeId::sanitize("job7").unwrap();
        let root = Path::new("/srv/soldr");
        let scoped = id.apply_to_root(root);
        assert_eq!(scoped, Path::new("/srv/soldr/scopes/job7"));
        assert_eq!(id.apply_to_root(&scoped), scoped);
        let other = ScopeId::sanitize("job8").unwrap();
        assert_eq!(
            other.apply_to_root(&scoped),
            Path::new("/srv/soldr/scopes/job7/scopes/job8")
        );
    }

    #[test]
    fn relative_link_target_walks_up_to_the_common_prefix() {
        assert_eq!(
            relative_link_target(Path::new("/r/a/b/link"), Path::new("/r/c/d")).unwrap(),
            Path::new("../../c/d")
        );
        assert_eq!(
            relative_link_target(Path::new("/r/a/link"), Path::new("/r/a/x")).unwrap(),
            Path::new("x")
        );
    }

    #[test]
    fn mount_links_relatively_and_drops_escaping_links() {
        let tmp = tempfile::tempdir().unwrap();
        let lower = tmp.path().join("lower");
        let root = tmp.path().join("root");
        let rustup = root.join("rustup");
        let stamped = lower.join("toolchains").join("1.98.1");
        std::fs::create_dir_all(&stamped).unwrap();
        std::fs::write(stamped.join(LOWER_TOOLCHAIN_STAMP), "").unwrap();
        std::fs::create_dir_all(lower.join("toolchains").join("unstamped")).unwrap();
        std::fs::create_dir_all(rustup.join("toolchains")).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let evil = rustup.join("toolchains").join("evil");
        crate::platform::fs::links::create(&outside.to_string_lossy(), &evil, true).unwrap();
        let dangling = rustup.join("toolchains").join("dangling");
        crate::platform::fs::links::create("../../gone", &dangling, true).unwrap();

        mount_lower_toolchains(&root, &rustup, &lower).unwrap();

        let link = rustup.join("toolchains").join("1.98.1");
        assert!(std::fs::read_link(&link).unwrap().is_relative());
        assert!(link.join(LOWER_TOOLCHAIN_STAMP).is_file());
        assert!(
            std::fs::symlink_metadata(&evil).is_err(),
            "escaping link kept"
        );
        assert!(
            std::fs::symlink_metadata(&dangling).is_err(),
            "dangling link kept"
        );
        assert!(std::fs::symlink_metadata(rustup.join("toolchains").join("unstamped")).is_err());
    }

    /// RED -> GREEN for soldr#4686: concurrent `soldr` invocations sharing a
    /// fresh cache root with `SOLDR_TOOLCHAIN_LOWER` set all enter
    /// `ensure_dirs()` -> `mount_lower_toolchains()` simultaneously and must
    /// not fail with `AlreadyExists` (`File exists`, os error 17) or
    /// `NotFound` when racing on symlink creation or stale-link cleanup.
    #[test]
    fn mount_lower_toolchains_is_idempotent_under_concurrent_callers() {
        use std::sync::Arc;

        const ROUNDS: usize = 16;
        const THREADS: usize = 12;

        for round in 0..ROUNDS {
            let tmp = tempfile::tempdir().unwrap();
            let lower = tmp.path().join("lower");
            let root = tmp.path().join("root");
            let rustup = root.join("rustup");
            for channel in ["1.98.1", "nightly-2026-08-15"] {
                let stamped = lower.join("toolchains").join(channel);
                std::fs::create_dir_all(&stamped).unwrap();
                std::fs::write(stamped.join(LOWER_TOOLCHAIN_STAMP), "").unwrap();
            }
            std::fs::create_dir_all(rustup.join("toolchains")).unwrap();
            let dangling = rustup.join("toolchains").join("dangling");
            if round % 2 == 1 {
                crate::platform::fs::links::create("../../gone", &dangling, true).unwrap();
            }

            let barrier = Arc::new(crate::platform::wait::Barrier::new(THREADS));
            let mut handles = Vec::with_capacity(THREADS);
            for thread_idx in 0..THREADS {
                let root = root.clone();
                let rustup = rustup.clone();
                let lower = lower.clone();
                let barrier = Arc::clone(&barrier);
                handles.push(std::thread::spawn(move || {
                    barrier
                        .wait_for(crate::platform::wait::HELPER_JOIN)
                        .expect("barrier wait");
                    mount_lower_toolchains(&root, &rustup, &lower)
                        .map_err(|error| (round, thread_idx, error))
                }));
            }
            for handle in handles {
                if let Err((round, thread_idx, error)) =
                    crate::platform::wait::join_for(handle, crate::platform::wait::HELPER_JOIN)
                        .expect("mounter thread must join within budget")
                {
                    panic!(
                        "concurrent mount_lower_toolchains failed (round {round}, thread {thread_idx}): {error}"
                    );
                }
            }
            for channel in ["1.98.1", "nightly-2026-08-15"] {
                let link = rustup.join("toolchains").join(channel);
                assert!(
                    link.join(LOWER_TOOLCHAIN_STAMP).is_file(),
                    "round {round}: missing mounted toolchain {channel}"
                );
            }
            assert!(
                std::fs::symlink_metadata(&dangling).is_err(),
                "round {round}: dangling link kept"
            );
        }
    }

    #[test]
    fn lower_toolchain_lookup_requires_the_stamp() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("toolchains").join("1.98.1");
        std::fs::create_dir_all(dir.join("lib/rustlib/wasm32-unknown-unknown")).unwrap();
        assert_eq!(lower_toolchain_dir_in(temp.path(), "1.98.1", "h"), None);
        std::fs::write(dir.join(LOWER_TOOLCHAIN_STAMP), "").unwrap();
        assert_eq!(
            lower_toolchain_dir_in(temp.path(), "1.98.1", "h"),
            Some(dir.clone())
        );
        std::fs::write(
            dir.join("lib/rustlib/components"),
            "rustc-x86_64-unknown-linux-gnu\nllvm-tools-x86_64-unknown-linux-gnu\n",
        )
        .unwrap();
        assert!(lower_toolchain_has_component(&dir, "rustc"));
        assert!(lower_toolchain_has_component(&dir, "llvm-tools-preview"));
        assert!(!lower_toolchain_has_component(&dir, "clippy"));
        assert!(lower_toolchain_has_target(&dir, "wasm32-unknown-unknown"));
        assert!(!lower_toolchain_has_target(&dir, "aarch64-apple-darwin"));
    }
}
