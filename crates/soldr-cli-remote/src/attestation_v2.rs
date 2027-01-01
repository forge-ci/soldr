//! Signed, worker-derived remote build attestation v2 (soldr#4490).
//!
//! Emits Ed25519-signed evidence binding:
//! - repository identity,
//! - the exact Git tree ID (`HEAD^{tree}`) derived by the worker from the
//!   materialized input blobs (never trusting a caller-supplied `base_commit`),
//! - signer and session identity, and
//! - per-step tool, target, arguments, and outcome (`passed`/`failed`/`skipped`/`missing`).
//!
//! Signing credentials live outside the build workload and are scrubbed from
//! every child environment before compilation begins.

use soldr_core::cargo_args::{BuiltinCargoVerb, CargoInvocation, CargoSubcommand};
use soldr_core::core::CommandEnvExt as _;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use kernal_api::crypto::ed25519::{self, SigningKey};
use kernal_api::hash::Sha256Hasher;
use serde::{Deserialize, Serialize};

use super::snapshot::relative_path;
use super::wire::Source;

pub const ATTESTATION_V2_SCHEMA: u32 = 2;
pub const ATTESTATION_V2_DOMAIN: &str = "soldr-remote-attestation-v2";
pub const ATTESTATION_KEY_ENV: &str = "SOLDR_REMOTE_ATTESTATION_KEY_FILE";
pub const STEP_REPORT_ENV: &str = "SOLDR_LINT_STEP_REPORT_PATH";

/// Canonical status of one planned or executed step in an attestation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Passed,
    Failed,
    Skipped,
    Missing,
}

/// Evidence for one command step executed (or skipped) during a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepEvidence {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<String>,
    pub label: String,
    pub tool: String,
    pub target: String,
    pub args: Vec<String>,
    pub status: StepStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Public identity of the worker key that signed an attestation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignerIdentity {
    pub algorithm: String,
    pub key_id: String,
    pub public_key_hex: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
}

/// Signed statement describing the exact inputs and per-step results executed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttestationV2Statement {
    pub schema_version: u32,
    pub session: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    /// Git SHA-1 tree object ID derived by the worker from the exact inputs it executed.
    pub tree_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
    pub action: String,
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_dir: Option<String>,
    pub exit_code: i32,
    pub command_exit_code: i32,
    pub steps: Vec<StepEvidence>,
    pub signer: SignerIdentity,
    pub os: String,
    pub arch: String,
    pub issued_at_unix_ms: u64,
    pub source: BTreeMap<String, String>,
}

/// Signed attestation v2 envelope written to `attestation-v2.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedAttestationV2 {
    pub schema_version: u32,
    pub domain: String,
    pub payload_canonical_json: String,
    pub payload_sha256: String,
    pub signature_hex: String,
    pub statement: AttestationV2Statement,
}

/// Worker-side Ed25519 signing handle kept outside build workloads.
pub struct AttestationSigner {
    seed: [u8; 32],
    worker: Option<String>,
}

impl Clone for AttestationSigner {
    fn clone(&self) -> Self {
        Self {
            seed: self.seed,
            worker: self.worker.clone(),
        }
    }
}

impl AttestationSigner {
    pub fn from_seed(seed: [u8; 32], worker: Option<String>) -> Self {
        Self { seed, worker }
    }

