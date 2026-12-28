use super::*;

use soldr_core::test_util::TEST_PROCESS_ENV_LOCK as ENV_MUTEX;

type EnvVarGuard = soldr_core::test_util::ScopedEnv;

#[test]
fn env_var_overrides_when_pointing_at_real_dir() {
    let _lock = ENV_MUTEX
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let fake_sdk = tmp.path().join("FakeMacOSX.sdk");
    std::fs::create_dir_all(&fake_sdk).expect("mk");
    let _guard = EnvVarGuard::set(soldr_core::core::EnvKey::Sdkroot, &fake_sdk);
    let resolved = sdk_from_env_var();
    assert_eq!(resolved.as_deref(), Some(fake_sdk.as_path()));
}

#[test]
fn env_var_ignored_when_path_is_missing() {
    let _lock = ENV_MUTEX
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _guard = EnvVarGuard::set(
        soldr_core::core::EnvKey::Sdkroot,
        "/definitely/not/a/real/path/3819237",
    );
    let resolved = sdk_from_env_var();
    assert!(
        resolved.is_none(),
        "missing dir should be ignored: {resolved:?}"
    );
}

#[test]
fn constants_are_well_formed() {
    assert_eq!(MANAGED_APPLE_SDK_VERSION, "14.5");
    assert_eq!(MANAGED_APPLE_SDK_DIRNAME, "MacOSX14.5.sdk");
    assert!(MANAGED_APPLE_SDK_URL.starts_with("https://"));
    assert!(MANAGED_APPLE_SDK_URL.ends_with(".tar.zst"));
    assert_eq!(MANAGED_APPLE_SDK_SHA256.len(), 64);
    assert!(MANAGED_APPLE_SDK_SHA256
        .chars()
        .all(|c| c.is_ascii_hexdigit()));
}

#[test]
fn shape_slugs_match_catalogue_layout() {
    assert_eq!(
        AppleSdkShape::Universal2.catalogue_slug(),
        "darwin-universal2"
    );
    assert_eq!(AppleSdkShape::ThinX86_64.catalogue_slug(), "darwin-x86_64");
    assert_eq!(
        AppleSdkShape::ThinAArch64.catalogue_slug(),
        "darwin-aarch64"
    );
}

#[test]
fn catalogue_url_substr_format() {
    assert_eq!(
        catalogue_url_substr(AppleSdkVersion::V14_5, AppleSdkShape::Universal2),
        "/apple-sdk/14.5/darwin-universal2/"
    );
    assert_eq!(
        catalogue_url_substr(AppleSdkVersion::V14_5, AppleSdkShape::ThinX86_64),
        "/apple-sdk/14.5/darwin-x86_64/"
    );
    assert_eq!(
        catalogue_url_substr(AppleSdkVersion::V11_3, AppleSdkShape::Universal2),
        "/apple-sdk/MacOSX11.3/darwin-universal2/"
    );
}

#[test]
fn asset_url_layout_matches_live_catalogue_rows() {
    assert_eq!(
        asset_url_for(AppleSdkVersion::V14_5, AppleSdkShape::ThinX86_64),
        "https://media.githubusercontent.com/media/zackees/soldr-toolchain/assets/apple-sdk/14.5/darwin-x86_64/sdk.tar.zst"
    );
    assert_eq!(
        asset_url_for(AppleSdkVersion::V14_5, AppleSdkShape::ThinAArch64),
        "https://media.githubusercontent.com/media/zackees/soldr-toolchain/assets/apple-sdk/14.5/darwin-aarch64/sdk.tar.zst"
    );
    assert_eq!(
        asset_url_for(AppleSdkVersion::V11_3, AppleSdkShape::Universal2),
        "https://media.githubusercontent.com/media/zackees/soldr-toolchain/assets/apple-sdk/MacOSX11.3/darwin-universal2/sdk.tar.zstd"
    );
}

