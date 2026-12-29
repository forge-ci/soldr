#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::*;

const ROOT: &str = "Crate info:\nname umbrella-123\nhash 123 stable_crate_id StableCrateId(7)\nproc_macro false\ntriple x86_64-unknown-linux-gnu\n=External Dependencies=\n1 choice-456 hash abc host_hash None kind Explicit public\n\n";

#[test]
fn perf_large_extern_inventory_avoids_per_library_rustc_probes() {
    let compiler = crate::test_support::find_rustc().expect("real rustc required");
    let fixture = tempfile::tempdir().unwrap();
    let dir: NormalizedPath = fixture.path().join("deps").into();
    std::fs::create_dir(&dir).unwrap();
    let mut externs = Vec::new();
    for index in 0..50 {
        let path = dir.join(format!("libunit_{index}.rlib"));
        // Own-byte archives deliberately have no compiler metadata. The cold
        // inventory must not launch -Zls. The compiler validates on a miss.
        std::fs::write(&path, format!("!<arch>\n{index}")).unwrap();
        externs.push(ExternCrate {
            name: format!("unit_{index}"),
            path,
        });
    }
    let before = library_metadata::probe_count();
    let files = MetadataCache::new();
    let compiler_hash = crate::hash::hash_bytes(b"2174 cold inventory spawn count");
    let resolved = inputs(
        &externs,
        std::slice::from_ref(&dir),
        &compiler,
        compiler_hash,
        &files,
        ProbeContext::for_dir(fixture.path()),
    )
    .unwrap();
    for external in &externs {
        assert!(resolved.iter().any(|input| input.path == external.path));
    }
    assert_eq!(
        library_metadata::probe_count(),
        before + 1,
        "cold links need only the default target-directory probe, independent of extern count"
    );
    std::fs::write(&externs[0].path, b"!<thin>\n0").unwrap();
    assert!(
        inputs(
            &externs,
            &[dir],
            &compiler,
            compiler_hash,
            &files,
            ProbeContext::for_dir(fixture.path()),
        )
        .is_err(),
        "a changed digest must not reuse the regular-archive verdict"
    );
}

#[test]
fn metadata_preserves_exact_crate_identities_and_fails_closed() {
    let metadata = library_metadata::parse(ROOT).unwrap();
    assert_eq!(metadata.stem, "umbrella-123");
    assert_eq!(metadata.hash, 0x123);
    assert_eq!(metadata.dependencies[0].stem, "choice-456");
    assert_eq!(metadata.dependencies[0].hash, 0xabc);
    for bad in [
        ROOT.replace("host_hash None", "host_hash Some(123)"),
        ROOT.replace("1 choice", "2 choice"),
        ROOT.replace("choice-456", "../choice"),
        ROOT.replace("=External Dependencies=", "unknown"),
    ] {
        assert!(library_metadata::parse(&bad).is_err());
    }
    assert!(library_metadata::parse("unknown -Zls kind").is_err());
    assert!(
        library_metadata::parse(ROOT.trim_end()).is_err(),
        "truncated lists must not be admitted"
    );
}

#[test]
fn named_candidates_include_metadata_and_codegen_but_not_unrelated_files() {
    let fixture = tempfile::tempdir().unwrap();
    let one: NormalizedPath = fixture.path().join("one").into();
    let two: NormalizedPath = fixture.path().join("two").into();
    std::fs::create_dir_all(&one).unwrap();
    std::fs::create_dir_all(&two).unwrap();
    for name in ["libchoice.rlib", "libchoice.rmeta", "libunrelated.rlib"] {
        std::fs::write(one.join(name), b"fixture").unwrap();
    }
    assert_eq!(
        candidates("choice", &[(one.clone(), None)], false)
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        candidates("choice", &[(one.clone(), None)], true).unwrap(),
        vec![one.join("libchoice.rmeta")]
    );
    #[cfg(target_os = "linux")]
    {
        let inventory = Some(indexed_names(&one).unwrap());
        assert_eq!(
            candidates("choice", &[(one.clone(), inventory)], false).unwrap(),
            candidates("choice", &[(one.clone(), None)], false).unwrap()
        );
    }
    assert!(candidates("missing", &[(one.clone(), None)], false).is_err());
    std::fs::write(two.join("libchoice.rlib"), b"other").unwrap();
    assert!(candidates("choice", &[(one, None), (two, None)], false).is_err());
}

#[test]
#[cfg(target_os = "linux")]
fn rejects_inventory_after_an_exact_candidate_is_published() {
    let fixture = tempfile::tempdir().unwrap();
    let root: NormalizedPath = fixture.path().into();
    let search = [(root.clone(), indexed_names(&root))];
    assert!(search[0].1.is_some());
    verify_directory_inventories(&search).unwrap();
    std::fs::write(root.join("libchoice-exact.rmeta"), b"published").unwrap();
    assert_eq!(
        verify_directory_inventories(&search),
        Err("Rust search directory changed after inventory")
    );
}

#[test]
#[cfg(target_os = "linux")]
fn perf_indexed_candidates_stat_only_present_library_names() {
    const DIRS: usize = 24;
    const LIBRARIES: usize = 32;

    let fixture = tempfile::tempdir().unwrap();
    let directories = (0..DIRS)
        .map(|index| {
            let directory = fixture.path().join(format!("dependency-{index}"));
            std::fs::create_dir(&directory).unwrap();
            NormalizedPath::from(directory)
        })
        .collect::<Vec<_>>();
    let library_dir = directories.last().unwrap();
    for index in 0..LIBRARIES {
        std::fs::write(
            library_dir.join(format!("libchoice-{index}.rmeta")),
            b"fixture",
        )
        .unwrap();
    }

    let start = std::time::Instant::now();
    let search = directories
        .into_iter()
        .map(|path| {
            let inventory = indexed_names(&path).unwrap();
            (path, Some(inventory))
        })
        .collect::<Vec<_>>();
    CANDIDATE_PROBES.with(|probes| probes.set(0));
    for index in 0..LIBRARIES {
        assert_eq!(
            candidates(&format!("choice-{index}"), &search, false)
                .unwrap()
                .len(),
            1
        );
    }
    assert_eq!(CANDIDATE_PROBES.with(std::cell::Cell::get), LIBRARIES);
    assert!(
        start.elapsed() < std::time::Duration::from_millis(100),
        "indexing and candidate lookup took {:?}",
        start.elapsed()
    );
}

