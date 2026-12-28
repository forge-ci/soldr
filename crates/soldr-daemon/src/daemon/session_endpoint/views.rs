//! Typed `SessionEndpoint`, `ControlEndpoint`, and `HandoffEndpoint` views over
//! [`soldr_core::core::IpcEndpoint`] with explicit `logical()` vs `dialable()`
//! projections (soldr#5753).
//!
//! Centralizes the `.session.sock` -> `.control.sock` / `.handoff.sock`
//! derivation so broker/reaper/daemon callers never perform ad-hoc string
//! surgery or confuse a Windows bare pipe leaf with a `\\.\pipe\` dial path.

use soldr_core::core::IpcEndpoint;
use std::path::PathBuf;

const SESSION_SUFFIX: &str = ".session.sock";
const CONTROL_SUFFIX: &str = ".control.sock";
const HANDOFF_SUFFIX: &str = ".handoff.sock";

fn replace_session_suffix(raw: &str, suffix: &str) -> String {
    raw.strip_suffix(SESSION_SUFFIX).map_or_else(
        || format!("{raw}{suffix}"),
        |base| format!("{base}{suffix}"),
    )
}

fn sibling_ipc_endpoint(endpoint: &IpcEndpoint, suffix: &str) -> IpcEndpoint {
    match endpoint {
        IpcEndpoint::UnixSocket(path) => IpcEndpoint::UnixSocket(PathBuf::from(
            replace_session_suffix(&path.to_string_lossy(), suffix),
        )),
        IpcEndpoint::WindowsNamedPipe { bare_leaf } => IpcEndpoint::WindowsNamedPipe {
            bare_leaf: replace_session_suffix(bare_leaf, suffix),
        },
    }
}

fn logical_string(endpoint: &IpcEndpoint) -> String {
    match endpoint {
        IpcEndpoint::UnixSocket(path) => path.to_string_lossy().into_owned(),
        IpcEndpoint::WindowsNamedPipe { bare_leaf } => bare_leaf.clone(),
    }
}

fn is_windows_host() -> bool {
    crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows
}

/// Typed view of a daemon's broker-facing SESSION (`0x5350`) endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionEndpoint(IpcEndpoint);

/// Typed view of a daemon's private request/response control endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ControlEndpoint(IpcEndpoint);

/// Typed view of a daemon's broker-facing `SCM_RIGHTS` / `DuplicateHandle`
/// handoff endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HandoffEndpoint(IpcEndpoint);

impl SessionEndpoint {
    #[must_use]
    pub const fn new(endpoint: IpcEndpoint) -> Self {
        Self(endpoint)
    }

    #[must_use]
    pub fn from_wire(raw: &str, is_windows: bool) -> Self {
        Self(IpcEndpoint::from_host_wire(raw, is_windows))
    }

    #[must_use]
    pub fn from_host_wire(raw: &str) -> Self {
        Self::from_wire(raw, is_windows_host())
    }

    #[must_use]
    pub const fn ipc_endpoint(&self) -> &IpcEndpoint {
        &self.0
    }

    /// Logical wire/env name (filesystem path on Unix; bare pipe leaf on Windows).
    #[must_use]
    pub fn logical(&self) -> String {
        logical_string(&self.0)
    }

    /// Dialable transport address (filesystem path on Unix; `\\.\pipe\<leaf>` on Windows).
    #[must_use]
    pub fn dialable(&self) -> String {
        self.0.wire_string()
    }

    #[must_use]
    pub fn dialable_path(&self) -> PathBuf {
        PathBuf::from(self.dialable())
    }

    /// Derive this route's sibling private control endpoint without ad-hoc string surgery.
    #[must_use]
    pub fn control_endpoint(&self) -> ControlEndpoint {
        ControlEndpoint(sibling_ipc_endpoint(&self.0, CONTROL_SUFFIX))
    }

    /// Derive this route's sibling handoff endpoint without ad-hoc string surgery.
    #[must_use]
    pub fn handoff_endpoint(&self) -> HandoffEndpoint {
        HandoffEndpoint(sibling_ipc_endpoint(&self.0, HANDOFF_SUFFIX))
    }
}

impl ControlEndpoint {
    #[must_use]
    pub const fn new(endpoint: IpcEndpoint) -> Self {
        Self(endpoint)
    }

    #[must_use]
    pub fn from_wire(raw: &str, is_windows: bool) -> Self {
        Self(IpcEndpoint::from_host_wire(raw, is_windows))
    }

    #[must_use]
    pub fn from_host_wire(raw: &str) -> Self {
        Self::from_wire(raw, is_windows_host())
    }

    #[must_use]
    pub const fn ipc_endpoint(&self) -> &IpcEndpoint {
        &self.0
    }

    /// Logical wire/env name (filesystem path on Unix; bare pipe leaf on Windows).
    #[must_use]
    pub fn logical(&self) -> String {
        logical_string(&self.0)
    }

    /// Dialable transport address (filesystem path on Unix; `\\.\pipe\<leaf>` on Windows).
    #[must_use]
    pub fn dialable(&self) -> String {
        self.0.wire_string()
    }

    #[must_use]
    pub fn dialable_path(&self) -> PathBuf {
        PathBuf::from(self.dialable())
    }
}

impl HandoffEndpoint {
    #[must_use]
    pub const fn new(endpoint: IpcEndpoint) -> Self {
        Self(endpoint)
    }

    #[must_use]
    pub fn from_wire(raw: &str, is_windows: bool) -> Self {
        Self(IpcEndpoint::from_host_wire(raw, is_windows))
    }

    #[must_use]
    pub fn from_host_wire(raw: &str) -> Self {
        Self::from_wire(raw, is_windows_host())
    }

    #[must_use]
    pub const fn ipc_endpoint(&self) -> &IpcEndpoint {
        &self.0
    }

    /// Logical wire/env name (filesystem path on Unix; bare pipe leaf on Windows).
    #[must_use]
    pub fn logical(&self) -> String {
        logical_string(&self.0)
    }

    /// Dialable transport address (filesystem path on Unix; `\\.\pipe\<leaf>` on Windows).
    #[must_use]
    pub fn dialable(&self) -> String {
        self.0.wire_string()
    }

    #[must_use]
    pub fn dialable_path(&self) -> PathBuf {
        PathBuf::from(self.dialable())
    }
}
