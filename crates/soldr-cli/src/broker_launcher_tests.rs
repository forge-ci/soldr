use super::*;
use running_process::broker::protocol::ServiceDefinition;
use running_process::broker::protocol_v2::ServiceDefinitionBuilder;
use running_process::broker::server::service_definition_v2_to_v1;
use running_process::broker::server::{BackendKey, BrokerInstanceKey, TraceContext};

fn request_parts(
    root: &std::path::Path,
    binary: &std::path::Path,
    image_hash: &str,
) -> (ServiceDefinition, BackendKey, TraceContext) {
    let mut definition = service_definition_v2_to_v1(
        ServiceDefinitionBuilder::shared_broker("soldr-daemon-test", binary.display().to_string())
            .per_version_binary_dir(
                binary
                    .parent()
                    .expect("binary parent")
                    .display()
                    .to_string(),
            )
            .min_version("1.0.0")
            .version_allow_list(["1.0.0"])
            .build(),
    );
    definition.labels.insert(
        crate::daemon::service_definition::SOLDR_ROOT_SERVICE_LABEL.into(),
        root.display().to_string(),
    );
    definition.labels.insert(
        crate::daemon::backend_handle_adoption::SOLDR_DAEMON_IMAGE_HASH_LABEL.into(),
        image_hash.into(),
    );
    let key = BackendKey::new(BrokerInstanceKey::Shared, "soldr-daemon-test", "1.0.0", "");
    (definition, key, TraceContext::default())
}

// soldr#3684: a probe timeout is inconclusive and must not prune a live
// daemon's route claim; a definitive failure still prunes it.
fn claim_probe_error(
    inner: running_process::broker::backend_lifecycle::probe::EndpointProbeError,
) -> crate::daemon::backend_handle_adoption::ClaimAdoptionError {
    crate::daemon::backend_handle_adoption::ClaimAdoptionError::Probe(
        running_process::broker::backend_handle::BackendHandleError::Probe(
            running_process::broker::backend_lifecycle::probe::ProbeError::EndpointResponse(inner),
        ),
    )
}

fn seeded_claim(
    temp: &kernal_api::fs::TemporaryDirectory,
) -> (
    crate::core::SoldrPaths,
    PathBuf,
    crate::daemon::backend_handle_adoption::RouteClaimSnapshot,
) {
    let paths = crate::core::SoldrPaths::with_root(temp.path().join("root"));
    let claim = crate::daemon::backend_handle_adoption::broker_route_claim_path(&paths);
    std::fs::create_dir_all(claim.parent().expect("claim parent")).expect("claim dir");
    std::fs::write(&claim, b"claim").expect("write claim");
    let snapshot = crate::daemon::backend_handle_adoption::read_broker_route_claim_snapshot(&paths)
        .expect("read snapshot")
        .expect("claim snapshot present");
    (paths, claim, snapshot)
}

#[test]
fn probe_timeout_keeps_route_claim() {
    use running_process::broker::backend_lifecycle::probe::EndpointProbeError;
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let (paths, claim, snapshot) = seeded_claim(&temp);
    let pruned = prune_route_claim_after_probe_failure(
        &paths,
        &snapshot,
        &claim_probe_error(EndpointProbeError::Timeout),
        true,
    );
    assert!(!pruned);
    assert!(claim.exists(), "a probe timeout must not prune the claim");
}

#[test]
fn definitive_probe_failure_prunes_route_claim() {
    use running_process::broker::backend_lifecycle::probe::EndpointProbeError;
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let (paths, claim, snapshot) = seeded_claim(&temp);
    let refused =
        EndpointProbeError::Connect(std::io::Error::from(std::io::ErrorKind::ConnectionRefused));
    assert!(prune_route_claim_after_probe_failure(
        &paths,
        &snapshot,
        &claim_probe_error(refused),
        true
    ));
    assert!(!claim.exists(), "a definitive failure must prune the claim");
}

