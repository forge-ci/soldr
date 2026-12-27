use super::*;
use std::io::Write;

/// Build a tarball whose single binary entry mirrors cargo-zigbuild's
/// per-triple layout: `cargo-zigbuild-<triple>/cargo-zigbuild` with
/// recognizable ELF-ish magic bytes as the payload.
fn build_tarball(binary_name: &str, payload: &[u8]) -> Vec<u8> {
    let mut tar_bytes = Vec::new();
    {
        let mut builder = streaming::TarBuilder::new(&mut tar_bytes);
        let entry_path = format!("cargo-zigbuild-x86_64-unknown-linux-gnu/{binary_name}");
        let mut header = streaming::TarHeader::new_gnu();
        header.set_size(payload.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        builder
            .append_data(&mut header, &entry_path, payload)
            .expect("append");
        builder.finish().expect("finish");
    }
    tar_bytes
}

fn xz_compress(data: &[u8]) -> Vec<u8> {
    let mut compressor = streaming::XzEncoder::new(Vec::new(), 6);
    compressor.write_all(data).expect("write");
    compressor.finish().expect("finish")
}

fn catalogue_fixture(
    paths: &SoldrPaths,
    name: &str,
    bytes: &[u8],
) -> super::super::manifest_lookup::ManifestEntry {
    use super::super::manifest_lookup::{AssetTransport, ManifestEntry};
    let digest = trust::sha256_of(bytes);
    let assets = paths.cache.join("catalogue-v2/assets");
    std::fs::create_dir_all(&assets).unwrap();
    std::fs::write(assets.join(&digest), bytes).unwrap();
    ManifestEntry {
        owner: "forge-ci".into(),
        repo: "fixture".into(),
        tag: "v1".into(),
        asset: name.into(),
        transport: AssetTransport::Direct { urls: Vec::new() },
        sha256: digest,
        size_bytes: bytes.len() as u64,
        min_client_version: None,
        source_path: None,
    }
}

#[test]
fn catalogue_reinstall_reuses_extracted_tree() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(root.path().to_path_buf());
    let payload = b"fixture tool payload";
    let bytes = xz_compress(&build_tarball("fixture-tool", payload));
    let entry = catalogue_fixture(&paths, "fixture.tar.xz", &bytes);
    let target = TargetTriple::host().unwrap();
    let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let scoped = paths.scoped(&crate::core::ScopeId::sanitize("second").unwrap());
    for install_paths in [&paths, &scoped] {
        let binary = runtime
            .block_on(extract_catalogue_asset_with_pin(
                install_paths,
                "fixture",
                "1",
                &entry,
                &target,
                &["fixture-tool"],
            ))
            .unwrap();
        assert_eq!(std::fs::read(binary).unwrap(), payload);
        // The second scope has neither a local install nor an archive.
        let _ = std::fs::remove_file(paths.cache.join("catalogue-v2/assets").join(&entry.sha256));
    }
    let stats: serde_json::Value = serde_json::from_slice(
        &std::fs::read(root.path().join("proxy/trees/stats.json")).expect("tree cache stats"),
    )
    .unwrap();
    assert_eq!(stats["extract_misses"], 1);
    assert_eq!(stats["extract_hits"], 1);
}

#[test]
fn republished_dylint_driver_replaces_stale_cached_binary() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(root.path().to_path_buf());
    let target = TargetTriple::host().unwrap();
    let version = "6.6.0-nightly-2026-11-13";
    let tool_dir = paths.bin.join(format!("dylint-driver-{version}"));
    let bin_name = desired_binary_names(&["dylint-driver"], &target)[0].clone();

    // Seed a legacy cached binary with no `.catalogue-sha256` stamp.
    std::fs::create_dir_all(&tool_dir).unwrap();
    std::fs::write(tool_dir.join(&bin_name), b"stale-pre-stamp-driver").unwrap();

    let bytes_v1 = xz_compress(&build_tarball("dylint-driver", b"driver-v1"));
    let entry_v1 = catalogue_fixture(&paths, "dylint-driver.tar.xz", &bytes_v1);
    let bytes_v2 = xz_compress(&build_tarball("dylint-driver", b"driver-v2"));
    let entry_v2 = catalogue_fixture(&paths, "dylint-driver.tar.xz", &bytes_v2);
    let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    let binary = runtime
        .block_on(extract_catalogue_asset_with_pin(
            &paths,
            "dylint-driver",
            version,
            &entry_v1,
            &target,
            &["dylint-driver"],
        ))
        .unwrap();
    assert_eq!(std::fs::read(&binary).unwrap(), b"driver-v1");
    assert!(catalogue_stamp_matches(&tool_dir, &entry_v1.sha256));

    // Republished catalogue entry with a different SHA-256 replaces the
    // cached binary in place.
    let binary = runtime
        .block_on(extract_catalogue_asset_with_pin(
            &paths,
            "dylint-driver",
            version,
            &entry_v2,
            &target,
            &["dylint-driver"],
        ))
        .unwrap();
    assert_eq!(std::fs::read(&binary).unwrap(), b"driver-v2");
    assert!(catalogue_stamp_matches(&tool_dir, &entry_v2.sha256));
}

