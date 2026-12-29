//! Replaces a real `<crate>-<hash>` variant directory with its `<crate>`
//! link (soldr#5286).

use std::path::Path;

/// Typed path wrapper for a real `<crate>-<hash>` variant directory (`ST-19`).
#[derive(Clone, Copy)]
pub(super) struct VariantDirPath<'a>(&'a Path);

impl<'a> VariantDirPath<'a> {
    pub(super) fn new(path: &'a Path) -> Self {
        Self(path)
    }

    pub(super) fn as_path(self) -> &'a Path {
        self.0
    }
}

/// Typed path wrapper for the vacant destination where a parked variant
/// directory is relocated (either `<store>/shared` or `<store>/.retiring-*`)
/// (`ST-19`). Distinct from [`VariantDirPath`] so arguments cannot be swapped.
#[derive(Clone, Copy)]
pub(super) struct ParkDestinationPath<'a>(&'a Path);

impl<'a> ParkDestinationPath<'a> {
    pub(super) fn new(path: &'a Path) -> Self {
        Self(path)
    }

    pub(super) fn as_path(self) -> &'a Path {
        self.0
    }
}

/// Validated single-segment alias target name (e.g. `"shared"`), forbidding
/// path separators or traversal (`ST-19`).
#[derive(Clone, Copy)]
pub(super) struct AliasTargetName<'a>(&'a str);

impl<'a> AliasTargetName<'a> {
    pub(super) fn parse(name: &'a str) -> std::io::Result<Self> {
        if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("invalid Dylint alias target segment `{name}`"),
            ));
        }
        Ok(Self(name))
    }

    pub(super) fn as_str(self) -> &'a str {
        self.0
    }
}

/// Proof witness that `variant_path` was parked at `parked_path` and replaced
/// with an alias link (`ST-19`). Callers must either [`Self::commit`] after
/// verifying the alias or [`Self::restore`] to undo the park; swapping the two
/// paths at call sites is a compile error.
#[must_use]
pub(super) struct ParkedVariant<'a> {
    variant_path: VariantDirPath<'a>,
    parked_path: ParkDestinationPath<'a>,
}

impl<'a> ParkedVariant<'a> {
    /// Finalize the park after verifying the alias resolves cleanly.
    pub(super) fn commit(self) -> &'a Path {
        self.parked_path.as_path()
    }

    /// Undo [`park_variant`], restoring the real directory back to
    /// `variant_path`.
    pub(super) fn restore(self) {
        restore_variant_paths(self.variant_path.as_path(), self.parked_path.as_path());
    }
}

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
/// exist, and put a relative link to `alias_target` in its place. Requires a
/// live [`super::LockedIdleDir`] proving no Cargo build holds locks inside
/// `variant_path` (`ST-13`, `ST-19`).
pub(super) fn park_variant<'a>(
    variant_path: VariantDirPath<'a>,
    parked: ParkDestinationPath<'a>,
    alias_target: AliasTargetName<'_>,
    _idle: &super::LockedIdleDir<'_>,
) -> std::io::Result<ParkedVariant<'a>> {
    park_with_exchange(
        variant_path,
        parked,
        alias_target,
        crate::platform::fs::links::exchange,
    )
}

fn park_with_exchange<'a>(
    variant_path: VariantDirPath<'a>,
    parked: ParkDestinationPath<'a>,
    alias_target: AliasTargetName<'_>,
    exchange: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> std::io::Result<ParkedVariant<'a>> {
    let variant = variant_path.as_path();
    let dest = parked.as_path();
    let target = alias_target.as_str();
    crate::platform::fs::links::create(target, dest, true)?;
    step();
    match exchange(dest, variant) {
        Ok(()) => {
            step();
            return Ok(ParkedVariant {
                variant_path,
                parked_path: parked,
            });
        }
        Err(error) => {
            crate::platform::fs::links::remove(dest)?;
            if error.kind() != std::io::ErrorKind::Unsupported {
                return Err(error);
            }
        }
    }
    std::fs::rename(variant, dest)?;
    step();
    if let Err(error) = crate::platform::fs::links::create(target, variant, true) {
        let _ = std::fs::rename(dest, variant);
        return Err(error);
    }
    step();
    Ok(ParkedVariant {
        variant_path,
        parked_path: parked,
    })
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
    let alias = AliasTargetName::parse("lib").unwrap();
    let migrate = |kind: ErrorKind| {
        park_with_exchange(
            VariantDirPath::new(&variant),
            ParkDestinationPath::new(&parked),
            alias,
            |_, _| Err(kind.into()),
        )
    };
    let error = migrate(ErrorKind::PermissionDenied).err().unwrap();
    assert_eq!(error.kind(), ErrorKind::PermissionDenied);
    assert!(std::fs::symlink_metadata(&variant).unwrap().is_dir());
    assert!(std::fs::symlink_metadata(&parked).is_err());
    let parked_proof = migrate(ErrorKind::Unsupported).unwrap();
    assert_eq!(
        variant.canonicalize().unwrap(),
        parked_proof.commit().canonicalize().unwrap()
    );
}

fn restore_variant_paths(variant_path: &Path, parked: &Path) {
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
