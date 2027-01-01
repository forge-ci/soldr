//! Byte relay between one broker client and its daemon connection.
//!
//! It lives here so that its tests run on every target: how a close reaches the
//! other side depends on the host's local sockets.

use kernal_api::rt::tokio;
use std::future::Future;
use std::io;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite};

/// Relay until either side closes, then close both.
///
/// `copy_bidirectional` is wrong here. It forwards a close with
/// `poll_shutdown`, which is a no-op on local sockets, and then waits for the
/// other side to close too. The daemon never learned that the client was gone,
/// so every such relay stayed open for good: two descriptors here and one in
/// the daemon, until the daemon ran out and every build on the host failed.
///
/// Clients never half-close, so a closed client wants no reply. Each copy
/// writes out all it has read before it reports the close, so a last request
/// or a last reply is still delivered.
pub async fn relay<C, B>(client: C, backend: B) -> io::Result<()>
where
    C: AsyncRead + AsyncWrite,
    B: AsyncRead + AsyncWrite,
{
    let (mut client_reader, mut client_writer) = tokio::io::split(client);
    let (mut backend_reader, mut backend_writer) = tokio::io::split(backend);
    tokio::select! {
        sent = tokio::io::copy(&mut client_reader, &mut backend_writer) => sent,
        received = tokio::io::copy(&mut backend_reader, &mut client_writer) => received,
    }
    .map(drop)
}

/// Run `work`, or return `None` as soon as the client hangs up.
///
/// For a step that does not touch the client but can take long: without this,
/// the socket of a client that gave up stays open until the step ends. Only for
/// a client that is waiting for a reply, because it reads from the client.
pub async fn until_hang_up<C, F>(client: &mut C, work: F) -> Option<F::Output>
where
    C: AsyncRead + Unpin,
    F: Future,
{
    let mut unexpected = [0_u8; 1];
    tokio::select! {
        biased;
        output = work => Some(output),
        _ = client.read(&mut unexpected) => None,
    }
}

#[cfg(test)]
#[path = "relay_tests.rs"]
mod tests;
