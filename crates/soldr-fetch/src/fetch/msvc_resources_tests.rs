use super::*;
use kernal_api::archive::streaming;

fn fixture() -> ManifestIndex {
    ManifestIndex::from_v2_json(include_str!(
        "../../tests/fixtures/msvc-compiler-rt.v2.json"
    ))
    .unwrap()
}

#[test]
fn fixture_catalogue_requires_matching_windows_unit_and_source_identity() {
    let mut index = fixture();
    assert_eq!(
        select_unit(&index).unwrap().asset,
        "compiler-rt/21.1.5/windows-x64/bundle.tar.zst"
    );
    index.entries[0].source_path = Some("compiler-rt/21.1.6/windows-x64/bundle.tar.zst".into());
    assert!(select_unit(&index).is_err());
    assert!(select_unit(&ManifestIndex::empty()).is_err());
}

fn seed(root: &Path, complete: bool) -> (SoldrPaths, PathBuf, ManifestIndex) {
    let paths = SoldrPaths::with_root(root.join("root"));
    let resource = root.join("llvm/lib/clang/21");
    for (path, data) in [
        ("include/intrin.h", "original headers"),
        ("lib/linux/builtins.a", "Linux"),
        ("lib/darwin/builtins.a", "Darwin"),
    ] {
        let path = resource.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, data).unwrap();
    }
    let encoder = streaming::ZstdEncoder::new(Vec::new(), 1).unwrap();
    let mut tar = streaming::TarBuilder::new(encoder);
    let mut files = vec![
        ("manifest.json".to_string(), b"provenance".as_slice()),
        (
            "licenses/compiler-rt.txt".to_string(),
            b"license".as_slice(),
        ),
    ];
    if complete {
        files.push((format!("package/lib/clang/21/{BUILTINS}"), b"COFF builtins"));
    }
    for (name, data) in files {
        let mut header = streaming::TarHeader::new_gnu();
        let name = format!("./{name}");
        header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append(&header, data).unwrap();
    }
    let bytes = tar.into_inner().unwrap().finish().unwrap();
    let mut index = fixture();
    let entry = &mut index.entries[0];
    entry.sha256 = super::super::trust::sha256_of(&bytes);
    entry.size_bytes = bytes.len() as u64;
    let cache = paths.cache.join("catalogue-v2/assets");
    std::fs::create_dir_all(&cache).unwrap();
    std::fs::write(cache.join(&entry.sha256), bytes).unwrap();
    (paths, resource, index)
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn overlay_keeps_headers_and_other_targets_and_reuses_published_tree() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let (paths, original, index) = seed(temp.path(), true);
    let resource = ensure_from_index(&paths, &original, &index).await.unwrap();
    assert!(resource.starts_with(paths.root.join("sdk").canonicalize().unwrap()));
    assert_eq!(
        std::fs::read_to_string(resource.join("include/intrin.h")).unwrap(),
        "original headers"
    );
    for target in ["linux", "darwin"] {
        assert_eq!(
            std::fs::read(resource.join(format!("lib/{target}/builtins.a"))).unwrap(),
            std::fs::read(original.join(format!("lib/{target}/builtins.a"))).unwrap()
        );
    }
    assert!(resource.join(BUILTINS).is_file());
    assert!(!original.join(BUILTINS).exists());
    let modified = std::fs::metadata(resource.join(BUILTINS))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(
        ensure_from_index(&paths, &original, &index).await.unwrap(),
        resource
    );
    assert_eq!(
        std::fs::metadata(resource.join(BUILTINS))
            .unwrap()
            .modified()
            .unwrap(),
        modified
    );
    assert!(resource
        .ancestors()
        .nth(4)
        .unwrap()
        .join("compiler-rt-input/licenses/compiler-rt.txt")
        .is_file());
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn missing_builtins_never_publishes() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let (paths, original, index) = seed(temp.path(), false);
    assert!(ensure_from_index(&paths, &original, &index).await.is_err());
    let parent = paths.root.join("sdk/windows-msvc/clang-resources");
    assert!(std::fs::read_dir(parent)
        .unwrap()
        .all(|e| !e.unwrap().path().is_dir()));
}

#[test]
fn concurrent_slots_publish_one_complete_tree() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let (paths, resource, index) = seed(temp.path(), true);
    let threads: Vec<_> = (0..6)
        .map(|_| {
            let (paths, resource, index) = (paths.clone(), resource.clone(), index.clone());
            std::thread::spawn(move || {
                kernal_api::rt::tokio::runtime::Runtime::new()
                    .unwrap()
                    .block_on(ensure_from_index(&paths, &resource, &index))
                    .unwrap()
            })
        })
        .collect();
    let roots: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    assert!(roots
        .iter()
        .all(|r| r == &roots[0] && r.join(BUILTINS).is_file()));
}

