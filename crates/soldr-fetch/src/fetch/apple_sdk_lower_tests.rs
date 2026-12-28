use super::*;

fn seed_sdk_dir(dir: &Path, selection: &AppleSdkSelection) -> PathBuf {
    let sdk = dir.join(format!("MacOSX{}.sdk", selection.version));
    std::fs::create_dir_all(sdk.join("usr/include")).unwrap();
    std::fs::create_dir_all(sdk.join("System/Library/Frameworks/CoreFoundation.framework/Headers"))
        .unwrap();
    std::fs::write(sdk.join("usr/include/pthread.h"), "h").unwrap();
    std::fs::write(dir.join(".complete"), expected_cache_stamp(selection)).unwrap();
    sdk
}

#[test]
fn lower_sdk_dir_resolves_flat_and_mirrored_layouts_via_bin_candidates() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let selection = AppleSdkSelection {
        version: AppleSdkVersion::V14_5,
        shape: AppleSdkShape::ThinX86_64,
    };
    let paths = SoldrPaths::with_root(tmp.path().join("job"));
    let install_dir = install_dir_for_selection(&paths, &selection);

    // Flat `<lower>/apple-sdk/<ver>/<slug>` layout.
    let flat_lower = tmp.path().join("flat-lower");
    let flat_sdk = seed_sdk_dir(&flat_lower.join("apple-sdk/14.5/darwin-x86_64"), &selection);
    assert_eq!(
        lower_sdk_dir_with_lower(&paths, &install_dir, &selection, Some(&flat_lower)),
        Some(flat_sdk)
    );

    // Mirrored `<lower>/bin/apple-sdk/<ver>/<slug>` layout remains supported.
    let mirrored_lower = tmp.path().join("mirrored-lower");
    let mirrored_sdk = seed_sdk_dir(
        &mirrored_lower.join("bin/apple-sdk/14.5/darwin-x86_64"),
        &selection,
    );
    assert_eq!(
        lower_sdk_dir_with_lower(&paths, &install_dir, &selection, Some(&mirrored_lower)),
        Some(mirrored_sdk)
    );
}
