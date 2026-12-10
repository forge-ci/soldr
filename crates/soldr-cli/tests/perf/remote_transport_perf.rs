//! Explicit-only performance proof for Track 3A (`snapshot_remote.rs` / #4259):
//! warm-base pointer short-circuit over an authenticated HTTP/OCI remote avoids
//! downloading and re-verifying multi-MiB PAX `.tar.zst` archives and is
//! measurably faster than cold full-archive fetch.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kernal_api::http_server::{
    Limits, Request as ServerRequest, Response as ServerResponse, Server,
};
use soldr_cli::cache::snapshot_remote::{
    fetch_latest_snapshot_with_options, publish_snapshot_archive_with_options, RemoteAuthConfig,
    RemoteFetchOutcome, RetryPolicy,
};

async fn spawn_perf_auth_server() -> (
    String,
    kernal_api::rt::tokio::task::JoinHandle<std::io::Result<()>>,
) {
    let store: Arc<soldr_platform::sync::Mutex<HashMap<String, Vec<u8>>>> =
        Arc::new(soldr_platform::sync::Mutex::new(HashMap::new()));
    let limits = Limits {
        max_request_body_bytes: 32 * 1024 * 1024,
        ..Limits::default()
    };
    let server = Server::bind("127.0.0.1:0".parse().unwrap(), limits)
        .await
        .expect("bind local server");
    let base_url = format!("http://{}", server.local_addr().unwrap());
    let store_srv = Arc::clone(&store);
    let task = kernal_api::rt::tokio::spawn(server.serve(move |req: ServerRequest| {
        let store_srv = Arc::clone(&store_srv);
        async move {
            let ok_auth = req.header("authorization") == Some(b"Bearer perf-token");
            if !ok_auth {
                return ServerResponse::new(401, Vec::new()).unwrap();
            }
            if req.method() == "POST" {
                store_srv
                    .lock()
                    .insert(req.path().to_string(), req.body().to_vec());
                ServerResponse::new(201, Vec::new()).unwrap()
            } else {
                match store_srv.lock().get(req.path()).cloned() {
                    Some(body) => ServerResponse::new(200, body).unwrap(),
                    None => ServerResponse::new(404, Vec::new()).unwrap(),
                }
            }
        }
    }));
    (base_url, task)
}

#[test]
#[ignore = "perf: explicit execution only"]
fn perf_remote_warm_base_short_circuit_beats_full_archive_download() {
    let rt = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    rt.block_on(async {
        let (base_url, task) = spawn_perf_auth_server().await;

        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let archive = tmp.path().join("payload.tar.zst");
        // 8 MiB deterministic snapshot archive payload.
        let payload = vec![0x5Au8; 8 * 1024 * 1024];
        std::fs::write(&archive, &payload).unwrap();

        let auth = RemoteAuthConfig::from_token("perf-token");
        let retry = RetryPolicy {
            max_attempts: 2,
            base_delay: Duration::from_millis(1),
        };
        let oci_url = format!("oci+{base_url}/v2/forge-ci/soldr");
        publish_snapshot_archive_with_options(
            &oci_url,
            &archive,
            "perfkey01",
            "forge-ci/soldr",
            "compat-perf",
            1_700_000_000_000,
            &auth,
            retry,
        )
        .await
        .expect("publish 8 MiB archive");

        let rounds = 8usize;
        let cold_dl = tmp.path().join("cold-dl");
        let t_cold = Instant::now();
        for _ in 0..rounds {
            let outcome = fetch_latest_snapshot_with_options(
                &oci_url,
                "forge-ci/soldr",
                "compat-perf",
                None,
                &cold_dl,
                &auth,
                retry,
            )
            .await
            .expect("cold fetch");
            assert!(matches!(outcome, RemoteFetchOutcome::Downloaded { .. }));
        }
        let cold_ns = t_cold.elapsed().as_nanos() as u64;

        let bases_dir = tmp.path().join("bases");
        std::fs::create_dir_all(bases_dir.join("perfkey01")).unwrap();
        std::fs::write(bases_dir.join("perfkey01/manifest.json"), b"{}").unwrap();
        let warm_dl = tmp.path().join("warm-dl");
        let t_warm = Instant::now();
        for _ in 0..rounds {
            let outcome = fetch_latest_snapshot_with_options(
                &oci_url,
                "forge-ci/soldr",
                "compat-perf",
                Some(&bases_dir),
                &warm_dl,
                &auth,
                retry,
            )
            .await
            .expect("warm fetch");
            assert!(matches!(outcome, RemoteFetchOutcome::AlreadyPresent { .. }));
        }
        let warm_ns = t_warm.elapsed().as_nanos() as u64;

        let speedup = (cold_ns as f64) / (warm_ns.max(1) as f64);
        eprintln!(
            "[perf 3A remote] {rounds}x 8MiB cold_ns={cold_ns} warm_short_circuit_ns={warm_ns} speedup={speedup:.2}x"
        );
        assert!(
            warm_ns < cold_ns,
            "warm-base short-circuit ({warm_ns}ns) must beat full remote download ({cold_ns}ns)"
        );
        task.abort();
    });
}
