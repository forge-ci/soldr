//! Plan rendering and typed `CiStageReport` / `CodegenBackendReceipt` emission
//! for `soldr ci-test` (#5753, #5748).

use super::execute_report::{
    format_duplicate_warning, summarize_compiler_report, write_compiler_run_report,
    CacheOutcomeCounts, CompilerRunReport,
};
use super::model::{
    CiReceiptCommand, CiStageId, CiStageReport, CiTestPlan, CodegenBackendReceipt, OutputFormat,
    ResolvedCodegenBackend, StageExecutionReceipt, ZccacheReceiptCounts,
    CI_STAGE_REPORT_SCHEMA_VERSION,
};
use crate::core::{CodegenBackend, EnvKey, SoldrError, SoldrPaths, TargetSpec, TargetTriple};
use crate::fetch::forge_index::PinSet;
use crate::platform::sync::Mutex;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

pub(super) fn render(plan: &CiTestPlan, format: OutputFormat) -> Result<(), SoldrError> {
    match format {
        OutputFormat::Json => println!(
            "{}",
            serde_json::to_string_pretty(plan).map_err(|error| {
                SoldrError::InvalidConfiguration {
                    message: format!("soldr ci-test: could not encode plan JSON: {error}"),
                }
            })?
        ),
        OutputFormat::Human => {
            println!("soldr ci-test plan v{}", plan.schema_version);
            println!("  workspace: {}", plan.workspace_root);
            println!("  host: {}", plan.host_triple);
            println!("  target: {}", plan.target_triple);
            if let Some(stage) = plan.stage {
                println!("  stage: {}", stage.as_str());
            }
            if plan.skip_attested_lint {
                println!("  skip-attested-lint: true");
            }
            if let Some(archive) = &plan.archive_file {
                println!("  compile-only archive: {archive}");
            }
            println!(
                "  integration-test link targets: {} (warn above {})",
                plan.test_target_count, plan.test_target_warn_threshold
            );
            println!("  nextest admission: {}", plan.test_admission.summary());
            if let Some(warning) = &plan.test_admission.warning {
                println!("  nextest admission warning: {warning}");
            }
            println!("  domains:");
            for domain in &plan.domains {
                println!(
                    "    {} ({}) {} -> {} [{}]",
                    domain.id,
                    domain.family,
                    domain.toolchain,
                    domain.target_directory,
                    domain.profile
                );
            }
            println!("  stages:");
            for stage in &plan.stages {
                println!("    {}: {}", stage.name, stage.command.join(" "));
            }
            for step in &plan.subsumed_steps {
                println!("  {}: {}", step.name, step.subsumed_by);
            }
        }
    }
    Ok(())
}

