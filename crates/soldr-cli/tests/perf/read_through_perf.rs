//! Explicit-only performance proof for Track 4B (`forge-ci/soldr#4608`):
//! read-through slot mode (`SOLDR_STORE_READ_THROUGH=1`) materializes directly
//! from a warm lane-shared snapshot base with 0 private base bytes persisted,
//! eliminating the private-copy NVMe write amplification and beating legacy
//! private-copy slot restores across concurrent/repeated slots.

use std::fs;
use std::time::Instant;

use soldr_cli::cache::snapshot_read_through::{
    materialize_slot_from_resolved_base, resolve_read_through_base, BaseOrigin,
};
use soldr_cli::cache_lib::reflink_tree::{
    dir_regular_bytes, materialize_tree_reflink_or_copy, MaterializeOptions,
};

#[test]
#[ignore = "perf: explicit execution only"]
fn perf_read_through_slot_avoids_private_copy_and_beats_legacy_restore() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let shared_bases = tmp.path().join("shared/snapshots/bases");
    let key_id = "perf-rt-base-01";
    let shared_base = shared_bases.join(key_id);
    let shared_zcc = shared_base.join("zccache/.staged-v2/00");
    fs::create_dir_all(&shared_zcc).unwrap();
    fs::write(shared_base.join("manifest.json"), b"{\"key_id\":\"perf\"}").unwrap();

    // 32 x 1 MiB = 32 MiB warm shared snapshot store.
    let blob = vec![0xCDu8; 1024 * 1024];
    for idx in 0..32usize {
        fs::write(shared_zcc.join(format!("blob_{idx:02}.bin")), &blob).unwrap();
    }

    let slots = 6usize;

    // Baseline (legacy private-copy slots): each slot persists its own private
    // copy under slot/snapshots/bases/<key_id> and then materializes into its
    // working store.
    let mut legacy_private_bytes = 0u64;
    let t_legacy = Instant::now();
    for slot_idx in 0..slots {
        let private_bases = tmp.path().join(format!("legacy-slot-{slot_idx}/bases"));
        let private_base = private_bases.join(key_id);
        let working = tmp.path().join(format!("legacy-slot-{slot_idx}/working"));
        materialize_tree_reflink_or_copy(
            &shared_base,
            &private_base,
            MaterializeOptions {
                skip_existing: false,
            },
        )
        .expect("private base persist");
        materialize_tree_reflink_or_copy(
            &private_base.join("zccache"),
            &working,
            MaterializeOptions {
                skip_existing: false,
            },
        )
        .expect("working store materialize");
        legacy_private_bytes += dir_regular_bytes(&private_bases);
    }
    let legacy_ns = t_legacy.elapsed().as_nanos() as u64;

    // Read-through (`SOLDR_STORE_READ_THROUGH=1`): each slot resolves the warm
    // shared base read-only and materializes directly into its working store,
    // leaving 0 bytes in private snapshots/bases/.
    let mut rt_private_bytes = 0u64;
    let t_rt = Instant::now();
    for slot_idx in 0..slots {
        let private_bases = tmp.path().join(format!("rt-slot-{slot_idx}/bases"));
        let working = tmp.path().join(format!("rt-slot-{slot_idx}/working"));
        fs::create_dir_all(&private_bases).unwrap();
        let resolved = resolve_read_through_base(true, Some(&shared_bases), &private_bases, key_id)
            .expect("resolve shared base");
        assert_eq!(resolved.origin, BaseOrigin::SharedReadThrough);
        let mat = materialize_slot_from_resolved_base(&resolved, &working).expect("rt materialize");
        assert_eq!(mat.files_materialized, 32);
        rt_private_bytes += dir_regular_bytes(&private_bases);
    }
    let rt_ns = t_rt.elapsed().as_nanos() as u64;

    let speedup = (legacy_ns as f64) / (rt_ns.max(1) as f64);
    eprintln!(
        "[perf 4B read_through] {slots} slots x 32MiB legacy_ns={legacy_ns} (private_bytes={legacy_private_bytes}) read_through_ns={rt_ns} (private_bytes={rt_private_bytes}) speedup={speedup:.2}x"
    );
    assert_eq!(
        rt_private_bytes, 0,
        "read-through slots must persist 0 private base bytes"
    );
    assert!(
        legacy_private_bytes >= (slots as u64) * 32 * 1024 * 1024,
        "legacy slots must have persisted private base bytes"
    );
    assert!(
        rt_ns < legacy_ns,
        "read-through ({rt_ns}ns) must beat legacy private-copy slots ({legacy_ns}ns)"
    );
}
