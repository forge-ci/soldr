//! Adversarial filesystem & strong-type guards for worktree operations
//! (soldr#5835, parent soldr#5818).
//!
//! Enforces both static source invariants and runtime adversarial behavior:
//! 1. `attest_snapshot` never loads whole artifacts via `fs::read` inside
//!    `scan_tree_manifest`, never hardcodes `Copy` when removing existing
//!    `dest_target_dir` in `checkout_delta_layer_1`, never stores raw `String`
//!    for `key_id` / `compat_key` / `toolchain_hash` / `lockfile_hash` /
//!    `superseded_by`, and separates `RequestedSnapshotBackend` from
//!    `RealizedSnapshotBackend`.
//! 2. `target_dedupe` replaces bare `dry_run: bool` with `DedupeMode`, drops
//!    raw `st_dev` gating (`store_dev == Some(id.dev)`), eliminates the
//!    `if !same_dev && !ctx.opts.dry_run` phantom-savings bug, and exits with
//!    0 files hashed and 0 `cow/` directories created on non-reflink volumes
//!    (ext4) in both `DryRun` and `Apply`.
//! 3. Runtime adversarial checks verify path-traversal `SnapshotKeyId`
//!    rejection, fail-closed `RealizedSnapshotBackend::parse_stored`, no
//!    silent downgrade from explicit `Btrfs`/`Reflink`, streaming manifest
//!    hashing accuracy, and SQLite row preservation when GC deletion fails.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime};

use crate::common;
use kernal_api::hash::Sha256Hasher;
use soldr_cli::core::CommandEnvExt as _;
use soldr_cli_remote::attest_snapshot::{
    RealizedSnapshotBackend, RequestedSnapshotBackend, Sha256Hex, SnapshotKey, SnapshotKeyId,
    SnapshotStore, DEFAULT_MAX_DELTA_BYTES, DELTA_LAYER_MARKER,
};

fn read_prod(rel_path: &str) -> String {
    let full = common::workspace_root().join(rel_path);
    let raw = fs::read_to_string(&full)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", full.display()));
    crate::cfg_test_strip::strip_cfg_test_items(&raw)
}

fn non_comment_lines(src: &str) -> Vec<&str> {
    src.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("//"))
        .collect()
}

fn extract_fn_body<'a>(src: &'a str, fn_sig_needle: &str) -> &'a str {
    let start = src
        .find(fn_sig_needle)
        .unwrap_or_else(|| panic!("expected function `{fn_sig_needle}` to exist"));
    let rest = &src[start..];
    let brace_open = rest
        .find('{')
        .unwrap_or_else(|| panic!("expected `{{` after `{fn_sig_needle}`"));
    let bytes = rest.as_bytes();
    let mut depth = 0usize;
    for (idx, &b) in bytes.iter().enumerate().skip(brace_open) {
        match b {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return &rest[..=idx];
                }
            }
            _ => {}
        }
    }
    rest
}

// ---------------------------------------------------------------------------
// 1. Static source guards for `attest_snapshot*`
// ---------------------------------------------------------------------------

#[test]
fn attest_snapshot_scan_tree_manifest_streams_without_fs_read() {
    let io_prod = read_prod("crates/soldr-cli-remote/src/attest_snapshot_io.rs");
    let body = extract_fn_body(&io_prod, "fn scan_tree_manifest(");
    let lines = non_comment_lines(body);
    assert!(
        !lines.iter().any(|l| l.contains("fs::read(")),
        "scan_tree_manifest must stream files with BufReader instead of fs::read OOM (soldr#5835)"
    );
    assert!(
        io_prod.contains("BufReader::with_capacity"),
        "attest_snapshot_io must use buffered streaming hashing"
    );
}

