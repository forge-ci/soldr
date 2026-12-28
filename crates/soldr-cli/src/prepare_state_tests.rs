//! Save/restore state tests separated from `prepare_cmd` for the LOC ratchet.

use crate::core::{SoldrPaths, TargetTriple};
use crate::prepare_cmd::{
    blessed_xwin_cache_root, classify_target, expected_state_paths, prepare_state_roots,
    restore_prepare_state, save_prepare_state, PrepareSaveOutcome,
};

#[test]
fn expected_state_paths_uses_blessed_msvc_xwin_cache() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let paths = SoldrPaths::with_root(tmp.path().join("soldr"));
    let attrs = classify_target("x86_64-pc-windows-msvc").expect("classify");
    let xwin_root = blessed_xwin_cache_root(&paths, TargetTriple::X86_64_PC_WINDOWS_MSVC);

    let entries = expected_state_paths(&attrs, &paths).expect("expected paths");
    let xwin_entry = entries
        .iter()
        .find(|entry| entry.label == "xwin MSVC CRT + Windows SDK")
        .expect("xwin restore entry");
    assert_eq!(xwin_entry.path, xwin_root);
    assert!(!xwin_entry.present);

    std::fs::create_dir_all(xwin_root.join("xwin").join("crt").join("include"))
        .expect("mkdir crt include");
    std::fs::create_dir_all(xwin_root.join("xwin").join("sdk").join("include"))
        .expect("mkdir sdk include");
    std::fs::write(xwin_root.join(".complete"), b"").expect("write complete");

    let entries = expected_state_paths(&attrs, &paths).expect("expected paths");
    assert!(entries
        .iter()
        .any(|entry| entry.label == "xwin MSVC CRT + Windows SDK" && entry.present));
}

#[test]
fn prepare_state_roots_includes_blessed_sdk_root() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let paths = SoldrPaths::with_root(tmp.path().join("soldr"));
    let sdk_root = paths.root.join("sdk");
    std::fs::create_dir_all(&sdk_root).expect("mkdir sdk root");
    let roots = prepare_state_roots(&paths).expect("prepare roots");
    assert!(roots.iter().any(|root| root == &sdk_root));
}

#[test]
fn prepare_state_roots_includes_mingw_w64_cross_root() {
    // soldr#3257: `soldr prepare --target x86_64-pc-windows-gnu` on a Linux
    // host fetches `mingw-w64-cross` (not the Windows-host `mingw-w64-gcc`),
    // so it must be captured or the save emits an empty archive.
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let paths = SoldrPaths::with_root(tmp.path().join("soldr"));
    let cross_root = paths
        .bin
        .join("syslib")
        .join(crate::fetch::mingw_w64_gcc::MINGW_W64_CROSS_TOOL);
    std::fs::create_dir_all(&cross_root).expect("mkdir mingw cross root");
    let roots = prepare_state_roots(&paths).expect("prepare roots");
    assert!(
        roots.iter().any(|root| root == &cross_root),
        "mingw-w64-cross must be captured for a Linux-hosted win-gnu prepare"
    );
}

#[test]
fn expected_state_paths_includes_mingw_w64_cross_on_linux_host() {
    if !crate::fetch::mingw_w64_gcc::current_host_supports_mingw_w64_cross() {
        return;
    }
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let paths = SoldrPaths::with_root(tmp.path().join("soldr"));
    let attrs = classify_target("x86_64-pc-windows-gnu").expect("classify win-gnu");
    let entries = expected_state_paths(&attrs, &paths).expect("expected paths");
    assert!(
        entries
            .iter()
            .any(|entry| entry.label.contains("MinGW-w64 cross")),
        "Linux-hosted win-gnu prepare must audit the mingw-w64-cross toolchain"
    );
}

#[test]
fn gnu_restore_state_uses_the_catalogue_bundle_not_zig() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let paths = SoldrPaths::with_root(tmp.path().join("soldr"));
    let attrs = classify_target("aarch64-unknown-linux-gnu").expect("classify GNU");
    assert!(
        !attrs.needs_zig,
        "GNU must not advertise a Zig restore path"
    );

    let entries = expected_state_paths(&attrs, &paths).expect("expected paths");
    assert_eq!(entries.len(), 1);
    assert!(entries[0].label.contains("GNU/Linux toolchain"));
    assert!(!entries[0].label.to_ascii_lowercase().contains("zig"));

    let root = paths.bin.join("syslib").join("gnu-linux-toolchain");
    std::fs::create_dir_all(&root).expect("mkdir GNU root");
    let roots = prepare_state_roots(&paths).expect("prepare roots");
    assert!(roots.iter().any(|candidate| candidate == &root));
}

