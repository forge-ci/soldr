//! Btrfs subvolume typestate handles, zero-spawn subvolume detection, and the
//! injectable async execution seam for [`super::BtrfsTool`] (soldr#5828).

use std::future::Future;
use std::io;
use std::marker::PhantomData;
use std::path::Path;
use std::pin::Pin;
use std::process::{Command, Output};
use std::time::Duration;

use soldr_core::core::tools::async_transport::{
    execute_command_async, AsyncCommandOutcome, AsyncCommandPolicy, TerminationReason,
};

use crate::cache_lib::tools::{SafePath, ToolRunError};

/// Typestate marker for a read-only Btrfs subvolume (e.g. a sealed snapshot).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadOnly;

/// Typestate marker for a writable Btrfs subvolume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Writable;

/// Typestate witness for a Btrfs subvolume in mutability state `S`
/// ([`ReadOnly`] or [`Writable`]).
///
/// Constructible only by [`super::BtrfsTool`] operations so callers cannot
/// pass an unverified plain directory or a [`ReadOnly`] subvolume where a
/// [`Writable`] subvolume is required (soldr#5828, ST-08).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BtrfsSubvolume<S> {
    path: SafePath,
    uuid: Option<String>,
    _state: PhantomData<S>,
}

impl<S> BtrfsSubvolume<S> {
    pub(super) fn new_unchecked(path: SafePath, uuid: Option<String>) -> Self {
        Self {
            path,
            uuid,
            _state: PhantomData,
        }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        self.path.as_path()
    }

    #[must_use]
    pub fn safe_path(&self) -> &SafePath {
        &self.path
    }

    #[must_use]
    pub fn uuid(&self) -> Option<&str> {
        self.uuid.as_deref()
    }

    pub(super) fn into_parts(self) -> (SafePath, Option<String>) {
        (self.path, self.uuid)
    }
}

/// Discriminated typestate handle returned when inspecting an existing
/// subvolume whose mutability is discovered at runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BtrfsSubvolumeHandle {
    ReadOnly(BtrfsSubvolume<ReadOnly>),
    Writable(BtrfsSubvolume<Writable>),
}

/// Zero-spawn check whether `path` is a Btrfs subvolume root
/// (`statfs.f_type == BTRFS_SUPER_MAGIC`, directory, `st_ino == 256` on Linux;
/// `false` on non-Linux hosts).
#[must_use]
pub fn is_subvolume(path: &Path) -> bool {
    soldr_platform::fs::volume::is_btrfs_subvolume(path)
}

/// Boxed future returned by [`BtrfsRunner::execute_manifest`].
pub type BtrfsRunnerFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Output, ToolRunError>> + Send + 'a>>;

/// Injectable execution seam for [`super::BtrfsTool`] enabling deterministic
/// lifecycle tests on non-btrfs hosts (ADV1-13, soldr#5828).
pub trait BtrfsRunner: Send + Sync {
    fn execute_manifest<'a>(
        &'a self,
        command: Command,
        deadline: Duration,
        context: &'static str,
    ) -> BtrfsRunnerFuture<'a>;

    /// Whether this runner can execute on the current host OS.
    /// Defaults to Linux-only for production runners; test runners may override.
    fn supports_current_host(&self) -> bool {
        crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Linux
    }
}

/// Default production runner executing manifest-rendered commands through
/// `soldr_core::core::tools::async_transport`.
#[derive(Debug, Default, Clone, Copy)]
pub struct AsyncBtrfsRunner;

impl BtrfsRunner for AsyncBtrfsRunner {
    fn execute_manifest<'a>(
        &'a self,
        command: Command,
        deadline: Duration,
        context: &'static str,
    ) -> BtrfsRunnerFuture<'a> {
        Box::pin(async move {
            let policy = AsyncCommandPolicy::new(deadline);
            let outcome = execute_command_async(command, &policy).await;
            map_outcome(outcome, context, policy.deadline)
        })
    }
}

fn map_outcome(
    outcome: AsyncCommandOutcome,
    context: &'static str,
    timeout: Duration,
) -> Result<Output, ToolRunError> {
    match outcome.reason {
        TerminationReason::Completed(status) => Ok(Output {
            status,
            stdout: outcome.stdout,
            stderr: outcome.stderr,
        }),
        TerminationReason::TimedOut => Err(ToolRunError::TimedOut { context, timeout }),
        TerminationReason::Cancelled => Err(ToolRunError::Cancelled { context }),
        TerminationReason::SpawnFailed(io::ErrorKind::NotFound) => {
            Err(ToolRunError::MissingTool { context })
        }
        TerminationReason::SpawnFailed(kind) => Err(ToolRunError::Io {
            context,
            source: io::Error::new(kind, "failed to spawn external tool"),
        }),
        TerminationReason::OutputLimitExceeded { stream } => Err(ToolRunError::Io {
            context,
            source: io::Error::other(format!("async command {stream} exceeded output limit")),
        }),
        TerminationReason::IoFailed(kind) => Err(ToolRunError::Io {
            context,
            source: io::Error::new(kind, "async command pipe I/O failed"),
        }),
    }
}
