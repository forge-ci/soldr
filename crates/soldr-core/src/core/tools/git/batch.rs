//! Async bidirectional `git cat-file --batch` blob reader (`soldr#5728`).
//!
//! All execution runs on the caller's Tokio runtime with zero background tasks,
//! zero locks across `.await`, one shared monotonic deadline, bounded per-blob
//! size enforcement before allocation, concurrent bounded stderr draining, and
//! drop-safe process-group cleanup via [`AsyncDuplexChild`].

use std::collections::{BTreeMap, BTreeSet};
use std::io;

use kernal_api::rt::tokio;
use kernal_api::rt::tokio::io::{
    AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader,
};
use kernal_api::rt::tokio::process::{ChildStderr, ChildStdin, ChildStdout};

use super::manifest::{Manifest, Request};
use super::repository::{valid_oid, GitError};
use crate::core::tools::async_transport::{
    drain_stderr_pipe, AsyncCommandOutcome, AsyncCommandPolicy, AsyncDuplexChild,
    CancellationToken, CleanupState, PartialOutputStatus, PipeDrainState, TerminationReason,
};
use crate::core::tools::{spawn_duplex, ToolManifest as _};

/// Upper bound for a single `git cat-file --batch` header line
/// (`<40|64 hex> blob <decimal size>\n`).
const MAX_BATCH_HEADER_BYTES: u64 = 512;

enum BatchReadFailure {
    BlobTooLarge {
        object: String,
        size: usize,
        limit: usize,
    },
    InvalidOutput,
    TransportIo(io::ErrorKind),
}

enum LoopAbort {
    Read(BatchReadFailure),
    Termination(TerminationReason),
}

/// Sealed, drop-safe async `git cat-file --batch` session owned by [`super::Git`].
///
/// Dropping a `CatFileBatch` early immediately terminates its owned process
/// group through [`AsyncDuplexChild`], leaving zero orphan `git cat-file`
/// processes.
pub struct CatFileBatch {
    child: AsyncDuplexChild,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    stderr: Option<ChildStderr>,
    stderr_buf: Vec<u8>,
    stderr_state: PipeDrainState,
    context: &'static str,
}

impl CatFileBatch {
    pub(super) async fn spawn(
        manifest: &Manifest<'_>,
        policy: AsyncCommandPolicy,
    ) -> Result<Self, GitError> {
        let context = manifest.context();
        let mut child = spawn_duplex(manifest, Request::CatFileBatch, policy)
            .await
            .map_err(GitError::Run)?;
        let stdin = child.take_stdin().ok_or(GitError::InvalidOutput)?;
        let stdout = child.take_stdout().ok_or(GitError::InvalidOutput)?;
        let stderr = child.take_stderr();
        let stderr_state = if stderr.is_some() {
            PipeDrainState::Partial
        } else {
            PipeDrainState::Complete
        };
        Ok(Self {
            child,
            stdin: Some(stdin),
            stdout: BufReader::new(stdout),
            stderr,
            stderr_buf: Vec::new(),
            stderr_state,
            context,
        })
    }

    #[cfg(test)]
    pub(super) fn pid(&self) -> Option<u32> {
        self.child.pid()
    }

    /// Read one blob object by hex OID, rejecting blobs larger than
    /// `max_blob_bytes` before allocating the payload buffer.
    pub async fn read_blob(
        &mut self,
        object: &str,
        max_blob_bytes: usize,
    ) -> Result<Vec<u8>, GitError> {
        if !valid_oid(object) {
            return Err(GitError::InvalidRevision);
        }
        let result = {
            let Some(stdin) = self.stdin.as_mut() else {
                return Err(GitError::InvalidOutput);
            };
            let deadline_at = self.child.deadline_at();
            let read_fut = read_single_blob(stdin, &mut self.stdout, object, max_blob_bytes);
            tokio::pin!(read_fut);
            let sleep = tokio::time::sleep_until(deadline_at);
            tokio::pin!(sleep);
            let cancel = self.child.cancelled();
            tokio::pin!(cancel);

            tokio::select! {
                biased;
                () = &mut cancel => Err(LoopAbort::Termination(TerminationReason::Cancelled)),
                () = &mut sleep => Err(LoopAbort::Termination(TerminationReason::TimedOut)),
                res = &mut read_fut => res.map_err(LoopAbort::Read),
            }
        };

        match result {
            Ok(data) => Ok(data),
            Err(LoopAbort::Read(BatchReadFailure::BlobTooLarge {
                object,
                size,
                limit,
            })) => {
                self.stdin = None;
                let _ = self.child.teardown().await;
                Err(GitError::BlobTooLarge {
                    object,
                    size,
                    limit,
                })
            }
            Err(LoopAbort::Read(BatchReadFailure::InvalidOutput)) => {
                self.stdin = None;
                let _ = self.child.teardown().await;
                Err(GitError::InvalidOutput)
            }
            Err(LoopAbort::Read(BatchReadFailure::TransportIo(kind))) => {
                self.stdin = None;
                let _ = self.child.teardown().await;
                Err(GitError::Run(
                    AsyncCommandOutcome {
                        reason: TerminationReason::IoFailed(kind),
                        stdout: Vec::new(),
                        stderr: std::mem::take(&mut self.stderr_buf),
                        partial: PartialOutputStatus {
                            stdout: PipeDrainState::Partial,
                            stderr: self.stderr_state,
                            cleanup: CleanupState::TreeVerified,
                        },
                        elapsed: self.child.policy().deadline,
                    }
                    .into_output(self.context, "git")
                    .expect_err("IoFailed converts to SoldrError"),
                ))
            }
            Err(LoopAbort::Termination(reason)) => {
                self.stdin = None;
                let cleanup = self.child.teardown().await;
                Err(GitError::Run(
                    AsyncCommandOutcome {
                        reason,
                        stdout: Vec::new(),
                        stderr: std::mem::take(&mut self.stderr_buf),
                        partial: PartialOutputStatus {
                            stdout: PipeDrainState::Partial,
                            stderr: self.stderr_state,
                            cleanup,
                        },
                        elapsed: self.child.policy().deadline,
                    }
                    .into_output(self.context, "git")
                    .expect_err("non-completed outcome converts to SoldrError"),
                ))
            }
        }
    }

