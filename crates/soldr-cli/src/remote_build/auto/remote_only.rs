//! Fail-closed remote-only lint routing (soldr#4490).
//!
//! Unlike ordinary `SOLDR_REMOTE_BUILD=1` delegation (which falls back to a
//! local build on worker unavailability), `--remote-only` (or
//! `SOLDR_REMOTE_ONLY=1`) NEVER starts local Rust compilation: a missing
//! worker, refused delegation, or incomplete/missing v2 attestation fails the
//! command directly.

use std::fs;
use std::io;
use std::path::Path;

use super::super::attestation_v2::{self, SignedAttestationV2};
use super::super::{artifacts, control};
use super::{find_worker_strict, start_worktree, BuildMode};
use crate::core::SoldrError;

pub(crate) const REMOTE_ONLY_ENV: &str = "SOLDR_REMOTE_ONLY";
/// Wall-clock SLA ceiling for remote attestation (soldr#5479).
pub(crate) const REMOTE_ATTEST_SLA_MS: u64 = 120_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteLintArgsConfig {
    pub(crate) cleaned_args: Vec<String>,
    pub(crate) require_cross_dylint: bool,
    pub(crate) color_always: bool,
}

/// Pure wire-argument builder for remote-only lint sessions (soldr#5479).
///
/// Strips `--cross-dylint` whenever `#3787` proof covers cross-target Dylint
/// (`require_cross_dylint == false`) so the worker skips redundant cross-Dylint
/// passes.
pub(crate) fn build_remote_lint_args(cfg: &RemoteLintArgsConfig) -> Vec<String> {
    let mut remote_args: Vec<String> = cfg
        .cleaned_args
        .iter()
        .filter(|arg| cfg.require_cross_dylint || arg.as_str() != "--cross-dylint")
        .cloned()
        .collect();
    if remote_args.first().is_none_or(|arg| arg != "rust") {
        remote_args.insert(0, "rust".into());
    }
    if !remote_args.iter().any(|arg| arg == "--check") {
        remote_args.push("--check".into());
    }
    if cfg.require_cross_dylint && !remote_args.iter().any(|arg| arg == "--cross-dylint") {
        remote_args.push("--cross-dylint".into());
    }
    if cfg.color_always
        && !remote_args
            .iter()
            .any(|arg| arg == "--color" || arg.starts_with("--color="))
    {
        remote_args.push("--color=always".into());
    }
    remote_args
}

/// Emit a loud SLA breach warning when remote attestation exceeds 120s (soldr#5479).
pub(crate) fn sla_breach_warning(attestation_ms: u64, session_id: &str) -> Option<String> {
    if attestation_ms <= REMOTE_ATTEST_SLA_MS {
        return None;
    }
    let elapsed_secs = attestation_ms as f64 / 1000.0;
    let sla_secs = REMOTE_ATTEST_SLA_MS as f64 / 1000.0;
    let overage_secs = elapsed_secs - sla_secs;
    Some(format!(
        "WARNING [SLA BREACH forge-ci/soldr#5479]: remote-only lint session {session_id} \
         took {elapsed_secs:.2}s (exceeded {sla_secs:.0}s SLA by +{overage_secs:.2}s)! \
         File a P0 perf bug immediately."
    ))
}

pub(crate) fn remote_only_requested(flag: bool) -> bool {
    flag || crate::core::flag(REMOTE_ONLY_ENV)
}

/// Run `soldr lint` strictly on the remote worker with zero local compilation
/// fallback. Downloads both `attestation.json` and signed `attestation-v2.json`,
/// verifying completeness when `require_cross_dylint` is enabled.
pub(crate) async fn run_remote_only_lint(
    args: &[String],
    cache_enabled: bool,
    expected_targets: &[String],
    require_cross_dylint: bool,
) -> Result<i32, SoldrError> {
    run_remote_only_lint_with_evidence(args, cache_enabled, expected_targets, require_cross_dylint)
        .await
        .map(|(code, _)| code)
        .map_err(|error| {
            SoldrError::Other(format!(
                "{error}. To allow local lint, omit --remote-only and unset SOLDR_REMOTE_ONLY."
            ))
        })
}

