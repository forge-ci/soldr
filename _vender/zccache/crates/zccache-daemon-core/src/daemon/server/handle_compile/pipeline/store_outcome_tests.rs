use crate::core::NormalizedPath;
use crate::daemon::server::dependency_policy::DependencyDiscoveryMode;

#[test]
fn mmd_fallback_tracks_user_headers_but_omits_system_roots() {
    let temp = tempfile::tempdir().unwrap();
    let user_dir = temp.path().join("user");
    let system_dir = temp.path().join("system");
    std::fs::create_dir_all(&user_dir).unwrap();
    std::fs::create_dir_all(&system_dir).unwrap();
    let source = temp.path().join("main.cpp");
    let user_header = user_dir.join("user.hpp");
    let system_header = system_dir.join("system.hpp");
    std::fs::write(&source, "#include <user.hpp>\n#include <system.hpp>\n").unwrap();
    std::fs::write(&user_header, "#define USER 1\n").unwrap();
    std::fs::write(&system_header, "#define SYSTEM 1\n").unwrap();
    let source: NormalizedPath = std::fs::canonicalize(source).unwrap().into();
    let user_header: NormalizedPath = std::fs::canonicalize(user_header).unwrap().into();
    let system_header: NormalizedPath = std::fs::canonicalize(system_header).unwrap().into();
    let search = crate::depgraph::IncludeSearchPaths {
        user: vec![user_dir.into()],
        system: vec![system_dir.into()],
        ..Default::default()
    }
    .canonicalized();

    let mut result = crate::depgraph::scanner::scan_recursive(&source, &search);
    super::scan::apply_static_fallback_policy(
        DependencyDiscoveryMode::SkipSystemHeaders,
        true,
        &mut result,
        &search,
    );

    assert!(result.resolved.contains(&user_header));
    assert!(!result.resolved.contains(&system_header));
    assert!(result.unresolved.is_empty());
    assert!(result.has_computed);
}

#[test]
fn compiler_manifest_keeps_user_header_beneath_system_root() {
    let search = crate::depgraph::IncludeSearchPaths {
        system: vec!["/sdk".into()],
        ..Default::default()
    };
    let sibling: NormalizedPath = "/sdk/project/config.hpp".into();
    let mut result = crate::depgraph::ScanResult {
        resolved: vec![sibling.clone()],
        unresolved: Vec::new(),
        has_computed: false,
    };

    super::scan::apply_static_fallback_policy(
        DependencyDiscoveryMode::SkipSystemHeaders,
        false,
        &mut result,
        &search,
    );

    assert_eq!(result.resolved, vec![sibling]);
    assert!(!result.has_computed);
}

#[test]
fn dylint_cdylib_store_rejects_symbol_less_stub_and_accepts_valid_elf() {
    use crate::daemon::server::RustcOutputFile;

    let temp = tempfile::tempdir().unwrap();
    let dylib_path = temp.path().join("libdemo_lint.so");

    let args = vec![
        "--crate-name".to_string(),
        "demo_lint".to_string(),
        "--crate-type".to_string(),
        "cdylib".to_string(),
        "-C".to_string(),
        "linker=dylint-link".to_string(),
        "--emit=dep-info,link".to_string(),
        "src/lib.rs".to_string(),
    ];
    let parsed = crate::depgraph::parse_rustc_args(&args, temp.path());

    // 16 KB valid Mach-O header with 0 exported symbols (soldr#5656 stub dylib).
    let mut stub = Vec::with_capacity(16 * 1024);
    stub.extend_from_slice(&0xfeed_facfu32.to_le_bytes()); // MH_MAGIC_64
    stub.extend_from_slice(&0x0100_000cu32.to_le_bytes()); // ARM64
    stub.extend_from_slice(&0u32.to_le_bytes());
    stub.extend_from_slice(&6u32.to_le_bytes()); // MH_DYLIB
    stub.extend_from_slice(&1u32.to_le_bytes()); // ncmds
    stub.extend_from_slice(&24u32.to_le_bytes()); // sizeofcmds
    stub.extend_from_slice(&0u32.to_le_bytes());
    stub.extend_from_slice(&0u32.to_le_bytes());
    // LC_SYMTAB with nsyms = 0
    stub.extend_from_slice(&2u32.to_le_bytes());
    stub.extend_from_slice(&24u32.to_le_bytes());
    stub.extend_from_slice(&56u32.to_le_bytes());
    stub.extend_from_slice(&0u32.to_le_bytes());
    stub.extend_from_slice(&56u32.to_le_bytes());
    stub.extend_from_slice(&1u32.to_le_bytes());
    stub.resize(16 * 1024, 0);
    std::fs::write(&dylib_path, &stub).unwrap();

    let outputs = vec![RustcOutputFile {
        name: "libdemo_lint.so".to_string(),
        path: NormalizedPath::new(&dylib_path),
        size: stub.len() as u64,
    }];
    let err = super::validate_dylint_cdylib_store_outputs(Some(&parsed), Some(&outputs))
        .expect_err("16 KB symbol-less stub dylib must never enter zccache");
    assert!(err.contains("dylint_version"), "{err}");

    // Valid Mach-O exporting `_dylint_version` is accepted.
    let mut valid = Vec::new();
    valid.extend_from_slice(&0xfeed_facfu32.to_le_bytes());
    valid.extend_from_slice(&0x0100_000cu32.to_le_bytes());
    valid.extend_from_slice(&0u32.to_le_bytes());
    valid.extend_from_slice(&6u32.to_le_bytes());
    valid.extend_from_slice(&1u32.to_le_bytes());
    valid.extend_from_slice(&24u32.to_le_bytes());
    valid.extend_from_slice(&0u32.to_le_bytes());
    valid.extend_from_slice(&0u32.to_le_bytes());
    // LC_SYMTAB: symoff=56, nsyms=1, stroff=72, strsize=17
    valid.extend_from_slice(&2u32.to_le_bytes());
    valid.extend_from_slice(&24u32.to_le_bytes());
    valid.extend_from_slice(&56u32.to_le_bytes());
    valid.extend_from_slice(&1u32.to_le_bytes());
    valid.extend_from_slice(&72u32.to_le_bytes());
    valid.extend_from_slice(&17u32.to_le_bytes());
    // nlist_64
    valid.extend_from_slice(&1u32.to_le_bytes());
    valid.push(0x0f); // N_SECT | N_EXT
    valid.push(1);
    valid.extend_from_slice(&0u16.to_le_bytes());
    valid.extend_from_slice(&0x1000u64.to_le_bytes());
    valid.extend_from_slice(b"\0_dylint_version\0");
    std::fs::write(&dylib_path, &valid).unwrap();

    let outputs = vec![RustcOutputFile {
        name: "libdemo_lint.so".to_string(),
        path: NormalizedPath::new(&dylib_path),
        size: valid.len() as u64,
    }];
    super::validate_dylint_cdylib_store_outputs(Some(&parsed), Some(&outputs))
        .expect("valid Dylint cdylib exporting dylint_version must be cacheable");
}
