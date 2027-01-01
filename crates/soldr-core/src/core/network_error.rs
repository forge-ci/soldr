//! Typed network failures (soldr#6008).
//!
//! Retry decisions read [`NetworkError::is_retryable`], which comes from the
//! transport's error type or the HTTP status. The message is only for people.
//! The kinds match `NetworkFailureKind` in `.github/scripts/network_client.py`;
//! `tests/test_network_client.py` compares them.

use std::fmt;
use std::time::Duration;

use super::SoldrError;

/// What went wrong on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NetworkFailureKind {
    Reset,
    Refused,
    Timeout,
    Dns,
    Tls,
    TruncatedBody,
    RateLimited,
    ServerError,
    ClientError,
    Other,
}

impl NetworkFailureKind {
    /// The name used in logs, the same one the Python client logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Reset => "reset",
            Self::Refused => "refused",
            Self::Timeout => "timeout",
            Self::Dns => "dns",
            Self::Tls => "tls",
            Self::TruncatedBody => "truncated-body",
            Self::RateLimited => "rate-limited",
            Self::ServerError => "server-error",
            Self::ClientError => "client-error",
            Self::Other => "other",
        }
    }

    const fn from_status(status: u16) -> Self {
        match status {
            408 => Self::Timeout,
            429 => Self::RateLimited,
            400..=499 => Self::ClientError,
            500..=599 => Self::ServerError,
            _ => Self::Other,
        }
    }
}

impl fmt::Display for NetworkFailureKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The payload of [`SoldrError::Network`]. It displays as its message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NetworkError {
    kind: NetworkFailureKind,
    message: String,
    http_status: Option<u16>,
    retry_after: Option<Duration>,
    retryable: bool,
}

impl NetworkError {
    pub fn new(kind: NetworkFailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            http_status: None,
            retry_after: None,
            retryable: kind != NetworkFailureKind::ClientError,
        }
    }

    /// The server answered with a status the caller cannot use.
    pub fn from_status(status: u16, message: impl Into<String>) -> Self {
        let error = Self::new(NetworkFailureKind::from_status(status), message);
        Self {
            http_status: Some(status),
            // 425 Too Early asks the client to send the same request later.
            retryable: error.retryable || status == 425,
            ..error
        }
    }

    /// The server refused the request because of a quota, whatever its status.
    pub fn rate_limited(status: u16, message: impl Into<String>) -> Self {
        Self {
            http_status: Some(status),
            ..Self::new(NetworkFailureKind::RateLimited, message)
        }
    }

    /// The peer's certificate was rejected. Another attempt meets the same one.
    pub fn certificate_rejected(message: impl Into<String>) -> Self {
        Self {
            retryable: false,
            ..Self::new(NetworkFailureKind::Tls, message)
        }
    }

    #[must_use]
    pub fn with_retry_after(self, retry_after: Option<Duration>) -> Self {
        Self {
            retry_after,
            ..self
        }
    }

    /// Reword the message and keep everything a retry decision reads.
    #[must_use]
    pub fn map_message(self, reword: impl FnOnce(String) -> String) -> Self {
        Self {
            message: reword(self.message),
            ..self
        }
    }

    pub const fn kind(&self) -> NetworkFailureKind {
        self.kind
    }

    pub const fn http_status(&self) -> Option<u16> {
        self.http_status
    }

    /// How long the server asked the client to wait.
    pub const fn retry_after(&self) -> Option<Duration> {
        self.retry_after
    }

    /// Whether the same request might succeed if it is sent again.
    pub const fn is_retryable(&self) -> bool {
        self.retryable
    }
}

impl fmt::Display for NetworkError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl From<NetworkError> for SoldrError {
    fn from(error: NetworkError) -> Self {
        Self::Network(error)
    }
}

impl SoldrError {
    pub fn network(kind: NetworkFailureKind, message: impl Into<String>) -> Self {
        NetworkError::new(kind, message).into()
    }

    pub fn network_timeout(message: impl Into<String>) -> Self {
        Self::network(NetworkFailureKind::Timeout, message)
    }

    pub fn network_status(status: u16, message: impl Into<String>) -> Self {
        NetworkError::from_status(status, message).into()
    }

    /// The network failure behind this error, if it is one.
    pub const fn as_network(&self) -> Option<&NetworkError> {
        if let Self::Network(error) = self {
            Some(error)
        } else {
            None
        }
    }

    /// Reword a network failure. Any other error is returned unchanged.
    #[must_use]
    pub fn map_network_message(self, reword: impl FnOnce(String) -> String) -> Self {
        if let Self::Network(error) = self {
            error.map_message(reword).into()
        } else {
            self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_decides_the_kind_and_the_retry() {
        for (status, kind, retryable) in [
            (302, NetworkFailureKind::Other, true),
            (401, NetworkFailureKind::ClientError, false),
            (404, NetworkFailureKind::ClientError, false),
            (408, NetworkFailureKind::Timeout, true),
            (425, NetworkFailureKind::ClientError, true),
            (429, NetworkFailureKind::RateLimited, true),
            (503, NetworkFailureKind::ServerError, true),
        ] {
            let error = NetworkError::from_status(status, "answer");
            assert_eq!(error.kind(), kind, "HTTP {status}");
            assert_eq!(error.is_retryable(), retryable, "HTTP {status}");
            assert_eq!(error.http_status(), Some(status));
        }
    }

    #[test]
    fn a_rejected_certificate_is_tls_and_is_not_retried() {
        let error = NetworkError::certificate_rejected("bad certificate");
        assert_eq!(error.kind(), NetworkFailureKind::Tls);
        assert!(!error.is_retryable());
        assert!(NetworkError::new(NetworkFailureKind::Tls, "alert").is_retryable());
    }

    #[test]
    fn rewording_keeps_what_a_retry_decision_reads() {
        let error = SoldrError::from(
            NetworkError::from_status(503, "busy").with_retry_after(Some(Duration::from_secs(7))),
        )
        .map_network_message(|message| format!("lookup: {message}"));
        assert_eq!(error.to_string(), "network error: lookup: busy");
        let network = error.as_network().expect("still a network error");
        assert_eq!(network.http_status(), Some(503));
        assert_eq!(network.retry_after(), Some(Duration::from_secs(7)));
    }
}
