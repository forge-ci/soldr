//! Variant target directory aliasing, legacy promotion/retirement, and
//! non-aliased store target reconciliation for [`super`] (soldr#5202, #5767,
//! #5832).

use std::path::Path;

use crate::core::NormalizedPath;

use super::types::LockedIdleDir;
use super::{freshness, gc, handoff, swap, SHARED_TARGET_DIR};

static RETIRING_VARIANT_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn acquire_nested_store_write_lock_if_needed(
    canonical_parent: &NormalizedPath,
    locked_stores: &[NormalizedPath],
) -> Option<Option<freshness::NestedStoreWriteLock>> {
    if locked_stores.iter().any(|p| p == canonical_parent) {
        return Some(None);
    }
    let parent_path = canonical_parent.as_path();
    let lock = if handoff::parent_holds_exclusive_store_lock(parent_path) {
        // ADV5-04: serialize concurrent nested builds under the same parent
        // `exclusive-store` via a dedicated sub-lock that never deadlocks with
        // the parent's `ExclusiveKeyLock`.
        freshness::NestedStoreWriteLock::UnderParent(gc::lock_nested_build(parent_path).ok()?)
    } else {
        freshness::NestedStoreWriteLock::Direct(gc::lock_key(parent_path).ok()?)
    };
    Some(Some(lock))
}

fn write_proof_for<'a>(
    canonical_parent: &NormalizedPath,
    locked_stores: &[NormalizedPath],
    store_locks: &'a [freshness::NestedStoreWriteLock],
    acquired: &'a Option<freshness::NestedStoreWriteLock>,
) -> Option<freshness::StoreWriteProof<'a>> {
    if let Some(lock) = acquired.as_ref() {
        return Some(lock.as_write_proof());
    }
    locked_stores
        .iter()
        .position(|p| p == canonical_parent)
        .and_then(|pos| store_locks.get(pos))
        .map(freshness::NestedStoreWriteLock::as_write_proof)
}

