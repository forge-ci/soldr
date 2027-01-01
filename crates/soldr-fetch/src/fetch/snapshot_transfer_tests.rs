//! Fault injection for the snapshot client, against a real local server.

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{channel, Receiver};
use std::thread::JoinHandle;

use super::*;
use crate::platform::sync::Mutex;

#[derive(Clone, Copy)]
enum Action {
    /// Read the request, then abort the connection (RST) without an answer.
    Reset,
    /// Announce a longer body than the one that is sent.
    Truncate,
    Answer(u16, &'static str),
    /// Answer a TLS hello with plain text.
    PlainText,
}

/// Plays one action per connection, then stops listening.
struct FaultServer {
    url: String,
    heads: Receiver<String>,
    thread: JoinHandle<()>,
}

impl FaultServer {
    fn start(actions: Vec<Action>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (sender, heads) = channel();
        let thread = std::thread::spawn(move || {
            for action in actions {
                let (mut stream, _) = listener.accept().unwrap();
                let head = play(&mut stream, action);
                sender.send(head).unwrap();
            }
        });
        Self { url, heads, thread }
    }

    /// The request heads, in order. Fails if an action was never played.
    fn finish(self) -> Vec<String> {
        self.thread.join().unwrap();
        self.heads.iter().collect()
    }
}

fn play(stream: &mut TcpStream, action: Action) -> String {
    let head = match action {
        // Unread request bytes make the close below send RST instead of FIN.
        Action::Reset => {
            let mut first = [0];
            stream.read_exact(&mut first).unwrap();
            String::from_utf8_lossy(&first).into_owned()
        }
        Action::Truncate | Action::Answer(..) => read_request(stream),
        Action::PlainText => String::new(),
    };
    match action {
        Action::Reset => {}
        Action::PlainText => {
            stream.write_all(b"not a TLS record").unwrap();
            // Take the hello, so that the close below is not a reset.
            let _ = stream.read(&mut [0; 4096]).unwrap();
        }
        Action::Truncate => {
            write!(stream, "HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\nhalf").unwrap();
        }
        Action::Answer(status, body) => {
            let length = body.len();
            write!(
                stream,
                "HTTP/1.1 {status} Answer\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n{body}"
            )
            .unwrap();
        }
    }
    head
}

fn read_request(stream: &mut TcpStream) -> String {
    let mut received = Vec::new();
    let mut chunk = [0; 1024];
    loop {
        let count = stream.read(&mut chunk).unwrap();
        received.extend_from_slice(&chunk[..count]);
        let text = String::from_utf8_lossy(&received).into_owned();
        let complete = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
            let length = head
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length: ")?
                        .parse()
                        .ok()
                })
                .unwrap_or(0);
            body.len() >= length
        });
        if complete || count == 0 {
            return text;
        }
    }
}

struct Run {
    lines: Arc<Mutex<Vec<String>>>,
    http: SnapshotHttp,
}

impl Run {
    fn new() -> Self {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&lines);
        let retry = RetryPolicy {
            max_attempts: 3,
            base_delay: Duration::from_millis(1),
        };
        let http = SnapshotHttp::new(Some("Bearer secret-token".into()), retry).unwrap();
        let http = SnapshotHttp {
            log: Arc::new(move |line| sink.lock().push(line.to_owned())),
            ..http
        };
        Self { lines, http }
    }

    fn lines(&self) -> Vec<String> {
        self.lines.lock().clone()
    }
}

