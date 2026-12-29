//! Current-user identity and elevation state.

pub use crate::platform_imp::host::user::{
    is_elevated, is_owned_by_current_uid, relaunch_elevated, uid,
};

/// Typed failure when relaunching the current binary with UAC elevation
/// (soldr#5753).
#[derive(Debug, thiserror::Error)]
pub enum ElevationError {
    /// UAC elevation is only available on Windows hosts.
    #[error("UAC elevation is not available on this host")]
    UnsupportedHost,
    /// Resolving `std::env::current_exe()` failed.
    #[error("failed to resolve current binary: {0}")]
    CurrentExe(std::io::Error),
    /// The caller-supplied helper output environment variable name is invalid.
    #[error("invalid helper output env name: {0}")]
    InvalidEnvName(#[source] crate::platform::ops::CommandError),
    /// Validating the Windows UAC relaunch specification failed.
    #[error("invalid Windows UAC relaunch spec: {0}")]
    InvalidRelaunchSpec(#[source] crate::platform::ops::CommandError),
    /// Executing the UAC relaunch command failed.
    #[error("failed to relaunch elevated: {0}")]
    RelaunchFailed(#[source] crate::platform::ops::CommandError),
}