pub(super) fn alias_variant_target_dir(
    paths: &crate::core::SoldrPaths,
    raw_target: &str,
    args: &[String],
    locked_stores: &mut Vec<NormalizedPath>,
    store_locks: &mut Vec<freshness::NestedStoreWriteLock>,
) -> Option<(String, Option<freshness::PendingFreshnessStamp>)> {
    let target_path = Path::new(raw_target);
    let entry_name = target_path.file_name()?.to_str()?;
    let crate_name = crate::cache_lib::dylint_libraries_gc::variant_crate_name(entry_name)?;
    let parent = target_path.parent()?;
    let canonical_parent = NormalizedPath::try_canonicalize(parent).ok()?;
    let store_root_candidate = NormalizedPath::new(&paths.root)
        .join("dylint")
        .join("libraries");
    let canonical_store_root =
        NormalizedPath::try_canonicalize(store_root_candidate.as_path()).ok()?;
    if canonical_parent.as_path().parent() != Some(canonical_store_root.as_path())
        || !canonical_parent.join(".soldr-libraries").as_path().is_dir()
    {
        return None;
    }

    // ST-14: acquire exclusive write proof BEFORE mutating aliases or dirs,
    // and only retain it in `store_locks` if aliasing actually succeeds.
    let acquired_lock =
        acquire_nested_store_write_lock_if_needed(&canonical_parent, locked_stores)?;
    let write_proof = write_proof_for(
        &canonical_parent,
        locked_stores,
        store_locks,
        &acquired_lock,
    )?;

    let variant_path = canonical_parent.join(entry_name);
    let canonical_dir = canonical_parent.join(SHARED_TARGET_DIR);
    if !sanitize_canonical_dir(
        canonical_parent.as_path(),
        canonical_dir.as_path(),
        write_proof,
    ) {
        return None;
    }

    let aliased = match std::fs::symlink_metadata(variant_path.as_path()) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => create_variant_alias(
            canonical_parent.as_path(),
            variant_path.as_path(),
            canonical_dir.as_path(),
            SHARED_TARGET_DIR,
            write_proof,
        ),
        Ok(meta) if crate::platform::fs::links::is_link_or_reparse(&meta) => {
            verify_existing_variant_alias(
                canonical_parent.as_path(),
                variant_path.as_path(),
                canonical_dir.as_path(),
                crate_name,
                write_proof,
            )
        }
        Ok(meta) if meta.is_dir() => migrate_real_variant_dir(
            canonical_parent.as_path(),
            variant_path.as_path(),
            canonical_dir.as_path(),
            entry_name,
            SHARED_TARGET_DIR,
            write_proof,
        ),
        Ok(_) | Err(_) => None,
    }?;
    let (_, stamp) = freshness::reconcile_nested_build(Path::new(&aliased), args, write_proof);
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
    locked_stores: &mut Vec<NormalizedPath>,
    store_locks: &mut Vec<freshness::NestedStoreWriteLock>,
) -> Option<(String, Option<freshness::PendingFreshnessStamp>)> {
    let target_path = Path::new(raw_target);
    let entry_name = target_path.file_name()?.to_str()?;
    if entry_name.starts_with('.')
        || crate::cache_lib::dylint_libraries_gc::variant_crate_name(entry_name).is_some()
    {
        return None;
    }
    let canonical_parent = NormalizedPath::try_canonicalize(target_path.parent()?).ok()?;
    let store_root_candidate = NormalizedPath::new(&paths.root)
        .join("dylint")
        .join("libraries");
    let canonical_store_root =
        NormalizedPath::try_canonicalize(store_root_candidate.as_path()).ok()?;
    if canonical_parent.as_path().parent() != Some(canonical_store_root.as_path())
        || !canonical_parent.join(".soldr-libraries").as_path().is_dir()
    {
        return None;
    }
    // ST-14: acquire exclusive write lock BEFORE creating `canonical_target`,
    // and retain it in `store_locks` only on success.
    let acquired_lock =
        acquire_nested_store_write_lock_if_needed(&canonical_parent, locked_stores)?;
    let write_proof = write_proof_for(
        &canonical_parent,
        locked_stores,
        store_locks,
        &acquired_lock,
    )?;
    let canonical_target = canonical_parent.join(entry_name);
    match std::fs::symlink_metadata(canonical_target.as_path()) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(canonical_target.as_path()).ok()?;
        }
        Ok(meta) if meta.is_dir() && !crate::platform::fs::links::is_link_or_reparse(&meta) => {}
        Ok(_) | Err(_) => return None,
    }
    let (_, stamp) =
        freshness::reconcile_nested_build(canonical_target.as_path(), args, write_proof);
    if let Some(lock) = acquired_lock {
        locked_stores.push(canonical_parent);
        store_locks.push(lock);
    }
    Some((
        canonical_target.as_path().to_string_lossy().into_owned(),
        stamp,
    ))
}

/// Ensure `<closure>/<crate>` is either absent or a real directory inside
/// `canonical_parent`. Escaping symlinks (including multi-hop escaping or
/// looping chains) and non-directory files are rejected untouched. Broken or
/// strictly-internal relative symlinks whose entire chain stays inside
/// `canonical_parent` are unlinked (link-only) so the canonical directory can
/// be created cleanly.
pub(super) fn sanitize_canonical_dir(
    canonical_parent: &Path,
    canonical_dir: &Path,
    _write_proof: freshness::StoreWriteProof<'_>,
) -> bool {
    match std::fs::symlink_metadata(canonical_dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
        Ok(meta) if meta.is_dir() && !crate::platform::fs::links::is_link_or_reparse(&meta) => true,
        Ok(meta) if crate::platform::fs::links::is_link_or_reparse(&meta) => {
            // soldr#5286: a promotion that died before its exchange leaves a
            // link to itself here.
            let self_link = NormalizedPath::read_link(canonical_dir).is_ok_and(|target| {
                canonical_dir.file_name() == Some(target.as_path().as_os_str())
            });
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
    write_proof: freshness::StoreWriteProof<'_>,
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
                write_proof,
            );
        }
        Err(_) => {
            if created_canonical {
                let _ = std::fs::remove_dir(canonical_dir);
            }
            return None;
        }
    }
    let resolved_canonical = NormalizedPath::try_canonicalize(canonical_dir).ok()?;
    if resolved_canonical.as_path().parent() != Some(canonical_parent)
        || NormalizedPath::try_canonicalize(variant_path).ok().as_ref() != Some(&resolved_canonical)
    {
        let _ = crate::platform::fs::links::remove(variant_path);
        if created_canonical {
            let _ = std::fs::remove_dir(canonical_dir);
        }
        return None;
    }
    Some(resolved_canonical.as_path().to_string_lossy().into_owned())
}

