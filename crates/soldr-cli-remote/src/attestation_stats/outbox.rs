use soldr_core::core::CommandEnvExt as _;
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use soldr_fetch::fetch::RemoteBuildHttpClient;

use super::live::{sanitize_origin, LiveTracker};
use super::{unix_ms, Completion, OutcomeKind, Timing, ACK_HEADER};

const MAX_PENDING: usize = 4096;
const DIRECTORY: &str = "attestation-stats-outbox";
const ERROR_LOG_INTERVAL: Duration = Duration::from_secs(60);

pub fn remove_service_credentials(command: &mut std::process::Command) {
    command
        .env_remove_key(soldr_core::core::EnvKey::SoldrAttestationStatsOrigin)
        .env_remove_key(soldr_core::core::EnvKey::SoldrAttestationWriteToken)
        .env_remove_key(soldr_core::core::EnvKey::SoldrAttestationReadToken)
        .env_remove_key(soldr_core::core::EnvKey::SoldrAttestationLiveSnapshot);
}

pub fn start(root: &Path, tracker: Arc<LiveTracker>) {
    if let Err(error) = start_sender(root, Arc::clone(&tracker)) {
        let message = format!("attestation stats sender unavailable: {error}");
        eprintln!("soldr remote: {message}");
        tracker.update_pipeline(|pipeline| {
            pipeline.last_delivery_error = Some(message);
        });
    }
}

fn start_sender(root: &Path, tracker: Arc<LiveTracker>) -> io::Result<()> {
    let Ok(origin) = soldr_core::core::EnvKey::SoldrAttestationStatsOrigin.var() else {
        tracker.update_pipeline(|pipeline| {
            pipeline.stats_configured = false;
            pipeline.stats_origin = None;
            pipeline.outbox_pending = 0;
            pipeline.last_delivery_error = None;
        });
        return Ok(());
    };
    let origin_display = sanitize_origin(&origin);
    let token = soldr_core::core::EnvKey::SoldrAttestationWriteToken
        .var()
        .map_err(io::Error::other)?;
    if token.len() < 32 || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(io::Error::other("invalid attestation write token"));
    }
    let client = match origin.strip_prefix("http://") {
        Some(address) => RemoteBuildHttpClient::new(address.parse().map_err(io::Error::other)?)?,
        None => RemoteBuildHttpClient::https_service(&origin)?,
    };
    let directory = root.join(DIRECTORY);
    fs::create_dir_all(&directory)?;
    let initial_pending = pending_count(&directory);
    tracker.update_pipeline(|pipeline| {
        pipeline.stats_configured = true;
        pipeline.stats_origin = origin_display;
        pipeline.outbox_pending = initial_pending;
        pipeline.last_delivery_error = None;
    });
    kernal_api::rt::tokio::spawn(async move {
        let mut interval = kernal_api::rt::tokio::time::interval(Duration::from_secs(5));
        interval.set_missed_tick_behavior(kernal_api::rt::tokio::time::MissedTickBehavior::Delay);
        let mut last_error_log: Option<(String, Instant)> = None;
        loop {
            interval.tick().await;
            match deliver(&directory, &client, &token).await {
                Ok(delivered) => {
                    let remaining = pending_count(&directory);
                    if delivered > 0 || last_error_log.is_some() {
                        last_error_log = None;
                        let now = unix_ms();
                        tracker.update_pipeline(|pipeline| {
                            pipeline.outbox_pending = remaining;
                            if delivered > 0 {
                                pipeline.last_delivery_ok_unix_ms = Some(now);
                            }
                            pipeline.last_delivery_error = None;
                        });
                    }
                }
                Err(error) => {
                    let message = error.to_string();
                    let remaining = pending_count(&directory);
                    let should_log = last_error_log.as_ref().is_none_or(|(prev, at)| {
                        prev != &message || at.elapsed() >= ERROR_LOG_INTERVAL
                    });
                    if should_log {
                        eprintln!(
                            "soldr remote: attestation stats delivery failed ({remaining} pending): {message}"
                        );
                        last_error_log = Some((message.clone(), Instant::now()));
                    }
                    tracker.update_pipeline(|pipeline| {
                        pipeline.outbox_pending = remaining;
                        pipeline.last_delivery_error = Some(message);
                    });
                }
            }
        }
    });
    Ok(())
}

