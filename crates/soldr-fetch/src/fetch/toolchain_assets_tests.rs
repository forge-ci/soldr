use super::*;

fn default_list() -> Vec<AssetSpec> {
    enumerate(HOST_LINUX_X86_64, &[], false).expect("enumerate")
}

fn find<'a>(list: &'a [AssetSpec], asset: &str, target: Option<&str>) -> &'a AssetSpec {
    list.iter()
        .find(|spec| spec.asset == asset && spec.target.as_deref() == target)
        .unwrap_or_else(|| panic!("missing {asset} {target:?}"))
}

#[test]
fn default_list_covers_fetched_linux_assets_and_excludes_apple() {
    let list = default_list();
    assert_eq!(
        find(&list, "llvm", None).install_rel_path,
        "bin/llvm-21.1.5-r2"
    );
    assert_eq!(
        find(&list, "llvm-tools", None).install_rel_path,
        "bin/syslib/llvm-tools/20.1.7/linux-x64-gnu"
    );
    assert_eq!(
        find(&list, "zstd", Some("x86_64-pc-windows-msvc")).install_rel_path,
        "bin/syslib/zstd/1.5.7/windows-x64"
    );
    assert_eq!(
        find(&list, "xwin", Some("x86_64-pc-windows-msvc")).install_rel_path,
        "sdk/x86_64-pc-windows-msvc/xwin/2026-06-22"
    );
    find(
        &list,
        "gnu-linux-toolchain",
        Some("x86_64-unknown-linux-gnu"),
    );
    find(&list, "reld", None);
    for spec in &list {
        assert!(!spec.asset.contains("apple") && !spec.asset.contains("swift"));
        assert!(
            spec.install_rel_path.starts_with("bin/") || spec.install_rel_path.starts_with("sdk/"),
            "{}",
            spec.install_rel_path
        );
    }
    let mut keys: Vec<_> = list.iter().map(AssetSpec::key).collect();
    keys.sort();
    keys.dedup();
    assert_eq!(keys.len(), list.len(), "identity must be unique");
}

#[test]
fn all_targets_is_a_superset_of_the_default_list() {
    let all = enumerate(HOST_LINUX_X86_64, &[], true).unwrap();
    for spec in default_list() {
        assert!(
            all.contains(&spec),
            "{} missing from all-targets",
            spec.asset
        );
    }
    assert!(all
        .iter()
        .any(|s| s.target.as_deref() == Some("aarch64-unknown-linux-gnu")));
}

#[test]
fn all_targets_enumerates_all_nine_canonical_cross_lint_targets_and_sdks() {
    let expected_targets = [
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
        "x86_64-unknown-linux-musl",
        "aarch64-unknown-linux-musl",
        "x86_64-pc-windows-msvc",
        "aarch64-pc-windows-msvc",
        "x86_64-pc-windows-gnu",
        "x86_64-apple-darwin",
        "aarch64-apple-darwin",
    ];
    for target in expected_targets {
        assert!(
            ALL_TARGETS.contains(&target),
            "missing canonical cross-lint target {target} from ALL_TARGETS"
        );
    }

    let all = enumerate(HOST_LINUX_X86_64, &[], true).expect("enumerate --all-targets");

    find(
        &all,
        "gnu-linux-toolchain",
        Some("x86_64-unknown-linux-gnu"),
    );
    find(
        &all,
        "gnu-linux-toolchain",
        Some("aarch64-unknown-linux-gnu"),
    );
    assert_eq!(
        find(
            &all,
            "musl-linux-toolchain",
            Some("x86_64-unknown-linux-musl")
        )
        .install_rel_path,
        format!(
            "bin/syslib/musl-linux-toolchain/{}/linux-x64-musl",
            super::super::musl_linux_toolchain::MUSL_LINUX_TOOLCHAIN_VERSION
        )
    );
    assert_eq!(
        find(
            &all,
            "musl-linux-toolchain",
            Some("aarch64-unknown-linux-musl")
        )
        .install_rel_path,
        format!(
            "bin/syslib/musl-linux-toolchain/{}/linux-arm64-musl",
            super::super::musl_linux_toolchain::MUSL_LINUX_TOOLCHAIN_VERSION
        )
    );
    assert_eq!(
        find(&all, "mingw-w64-cross", Some("x86_64-pc-windows-gnu")).install_rel_path,
        format!(
            "bin/syslib/mingw-w64-cross/{}/linux-x64-gnu",
            super::super::mingw_w64_gcc::MINGW_W64_CROSS_VERSION
        )
    );
    assert_eq!(
        find(&all, "apple-sdk", Some("x86_64-apple-darwin")).install_rel_path,
        format!(
            "bin/apple-sdk/{}/darwin-x86_64",
            super::super::apple_sdk::MANAGED_APPLE_SDK_VERSION
        )
    );
    assert_eq!(
        find(&all, "apple-sdk", Some("aarch64-apple-darwin")).install_rel_path,
        format!(
            "bin/apple-sdk/{}/darwin-aarch64",
            super::super::apple_sdk::MANAGED_APPLE_SDK_VERSION
        )
    );
    find(&all, "xwin", Some("x86_64-pc-windows-msvc"));
    find(&all, "xwin", Some("aarch64-pc-windows-msvc"));
    assert_eq!(
        find(&all, "msvc-resources", Some("x86_64-pc-windows-msvc")).install_rel_path,
        "sdk/windows-msvc/clang-resources"
    );

    let mut keys: Vec<_> = all.iter().map(AssetSpec::key).collect();
    keys.sort();
    keys.dedup();
    assert_eq!(keys.len(), all.len(), "identity must be unique");
    for spec in &all {
        assert!(
            spec.install_rel_path.starts_with("bin/") || spec.install_rel_path.starts_with("sdk/"),
            "unexpected rel path: {}",
            spec.install_rel_path
        );
    }
}

