//! HTTP for `soldr cache snapshot --remote` (soldr#4708, soldr#6008).
//!
//! One bounded client with optional bearer authentication. Every failed attempt
//! is logged with its kind, host and attempt number. A log line or an error
//! never holds the token, the URL's query or its user information.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::core::{NetworkFailureKind, SoldrError};
use kernal_api::http::{Client, Limits, Method, Request, Response};

use super::network_failure::from_http;
use super::stream_download::safe_asset_url;

/// Default attempts for one snapshot request.
pub const DEFAULT_REMOTE_MAX_ATTEMPTS: usize = 4;
/// Default pause before the second attempt. It doubles after each failure.
pub const DEFAULT_REMOTE_BASE_DELAY: Duration = Duration::from_millis(100);

/// Largest archive that a snapshot request may send or receive.
const MAX_ARCHIVE_BYTES: usize = 512 * 1024 * 1024;

/// How often one snapshot request is sent, and how long it waits in between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    pub max_attempts: usize,
    pub base_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: DEFAULT_REMOTE_MAX_ATTEMPTS,
            base_delay: DEFAULT_REMOTE_BASE_DELAY,
        }
    }
}

impl RetryPolicy {
    fn delay_after(self, failed: usize) -> Duration {
        let doublings = failed.saturating_sub(1).min(4);
        self.base_delay.saturating_mul(1 << doublings)
    }
}

type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// Client for one snapshot mirror.
pub struct SnapshotHttp {
    client: Client,
    authorization: Option<String>,
    retry: RetryPolicy,
    log: Log,
}

impl SnapshotHttp {
    /// `authorization` is the complete header value, for example `Bearer ...`.
    pub fn new(authorization: Option<String>, retry: RetryPolicy) -> Result<Self, SoldrError> {
        super::net_guard::ensure_network_allowed("a remote cache snapshot")?;
        let client = Client::new(Limits {
            max_request_bytes: MAX_ARCHIVE_BYTES,
            max_body_bytes: MAX_ARCHIVE_BYTES as u64,
            total_timeout: Duration::from_secs(300),
            ..Limits::default()
        })
        .map_err(|error| from_http(&error, format!("create HTTP client: {error}")))?;
        Ok(Self {
            client,
            authorization,
            retry,
            log: Arc::new(|line| {
                if !crate::core::quiet::diagnostics_suppressed() {
                    eprintln!("soldr: {line}");
                }
            }),
        })
    }

    /// Send `body` and require a 2xx answer.
    ///
    /// A failed attempt is sent again although this is a POST, so call it only
    /// where the server ends up in the same state after a repeat.
    pub async fn post_repeatable(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Result<(), SoldrError> {
        self.with_attempts(Method::Post, url, |url| async move {
            let response = self.send(Method::Post, url, headers, body).await?;
            accept(&response, "POST", url)
        })
        .await
    }

    /// Fetch a body, or `None` when the server answers 404.
    pub async fn get_optional(&self, url: &str) -> Result<Option<Vec<u8>>, SoldrError> {
        self.with_attempts(Method::Get, url, |url| async move {
            let response = self.send(Method::Get, url, &[], &[]).await?;
            if response.status() == 404 {
                return Ok(None);
            }
            accept(&response, "GET", url)?;
            let body = response.into_bytes().await.map_err(|error| {
                let safe_url = safe_asset_url(url);
                from_http(&error, format!("read body from {safe_url} failed: {error}"))
            })?;
            Ok(Some(body))
        })
        .await
    }

    async fn send(
        &self,
        method: Method,
        url: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Result<Response, SoldrError> {
        let mut headers = headers.to_vec();
        if let Some(authorization) = &self.authorization {
            headers.push(("authorization", authorization));
        }
        let request = Request {
            method,
            url,
            headers: &headers,
            body,
        };
        self.client.execute(request).await.map_err(|error| {
            let (verb, safe_url) = (verb(method), safe_asset_url(url));
            from_http(&error, format!("{verb} {safe_url} failed: {error}"))
        })
    }

    async fn with_attempts<'url, T, F, Fut>(
        &self,
        method: Method,
        url: &'url str,
        send: F,
    ) -> Result<T, SoldrError>
    where
        F: Fn(&'url str) -> Fut,
        Fut: Future<Output = Result<T, SoldrError>>,
    {
        let limit = self.retry.max_attempts.max(1);
        let started = Instant::now();
        let mut causes = Vec::new();
        loop {
            let error = match send(url).await {
                Ok(value) => return Ok(value),
                Err(error) => error,
            };
            let Some(failure) = error.as_network() else {
                return Err(error);
            };
            let cause = describe(failure.kind(), failure.http_status());
            let retryable = failure.is_retryable();
            causes.push(cause.clone());
            let attempt = causes.len();
            let pause = (retryable && attempt < limit).then(|| self.retry.delay_after(attempt));
            let next = pause.map_or("giving up".into(), |pause| format!("retrying in {pause:?}"));
            (self.log)(&format!(
                "network: {} {} failed: {cause} attempt={attempt}/{limit} elapsed={:.1}s; {next}",
                verb(method),
                safe_asset_url(url),
                started.elapsed().as_secs_f64(),
            ));
            let Some(pause) = pause else {
                return Err(gave_up(error, &causes));
            };
            kernal_api::rt::tokio::time::sleep(pause).await;
        }
    }
}

fn accept(response: &Response, verb: &str, url: &str) -> Result<(), SoldrError> {
    let status = response.status();
    if (200..300).contains(&status) {
        return Ok(());
    }
    let safe_url = safe_asset_url(url);
    Err(SoldrError::network_status(
        status,
        format!("{verb} {safe_url} returned HTTP {status}"),
    ))
}

fn gave_up(error: SoldrError, causes: &[String]) -> SoldrError {
    if causes.len() < 2 {
        return error;
    }
    error.map_network_message(|message| {
        format!(
            "{message} (gave up after {} attempts: {})",
            causes.len(),
            causes.join(", ")
        )
    })
}

fn describe(kind: NetworkFailureKind, status: Option<u16>) -> String {
    match status {
        Some(status) => format!("kind={kind} (HTTP {status})"),
        None => format!("kind={kind}"),
    }
}

const fn verb(method: Method) -> &'static str {
    match method {
        Method::Get => "GET",
        Method::Head => "HEAD",
        Method::Post => "POST",
    }
}

#[cfg(test)]
#[path = "snapshot_transfer_tests.rs"]
mod tests;
