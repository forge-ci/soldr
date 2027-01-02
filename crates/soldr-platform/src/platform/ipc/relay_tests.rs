use super::*;
use crate::platform::host::facts::{os, HostOs};
use crate::platform::ipc::{broker::bind_listener, connect::connect_local_socket};
use kernal_api::ipc::raw::local_socket::{tokio::prelude::*, tokio::Stream};
use running_process::broker::server::singleton_bind::wrap_socket_name;
use std::future::Future;
use std::time::Duration;
use tokio::io::AsyncWriteExt as _;

const ROUNDS: usize = 20;

/// The peers of one running relay.
struct Relayed {
    client: Stream,
    backend: Stream,
    relay: tokio::task::JoinHandle<io::Result<()>>,
}

async fn socket_pair(directory: &std::path::Path, name: &str) -> (Stream, Stream) {
    let endpoint = if os() == HostOs::Windows {
        format!("soldr-relay-test-{}-{name}", std::process::id())
    } else {
        directory.join(name).to_string_lossy().into_owned()
    };
    let listener = bind_listener(&endpoint, 8).expect("bind");
    let (near, far) = tokio::join!(
        connect_local_socket(wrap_socket_name(&endpoint).expect("name")),
        listener.accept()
    );
    (near.expect("connect"), far.expect("accept"))
}

async fn start(directory: &std::path::Path, name: &str) -> Relayed {
    let (client, client_side) = socket_pair(directory, &format!("{name}-c")).await;
    let (backend, backend_side) = socket_pair(directory, &format!("{name}-b")).await;
    Relayed {
        client,
        backend,
        relay: tokio::spawn(relay(client_side, &[], backend_side)),
    }
}

/// Run `check(closing, waiting, relay)` with each side closing first.
fn with_each_side_closing<F, R>(label: &str, check: F)
where
    F: Fn(Stream, Stream, tokio::task::JoinHandle<io::Result<()>>) -> R,
    R: Future<Output = ()>,
{
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let directory = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    runtime.block_on(async {
        for round in 0..ROUNDS {
            for client_first in [true, false] {
                let name = format!("{label}-{round}-{client_first}");
                let ends = start(directory.path(), &name).await;
                let (closing, waiting) = if client_first {
                    (ends.client, ends.backend)
                } else {
                    (ends.backend, ends.client)
                };
                check(closing, waiting, ends.relay).await;
            }
        }
    });
}

async fn within<T>(what: &str, future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), future)
        .await
        .unwrap_or_else(|_| panic!("{what}"))
}

/// The relay used to wait for the other side, which was never told of the
/// close, so both stayed open for good.
///
/// Reading starts only after the relay has dropped its sockets. A named pipe
/// may then discard bytes that nobody has read yet.
#[test]
fn relay_closes_both_sides_when_either_one_closes() {
    with_each_side_closing("close", |mut closing, mut waiting, relay| async move {
        closing.write_all(b"last words").await.expect("write");
        closing.flush().await.expect("flush");
        drop(closing);
        within("the relay must end", relay)
            .await
            .expect("join")
            .expect("relay");

        let mut received = Vec::new();
        within(
            "the other side must see the close",
            waiting.read_to_end(&mut received),
        )
        .await
        .expect("read");
        assert_eq!(received, b"last words");
    });
}

/// A last message larger than the socket buffers arrives whole.
#[test]
fn relay_delivers_a_large_last_message_before_closing() {
    let message: Vec<u8> = (0..256 * 1024_u32).map(|n| (n % 251) as u8).collect();
    let message = &message;
    with_each_side_closing("large", |mut closing, mut waiting, relay| async move {
        let send = async {
            closing.write_all(message).await.expect("write");
            closing.flush().await.expect("flush");
            drop(closing);
        };
        let mut received = Vec::new();
        let ((), read) = within("the last message must arrive", async {
            tokio::join!(send, waiting.read_to_end(&mut received))
        })
        .await;
        read.expect("read");
        assert!(
            received == *message,
            "{} of {} bytes arrived",
            received.len(),
            message.len()
        );
        within("the relay must end", relay)
            .await
            .expect("join")
            .expect("relay");
    });
}

#[test]
fn a_long_step_ends_when_the_client_hangs_up_and_not_before() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let directory = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    runtime.block_on(async {
        let (client, mut served) = socket_pair(directory.path(), "step").await;
        let mut early = Vec::new();
        let done = until_hang_up(&mut served, &mut early, async { 7 }).await;
        assert_eq!(done, Some(7));
        let step = until_hang_up(&mut served, &mut early, std::future::pending::<()>());
        tokio::pin!(step);
        let connected = tokio::time::timeout(Duration::from_millis(200), &mut step).await;
        assert!(connected.is_err(), "ended while the client was connected");
        drop(client);
        let ended = tokio::time::timeout(Duration::from_secs(10), &mut step).await;
        assert_eq!(ended.expect("noticed the close"), None);
    });
}

/// Bytes sent during the step are kept in order and reach the backend before
/// whatever the client sends later.
#[test]
fn bytes_sent_during_a_long_step_reach_the_backend_first() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let directory = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    runtime.block_on(async {
        let (mut client, mut served) = socket_pair(directory.path(), "early-c").await;
        let (mut backend, backend_side) = socket_pair(directory.path(), "early-b").await;
        client.write_all(b"first ").await.expect("write");
        client.flush().await.expect("flush");

        let mut early = b"read before, ".to_vec();
        let step = tokio::time::sleep(Duration::from_millis(200));
        let done = until_hang_up(&mut served, &mut early, step).await;
        assert!(done.is_some(), "took early bytes for a hang-up");

        let client_side = async {
            client.write_all(b"second").await.expect("write");
            client.flush().await.expect("flush");
            drop(client);
        };
        let mut received = Vec::new();
        let ((), relayed, read) = within("the relay must end", async {
            tokio::join!(
                client_side,
                relay(served, &early, backend_side),
                backend.read_to_end(&mut received)
            )
        })
        .await;
        relayed.expect("relay");
        read.expect("read");
        assert_eq!(received, b"read before, first second");
    });
}

/// A client cannot make the process buffer without limit, and reaching the
/// limit is not a hang-up. The unread rest stays in the socket.
#[test]
fn early_bytes_are_bounded_and_none_are_lost() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let message: Vec<u8> = (0..MAX_EARLY_BYTES + 10).map(|n| (n % 251) as u8).collect();
        let (mut client, mut served) = tokio::io::duplex(message.len());
        client.write_all(&message).await.expect("write");
        drop(client);

        let mut early = Vec::new();
        let step = tokio::time::sleep(Duration::from_millis(200));
        let done = until_hang_up(&mut served, &mut early, step).await;
        assert!(done.is_some(), "took the limit for a hang-up");
        assert_eq!(early.len() as u64, MAX_EARLY_BYTES);
        served.read_to_end(&mut early).await.expect("read the rest");
        assert!(early == message, "bytes were lost or reordered");
    });
}
