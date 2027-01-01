//! Why an HTTP exchange failed, read from error types and never from messages.

use std::error::Error;
use std::io;

/// Cause of a failed request or body read. See [`failure_kind`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    /// The peer dropped the connection before it sent a response.
    Reset,
    /// The peer refused the connection.
    Refused,
    /// A connect, header, read or total deadline expired.
    Timeout,
    /// The host name did not resolve.
    Dns,
    /// The TLS exchange failed.
    Tls,
    /// The peer's certificate was rejected. Only the rustls backend reports
    /// this; the native backend reports [`Self::Tls`].
    CertificateRejected,
    /// The response body ended before it was complete.
    TruncatedBody,
    /// A local limit, an invalid request, or a cause with no type.
    Other,
}

/// Marks a name-resolution failure, which `std` reports without a kind.
#[derive(Debug)]
pub(super) struct DnsFailure(io::Error);

impl DnsFailure {
    pub(super) fn wrap(error: io::Error) -> io::Error {
        io::Error::new(error.kind(), Self(error))
    }
}

impl std::fmt::Display for DnsFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

impl Error for DnsFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.0.source()
    }
}

/// Classify an error returned by this module's client or response.
pub fn failure_kind(error: &io::Error) -> FailureKind {
    let mut walk = Walk::default();
    let mut node: &(dyn Error + 'static) = error;
    loop {
        if let Some(kind) = walk.visit(node) {
            return kind;
        }
        let Some(next) = cause(node) else {
            return walk.without_a_typed_cause();
        };
        node = next;
    }
}

/// The next error in the chain. `io::Error::source` skips the error it wraps.
fn cause<'a>(error: &'a (dyn Error + 'static)) -> Option<&'a (dyn Error + 'static)> {
    match error.downcast_ref::<io::Error>().map(io::Error::get_ref) {
        Some(Some(inner)) => Some(inner),
        Some(None) => None,
        None => error.source(),
    }
}

#[derive(Default)]
struct Walk {
    /// The failure came from sending the request, not from reading the body.
    sending: bool,
    transport: bool,
    #[cfg(feature = "http-client")]
    native_tls: bool,
}

impl Walk {
    fn visit(&mut self, error: &(dyn Error + 'static)) -> Option<FailureKind> {
        if error.is::<DnsFailure>() {
            return Some(FailureKind::Dns);
        }
        if let Some(error) = error.downcast_ref::<io::Error>() {
            return self.io_kind(error.kind());
        }
        if error.is::<hyper_util::client::legacy::Error>() {
            self.sending = true;
        }
        if let Some(error) = error.downcast_ref::<hyper::Error>() {
            self.transport = true;
            if self.sending && (error.is_incomplete_message() || error.is_canceled()) {
                return Some(FailureKind::Reset);
            }
        }
        self.tls_kind(error)
    }

    fn io_kind(&self, kind: io::ErrorKind) -> Option<FailureKind> {
        match kind {
            io::ErrorKind::TimedOut => Some(FailureKind::Timeout),
            io::ErrorKind::ConnectionRefused => Some(FailureKind::Refused),
            io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::NotConnected => Some(FailureKind::Reset),
            io::ErrorKind::UnexpectedEof if self.sending => Some(FailureKind::Reset),
            io::ErrorKind::UnexpectedEof => Some(FailureKind::TruncatedBody),
            _ => None,
        }
    }

    #[cfg(feature = "http-client")]
    fn tls_kind(&mut self, error: &(dyn Error + 'static)) -> Option<FailureKind> {
        // The native backend keeps socket failures below its own error.
        self.native_tls |= error.is::<native_tls::Error>();
        None
    }

    #[cfg(all(feature = "http-client-rustls", not(feature = "http-client")))]
    fn tls_kind(&mut self, error: &(dyn Error + 'static)) -> Option<FailureKind> {
        match error.downcast_ref::<rustls::Error>()? {
            rustls::Error::InvalidCertificate(_) => Some(FailureKind::CertificateRejected),
            _ => Some(FailureKind::Tls),
        }
    }

    fn without_a_typed_cause(&self) -> FailureKind {
        #[cfg(feature = "http-client")]
        if self.native_tls {
            return FailureKind::Tls;
        }
        // A body stream that broke without an I/O error, such as an HTTP/2 reset.
        if self.transport && !self.sending {
            return FailureKind::TruncatedBody;
        }
        FailureKind::Other
    }
}
