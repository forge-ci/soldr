//! Frame encoding/decoding for the daemon protocol. Sync helpers serve the
//! wrapper-side client (no tokio runtime on the hot path); async helpers serve
//! the daemon.
//!
//! ## Wire shape
//!
//! ```text
//! [u32 LE body_len][u32 LE protocol_version][prost body]
//! ```
//!
//! The body is a prost-encoded `WireRequest` / `WireResponse` (see
//! [`crate::daemon::wire`]). The 8-byte header is frozen across versions so
//! version mismatches fail fast without mis-decoding payloads.

use crate::daemon::protocol::{
    Request, Response, WireDecodeError, MAX_BODY_BYTES, PROTOCOL_VERSION,
};
use crate::daemon::wire;
use std::io::{self, Read, Write};
use std::time::Duration;

const HEADER_BYTES: usize = 8;

/// Sentinel in the header's version slot marking a **pre-handshake reject
/// record** (#1853).
///
/// The daemon cannot answer a peer whose protocol it does not speak — any
/// versioned frame it writes would be rejected by that peer's own header
/// check. But the 8-byte header layout is frozen across every version (see
/// the module docs), so a record carrying an impossible version is parseable
/// by all of them, in both directions, forever.
///
/// Already-shipped clients hit the version-mismatch branch below and surface
/// `protocol version mismatch: peer=4294967295, …` — imperfect, but a
/// *diagnosable, classifiable* error delivered immediately instead of an
/// opaque `ECONNRESET` after a 30 s retry budget. Patched clients report the
/// daemon's actual reason string.
///
/// Deliberately not prost: it must stay decodable by versions that share no
/// schema with us.
pub const REJECT_RECORD_VERSION: u32 = u32::MAX;

/// Cap on a reject reason so a malicious or confused peer cannot make us
/// allocate on its behalf.
const MAX_REJECT_REASON_BYTES: usize = 512;

/// Typed pre-handshake / frame-header error carried inside an `io::Error`
/// so [`crate::daemon::client::ClientError::from`] classifies version skew
/// and pre-handshake rejections without string matching (#1853, soldr#5753).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DaemonHandshakeError {
    #[error("protocol version mismatch: peer={peer}, expected={expected}")]
    VersionMismatch { peer: u32, expected: u32 },
    #[error("daemon rejected connection: {reason}")]
    Rejected { reason: String },
}

/// Encode a pre-handshake reject record: `[u32 LE len][u32 LE sentinel][utf-8]`.
pub fn encode_reject_record(reason: &str) -> Vec<u8> {
    // Truncate on a char boundary so the peer still receives valid UTF-8.
    let mut end = reason.len().min(MAX_REJECT_REASON_BYTES);
    while end > 0 && !reason.is_char_boundary(end) {
        end -= 1;
    }
    let reason = &reason.as_bytes()[..end];
    let mut buf = Vec::with_capacity(HEADER_BYTES + reason.len());
    buf.extend_from_slice(&(reason.len() as u32).to_le_bytes());
    buf.extend_from_slice(&REJECT_RECORD_VERSION.to_le_bytes());
    buf.extend_from_slice(reason);
    buf
}
/// Server-side async frame read/write backstop, aligned with
/// `client::DEFAULT_REPLY_TIMEOUT_SECS` (30 minutes) so long-lived control
/// requests (such as resident-capacity leases or cache flushes) share the same
/// upper bound as clients.
const ASYNC_FRAME_READ_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const ASYNC_FRAME_WRITE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

fn decode_error(e: WireDecodeError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e)
}

fn timed_out(operation: &str, duration: Duration) -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        format!("{operation} timed out after {}s", duration.as_secs()),
    )
}

/// Abstracts over Request/Response so encode/read helpers don't have
/// to be split into four functions per direction. Each impl plugs in
/// the appropriate prost encode/decode pair from [`crate::daemon::wire`].
pub trait WireBody: Sized {
    fn encode_wire(&self) -> Vec<u8>;
    fn decode_wire(bytes: &[u8]) -> Result<Self, WireDecodeError>;
}