#[test]
fn perf_library_metadata_warm_lookup_reuses_probes_and_shared_closure() {
    let compiler = crate::test_support::find_rustc().expect("real rustc required");
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("probe.rs");
    let library: NormalizedPath = fixture.path().join("libprobe-before.rmeta").into();
    std::fs::write(&source, "pub fn value() -> u32 { 17 }").unwrap();
    let mut command = std::process::Command::new(compiler.as_path());
    command
        .args([
            "--crate-type=rlib",
            "--crate-name=probe",
            "--emit=metadata",
            "-Cextra-filename=-before",
        ])
        .arg(&source)
        .arg("--out-dir")
        .arg(fixture.path());
    let output = zccache_test_support::test_child::TestChild::spawn(command)
        .unwrap()
        .finish(std::time::Duration::from_secs(30))
        .unwrap();
    assert_eq!(output.code, Some(0), "{}", output.stderr_text());
    kernal_api::platform::fs::set_file_mtime(
        library.as_path(),
        kernal_api::platform::fs::FileTime::from_unix_time(1_600_000_000, 0),
    )
    .unwrap();
    let files = MetadataCache::new();
    let compiler_hash = crate::hash::hash_bytes(b"1930 real metadata warm lookup");
    let before = library_metadata::probe_count();
    let probe = ProbeContext::for_dir(fixture.path());
    let first =
        library_metadata::inspect(&compiler, compiler_hash, &library, &files, probe).unwrap();
    let directory =
        library_metadata::target_directory(&compiler, compiler_hash, Some(&first.triple), probe)
            .unwrap();
    for _ in 0..20 {
        let again =
            library_metadata::inspect(&compiler, compiler_hash, &library, &files, probe).unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(
            library_metadata::target_directory(
                &compiler,
                compiler_hash,
                Some(&first.triple),
                probe
            )
            .unwrap(),
            directory
        );
    }
    assert_eq!(
        library_metadata::probe_count(),
        before + 2,
        "warm hits must reuse decoded metadata"
    );

    // #2174: the link fixture supplies 50 externs with the same std closure.
    // Memoizing metadata alone must not leave 50 repetitions of its resolution.
    let externs = (0..50)
        .map(|index| ExternCrate {
            name: format!("alias_{index}"),
            path: library.clone(),
        })
        .collect::<Vec<_>>();
    let mut best_ns = u128::MAX;
    for _ in 0..3 {
        let start = std::time::Instant::now();
        let resolved = inputs(
            &externs,
            &[],
            &compiler,
            compiler_hash,
            &files,
            ProbeContext::for_dir(fixture.path()),
        )
        .unwrap();
        best_ns = best_ns.min(start.elapsed().as_nanos());
        assert!(
            !resolved.is_empty(),
            "the real std closure must be verified"
        );
    }
    eprintln!("50-extern shared Rust closure best_ns={best_ns}");
    assert!(
        best_ns < std::time::Duration::from_millis(30).as_nanos(),
        "shared Rust library closure took {best_ns}ns; resolve it once per request"
    );
}

#[test]
#[cfg(target_os = "linux")]
fn resolves_renamed_metadata_used_by_a_transitive_compiler_request() {
    let compiler = crate::test_support::find_rustc().expect("real rustc required");
    let fixture = tempfile::tempdir().unwrap();
    let compile = |name: &str, source: &str, extra: &[String]| {
        let path = fixture.path().join(format!("{name}.rs"));
        std::fs::write(&path, source).unwrap();
        let mut command = std::process::Command::new(compiler.as_path());
        command
            .args([
                "--edition=2021",
                "--crate-type=rlib",
                "--emit=metadata,link",
                "--crate-name",
                name,
            ])
            .arg(path)
            .arg("--out-dir")
            .arg(fixture.path())
            .args(extra);
        let output = zccache_test_support::test_child::TestChild::spawn(command)
            .unwrap()
            .finish(std::time::Duration::from_secs(30))
            .unwrap();
        assert_eq!(output.code, Some(0), "{}", output.stderr_text());
    };
    let original: NormalizedPath = fixture.path().join("libprobe-before.rmeta").into();
    compile(
        "probe",
        "pub struct Value;",
        &["-Cextra-filename=-before".into()],
    );
    compile(
        "umbrella",
        "pub fn value() -> probe::Value { probe::Value }",
        &[
            "--extern".into(),
            format!("probe={}", original.as_path().display()),
        ],
    );

    let held = tempfile::tempdir().unwrap();
    let held_rlib = held.path().join("libprobe-before.rlib");
    std::fs::rename(fixture.path().join("libprobe-before.rlib"), &held_rlib).unwrap();
    let renamed: NormalizedPath = fixture.path().join("libprobe-after.rmeta").into();
    std::fs::rename(&original, &renamed).unwrap();
    compile(
        "probe",
        "pub struct Wrong;",
        &["-Cextra-filename=-other".into()],
    );
    compile(
        "consumer",
        "pub fn run() { let _value = umbrella::value(); }",
        &[
            "--extern".into(),
            format!(
                "umbrella={}",
                fixture.path().join("libumbrella.rmeta").display()
            ),
            "-L".into(),
            format!("dependency={}", fixture.path().display()),
        ],
    );
    let files = MetadataCache::new();
    let compiler_hash = crate::hash::hash_bytes(b"relocated crate metadata fixture");
    let probe = ProbeContext::for_dir(fixture.path());
    let first =
        library_metadata::inspect(&compiler, compiler_hash, &renamed, &files, probe).unwrap();
    assert_eq!(first.stem, "probe-before");
    let root: NormalizedPath = fixture.path().into();
    let lookup = |dependency: &Dependency| {
        let dirs = [(root.clone(), indexed_names(&root))];
        resolve(dependency, &dirs, &compiler, compiler_hash, &files, probe)
    };
    let mut identity = Dependency {
        stem: first.stem.clone(),
        hash: first.hash,
    };
    assert_eq!(lookup(&identity).unwrap(), vec![renamed.clone()]);
    identity.hash ^= 1;
    assert!(lookup(&identity).is_err());
    identity.hash ^= 1;
    std::fs::copy(&held_rlib, fixture.path().join("libprobe.rlib")).unwrap();
    assert_eq!(
        lookup(&identity),
        Err("ambiguous relocated Rust dependency search")
    );
}

/// zccache#2270: a sibling unit finishing into the shared `deps/` directory
/// must not invalidate a resolution that its new file cannot affect.
#[test]
#[cfg(target_os = "linux")]
fn unrelated_sibling_publication_keeps_resolution_cacheable() {
    let fixture = tempfile::tempdir().unwrap();
    let root: NormalizedPath = fixture.path().into();
    std::fs::write(root.join("libchoice-exact.rmeta"), b"dep").unwrap();
    let search = [(root.clone(), indexed_names(&root))];
    let selected = candidates("choice-exact", &search, false).unwrap();
    std::fs::write(root.join("libsibling-other.rmeta"), b"sibling").unwrap();
    assert!(verify_directory_inventories(&search).is_err());
    let lookups = [("x86_64-unknown-linux-gnu", "choice-exact", selected)];
    reverify_lookups(&search, lookups.iter(), false).unwrap();
}

#[test]
#[cfg(target_os = "linux")]
fn preferred_name_published_after_relocation_is_still_refused() {
    let fixture = tempfile::tempdir().unwrap();
    let root: NormalizedPath = fixture.path().into();
    std::fs::write(root.join("libchoice-relocated.rmeta"), b"dep").unwrap();
    let search = [(root.clone(), indexed_names(&root))];
    let relocated = vec![root.join("libchoice-relocated.rmeta")];
    std::fs::write(root.join("libchoice-exact.rmeta"), b"preferred").unwrap();
    let lookups = [("x86_64-unknown-linux-gnu", "choice-exact", relocated)];
    assert_eq!(
        reverify_lookups(&search, lookups.iter(), false),
        Err("Rust search directory changed after inventory")
    );
}

