//! Typed `rustup-init` bootstrap client (soldr#5519, soldr#5524).

mod manifest;

use std::path::Path;
use std::process::Command;

pub use manifest::{
    DefaultToolchainPolicy, PathModification, RustupInitOptions, RustupInstallProfile,
};
use manifest::{RustupInitManifest, RustupInitRequest};

use crate::fetch::tools::ToolManifest;

/// Typed `rustup-init` bootstrap adapter backed by [`RustupInitManifest`].
pub struct RustupInitTool {
    manifest: RustupInitManifest,
}

impl RustupInitTool {
    #[must_use]
    pub fn new(installer: &Path, options: RustupInitOptions) -> Self {
        Self {
            manifest: RustupInitManifest::new(installer, options),
        }
    }

    /// Render the non-interactive bootstrap command for the installer watchdog.
    pub(crate) fn install_command(&self) -> Command {
        self.manifest
            .render(RustupInitRequest::InstallNonInteractive)
    }
}
