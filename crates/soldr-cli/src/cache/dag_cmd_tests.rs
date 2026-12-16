use super::*;
use kernal_api::fs::TemporaryDirectory as TempDir;

#[test]
fn dag_seal_verify_resolve_and_gc_roundtrip() {
    let dir = TempDir::new().expect("tempdir");
    let store_root = dir.path().join("dag");
    let payload_path = dir.path().join("payload.bin");
    std::fs::write(&payload_path, b"merkle-dag-cli-roundtrip-payload").expect("write payload");

    run_cache_dag_command(
        CacheDagArgs {
            store: Some(store_root.clone()),
            command: CacheDagSubcommand::Seal {
                payload: payload_path,
                repo: "forge-ci/soldr".to_owned(),
                branch: "main".to_owned(),
                commit: "aaaa1111".to_owned(),
                tree_id: "tree1111".to_owned(),
                compat_key: "compat-v1".to_owned(),
                toolchain_hash: "tc-1".to_owned(),
                target_triple: "x86_64-unknown-linux-gnu".to_owned(),
                profile: "dev".to_owned(),
                layout: "new".to_owned(),
                lockfile_hash: "lock-1".to_owned(),
                parent: Vec::new(),
                json: true,
            },
        },
        false,
    )
    .expect("seal succeeds");

    let store = DagStore::open(&store_root).expect("open store");
    let resolved = store
        .resolve_base(&ResolveQuery {
            repo: "forge-ci/soldr".to_owned(),
            compat_key: "compat-v1".to_owned(),
            soft_family_key: None,
            git_ancestors: vec!["aaaa1111".to_owned()],
            min_trust_tier: TrustTier::Unverified,
        })
        .expect("resolve query")
        .expect("block found");
    let block_id = resolved.block.block_id.clone();

    run_cache_dag_command(
        CacheDagArgs {
            store: Some(store_root.clone()),
            command: CacheDagSubcommand::Verify {
                block_id: block_id.clone(),
                check_chunks: true,
                json: true,
            },
        },
        false,
    )
    .expect("verify succeeds");

    run_cache_dag_command(
        CacheDagArgs {
            store: Some(store_root),
            command: CacheDagSubcommand::Gc {
                block_id,
                json: true,
            },
        },
        false,
    )
    .expect("gc succeeds");
}

#[test]
fn materialize_and_audit_commands_succeed() {
    let dir = TempDir::new().expect("tempdir");
    let src = dir.path().join("src-target");
    let dst = dir.path().join("dst-target");
    let cargo_home = dir.path().join("cargo-home");
    std::fs::create_dir_all(src.join("debug/.fingerprint/demo-1234")).expect("mkdir fp");
    std::fs::create_dir_all(src.join("debug/deps")).expect("mkdir deps");
    std::fs::create_dir_all(&cargo_home).expect("mkdir cargo home");
    std::fs::write(src.join("debug/deps/libdemo.rlib"), b"rlib").expect("write rlib");
    std::fs::write(
        src.join("debug/.fingerprint/demo-1234/invoked.timestamp"),
        b"",
    )
    .expect("write ts");

    run_cache_materialize_command(
        CacheMaterializeArgs {
            src,
            dst: dst.clone(),
            json: true,
        },
        false,
    )
    .expect("materialize succeeds");

    run_cache_audit_command(
        CacheAuditArgs {
            target: dst,
            cargo_home: Some(cargo_home),
            expected_root: None,
            forward: true,
            reverse: false,
            cargo_dirty_json: None,
            soldr_outcomes_json: None,
            json: true,
        },
        false,
    )
    .expect("audit succeeds");
}
