//! Focused snapshot ↔ load roundtrip tests, one per field/concern.
//!
//! Each test here exercises a single attribute of the snapshot format
//! (a specific field, a specific `IncludeKind` variant, empty values,
//! exact byte equality) so a regression points directly at the broken
//! field. Cross-cutting behavior across save/load lives in `behavioral.rs`.

use tempfile::TempDir;
use zccache_core::NormalizedPath;
use zccache_hash::ContentHash;

use super::super::super::context::CompileContext;
use super::super::super::graph::{ContextState, DepGraph};
use super::super::super::scanner::{IncludeDirective, IncludeKind, ScanResult};
use super::super::super::search_paths::IncludeSearchPaths;
use super::super::super::snapshot::{load_from_file, save_to_file};
use super::{make_ctx, test_path};

#[test]
fn empty_graph_roundtrip() {
    let dir = TempDir::new().unwrap();
    let path = test_path(&dir);
    let graph = DepGraph::new();

    save_to_file(&graph, &path).unwrap();
    let loaded = load_from_file(&path).unwrap();

    let stats = loaded.stats();
    assert_eq!(stats.file_count, 0);
    assert_eq!(stats.context_count, 0);
}

#[test]
fn populated_graph_roundtrip() {
    let dir = TempDir::new().unwrap();
    let path = test_path(&dir);
    let graph = DepGraph::new();

    // Add file entries with all IncludeKind variants.
    graph.store_file_includes(
        NormalizedPath::from("/src/main.cpp"),
        vec![
            IncludeDirective {
                kind: IncludeKind::Quoted,
                path: "header.h".into(),
                line: 1,
            },
            IncludeDirective {
                kind: IncludeKind::AngleBracket,
                path: "vector".into(),
                line: 2,
            },
            IncludeDirective {
                kind: IncludeKind::Computed("PLATFORM_HEADER".into()),
                path: "PLATFORM_HEADER".into(),
                line: 3,
            },
            IncludeDirective {
                kind: IncludeKind::QuotedNext,
                path: "quoted-next.h".into(),
                line: 4,
            },
            IncludeDirective {
                kind: IncludeKind::AngleBracketNext,
                path: "angle-next.h".into(),
                line: 5,
            },
        ],
    );

    // Add a context entry with all fields populated.
    let ctx = CompileContext {
        source_file: NormalizedPath::from("/src/main.cpp"),
        include_search: IncludeSearchPaths {
            iquote: vec![NormalizedPath::from("/src")],
            user: vec![NormalizedPath::from("/include")],
            system: vec![NormalizedPath::from("/usr/include")],
            after: vec![NormalizedPath::from("/after")],
        },
        defines: vec!["DEBUG=1".into()],
        undefines: Vec::new(),
        flags: vec!["-std=c++17".into()],
        force_includes: vec![NormalizedPath::from("/pch.h")],
        unknown_flags: vec!["--custom".into()],
        compiler_hash: zccache_hash::hash_bytes(b"test-fixture"),
    };
    let key = graph.register(ctx);

    // Update with resolved includes and file hashes.
    let source_hash = zccache_hash::hash_bytes(b"source content");
    let header_hash = zccache_hash::hash_bytes(b"header content");
    let pch_hash = zccache_hash::hash_bytes(b"pch content");
    let hashes: std::collections::HashMap<NormalizedPath, ContentHash> = [
        (NormalizedPath::from("/src/main.cpp"), source_hash),
        (NormalizedPath::from("/include/header.h"), header_hash),
        (NormalizedPath::from("/pch.h"), pch_hash),
    ]
    .into_iter()
    .collect();

    graph.update(
        &key,
        ScanResult {
            resolved: vec![NormalizedPath::from("/include/header.h")],
            unresolved: vec!["missing.h".into()],
            has_computed: true,
        },
        |path| hashes.get(&NormalizedPath::new(path)).copied(),
    );

    // Save and load.
    save_to_file(&graph, &path).unwrap();
    let loaded = load_from_file(&path).unwrap();

    let stats = loaded.stats();
    assert_eq!(stats.file_count, 1);
    assert_eq!(stats.context_count, 1);

    // Verify file entry.
    let includes = loaded
        .get_file_includes(&NormalizedPath::from("/src/main.cpp"))
        .unwrap();
    assert_eq!(includes.len(), 5);
    assert_eq!(includes[0].kind, IncludeKind::Quoted);
    assert_eq!(includes[1].kind, IncludeKind::AngleBracket);
    assert!(matches!(includes[2].kind, IncludeKind::Computed(_)));
    assert_eq!(includes[3].kind, IncludeKind::QuotedNext);
    assert_eq!(includes[4].kind, IncludeKind::AngleBracketNext);

    // Verify context state survived.
    assert_eq!(loaded.get_state(&key), Some(ContextState::Warm));
    let resolved = loaded.get_includes(&key).unwrap();
    assert_eq!(resolved, vec![NormalizedPath::from("/include/header.h")]);
}