#[test]
fn changed_registered_image_is_rejected_before_spawn() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let binary = temp.path().join("soldr-daemon");
    std::fs::write(&binary, b"changed image").expect("write image");
    let root = temp.path().join("root");
    let (definition, key, trace_context) = request_parts(&root, &binary, &"0".repeat(64));
    let request = BackendLaunchRequest {
        key: &key,
        service_definition: &definition,
        trace_context: &trace_context,
        session_token: None,
    };

    let err = match SoldrBackendLauncher::new().launch(&request) {
        Ok(_) => panic!("stale image registration must fail"),
        Err(err) => err,
    };
    assert!(
        err.to_string().contains("changed before broker launch"),
        "{err}"
    );
}

// soldr#5251: once the spawn budget is exhausted no launch is running, so the
// refusal must still name why the earlier launches failed.
#[test]
fn an_idle_route_reports_why_its_last_launch_failed() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let binary = temp.path().join("soldr-daemon");
    std::fs::write(&binary, b"changed image").expect("write image");
    let root = temp.path().join("root");
    let (definition, key, trace_context) = request_parts(&root, &binary, &"0".repeat(64));
    let request = BackendLaunchRequest {
        key: &key,
        service_definition: &definition,
        trace_context: &trace_context,
        session_token: None,
    };
    let launcher = SoldrBackendLauncher::new();
    assert!(launcher.launch(&request).is_err());

    let diagnostic = launcher.spawner_diagnostic("soldr-daemon-test");
    assert!(
        diagnostic.contains("changed before broker launch"),
        "{diagnostic}"
    );
}

#[test]
fn daemon_launch_failure_surfaces_the_startup_log() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let log = temp.path().join("daemon-spawn.log");
    std::fs::write(
        &log,
        "old launch\n\nsoldr-daemon failed: Io(Kind(Unsupported))\n",
    )
    .expect("write daemon log");
    let error = std::io::Error::new(
        std::io::ErrorKind::BrokenPipe,
        "broker-launched soldr-daemon exited before readiness (1)",
    );

    let message = daemon_launch_failure(&error, &log, 0);

    assert!(message.contains("exited before readiness (1)"), "{message}");
    assert!(
        message.contains("soldr-daemon failed: Io(Kind(Unsupported))"),
        "{message}"
    );
}

fn write_test_broker_route_claim(
    paths: &crate::core::SoldrPaths,
    daemon: &running_process::broker::backend_handle::DaemonProcess,
) {
    let claim_path = crate::daemon::backend_handle_adoption::broker_route_claim_path(paths);
    std::fs::create_dir_all(claim_path.parent().expect("claim parent"))
        .expect("create route claim directory");
    let mut encoded = Vec::new();
    daemon
        .encode_probe_identity(&mut encoded)
        .expect("encode daemon probe identity");
    std::fs::write(&claim_path, encoded).expect("write route claim fixture");
}

#[test]
fn foreign_live_route_claim_survives_replacement_preflight() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let root = temp.path().join("root");
    let paths = crate::core::SoldrPaths::with_root(root.clone());
    let endpoint = running_process::broker::protocol::Endpoint::unix_socket(
        "incumbent-test",
        temp.path().join("incumbent.sock").display().to_string(),
    )
    .or_else(|_| {
        running_process::broker::protocol::Endpoint::windows_pipe(
            "incumbent-test",
            "soldr-incumbent-test",
        )
    })
    .expect("incumbent endpoint");
    let incumbent =
        running_process::broker::backend_handle::DaemonProcess::current_process(endpoint, None)
            .expect("incumbent claim");
    write_test_broker_route_claim(&paths, &incumbent);

    let replacement = temp.path().join("replacement").join("soldr-daemon");
    std::fs::create_dir_all(replacement.parent().expect("replacement parent"))
        .expect("replacement dir");
    std::fs::write(&replacement, b"replacement image").expect("replacement image");
    let (definition, key, trace_context) = request_parts(&root, &replacement, &"0".repeat(64));
    let request = BackendLaunchRequest {
        key: &key,
        service_definition: &definition,
        trace_context: &trace_context,
        session_token: None,
    };

    assert!(
        SoldrBackendLauncher::new()
            .adopt_route_claim(&request, &paths, true)
            .is_none(),
        "a foreign image claim must not be adopted"
    );
    assert!(
        crate::daemon::backend_handle_adoption::broker_route_claim_path(&paths).exists(),
        "replacement preflight still needs the incumbent PID/image claim"
    );
}

