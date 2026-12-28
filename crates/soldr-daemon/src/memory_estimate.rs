//! Shadow-mode per-unit peak-memory estimate for compiler admission (soldr#3152).
//!
//! Appends one telemetry row per compiler child to `admission-estimate.jsonl`
//! alongside zccache's measured `child_peak_rss_bytes`. Admission itself uses
//! measured per-unit history (`history_admission`) plus cold-start name lists,
//! not this estimate.
//!
//! Key invariants:
//! - **Join key:** [`unit_key`] uses `<crate name>/<metadata>` (from Cargo's
//!   `-C metadata=`), not a raw argv hash, because zccache may rewrite the
//!   argument vector it passes to admission while journaling original args.
//! - **Monotone placeholders:** coefficients are uncalibrated but monotone in
//!   link input, LTO, and concurrent codegen threads.
//! - **LLVM fan-out (soldr#4014):** daemon-spawned `rustc` does not inherit
//!   Cargo's jobserver (`CARGO_MAKEFLAGS` is stripped), so rustc spawns up to
//!   `min(codegen_units, cores)` LLVM workers and the estimate adds a
//!   per-thread working set.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use kernal_api::hash::Sha256Hasher;
use serde::Serialize;

use crate::core::SoldrPaths;

/// Bumped on any field removal or meaning change so offline readers can refuse
/// rows they cannot parse.
const SCHEMA_VERSION: u32 = 4;

const MIB: u64 = 1024 * 1024;

/// Floor for any compiler child: rustc's own working set before it reads a
/// single input. Placeholder until fitted.
const BASE_BYTES: u64 = 256 * MIB;

/// Maximum size of `admission-estimate.jsonl` before rotating to `.1`
/// (10 MiB, soldr#5768 T6-6). Bounds disk usage when opt-in logging is enabled.
pub(crate) const ESTIMATE_LOG_MAX_BYTES: u64 = 10 * MIB;

/// Whether shadow-mode `admission-estimate.jsonl` logging is explicitly opted
/// in (soldr#5768 T6-6). Disabled by default so hot-path admission never pays
/// synchronous `--extern` `stat()` + SHA-256 + `open(O_APPEND)` I/O or grows
/// an unrotated gigabyte log file.
pub(crate) fn estimate_log_enabled() -> bool {
    let trace_opt_in = |key: soldr_core::core::EnvKey| {
        key.var()
            .ok()
            .is_some_and(|raw| !raw.trim().is_empty() && !crate::core::is_off_value(&raw))
    };
    trace_opt_in(soldr_core::core::EnvKey::SoldrDaemonTrace)
        || trace_opt_in(soldr_core::core::EnvKey::SoldrLintAdmissionTrace)
}

/// Weight on the summed bytes of every `--extern` rlib. Placeholder.
const EXTERN_SUM_WEIGHT: u64 = 2;

/// Extra weight on the largest single rlib, which bounds LLVM's working set
/// more tightly than the total. Placeholder.
const EXTERN_MAX_WEIGHT: u64 = 4;

/// Working set each additional concurrent LLVM codegen thread holds
/// (soldr#4014). Placeholder until fitted.
const CODEGEN_THREAD_BYTES: u64 = 64 * MIB;

/// The unit's whole-program optimisation mode, read from `-C lto`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum LtoMode {
    Off,
    /// Chunked across the graph: flatter than fat, heavier than none.
    Thin,
    /// The whole graph in memory at once.
    Fat,
}

/// Everything the estimate reads, all derived from the command line plus
/// `stat` of the `--extern` rlibs (the classifier's request exposes no cwd).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnitFeatures {
    pub(crate) crate_name: Option<String>,
    pub(crate) is_test: bool,
    /// `--emit` asked only for metadata (and dep-info): no codegen, no link.
    pub(crate) emit_metadata_only: bool,
    /// Every `--extern` argument, measurable or not.
    pub(crate) extern_count: usize,
    pub(crate) extern_bytes: u64,
    pub(crate) max_extern_bytes: u64,
    pub(crate) lto: LtoMode,
    pub(crate) codegen_units: Option<u32>,
    incremental: bool,
}