/// `#1899`: `undefines` is a cache-key input, so dropping it from the
/// snapshot would make a reloaded context's in-memory `CompileContext`
/// disagree with the `context_key` it is stored under.
#[test]
fn undefines_roundtrip() {
    let dir = TempDir::new().unwrap();
    let path = test_path(&dir);
    let graph = DepGraph::new();

    let mut ctx = make_ctx("/src/a.cpp");
    ctx.undefines = vec!["BAR".into(), "FOO".into()];
    graph.register(ctx);

    save_to_file(&graph, &path).unwrap();
    let loaded = load_from_file(&path).unwrap();

    let snap = loaded.to_snapshot();
    assert_eq!(snap.contexts[0].undefines, vec!["BAR", "FOO"]);
}

#[test]
fn last_file_hashes_roundtrip() {
    let dir = TempDir::new().unwrap();
    let path = test_path(&dir);
    let graph = DepGraph::new();

    let key = graph.register(make_ctx("/src/a.cpp"));
    let hash1 = zccache_hash::hash_bytes(b"content1");
    let hash2 = zccache_hash::hash_bytes(b"content2");
    let hashes: std::collections::HashMap<NormalizedPath, ContentHash> = [
        (NormalizedPath::from("/src/a.cpp"), hash1),
        (NormalizedPath::from("/inc/b.h"), hash2),
    ]
    .into_iter()
    .collect();

    graph.update(
        &key,
        ScanResult {
            resolved: vec![NormalizedPath::from("/inc/b.h")],
            unresolved: Vec::new(),
            has_computed: false,
        },
        |path| hashes.get(&NormalizedPath::new(path)).copied(),
    );

    save_to_file(&graph, &path).unwrap();
    let loaded = load_from_file(&path).unwrap();

    // Verify context survived with file hashes.
    assert_eq!(loaded.stats().context_count, 1);
    assert_eq!(loaded.get_state(&key), Some(ContextState::Warm));

    // Verify hashes via snapshot inspection.
    let snap = loaded.to_snapshot();
    assert_eq!(snap.contexts[0].last_file_hashes.len(), 2);
}

#[test]
fn artifact_key_some_roundtrip() {
    let dir = TempDir::new().unwrap();
    let path = test_path(&dir);
    let graph = DepGraph::new();

    let key = graph.register(make_ctx("/src/c.cpp"));
    let hash = zccache_hash::hash_bytes(b"source");
    let hashes: std::collections::HashMap<NormalizedPath, ContentHash> =
        [(NormalizedPath::from("/src/c.cpp"), hash)]
            .into_iter()
            .collect();

    graph.update(
        &key,
        ScanResult {
            resolved: Vec::new(),
            unresolved: Vec::new(),
            has_computed: false,
        },
        |path| hashes.get(&NormalizedPath::new(path)).copied(),
    );

    save_to_file(&graph, &path).unwrap();
    let loaded = load_from_file(&path).unwrap();

    let snap = loaded.to_snapshot();
    assert!(
        snap.contexts[0].artifact_key.is_some(),
        "artifact_key should survive roundtrip"
    );
}