/// soldr#3057: an exited daemon child must be reaped, not left a zombie
/// under the broker that spawned it.
#[test]
fn an_exited_daemon_child_is_reaped_rather_than_left_a_zombie() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("temp dir");
    let log = crate::broker_spawn::open_append(&temp.path().join("daemon-spawn.log"))
        .expect("daemon log");
    // The test binary itself is a portable short-lived child: `--list`
    // prints the test names and exits.
    let mut command = std::process::Command::new(std::env::current_exe().expect("test exe"));
    command.arg("--list");
    let child = running_process::spawn_daemon_with_stdio_and_env_policy(
        &mut command,
        crate::broker_spawn::daemon_stdio(&log),
        running_process::EnvironmentPolicy::UserBaseline,
    )
    .expect("spawn short-lived daemon child");
    let pid = child.id();
    let reaper = reap_on_exit(child).expect("reaper thread");

    // A zombie is not alive, so this loop ends once the child has exited
    // whether or not anything reaped it.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while crate::platform::process::inspect::is_alive(pid) {
        assert!(
            std::time::Instant::now() < deadline,
            "child {pid} did not exit"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    reaper.join().expect("reaper thread joined");

    assert!(
        !crate::platform::process::inspect::is_zombie(pid),
        "daemon child {pid} exited but was never reaped"
    );
}

/// soldr#4170: a front door running from a per-session shim dir registers
/// `<tmp>/soldr-shims-XXXX/soldr-daemon`, and the session deletes that dir on
/// exit. The broker already holds a verified copy of the same image in the
/// route's runtime tree, so a later launch must reuse that copy instead of
/// refusing the route because the registered path is gone.
fn registered_then_vanished_image(
    temp: &kernal_api::fs::TemporaryDirectory,
    image: &[u8],
) -> (PathBuf, String, PathBuf) {
    let shim_dir = temp.path().join("soldr-shims-session");
    std::fs::create_dir_all(&shim_dir).expect("shim dir");
    let registered = shim_dir.join(crate::platform::executable::name::native("soldr-daemon"));
    std::fs::write(&registered, image).expect("registered image");
    let hash = crate::daemon::image_hash::blake3_hex(&registered).expect("image hash");
    let runtime = temp
        .path()
        .join("route")
        .join("runtime")
        .join("soldr-daemon");
    (registered, hash, runtime)
}

fn place_copy(runtime: &std::path::Path, generation: &str, image: &[u8]) -> PathBuf {
    let dir = runtime.join(generation);
    std::fs::create_dir_all(&dir).expect("placed dir");
    let placed = dir.join(crate::platform::executable::name::native("soldr-daemon"));
    std::fs::write(&placed, image).expect("placed image");
    placed
}

#[test]
fn a_vanished_registered_image_reuses_the_broker_placed_copy() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let image = b"daemon image shared by every session";
    let (registered, hash, runtime) = registered_then_vanished_image(&temp, image);
    place_copy(&runtime, "v0.0.0-older", b"an older generation's image");
    let placed = place_copy(&runtime, &format!("v0.0.0-{hash}"), image);
    let root = temp.path().join("root");
    let (definition, key, trace_context) = request_parts(&root, &registered, &hash);
    let request = BackendLaunchRequest {
        key: &key,
        service_definition: &definition,
        trace_context: &trace_context,
        session_token: None,
    };
    std::fs::remove_dir_all(registered.parent().expect("shim dir")).expect("session ends");

    let source = resolve_image_source(&request, &runtime, &crate::daemon::image_hash::blake3_hex)
        .expect("a placed copy of the route's image must stand in for the vanished path");

    assert_eq!(source, ImageSource::Placed(placed));
}

