use super::peer::is_tailnet_ip;
use super::{read_head, MAX_HEAD_BYTES};

#[test]
fn read_head_rejects_malformed_truncated_and_oversized_inputs() {
    let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut empty: &[u8] = b"";
        let err = read_head(&mut empty).await.err().expect("empty stream fails");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

        let mut truncated: &[u8] = b"GET /foo HTTP/1.1\r\nHost: example.com\r\n";
        let err = read_head(&mut truncated)
            .await
            .err()
            .expect("truncated head without CRLFCRLF fails");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

        let mut partial_crlf: &[u8] = b"GET /foo HTTP/1.1\r\n\r";
        let err = read_head(&mut partial_crlf)
            .await
            .err()
            .expect("partial delimiter fails");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

        let oversized_bytes = vec![b'A'; MAX_HEAD_BYTES + 1];
        let mut oversized: &[u8] = &oversized_bytes;
        let err = read_head(&mut oversized)
            .await
            .err()
            .expect("oversized head fails");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

        let mut valid: &[u8] =
            b"GET /github.com/org/repo HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nAccept: */*\r\n\r\ntrailing";
        let head = read_head(&mut valid).await.expect("valid head parses");
        assert_eq!(head.method, "GET");
        assert_eq!(head.target, "/github.com/org/repo");
        assert_eq!(head.header("host"), Some("127.0.0.1:8080"));
        assert_eq!(head.header("accept"), Some("*/*"));
        assert_eq!(head.body, b"trailing");
    });
}

#[test]
fn peer_listener_requires_a_tailnet_address() {
    for address in ["100.64.0.1", "100.127.255.255", "fd7a:115c:a1e0::1"] {
        assert!(is_tailnet_ip(address.parse().unwrap()), "{address}");
    }
    for address in ["0.0.0.0", "127.0.0.1", "100.128.0.1", "::", "fd00::1"] {
        assert!(!is_tailnet_ip(address.parse().unwrap()), "{address}");
    }
}

mod fixture {
    use std::io;
    use std::net::SocketAddr;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::Ordering;

    use crate::platform::host::facts::{os, HostOs};
    use crate::platform::ipc::listener::claim_control_endpoint_at;
    use kernal_api::rt::tokio::io::{AsyncReadExt, AsyncWriteExt};
    use kernal_api::rt::tokio::net::{TcpListener, TcpStream};
    use kernal_api::rt::tokio::task::JoinHandle;
    use serde_json::{json, Value};

    use super::super::{
        archive_indexes, blob_path, read_head, routes::Routes, store, PeerOptions, Proxy,
        ProxyStats,
    };

    const HOST: &str = "files.pythonhosted.org";
    const PATH: &str = "/packages/fixture.tar.gz";
    const SOURCE: &str = "127.0.0.2";
    const RECEIVER: &str = "127.0.0.1";

    struct Server<T> {
        addr: T,
        task: JoinHandle<()>,
    }

    impl<T> Drop for Server<T> {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn api(dir: &Path, name: &str, ip: &str, direct: bool, permitted: bool) -> Server<PathBuf> {
        let addr = dir.join(name);
        let (listener, _) = claim_control_endpoint_at(&addr).unwrap();
        let status = json!({
            "TailscaleIPs": [ip],
            "Peer": {"test-node": {
                "TailscaleIPs": [SOURCE],
                "Tags": ["tag:soldr-cache"],
                "CurAddr": if direct { "192.0.2.1:41641" } else { "" }
            }}
        });
        let whois =
            json!({"Node": {"Tags": if permitted { vec!["tag:soldr-cache"] } else { vec![] }}});
        let task = kernal_api::rt::tokio::spawn(async move {
            while let Ok(accepted) = listener.accept().await {
                let mut connection = accepted.stream;
                let Ok(head) = read_head(&mut connection).await else {
                    continue;
                };
                let body = if head.target == "/localapi/v0/status" {
                    &status
                } else {
                    &whois
                };
                let _ = respond(&mut connection, body).await;
            }
        });
        Server { addr, task }
    }

