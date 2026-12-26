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
    park_with_exchange(
        variant_path,
        parked,
        crate_name,
        crate::platform::fs::links::exchange,
    )
}

fn park_with_exchange(
    variant_path: &Path,
    parked: &Path,
    crate_name: &str,
    exchange: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    crate::platform::fs::links::create(crate_name, parked, true)?;
    step();
    match exchange(parked, variant_path) {
        Ok(()) => {
            step();
            return Ok(());
        }
        Err(error) => {
            crate::platform::fs::links::remove(parked)?;
            if error.kind() != std::io::ErrorKind::Unsupported {
                return Err(error);
            }
        }
    }
    std::fs::rename(variant_path, parked)?;
    step();
    if let Err(error) = crate::platform::fs::links::create(crate_name, variant_path, true) {
        let _ = std::fs::rename(parked, variant_path);
        return Err(error);
    }
    step();
    Ok(())
}

#[test]
fn only_unsupported_exchange_falls_back_to_rename() {
    use std::io::ErrorKind;
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let variant = tmp.path().join("lib-hash");
    let parked = tmp.path().join("lib");
    std::fs::create_dir_all(&variant).unwrap();
    if crate::platform::fs::links::create("lib-hash", &parked, true).is_err() {
        return;
    }
    crate::platform::fs::links::remove(&parked).unwrap();
    let migrate =
        |kind: ErrorKind| park_with_exchange(&variant, &parked, "lib", |_, _| Err(kind.into()));
    let error = migrate(ErrorKind::PermissionDenied).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::PermissionDenied);
    assert!(std::fs::symlink_metadata(&variant).unwrap().is_dir());
    assert!(std::fs::symlink_metadata(&parked).is_err());
    migrate(ErrorKind::Unsupported).unwrap();
    assert_eq!(
        variant.canonicalize().unwrap(),
        parked.canonicalize().unwrap()
    );
}

/// Undo [`park_variant`].
pub(super) fn restore_variant(variant_path: &Path, parked: &Path) {
    match crate::platform::fs::links::exchange(parked, variant_path) {
        Ok(()) => {
            let _ = crate::platform::fs::links::remove(parked);
        }
        Err(error) if error.kind() == std::io::ErrorKind::Unsupported => {
            let _ = crate::platform::fs::links::remove(variant_path);
            let _ = std::fs::rename(parked, variant_path);
        }
        Err(error) => eprintln!(
            "soldr: could not restore {}: {error}",
            variant_path.display()
        ),
    }
}
