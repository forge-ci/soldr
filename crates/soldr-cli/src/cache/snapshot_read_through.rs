//! Slot-level read-through store resolution (`SOLDR_STORE_READ_THROUGH=1`,
//! forge-ci/soldr#4608).
//!
//! When a runner slot opts into `SOLDR_STORE_READ_THROUGH=1` alongside a
//! lane-shared tree store (`SOLDR_EXTRACT_CACHE_DIR`), snapshot base reads are
//! satisfied directly from the shared store via copy-on-write reflinks (never
//! hardlinks, obeying #4382) into the slot's working embedded store without
//! persisting a private duplicate copy under the slot's private
//! `snapshots/bases/`. All writes (new captures, slot mutations) stay strictly
//! private so per-slot disk usage stays small at steady state.

use std::path::{Path, PathBuf};

use crate::cache_lib::reflink_tree::{
    materialize_tree_reflink_or_copy, MaterializeOptions, MaterializeReport,
};
use crate::core::SoldrError;

/// Opt-in env var enabling read-through slot mode across download mirror,
/// extract cache, and snapshot base resolution.
pub const SOLDR_STORE_READ_THROUGH_ENV: &str = "SOLDR_STORE_READ_THROUGH";

/// Where a resolved snapshot base was satisfied from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseOrigin {
    SharedReadThrough,
    PrivateSlot,
}

/// Resolved base directory and its origin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBaseDir {
    pub origin: BaseOrigin,
    pub base_dir: PathBuf,
}

/// Whether `SOLDR_STORE_READ_THROUGH` is enabled in the process environment.
pub fn is_store_read_through_enabled() -> bool {
    crate::core::flag(SOLDR_STORE_READ_THROUGH_ENV)
}

/// Lane-shared snapshot bases root (`<SOLDR_EXTRACT_CACHE_DIR>/snapshots/bases`)
/// when `SOLDR_STORE_READ_THROUGH=1` and `SOLDR_EXTRACT_CACHE_DIR` is active.
pub fn shared_snapshot_bases_dir() -> Option<PathBuf> {
    crate::fetch::extract_cache::read_through_root()
        .map(|root| root.join("snapshots").join("bases"))
}

/// Resolve `<key_id>` preferring the read-only shared bases directory when
/// read-through mode is enabled, falling back to `private_bases_dir`.
pub fn resolve_read_through_base(
    read_through: bool,
    shared_bases_dir: Option<&Path>,
    private_bases_dir: &Path,
    key_id: &str,
) -> Option<ResolvedBaseDir> {
    if read_through {
        if let Some(shared_dir) = shared_bases_dir {
            let candidate = shared_dir.join(key_id);
            if candidate.join("manifest.json").is_file() {
                return Some(ResolvedBaseDir {
                    origin: BaseOrigin::SharedReadThrough,
                    base_dir: candidate,
                });
            }
        }
    }
    let private_candidate = private_bases_dir.join(key_id);
    if private_candidate.join("manifest.json").is_file() {
        return Some(ResolvedBaseDir {
            origin: BaseOrigin::PrivateSlot,
            base_dir: private_candidate,
        });
    }
    None
}

/// Check whether `<key_id>/manifest.json` already exists in either the lane-shared
/// read-through store (when enabled) or the slot's private bases directory.
pub fn base_present_in_slot_or_shared(
    read_through: bool,
    shared_bases_dir: Option<&Path>,
    private_bases_dir: &Path,
    key_id: &str,
) -> bool {
    resolve_read_through_base(read_through, shared_bases_dir, private_bases_dir, key_id).is_some()
}

/// Resolve the active base directory for `key_id` honoring `SOLDR_STORE_READ_THROUGH=1`
/// and `SOLDR_EXTRACT_CACHE_DIR`, falling back to `private_bases_dir/<key_id>`.
pub(crate) fn resolve_effective_base_dir(private_bases_dir: &Path, key_id: &str) -> PathBuf {
    let shared = shared_snapshot_bases_dir();
    if let Some(resolved) = resolve_read_through_base(
        is_store_read_through_enabled(),
        shared.as_deref(),
        private_bases_dir,
        key_id,
    ) {
        return resolved.base_dir;
    }
    private_bases_dir.join(key_id)
}