// soldr#4174: a tree verified online must be reusable when the catalogue is
// unreachable (restored prepared state, air-gapped runner).
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn offline_reuses_a_tree_verified_online() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let (paths, original, index) = seed(temp.path(), true);
    let online = ensure_from_index(&paths, &original, &index).await.unwrap();
    // The downloaded bundle need not survive the restore.
    std::fs::remove_dir_all(paths.cache.join("catalogue-v2")).unwrap();
    assert_eq!(
        ensure_from_index(&paths, &original, &ManifestIndex::empty())
            .await
            .unwrap(),
        online
    );
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn offline_without_a_verified_tree_still_refuses() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let (paths, original, _) = seed(temp.path(), true);
    let error = ensure_from_index(&paths, &original, &ManifestIndex::empty())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("Refs #4167"), "{error}");
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn offline_refuses_a_tree_whose_record_does_not_match_its_identity() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let (paths, original, index) = seed(temp.path(), true);
    let online = ensure_from_index(&paths, &original, &index).await.unwrap();
    let root = online.ancestors().nth(4).unwrap().to_path_buf();
    let record = std::fs::read_to_string(root.join(UNIT_RECORD)).unwrap();
    std::fs::write(root.join(UNIT_RECORD), record.replace('\n', "\nx")).unwrap();
    assert!(
        ensure_from_index(&paths, &original, &ManifestIndex::empty())
            .await
            .is_err()
    );
}

// soldr#5000: a published tree that lost files after its rename (cache
// eviction, partial restore) is quarantined and recomposed, not a hard error.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn damaged_published_tree_is_quarantined_and_rebuilt() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let (paths, original, index) = seed(temp.path(), true);
    let resource = ensure_from_index(&paths, &original, &index).await.unwrap();
    let root = resource.ancestors().nth(4).unwrap().to_path_buf();
    std::fs::remove_file(resource.join("include/intrin.h")).unwrap();
    std::fs::remove_file(resource.join(BUILTINS)).unwrap();
    let rebuilt = ensure_from_index(&paths, &original, &index).await.unwrap();
    assert_eq!(rebuilt, resource);
    assert!(rebuilt.join("include/intrin.h").is_file());
    assert!(rebuilt.join(BUILTINS).is_file());
    let name = root.file_name().unwrap().to_str().unwrap().to_string();
    let aside: Vec<_> = std::fs::read_dir(root.parent().unwrap())
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(&format!("{name}.bad-")))
        })
        .collect();
    assert_eq!(aside.len(), 1, "damaged tree is kept for inspection");
    // A second corruption within the same second must still quarantine cleanly
    // instead of colliding on the first `.bad-<ts>` directory name.
    std::fs::remove_file(rebuilt.join(BUILTINS)).unwrap();
    let rebuilt_again = ensure_from_index(&paths, &original, &index).await.unwrap();
    assert_eq!(rebuilt_again, resource);
    assert!(rebuilt_again.join(BUILTINS).is_file());
    let aside_after: Vec<_> = std::fs::read_dir(root.parent().unwrap())
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(&format!("{name}.bad-")))
        })
        .collect();
    assert_eq!(aside_after.len(), 2, "second damaged tree gets unique name");
}

#[test]
fn validation_error_names_the_failing_check() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = temp.path().join("tree");
    let relative = "package/lib/clang/21";
    std::fs::create_dir_all(root.join(relative).join("include")).unwrap();
    let message = |root: &Path| validate(root, relative, "id").unwrap_err().to_string();
    assert!(message(&root).contains(".complete"), "{}", message(&root));
    std::fs::write(root.join(".complete"), "id").unwrap();
    assert!(message(&root).contains("intrin.h"), "{}", message(&root));
    std::fs::write(root.join(relative).join("include/intrin.h"), "h").unwrap();
    assert!(
        message(&root).contains("clang_rt.builtins-x86_64.lib"),
        "{}",
        message(&root)
    );
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn lower_reuses_relocated_clang_resources_tree() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let (staging_paths, staging_resource, index) = seed(temp.path(), true);
    let built = ensure_from_index(&staging_paths, &staging_resource, &index)
        .await
        .unwrap();
    assert!(built.join(BUILTINS).is_file());

    // Simulate relocating the materialized tree into a read-only lower mount at
    // a different absolute path than where it was staged.
    let lower_root = temp.path().join("mounted-lower");
    let lower_parent = lower_root.join("sdk/windows-msvc/clang-resources");
    copy_resources(
        &staging_paths.root.join("sdk/windows-msvc/clang-resources"),
        &lower_parent,
    )
    .unwrap();
    let lower_resource = lower_root.join(format!(
        "bin/llvm-{}-{}/lib/clang/21",
        super::super::llvm::MANAGED_LLVM_VERSION,
        super::super::llvm::MANAGED_LLVM_REVISION
    ));
    copy_resources(&staging_resource, &lower_resource).unwrap();

    let found = recorded_lower_tree(&lower_parent, &lower_resource, "package/lib/clang/21");
    assert!(
        found.is_some(),
        "relocated SOLDR_TOOLCHAIN_LOWER clang-resources tree must hit without recompiling"
    );
    assert!(found.unwrap().join(BUILTINS).is_file());
}