pub(super) fn migrate_real_variant_dir(
    canonical_parent: &Path,
    variant_path: &Path,
    canonical_dir: &Path,
    entry_name: &str,
    crate_name: &str,
    write_proof: freshness::StoreWriteProof<'_>,
) -> Option<String> {
    // ST-13: keep `CargoLockGuard` alive continuously across promotion /
    // retirement instead of dropping it immediately inside `matches!`.
    let variant_idle = LockedIdleDir::try_acquire(variant_path)?;
    if !canonical_dir.exists() {
        promote_real_variant_dir(
            canonical_parent,
            variant_path,
            canonical_dir,
            crate_name,
            &variant_idle,
            write_proof,
        )
    } else {
        retire_duplicate_real_variant_dir(
            canonical_parent,
            variant_path,
            canonical_dir,
            entry_name,
            crate_name,
            variant_idle,
            write_proof,
        )
    }
}

fn promote_real_variant_dir(
    canonical_parent: &Path,
    variant_path: &Path,
    canonical_dir: &Path,
    crate_name: &str,
    variant_idle: &LockedIdleDir<'_>,
    _write_proof: freshness::StoreWriteProof<'_>,
) -> Option<String> {
    let alias = swap::AliasTargetName::parse(crate_name).ok()?;
    let parked = swap::park_variant(
        swap::VariantDirPath::new(variant_path),
        swap::ParkDestinationPath::new(canonical_dir),
        alias,
        variant_idle,
    )
    .ok()?;
    let resolved_canonical = NormalizedPath::try_canonicalize(canonical_dir).ok();
    let valid = resolved_canonical.as_ref().is_some_and(|resolved| {
        resolved.as_path().parent() == Some(canonical_parent)
            && NormalizedPath::try_canonicalize(variant_path).ok().as_ref() == Some(resolved)
    });
    if !valid {
        parked.restore();
        return None;
    }
    let committed = parked.commit();
    scrub_promoted_build_script_fingerprints(committed);
    resolved_canonical.map(|resolved| resolved.as_path().to_string_lossy().into_owned())
}

fn retire_duplicate_real_variant_dir(
    canonical_parent: &Path,
    variant_path: &Path,
    canonical_dir: &Path,
    entry_name: &str,
    crate_name: &str,
    variant_idle: LockedIdleDir<'_>,
    _write_proof: freshness::StoreWriteProof<'_>,
) -> Option<String> {
    // ST-13: hold `canonical_idle` continuously across retirement.
    let _canonical_idle = LockedIdleDir::try_acquire(canonical_dir)?;
    let alias = swap::AliasTargetName::parse(crate_name).ok()?;
    let nonce = RETIRING_VARIANT_NONCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let retired = NormalizedPath::new(canonical_parent).join(format!(
        "{}{entry_name}-{}-{nonce}",
        crate::cache_lib::dylint_libraries_gc::RETIRING_VARIANT_PREFIX,
        std::process::id(),
    ));
    let parked = swap::park_variant(
        swap::VariantDirPath::new(variant_path),
        swap::ParkDestinationPath::new(retired.as_path()),
        alias,
        &variant_idle,
    )
    .ok()?;
    let resolved_canonical = NormalizedPath::try_canonicalize(canonical_dir).ok();
    let valid = resolved_canonical.as_ref().is_some_and(|resolved| {
        resolved.as_path().parent() == Some(canonical_parent)
            && NormalizedPath::try_canonicalize(variant_path).ok().as_ref() == Some(resolved)
    });
    if !valid {
        parked.restore();
        return None;
    }
    let committed_retired = parked.commit();
    // On Windows open lock handles inside `retired` prevent deletion; on Unix
    // `variant_idle` stays alive across the swap and can be released once
    // `retired` is unreachable from `variant_path`.
    drop(variant_idle);
    let _ = crate::cache_lib::artifact_lease::remove_dir_all_exclusive(committed_retired);
    resolved_canonical.map(|resolved| resolved.as_path().to_string_lossy().into_owned())
}

