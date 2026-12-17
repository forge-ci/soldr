//! Host-shared `bin/` and `sdk/` deduplication tests (soldr#4744).

use super::*;
use crate::core::{ScopeId, SoldrPaths};
use crate::fetch::manifest_lookup::{AssetTransport, ManifestEntry};
use crate::platform::fs::identity;
use std::sync::atomic::{AtomicUsize, Ordering};

fn unscoped_with_shared(root: PathBuf, shared_tools_root: PathBuf) -> SoldrPaths {
    let mut paths = SoldrPaths::with_root(root);
    paths.shared_tools_root = shared_tools_root;
    paths
}

fn runtime() -> kernal_api::rt::tokio::runtime::Runtime {
    kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// RED -> GREEN for soldr#4744:
/// Two unscoped runs with distinct `SOLDR_CACHE_DIR` roots sharing one
/// `shared_tools_root` extract a `bin/` tool once and share the same on-disk
/// inodes via the host-shared extracted-tree store.
#[test]
fn distinct_unscoped_roots_share_hardlinked_bin_inodes() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let shared_home = dir.path().join("host-home-soldr");
    let root_a = dir.path().join("cache-a");
    let root_b = dir.path().join("cache-b");
    let paths_a = unscoped_with_shared(root_a.clone(), shared_home.clone());
    let paths_b = unscoped_with_shared(root_b.clone(), shared_home.clone());

    assert_eq!(
        paths_a.default_extract_cache_dir(),
        shared_home.join("proxy/trees")
    );
    assert_eq!(
        paths_b.default_extract_cache_dir(),
        shared_home.join("proxy/trees")
    );

    runtime().block_on(async {
        let bin_sha = sha256_of(b"pinned-tool-archive-fixture");
        let bin_extracts = AtomicUsize::new(0);
        let bin_a = paths_a.bin.join("reld-0.9.0");
        let bin_b = paths_b.bin.join("reld-0.9.0");
        fs::create_dir_all(&bin_a).unwrap();
        fs::create_dir_all(&bin_b).unwrap();

        for (paths, dest) in [(&paths_a, &bin_a), (&paths_b, &bin_b)] {
            pinned(paths, &bin_sha, "pinned-tool/1", "", dest, async |tree| {
                bin_extracts.fetch_add(1, Ordering::Relaxed);
                fs::write(tree.join("reld"), b"fake-reld-binary")?;
                Ok(())
            })
            .await
            .unwrap();
        }
        assert_eq!(
            bin_extracts.load(Ordering::Relaxed),
            1,
            "second unscoped cache root must hit the shared extracted-tree cache without re-extracting"
        );
        assert!(shared_home.join("proxy/trees/v1").is_dir());
        assert!(!root_a.join("proxy/trees").exists() && !root_b.join("proxy/trees").exists());

        let reld_a = bin_a.join("reld");
        let reld_b = bin_b.join("reld");
        assert_eq!(fs::read(&reld_a).unwrap(), b"fake-reld-binary");
        assert_eq!(fs::read(&reld_b).unwrap(), b"fake-reld-binary");

        if os() != HostOs::Windows {
            assert!(
                identity::same_file(&reld_a, &reld_b),
                "bin/ payloads across distinct SOLDR_CACHE_DIR roots must share the same inode"
            );
            let bin_id = identity::hardlink_identity(&fs::metadata(&reld_a).unwrap()).unwrap();
            assert!(
                bin_id.links >= 3,
                "expected store + root_a + root_b links for bin/, got {}",
                bin_id.links
            );
        }
    });
}