#[test]
fn sysroot_extern_names_and_library_selection() {
    let args: Vec<String> = ["--extern", "proc_macro", "--extern=serde=/x/libserde.rlib"]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    assert_eq!(sysroot_extern_names(&args), vec!["proc_macro".to_owned()]);
    let fixture = tempfile::tempdir().unwrap();
    let root: NormalizedPath = fixture.path().into();
    std::fs::write(root.join("libproc_macro-abc.rlib"), b"!<arch>\n").unwrap();
    std::fs::write(root.join("libproc_macro2-def.rlib"), b"!<arch>\n").unwrap();
    assert_eq!(
        sysroot_library("proc_macro", &root).unwrap(),
        root.join("libproc_macro-abc.rlib")
    );
    assert!(sysroot_library("std", &root).is_err());
}

#[test]
#[cfg(unix)]
fn rustup_proxy_metadata_and_identity_probes_forward_client_toolchain_env() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = tempfile::tempdir().unwrap();
    let sysroot_dir = fixture.path().join("sysroot-lib");
    std::fs::create_dir_all(&sysroot_dir).unwrap();
    let lib_file = fixture.path().join("libdemo-0123456789abcdef.rmeta");
    std::fs::write(&lib_file, b"demo-rmeta").unwrap();

    // Fake rustup proxy: rejects probes unless RUSTUP_TOOLCHAIN=1.98.1-test is forwarded.
    let proxy = fixture.path().join("rustc");
    let script = format!(
        "#!/bin/sh\n\
         if [ \"$RUSTUP_TOOLCHAIN\" != \"1.98.1-test\" ]; then\n\
           echo 'rustc version mismatch. expected rustc 1.95.0, found rustc 1.98.1'\n\
           exit 0\n\
         fi\n\
         case \"$1\" in\n\
           -vV) echo 'rustc 1.98.1 (test)' ;;\n\
           -Zls=root)\n\
             echo 'Crate info:'\n\
             echo 'name demo-0123456789abcdef'\n\
             echo 'hash 0123456789abcdef0123456789abcdef'\n\
             echo 'triple x86_64-unknown-linux-gnu'\n\
             echo '=External Dependencies='\n\
             echo ''\n\
             ;;\n\
           --print=target-libdir) echo '{}' ;;\n\
           *) exit 1 ;;\n\
         esac\n",
        sysroot_dir.display()
    );
    std::fs::write(&proxy, script).unwrap();
    let mut perms = std::fs::metadata(&proxy).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&proxy, perms).unwrap();

    let compiler: NormalizedPath = proxy.as_path().into();
    let library: NormalizedPath = lib_file.as_path().into();
    let files = MetadataCache::new();
    let hash_cache = crate::daemon::server::compiler_hash::CompilerHashCache::new();

    let env_198 = vec![("RUSTUP_TOOLCHAIN".to_string(), "1.98.1-test".to_string())];
    let env_other = vec![("RUSTUP_TOOLCHAIN".to_string(), "1.95.0-other".to_string())];
    let hash_198 = hash_cache
        .get_or_hash_rustc_identity_with_env(&proxy, &env_198)
        .expect("1.98 hash");
    let hash_other = hash_cache
        .get_or_hash_rustc_identity_with_env(&proxy, &env_other)
        .expect("other hash");
    assert_ne!(hash_198, hash_other);

    let probe_ok = ProbeContext {
        probe_dir: fixture.path(),
        cwd: fixture.path(),
        env: &env_198,
    };
    let meta = library_metadata::inspect(&compiler, hash_198, &library, &files, probe_ok).unwrap();
    assert_eq!(meta.stem, "demo-0123456789abcdef");
    let resolved_dir = library_metadata::target_directory(
        &compiler,
        hash_198,
        Some("x86_64-unknown-linux-gnu"),
        probe_ok,
    )
    .unwrap();
    assert_eq!(resolved_dir, NormalizedPath::new(&sysroot_dir));

    let probe_missing = ProbeContext::for_dir(fixture.path());
    assert_eq!(
        library_metadata::inspect(&compiler, hash_other, &library, &files, probe_missing)
            .unwrap_err(),
        "unrecognized rustc library metadata"
    );
}

fn compile_fixture_rlib(
    compiler: &NormalizedPath,
    out_dir: &Path,
    name: &str,
    source: &str,
    extra: &[String],
) {
    let path = out_dir.join(format!("{name}.rs"));
    std::fs::write(&path, source).unwrap();
    let mut command = std::process::Command::new(compiler.as_path());
    command
        .args([
            "--edition=2021",
            "--crate-type=rlib",
            "--emit=metadata,link",
            "--crate-name",
            name,
        ])
        .arg(path)
        .arg("--out-dir")
        .arg(out_dir)
        .args(extra);
    let output = zccache_test_support::test_child::TestChild::spawn(command)
        .unwrap()
        .finish(std::time::Duration::from_secs(30))
        .unwrap();
    assert_eq!(output.code, Some(0), "{}", output.stderr_text());
}

#[test]
fn named_inputs_resolves_relocated_transitive_dep_with_fewer_than_eight_dependencies() {
    let compiler = crate::test_support::find_rustc().expect("real rustc required");
    let fixture = tempfile::tempdir().unwrap();
    let original: NormalizedPath = fixture.path().join("libprobe-before.rmeta").into();
    compile_fixture_rlib(
        &compiler,
        fixture.path(),
        "probe",
        "#![no_std]\npub struct Value;",
        &["-Cextra-filename=-before".into()],
    );
    compile_fixture_rlib(
        &compiler,
        fixture.path(),
        "umbrella",
        "#![no_std]\npub fn value() -> probe::Value { probe::Value }",
        &[
            "--extern".into(),
            format!("probe={}", original.as_path().display()),
        ],
    );

    let held = tempfile::tempdir().unwrap();
    std::fs::rename(
        fixture.path().join("libprobe-before.rlib"),
        held.path().join("libprobe-before.rlib"),
    )
    .unwrap();
    let renamed: NormalizedPath = fixture.path().join("libprobe-after.rmeta").into();
    std::fs::rename(&original, &renamed).unwrap();
    compile_fixture_rlib(
        &compiler,
        fixture.path(),
        "probe",
        "#![no_std]\npub struct Wrong;",
        &["-Cextra-filename=-other".into()],
    );

    let umbrella_rmeta: NormalizedPath = fixture.path().join("libumbrella.rmeta").into();
    let files = MetadataCache::new();
    let compiler_hash = crate::hash::hash_bytes(b"5024 small deps relocated named_inputs");
    let probe = ProbeContext::for_dir(fixture.path());
    let umbrella_meta =
        library_metadata::inspect(&compiler, compiler_hash, &umbrella_rmeta, &files, probe)
            .unwrap();
    assert!(
        umbrella_meta.dependencies.len() < INVENTORY_MIN_EXTERNS,
        "expected fewer than {INVENTORY_MIN_EXTERNS} dependencies, got {}",
        umbrella_meta.dependencies.len()
    );

    let root: NormalizedPath = fixture.path().into();
    let externs = [ExternCrate {
        name: "umbrella".to_owned(),
        path: umbrella_rmeta,
    }];
    let resolved = named_inputs(
        &externs,
        std::slice::from_ref(&root),
        &compiler,
        compiler_hash,
        &files,
        probe,
        false,
    )
    .expect("relocated transitive dependency with < 8 deps must resolve");
    assert!(
        resolved.iter().any(|input| input.path == renamed),
        "expected relocated rmeta {} in resolved inputs: {:?}",
        renamed.display(),
        resolved
    );
}

