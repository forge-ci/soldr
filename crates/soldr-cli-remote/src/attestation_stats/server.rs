use kernal_api::log::tracing;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use kernal_api::crypto::hmac::Sha256Key;
use kernal_api::http_server::{Limits, Request, Response, Server as HttpServer};

use crate::cache_lib::sqlite_open::WalBoundedConn;
use crate::http_server::{method_not_allowed, query_fields, response, status, text};

use super::{
    insert, open, prune_bounded, query, unix_ms, Completion, OutcomeKind, ACK_HEADER, DAY_MS,
    RETENTION_MS,
};

#[derive(clap::Subcommand)]
pub enum AttestationCommand {
    /// Serve durable remote-build statistics.
    Serve {
        #[arg(long, default_value = "127.0.0.1:8788")]
        listen: SocketAddr,
        #[arg(long)]
        database: PathBuf,
    },
    /// Freeze, resolve, check out (`delta-layer-1`), inspect, or GC attestation base snapshots (soldr#4498).
    Snapshot(Box<crate::attest_snapshot::SnapshotArgs>),
}

struct Server {
    database: PathBuf,
    /// Persistent bounded WAL handle reused across HTTP requests and hourly
    /// prune ticks instead of opening/closing SQLite per call (soldr#5833,
    /// Adv-6.4). Closed and reopened lazily on error.
    db: soldr_platform::sync::Mutex<Option<WalBoundedConn>>,
    db_opens: AtomicU64,
    key: Sha256Key,
    write_tag: [u8; 32],
    read_tag: [u8; 32],
}

impl Server {
    fn new(database: PathBuf, read: &str, write: &str) -> io::Result<Self> {
        if read == write {
            return Err(io::Error::other(
                "attestation read and write tokens must differ",
            ));
        }
        let mut seed = [0; 32];
        kernal_api::random::SecureRandom::fill(&mut seed).map_err(io::Error::other)?;
        let key = Sha256Key::new(&seed);
        Ok(Self {
            database,
            db: soldr_platform::sync::Mutex::new(None),
            db_opens: AtomicU64::new(0),
            write_tag: key.sign(write.as_bytes()),
            read_tag: key.sign(read.as_bytes()),
            key,
        })
    }

    fn with_db<T>(
        &self,
        op: impl FnOnce(&WalBoundedConn) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        let mut guard = self.db.lock();
        if guard.is_none() {
            let conn = open(&self.database)?;
            self.db_opens.fetch_add(1, Ordering::Relaxed);
            *guard = Some(conn);
        }
        let result = op(guard.as_ref().expect("persistent db handle initialized"));
        if result.is_err() {
            // Discard broken connection so the next call reopens cleanly.
            *guard = None;
        }
        result
    }

    #[cfg(test)]
    fn db_open_count(&self) -> u64 {
        self.db_opens.load(Ordering::Relaxed)
    }

    fn authorized(&self, request: &Request, tag: &[u8; 32]) -> bool {
        request
            .header("authorization")
            .is_some_and(|header| self.key.verify(header, tag))
    }
}

pub async fn run(command: AttestationCommand) -> io::Result<i32> {
    let AttestationCommand::Serve { listen, database } = command else {
        let AttestationCommand::Snapshot(args) = command else {
            unreachable!();
        };
        return crate::attest_snapshot::run_cli(*args).await;
    };
    let read = credential(soldr_core::core::EnvKey::SoldrAttestationReadToken)?;
    let write = credential(soldr_core::core::EnvKey::SoldrAttestationWriteToken)?;
    let state = Arc::new(Server::new(database, &read, &write)?);
    state
        .with_db(|_| Ok(()))
        .map_err(crate::cache_lib::sqlite_open::into_io_error)?;
    retain_recent_records(Arc::clone(&state));
    let server = HttpServer::bind(listen, limits()).await?;
    eprintln!(
        "soldr attestation listening at http://{}",
        server.local_addr()?
    );
    server
        .serve(move |request| route(state.clone(), request))
        .await?;
    Ok(0)
}

fn retain_recent_records(state: Arc<Server>) {
    kernal_api::rt::tokio::spawn(async move {
        let mut interval =
            kernal_api::rt::tokio::time::interval(std::time::Duration::from_secs(3600));
        interval.set_missed_tick_behavior(kernal_api::rt::tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            let state = Arc::clone(&state);
            let result = kernal_api::rt::tokio::task::spawn_blocking(move || {
                // `Server::with_db` reuses the persistent `WalBoundedConn`
                // opened once in `run()` and only reopens lazily on error
                // (soldr#5833).
                #[cfg_attr(
                    dylint_lib = "soldr_dylints",
                    expect(ban_sqlite_open_in_loop, reason = "reviewed soldr_dylints exception")
                )]
                state.with_db(|db| prune_bounded(db, unix_ms()))
            })
            .await;
            if !matches!(result, Ok(Ok(()))) {
                tracing::warn!("could not prune expired attestation statistics");
            }
        }
    });
}

