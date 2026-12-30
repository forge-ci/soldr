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
#[cfg(test)]
pub(crate) fn drive_sync<F: Future>(future: F, bound: Duration) -> Result<F::Output, WaitError> {
    if Handle::try_current().is_ok() {
        panic!(
            "cli_runtime::drive_sync must only be called from a synchronous outer entrypoint, \
             never from inside an active Tokio runtime (await the future directly instead)"
        );
    }
    wait::block_on_for(outer_runtime(), future, bound)
}

pub(crate) fn wait_err(context: &str, err: WaitError) -> crate::core::SoldrError {
    crate::core::SoldrError::CommandWait {
        context: context.to_owned(),
        source: std::io::Error::other(err.to_string()),
    }
}

pub(crate) fn rustup_err(
    context: &str,
    err: crate::core::tools::rustup::RustupError,
) -> crate::core::SoldrError {
    match err {
        crate::core::tools::rustup::RustupError::Run(run_err) => run_err,
        other @ (crate::core::tools::rustup::RustupError::InvalidInput(_)
        | crate::core::tools::rustup::RustupError::InvalidOutput
        | crate::core::tools::rustup::RustupError::Exit { .. }) => {
            crate::core::SoldrError::CommandFailed {
                message: format!("{context}: {other}"),
            }
        }
    }
}

pub(crate) fn cargo_err(
    context: &str,
    err: crate::core::tools::cargo::CargoToolError,
) -> crate::core::SoldrError {
    match err {
        crate::core::tools::cargo::CargoToolError::Run(run_err) => run_err,
        other @ (crate::core::tools::cargo::CargoToolError::Exit { .. }
        | crate::core::tools::cargo::CargoToolError::MalformedMetadata(_)
        | crate::core::tools::cargo::CargoToolError::InvalidOutput(_)) => {
            crate::core::SoldrError::CommandFailed {
                message: format!("{context}: {other}"),
            }
        }
    }
}

pub(crate) fn rustc_err(
    context: &str,
    err: crate::core::tools::rustc::RustcError,
) -> crate::core::SoldrError {
    match err {
        crate::core::tools::rustc::RustcError::Run(run_err) => run_err,
        other @ (crate::core::tools::rustc::RustcError::InvalidOutput(_)
        | crate::core::tools::rustc::RustcError::Exit { .. }) => {
            crate::core::SoldrError::CommandFailed {
                message: format!("{context}: {other}"),
            }
        }
    }
}

pub(crate) fn rustup_client<'a>(
    rustup: &'a std::path::Path,
    overlay: &'a crate::core::tools::ToolEnvOverlay,
    deadline: crate::core::tools::rustup::RustupDeadline,
) -> crate::core::tools::rustup::Rustup<'a> {
    crate::core::tools::rustup::Rustup::with_options(crate::core::tools::rustup::RustupOptions {
        executable: crate::core::tools::rustup::RustupExecutable::Path(rustup),
        env_overlay: Some(overlay),
        deadline,
        ..crate::core::tools::rustup::RustupOptions::default()
    })
}

pub(crate) fn drive_rustup_watched(
    rustup: &std::path::Path,
    overlay: &crate::core::tools::ToolEnvOverlay,
    guard: &crate::core::rustup_home_lock::RustupHomeGuard,
    cargo_home: Option<&std::path::Path>,
    request: crate::core::tools::rustup::MutationRequest<'_>,
    watchdog: &crate::core::tools::async_transport::StreamWatchdogConfig,
) -> Result<crate::core::tools::async_transport::WatchdogOutcome, crate::core::SoldrError> {
    let client = rustup_client(
        rustup,
        overlay,
        crate::core::tools::rustup::RustupDeadline::LongChild,
    );
    let bound = watchdog
        .watchdog
        .safety_timeout
        .saturating_add(Duration::from_secs(30));
    drive_sync_local(
        client.mutate_watched(guard, cargo_home, request, watchdog),
        bound,
    )
    .map_err(|err| wait_err(&watchdog.context, err))?
    .map_err(|err| rustup_err(&watchdog.context, err))
}

