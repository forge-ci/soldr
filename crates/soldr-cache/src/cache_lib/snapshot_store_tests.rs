//! Unit tests for [`super`] (`snapshot_store.rs`), in a sibling file so the
//! production module stays comfortably under the 1,000-LOC ceiling.

use super::*;
use crate::cache_lib::state_store_retention::validate_table_retention_against;

fn sample_compat_key() -> Sha256Hex {
    Sha256Hex::from_bytes([0x11; 32])
}

fn seed_base(bases_dir: &Path, key_id: &SnapshotKeyId) {
    let dir = bases_dir.join(key_id.as_str()).join("zccache");
    std::fs::create_dir_all(&dir).expect("mkdir base");
    std::fs::write(dir.join("snapshot.json"), b"{}").expect("write marker");
}

fn sample_record(
    key_id: &str,
    branch: &str,
    commit: &str,
    tree: &str,
    bytes: u64,
    ts: u64,
) -> SnapshotRecord {
    SnapshotRecord {
        manifest: SnapshotManifest {
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            key_id: SnapshotKeyId::parse(key_id).expect("valid test key_id"),
            compat_key: sample_compat_key(),
            repo: "https://github.com/forge-ci/soldr".into(),
            branch: branch.into(),
            commit_sha: commit.into(),
            parent_shas: vec![],
            tree_hash: tree.into(),
            toolchain_hash: Sha256Hex::from_bytes([0x22; 32]),
            target_triple: soldr_core::core::TargetTriple::X86_64_UNKNOWN_LINUX_GNU.into(),
            lockfile_hash: Some(Sha256Hex::from_bytes([0x33; 32])),
            zccache_compat: Blake3Digest::from_bytes([0xAA; 32]),
            zccache_version: "0.1.0".into(),
            zccache_entries: 4,
            zccache_outputs: 8,
            created_unix_ms: ts,
        },
        base_bytes: bytes,
        last_used_unix_ms: ts,
    }
}

#[test]
fn snapshot_key_id_rejects_empty_and_path_traversal_and_accepts_safe_keys() {
    for bad in [
        "",
        "   ",
        ".",
        "..",
        "../escape",
        "a/b",
        "a\\b",
        "foo..bar",
        ".hidden",
        "/abs",
        "C:drive",
        "key\0nul",
        "key with space",
        &"a".repeat(MAX_SNAPSHOT_KEY_ID_LEN + 1),
    ] {
        assert!(
            SnapshotKeyId::parse(bad).is_err(),
            "SnapshotKeyId must reject {bad:?}"
        );
        let json = serde_json::json!(bad).to_string();
        assert!(
            serde_json::from_str::<SnapshotKeyId>(&json).is_err(),
            "serde Deserialize must reject {bad:?}"
        );
    }

    let hex_key = SnapshotKeyId::from_sha256(Sha256Hex::from_bytes([0xAB; 32]));
    assert_eq!(hex_key.as_str(), "ab".repeat(32));
    let paths = SoldrPaths::with_root(PathBuf::from("/tmp/soldr-root"));
    assert_eq!(
        snapshot_base_dir(&paths, &hex_key),
        paths
            .cache
            .join("snapshots")
            .join("bases")
            .join(hex_key.as_str())
    );
}

#[test]
fn snapshot_manifest_deserialization_rejects_traversal_key_id_and_bad_hashes() {
    let valid = sample_record("k-main", "main", "c1", "t1", 100, 1000).manifest;
    let mut value = serde_json::to_value(&valid).expect("serialize manifest");
    value["key_id"] = serde_json::json!("../../etc/passwd");
    assert!(
        serde_json::from_value::<SnapshotManifest>(value).is_err(),
        "manifest with path-traversal key_id must fail deserialization"
    );

    let mut bad_compat = serde_json::to_value(&valid).expect("serialize manifest");
    bad_compat["compat_key"] = serde_json::json!("not-a-sha256");
    assert!(
        serde_json::from_value::<SnapshotManifest>(bad_compat).is_err(),
        "manifest with non-sha256 compat_key must fail deserialization"
    );

    // Empty lockfile_hash deserializes cleanly to None (workspaces without Cargo.lock).
    let mut no_lock = serde_json::to_value(&valid).expect("serialize manifest");
    no_lock["lockfile_hash"] = serde_json::json!("");
    let parsed: SnapshotManifest =
        serde_json::from_value(no_lock).expect("empty lockfile_hash maps to None");
    assert_eq!(parsed.lockfile_hash, None);
}

