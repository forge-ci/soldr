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

enum LinkWalkSegment {
    Normal(std::ffi::OsString),
    Parent,
}

/// Walk `start_link` component-by-component under `canonical_parent` with a
/// bounded hop cap. Returns `true` only when every resolved hop is relative,
/// stays inside `canonical_parent`, avoids non-`NotFound` metadata errors, and
/// terminates within the hop limit.
pub(super) fn is_strictly_internal_link_chain(canonical_parent: &Path, start_link: &Path) -> bool {
    const MAX_HOPS: usize = 16;
    let Ok(initial_rel) = start_link.strip_prefix(canonical_parent) else {
        return false;
    };
    let mut pending = std::collections::VecDeque::new();
    for component in initial_rel.components() {
        match component {
            std::path::Component::Normal(part) => {
                pending.push_back(LinkWalkSegment::Normal(part.to_os_string()));
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => return false,
        }
    }
    if pending.is_empty() {
        return false;
    }

    let mut resolved_parts: Vec<std::ffi::OsString> = Vec::new();
    let mut missing_depth = 0usize;
    let mut hops = 0usize;

    while let Some(segment) = pending.pop_front() {
        match segment {
            LinkWalkSegment::Parent => {
                if resolved_parts.pop().is_none() {
                    return false;
                }
                missing_depth = missing_depth.saturating_sub(1);
            }
            LinkWalkSegment::Normal(part) => {
                resolved_parts.push(part);
                if missing_depth > 0 {
                    missing_depth += 1;
                    continue;
                }
                let mut current = canonical_parent.to_path_buf();
                for segment in &resolved_parts {
                    current.push(segment);
                }
                match std::fs::symlink_metadata(&current) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        missing_depth = 1;
                    }
                    Err(_) => return false,
                    Ok(meta) if crate::platform::fs::links::is_link_or_reparse(&meta) => {
                        hops += 1;
                        if hops > MAX_HOPS {
                            return false;
                        }
                        let Ok(raw_target) = std::fs::read_link(&current) else {
                            return false;
                        };
                        resolved_parts.pop();
                        let mut target_segments = Vec::new();
                        for component in raw_target.components() {
                            match component {
                                std::path::Component::Normal(part) => {
                                    target_segments
                                        .push(LinkWalkSegment::Normal(part.to_os_string()));
                                }
                                std::path::Component::CurDir => {}
                                std::path::Component::ParentDir => {
                                    target_segments.push(LinkWalkSegment::Parent);
                                }
                                std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                                    return false
                                }
                            }
                        }
                        for next in target_segments.into_iter().rev() {
                            pending.push_front(next);
                        }
                    }
                    Ok(_) => {}
                }
            }
        }
    }
    true
}
