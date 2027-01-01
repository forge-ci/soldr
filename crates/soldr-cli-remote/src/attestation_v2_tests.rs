use super::*;
use soldr_core::core::tools::git::fixture::Fixture;
use std::process::Command;

const NINE_TARGETS: [&str; 9] = [
    "x86_64-pc-windows-msvc",
    "x86_64-pc-windows-gnu",
    "aarch64-pc-windows-msvc",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
];

fn sample_statement(
    tree_id: &str,
    base_commit: Option<&str>,
    steps: Vec<StepEvidence>,
) -> AttestationV2Statement {
    AttestationV2Statement {
        schema_version: ATTESTATION_V2_SCHEMA,
        session: "a".repeat(32),
        repository: Some("forge-ci/soldr".to_owned()),
        tree_id: tree_id.to_owned(),
        commit: None,
        base_commit: base_commit.map(str::to_owned),
        action: "lint".to_owned(),
        args: vec!["rust".into(), "--check".into(), "--cross-dylint".into()],
        work_dir: None,
        exit_code: 0,
        command_exit_code: 0,
        steps,
        signer: SignerIdentity {
            algorithm: "ed25519".into(),
            key_id: String::new(),
            public_key_hex: String::new(),
            worker: Some("dell-fsx3mn2".into()),
        },
        os: "linux".into(),
        arch: "x86_64".into(),
        issued_at_unix_ms: 1_796_000_000_000,
        source: BTreeMap::from([("Cargo.toml".into(), "b".repeat(64))]),
    }
}

fn full_nine_target_steps(host: &str) -> Vec<StepEvidence> {
    let mut steps = Vec::new();
    for target in NINE_TARGETS {
        let mut clippy_args = vec![
            "clippy".into(),
            "--workspace".into(),
            "--all-targets".into(),
        ];
        let mut dylint_args = vec![
            "dylint".into(),
            "--all".into(),
            "--".into(),
            "--workspace".into(),
            "--all-targets".into(),
        ];
        if target != host {
            clippy_args.extend(["--target".into(), target.into()]);
            dylint_args.extend(["--target".into(), target.into()]);
        }
        clippy_args.extend(["--".into(), "-D".into(), "warnings".into()]);
        steps.push(step_evidence_from_cargo(
            &format!("clippy --target {target}"),
            &clippy_args,
            host,
            StepStatus::Passed,
            Some(0),
            120,
            None,
        ));
        steps.push(step_evidence_from_cargo(
            &format!("dylint --target {target}"),
            &dylint_args,
            host,
            StepStatus::Passed,
            Some(0),
            150,
            None,
        ));
    }
    steps
}

#[test]
fn sha1_matches_fips_test_vectors() {
    assert_eq!(
        crate::core::hex_lower(&sha1_digest(b"")),
        "da39a3ee5e6b4b0d3255bfef95601890afd80709"
    );
    assert_eq!(
        crate::core::hex_lower(&sha1_digest(b"abc")),
        "a9993e364706816aba3e25717850c26c9cd0d89d"
    );
    assert_eq!(
        crate::core::hex_lower(&sha1_digest(
            b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
        )),
        "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
    );
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn worker_derived_git_tree_matches_real_git_rev_parse_head_tree() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let fixture = Fixture(dir.path());
    fixture.init().await;

    // Include nested directory AND Git's tricky `foo-bar` vs `foo/` sort order!
    fs::create_dir_all(dir.path().join("foo/sub")).unwrap();
    fs::write(dir.path().join("Cargo.toml"), b"[workspace]\n").unwrap();
    fs::write(dir.path().join("foo-bar"), b"hyphen sorts before slash\n").unwrap();
    fs::write(dir.path().join("foo/a.rs"), b"pub fn a() {}\n").unwrap();
    fs::write(dir.path().join("foo/sub/b.rs"), b"pub fn b() {}\n").unwrap();
    fs::write(dir.path().join("run.sh"), b"#!/bin/sh\necho hi\n").unwrap();
    crate::platform::fs::permissions::make_executable(&dir.path().join("run.sh")).unwrap();

    fixture.commit("seed").await;
    let expected_tree = fixture.tree().await;

    let derived = compute_git_tree_id_in_memory(&[
        ("Cargo.toml", "100644", b"[workspace]\n"),
        ("foo-bar", "100644", b"hyphen sorts before slash\n"),
        ("foo/a.rs", "100644", b"pub fn a() {}\n"),
        ("foo/sub/b.rs", "100644", b"pub fn b() {}\n"),
        ("run.sh", "100755", b"#!/bin/sh\necho hi\n"),
    ])
    .unwrap();
    assert_eq!(derived, expected_tree);
}

