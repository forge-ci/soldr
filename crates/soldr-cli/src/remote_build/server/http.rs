use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use kernal_api::http_server::{Limits, Request, Response, Server};

use super::{dispatch, finished_output, key, publish_session_failure, run_session, runtime};
use crate::attestation_stats::{live::LiveTracker, outbox};
use crate::http_server::{method_not_allowed, query_fields, response, status, text};
use crate::remote_build::access::SessionAccess;
use crate::remote_build::attestation_v2::AttestationSigner;
use crate::remote_build::auth::RunnerAuth;
use crate::remote_build::wire::{self, Fetch};
use crate::remote_build::{artifacts, control, retention, slots};

#[derive(Clone)]
struct RunnerState {
    root: PathBuf,
    auth: RunnerAuth,
    slot_limit: Option<u32>,
    artifact_streams: u8,
    worker: retention::Connection,
    live: Arc<LiveTracker>,
    signer: Arc<AttestationSigner>,
}

#[cfg(test)]
pub(in crate::remote_build) async fn serve(
    listener: kernal_api::rt::tokio::net::TcpListener,
    root: PathBuf,
    auth: RunnerAuth,
    slot_limit: Option<u32>,
    artifact_streams: u8,
) -> io::Result<i32> {
    serve_with_attestation_key(listener, root, auth, slot_limit, artifact_streams, None).await
}