#[test]
fn rejects_unknown_host_and_target() {
    assert!(enumerate("darwin-arm64", &[], false).is_err());
    assert!(enumerate(HOST_LINUX_X86_64, &["wasm32-unknown-unknown".into()], false).is_err());
}

#[test]
fn file_selection_narrows_but_never_adds() {
    let all = enumerate(HOST_LINUX_X86_64, &[], true).unwrap();
    let cmake = find(&all, "cmake", None).clone();
    let body = serde_json::to_string(&serde_json::json!({ "assets": [cmake] })).unwrap();
    assert_eq!(select_from_file(&all, &body).unwrap(), vec![cmake.clone()]);

    let mut bogus = cmake;
    bogus.version = "0.0.0".into();
    bogus.url = Some("https://example.invalid/x".into());
    let body = serde_json::to_string(&vec![bogus]).unwrap();
    assert!(select_from_file(&all, &body).is_err());
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn materialize_uses_the_install_layout_and_checks_stamps() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let wanted: Vec<AssetSpec> = default_list()
        .into_iter()
        .filter(|s| matches!(s.asset.as_str(), "cmake" | "zstd" | "sqlite" | "llvm-tools"))
        .collect();
    assert!(wanted.len() >= 4);
    // Pre-stamp every bundle: ensure_syslib_bundle serves a stamped hit with
    // no network, so this proves the spec paths are the paths the installer uses.
    for spec in &wanted {
        let dir = root.path().join(&spec.install_rel_path);
        std::fs::create_dir_all(dir.join("package")).unwrap();
        std::fs::write(dir.join(&spec.stamp), "ok").unwrap();
    }
    let done = materialize(root.path(), &wanted)
        .await
        .expect("materialize");
    assert_eq!(done.len(), wanted.len());
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn materialize_fails_when_the_stamp_is_missing() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let mut spec = default_list()
        .into_iter()
        .find(|s| s.asset == "cmake")
        .unwrap();
    let real = root.path().join(&spec.install_rel_path);
    std::fs::create_dir_all(real.join("package")).unwrap();
    std::fs::write(real.join(".complete"), "ok").unwrap();
    spec.stamp = "no-such-stamp".into();
    let err = materialize(root.path(), &[spec]).await.unwrap_err();
    assert!(err.to_string().contains("no-such-stamp"), "{err}");
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn materialize_supports_newly_covered_cross_lint_assets() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let all = enumerate(HOST_LINUX_X86_64, &[], true).unwrap();
    let musl = find(
        &all,
        "musl-linux-toolchain",
        Some("x86_64-unknown-linux-musl"),
    )
    .clone();
    let mingw = find(&all, "mingw-w64-cross", Some("x86_64-pc-windows-gnu")).clone();
    let apple = find(&all, "apple-sdk", Some("x86_64-apple-darwin")).clone();

    // Seed pre-stamped layouts matching the real installers so materialize runs offline.
    let musl_dir = root.path().join(&musl.install_rel_path);
    let musl_pkg = musl_dir.join("package");
    std::fs::create_dir_all(musl_pkg.join("bin")).unwrap();
    for tool in [
        "gcc", "g++", "ar", "ranlib", "ld", "readelf", "strip", "objcopy",
    ] {
        std::fs::write(
            musl_pkg
                .join("bin")
                .join(format!("x86_64-linux-musl-{tool}")),
            "",
        )
        .unwrap();
    }
    let musl_sysroot = musl_pkg.join("x86_64-linux-musl");
    std::fs::create_dir_all(musl_sysroot.join("include")).unwrap();
    std::fs::create_dir_all(musl_sysroot.join("lib")).unwrap();
    for obj in [
        "crt1.o",
        "rcrt1.o",
        "crti.o",
        "crtn.o",
        "libc.a",
        "libstdc++.a",
    ] {
        std::fs::write(musl_sysroot.join("lib").join(obj), "").unwrap();
    }
    std::fs::write(musl_dir.join(&musl.stamp), "ok").unwrap();

    let mingw_dir = root.path().join(&mingw.install_rel_path);
    std::fs::create_dir_all(mingw_dir.join("package")).unwrap();
    std::fs::write(mingw_dir.join(&mingw.stamp), "ok").unwrap();

    let apple_dir = root.path().join(&apple.install_rel_path);
    let sdk = apple_dir.join(format!(
        "MacOSX{}.sdk",
        super::super::apple_sdk::MANAGED_APPLE_SDK_VERSION
    ));
    std::fs::create_dir_all(sdk.join("usr/include")).unwrap();
    std::fs::create_dir_all(sdk.join("System/Library/Frameworks/CoreFoundation.framework/Headers"))
        .unwrap();
    std::fs::write(sdk.join("usr/include/pthread.h"), "h").unwrap();
    std::fs::write(
        apple_dir.join(&apple.stamp),
        format!(
            "apple-sdk-extract-v2 {} darwin-x86_64",
            super::super::apple_sdk::MANAGED_APPLE_SDK_VERSION
        ),
    )
    .unwrap();

    let wanted = vec![musl, mingw, apple];
    let done = materialize(root.path(), &wanted)
        .await
        .expect("materialize newly covered cross-lint assets");
    assert_eq!(done.len(), wanted.len());
}