#[test]
fn resolves_relocated_metadata_when_directory_inventory_is_disabled() {
    let compiler = crate::test_support::find_rustc().expect("real rustc required");
    let fixture = tempfile::tempdir().unwrap();
    let original: NormalizedPath = fixture.path().join("libprobe-before.rmeta").into();
    compile_fixture_rlib(
        &compiler,
        fixture.path(),
        "probe",
        "#![no_std]\npub struct Value;",
        &["-Cextra-filename=-before".into()],
    );

    let held = tempfile::tempdir().unwrap();
    let held_rlib = held.path().join("libprobe-before.rlib");
    std::fs::rename(fixture.path().join("libprobe-before.rlib"), &held_rlib).unwrap();
    let renamed: NormalizedPath = fixture.path().join("libprobe-after.rmeta").into();
    std::fs::rename(&original, &renamed).unwrap();
    compile_fixture_rlib(
        &compiler,
        fixture.path(),
        "probe",
        "#![no_std]\npub struct Wrong;",
        &["-Cextra-filename=-other".into()],
    );

    let files = MetadataCache::new();
    let compiler_hash = crate::hash::hash_bytes(b"5024 disabled inventory relocated fixture");
    let probe = ProbeContext::for_dir(fixture.path());
    let first =
        library_metadata::inspect(&compiler, compiler_hash, &renamed, &files, probe).unwrap();
    assert_eq!(first.stem, "probe-before");
    let sysroot =
        library_metadata::target_directory(&compiler, compiler_hash, Some(&first.triple), probe)
            .unwrap();
    let root: NormalizedPath = fixture.path().into();
    let disabled = search_directories(std::slice::from_ref(&root), sysroot, false);
    assert!(
        disabled.iter().all(|(_, inventory)| inventory.is_none()),
        "use_inventory=false must leave every search directory without an inventory"
    );

    let mut identity = Dependency {
        stem: first.stem.clone(),
        hash: first.hash,
    };
    assert_eq!(
        resolve(
            &identity,
            &disabled,
            &compiler,
            compiler_hash,
            &files,
            probe
        )
        .unwrap(),
        vec![renamed.clone()]
    );
    identity.hash ^= 1;
    assert!(resolve(
        &identity,
        &disabled,
        &compiler,
        compiler_hash,
        &files,
        probe
    )
    .is_err());
    identity.hash ^= 1;
    std::fs::copy(&held_rlib, fixture.path().join("libprobe.rlib")).unwrap();
    assert_eq!(
        resolve(
            &identity,
            &disabled,
            &compiler,
            compiler_hash,
            &files,
            probe
        ),
        Err("ambiguous relocated Rust dependency search")
    );
}

#[test]
fn reverify_lookups_checks_relocated_selections_without_inventory() {
    let fixture = tempfile::tempdir().unwrap();
    let root: NormalizedPath = fixture.path().into();
    let relocated_rmeta = root.join("libchoice-relocated.rmeta");
    std::fs::write(&relocated_rmeta, b"dep").unwrap();
    let search = [(root.clone(), None)];
    let lookups = [(
        "x86_64-unknown-linux-gnu",
        "choice-exact",
        vec![relocated_rmeta.clone()],
    )];

    std::fs::write(root.join("libsibling-other.rmeta"), b"sibling").unwrap();
    reverify_lookups(&search, lookups.iter(), false).unwrap();

    let colocated_rlib = root.join("libchoice-relocated.rlib");
    std::fs::write(&colocated_rlib, b"rlib").unwrap();
    assert_eq!(
        reverify_lookups(&search, lookups.iter(), false),
        Err("Rust search directory changed after inventory")
    );
    reverify_lookups(&search, lookups.iter(), true).unwrap();
    std::fs::remove_file(&colocated_rlib).unwrap();
    reverify_lookups(&search, lookups.iter(), false).unwrap();

    let preferred = root.join("libchoice-exact.rmeta");
    std::fs::write(&preferred, b"preferred").unwrap();
    assert_eq!(
        reverify_lookups(&search, lookups.iter(), false),
        Err("Rust search directory changed after inventory")
    );
    std::fs::remove_file(&preferred).unwrap();
    std::fs::remove_file(&relocated_rmeta).unwrap();
    assert_eq!(
        reverify_lookups(&search, lookups.iter(), false),
        Err("Rust search directory changed after inventory")
    );
}

#[test]
fn search_index_400_build_dirs_probes_only_matching_library() {
    let fixture = tempfile::tempdir().unwrap();
    let mut raw_dirs = Vec::with_capacity(400);
    for idx in 0..400usize {
        let dir: NormalizedPath = fixture
            .path()
            .join(format!("build/crate_{idx}/hash_{idx:04}/out"))
            .into();
        std::fs::create_dir_all(&dir).unwrap();
        let lib = dir.join(format!("libcrate_{idx}-abcd1234.rmeta"));
        std::fs::write(&lib, b"meta").unwrap();
        let old = kernal_api::platform::fs::FileTime::from_unix_time(1_600_000_000, 0);
        kernal_api::platform::fs::set_file_mtime(&lib, old).unwrap();
        kernal_api::platform::fs::set_file_mtime(&dir, old).unwrap();
        raw_dirs.push(dir);
    }
    let sysroot: NormalizedPath = fixture.path().join("sysroot").into();
    std::fs::create_dir_all(&sysroot).unwrap();
    let search = SearchIndex::from_dirs(search_directories(&raw_dirs, sysroot, true));

    if !kernal_api::platform::host::target_is_linux() {
        return;
    }

    CANDIDATE_PROBES.with(|p| p.set(0));
    for idx in 0..400usize {
        let found = candidates_indexed(&format!("crate_{idx}-abcd1234"), &search, false).unwrap();
        assert_eq!(found.len(), 1);
    }
    let probes = CANDIDATE_PROBES.with(std::cell::Cell::get);
    assert_eq!(
        probes, 400,
        "expected exactly 1 stat per dependency across 400 -L dirs, got {probes}"
    );
}

fn ice_files_in(dir: &Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("rustc-ice-") && name.ends_with(".txt"))
        })
        .collect()
}