#[test]
fn rustc_externs_roundtrip() {
    let dir = TempDir::new().unwrap();
    let path = test_path(&dir);
    let graph = DepGraph::new();

    let ctx_compat = make_ctx("/src/lib_compat.rs");
    let key_compat = ctx_compat.context_key();
    let compat_alias = crate::context::ContextKey::from_raw([0x77; 32]);
    let externs = vec![
        (
            "dep".to_string(),
            NormalizedPath::from("/target/debug/deps/libdep.rlib"),
        ),
        (
            "cc".to_string(),
            NormalizedPath::from("/target/debug/deps/libcc.rlib"),
        ),
    ];

    // Active check_metadata_compat build aliases retain persisted rustc_externs.
    graph.register_rustc_with_key_and_root_result(
        key_compat,
        ctx_compat,
        None,
        externs.clone(),
        Some(compat_alias),
    );
    graph.update(
        &key_compat,
        ScanResult {
            resolved: Vec::new(),
            unresolved: Vec::new(),
            has_computed: false,
        },
        super::dummy_hash,
    );

    // Ordinary rustc contexts omit redundant rustc_externs on disk (`T1-3`)
    // because live requests always supply fresh externs on registration.
    let ctx_plain = make_ctx("/src/app.rs");
    let key_plain = ctx_plain.context_key();
    graph.register_rustc_with_key_and_root_result(
        key_plain,
        ctx_plain,
        None,
        externs.clone(),
        None,
    );
    graph.update(
        &key_plain,
        ScanResult {
            resolved: Vec::new(),
            unresolved: Vec::new(),
            has_computed: false,
        },
        super::dummy_hash,
    );

    save_to_file(&graph, &path).unwrap();
    let loaded = load_from_file(&path).unwrap();

    assert_eq!(loaded.get_rustc_externs(&key_compat), Some(externs));
    assert_eq!(loaded.get_rustc_externs(&key_plain), None);
}

/// Rustc env-dep snapshots (zccache#1021) must roundtrip, including the
/// unset (`None`) value-hash variant.
#[test]
fn rustc_env_deps_roundtrip() {
    let dir = TempDir::new().unwrap();
    let path = test_path(&dir);
    let graph = DepGraph::new();

    let ctx = make_ctx("/src/app.rs");
    let key = ctx.context_key();
    graph.register_rustc_with_key_and_root_result(key, ctx, None, Vec::new(), None);
    graph.update_with_env(
        &key,
        ScanResult {
            resolved: Vec::new(),
            unresolved: Vec::new(),
            has_computed: false,
        },
        super::dummy_hash,
        &["VERGEN_GIT_SHA".to_string(), "MAYBE_UNSET".to_string()],
        |name| (name == "VERGEN_GIT_SHA").then(|| "abc123".to_string()),
    );

    let recorded = graph.get_rustc_env_deps(&key).expect("env deps recorded");
    assert_eq!(recorded.len(), 2);

    save_to_file(&graph, &path).unwrap();
    let loaded = load_from_file(&path).unwrap();

    assert_eq!(
        loaded.get_rustc_env_deps(&key),
        Some(recorded),
        "env-dep snapshot must survive save/load"
    );
}

/// Artifact key=None (Cold context) must roundtrip as None.
#[test]
fn artifact_key_none_roundtrip() {
    let dir = TempDir::new().unwrap();
    let path = test_path(&dir);
    let graph = DepGraph::new();

    // Register but don't update — artifact_key stays None.
    graph.register(make_ctx("/src/cold.cpp"));

    save_to_file(&graph, &path).unwrap();
    let loaded = load_from_file(&path).unwrap();

    let snap = loaded.to_snapshot();
    assert_eq!(snap.contexts.len(), 1);
    assert!(
        snap.contexts[0].artifact_key.is_none(),
        "Cold context should have artifact_key=None"
    );
}