impl WireBody for Request {
    fn encode_wire(&self) -> Vec<u8> {
        wire::encode_request(self)
    }
    fn decode_wire(bytes: &[u8]) -> Result<Self, WireDecodeError> {
        wire::decode_request(bytes)
    }
}

impl WireBody for Response {
    fn encode_wire(&self) -> Vec<u8> {
        wire::encode_response(self)
    }
    fn decode_wire(bytes: &[u8]) -> Result<Self, WireDecodeError> {
        wire::decode_response(bytes)
    }
}

pub fn encode_frame<T: WireBody>(msg: &T) -> io::Result<Vec<u8>> {
    encode_frame_for_version(msg, PROTOCOL_VERSION)
}

pub(crate) fn encode_frame_for_version<T: WireBody>(
    msg: &T,
    protocol_version: u32,
) -> io::Result<Vec<u8>> {
    let body = msg.encode_wire();
    if body.len() as u32 > MAX_BODY_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame body exceeds MAX_BODY_BYTES",
        ));
    }
    let mut buf = Vec::with_capacity(HEADER_BYTES + body.len());
    buf.extend_from_slice(&(body.len() as u32).to_le_bytes());
    buf.extend_from_slice(&protocol_version.to_le_bytes());
    buf.extend_from_slice(&body);
    Ok(buf)
}

pub fn write_frame_sync<W: Write, T: WireBody>(w: &mut W, msg: &T) -> io::Result<()> {
    write_frame_sync_for_version(w, msg, PROTOCOL_VERSION)
}

pub(crate) fn write_frame_sync_for_version<W: Write, T: WireBody>(
    w: &mut W,
    msg: &T,
    protocol_version: u32,
) -> io::Result<()> {
    let frame = encode_frame_for_version(msg, protocol_version)?;
    w.write_all(&frame)?;
    w.flush()?;
    Ok(())
}

pub fn read_frame_sync<R: Read, T: WireBody>(r: &mut R) -> io::Result<T> {
    read_frame_sync_for_version(r, PROTOCOL_VERSION)
}

pub(crate) fn read_frame_sync_for_version<R: Read, T: WireBody>(
    r: &mut R,
    expected_version: u32,
) -> io::Result<T> {
    let mut header = [0u8; HEADER_BYTES];
    r.read_exact(&mut header)?;
    let body_len = u32::from_le_bytes(header[..4].try_into().expect("4 bytes"));
    let version = u32::from_le_bytes(header[4..].try_into().expect("4 bytes"));
    if version == REJECT_RECORD_VERSION {
        return Err(read_reject_record_sync(r, body_len));
    }
    if version != expected_version {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            DaemonHandshakeError::VersionMismatch {
                peer: version,
                expected: expected_version,
            },
        ));
    }
    if body_len > MAX_BODY_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame body exceeds MAX_BODY_BYTES",
        ));
    }
    let mut body = vec![0u8; body_len as usize];
    r.read_exact(&mut body)?;
    T::decode_wire(&body).map_err(decode_error)
}

/// Turn a reject record's payload into the error the caller sees (#1853).
///
/// Failure to read the reason is not itself interesting — the peer already
/// told us it is hanging up, so fall back to a generic message rather than
/// masking the rejection with an I/O error.
fn read_reject_record_sync<R: Read>(r: &mut R, body_len: u32) -> io::Error {
    let want = (body_len as usize).min(MAX_REJECT_REASON_BYTES);
    let mut reason = vec![0u8; want];
    let reason = match r.read_exact(&mut reason) {
        Ok(()) => String::from_utf8_lossy(&reason).into_owned(),
        Err(_) => "daemon rejected the connection".to_string(),
    };
    io::Error::new(
        io::ErrorKind::InvalidData,
        DaemonHandshakeError::Rejected { reason },
    )
}

pub async fn write_frame_async<W, T>(w: &mut W, msg: &T) -> io::Result<()>
where
    W: kernal_api::rt::tokio::io::AsyncWrite + Unpin,
    T: WireBody,
{
    write_frame_async_for_version(w, msg, PROTOCOL_VERSION).await
}

