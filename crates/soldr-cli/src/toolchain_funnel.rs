//! The one place soldr takes the rustup home lock before mutating a home
//! (soldr#4835, plan soldr#4833).
//!
//! rustup does not guard a home against concurrent mutation; parallel
//! `soldr prepare --target X` processes raced in its `downloads/` and left
//! toolchains half-installed (soldr#4829). Every install, uninstall, target or
//! component change goes through one of these wrappers. Callers probe
//! readiness lock-free first and re-probe inside, so only the first of N
//! processes does the work.

use crate::core::rustup_home_lock::{with_rustup_home_lock, RustupHomeGuard};
use crate::core::SoldrError;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;

/// Run `operation` holding the lock on `home`.
pub(crate) fn with_home_lock_at<T>(
    home: &Path,
    what: &str,
    operation: impl FnOnce(&RustupHomeGuard) -> Result<T, SoldrError>,
) -> Result<T, SoldrError> {
    with_rustup_home_lock(home, what, operation)
}

/// Run `operation` holding the lock on the home a rustup child launched
/// through `apply_implicit_toolchain_homes` runs under (soldr#3051: the same
/// home the install writes to).
pub(crate) fn with_home_lock<T>(
    what: &str,
    operation: impl FnOnce(&RustupHomeGuard) -> Result<T, SoldrError>,
) -> Result<T, SoldrError> {
    let home = crate::toolchain::effective_rustup_home().ok_or_else(|| {
        SoldrError::Other(format!(
            "cannot {what}: no rustup home could be resolved to lock (set RUSTUP_HOME or HOME). \
             soldr never mutates a rustup home without its lock."
        ))
    })?;
    with_home_lock_at(&home, what, operation)
}

/// The `RUSTUP_HOME` `command` will run under: the value set on the command,
/// else the home an implicit rustup child resolves. Locking this, rather than
/// re-deriving a home, keeps the lock on the directory rustup writes to.
#[cfg(test)]
pub(crate) fn command_home(command: &std::process::Command) -> Option<PathBuf> {
    command
        .get_envs()
        .find_map(|(name, value)| {
            name.eq_ignore_ascii_case(crate::core::RUSTUP_HOME_ENV_VAR)
                .then(|| value.map(PathBuf::from))
                .flatten()
        })
        .or_else(crate::toolchain::effective_rustup_home)
}

/// Run `operation` holding the lock on the home `command` will mutate.
/// Takes the home by value so `operation` may borrow the command mutably:
/// `with_command_home_lock(command_home(&cmd), ..., |_| run(&mut cmd))`.
pub(crate) fn with_command_home_lock<T>(
    home: Option<PathBuf>,
    what: &str,
    operation: impl FnOnce(&RustupHomeGuard) -> Result<T, SoldrError>,
) -> Result<T, SoldrError> {
    match home {
        Some(home) => with_home_lock_at(&home, what, operation),
        None => with_home_lock(what, operation),
    }
}

/// Run a typed async rustup mutation under the already-held home lock,
/// acquiring external lint capacity, marking output delegated, and retrying
/// once on transient stderr errors (`soldr#4841`, `soldr#4892`, `soldr#5729`).
pub(crate) fn run_mutation_locked_watched(
    guard: &RustupHomeGuard,
    description: &str,
    mut run: impl FnMut(
        &RustupHomeGuard,
        &crate::core::tools::async_transport::StreamWatchdogConfig,
    ) -> Result<crate::core::tools::async_transport::WatchdogOutcome, SoldrError>,
) -> Result<ExitStatus, SoldrError> {
    let _capacity = crate::lint_steps::acquire_external_lint_capacity(crate::core::flag(
        crate::core::lint_priority::ENV,
    ))?;
    let watchdog =
        crate::core::tools::async_transport::StreamWatchdogConfig::forward_with_stderr_tail(
            description,
            "toolchain-prepare",
            crate::core::InstallerWatchdogConfig::from_env(
                crate::toolchain::TOOLCHAIN_COMMAND_TIMEOUT_ENV_VAR,
            ),
        );
    run_with_transient_retry(description, ExitStatus::success, || {
        crate::exit_guard::mark_spoke();
        let outcome = run(guard, &watchdog)?;
        Ok((outcome.status, outcome.stderr_tail))
    })
}

fn run_with_transient_retry<T: std::fmt::Debug>(
    description: &str,
    is_success: impl Fn(&T) -> bool,
    mut run: impl FnMut() -> Result<(T, String), SoldrError>,
) -> Result<T, SoldrError> {
    let (status, stderr) = run()?;
    if is_success(&status) || !crate::toolchain_readiness::is_transient_rustup_failure(&stderr) {
        return Ok(status);
    }
    eprintln!("soldr: {description} failed with a transient error ({status:?}); retrying once");
    let (retry_status, _) = run()?;
    Ok(retry_status)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::CommandEnvExt as _;
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn command_home_is_the_home_set_on_the_command() {
        let mut command = Command::new("rustup");
        command.env_key(crate::core::EnvKey::RustupHome, "/some/home");
        assert_eq!(command_home(&command), Some(PathBuf::from("/some/home")));
    }

    /// soldr#4836: a Dylint rustup mutation and any other rustup mutation in
    /// one home take the same lock. They used to take two different files.
    #[test]
    fn dylint_and_pinned_mutations_in_one_home_exclude_each_other() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let home = temp.path().join("rustup");
        let inside = Arc::new(AtomicUsize::new(0));
        let overlapped = Arc::new(AtomicBool::new(false));
        let enter = |inside: &AtomicUsize, overlapped: &AtomicBool| {
            if inside.fetch_add(1, Ordering::SeqCst) != 0 {
                overlapped.store(true, Ordering::SeqCst);
            }
            std::thread::sleep(Duration::from_millis(20));
            inside.fetch_sub(1, Ordering::SeqCst);
        };
        let workers: Vec<_> = (0..6)
            .map(|index| {
                let (home, inside, overlapped) = (home.clone(), inside.clone(), overlapped.clone());
                std::thread::spawn(move || {
                    if index % 2 == 0 {
                        crate::dylint_target::with_dylint_rustup_lock(&home, "dylint", |_guard| {
                            enter(&inside, &overlapped);
                            Ok(())
                        })
                    } else {
                        with_home_lock_at(&home, "pinned", |_guard| {
                            enter(&inside, &overlapped);
                            Ok(())
                        })
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap().unwrap();
        }
        assert!(!overlapped.load(Ordering::SeqCst));
    }

    #[test]
    fn run_mutation_retries_once_on_transient_rustup_stderr() {
        let mut attempts = 0usize;
        let code = run_with_transient_retry(
            "rustup target add",
            |exit: &i32| *exit == 0,
            || {
                attempts += 1;
                if attempts == 1 {
                    Ok((1, "error: could not rename downloaded file".to_string()))
                } else {
                    Ok((0, String::new()))
                }
            },
        )
        .unwrap();
        assert_eq!(code, 0);
        assert_eq!(attempts, 2);

        let mut permanent_attempts = 0usize;
        let code = run_with_transient_retry(
            "rustup target add",
            |exit: &i32| *exit == 0,
            || {
                permanent_attempts += 1;
                Ok((1, "error: unknown component 'bogus'".to_string()))
            },
        )
        .unwrap();
        assert_eq!(code, 1);
        assert_eq!(permanent_attempts, 1);
    }
}
