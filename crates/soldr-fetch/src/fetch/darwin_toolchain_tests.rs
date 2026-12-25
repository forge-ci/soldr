use super::*;
use kernal_api::archive::streaming;

const X64: &str = "x86_64-apple-darwin";

fn fixture() -> ManifestIndex {
    ManifestIndex::from_v2_json(include_str!(
        "../../tests/fixtures/darwin-toolchain.v2.json"
    ))
    .unwrap()
}

#[test]
fn fixture_selects_exact_linux_arm64_closure_and_sdk_shape() {
    let index = fixture();
    let units = select_units(&index, HOST, TARGET, SDK_VERSION, false).unwrap();
    assert_eq!(units.len(), 4);
    assert_eq!(
        units[0].asset,
        "llvm-tools/21.1.5/linux-x64-gnu/bundle.tar.zst"
    );
    assert_eq!(
        units[1].asset,
        "compiler-rt/21.1.5/darwin-arm64/bundle.tar.zst"
    );
    assert_eq!(units[2].asset, "swift/6.3.2/linux-x64-gnu/bundle.tar.zst");
    assert!(units[3].asset.contains("26.5/darwin-aarch64/"));
    assert!(
        select_units(&index, HOST, TARGET, SDK_VERSION, true).unwrap()[3]
            .asset
            .contains("darwin-universal2/")
    );
    assert!(super::super::apple_sdk::SUPPORTED_APPLE_SDK_VERSIONS.contains(&SDK_VERSION));
}

/// soldr#5156: there is no thin x86_64 SDK 26.5, so x86_64 always takes the
/// universal one, and its own compiler-rt.
#[test]
fn x86_64_selects_its_compiler_rt_and_the_universal_sdk() {
    let index = fixture();
    for universal in [false, true] {
        let units = select_units(&index, HOST, X64, SDK_VERSION, universal).unwrap();
        let assets: Vec<_> = units.iter().map(|unit| unit.asset.as_str()).collect();
        assert_eq!(
            assets,
            [
                "llvm-tools/21.1.5/linux-x64-gnu/bundle.tar.zst",
                "compiler-rt/21.1.5/darwin-x64/bundle.tar.zst",
                "swift/6.3.2/linux-x64-gnu/bundle.tar.zst",
                "apple-sdk/26.5/darwin-universal2/sdk.tar.zst",
            ]
        );
    }
    let mut index = fixture();
    index
        .entries
        .retain(|entry| !entry.asset.contains("darwin-x64"));
    let error = select_units(&index, HOST, X64, SDK_VERSION, false).unwrap_err();
    assert!(error.to_string().contains("darwin-x64"), "{error}");
}

fn llvm_archive() -> Vec<u8> {
    archive(&[
        ("manifest.json", b"LLVM provenance"),
        ("package/bin/clang", b"clang"),
        ("package/bin/clang++", b"clang++"),
        ("package/bin/llvm-ar", b"llvm-ar"),
        ("package/bin/llvm-ranlib", b"llvm-ranlib"),
        ("package/bin/ld64.lld", b"ld64.lld"),
        ("package/bin/dsymutil", b"dsymutil"),
        ("package/bin/llvm-dsymutil", b"dsymutil"),
    ])
}

fn runtime_archive() -> Vec<u8> {
    archive(&[
        ("manifest.json", b"runtime provenance"),
        (
            "package/lib/clang/21/lib/darwin/libclang_rt.osx.a",
            b"builtins",
        ),
        (
            "package/lib/clang/21/lib/darwin/libclang_rt.asan_osx_dynamic.dylib",
            b"asan",
        ),
        (
            "package/lib/clang/21/lib/darwin/libclang_rt.ubsan_osx_dynamic.dylib",
            b"ubsan",
        ),
        (
            "package/lib/clang/21/lib/darwin/libclang_rt.tsan_osx_dynamic.dylib",
            b"tsan",
        ),
        (
            "package/lib/clang/21/lib/darwin/libclang_rt.lsan_osx_dynamic.dylib",
            b"lsan",
        ),
        (
            "package/lib/clang/21/include/sanitizer/asan_interface.h",
            b"headers",
        ),
    ])
}