#[test]
fn signed_v2_verifies_detects_tampering_and_ignores_spoofed_base_commit() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let key_path = dir.path().join("credentials/attestation.key");
    let signer = AttestationSigner::load_or_create(&key_path, Some("dell-fsx3mn2".into())).unwrap();

    let tree_real =
        compute_git_tree_id_in_memory(&[("src/lib.rs", "100644", b"pub fn ok() {}\n")]).unwrap();
    let tree_other =
        compute_git_tree_id_in_memory(&[("src/lib.rs", "100644", b"pub fn other() {}\n")]).unwrap();

    // Caller supplies a DIFFERENT base_commit, but worker derived tree_real from the executed inputs.
    let statement = sample_statement(&tree_real, Some(&"f".repeat(40)), vec![]);
    let envelope = signer.sign_statement(statement).unwrap();

    let policy = VerificationPolicy {
        pinned_public_key_hex: signer.public_key_hex(),
        expected_tree_id: tree_real.clone(),
        expected_repository: Some("forge-ci/soldr".into()),
    };
    assert!(verify_envelope(&envelope, &policy).is_ok());

    // Exact-tree binding: verifying against another tree fails even if base_commit matched.
    let wrong_tree_policy = VerificationPolicy {
        expected_tree_id: tree_other,
        ..policy.clone()
    };
    assert!(verify_envelope(&envelope, &wrong_tree_policy).is_err());

    // Tampering with signed payload fails signature check.
    let mut tampered_payload = envelope.clone();
    tampered_payload.payload_canonical_json = tampered_payload
        .payload_canonical_json
        .replace("\"exit_code\":0", "\"exit_code\":1");
    assert!(verify_envelope(&tampered_payload, &policy).is_err());

    // Tampering with outer statement while keeping payload intact fails consistency check.
    let mut tampered_outer = envelope.clone();
    tampered_outer.statement.exit_code = 1;
    assert!(verify_envelope(&tampered_outer, &policy).is_err());

    // Wrong pinned worker key fails signature verification.
    let other_signer = AttestationSigner::from_seed([9u8; 32], None);
    let wrong_key_policy = VerificationPolicy {
        pinned_public_key_hex: other_signer.public_key_hex(),
        ..policy.clone()
    };
    assert!(verify_envelope(&envelope, &wrong_key_policy).is_err());

    // Repository mismatch fails.
    let wrong_repo_policy = VerificationPolicy {
        expected_repository: Some("other/repo".into()),
        ..policy
    };
    assert!(verify_envelope(&envelope, &wrong_repo_policy).is_err());
}

#[test]
fn nine_target_matrix_distinguishes_passed_failed_skipped_missing_and_scope_mismatch() {
    let host = "x86_64-unknown-linux-gnu";
    let targets: Vec<String> = NINE_TARGETS.iter().map(|t| (*t).to_owned()).collect();
    let tree = "1".repeat(40);

    // 1. Full passing matrix -> complete pass (18/18).
    let steps = full_nine_target_steps(host);
    let ok_stmt = sample_statement(&tree, None, steps.clone());
    let eval = evaluate_rust_matrix(&ok_stmt, &targets, host);
    assert!(eval.is_complete_pass());
    assert_eq!(eval.passed.len(), 18);

    // 2. Introduce one Failed, one Skipped, one Missing, and one Scope-Mismatched step.
    let mut mixed = steps;
    // Mark aarch64-apple-darwin clippy as Failed.
    let fail_step = mixed
        .iter_mut()
        .find(|s| s.gate.as_deref() == Some("rust/aarch64-apple-darwin/clippy"))
        .unwrap();
    fail_step.status = StepStatus::Failed;
    fail_step.exit_code = Some(101);

    // Mark x86_64-pc-windows-gnu dylint as Skipped.
    let skip_step = mixed
        .iter_mut()
        .find(|s| s.gate.as_deref() == Some("rust/x86_64-pc-windows-gnu/dylint"))
        .unwrap();
    skip_step.status = StepStatus::Skipped;
    skip_step.exit_code = None;
    skip_step.reason = Some("non-platform change".into());

    // Remove aarch64-unknown-linux-musl dylint -> Missing.
    mixed.retain(|s| s.gate.as_deref() != Some("rust/aarch64-unknown-linux-musl/dylint"));

    // Strip `--all-targets` from x86_64-pc-windows-msvc clippy -> Scope mismatched.
    let scope_step = mixed
        .iter_mut()
        .find(|s| s.gate.as_deref() == Some("rust/x86_64-pc-windows-msvc/clippy"))
        .unwrap();
    scope_step.args.retain(|a| a != "--all-targets");

    let mixed_stmt = sample_statement(&tree, None, mixed);
    let eval = evaluate_rust_matrix(&mixed_stmt, &targets, host);
    assert!(!eval.is_complete_pass());
    assert_eq!(eval.passed.len(), 14);
    assert_eq!(eval.failed, vec!["rust/aarch64-apple-darwin/clippy"]);
    assert_eq!(eval.skipped, vec!["rust/x86_64-pc-windows-gnu/dylint"]);
    assert_eq!(eval.missing, vec!["rust/aarch64-unknown-linux-musl/dylint"]);
    assert_eq!(
        eval.scope_mismatched,
        vec!["rust/x86_64-pc-windows-msvc/clippy"]
    );
}