#[test]
fn snapshot_ledger_uses_wal_synchronous_off_incremental_and_retention_spec() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let ledger = SnapshotLedger::open(&root.path().join("snapshots.sqlite3")).expect("open");
    let conn = ledger.connection();
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .expect("journal_mode");
    let sync: i64 = conn
        .query_row("PRAGMA synchronous", [], |r| r.get(0))
        .expect("synchronous");
    let av: i64 = conn
        .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
        .expect("auto_vacuum");
    assert_eq!(mode.to_ascii_lowercase(), "wal");
    assert_eq!(sync, 0, "snapshots.sqlite3 must use synchronous=OFF");
    assert_eq!(av, 2, "snapshots.sqlite3 must use auto_vacuum=INCREMENTAL");
    validate_table_retention_against(conn, "snapshots.sqlite3", SNAPSHOT_DB_RETENTION_SPECS)
        .expect("all snapshot ledger tables must have TableRetentionSpec");
}

#[test]
fn resolve_best_prefers_exact_then_nearest_ancestor_then_branch_fallback() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let bases = root.path().join("bases");
    let ledger = SnapshotLedger::open(&root.path().join("snapshots.sqlite3")).expect("open");
    let compat_key = sample_compat_key();

    let main_rec = sample_record("k-main", "main", "c1", "t1", 100, 1000);
    let anc_rec = sample_record("k-anc", "feat", "c2", "t2", 100, 2000);
    let head_rec = sample_record("k-head", "feat", "c3", "t3", 100, 3000);
    for rec in [&main_rec, &anc_rec, &head_rec] {
        seed_base(&bases, &rec.manifest.key_id);
        ledger.upsert(rec).expect("upsert");
    }

    // ExactHead
    let exact = ledger
        .resolve_best(
            &bases,
            &ResolveQuery {
                repo: "https://github.com/forge-ci/soldr",
                compat_key: &compat_key,
                head_commit: Some("c3"),
                head_tree: Some("t3"),
                first_parent_ancestors: &["c3".into(), "c2".into(), "c1".into()],
                branch_lineage: &["feat".into(), "main".into()],
            },
        )
        .expect("resolve")
        .expect("hit");
    assert_eq!(exact.match_kind, SnapshotMatchKind::ExactHead);
    assert_eq!(exact.ancestor_distance, Some(0));
    assert_eq!(exact.record.manifest.key_id, "k-head");

    // NearestAncestor (HEAD = c4 whose parents are [c4, c2, c1])
    let nearest = ledger
        .resolve_best(
            &bases,
            &ResolveQuery {
                repo: "https://github.com/forge-ci/soldr",
                compat_key: &compat_key,
                head_commit: Some("c4"),
                head_tree: Some("t4"),
                first_parent_ancestors: &["c4".into(), "c2".into(), "c1".into()],
                branch_lineage: &["feat".into(), "main".into()],
            },
        )
        .expect("resolve")
        .expect("hit");
    assert_eq!(nearest.match_kind, SnapshotMatchKind::NearestAncestor);
    assert_eq!(nearest.ancestor_distance, Some(1));
    assert_eq!(nearest.record.manifest.key_id, "k-anc");

    // BranchFallback (unrelated history)
    let fallback = ledger
        .resolve_best(
            &bases,
            &ResolveQuery {
                repo: "https://github.com/forge-ci/soldr",
                compat_key: &compat_key,
                head_commit: Some("c99"),
                head_tree: Some("t99"),
                first_parent_ancestors: &["c99".into()],
                branch_lineage: &["other".into(), "main".into()],
            },
        )
        .expect("resolve")
        .expect("hit");
    assert_eq!(fallback.match_kind, SnapshotMatchKind::BranchFallback);
    assert_eq!(fallback.ancestor_distance, None);
    assert_eq!(fallback.record.manifest.key_id, "k-main");
}