/// soldr#4969: internal `-Zls=root` probes must set `RUSTC_ICE=0` and run
/// direct `rustc` binaries in the private snapshot directory so a crashing
/// probe can never leave `rustc-ice-*.txt` files in the user checkout.
#[test]
#[cfg(unix)]
fn direct_rustc_metadata_probe_sets_rustc_ice_zero_and_uses_snapshot_cwd() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = tempfile::tempdir().unwrap();
    let checkout_dir = fixture.path().join("checkout");
    let probe_dir = fixture.path().join("probe-tmp");
    let toolchain_bin = fixture.path().join("rustup/toolchains/nightly-test/bin");
    std::fs::create_dir_all(&checkout_dir).unwrap();
    std::fs::create_dir_all(&probe_dir).unwrap();
    std::fs::create_dir_all(&toolchain_bin).unwrap();

    let lib_file = checkout_dir.join("libcrash-0123456789abcdef.rmeta");
    std::fs::write(&lib_file, b"synthetic-crash-rmeta").unwrap();
    let observed_log = fixture.path().join("observed.txt");

    let fake_rustc = toolchain_bin.join("rustc");
    let script = format!(
        "#!/bin/sh\n\
         printf 'RUSTC_ICE=%s\\nPWD=%s\\n' \"$RUSTC_ICE\" \"$(pwd -P)\" > '{}'\n\
         if [ \"$RUSTC_ICE\" != \"0\" ]; then\n\
           echo 'simulated MemDecoder exhausted ICE' > rustc-ice-probe-test.txt\n\
         fi\n\
         echo 'thread rustc panicked: MemDecoder exhausted' >&2\n\
         exit 101\n",
        observed_log.display()
    );
    std::fs::write(&fake_rustc, script).unwrap();
    let mut perms = std::fs::metadata(&fake_rustc).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fake_rustc, perms).unwrap();

    let compiler: NormalizedPath = fake_rustc.as_path().into();
    let library: NormalizedPath = lib_file.as_path().into();
    let files = MetadataCache::new();
    let compiler_hash = crate::hash::hash_bytes(b"4969 direct rustc crash probe");
    let probe = ProbeContext {
        probe_dir: &probe_dir,
        cwd: &checkout_dir,
        env: &[],
    };

    assert!(
        library_metadata::inspect(&compiler, compiler_hash, &library, &files, probe).is_err(),
        "crashing -Zls=root probe must fail closed"
    );
    assert!(
        ice_files_in(&checkout_dir).is_empty(),
        "user checkout must never receive rustc-ice-*.txt reports: {:?}",
        ice_files_in(&checkout_dir)
    );
    let observed = std::fs::read_to_string(&observed_log).unwrap();
    assert!(
        observed.contains("RUSTC_ICE=0\n"),
        "probe must set RUSTC_ICE=0; got:\n{observed}"
    );
    let canonical_probe_dir = std::fs::canonicalize(&probe_dir).unwrap();
    let observed_pwd = observed
        .lines()
        .find_map(|line| line.strip_prefix("PWD="))
        .expect("PWD line");
    assert!(
        Path::new(observed_pwd).starts_with(&canonical_probe_dir),
        "direct rustc probe must run inside snapshot dir under {}, got {observed_pwd}",
        canonical_probe_dir.display()
    );
}

/// soldr#4969: a rustup proxy without `RUSTUP_TOOLCHAIN` still runs in the
/// checkout directory so `rust-toolchain.toml` resolves, while `RUSTC_ICE=0`
/// prevents ICE files from polluting the checkout if `-Zls=root` crashes.
#[test]
#[cfg(unix)]
fn rustup_proxy_metadata_probe_keeps_checkout_cwd_without_ice_pollution() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = tempfile::tempdir().unwrap();
    let checkout_dir = fixture.path().join("checkout");
    let probe_dir = fixture.path().join("probe-tmp");
    let cargo_bin = fixture.path().join("cargo-bin");
    std::fs::create_dir_all(&checkout_dir).unwrap();
    std::fs::create_dir_all(&probe_dir).unwrap();
    std::fs::create_dir_all(&cargo_bin).unwrap();
    // Sibling `rustup` identifies `cargo-bin/rustc` as a rustup proxy.
    std::fs::write(cargo_bin.join("rustup"), b"#!/bin/sh\nexit 0\n").unwrap();

    let lib_file = checkout_dir.join("libproxy-crash.rmeta");
    std::fs::write(&lib_file, b"synthetic-proxy-crash-rmeta").unwrap();
    let observed_log = fixture.path().join("proxy-observed.txt");

    let proxy_rustc = cargo_bin.join("rustc");
    let script = format!(
        "#!/bin/sh\n\
         printf 'RUSTC_ICE=%s\\nPWD=%s\\n' \"$RUSTC_ICE\" \"$(pwd -P)\" > '{}'\n\
         if [ \"$RUSTC_ICE\" != \"0\" ]; then\n\
           echo 'simulated ICE' > rustc-ice-proxy-test.txt\n\
         fi\n\
         exit 101\n",
        observed_log.display()
    );
    std::fs::write(&proxy_rustc, script).unwrap();
    let mut perms = std::fs::metadata(&proxy_rustc).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&proxy_rustc, perms).unwrap();

    let compiler: NormalizedPath = proxy_rustc.as_path().into();
    let library: NormalizedPath = lib_file.as_path().into();
    let files = MetadataCache::new();
    let compiler_hash = crate::hash::hash_bytes(b"4969 rustup proxy crash probe");
    let probe = ProbeContext {
        probe_dir: &probe_dir,
        cwd: &checkout_dir,
        env: &[],
    };

    assert!(library_metadata::inspect(&compiler, compiler_hash, &library, &files, probe).is_err());
    assert!(
        ice_files_in(&checkout_dir).is_empty(),
        "rustup proxy crash must not pollute checkout with rustc-ice-*.txt"
    );
    let observed = std::fs::read_to_string(&observed_log).unwrap();
    assert!(
        observed.contains("RUSTC_ICE=0\n"),
        "proxy probe must set RUSTC_ICE=0; got:\n{observed}"
    );
    let canonical_checkout = std::fs::canonicalize(&checkout_dir).unwrap();
    let observed_pwd = observed
        .lines()
        .find_map(|line| line.strip_prefix("PWD="))
        .expect("PWD line");
    assert_eq!(
        Path::new(observed_pwd),
        canonical_checkout.as_path(),
        "rustup proxy without RUSTUP_TOOLCHAIN must keep checkout cwd for rust-toolchain.toml"
    );
}

/// soldr#4969: real sysroot stub `.rlib` files (which cause `rustc -Zls=root`
/// to panic with `MemDecoder exhausted`) must fail closed without spawning
/// `-Zls=root` or leaving `rustc-ice-*.txt` in the checkout directory.
#[test]
fn real_sysroot_stub_rlib_fails_closed_without_spawning_zls_or_ice_files() {
    let compiler = crate::test_support::find_rustc().expect("real rustc required");
    let fixture = tempfile::tempdir().unwrap();
    let checkout_dir = fixture.path().join("checkout");
    let probe_dir = fixture.path().join("probe-tmp");
    std::fs::create_dir_all(&checkout_dir).unwrap();
    std::fs::create_dir_all(&probe_dir).unwrap();

    let probe = ProbeContext {
        probe_dir: &probe_dir,
        cwd: &checkout_dir,
        env: &[],
    };
    let compiler_hash = crate::hash::hash_bytes(b"4969 real sysroot stub rlib");
    let sysroot_dir =
        library_metadata::target_directory(&compiler, compiler_hash, None, probe).unwrap();
    let std_rlib = sysroot_library("std", &sysroot_dir).unwrap();

    let files = MetadataCache::new();
    let before = library_metadata::probe_count();
    let result = library_metadata::inspect(&compiler, compiler_hash, &std_rlib, &files, probe);
    assert!(
        result.is_err(),
        "sysroot stub libstd.rlib must fail closed on metadata inspection"
    );
    assert!(
        ice_files_in(&checkout_dir).is_empty(),
        "checkout must remain clean of rustc-ice-*.txt reports: {:?}",
        ice_files_in(&checkout_dir)
    );
    assert_eq!(
        library_metadata::probe_count(),
        before,
        "stub metadata pre-check must reject libstd.rlib before spawning -Zls=root"
    );
}