/// RED -> GREEN for soldr#4744:
/// Two unscoped runs with distinct `SOLDR_CACHE_DIR` roots sharing one
/// `shared_tools_root` extract a catalogue `sdk/` bundle once and share the
/// same on-disk inodes via the host-shared extracted-tree store.
#[test]
fn distinct_unscoped_roots_share_hardlinked_sdk_inodes() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let shared_home = dir.path().join("host-home-soldr");
    let root_a = dir.path().join("cache-a");
    let root_b = dir.path().join("cache-b");
    let paths_a = unscoped_with_shared(root_a.clone(), shared_home.clone());
    let paths_b = unscoped_with_shared(root_b.clone(), shared_home.clone());

    runtime().block_on(async {
        let sdk_archive = b"sdk-archive-fixture-bytes";
        let sdk_sha = sha256_of(sdk_archive);
        let sdk_entry = ManifestEntry {
            owner: "zackees".into(),
            repo: "soldr-toolchain".into(),
            tag: "assets".into(),
            asset: "xwin-cache.tar.zst".into(),
            transport: AssetTransport::Direct { urls: Vec::new() },
            sha256: sdk_sha.clone(),
            size_bytes: sdk_archive.len() as u64,
            min_client_version: None,
            source_path: None,
        };
        // Pre-seed the verified archive blob into root_a's catalogue cache so the
        // first root extracts without touching the network, and root_b must hit
        // the host-shared extracted-tree store with zero catalogue cache at all.
        let cached_blob = paths_a.cache.join("catalogue-v2/assets").join(&sdk_sha);
        fs::create_dir_all(cached_blob.parent().unwrap()).unwrap();
        fs::write(&cached_blob, sdk_archive).unwrap();

        let sdk_extracts = AtomicUsize::new(0);
        let sdk_a = paths_a.root.join("sdk/x86_64-pc-windows-msvc/xwin/0.7.0");
        let sdk_b = paths_b.root.join("sdk/x86_64-pc-windows-msvc/xwin/0.7.0");
        fs::create_dir_all(&sdk_a).unwrap();
        fs::create_dir_all(&sdk_b).unwrap();

        for (paths, dest) in [(&paths_a, &sdk_a), (&paths_b, &sdk_b)] {
            catalogue(paths, &sdk_entry, "xwin-tar-zst/1", "", dest, |_, tree| {
                sdk_extracts.fetch_add(1, Ordering::Relaxed);
                fs::create_dir_all(tree.join("sdk/include"))?;
                fs::write(tree.join("sdk/include/windows.h"), b"/* sdk */")?;
                Ok(())
            })
            .await
            .unwrap();
        }
        assert_eq!(
            sdk_extracts.load(Ordering::Relaxed),
            1,
            "second unscoped cache root must hit the shared SDK tree without re-downloading or re-extracting"
        );
        assert!(
            !paths_b.cache.join("catalogue-v2").exists(),
            "second root must not populate a duplicate catalogue blob cache on a shared tree hit"
        );
        assert!(shared_home.join("proxy/trees/v1").is_dir());
        assert!(!root_a.join("proxy/trees").exists() && !root_b.join("proxy/trees").exists());

        let hdr_a = sdk_a.join("sdk/include/windows.h");
        let hdr_b = sdk_b.join("sdk/include/windows.h");
        assert_eq!(fs::read(&hdr_a).unwrap(), b"/* sdk */");
        assert_eq!(fs::read(&hdr_b).unwrap(), b"/* sdk */");

        if os() != HostOs::Windows {
            assert!(
                identity::same_file(&hdr_a, &hdr_b),
                "sdk/ payloads across distinct SOLDR_CACHE_DIR roots must share the same inode"
            );
            let sdk_id = identity::hardlink_identity(&fs::metadata(&hdr_a).unwrap()).unwrap();
            assert!(
                sdk_id.links >= 3,
                "expected store + root_a + root_b links for sdk/, got {}",
                sdk_id.links
            );
        }
    });
}