/// Unresolved includes (strings, not paths) must roundtrip.
#[test]
fn unresolved_includes_roundtrip() {
    let dir = TempDir::new().unwrap();
    let path = test_path(&dir);
    let graph = DepGraph::new();

    let key = graph.register(make_ctx("/src/a.cpp"));
    graph.update(
        &key,
        ScanResult {
            resolved: Vec::new(),
            unresolved: vec!["missing1.h".into(), "subdir/missing2.h".into(), "".into()],
            has_computed: false,
        },
        super::dummy_hash,
    );

    save_to_file(&graph, &path).unwrap();
    let loaded = load_from_file(&path).unwrap();

    let snap = loaded.to_snapshot();
    assert_eq!(
        snap.contexts[0].unresolved_includes,
        vec!["missing1.h", "subdir/missing2.h", ""]
    );
}

/// has_computed_includes flag must roundtrip for both true and false.
#[test]
fn has_computed_includes_roundtrip() {
    use super::super::super::graph::CacheVerdict;

    let dir = TempDir::new().unwrap();
    let path = test_path(&dir);
    let graph = DepGraph::new();

    let key_with = graph.register(make_ctx("/src/with_computed.cpp"));
    graph.update(
        &key_with,
        ScanResult {
            resolved: Vec::new(),
            unresolved: Vec::new(),
            has_computed: true,
        },
        super::dummy_hash,
    );

    let key_without = graph.register(make_ctx("/src/without_computed.cpp"));
    graph.update(
        &key_without,
        ScanResult {
            resolved: Vec::new(),
            unresolved: Vec::new(),
            has_computed: false,
        },
        super::dummy_hash,
    );

    save_to_file(&graph, &path).unwrap();
    let loaded = load_from_file(&path).unwrap();

    let snap = loaded.to_snapshot();
    let with_computed = NormalizedPath::new("/src/with_computed.cpp")
        .display()
        .to_string();
    let without_computed = NormalizedPath::new("/src/without_computed.cpp")
        .display()
        .to_string();
    let ctx_with = snap
        .contexts
        .iter()
        .find(|c| c.source_file == with_computed)
        .unwrap();
    let ctx_without = snap
        .contexts
        .iter()
        .find(|c| c.source_file == without_computed)
        .unwrap();
    assert!(ctx_with.has_computed_includes);
    assert!(!ctx_without.has_computed_includes);

    // Warm context with has_computed must return NeedsPreprocessor on check.
    let verdict = loaded.check(&key_with, super::always_fresh, super::dummy_hash);
    assert!(
        matches!(verdict, CacheVerdict::NeedsPreprocessor),
        "computed includes should force preprocessor, got {verdict:?}"
    );
}

/// All three IncludeKind variants in file entries must roundtrip,
/// including the inner string of Computed.
#[test]
fn include_kind_computed_inner_string_roundtrip() {
    let dir = TempDir::new().unwrap();
    let path = test_path(&dir);
    let graph = DepGraph::new();

    let macro_name = "MY_PLATFORM_HEADER";
    graph.store_file_includes(
        NormalizedPath::from("/src/test.cpp"),
        vec![
            IncludeDirective {
                kind: IncludeKind::Quoted,
                path: "local.h".into(),
                line: 1,
            },
            IncludeDirective {
                kind: IncludeKind::AngleBracket,
                path: "system.h".into(),
                line: 2,
            },
            IncludeDirective {
                kind: IncludeKind::Computed(macro_name.into()),
                path: macro_name.into(),
                line: 3,
            },
        ],
    );

    // Need a context that references this file so trim doesn't remove it.
    let key = graph.register(make_ctx("/src/test.cpp"));
    graph.update(
        &key,
        ScanResult {
            resolved: Vec::new(),
            unresolved: Vec::new(),
            has_computed: true,
        },
        super::dummy_hash,
    );

    save_to_file(&graph, &path).unwrap();
    let loaded = load_from_file(&path).unwrap();

    let includes = loaded
        .get_file_includes(&NormalizedPath::from("/src/test.cpp"))
        .unwrap();
    assert_eq!(includes.len(), 3);
    assert_eq!(includes[0].kind, IncludeKind::Quoted);
    assert_eq!(includes[0].path, "local.h");
    assert_eq!(includes[1].kind, IncludeKind::AngleBracket);
    assert_eq!(includes[1].path, "system.h");
    match &includes[2].kind {
        IncludeKind::Computed(inner) => {
            assert_eq!(
                inner, macro_name,
                "Computed inner string must survive roundtrip"
            );
        }
        other => panic!("expected Computed, got {other:?}"),
    }
    assert_eq!(includes[2].line, 3);
}