fn swift_archive() -> Vec<u8> {
    archive(&[
        ("package/bin/swiftc", b"swiftc"),
        ("package/lib/swift/host/plugin", b"Linux plugin"),
        ("package/lib/swift/clang/include/stddef.h", b"importer"),
        ("package/lib/swift/CoreFoundation/wrong.h", b"must not leak"),
    ])
}

fn sdk_archive(sdk_version: &str) -> Vec<u8> {
    let sdk_settings = format!(r#"{{"Version":"{sdk_version}"}}"#);
    archive(&[
        ("package/sdk/SDKSettings.json", sdk_settings.as_bytes()),
        ("package/sdk/usr/include/stdio.h", b"stdio"),
        ("package/sdk/usr/lib/swift/shim.h", b"sdk shim"),
        (
            "package/swift-resource-dir/macosx/Swift.swiftmodule/arm64.swiftinterface",
            b"target overlay",
        ),
        (
            "package/swift-resource-dir/shims/module.modulemap",
            b"Darwin shim",
        ),
        (
            "package/swift-resource-dir/apinotes/AppKit.apinotes",
            b"apinotes",
        ),
        ("package/swift-resource-dir/swiftToCxx/header.h", b"cxx"),
    ])
}

#[test]
fn rejects_wrong_host_target_version_and_missing_or_misbound_units() {
    let index = fixture();
    for (host, target, sdk) in [
        ("aarch64-unknown-linux-gnu", TARGET, SDK_VERSION),
        (HOST, "arm64-apple-macosx11.0", SDK_VERSION),
        (HOST, X64, "14.5"),
        (HOST, TARGET, "14.5"),
        (HOST, TARGET, "26.5/../../escape"),
    ] {
        assert!(select_units(&index, host, target, sdk, false).is_err());
    }
    for n in 0..4 {
        let mut index = fixture();
        index.entries.remove(n);
        assert!(select_units(&index, HOST, TARGET, SDK_VERSION, false).is_err());
    }
    let mut index = fixture();
    index.entries[1].source_path = Some("compiler-rt/21.1.6/darwin-arm64/bundle.tar.zst".into());
    assert!(select_units(&index, HOST, TARGET, SDK_VERSION, false).is_err());
}

fn archive(files: &[(&str, &[u8])]) -> Vec<u8> {
    let encoder = streaming::ZstdEncoder::new(Vec::new(), 1).unwrap();
    let mut tar = streaming::TarBuilder::new(encoder);
    for (name, bytes) in files {
        let mut header = streaming::TarHeader::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o755);
        // Match published GNU tar bundles. append_data/set_path normalize `./`,
        // so preserve the raw name to exercise the overlay filter's boundary.
        let name = format!("./{name}");
        assert!(name.len() < 100);
        header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
        header.set_cksum();
        tar.append(&header, *bytes).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

fn seeded(root: &Path, sdk_version: &str) -> (SoldrPaths, ManifestIndex) {
    let paths = SoldrPaths::with_root(root.to_path_buf());
    let cache = paths.cache.join("catalogue-v2/assets");
    std::fs::create_dir_all(&cache).unwrap();
    let archives = [
        llvm_archive(),
        runtime_archive(),
        swift_archive(),
        sdk_archive(sdk_version),
    ];
    let mut index = fixture();
    for (entry, bytes) in index.entries.iter_mut().zip(archives) {
        entry.sha256 = super::super::trust::sha256_of(&bytes);
        entry.size_bytes = bytes.len() as u64;
        std::fs::write(cache.join(&entry.sha256), bytes).unwrap();
    }
    (paths, index)
}

/// The x86_64 closure: its compiler-rt unit holds the builtins only.
fn seeded_x64(root: &Path) -> (SoldrPaths, ManifestIndex) {
    let (paths, mut index) = seeded(root, SDK_VERSION);
    let cache = paths.cache.join("catalogue-v2/assets");
    let runtime = archive(&[
        ("manifest.json", b"x86_64 runtime provenance"),
        (
            "package/lib/clang/21/lib/darwin/libclang_rt.osx.a",
            b"x86_64 builtins",
        ),
    ]);
    for (asset, bytes) in [
        ("compiler-rt/21.1.5/darwin-x64/bundle.tar.zst", runtime),
        (
            "apple-sdk/26.5/darwin-universal2/sdk.tar.zst",
            sdk_archive(SDK_VERSION),
        ),
    ] {
        let entry = index
            .entries
            .iter_mut()
            .find(|entry| entry.asset == asset)
            .unwrap();
        entry.sha256 = super::super::trust::sha256_of(&bytes);
        entry.size_bytes = bytes.len() as u64;
        std::fs::write(cache.join(&entry.sha256), bytes).unwrap();
    }
    (paths, index)
}

// Resource composition uses Linux directory-link behavior. The decision and
// catalogue/transport tests below remain portable on every host.
fn provisioning_host() -> bool {
    let runnable = super::super::catalogue_linux_host::current_host_fitness(
        super::super::catalogue_linux_host::GNU_BUNDLE_HOST,
    )
    .is_runnable();
    if !runnable {
        eprintln!("skip: Darwin closure installation requires a glibc Linux x64 host");
    }
    runnable
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn fixture_installs_resources_atomically_and_reuses_complete_closure() {
    if !provisioning_host() {
        return;
    }
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let (paths, index) = seeded(&tmp.path().join("shared root"), SDK_VERSION);
    let tool = ensure_from_index(&paths, &index, HOST, TARGET, SDK_VERSION, false)
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(tool.root.join("llvm/manifest.json")).unwrap(),
        b"LLVM provenance"
    );
    assert_eq!(
        std::fs::read(tool.root.join("runtime/manifest.json")).unwrap(),
        b"runtime provenance"
    );
    assert_eq!(
        crate::platform::fs::permissions::mode(&tool.root).unwrap() & 0o777,
        0o755
    );
    assert!(tool.root.starts_with(paths.root.join("sdk/darwin")));
    assert_eq!(
        std::fs::read(tool.compiler_rt.join("libclang_rt.asan_osx_dynamic.dylib")).unwrap(),
        b"asan"
    );
    assert!(tool
        .clang_resource_dir
        .join("include/sanitizer/asan_interface.h")
        .is_file());
    assert!(tool.swift_resource_dir.join("host/plugin").is_file());
    assert!(tool
        .swift_resource_dir
        .join("macosx/Swift.swiftmodule/arm64.swiftinterface")
        .is_file());
    assert!(tool
        .swift_resource_dir
        .join("clang/include/stddef.h")
        .is_file());
    assert!(tool
        .swift_resource_dir
        .join("shims/module.modulemap")
        .is_file());
    assert!(!tool.swift_resource_dir.join("CoreFoundation").exists());
    assert!(tool.dsymutil.is_file() && tool.llvm_dsymutil.is_file());
    assert!(tool
        .swift_compile_args
        .contains(&tool.swift_resource_dir.join("shims").display().to_string()));
    assert!(tool
        .swift_link_args
        .contains(&tool.clang.parent().unwrap().display().to_string()));
    assert!(!serde_json::to_string(&tool).unwrap().contains(".staging-"));
    let cmake = std::fs::read_to_string(&tool.cmake_toolchain_file).unwrap();
    assert!(cmake.contains("CMAKE_Swift_COMPILER"));
    assert!(cmake.contains("shared root"));
    assert!(cmake.contains("-tools-directory"));
    // CMake configures Objective-C as languages of their own: without these it
    // runs clang for the host, which refuses `-arch`.
    for (language, compiler) in [("OBJC", &tool.clang), ("OBJCXX", &tool.clangxx)] {
        for line in [
            format!("set(CMAKE_{language}_COMPILER \"{}\")", compiler.display()),
            format!("set(CMAKE_{language}_COMPILER_TARGET \"arm64-apple-darwin\")"),
            format!("set(CMAKE_{language}_FLAGS_INIT "),
        ] {
            assert!(cmake.contains(&line), "{line}\n{cmake}");
        }
    }
    assert!(cmake.contains("LINK_LANGUAGE:C,CXX,OBJC,OBJCXX>"));
    assert!(!tool
        .c_compile_args
        .iter()
        .any(|a| a.starts_with("-fuse-ld")));
    assert_eq!(tool.c_link_args, ["-fuse-ld=lld"]);
    assert!(!cmake.contains("x86_64"), "{cmake}");
    assert_swift_link_names_the_sdk(&tool);
    let mtime = std::fs::metadata(tool.root.join(".complete"))
        .unwrap()
        .modified()
        .unwrap();
    let again = ensure_from_index(&paths, &index, HOST, TARGET, SDK_VERSION, false)
        .await
        .unwrap();
    assert_eq!(tool.root, again.root);
    assert_eq!(
        mtime,
        std::fs::metadata(tool.root.join(".complete"))
            .unwrap()
            .modified()
            .unwrap()
    );
}

/// soldr#5156: swiftc gives Clang only `--sysroot`, from which Clang does not
/// read the SDK version, so the image recorded the deployment target as its SDK.
fn assert_swift_link_names_the_sdk(tool: &DarwinToolchain) {
    let sdk = tool.sdk.display().to_string();
    assert!(
        tool.swift_link_args.windows(4).any(|args| args
            == [
                "-Xclang-linker",
                "-isysroot",
                "-Xclang-linker",
                sdk.as_str()
            ]),
        "{:?}",
        tool.swift_link_args
    );
    let cmake = std::fs::read_to_string(&tool.cmake_toolchain_file).unwrap();
    assert!(cmake.contains("-Xclang-linker"), "{cmake}");
}

/// soldr#5156: the x86_64 closure has its own root, names x86_64 everywhere,
/// and signs C links too: `ld64.lld` signs only arm64 by default.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn x86_64_closure_installs_beside_arm64_and_targets_x86_64() {
    if !provisioning_host() {
        return;
    }
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let (paths, index) = seeded_x64(tmp.path());
    let arm = ensure_from_index(&paths, &index, HOST, TARGET, SDK_VERSION, false)
        .await
        .unwrap();
    let tool = ensure_from_index(&paths, &index, HOST, X64, SDK_VERSION, false)
        .await
        .unwrap();
    assert_eq!(tool.target, X64);
    assert_ne!(tool.identity, arm.identity);
    assert!(
        tool.root
            .to_string_lossy()
            .contains("sdk/darwin/x86_64-apple-darwin/"),
        "{}",
        tool.root.display()
    );
    assert_eq!(
        std::fs::read(tool.compiler_rt.join("libclang_rt.osx.a")).unwrap(),
        b"x86_64 builtins"
    );
    for args in [&tool.swift_compile_args, &tool.swift_link_args] {
        assert_eq!(args[..2], ["-target", "x86_64-apple-macosx11.0"]);
    }
    assert_eq!(tool.c_compile_args[0], "--target=x86_64-apple-macosx11.0");
    assert_eq!(tool.c_link_args, ["-fuse-ld=lld", "-Wl,-adhoc_codesign"]);
    assert_swift_link_names_the_sdk(&tool);
    let cmake = std::fs::read_to_string(&tool.cmake_toolchain_file).unwrap();
    for line in [
        "set(CMAKE_SYSTEM_PROCESSOR \"x86_64\")",
        "set(CMAKE_C_COMPILER_TARGET \"x86_64-apple-darwin\")",
        "set(CMAKE_OSX_ARCHITECTURES \"x86_64\")",
        "set(CMAKE_Swift_COMPILER_TARGET \"x86_64-apple-macosx${CMAKE_OSX_DEPLOYMENT_TARGET}\")",
        "-Wl,-adhoc_codesign",
    ] {
        assert!(cmake.contains(line), "{line}\n{cmake}");
    }
    assert!(!cmake.contains("arm64"), "{cmake}");
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn mismatched_sdk_or_missing_debug_tool_never_publishes_and_preserves_previous() {
    if !provisioning_host() {
        return;
    }
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let (paths, mut index) = seeded(tmp.path(), "15.5");
    let err = ensure_from_index(&paths, &index, HOST, TARGET, SDK_VERSION, false)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("version mismatch"), "{err}");
    let expected = identity(
        &ARCHES[0],
        &select_units(&index, HOST, TARGET, SDK_VERSION, false).unwrap(),
    );
    assert!(!paths
        .root
        .join("sdk/darwin")
        .join(TARGET)
        .join(format!(
            "llvm-{LLVM_VERSION}-swift-{SWIFT_VERSION}-sdk-{SDK_VERSION}"
        ))
        .join(expected)
        .exists());
    let (_, good) = seeded(tmp.path(), SDK_VERSION);
    let tool = ensure_from_index(&paths, &good, HOST, TARGET, SDK_VERSION, false)
        .await
        .unwrap();
    let bytes = archive(&[
        ("package/bin/clang", b"clang"),
        ("package/bin/clang++", b"clang++"),
        ("package/bin/llvm-ar", b"llvm-ar"),
        ("package/bin/llvm-ranlib", b"llvm-ranlib"),
        ("package/bin/ld64.lld", b"ld64.lld"),
        ("package/bin/llvm-dsymutil", b"llvm-dsymutil"),
    ]);
    index = good;
    index.entries[0].sha256 = super::super::trust::sha256_of(&bytes);
    index.entries[0].size_bytes = bytes.len() as u64;
    std::fs::write(
        paths
            .cache
            .join("catalogue-v2/assets")
            .join(&index.entries[0].sha256),
        bytes,
    )
    .unwrap();
    assert!(
        ensure_from_index(&paths, &index, HOST, TARGET, SDK_VERSION, false)
            .await
            .unwrap_err()
            .to_string()
            .contains("bin/dsymutil")
    );
    assert!(tool.dsymutil.is_file());
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn wrong_logical_hash_fails_verification_before_promotion() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let (paths, mut index) = seeded(tmp.path(), SDK_VERSION);
    let original = index.entries[0].sha256.clone();
    let bytes = std::fs::read(paths.cache.join("catalogue-v2/assets").join(&original)).unwrap();
    let parts = paths.cache.join("catalogue-v2/parts");
    std::fs::create_dir_all(&parts).unwrap();
    std::fs::write(parts.join(&original), &bytes).unwrap();
    index.entries[0].transport = manifest_lookup::AssetTransport::Multipart {
        parts: vec![manifest_lookup::Part {
            number: 1,
            size_bytes: bytes.len() as u64,
            sha256: original,
            urls: vec!["https://example.invalid/unused".into()],
        }],
    };
    index.entries[0].sha256 = "f".repeat(64);
    let err = ensure_from_index(&paths, &index, HOST, TARGET, SDK_VERSION, false)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("hash verification"), "{err}");
}

