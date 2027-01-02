//! Portable local-socket relay for Windows named pipes.

use crate::platform_win::ipc::AsyncStream;

/// Relay a pair of established local sockets until either side closes, then
/// close both.
///
/// `tokio::io::copy_bidirectional` must not be used here. It forwards a close
/// with `poll_shutdown`, which does nothing on these sockets, and then waits
/// for the other side to close too. The other side never learns of the close,
/// so both sockets stay open for good.
///
/// Each copy writes out all it has read before it reports the close, so a last
/// message is still delivered. A half-close is not preserved: it cannot be
/// told apart from a close here.
pub async fn relay_local_socket_session(
    client: AsyncStream,
    daemon: AsyncStream,
) -> std::io::Result<()> {
    let (mut client_reader, mut client_writer) = tokio::io::split(client);
    let (mut daemon_reader, mut daemon_writer) = tokio::io::split(daemon);
    tokio::select! {
        sent = tokio::io::copy(&mut client_reader, &mut daemon_writer) => sent,
        received = tokio::io::copy(&mut daemon_reader, &mut client_writer) => received,
    }
    .map(drop)
}
