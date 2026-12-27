#![expect(
    missing_docs,
    reason = "internal Linux IPC broker backend re-exported through platform::ipc"
)]

use std::io;
use std::os::fd::{AsFd as _, AsRawFd as _, FromRawFd as _};

pub fn bind_listener(
    endpoint: &str,
    backlog: i32,
) -> io::Result<kernal_api::ipc::raw::local_socket::tokio::Listener> {
    if let Some(parent) = std::path::Path::new(endpoint).parent() {
        running_process::broker::secure_dir::ensure_private_dir(parent)?;
    }
    running_process::broker::server::singleton_bind::bind_singleton_with(endpoint, || {
        create_listener(endpoint, backlog)
    })
    .map_err(map_bind_singleton_error)
}

fn create_listener(
    endpoint: &str,
    backlog: i32,
) -> io::Result<kernal_api::ipc::raw::local_socket::tokio::Listener> {
    use kernal_api::ipc::raw::local_socket::ListenerOptions;
    use kernal_api::ipc::raw::os::unix::local_socket::ListenerOptionsExt as _;

    let name = running_process::broker::server::singleton_bind::wrap_socket_name(endpoint)
        .map_err(io::Error::other)?;
    let listener = ListenerOptions::new()
        .name(name)
        .mode(0o600)
        .create_tokio_as::<kernal_api::ipc::raw::os::unix::uds_local_socket::tokio::Listener>(
    )?;
    if unsafe { libc::listen(listener.as_fd().as_raw_fd(), backlog) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(listener.into())
}

fn map_bind_singleton_error(
    error: running_process::broker::server::singleton_bind::BindSingletonError,
) -> io::Error {
    use running_process::broker::server::singleton_bind::BindSingletonError;

    match error {
        BindSingletonError::InvalidName(message) => {
            io::Error::new(io::ErrorKind::InvalidInput, message)
        }
        BindSingletonError::AlreadyBound(error) | BindSingletonError::Other(error) => error,
    }
}

pub fn duplicate_stream(
    stream: &kernal_api::ipc::raw::local_socket::tokio::Stream,
) -> io::Result<kernal_api::ipc::raw::local_socket::Stream> {
    let kernal_api::ipc::raw::local_socket::tokio::Stream::UdSocket(stream) = stream;
    let duplicated = unsafe { libc::fcntl(stream.as_fd().as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if duplicated < 0 {
        return Err(io::Error::last_os_error());
    }
    let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(duplicated) };
    Ok(kernal_api::ipc::raw::os::unix::uds_local_socket::Stream::from(owned).into())
}

pub fn retire_endpoint(endpoint: &str) {
    let _ = std::fs::remove_file(endpoint);
}

/// Device, inode and change time of the socket file at `endpoint`, or `None`
/// when absent. soldr#3815: compared before unlinking so a broker only retires
/// its own file. The change time is part of it because a rebind can reuse the
/// freed inode number.
pub fn endpoint_identity(endpoint: &str) -> Option<(u64, u64, i128)> {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::symlink_metadata(endpoint).ok().map(|meta| {
        let ctime = i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec());
        (meta.dev(), meta.ino(), ctime)
    })
}

/// Unlink `endpoint` only while it is still the file identified by `identity`.
/// A successor broker that rebound the path keeps its socket.
pub fn retire_endpoint_if_identity(endpoint: &str, identity: Option<(u64, u64, i128)>) {
    if identity.is_some() && endpoint_identity(endpoint) == identity {
        let _ = std::fs::remove_file(endpoint);
    }
}

pub fn seed_stale_endpoint(endpoint: &std::path::Path) -> io::Result<()> {
    drop(std::os::unix::net::UnixListener::bind(endpoint)?);
    Ok(())
}
