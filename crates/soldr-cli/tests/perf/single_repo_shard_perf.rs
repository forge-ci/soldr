//! Explicit-only performance proof for Track 1B (`snapshot_kv.rs` + PSI shard
//! eviction): exporting ONLY the target repository's Fjall shard + referenced
//! `portable_deps` keys from a 10-repo cache is measurably faster and smaller
//! than serializing the full cross-repo monolith.

use std::time::Instant;

use soldr_cli::cache::snapshot_kv::{export_repo_shard_from_store, import_repo_shard_into_store};
use zccache::core::kv_store::{FjallMetadataStore, PORTABLE_DEPS_NAMESPACE};

#[test]
#[ignore = "perf: explicit execution only"]
fn perf_single_repo_shard_export_beats_cross_repo_monolith() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let store = FjallMetadataStore::open_default(&tmp.path().join("kv")).expect("open kv");

    // Seed 10 repositories with 600 depgraph + 600 artifact entries each (~12,000 rows),
    // plus 400 shared portable_deps rows (of which target repo references 40).
    let mut target_portable_dg = Vec::new();
    let mut target_portable_art = Vec::new();
    for p in 0..400u32 {
        let key = format!("portable_crate_{p:04}");
        let val = vec![0x5Au8; 512];
        store
            .put_depgraph_entry(PORTABLE_DEPS_NAMESPACE, key.as_bytes(), &val)
            .unwrap();
        store
            .put_artifact_index(PORTABLE_DEPS_NAMESPACE, key.as_bytes(), &val)
            .unwrap();
        if p < 40 {
            target_portable_dg.push(key.as_bytes().to_vec());
            target_portable_art.push(key.as_bytes().to_vec());
        }
    }
    let repos: Vec<String> = (0..10)
        .map(|r| format!("github.com/forge-ci/repo-{r}"))
        .collect();
    for repo in &repos {
        let mut dg_batch = Vec::with_capacity(600);
        let mut art_batch = Vec::with_capacity(600);
        for i in 0..600u32 {
            let k = format!("unit_{i:04}").into_bytes();
            let v = vec![0xA5u8; 512];
            dg_batch.push((k.clone(), v.clone()));
            art_batch.push((k, v));
        }
        store.put_depgraph_batch(repo, &dg_batch).unwrap();
        store.put_artifact_index_batch(repo, &art_batch).unwrap();
    }
    store.sync_durable().unwrap();

    // Baseline: cross-repo monolith serialization (all 10 repos + all 400 portable_deps).
    let t_monolith = Instant::now();
    let mut monolith_bytes = 0usize;
    for repo in &repos {
        let dg = store.list_depgraph_entries(repo).unwrap();
        let art = store.list_artifact_index_entries(repo).unwrap();
        monolith_bytes += serde_json::to_vec(&dg).unwrap().len();
        monolith_bytes += serde_json::to_vec(&art).unwrap().len();
    }
    let all_pdg = store
        .list_depgraph_entries(PORTABLE_DEPS_NAMESPACE)
        .unwrap();
    let all_part = store
        .list_artifact_index_entries(PORTABLE_DEPS_NAMESPACE)
        .unwrap();
    monolith_bytes += serde_json::to_vec(&all_pdg).unwrap().len();
    monolith_bytes += serde_json::to_vec(&all_part).unwrap().len();
    let monolith_ns = t_monolith.elapsed().as_nanos() as u64;

    // New path: single-repo Fjall shard export + referenced portable_deps only.
    let out_dir = tmp.path().join("single-export");
    std::fs::create_dir_all(&out_dir).unwrap();
    let t_shard = Instant::now();
    let summary = export_repo_shard_from_store(
        &store,
        &repos[0],
        &target_portable_dg,
        &target_portable_art,
        &out_dir,
    )
    .expect("export single-repo shard");
    let shard_ns = t_shard.elapsed().as_nanos() as u64;

    // Sanity-verify roundtrip import into a clean store.
    let dst = FjallMetadataStore::open_default(&tmp.path().join("dst-kv")).unwrap();
    let receipt = import_repo_shard_into_store(&dst, &out_dir.join("repo-kv.json")).unwrap();
    assert_eq!(receipt.repo_depgraph_entries, 600);
    assert_eq!(receipt.portable_depgraph_entries, 40);

    let time_speedup = (monolith_ns as f64) / (shard_ns.max(1) as f64);
    let size_ratio = (monolith_bytes as f64) / (summary.payload_bytes.max(1) as f64);
    eprintln!(
        "[perf 1B shard-export] monolith_ns={monolith_ns} ({monolith_bytes}B) shard_ns={shard_ns} ({}B) speedup={time_speedup:.2}x size_reduction={size_ratio:.2}x",
        summary.payload_bytes
    );
    assert!(
        shard_ns < monolith_ns,
        "single-repo shard export ({shard_ns}ns) must beat full cross-repo monolith ({monolith_ns}ns)"
    );
    assert!(
        (summary.payload_bytes as usize) * 4 < monolith_bytes,
        "single-repo shard payload ({}B) must be >4x smaller than 10-repo monolith ({monolith_bytes}B)",
        summary.payload_bytes
    );
}