pub(crate) async fn write_frame_async_for_version<W, T>(
    w: &mut W,
    msg: &T,
    protocol_version: u32,
) -> io::Result<()>
where
    W: kernal_api::rt::tokio::io::AsyncWrite + Unpin,
    T: WireBody,
{
    use kernal_api::rt::tokio::io::AsyncWriteExt;
    use kernal_api::rt::tokio::time::timeout;
    let frame = encode_frame_for_version(msg, protocol_version)?;
    timeout(ASYNC_FRAME_WRITE_TIMEOUT, w.write_all(&frame))
        .await
        .map_err(|_| timed_out("daemon IPC frame write", ASYNC_FRAME_WRITE_TIMEOUT))??;
    timeout(ASYNC_FRAME_WRITE_TIMEOUT, w.flush())
        .await
        .map_err(|_| timed_out("daemon IPC frame flush", ASYNC_FRAME_WRITE_TIMEOUT))??;
    Ok(())
}

pub async fn read_frame_async<R, T>(r: &mut R) -> io::Result<T>
where
    R: kernal_api::rt::tokio::io::AsyncRead + Unpin,
    T: WireBody,
{
    read_frame_async_for_version(r, PROTOCOL_VERSION).await
}

pub(crate) async fn read_frame_async_for_version<R, T>(
    r: &mut R,
    expected_version: u32,
) -> io::Result<T>
where
    R: kernal_api::rt::tokio::io::AsyncRead + Unpin,
    T: WireBody,
{
    read_frame_async_with_prefix_for_version(r, &[], expected_version).await
}

pub async fn read_frame_async_with_prefix<R, T>(r: &mut R, prefix: &[u8]) -> io::Result<T>
where
    R: kernal_api::rt::tokio::io::AsyncRead + Unpin,
    T: WireBody,
{
    read_frame_async_with_prefix_for_version(r, prefix, PROTOCOL_VERSION).await
}

