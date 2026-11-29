//! Linux fs implementation: `sendfile(2)` from a regular file to a socket.

use std::io;
use std::os::fd::AsRawFd;

/// Send the first `length` bytes of `file` to `socket` without copying them
/// through user space. Returns `Ok(true)` once every byte is sent.
pub async fn send_file(
    socket: &kernal_api::rt::tokio::net::TcpStream,
    file: &std::fs::File,
    length: u64,
) -> io::Result<bool> {
    let end = libc::off_t::try_from(length).map_err(io::Error::other)?;
    let mut offset: libc::off_t = 0;
    while offset < end {
        socket.writable().await?;
        let remaining = usize::try_from(end - offset)
            .unwrap_or(usize::MAX)
            .min(1 << 30);
        let result = socket.try_io(kernal_api::rt::tokio::io::Interest::WRITABLE, || {
            // SAFETY: both descriptors stay open for the call, `offset` is a
            // valid in/out pointer and the kernel bounds the copy by `remaining`.
            let sent = unsafe {
                libc::sendfile(socket.as_raw_fd(), file.as_raw_fd(), &mut offset, remaining)
            };
            if sent < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(sent)
            }
        });
        match result {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "file shorter than its length",
                ))
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}
