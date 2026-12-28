use super::*;
use std::time::Duration;

#[test]
fn partial_gnu_linux_bundle_misses_with_stamp_and_siblings_present() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let package = root.path().join("package");
    let bin = package.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let linker = bin.join("x86_64-conda-linux-gnu-ld");
    let compiler = bin.join("x86_64-conda-linux-gnu-gcc");
    fs::write(&linker, b"linker").unwrap();
    fs::write(&compiler, b"compiler").unwrap();
    let stamp = root.path().join(".complete");
    fs::write(&stamp, "legacy sentinel").unwrap();
    assert!(SyslibKind::GnuLinuxToolchain.uses_inventory_seal());
    assert!(!SyslibKind::Zstd.uses_inventory_seal());
    assert!(!bundle_hit(
        SyslibKind::GnuLinuxToolchain.uses_inventory_seal(),
        &package,
        &stamp
    ));

    seal_gnu_linux_bundle(root.path()).unwrap();
    assert!(bundle_hit(
        SyslibKind::GnuLinuxToolchain.uses_inventory_seal(),
        &package,
        &stamp
    ));
    fs::remove_file(&linker).unwrap();
    assert!(compiler.is_file() && stamp.is_file());
    assert!(!bundle_hit(
        SyslibKind::GnuLinuxToolchain.uses_inventory_seal(),
        &package,
        &stamp
    ));
}

#[test]
fn asset_url_layout() {
    let u = asset_url_for("zstd", "1.5.7", "linux-x64-gnu");
    assert!(
        u.contains("/zstd/1.5.7/linux-x64-gnu/bundle.tar.zst"),
        "{u}"
    );
    assert!(u.starts_with("https://media.githubusercontent.com/"));
}

#[test]
fn slug_distinct_per_target() {
    let a = asset_url_for("sqlite", "3.46.0", "windows-x64");
    let b = asset_url_for("sqlite", "3.46.0", "linux-arm64-musl");
    assert_ne!(a, b);
}

#[test]
fn large_binary_download_uses_shared_idle_timeout() {
    assert_eq!(
        super::super::stream_download::ASSET_IDLE_TIMEOUT,
        Duration::from_secs(120)
    );
}

