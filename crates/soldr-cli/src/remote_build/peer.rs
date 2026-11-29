//! Relay-assisted transport for the existing loopback HTTP/2 protocol.

use kernal_api::log::tracing;
use std::future::Future;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use kernal_api::p2p::{
    self, Connection, Endpoint, PeerId, RecvStream, RelayMode, SecretKey, SendStream,
};
use kernal_api::rt::tokio::io::AsyncWriteExt;
use kernal_api::rt::tokio::net::{TcpListener, TcpStream};

const ALPN: &[u8] = b"soldr-remote-http/1";
use super::oauth::{Signal, SIGNAL};
const CONNECT_DEADLINE: Duration = Duration::from_secs(15);
const ACCEPTED: &[u8] = b"\x01";

pub(super) fn identity(path: &Path) -> io::Result<SecretKey> {
    match std::fs::read(path) {
        Ok(bytes) => return decode_key(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut file = kernal_api::fs::TemporaryFile::new_in(parent)?;
    crate::platform::fs::permissions::restore_mode(file.path(), Some(0o600))?;
    file.write_all(&SecretKey::generate().to_bytes())?;
    file.as_file().sync_all()?;
    match file.persist_noclobber(path) {
        Ok(_) => {}
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.error),
    }
    decode_key(std::fs::read(path)?)
}

fn decode_key(bytes: Vec<u8>) -> io::Result<SecretKey> {
    let seed = bytes
        .try_into()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "expected a 32-byte peer key"))?;
    Ok(SecretKey::from_bytes(&seed))
}

pub(super) async fn loopback_listener(address: SocketAddr) -> io::Result<TcpListener> {
    if !address.ip().is_loopback() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Remote build HTTP listeners must bind to loopback",
        ));
    }
    TcpListener::bind(address).await
}

async fn endpoint(key: &Path, relay_only: bool) -> io::Result<Endpoint> {
    let relay_mode = if relay_only {
        RelayMode::RelayOnly
    } else {
        RelayMode::Default
    };
    let endpoint = Endpoint::bind(identity(key)?, Some(SIGNAL), relay_mode).await?;
    endpoint.set_alpns(&[ALPN]);
    Ok(endpoint)
}

pub(super) async fn serve(key: &Path, target: SocketAddr) -> io::Result<()> {
    let endpoint = endpoint(key, false).await?;
    let runner = endpoint.id();
    let signal = Signal::new()?;
    eprintln!("Soldr runner peer ID: {runner}");
    accept_peers(endpoint, target, move |client| {
        let signal = signal.clone();
        async move { signal.check(client, runner).await }
    })
    .await
}

async fn accept_peers<F, A>(endpoint: Endpoint, target: SocketAddr, authorize: F) -> io::Result<()>
where
    F: Fn(PeerId) -> A + Send + Sync + 'static,
    A: Future<Output = io::Result<Duration>> + Send,
{
    let authorize = Arc::new(authorize);
    while let Some(incoming) = endpoint.accept_incoming().await {
        let authorize = Arc::clone(&authorize);
        kernal_api::rt::tokio::spawn(async move {
            let Ok(Ok(connection)) =
                kernal_api::rt::tokio::time::timeout(CONNECT_DEADLINE, incoming.handshake()).await
            else {
                return;
            };
            let grant = match authorize(connection.remote_id()).await {
                Ok(grant) if !grant.is_zero() => grant,
                Ok(_) => {
                    connection.close(1, b"peer is not authorized");
                    return;
                }
                Err(error) => {
                    eprintln!("Soldr runner could not verify peer authorization: {error}");
                    connection.close(1, b"peer authorization unavailable");
                    return;
                }
            };
            match kernal_api::rt::tokio::time::timeout(grant, serve_peer(&connection, target)).await
            {
                Ok(Err(error)) => tracing::debug!(%error, "remote build peer disconnected"),
                Err(_) => connection.close(2, b"GitHub authorization expired"),
                Ok(Ok(())) => {}
            }
        });
    }
    Err(io::Error::other("remote build peer endpoint stopped"))
}

