//! Typed systemd service health probes (`systemctl is-active`, soldr#5722).
//!
//! Only the private [`SystemdManifest`] spells `systemctl` and its flags.
//! Every unit name is validated at construction time (`SystemdUnitName`) to
//! reject empty values, leading `-` flags, whitespace, NUL bytes, and control
//! characters.

use std::ffi::OsString;
use std::sync::Arc;
use std::time::Duration;

use super::{
    execute_async, CommandError, CommandRunner, InvocationPlan, PlatformManifest, PrivilegeClass,
    StreamPolicy, SystemRunner,
};

const MAX_UNIT_NAME_LEN: usize = 256;

/// Validated systemd unit name (non-empty, no leading `-`, no whitespace or
/// control characters).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SystemdUnitName(String);

impl SystemdUnitName {
    /// Validate a systemd unit name before passing it to `systemctl`.
    pub fn parse(raw: &str) -> Result<Self, CommandError> {
        let valid = !raw.is_empty()
            && raw.len() <= MAX_UNIT_NAME_LEN
            && !raw.starts_with('-')
            && !raw
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control() || ch == '\0');
        if !valid {
            return Err(CommandError::InvalidInput {
                context: "systemd unit name",
                detail: format!(
                    "invalid systemd unit name `{raw}`: must be 1..={MAX_UNIT_NAME_LEN} chars, \
                     non-flag, and contain no whitespace or control characters"
                ),
            });
        }
        Ok(Self(raw.to_owned()))
    }

    /// Borrow the validated unit name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Decoded activation state reported by `systemctl is-active <unit>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SystemdUnitState {
    /// Unit is currently active (`"active"`).
    Active,
    /// Unit is active and currently reloading its configuration (`"reloading"`).
    Reloading,
    /// Unit is stopped (`"inactive"`).
    Inactive,
    /// Unit entered a failed state (`"failed"`).
    Failed,
    /// Unit is starting up (`"activating"`).
    Activating,
    /// Unit is shutting down (`"deactivating"`).
    Deactivating,
    /// Any other state string reported by `systemctl` (e.g. `"unknown"`).
    Other(String),
}

impl SystemdUnitState {
    /// True when the unit state is strictly [`Self::Active`].
    #[must_use]
    pub const fn is_active(&self) -> bool {
        matches!(self, Self::Active)
    }
}

/// Structured result of `systemctl is-active <unit>`.
///
/// `systemctl is-active` uses non-zero exit codes (for example `3` for
/// inactive and `4` for unknown unit) as normal probe outcomes, so callers
/// inspect [`Self::active`] and [`Self::state`] directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemdUnitStatus {
    /// True only when `systemctl` exited `0` and stdout decoded as `"active"`.
    pub active: bool,
    /// Decoded unit state from trimmed stdout.
    pub state: SystemdUnitState,
    /// Process exit code reported by `systemctl` (`None` if killed by signal).
    pub exit_code: Option<i32>,
    /// Trimmed stdout text reported by `systemctl`.
    pub stdout: String,
    /// Redacted stderr excerpt for health-check diagnostics.
    pub stderr: String,
}

/// Decode `systemctl is-active` stdout text into a [`SystemdUnitState`].
#[must_use]
pub fn parse_systemd_unit_state(raw: &str) -> SystemdUnitState {
    match raw.trim() {
        "active" => SystemdUnitState::Active,
        "reloading" => SystemdUnitState::Reloading,
        "inactive" => SystemdUnitState::Inactive,
        "failed" => SystemdUnitState::Failed,
        "activating" => SystemdUnitState::Activating,
        "deactivating" => SystemdUnitState::Deactivating,
        other => SystemdUnitState::Other(other.to_owned()),
    }
}

enum SystemdRequest<'a> {
    IsActive {
        unit: &'a SystemdUnitName,
        deadline: Duration,
    },
}

struct SystemdManifest;

impl PlatformManifest for SystemdManifest {
    type Request<'a> = SystemdRequest<'a>;

    fn render(&self, request: Self::Request<'_>) -> InvocationPlan {
        match request {
            SystemdRequest::IsActive { unit, deadline } => InvocationPlan::new(
                "systemctl",
                vec![
                    OsString::from("is-active"),
                    OsString::from("--"),
                    OsString::from(unit.as_str()),
                ],
                deadline,
                StreamPolicy::Capture,
                PrivilegeClass::ReadOnlyProbe,
                "systemd unit is-active probe",
            ),
        }
    }
}

/// Async client for typed `systemctl` unit health probes.
#[derive(Debug, Clone)]
pub struct SystemdTool<R: CommandRunner = SystemRunner> {
    runner: Arc<R>,
}

impl Default for SystemdTool<SystemRunner> {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemdTool<SystemRunner> {
    /// Construct a `systemctl` client backed by the real OS [`SystemRunner`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_runner(Arc::new(SystemRunner::new()))
    }
}

impl<R: CommandRunner + 'static> SystemdTool<R> {
    /// Construct a `systemctl` client backed by an injected [`CommandRunner`].
    #[must_use]
    pub fn with_runner(runner: Arc<R>) -> Self {
        Self { runner }
    }

    /// Render the pure invocation plan for `systemctl is-active -- <unit>`.
    #[must_use]
    pub fn plan_is_active(&self, unit: &SystemdUnitName, deadline: Duration) -> InvocationPlan {
        SystemdManifest.render(SystemdRequest::IsActive { unit, deadline })
    }

    /// Probe whether `unit` is active via `systemctl is-active -- <unit>`.
    pub async fn is_active(
        &self,
        unit: &SystemdUnitName,
        deadline: Duration,
    ) -> Result<SystemdUnitStatus, CommandError> {
        let plan = self.plan_is_active(unit, deadline);
        let out = execute_async(Arc::clone(&self.runner), plan.clone()).await?;
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let state = parse_systemd_unit_state(&stdout);
        let stderr = out.redacted_stderr_excerpt(&plan);
        Ok(SystemdUnitStatus {
            active: out.success() && state.is_active(),
            state,
            exit_code: out.exit_code,
            stdout,
            stderr,
        })
    }
}
