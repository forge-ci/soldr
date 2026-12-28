//! Live JSON Lines control responses.

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use kernal_api::http_server::Response;
use kernal_api::rt::futures_util::{stream, Stream};
use kernal_api::rt::tokio::sync::{mpsc, oneshot};
use serde::Serialize;
use soldr_fetch::RemoteBuildHttpResponse;

use super::{wire, Client};
use crate::platform::wait::block_on_handle_for;

const MAX_LINE: usize = 16 * 1024 * 1024;
const HEARTBEAT: Duration = Duration::from_secs(15);
const HEADER_TIMEOUT: Duration = Duration::from_secs(30);
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

struct Terminal(mpsc::Sender<TerminalLine>);

struct TerminalLine {
    stderr: bool,
    text: String,
    done: oneshot::Sender<io::Result<()>>,
}

#[derive(Debug)]
struct TerminalBlocked;

impl std::fmt::Display for TerminalBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("local output is blocked")
    }
}

impl std::error::Error for TerminalBlocked {}

pub(super) fn terminal_blocked(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<TerminalBlocked>())
}

impl Terminal {
    fn start() -> Self {
        let (tx, mut rx) = mpsc::channel::<TerminalLine>(1);
        let runtime = kernal_api::rt::tokio::runtime::Handle::current();
        // Keep terminal writes out of Tokio's blocking pool. An external
        // pipe can stay full after a timeout and must not hold runtime exit.
        std::thread::spawn(move || {
            while let Ok(Some(line)) =
                block_on_handle_for(&runtime, rx.recv(), crate::platform::wait::WHOLE_COMMAND)
            {
                let result = if line.stderr {
                    print_line(io::stderr().lock(), &line.text)
                } else {
                    print_line(io::stdout().lock(), &line.text)
                };
                let _ = line.done.send(result);
            }
        });
        Self(tx)
    }

    async fn write(&self, stderr: bool, text: &str) -> io::Result<()> {
        let (done, result) = oneshot::channel();
        kernal_api::rt::tokio::time::timeout(IDLE_TIMEOUT, async {
            self.0
                .send(TerminalLine {
                    stderr,
                    text: text.to_owned(),
                    done,
                })
                .await
                .map_err(io::Error::other)?;
            result.await.map_err(io::Error::other)?
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, TerminalBlocked))?
    }
}

fn print_line(mut output: impl Write, text: &str) -> io::Result<()> {
    output.write_all(text.as_bytes())?;
    output.flush()
}

async fn body_read<T>(future: impl std::future::Future<Output = T>) -> io::Result<T> {
    kernal_api::rt::tokio::time::timeout(IDLE_TIMEOUT, future)
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "remote control stream was idle for 60 seconds",
            )
        })
}

pub(super) struct Sink {
    tx: mpsc::Sender<io::Result<Vec<u8>>>,
    runtime: kernal_api::rt::tokio::runtime::Handle,
    interrupted: AtomicBool,
}

impl Sink {
    pub(super) fn send(&self, record: &impl Serialize) -> io::Result<()> {
        let mut line = serde_json::to_vec(record)?;
        if line.len() > MAX_LINE {
            return Err(io::Error::other(
                "remote output record exceeds its size limit",
            ));
        }
        line.push(b'\n');
        block_on_handle_for(
            &self.runtime,
            self.tx.send(Ok(line)),
            Duration::from_secs(5),
        )?
        .map_err(io::Error::other)
    }

    pub(super) async fn send_async(&self, record: &impl Serialize) -> io::Result<()> {
        let mut line = serde_json::to_vec(record)?;
        if line.len() > MAX_LINE {
            return Err(io::Error::other(
                "remote output record exceeds its size limit",
            ));
        }
        line.push(b'\n');
        kernal_api::rt::tokio::time::timeout(Duration::from_secs(5), self.tx.send(Ok(line)))
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "timed out sending remote output record",
                )
            })?
            .map_err(io::Error::other)
    }

    pub(super) fn output(&self, record: &impl Serialize) {
        if !self.interrupted.load(Ordering::Relaxed) && self.send(record).is_err() {
            self.interrupted.store(true, Ordering::Relaxed);
        }
    }

    pub(super) async fn output_async(&self, record: &impl Serialize) {
        if !self.interrupted.load(Ordering::Relaxed) && self.send_async(record).await.is_err() {
            self.interrupted.store(true, Ordering::Relaxed);
        }
    }

    pub(super) async fn finish_async(&self, t: f64, code: i32, session: &str) {
        // The durable result has already been published. A disconnected client
        // can fetch it later, so live delivery must not invalidate the result.
        self.output_async(&serde_json::json!({"t": t, "return": code}))
            .await;
        self.output_async(
            &serde_json::json!({"artifacts": super::artifacts::manifest_path(session)}),
        )
        .await;
    }
}