/// soldr#4969: a `.rmeta` produced by a different rustc version must be
/// rejected by the header pre-check before spawning `-Zls=root` when the
/// probing compiler's `-vV` version line is known.
#[test]
fn mismatched_compiler_version_rmeta_fails_closed_without_spawning_zls() {
    let compiler = crate::test_support::find_rustc().expect("real rustc required");
    let fixture = tempfile::tempdir().unwrap();
    let checkout_dir = fixture.path().join("checkout");
    let probe_dir = fixture.path().join("probe-tmp");
    std::fs::create_dir_all(&checkout_dir).unwrap();
    std::fs::create_dir_all(&probe_dir).unwrap();

    let hash_cache = crate::daemon::server::compiler_hash::CompilerHashCache::new();
    let compiler_hash = hash_cache
        .get_or_hash_rustc_identity(compiler.as_path())
        .expect("real rustc identity");

    // Synthesize a v12 non-stub `.rmeta` header stamped with an incompatible rustc version.
    let foreign_version = b"rustc 1.0.0-mismatch (000000000 1970-01-01)";
    let mut rmeta = Vec::new();
    rmeta.extend_from_slice(b"rust");
    rmeta.extend_from_slice(&12u32.to_be_bytes());
    rmeta.extend_from_slice(&0x200u64.to_le_bytes()); // header_pos
    rmeta.extend_from_slice(&0x300u64.to_le_bytes()); // root_pos (non-zero => non-stub)
    rmeta.extend_from_slice(&[0x11u8; 16]); // crate hash
    rmeta.push(foreign_version.len() as u8);
    rmeta.extend_from_slice(foreign_version);
    rmeta.resize(1024, 0);

    let rmeta_path: NormalizedPath = checkout_dir
        .join("libforeign-0123456789abcdef.rmeta")
        .into();
    std::fs::write(&rmeta_path, &rmeta).unwrap();

    let files = MetadataCache::new();
    let probe = ProbeContext {
        probe_dir: &probe_dir,
        cwd: &checkout_dir,
        env: &[],
    };
    let before = library_metadata::probe_count();
    let result = library_metadata::inspect(&compiler, compiler_hash, &rmeta_path, &files, probe);
    assert!(
        result.is_err(),
        "mismatched-version .rmeta must fail closed"
    );
    assert!(
        ice_files_in(&checkout_dir).is_empty(),
        "checkout must remain clean of rustc-ice-*.txt reports"
    );
    assert_eq!(
        library_metadata::probe_count(),
        before,
        "version mismatch pre-check must reject foreign .rmeta before spawning -Zls=root"
    );
}

/// soldr#5670 (F2-04 / F2-08): when Cargo pipelines a downstream library crate
/// in a cold build, an upstream dependency has only written `.rmeta` so far.
/// On a warm build, an upstream cache hit materializes both `.rmeta` and
/// `.rlib` before the downstream crate starts. A non-linking (`lib`/`rlib`)
/// compile must compute identical transitive extern inputs in both states so
/// warm builds never miss solely because `.rlib` is now present alongside
/// `.rmeta`.
#[test]
fn pipelined_rmeta_only_and_warm_rlib_present_produce_identical_inputs_for_rlib() {
    let compiler = crate::test_support::find_rustc().expect("real rustc required");
    let build_dir = tempfile::tempdir().unwrap();
    compile_fixture_rlib(
        &compiler,
        build_dir.path(),
        "base",
        "#![no_std]\npub fn answer() -> u32 { 42 }",
        &["-Cextra-filename=-pipelined".into()],
    );
    let base_rmeta = build_dir.path().join("libbase-pipelined.rmeta");
    let base_rlib = build_dir.path().join("libbase-pipelined.rlib");
    compile_fixture_rlib(
        &compiler,
        build_dir.path(),
        "mid",
        "#![no_std]\npub fn doubled() -> u32 { base::answer() * 2 }",
        &[
            "-Cextra-filename=-pipelined".into(),
            "--extern".into(),
            format!("base={}", base_rmeta.display()),
            "-L".into(),
            format!("dependency={}", build_dir.path().display()),
        ],
    );
    let mid_rmeta = build_dir.path().join("libmid-pipelined.rmeta");

    // Cold pipelined deps/: upstream `base` has only emitted `.rmeta` so far.
    let deps_dir = tempfile::tempdir().unwrap();
    let deps_root: NormalizedPath = deps_dir.path().into();
    let cold_base_rmeta = deps_dir.path().join("libbase-pipelined.rmeta");
    let cold_mid_rmeta: NormalizedPath = deps_dir.path().join("libmid-pipelined.rmeta").into();
    std::fs::copy(&base_rmeta, &cold_base_rmeta).unwrap();
    std::fs::copy(&mid_rmeta, &cold_mid_rmeta).unwrap();

    let externs = [ExternCrate {
        name: "mid".to_owned(),
        path: cold_mid_rmeta,
    }];
    let files = MetadataCache::new();
    let compiler_hash = crate::hash::hash_bytes(b"5670 pipelined rmeta vs rlib");
    let probe = ProbeContext::for_dir(deps_dir.path());

    let cold_inputs = named_inputs(
        &externs,
        std::slice::from_ref(&deps_root),
        &compiler,
        compiler_hash,
        &files,
        probe,
        true,
    )
    .expect("cold pipelined inputs resolve");

    // Warm build: upstream cache hit materialized `.rlib` alongside `.rmeta`.
    let warm_base_rlib: NormalizedPath = deps_dir.path().join("libbase-pipelined.rlib").into();
    std::fs::copy(&base_rlib, &warm_base_rlib).unwrap();
    let warm_inputs = named_inputs(
        &externs,
        std::slice::from_ref(&deps_root),
        &compiler,
        compiler_hash,
        &files,
        probe,
        true,
    )
    .expect("warm rlib-present inputs resolve");

    assert_eq!(
        cold_inputs, warm_inputs,
        "non-linking library compile must resolve identical transitive externs whether upstream .rlib has been materialized or not"
    );
    assert!(
        !warm_inputs.iter().any(|input| input.path == warm_base_rlib),
        "non-linking library compile must not include co-located upstream .rlib when .rmeta is present"
    );

    // Context keys computed from cold vs warm externs must be identical.
    let key_for = |resolved: &[ExternCrate]| {
        let parsed = crate::depgraph::parse_rustc_args(
            &[
                "--crate-type=lib".into(),
                "--crate-name=leaf".into(),
                "--emit=dep-info,metadata,link".into(),
                "src/lib.rs".into(),
            ],
            deps_dir.path(),
        );
        let mut ctx =
            crate::depgraph::RustcCompileContext::from_parsed_args(&parsed, &[], compiler_hash);
        for input in resolved {
            ctx.extern_crates.push((
                input.name.clone(),
                input.path.to_string_lossy().into_owned(),
            ));
        }
        ctx.extern_crates.sort();
        ctx.context_key()
    };
    assert_eq!(
        key_for(&cold_inputs),
        key_for(&warm_inputs),
        "cold pipelined and warm rlib-present library compiles must share one context key"
    );

    // Linking compiles (`metadata_only = false`, e.g. `--crate-type=bin`)
    // must still include co-located `.rlib` codegen bytes.
    let link_inputs = named_inputs(
        &externs,
        std::slice::from_ref(&deps_root),
        &compiler,
        compiler_hash,
        &files,
        probe,
        false,
    )
    .expect("linking inputs resolve");
    assert!(
        link_inputs.iter().any(|input| input.path == warm_base_rlib),
        "linking compile must still include upstream .rlib alongside .rmeta"
    );

    // When a transitive dependency has ONLY `.rlib` (no `.rmeta`), even a
    // non-linking compile still resolves and hashes the `.rlib`.
    std::fs::remove_file(&cold_base_rmeta).unwrap();
    let rlib_only_inputs = named_inputs(
        &externs,
        std::slice::from_ref(&deps_root),
        &compiler,
        compiler_hash,
        &files,
        probe,
        true,
    )
    .expect("rlib-only transitive dep still resolves");
    assert!(
        rlib_only_inputs
            .iter()
            .any(|input| input.path == warm_base_rlib),
        "non-linking compile must retain .rlib when no co-located .rmeta exists"
    );
}