#[test]
fn attest_snapshot_checkout_delta_never_hardcodes_copy_deletion() {
    let prod = read_prod("crates/soldr-cli-remote/src/attest_snapshot.rs");
    let body = extract_fn_body(&prod, "pub async fn checkout_delta_layer_1(");
    let lines = non_comment_lines(body);
    assert!(
        !lines.iter().any(|l| l.contains("SnapshotBackend::Copy")
            || l.contains("RealizedSnapshotBackend::Copy")),
        "checkout_delta_layer_1 must classify existing dest_target_dir instead of hardcoding Copy deletion (ADV1-07)"
    );
    assert!(
        lines.iter().any(|l| l.contains("classify_tree_root(")),
        "checkout_delta_layer_1 must probe existing dest_target_dir via classify_tree_root"
    );
}

#[test]
fn attest_snapshot_types_forbid_raw_string_key_id_and_split_backends() {
    let types_prod = read_prod("crates/soldr-cli-remote/src/attest_snapshot_types.rs");
    let lines = non_comment_lines(&types_prod);
    for forbidden in [
        "pub key_id: String",
        "pub compat_key: String",
        "pub toolchain_hash: String",
        "pub lockfile_hash: String",
        "pub superseded_by: Option<String>",
        "pub enum SnapshotBackend",
    ] {
        assert!(
            !lines.iter().any(|l| l.contains(forbidden)),
            "attest_snapshot_types must not regress to `{forbidden}` (ST-08, ST-09)"
        );
    }
    assert!(types_prod.contains("pub enum RequestedSnapshotBackend"));
    assert!(types_prod.contains("pub enum RealizedSnapshotBackend"));
    assert!(types_prod.contains("pub key_id: SnapshotKeyId"));
    assert!(types_prod.contains("pub compat_key: Sha256Hex"));
}

#[test]
fn attest_snapshot_holds_persistent_wal_connection_with_bounds() {
    let prod = read_prod("crates/soldr-cli-remote/src/attest_snapshot.rs");
    assert!(
        prod.contains("WAL_AUTOCHECKPOINT_PAGES"),
        "SnapshotStore must configure wal_autocheckpoint"
    );
    assert!(
        prod.contains("WAL_JOURNAL_SIZE_LIMIT_BYTES"),
        "SnapshotStore must configure journal_size_limit"
    );
    assert!(
        prod.contains("SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE"),
        "SnapshotStore must enable SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE (Adv-6.4)"
    );
    assert!(
        prod.contains("DurabilityMode"),
        "SnapshotStore must respect DurabilityMode instead of unconditional synchronous=OFF (Adv-6.2)"
    );
    assert!(
        !non_comment_lines(&prod)
            .iter()
            .any(|l| l.contains("fn db(&self)")),
        "SnapshotStore must hold a persistent connection instead of reopening via self.db() per call"
    );
}

// ---------------------------------------------------------------------------
// 2. Static source guards for `target_dedupe.rs` and `docs/FILESYSTEMS.md`
// ---------------------------------------------------------------------------

#[test]
fn target_dedupe_uses_typed_mode_and_forbids_st_dev_and_dry_run_bypass() {
    let prod = read_prod("crates/soldr-cli/src/gc/target_dedupe.rs");
    let lines = non_comment_lines(&prod);
    assert!(
        prod.contains("pub(crate) enum DedupeMode"),
        "target_dedupe must define typed DedupeMode (ST-15)"
    );
    assert!(
        !lines
            .iter()
            .any(|l| l.contains("if !same_dev && !ctx.opts.dry_run")),
        "target_dedupe must not reintroduce dry-run phantom-savings bypass (ST-15)"
    );
    assert!(
        !lines.iter().any(|l| l.contains("store_dev == Some(id.dev)")),
        "target_dedupe must not gate reflinks on raw st_dev equality (breaks Btrfs cross-subvolume, ADV1-03)"
    );
    assert!(
        prod.contains("prove_reflink_for_file"),
        "target_dedupe must prove reflink-domain capability symmetrically before hashing"
    );
}

