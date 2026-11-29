//! Shared Tokio runtime, futures utilities, and byte buffers.
//!
//! Enable `rt-test-util` when tests need Tokio's simulated clock.

#![allow(unknown_lints)]
#![allow(
    kernal_api_boundary,
    reason = "runtime interoperability is the purpose of this opt-in module"
)]
pub use {bytes, futures_util, tokio};