#[test]
fn publish_signed_v2_and_cli_verifier_bind_exact_blobs_and_nine_target_matrix() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let blobs = dir.path().join("blobs");
    let output = dir.path().join("output");
    let creds = dir.path().join("credentials");
    fs::create_dir_all(&blobs).unwrap();
    fs::create_dir_all(&output).unwrap();
    let signer =
        AttestationSigner::load_or_create(&creds.join("worker.key"), Some("dell-1".into()))
            .unwrap();

    let content = b"[workspace]\nmembers = []\n";
    let digest = super::super::snapshot::digest(content);
    fs::write(blobs.join(&digest), content).unwrap();
    let host = "x86_64-unknown-linux-gnu";
    let step_report = dir.path().join("lint-steps.json");
    let steps = full_nine_target_steps(host);
    fs::write(&step_report, serde_json::to_vec(&steps).unwrap()).unwrap();

    let request = super::super::wire::Start {
        commit: "d".repeat(40), // spoofed base_commit
        files: vec![Source {
            path: "Cargo.toml".into(),
            digest,
            executable: false,
            symlink: false,
        }],
        action: super::super::wire::Action::Lint as i32,
        args: vec!["rust".into(), "--check".into(), "--cross-dylint".into()],
        working_tree: true,
        ..Default::default()
    };

    let tree_id = publish_signed_v2(
        &signer,
        &PublishV2Input {
            id: &"c".repeat(32),
            blobs_dir: &blobs,
            output_dir: &output,
            step_report_path: &step_report,
            request: &request,
            repository: Some("forge-ci/soldr".into()),
            action: "lint",
            result_code: 0,
            command_exit_code: 0,
            command_ms: 420,
        },
    )
    .unwrap();

    let v2_file = output.join("attestation-v2.json");
    assert!(v2_file.is_file());
    let targets: Vec<String> = NINE_TARGETS.iter().map(|t| (*t).to_owned()).collect();
    let code = verify_attestation_cli(
        &v2_file,
        &signer.public_key_hex(),
        &tree_id,
        Some("forge-ci/soldr"),
        &targets,
        Some(host),
    )
    .unwrap();
    assert_eq!(code, 0);

    // Wrong tree fails verification.
    let bad_tree = verify_attestation_cli(
        &v2_file,
        &signer.public_key_hex(),
        &"0".repeat(40),
        Some("forge-ci/soldr"),
        &targets,
        Some(host),
    )
    .unwrap();
    assert_eq!(bad_tree, 1);

    // Signing env scrub removes SOLDR_REMOTE_ATTESTATION_KEY_FILE.
    let mut cmd = Command::new("soldr");
    cmd.env_key(
        soldr_core::core::EnvKey::SoldrRemoteAttestationKeyFile,
        "/secret/key",
    );
    scrub_signing_env(&mut cmd);
    assert!(cmd
        .get_envs()
        .any(|(k, v)| k == ATTESTATION_KEY_ENV && v.is_none()));
}