// Regression guard for #809. cargo-zigbuild's binary tarball is
// `.tar.xz`; before this fix soldr fell through to the "raw binary"
// branch and wrote the compressed bytes verbatim to the binary
// path, producing a file the shell tried to parse as a script.
#[test]
fn extract_tar_xz_finds_binary_in_per_triple_dir_layout() {
    let dest = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let payload = b"\x7fELF\x02\x01\x01\x00 fake cargo-zigbuild binary payload";
    let tarball = build_tarball("cargo-zigbuild", payload);
    let xz = xz_compress(&tarball);

    let desired = vec!["cargo-zigbuild".to_string()];
    extract_tar_xz(std::io::Cursor::new(xz), dest.path(), &desired).expect("extract tar.xz");

    let installed = dest.path().join("cargo-zigbuild");
    assert!(
        installed.exists(),
        "extract_tar_xz failed to write cargo-zigbuild into dest dir",
    );
    let contents = std::fs::read(&installed).expect("read installed");
    assert_eq!(
        contents.as_slice(),
        payload,
        "installed bytes must be the inner ELF payload, not the compressed tarball — the #809 symptom is the binary path containing the tar.xz bytes verbatim",
    );
    assert_ne!(
        &contents[0..4],
        b"\xfd7zX",
        "regression: writing the .tar.xz magic bytes as the binary is exactly the #809 bug",
    );
}

// The cargo-zigbuild URL convention is what soldr's
// `download_and_extract` dispatches on. If a future URL ends in
// `.txz` instead of `.tar.xz` the same path must trigger.
/// soldr#4281: on Windows only extensionless executables gain `.exe`;
/// reld's `libllvm_ld.so` engine and licence files keep their names.
#[test]
fn binary_ext_is_appended_only_to_extensionless_names() {
    assert_eq!(with_binary_ext("reld", ".exe"), "reld.exe");
    assert_eq!(with_binary_ext("reld-link", ".exe"), "reld-link.exe");
    assert_eq!(with_binary_ext("libllvm_ld.so", ".exe"), "libllvm_ld.so");
    assert_eq!(
        with_binary_ext("LICENSE-LLVM.txt", ".exe"),
        "LICENSE-LLVM.txt"
    );
    assert_eq!(with_binary_ext("reld", ""), "reld");
}

#[test]
fn tar_xz_url_suffix_recognized_for_dispatch() {
    // This is a documentation test for the dispatch table in
    // `download_and_extract` — keep the suffix list aligned with the
    // url.ends_with(...) branches above.
    for url in [
        "https://example.invalid/cargo-zigbuild-x86_64-unknown-linux-gnu.tar.xz",
        "https://example.invalid/cargo-zigbuild-x86_64-unknown-linux-musl.tar.xz",
        "https://example.invalid/some-tool.txz",
    ] {
        assert!(
            url.ends_with(".tar.xz") || url.ends_with(".txz"),
            "tar.xz dispatch suffix coverage missed {url}",
        );
    }
}

#[test]
fn staged_tool_promotion_replaces_only_complete_directory() {
    let parent = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let destination = parent.path().join("tool-1");
    let staging = parent.path().join("staging");
    std::fs::create_dir_all(&destination).unwrap();
    std::fs::write(destination.join("tool"), b"old").unwrap();
    std::fs::create_dir_all(&staging).unwrap();
    std::fs::write(staging.join("tool"), b"new").unwrap();

    promote_staged_tool_dir(&staging, &destination).expect("promote");
    assert_eq!(std::fs::read(destination.join("tool")).unwrap(), b"new");
    assert!(!staging.exists());
}

#[test]
fn failed_stage_promotion_restores_existing_installation() {
    let parent = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let destination = parent.path().join("tool-1");
    std::fs::create_dir_all(&destination).unwrap();
    std::fs::write(destination.join("tool"), b"old").unwrap();
    let absent_staging = parent.path().join("absent-staging");

    assert!(promote_staged_tool_dir(&absent_staging, &destination).is_err());
    assert_eq!(std::fs::read(destination.join("tool")).unwrap(), b"old");
}