/// RED -> GREEN for soldr#4744:
/// When `~/.soldr/bin` and `~/.soldr/sdk` already contain stamped installs, an
/// unscoped distinct `SOLDR_CACHE_DIR` reuses them in place via
/// `shared_tools_root` without copying or hitting the network, whereas
/// `SoldrPaths::with_root` and `SoldrPaths::scoped` stay strictly isolated.
#[test]
fn unscoped_root_reuses_stamped_shared_bin_and_sdk_while_with_root_and_scoped_stay_isolated() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let shared_home = dir.path().join("host-home-soldr");
    let root_a = dir.path().join("private-cache-a");

    // 1. Seed a stamped managed LLVM in `shared_home/bin/`.
    let shared_paths = SoldrPaths::with_root(shared_home.clone());
    let shared_llvm = crate::fetch::managed_llvm_install_dir(&shared_paths);
    fs::create_dir_all(shared_llvm.join("hardlinked/bin")).unwrap();
    fs::write(
        shared_llvm.join(".complete"),
        "21.1.5\nexec-bits\nhost-libs\n",
    )
    .unwrap();

    // 2. Seed a stamped syslib bundle in `shared_home/bin/syslib/`.
    let shared_syslib = shared_home.join("bin/syslib/cmake/4.3.4/linux-x64-gnu");
    fs::create_dir_all(shared_syslib.join("package/bin")).unwrap();
    fs::write(shared_syslib.join(".complete"), "cmake 4.3.4 linux-x64-gnu").unwrap();

    // 3. Seed a stamped xwin SDK in `shared_home/sdk/`.
    let shared_xwin = shared_home
        .join("sdk/x86_64-pc-windows-msvc/xwin")
        .join(crate::fetch::xwin_cache::MANAGED_XWIN_CACHE_VERSION);
    fs::create_dir_all(shared_xwin.join("xwin/crt")).unwrap();
    fs::create_dir_all(shared_xwin.join("xwin/sdk")).unwrap();
    fs::write(
        shared_xwin.join(".complete"),
        crate::fetch::xwin_cache::MANAGED_XWIN_CACHE_VERSION,
    )
    .unwrap();

    let paths_a = unscoped_with_shared(root_a.clone(), shared_home.clone());

    // Unscoped distinct SOLDR_CACHE_DIR hits shared_home/bin and shared_home/sdk in place.
    assert_eq!(
        crate::fetch::llvm_background::managed_llvm_lower_dir(&paths_a),
        Some(shared_llvm.clone())
    );
    runtime().block_on(async {
        let sysroot = crate::fetch::syslib_common::ensure_syslib_bundle(
            &paths_a,
            "cmake",
            "4.3.4",
            "linux-x64-gnu",
        )
        .await
        .unwrap();
        assert_eq!(sysroot, shared_syslib.join("package"));

        let xwin_location =
            crate::fetch::xwin_cache::ensure_xwin_cache(&paths_a, "x86_64-pc-windows-msvc")
                .await
                .unwrap();
        assert!(
            xwin_location.is_read_only_lower(),
            "xwin served from shared_tools_root must be tagged ReadOnlyLower"
        );
        assert_eq!(xwin_location.as_path(), shared_xwin.join("xwin"));
    });
    assert!(
        !root_a.join("bin").exists() && !root_a.join("sdk").exists(),
        "in-place reuse from shared_tools_root must not duplicate files into root_a"
    );

    // `SoldrPaths::with_root` (unit tests) must stay strictly isolated.
    let synthetic = SoldrPaths::with_root(root_a.clone());
    assert_eq!(
        crate::fetch::llvm_background::managed_llvm_lower_dir(&synthetic),
        None
    );

    // `SoldrPaths::scoped` (soldr#4308) must stay strictly isolated and never
    // see or write under `shared_home`.
    let scoped = paths_a.scoped(&ScopeId::sanitize("job-99").unwrap());
    assert_eq!(scoped.shared_tools_root, scoped.root);
    assert_eq!(
        crate::fetch::llvm_background::managed_llvm_lower_dir(&scoped),
        None
    );
    assert_eq!(
        scoped.default_extract_cache_dir(),
        root_a.join("proxy/trees")
    );
}

/// RED -> GREEN for soldr#4744:
/// `SoldrPaths::with_root` and `SoldrPaths::scoped` never write into a host
/// `$HOME/.soldr` shared tools root during extraction.
#[test]
fn with_root_and_scoped_extractions_never_write_under_host_shared_tools_root() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let host_home_soldr = dir.path().join("host-home-soldr");
    let synthetic_root = dir.path().join("unit-test-root");
    let scoped_base_root = dir.path().join("scoped-base");

    let synthetic = SoldrPaths::with_root(synthetic_root.clone());
    let base = unscoped_with_shared(scoped_base_root.clone(), host_home_soldr.clone());
    let scoped = base.scoped(&ScopeId::sanitize("iso-1").unwrap());

    runtime().block_on(async {
        let sha = sha256_of(b"isolation-fixture");
        let dest_syn = synthetic.bin.join("tool-1");
        let dest_scoped = scoped.bin.join("tool-1");
        fs::create_dir_all(&dest_syn).unwrap();
        fs::create_dir_all(&dest_scoped).unwrap();

        pinned(
            &synthetic,
            &sha,
            "pinned-tool/1",
            "",
            &dest_syn,
            async |tree| {
                fs::write(tree.join("bin"), b"ok")?;
                Ok(())
            },
        )
        .await
        .unwrap();

        pinned(
            &scoped,
            &sha,
            "pinned-tool/1",
            "",
            &dest_scoped,
            async |tree| {
                fs::write(tree.join("bin"), b"ok")?;
                Ok(())
            },
        )
        .await
        .unwrap();
    });

    assert!(
        !host_home_soldr.exists(),
        "with_root and scoped runs must never create or write under $HOME/.soldr"
    );
    assert!(synthetic_root.join("proxy/trees/v1").is_dir());
    assert!(scoped_base_root.join("proxy/trees/v1").is_dir());
}