async fn serve_peer(connection: &Connection, target: SocketAddr) -> io::Result<()> {
    let mut ready = connection.open_uni().await?;
    ready.write_all(ACCEPTED).await?;
    ready.finish()?;
    while let Ok((send, recv)) = connection.accept_bi().await {
        kernal_api::rt::tokio::spawn(async move {
            let result = async { forward(TcpStream::connect(target).await?, send, recv).await };
            if let Err(error) = result.await {
                tracing::debug!(%error, "remote runner HTTP stream ended");
            }
        });
    }
    Ok(())
}

async fn dial(connect: impl Future<Output = io::Result<Connection>>) -> io::Result<Connection> {
    kernal_api::rt::tokio::time::timeout(CONNECT_DEADLINE, async {
        let connection = connect.await?;
        let mut ready = connection.accept_uni().await?;
        if ready.read_to_end(1).await? != ACCEPTED {
            return Err(io::Error::other(
                "remote runner sent an invalid peer acknowledgement",
            ));
        }
        Ok(connection)
    })
    .await
    .map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "remote runner peer connection timed out",
        )
    })?
}

pub(super) async fn connect(
    key: &Path,
    runner: PeerId,
    listen: SocketAddr,
    relay_only: bool,
) -> io::Result<i32> {
    let listener = loopback_listener(listen).await?;
    let endpoint = endpoint(key, relay_only).await?;
    let signal = Signal::new()?;
    kernal_api::rt::tokio::select! {
        result = async {
            signal.sign_in(endpoint.id(), runner).await?;
            maintain_gateway(&listener, &endpoint, runner, &signal).await
        } => result?,
        signal = kernal_api::rt::tokio::signal::ctrl_c() => signal?,
    }
    endpoint.close().await;
    Ok(0)
}

async fn maintain_gateway(
    listener: &TcpListener,
    endpoint: &Endpoint,
    runner: PeerId,
    signal: &Signal,
) -> io::Result<()> {
    let mut connection = dial(endpoint.connect(runner, ALPN)).await?;
    eprintln!("Soldr peer forwarding at http://{}", listener.local_addr()?);
    loop {
        gateway(listener, &connection).await?;
        eprintln!("Soldr runner peer disconnected. Reconnecting.");
        let reconnect = async {
            loop {
                match reconnect_peer(endpoint, runner, signal).await {
                    Ok(connection) => return Ok(connection),
                    Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                        return Err(error);
                    }
                    Err(error) => eprintln!("Soldr runner reconnect failed: {error}"),
                }
                kernal_api::rt::tokio::time::sleep(Duration::from_secs(2)).await;
            }
        };
        kernal_api::rt::tokio::pin!(reconnect);
        connection = loop {
            kernal_api::rt::tokio::select! {
                connection = &mut reconnect => break connection?,
                // Refuse requests while disconnected so an HTTP client never
                // waits in the local TCP backlog for a remote response.
                socket = listener.accept() => drop(socket?),
            }
        };
    }
}

async fn reconnect_peer(
    endpoint: &Endpoint,
    runner: PeerId,
    signal: &Signal,
) -> io::Result<Connection> {
    signal.sign_in(endpoint.id(), runner).await?;
    dial(endpoint.connect(runner, ALPN)).await
}

async fn gateway(listener: &TcpListener, connection: &Connection) -> io::Result<()> {
    let mut paths = connection.observe_path();
    loop {
        kernal_api::rt::tokio::select! {
            _ = connection.closed() => return Ok(()),
            path = paths.next_path() => {
                let kind = match path {
                    Some(p2p::Path::Direct) => "direct",
                    Some(p2p::Path::Relay) => "relay",
                    None => return Ok(()),
                };
                eprintln!("Soldr runner peer path: {kind}");
            }
            socket = listener.accept() => {
                let (socket, _) = socket?;
                let connection = connection.clone();
                kernal_api::rt::tokio::spawn(async move {
                    let result = async {
                        let (send, recv) = kernal_api::rt::tokio::time::timeout(CONNECT_DEADLINE, connection.open_bi())
                            .await
                            .map_err(io::Error::other)??;
                        forward(socket, send, recv).await
                    };
                    if let Err(error) = result.await {
                        tracing::debug!(%error, "remote client HTTP stream ended");
                    }
                });
            }
        }
    }
}