#[test]
fn selection_defaults_to_target_specific_14_5_rows() {
    let _lock = ENV_MUTEX
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _shape = EnvVarGuard::remove(soldr_core::core::EnvKey::SoldrAppleSdkShape);
    let _version = EnvVarGuard::remove(soldr_core::core::EnvKey::SoldrAppleSdkVersion);

    assert_eq!(
        resolve_apple_sdk_selection(Some("x86_64-apple-darwin")),
        AppleSdkSelection {
            version: AppleSdkVersion::V14_5,
            shape: AppleSdkShape::ThinX86_64,
        }
    );
    assert_eq!(
        resolve_apple_sdk_selection(Some("aarch64-apple-darwin")),
        AppleSdkSelection {
            version: AppleSdkVersion::V14_5,
            shape: AppleSdkShape::ThinAArch64,
        }
    );
}

#[test]
fn sdk_cache_path_includes_version_and_shape() {
    let _lock = ENV_MUTEX
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _shape = EnvVarGuard::remove(soldr_core::core::EnvKey::SoldrAppleSdkShape);
    let _version = EnvVarGuard::remove(soldr_core::core::EnvKey::SoldrAppleSdkVersion);
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let paths = SoldrPaths::with_root(tmp.path().join("soldr"));

    let x86 = sdk_dir_for_target(&paths, Some("x86_64-apple-darwin"));
    assert!(
        x86.ends_with("apple-sdk/14.5/darwin-x86_64/MacOSX14.5.sdk")
            || x86.ends_with("apple-sdk\\14.5\\darwin-x86_64\\MacOSX14.5.sdk")
    );

    let _version_113 = EnvVarGuard::set(soldr_core::core::EnvKey::SoldrAppleSdkVersion, "11.3");
    let legacy = sdk_dir_for_target(&paths, Some("x86_64-apple-darwin"));
    assert!(
        legacy.ends_with("apple-sdk/11.3/darwin-universal2/MacOSX11.3.sdk")
            || legacy.ends_with("apple-sdk\\11.3\\darwin-universal2\\MacOSX11.3.sdk")
    );
    assert_ne!(x86, legacy);
}

#[test]
fn picker_env_var_behaviour_serial() {
    let _lock = ENV_MUTEX
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _shape = EnvVarGuard::remove(soldr_core::core::EnvKey::SoldrAppleSdkShape);
    let _version = EnvVarGuard::remove(soldr_core::core::EnvKey::SoldrAppleSdkVersion);

    assert_eq!(
        resolve_apple_sdk_shape(Some("x86_64-apple-darwin")),
        AppleSdkShape::ThinX86_64
    );
    assert_eq!(
        resolve_apple_sdk_shape(Some("aarch64-apple-darwin")),
        AppleSdkShape::ThinAArch64
    );
    assert_eq!(
        resolve_apple_sdk_shape(Some("x86_64-unknown-linux-gnu")),
        AppleSdkShape::Universal2,
        "non-darwin target falls back to universal2"
    );
    assert_eq!(
        resolve_apple_sdk_shape(None),
        AppleSdkShape::Universal2,
        "missing target falls back to universal2"
    );

    for (env_value, expected) in [
        ("universal2", AppleSdkShape::Universal2),
        ("thin-x86_64", AppleSdkShape::ThinX86_64),
        ("thin-aarch64", AppleSdkShape::ThinAArch64),
        ("Universal2", AppleSdkShape::Universal2),
        ("thin_x86_64", AppleSdkShape::ThinX86_64),
    ] {
        let _shape_override =
            EnvVarGuard::set(soldr_core::core::EnvKey::SoldrAppleSdkShape, env_value);
        assert_eq!(
            resolve_apple_sdk_shape(Some("aarch64-apple-darwin")),
            expected,
            "{env_value} should override target-arch detection"
        );
    }

    let _auto = EnvVarGuard::set(soldr_core::core::EnvKey::SoldrAppleSdkShape, "auto");
    assert_eq!(
        resolve_apple_sdk_shape(Some("x86_64-apple-darwin")),
        AppleSdkShape::ThinX86_64
    );

    let _version_145 = EnvVarGuard::set(soldr_core::core::EnvKey::SoldrAppleSdkVersion, "14.5");
    assert_eq!(resolve_apple_sdk_version(), AppleSdkVersion::V14_5);
    drop(_version_145);

    let _version_bad = EnvVarGuard::set(soldr_core::core::EnvKey::SoldrAppleSdkVersion, "99.99");
    assert_eq!(
        resolve_apple_sdk_version(),
        AppleSdkVersion::DEFAULT,
        "unsupported version falls back to default"
    );
    drop(_version_bad);

    assert_eq!(resolve_apple_sdk_version(), AppleSdkVersion::DEFAULT);
}