#[test]
fn metadata_only_transitive_inputs_distinguishes_rlib_and_linked_products() {
    let parse = |args: &[&str]| {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        crate::depgraph::parse_rustc_args(&owned, Path::new("/w"))
    };
    for non_linking in [
        &[
            "--crate-type=lib",
            "--emit=dep-info,metadata,link",
            "src/lib.rs",
        ][..],
        &[
            "--crate-type=rlib",
            "--emit=dep-info,metadata,link",
            "src/lib.rs",
        ][..],
        &["--crate-type=lib,rlib", "--emit=link", "src/lib.rs"][..],
        &[
            "--crate-type=bin",
            "--emit=dep-info,metadata",
            "src/main.rs",
        ][..],
        &[
            "--test",
            "--crate-type=lib",
            "--emit=dep-info,metadata",
            "src/lib.rs",
        ][..],
    ] {
        assert!(
            metadata_only_transitive_inputs(&parse(non_linking)),
            "expected metadata-only transitive inputs for {non_linking:?}"
        );
    }
    for linking in [
        &["--crate-type=bin", "--emit=dep-info,link", "src/main.rs"][..],
        &["src/main.rs"][..],
        &[
            "--crate-type=proc-macro",
            "--emit=dep-info,link",
            "src/lib.rs",
        ][..],
        &[
            "--crate-type=staticlib",
            "--emit=dep-info,link",
            "src/lib.rs",
        ][..],
        &["--crate-type=cdylib", "--emit=dep-info,link", "src/lib.rs"][..],
        &["--crate-type=dylib", "--emit=dep-info,link", "src/lib.rs"][..],
        &[
            "--crate-type=lib,cdylib",
            "--emit=dep-info,link",
            "src/lib.rs",
        ][..],
        &[
            "--test",
            "--crate-type=lib",
            "--emit=dep-info,link",
            "src/lib.rs",
        ][..],
    ] {
        assert!(
            !metadata_only_transitive_inputs(&parse(linking)),
            "expected full codegen transitive inputs for {linking:?}"
        );
    }
}

fn build_rlib_with_rmeta_member(rmeta_bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::from(&b"!<arch>\n"[..]);
    let header = format!(
        "{:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
        "lib.rmeta/",
        0,
        0,
        0,
        100644,
        rmeta_bytes.len()
    );
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(rmeta_bytes);
    if rmeta_bytes.len() % 2 == 1 {
        out.push(b'\n');
    }
    out
}

fn build_v12_stub_metadata(crate_hash: u128, rustc_version: &str) -> Vec<u8> {
    let ver = rustc_version.as_bytes();
    let mut buf = Vec::with_capacity(128);
    buf.extend_from_slice(b"rust");
    buf.extend_from_slice(&12u32.to_be_bytes());
    buf.extend_from_slice(&86u64.to_le_bytes());
    buf.extend_from_slice(&0u64.to_le_bytes());
    buf.extend_from_slice(&crate_hash.to_le_bytes());
    buf.push(ver.len() as u8);
    buf.extend_from_slice(ver);
    buf.resize(128, 0);
    buf
}

/// soldr#5763 (T2-1 / BS-08): paired v12 stub `.rlib` + full `.rmeta` skips
/// `-Zls=root` on `.rlib` after header verification; mismatches/unpaired fail closed.
#[test]
fn paired_v12_stub_rlib_and_full_rmeta_skip_zls_on_rlib_and_verify_header() {
    let compiler = crate::test_support::find_rustc().expect("real rustc required");
    let fixture = tempfile::tempdir().unwrap();
    compile_fixture_rlib(
        &compiler,
        fixture.path(),
        "leaf",
        "#![no_std]\npub fn leaf_val() -> u32 { 7 }",
        &["-Cextra-filename=-stubtest".into()],
    );
    let leaf_rmeta = fixture.path().join("libleaf-stubtest.rmeta");
    compile_fixture_rlib(
        &compiler,
        fixture.path(),
        "mid",
        "#![no_std]\npub fn mid_val() -> u32 { leaf::leaf_val() + 1 }",
        &[
            "-Cextra-filename=-stubtest".into(),
            "--extern".into(),
            format!("leaf={}", leaf_rmeta.display()),
            "-L".into(),
            format!("dependency={}", fixture.path().display()),
        ],
    );
    let mid_rmeta: NormalizedPath = fixture.path().join("libmid-stubtest.rmeta").into();
    let mid_rlib: NormalizedPath = fixture.path().join("libmid-stubtest.rlib").into();
    let files = MetadataCache::new();
    let probe = ProbeContext::for_dir(fixture.path());
    let hash_cache = crate::daemon::server::compiler_hash::CompilerHashCache::new();
    let compiler_hash = hash_cache
        .get_or_hash_rustc_identity(compiler.as_path())
        .expect("compiler hash");
    let vv = std::process::Command::new(compiler.as_path())
        .arg("-vV")
        .output()
        .expect("rustc -vV");
    let rustc_version = String::from_utf8_lossy(&vv.stdout)
        .lines()
        .next()
        .unwrap()
        .to_owned();
    let mid_meta =
        library_metadata::inspect(&compiler, compiler_hash, &mid_rmeta, &files, probe).unwrap();
    let stub_rlib_bytes =
        build_rlib_with_rmeta_member(&build_v12_stub_metadata(mid_meta.hash, &rustc_version));
    std::fs::write(&mid_rlib, &stub_rlib_bytes).unwrap();

    let dir: NormalizedPath = fixture.path().into();
    let paired = [
        ExternCrate {
            name: "mid".into(),
            path: mid_rlib.clone(),
        },
        ExternCrate {
            name: "mid".into(),
            path: mid_rmeta,
        },
    ];
    let run = |exts: &[ExternCrate], cache: &MetadataCache| {
        named_inputs(
            exts,
            std::slice::from_ref(&dir),
            &compiler,
            compiler_hash,
            cache,
            probe,
            true,
        )
    };
    let resolved = run(&paired, &files).expect("paired v12 stub .rlib + full .rmeta must succeed");
    assert!(resolved
        .iter()
        .any(|i| i.path == NormalizedPath::new(&leaf_rmeta)));
    let after_first = library_metadata::probe_count();
    run(&paired, &files).unwrap();
    assert_eq!(library_metadata::probe_count(), after_first);

    for bad_bytes in [
        build_rlib_with_rmeta_member(&build_v12_stub_metadata(mid_meta.hash ^ 1, &rustc_version)),
        build_rlib_with_rmeta_member(&build_v12_stub_metadata(
            mid_meta.hash,
            "rustc 1.0.0-wrong (000000000 1970-01-01)",
        )),
        build_rlib_with_rmeta_member(b"not-valid-rustc-metadata"),
    ] {
        std::fs::write(&mid_rlib, &bad_bytes).unwrap();
        assert!(run(&paired, &MetadataCache::new()).is_err());
    }
    std::fs::write(&mid_rlib, &stub_rlib_bytes).unwrap();
    let unpaired = [ExternCrate {
        name: "mid".into(),
        path: mid_rlib,
    }];
    assert_eq!(
        run(&unpaired, &MetadataCache::new()),
        Err("rustc library contains stub metadata without CrateRoot")
    );
}

