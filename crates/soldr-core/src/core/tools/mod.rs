//! Typed external tools. Callers see operations and decoded results, never argv.

use std::process::{Command, Output};
use std::time::Duration;

use crate::core::SoldrError;

pub mod git;

/// Implement per tool, not per caller. The request type belongs to the
/// manifest, so one tool cannot accidentally receive another tool's flags.
trait ToolManifest {
    type Request<'a>;
    fn render(&self, request: Self::Request<'_>) -> Command;
    fn deadline(&self) -> Duration;
    fn context(&self) -> &'static str;
}

fn execute<M: ToolManifest>(manifest: &M, request: M::Request<'_>) -> Result<Output, SoldrError> {
    // One deadline covers both pipes and exit. Keep the group leader unreaped
    // until the drains finish so a descendant holding a pipe can be stopped.
    crate::platform::wait::output_for(&mut manifest.render(request), manifest.deadline()).map_err(
        |source| SoldrError::CommandWait {
            context: manifest.context().to_owned(),
            source,
        },
    )
}