pub(super) fn stream_run<F, Fut>(run: F) -> Response
where
    F: FnOnce(Arc<Sink>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = io::Result<()>> + Send + 'static,
{
    let (tx, rx) = mpsc::channel(32);
    let sink = Arc::new(Sink {
        tx,
        runtime: kernal_api::rt::tokio::runtime::Handle::current(),
        interrupted: AtomicBool::new(false),
    });
    kernal_api::rt::tokio::spawn(async move {
        if let Err(error) = run(Arc::clone(&sink)).await {
            let _ = sink
                .send_async(&serde_json::json!({"error": error.to_string()}))
                .await;
        }
    });
    Response::stream(200, heartbeat_chunks(rx))
        .and_then(|response| response.with_header("content-type", "application/x-ndjson"))
        .and_then(|response| response.with_header("cache-control", "no-store"))
        .unwrap_or_default()
}

fn heartbeat_chunks(
    rx: mpsc::Receiver<io::Result<Vec<u8>>>,
) -> impl Stream<Item = io::Result<Vec<u8>>> {
    let heartbeat = kernal_api::rt::tokio::time::interval_at(
        kernal_api::rt::tokio::time::Instant::now() + HEARTBEAT,
        HEARTBEAT,
    );
    stream::unfold((rx, heartbeat), |(mut rx, mut heartbeat)| async {
        let chunk = kernal_api::rt::tokio::select! {
            biased;
            chunk = rx.recv() => chunk?,
            _ = heartbeat.tick() => Ok(b"\n".to_vec()),
        };
        Some((chunk, (rx, heartbeat)))
    })
}

pub(super) async fn receive(client: &Client, session: &str) -> io::Result<i32> {
    let response = kernal_api::rt::tokio::time::timeout(
        HEADER_TIMEOUT,
        client.http.post_stream(
            &format!("/v1/run-stream/{session}"),
            &client.token,
            "application/x-protobuf+zstd",
            wire::encode(&wire::Blob::default())?,
        ),
    )
    .await
    .map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "remote control response headers timed out",
        )
    })??;
    if !(200..300).contains(&response.status())
        || response.header("content-type") != Some(b"application/x-ndjson".as_slice())
    {
        return Err(io::Error::other(format!(
            "remote control stream returned HTTP {}",
            response.status()
        )));
    }

    let terminal = Terminal::start();
    let mut progress = Progress::default();
    let manifest_path = super::artifacts::manifest_path(session);
    let result = consume_stream(response, &terminal, &manifest_path, &mut progress, false).await;
    if let Err(error) = result {
        if error.kind() != io::ErrorKind::UnexpectedEof {
            return Err(error);
        }
        terminal
            .write(
                true,
                "Forge CI output stream disconnected. Waiting for the existing build result.\n",
            )
            .await?;
        let transcript = finished_transcript(client, session).await?;
        consume_stream(transcript, &terminal, &manifest_path, &mut progress, true).await?;
    }
    let code = progress
        .exit
        .ok_or_else(|| io::Error::other("remote control stream omitted the return code"))?;
    match progress.worker_fault {
        Some(marker) if code != 0 => Err(io::Error::other(format!(
            "the worker failed for an infrastructure reason ({marker})"
        ))),
        _ => Ok(code),
    }
}

/// Worker output that means the worker, not the user's code, failed
/// (soldr#4311): a build-lease timeout in its own state directory, or system
/// dependencies the worker lacks. A local build may well succeed.
const WORKER_FAULT_MARKERS: &[&str] = &[
    "failed to acquire build activity lease",
    "could not acquire the build lease",
    "Could not find directory of OpenSSL installation",
    "Could not find openssl via pkg-config",
    "pkg-config command could not be found",
];