/// Remove `run-build-script-*` fingerprint entries from a promoted build tree
/// (both legacy `.fingerprint/<pkg>/` and Cargo `build-dir-new-layout`
/// `build/<pkg>/<hash>/fingerprint/`) so Cargo re-executes build scripts
/// against the new canonical target path instead of reusing cached absolute
/// donor paths (mirrors `dylint_library_store_seed`). Never follows symlinks
/// or NTFS reparse points.
fn scrub_promoted_build_script_fingerprints(canonical_dir: &Path) {
    let release_dir = NormalizedPath::new(canonical_dir).join("release");
    if !freshness::is_real_dir(release_dir.as_path()) {
        return;
    }
    let fingerprint_root = release_dir.join(".fingerprint");
    if freshness::is_real_dir(fingerprint_root.as_path()) {
        if let Ok(packages) = std::fs::read_dir(fingerprint_root.as_path()) {
            for pkg in packages.flatten() {
                let pkg_path = fingerprint_root.join(pkg.file_name());
                if freshness::is_real_dir(pkg_path.as_path()) {
                    scrub_run_build_script_entries(pkg_path.as_path());
                }
            }
        }
    }
    let build_root = release_dir.join("build");
    if freshness::is_real_dir(build_root.as_path()) {
        if let Ok(packages) = std::fs::read_dir(build_root.as_path()) {
            for pkg in packages.flatten() {
                let pkg_path = build_root.join(pkg.file_name());
                if !freshness::is_real_dir(pkg_path.as_path()) {
                    continue;
                }
                let Ok(units) = std::fs::read_dir(pkg_path.as_path()) else {
                    continue;
                };
                for unit in units.flatten() {
                    let fp_dir = pkg_path.join(unit.file_name()).join("fingerprint");
                    if freshness::is_real_dir(fp_dir.as_path()) {
                        scrub_run_build_script_entries(fp_dir.as_path());
                    }
                }
            }
        }
    }
}

fn scrub_run_build_script_entries(dir: &Path) {
    let dir_norm = NormalizedPath::new(dir);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        if file_name
            .to_str()
            .is_some_and(|name| name.starts_with("run-build-script-"))
        {
            let path = dir_norm.join(file_name);
            let Ok(meta) = std::fs::symlink_metadata(path.as_path()) else {
                continue;
            };
            let _ = if crate::platform::fs::links::is_link_or_reparse(&meta) {
                crate::platform::fs::links::remove(path.as_path())
            } else if meta.is_dir() {
                crate::cache_lib::artifact_lease::remove_dir_all_exclusive(path.as_path())
            } else {
                std::fs::remove_file(path.as_path())
            };
        }
    }
}

fn verify_existing_variant_alias(
    canonical_parent: &Path,
    variant_path: &Path,
    canonical_dir: &Path,
    crate_name: &str,
    _write_proof: freshness::StoreWriteProof<'_>,
) -> Option<String> {
    let meta = std::fs::symlink_metadata(variant_path).ok()?;
    if !crate::platform::fs::links::is_link_or_reparse(&meta) {
        return None;
    }
    let link_target = NormalizedPath::read_link(variant_path).ok();
    // Upgrade legacy per-crate aliases (`<crate>-<hash> -> <crate>`) onto the
    // shared closure target directory (`shared`, LINT-04 / soldr#5767).
    if link_target.as_ref().map(NormalizedPath::as_path) == Some(Path::new(crate_name))
        && crate_name != SHARED_TARGET_DIR
    {
        std::fs::create_dir_all(canonical_dir).ok()?;
        crate::platform::fs::links::replace(SHARED_TARGET_DIR, variant_path, true).ok()?;
    } else if link_target.as_ref().map(NormalizedPath::as_path)
        == Some(Path::new(SHARED_TARGET_DIR))
        && !canonical_dir.is_dir()
    {
        std::fs::create_dir_all(canonical_dir).ok()?;
    }
    let canonical_meta = std::fs::symlink_metadata(canonical_dir).ok()?;
    if !canonical_meta.is_dir() || crate::platform::fs::links::is_link_or_reparse(&canonical_meta) {
        return None;
    }
    let resolved_canonical = NormalizedPath::try_canonicalize(canonical_dir).ok()?;
    if resolved_canonical.as_path().parent() == Some(canonical_parent)
        && NormalizedPath::try_canonicalize(variant_path).ok().as_ref() == Some(&resolved_canonical)
    {
        Some(resolved_canonical.as_path().to_string_lossy().into_owned())
    } else {
        None
    }
}