    /// Load a persistent 32-byte Ed25519 seed (raw 32 bytes or 64-char hex),
    /// creating one with mode `0600` when absent.
    pub fn load_or_create(path: &Path, worker: Option<String>) -> io::Result<Self> {
        match fs::read(path) {
            Ok(bytes) => return Ok(Self::from_seed(decode_seed(&bytes)?, worker)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let key = SigningKey::generate().map_err(io::Error::other)?;
        let seed = key.to_seed();
        let mut staging = kernal_api::fs::TemporaryFile::new_in(parent)?;
        crate::platform::fs::permissions::restore_mode(staging.path(), Some(0o600))?;
        staging.write_all(&seed)?;
        staging.as_file().sync_all()?;
        match staging.persist_noclobber(path) {
            Ok(_) => Ok(Self::from_seed(seed, worker)),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
                Ok(Self::from_seed(decode_seed(&fs::read(path)?)?, worker))
            }
            Err(error) => Err(error.error),
        }
    }

    pub fn public_key_bytes(&self) -> [u8; 32] {
        SigningKey::from_seed(&self.seed).public_key()
    }

    /// Sign an arbitrary domain-separated message with this worker's Ed25519 key.
    pub fn sign_raw(&self, message: &[u8]) -> [u8; 64] {
        SigningKey::from_seed(&self.seed).sign(message)
    }

    pub fn public_key_hex(&self) -> String {
        crate::core::hex_lower(&self.public_key_bytes())
    }

    pub fn key_id(&self) -> String {
        let digest = Sha256Hasher::digest(self.public_key_bytes()).to_hex();
        digest[..16].to_owned()
    }

    pub fn identity(&self) -> SignerIdentity {
        SignerIdentity {
            algorithm: "ed25519".to_owned(),
            key_id: self.key_id(),
            public_key_hex: self.public_key_hex(),
            worker: self.worker.clone(),
        }
    }

    pub fn sign_statement(
        &self,
        mut statement: AttestationV2Statement,
    ) -> io::Result<SignedAttestationV2> {
        statement.schema_version = ATTESTATION_V2_SCHEMA;
        statement.signer = self.identity();
        if statement.issued_at_unix_ms == 0 {
            statement.issued_at_unix_ms = current_unix_ms();
        }
        let payload_canonical_json = serde_json::to_string(&statement).map_err(io::Error::other)?;
        let payload_sha256 = Sha256Hasher::digest(payload_canonical_json.as_bytes()).to_hex();
        let signing_input = signing_message(&payload_canonical_json);
        let signature = SigningKey::from_seed(&self.seed).sign(&signing_input);
        Ok(SignedAttestationV2 {
            schema_version: ATTESTATION_V2_SCHEMA,
            domain: ATTESTATION_V2_DOMAIN.to_owned(),
            payload_canonical_json,
            payload_sha256,
            signature_hex: crate::core::hex_lower(&signature),
            statement,
        })
    }
}

/// Remove attestation signing credential env vars from build child processes.
pub fn scrub_signing_env(command: &mut std::process::Command) {
    command.env_remove_key(soldr_core::core::EnvKey::SoldrRemoteAttestationKeyFile);
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn signing_message(payload_canonical_json: &str) -> Vec<u8> {
    let mut message =
        Vec::with_capacity(ATTESTATION_V2_DOMAIN.len() + 1 + payload_canonical_json.len());
    message.extend_from_slice(ATTESTATION_V2_DOMAIN.as_bytes());
    message.push(0);
    message.extend_from_slice(payload_canonical_json.as_bytes());
    message
}

fn decode_seed(bytes: &[u8]) -> io::Result<[u8; 32]> {
    if bytes.len() == 32 {
        let mut seed = [0u8; 32];
        seed.copy_from_slice(bytes);
        return Ok(seed);
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        let trimmed = text.trim();
        if let Some(seed) = decode_hex_fixed::<32>(trimmed) {
            return Ok(seed);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "attestation signing key must be 32 raw bytes or 64 hex characters",
    ))
}

pub fn decode_hex_fixed<const N: usize>(hex: &str) -> Option<[u8; N]> {
    if hex.len() != N * 2 {
        return None;
    }
    let bytes = hex.as_bytes();
    let mut out = [0u8; N];
    for i in 0..N {
        let hi = char::from(bytes[i * 2]).to_digit(16)? as u8;
        let lo = char::from(bytes[i * 2 + 1]).to_digit(16)? as u8;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

/// Policy pinned by the verifier (e.g. `prooft` reading base policy).
#[derive(Debug, Clone)]
pub struct VerificationPolicy {
    pub pinned_public_key_hex: String,
    pub expected_tree_id: String,
    pub expected_repository: Option<String>,
}

/// Verify signature, payload integrity, pinned signer key, tree binding, and repo identity.
pub fn verify_envelope(
    envelope: &SignedAttestationV2,
    policy: &VerificationPolicy,
) -> Result<(), String> {
    if envelope.schema_version != ATTESTATION_V2_SCHEMA {
        return Err(format!(
            "unsupported attestation schema_version {} (expected {ATTESTATION_V2_SCHEMA})",
            envelope.schema_version
        ));
    }
    if envelope.domain != ATTESTATION_V2_DOMAIN {
        return Err(format!(
            "unexpected attestation domain {:?} (expected {ATTESTATION_V2_DOMAIN:?})",
            envelope.domain
        ));
    }
    let expected_key_hex = policy.pinned_public_key_hex.to_ascii_lowercase();
    let pubkey = decode_hex_fixed::<32>(&expected_key_hex)
        .ok_or_else(|| "pinned worker public key is not valid 64-char hex".to_owned())?;
    let signature = decode_hex_fixed::<64>(&envelope.signature_hex)
        .ok_or_else(|| "attestation signature is not valid 128-char hex".to_owned())?;

    let computed_sha = Sha256Hasher::digest(envelope.payload_canonical_json.as_bytes()).to_hex();
    if computed_sha != envelope.payload_sha256 {
        return Err("attestation payload_sha256 does not match payload_canonical_json".to_owned());
    }

    let signing_input = signing_message(&envelope.payload_canonical_json);
    ed25519::verify_strict(&pubkey, &signing_input, &signature).map_err(|_| {
        "Ed25519 signature verification failed against pinned worker key".to_owned()
    })?;

    let parsed: AttestationV2Statement = serde_json::from_str(&envelope.payload_canonical_json)
        .map_err(|err| format!("signed payload JSON is malformed: {err}"))?;
    if parsed != envelope.statement {
        return Err("outer attestation statement differs from signed payload".to_owned());
    }
    if parsed.schema_version != ATTESTATION_V2_SCHEMA {
        return Err(format!(
            "signed statement schema_version {} != {ATTESTATION_V2_SCHEMA}",
            parsed.schema_version
        ));
    }
    if parsed.signer.algorithm != "ed25519" {
        return Err(format!(
            "unsupported signer algorithm {:?}",
            parsed.signer.algorithm
        ));
    }
    if parsed.signer.public_key_hex.to_ascii_lowercase() != expected_key_hex {
        return Err(
            "signed statement signer public key does not match pinned policy key".to_owned(),
        );
    }
    let expected_key_id = &Sha256Hasher::digest(pubkey).to_hex()[..16];
    if parsed.signer.key_id != expected_key_id {
        return Err("signed statement key_id does not match pinned public key".to_owned());
    }
    if parsed.tree_id != policy.expected_tree_id {
        return Err(format!(
            "worker-derived tree_id {} does not match expected HEAD^{{tree}} {}",
            parsed.tree_id, policy.expected_tree_id
        ));
    }
    if let Some(expected_repo) = &policy.expected_repository {
        let actual_repo = parsed.repository.as_deref().unwrap_or("");
        if !actual_repo.eq_ignore_ascii_case(expected_repo) {
            return Err(format!(
                "attestation repository {actual_repo:?} does not match expected {expected_repo:?}"
            ));
        }
    }
    Ok(())
}

/// Gate-level evaluation result for the declared nine-target Rust lint matrix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatrixEvaluation {
    pub passed: Vec<String>,
    pub failed: Vec<String>,
    pub skipped: Vec<String>,
    pub missing: Vec<String>,
    pub scope_mismatched: Vec<String>,
}

impl MatrixEvaluation {
    pub fn is_complete_pass(&self) -> bool {
        self.failed.is_empty()
            && self.skipped.is_empty()
            && self.missing.is_empty()
            && self.scope_mismatched.is_empty()
            && !self.passed.is_empty()
    }
}

/// Evaluate per-step evidence against the required Clippy + Dylint matrix for
/// every declared target triple (exact parity with `ci/push_lint.py`).
pub fn evaluate_rust_matrix(
    statement: &AttestationV2Statement,
    declared_targets: &[String],
    host_triple: &str,
) -> MatrixEvaluation {
    evaluate_rust_matrix_for_mode(statement, declared_targets, host_triple, true)
}

/// Evaluate per-step evidence against the required Rust lint matrix.
///
/// When `require_cross_dylint` is `true`, every declared target must pass both
/// `clippy` and `dylint`. When `false` (`#3787` proof-covered cross-Dylint
/// skip), every declared target must pass `clippy` and `host_triple` must pass
/// `dylint`.
pub fn evaluate_rust_matrix_for_mode(
    statement: &AttestationV2Statement,
    declared_targets: &[String],
    host_triple: &str,
    require_cross_dylint: bool,
) -> MatrixEvaluation {
    let mut by_gate: BTreeMap<String, &StepEvidence> = BTreeMap::new();
    for step in &statement.steps {
        let gate = step
            .gate
            .clone()
            .unwrap_or_else(|| format!("rust/{}/{}", step.target, step.tool));
        by_gate.insert(gate, step);
    }

    let mut passed = Vec::new();
    let mut failed = Vec::new();
    let mut skipped = Vec::new();
    let mut missing = Vec::new();
    let mut scope_mismatched = Vec::new();

    let unique_targets: BTreeSet<&str> = declared_targets.iter().map(String::as_str).collect();
    for target in unique_targets {
        for tool in ["clippy", "dylint"] {
            if tool == "dylint" && !require_cross_dylint && target != host_triple {
                continue;
            }
            let gate = format!("rust/{target}/{tool}");
            let Some(step) = by_gate.get(&gate) else {
                missing.push(gate);
                continue;
            };
            match step.status {
                StepStatus::Passed => {
                    if step_matches_push_scope(step, tool, target, host_triple) {
                        passed.push(gate);
                    } else {
                        scope_mismatched.push(gate);
                    }
                }
                StepStatus::Failed => failed.push(gate),
                StepStatus::Skipped => skipped.push(gate),
                StepStatus::Missing => missing.push(gate),
            }
        }
    }

    MatrixEvaluation {
        passed,
        failed,
        skipped,
        missing,
        scope_mismatched,
    }
}

fn has_package_flag(inv: &CargoInvocation, pkg: &str) -> bool {
    inv.packages.packages.iter().any(|p| p == pkg)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OrthogonalTier {
    AllTargets,
    LibBins,
    PlatformOnly,
}

fn orthogonal_tier(target: &str, host_triple: &str) -> OrthogonalTier {
    use soldr_core::core::{Arch, Env, Os, TargetTriple};
    if target == host_triple {
        return OrthogonalTier::AllTargets;
    }
    let Ok(parsed) = TargetTriple::from_triple(target) else {
        return OrthogonalTier::AllTargets;
    };
    match (parsed.arch, parsed.os, parsed.env) {
        (Arch::X86_64, Os::Linux, Env::Gnu) | (Arch::X86_64, Os::Windows, Env::Msvc) => {
            OrthogonalTier::AllTargets
        }
        (Arch::Aarch64, Os::Linux, Env::Musl)
        | (Arch::Aarch64, Os::MacOs, Env::None | Env::Gnu | Env::Musl | Env::Msvc)
        | (Arch::X86_64, Os::Windows, Env::Gnu) => OrthogonalTier::LibBins,
        (Arch::Aarch64, Os::Linux, Env::Gnu)
        | (Arch::X86_64, Os::Linux, Env::Musl)
        | (Arch::X86_64, Os::MacOs, Env::None | Env::Gnu | Env::Musl | Env::Msvc)
        | (Arch::Aarch64, Os::Windows, Env::Msvc) => OrthogonalTier::PlatformOnly,
        (Arch::X86_64 | Arch::Aarch64, Os::Linux, Env::Msvc | Env::None)
        | (Arch::X86_64 | Arch::Aarch64, Os::Windows, Env::Musl | Env::None)
        | (Arch::Aarch64, Os::Windows, Env::Gnu) => OrthogonalTier::AllTargets,
    }
}

/// Verify that a recorded step's arguments match the `ci/push_lint.py` /
/// `ci/push_rust_lint.py` Clippy/Dylint scope contract (including orthogonal
/// Clippy scopes #4779, declarative `dylint_targets` #4776, and Linux batches).
pub fn step_matches_push_scope(
    step: &StepEvidence,
    tool: &str,
    target: &str,
    host_triple: &str,
) -> bool {
    if step.tool != tool || step.target != target || step.exit_code != Some(0) {
        return false;
    }
    let outer = CargoInvocation::parse(&step.args);
    let is_dylint = matches!(outer.subcommand, Some(CargoSubcommand::Dylint));
    let inner_cargo = if is_dylint {
        let inner_args = outer.passthrough_args(&step.args);
        let mut synthetic = Vec::with_capacity(inner_args.len() + 1);
        synthetic.push("check".to_owned());
        synthetic.extend_from_slice(inner_args);
        CargoInvocation::parse(&synthetic)
    } else {
        outer.clone()
    };
    let has_target_flag = outer
        .effective_targets()
        .iter()
        .any(|t| t.as_str() == target);
    let has_any_target_flag =
        outer.has_explicit_target_flag() || inner_cargo.has_explicit_target_flag();
    let target_ok = if target == host_triple {
        !has_any_target_flag || has_target_flag
    } else {
        has_target_flag
    };
    if !target_ok {
        return false;
    }
    let is_workspace = inner_cargo.packages.workspace;
    let has_all_targets = inner_cargo.target_kinds.all_targets();
    let has_lib_bins = inner_cargo.target_kinds.lib() && inner_cargo.target_kinds.bins();
    let has_platform_lib =
        has_package_flag(&inner_cargo, "soldr-platform") && inner_cargo.target_kinds.lib();
    let tier = orthogonal_tier(target, host_triple);
    match tool {
        "clippy" => {
            let passthrough = outer.passthrough_args(&step.args);
            let has_deny_warnings =
                passthrough.len() >= 2 && passthrough[0] == "-D" && passthrough[1] == "warnings";
            let separate = matches!(
                outer.subcommand,
                Some(CargoSubcommand::Builtin(BuiltinCargoVerb::Clippy))
            ) && step.args.first().map(String::as_str) == Some("clippy")
                && has_deny_warnings;
            // A combined pass always denies warnings, and `inner_cargo` is
            // the scope Clippy checked.
            if !separate && !soldr_core::cargo_args::dylint_runs_clippy(&step.args) {
                return false;
            }
            match tier {
                OrthogonalTier::AllTargets => is_workspace && has_all_targets,
                OrthogonalTier::LibBins => is_workspace && (has_all_targets || has_lib_bins),
                OrthogonalTier::PlatformOnly => {
                    (is_workspace && (has_all_targets || has_lib_bins)) || has_platform_lib
                }
            }
        }
        "dylint" => {
            let dylint_prefix =
                &step.args[..outer.passthrough_separator.unwrap_or(step.args.len())];
            if !is_dylint
                || step.args.first().map(String::as_str) != Some("dylint")
                || !dylint_prefix.iter().any(|a| a == "--all")
            {
                return false;
            }
            let kinds = &inner_cargo.target_kinds;
            let has_any_dylint_target = has_all_targets
                || kinds.lib()
                || kinds.bins()
                || kinds.tests()
                || kinds.examples()
                || kinds.benches();
            match tier {
                OrthogonalTier::AllTargets | OrthogonalTier::LibBins => {
                    is_workspace && has_any_dylint_target
                }
                OrthogonalTier::PlatformOnly => {
                    (is_workspace && has_any_dylint_target) || has_platform_lib
                }
            }
        }
        _ => false,
    }
}

/// Build per-target `StepEvidence` rows from a planned/executed Cargo lint step.
///
/// Multi-target batched steps (e.g. Linux `--target A --target B`) expand into
/// one `StepEvidence` row per covered target so every target gate is attested.
pub fn step_evidences_from_cargo(
    label: &str,
    args: &[String],
    host_triple: &str,
    status: StepStatus,
    exit_code: Option<i32>,
    duration_ms: u64,
    reason: Option<String>,
) -> Vec<StepEvidence> {
    let tool = soldr_core::cargo_args::first_cargo_subcommand(args)
        .unwrap_or("cargo")
        .to_owned();
    let parsed = CargoInvocation::parse(args);
    let mut targets: Vec<String> = Vec::new();
    for target in parsed.effective_targets() {
        let triple = target.triple();
        if !targets.iter().any(|existing| existing == &triple) {
            targets.push(triple);
        }
    }
    if targets.is_empty() {
        targets.push(host_triple.to_owned());
    }
    // A combined pass proves both of its gates.
    let mut tools = vec![tool];
    if soldr_core::cargo_args::dylint_runs_clippy(args) {
        tools.push("clippy".to_owned());
    }
    targets
        .iter()
        .flat_map(|target| tools.iter().map(move |tool| (target.clone(), tool.clone())))
        .map(|(target, tool)| {
            let gate = match tool.as_str() {
                "clippy" | "dylint" => Some(format!("rust/{target}/{tool}")),
                _ => None,
            };
            StepEvidence {
                gate,
                label: label.to_owned(),
                tool: tool.clone(),
                target,
                args: args.to_vec(),
                status,
                exit_code,
                duration_ms,
                reason: reason.clone(),
            }
        })
        .collect()
}

/// Build a single `StepEvidence` row from a planned/executed Cargo lint step.
pub fn step_evidence_from_cargo(
    label: &str,
    args: &[String],
    host_triple: &str,
    status: StepStatus,
    exit_code: Option<i32>,
    duration_ms: u64,
    reason: Option<String>,
) -> StepEvidence {
    step_evidences_from_cargo(
        label,
        args,
        host_triple,
        status,
        exit_code,
        duration_ms,
        reason,
    )
    .into_iter()
    .next()
    .expect("step_evidences_from_cargo always emits at least one row")
}

/// Persist per-step lint evidence when `SOLDR_LINT_STEP_REPORT_PATH` is set.
pub fn write_step_report_if_requested(steps: &[StepEvidence]) -> io::Result<()> {
    let Some(path) = soldr_core::core::EnvKey::SoldrLintStepReportPath
        .get_os()
        .filter(|v| !v.is_empty())
    else {
        return Ok(());
    };
    let path = Path::new(&path);
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(steps).map_err(io::Error::other)?;
    let mut staging = kernal_api::fs::TemporaryFile::new_in(
        path.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new(".")),
    )?;
    staging.write_all(&bytes)?;
    staging.persist(path).map_err(|err| err.error)?;
    Ok(())
}

/// Read per-step lint evidence produced by a worker child invocation.
pub fn read_step_report(path: &Path) -> io::Result<Vec<StepEvidence>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// Inputs for signing and atomically publishing `output/attestation-v2.json`.
pub struct PublishV2Input<'a> {
    pub id: &'a str,
    pub blobs_dir: &'a Path,
    pub output_dir: &'a Path,
    pub step_report_path: &'a Path,
    pub request: &'a super::wire::Start,
    pub repository: Option<String>,
    pub action: &'a str,
    pub result_code: i32,
    pub command_exit_code: i32,
    pub command_ms: u64,
}

/// Compute worker-derived Git tree ID, assemble per-step evidence, sign with
/// `signer`, and atomically publish `attestation-v2.json` under `output_dir`.
/// Returns the derived 40-char Git tree ID.
pub fn publish_signed_v2(
    signer: &AttestationSigner,
    input: &PublishV2Input<'_>,
) -> io::Result<String> {
    let tree_id = compute_git_tree_id_from_store(input.blobs_dir, &input.request.files)?;
    let mut steps = read_step_report(input.step_report_path)?;
    if steps.is_empty() {
        let host = crate::platform::host::facts::triple().to_owned();
        steps.push(StepEvidence {
            gate: None,
            label: input.action.to_owned(),
            tool: input.action.to_owned(),
            target: host,
            args: input.request.args.clone(),
            status: if input.command_exit_code == 0 {
                StepStatus::Passed
            } else {
                StepStatus::Failed
            },
            exit_code: Some(input.command_exit_code),
            duration_ms: input.command_ms,
            reason: None,
        });
    }
    let statement = AttestationV2Statement {
        schema_version: ATTESTATION_V2_SCHEMA,
        session: input.id.to_owned(),
        repository: input.repository.clone(),
        tree_id: tree_id.clone(),
        commit: (!input.request.working_tree).then(|| input.request.commit.clone()),
        base_commit: (input.request.working_tree && !input.request.commit.is_empty())
            .then(|| input.request.commit.clone()),
        action: input.action.to_owned(),
        args: input.request.args.clone(),
        work_dir: input.request.work_dir.clone(),
        exit_code: input.result_code,
        command_exit_code: input.command_exit_code,
        steps,
        signer: signer.identity(),
        os: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        issued_at_unix_ms: current_unix_ms(),
        source: input
            .request
            .files
            .iter()
            .map(|file| (file.path.clone(), file.digest.clone()))
            .collect(),
    };
    let envelope = signer.sign_statement(statement)?;
    let encoded = serde_json::to_vec_pretty(&envelope).map_err(io::Error::other)?;
    let mut staging = kernal_api::fs::TemporaryFile::new_in(input.output_dir)?;
    staging.write_all(&encoded)?;
    staging
        .persist(input.output_dir.join("attestation-v2.json"))
        .map_err(|err| err.error)?;
    Ok(tree_id)
}

/// Compute the exact Git SHA-1 tree ID (`HEAD^{tree}`) from the worker's
/// content-addressed blob directory and the session's `Source` list.
pub fn compute_git_tree_id_from_store(blobs_dir: &Path, files: &[Source]) -> io::Result<String> {
    let mut root = TreeNode::default();
    for file in files {
        let rel = relative_path(&file.path)?;
        let blob_bytes = fs::read(blobs_dir.join(&file.digest))?;
        let oid = git_blob_oid(&blob_bytes);
        let mode = if file.symlink {
            "120000"
        } else if file.executable {
            "100755"
        } else {
            "100644"
        };
        let parts: Vec<&str> = rel
            .components()
            .map(|c| {
                c.as_os_str()
                    .to_str()
                    .ok_or_else(|| io::Error::other("non-UTF-8 source path"))
            })
            .collect::<io::Result<_>>()?;
        root.insert(&parts, mode, oid)?;
    }
    Ok(crate::core::hex_lower(&root.hash()))
}

/// Compute the exact Git SHA-1 tree ID from an in-memory map of `(path, mode, bytes)`.
#[cfg(test)]
pub fn compute_git_tree_id_in_memory(files: &[(&str, &str, &[u8])]) -> io::Result<String> {
    let mut root = TreeNode::default();
    for (path, mode, data) in files {
        let rel = relative_path(path)?;
        let oid = git_blob_oid(data);
        let parts: Vec<&str> = rel
            .components()
            .map(|c| {
                c.as_os_str()
                    .to_str()
                    .ok_or_else(|| io::Error::other("non-UTF-8 source path"))
            })
            .collect::<io::Result<_>>()?;
        root.insert(&parts, mode, oid)?;
    }
    Ok(crate::core::hex_lower(&root.hash()))
}

#[derive(Default)]
struct TreeNode {
    files: BTreeMap<String, (&'static str, [u8; 20])>,
    dirs: BTreeMap<String, TreeNode>,
}

impl TreeNode {
    fn insert(&mut self, parts: &[&str], mode: &str, oid: [u8; 20]) -> io::Result<()> {
        let (first, rest) = parts
            .split_first()
            .ok_or_else(|| io::Error::other("empty path in Git tree"))?;
        if rest.is_empty() {
            let static_mode = match mode {
                "100644" => "100644",
                "100755" => "100755",
                "120000" => "120000",
                other => return Err(io::Error::other(format!("unsupported Git mode {other}"))),
            };
            self.files.insert((*first).to_owned(), (static_mode, oid));
        } else {
            self.dirs
                .entry((*first).to_owned())
                .or_default()
                .insert(rest, mode, oid)?;
        }
        Ok(())
    }

    fn hash(&self) -> [u8; 20] {
        // Git sorts tree entries as if directories have a trailing '/'.
        let mut entries: Vec<(String, bool, &'static str, [u8; 20])> =
            Vec::with_capacity(self.files.len() + self.dirs.len());
        for (name, &(mode, oid)) in &self.files {
            entries.push((name.clone(), false, mode, oid));
        }
        for (name, sub) in &self.dirs {
            entries.push((name.clone(), true, "40000", sub.hash()));
        }
        entries.sort_by(|a, b| git_tree_entry_cmp(&a.0, a.1, &b.0, b.1));

        let mut payload = Vec::new();
        for (name, _, mode, oid) in entries {
            payload.extend_from_slice(mode.as_bytes());
            payload.push(b' ');
            payload.extend_from_slice(name.as_bytes());
            payload.push(0);
            payload.extend_from_slice(&oid);
        }
        let header = format!("tree {}\0", payload.len());
        let mut object = Vec::with_capacity(header.len() + payload.len());
        object.extend_from_slice(header.as_bytes());
        object.extend_from_slice(&payload);
        sha1_digest(&object)
    }
}

fn git_tree_entry_cmp(a: &str, a_is_dir: bool, b: &str, b_is_dir: bool) -> std::cmp::Ordering {
    let a_bytes = a.as_bytes();
    let b_bytes = b.as_bytes();
    let min_len = a_bytes.len().min(b_bytes.len());
    for i in 0..min_len {
        if a_bytes[i] != b_bytes[i] {
            return a_bytes[i].cmp(&b_bytes[i]);
        }
    }
    let a_next = if a_bytes.len() > min_len {
        a_bytes[min_len]
    } else if a_is_dir {
        b'/'
    } else {
        0
    };
    let b_next = if b_bytes.len() > min_len {
        b_bytes[min_len]
    } else if b_is_dir {
        b'/'
    } else {
        0
    };
    a_next.cmp(&b_next)
}

fn git_blob_oid(content: &[u8]) -> [u8; 20] {
    let header = format!("blob {}\0", content.len());
    let mut object = Vec::with_capacity(header.len() + content.len());
    object.extend_from_slice(header.as_bytes());
    object.extend_from_slice(content);
    sha1_digest(&object)
}

/// Pure-Rust FIPS 180-4 / RFC 3174 SHA-1 used exclusively for Git tree/blob OID
/// derivation (`HEAD^{tree}` compatibility). Signature security relies on
/// Ed25519 + SHA-256.
pub fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in padded.as_chunks::<64>().0 {
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*word);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDCu32),
                _ => (b ^ c ^ d, 0xCA62_C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// CLI verification entrypoint for `soldr remote verify-attestation`.
pub fn verify_attestation_cli(
    file: &Path,
    public_key: &str,
    tree: &str,
    repo: Option<&str>,
    require_targets: &[String],
    host: Option<&str>,
) -> io::Result<i32> {
    let bytes = fs::read(file)?;
    let envelope: SignedAttestationV2 = serde_json::from_slice(&bytes)
        .map_err(|err| io::Error::other(format!("invalid v2 JSON: {err}")))?;
    let policy = VerificationPolicy {
        pinned_public_key_hex: public_key.to_owned(),
        expected_tree_id: tree.to_owned(),
        expected_repository: repo.map(str::to_owned),
    };
    if let Err(reason) = verify_envelope(&envelope, &policy) {
        eprintln!("soldr remote verify-attestation: FAILED: {reason}");
        return Ok(1);
    }
    if !require_targets.is_empty() {
        let host_triple = match host {
            Some(h) => h.to_owned(),
            None => crate::core::TargetTriple::host()
                .map_err(io::Error::other)?
                .triple(),
        };
        let eval = evaluate_rust_matrix(&envelope.statement, require_targets, &host_triple);
        if !eval.is_complete_pass() {
            eprintln!(
                "soldr remote verify-attestation: matrix incomplete: {}",
                serde_json::to_string(&eval).map_err(io::Error::other)?
            );
            return Ok(1);
        }
    }
    println!(
        "{}",
        serde_json::to_string(&serde_json::json!({
            "verified": true,
            "schema_version": envelope.schema_version,
            "session": envelope.statement.session,
            "tree_id": envelope.statement.tree_id,
            "signer_key_id": envelope.statement.signer.key_id,
            "step_count": envelope.statement.steps.len(),
        }))
        .map_err(io::Error::other)?
    );
    Ok(0)
}

#[cfg(test)]
#[path = "attestation_v2_tests.rs"]
mod tests;