#[test]
fn gc_supersedes_older_branch_snapshots_and_enforces_lru_cap() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let bases = root.path().join("bases");
    let ledger = SnapshotLedger::open(&root.path().join("snapshots.sqlite3")).expect("open");

    let r1 = sample_record("k-old-main", "main", "c1", "t1", 500, 1000);
    let r2 = sample_record("k-new-main", "main", "c2", "t2", 500, 2000);
    let r3 = sample_record("k-feat", "feat", "c3", "t3", 500, 3000);
    for rec in [&r1, &r2, &r3] {
        seed_base(&bases, &rec.manifest.key_id);
        ledger.upsert(rec).expect("upsert");
    }

    // Dry run removes nothing on disk.
    let dry = ledger
        .gc(
            &bases,
            SnapshotGcOptions {
                max_bytes: Some(600),
                max_count: None,
                dry_run: true,
            },
        )
        .expect("dry gc");
    assert_eq!(dry.removed_count, 2);
    assert!(bases.join("k-old-main").exists());

    // Real GC removes superseded k-old-main + oldest surviving k-new-main to fit 600 bytes.
    let report = ledger
        .gc(
            &bases,
            SnapshotGcOptions {
                max_bytes: Some(600),
                max_count: None,
                dry_run: false,
            },
        )
        .expect("gc");
    assert_eq!(report.removed_count, 2);
    assert_eq!(report.kept_count, 1);
    assert!(!bases.join("k-old-main").exists());
    assert!(!bases.join("k-new-main").exists());
    assert!(bases.join("k-feat").exists());
}

#[test]
fn snapshot_ledger_gc_passively_checkpoints_wal_without_blocking_readers() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let db_path = dir.path().join("snapshots.sqlite3");
    let bases = dir.path().join("bases");
    let ledger = SnapshotLedger::open(&db_path).expect("open ledger");
    ledger
        .connection()
        .execute_batch("PRAGMA wal_autocheckpoint = 0;")
        .expect("disable autocheckpoint");

    let r1 = sample_record("k1", "main", "c1", "t1", 500, 10);
    let r2 = sample_record("k2", "main", "c2", "t2", 500, 20);
    let r3 = sample_record("k3", "feat", "c3", "t3", 500, 30);
    for rec in [&r1, &r2, &r3] {
        seed_base(&bases, &rec.manifest.key_id);
        ledger.upsert(rec).expect("upsert");
    }

    let report = ledger
        .gc(
            &bases,
            SnapshotGcOptions {
                max_bytes: None,
                max_count: Some(2),
                dry_run: false,
            },
        )
        .expect("gc 1");
    assert_eq!(report.removed_count, 1);

    let (busy, log, checkpointed): (i32, i32, i32) = ledger
        .connection()
        .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .expect("check wal checkpoint");
    assert_eq!(
        (busy, log),
        (0, checkpointed),
        "snapshot_store GC must passively checkpoint WAL frames (soldr#5098)"
    );

    let reader =
        crate::cache_lib::sqlite_open::open_read_only(&db_path, std::time::Duration::from_secs(5))
            .expect("open ro reader");
    reader
        .with_read_snapshot(|reader| {
            let _: i64 = reader.query_row("SELECT COUNT(*) FROM snapshots", [], |r| r.get(0))?;

            let started = std::time::Instant::now();
            let report2 = ledger
                .gc(
                    &bases,
                    SnapshotGcOptions {
                        max_bytes: None,
                        max_count: Some(1),
                        dry_run: false,
                    },
                )
                .expect("gc 2 under active reader");
            assert_eq!(report2.removed_count, 1);
            assert!(
                started.elapsed() < std::time::Duration::from_secs(10),
                "snapshot_store GC must not stall behind an active WAL reader (elapsed={:?})",
                started.elapsed()
            );
            Ok(())
        })
        .unwrap();
}