    async fn respond<S: AsyncWriteExt + Unpin>(socket: &mut S, body: &Value) -> io::Result<()> {
        let body = body.to_string();
        socket
            .write_all(
                format!(
                    "HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
    }

    async fn origin(body: Vec<u8>) -> Server<SocketAddr> {
        let listener = TcpListener::bind((RECEIVER, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = kernal_api::rt::tokio::spawn(async move {
            while let Ok((mut connection, _)) = listener.accept().await {
                if read_head(&mut connection).await.is_ok() {
                    let response =
                        format!("HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
                    let _ = connection.write_all(response.as_bytes()).await;
                    let _ = connection.write_all(&body).await;
                }
            }
        });
        Server { addr, task }
    }

    async fn proxy(
        store: &Path,
        ip: &str,
        dial_port: Option<u16>,
        localapi: &Path,
        origin: String,
    ) -> Proxy {
        let routes = Routes::parse(
            "[[route]]\nprefix = \"files.pythonhosted.org/\"\nmode = \"immutable\"\nverifier = \"index-digest\"\n",
        ).unwrap();
        let mut proxy = Proxy::bind_with_routes(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            store.into(),
            Some(origin),
            routes,
        )
        .await
        .unwrap()
        .with_peer_listener(PeerOptions {
            listen: format!("{ip}:0").parse().unwrap(),
            localapi: localapi.into(),
            socks5: None,
            allow_canary: false,
            hedge_ms: 300,
        })
        .await
        .unwrap();
        // The fixtures share a host. The kernel can allocate each listener
        // independently while the peer client dials the same remote port.
        if let Some(port) = dial_port {
            std::sync::Arc::get_mut(&mut proxy.inner)
                .unwrap()
                .peer
                .as_mut()
                .unwrap()
                .set_fixture_dial_port(port);
        }
        proxy
    }

    fn run(proxy: Proxy) -> Server<SocketAddr> {
        let addr = proxy.local_addr().unwrap();
        let task = kernal_api::rt::tokio::spawn(async move { proxy.serve().await.unwrap() });
        Server { addr, task }
    }

    async fn get(addr: SocketAddr, target: &str) -> (String, Vec<u8>) {
        let mut connection = TcpStream::connect(addr).await.unwrap();
        connection
            .write_all(format!("GET {target} HTTP/1.0\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let head = read_head(&mut connection).await.unwrap();
        let mut body = head.body;
        connection.read_to_end(&mut body).await.unwrap();
        (head.target, body)
    }

    fn hits(stats: &ProxyStats) -> u64 {
        stats.peer_hits.load(Ordering::Relaxed)
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn peer_fixture_can_dial_a_port_occupied_on_its_own_address() {
        if os() == HostOs::Windows {
            return;
        }
        let scratch = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let localapi = api(scratch.path(), "b.sock", RECEIVER, true, true);
        let occupied = TcpListener::bind((RECEIVER, 0)).await.unwrap();
        let dial_port = occupied.local_addr().unwrap().port();
        let receiver = proxy(
            scratch.path(),
            RECEIVER,
            Some(dial_port),
            &localapi.addr,
            "http://127.0.0.1:0".into(),
        )
        .await;
        let bound = receiver
            .peer_listener
            .as_ref()
            .unwrap()
            .local_addr()
            .unwrap();
        assert_ne!(bound.port(), dial_port);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn peer_first_byte_stall_hedges_to_origin() {
        use kernal_api::rt::tokio::time::timeout;
        use std::time::Duration;

        if os() == HostOs::Windows {
            return;
        }

        let scratch = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let receiver_root = scratch.path().join("receiver");
        let localapi = api(scratch.path(), "b.sock", RECEIVER, true, true);
        let body = b"origin archive";
        let digest = store::sha256_hex(body);
        let upstream = origin(body.to_vec()).await;
        let peer = TcpListener::bind((SOURCE, 0)).await.unwrap();
        let peer_addr = peer.local_addr().unwrap();
        let task = kernal_api::rt::tokio::spawn(async move {
            let (mut probe, _) = peer.accept().await.unwrap();
            assert_eq!(read_head(&mut probe).await.unwrap().method, "HEAD");
            let response = format!("HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
            probe.write_all(response.as_bytes()).await.unwrap();
            drop(probe);
            let (mut download, _) = peer.accept().await.unwrap();
            assert_eq!(read_head(&mut download).await.unwrap().method, "GET");
            download.write_all(response.as_bytes()).await.unwrap();
            kernal_api::rt::tokio::time::sleep(Duration::from_secs(5)).await;
            download.write_all(body).await.ok();
        });
        let _peer = Server {
            addr: peer_addr,
            task,
        };
        let receiver = proxy(
            &receiver_root,
            RECEIVER,
            Some(peer_addr.port()),
            &localapi.addr,
            format!("http://{}", upstream.addr),
        )
        .await;
        let key = archive_indexes::expect_key(HOST, PATH);
        store::expect_record(&receiver_root, &key, &format!("sha256 {digest}")).unwrap();
        let stats = receiver.stats();
        let receiver = run(receiver);
        let target = format!("/{HOST}{PATH}");
        let result = timeout(Duration::from_secs(4), get(receiver.addr, &target))
            .await
            .unwrap();
        assert_eq!(result, ("200".into(), body.to_vec()));
        assert_eq!(stats.peer_hedge_wins.load(Ordering::Relaxed), 1);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn peer_archive_digest_only_corruption_and_derp() {
        if os() == HostOs::Windows {
            return;
        }
        for (direct, corrupt, permitted, trusted, length, expected_hits) in [
            (true, false, true, true, 16, 1),
            (true, true, true, true, 16, 0),
            (false, false, true, true, (1 << 20) + 1, 0),
            (true, false, false, true, 16, 0),
            (true, false, true, false, 16, 0),
        ] {
            let scratch = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let source_root = scratch.path().join("source");
            let receiver_root = scratch.path().join("receiver");
            let source_api = api(scratch.path(), "a.sock", SOURCE, direct, permitted);
            let receiver_api = api(scratch.path(), "b.sock", RECEIVER, direct, true);
            let body = vec![7; length];
            let digest = store::sha256_hex(&body);
            let origin = origin(body.clone()).await;
            let upstream = format!("http://{}", origin.addr);
            let source = proxy(
                &source_root,
                SOURCE,
                None,
                &source_api.addr,
                upstream.clone(),
            )
            .await;
            let addr = source.peer_listener.as_ref().unwrap().local_addr().unwrap();
            let path = blob_path(&source_root, &digest);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(
                path,
                if corrupt {
                    vec![8; length]
                } else {
                    body.clone()
                },
            )
            .unwrap();
            let _source = run(source);
            let upstream = if expected_hits == 1 {
                "http://127.0.0.1:0".into()
            } else {
                upstream
            };
            let receiver = proxy(
                &receiver_root,
                RECEIVER,
                Some(addr.port()),
                &receiver_api.addr,
                upstream,
            )
            .await;
            let stats = receiver.stats();
            if trusted {
                let key = archive_indexes::expect_key(HOST, PATH);
                store::expect_record(&receiver_root, &key, &format!("sha256 {digest}")).unwrap();
            }
            let receiver = run(receiver);
            if !permitted {
                assert_eq!(get(addr, "/peer/version").await.0, "403");
            }
            assert_eq!(
                get(receiver.addr, &format!("/{HOST}{PATH}")).await,
                ("200".into(), body.clone())
            );
            assert_eq!(hits(&stats), expected_hits);
            assert_eq!(
                stats.peer_mismatches.load(Ordering::Relaxed),
                u64::from(corrupt)
            );
            if trusted {
                assert_eq!(
                    std::fs::read(blob_path(&receiver_root, &digest)).unwrap(),
                    body
                );
            }
            if corrupt {
                std::fs::remove_file(blob_path(&receiver_root, &digest)).unwrap();
                assert_eq!(get(receiver.addr, &format!("/{HOST}{PATH}")).await.0, "200");
                assert_eq!(stats.peer_mismatches.load(Ordering::Relaxed), 1);
            }
        }
    }
}