#[test]
fn install_lock_serializes_racing_threads() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let lock_dir = tmp.path().to_path_buf();
    let counter = tmp.path().join("counter");
    std::fs::write(&counter, "0").unwrap();

    let threads: Vec<_> = (0..8)
        .map(|_| {
            let lock_dir = lock_dir.clone();
            let counter = counter.clone();
            std::thread::spawn(move || {
                let _lock = acquire_install_lock(&lock_dir, "race-key").expect("lock");
                let n: u32 = std::fs::read_to_string(&counter)
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                std::thread::sleep(std::time::Duration::from_millis(10));
                std::fs::write(&counter, format!("{}", n + 1)).unwrap();
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }

    let final_count: u32 = std::fs::read_to_string(&counter)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(final_count, 8, "install lock must serialize writers");
}

#[test]
fn missing_entry_message_names_the_real_cause() {
    let ingestion_gap =
        missing_catalogue_entry_message("zstd", "1.5.6", "linux-x64-gnu", "https://x/y", false);
    assert!(
        ingestion_gap.contains("not yet ingested"),
        "expected the ingestion wording: {ingestion_gap}"
    );
    assert!(ingestion_gap.contains("issues/1064"));

    let never_loaded =
        missing_catalogue_entry_message("zstd", "1.5.6", "linux-x64-gnu", "https://x/y", true);
    assert!(
        never_loaded.contains("catalogue is empty"),
        "expected the fetch-failure wording: {never_loaded}"
    );
    assert!(
        never_loaded.contains("not a missing asset"),
        "must say plainly that the asset is not the problem: {never_loaded}"
    );
    assert!(
        !never_loaded.contains("not yet ingested"),
        "must NOT blame ingestion for a fetch failure: {never_loaded}"
    );

    for message in [&ingestion_gap, &never_loaded] {
        assert!(message.contains("zstd/1.5.6/linux-x64-gnu"), "{message}");
    }
}

#[test]
fn staging_dir_prefix_does_not_duplicate_syslib_tuple() {
    let lib = "mingw-w64-gcc";
    let version = "15.3.0posix-14.0.0-msvcrt-r1";
    let slug = "windows-x64-gnu";
    let legacy = format!(".{lib}-{version}-{slug}.staging-");
    let prefix = staging_dir_prefix();
    assert!(
        prefix.starts_with(".staging-"),
        "staging prefix must remain compatible with .staging-* sweepers: {prefix}"
    );
    assert!(!prefix.contains(lib), "must not duplicate lib: {prefix}");
    assert!(
        !prefix.contains(version),
        "must not duplicate version: {prefix}"
    );
    assert!(!prefix.contains(slug), "must not duplicate slug: {prefix}");
    assert!(
        prefix.len() < legacy.len(),
        "staging prefix must be strictly shorter than legacy {legacy} ({} >= {})",
        prefix.len(),
        legacy.len()
    );
}

#[test]
fn install_lock_heals_blocking_dangling_symlink_and_file_without_eexist() {
    for (tool, version, slug) in [
        (
            "bzip2",
            super::super::bzip2_sysroot::MANAGED_BZIP2_VERSION,
            "linux-x64-gnu",
        ),
        (
            "ninja",
            super::super::cmake_tools::MANAGED_NINJA_VERSION,
            "linux-x64-gnu",
        ),
        (
            "libuuid",
            super::super::libuuid_sysroot::MANAGED_LIBUUID_VERSION,
            "linux-x64-gnu",
        ),
    ] {
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
        let syslib_dir = tmp.path().join("bin").join("syslib");
        fs::create_dir_all(syslib_dir.parent().unwrap()).unwrap();
        crate::platform::fs::links::create("/nonexistent/stale/syslib", &syslib_dir, true)
            .expect("create dangling symlink");
        let key = format!("{tool}-{version}-{slug}");
        let lock = acquire_install_lock(&syslib_dir, &key)
            .unwrap_or_else(|e| panic!("{tool}: dangling symlink must not EEXIST: {e}"));
        drop(lock);
        assert!(syslib_dir.is_dir(), "{tool}: syslib dir must be healed");

        let tmp2 = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir2");
        let syslib_dir2 = tmp2.path().join("bin").join("syslib");
        fs::create_dir_all(syslib_dir2.parent().unwrap()).unwrap();
        fs::write(&syslib_dir2, b"stray").unwrap();
        let lock2 = acquire_install_lock(&syslib_dir2, &key)
            .unwrap_or_else(|e| panic!("{tool}: stray file must not EEXIST: {e}"));
        drop(lock2);
        assert!(syslib_dir2.is_dir(), "{tool}: syslib dir must replace file");
    }
}

#[test]
fn typed_catalogue_registry_round_trips_all_slugs_kinds_and_assets() {
    for slug in CatalogueSlug::ALL {
        assert_eq!(CatalogueSlug::parse(slug.as_str()), Some(slug));
        assert_eq!(CatalogueSlug::for_target(slug.target_triple()), Some(slug));
        assert!(
            soldr_core::core::canonical_targets::is_canonical(slug.target_triple().as_str()),
            "slug {slug} must map to a canonical target"
        );
    }
    assert_eq!(
        CatalogueSlug::ALL.len(),
        CatalogueSlug::ALL_TARGET_SLUGS.len()
    );

    for kind in SyslibKind::ALL {
        assert_eq!(SyslibKind::parse(kind.as_str()), Some(kind));
        assert!(
            !kind.supported_targets().is_empty(),
            "{kind} must support at least one canonical target"
        );
        for &target in kind.supported_targets() {
            assert!(
                soldr_core::core::canonical_targets::is_canonical(target.as_str()),
                "{kind} target {} must be canonical",
                target.as_str()
            );
            let slug = kind
                .slug_for_target(target)
                .unwrap_or_else(|| panic!("{kind} must resolve a slug for {}", target.as_str()));
            assert_eq!(kind.slug_for_triple(target.as_str()), Some(slug));
            let bundle = CatalogueBundle::new(kind, "1.0.0", slug);
            assert!(
                bundle
                    .source_path()
                    .ends_with(&format!("/{}/1.0.0/{}/bundle.tar.zst", kind, slug))
                    || bundle.source_path() == format!("{kind}/1.0.0/{slug}/bundle.tar.zst")
            );
        }
    }

    for asset in CatalogueAsset::ALL {
        let coords = asset.coords();
        assert!(!coords.owner.is_empty());
        assert_eq!(coords.repo, "soldr-toolchain");
        assert_eq!(coords.tag, "assets");
        assert!(coords.asset.ends_with(".json"));
        assert!(!asset.candidate_coords().is_empty());
    }
}
