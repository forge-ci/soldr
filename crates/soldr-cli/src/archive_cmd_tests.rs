//! Unit coverage split from `archive_cmd.rs` for the soldr#2493 1,000-line
//! production-source ceiling.

use super::*;
use std::io::Read as _;

fn write_fake(dir: &Path, name: &str, body: &[u8]) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, body).unwrap();
    p
}

fn write_fake_rel(root: &Path, rel: &str, body: &[u8]) -> PathBuf {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&path, body).unwrap();
    path
}

fn synthesize_sources(stage: &Path, target: TargetTriple) -> ArchiveSources {
    let soldr = write_fake(stage, "soldr", b"fake-soldr-bin");
    let daemon = write_fake(stage, "soldr-daemon", b"fake-soldr-bin");
    let crgx = write_fake(stage, "crgx", b"fake-crgx");
    let chef = write_fake(stage, "cargo-chef", b"fake-cargo-chef");
    ArchiveSources {
        soldr_binary: soldr,
        required: vec![ArchiveEntry {
            archive_name: "soldr-daemon".into(),
            source: daemon,
            sha256: None,
        }],
        optional: vec![
            ArchiveEntry {
                archive_name: "crgx".into(),
                source: crgx,
                sha256: None,
            },
            ArchiveEntry {
                archive_name: "cargo-chef".into(),
                source: chef,
                sha256: None,
            },
        ],
        target_triple: target,
        soldr_version: "0.0.0-test".into(),
    }
}

fn list_archive_entries(path: &Path) -> Vec<String> {
    let file = File::open(path).expect("open archive");
    let dec = streaming::ZstdDecoder::new(file).expect("zstd decoder");
    let mut archive = streaming::TarArchive::new(dec);
    let mut names = Vec::new();
    for entry in archive.entries().expect("entries") {
        let entry = entry.expect("entry");
        let path = entry.path().expect("path").into_owned();
        names.push(path.to_string_lossy().into_owned());
    }
    names.sort();
    names
}

fn read_archive_file(path: &Path, name: &str) -> Option<Vec<u8>> {
    let file = File::open(path).expect("open archive");
    let dec = streaming::ZstdDecoder::new(file).expect("zstd decoder");
    let mut archive = streaming::TarArchive::new(dec);
    for entry in archive.entries().expect("entries") {
        let mut entry = entry.expect("entry");
        let entry_path = entry.path().expect("path").into_owned();
        if entry_path.to_string_lossy() == name {
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf).expect("read entry");
            return Some(buf);
        }
    }
    None
}

#[test]
fn archive_writes_to_output_path() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let stage = tmp.path().join("stage");
    std::fs::create_dir_all(&stage).unwrap();
    let sources = synthesize_sources(&stage, TargetTriple::X86_64_UNKNOWN_LINUX_GNU);
    let out = tmp.path().join("out.tar.zst");
    let report = build_archive(&sources, &out).expect("build_archive");
    assert!(out.is_file(), "archive must exist at {}", out.display());
    let meta = std::fs::metadata(&out).expect("metadata");
    assert!(meta.len() > 0, "archive must be non-empty");
    assert_eq!(report.bytes, meta.len());
    assert!(
        report
            .entries
            .iter()
            .all(|e| e.sha256.as_deref().is_some_and(|s| s.len() == 64)),
        "every entry must carry a 64-char sha256"
    );
}

#[test]
fn archive_errors_when_binary_missing() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    // SoldrPaths::with_root is the test-construction path used by
    // integration tests — it produces a synthetic-root layout
    // that doesn't touch the real ~/.soldr.
    let root = tmp.path().join("soldr-home");
    std::fs::create_dir_all(&root).unwrap();
    let paths = SoldrPaths::with_root(root);
    std::fs::create_dir_all(&paths.bin).unwrap();
    // chdir into a fresh empty dir so the `target/<triple>/release/soldr`
    // path resolve_sources computes is guaranteed to not exist.
    let workdir = tmp.path().join("workdir");
    std::fs::create_dir_all(&workdir).unwrap();
    // The cwd is process-global and unit tests share a process, so this
    // must be serialised against every other test that reads or writes it
    // -- `env_cmd::build_env_block` resolves its workspace from the cwd.
    // The guard restores it even if `resolve_sources` panics; the previous
    // inline restore did not, and would have stranded the cwd for every
    // later test in the binary.
    let _env = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _cwd = crate::CwdGuard::enter(&workdir);
    let target = TargetTriple::from_triple("x86_64-unknown-linux-gnu").expect("triple");
    let result = resolve_sources(&paths, &target);
    let err = result.expect_err("must error when binary missing");
    let msg = format!("{err}");
    assert!(
        msg.contains("soldr cargo build --release --target"),
        "error must name the directive command, got: {msg}",
    );
}

