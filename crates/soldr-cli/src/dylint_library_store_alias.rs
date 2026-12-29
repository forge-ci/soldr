//! Variant target directory aliasing, legacy promotion/retirement, and
//! non-aliased store target reconciliation for [`super`] (soldr#5202, #5767).

use std::path::{Path, PathBuf};

use super::{freshness, gc, handoff, swap, SHARED_TARGET_DIR};

static RETIRING_VARIANT_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(super) fn alias_variant_target_dir(
    paths: &crate::core::SoldrPaths,
    raw_target: &str,
    args: &[String],
    locked_stores: &mut Vec<PathBuf>,
    store_locks: &mut Vec<gc::LockFile>,
) -> Option<(String, Option<freshness::PendingFreshnessStamp>)> {
    let target_path = Path::new(raw_target);
    let entry_name = target_path.file_name()?.to_str()?;
    let crate_name = crate::cache_lib::dylint_libraries_gc::variant_crate_name(entry_name)?;
    let parent = target_path.parent()?;
    let canonical_parent = parent.canonicalize().ok()?;
    let canonical_store_root = paths
        .root
        .join("dylint")
        .join("libraries")
        .canonicalize()
        .ok()?;
    if canonical_parent.parent() != Some(canonical_store_root.as_path())
        || !canonical_parent.join(".soldr-libraries").is_dir()
    {
        return None;
    }

    let already_locked = locked_stores.contains(&canonical_parent)
        || handoff::parent_holds_exclusive_store_lock(&canonical_parent);
    let acquired_lock = if already_locked {
        None
    } else {
        Some(gc::lock_key(&canonical_parent).ok()?)
    };

    let variant_path = canonical_parent.join(entry_name);
    let canonical_dir = canonical_parent.join(SHARED_TARGET_DIR);
    if !sanitize_canonical_dir(&canonical_parent, &canonical_dir) {
        return None;
    }

    let aliased = match std::fs::symlink_metadata(&variant_path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => create_variant_alias(
            &canonical_parent,
            &variant_path,
            &canonical_dir,
            SHARED_TARGET_DIR,
        ),
        Ok(meta) if crate::platform::fs::links::is_link_or_reparse(&meta) => {
            verify_existing_variant_alias(
                &canonical_parent,
                &variant_path,
                &canonical_dir,
                crate_name,
            )
        }
        Ok(meta) if meta.is_dir() => migrate_real_variant_dir(
            &canonical_parent,
            &variant_path,
            &canonical_dir,
            entry_name,
            SHARED_TARGET_DIR,
        ),
        Ok(_) | Err(_) => None,
    }?;
    let (_, stamp) = freshness::reconcile_nested_build(Path::new(&aliased), args);
    if let Some(lock) = acquired_lock {
        locked_stores.push(canonical_parent);
        store_locks.push(lock);
    }
    Some((aliased, stamp))
}

/// Reconcile a non-variant target dir inside a closure store (such as
/// `<store>/shared`, `<store>/<crate>`, or legacy `<store>/<channel>-<host>`)
/// so nested builds acquire the per-store lock and commit post-build
/// `.soldr-source-digest-<pkg>` stamps (LINT-06 / soldr#5767).
pub(super) fn reconcile_non_aliased_store_target_dir(
    paths: &crate::core::SoldrPaths,
    raw_target: &str,
    args: &[String],
    locked_stores: &mut Vec<PathBuf>,
    store_locks: &mut Vec<gc::LockFile>,
) -> Option<(String, Option<freshness::PendingFreshnessStamp>)> {
    let target_path = Path::new(raw_target);
    let entry_name = target_path.file_name()?.to_str()?;
    if entry_name.starts_with('.')
        || crate::cache_lib::dylint_libraries_gc::variant_crate_name(entry_name).is_some()
    {
        return None;
    }
    let canonical_parent = target_path.parent()?.canonicalize().ok()?;
    let canonical_store_root = paths
        .root
        .join("dylint")
        .join("libraries")
        .canonicalize()
        .ok()?;
    if canonical_parent.parent() != Some(canonical_store_root.as_path())
        || !canonical_parent.join(".soldr-libraries").is_dir()
    {
        return None;
    }
    let canonical_target = canonical_parent.join(entry_name);
    match std::fs::symlink_metadata(&canonical_target) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(&canonical_target).ok()?;
        }
        Ok(meta) if meta.is_dir() && !crate::platform::fs::links::is_link_or_reparse(&meta) => {}
        Ok(_) | Err(_) => return None,
    }
    let already_locked = locked_stores.contains(&canonical_parent)
        || handoff::parent_holds_exclusive_store_lock(&canonical_parent);
    let acquired_lock = if already_locked {
        None
    } else {
        Some(gc::lock_key(&canonical_parent).ok()?)
    };
    let (_, stamp) = freshness::reconcile_nested_build(&canonical_target, args);
    if let Some(lock) = acquired_lock {
        locked_stores.push(canonical_parent);
        store_locks.push(lock);
    }
    Some((canonical_target.to_string_lossy().into_owned(), stamp))
}

