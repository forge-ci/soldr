//! Compile-time daemon startup ordering typestate (`BoundDaemonEndpoints<'g>`;
//! soldr#4688, soldr#5134).
//!
//! `publish_broker_route_claim` requires `&BoundDaemonEndpoints<'_>`, which can
//! ONLY be constructed via [`RootOwnershipGuard::bind_endpoints`] after
//! synchronously claiming the private control endpoint (Unix socket or first
//! owner-only Windows named-pipe instance) and binding the broker-facing
//! SESSION listener.
//!
//! Attempting to publish a broker route claim without bound endpoints fails at
//! compile time:
//!
//! Enforced by `soldr-daemon/tests/daemon_integration/compile_boundaries.rs`.
//!
//! ```compile_fail
//! use soldr_core::core::SoldrPaths;
//! use soldr_daemon::daemon::backend_handle_adoption::publish_broker_route_claim;
//! fn bad(paths: &SoldrPaths, daemon: &running_process::broker::backend_handle::DaemonProcess) {
//!     let _ = publish_broker_route_claim(paths, daemon);
//! }
//! ```

use std::io;

use crate::core::SoldrPaths;
use crate::daemon::lifecycle::RootOwnershipGuard;
use crate::daemon::session_endpoint::{resolve_handoff_endpoint, resolve_session_listener};

/// Bound SESSION listener with its dedicated runtime (`shutdown_background` on
/// drop so early errors inside an async runtime never panic, soldr#5134).
pub(crate) struct SessionControlListener {
    runtime: Option<kernal_api::rt::tokio::runtime::Runtime>,
    listener: Option<crate::daemon::session_endpoint::SessionListener>,
}

impl SessionControlListener {
    pub(crate) fn new(
        runtime: kernal_api::rt::tokio::runtime::Runtime,
        listener: crate::daemon::session_endpoint::SessionListener,
    ) -> Self {
        Self {
            runtime: Some(runtime),
            listener: Some(listener),
        }
    }

    pub(crate) fn into_parts(
        mut self,
    ) -> Option<(
        kernal_api::rt::tokio::runtime::Runtime,
        crate::daemon::session_endpoint::SessionListener,
    )> {
        Some((self.runtime.take()?, self.listener.take()?))
    }
}

impl Drop for SessionControlListener {
    fn drop(&mut self) {
        drop(self.listener.take());
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

/// Claimed control endpoint ready to be handed to the accept loop.
pub(crate) enum ClaimedControlEndpoint {
    Unix(crate::platform::ipc::listener::BoxedControlListener),
    Windows {
        pipe_name: String,
        first: crate::platform::ipc::peer::PipeServer,
    },
}

/// Claim the private daemon control endpoint synchronously before publishing
/// the broker route claim.
///
/// Unix binds and tightens its filesystem socket; Windows creates the initial
/// owner-only named-pipe instance (`create_initial_owner_only_windows_pipe`) so
/// the pipe already exists before any client dials after route publication and
/// before the accept loop creates subsequent instances (soldr#4688, soldr#5134).
pub(crate) fn claim_control_endpoint(paths: &SoldrPaths) -> io::Result<ClaimedControlEndpoint> {
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        let pipe_name = crate::daemon::session_endpoint::resolved_control_endpoint_path(paths)?
            .to_string_lossy()
            .into_owned();
        let first = crate::platform::ipc::peer::create_initial_owner_only_windows_pipe(&pipe_name)?;
        Ok(ClaimedControlEndpoint::Windows { pipe_name, first })
    } else {
        let sock = crate::daemon::session_endpoint::resolved_control_endpoint_path(paths)?;
        let (listener, _identity) =
            crate::platform::ipc::listener::claim_control_endpoint_at(&sock)?;
        Ok(ClaimedControlEndpoint::Unix(listener))
    }
}

/// Proof that `RootOwnershipGuard` is held and both the private control
/// endpoint and the broker-facing SESSION listener are synchronously bound.
pub struct BoundDaemonEndpoints<'g> {
    ownership: &'g RootOwnershipGuard,
    control: Option<ClaimedControlEndpoint>,
    session: Option<SessionControlListener>,
    handoff_endpoint: String,
}

impl<'g> BoundDaemonEndpoints<'g> {
    pub(crate) fn bind(ownership: &'g RootOwnershipGuard, paths: &SoldrPaths) -> io::Result<Self> {
        if paths.root != ownership.root().as_path() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "RootOwnershipGuard for {} cannot bind endpoints for different root {}",
                    ownership.root().as_path().display(),
                    paths.root.display()
                ),
            ));
        }
        let control = claim_control_endpoint(paths)?;
        let session = resolve_session_listener(paths)?
            .ok_or_else(|| io::Error::other("broker-facing SESSION endpoint was not configured"))?;
        let handoff_endpoint = resolve_handoff_endpoint(paths)?;
        Ok(Self {
            ownership,
            control: Some(control),
            session: Some(session),
            handoff_endpoint,
        })
    }

    /// The [`crate::core::SoldrRoot`] locked by the underlying guard.
    #[must_use]
    pub fn root(&self) -> &crate::core::SoldrRoot {
        self.ownership.root()
    }

    pub(crate) fn take_control_endpoint(&mut self) -> Option<ClaimedControlEndpoint> {
        self.control.take()
    }

    pub(crate) fn take_session_listener(&mut self) -> Option<SessionControlListener> {
        self.session.take()
    }

    pub(crate) fn handoff_endpoint(&self) -> &str {
        &self.handoff_endpoint
    }
}

impl RootOwnershipGuard {
    /// Synchronously claim the control endpoint and bind the broker-facing
    /// SESSION listener under this root-ownership guard (soldr#4688,
    /// soldr#5134).
    pub fn bind_endpoints<'g>(
        &'g self,
        paths: &SoldrPaths,
    ) -> io::Result<BoundDaemonEndpoints<'g>> {
        BoundDaemonEndpoints::bind(self, paths)
    }
}