#[test]
fn docs_filesystems_documents_btrfs_subvolumes_nocow_hardlink_seal_and_zccache_ban() {
    let doc_path = common::workspace_root().join("docs/FILESYSTEMS.md");
    let doc = fs::read_to_string(&doc_path).expect("read docs/FILESYSTEMS.md");
    for required in [
        "f_fsid",
        "FS_NOCOW_FL",
        "#4382",
        "ZCCACHE_DISABLE",
        "subvolume",
    ] {
        assert!(
            doc.contains(required),
            "docs/FILESYSTEMS.md must document `{required}` (soldr#5835)"
        );
    }
}

// ---------------------------------------------------------------------------
// 3. Runtime adversarial guards for `attest_snapshot`
// ---------------------------------------------------------------------------

fn sha256_seed(seed: &str) -> Sha256Hex {
    Sha256Hex::from_bytes(*Sha256Hasher::digest(seed.as_bytes()).as_bytes())
}

fn adversarial_key(tree: &str) -> SnapshotKey {
    SnapshotKey {
        repo: "forge-ci/soldr".into(),
        tree_hash: tree.into(),
        toolchain_hash: sha256_seed("rustc-adv"),
        target_triple: soldr_cli::core::TargetTriple::X86_64_UNKNOWN_LINUX_GNU.into(),
        feature_set: BTreeSet::from(["default".into()]),
        lockfile_hash: sha256_seed("lock-adv"),
        dylint_driver_abi: None,
        codegen_env: BTreeMap::new(),
    }
}

#[test]
fn attest_snapshot_refuses_path_traversal_key_ids_and_unknown_stored_backends() {
    for bad in ["../escape", "../../etc/passwd", "a/b", "a\\b", ".dot", ""] {
        assert!(
            SnapshotKeyId::parse(bad).is_err(),
            "SnapshotKeyId must reject path-traversal key {bad:?}"
        );
    }
    for bad_backend in ["auto", "", "unknown", "Btrfs"] {
        assert!(
            RealizedSnapshotBackend::parse_stored(bad_backend).is_err(),
            "RealizedSnapshotBackend::parse_stored must fail closed on {bad_backend:?}"
        );
    }
}

#[test]
fn attest_snapshot_runtime_adversarial_invariants() {
    let rt = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio rt");
    rt.block_on(async {
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let store = SnapshotStore::open(tmp.path().join("store")).expect("open store");
        let src = tmp.path().join("src-target");
        fs::create_dir_all(src.join("debug/deps")).expect("mkdir");
        // >128 KiB payload to exercise multi-chunk streaming manifest hashing.
        let payload: Vec<u8> = (0..(140 * 1024)).map(|i| (i % 199) as u8).collect();
        fs::write(src.join("debug/deps/liblarge.rlib"), &payload).expect("write");

        let base = store
            .freeze(
                &src,
                &adversarial_key("tree-adv-1"),
                "main",
                RequestedSnapshotBackend::Copy,
                Some(100),
            )
            .await
            .expect("freeze copy base");
        assert_eq!(base.total_bytes, payload.len() as u64);

        // Explicit Btrfs against Copy base must refuse silent downgrade.
        let btrfs_dest = tmp.path().join("btrfs-dest");
        assert!(
            store
                .checkout_delta_layer_1(
                    &base.key_id,
                    &btrfs_dest,
                    DEFAULT_MAX_DELTA_BYTES,
                    RequestedSnapshotBackend::Btrfs,
                    Some(110),
                )
                .await
                .is_err(),
            "explicit Btrfs checkout must refuse silent downgrade"
        );
        assert!(!btrfs_dest.exists());

        // Check out valid Copy delta, verify streaming measure_delta matches.
        let ok_dest = tmp.path().join("nested-parent/ok-dest");
        let marker = store
            .checkout_delta_layer_1(
                &base.key_id,
                &ok_dest,
                DEFAULT_MAX_DELTA_BYTES,
                RequestedSnapshotBackend::Copy,
                Some(120),
            )
            .await
            .expect("checkout copy delta");
        assert_eq!(marker.depth, 1);
        assert!(ok_dest.join(DELTA_LAYER_MARKER).is_file());
        let status = store.measure_delta(&ok_dest, None).expect("measure delta");
        assert_eq!(status.reused_bytes, payload.len() as u64);
        assert_eq!(status.delta_bytes, 0);

        // Supersede base and flip its SQLite backend to `btrfs` so GC deletion
        // fails; verify GC returns Err and preserves the SQLite row!
        let _newer = store
            .freeze(
                &src,
                &adversarial_key("tree-adv-2"),
                "main",
                RequestedSnapshotBackend::Copy,
                Some(200),
            )
            .await
            .expect("freeze superseding base");
        let db_path = tmp.path().join("store/snapshots.sqlite3");
        let rw = soldr_cache::cache_lib::sqlite_open::open_wal(&db_path, Duration::from_secs(5))
            .expect("open db");
        rw.execute(
            "UPDATE snapshots SET backend = 'btrfs' WHERE key_id = ?1",
            [base.key_id.as_str()],
        )
        .expect("flip backend");
        drop(rw);

        assert!(
            store.gc(10, u64::MAX).await.is_err(),
            "GC must fail when btrfs subvolume deletion fails"
        );
        assert!(
            store.get_by_key(&base.key_id).expect("query row").is_some(),
            "GC must preserve SQLite row when on-disk deletion fails"
        );
    });
}