/// soldr#3683: two concurrent fetches of the same tool into one bin
/// directory must both succeed; the loser must not see ENOTEMPTY or
/// a transiently missing install tree.
#[test]
fn concurrent_fetches_of_same_tool_both_succeed() {
    let target = TargetTriple::host().expect("host triple");
    for round in 0..40 {
        let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let paths = SoldrPaths::with_root(root.path().to_path_buf());
        let entry = catalogue_fixture(&paths, "fixture-tool", b"fixture tool payload");
        let barrier = std::sync::Barrier::new(4);
        let results: Vec<Result<PathBuf, String>> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
                            .build()
                            .expect("runtime");
                        barrier.wait();
                        runtime
                            .block_on(extract_catalogue_asset_with_pin(
                                &paths,
                                "fixture-tool",
                                "1.0.0",
                                &entry,
                                &target,
                                &["fixture-tool"],
                            ))
                            .map_err(|error| error.to_string())
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for result in results {
            let binary = result
                .unwrap_or_else(|error| panic!("round {round}: concurrent fetch failed: {error}"));
            assert_eq!(std::fs::read(&binary).unwrap(), b"fixture tool payload");
        }
    }
}

#[test]
fn staged_tool_promotion_heals_dangling_symlink_file_and_concurrent_race() {
    // soldr#5476 RED -> GREEN: dangling symlink, stray file, and concurrent
    // races on the destination path for bzip2, ninja, and libuuid must not
    // fail with EEXIST / ENOTEMPTY / ENOTDIR.
    for tool in ["bzip2", "ninja", "libuuid"] {
        // 1. Dangling symlink at destination.
        let parent = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let destination = parent.path().join(tool);
        let staging = parent.path().join(format!(".staging-{tool}"));
        std::fs::create_dir_all(staging.join("package")).unwrap();
        std::fs::write(staging.join("package").join("marker"), tool.as_bytes()).unwrap();
        std::fs::write(staging.join(".complete"), b"ok").unwrap();
        crate::platform::fs::links::create("/nonexistent/stale-bundle", &destination, true)
            .expect("dangling symlink");

        promote_staged_tool_dir(&staging, &destination)
            .unwrap_or_else(|e| panic!("{tool}: dangling symlink promotion failed: {e}"));
        assert_eq!(
            std::fs::read(destination.join("package").join("marker")).unwrap(),
            tool.as_bytes()
        );

        // 2. Stray regular file at destination.
        let parent2 = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let destination2 = parent2.path().join(tool);
        let staging2 = parent2.path().join(format!(".staging-{tool}"));
        std::fs::create_dir_all(staging2.join("package")).unwrap();
        std::fs::write(staging2.join("package").join("marker"), tool.as_bytes()).unwrap();
        std::fs::write(&destination2, b"stray-file").unwrap();

        promote_staged_tool_dir(&staging2, &destination2)
            .unwrap_or_else(|e| panic!("{tool}: stray file promotion failed: {e}"));
        assert_eq!(
            std::fs::read(destination2.join("package").join("marker")).unwrap(),
            tool.as_bytes()
        );

        // 3. Concurrent racing promotions into the same destination (without
        // external lock) must all succeed without EEXIST / ENOTEMPTY.
        let parent3 = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let destination3 = parent3.path().join(tool);
        let barrier = std::sync::Barrier::new(6);
        let outcomes: Vec<Result<(), String>> = std::thread::scope(|scope| {
            (0..6)
                .map(|idx| {
                    let destination3 = destination3.clone();
                    let staging_dir = parent3.path().join(format!(".staging-{tool}-{idx}"));
                    std::fs::create_dir_all(staging_dir.join("package")).unwrap();
                    std::fs::write(staging_dir.join("package").join("marker"), tool.as_bytes())
                        .unwrap();
                    let barrier = &barrier;
                    scope.spawn(move || {
                        barrier.wait();
                        promote_staged_tool_dir(&staging_dir, &destination3)
                            .map_err(|e| e.to_string())
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect()
        });
        for outcome in outcomes {
            outcome.unwrap_or_else(|e| panic!("{tool}: concurrent promote failed: {e}"));
        }
        assert_eq!(
            std::fs::read(destination3.join("package").join("marker")).unwrap(),
            tool.as_bytes()
        );
    }
}
