use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub(super) fn summarize_compiler_report(
    path: &std::path::Path,
) -> std::io::Result<CompilerRunReport> {
    let contents = std::fs::read_to_string(path)?;
    let mut groups: BTreeMap<String, Vec<CompilerEvent>> = BTreeMap::new();
    let mut total_cache_outcomes = CacheOutcomeCounts::default();
    let mut stage_cache_outcomes: BTreeMap<String, CacheOutcomeCounts> = BTreeMap::new();
    for line in contents.lines() {
        if let Ok(event) = serde_json::from_str::<CompilerEvent>(line) {
            total_cache_outcomes.record(event.cache_outcome);
            if let Some(stage_name) = event.stage.as_deref() {
                stage_cache_outcomes
                    .entry(stage_name.to_string())
                    .or_default()
                    .record(event.cache_outcome);
            }
            groups
                .entry(event.identity.digest.clone())
                .or_default()
                .push(event);
        }
    }
    let compiler_executions = groups.values().map(Vec::len).sum();
    let duplicates: Vec<DuplicateCompilerIdentity> = groups
        .values()
        .filter(|events| events.len() > 1)
        .map(|events| {
            let mut cache_outcomes = CacheOutcomeCounts::default();
            let mut stage_cache_outcomes: BTreeMap<String, CacheOutcomeCounts> = BTreeMap::new();
            for event in events {
                cache_outcomes.record(event.cache_outcome);
                let stage_name = event.stage.as_deref().unwrap_or("unknown");
                stage_cache_outcomes
                    .entry(stage_name.to_string())
                    .or_default()
                    .record(event.cache_outcome);
            }
            DuplicateCompilerIdentity {
                identity: events[0].identity.clone(),
                executions: events.len(),
                stages: events
                    .iter()
                    .filter_map(|event| event.stage.clone())
                    .collect(),
                cache_outcomes,
                stage_cache_outcomes,
            }
        })
        .collect();
    let duplicate_executions = duplicates
        .iter()
        .map(|duplicate| duplicate.executions.saturating_sub(1))
        .sum();
    Ok(CompilerRunReport {
        schema_version: 1,
        compiler_executions,
        unique_identities: groups.len(),
        duplicate_executions,
        cache_outcomes: total_cache_outcomes,
        stage_cache_outcomes,
        duplicates,
    })
}

pub(super) fn format_duplicate_warning(duplicate: &DuplicateCompilerIdentity) -> String {
    let stage_breakdown = duplicate
        .stage_cache_outcomes
        .iter()
        .map(|(stage, counts)| format!("{stage}({})", counts.format_brief()))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "warning: soldr ci-test: duplicate compiler identity {} executed {} times [cache: {}; stages: {}]: {}",
        duplicate.identity.digest,
        duplicate.executions,
        duplicate.cache_outcomes.format_brief(),
        stage_breakdown,
        serde_json::to_string(&duplicate.identity).unwrap_or_default()
    )
}

pub(super) fn write_compiler_run_report(
    path: &std::path::Path,
    report: &CompilerRunReport,
) -> std::io::Result<()> {
    let json = serde_json::to_vec_pretty(report).map_err(std::io::Error::other)?;
    std::fs::write(path, json)
}

/// Cache-outcome tallies mirroring `zccache_embedded::encode_cache_outcome`
/// (`1 = hit`, `2 = miss`, `3 = error`; anything else or absent = `unknown`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub(super) struct CacheOutcomeCounts {
    pub(super) hits: usize,
    pub(super) misses: usize,
    pub(super) errors: usize,
    pub(super) unknown: usize,
}

impl CacheOutcomeCounts {
    fn record(&mut self, outcome: Option<i32>) {
        match outcome {
            Some(1) => self.hits += 1,
            Some(2) => self.misses += 1,
            Some(3) => self.errors += 1,
            _ => self.unknown += 1,
        }
    }

    fn format_brief(&self) -> String {
        let mut parts = vec![
            format!("hits={}", self.hits),
            format!("misses={}", self.misses),
        ];
        if self.errors > 0 {
            parts.push(format!("errors={}", self.errors));
        }
        if self.unknown > 0 {
            parts.push(format!("unknown={}", self.unknown));
        }
        parts.join(", ")
    }
}

#[derive(Debug, Serialize)]
pub(super) struct CompilerRunReport {
    pub(super) schema_version: u32,
    pub(super) compiler_executions: usize,
    pub(super) unique_identities: usize,
    pub(super) duplicate_executions: usize,
    pub(super) cache_outcomes: CacheOutcomeCounts,
    pub(super) stage_cache_outcomes: BTreeMap<String, CacheOutcomeCounts>,
    pub(super) duplicates: Vec<DuplicateCompilerIdentity>,
}

#[derive(Debug, Serialize)]
pub(super) struct DuplicateCompilerIdentity {
    pub(super) identity: CompilerIdentity,
    pub(super) executions: usize,
    pub(super) stages: Vec<String>,
    pub(super) cache_outcomes: CacheOutcomeCounts,
    pub(super) stage_cache_outcomes: BTreeMap<String, CacheOutcomeCounts>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct CompilerEvent {
    #[serde(default)]
    pub(super) stage: Option<String>,
    #[serde(default)]
    pub(super) cache_outcome: Option<i32>,
    pub(super) identity: CompilerIdentity,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct CompilerIdentity {
    pub(super) digest: String,
    #[serde(flatten)]
    pub(super) fields: BTreeMap<String, serde_json::Value>,
}
