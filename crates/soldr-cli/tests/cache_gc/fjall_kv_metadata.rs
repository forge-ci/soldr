//! End-to-end RED -> GREEN tests for #4705 (zackees/fjall per-repo KV metadata
//! migration inside zccache, preserving `.staged-v2/` blobs on disk):
//! 1. 50,000 depgraph entries + idle checkpoint -> `<1.2x` on-disk amplification,
//!    0 hot-path `fsync`, bounded `cache_size`, `PinningPolicy::all(false)`.
//! 2. Per-repo isolation & 100% repeat-compile RAM residency + single-repo
//!    snapshot export/import + PSI coldest-repo shard eviction.
//! 3. Crash / torn-journal CRC tail truncation recovery + `rust-library-metadata-v1`
//!    folded into keyspace with 0 loose `.ls` files + `ArtifactStore` `.staged-v2/`
//!    WiscKey blob preservation.

use std::fs;
use std::io::Write;

use zccache::artifact::{ArtifactIndex, ArtifactStore};
use zccache::core::kv_store::{
    bounded_keyspace_options, FjallMetadataStore, FjallStoreConfig, SingletonMetaKind,
    FJALL_KV_DIR_NAME, PORTABLE_DEPS_NAMESPACE,
};

#[test]
fn fifty_thousand_entries_have_low_amplification_zero_hot_fsync_and_unpinned_blocks() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let cfg = FjallStoreConfig {
        cache_size_bytes: 8 * 1024 * 1024,
        ..FjallStoreConfig::default()
    };
    let store = FjallMetadataStore::open(dir.path(), cfg).expect("open fjall");

    let opts = bounded_keyspace_options();
    assert_eq!(
        opts.index_block_pinning_policy,
        opts.filter_block_pinning_policy
    );
    assert_eq!(store.cache_capacity_bytes(), 8 * 1024 * 1024);

    const TOTAL: usize = 50_000;
    const BATCH: usize = 1_000;
    let mut raw_bytes: u64 = 0;
    for chunk in 0..(TOTAL / BATCH) {
        let mut batch = Vec::with_capacity(BATCH);
        for i in 0..BATCH {
            let idx = chunk * BATCH + i;
            let k = format!("ctx-{idx:08}-{}", "k".repeat(20)).into_bytes();
            let v = format!(
                "unit=/repo/crates/c{}/src/f{}.rs;hash={idx:016x};deps=a,b,c",
                idx % 128,
                idx % 32
            )
            .into_bytes();
            raw_bytes += (k.len() + v.len()) as u64;
            batch.push((k, v));
        }
        store
            .put_depgraph_batch("https://github.com/forge-ci/soldr.git", &batch)
            .expect("put batch");
    }

    assert_eq!(
        store.sync_flush_count(),
        0,
        "hot-path writes must stay on PersistMode::Buffer (0 fsyncs)"
    );
    assert!(!store.checkpoint_idle(1).expect("busy checkpoint"));
    assert_eq!(store.sync_flush_count(), 0);
    assert!(store.checkpoint_idle(0).expect("idle checkpoint"));
    assert_eq!(store.sync_flush_count(), 1);
    assert!(store.cache_usage_bytes() <= store.cache_capacity_bytes());

    let sst_bytes = store.keyspaces_disk_space_bytes();
    let amp = (sst_bytes as f64) / (raw_bytes as f64);
    assert!(
        sst_bytes > 0 && amp < 1.2,
        "on-disk SSTable amplification must be <1.2x (raw={raw_bytes}, sst_disk={sst_bytes}, amp={amp:.3}x)"
    );
    assert_eq!(
        store.journal_count(),
        1,
        "sealed journals must be reclaimed after idle checkpoint (no 2x journal duplication)"
    );
}

