//! Turns an HTTP client error into a typed network failure (soldr#6008).

use std::io;

use crate::core::{NetworkError, NetworkFailureKind, SoldrError};
use kernal_api::http::{failure_kind, FailureKind};

/// A network failure whose kind comes from the types behind `error`.
pub(crate) fn from_http(error: &io::Error, message: impl Into<String>) -> SoldrError {
    let kind = match failure_kind(error) {
        FailureKind::Reset => NetworkFailureKind::Reset,
        FailureKind::Refused => NetworkFailureKind::Refused,
        FailureKind::Timeout => NetworkFailureKind::Timeout,
        FailureKind::Dns => NetworkFailureKind::Dns,
        FailureKind::Tls => NetworkFailureKind::Tls,
        FailureKind::CertificateRejected => {
            return NetworkError::certificate_rejected(message).into();
        }
        FailureKind::TruncatedBody => NetworkFailureKind::TruncatedBody,
        FailureKind::Other => NetworkFailureKind::Other,
    };
    SoldrError::network(kind, message)
}