// ---------------------------------------------------------------------------
// 4. Runtime adversarial guard for `target_dedupe` via `soldr gc dedupe`
// ---------------------------------------------------------------------------

fn write_old_artifact(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    fs::write(path, bytes).expect("write");
    let old = SystemTime::now() - Duration::from_secs(10 * 86_400);
    kernal_api::fs::set_file_mtime(path, kernal_api::fs::FileTime::from_system_time(old))
        .expect("set mtime");
}

#[test]
fn target_dedupe_cli_exits_with_zero_hashes_and_zero_cow_dirs_on_non_reflink_volume() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let soldr_home = tmp.path().join("soldr-home");
    let target_a = tmp.path().join("wt-a/target");
    let target_b = tmp.path().join("wt-b/target");
    let payload = vec![0xABu8; 32 * 1024];
    write_old_artifact(&target_a.join("debug/deps/libadv-1.rlib"), &payload);
    write_old_artifact(&target_b.join("debug/deps/libadv-1.rlib"), &payload);
    write_old_artifact(&target_a.join("debug/build/adv-1/out/gen.rs"), &payload);
    write_old_artifact(&target_b.join("debug/build/adv-1/out/gen.rs"), &payload);

    let can_reflink =
        soldr_platform::fs::delivery_probe::probe_delivery_capability(&target_a, &target_b)
            == soldr_platform::fs::delivery_probe::DeliveryCapability::Reflink;
    if can_reflink {
        // Reflink-capable filesystem (btrfs/XFS/APFS/ReFS): non-reflink fast
        // exit is exercised deterministically by unit tests in target_dedupe_tests.
        return;
    }

    for dry_run in [true, false] {
        let mut cmd = Command::new(common::soldr_bin());
        cmd.arg("gc").arg("dedupe").arg("--json");
        if dry_run {
            cmd.arg("--dry-run");
        }
        cmd.arg(&target_a).arg(&target_b);
        cmd.env_key(soldr_cli::core::EnvKey::SoldrHome, &soldr_home);
        let output = cmd.output().expect("spawn soldr gc dedupe");
        assert!(
            output.status.success(),
            "soldr gc dedupe (dry_run={dry_run}) failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let parsed: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("parse gc dedupe json");
        let report = &parsed["report"];
        assert_eq!(
            report["files_hashed"].as_u64(),
            Some(0),
            "ext4/non-reflink volume must hash 0 files (dry_run={dry_run}): {report}"
        );
        assert_eq!(
            report["bytes_saved"].as_u64(),
            Some(0),
            "ext4/non-reflink volume must report 0 phantom bytes_saved (dry_run={dry_run}): {report}"
        );
        assert!(
            !soldr_home.join("target-store/cow").exists(),
            "ext4/non-reflink volume must create 0 cow/ directories (dry_run={dry_run})"
        );
    }
}