async fn read_frame_async_with_prefix_for_version<R, T>(
    r: &mut R,
    prefix: &[u8],
    expected_version: u32,
) -> io::Result<T>
where
    R: kernal_api::rt::tokio::io::AsyncRead + Unpin,
    T: WireBody,
{
    use kernal_api::rt::tokio::io::AsyncReadExt;
    use kernal_api::rt::tokio::time::timeout;
    if prefix.len() > HEADER_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "frame prefix exceeds header length",
        ));
    }
    let mut header = [0u8; HEADER_BYTES];
    header[..prefix.len()].copy_from_slice(prefix);
    if prefix.len() < HEADER_BYTES {
        timeout(
            ASYNC_FRAME_READ_TIMEOUT,
            r.read_exact(&mut header[prefix.len()..]),
        )
        .await
        .map_err(|_| timed_out("daemon IPC frame header read", ASYNC_FRAME_READ_TIMEOUT))??;
    }
    let body_len = u32::from_le_bytes(header[..4].try_into().expect("4 bytes"));
    let version = u32::from_le_bytes(header[4..].try_into().expect("4 bytes"));
    if version != expected_version {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            DaemonHandshakeError::VersionMismatch {
                peer: version,
                expected: expected_version,
            },
        ));
    }
    if body_len > MAX_BODY_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame body exceeds MAX_BODY_BYTES",
        ));
    }
    let mut body = vec![0u8; body_len as usize];
    timeout(ASYNC_FRAME_READ_TIMEOUT, r.read_exact(&mut body))
        .await
        .map_err(|_| timed_out("daemon IPC frame body read", ASYNC_FRAME_READ_TIMEOUT))??;
    T::decode_wire(&body).map_err(decode_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::protocol::Request;
    use std::io::Cursor;

    #[test]
    fn round_trip_record_target_touch() {
        let msg = Request::RecordTargetTouch {
            path: "/tmp/example/target".into(),
            unix_seconds: 1_700_000_000,
        };
        let frame = encode_frame(&msg).expect("encode");
        let mut cursor = Cursor::new(frame);
        let decoded: Request = read_frame_sync(&mut cursor).expect("decode");
        assert!(matches!(
            decoded,
            Request::RecordTargetTouch { ref path, unix_seconds }
                if path == "/tmp/example/target" && unix_seconds == 1_700_000_000
        ));
    }

    #[test]
    fn version_mismatch_is_invalid_data() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes.extend_from_slice(&999u32.to_le_bytes());
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        let mut cursor = Cursor::new(bytes);
        let err = read_frame_sync::<_, Request>(&mut cursor).expect_err("must error");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            err.get_ref()
                .and_then(|source| source.downcast_ref::<DaemonHandshakeError>()),
            Some(&DaemonHandshakeError::VersionMismatch {
                peer: 999,
                expected: PROTOCOL_VERSION,
            })
        );
    }

    /// #1853: the reject record must be decodable by a reader expecting ANY
    /// protocol version — that is the whole point of putting a sentinel in
    /// the frozen header rather than sending a versioned frame.
    #[test]
    fn reject_record_is_readable_at_every_protocol_version() {
        let record = encode_reject_record("protocol version mismatch: peer=9, daemon=18");

        for reader_version in [9, 17, PROTOCOL_VERSION] {
            let mut cursor = Cursor::new(record.clone());
            let err = read_frame_sync_for_version::<_, Request>(&mut cursor, reader_version)
                .expect_err("a reject record is never a valid frame");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                err.get_ref()
                    .and_then(|source| source.downcast_ref::<DaemonHandshakeError>()),
                Some(&DaemonHandshakeError::Rejected {
                    reason: "protocol version mismatch: peer=9, daemon=18".to_string(),
                })
            );
            let message = err.to_string();
            assert!(
                message.contains("daemon rejected connection"),
                "reader at v{reader_version} lost the reason: {message}"
            );
            assert!(
                message.contains("peer=9, daemon=18"),
                "reader at v{reader_version} lost the detail: {message}"
            );
        }
    }

    /// A truncated record must still name the rejection rather than
    /// masquerading as an I/O failure — the peer already told us it is
    /// hanging up.
    #[test]
    fn truncated_reject_record_still_reports_a_rejection() {
        let mut record = encode_reject_record("some long reason that gets cut off");
        record.truncate(HEADER_BYTES + 4);
        let mut cursor = Cursor::new(record);
        let err = read_frame_sync::<_, Request>(&mut cursor).expect_err("must error");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("daemon rejected the connection"),
            "{err}"
        );
    }

    /// The reason is capped, and the cap must not split a UTF-8 sequence.
    #[test]
    fn oversized_reject_reason_is_truncated_on_a_char_boundary() {
        let record = encode_reject_record(&"é".repeat(MAX_REJECT_REASON_BYTES));
        let len = u32::from_le_bytes(record[..4].try_into().unwrap()) as usize;
        assert!(len <= MAX_REJECT_REASON_BYTES);
        std::str::from_utf8(&record[HEADER_BYTES..]).expect("payload stays valid UTF-8");
    }

    #[test]
    fn explicit_protocol_version_round_trips_only_with_matching_reader() {
        let msg = Request::Status;
        let frame = encode_frame_for_version(&msg, 17).expect("encode legacy frame");

        let decoded: Request = read_frame_sync_for_version(&mut Cursor::new(frame.clone()), 17)
            .expect("matching legacy reader");
        assert!(matches!(decoded, Request::Status));

        let err = read_frame_sync::<_, Request>(&mut Cursor::new(frame))
            .expect_err("current reader must reject a legacy frame");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn oversize_body_is_rejected_on_encode() {
        // A path string exceeding `MAX_BODY_BYTES` must be rejected on encode
        // once prost varint-length-prefixes the string field.
        let blob = "x".repeat((MAX_BODY_BYTES + 1) as usize);
        let msg = Request::RecordTargetTouch {
            path: blob,
            unix_seconds: 0,
        };
        let err = encode_frame(&msg).expect_err("too large");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