/// Empty strings in all fields must not cause panics or data loss.
#[test]
fn empty_strings_roundtrip() {
    let dir = TempDir::new().unwrap();
    let path = test_path(&dir);
    let graph = DepGraph::new();

    let ctx = CompileContext {
        source_file: NormalizedPath::from(""),
        include_search: IncludeSearchPaths {
            iquote: vec![NormalizedPath::from("")],
            user: vec![NormalizedPath::from("")],
            system: vec![NormalizedPath::from("")],
            after: vec![NormalizedPath::from("")],
        },
        defines: vec![String::new()],
        undefines: Vec::new(),
        flags: vec![String::new()],
        force_includes: vec![NormalizedPath::from("")],
        unknown_flags: vec![String::new()],
        compiler_hash: zccache_hash::hash_bytes(b"test-fixture"),
    };
    let key = graph.register(ctx);

    // Empty path hash.
    let hash = zccache_hash::hash_bytes(b"");
    let hashes: std::collections::HashMap<NormalizedPath, ContentHash> =
        [(NormalizedPath::from(""), hash)].into_iter().collect();
    graph.update(
        &key,
        ScanResult {
            resolved: Vec::new(),
            unresolved: vec![String::new()],
            has_computed: false,
        },
        |p| hashes.get(&NormalizedPath::new(p)).copied(),
    );

    save_to_file(&graph, &path).unwrap();
    let loaded = load_from_file(&path).unwrap();

    assert_eq!(loaded.stats().context_count, 1);
    assert_eq!(loaded.get_state(&key), Some(ContextState::Warm));

    let snap = loaded.to_snapshot();
    assert_eq!(snap.contexts[0].source_file, "");
    assert_eq!(snap.contexts[0].defines, vec![""]);
    assert_eq!(snap.contexts[0].unresolved_includes, vec![""]);
}

/// File hashes must roundtrip with exact byte equality.
#[test]
fn file_hash_bytes_exact_roundtrip() {
    let dir = TempDir::new().unwrap();
    let path = test_path(&dir);
    let graph = DepGraph::new();

    let key = graph.register(make_ctx("/src/a.cpp"));
    let source_hash = zccache_hash::hash_bytes(b"specific source content 12345");
    let header_hash = zccache_hash::hash_bytes(b"specific header content 67890");

    let hashes: std::collections::HashMap<NormalizedPath, ContentHash> = [
        (NormalizedPath::from("/src/a.cpp"), source_hash),
        (NormalizedPath::from("/inc/b.h"), header_hash),
    ]
    .into_iter()
    .collect();

    graph.update(
        &key,
        ScanResult {
            resolved: vec![NormalizedPath::from("/inc/b.h")],
            unresolved: Vec::new(),
            has_computed: false,
        },
        |p| hashes.get(&NormalizedPath::new(p)).copied(),
    );

    save_to_file(&graph, &path).unwrap();
    let loaded = load_from_file(&path).unwrap();

    let snap = loaded.to_snapshot();
    let ctx = &snap.contexts[0];

    // Verify each hash byte-for-byte.
    for (snap_path, snap_hash) in &ctx.last_file_hashes {
        let expected = hashes.get(&NormalizedPath::from(snap_path)).unwrap();
        assert_eq!(
            snap_hash,
            expected.as_bytes(),
            "hash mismatch for {snap_path}"
        );
    }
}