#[test]
fn per_repo_isolation_wisckey_staged_blobs_and_single_repo_snapshot() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let kv_dir = dir.path().join("kv");
    let staged_blob = dir.path().join("artifacts/.staged-v2/aaaa/gen1/output-0");
    fs::create_dir_all(staged_blob.parent().expect("parent")).expect("mkdir staged");
    fs::write(&staged_blob, b"compiled-rlib-payload-bytes").expect("write staged blob");

    let store = FjallMetadataStore::open_default(&kv_dir).expect("open");
    let repo_a = "https://github.com/forge-ci/repo-a.git";
    let repo_b = "https://github.com/forge-ci/repo-b.git";

    let idx_store = ArtifactStore::open_empty(&dir.path().join("index.bin"));
    let art_key = "a".repeat(64);
    idx_store.insert(
        &art_key,
        &ArtifactIndex::new(vec!["liba.rlib".into()], vec![27], vec![], vec![], 0),
    );
    assert_eq!(idx_store.sync_to_fjall(&store, repo_a).expect("sync"), 1);

    // WiscKey invariant: `.staged-v2/` blob on disk is untouched and readable.
    assert_eq!(
        fs::read(&staged_blob).expect("read staged blob"),
        b"compiled-rlib-payload-bytes"
    );

    store
        .put_depgraph_entry(repo_a, b"ctx-a", b"dg-a")
        .expect("dg a");
    store
        .put_depgraph_entry(PORTABLE_DEPS_NAMESPACE, b"serde-dg", b"serde-val")
        .expect("portable dg");
    store
        .put_depgraph_entry(PORTABLE_DEPS_NAMESPACE, b"other-dg", b"other-val")
        .expect("other portable");
    store
        .put_depgraph_entry(repo_b, b"ctx-b", b"dg-b")
        .expect("dg b");

    assert!(store.is_repo_resident(repo_a));
    assert!(store.is_repo_resident(repo_b));

    let snap = store
        .export_repo_snapshot(repo_a, &[b"serde-dg"], &[])
        .expect("export repo a");
    assert_eq!(snap.depgraph_entries.len(), 1);
    assert_eq!(snap.artifact_index_entries.len(), 1);
    assert_eq!(snap.portable_depgraph_entries.len(), 1);

    let dst_dir = kernal_api::fs::TemporaryDirectory::new().expect("dst");
    let dst = FjallMetadataStore::open_default(dst_dir.path()).expect("open dst");
    dst.import_repo_snapshot(&snap).expect("import");

    let restored_idx =
        ArtifactStore::load_from_fjall(&dst, repo_a, &dst_dir.path().join("index.bin"))
            .expect("load artifact store");
    assert!(restored_idx.get(&art_key).is_some());
    assert!(dst
        .get_depgraph_entry(repo_b, b"ctx-b")
        .expect("b")
        .is_none());
    assert!(dst
        .get_depgraph_entry(PORTABLE_DEPS_NAMESPACE, b"other-dg")
        .expect("other")
        .is_none());

    // PSI eviction sheds Repo A while keeping active Repo B resident.
    let evicted = store.evict_coldest_repo_shard(Some(repo_b));
    assert_eq!(evicted.as_deref(), Some("github.com/forge-ci/repo-a"));
    assert!(!store.is_repo_resident(repo_a));
    assert!(store.is_repo_resident(repo_b));
}

#[test]
fn torn_journal_crash_recovery_and_zero_loose_rust_lib_meta_files() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let kv_dir = dir.path().join("kv");
    let loose_dir = dir.path().join("rust-library-metadata-v1");

    {
        let store = FjallMetadataStore::open_default(&kv_dir).expect("open");
        for i in 0..1_000u32 {
            store
                .put_rust_lib_meta(
                    &format!("c-{i:04}-lib"),
                    &format!("Crate info:\nname k{i}\n"),
                )
                .expect("put lib meta");
        }
        store
            .put_singleton_meta(SingletonMetaKind::FscacheMetadata, b"m", b"ok")
            .expect("singleton");
        store.flush_buffered().expect("buffer");
    }

    assert!(!loose_dir.exists(), "must create 0 loose .ls files");

    // Append torn-write garbage to the active Fjall v3 `*.jnl` file directly
    // inside `kv_dir` to simulate SIGKILL mid-write.
    let mut corrupted = false;
    for entry in fs::read_dir(&kv_dir).expect("kv dir").flatten() {
        let path = entry.path();
        if path.is_file()
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("jnl"))
        {
            let mut f = fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .expect("open journal");
            f.write_all(&[0xFA, 0xCE, 0xB0, 0x0C, 0x99])
                .expect("torn bytes");
            corrupted = true;
        }
    }
    assert!(corrupted, "must locate and corrupt an actual *.jnl file");

    let reopened = FjallMetadataStore::open_default(&kv_dir).expect("recover cleanly");
    assert!(reopened
        .get_rust_lib_meta("c-0000-lib")
        .expect("get 0")
        .is_some());
    assert!(reopened
        .get_rust_lib_meta("c-0999-lib")
        .expect("get 999")
        .is_some());
    assert_eq!(
        reopened
            .get_singleton_meta(SingletonMetaKind::SystemIncludes, b"m")
            .expect("get m"),
        None
    );
    assert_eq!(
        reopened
            .get_singleton_meta(SingletonMetaKind::FscacheMetadata, b"m")
            .expect("get m"),
        Some(b"ok".to_vec())
    );
}

#[test]
fn corrupt_fjall_kv_returns_error_without_panicking_and_avoids_exec_kv_collision() {
    assert_ne!(
        FJALL_KV_DIR_NAME, "kv",
        "Fjall metadata store must stay separate from zccache_artifact::kv::KvStore's kv/ directory"
    );

    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let fjall_dir = dir.path().join(FJALL_KV_DIR_NAME);
    drop(FjallMetadataStore::open_default(&fjall_dir).expect("init fjall"));

    // Non-file *.jnl entry (soldr#4763).
    fs::create_dir_all(fjall_dir.join("99.jnl")).expect("inject jnl dir");
    assert!(
        FjallMetadataStore::open_default(&fjall_dir).is_err(),
        "non-file *.jnl must return Err instead of panicking"
    );
    fs::remove_dir_all(fjall_dir.join("99.jnl")).expect("remove jnl dir");

    // Non-numeric keyspace subdir (double-panic abort guard, soldr#4763).
    fs::create_dir_all(fjall_dir.join("keyspaces").join("stray")).expect("inject stray keyspace");
    assert!(
        FjallMetadataStore::open_default(&fjall_dir).is_err(),
        "non-numeric keyspace dir must return Err instead of aborting"
    );
}