#[test]
fn default_list_includes_ninja_uv_bzip2_and_linux_only_libuuid() {
    let list = default_list();

    let ninja = find(&list, "ninja", None);
    assert_eq!(
        ninja.version,
        super::super::cmake_tools::MANAGED_NINJA_VERSION
    );
    assert_eq!(
        ninja.install_rel_path,
        format!(
            "bin/syslib/ninja/{}/linux-x64-gnu",
            super::super::cmake_tools::MANAGED_NINJA_VERSION
        )
    );
    assert_eq!(ninja.stamp, ".complete");
    assert_eq!(
        ninja.url.as_deref(),
        Some(
            super::super::cmake_tools::ninja_asset_url_for(
                super::super::cmake_tools::MANAGED_NINJA_VERSION,
                "linux-x64-gnu",
            )
            .as_str()
        )
    );

    let uv = find(&list, "uv", None);
    assert_eq!(uv.version, super::super::uv_tool::MANAGED_UV_VERSION);
    assert_eq!(
        uv.install_rel_path,
        format!(
            "bin/syslib/uv/{}/linux-x64-gnu",
            super::super::uv_tool::MANAGED_UV_VERSION
        )
    );
    assert_eq!(uv.stamp, ".complete");
    assert_eq!(
        uv.url.as_deref(),
        Some(
            super::super::uv_tool::asset_url_for(
                super::super::uv_tool::MANAGED_UV_VERSION,
                "linux-x64-gnu",
            )
            .as_str()
        )
    );

    let bzip2_linux = find(&list, "bzip2", Some("x86_64-unknown-linux-gnu"));
    assert_eq!(
        bzip2_linux.version,
        super::super::bzip2_sysroot::MANAGED_BZIP2_VERSION
    );
    assert_eq!(
        bzip2_linux.install_rel_path,
        format!(
            "bin/syslib/bzip2/{}/linux-x64-gnu",
            super::super::bzip2_sysroot::MANAGED_BZIP2_VERSION
        )
    );
    assert_eq!(bzip2_linux.stamp, ".complete");

    let bzip2_win = find(&list, "bzip2", Some("x86_64-pc-windows-msvc"));
    assert_eq!(
        bzip2_win.install_rel_path,
        format!(
            "bin/syslib/bzip2/{}/windows-x64",
            super::super::bzip2_sysroot::MANAGED_BZIP2_VERSION
        )
    );

    let libuuid_linux = find(&list, "libuuid", Some("x86_64-unknown-linux-gnu"));
    assert_eq!(
        libuuid_linux.version,
        super::super::libuuid_sysroot::MANAGED_LIBUUID_VERSION
    );
    assert_eq!(
        libuuid_linux.install_rel_path,
        format!(
            "bin/syslib/libuuid/{}/linux-x64-gnu",
            super::super::libuuid_sysroot::MANAGED_LIBUUID_VERSION
        )
    );
    assert_eq!(libuuid_linux.stamp, ".complete");

    assert!(
        !list
            .iter()
            .any(|s| s.asset == "libuuid" && s.target.as_deref() == Some("x86_64-pc-windows-msvc")),
        "libuuid is Linux GNU only and must not be enumerated for Windows"
    );
}