/// Artifact key bytes must be identical after roundtrip.
#[test]
fn artifact_key_bytes_exact_roundtrip() {
    let dir = TempDir::new().unwrap();
    let path = test_path(&dir);
    let graph = DepGraph::new();

    let key = graph.register(make_ctx("/src/a.cpp"));
    let artifact = graph
        .update(
            &key,
            ScanResult {
                resolved: Vec::new(),
                unresolved: Vec::new(),
                has_computed: false,
            },
            super::dummy_hash,
        )
        .unwrap();

    save_to_file(&graph, &path).unwrap();
    let loaded = load_from_file(&path).unwrap();

    let snap = loaded.to_snapshot();
    let loaded_artifact_bytes = snap.contexts[0].artifact_key.unwrap();
    assert_eq!(
        &loaded_artifact_bytes,
        artifact.hash().as_bytes(),
        "artifact key bytes must be identical after roundtrip"
    );
}

/// Stats counters must reset to zero after load (not carry forward
/// stale hit/miss data).
#[test]
fn stats_reset_after_load() {
    let dir = TempDir::new().unwrap();
    let path = test_path(&dir);
    let graph = DepGraph::new();

    let key = graph.register(make_ctx("/src/a.cpp"));
    graph.update(
        &key,
        ScanResult {
            resolved: Vec::new(),
            unresolved: Vec::new(),
            has_computed: false,
        },
        super::dummy_hash,
    );
    // Generate some stats.
    graph.check(&key, super::always_fresh, super::dummy_hash);
    graph.check(&key, super::always_fresh, super::dummy_hash);
    assert_eq!(graph.stats().checks, 2);
    assert_eq!(graph.stats().hits, 2);

    save_to_file(&graph, &path).unwrap();
    let loaded = load_from_file(&path).unwrap();

    let stats = loaded.stats();
    assert_eq!(stats.checks, 0, "checks must reset on load");
    assert_eq!(stats.hits, 0, "hits must reset on load");
    assert_eq!(stats.misses, 0, "misses must reset on load");
}