pub(crate) async fn run_remote_only_lint_with_evidence(
    args: &[String],
    cache_enabled: bool,
    expected_targets: &[String],
    require_cross_dylint: bool,
) -> Result<(i32, Option<std::path::PathBuf>), SoldrError> {
    if !cache_enabled {
        return Err(SoldrError::Other(
            "lint --remote-only requires compiler caching to be enabled; refusing local fallback"
                .into(),
        ));
    }
    if crate::core::flag("CARGO_NET_OFFLINE") {
        return Err(SoldrError::Other(
            "lint --remote-only cannot run with CARGO_NET_OFFLINE=1; refusing local fallback"
                .into(),
        ));
    }

    let cleaned_args: Vec<String> = args
        .iter()
        .filter(|arg| arg.as_str() != "--remote-only")
        .cloned()
        .collect();
    let flags = match cleaned_args.split_first() {
        Some((suite, rest)) if suite == "rust" => rest,
        _ => cleaned_args.as_slice(),
    };
    let (client, root) = find_worker_strict(flags, BuildMode::Lint)
        .await
        .map_err(|err| {
            SoldrError::Other(format!(
                "lint --remote-only: no compatible remote worker available ({err}); refusing local Rust compilation"
            ))
        })?;

    let remote_args = build_remote_lint_args(&RemoteLintArgsConfig {
        cleaned_args,
        require_cross_dylint,
        color_always: crate::color_choice::stderr_enabled(),
    });

    let started = std::time::Instant::now();
    let session = start_worktree(&client, &root, None, &remote_args, BuildMode::Lint)
        .await
        .map_err(|err| {
            SoldrError::Other(format!(
                "lint --remote-only: failed to submit worktree session ({err}); refusing local Rust compilation"
            ))
        })?
        .ok_or_else(|| {
            SoldrError::Other(
                "lint --remote-only: could not snapshot worktree for remote worker; refusing local Rust compilation"
                    .into(),
            )
        })?;

    eprintln!("Forge CI remote-only lint session {}", session.id);
    let v1_path = root.join("target/attestation.json");
    let code = match client.finish_run(&session.id, &v1_path).await {
        Err(error) if control::terminal_blocked(&error) => return Ok((1, None)),
        Err(error) => {
            return Err(SoldrError::Other(format!(
                "lint --remote-only: remote session {} failed ({error}); refusing local Rust compilation",
                session.id
            )));
        }
        Ok(code) => code,
    };

    let attestation_ms = started.elapsed().as_millis() as u64;
    if let Some(warning) = sla_breach_warning(attestation_ms, &session.id) {
        eprintln!("{warning}");
    }
    crate::attestation_stats::write_explicit_client_receipt(
        &v1_path,
        &session.id,
        started,
        attestation_ms,
        false,
    );

    // Download signed v2 attestation alongside v1; fail closed if missing or incomplete.
    let v2_path = root.join("target/attestation-v2.json");
    download_v2_attestation(&client, &root, &session.id, &v2_path)
        .await
        .map_err(|err| {
            SoldrError::Other(format!(
                "lint --remote-only: missing signed attestation-v2.json ({err}); refusing incomplete remote result"
            ))
        })?;

    if code == 0 {
        validate_remote_only_result(&v2_path, &root, expected_targets, require_cross_dylint)
            .await?;
    }

    crate::exit_guard::mark_spoke();
    eprintln!("Forge CI lint attestation (v2): {}", v2_path.display());
    Ok((code, Some(v2_path)))
}