/// Materialize a snapshot's `zccache/` tree directly from a resolved base into
/// `dest_working_store` via copy-on-write reflinks (or copy fallback) without
/// copying the base into `private_bases_dir`.
pub fn materialize_slot_from_resolved_base(
    resolved: &ResolvedBaseDir,
    dest_working_store: &Path,
) -> Result<MaterializeReport, SoldrError> {
    let base_zccache = resolved.base_dir.join("zccache");
    if !base_zccache.is_dir() {
        return Err(SoldrError::Other(format!(
            "snapshot base missing zccache directory: {}",
            base_zccache.display()
        )));
    }
    std::fs::create_dir_all(dest_working_store)?;
    materialize_tree_reflink_or_copy(
        &base_zccache,
        dest_working_store,
        MaterializeOptions {
            skip_existing: false,
        },
    )
    .map_err(SoldrError::Io)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache_lib::reflink_tree::dir_regular_bytes;
    use std::fs;
    use std::time::{Duration, UNIX_EPOCH};

    fn populate_shared_base(shared_bases: &Path, key_id: &str) -> PathBuf {
        let base = shared_bases.join(key_id);
        let zcc = base.join("zccache");
        let staged = zcc.join(".staged-v2/ab");
        fs::create_dir_all(&staged).unwrap();
        fs::write(base.join("manifest.json"), b"{\"key_id\":\"k1\"}").unwrap();
        let blob = staged.join("artifact.bin");
        fs::write(&blob, vec![0xABu8; 256 * 1024]).unwrap();
        let ft = zccache::core::mtime::FileTime::from_system_time(
            UNIX_EPOCH + Duration::new(1_700_000_200, 987_654_321),
        );
        zccache::core::mtime::stamp_mtime(&blob, ft).unwrap();
        base
    }

    #[test]
    fn read_through_resolves_warm_shared_base_with_zero_private_bytes_and_isolates_writes() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let shared_bases = tmp.path().join("shared/snapshots/bases");
        let private_bases = tmp.path().join("slot/snapshots/bases");
        let slot_working_store = tmp.path().join("slot/zccache/working");
        fs::create_dir_all(&private_bases).unwrap();

        let shared_base = populate_shared_base(&shared_bases, "key-warm-01");
        assert!(base_present_in_slot_or_shared(
            true,
            Some(&shared_bases),
            &private_bases,
            "key-warm-01"
        ));

        let resolved =
            resolve_read_through_base(true, Some(&shared_bases), &private_bases, "key-warm-01")
                .expect("must resolve warm shared base");
        assert_eq!(resolved.origin, BaseOrigin::SharedReadThrough);
        assert_eq!(resolved.base_dir, shared_base);

        let report = materialize_slot_from_resolved_base(&resolved, &slot_working_store)
            .expect("materialize from shared base");
        assert_eq!(report.files_materialized, 1);

        // Private slot snapshots/bases MUST remain 0 bytes!
        assert_eq!(
            dir_regular_bytes(&private_bases),
            0,
            "read-through slot must not persist a duplicate private base copy"
        );

        // Exact nanosecond mtime preserved.
        let working_blob = slot_working_store.join(".staged-v2/ab/artifact.bin");
        assert_eq!(
            fs::metadata(&working_blob).unwrap().modified().unwrap(),
            UNIX_EPOCH + Duration::new(1_700_000_200, 987_654_321)
        );

        // Strict write isolation (zero hardlinks): mutating slot working store
        // must NOT mutate the shared store.
        fs::write(&working_blob, b"SLOT_PRIVATE_MUTATION").unwrap();
        let shared_blob = shared_base.join("zccache/.staged-v2/ab/artifact.bin");
        assert_eq!(fs::read(&shared_blob).unwrap().len(), 256 * 1024);
    }

    #[test]
    fn read_through_disabled_ignores_shared_store_and_uses_private_only() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let shared_bases = tmp.path().join("shared/snapshots/bases");
        let private_bases = tmp.path().join("slot/snapshots/bases");
        populate_shared_base(&shared_bases, "key-shared-only");

        assert!(!base_present_in_slot_or_shared(
            false,
            Some(&shared_bases),
            &private_bases,
            "key-shared-only"
        ));
        assert!(resolve_read_through_base(
            false,
            Some(&shared_bases),
            &private_bases,
            "key-shared-only"
        )
        .is_none());

        populate_shared_base(&private_bases, "key-private");
        let resolved =
            resolve_read_through_base(false, Some(&shared_bases), &private_bases, "key-private")
                .expect("private base must resolve");
        assert_eq!(resolved.origin, BaseOrigin::PrivateSlot);
    }
}
