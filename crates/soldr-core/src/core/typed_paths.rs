//! Typed root/store path newtypes and platform IPC endpoint sum type (soldr#5134).

use std::fmt;
use std::path::{Path, PathBuf};

use super::SoldrPaths;

/// Typed wrapper for a Soldr cache root directory (`SOLDR_CACHE_DIR` / `~/.soldr`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SoldrRoot(PathBuf);

impl SoldrRoot {
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self(path)
    }

    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    #[must_use]
    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }
}

impl AsRef<Path> for SoldrRoot {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl fmt::Display for SoldrRoot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.display())
    }
}

/// Typed wrapper for the `cache/zccache` store directory beneath a [`SoldrRoot`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ZccacheStoreDir(PathBuf);

impl ZccacheStoreDir {
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self(path)
    }

    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    #[must_use]
    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }
}

impl AsRef<Path> for ZccacheStoreDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl fmt::Display for ZccacheStoreDir {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.display())
    }
}

/// Typed wrapper for the `cache/soldr-daemon` runtime state directory.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DaemonStateDir(PathBuf);

impl DaemonStateDir {
    #[must_use]
    pub fn new(path: PathBuf) -> Self {
        Self(path)
    }

    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    #[must_use]
    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }
}

impl AsRef<Path> for DaemonStateDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl fmt::Display for DaemonStateDir {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0.display())
    }
}

impl SoldrPaths {
    /// Typed [`SoldrRoot`] view of `self.root`.
    #[must_use]
    pub fn soldr_root(&self) -> SoldrRoot {
        SoldrRoot::new(self.root.clone())
    }

    /// Typed [`ZccacheStoreDir`] view of `<cache>/zccache`.
    #[must_use]
    pub fn zccache_store_dir(&self) -> ZccacheStoreDir {
        ZccacheStoreDir::new(self.cache.join("zccache"))
    }

    /// Typed [`DaemonStateDir`] view of `<cache>/soldr-daemon`.
    #[must_use]
    pub fn daemon_state_dir(&self) -> DaemonStateDir {
        DaemonStateDir::new(self.cache.join("soldr-daemon"))
    }
}

/// Platform-typed local IPC endpoint replacing overloaded `PathBuf` strings
/// (soldr#5134).
///
/// Windows named pipes (`\\.\pipe\<leaf>`) are not filesystem paths and break
/// when callers pass them through `Path::parent()` or `fs::metadata()`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum IpcEndpoint {
    UnixSocket(PathBuf),
    WindowsNamedPipe { bare_leaf: String },
}

const WINDOWS_PIPE_PREFIX: &str = r"\\.\pipe\";

fn strip_windows_pipe_prefix(raw: &str) -> Option<&str> {
    let prefix_len = WINDOWS_PIPE_PREFIX.len();
    let head = raw.get(..prefix_len)?;
    if head.eq_ignore_ascii_case(WINDOWS_PIPE_PREFIX) {
        let leaf = &raw[prefix_len..];
        if !leaf.is_empty() {
            return Some(leaf);
        }
    }
    None
}