/// Log compiler-unit summary on `StageCommandFactory` drop.
pub(super) fn log_compiler_run_summary(report_path: &Path) {
    let Ok(report) = summarize_compiler_report(report_path) else {
        eprintln!(
            "soldr ci-test: compiler-unit report has no compiler events (all units may be Fresh): {}",
            report_path.display()
        );
        return;
    };
    let summary_path = report_path.with_extension("summary.json");
    if let Err(error) = write_compiler_run_report(&summary_path, &report) {
        eprintln!(
            "warning: soldr ci-test: could not write compiler-unit summary {}: {error}",
            summary_path.display()
        );
    }
    eprintln!(
        "soldr ci-test: compiler-unit report: {} executions, {} identities, {} duplicate executions; {}",
        report.compiler_executions,
        report.unique_identities,
        report.duplicate_executions,
        summary_path.display()
    );
    if report.duplicate_executions != 0 {
        for duplicate in &report.duplicates {
            eprintln!("{}", format_duplicate_warning(duplicate));
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RecordedStage {
    pub(super) stage_name: String,
    pub(super) duration_ms: u64,
    pub(super) exit_code: i32,
}

#[derive(Debug, Default)]
pub(super) struct ReceiptCollector {
    stages: Vec<RecordedStage>,
}

impl ReceiptCollector {
    pub(super) fn record(&mut self, stage_name: &str, duration_ms: u64, exit_code: i32) {
        self.stages.push(RecordedStage {
            stage_name: stage_name.to_string(),
            duration_ms,
            exit_code,
        });
    }

    pub(super) fn snapshot(&self) -> Vec<RecordedStage> {
        self.stages.clone()
    }
}

/// Pure codegen receipt resolver mirroring `crate::codegen::configure` without
/// performing network downloads.
pub(super) fn resolve_codegen_receipt(
    mode: CodegenBackend,
    host: &str,
    target: &str,
    rustc_commit: Option<&str>,
    cache_enabled: bool,
    pins: &PinSet,
) -> CodegenBackendReceipt {
    let llvm = |detail: String| CodegenBackendReceipt {
        backend: ResolvedCodegenBackend::Llvm,
        plugin_sha256: None,
        host: Some(TargetSpec::from_stored(host)),
        rustc_commit: rustc_commit.map(str::to_string),
        fallback_detail: Some(detail),
    };
    if mode == CodegenBackend::Llvm {
        return llvm("explicit selection".into());
    }
    if !cache_enabled {
        return llvm("requires the managed Soldr rustc wrapper".into());
    }
    if target != host {
        return llvm(format!("unsupported Forge target {target} on {host}"));
    }
    match TargetTriple::from_triple(host) {
        Ok(TargetTriple::X86_64_UNKNOWN_LINUX_GNU | TargetTriple::AARCH64_UNKNOWN_LINUX_GNU) => {}
        Ok(TargetTriple::AARCH64_APPLE_DARWIN) if mode == CodegenBackend::Forge => {}
        Ok(TargetTriple::AARCH64_APPLE_DARWIN) => {
            return llvm(format!(
                "Forge on {host} is opt-in; set SOLDR_CODEGEN_BACKEND=forge"
            ));
        }
        Ok(TargetTriple::X86_64_PC_WINDOWS_MSVC) => {
            return llvm(format!("Forge marks {host} experimental upstream"));
        }
        _ => return llvm(format!("no Forge plugin for {host}")),
    }
    let Some(commit) = rustc_commit else {
        return llvm(format!("unknown rustc commit on {host}"));
    };
    let Some(digest) = pins
        .find(host, commit)
        .map(|pin| pin.plugin.to_ascii_lowercase())
    else {
        return llvm(format!(
            "no catalogued Forge plugin for rustc {commit} on {host}"
        ));
    };
    CodegenBackendReceipt {
        backend: ResolvedCodegenBackend::Forge,
        plugin_sha256: Some(digest),
        host: Some(TargetSpec::from_stored(host)),
        rustc_commit: Some(commit.to_string()),
        fallback_detail: None,
    }
}

async fn probe_codegen_receipt(plan: &CiTestPlan, cache_enabled: bool) -> CodegenBackendReceipt {
    let mode = EnvKey::SoldrCodegenBackend
        .var()
        .ok()
        .and_then(|raw| CodegenBackend::parse(&raw))
        .unwrap_or(CodegenBackend::Auto);
    let host = plan.host_triple.as_str();
    let target = plan.target_triple.as_str();
    let rustc_commit =
        crate::core::tools::rustc::Rustc::with_options(crate::core::tools::rustc::RustcOptions {
            deadline: crate::core::tools::rustc::RustcDeadline::Custom(Duration::from_secs(10)),
            ..crate::core::tools::rustc::RustcOptions::default()
        })
        .verbose_version()
        .await
        .ok()
        .and_then(|info| info.commit_hash);
    // A refused lock fails the build itself; the receipt only reports what
    // that build would use, so it falls back to the built-in pins here.
    let pins = std::env::current_dir()
        .ok()
        .and_then(|dir| crate::codegen::pin_set(&dir).ok())
        .unwrap_or_else(PinSet::builtin);
    resolve_codegen_receipt(
        mode,
        host,
        target,
        rustc_commit.as_deref(),
        cache_enabled,
        &pins,
    )
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
enum JournalMissReason {
    #[serde(rename = "context_not_found")]
    ContextNotFound,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct JournalLineProbe {
    #[serde(default)]
    miss_reason: Option<JournalMissReason>,
}

pub(super) fn count_context_not_found_in_text(text: &str) -> u64 {
    text.lines()
        .filter_map(|line| serde_json::from_str::<JournalLineProbe>(line).ok())
        .filter(|row| row.miss_reason == Some(JournalMissReason::ContextNotFound))
        .count() as u64
}

fn count_context_not_found() -> u64 {
    let Ok(paths) = SoldrPaths::new() else {
        return 0;
    };
    let Ok(session_dir) = crate::zccache::session_cache_dir(&paths) else {
        return 0;
    };
    let journal_path = crate::cache_lib::session_journal_path(&session_dir);
    let Ok(text) = std::fs::read_to_string(journal_path) else {
        return 0;
    };
    count_context_not_found_in_text(&text)
}

fn to_zccache_counts(counts: CacheOutcomeCounts, context_not_found: u64) -> ZccacheReceiptCounts {
    ZccacheReceiptCounts {
        hits: counts.hits as u64,
        misses: counts.misses as u64,
        errors: counts.errors as u64,
        unknown: counts.unknown as u64,
        context_not_found,
    }
}

pub(super) fn build_ci_stage_report(
    plan: &CiTestPlan,
    recorded_stages: &[RecordedStage],
    compiler_report: Option<&CompilerRunReport>,
    context_not_found: u64,
    total_duration_ms: u64,
    exit_code: i32,
    codegen: Option<CodegenBackendReceipt>,
) -> CiStageReport {
    let empty_stage_map: BTreeMap<String, CacheOutcomeCounts> = BTreeMap::new();
    let stage_map = compiler_report
        .map(|report| &report.stage_cache_outcomes)
        .unwrap_or(&empty_stage_map);
    let stages = recorded_stages
        .iter()
        .map(|stage| {
            let counts = stage_map
                .get(&stage.stage_name)
                .copied()
                .unwrap_or_default();
            StageExecutionReceipt {
                stage_id: CiStageId::from_stage_name(&stage.stage_name),
                stage_name: stage.stage_name.clone(),
                duration_ms: stage.duration_ms,
                exit_code: stage.exit_code,
                zccache: to_zccache_counts(counts, 0),
            }
        })
        .collect();
    let total_counts = compiler_report
        .map(|report| report.cache_outcomes)
        .unwrap_or_default();
    let duplicate_identities_count = compiler_report
        .map(|report| report.duplicates.len() as u64)
        .unwrap_or(0);
    CiStageReport {
        schema_version: CI_STAGE_REPORT_SCHEMA_VERSION,
        command: CiReceiptCommand::CiTest,
        stage_group: plan.stage,
        host_triple: plan.host_triple.clone(),
        target_triple: plan.target_triple.clone(),
        exit_code,
        total_duration_ms,
        codegen,
        zccache: to_zccache_counts(total_counts, context_not_found),
        duplicate_identities_count,
        stages,
    }
}

pub(super) fn write_ci_stage_report(path: &Path, report: &CiStageReport) -> Result<(), SoldrError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut bytes =
        serde_json::to_vec_pretty(report).map_err(|error| SoldrError::InvalidConfiguration {
            message: format!("soldr ci-test: could not encode receipt JSON: {error}"),
        })?;
    bytes.push(b'\n');
    std::fs::write(path, bytes)?;
    Ok(())
}

pub(super) async fn finalize_and_write_receipt(
    receipt_path: &Path,
    plan: &CiTestPlan,
    compiler_report_path: &Path,
    collector: &Mutex<ReceiptCollector>,
    total_elapsed: Duration,
    exit_code: i32,
    cache_enabled: bool,
) -> Result<(), SoldrError> {
    let recorded = collector.lock().snapshot();
    let compiler_report = summarize_compiler_report(compiler_report_path).ok();
    let context_not_found = count_context_not_found();
    let codegen = Some(probe_codegen_receipt(plan, cache_enabled).await);
    let report = build_ci_stage_report(
        plan,
        &recorded,
        compiler_report.as_ref(),
        context_not_found,
        total_elapsed.as_millis() as u64,
        exit_code,
        codegen,
    );
    write_ci_stage_report(receipt_path, &report)?;
    eprintln!(
        "soldr ci-test: typed stage receipt written to {}",
        receipt_path.display()
    );
    Ok(())
}

#[cfg(test)]
#[path = "render_tests.rs"]
mod tests;