fn block_on<F: Future>(future: F) -> F::Output {
    kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

#[test]
fn one_reset_is_logged_and_the_next_attempt_succeeds() {
    let server = FaultServer::start(vec![Action::Reset, Action::Answer(200, "archive")]);
    let run = Run::new();
    let url = format!("{}/archives/a.tar.zst?sig=query-secret", server.url);

    let body = block_on(run.http.get_optional(&url)).unwrap();

    assert_eq!(body.as_deref(), Some(b"archive".as_slice()));
    let host = server.url.clone();
    assert_eq!(server.finish().len(), 2);
    let lines = run.lines();
    let [line] = lines.as_slice() else {
        panic!("expected one log line: {lines:?}");
    };
    let expected = format!("network: GET {host}/archives/a.tar.zst failed: kind=reset attempt=1/3");
    assert!(line.starts_with(&expected), "{line}");
    assert!(line.ends_with("retrying in 1ms"), "{line}");
}

#[test]
fn a_reset_post_is_sent_again_with_the_same_request() {
    let server = FaultServer::start(vec![Action::Answer(503, ""), Action::Answer(201, "")]);
    let run = Run::new();
    let url = format!("{}/latest/repo.json", server.url);

    block_on(
        run.http
            .post_repeatable(&url, &[("content-type", "application/json")], b"pointer"),
    )
    .unwrap();

    let requests = server.finish();
    assert_eq!(requests[0], requests[1]);
    assert!(requests[0].contains("authorization: Bearer secret-token"));
    assert!(requests[0].ends_with("pointer"));
    assert!(run.lines()[0].contains("kind=server-error (HTTP 503) attempt=1/3"));
}

#[test]
fn a_truncated_body_is_fetched_again() {
    let server = FaultServer::start(vec![Action::Truncate, Action::Answer(200, "whole")]);
    let run = Run::new();

    let body = block_on(run.http.get_optional(&server.url)).unwrap();

    assert_eq!(body.as_deref(), Some(b"whole".as_slice()));
    assert!(run.lines()[0].contains("kind=truncated-body attempt=1/3"));
    server.finish();
}

#[test]
fn giving_up_says_how_often_and_why_without_secrets() {
    let server = FaultServer::start(vec![Action::Reset, Action::Answer(503, ""), Action::Reset]);
    let run = Run::new();
    let url = server.url.replace("http://", "http://user:password@") + "/a?sig=query-secret";
    // The client refuses user information in a URL, before it connects.
    let refused = block_on(run.http.get_optional(&url)).unwrap_err();
    assert_eq!(
        refused.as_network().map(crate::core::NetworkError::kind),
        Some(NetworkFailureKind::Other)
    );

    let url = format!("{}/a?sig=query-secret", server.url);
    let error = block_on(run.http.get_optional(&url)).unwrap_err();

    let text = error.to_string();
    assert!(
        text.ends_with(
            "(gave up after 3 attempts: kind=reset, kind=server-error (HTTP 503), kind=reset)"
        ),
        "{text}"
    );
    let logged = run.lines().join("\n") + &text + &refused.to_string();
    for secret in ["secret", "password", "user"] {
        assert!(!logged.contains(secret), "{secret}: {logged}");
    }
    server.finish();
}

#[test]
fn a_refused_token_is_final() {
    let server = FaultServer::start(vec![Action::Answer(401, "no")]);
    let run = Run::new();

    let error = block_on(run.http.get_optional(&server.url)).unwrap_err();

    assert!(error.to_string().ends_with("returned HTTP 401"), "{error}");
    assert!(run.lines()[0].contains("kind=client-error (HTTP 401) attempt=1/3"));
    assert!(run.lines()[0].ends_with("giving up"));
    assert_eq!(server.finish().len(), 1);
}

#[test]
fn a_missing_object_is_an_answer_and_is_not_logged() {
    let server = FaultServer::start(vec![Action::Answer(404, "")]);
    let run = Run::new();
    assert_eq!(block_on(run.http.get_optional(&server.url)).unwrap(), None);
    assert!(run.lines().is_empty());
    server.finish();
}

#[test]
fn transport_errors_get_their_kind_from_their_type() {
    let closed = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let plain = FaultServer::start(vec![Action::PlainText; 3]);
    for (url, kind) in [
        (format!("http://{closed}/"), NetworkFailureKind::Refused),
        ("http://soldr-6008.invalid/".into(), NetworkFailureKind::Dns),
        (
            plain.url.replace("http:", "https:"),
            NetworkFailureKind::Tls,
        ),
    ] {
        let error = block_on(Run::new().http.get_optional(&url)).unwrap_err();
        let found = error.as_network().map(crate::core::NetworkError::kind);
        assert_eq!(found, Some(kind), "{url}: {error}");
    }
}

#[test]
fn a_rejected_certificate_is_final() {
    use tokio_rustls::rustls::{crypto::ring, pki_types::PrivatePkcs8KeyDer, ServerConfig};
    let key = rcgen::KeyPair::generate().unwrap();
    let certificate = rcgen::CertificateParams::new(vec!["localhost".into()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    let config = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![certificate.der().clone()],
            PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let run = Run::new();

    let error = block_on(async {
        use kernal_api::rt::tokio;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            assert!(acceptor.accept(socket).await.is_err());
        });
        let url = format!("https://localhost:{port}/");
        let error = run.http.get_optional(&url).await.unwrap_err();
        server.await.unwrap();
        error
    });

    let failure = error.as_network().expect("a network failure");
    assert_eq!(failure.kind(), NetworkFailureKind::Tls);
    assert!(!failure.is_retryable());
    assert_eq!(run.lines().len(), 1, "{:?}", run.lines());
}