pub(super) fn worker_fault_marker(text: &str) -> Option<&'static str> {
    WORKER_FAULT_MARKERS
        .iter()
        .copied()
        .find(|marker| text.contains(marker))
}

#[derive(Default)]
struct Progress {
    exit: Option<i32>,
    worker_fault: Option<&'static str>,
    artifacts: bool,
    records: usize,
}

async fn consume_stream(
    mut response: RemoteBuildHttpResponse,
    terminal: &Terminal,
    manifest_path: &str,
    progress: &mut Progress,
    replay: bool,
) -> io::Result<()> {
    let mut pending = Vec::new();
    let mut skip = if replay { progress.records } else { 0 };
    while let Some(chunk) = body_read(response.next_chunk())
        .await
        .map_err(interrupted_stream)?
        .map_err(interrupted_stream)?
    {
        for part in chunk.as_ref().split_inclusive(|&byte| byte == b'\n') {
            if part.len() > MAX_LINE + 1 - pending.len() {
                return Err(io::Error::other(
                    "remote output record exceeds its size limit",
                ));
            }
            pending.extend_from_slice(part);
            if part.last() == Some(&b'\n') {
                if pending != b"\n" {
                    if skip > 0 {
                        skip -= 1;
                    } else {
                        if progress.worker_fault.is_none() {
                            progress.worker_fault =
                                worker_fault_marker(&String::from_utf8_lossy(&pending));
                        }
                        receive_line(
                            &pending,
                            &mut progress.exit,
                            &mut progress.artifacts,
                            manifest_path,
                            terminal,
                        )
                        .await?;
                        if !progress.artifacts {
                            progress.records += 1;
                        }
                    }
                }
                pending.clear();
            }
        }
    }
    if !pending.is_empty() || skip != 0 || !replay && !progress.artifacts {
        return Err(interrupted_stream(
            "remote control stream ended before the result",
        ));
    }
    Ok(())
}

fn interrupted_stream(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, error.to_string())
}

async fn finished_transcript(
    client: &Client,
    session: &str,
) -> io::Result<RemoteBuildHttpResponse> {
    let path = format!("/v1/sessions/{session}/artifact");
    let window = Duration::from_secs(super::auth::SESSION_WINDOW_SECONDS);
    kernal_api::rt::tokio::time::timeout(window, async {
        loop {
            let request = client.http.get_with_encoding(
                &path,
                &client.token,
                &[("path", "stdout-stderr.jsonl")],
                "identity",
            );
            if let Ok(Ok(mut response)) =
                kernal_api::rt::tokio::time::timeout(HEADER_TIMEOUT, request).await
            {
                let status = response.status();
                if (200..300).contains(&status) {
                    return Ok(response);
                }
                if !matches!(status, 404 | 502 | 503 | 504) {
                    let detail = body_read(response.next_chunk())
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .flatten();
                    let detail = detail.as_ref().map(AsRef::as_ref).unwrap_or_default();
                    let detail = String::from_utf8_lossy(&detail[..detail.len().min(4096)]);
                    return Err(io::Error::other(format!(
                        "remote transcript request returned HTTP {status}: {detail}"
                    )));
                }
            }
            kernal_api::rt::tokio::time::sleep(Duration::from_secs(3)).await;
        }
    })
    .await
    .map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            "remote build result recovery timed out",
        )
    })?
}

