//! In-process memo and on-disk cache for channel-scoped `rustup which`
//! resolution (split from `binaries.rs` to keep it under the 1,000-line
//! production ceiling, issue #2493). The parent re-imports every item.

use super::*;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct ToolchainBinCacheScope {
    pub(super) rustup_home: PathBuf,
    pub(super) host_triple: String,
}

impl ToolchainBinCacheScope {
    /// Keyed on the home the memoized `rustup which` actually runs under
    /// (soldr#3567). Keying on the caller's `RUSTUP_HOME`/`~/.rustup` while
    /// the lookup ran under Soldr's managed home let a path resolved before
    /// that home existed answer for it forever, so a Dylint nightly
    /// provisioned in the managed home was compiled from `~/.rustup`'s copy.
    pub(super) fn current() -> Option<Self> {
        Self::from_home(
            crate::toolchain::effective_rustup_home()?,
            TargetTriple::host().ok()?.triple().to_string(),
            &std::env::current_dir().ok()?,
        )
    }

    pub(super) fn from_home(rustup_home: PathBuf, host_triple: String, cwd: &Path) -> Option<Self> {
        let absolute = if rustup_home.is_absolute() {
            rustup_home
        } else {
            cwd.join(rustup_home)
        };
        let rustup_home = std::fs::canonicalize(&absolute).unwrap_or(absolute);
        rustup_home.is_absolute().then_some(Self {
            rustup_home,
            host_triple,
        })
    }

    pub(super) fn stable_key(&self) -> String {
        let mut hasher = Sha256Hasher::new();
        hasher.update(self.rustup_home.to_string_lossy().as_bytes());
        hasher.update([0]);
        hasher.update(self.host_triple.as_bytes());
        hasher.finalize().to_hex()
    }
}

pub(super) type ToolchainBinMemoKey = (ToolchainBinCacheScope, String, String);
pub(super) type ToolchainBinMemo = Mutex<HashMap<ToolchainBinMemoKey, PathBuf>>;

pub(super) fn toolchain_bin_memo() -> &'static ToolchainBinMemo {
    static MEMO: OnceLock<ToolchainBinMemo> = OnceLock::new();
    MEMO.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn toolchain_bin_memo_lookup(
    scope: &ToolchainBinCacheScope,
    channel: &str,
    tool: &str,
) -> Option<PathBuf> {
    let key = (scope.clone(), channel.to_string(), tool.to_string());
    let candidate = toolchain_bin_memo().lock().get(&key).cloned()?;
    // The stat runs with the memo lock released: the lock is a
    // watchdog-bounded critical section (soldr#3836), and filesystem calls
    // can stall on a loaded host (soldr#4198).
    if candidate.is_file() {
        return Some(candidate);
    }
    let mut memo = toolchain_bin_memo().lock();
    if memo.get(&key) == Some(&candidate) {
        memo.remove(&key);
    }
    None
}

pub(super) fn toolchain_bin_memo_store(
    scope: &ToolchainBinCacheScope,
    channel: &str,
    tool: &str,
    path: PathBuf,
) {
    {
        let mut memo = toolchain_bin_memo().lock();
        memo.insert((scope.clone(), channel.to_string(), tool.to_string()), path);
    }
}

/// Sanitize a toolchain channel string for use as a single path
/// component. Rustup channel names are already path-safe in practice
/// (`nightly-2026-01-18`, `1.94.1-x86_64-pc-windows-msvc`) but this
/// defends against any unexpected separator/traversal characters.
pub(super) fn sanitize_toolchain_for_path(channel: &str) -> String {
    // Collapse `..` before the per-character pass. The result is used as a
    // directory component in `toolchain_bin_disk_cache_path_in`, so a channel
    // of `..` would otherwise walk out of the cache root. Dots have to stay
    // legal individually or version channels like `1.94.1` lose their
    // readable directory name, which is why this can't just deny '.'.
    channel
        .replace("..", "_")
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

/// `<cache_root>/toolchain-bins/v2/<scope>/<sanitized-toolchain>/<tool>.path`
/// Split out with an explicit `cache_root` parameter so unit tests can
/// point it at a tempdir instead of the real `~/.soldr/cache`.
pub(super) fn toolchain_bin_disk_cache_path_in(
    cache_root: &Path,
    scope: &ToolchainBinCacheScope,
    channel: &str,
    tool: &str,
) -> PathBuf {
    cache_root
        .join("toolchain-bins")
        .join("v2")
        .join(scope.stable_key())
        .join(sanitize_toolchain_for_path(channel))
        .join(format!("{tool}.path"))
}

pub(super) fn disk_cache_lookup_in(
    cache_root: &Path,
    scope: &ToolchainBinCacheScope,
    channel: &str,
    tool: &str,
) -> Option<PathBuf> {
    let cache_file = toolchain_bin_disk_cache_path_in(cache_root, scope, channel, tool);
    let contents = std::fs::read_to_string(&cache_file).ok()?;
    let candidate = std::path::PathBuf::from(contents.trim());
    if candidate.is_file() {
        Some(candidate)
    } else {
        None
    }
}

pub(super) fn disk_cache_store_in(
    cache_root: &Path,
    scope: &ToolchainBinCacheScope,
    channel: &str,
    tool: &str,
    resolved: &Path,
) {
    let cache_file = toolchain_bin_disk_cache_path_in(cache_root, scope, channel, tool);
    let Some(parent) = cache_file.parent() else {
        return;
    };
    // Best-effort: a write failure here must never fail resolution —
    // the caller already has a good `resolved` path in hand.
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let _ = std::fs::write(&cache_file, format!("{}\n", resolved.display()));
}

pub(super) fn disk_cache_lookup(
    scope: &ToolchainBinCacheScope,
    channel: &str,
    tool: &str,
) -> Option<PathBuf> {
    let paths = SoldrPaths::new().ok()?;
    disk_cache_lookup_in(&paths.cache, scope, channel, tool)
}

pub(super) fn disk_cache_store(
    scope: &ToolchainBinCacheScope,
    channel: &str,
    tool: &str,
    resolved: &Path,
) {
    let Ok(paths) = SoldrPaths::new() else {
        return;
    };
    disk_cache_store_in(&paths.cache, scope, channel, tool, resolved);
}
