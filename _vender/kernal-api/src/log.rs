//! Shared tracing macros, appenders, subscribers, and Tokio Console integration.

#![allow(unknown_lints)]
#![allow(
    kernal_api_boundary,
    reason = "logging interoperability is the purpose of this opt-in module"
)]

#[cfg(feature = "log-console")]
pub use console_subscriber;
#[cfg(feature = "log-tracing")]
pub use tracing;
#[cfg(feature = "log-appender")]
pub use tracing_appender;
#[cfg(feature = "log-subscriber")]
pub use tracing_subscriber;