/// Ensure `<closure>/<crate>` is either absent or a real directory inside
/// `canonical_parent`. Escaping symlinks (including multi-hop escaping or
/// looping chains) and non-directory files are rejected untouched. Broken or
/// strictly-internal relative symlinks whose entire chain stays inside
/// `canonical_parent` are unlinked (link-only) so the canonical directory can
/// be created cleanly.
pub(super) fn sanitize_canonical_dir(canonical_parent: &Path, canonical_dir: &Path) -> bool {
    match std::fs::symlink_metadata(canonical_dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
        Ok(meta) if meta.is_dir() && !crate::platform::fs::links::is_link_or_reparse(&meta) => true,
        Ok(meta) if crate::platform::fs::links::is_link_or_reparse(&meta) => {
            // soldr#5286: a promotion that died before its exchange leaves a
            // link to itself here.
            let self_link = std::fs::read_link(canonical_dir)
                .is_ok_and(|target| canonical_dir.file_name() == Some(target.as_os_str()));
            if !self_link && !swap::is_strictly_internal_link_chain(canonical_parent, canonical_dir)
            {
                return false;
            }
            crate::platform::fs::links::remove(canonical_dir).is_ok()
        }
        Ok(_) => false,
    }
}

fn create_variant_alias(
    canonical_parent: &Path,
    variant_path: &Path,
    canonical_dir: &Path,
    crate_name: &str,
) -> Option<String> {
    let created_canonical = !canonical_dir.exists();
    std::fs::create_dir_all(canonical_dir).ok()?;
    match crate::platform::fs::links::create(crate_name, variant_path, true) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return verify_existing_variant_alias(
                canonical_parent,
                variant_path,
                canonical_dir,
                crate_name,
            );
        }
        Err(_) => {
            if created_canonical {
                let _ = std::fs::remove_dir(canonical_dir);
            }
            return None;
        }
    }
    let resolved_canonical = canonical_dir.canonicalize().ok()?;
    if resolved_canonical.parent() != Some(canonical_parent)
        || variant_path.canonicalize().ok().as_ref() != Some(&resolved_canonical)
    {
        let _ = crate::platform::fs::links::remove(variant_path);
        if created_canonical {
            let _ = std::fs::remove_dir(canonical_dir);
        }
        return None;
    }
    Some(resolved_canonical.to_string_lossy().into_owned())
}

fn migrate_real_variant_dir(
    canonical_parent: &Path,
    variant_path: &Path,
    canonical_dir: &Path,
    entry_name: &str,
    crate_name: &str,
) -> Option<String> {
    if !matches!(
        crate::cache_lib::cargo_lock::probe(variant_path),
        Ok(crate::cache_lib::cargo_lock::CargoLockProbe::Idle(_))
    ) {
        return None;
    }
    if !canonical_dir.exists() {
        promote_real_variant_dir(canonical_parent, variant_path, canonical_dir, crate_name)
    } else {
        retire_duplicate_real_variant_dir(
            canonical_parent,
            variant_path,
            canonical_dir,
            entry_name,
            crate_name,
        )
    }
}

fn promote_real_variant_dir(
    canonical_parent: &Path,
    variant_path: &Path,
    canonical_dir: &Path,
    crate_name: &str,
) -> Option<String> {
    swap::park_variant(variant_path, canonical_dir, crate_name).ok()?;
    let resolved_canonical = canonical_dir.canonicalize().ok();
    let valid = resolved_canonical.as_ref().is_some_and(|resolved| {
        resolved.parent() == Some(canonical_parent)
            && variant_path.canonicalize().ok().as_ref() == Some(resolved)
    });
    if !valid {
        swap::restore_variant(variant_path, canonical_dir);
        return None;
    }
    scrub_promoted_build_script_fingerprints(canonical_dir);
    resolved_canonical.map(|resolved| resolved.to_string_lossy().into_owned())
}