/// `A4-09`: `rustc_check_metadata_compat` build aliases AND zero-extern leaf
/// rustc crates (`cfg-if`, `libc`, `build.rs`) must survive BOTH full
/// `depgraph.bin` save/load AND incremental `depgraph.entries/` persistence.
#[test]
fn rustc_check_metadata_compat_and_zero_extern_leaf_survive_snapshot_and_incremental_roundtrip() {
    let dir = TempDir::new().unwrap();
    let path_bin = dir.path().join("bin-roundtrip.bin");
    let path_inc = dir.path().join("inc-roundtrip.bin");
    let graph = DepGraph::new();

    let ctx_build = make_ctx("/src/build_compat.rs");
    let key_build = ctx_build.context_key();
    let compat_alias = crate::context::ContextKey::from_raw([0x99; 32]);
    let externs = vec![(
        "dep".to_string(),
        NormalizedPath::from("/target/debug/deps/libdep-1.rlib"),
    )];
    let reg_build = graph.register_rustc_with_key_and_root_result(
        key_build,
        ctx_build,
        None,
        externs.clone(),
        Some(compat_alias),
    );
    let build_art = graph
        .update(
            &reg_build.map_key,
            ScanResult {
                resolved: vec![NormalizedPath::from("/src/build_compat_inc.rs")],
                unresolved: Vec::new(),
                has_computed: false,
            },
            super::dummy_hash,
        )
        .expect("build context warm");

    // Zero-extern leaf rustc crate (e.g. cfg-if / build.rs).
    let ctx_leaf = make_ctx("/src/leaf_zero_extern.rs");
    let key_leaf = ctx_leaf.context_key();
    let reg_leaf = graph.register_rustc_with_key_and_root_result(
        key_leaf,
        ctx_leaf,
        None,
        Vec::new(),
        None,
    );
    let leaf_art = graph
        .update(
            &reg_leaf.map_key,
            ScanResult {
                resolved: Vec::new(),
                unresolved: Vec::new(),
                has_computed: false,
            },
            super::dummy_hash,
        )
        .expect("leaf context warm");

    // 1. Full snapshot (`depgraph.bin`) round-trip.
    save_to_file(&graph, &path_bin).unwrap();
    let loaded_bin = load_from_file(&path_bin).unwrap();
    let compat_map_key = reg_build.metadata_compat_map_key.expect("compat map key");
    let (verdict_bin, reason_bin, _) = loaded_bin.check_rustc_metadata_compat_diagnostic(
        &compat_map_key,
        &externs,
        super::always_fresh,
        super::dummy_hash,
    );
    assert!(
        matches!(verdict_bin, crate::CacheVerdict::Hit { artifact_key } if artifact_key == build_art),
        "metadata compat alias must survive depgraph.bin reload: {reason_bin}"
    );
    assert_eq!(
        loaded_bin.get_rustc_externs(&reg_leaf.map_key),
        Some(Vec::new()),
        "zero-extern leaf rustc crate must keep its rustc identity after depgraph.bin reload"
    );
    assert!(matches!(
        loaded_bin.check(&reg_leaf.map_key, super::always_fresh, super::dummy_hash),
        crate::CacheVerdict::Hit { artifact_key } if artifact_key == leaf_art
    ));

    // 2. Incremental journal (`depgraph.entries/`) round-trip.
    graph.persist_incremental(&path_inc).unwrap();
    let loaded_inc = load_from_file(&path_inc).unwrap();
    let (verdict_inc, reason_inc, _) = loaded_inc.check_rustc_metadata_compat_diagnostic(
        &compat_map_key,
        &externs,
        super::always_fresh,
        super::dummy_hash,
    );
    assert!(
        matches!(verdict_inc, crate::CacheVerdict::Hit { artifact_key } if artifact_key == build_art),
        "metadata compat alias must survive depgraph.entries reload: {reason_inc}"
    );
    assert_eq!(
        loaded_inc.get_rustc_externs(&reg_leaf.map_key),
        Some(Vec::new()),
        "zero-extern leaf rustc crate must keep its rustc identity after depgraph.entries reload"
    );
    assert_eq!(
        loaded_inc.get_includes(&reg_build.map_key),
        Some(vec![NormalizedPath::from("/src/build_compat_inc.rs")]),
        "compacted resolved_includes must restore losslessly from depgraph.entries"
    );
}

/// `A4-09`: `T1-3` compaction must run on `depgraph.entries/` (the primary
/// incremental journal), stripping non-compat `rustc_externs` while restoring
/// deduplicated `resolved_includes` cleanly on load.
#[test]
fn incremental_entries_apply_t1_3_compaction() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("inc-compact.bin");
    let graph = DepGraph::new();

    let ctx_plain = make_ctx("/src/plain_rustc.rs");
    let key_plain = ctx_plain.context_key();
    let reg = graph.register_rustc_with_key_and_root_result(
        key_plain,
        ctx_plain,
        None,
        vec![(
            "big_dep".to_string(),
            NormalizedPath::from("/target/debug/deps/libbig_dep.rlib"),
        )],
        None,
    );
    graph
        .update(
            &reg.map_key,
            ScanResult {
                resolved: vec![NormalizedPath::from("/src/helper.rs")],
                unresolved: Vec::new(),
                has_computed: false,
            },
            super::dummy_hash,
        )
        .expect("warm");

    graph.persist_incremental(&path).unwrap();
    let loaded = load_from_file(&path).unwrap();
    assert_eq!(
        loaded.get_rustc_externs(&reg.map_key),
        None,
        "non-compat rustc_externs must be compacted in depgraph.entries (T1-3 / A4-09)"
    );
    assert_eq!(
        loaded.get_includes(&reg.map_key),
        Some(vec![NormalizedPath::from("/src/helper.rs")]),
        "compacted resolved_includes must restore losslessly"
    );
}