#[test]
fn legacy_11_3_auto_keeps_universal2_shape() {
    let _lock = ENV_MUTEX
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _shape = EnvVarGuard::remove(soldr_core::core::EnvKey::SoldrAppleSdkShape);
    let _version = EnvVarGuard::set(soldr_core::core::EnvKey::SoldrAppleSdkVersion, "11.3");

    assert_eq!(
        resolve_apple_sdk_selection(Some("x86_64-apple-darwin")),
        AppleSdkSelection {
            version: AppleSdkVersion::V11_3,
            shape: AppleSdkShape::Universal2,
        }
    );
}

#[test]
fn supported_versions_include_default_and_round_trip() {
    assert!(SUPPORTED_APPLE_SDK_VERSIONS.contains(&MANAGED_APPLE_SDK_VERSION));
    assert_eq!(
        AppleSdkVersion::ALL.len(),
        SUPPORTED_APPLE_SDK_VERSIONS.len()
    );
    for version in AppleSdkVersion::ALL {
        assert_eq!(AppleSdkVersion::parse(version.as_str()), Some(version));
        assert!(SUPPORTED_APPLE_SDK_VERSIONS.contains(&version.as_str()));
    }
    assert!(AppleSdkVersion::V11_3.is_universal_only_in_auto());
    assert!(!AppleSdkVersion::V14_5.is_universal_only_in_auto());
    assert_eq!(sdk_archive_name(AppleSdkVersion::V11_3), "sdk.tar.zstd");
    assert_eq!(sdk_archive_name(AppleSdkVersion::V14_5), "sdk.tar.zst");
    assert_eq!(
        catalogue_version_segment(AppleSdkVersion::V11_3),
        "MacOSX11.3"
    );
    assert_eq!(catalogue_version_segment(AppleSdkVersion::V14_5), "14.5");
}

#[test]
fn cache_stamp_requires_current_extraction_format() {
    let selection = AppleSdkSelection {
        version: AppleSdkVersion::V14_5,
        shape: AppleSdkShape::ThinX86_64,
    };
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let stamp = temp.path().join(".complete");
    std::fs::write(&stamp, "14.5 darwin-x86_64").expect("write legacy stamp");
    assert!(
        !cache_stamp_is_current(&stamp, &selection),
        "legacy extraction stamps must trigger self-healing"
    );
    std::fs::write(&stamp, expected_cache_stamp(&selection)).expect("write current stamp");
    assert!(cache_stamp_is_current(&stamp, &selection));
}

#[test]
fn validate_extracted_sdk_requires_readable_header_and_framework_dir() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let sdk = temp.path().join("MacOSX14.5.sdk");
    let pthread = sdk.join("usr/include/pthread.h");
    let headers = sdk.join("System/Library/Frameworks/CoreFoundation.framework/Headers");
    std::fs::create_dir_all(headers).expect("create framework headers");
    std::fs::create_dir_all(pthread.parent().expect("header parent")).expect("create include dir");
    std::fs::write(&pthread, "header").expect("write pthread header");
    assert!(validate_extracted_sdk(&sdk).is_ok());

    std::fs::remove_file(&pthread).expect("remove pthread header");
    let err = validate_extracted_sdk(&sdk).expect_err("missing header must fail validation");
    assert!(err.to_string().contains("pthread.h"));
}

#[test]
fn find_extracted_sdk_dir_accepts_single_sdk_dir() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let expected = tmp.path().join("MacOSX14.5.sdk");
    let fallback = tmp.path().join("SomeOtherName.sdk");
    std::fs::create_dir_all(&fallback).expect("sdk dir");
    assert_eq!(
        find_extracted_sdk_dir(tmp.path(), &expected).expect("single sdk fallback"),
        fallback
    );
}

