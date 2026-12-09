use super::*;

#[test]
fn delegation_is_off_unless_explicitly_enabled() {
    assert!(!delegation_enabled_from(None));
    assert!(!delegation_enabled_from(Some("")));
    assert!(!delegation_enabled_from(Some("0")));
    assert!(delegation_enabled_from(Some("1")));
}

#[test]
fn remote_errors_become_a_local_build() {
    let result = local_fallback(Err(io::Error::other("remote build 502 Bad Gateway")));
    assert_eq!(result.unwrap(), None);
    assert_eq!(local_fallback(Ok(Some(3))).unwrap(), Some(3));
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn a_failed_probe_is_cached_so_the_next_build_skips_discovery() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let cache = unavailable::path_in(dir.path());
    let calls = std::cell::Cell::new(0);
    let t0 = std::time::UNIX_EPOCH + Duration::from_secs(1_000_000);
    let ttl = unavailable::TTL;
    let failing = || {
        calls.set(calls.get() + 1);
        async { Err::<Option<()>, _>(io::Error::new(io::ErrorKind::TimedOut, "probe")) }
    };
    assert_eq!(cached_worker(Some(&cache), t0, ttl, failing).await, None);
    assert_eq!(calls.get(), 1);
    let failing = || {
        calls.set(calls.get() + 1);
        async { Ok::<Option<()>, io::Error>(None) }
    };
    assert_eq!(
        cached_worker(Some(&cache), t0 + Duration::from_secs(5), ttl, failing).await,
        None
    );
    assert_eq!(
        calls.get(),
        1,
        "a second build must make zero discovery calls"
    );
    let found = || {
        calls.set(calls.get() + 1);
        async { Ok::<Option<()>, io::Error>(Some(())) }
    };
    assert_eq!(
        cached_worker(Some(&cache), t0 + ttl, ttl, found).await,
        Some(())
    );
    assert_eq!(calls.get(), 2, "the record expires after its TTL");
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn discovery_and_probe_failures_are_retried_with_a_fresh_grant() {
    let mut grants = [
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "discovery timed out",
        )),
        Ok(Some("first")),
        Ok(Some("second")),
    ]
    .into_iter();
    let selected = retry_worker(
        || std::future::ready(grants.next().unwrap()),
        |grant| async move {
            match grant {
                "first" => Err(io::Error::new(io::ErrorKind::ConnectionRefused, "offline")),
                _ => Ok(Some(grant)),
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(selected, Some("second"));
}

#[test]
fn remote_build_routing_only_accepts_supported_arguments() {
    let supported_args = |args: &[String]| super::supported_args(args, BuildMode::Cargo);
    let workspace_alias = ["--all".to_owned(), "--locked".to_owned()];
    let normalized = normalize_workspace_alias(&workspace_alias, BuildMode::Cargo);
    assert_eq!(normalized.as_ref(), ["--workspace", "--locked"]);
    assert!(supported_args(&normalized));
    let test_args = ["--all".to_owned(), "--".to_owned(), "--all".to_owned()];
    let normalized = normalize_workspace_alias(&test_args, BuildMode::CargoTestLocal);
    assert_eq!(normalized.as_ref(), ["--workspace", "--", "--all"]);
    assert!(supported_args(&[]));
    assert!(supported_args(&["--release".into(), "--locked".into()]));
    assert!(supported_args(&[
        "-p".into(),
        "package".into(),
        "--features=one,two".into()
    ]));
    assert!(!supported_args(&["--package".into(), "--release".into()]));
    assert!(!supported_args(&["--target-dir=/other".into()]));
    assert!(supported_args(&["--target=wasm32-unknown-unknown".into()]));
    assert!(supported_args(&["--target".into(), "win-x64".into()]));
    assert!(!supported_args(&["--target=../custom-target.json".into()]));
}

#[test]
fn remote_build_checks_require_a_worker_that_advertises_cargo_check() {
    let host = "x86_64-unknown-linux-gnu";
    let mut capabilities = Capabilities {
        host: host.into(),
        working_tree_builds: true,
        ..Capabilities::default()
    };
    assert!(supports_build(&capabilities, host, BuildMode::Cargo));
    assert!(!supports_build(&capabilities, host, BuildMode::CargoCheck));
    capabilities.cargo_check = true;
    assert!(supports_build(&capabilities, host, BuildMode::CargoCheck));
    assert!(!supports_build(
        &capabilities,
        "aarch64-apple-darwin",
        BuildMode::CargoCheck
    ));
}

#[test]
fn remote_build_clippy_and_test_compilation_require_worker_support() {
    let host = "x86_64-unknown-linux-gnu";
    let mut capabilities = Capabilities {
        host: host.into(),
        working_tree_builds: true,
        cargo_check: true,
        ..Capabilities::default()
    };
    let no_run = ["--no-run".into(), "--test".into(), "example".into()];
    assert_eq!(
        BuildMode::for_cargo("clippy", &[]),
        Some(BuildMode::CargoClippy)
    );
    for args in [
        vec!["--", "-D", "warnings"],
        vec!["--", "-Dwarnings", "--allow=clippy::match_same_arms"],
    ] {
        let args = args.into_iter().map(String::from).collect::<Vec<_>>();
        assert!(supported_args(&args, BuildMode::CargoClippy));
        assert!(!supported_args(&args, BuildMode::Cargo));
    }
    for args in [vec!["--", "-D"], vec!["--", "--emit=metadata"]] {
        let args = args.into_iter().map(String::from).collect::<Vec<_>>();
        assert!(!supported_args(&args, BuildMode::CargoClippy));
    }
    assert_eq!(BuildMode::for_cargo("test", &[]), None);
    assert_eq!(
        BuildMode::for_cargo("test", &no_run),
        Some(BuildMode::CargoTestCompile)
    );
    assert!(supported_args(&no_run, BuildMode::CargoTestCompile));
    for mode in [BuildMode::CargoClippy, BuildMode::CargoTestCompile] {
        assert!(!supports_build(&capabilities, host, mode));
        capabilities.compile_actions.push(mode.action() as i32);
        assert!(supports_build(&capabilities, host, mode));
    }
    let mut args = vec!["--locked".into()];
    assert_eq!(Action::CargoTestCompile.worker_command(&mut args), "cargo");
    assert_eq!(args, ["test", "--no-run", "--locked"]);
}

#[test]
fn remote_build_outputs_replace_matching_files_and_preserve_local_outputs() {
    let scratch = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = ScopedDirectory::open(scratch.path()).unwrap();
    let stage = local_target(&root, Path::new("stage")).unwrap();
    let target = local_target(&root, Path::new("target")).unwrap();
    let stage_path = scratch.path().join("stage");
    let target_path = scratch.path().join("target");
    std::fs::write(stage_path.join("binary"), b"new").unwrap();
    std::fs::write(stage_path.join(".cargo-lock"), b"remote lock").unwrap();
    std::fs::write(target_path.join("binary"), b"old").unwrap();
    std::fs::write(target_path.join("other"), b"still here").unwrap();
    std::fs::create_dir_all(stage_path.join(".fingerprint")).unwrap();
    std::fs::write(stage_path.join(".fingerprint/worker"), b"remote-only state").unwrap();

    publish_locked_profile(&stage, &target).unwrap();

    assert_eq!(std::fs::read(target_path.join("binary")).unwrap(), b"new");
    assert_eq!(
        std::fs::read(target_path.join("other")).unwrap(),
        b"still here"
    );
    assert!(std::fs::read(target_path.join(".cargo-lock"))
        .unwrap()
        .is_empty());
    assert!(!target_path.join(".fingerprint").exists());
}
