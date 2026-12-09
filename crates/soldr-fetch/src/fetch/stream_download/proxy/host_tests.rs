use std::sync::atomic::{AtomicUsize, Ordering};

use kernal_api::http::{Client, Limits};
use kernal_api::rt::tokio::io::{AsyncReadExt, AsyncWriteExt};
use kernal_api::rt::tokio::net::TcpSocket;
use rcgen::{BasicConstraints, IsCa};
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::RootCertStore;
use tokio_rustls::TlsConnector;

use super::*;
use crate::fetch::proxy::{routes::Routes, store, Proxy};

const HOST: &str = "static.rust-lang.org";
const BODY: &[u8] = b"fixture rustup installer";
const FRESH_BODY: &[u8] = b"new fixture installer";

fn ca() -> (rcgen::Certificate, KeyPair) {
    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let key = KeyPair::generate().unwrap();
    (params.self_signed(&key).unwrap(), key)
}

async fn fixture_origin() -> (String, rcgen::Certificate, Arc<AtomicUsize>) {
    let (ca, key) = ca();
    let issuer = Issuer::from_ca_cert_der(ca.der(), key).unwrap();
    let key = KeyPair::generate().unwrap();
    let leaf = CertificateParams::new(vec!["localhost".into()])
        .unwrap()
        .signed_by(&key, &issuer)
        .unwrap();
    let config = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf.der().clone()],
            PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let count = Arc::new(AtomicUsize::new(0));
    let requests = Arc::clone(&count);
    kernal_api::rt::tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let tls = acceptor.clone();
            let requests = Arc::clone(&requests);
            kernal_api::rt::tokio::spawn(async move {
                let mut tls = tls.accept(socket).await.unwrap();
                let head = read_head(&mut tls).await.unwrap();
                assert!(head
                    .target
                    .starts_with("/static.rust-lang.org/rustup/dist/"));
                requests.fetch_add(1, Ordering::Relaxed);
                if head.method == "PATCH" {
                    let length = head.header("content-length").unwrap().parse().unwrap();
                    let mut body = head.body;
                    let received = body.len();
                    body.resize(length, 0);
                    tls.read_exact(&mut body[received..]).await.unwrap();
                    assert_eq!(body, b"fixture patch");
                    tls.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\npatched",
                    )
                    .await
                    .unwrap();
                    tls.shutdown().await.unwrap();
                    return;
                }
                let payload = if head.target.contains("fresh-installer") {
                    FRESH_BODY
                } else {
                    BODY
                };
                let body = if head.target.ends_with(".sha256") {
                    store::sha256_hex(payload).into_bytes()
                } else {
                    payload.to_vec()
                };
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                tls.write_all(reply.as_bytes()).await.unwrap();
                tls.write_all(&body).await.unwrap();
                tls.shutdown().await.unwrap();
            });
        }
    });
    (format!("https://localhost:{port}"), ca, count)
}

async fn request(
    addr: SocketAddr,
    connector: &TlsConnector,
    source: [u8; 4],
    sni: &'static str,
    request: &str,
) -> io::Result<Vec<u8>> {
    let socket = TcpSocket::new_v4()?;
    socket.bind(SocketAddr::from((source, 0)))?;
    let mut socket = connector
        .connect(
            ServerName::try_from(sni).unwrap(),
            socket.connect(addr).await?,
        )
        .await?;
    socket.write_all(request.as_bytes()).await?;
    let mut reply = Vec::new();
    socket.read_to_end(&mut reply).await?;
    Ok(reply)
}

