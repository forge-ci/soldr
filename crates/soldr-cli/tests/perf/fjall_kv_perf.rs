//! Explicit-only performance proof for #4705 (zackees/fjall per-repo KV
//! metadata store replacing whole-file `depgraph.bin` rewrites and loose
//! `rust-library-metadata-v1/` files).
//!
//! Run explicitly with:
//! `soldr cargo test -p soldr-cli --test perf fjall_kv_perf -- --ignored --test-threads=1 --nocapture`

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::time::Instant;

use zccache::core::kv_store::FjallMetadataStore;

#[test]
#[ignore = "perf: explicit execution only"]
fn fjall_incremental_depgraph_checkpoints_beat_whole_file_rewrites() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    const INITIAL_ENTRIES: usize = 10_000;
    const CHECKPOINTS: usize = 20;
    const DELTA_PER_CHECKPOINT: usize = 25;

    // Seed identical 10,000-entry baseline (~1.2 MiB serialized).
    let mut legacy_map: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    let mut initial_batch = Vec::with_capacity(INITIAL_ENTRIES);
    for i in 0..INITIAL_ENTRIES {
        let k = format!("ctx-{i:08}-{}", "a".repeat(24)).into_bytes();
        let v = format!(
            "source=/workspace/crates/crate_{}/src/file_{}.rs;flags=-Copt-level=2;ver=0",
            i % 100,
            i % 40
        )
        .into_bytes();
        legacy_map.insert(k.clone(), v.clone());
        initial_batch.push((k, v));
    }

    let kv = FjallMetadataStore::open_default(&root.path().join("kv")).expect("open fjall");
    kv.put_depgraph_batch("https://github.com/forge-ci/soldr.git", &initial_batch)
        .expect("seed fjall");

    // Old technique: rewrite entire monolithic `depgraph.bin` via tempfile + rename
    // on each of 20 incremental compile checkpoints.
    let legacy_path = root.path().join("depgraph.bin");
    let old_start = Instant::now();
    for cp in 0..CHECKPOINTS {
        for d in 0..DELTA_PER_CHECKPOINT {
            let idx = cp * DELTA_PER_CHECKPOINT + d;
            let k = format!("ctx-{idx:08}-{}", "a".repeat(24)).into_bytes();
            let v = format!(
                "source=/workspace/crates/crate_{}/src/file_{}.rs;flags=-Copt-level=2;ver={cp}",
                idx % 100,
                idx % 40
            )
            .into_bytes();
            legacy_map.insert(k, v);
        }
        // Binary length-prefixed encoding (same work shape as bincode `depgraph.bin`).
        let mut encoded = Vec::with_capacity(legacy_map.len() * 110);
        for (k, v) in &legacy_map {
            encoded.extend_from_slice(&(k.len() as u32).to_le_bytes());
            encoded.extend_from_slice(k);
            encoded.extend_from_slice(&(v.len() as u32).to_le_bytes());
            encoded.extend_from_slice(v);
        }
        let mut tmp = kernal_api::fs::TemporaryFile::new_in(root.path()).expect("tmp");
        tmp.write_all(&encoded).expect("write whole blob");
        tmp.persist(&legacy_path).expect("rename whole blob");
    }
    let old_ms = old_start.elapsed().as_secs_f64() * 1000.0;

    // New technique: per-repo Fjall KV incremental batch write with PersistMode::Buffer.
    let new_start = Instant::now();
    for cp in 0..CHECKPOINTS {
        let mut delta = Vec::with_capacity(DELTA_PER_CHECKPOINT);
        for d in 0..DELTA_PER_CHECKPOINT {
            let idx = cp * DELTA_PER_CHECKPOINT + d;
            let k = format!("ctx-{idx:08}-{}", "a".repeat(24)).into_bytes();
            let v = format!(
                "source=/workspace/crates/crate_{}/src/file_{}.rs;flags=-Copt-level=2;ver={cp}",
                idx % 100,
                idx % 40
            )
            .into_bytes();
            delta.push((k, v));
        }
        kv.put_depgraph_batch("https://github.com/forge-ci/soldr.git", &delta)
            .expect("put incremental delta");
    }
    let new_ms = new_start.elapsed().as_secs_f64() * 1000.0;
    let speedup = old_ms / new_ms.max(0.001);

    eprintln!(
        "[perf #4705] 20 incremental depgraph checkpoints (10K base + 25 dirty/tick): \
         old whole-file rewrite = {old_ms:.2} ms, new fjall PersistMode::Buffer = {new_ms:.2} ms \
         ({speedup:.2}x faster)"
    );
    assert!(
        new_ms < old_ms,
        "fjall incremental checkpoints ({new_ms:.2} ms) must beat whole-file rewrites ({old_ms:.2} ms)"
    );
}

#[test]
#[ignore = "perf: explicit execution only"]
fn fjall_rust_lib_meta_keyspace_beats_loose_files() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    const ENTRIES: usize = 600;
    let body = "Crate info:\nname sample_dep\nhash 0123456789abcdef0123456789abcdef\ntriple x86_64-unknown-linux-gnu\n=External Dependencies=\n\n";

    // Old technique: 600 loose `.ls` files via NamedTempFile::persist + read back.
    let loose_dir = root.path().join("rust-library-metadata-v1");
    fs::create_dir_all(&loose_dir).expect("mkdir");
    let old_start = Instant::now();
    for i in 0..ENTRIES {
        let path = loose_dir.join(format!("compiler-{i:06}-hash-{i:06}.ls"));
        let mut f = kernal_api::fs::TemporaryFile::new_in(&loose_dir).expect("tmp");
        f.write_all(body.as_bytes()).expect("write");
        f.persist(&path).expect("persist");
    }
    for i in 0..ENTRIES {
        let path = loose_dir.join(format!("compiler-{i:06}-hash-{i:06}.ls"));
        let raw = fs::read_to_string(&path).expect("read");
        assert!(raw.starts_with("Crate info:"));
    }
    let old_ms = old_start.elapsed().as_secs_f64() * 1000.0;

    // New technique: Fjall `rust_lib_meta_v1` keyspace (0 loose files).
    let kv = FjallMetadataStore::open_default(&root.path().join("kv")).expect("open fjall");
    let new_start = Instant::now();
    for i in 0..ENTRIES {
        kv.put_rust_lib_meta(&format!("compiler-{i:06}-hash-{i:06}"), body)
            .expect("put kv");
    }
    for i in 0..ENTRIES {
        let raw = kv
            .get_rust_lib_meta(&format!("compiler-{i:06}-hash-{i:06}"))
            .expect("get kv")
            .expect("present");
        assert!(raw.starts_with("Crate info:"));
    }
    let new_ms = new_start.elapsed().as_secs_f64() * 1000.0;
    let speedup = old_ms / new_ms.max(0.001);

    eprintln!(
        "[perf #4705] rust-library-metadata-v1 (600 write + 600 read): \
         old loose .ls files = {old_ms:.2} ms, new fjall keyspace = {new_ms:.2} ms \
         ({speedup:.2}x faster)"
    );
    assert!(
        new_ms < old_ms,
        "fjall rust_lib_meta_v1 keyspace ({new_ms:.2} ms) must beat loose .ls files ({old_ms:.2} ms)"
    );
}
