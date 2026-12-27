#![expect(
    missing_docs,
    reason = "internal Linux IPC control backend re-exported through platform::ipc"
)]

use kernal_api::ipc::raw::local_socket::traits::Stream as _;
use kernal_api::ipc::raw::local_socket::ToFsName as _;
use std::io;
use std::time::Duration;

pub type ControlStream = kernal_api::ipc::raw::local_socket::Stream;

pub fn connect(endpoint: String, timeout: Duration) -> io::Result<ControlStream> {
    let name = endpoint.to_fs_name::<kernal_api::ipc::raw::local_socket::GenericFilePath>()?;
    let stream = kernal_api::ipc::raw::local_socket::ConnectOptions::new()
        .name(name)
        .wait_mode(kernal_api::ipc::raw::ConnectWaitMode::Timeout(timeout))
        .connect_sync()?;
    stream.set_recv_timeout(Some(timeout))?;
    stream.set_send_timeout(Some(timeout))?;
    Ok(stream)
}

pub fn configure_timeouts(
    stream: &mut ControlStream,
    recv: Duration,
    send: Duration,
) -> io::Result<()> {
    stream.set_recv_timeout(Some(recv))?;
    stream.set_send_timeout(Some(send))
}