/// [`UnitFeatures`] for `args`, with the rlib size lookup injected so tests do
/// not need hundreds of megabytes of real rlibs. Production passes
/// [`crate::amalgamation::file_len`].
pub(crate) fn features_with(
    args: &[String],
    size_of: impl Fn(&Path) -> Option<u64>,
) -> UnitFeatures {
    let mut extern_count = 0;
    let mut extern_bytes: u64 = 0;
    let mut max_extern_bytes: u64 = 0;
    for value in crate::amalgamation::extern_values(args) {
        extern_count += 1;
        let Some(bytes) = value
            .split_once('=')
            .and_then(|(_, path)| size_of(Path::new(path)))
        else {
            continue;
        };
        extern_bytes = extern_bytes.saturating_add(bytes);
        max_extern_bytes = max_extern_bytes.max(bytes);
    }

    let codegen = codegen_options(args);
    let mut emit_metadata_only = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if let Some(value) = long_flag_value(arg, "--emit", &mut iter) {
            emit_metadata_only = emits_metadata_only(value);
        }
    }

    UnitFeatures {
        crate_name: crate::amalgamation::rust_crate_name(args).map(str::to_string),
        is_test: args.iter().any(|arg| arg == "--test"),
        emit_metadata_only,
        extern_count,
        extern_bytes,
        max_extern_bytes,
        lto: codegen.lto,
        codegen_units: codegen.units,
        incremental: codegen.incremental,
    }
}

pub(crate) struct CodegenOptions {
    lto: LtoMode,
    units: Option<u32>,
    incremental: bool,
}

impl CodegenOptions {
    pub(crate) fn units(&self) -> u32 {
        effective_codegen_units(self.units, self.incremental)
    }

    pub(crate) fn lto(&self) -> LtoMode {
        self.lto
    }

    pub(crate) fn incremental(&self) -> bool {
        self.incremental
    }
}

fn effective_codegen_units(units: Option<u32>, incremental: bool) -> u32 {
    // rustc uses the incremental flag rather than the optimization level.
    units.unwrap_or(if incremental { 256 } else { 16 })
}

pub(crate) fn codegen_options(args: &[String]) -> CodegenOptions {
    let mut options = CodegenOptions {
        lto: LtoMode::Off,
        units: None,
        incremental: false,
    };
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let Some(value) = flag_value(arg, "-C", &mut iter)
            .or_else(|| long_flag_value(arg, "--codegen", &mut iter))
        else {
            continue;
        };
        if value == "lto" {
            options.lto = LtoMode::Fat;
        } else if let Some(mode) = value.strip_prefix("lto=") {
            options.lto = parse_lto(mode);
        } else if let Some(units) = value.strip_prefix("codegen-units=") {
            options.units = units.parse().ok();
        } else if let Some(path) = value.strip_prefix("incremental=") {
            options.incremental = !path.is_empty();
        }
    }
    options
}

/// `-C value` or `-Cvalue`.
fn flag_value<'a>(
    arg: &'a str,
    flag: &str,
    rest: &mut std::slice::Iter<'a, String>,
) -> Option<&'a str> {
    if arg == flag {
        rest.next().map(String::as_str)
    } else {
        arg.strip_prefix(flag).filter(|value| !value.is_empty())
    }
}

/// `--flag value` or `--flag=value`.
fn long_flag_value<'a>(
    arg: &'a str,
    flag: &str,
    rest: &mut std::slice::Iter<'a, String>,
) -> Option<&'a str> {
    if arg == flag {
        rest.next().map(String::as_str)
    } else {
        arg.strip_prefix(flag)
            .and_then(|value| value.strip_prefix('='))
    }
}

fn parse_lto(mode: &str) -> LtoMode {
    match mode {
        "thin" => LtoMode::Thin,
        "off" | "no" | "n" | "false" => LtoMode::Off,
        // `fat`, `yes`, `y`, `on`, `true`: rustc's spellings of whole-graph LTO.
        _ => LtoMode::Fat,
    }
}

fn emits_metadata_only(kinds: &str) -> bool {
    let mut metadata = false;
    for kind in kinds.split(',') {
        let kind = kind.split_once('=').map_or(kind, |(name, _)| name);
        match kind {
            "metadata" => metadata = true,
            "dep-info" => {}
            _ => return false,
        }
    }
    metadata
}

/// Predicted peak resident bytes for one compiler child. Placeholder model,
/// monotone in every feature (see the module docs).
pub(crate) fn estimate_peak_bytes(features: &UnitFeatures) -> u64 {
    estimate_peak_bytes_with(features, host_parallelism())
}