    /// Close stdin, drain stderr, and verify `git cat-file --batch` exits 0
    /// under the session's shared monotonic deadline and cancellation policy.
    pub async fn finish(mut self) -> Result<(), GitError> {
        drop(self.stdin.take());
        let deadline_at = self.child.deadline_at();
        let max_stderr = self.child.policy().output_limits.max_stderr_bytes;
        let chunk_size = self.child.policy().output_limits.read_chunk_bytes;
        let stderr_pipe = self.stderr.take();
        let drain_res = {
            let drain =
                drain_stderr_pipe(stderr_pipe, &mut self.stderr_buf, max_stderr, chunk_size);
            tokio::pin!(drain);
            let sleep = tokio::time::sleep_until(deadline_at);
            tokio::pin!(sleep);
            let cancel = self.child.cancelled();
            tokio::pin!(cancel);
            tokio::select! {
                biased;
                () = &mut cancel => Err(TerminationReason::Cancelled),
                () = &mut sleep => Err(TerminationReason::TimedOut),
                res = &mut drain => res,
            }
        };
        let stderr_state = match drain_res {
            Ok(state) => state,
            Err(reason) => {
                let outcome = self
                    .child
                    .abort(
                        reason,
                        PipeDrainState::Complete,
                        self.stderr_buf,
                        self.stderr_state,
                    )
                    .await;
                return Err(GitError::Run(
                    outcome
                        .into_output(self.context, "git")
                        .expect_err("aborted outcome converts to SoldrError"),
                ));
            }
        };
        let outcome = self
            .child
            .finish_wait(PipeDrainState::Complete, self.stderr_buf, stderr_state)
            .await;
        let out = outcome
            .into_output(self.context, "git")
            .map_err(GitError::Run)?;
        if !out.status.success() {
            return Err(GitError::from_exit(&out));
        }
        Ok(())
    }
}

/// Read all unique blob OIDs in `objects` through a single async
/// `git cat-file --batch` subprocess with concurrent bounded stderr draining,
/// per-blob size enforcement before allocation, monotonic deadline, cooperative
/// cancellation, and drop-safe process-group cleanup.
pub(super) async fn read_blobs_batch(
    manifest: &Manifest<'_>,
    policy: AsyncCommandPolicy,
    objects: &[&str],
    max_blob_bytes: usize,
) -> Result<BTreeMap<String, Vec<u8>>, GitError> {
    let unique_objects = validate_and_dedup_oids(objects)?;
    check_precancelled(&policy, manifest.context())?;
    if unique_objects.is_empty() {
        return Ok(BTreeMap::new());
    }

    let context = manifest.context();
    let max_stderr = policy.output_limits.max_stderr_bytes;
    let chunk_size = policy.output_limits.read_chunk_bytes;
    let mut child = spawn_duplex(manifest, Request::CatFileBatch, policy)
        .await
        .map_err(GitError::Run)?;

    let stdin = child.take_stdin().ok_or(GitError::InvalidOutput)?;
    let stdout = child.take_stdout().ok_or(GitError::InvalidOutput)?;
    let stderr_pipe = child.take_stderr();

    let mut stderr_buf = Vec::new();
    let mut stderr_state = if stderr_pipe.is_some() {
        PipeDrainState::Partial
    } else {
        PipeDrainState::Complete
    };

    let pipes = BatchIoPipes {
        stdin,
        stdout,
        stderr: stderr_pipe,
        max_stderr,
        chunk_size,
    };
    let io_result = drive_batch_io(
        &child,
        pipes,
        &unique_objects,
        max_blob_bytes,
        &mut stderr_buf,
        &mut stderr_state,
    )
    .await;

    finalize_batch_result(child, context, io_result, stderr_buf, stderr_state).await
}