pub(in crate::remote_build) async fn serve_with_attestation_key(
    listener: kernal_api::rt::tokio::net::TcpListener,
    root: PathBuf,
    auth: RunnerAuth,
    slot_limit: Option<u32>,
    artifact_streams: u8,
    attestation_key_file: Option<PathBuf>,
) -> io::Result<i32> {
    fs::create_dir_all(root.join("blobs"))?;
    fs::create_dir_all(root.join("sessions"))?;
    retention::prepare(&root)?;
    let canonical_root = root.canonicalize()?;
    let key_path = attestation_key_file
        .or_else(|| {
            crate::core::EnvKey::SoldrRemoteAttestationKeyFile
                .get_os()
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| {
            canonical_root
                .join("credentials")
                .join("attestation-v2.key")
        });
    let worker_name = kernal_api::platform::host::hostname();
    let signer = Arc::new(AttestationSigner::load_or_create(&key_path, worker_name)?);
    eprintln!(
        "soldr remote attestation v2 public key: {} (key_id={})",
        signer.public_key_hex(),
        signer.key_id()
    );
    let published_slot_limit =
        slots::effective_limit(&canonical_root, slot_limit).unwrap_or_else(|error| {
            eprintln!("soldr remote: slot limit is not published: {error}");
            None
        });
    let live = LiveTracker::new(&root, published_slot_limit);
    live.start_heartbeat();
    outbox::start(&root, Arc::clone(&live));
    retention::maintain(canonical_root.clone());
    let state = RunnerState {
        root: canonical_root,
        auth,
        slot_limit,
        artifact_streams,
        worker: retention::Connection::default(),
        live,
        signer,
    };
    let server = Server::from_listener(
        listener,
        Limits {
            max_request_body_bytes: wire::MAX_FRAME + 1024 * 1024,
            max_response_body_bytes: wire::MAX_FRAME + 1024 * 1024,
            // Keep legacy synchronous runs and artifact downloads within the client's six-hour window.
            body_timeout: Duration::from_secs(6 * 3600),
            handler_timeout: Duration::from_secs(6 * 3600),
            connection_timeout: Duration::from_secs(24 * 3600),
            ..Limits::default()
        },
    )?;
    eprintln!("soldr remote listening at http://{}", server.local_addr()?);
    server
        .serve_with(move || {
            let state = state.clone();
            let connection = retention::Connection::default();
            move |request| route(state.clone(), connection.clone(), request)
        })
        .await?;
    Ok(0)
}

async fn route(
    state: RunnerState,
    connection: retention::Connection,
    request: Request,
) -> Response {
    let method = request.method();
    const INVENTORY: &str = "/v1/sessions/:id/artifacts.json";
    const ARTIFACT: &str = "/v1/sessions/:id/artifact";
    let inventory = request.match_route(method, INVENTORY).is_some();
    if inventory || request.match_route(method, ARTIFACT).is_some() {
        if !matches!(method, "GET" | "HEAD") {
            return method_not_allowed("GET,HEAD");
        }
        let Ok(path) = request.decoded_path() else {
            return text(400, "Invalid URL: Invalid UTF-8 in path parameter");
        };
        let suffix = if inventory {
            "/artifacts.json"
        } else {
            "/artifact"
        };
        let Some(id) = path
            .strip_prefix("/v1/sessions/")
            .and_then(|path| path.strip_suffix(suffix))
        else {
            return status(404);
        };
        return if inventory {
            get_inventory(state, connection, id.to_owned(), request).await
        } else {
            get_artifact(state, connection, id.to_owned(), request).await
        };
    }
    if !request
        .path()
        .strip_prefix("/v1/")
        .is_some_and(|path| !path.is_empty())
    {
        return status(404);
    }
    if method != "POST" {
        return method_not_allowed("POST");
    }
    let Ok(path) = request.decoded_path() else {
        return text(400, "Invalid URL: Invalid UTF-8 in path parameter");
    };
    handle(state, connection, path[4..].to_owned(), request).await
}

async fn handle(
    state: RunnerState,
    connection: retention::Connection,
    operation: String,
    request: Request,
) -> Response {
    if request.header("content-type") != Some(b"application/x-protobuf+zstd") {
        return status(415);
    }
    let RunnerState {
        root,
        auth,
        slot_limit,
        artifact_streams,
        worker,
        live,
        signer,
    } = state;
    let Some(access) =
        SessionAccess::authorize(&auth, request.header("authorization"), operation == "start")
    else {
        return status(401);
    };
    let connection = access.outputs(connection, worker);
    if let Some(id) = operation.strip_prefix("run-stream/") {
        let Ok(id) = key(id, 32) else {
            return status(400);
        };
        let id = id.to_owned();
        let output = match access.allocate_for_stream(connection, &root, &id).await {
            Ok(output) => output,
            Err(error) => return request_error(error),
        };
        return control::stream_run(move |sink| async move {
            let result = run_session(
                root.clone(),
                id.clone(),
                slot_limit,
                Some(sink),
                Arc::clone(&output),
                live,
                signer,
            )
            .await;
            if let Err(error) = &result {
                if !output.path().join("output/attestation.json").is_file() {
                    if let Err(publish_error) = publish_session_failure(&root, &id, error) {
                        eprintln!("soldr remote session {id}: {error}; recording failure: {publish_error}");
                    }
                }
            }
            result.map(|_| ())
        });
    }
    if let Some(id) = operation.strip_prefix("run/") {
        let Ok(id) = key(id, 32) else {
            return status(400);
        };
        let id = id.to_owned();
        let output = match access.allocate_for_stream(connection, &root, &id).await {
            Ok(output) => output,
            Err(error) => return request_error(error),
        };
        let result = match run_session(root, id, slot_limit, None, output, live, signer).await {
            Ok(result) => result,
            Err(error) => return request_error(error),
        };
        return match wire::encode(&result) {
            Ok(body) => response(
                200,
                body,
                &[("content-type", "application/x-protobuf+zstd")],
            ),
            Err(error) => request_error(error),
        };
    }
    match kernal_api::rt::tokio::task::spawn_blocking(move || {
        access.check_operation(&root, &operation)?;
        if let Some(id) = operation.strip_prefix("artifact/") {
            return artifacts::serve(
                &finished_output(&root, id, &connection)?.path,
                request.body(),
            );
        }
        let data = dispatch(
            &root,
            &operation,
            request.body(),
            artifact_streams,
            &connection,
            &access,
        )?;
        Ok(response(
            200,
            data,
            &[("content-type", "application/x-protobuf+zstd")],
        ))
    })
    .await
    {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => request_error(error),
        Err(error) => text(500, error.to_string()),
    }
}

async fn get_inventory(
    state: RunnerState,
    connection: retention::Connection,
    id: String,
    request: Request,
) -> Response {
    let [globs] = match query_fields(&request, ["globs"]) {
        Ok(fields) => fields,
        Err(message) => return text(400, message),
    };
    let RunnerState {
        root,
        auth,
        artifact_streams: limit,
        worker,
        ..
    } = state;
    let Some(access) = SessionAccess::authorize(&auth, request.header("authorization"), false)
    else {
        return status(401);
    };
    let connection = access.outputs(connection, worker);
    artifact_response(move || {
        access.check(&root, &id)?;
        let globs = match globs {
            Some(globs) => serde_json::from_str(&globs)?,
            None => vec!["**".into()],
        };
        let output = finished_output(&root, &id, &connection)?;
        let data = artifacts::inventory_json(&output.path, Fetch { globs }, limit)?;
        Ok(response(200, data, &[("content-type", "application/json")]))
    })
    .await
}

async fn get_artifact(
    state: RunnerState,
    connection: retention::Connection,
    id: String,
    request: Request,
) -> Response {
    let path = match query_fields(&request, ["path"]) {
        Ok([Some(path)]) => path,
        Ok([None]) => {
            return text(
                400,
                "Failed to deserialize query string: missing field `path`",
            )
        }
        Err(message) => return text(400, message),
    };
    let RunnerState {
        root, auth, worker, ..
    } = state;
    let Some(access) = SessionAccess::authorize(&auth, request.header("authorization"), false)
    else {
        return status(401);
    };
    let connection = access.outputs(connection, worker);
    let compress = request
        .header_values("accept-encoding")
        .filter_map(|value| std::str::from_utf8(value).ok())
        .flat_map(|value| value.split(','))
        .any(|encoding| {
            let (name, weight) = encoding.split_once(';').unwrap_or((encoding, "q=1"));
            name.trim().eq_ignore_ascii_case("zstd")
                && weight
                    .trim()
                    .strip_prefix("q=")
                    .and_then(|q| q.parse::<f32>().ok())
                    .is_some_and(|q| q > 0.0 && q <= 1.0)
        });
    artifact_response(move || {
        access.check(&root, &id)?;
        if let Some(path) = path.strip_prefix("test-runtime/") {
            return runtime::serve(&root, &id, path, compress);
        }
        let output = finished_output(&root, &id, &connection)?;
        artifacts::serve_file(&output.path, &path, compress, false)
    })
    .await
}

async fn artifact_response(
    task: impl FnOnce() -> io::Result<Response> + Send + 'static,
) -> Response {
    match kernal_api::rt::tokio::task::spawn_blocking(task).await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => request_error(error),
        Err(error) => text(500, error.to_string()),
    }
}

fn request_error(error: io::Error) -> Response {
    if error.kind() == io::ErrorKind::NotFound {
        status(404)
    } else {
        text(400, error.to_string())
    }
}