#[test]
fn archive_includes_expected_runtime_entries_without_shim_sidecars() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let stage = tmp.path().join("stage");
    std::fs::create_dir_all(&stage).unwrap();
    let sources = synthesize_sources(&stage, TargetTriple::X86_64_UNKNOWN_LINUX_GNU);
    let out = tmp.path().join("out.tar.zst");
    build_archive(&sources, &out).expect("build_archive");
    let entries = list_archive_entries(&out);
    for expected in [
        "soldr",
        "soldr-daemon",
        "crgx",
        "cargo-chef",
        "manifest.json",
    ] {
        assert!(
            entries.iter().any(|e| e == expected),
            "archive must contain `{expected}`, got: {entries:?}",
        );
    }
    for removed in ["soldr-shim", "soldr-clang-shim", "zccache-soldr"] {
        assert!(
            !entries.iter().any(|e| e == removed),
            "archive must not contain removed shim sidecar `{removed}`, got: {entries:?}",
        );
    }
    let manifest = read_archive_file(&out, "manifest.json").expect("manifest in archive");
    let manifest = String::from_utf8(manifest).expect("manifest is utf8");
    assert!(
        manifest.contains("\"schema_version\": 1"),
        "manifest: {manifest}"
    );
    assert!(
        manifest.contains("x86_64-unknown-linux-gnu"),
        "manifest: {manifest}"
    );
    assert!(
        manifest.contains("\"zccache_version\""),
        "manifest: {manifest}"
    );
}

#[test]
fn archive_windows_target_uses_exe_suffix() {
    // When the target triple is windows-msvc the soldr entry name
    // in the archive gets `.exe`. Required/optional entries already
    // include their own suffix in ArchiveEntry::archive_name; the
    // synthesis helper used here mirrors the non-suffix case for
    // simplicity, so we only assert the soldr entry was renamed.
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let stage = tmp.path().join("stage");
    std::fs::create_dir_all(&stage).unwrap();
    let mut sources = synthesize_sources(&stage, TargetTriple::X86_64_PC_WINDOWS_MSVC);
    // Simulate Windows binary layout: rename bundled binaries + soldr to
    // include the `.exe` suffix so the staging is realistic.
    let new_soldr = stage.join("soldr.exe");
    std::fs::rename(&sources.soldr_binary, &new_soldr).unwrap();
    sources.soldr_binary = new_soldr;
    for entry in sources
        .required
        .iter_mut()
        .chain(sources.optional.iter_mut())
    {
        let new_name = format!("{}.exe", entry.archive_name);
        let new_source = stage.join(&new_name);
        std::fs::rename(&entry.source, &new_source).unwrap();
        entry.source = new_source;
        entry.archive_name = new_name;
    }
    let out = tmp.path().join("out.tar.zst");
    build_archive(&sources, &out).expect("build_archive");
    let entries = list_archive_entries(&out);
    assert!(
        entries.iter().any(|e| e == "soldr.exe"),
        "windows archive must contain soldr.exe, got: {entries:?}",
    );
}

#[test]
fn stage_dir_archive_preserves_existing_manifest() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let stage = tmp.path().join("stage");
    std::fs::create_dir_all(&stage).unwrap();
    write_fake(&stage, "soldr", b"fake-soldr-bin");
    write_fake(&stage, "manifest.json", br#"{"schema_version":3}"#);
    let out = tmp.path().join("stage.tar.zst");

    let report = build_stage_dir_archive(&stage, &out).expect("stage archive");
    assert_eq!(report.entries.len(), 2);
    let entries = list_archive_entries(&out);
    assert_eq!(
        entries,
        vec!["manifest.json".to_string(), "soldr".to_string()]
    );
    let manifest = read_archive_file(&out, "manifest.json").expect("manifest");
    assert_eq!(manifest, br#"{"schema_version":3}"#);
}

#[test]
fn stage_dir_archive_includes_nested_sidecar_files() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let stage = tmp.path().join("stage");
    let nested = stage
        .join("soldr.dSYM")
        .join("Contents")
        .join("Resources")
        .join("DWARF");
    std::fs::create_dir_all(&nested).unwrap();
    write_fake(&stage, "soldr", b"fake-soldr-bin");
    write_fake(&nested, "soldr", b"fake-dsym");
    let out = tmp.path().join("stage.tar.zst");

    build_stage_dir_archive(&stage, &out).expect("stage archive");
    let entries = list_archive_entries(&out);
    assert!(
        entries
            .iter()
            .any(|e| e == "soldr.dSYM/Contents/Resources/DWARF/soldr"),
        "archive must contain nested dSYM payload, got: {entries:?}",
    );
}