async fn forward(socket: TcpStream, mut send: SendStream, mut recv: RecvStream) -> io::Result<()> {
    socket.set_nodelay(true)?;
    let (mut reader, mut writer) = socket.into_split();
    kernal_api::rt::tokio::try_join!(
        async {
            kernal_api::rt::tokio::io::copy(&mut reader, &mut send).await?;
            send.finish()
        },
        async {
            kernal_api::rt::tokio::io::copy(&mut recv, &mut writer).await?;
            writer.shutdown().await
        }
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::rt::tokio::io::AsyncReadExt;

    async fn direct_endpoint() -> Endpoint {
        let endpoint = Endpoint::bind(SecretKey::generate(), None, RelayMode::Default)
            .await
            .unwrap();
        endpoint.set_alpns(&[ALPN]);
        endpoint
    }

    #[test]
    fn peer_identity_loads_existing_seed_and_peer_id() {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let path = dir.path().join("peer.key");
        let seed = [0; 32];
        std::fs::write(&path, seed).unwrap();
        let published_id = "3b6a27bcceb6a42d62a3a8d02a6f0d73653215771de243a63ac048a18b59da29";

        let key = identity(&path).unwrap();

        assert_eq!(key.to_bytes(), seed);
        assert_eq!(key.public(), published_id.parse::<PeerId>().unwrap());
        assert_eq!(key.public().to_string(), published_id);
        assert_eq!(std::fs::read(path).unwrap(), seed);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn authorized_peer_reuses_connection_for_independent_streams() {
        let client = direct_endpoint().await;
        let runner = direct_endpoint().await;
        let runner_id = runner.id();
        let runner_port = runner
            .bound_sockets()
            .into_iter()
            .find(SocketAddr::is_ipv4)
            .unwrap()
            .port();
        let runner_address = SocketAddr::from(([127, 0, 0, 1], runner_port));
        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = backend.local_addr().unwrap();
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local = proxy.local_addr().unwrap();
        let authorized = client.id();
        kernal_api::rt::tokio::spawn(accept_peers(runner, target, move |peer| async move {
            Ok(if peer == authorized {
                Duration::from_secs(60)
            } else {
                Duration::ZERO
            })
        }));

        let outsider = direct_endpoint().await;
        let rejected = dial(outsider.connect_direct(runner_id, runner_address, ALPN))
            .await
            .unwrap_err();
        assert!(
            rejected.to_string().contains("peer is not authorized"),
            "{rejected}"
        );

        let connection = dial(client.connect_direct(runner_id, runner_address, ALPN))
            .await
            .unwrap();
        let gateway_connection = connection.clone();
        kernal_api::rt::tokio::spawn(async move { gateway(&proxy, &gateway_connection).await });
        kernal_api::rt::tokio::spawn(async move {
            for _ in 0..2 {
                let (mut incoming, _) = backend.accept().await.unwrap();
                kernal_api::rt::tokio::spawn(async move {
                    let mut bytes = Vec::new();
                    incoming.read_to_end(&mut bytes).await.unwrap();
                    incoming.write_all(&bytes).await.unwrap();
                    incoming.shutdown().await.unwrap();
                });
            }
        });
        kernal_api::rt::tokio::time::timeout(CONNECT_DEADLINE, async {
            kernal_api::rt::tokio::join!(exchange(local, b"one"), exchange(local, b"two"));
        })
        .await
        .expect("independent TCP streams should finish in both directions");
        assert_eq!(connection.path(), Some(p2p::Path::Direct));
    }

    async fn exchange(address: SocketAddr, data: &[u8]) {
        let mut socket = TcpStream::connect(address).await.unwrap();
        socket.write_all(data).await.unwrap();
        socket.shutdown().await.unwrap();
        let mut reply = Vec::new();
        socket.read_to_end(&mut reply).await.unwrap();
        assert_eq!(reply, data);
    }
}
