//! `soldr-fetch` — binary resolution, toolchain catalogue lookup, and asset
//! download library.
//!
//! Exposes the `fetch` module tree (re-exported by `soldr-cli`) and re-exports
//! `soldr_core::core` at the crate root. `build.rs` compresses
//! `embed/manifest.json` into `OUT_DIR/manifest.json.zst`, which
//! `fetch::manifest_v6` embeds via `include_bytes!`.

/// Neutral host-platform facade: OS selection lives in `soldr-platform`,
/// and this crate accesses platform APIs through `crate::platform::…`.
pub(crate) use soldr_platform as platform;

pub use soldr_core::core;

pub mod fetch;

pub use kernal_api::http::Response as RemoteBuildHttpResponse;

pub use fetch::stream_download::{open_signal_websocket, SignalWebSocketTransport};