#[test]
fn a_vanished_registered_image_without_a_matching_copy_is_still_refused() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let (registered, hash, runtime) = registered_then_vanished_image(&temp, b"route image");
    place_copy(&runtime, "v0.0.0-other", b"a different image");
    let root = temp.path().join("root");
    let (definition, key, trace_context) = request_parts(&root, &registered, &hash);
    let request = BackendLaunchRequest {
        key: &key,
        service_definition: &definition,
        trace_context: &trace_context,
        session_token: None,
    };
    std::fs::remove_dir_all(registered.parent().expect("shim dir")).expect("session ends");

    let error = resolve_image_source(&request, &runtime, &crate::daemon::image_hash::blake3_hex)
        .expect_err("no verified copy of the image exists");

    assert!(
        matches!(error, BackendLaunchError::CanonicalizeBinary { .. }),
        "{error}"
    );
}

#[test]
fn a_present_registered_image_is_used_as_registered() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let image = b"route image";
    let (registered, hash, runtime) = registered_then_vanished_image(&temp, image);
    place_copy(&runtime, &format!("v0.0.0-{hash}"), image);
    let root = temp.path().join("root");
    let (definition, key, trace_context) = request_parts(&root, &registered, &hash);
    let request = BackendLaunchRequest {
        key: &key,
        service_definition: &definition,
        trace_context: &trace_context,
        session_token: None,
    };

    let source = resolve_image_source(&request, &runtime, &crate::daemon::image_hash::blake3_hex)
        .expect("registered image");

    assert_eq!(
        source,
        ImageSource::Registered(std::fs::canonicalize(&registered).expect("canonical"))
    );
}

/// soldr#4345: upgrading the installed soldr binary in-place (e.g.
/// `uv tool install`) overwrites the registered binary path with a newer
/// image while builds on the previous generation are still active. Once the
/// broker has placed a verified copy of the route's image, later launches for
/// that route must reuse the placed copy instead of refusing with
/// "registered soldr-daemon image changed before broker launch".
#[test]
fn an_upgraded_registered_image_reuses_the_broker_placed_copy() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let old_image = b"soldr-daemon v1 image";
    let (registered, hash, runtime) = registered_then_vanished_image(&temp, old_image);
    let placed = place_copy(&runtime, &format!("v0.0.0-{hash}"), old_image);
    let root = temp.path().join("root");
    let (definition, key, trace_context) = request_parts(&root, &registered, &hash);
    let request = BackendLaunchRequest {
        key: &key,
        service_definition: &definition,
        trace_context: &trace_context,
        session_token: None,
    };

    // Simulate an in-place upgrade (`uv tool install`) overwriting the binary.
    std::fs::write(&registered, b"soldr-daemon v2 upgraded image").expect("overwrite binary");

    let source = resolve_image_source(&request, &runtime, &crate::daemon::image_hash::blake3_hex)
        .expect("placed copy of v1 must survive an in-place upgrade of the installed binary");
    assert_eq!(source, ImageSource::Placed(placed));
}

/// soldr#4345: once `SoldrBackendLauncher` has cached a route's placed image,
/// overwriting the installed source binary must not invalidate that cached
/// placement.
#[test]
fn cached_placed_image_survives_in_place_upgrade_of_source_binary() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let old_image = b"soldr-daemon v1 cached image";
    let (registered, hash, runtime) = registered_then_vanished_image(&temp, old_image);
    let placed = place_copy(&runtime, &format!("v0.0.0-{hash}"), old_image);
    let root = temp.path().join("root");
    let (definition, key, trace_context) = request_parts(&root, &registered, &hash);
    let request = BackendLaunchRequest {
        key: &key,
        service_definition: &definition,
        trace_context: &trace_context,
        session_token: None,
    };

    let launcher = SoldrBackendLauncher::new();
    let placed_fingerprint = file_fingerprint(&placed).expect("placed fingerprint");
    launcher
        .routes
        .lock()
        .entry(RouteName::new(request.key.service_name.clone()))
        .or_default()
        .placed_images
        .insert(
            hash,
            PlacedImage {
                path: placed.clone(),
                placed_fingerprint,
            },
        );

    // Overwrite and then delete the registered source binary.
    std::fs::write(&registered, b"soldr-daemon v2 upgraded image").expect("overwrite binary");
    assert_eq!(
        launcher
            .cached_placed_image(&request)
            .expect("cache lookup after overwrite"),
        Some(placed.clone())
    );
    std::fs::remove_file(&registered).expect("remove source binary");
    assert_eq!(
        launcher
            .cached_placed_image(&request)
            .expect("cache lookup after delete"),
        Some(placed)
    );
}