fn retire_duplicate_real_variant_dir(
    canonical_parent: &Path,
    variant_path: &Path,
    canonical_dir: &Path,
    entry_name: &str,
    crate_name: &str,
) -> Option<String> {
    if !matches!(
        crate::cache_lib::cargo_lock::probe(canonical_dir),
        Ok(crate::cache_lib::cargo_lock::CargoLockProbe::Idle(_))
    ) {
        return None;
    }
    let nonce = RETIRING_VARIANT_NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let retired = canonical_parent.join(format!(
        "{}{entry_name}-{}-{nonce}",
        crate::cache_lib::dylint_libraries_gc::RETIRING_VARIANT_PREFIX,
        std::process::id(),
    ));
    swap::park_variant(variant_path, &retired, crate_name).ok()?;
    let resolved_canonical = canonical_dir.canonicalize().ok();
    let valid = resolved_canonical.as_ref().is_some_and(|resolved| {
        resolved.parent() == Some(canonical_parent)
            && variant_path.canonicalize().ok().as_ref() == Some(resolved)
    });
    if !valid {
        swap::restore_variant(variant_path, &retired);
        return None;
    }
    let _ = crate::cache_lib::artifact_lease::remove_dir_all_exclusive(&retired);
    resolved_canonical.map(|resolved| resolved.to_string_lossy().into_owned())
}

/// Remove `run-build-script-*` fingerprint entries from a promoted build tree
/// (both legacy `.fingerprint/<pkg>/` and Cargo `build-dir-new-layout`
/// `build/<pkg>/<hash>/fingerprint/`) so Cargo re-executes build scripts
/// against the new canonical target path instead of reusing cached absolute
/// donor paths (mirrors `dylint_library_store_seed`). Never follows symlinks
/// or NTFS reparse points.
fn scrub_promoted_build_script_fingerprints(canonical_dir: &Path) {
    let release_dir = canonical_dir.join("release");
    if !freshness::is_real_dir(&release_dir) {
        return;
    }
    let fingerprint_root = release_dir.join(".fingerprint");
    if freshness::is_real_dir(&fingerprint_root) {
        if let Ok(packages) = std::fs::read_dir(&fingerprint_root) {
            for pkg in packages.flatten() {
                let pkg_path = pkg.path();
                if freshness::is_real_dir(&pkg_path) {
                    scrub_run_build_script_entries(&pkg_path);
                }
            }
        }
    }
    let build_root = release_dir.join("build");
    if freshness::is_real_dir(&build_root) {
        if let Ok(packages) = std::fs::read_dir(&build_root) {
            for pkg in packages.flatten() {
                let pkg_path = pkg.path();
                if !freshness::is_real_dir(&pkg_path) {
                    continue;
                }
                let Ok(units) = std::fs::read_dir(&pkg_path) else {
                    continue;
                };
                for unit in units.flatten() {
                    let fp_dir = unit.path().join("fingerprint");
                    if freshness::is_real_dir(&fp_dir) {
                        scrub_run_build_script_entries(&fp_dir);
                    }
                }
            }
        }
    }
}

fn scrub_run_build_script_entries(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("run-build-script-"))
        {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            let _ = if crate::platform::fs::links::is_link_or_reparse(&meta) {
                crate::platform::fs::links::remove(&path)
            } else if meta.is_dir() {
                crate::cache_lib::artifact_lease::remove_dir_all_exclusive(&path)
            } else {
                std::fs::remove_file(&path)
            };
        }
    }
}

fn verify_existing_variant_alias(
    canonical_parent: &Path,
    variant_path: &Path,
    canonical_dir: &Path,
    crate_name: &str,
) -> Option<String> {
    let meta = std::fs::symlink_metadata(variant_path).ok()?;
    if !crate::platform::fs::links::is_link_or_reparse(&meta) {
        return None;
    }
    let link_target = std::fs::read_link(variant_path).ok();
    // Upgrade legacy per-crate aliases (`<crate>-<hash> -> <crate>`) onto the
    // shared closure target directory (`shared`, LINT-04 / soldr#5767).
    if link_target.as_deref() == Some(Path::new(crate_name)) && crate_name != SHARED_TARGET_DIR {
        std::fs::create_dir_all(canonical_dir).ok()?;
        crate::platform::fs::links::replace(SHARED_TARGET_DIR, variant_path, true).ok()?;
    } else if link_target.as_deref() == Some(Path::new(SHARED_TARGET_DIR))
        && !canonical_dir.is_dir()
    {
        std::fs::create_dir_all(canonical_dir).ok()?;
    }
    let canonical_meta = std::fs::symlink_metadata(canonical_dir).ok()?;
    if !canonical_meta.is_dir() || crate::platform::fs::links::is_link_or_reparse(&canonical_meta) {
        return None;
    }
    let resolved_canonical = canonical_dir.canonicalize().ok()?;
    if resolved_canonical.parent() == Some(canonical_parent)
        && variant_path.canonicalize().ok().as_ref() == Some(&resolved_canonical)
    {
        Some(resolved_canonical.to_string_lossy().into_owned())
    } else {
        None
    }
}