fn host_parallelism() -> u32 {
    std::thread::available_parallelism()
        .map(|cores| u32::try_from(cores.get()).unwrap_or(u32::MAX))
        .unwrap_or(1)
}

/// LLVM codegen threads this unit can run at once on `parallelism` cores.
/// Metadata-only units do no codegen at all.
pub(crate) fn codegen_threads(features: &UnitFeatures, parallelism: u32) -> u32 {
    if features.emit_metadata_only {
        return 0;
    }
    effective_codegen_units(features.codegen_units, features.incremental)
        .max(1)
        .min(parallelism.max(1))
}

/// [`estimate_peak_bytes`] with the core count injected for tests.
pub(crate) fn estimate_peak_bytes_with(features: &UnitFeatures, parallelism: u32) -> u64 {
    let linear = BASE_BYTES
        .saturating_add(features.extern_bytes.saturating_mul(EXTERN_SUM_WEIGHT))
        .saturating_add(features.max_extern_bytes.saturating_mul(EXTERN_MAX_WEIGHT));
    let lto_percent = match features.lto {
        LtoMode::Off => 100,
        LtoMode::Thin => 150,
        LtoMode::Fat => 300,
    };
    let fanout = u64::from(codegen_threads(features, parallelism).saturating_sub(1))
        .saturating_mul(CODEGEN_THREAD_BYTES);
    let estimate = percent_of(linear, lto_percent).saturating_add(fanout);
    if features.emit_metadata_only {
        // No codegen and no link: the dominant term collapses toward the floor.
        BASE_BYTES.max(estimate / 4)
    } else {
        estimate
    }
}

fn percent_of(value: u64, percent: u64) -> u64 {
    (value / 100).saturating_mul(percent) + (value % 100).saturating_mul(percent) / 100
}

/// Lower-case hex SHA-256 of `args` joined by NUL. The compile journal records
/// the same `args`, so an offline reader computes the same key for each row.
pub(crate) fn args_digest(args: &[String]) -> String {
    let mut hasher = Sha256Hasher::new();
    for arg in args {
        hasher.update(arg.as_bytes());
        hasher.update([0u8]);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest.as_bytes() {
        out.push(char::from(b"0123456789abcdef"[usize::from(byte >> 4)]));
        out.push(char::from(b"0123456789abcdef"[usize::from(byte & 0x0F)]));
    }
    out
}

/// `<crate name>/<cargo -C metadata>`: the unit identity that survives zccache
/// rewriting the argument vector between admission and the journal. `None` when
/// either part is missing (a non-cargo invocation has no stable identity).
pub(crate) fn unit_key(args: &[String]) -> Option<String> {
    let name = crate::amalgamation::rust_crate_name(args)?;
    let mut metadata = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if let Some(value) = flag_value(arg, "-C", &mut iter) {
            if let Some(hash) = value.strip_prefix("metadata=") {
                metadata = Some(hash);
            }
        }
    }
    Some(format!("{name}/{}", metadata?))
}

/// Append-only JSONL of shadow estimates, beside the daemon's other logs.
#[must_use]
pub(crate) fn estimate_log_path(paths: &SoldrPaths) -> PathBuf {
    crate::cache_lib::soldr_daemon_dir(paths)
        .join("logs")
        .join("admission-estimate.jsonl")
}

#[derive(Serialize)]
struct Row<'a> {
    schema_version: u32,
    ts_ms: i64,
    pid: u32,
    args_digest: String,
    /// Join key against the compile journal; see [`unit_key`].
    unit_key: Option<String>,
    crate_name: Option<&'a str>,
    is_test: bool,
    emit_metadata_only: bool,
    extern_count: usize,
    extern_bytes: u64,
    max_extern_bytes: u64,
    lto: LtoMode,
    codegen_units: Option<u32>,
    /// Concurrent LLVM threads the estimate priced (schema 4, soldr#4014).
    codegen_threads: u32,
    estimate_bytes: u64,
    /// What admission actually decided, so a row shows where the estimate
    /// and today's name-list classifier disagree.
    exclusive: bool,
    /// soldr#3152 step 4 (schema 3): the unit's remembered tree peak, when
    /// this daemon has measured it before. The per-unit history estimator is
    /// judged by comparing this against the measured peak of the same compile.
    history_tree_peak_bytes: Option<u64>,
    history_samples: Option<u64>,
}