/// soldr#5763 (T1-2): transitive `ExternCrate.name` omits `:{hash}` (disambiguating
/// duplicate basenames with `#{n}`), keeping `logical_context_key` stable.
#[test]
fn mutating_transitive_rmeta_preserves_extern_name_and_logical_context_key() {
    let compiler = crate::test_support::find_rustc().expect("real rustc required");
    let fixture = tempfile::tempdir().unwrap();
    compile_fixture_rlib(
        &compiler,
        fixture.path(),
        "crate_a",
        "#![no_std]\npub fn a() -> u32 { 1 }",
        &["-Cextra-filename=-t12".into()],
    );
    let a_rmeta: NormalizedPath = fixture.path().join("libcrate_a-t12.rmeta").into();
    compile_fixture_rlib(
        &compiler,
        fixture.path(),
        "crate_b",
        "#![no_std]\npub fn b() -> u32 { crate_a::a() }",
        &[
            "-Cextra-filename=-t12".into(),
            "--extern".into(),
            format!("crate_a={}", a_rmeta.display()),
            "-L".into(),
            format!("dependency={}", fixture.path().display()),
        ],
    );
    let dir: NormalizedPath = fixture.path().into();
    let externs = [ExternCrate {
        name: "crate_b".into(),
        path: fixture.path().join("libcrate_b-t12.rmeta").into(),
    }];
    let compiler_hash = crate::hash::hash_bytes(b"5763 t1-2 transitive name stability");
    let probe = ProbeContext::for_dir(fixture.path());
    let run = |cache: &MetadataCache| {
        named_inputs(
            &externs,
            std::slice::from_ref(&dir),
            &compiler,
            compiler_hash,
            cache,
            probe,
            true,
        )
        .unwrap()
    };

    let files1 = MetadataCache::new();
    let r1 = run(&files1);
    let a1 = r1.iter().find(|e| e.path == a_rmeta).unwrap();
    assert_eq!(a1.name, format!("{INPUT_PREFIX}libcrate_a-t12.rmeta"));
    let h1 = files1.lookup_normalized(&a_rmeta).unwrap();

    // Recompile crate_a with different source (changing its .rmeta bytes and
    // crate hash) and rebuild crate_b against it; crate_c's transitive
    // ExternCrate.name and logical_context_key must stay identical while the
    // content hash (and thus ArtifactKey) changes.
    compile_fixture_rlib(
        &compiler,
        fixture.path(),
        "crate_a",
        "#![no_std]\npub fn a() -> u32 { 2 }",
        &["-Cextra-filename=-t12".into()],
    );
    compile_fixture_rlib(
        &compiler,
        fixture.path(),
        "crate_b",
        "#![no_std]\npub fn b() -> u32 { crate_a::a() }",
        &[
            "-Cextra-filename=-t12".into(),
            "--extern".into(),
            format!("crate_a={}", a_rmeta.display()),
            "-L".into(),
            format!("dependency={}", fixture.path().display()),
        ],
    );
    let files2 = MetadataCache::new();
    let r2 = run(&files2);
    let a2 = r2.iter().find(|e| e.path == a_rmeta).unwrap();
    assert_ne!(h1, files2.lookup_normalized(&a_rmeta).unwrap());
    assert_eq!(a1.name, a2.name);

    let key_for = |resolved: &[ExternCrate]| {
        let parsed = crate::depgraph::parse_rustc_args(
            &[
                "--crate-type=lib".into(),
                "--crate-name=crate_c".into(),
                "--emit=dep-info,metadata".into(),
                "src/lib.rs".into(),
            ],
            fixture.path(),
        );
        let mut ctx =
            crate::depgraph::RustcCompileContext::from_parsed_args(&parsed, &[], compiler_hash);
        ctx.extern_crates.extend(
            resolved
                .iter()
                .map(|i| (i.name.clone(), i.path.to_string_lossy().into_owned())),
        );
        ctx.extern_crates.sort();
        ctx.context_key()
    };
    assert_eq!(key_for(&r1), key_for(&r2));

    let dup = assign_transitive_extern_names(vec![
        NormalizedPath::new("/a/libdup.rmeta"),
        NormalizedPath::new("/b/libdup.rmeta"),
    ])
    .unwrap();
    assert_eq!(dup[0].name, format!("{INPUT_PREFIX}libdup.rmeta"));
    assert_eq!(dup[1].name, format!("{INPUT_PREFIX}libdup.rmeta#1"));
}

/// soldr#5763 (T2-8): `reverify_lookups` ignores absent unindexed `-L` dirs
/// (`inventory: None`), while removing an indexed dir still fails closed.
#[test]
#[cfg(target_os = "linux")]
fn reverify_lookups_ignores_absent_unindexed_search_directory() {
    let fixture = tempfile::tempdir().unwrap();
    let valid_dir: NormalizedPath = fixture.path().join("deps").into();
    let missing_dir: NormalizedPath = fixture.path().join("build/pkg/hash/out").into();
    std::fs::create_dir_all(&valid_dir).unwrap();
    std::fs::write(valid_dir.join("libchoice-exact.rmeta"), b"dep").unwrap();
    let search = [
        (valid_dir.clone(), indexed_names(&valid_dir)),
        (missing_dir, None),
    ];
    assert!(search[0].1.is_some());
    let selected = candidates("choice-exact", &search, false).unwrap();
    std::fs::write(valid_dir.join("libsibling-other.rmeta"), b"sibling").unwrap();
    let lookups = [("x86_64-unknown-linux-gnu", "choice-exact", selected)];
    verify_search_lookups("x86_64-unknown-linux-gnu", &search, &lookups, false).unwrap();
    std::fs::remove_dir_all(&valid_dir).unwrap();
    assert_eq!(
        verify_search_lookups("x86_64-unknown-linux-gnu", &search, &lookups, false),
        Err("Rust search directory disappeared after inventory")
    );
}