async fn download_v2_attestation(
    client: &super::super::Client,
    root: &Path,
    session: &str,
    dest: &Path,
) -> io::Result<()> {
    let staging = kernal_api::fs::TemporaryDirectory::new_in(root)?;
    let out = staging.path().join("artifacts");
    artifacts::download(client, session, &out, vec!["attestation-v2.json".into()]).await?;
    let downloaded = out.join("attestation-v2.json");
    if !downloaded.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "worker did not publish attestation-v2.json",
        ));
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::copy(&downloaded, dest)?;
    Ok(())
}

/// Fail closed when a remote-only run returns exit 0 with an incomplete or
/// tree-mismatched signed v2 attestation.
pub(crate) async fn validate_remote_only_result(
    v2_path: &Path,
    root: &Path,
    expected_targets: &[String],
    require_cross_dylint: bool,
) -> Result<(), SoldrError> {
    let bytes = fs::read(v2_path).map_err(|err| {
        SoldrError::Other(format!(
            "lint --remote-only: unreadable v2 attestation {}: {err}",
            v2_path.display()
        ))
    })?;
    let envelope: SignedAttestationV2 = serde_json::from_slice(&bytes).map_err(|err| {
        SoldrError::Other(format!(
            "lint --remote-only: malformed v2 attestation {}: {err}",
            v2_path.display()
        ))
    })?;
    if envelope.schema_version != attestation_v2::ATTESTATION_V2_SCHEMA {
        return Err(SoldrError::Other(format!(
            "lint --remote-only: unexpected v2 schema version {}",
            envelope.schema_version
        )));
    }
    // Verify the envelope's self-consistent signature and pinned key if configured.
    let expected_key = crate::core::EnvKey::SoldrRemoteWorkerPublicKey
        .var()
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| envelope.statement.signer.public_key_hex.clone());
    let local_tree = local_head_tree(root)
        .await
        .unwrap_or_else(|| envelope.statement.tree_id.clone());
    let policy = attestation_v2::VerificationPolicy {
        pinned_public_key_hex: expected_key,
        expected_tree_id: local_tree,
        expected_repository: None,
    };
    attestation_v2::verify_envelope(&envelope, &policy).map_err(|reason| {
        SoldrError::Other(format!(
            "lint --remote-only: v2 attestation verification failed: {reason}"
        ))
    })?;

    if !expected_targets.is_empty() {
        let host = crate::pyo3_detect::host_triple();
        let eval = attestation_v2::evaluate_rust_matrix_for_mode(
            &envelope.statement,
            expected_targets,
            host,
            require_cross_dylint,
        );
        if !eval.is_complete_pass() {
            return Err(SoldrError::Other(format!(
                "lint --remote-only: incomplete Rust matrix (require_cross_dylint={require_cross_dylint}, failed={:?}, skipped={:?}, missing={:?}, scope_mismatched={:?})",
                eval.failed, eval.skipped, eval.missing, eval.scope_mismatched
            )));
        }
    }
    Ok(())
}