#[test]
fn extract_archive_round_trips_stage_dir_archive() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let stage = tmp.path().join("stage");
    std::fs::create_dir_all(&stage).unwrap();
    write_fake(&stage, "soldr", b"fake-soldr-bin");
    write_fake(&stage, "manifest.json", br#"{"schema_version":3}"#);
    let out = tmp.path().join("stage.tar.zst");
    build_stage_dir_archive(&stage, &out).expect("stage archive");

    let extract = tmp.path().join("extract");
    let count = extract_archive(&out, &extract).expect("extract");
    assert_eq!(count, 2);
    assert_eq!(
        std::fs::read(extract.join("soldr")).expect("soldr"),
        b"fake-soldr-bin",
    );
    assert_eq!(
        std::fs::read(extract.join("manifest.json")).expect("manifest"),
        br#"{"schema_version":3}"#,
    );
}

#[test]
fn stage_dir_archive_with_level_9_round_trips() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let stage = tmp.path().join("stage");
    let nested = stage.join("tools");
    std::fs::create_dir_all(&nested).unwrap();
    let payload = vec![0x42u8; 64 * 1024];
    write_fake(&stage, "soldr", &payload);
    write_fake(&nested, "cargo-nextest", b"fake-nextest");
    let out = tmp.path().join("package.tar.zst");

    let report =
        build_stage_dir_archive_with_level(&stage, &out, 9).expect("stage archive level 9");
    assert_eq!(report.entries.len(), 2);
    assert!(report.bytes < payload.len() as u64);

    let extract = tmp.path().join("extract");
    let count = extract_archive(&out, &extract).expect("extract level 9");
    assert_eq!(count, 2);
    assert_eq!(
        std::fs::read(extract.join("soldr")).expect("soldr"),
        payload
    );
    assert_eq!(
        std::fs::read(extract.join("tools").join("cargo-nextest")).expect("nextest"),
        b"fake-nextest",
    );
}

#[test]
fn cached_tool_discovery_orders_by_semver_not_lexicographically() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    write_fake_rel(tmp.path(), "crgx-0.1.9/crgx", b"v0.1.9");
    let expected = write_fake_rel(tmp.path(), "crgx-0.1.10/crgx", b"v0.1.10");
    let target = TargetTriple::X86_64_UNKNOWN_LINUX_GNU;
    assert_eq!(
        find_latest_cached_tool(tmp.path(), "crgx", "crgx", target, Some(target)).as_deref(),
        Some(expected.as_path()),
        "semver 0.1.10 must beat 0.1.9 instead of alphabetical sort"
    );
}

#[test]
fn cached_tool_discovery_filters_by_target_across_from_source_and_qualified_dirs() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let host = TargetTriple::X86_64_UNKNOWN_LINUX_GNU;
    let cross = TargetTriple::AARCH64_UNKNOWN_LINUX_GNU;
    let (h, c) = (host.as_str(), cross.as_str());

    // Higher-version host-cached & wrong-target builds must be ignored for `cross`.
    write_fake_rel(tmp.path(), "crgx-9.9.9/crgx", b"host-9.9.9");
    write_fake_rel(
        tmp.path(),
        &format!("crgx-from-source/2.0.0/{h}/crgx"),
        b"h",
    );
    write_fake_rel(
        tmp.path(),
        &format!("crgx-from-source/0.1.9/{c}/crgx"),
        b"9",
    );
    let v10 = write_fake_rel(
        tmp.path(),
        &format!("crgx-from-source/0.1.10/{c}/crgx"),
        b"10",
    );
    assert_eq!(
        find_latest_cached_tool(tmp.path(), "crgx", "crgx", cross, Some(host)).as_deref(),
        Some(v10.as_path())
    );

    // Target-qualified flat dir (`<stem>-<ver>-<triple>`) also matches & orders by semver.
    let v11 = write_fake_rel(tmp.path(), &format!("crgx-0.1.11-{c}/crgx"), b"11");
    assert_eq!(
        find_latest_cached_tool(tmp.path(), "crgx", "crgx", cross, Some(host)).as_deref(),
        Some(v11.as_path())
    );
}

#[test]
fn cross_target_resolve_sources_does_not_pack_host_cached_tools() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(tmp.path().join("soldr-home"));
    write_fake_rel(&paths.bin, "crgx-0.1.10/crgx", b"host-binary");

    let host = TargetTriple::host().expect("host triple");
    let cross = if host == TargetTriple::AARCH64_UNKNOWN_LINUX_GNU {
        TargetTriple::X86_64_UNKNOWN_LINUX_GNU
    } else {
        TargetTriple::AARCH64_UNKNOWN_LINUX_GNU
    };
    let workdir = tmp.path().join("workdir");
    write_fake_rel(
        &workdir,
        &format!("target/{}/release/soldr", cross.as_str()),
        b"s",
    );

    let _env = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _cwd = crate::CwdGuard::enter(&workdir);
    let sources = resolve_sources(&paths, &cross).expect("resolve cross sources");
    assert!(
        sources.optional.is_empty(),
        "cross-target archive must not pack host-cached helper binaries: {:?}",
        sources.optional
    );
}