pub struct CompletionRecord<'a> {
    pub worker: Option<String>,
    pub session: &'a str,
    pub action: &'a str,
    pub args: &'a [String],
    pub exit_code: i32,
    pub outcome_kind: OutcomeKind,
    pub timing: Timing,
    pub repo: Option<String>,
    pub branch: Option<String>,
    pub commit: Option<String>,
}

pub fn record(root: &Path, item: CompletionRecord<'_>, tracker: &LiveTracker) {
    if soldr_core::core::EnvKey::SoldrAttestationStatsOrigin
        .get_os()
        .is_none()
    {
        return;
    }
    let candidate = soldr_core::cargo_args::cargo_target_triple(item.args, "");
    let event = Completion {
        version: 1,
        worker: item.worker.unwrap_or_else(|| "unknown".into()),
        session: item.session.into(),
        action: item.action.into(),
        target: crate::core::TargetTriple::from_triple(&candidate)
            .ok()
            .map(|target| target.triple()),
        exit_code: item.exit_code,
        outcome_kind: Some(item.outcome_kind),
        timing: item.timing,
        repo: item.repo,
        branch: item.branch,
        commit: item.commit,
    };
    let directory = root.join(DIRECTORY);
    if let Err(error) = enqueue(&directory, &event) {
        let message = format!("could not queue attestation stats: {error}");
        eprintln!("soldr remote: {message}");
        tracker.update_pipeline(|pipeline| {
            pipeline.last_delivery_error = Some(message);
        });
    } else {
        let remaining = pending_count(&directory);
        tracker.update_pipeline(|pipeline| {
            pipeline.outbox_pending = remaining;
        });
    }
}

pub(super) fn enqueue(directory: &Path, event: &Completion) -> io::Result<()> {
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(directory.join("queue.lock"))?;
    let started = std::time::Instant::now();
    let _guard = loop {
        match kernal_api::platform::fs::try_lock_exclusive(&lock) {
            Ok(guard) => break guard,
            Err(error)
                if kernal_api::platform::fs::is_lock_conflict(&error)
                    && started.elapsed() < Duration::from_millis(250) =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error),
        }
    };
    if pending(directory)?.take(MAX_PENDING).count() == MAX_PENDING {
        return Err(io::Error::other("attestation stats outbox is full"));
    }
    let mut staging = kernal_api::fs::TemporaryFile::new_in(directory)?;
    serde_json::to_writer(&mut staging, event)?;
    staging.flush()?;
    soldr_platform::durability::sync_before_publish(staging.as_file())?;
    let path = directory.join(format!("{}.json", event.session));
    staging.into_temp_path().persist(&path)?;
    soldr_platform::durability::record_published(&path);
    Ok(())
}

fn pending(directory: &Path) -> io::Result<impl Iterator<Item = fs::DirEntry>> {
    Ok(fs::read_dir(directory)?
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json")))
}

fn pending_count(directory: &Path) -> usize {
    pending(directory).map_or(0, |entries| entries.count())
}

pub(super) async fn deliver(
    directory: &Path,
    client: &RemoteBuildHttpClient,
    token: &str,
) -> io::Result<usize> {
    let mut delivered = 0;
    for entry in pending(directory)?.take(64) {
        let body = fs::read(entry.path())?;
        let response = kernal_api::rt::tokio::time::timeout(
            Duration::from_secs(3),
            client.post_stream(
                "/v1/attestations/completions",
                token,
                "application/json",
                body,
            ),
        )
        .await
        .map_err(io::Error::other)??;
        let status = response.status();
        let acknowledged = response.header(ACK_HEADER) == Some(b"1".as_slice());
        if acknowledged && matches!(status, 201 | 204 | 422) {
            if status == 422 {
                eprintln!(
                    "soldr remote: attestation stats server discarded an invalid or expired event"
                );
            }
            match fs::remove_file(entry.path()) {
                Ok(()) => (),
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => return Err(error),
            }
            delivered += 1;
        } else {
            return Err(io::Error::other(format!("attestation stats HTTP {status}")));
        }
    }
    Ok(delivered)
}
