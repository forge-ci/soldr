//! Single outer Tokio runtime boundary for synchronous `soldr-cli` entrypoints
//! (`soldr#5548`, `forge-ci/ci.yml#737`).
//!
//! Async tool clients (`soldr_core::core::tools::*`) never construct a runtime
//! or block internally. Synchronous CLI commands that have not yet moved
//! `main` into an async entrypoint share this single lazy outer runtime instead
//! of building a runtime per operation, and refuse nested entry from inside an
//! already-active Tokio runtime.

use std::future::Future;
use std::sync::OnceLock;
use std::time::Duration;

use kernal_api::rt::tokio::runtime::{Builder, Handle, Runtime};

use crate::platform::wait::{self, WaitError};

static CLI_RUNTIME: OnceLock<Runtime> = OnceLock::new();

fn outer_runtime() -> &'static Runtime {
    CLI_RUNTIME.get_or_init(|| {
        Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("soldr-cli-outer-rt")
            .enable_all()
            .build()
            .unwrap_or_else(|err| {
                panic!("soldr-cli: failed to initialize outer Tokio runtime: {err}")
            })
    })
}

/// Drive an async operation from a synchronous CLI entrypoint using the single
/// shared outer Tokio runtime, bounded by `bound`.
///
/// Refuses nested invocation from inside an active Tokio runtime so library
/// code can never accidentally call `block_on` on an executor thread.
pub(crate) fn drive_sync<F: Future>(future: F, bound: Duration) -> Result<F::Output, WaitError> {
    if Handle::try_current().is_ok() {
        panic!(
            "cli_runtime::drive_sync must only be called from a synchronous outer entrypoint, \
             never from inside an active Tokio runtime (await the future directly instead)"
        );
    }
    wait::block_on_for(outer_runtime(), future, bound)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drives_async_work_on_shared_outer_runtime() {
        let value = drive_sync(async { 42u32 }, Duration::from_secs(5)).expect("drive");
        assert_eq!(value, 42);
    }

    #[test]
    fn refuses_nested_entry_inside_active_runtime() {
        let rt = Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            rt.block_on(async {
                let _ = drive_sync(async { 1u32 }, Duration::from_secs(1));
            });
        }));
        assert!(
            panicked.is_err(),
            "nested drive_sync inside active runtime must panic loudly"
        );
    }
}
