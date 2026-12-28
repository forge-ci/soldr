//! SESSION `0x5350` output sink (soldr#2388).
//!
//! [`CompileOutputSink`](crate::daemon::compile_sink::CompileOutputSink)
//! implementation for the SESSION wire: encodes embedded-zccache stdout,
//! stderr, and exit as `SessionFrame`s on `[1][u32 len][Frame{0x5350}]` and
//! attaches `cache_outcome` and `compile_id` on `SessionExit.metadata`
//! (running-process#934). Transport-only; execution stays in the embedded
//! zccache service.

use std::collections::HashMap;

use kernal_api::rt::tokio::io::{AsyncWrite, AsyncWriteExt};
use running_process::broker::protocol_v2::{session_frame, SessionExit, SessionFrame};
use running_process::broker::session_codec::encode_session_frame;

use crate::daemon::compile_sink::CompileOutputSink;

/// Metadata key: the daemon's cache outcome (an `i32` `CacheOutcome` discriminant,
/// stringified). Consumed by the wrapper/build-history on the SESSION path.
pub(crate) const META_CACHE_OUTCOME: &str = "cache_outcome";
/// Metadata key: the per-compile id.
pub(crate) const META_COMPILE_ID: &str = "compile_id";

/// Typed metadata carried on the terminal SESSION `SessionExit` frame
/// (running-process#934, soldr#5753). Shared codec between `SessionCompileSink`
/// and `soldr-cli`'s `session_transport` so wire keys and discriminant parsing
/// live in one place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionExitMeta {
    pub cache_outcome: Option<crate::daemon::protocol::CacheOutcome>,
    pub compile_id: Option<String>,
}

impl SessionExitMeta {
    #[must_use]
    pub fn new(
        cache_outcome: crate::daemon::protocol::CacheOutcome,
        compile_id: impl Into<String>,
    ) -> Self {
        Self {
            cache_outcome: Some(cache_outcome),
            compile_id: Some(compile_id.into()),
        }
    }

    #[must_use]
    pub fn to_wire_map(&self) -> HashMap<String, String> {
        let mut metadata = HashMap::new();
        if let Some(outcome) = self.cache_outcome {
            metadata.insert(
                META_CACHE_OUTCOME.to_string(),
                outcome.to_wire().to_string(),
            );
        }
        if let Some(compile_id) = &self.compile_id {
            metadata.insert(META_COMPILE_ID.to_string(), compile_id.clone());
        }
        metadata
    }

    #[must_use]
    pub fn from_wire_map(metadata: &HashMap<String, String>) -> Self {
        let cache_outcome = metadata
            .get(META_CACHE_OUTCOME)
            .and_then(|raw| raw.parse::<i32>().ok())
            .map(crate::daemon::protocol::CacheOutcome::from_wire);
        let compile_id = metadata.get(META_COMPILE_ID).cloned();
        Self {
            cache_outcome,
            compile_id,
        }
    }
}

/// A [`CompileOutputSink`] that writes SESSION-lane `SessionFrame`s to `writer`.
pub(crate) struct SessionCompileSink<'a, W> {
    writer: &'a mut W,
    /// Session-local outbound sequence, carried in each frame's envelope
    /// `request_id` for observability (see `session_codec`).
    seq: u64,
}

impl<'a, W> SessionCompileSink<'a, W> {
    pub(crate) fn new(writer: &'a mut W) -> Self {
        Self { writer, seq: 0 }
    }
}

impl<W: AsyncWrite + Unpin> SessionCompileSink<'_, W> {
    async fn write_frame(&mut self, frame: SessionFrame) -> std::io::Result<()> {
        let bytes = encode_session_frame(&frame, self.seq)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        self.seq = self.seq.wrapping_add(1);
        self.writer.write_all(&bytes).await?;
        self.writer.flush().await
    }
}

impl<W: AsyncWrite + Unpin> CompileOutputSink for SessionCompileSink<'_, W> {
    async fn emit_stdout_chunk(&mut self, chunk: &[u8]) -> std::io::Result<()> {
        self.write_frame(SessionFrame {
            kind: Some(session_frame::Kind::Stdout(chunk.to_vec())),
        })
        .await
    }

    async fn emit_stderr_chunk(&mut self, chunk: &[u8]) -> std::io::Result<()> {
        self.write_frame(SessionFrame {
            kind: Some(session_frame::Kind::Stderr(chunk.to_vec())),
        })
        .await
    }

    async fn emit_done(
        &mut self,
        exit_code: i32,
        _cached: bool,
        cache_outcome: crate::daemon::protocol::CacheOutcome,
        compile_id: &str,
    ) -> std::io::Result<()> {
        // `cached` is redundant with `cache_outcome` on this wire; carry the
        // richer discriminant plus the compile id on the terminal frame.
        let metadata = SessionExitMeta::new(cache_outcome, compile_id).to_wire_map();
        self.write_frame(SessionFrame {
            kind: Some(session_frame::Kind::Exit(SessionExit {
                code: exit_code,
                signal: 0,
                metadata,
            })),
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use running_process::broker::session_codec::try_decode_session_frame;

    #[test]
    #[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
    fn session_sink_frames_round_trip_through_session_codec() {
        kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut buf: Vec<u8> = Vec::new();
                {
                    let mut sink = SessionCompileSink::new(&mut buf);
                    sink.emit_stdout_chunk(b"HELLO").await.unwrap();
                    sink.emit_stderr_chunk(b"WARN").await.unwrap();
                    sink.emit_done(
                        7,
                        true,
                        crate::daemon::protocol::CacheOutcome::Miss,
                        "c000000a",
                    )
                    .await
                    .unwrap();
                }

                // Decode the three frames back off the wire and check fidelity.
                let mut rest = &buf[..];
                let mut kinds = Vec::new();
                while let Some(decoded) = try_decode_session_frame(rest).unwrap() {
                    kinds.push(decoded.frame.kind.clone().unwrap());
                    rest = &rest[decoded.consumed..];
                }
                assert!(rest.is_empty(), "all bytes consumed");
                assert_eq!(kinds.len(), 3, "stdout + stderr + exit");
                assert!(matches!(&kinds[0], session_frame::Kind::Stdout(b) if b == b"HELLO"));
                assert!(matches!(&kinds[1], session_frame::Kind::Stderr(b) if b == b"WARN"));
                match &kinds[2] {
                    session_frame::Kind::Exit(e) => {
                        assert_eq!(e.code, 7);
                        let meta = SessionExitMeta::from_wire_map(&e.metadata);
                        assert_eq!(
                            meta.cache_outcome,
                            Some(crate::daemon::protocol::CacheOutcome::Miss)
                        );
                        assert_eq!(meta.compile_id.as_deref(), Some("c000000a"));
                    }
                    other => panic!("expected Exit, got {other:?}"),
                }
            });
    }

    #[test]
    fn session_exit_meta_round_trips_and_handles_missing_keys() {
        let meta = SessionExitMeta::new(crate::daemon::protocol::CacheOutcome::Hit, "c001");
        let wire = meta.to_wire_map();
        assert_eq!(SessionExitMeta::from_wire_map(&wire), meta);

        let empty = SessionExitMeta::from_wire_map(&HashMap::new());
        assert_eq!(empty.cache_outcome, None);
        assert_eq!(empty.compile_id, None);
    }
}