#[test]
fn six_slots_converge_on_one_complete_install() {
    if !provisioning_host() {
        return;
    }
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let (paths, index) = seeded(tmp.path(), SDK_VERSION);
    let threads: Vec<_> = (0..6)
        .map(|_| {
            let paths = paths.clone();
            let index = index.clone();
            std::thread::spawn(move || {
                kernal_api::rt::tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(ensure_from_index(
                        &paths,
                        &index,
                        HOST,
                        TARGET,
                        SDK_VERSION,
                        false,
                    ))
                    .unwrap()
                    .root
            })
        })
        .collect();
    let roots: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    assert!(roots.iter().all(|r| *r == roots[0]));
    assert!(roots[0].join(".complete").is_file());
    assert!(!std::fs::read_dir(roots[0].parent().unwrap())
        .unwrap()
        .any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".staging-")));
}

#[test]
fn identity_changes_with_content_size_and_sdk_shape() {
    let index = fixture();
    let mut units = select_units(&index, HOST, TARGET, SDK_VERSION, false).unwrap();
    let original = identity(&ARCHES[0], &units);
    units[0].sha256 = "f".repeat(64);
    assert_ne!(identity(&ARCHES[0], &units), original);
    units = select_units(&index, HOST, TARGET, SDK_VERSION, false).unwrap();
    units[0].size_bytes += 1;
    assert_ne!(identity(&ARCHES[0], &units), original);
    assert_ne!(
        identity(
            &ARCHES[0],
            &select_units(&index, HOST, TARGET, SDK_VERSION, true).unwrap()
        ),
        original
    );
}
