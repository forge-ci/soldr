//! Replaces a real `<crate>-<hash>` variant directory with its `<crate>`
//! link (soldr#5286).

use std::path::Path;

#[cfg(test)]
thread_local! {
    pub(super) static STEP_HOOK: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs after every filesystem step, so a test can read the entry there.
fn step() {
    #[cfg(test)]
    STEP_HOOK.with(|hook| {
        if let Some(hook) = hook.borrow().as_ref() {
            hook();
        }
    });
}

/// Move the real directory at `variant_path` to `parked`, which must not
/// exist, and put a relative link to `crate_name` in its place. The entry
/// stays present throughout: the link is staged at `parked` and the two are
/// exchanged in one operation. When `parked` is the canonical directory the
/// staged link points at itself until the exchange. Where the filesystem
/// cannot exchange, the two-step move leaves a short gap.
pub(super) fn park_variant(
    variant_path: &Path,
    parked: &Path,
    crate_name: &str,
) -> std::io::Result<()> {
    crate::platform::fs::links::create(crate_name, parked, true)?;
    step();
    if crate::platform::fs::links::exchange(parked, variant_path).is_ok() {
        step();
        return Ok(());
    }
    crate::platform::fs::links::remove(parked)?;
    std::fs::rename(variant_path, parked)?;
    step();
    if let Err(error) = crate::platform::fs::links::create(crate_name, variant_path, true) {
        let _ = std::fs::rename(parked, variant_path);
        return Err(error);
    }
    step();
    Ok(())
}

/// Undo [`park_variant`].
pub(super) fn restore_variant(variant_path: &Path, parked: &Path) {
    if crate::platform::fs::links::exchange(parked, variant_path).is_ok() {
        let _ = crate::platform::fs::links::remove(parked);
        return;
    }
    let _ = crate::platform::fs::links::remove(variant_path);
    let _ = std::fs::rename(parked, variant_path);
}