#[test]
fn find_extracted_sdk_dir_accepts_nested_sdk_dir() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let expected = tmp.path().join("MacOSX14.5.sdk");
    let nested = tmp
        .path()
        .join("package")
        .join("payload")
        .join("MacOSX14.5.sdk");
    std::fs::create_dir_all(&nested).expect("sdk dir");
    assert_eq!(
        find_extracted_sdk_dir(tmp.path(), &expected).expect("nested sdk fallback"),
        nested
    );
}

#[test]
fn find_extracted_sdk_dir_accepts_conan_package_sdk_root() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let expected = tmp.path().join("MacOSX14.5.sdk");
    let sdk = tmp.path().join("package").join("sdk");
    std::fs::create_dir_all(sdk.join("System")).expect("System dir");
    std::fs::create_dir_all(sdk.join("usr")).expect("usr dir");
    std::fs::write(sdk.join("SDKSettings.plist"), "<plist/>").expect("SDKSettings");
    assert_eq!(
        find_extracted_sdk_dir(tmp.path(), &expected).expect("package sdk fallback"),
        sdk
    );
}

#[test]
fn find_extracted_sdk_dir_prefers_expected_name_when_nested() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let expected = tmp.path().join("MacOSX14.5.sdk");
    let wanted = tmp.path().join("thin").join("MacOSX14.5.sdk");
    let other = tmp.path().join("other").join("MacOSX15.2.sdk");
    std::fs::create_dir_all(&wanted).expect("wanted sdk dir");
    std::fs::create_dir_all(&other).expect("other sdk dir");
    assert_eq!(
        find_extracted_sdk_dir(tmp.path(), &expected).expect("expected name wins"),
        wanted
    );
}

#[test]
fn extract_skips_windows_invalid_manpage_names() {
    let mut raw = Vec::new();
    {
        let encoder = streaming::ZstdEncoder::new(&mut raw, 1).expect("zstd");
        let mut builder = streaming::TarBuilder::new(encoder);
        let mut header = streaming::TarHeader::new_gnu();
        header.set_size(3);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(
                &mut header,
                "package/sdk/usr/share/man/foo:bar",
                &b"man"[..],
            )
            .expect("manpage");
        for dir in [
            "package/",
            "package/sdk/",
            "package/sdk/usr/",
            "package/sdk/usr/lib/",
        ] {
            let mut header = streaming::TarHeader::new_gnu();
            header.set_entry_type(streaming::TarEntryType::Directory);
            header.set_size(0);
            header.set_mode(0o755);
            header.set_cksum();
            builder
                .append_data(&mut header, dir, std::io::empty())
                .expect("directory");
        }
        let mut header = streaming::TarHeader::new_gnu();
        header.set_size(3);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(
                &mut header,
                "package/sdk/usr/lib/libSystem.tbd",
                &b"lib"[..],
            )
            .expect("library");
        let encoder = builder.into_inner().expect("finish tar");
        encoder.finish().expect("finish zstd");
    }
    let dest = kernal_api::fs::TemporaryDirectory::new().expect("dest");
    extract_tar_zst_tree(std::io::Cursor::new(raw), dest.path()).expect("extract");
    assert!(!dest
        .path()
        .join("package/sdk/usr/share/man/foo:bar")
        .exists());
    assert!(dest
        .path()
        .join("package/sdk/usr/lib/libSystem.tbd")
        .is_file());
}

#[test]
fn extract_rejects_invalid_paths_outside_optional_man_tree() {
    let mut raw = Vec::new();
    {
        let encoder = streaming::ZstdEncoder::new(&mut raw, 1).expect("zstd");
        let mut builder = streaming::TarBuilder::new(encoder);
        let mut header = streaming::TarHeader::new_gnu();
        header.set_size(3);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "package/sdk/usr/lib/bad:name", &b"bad"[..])
            .expect("entry");
        let encoder = builder.into_inner().expect("finish tar");
        encoder.finish().expect("finish zstd");
    }
    let dest = kernal_api::fs::TemporaryDirectory::new().expect("dest");
    let err =
        extract_tar_zst_tree(std::io::Cursor::new(raw), dest.path()).expect_err("must reject");
    assert!(err.to_string().contains("unsafe path"));
}
