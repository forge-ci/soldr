//! Bounded async-to-sync bridge for synchronous `soldr-core` helpers that
//! delegate to sealed async tool clients (`soldr#5729`).
//!
//! Lives outside `core/tools/` so tool clients remain 100% async and never
//! block or construct runtimes internally. Reuses one lazy shared Tokio
//! runtime process-wide and safely bridges callers invoked either outside
//! Tokio or synchronously beneath an active Tokio runtime without panicking on
//! nested `block_on`.

use std::future::Future;
use std::sync::OnceLock;
use std::time::Duration;

use kernal_api::rt::tokio::runtime::{Builder, Handle, Runtime};

use crate::platform::wait::{self, WaitError};

static CORE_TOOL_RUNTIME: OnceLock<Runtime> = OnceLock::new();

fn shared_runtime() -> &'static Runtime {
    CORE_TOOL_RUNTIME.get_or_init(|| {
        Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("soldr-core-tool-rt")
            .enable_all()
            .build()
            .unwrap_or_else(|err| {
                panic!("soldr-core: failed to initialize shared tool Tokio runtime: {err}")
            })
    })
}

pub(crate) fn drive_sync_tool<F>(future: F, bound: Duration) -> Result<F::Output, WaitError>
where
    F: Future + Send,
    F::Output: Send,
{
    if Handle::try_current().is_err() {
        return wait::block_on_for(shared_runtime(), future, bound);
    }
    std::thread::scope(|scope| {
        scope
            .spawn(move || wait::block_on_for(shared_runtime(), future, bound))
            .join()
            .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
    })
}