struct BatchIoPipes {
    stdin: ChildStdin,
    stdout: ChildStdout,
    stderr: Option<ChildStderr>,
    max_stderr: usize,
    chunk_size: usize,
}

fn validate_and_dedup_oids<'a>(objects: &[&'a str]) -> Result<Vec<&'a str>, GitError> {
    let mut seen = BTreeSet::new();
    let mut unique = Vec::new();
    for &object in objects {
        if !valid_oid(object) {
            return Err(GitError::InvalidRevision);
        }
        if seen.insert(object) {
            unique.push(object);
        }
    }
    Ok(unique)
}

fn check_precancelled(policy: &AsyncCommandPolicy, context: &'static str) -> Result<(), GitError> {
    if !policy
        .cancellation
        .as_ref()
        .is_some_and(CancellationToken::is_cancelled)
    {
        return Ok(());
    }
    Err(GitError::Run(
        AsyncCommandOutcome {
            reason: TerminationReason::Cancelled,
            stdout: Vec::new(),
            stderr: Vec::new(),
            partial: PartialOutputStatus {
                stdout: PipeDrainState::Partial,
                stderr: PipeDrainState::Partial,
                cleanup: CleanupState::NotNeeded,
            },
            elapsed: std::time::Duration::ZERO,
        }
        .into_output(context, "git")
        .expect_err("cancelled outcome converts to SoldrError"),
    ))
}

async fn drive_batch_io(
    child: &AsyncDuplexChild,
    pipes: BatchIoPipes,
    unique_objects: &[&str],
    max_blob_bytes: usize,
    stderr_buf: &mut Vec<u8>,
    stderr_state: &mut PipeDrainState,
) -> Result<BTreeMap<String, Vec<u8>>, LoopAbort> {
    let deadline_at = child.deadline_at();
    let io_fut = read_all_blobs(
        pipes.stdin,
        BufReader::new(pipes.stdout),
        unique_objects,
        max_blob_bytes,
    );
    tokio::pin!(io_fut);
    let stderr_fut =
        drain_stderr_pipe(pipes.stderr, stderr_buf, pipes.max_stderr, pipes.chunk_size);
    tokio::pin!(stderr_fut);
    let sleep = tokio::time::sleep_until(deadline_at);
    tokio::pin!(sleep);
    let cancel = child.cancelled();
    tokio::pin!(cancel);

    let mut stderr_done = false;
    let primary = loop {
        tokio::select! {
            biased;
            () = &mut cancel => break Err(LoopAbort::Termination(TerminationReason::Cancelled)),
            () = &mut sleep => break Err(LoopAbort::Termination(TerminationReason::TimedOut)),
            res = &mut io_fut => break res.map_err(LoopAbort::Read),
            res = &mut stderr_fut, if !stderr_done => {
                stderr_done = true;
                if let Err(reason) = apply_stderr_drain(res, stderr_state) {
                    break Err(LoopAbort::Termination(reason));
                }
            }
        }
    };

    let should_drain_stderr = matches!(
        primary,
        Ok(_) | Err(LoopAbort::Read(BatchReadFailure::TransportIo(_)))
    );
    if !should_drain_stderr || stderr_done {
        return primary;
    }
    let drain_outcome = tokio::select! {
        biased;
        () = &mut cancel => Err(TerminationReason::Cancelled),
        () = &mut sleep => Err(TerminationReason::TimedOut),
        res = &mut stderr_fut => res,
    };
    apply_stderr_drain(drain_outcome, stderr_state).map_err(LoopAbort::Termination)?;
    primary
}

fn apply_stderr_drain(
    outcome: Result<PipeDrainState, TerminationReason>,
    stderr_state: &mut PipeDrainState,
) -> Result<(), TerminationReason> {
    match outcome {
        Ok(state) => {
            *stderr_state = state;
            Ok(())
        }
        Err(reason) => {
            if matches!(reason, TerminationReason::OutputLimitExceeded { .. }) {
                *stderr_state = PipeDrainState::Truncated;
            }
            Err(reason)
        }
    }
}