#[test]
fn default_list_includes_linux_only_alsa_and_xcb() {
    let list = default_list();

    let alsa_linux = find(&list, "alsa", Some("x86_64-unknown-linux-gnu"));
    assert_eq!(
        alsa_linux.version,
        super::super::alsa_sysroot::MANAGED_ALSA_VERSION
    );
    assert_eq!(
        alsa_linux.install_rel_path,
        format!(
            "bin/syslib/alsa/{}/linux-x64-gnu",
            super::super::alsa_sysroot::MANAGED_ALSA_VERSION
        )
    );
    assert_eq!(alsa_linux.stamp, ".complete");
    assert!(
        !list
            .iter()
            .any(|s| s.asset == "alsa" && s.target.as_deref() == Some("x86_64-pc-windows-msvc")),
        "alsa is Linux GNU only and must not be enumerated for Windows"
    );

    let xcb_linux = find(&list, "xcb", Some("x86_64-unknown-linux-gnu"));
    assert_eq!(
        xcb_linux.version,
        super::super::xcb_sysroot::MANAGED_XCB_VERSION
    );
    assert_eq!(
        xcb_linux.install_rel_path,
        format!(
            "bin/syslib/xcb/{}/linux-x64-gnu",
            super::super::xcb_sysroot::MANAGED_XCB_VERSION
        )
    );
    assert_eq!(xcb_linux.stamp, ".complete");
    assert!(
        !list
            .iter()
            .any(|s| s.asset == "xcb" && s.target.as_deref() == Some("x86_64-pc-windows-msvc")),
        "xcb is Linux GNU only and must not be enumerated for Windows"
    );
}

