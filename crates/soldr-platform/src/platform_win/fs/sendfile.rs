//! No zero-copy socket transfer here; callers fall back to a buffered copy.

use std::io;

/// Always `Ok(false)`: nothing was sent, the caller copies instead.
pub async fn send_file(
    _socket: &kernal_api::rt::tokio::net::TcpStream,
    _file: &std::fs::File,
    _length: u64,
) -> io::Result<bool> {
    Ok(false)
}