impl IpcEndpoint {
    /// Parse a wire endpoint string (`\\.\pipe\<non-empty-leaf>`, matched
    /// ASCII-case-insensitively -> [`Self::WindowsNamedPipe`], any other path
    /// -> [`Self::UnixSocket`]).
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        if let Some(leaf) = strip_windows_pipe_prefix(raw) {
            return Self::WindowsNamedPipe {
                bare_leaf: leaf.to_owned(),
            };
        }
        Self::UnixSocket(PathBuf::from(raw))
    }

    /// Construct from a wire endpoint string with explicit host OS knowledge
    /// (soldr#5134). On Windows, broker SESSION endpoints are carried as bare
    /// pipe leaves (without `\\.\pipe\`), so `is_windows = true` classifies
    /// non-empty bare leaves as [`Self::WindowsNamedPipe`].
    #[must_use]
    pub fn from_host_wire(raw: &str, is_windows: bool) -> Self {
        if let Some(leaf) = strip_windows_pipe_prefix(raw) {
            return Self::WindowsNamedPipe {
                bare_leaf: leaf.to_owned(),
            };
        }
        if is_windows && !raw.is_empty() && !raw.eq_ignore_ascii_case(WINDOWS_PIPE_PREFIX) {
            return Self::WindowsNamedPipe {
                bare_leaf: raw.to_owned(),
            };
        }
        Self::UnixSocket(PathBuf::from(raw))
    }

    /// Construct from a [`PathBuf`] (parsing Windows pipe prefix if present).
    #[must_use]
    pub fn from_path_buf(path: PathBuf) -> Self {
        if let Some(text) = path.to_str() {
            if let Some(leaf) = strip_windows_pipe_prefix(text) {
                return Self::WindowsNamedPipe {
                    bare_leaf: leaf.to_owned(),
                };
            }
        }
        Self::UnixSocket(path)
    }

    /// Complete platform endpoint string used for bind/connect and wire claims.
    #[must_use]
    pub fn wire_string(&self) -> String {
        match self {
            Self::UnixSocket(path) => path.to_string_lossy().into_owned(),
            Self::WindowsNamedPipe { bare_leaf } => format!("{WINDOWS_PIPE_PREFIX}{bare_leaf}"),
        }
    }

    /// Filesystem socket path on Unix; `None` for Windows named pipes.
    #[must_use]
    pub fn unix_socket_path(&self) -> Option<&Path> {
        match self {
            Self::UnixSocket(path) => Some(path.as_path()),
            Self::WindowsNamedPipe { .. } => None,
        }
    }

    /// Bare Windows pipe leaf (without `\\.\pipe\`); `None` on Unix.
    #[must_use]
    pub fn windows_pipe_leaf(&self) -> Option<&str> {
        match self {
            Self::UnixSocket(_) => None,
            Self::WindowsNamedPipe { bare_leaf } => Some(bare_leaf.as_str()),
        }
    }
}

impl fmt::Display for IpcEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.wire_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_endpoint_distinguishes_unix_socket_and_windows_pipe() {
        let pipe = IpcEndpoint::parse(r"\\.\pipe\soldr-daemon-abc");
        assert_eq!(pipe.windows_pipe_leaf(), Some("soldr-daemon-abc"));
        assert_eq!(pipe.unix_socket_path(), None);
        assert_eq!(pipe.wire_string(), r"\\.\pipe\soldr-daemon-abc");

        let upper_pipe = IpcEndpoint::parse(r"\\.\PIPE\soldr-daemon-xyz");
        assert_eq!(upper_pipe.windows_pipe_leaf(), Some("soldr-daemon-xyz"));

        let empty_pipe = IpcEndpoint::parse(r"\\.\pipe\");
        assert_eq!(empty_pipe.windows_pipe_leaf(), None);

        let win_bare = IpcEndpoint::from_host_wire("soldr-daemon-session-123", true);
        assert_eq!(
            win_bare.windows_pipe_leaf(),
            Some("soldr-daemon-session-123")
        );
        assert_eq!(win_bare.wire_string(), r"\\.\pipe\soldr-daemon-session-123");

        let sock = IpcEndpoint::from_host_wire("/tmp/soldr/daemon.sock", false);
        assert_eq!(
            sock.unix_socket_path(),
            Some(Path::new("/tmp/soldr/daemon.sock"))
        );
        assert_eq!(sock.windows_pipe_leaf(), None);
        assert_eq!(sock.wire_string(), "/tmp/soldr/daemon.sock");
    }

    #[test]
    fn soldr_paths_typed_views_match_canonical_layout() {
        let paths = SoldrPaths::with_root(PathBuf::from("/tmp/example-soldr"));
        assert_eq!(
            paths.soldr_root().as_path(),
            Path::new("/tmp/example-soldr")
        );
        assert_eq!(
            paths.zccache_store_dir().as_path(),
            Path::new("/tmp/example-soldr/cache/zccache")
        );
        assert_eq!(
            paths.daemon_state_dir().as_path(),
            Path::new("/tmp/example-soldr/cache/soldr-daemon")
        );
    }
}