#[test]
fn all_targets_bzip2_and_libuuid_match_platform_eligibility() {
    let all = enumerate(HOST_LINUX_X86_64, &[], true).expect("enumerate --all-targets");

    assert_eq!(
        all.iter().filter(|s| s.asset == "ninja").count(),
        1,
        "ninja is a host tool enumerated once"
    );
    assert_eq!(
        all.iter().filter(|s| s.asset == "uv").count(),
        1,
        "uv is a host tool enumerated once"
    );

    for target in ALL_TARGETS {
        let expected_bzip2_slug = super::super::bzip2_sysroot::catalogue_slug_for(target)
            .unwrap_or_else(|| panic!("expected bzip2 slug for {target}"));
        let spec = find(&all, "bzip2", Some(target));
        assert_eq!(
            spec.install_rel_path,
            format!(
                "bin/syslib/bzip2/{}/{expected_bzip2_slug}",
                super::super::bzip2_sysroot::MANAGED_BZIP2_VERSION
            )
        );
    }

    let mut libuuid_targets: Vec<&str> = all
        .iter()
        .filter(|s| s.asset == "libuuid")
        .filter_map(|s| s.target.as_deref())
        .collect();
    libuuid_targets.sort_unstable();
    assert_eq!(
        libuuid_targets,
        vec!["aarch64-unknown-linux-gnu", "x86_64-unknown-linux-gnu"],
        "libuuid must be enumerated strictly for Linux GNU triples"
    );
    assert_eq!(
        find(&all, "libuuid", Some("aarch64-unknown-linux-gnu")).install_rel_path,
        format!(
            "bin/syslib/libuuid/{}/linux-arm64-gnu",
            super::super::libuuid_sysroot::MANAGED_LIBUUID_VERSION
        )
    );

    for (asset, version) in [
        ("alsa", super::super::alsa_sysroot::MANAGED_ALSA_VERSION),
        ("xcb", super::super::xcb_sysroot::MANAGED_XCB_VERSION),
    ] {
        let mut targets: Vec<&str> = all
            .iter()
            .filter(|s| s.asset == asset)
            .filter_map(|s| s.target.as_deref())
            .collect();
        targets.sort_unstable();
        assert_eq!(
            targets,
            vec!["aarch64-unknown-linux-gnu", "x86_64-unknown-linux-gnu"],
            "{asset} must be enumerated strictly for Linux GNU triples"
        );
        assert_eq!(
            find(&all, asset, Some("aarch64-unknown-linux-gnu")).install_rel_path,
            format!("bin/syslib/{asset}/{version}/linux-arm64-gnu")
        );
    }
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn materialize_supports_ninja_uv_bzip2_and_libuuid() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let wanted: Vec<AssetSpec> = default_list()
        .into_iter()
        .filter(|s| {
            matches!(
                s.asset.as_str(),
                "ninja" | "uv" | "bzip2" | "libuuid" | "alsa" | "xcb"
            )
        })
        .collect();
    assert_eq!(
        wanted.len(),
        7,
        "expected ninja, uv, bzip2 (linux + windows), libuuid, alsa, and xcb (linux): {wanted:?}"
    );
    for spec in &wanted {
        let dir = root.path().join(&spec.install_rel_path);
        std::fs::create_dir_all(dir.join("package")).unwrap();
        std::fs::write(dir.join(&spec.stamp), "ok").unwrap();
    }
    let done = materialize(root.path(), &wanted)
        .await
        .expect("materialize ninja, uv, bzip2, and libuuid");
    assert_eq!(done.len(), wanted.len());
}

/// soldr#5499 / #5753 item #6: every enumerated `AssetSpec`, `SyslibKind`,
/// `CatalogueSlug`, `AppleSdkVersion`, `XwinPlatformSlug`, `LlvmHostSlug`,
/// and `CatalogueAsset` must stay closed against the canonical target list
/// and installer dispatch table.
#[test]
fn all_enumerated_assets_and_catalogue_registries_validate_against_canonical_targets() {
    let all = enumerate(HOST_LINUX_X86_64, &[], true).expect("enumerate --all-targets");
    for spec in &all {
        assert!(
            AssetKind::parse(&spec.asset).is_some(),
            "enumerated asset `{}` missing from AssetKind::parse",
            spec.asset
        );
        assert!(!spec.version.is_empty(), "empty version for {}", spec.asset);
        assert!(
            spec.url
                .as_deref()
                .is_some_and(|u| u.starts_with("https://")),
            "expected https URL for {}: {:?}",
            spec.asset,
            spec.url
        );
        if let Some(target) = spec.target.as_deref() {
            assert!(
                crate::core::canonical_targets::is_canonical(target),
                "enumerated target `{target}` for {} is not canonical",
                spec.asset
            );
        }
    }

    for slug in super::super::xwin_cache::XwinPlatformSlug::ALL {
        assert!(crate::core::canonical_targets::is_canonical(
            slug.target_triple().as_str()
        ));
        let (url, sha) = slug.pin();
        assert!(
            url.contains(slug.as_str()),
            "{url} must contain {}",
            slug.as_str()
        );
        assert_eq!(sha.len(), 64);
    }

    for slug in super::super::llvm::LlvmHostSlug::ALL {
        assert!(crate::core::canonical_targets::is_canonical(
            slug.target_triple().as_str()
        ));
        assert!(super::super::llvm::managed_pin_for(slug.target_triple().as_str()).is_some());
    }

    for asset in super::super::syslib_common::CatalogueAsset::ALL {
        let coords = asset.coords();
        assert_eq!(coords.repo, "soldr-toolchain");
        assert_eq!(coords.tag, "assets");
        assert!(!coords.asset.is_empty());
    }
}