async fn local_head_tree(root: &Path) -> Option<String> {
    crate::core::tools::git::Git::new(root)
        .clean_head_tree()
        .await
        .ok()
        .flatten()
        .map(|id| id.as_str().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_build::attestation_v2::{
        step_evidence_from_cargo, AttestationSigner, AttestationV2Statement, SignerIdentity,
        StepEvidence, StepStatus,
    };
    use std::collections::BTreeMap;

    #[test]
    fn validate_remote_only_rejects_incomplete_matrix_and_accepts_full_matrix() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let signer = AttestationSigner::from_seed([42u8; 32], Some("worker-1".into()));
        let host = crate::pyo3_detect::host_triple();
        let targets = vec![host.to_owned(), "aarch64-apple-darwin".to_owned()];

        let make_step = |tool: &str, target: &str| -> StepEvidence {
            let mut args = if tool == "clippy" {
                vec![
                    "clippy".into(),
                    "--workspace".into(),
                    "--all-targets".into(),
                ]
            } else {
                vec![
                    "dylint".into(),
                    "--all".into(),
                    "--".into(),
                    "--workspace".into(),
                    "--all-targets".into(),
                ]
            };
            if target != host {
                args.extend(["--target".into(), target.into()]);
            }
            if tool == "clippy" {
                args.extend(["--".into(), "-D".into(), "warnings".into()]);
            }
            step_evidence_from_cargo(
                &format!("{tool} --target {target}"),
                &args,
                host,
                StepStatus::Passed,
                Some(0),
                50,
                None,
            )
        };

        let full_steps = vec![
            make_step("clippy", host),
            make_step("dylint", host),
            make_step("clippy", "aarch64-apple-darwin"),
            make_step("dylint", "aarch64-apple-darwin"),
        ];
        let full_stmt = AttestationV2Statement {
            schema_version: 2,
            session: "a".repeat(32),
            repository: Some("forge-ci/soldr".into()),
            tree_id: "b".repeat(40),
            commit: None,
            base_commit: None,
            action: "lint".into(),
            args: vec!["rust".into(), "--check".into(), "--cross-dylint".into()],
            work_dir: None,
            exit_code: 0,
            command_exit_code: 0,
            steps: full_steps,
            signer: SignerIdentity {
                algorithm: "ed25519".into(),
                key_id: String::new(),
                public_key_hex: String::new(),
                worker: None,
            },
            os: "linux".into(),
            arch: "x86_64".into(),
            issued_at_unix_ms: 1_796_000_000_000,
            source: BTreeMap::new(),
        };
        let signed = signer.sign_statement(full_stmt.clone()).unwrap();
        let v2_file = tmp.path().join("attestation-v2.json");
        fs::write(&v2_file, serde_json::to_vec(&signed).unwrap()).unwrap();
        let rt = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        assert!(rt
            .block_on(validate_remote_only_result(
                &v2_file,
                tmp.path(),
                &targets,
                true
            ))
            .is_ok());

        // Drop one cross-dylint step -> must fail closed when cross-dylint is required.
        let mut incomplete = full_stmt;
        incomplete.steps.pop();
        let signed_bad = signer.sign_statement(incomplete).unwrap();
        fs::write(&v2_file, serde_json::to_vec(&signed_bad).unwrap()).unwrap();
        let err = rt
            .block_on(validate_remote_only_result(
                &v2_file,
                tmp.path(),
                &targets,
                true,
            ))
            .expect_err("incomplete matrix must fail");
        assert!(err.to_string().contains("incomplete"));
    }

    #[test]
    fn build_remote_lint_args_strips_cross_dylint_when_proof_covered() {
        let skipped = build_remote_lint_args(&RemoteLintArgsConfig {
            cleaned_args: vec!["rust".into(), "--cross-dylint".into()],
            require_cross_dylint: false,
            color_always: false,
        });
        assert_eq!(skipped, vec!["rust", "--check"]);

        let required = build_remote_lint_args(&RemoteLintArgsConfig {
            cleaned_args: vec!["rust".into()],
            require_cross_dylint: true,
            color_always: true,
        });
        assert_eq!(
            required,
            vec!["rust", "--check", "--cross-dylint", "--color=always"]
        );
    }

    fn orthogonal_batched_steps(host: &str) -> Vec<StepEvidence> {
        use crate::remote_build::attestation_v2::step_evidences_from_cargo;

        let invocations: [(&str, &[&str]); 4] = [
            (
                "clippy",
                &[
                    "clippy",
                    "--workspace",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                ],
            ),
            (
                "dylint",
                &["dylint", "--all", "--", "--workspace", "--lib", "--bins"],
            ),
            (
                "clippy --target linux-batch-platform",
                &[
                    "clippy",
                    "-p",
                    "soldr-platform",
                    "--lib",
                    "--target",
                    "aarch64-unknown-linux-gnu",
                    "--target",
                    "x86_64-unknown-linux-musl",
                    "--",
                    "-D",
                    "warnings",
                ],
            ),
            (
                "clippy --target aarch64-apple-darwin",
                &[
                    "clippy",
                    "--workspace",
                    "--lib",
                    "--bins",
                    "--target",
                    "aarch64-apple-darwin",
                    "--",
                    "-D",
                    "warnings",
                ],
            ),
        ];
        let mut steps = Vec::new();
        for (label, raw_args) in invocations {
            let args: Vec<String> = raw_args.iter().map(|s| (*s).to_owned()).collect();
            steps.extend(step_evidences_from_cargo(
                label,
                &args,
                host,
                StepStatus::Passed,
                Some(0),
                40,
                None,
            ));
        }
        steps
    }

    #[test]
    fn validate_remote_only_accepts_orthogonal_batched_matrix_and_skips_cross_dylint_on_proof() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let signer = AttestationSigner::from_seed([7u8; 32], Some("dell-1".into()));
        let host = "x86_64-unknown-linux-gnu";
        let targets = vec![
            host.to_owned(),
            "aarch64-unknown-linux-gnu".to_owned(),
            "x86_64-unknown-linux-musl".to_owned(),
            "aarch64-apple-darwin".to_owned(),
        ];

        let stmt = AttestationV2Statement {
            schema_version: 2,
            session: "c".repeat(32),
            repository: Some("forge-ci/soldr".into()),
            tree_id: "d".repeat(40),
            commit: None,
            base_commit: None,
            action: "lint".into(),
            args: vec!["rust".into(), "--check".into()],
            work_dir: None,
            exit_code: 0,
            command_exit_code: 0,
            steps: orthogonal_batched_steps(host),
            signer: SignerIdentity {
                algorithm: "ed25519".into(),
                key_id: String::new(),
                public_key_hex: String::new(),
                worker: None,
            },
            os: "linux".into(),
            arch: "x86_64".into(),
            issued_at_unix_ms: 1_796_000_000_000,
            source: BTreeMap::new(),
        };

        let signed = signer.sign_statement(stmt.clone()).unwrap();
        let v2_file = tmp.path().join("attestation-v2.json");
        fs::write(&v2_file, serde_json::to_vec(&signed).unwrap()).unwrap();

        // With #3787 cross-dylint skipped: passes if host matches linux-x64.
        if crate::pyo3_detect::host_triple() == host {
            let rt = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            assert!(rt
                .block_on(validate_remote_only_result(
                    &v2_file,
                    tmp.path(),
                    &targets,
                    false
                ))
                .is_ok());
            // Without cross-dylint skip, missing cross-dylint fails closed.
            assert!(rt
                .block_on(validate_remote_only_result(
                    &v2_file,
                    tmp.path(),
                    &targets,
                    true
                ))
                .is_err());

            // Missing one cross clippy target fails closed even when cross-dylint is skipped.
            let mut missing_clippy = stmt;
            missing_clippy
                .steps
                .retain(|s| s.target != "aarch64-apple-darwin");
            let signed_missing = signer.sign_statement(missing_clippy).unwrap();
            fs::write(&v2_file, serde_json::to_vec(&signed_missing).unwrap()).unwrap();
            assert!(rt
                .block_on(validate_remote_only_result(
                    &v2_file,
                    tmp.path(),
                    &targets,
                    false
                ))
                .is_err());
        }
    }

    #[test]
    fn sla_breach_warning_triggers_strictly_above_120s() {
        assert_eq!(sla_breach_warning(45_000, "sess1"), None);
        assert_eq!(sla_breach_warning(REMOTE_ATTEST_SLA_MS, "sess1"), None);
        let warning = sla_breach_warning(REMOTE_ATTEST_SLA_MS + 15_500, "sess1")
            .expect("must warn above 120s");
        assert!(warning.contains("SLA BREACH forge-ci/soldr#5479"));
        assert!(warning.contains("sess1"));
        assert!(warning.contains("135.50s"));
    }
}
