use super::*;
use crate::ci_test::model::{
    CiReceiptCommand, CiStageId, CiStageReport, CiTestStageGroup, CodegenBackendReceipt,
    ResolvedCodegenBackend, StageExecutionReceipt, ZccacheReceiptCounts,
    CI_STAGE_REPORT_SCHEMA_VERSION,
};
use crate::core::TargetSpec;
use serde_json::Value;

const SOLDR_CLI_JSON_CONTRACT_V1: &str =
    include_str!("../../../../contracts/soldr-cli-json.v1.json");

fn repo_contract_json() -> Value {
    serde_json::from_str(SOLDR_CLI_JSON_CONTRACT_V1)
        .expect("parse contracts/soldr-cli-json.v1.json")
}

fn value_matches_type_spec(value: &Value, spec: &str) -> bool {
    spec.split('|').any(|part| match part {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "string" => value.is_string(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        other => panic!("unknown contract type spec {other:?}"),
    })
}

fn assert_object_matches_required_fields(payload: &Value, required: &Value, context: &str) {
    let payload_obj = payload
        .as_object()
        .unwrap_or_else(|| panic!("{context}: payload must be a JSON object"));
    let req_obj = required
        .as_object()
        .unwrap_or_else(|| panic!("{context}: contract required_fields must be an object"));
    for (field, spec_val) in req_obj {
        let spec = spec_val
            .as_str()
            .unwrap_or_else(|| panic!("{context}.{field}: spec must be a string"));
        let actual = payload_obj
            .get(field)
            .unwrap_or_else(|| panic!("{context}: missing required field {field:?}"));
        assert!(
            value_matches_type_spec(actual, spec),
            "{context}.{field}: value {actual:?} does not match contract type {spec:?}"
        );
    }
}

#[test]
fn contract_enums_match_rust_ci_stage_and_codegen_enums() {
    let contract = repo_contract_json();
    let stage_ids: Vec<String> = CiStageId::ALL
        .iter()
        .map(|id| {
            serde_json::to_value(id)
                .unwrap()
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    let contract_stage_ids: Vec<String> = contract["enums"]["ci_stage_id"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(stage_ids, contract_stage_ids);

    let stage_groups: Vec<String> = CiTestStageGroup::ALL
        .iter()
        .map(|g| {
            serde_json::to_value(g)
                .unwrap()
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    let contract_stage_groups: Vec<String> = contract["enums"]["ci_stage_group"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(stage_groups, contract_stage_groups);

    let backends: Vec<String> = ResolvedCodegenBackend::ALL
        .iter()
        .map(|b| {
            serde_json::to_value(b)
                .unwrap()
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    let contract_backends: Vec<String> = contract["enums"]["codegen_backend"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(backends, contract_backends);
}

#[test]
fn version_output_matches_soldr_cli_json_contract() {
    let contract = repo_contract_json();
    let spec = &contract["commands"]["version"];
    let payload = serde_json::to_value(crate::cache::version_output()).expect("serialize version");
    assert_eq!(payload["schema_version"], spec["schema_version"]);
    assert_eq!(payload["command"], spec["command"]);
    assert_object_matches_required_fields(&payload, &spec["required_fields"], "version");
}

#[test]
fn status_output_matches_soldr_cli_json_contract() {
    let contract = repo_contract_json();
    let spec = &contract["commands"]["status"];
    let status = crate::cache::collect_status_output(true).expect("collect status output");
    let payload = serde_json::to_value(status).expect("serialize status");
    assert_eq!(payload["schema_version"], spec["schema_version"]);
    assert_eq!(payload["command"], spec["command"]);
    assert_object_matches_required_fields(&payload, &spec["required_fields"], "status");
}

#[test]
fn ci_stage_report_serialization_matches_contract_and_roundtrips() {
    let contract = repo_contract_json();
    let spec = &contract["commands"]["ci-test-receipt"];
    let report = CiStageReport {
        schema_version: CI_STAGE_REPORT_SCHEMA_VERSION,
        command: CiReceiptCommand::CiTest,
        stage_group: Some(CiTestStageGroup::Compile),
        host_triple: TargetSpec::from_stored("x86_64-unknown-linux-gnu"),
        target_triple: TargetSpec::from_stored("x86_64-unknown-linux-gnu"),
        exit_code: 0,
        total_duration_ms: 85_100,
        codegen: Some(CodegenBackendReceipt {
            backend: ResolvedCodegenBackend::Forge,
            plugin_sha256: Some(
                "41ef2efd4611e9d5844a9b1e95a383b9aae74a4efe00445ad32164007c7a465b".into(),
            ),
            host: Some(TargetSpec::from_stored("x86_64-unknown-linux-gnu")),
            rustc_commit: Some("20ddd01716a87c0fcf06ae4752d85a4abc15bcdf".into()),
            fallback_detail: None,
        }),
        zccache: ZccacheReceiptCounts {
            hits: 410,
            misses: 12,
            errors: 0,
            unknown: 0,
            context_not_found: 3,
        },
        duplicate_identities_count: 1,
        stages: vec![StageExecutionReceipt {
            stage_id: CiStageId::NextestCompile,
            stage_name: "nextest-compile".into(),
            duration_ms: 84_500,
            exit_code: 0,
            zccache: ZccacheReceiptCounts {
                hits: 410,
                misses: 12,
                errors: 0,
                unknown: 0,
                context_not_found: 0,
            },
        }],
    };
    let payload = serde_json::to_value(&report).expect("serialize CiStageReport");
    assert_eq!(payload["schema_version"], spec["schema_version"]);
    assert_eq!(payload["command"], spec["command"]);
    assert_object_matches_required_fields(&payload, &spec["required_fields"], "ci-test-receipt");
    assert_object_matches_required_fields(
        &payload["codegen"],
        &spec["nested"]["codegen"]["required_fields"],
        "ci-test-receipt.codegen",
    );
    assert_object_matches_required_fields(
        &payload["zccache"],
        &spec["nested"]["zccache"]["required_fields"],
        "ci-test-receipt.zccache",
    );
    assert_object_matches_required_fields(
        &payload["stages"][0],
        &spec["nested"]["stage"]["required_fields"],
        "ci-test-receipt.stages[0]",
    );

    let dir = kernal_api::fs::TemporaryDirectory::new().expect("temp dir");
    let receipt_file = dir.path().join("nested").join("ci-stage-report.json");
    write_ci_stage_report(&receipt_file, &report).expect("write receipt");
    let decoded: CiStageReport =
        serde_json::from_str(&std::fs::read_to_string(&receipt_file).expect("read receipt"))
            .expect("roundtrip decode CiStageReport");
    assert_eq!(decoded, report);
}

#[test]
fn resolve_codegen_receipt_handles_forge_pin_and_llvm_fallbacks() {
    let host = "x86_64-unknown-linux-gnu";
    let commit = "20ddd01716a87c0fcf06ae4752d85a4abc15bcdf";
    let forge = resolve_codegen_receipt(
        CodegenBackend::Auto,
        host,
        host,
        Some(commit),
        true,
        &crate::fetch::forge_index::PinSet::builtin(),
    );
    assert_eq!(forge.backend, ResolvedCodegenBackend::Forge);
    assert_eq!(
        forge.plugin_sha256.as_deref(),
        Some("41ef2efd4611e9d5844a9b1e95a383b9aae74a4efe00445ad32164007c7a465b")
    );
    assert_eq!(forge.fallback_detail, None);

    let explicit_llvm = resolve_codegen_receipt(
        CodegenBackend::Llvm,
        host,
        host,
        Some(commit),
        true,
        &crate::fetch::forge_index::PinSet::builtin(),
    );
    assert_eq!(explicit_llvm.backend, ResolvedCodegenBackend::Llvm);
    assert_eq!(explicit_llvm.plugin_sha256, None);
    assert_eq!(
        explicit_llvm.fallback_detail.as_deref(),
        Some("explicit selection")
    );

    let cross = resolve_codegen_receipt(
        CodegenBackend::Auto,
        host,
        "aarch64-unknown-linux-gnu",
        Some(commit),
        true,
        &crate::fetch::forge_index::PinSet::builtin(),
    );
    assert_eq!(cross.backend, ResolvedCodegenBackend::Llvm);
    assert!(cross
        .fallback_detail
        .as_deref()
        .unwrap_or("")
        .contains("unsupported Forge target"));
}

#[test]
fn count_context_not_found_reads_journal_jsonl_lines() {
    let journal = concat!(
        "{\"outcome\":\"hit\"}\n",
        "{\"outcome\":\"miss\",\"miss_reason\":\"context_not_found\"}\n",
        "{\"outcome\":\"miss\",\"miss_reason\":\"content_changed\"}\n",
        "{\"outcome\":\"miss\",\"miss_reason\":\"context_not_found\"}\n",
        "not-json\n",
    );
    assert_eq!(count_context_not_found_in_text(journal), 2);
}

#[test]
fn ci_stage_id_maps_prefixed_dylint_and_canonical_stages() {
    assert_eq!(
        CiStageId::from_stage_name("nextest-compile"),
        CiStageId::NextestCompile
    );
    assert_eq!(
        CiStageId::from_stage_name("dylint-library-soldr_dylints"),
        CiStageId::DylintLibrary
    );
    assert_eq!(
        CiStageId::from_stage_name("dylint-cook-soldr_dylints"),
        CiStageId::DylintCook
    );
    assert_eq!(
        CiStageId::from_stage_name("dylint-test-soldr_dylints"),
        CiStageId::DylintTest
    );
    assert_eq!(
        CiStageId::from_stage_name("unit-tests"),
        CiStageId::UnitTests
    );
    assert_eq!(CiStageId::from_stage_name("other"), CiStageId::Unknown);
}