#[test]
fn prepare_state_archive_restores_to_a_different_soldr_root() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let source = SoldrPaths::with_root(tmp.path().join("source-soldr"));
    let gnu_marker = source
        .bin
        .join("syslib")
        .join("gnu-linux-toolchain")
        .join("ready");
    let sdk_marker = source.root.join("sdk").join("ready");
    let zig_marker = source.bin.join("zig-0.14.1").join("ready");
    let zlib_marker = source.bin.join("syslib/zlib-ng/ready");
    std::fs::create_dir_all(gnu_marker.parent().expect("GNU parent")).expect("mkdir GNU");
    std::fs::create_dir_all(sdk_marker.parent().expect("SDK parent")).expect("mkdir SDK");
    std::fs::write(&gnu_marker, b"gnu").expect("write GNU marker");
    std::fs::write(&sdk_marker, b"sdk").expect("write SDK marker");
    std::fs::create_dir_all(zig_marker.parent().expect("Zig parent")).expect("mkdir Zig");
    std::fs::write(&zig_marker, b"zig").expect("write Zig marker");
    std::fs::create_dir_all(zlib_marker.parent().expect("zlib parent")).expect("mkdir zlib");
    std::fs::write(&zlib_marker, b"zlib").expect("write zlib marker");

    let archive = tmp.path().join("prepared.tar.zst");
    save_prepare_state(&archive, &source, TargetTriple::X86_64_UNKNOWN_LINUX_GNU)
        .expect("save prepare state");

    let restored = SoldrPaths::with_root(tmp.path().join("restored-soldr"));
    restore_prepare_state(&archive, &restored).expect("restore prepare state");
    assert_eq!(
        std::fs::read(restored.bin.join("syslib/gnu-linux-toolchain/ready")).expect("GNU restored"),
        b"gnu"
    );
    assert_eq!(
        std::fs::read(restored.root.join("sdk/ready")).expect("SDK restored"),
        b"sdk"
    );
    assert_eq!(
        std::fs::read(restored.bin.join("syslib/zlib-ng/ready")).expect("zlib restored"),
        b"zlib"
    );
    assert!(
        !restored.bin.join("zig-0.14.1/ready").exists(),
        "GNU archive must not capture unrelated Zig state"
    );
}

#[test]
fn save_with_nothing_to_save_writes_no_archive_and_reports_no_saved_state() {
    // #5157: xwin served from the read-only lower cache leaves no
    // Soldr-owned dirs to archive. `prepare --save` must not claim it
    // saved state when it wrote nothing.
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let paths = SoldrPaths::with_root(tmp.path().join("soldr"));
    let archive = tmp.path().join("prepared.tar.zst");

    let outcome = save_prepare_state(&archive, &paths, TargetTriple::AARCH64_PC_WINDOWS_MSVC)
        .expect("save prepare");

    assert_eq!(outcome, PrepareSaveOutcome::NothingToSave);
    assert!(!archive.exists(), "no archive may be written");
    let report = outcome.report(&archive);
    assert!(
        report.contains("soldr prepare: nothing to save"),
        "{report}"
    );
    assert!(!report.contains("saved state"), "{report}");
}

#[test]
fn save_with_state_reports_saved_state() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let paths = SoldrPaths::with_root(tmp.path().join("soldr"));
    let marker = paths.root.join("sdk").join("ready");
    std::fs::create_dir_all(marker.parent().expect("sdk parent")).expect("mkdir sdk");
    std::fs::write(&marker, b"sdk").expect("write marker");
    let archive = tmp.path().join("prepared.tar.zst");

    let outcome = save_prepare_state(&archive, &paths, TargetTriple::AARCH64_PC_WINDOWS_MSVC)
        .expect("save prepare");

    assert_eq!(outcome, PrepareSaveOutcome::Saved);
    assert!(archive.metadata().expect("archive").len() > 0);
    assert!(outcome.report(&archive).contains("saved state to"));
}
