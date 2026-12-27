//! Typed fetched-binary smoke probe client (soldr#936, soldr#5519, soldr#5524).

mod manifest;

use std::path::Path;
use std::process::Output;
use std::time::Duration;

use soldr_core::core::TargetTriple;

use manifest::BinaryProbeManifest;
pub use manifest::{ProbeProtocol, ProbeRequest};

use crate::fetch::tools::{execute, execute_async, FetchToolRunError};

/// Default wall-clock budget for a fetched-binary smoke probe.
pub const DEFAULT_SMOKE_TIMEOUT: Duration = Duration::from_secs(30);

/// Typed smoke-probe client for a fetched executable.
pub struct BinaryProbe {
    manifest: BinaryProbeManifest,
}

impl BinaryProbe {
    #[must_use]
    pub fn new(binary_path: &Path, protocol: ProbeProtocol, target: TargetTriple) -> Self {
        Self {
            manifest: BinaryProbeManifest::new(
                binary_path,
                protocol,
                target,
                DEFAULT_SMOKE_TIMEOUT,
            ),
        }
    }

    pub fn probe(&self, request: ProbeRequest) -> Result<Output, FetchToolRunError> {
        execute(&self.manifest, request)
    }

    pub async fn probe_async(&self, request: ProbeRequest) -> Result<Output, FetchToolRunError> {
        execute_async(&self.manifest, request).await
    }

    #[cfg(test)]
    pub(crate) fn render_for_test(&self, request: ProbeRequest) -> std::process::Command {
        use crate::fetch::tools::ToolManifest as _;
        self.manifest.render(request)
    }
}