pub(crate) fn drive_rustup_isolated_watched(
    rustup: &std::path::Path,
    overlay: &crate::core::tools::ToolEnvOverlay,
    private_home: &std::path::Path,
    request: crate::core::tools::rustup::MutationRequest<'_>,
    watchdog: &crate::core::tools::async_transport::StreamWatchdogConfig,
) -> Result<crate::core::tools::async_transport::WatchdogOutcome, crate::core::SoldrError> {
    let client = rustup_client(
        rustup,
        overlay,
        crate::core::tools::rustup::RustupDeadline::LongChild,
    );
    let bound = watchdog
        .watchdog
        .safety_timeout
        .saturating_add(Duration::from_secs(30));
    drive_sync_tool(
        client.isolated_install_watched(private_home, request, watchdog),
        bound,
    )
    .map_err(|err| wait_err(&watchdog.context, err))?
    .map_err(|err| rustup_err(&watchdog.context, err))
}

pub(crate) fn drive_rustc_verbose_output(
    rustc: &std::path::Path,
    timeout: Duration,
) -> Result<std::process::Output, crate::core::SoldrError> {
    let client =
        crate::core::tools::rustc::Rustc::with_options(crate::core::tools::rustc::RustcOptions {
            executable: crate::core::tools::rustc::RustcExecutable::Path(rustc),
            deadline: crate::core::tools::rustc::RustcDeadline::Custom(timeout),
            ..crate::core::tools::rustc::RustcOptions::default()
        });
    drive_sync_tool(
        client.verbose_version_output(),
        timeout.saturating_add(Duration::from_secs(5)),
    )
    .map_err(|err| wait_err("rustc -vV", err))
    .and_then(|res| res.map_err(|err| rustc_err("rustc -vV", err)))
}

pub(crate) fn drive_rustup_passthrough_watched(
    rustup: &std::path::Path,
    overlay: &crate::core::tools::ToolEnvOverlay,
    forwarded: &[String],
    guard: Option<&crate::core::rustup_home_lock::RustupHomeGuard>,
    watchdog: &crate::core::tools::async_transport::StreamWatchdogConfig,
) -> Result<crate::core::tools::async_transport::WatchdogOutcome, crate::core::SoldrError> {
    let client = rustup_client(
        rustup,
        overlay,
        crate::core::tools::rustup::RustupDeadline::LongChild,
    );
    let bound = watchdog
        .watchdog
        .safety_timeout
        .saturating_add(Duration::from_secs(30));
    match guard {
        Some(guard) => drive_sync_local(
            client.passthrough_locked_watched(guard, forwarded, watchdog),
            bound,
        ),
        None => drive_sync_tool(client.passthrough_watched(forwarded, watchdog), bound),
    }
    .map_err(|err| wait_err(&watchdog.context, err))?
    .map_err(|err| rustup_err(&watchdog.context, err))
}

/// Drive a `Send` async tool operation from a synchronous helper that may be
/// called either from a pure-sync CLI verb or synchronously beneath an active
/// Tokio runtime (`soldr#5729`). Reuses the single shared outer runtime and
/// avoids nested `block_on` panics even under a `current_thread` runtime.
pub(crate) fn drive_sync_tool<F>(future: F, bound: Duration) -> Result<F::Output, WaitError>
where
    F: Future + Send,
    F::Output: Send,
{
    if Handle::try_current().is_err() {
        return wait::block_on_for(outer_runtime(), future, bound);
    }
    std::thread::scope(|scope| {
        scope
            .spawn(move || wait::block_on_for(outer_runtime(), future, bound))
            .join()
            .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
    })
}

/// Drive a `!Send` async tool operation (such as a locked `Rustup::mutate`
/// holding `&RustupHomeGuard`) from a synchronous helper on the current thread.
pub(crate) fn drive_sync_local<F: Future>(
    future: F,
    bound: Duration,
) -> Result<F::Output, WaitError> {
    if Handle::try_current().is_err() {
        return wait::block_on_for(outer_runtime(), future, bound);
    }
    kernal_api::rt::tokio::task::block_in_place(|| {
        wait::block_on_for(outer_runtime(), future, bound)
    })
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