async fn finalize_batch_result(
    mut child: AsyncDuplexChild,
    context: &'static str,
    io_result: Result<BTreeMap<String, Vec<u8>>, LoopAbort>,
    stderr_buf: Vec<u8>,
    stderr_state: PipeDrainState,
) -> Result<BTreeMap<String, Vec<u8>>, GitError> {
    match io_result {
        Ok(blobs) => {
            let outcome = child
                .finish_wait(PipeDrainState::Complete, stderr_buf, stderr_state)
                .await;
            let out = outcome.into_output(context, "git").map_err(GitError::Run)?;
            if !out.status.success() {
                return Err(GitError::from_exit(&out));
            }
            Ok(blobs)
        }
        Err(LoopAbort::Read(BatchReadFailure::BlobTooLarge {
            object,
            size,
            limit,
        })) => {
            let _ = child.teardown().await;
            Err(GitError::BlobTooLarge {
                object,
                size,
                limit,
            })
        }
        Err(LoopAbort::Read(BatchReadFailure::InvalidOutput)) => {
            let _ = child.teardown().await;
            Err(GitError::InvalidOutput)
        }
        Err(LoopAbort::Read(BatchReadFailure::TransportIo(kind))) => {
            let outcome = child
                .finish_wait(PipeDrainState::Partial, stderr_buf, stderr_state)
                .await;
            let out = outcome.into_output(context, "git").map_err(GitError::Run)?;
            if !out.status.success() {
                return Err(GitError::from_exit(&out));
            }
            if kind == io::ErrorKind::UnexpectedEof {
                return Err(GitError::InvalidOutput);
            }
            Err(GitError::Run(
                AsyncCommandOutcome {
                    reason: TerminationReason::IoFailed(kind),
                    stdout: Vec::new(),
                    stderr: out.stderr,
                    partial: PartialOutputStatus {
                        stdout: PipeDrainState::Partial,
                        stderr: stderr_state,
                        cleanup: CleanupState::NotNeeded,
                    },
                    elapsed: std::time::Duration::ZERO,
                }
                .into_output(context, "git")
                .expect_err("IoFailed converts to SoldrError"),
            ))
        }
        Err(LoopAbort::Termination(reason)) => {
            let outcome = child
                .abort(reason, PipeDrainState::Partial, stderr_buf, stderr_state)
                .await;
            Err(GitError::Run(
                outcome
                    .into_output(context, "git")
                    .expect_err("aborted outcome converts to SoldrError"),
            ))
        }
    }
}

async fn read_all_blobs(
    mut stdin: ChildStdin,
    mut stdout: BufReader<ChildStdout>,
    unique_objects: &[&str],
    max_blob_bytes: usize,
) -> Result<BTreeMap<String, Vec<u8>>, BatchReadFailure> {
    let mut blobs = BTreeMap::new();
    for &object in unique_objects {
        let data = read_single_blob(&mut stdin, &mut stdout, object, max_blob_bytes).await?;
        blobs.insert(object.to_owned(), data);
    }
    drop(stdin);
    Ok(blobs)
}

async fn read_single_blob(
    stdin: &mut ChildStdin,
    stdout: &mut BufReader<ChildStdout>,
    object: &str,
    max_blob_bytes: usize,
) -> Result<Vec<u8>, BatchReadFailure> {
    let line = format!("{object}\n");
    stdin
        .write_all(line.as_bytes())
        .await
        .map_err(|err| BatchReadFailure::TransportIo(err.kind()))?;
    stdin
        .flush()
        .await
        .map_err(|err| BatchReadFailure::TransportIo(err.kind()))?;

    let mut header = String::new();
    let n = stdout
        .take(MAX_BATCH_HEADER_BYTES)
        .read_line(&mut header)
        .await
        .map_err(|err| BatchReadFailure::TransportIo(err.kind()))?;
    if n == 0 {
        return Err(BatchReadFailure::TransportIo(io::ErrorKind::UnexpectedEof));
    }
    if !header.ends_with('\n') {
        return Err(BatchReadFailure::InvalidOutput);
    }

    let mut parts = header.split_whitespace();
    if parts.next() != Some(object) || parts.next() != Some("blob") {
        return Err(BatchReadFailure::InvalidOutput);
    }
    let size: usize = parts
        .next()
        .ok_or(BatchReadFailure::InvalidOutput)?
        .parse()
        .map_err(|_| BatchReadFailure::InvalidOutput)?;
    if parts.next().is_some() {
        return Err(BatchReadFailure::InvalidOutput);
    }
    if size > max_blob_bytes {
        return Err(BatchReadFailure::BlobTooLarge {
            object: object.to_owned(),
            size,
            limit: max_blob_bytes,
        });
    }

    let mut data = vec![0u8; size];
    stdout
        .read_exact(&mut data)
        .await
        .map_err(|err| BatchReadFailure::TransportIo(err.kind()))?;
    let mut terminator = [0u8; 1];
    stdout
        .read_exact(&mut terminator)
        .await
        .map_err(|err| BatchReadFailure::TransportIo(err.kind()))?;
    if terminator != *b"\n" {
        return Err(BatchReadFailure::InvalidOutput);
    }
    Ok(data)
}