async fn receive_line(
    line: &[u8],
    exit: &mut Option<i32>,
    artifacts: &mut bool,
    manifest_path: &str,
    terminal: &Terminal,
) -> io::Result<()> {
    if line == b"\n" {
        return Ok(());
    }
    let record: serde_json::Value = serde_json::from_slice(line)?;
    if let Some(error) = record.get("error").and_then(serde_json::Value::as_str) {
        return Err(io::Error::other(error.to_owned()));
    }
    if let Some(code) = record.get("return").and_then(serde_json::Value::as_i64) {
        if exit.is_some() {
            return Err(io::Error::other("duplicate remote return record"));
        }
        *exit = Some(i32::try_from(code).map_err(io::Error::other)?);
        return Ok(());
    }
    if record.get("artifacts").and_then(serde_json::Value::as_str) == Some(manifest_path) {
        if exit.is_none() || *artifacts {
            return Err(io::Error::other("unexpected remote artifact postamble"));
        }
        *artifacts = true;
        return Ok(());
    }
    let text = record
        .get("v")
        .and_then(serde_json::Value::as_str)
        .filter(|_| exit.is_none())
        .ok_or_else(|| io::Error::other("invalid remote output record"))?;
    match record.get("type").and_then(serde_json::Value::as_str) {
        Some("o") => terminal.write(false, text).await,
        Some("e") => terminal.write(true, text).await,
        _ => Err(io::Error::other("invalid remote output stream code")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::rt::futures_util::StreamExt;

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn disconnected_build_recovers_the_existing_transcript() {
        use kernal_api::http_server::{Limits, Request, Server};

        let server = Server::bind("127.0.0.1:0".parse().unwrap(), Limits::default())
            .await
            .unwrap();
        let endpoint = server.local_addr().unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let launches = calls.clone();
        let server = kernal_api::rt::tokio::spawn(server.serve(move |request: Request| {
            let launches = launches.clone();
            async move {
                match (request.method(), request.path()) {
                    ("POST", "/v1/run-stream/test-session") => {
                        launches.fetch_add(1, Ordering::Relaxed);
                        crate::http_server::response(
                            200,
                            "{\"type\":\"o\",\"v\":\"\"}\n{\"type\":",
                            &[("content-type", "application/x-ndjson")],
                        )
                    }
                    ("GET", "/v1/sessions/test-session/artifact") => crate::http_server::text(
                        200,
                        "{\"type\":\"o\",\"v\":\"\"}\n{\"return\":7}\n",
                    ),
                    _ => crate::http_server::status(404),
                }
            }
        }));
        let client = Client::new(endpoint, "test".into()).unwrap();
        assert_eq!(receive(&client, "test-session").await.unwrap(), 7);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        server.abort();
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn worker_infrastructure_failure_is_an_error_not_an_exit_code() {
        let listener = kernal_api::rt::tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let endpoint = listener.local_addr().unwrap();
        let body = format!(
            "{}\n{{\"return\":1}}\n{{\"artifacts\":\"{}\"}}\n",
            r#"{"type":"e","v":"soldr: failed to acquire build activity lease: could not acquire the build lease at /w/root-maintenance.lock\n"}"#,
            super::super::artifacts::manifest_path("test-session"),
        );
        let server = kernal_api::http_server::Server::from_listener(
            listener,
            kernal_api::http_server::Limits::default(),
        )
        .unwrap();
        let server = kernal_api::rt::tokio::spawn(async move {
            server
                .serve(move |request: kernal_api::http_server::Request| {
                    let body = body.clone();
                    async move {
                        if request.method() == "POST"
                            && request.path() == "/v1/run-stream/test-session"
                        {
                            crate::http_server::response(
                                200,
                                body,
                                &[("content-type", "application/x-ndjson")],
                            )
                        } else {
                            crate::http_server::status(404)
                        }
                    }
                })
                .await
                .unwrap()
        });
        let client = Client::new(endpoint, "test".into()).unwrap();
        let error = receive(&client, "test-session").await.unwrap_err();
        assert!(error.to_string().contains("infrastructure"), "{error}");
        server.abort();
    }

    #[test]
    fn ordinary_compile_errors_are_not_worker_faults() {
        assert_eq!(worker_fault_marker("error[E0308]: mismatched types"), None);
        assert!(worker_fault_marker("Could not find directory of OpenSSL installation").is_some());
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio", start_paused = true)]
    async fn quiet_stream_emits_heartbeats_and_closes_with_the_sender() {
        let (sender, receiver) = mpsc::channel(1);
        let body = heartbeat_chunks(receiver);
        kernal_api::rt::futures_util::pin_mut!(body);
        assert_eq!(body.next().await.unwrap().unwrap(), b"\n");
        let mut exit = None;
        let mut artifacts = false;
        receive_line(
            b"\n",
            &mut exit,
            &mut artifacts,
            "/artifacts.json",
            &Terminal::start(),
        )
        .await
        .unwrap();
        assert_eq!(exit, None);
        assert!(!artifacts);
        drop(sender);
        assert!(body.next().await.is_none());
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio", start_paused = true)]
    async fn stalled_control_body_errors_after_the_idle_limit() {
        let error = body_read(std::future::pending::<()>()).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }
}