#[expect(
    clippy::disallowed_types,
    reason = "the TLS fixture binds its client socket to an explicit source IP and tests SNI independently of Host"
)]
async fn fixture_proxy(
    root: &std::path::Path,
    origin: &str,
    origin_ca: &rcgen::Certificate,
) -> (Proxy, TlsConnector) {
    let (node_ca, key) = ca();
    let ca_cert = root.join("cert.pem");
    let ca_key = root.join("key.pem");
    let job_map = root.join("jobs.json");
    std::fs::write(&ca_cert, node_ca.pem()).unwrap();
    std::fs::write(&ca_key, key.serialize_pem()).unwrap();
    std::fs::write(&job_map, r#"{"127.0.0.1":"job-a","127.0.0.2":"job-b"}"#).unwrap();
    let policy = root.join("policy.yaml");
    std::fs::write(
        &policy,
        concat!(
            "url_cache:\n  hosts:\n    static.rust-lang.org: rustup\n",
            "  routes:\n    rustup:\n      prefix: static.rust-lang.org/rustup/dist/\n",
            "      mode: immutable\n      verifier: sha256-sidecar\n",
        ),
    )
    .unwrap();
    let store = root.join("store");
    let routes = Routes::load(Some(&policy), &store).unwrap();
    let mut proxy = Proxy::bind_host(
        "127.0.0.1:0".parse().unwrap(),
        store.clone(),
        Some(origin.to_owned()),
        routes,
        HostOptions {
            ca_cert,
            ca_key,
            job_map: Some(job_map),
            apt_listen: None,
            upstream_resolver: None,
        },
    )
    .await
    .unwrap();
    let limits = Limits::default();
    Arc::get_mut(&mut proxy.inner).unwrap().download_client =
        Client::with_test_root(limits, origin_ca.pem().as_bytes()).unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(node_ca.der().clone()).unwrap();
    let config = tokio_rustls::rustls::ClientConfig::builder_with_provider(Arc::new(
        ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    let client = TlsConnector::from(Arc::new(config));
    (proxy, client)
}

async fn direct_origin(origin: &str, ca: &rcgen::Certificate) -> Vec<u8> {
    let client = Client::with_test_root(Limits::default(), ca.pem().as_bytes()).unwrap();
    let url = format!("{origin}/{HOST}/rustup/dist/linux/rustup-init");
    let mut response = super::super::get_request(&client, &url)
        .execute(&url, &[])
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    super::super::read_body(&mut response, BODY.len())
        .await
        .unwrap()
}

#[test]
fn sni_host_mode_miss_hit_job_counters_and_fail_open() {
    // The fixture binds two distinct addresses in the Linux loopback range.
    use crate::platform::host::facts::{os, HostOs};
    if os() != HostOs::Linux {
        return;
    }
    kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let (origin, origin_ca, origin_requests) = fixture_origin().await;
            let fixture = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let store = fixture.path().join("store");
            let (proxy, client) = fixture_proxy(fixture.path(), &origin, &origin_ca).await;
            let addr = proxy.local_addr().unwrap();
            let stats = proxy.stats();
            let task = kernal_api::rt::tokio::spawn(proxy.serve());

            let input =
                format!("GET /rustup/dist/linux/rustup-init HTTP/1.1\r\nHost: {HOST}\r\n\r\n");
            for (source, result) in [([127, 0, 0, 1], "MISS"), ([127, 0, 0, 2], "HIT")] {
                let reply = request(addr, &client, source, HOST, &input).await.unwrap();
                let reply = std::str::from_utf8(&reply).unwrap();
                assert!(reply.starts_with("HTTP/1.1 200 OK\r\n"), "{reply}");
                assert!(
                    reply.contains(&format!("X-Soldr-Cache: {result}\r\n")),
                    "{reply}"
                );
                assert!(
                    reply.ends_with(std::str::from_utf8(BODY).unwrap()),
                    "{reply}"
                );
            }
            let route = "static.rust-lang.org/rustup/dist/";
            let first = stats.job_route_bytes("job-a", route);
            let second = stats.job_route_bytes("job-b", route);
            assert_eq!(
                (first.misses, first.hits, first.served),
                (1, 0, BODY.len() as u64)
            );
            assert!(first.upstream >= BODY.len() as u64);
            assert_eq!(
                (second.misses, second.hits, second.served, second.upstream),
                (0, 1, BODY.len() as u64, 0)
            );
            assert_eq!(store::stats(&store).blobs, 1);
            assert_eq!(origin_requests.load(Ordering::Relaxed), 2);

            let patch = format!(
                "PATCH /rustup/dist/linux/rustup-init HTTP/1.1\r\nHost: {HOST}\r\nContent-Length: 13\r\n\r\nfixture patch"
            );
            let reply = request(addr, &client, [127, 0, 0, 1], HOST, &patch)
                .await
                .unwrap();
            assert!(reply.starts_with(b"HTTP/1.1 200 "), "{reply:?}");
            assert!(reply.ends_with(b"patched"));
            assert_eq!(store::stats(&store).blobs, 1);
            assert_eq!(origin_requests.load(Ordering::Relaxed), 3);

            assert!(
                request(addr, &client, [127, 0, 0, 1], "unknown.example", &input)
                    .await
                    .is_err()
            );
            let mismatch = input.replace(HOST, "unknown.example");
            let reply = request(addr, &client, [127, 0, 0, 1], HOST, &mismatch)
                .await
                .unwrap();
            assert!(reply.starts_with(b"HTTP/1.1 400 "));

            let credentialed =
                input.replace("\r\n\r\n", "\r\nAuthorization: Bearer fixture\r\n\r\n");
            let response = request(addr, &client, [127, 0, 0, 1], HOST, &credentialed)
                .await
                .unwrap();
            assert!(response.ends_with(BODY));
            assert!(!String::from_utf8_lossy(&response).contains("X-Soldr-Cache: HIT"));
            assert_eq!(store::stats(&store).blobs, 1);

            // Turn the temporary directory into a non-directory so this runs
            // under privileged users too. The verified response still reaches
            // the client from the origin.
            std::fs::rename(store.join("tmp"), store.join("tmp.old")).unwrap();
            std::fs::write(store.join("tmp"), []).unwrap();
            let fresh = input.replace("rustup-init", "fresh-installer");
            let response = request(addr, &client, [127, 0, 0, 1], HOST, &fresh)
                .await
                .unwrap();
            assert!(response.ends_with(FRESH_BODY));
            assert!(String::from_utf8_lossy(&response).contains("X-Soldr-Cache: MISS"));
            assert_eq!(store::stats(&store).blobs, 1);

            task.abort();
            task.await.unwrap_err();
            let fallen_through = match request(addr, &client, [127, 0, 0, 1], HOST, &input).await {
                Ok(response) => response,
                Err(_) => direct_origin(&origin, &origin_ca).await,
            };
            assert_eq!(fallen_through, BODY);
            assert!(origin_requests.load(Ordering::Relaxed) >= 3);
        });
}