fn step_with_args(tool: &str, target: &str, args: &[&str]) -> StepEvidence {
    StepEvidence {
        gate: Some(format!("rust/{target}/{tool}")),
        label: tool.into(),
        tool: tool.into(),
        target: target.into(),
        args: args.iter().map(|a| (*a).into()).collect(),
        status: StepStatus::Passed,
        exit_code: Some(0),
        duration_ms: 10,
        reason: None,
    }
}

#[test]
fn step_matches_push_scope_handles_attached_short_package() {
    let host = "x86_64-unknown-linux-gnu";
    let platform_only_target = "aarch64-unknown-linux-gnu";

    // Attached `-p<pkg>` form must be accepted for PlatformOnly tier.
    let attached_clippy = step_with_args(
        "clippy",
        platform_only_target,
        &[
            "clippy",
            "-psoldr-platform",
            "--lib",
            "--target",
            platform_only_target,
            "--",
            "-D",
            "warnings",
        ],
    );
    assert!(step_matches_push_scope(
        &attached_clippy,
        "clippy",
        platform_only_target,
        host
    ));

    let attached_dylint = step_with_args(
        "dylint",
        platform_only_target,
        &[
            "dylint",
            "--all",
            "--",
            "-psoldr-platform",
            "--lib",
            "--target",
            platform_only_target,
        ],
    );
    assert!(step_matches_push_scope(
        &attached_dylint,
        "dylint",
        platform_only_target,
        host
    ));
}

#[test]
fn step_matches_push_scope_rejects_flags_smuggled_after_double_dash() {
    let host = "x86_64-unknown-linux-gnu";
    let all_targets_target = "x86_64-pc-windows-msvc";

    // Flags smuggled after `--` in clippy must be rejected.
    let smuggled_clippy = step_with_args(
        "clippy",
        all_targets_target,
        &[
            "clippy",
            "--",
            "-D",
            "warnings",
            "--workspace",
            "--all-targets",
            "--target",
            all_targets_target,
        ],
    );
    assert!(!step_matches_push_scope(
        &smuggled_clippy,
        "clippy",
        all_targets_target,
        host
    ));

    // Flags smuggled after the second `--` in dylint must be rejected.
    let smuggled_dylint = step_with_args(
        "dylint",
        all_targets_target,
        &[
            "dylint",
            "--all",
            "--",
            "--workspace",
            "--",
            "--all-targets",
            "--target",
            all_targets_target,
        ],
    );
    assert!(!step_matches_push_scope(
        &smuggled_dylint,
        "dylint",
        all_targets_target,
        host
    ));

    // `--all` smuggled after `--` in dylint must not satisfy `dylint --all`.
    let smuggled_dylint_all = step_with_args(
        "dylint",
        all_targets_target,
        &[
            "dylint",
            "--",
            "--all",
            "--workspace",
            "--all-targets",
            "--target",
            all_targets_target,
        ],
    );
    assert!(!step_matches_push_scope(
        &smuggled_dylint_all,
        "dylint",
        all_targets_target,
        host
    ));
}

#[test]
fn a_combined_pass_proves_both_gates_and_a_plain_one_only_its_own() {
    let host = "x86_64-unknown-linux-gnu";
    let row = |tool: &str, flag: &[&str]| {
        let mut args = vec!["dylint"];
        args.extend_from_slice(flag);
        args.extend_from_slice(&["--all", "--", "--workspace", "--all-targets"]);
        step_with_args(tool, host, &args)
    };
    let combined = ["--with-clippy=lib,bins"];
    for tool in ["clippy", "dylint"] {
        assert!(step_matches_push_scope(
            &row(tool, &combined),
            tool,
            host,
            host
        ));
    }
    assert!(!step_matches_push_scope(
        &row("clippy", &[]),
        "clippy",
        host,
        host
    ));

    let gates = |flag: &[&str]| -> Vec<Option<String>> {
        step_evidences_from_cargo(
            "lint",
            &row("dylint", flag).args,
            host,
            StepStatus::Passed,
            Some(0),
            1,
            None,
        )
        .into_iter()
        .map(|step| step.gate)
        .collect()
    };
    assert_eq!(
        gates(&combined),
        [
            Some(format!("rust/{host}/dylint")),
            Some(format!("rust/{host}/clippy"))
        ]
    );
    assert_eq!(gates(&[]), [Some(format!("rust/{host}/dylint"))]);
}