#[test]
fn backend_keys_match_running_process_protocol() {
    use crate::core::EnvKey;
    use running_process::broker::server;
    assert_eq!(
        EnvKey::RunningProcessBrokerV1ServiceName.name(),
        server::BACKEND_ENV_SERVICE_NAME
    );
    assert_eq!(
        EnvKey::RunningProcessBrokerV1ServiceVersion.name(),
        server::BACKEND_ENV_SERVICE_VERSION
    );
    assert_eq!(
        EnvKey::RunningProcessBrokerV1BackendPipe.name(),
        server::BACKEND_ENV_ENDPOINT_PATH
    );
    assert_eq!(
        EnvKey::RunningProcessBrokerV1BackendNamespace.name(),
        server::BACKEND_ENV_ENDPOINT_NAMESPACE
    );
    assert_eq!(
        EnvKey::RunningProcessBrokerV1Instance.name(),
        server::BACKEND_ENV_INSTANCE
    );
    assert_eq!(
        EnvKey::RunningProcessBrokerV1Traceparent.name(),
        server::BACKEND_ENV_TRACEPARENT
    );
    assert_eq!(
        EnvKey::RunningProcessBrokerV1Tracestate.name(),
        server::BACKEND_ENV_TRACESTATE
    );
}

#[test]
fn single_flight_waiters_can_read_the_spawner_phase_and_pid() {
    let launcher = SoldrBackendLauncher::new();
    assert!(launcher
        .spawner_diagnostic("wanted")
        .contains("daemon_exists=unknown"));
    {
        let mut routes = launcher.routes.lock();
        let entry = routes.entry(RouteName::new("wanted")).or_default();
        entry.note_progress(LauncherProgress {
            service_name: "wanted".into(),
            stage: "readiness-probe",
            latest_result: "waiting for claim".into(),
        });
        entry.note_spawned(std::process::id());
    }
    let diagnostic = launcher.spawner_diagnostic("wanted");
    assert!(diagnostic.contains("phase=readiness-probe"), "{diagnostic}");
    assert!(
        diagnostic.contains(&format!("daemon_pid={}", std::process::id())),
        "{diagnostic}"
    );
    assert!(diagnostic.contains("daemon_exists=true"), "{diagnostic}");
}

#[test]
fn route_entry_state_machine_transitions_idle_launching_failed_idle() {
    let mut entry = RouteEntry::default();
    assert!(matches!(entry.launch_state(), RouteLaunchState::Idle));

    entry.note_progress(LauncherProgress {
        service_name: "route-a".into(),
        stage: "image-verified",
        latest_result: "ok".into(),
    });
    assert!(matches!(
        entry.launch_state(),
        RouteLaunchState::Launching {
            child_pid: None,
            ..
        }
    ));

    entry.note_spawned(4242);
    assert!(matches!(
        entry.launch_state(),
        RouteLaunchState::Launching {
            child_pid: Some(4242),
            ..
        }
    ));

    // Updating progress while launching preserves the spawned child PID.
    entry.note_progress(LauncherProgress {
        service_name: "route-a".into(),
        stage: "readiness-probe",
        latest_result: "probing".into(),
    });
    assert!(matches!(
        entry.launch_state(),
        RouteLaunchState::Launching {
            child_pid: Some(4242),
            ..
        }
    ));

    entry.finish_launch(Err("spawn failed".into()));
    assert!(matches!(
        entry.launch_state(),
        RouteLaunchState::Failed { ref error } if error == "spawn failed"
    ));

    entry.finish_launch(Ok(()));
    assert!(matches!(entry.launch_state(), RouteLaunchState::Idle));
}