/// `record` plus the unit's remembered peak, when there is one.
pub(crate) fn record_with_history(
    log: &Path,
    args: &[String],
    features: &UnitFeatures,
    estimate_bytes: u64,
    exclusive: bool,
    history: Option<crate::daemon::unit_memory_history::UnitMemory>,
) {
    record_with_history_capped(
        log,
        args,
        features,
        estimate_bytes,
        exclusive,
        history,
        ESTIMATE_LOG_MAX_BYTES,
    );
}

/// Bounded rotating appender for `admission-estimate.jsonl` (soldr#5768 T6-6).
/// When `log` reaches `max_bytes`, rotates it to `<log>.1` (replacing any prior
/// backup) so total retained shadow telemetry stays bounded at `<= 2 * max_bytes`.
pub(crate) fn record_with_history_capped(
    log: &Path,
    args: &[String],
    features: &UnitFeatures,
    estimate_bytes: u64,
    exclusive: bool,
    history: Option<crate::daemon::unit_memory_history::UnitMemory>,
    max_bytes: u64,
) {
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0);
    let Ok(line) = serde_json::to_string(&Row {
        schema_version: SCHEMA_VERSION,
        ts_ms,
        pid: std::process::id(),
        args_digest: args_digest(args),
        unit_key: unit_key(args),
        crate_name: features.crate_name.as_deref(),
        is_test: features.is_test,
        emit_metadata_only: features.emit_metadata_only,
        extern_count: features.extern_count,
        extern_bytes: features.extern_bytes,
        max_extern_bytes: features.max_extern_bytes,
        lto: features.lto,
        codegen_units: features.codegen_units,
        codegen_threads: codegen_threads(features, host_parallelism()),
        estimate_bytes,
        exclusive,
        history_tree_peak_bytes: history.map(|unit| unit.tree_peak_rss_bytes),
        history_samples: history.map(|unit| unit.samples),
    }) else {
        return;
    };
    if max_bytes > 0 {
        if let Ok(meta) = std::fs::metadata(log) {
            if meta.len().saturating_add(line.len() as u64 + 1) > max_bytes {
                let mut rotated = log.as_os_str().to_os_string();
                rotated.push(".1");
                let _ = std::fs::rename(log, PathBuf::from(rotated));
            }
        }
    }
    let opened = match OpenOptions::new().create(true).append(true).open(log) {
        Ok(file) => Ok(file),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = log.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            OpenOptions::new().create(true).append(true).open(log)
        }
        Err(error) => Err(error),
    };
    if let Ok(mut file) = opened {
        let _ = writeln!(file, "{line}");
    }
}

/// `shadow` that also records the unit's remembered peak from `history`,
/// looked up by [`unit_key`] (soldr#3152 step 4, shadow mode).
pub(crate) fn shadow_with_history(
    log: &Path,
    is_rustc: bool,
    args: &[String],
    exclusive: bool,
    history: Option<&crate::daemon::unit_memory_history::UnitMemoryHistory>,
) {
    if !is_rustc {
        return;
    }
    let features = features_with(args, crate::amalgamation::file_len);
    let remembered =
        history.and_then(|history| unit_key(args).and_then(|key| history.lookup(&key)));
    record_with_history(
        log,
        args,
        &features,
        estimate_peak_bytes(&features),
        exclusive,
        remembered,
    );
}

/// Append one row. Best-effort: a diagnostic must never fail a compile, so
/// every error (unwritable directory, full disk, serialization) is dropped.
#[cfg(test)]
pub(crate) fn record(
    log: &Path,
    args: &[String],
    features: &UnitFeatures,
    estimate_bytes: u64,
    exclusive: bool,
) {
    record_with_history(log, args, features, estimate_bytes, exclusive, None);
}

/// Shadow-mode hook: estimate and log a Rust compiler child without changing
/// its admission. Non-Rust compilers are skipped; their shape is judged by
/// `amalgamation::detect` today.
#[cfg(test)]
pub(crate) fn shadow(log: &Path, is_rustc: bool, args: &[String], exclusive: bool) {
    shadow_with_history(log, is_rustc, args, exclusive, None);
}

#[cfg(test)]
#[path = "memory_estimate_tests.rs"]
mod tests;