fn credential(key: soldr_core::core::EnvKey) -> io::Result<String> {
    let name = key.name();
    let token = key.var().unwrap_or_default();
    if token.len() < 32 || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(io::Error::other(format!(
            "{name} must be a token of at least 32 printable ASCII bytes"
        )));
    }
    Ok(format!("Bearer {token}"))
}

fn limits() -> Limits {
    Limits {
        max_request_body_bytes: 4096,
        ..Limits::default()
    }
}

async fn route(state: Arc<Server>, request: Request) -> Response {
    match (request.path(), request.method()) {
        ("/healthz", "GET" | "HEAD") => status(204),
        ("/v1/attestations/completions", "POST") => accept(state, request).await,
        ("/v1/attestations/stats", "GET" | "HEAD") => stats(state, request).await,
        ("/healthz" | "/v1/attestations/stats", _) => method_not_allowed("GET,HEAD"),
        ("/v1/attestations/completions", _) => method_not_allowed("POST"),
        _ => status(404),
    }
}

fn valid_identifier(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn valid_repo(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && !value.contains("..")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'/'))
}

fn valid_branch(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'<' | b'>' | b'"' | b'\''))
}

fn valid_commit(value: &str) -> bool {
    matches!(value.len(), 7..=64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn valid_event(event: &Completion, now: u64) -> bool {
    let timing = &event.timing;
    event.version == 1
        && timing.version == 1
        && valid_identifier(&event.worker, 128)
        && event.session.len() == 32
        && event.session.bytes().all(|byte| byte.is_ascii_hexdigit())
        && valid_identifier(&event.action, 64)
        && event
            .target
            .as_deref()
            .is_none_or(|target| valid_identifier(target, 128))
        && event.repo.as_deref().is_none_or(valid_repo)
        && event.branch.as_deref().is_none_or(valid_branch)
        && event.commit.as_deref().is_none_or(valid_commit)
        && event
            .outcome_kind
            .is_none_or(|kind| kind != OutcomeKind::Ok || event.exit_code == 0)
        && (now.saturating_sub(RETENTION_MS)..=now.saturating_add(300_000))
            .contains(&timing.started_unix_ms)
        && timing.worker_ms <= DAY_MS
        && timing
            .publication_ms
            .is_some_and(|duration| duration <= DAY_MS)
        && [
            timing.lock_ms,
            timing.preparation_ms,
            timing.command_ms,
            timing.postprocessing_ms,
        ]
        .into_iter()
        .all(|duration| duration <= timing.worker_ms)
}

fn ingestion_ack(code: u16) -> Response {
    response(code, Vec::new(), &[(ACK_HEADER, "1")])
}

async fn accept(state: Arc<Server>, request: Request) -> Response {
    if !state.authorized(&request, &state.write_tag) {
        return status(401);
    }
    let now = unix_ms();
    let Ok(event) = serde_json::from_slice::<Completion>(request.body()) else {
        return ingestion_ack(422);
    };
    if !valid_event(&event, now) {
        return ingestion_ack(422);
    }
    match kernal_api::rt::tokio::task::spawn_blocking(move || {
        state.with_db(|db| insert(db, &event, now))
    })
    .await
    {
        Ok(Ok(true)) => ingestion_ack(201),
        Ok(Ok(false)) => ingestion_ack(204),
        _ => status(503),
    }
}

async fn stats(state: Arc<Server>, request: Request) -> Response {
    let fields = match query_fields(&request, ["start_unix_ms", "end_unix_ms"]) {
        Ok(fields) => fields,
        Err(message) => return text(400, message),
    };
    let [Ok(start), Ok(end)] =
        fields.map(|value| value.map(|value| value.parse::<u64>()).transpose())
    else {
        return text(400, "Failed to deserialize query string: invalid timestamp");
    };
    if !state.authorized(&request, &state.read_tag) {
        return status(401);
    }
    let now = unix_ms();
    let end = end.unwrap_or(now);
    let start = start.unwrap_or_else(|| end.saturating_sub(DAY_MS));
    if start >= end
        || start < now.saturating_sub(RETENTION_MS)
        || end > now.saturating_add(300_000)
        || end - start > RETENTION_MS
    {
        return status(400);
    }
    match kernal_api::rt::tokio::task::spawn_blocking(move || {
        let stats = state
            .with_db(|database| query(database, start, end))
            .map_err(crate::cache_lib::sqlite_open::into_io_error)?;
        serde_json::to_string(&stats).map_err(io::Error::other)
    })
    .await
    {
        Ok(Ok(body)) => response(
            200,
            body,
            &[
                ("content-type", "application/json"),
                ("cache-control", "no-store"),
            ],
        ),
        _ => status(503),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::http::{Client, Limits, Request};

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn stats_http_separates_credentials_and_deduplicates_worker_events() {
        let scratch = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let database = scratch.path().join("stats.sqlite");
        let read = "read";
        let write = "write";
        let state = Arc::new(Server::new(database, "Bearer read", "Bearer write").unwrap());
        let server = HttpServer::bind("127.0.0.1:0".parse().unwrap(), limits())
            .await
            .unwrap();
        let address = server.local_addr().unwrap();
        let task = kernal_api::rt::tokio::spawn(
            server.serve(move |request| route(state.clone(), request)),
        );
        let client = Client::new(Limits::default()).unwrap();
        let origin = format!("http://{address}");
        let stats_url = format!("{origin}/v1/attestations/stats");
        let completion_url = format!("{origin}/v1/attestations/completions");
        let now = unix_ms();
        let event = serde_json::json!({
            "version": 1,
            "worker": "e640",
            "session": "1".repeat(32),
            "action": "build",
            "target": null,
            "exit_code": 0,
            "timing": {"version": 1, "started_unix_ms": now - 10, "lock_ms": 0, "preparation_ms": 2,
                       "command_ms": 8, "postprocessing_ms": 0, "worker_ms": 10, "publication_ms": 2},
        });
        let outbox = scratch.path().join("outbox");
        std::fs::create_dir_all(&outbox).unwrap();
        let worker = soldr_fetch::fetch::RemoteBuildHttpClient::new(address).unwrap();
        let pending = serde_json::from_value(event.clone()).unwrap();
        super::super::outbox::enqueue(&outbox, &pending).unwrap();
        let proxy = HttpServer::bind("127.0.0.1:0".parse().unwrap(), limits())
            .await
            .unwrap();
        let proxy_client =
            soldr_fetch::fetch::RemoteBuildHttpClient::new(proxy.local_addr().unwrap()).unwrap();
        let proxy_task = kernal_api::rt::tokio::spawn(proxy.serve(|_| async { status(400) }));
        assert!(super::super::outbox::deliver(&outbox, &proxy_client, write)
            .await
            .is_err());
        proxy_task.abort();
        assert!(super::super::outbox::deliver(&outbox, &worker, read)
            .await
            .is_err());
        assert!(outbox.join(format!("{}.json", pending.session)).is_file());
        let response = client
            .execute(Request {
                headers: &[("authorization", "Bearer write")],
                ..Request::get(&stats_url)
            })
            .await
            .unwrap();
        assert_eq!(response.status(), 401);
        let event = kernal_api::json::parse(event.to_string().as_bytes()).unwrap();
        for (token, expected) in [(read, 401), (write, 201), (write, 204)] {
            let authorization = format!("Bearer {token}");
            let response = client
                .post_json(
                    &completion_url,
                    &[("authorization", &authorization)],
                    &event,
                )
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
        }
        let response = client
            .execute(Request {
                headers: &[("authorization", "Bearer read")],
                ..Request::get(&stats_url)
            })
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let stats: serde_json::Value =
            serde_json::from_slice(&response.into_bytes().await.unwrap()).unwrap();
        assert_eq!(stats["completed"], 1);
        assert_eq!(stats["command_failures"], 0);
        assert_eq!(stats["worker_faults"], 0);
        assert_eq!(stats["worker_ms"]["p95"], 10);
        assert_eq!(stats["publication_ms"]["p95"], 2);
        assert_eq!(stats["preparation_ms"]["p95"], 2);
        assert_eq!(stats["recent"].as_array().unwrap().len(), 1);
        assert_eq!(stats["recent"][0]["session"], "1".repeat(32));
        assert_eq!(
            super::super::outbox::deliver(&outbox, &worker, write)
                .await
                .unwrap(),
            1
        );
        assert!(!outbox.join(format!("{}.json", pending.session)).exists());
        task.abort();
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn stats_http_tracks_outcome_kind_and_rejects_inconsistent_ok() {
        let scratch = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let database = scratch.path().join("outcomes.sqlite");
        let state = Arc::new(Server::new(database, "Bearer read", "Bearer write").unwrap());
        let server = HttpServer::bind("127.0.0.1:0".parse().unwrap(), limits())
            .await
            .unwrap();
        let address = server.local_addr().unwrap();
        let task = kernal_api::rt::tokio::spawn(
            server.serve(move |request| route(state.clone(), request)),
        );
        let client = Client::new(Limits::default()).unwrap();
        let origin = format!("http://{address}");
        let stats_url = format!("{origin}/v1/attestations/stats");
        let completion_url = format!("{origin}/v1/attestations/completions");
        let now = unix_ms();

        // Reject inconsistent outcome_kind="ok" with non-zero exit_code (422).
        let invalid_ok = serde_json::json!({
            "version": 1,
            "worker": "e640",
            "session": "2".repeat(32),
            "action": "lint",
            "target": null,
            "exit_code": 101,
            "outcome_kind": "ok",
            "timing": {"version": 1, "started_unix_ms": now - 5, "lock_ms": 0, "preparation_ms": 1,
                       "command_ms": 4, "postprocessing_ms": 0, "worker_ms": 5, "publication_ms": 1},
        });
        let invalid_ok = kernal_api::json::parse(invalid_ok.to_string().as_bytes()).unwrap();
        let response = client
            .post_json(
                &completion_url,
                &[("authorization", "Bearer write")],
                &invalid_ok,
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 422);

        // Accept ok, command_failed, and worker_fault and expose aggregates.
        for (session_ch, exit_code, outcome_kind) in [
            ("1", 0, "ok"),
            ("3", 101, "command_failed"),
            ("4", 1, "worker_fault"),
        ] {
            let body = serde_json::json!({
                "version": 1,
                "worker": "e640",
                "session": session_ch.repeat(32),
                "action": "lint",
                "target": null,
                "exit_code": exit_code,
                "outcome_kind": outcome_kind,
                "timing": {"version": 1, "started_unix_ms": now - 5, "lock_ms": 0, "preparation_ms": 1,
                           "command_ms": 4, "postprocessing_ms": 0, "worker_ms": 5, "publication_ms": 1},
            });
            let body = kernal_api::json::parse(body.to_string().as_bytes()).unwrap();
            let response = client
                .post_json(&completion_url, &[("authorization", "Bearer write")], &body)
                .await
                .unwrap();
            assert_eq!(response.status(), 201);
        }
        let response = client
            .execute(Request {
                headers: &[("authorization", "Bearer read")],
                ..Request::get(&stats_url)
            })
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let stats: serde_json::Value =
            serde_json::from_slice(&response.into_bytes().await.unwrap()).unwrap();
        assert_eq!(stats["completed"], 3);
        assert_eq!(stats["succeeded"], 1);
        assert_eq!(stats["failed"], 2);
        assert_eq!(stats["command_failures"], 1);
        assert_eq!(stats["worker_faults"], 1);
        task.abort();
    }

    /// RED -> GREEN for soldr#5833 (Adv-6.4 / Adv-6.5): `Server` reuses one
    /// persistent `WalBoundedConn` across repeated POST, GET, and prune calls
    /// instead of opening/closing SQLite on every request.
    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn server_reuses_persistent_wal_bounded_connection_across_requests() {
        let scratch = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let database = scratch.path().join("reuse.sqlite");
        let state = Arc::new(Server::new(database, "Bearer read", "Bearer write").unwrap());
        let server = HttpServer::bind("127.0.0.1:0".parse().unwrap(), limits())
            .await
            .unwrap();
        let address = server.local_addr().unwrap();
        let route_state = Arc::clone(&state);
        let task = kernal_api::rt::tokio::spawn(
            server.serve(move |request| route(route_state.clone(), request)),
        );
        let client = Client::new(Limits::default()).unwrap();
        let origin = format!("http://{address}");
        let stats_url = format!("{origin}/v1/attestations/stats");
        let completion_url = format!("{origin}/v1/attestations/completions");
        let now = unix_ms();

        for i in 0..5_u8 {
            let body = serde_json::json!({
                "version": 1,
                "worker": "e640",
                "session": format!("{i:032x}"),
                "action": "build",
                "target": null,
                "exit_code": 0,
                "timing": {"version": 1, "started_unix_ms": now - 5, "lock_ms": 0, "preparation_ms": 1,
                           "command_ms": 4, "postprocessing_ms": 0, "worker_ms": 5, "publication_ms": 1},
            });
            let body = kernal_api::json::parse(body.to_string().as_bytes()).unwrap();
            let resp = client
                .post_json(&completion_url, &[("authorization", "Bearer write")], &body)
                .await
                .unwrap();
            assert_eq!(resp.status(), 201);
        }
        for _ in 0..3 {
            let resp = client
                .execute(Request {
                    headers: &[("authorization", "Bearer read")],
                    ..Request::get(&stats_url)
                })
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);
        }
        state.with_db(|db| prune_bounded(db, unix_ms())).unwrap();
        assert_eq!(
            state.db_open_count(),
            1,
            "5 POSTs + 3 GETs + prune must reuse a single persistent WalBoundedConn"
        );
        task.abort();
    }
}
