//! Where reclaim touches a whole directory tree. Tests observe the moment, to
//! prove the root is not held across it (soldr#5310).

use crate::cache_lib::artifact_lease::{DeleteOutcome, KeepReason};
use crate::cache_lib::target_lease::{delete_target, BuildsInRoot};
use crate::core::SoldrPaths;
use std::path::{Path, PathBuf};

/// Rename `root` to a sibling while `held` protects it, so that a soldr
/// starting there gets a fresh root and never a half-deleted one. `None` when
/// it could not be moved.
pub(super) fn move_aside<H>(root: &Path, prefix: &str, held: H) -> Option<PathBuf> {
    let name = root.file_name()?.to_string_lossy();
    let aside = root
        .parent()?
        .join(format!("{prefix}{name}-{}", std::process::id()));
    if std::fs::rename(root, &aside).is_ok() {
        drop(held);
        return Some(aside);
    }
    // Windows renames no tree with an open handle inside, the lock files
    // included. Released, whoever opens one first still blocks the rename.
    drop(held);
    let windows =
        crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows;
    (windows && std::fs::rename(root, &aside).is_ok()).then_some(aside)
}

/// A named moment between two reclaim steps.
pub(super) fn step(_name: &str) {
    #[cfg(test)]
    observe::step_reached(_name);
}

pub(super) fn remove_reclaimed_dir(path: &Path) -> std::io::Result<()> {
    touching(path);
    std::fs::remove_dir_all(path)
}

fn touching(_path: &Path) {
    #[cfg(test)]
    observe::touching(_path);
}

/// Remove a stale or pressure-GC `target/` through `delete_target`; `Err` is why
/// it was kept. `keep_because` runs under every lock, just before the rename.
pub(super) fn delete_reclaimed_target(
    paths: &SoldrPaths,
    target: &Path,
    keep_because: impl FnOnce() -> Option<&'static str>,
) -> Result<(), String> {
    // Builds that lease their targets never defer these two (soldr#4227,
    // soldr#4489).
    let outcome = delete_target(paths, target, BuildsInRoot::UndeclaredKeeps, |_| {
        Ok(match keep_because() {
            Some(why) => Some(why.to_string()),
            None => {
                touching(target);
                None
            }
        })
    });
    match outcome {
        DeleteOutcome::Deleted
        | DeleteOutcome::DeletedWithLeftover { .. }
        | DeleteOutcome::Missing => Ok(()),
        DeleteOutcome::Kept(KeepReason::Recheck(why)) => Err(why),
        DeleteOutcome::Kept(reason) => Err(reason.to_string()),
    }
}

#[cfg(test)]
pub(super) mod observe {
    use std::cell::RefCell;
    use std::path::Path;

    type Hook = Box<dyn Fn(&Path)>;

    thread_local!(static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) });

    type Step = Box<dyn FnMut(&str)>;

    thread_local!(static STEP: RefCell<Option<Step>> = const { RefCell::new(None) });

    pub(in super::super) fn step_reached(name: &str) {
        STEP.with(|step| {
            if let Some(step) = step.borrow_mut().as_mut() {
                step(name);
            }
        });
    }

    /// Run `body` with `hook` seeing each named step this thread reaches.
    pub(in super::super) fn with_steps<R>(
        hook: impl FnMut(&str) + 'static,
        body: impl FnOnce() -> R,
    ) -> R {
        STEP.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        let result = body();
        STEP.with(|slot| *slot.borrow_mut() = None);
        result
    }

    pub(in super::super) fn touching(path: &Path) {
        HOOK.with(|hook| {
            if let Some(hook) = hook.borrow().as_ref() {
                hook(path);
            }
        });
    }

    /// Run `body` with `hook` seeing each tree this thread touches.
    pub(in super::super) fn with<R>(hook: impl Fn(&Path) + 'static, body: impl FnOnce() -> R) -> R {
        HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        let result = body();
        HOOK.with(|slot| *slot.borrow_mut() = None);
        result
    }
}
