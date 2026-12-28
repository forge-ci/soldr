//! Cargo front-door hook (soldr#3896).
//!
//! [`open`] runs before the front door does any work. For an invocation an
//! adapter recognises as a pure check it derives the key; a stored verdict
//! is replayed and the check never starts (no toolchain resolution, no
//! daemon, no `target/`). Otherwise the gate arms, the check runs normally,
//! and [`Armed::finish`] records the verdict if it passed.

use std::path::{Path, PathBuf};

use super::context::Context;
use super::key::Derivation;
use super::profiles;
use super::record::{Record, SCHEMA};
use super::store::{Seen, Store, DEFAULT_MAX_RECORDS};
use super::Mode;

/// Set while a gated check runs so nested front doors (build scripts or
/// tools re-entering `soldr cargo`) are not gated a second time.
pub const NESTED_ENV: &str = "SOLDR_VERDICT_NESTED";

/// `1` prints why each invocation was or was not gated.
pub const DEBUG_ENV: &str = "SOLDR_VERDICT_DEBUG";

static CAPTURED: crate::platform::sync::Mutex<Option<String>> =
    crate::platform::sync::Mutex::new(None);

/// The front door hands over the check's captured diagnostic stream here.
pub(crate) fn note_output(output: Option<&str>) {
    *CAPTURED.lock() = output.map(strip_cargo_status);
}

fn take_output() -> Option<String> {
    CAPTURED.lock().take()
}

/// Keep diagnostics, excluding telemetry about the original run's work.
pub(crate) fn strip_cargo_status(output: &str) -> String {
    output
        .lines()
        .filter(|line| !is_build_telemetry(line))
        .map(|line| format!("{line}\n"))
        .collect()
}

fn is_build_telemetry(line: &str) -> bool {
    const STATUS: &[&str] = &[
        "Compiling",
        "Checking",
        "Finished",
        "Fresh",
        "Blocking",
        "Downloading",
        "Downloaded",
        "Updating",
        "Locking",
        "Adding",
        "Documenting",
        "Building",
    ];
    let Some(visible) = crate::cargo_front_door::timestamp_tee::visible_text(line.as_bytes())
    else {
        return false;
    };
    let visible = String::from_utf8_lossy(&visible);
    // Nested cargo-dylint front doors can contribute more than one elapsed
    // prefix. Inspect the undecorated text but preserve diagnostics verbatim.
    let text = without_elapsed_prefixes(&visible);
    STATUS.contains(&text.split_whitespace().next().unwrap_or(""))
        || text.starts_with("# t0=")
        || text.starts_with("soldr[cache] ")
        || text.starts_with("soldr: cache ")
        || text.starts_with("soldr: no stats for this session")
        || text.starts_with("soldr: cargo diagnostic capture still running after ")
}

fn without_elapsed_prefixes(mut text: &str) -> &str {
    loop {
        text = text.trim_start();
        let end = text.find(char::is_whitespace).unwrap_or(text.len());
        let Some((seconds, fraction)) = text[..end].split_once('.') else {
            return text;
        };
        if seconds.is_empty()
            || !seconds.bytes().all(|byte| byte.is_ascii_digit())
            || fraction.len() != 2
            || !fraction.bytes().all(|byte| byte.is_ascii_digit())
        {
            return text;
        }
        text = &text[end..];
    }
}

pub(crate) enum Gate {
    /// Not a gated check; run normally.
    Pass,
    /// A verdict was replayed; exit with this code without running.
    Replayed(i32),
    /// Run, then call [`Armed::finish`].
    Armed(Box<Armed>),
}

/// Outcome of an in-process verdict replay before target preparation or child
/// `soldr cargo` spawning (`soldr#5559`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReplayedVerdict {
    pub(crate) key: String,
    pub(crate) output: Vec<u8>,
}

/// Shared in-process verdict prober for a lint wave (`soldr#5559`).
///
/// Discovers the git snapshot and workspace configuration once per wave, then
/// probes each Cargo step against the verdict store before any target
/// provisioning (`provision_before_fanout`, `soldr prepare --target`) or child
/// `soldr cargo` spawn.
pub(crate) struct WaveVerdictProber {
    cwd: PathBuf,
    store: Store,
    context: Context,
}

impl WaveVerdictProber {
    pub(crate) async fn open(cwd: &Path) -> Option<Self> {
        let mode = Mode::from_env();
        if mode == Mode::Off || crate::core::EnvKey::SoldrVerdictNested.get_os().is_some() {
            return None;
        }
        let store = Store::default_location()?;
        let context = Context::discover(cwd).await.ok()?;
        Some(Self {
            cwd: cwd.to_path_buf(),
            store,
            context,
        })
    }

    pub(crate) fn probe_replay(
        &self,
        args: &[String],
        cache_enabled: bool,
    ) -> Option<ReplayedVerdict> {
        let effective_args = crate::cargo_front_door::canonical_runtime::verdict_args_for(
            args,
            &self.cwd,
            cache_enabled,
        )?;
        let derivation = self.context.derive(&effective_args, &self.cwd).ok()?;
        let record = self.store.lookup(&derivation.key)?;
        if record.tool == "dylint"
            && crate::dylint_libraries::hollow_pass_reason(&self.cwd, record.output.as_deref())
                .is_some()
        {
            eprintln!(
                "soldr: ignoring poisoned hollow dylint verdict {} (soldr#4175)",
                record.key
            );
            return None;
        }
        let seen_hit = Seen {
            tool: derivation.tool,
            args: effective_args,
            cwd: derivation.cwd,
            key: derivation.key.clone(),
            hit: true,
            env: Some(derivation.env),
        };
        let _ = self.store.note_seen(&seen_hit);
        Some(ReplayedVerdict {
            key: derivation.key,
            output: format_replay_output(&record).into_bytes(),
        })
    }
}

pub(crate) struct Armed {
    store: Store,
    derivation: Derivation,
    mode: Mode,
    /// Per-member keys this run covers, recorded alongside the workspace
    /// verdict on a pass.
    crate_keys: Vec<String>,
    /// The narrowed argv to run instead of the caller's, when only some
    /// members changed.
    args_override: Option<Vec<String>>,
}

fn debug(message: impl FnOnce() -> String) {
    if crate::core::EnvKey::SoldrVerdictDebug
        .get_os()
        .is_some_and(|v| v == "1")
    {
        eprintln!("soldr: verdict: {}", message());
    }
}

fn cwd() -> Option<PathBuf> {
    std::env::current_dir().ok()
}

/// Gate a front-door invocation.
pub(crate) async fn open(args: &[String]) -> Gate {
    let mode = Mode::from_env();
    if crate::core::EnvKey::SoldrVerdictNested.get_os().is_some() {
        return Gate::Pass;
    }
    let gate = open_top_level(args, mode).await;
    // An identity probe runs with the ledger off; it is not job work.
    if matches!(gate, Gate::Pass) && mode != Mode::Off {
        note_ungated(args);
    }
    gate
}

/// Log a top-level front-door run the ledger did not gate.
fn note_ungated(args: &[String]) {
    let (Some(cwd), Some(store)) = (cwd(), Store::default_location()) else {
        return;
    };
    let _ = store.note_seen(&Seen {
        tool: String::new(),
        args: args.to_vec(),
        cwd: cwd.display().to_string(),
        key: String::new(),
        hit: false,
        env: None,
    });
}

async fn open_top_level(args: &[String], mode: Mode) -> Gate {
    if mode == Mode::Off {
        return Gate::Pass;
    }
    // Only a recognised subcommand pays for a git snapshot.
    let any_adapter = profiles::subcommand_of(args).is_some_and(|sub| {
        profiles::builtin().iter().any(|p| p.subcommand == sub) || has_user_rows()
    });
    if !any_adapter {
        return Gate::Pass;
    }
    let (Some(cwd), Some(store)) = (cwd(), Store::default_location()) else {
        return Gate::Pass;
    };
    let derived = Context::discover(&cwd)
        .await
        .and_then(|ctx| ctx.derive(args, &cwd).map(|derivation| (ctx, derivation)));
    let (ctx, derivation) = match derived {
        Ok(pair) => pair,
        Err(reason) => {
            // soldr#4952: a failing identity probe is a configuration bug,
            // never a silent "no skip" — report it without SOLDR_VERDICT_DEBUG.
            if reason.contains("identity probe") || reason.contains("rustc -vV failed") {
                eprintln!("soldr: warning: verdict gate disabled: {reason}");
            } else {
                debug(|| format!("running: {reason}"));
            }
            return Gate::Pass;
        }
    };
    if !derivation.unclassified_env.is_empty() {
        debug(|| {
            format!(
                "keyed but unclassified env vars (normalized): {}",
                derivation.unclassified_env.join(", ")
            )
        });
    }
    // The lint evidence producer needs the exact key used by this invocation,
    // with its prepared toolchain environment. This is transport only.
    if let Some(path) = crate::core::EnvKey::SoldrAttestKeyFile.get_os() {
        if let Err(error) = std::fs::write(path, &derivation.key) {
            eprintln!("soldr: cannot export verdict key: {error}");
        }
        crate::core::EnvKey::SoldrAttestKeyFile.remove_var();
    }
    let rel_cwd = derivation.cwd.clone();
    let seen = |hit| Seen {
        tool: derivation.tool.clone(),
        args: args.to_vec(),
        cwd: rel_cwd.clone(),
        key: derivation.key.clone(),
        hit,
        env: Some(derivation.env.clone()),
    };
    let (seen_hit, seen_miss) = (seen(true), seen(false));
    if try_replay_stored_verdict(&store, &derivation.key, &cwd, &seen_hit) {
        record_ci_test_verdict_replay(&derivation.tool, &derivation.key);
        return Gate::Replayed(0);
    }
    // soldr#3897, soldr#5687: a workspace run whose members mostly kept their
    // verdicts runs only the members that did not.
    let crate_keys = derive_crates_for_gate(&ctx, args, &cwd).unwrap_or_default();
    let missing: Vec<String> = crate_keys
        .iter()
        .filter(|(_, key)| store.lookup(key).is_none())
        .map(|(name, _)| name.clone())
        .collect();
    let mut armed = Armed {
        store,
        derivation,
        mode,
        crate_keys: Vec::new(),
        args_override: None,
    };
    if !crate_keys.is_empty() && missing.is_empty() {
        let _ = armed.store.note_seen(&seen_hit);
        eprintln!(
            "soldr: {} skipped: every one of {} workspace member(s) matches a passing run",
            armed.derivation.tool,
            crate_keys.len()
        );
        // Every member passed under these inputs, so the workspace did too.
        let tool = armed.derivation.tool.clone();
        let key = armed.derivation.key.clone();
        armed.record_all(None);
        record_ci_test_verdict_replay(&tool, &key);
        return Gate::Replayed(0);
    }
    let _ = armed.store.note_seen(&seen_miss);
    log_verdict_miss_diff(&armed.store, &armed.derivation);
    if !missing.is_empty() && missing.len() < crate_keys.len() {
        eprintln!(
            "soldr: {}: {} of {} workspace member(s) changed; checking only {}",
            armed.derivation.tool,
            missing.len(),
            crate_keys.len(),
            missing.join(", ")
        );
        armed.args_override = Some(super::crates::narrow(args, &missing));
    }
    armed.crate_keys = missing
        .iter()
        .filter_map(|name| crate_keys.get(name).cloned())
        .collect();
    crate::core::EnvKey::SoldrVerdictNested.set_var("1");
    Gate::Armed(Box::new(armed))
}

fn derive_crates_for_gate(
    ctx: &Context,
    args: &[String],
    cwd: &Path,
) -> Result<std::collections::BTreeMap<String, String>, String> {
    if !super::crates::selects_lib_only(args) {
        return ctx.derive_crates(args, cwd);
    }
    let profile = ctx
        .profile_for(args)
        .ok_or_else(|| "not a pure check".to_string())?;
    if !profile.per_package || !super::crates::selects_workspace(args) {
        return Err("not a narrowable workspace run".into());
    }
    let cargo = crate::binaries::resolve_toolchain_binary("cargo")
        .map_err(|err| format!("cannot resolve cargo: {err}"))?;
    let mut command = super::context::metadata_command(&cargo, args, cwd);
    let output = crate::core::command_output_with_timeout_duration(
        &mut command,
        "verdict cargo metadata",
        std::time::Duration::from_secs(60),
    )
    .map_err(|err| err.to_string())?;
    if !output.status.success() {
        return Err("cargo metadata failed".into());
    }
    let members = super::crates::parse_metadata(
        &String::from_utf8_lossy(&output.stdout),
        &ctx.snapshot.root,
    )?;
    let narrowable = super::crates::filter_narrowable_members(members, args);
    if narrowable.is_empty() {
        return Ok(std::collections::BTreeMap::new());
    }
    super::key::derive_crates(
        &super::key::KeyRequest {
            profile,
            config: &ctx.config,
            args,
            cwd,
            env: None,
        },
        &ctx.snapshot,
        &narrowable,
    )
}

fn try_replay_stored_verdict(store: &Store, key: &str, cwd: &Path, seen_hit: &Seen) -> bool {
    let Some(record) = store.lookup(key) else {
        return false;
    };
    if record.tool == "dylint"
        && crate::dylint_libraries::hollow_pass_reason(cwd, record.output.as_deref()).is_some()
    {
        eprintln!(
            "soldr: ignoring poisoned hollow dylint verdict {} (soldr#4175)",
            record.key
        );
        return false;
    }
    let _ = store.note_seen(seen_hit);
    replay(&record);
    true
}

fn log_verdict_miss_diff(store: &Store, derivation: &super::key::Derivation) {
    debug(|| {
        if let Some(prior) = store.nearest_for_tool(&derivation.tool) {
            let diffs = super::policy::diff_components(&prior.components, &derivation.components);
            if !diffs.is_empty() {
                return format!(
                    "miss {} (changed vs {}: {})",
                    derivation.key,
                    prior.key,
                    diffs.join(", ")
                );
            }
        }
        format!("miss {}", derivation.key)
    });
}

fn has_user_rows() -> bool {
    let Some(cwd) = cwd() else {
        return false;
    };
    cwd.ancestors()
        .find(|dir| dir.join("Cargo.toml").is_file() && dir.join(".git").exists())
        .map(profiles::workspace_config)
        .is_some_and(|config| !config.tools.is_empty())
}

fn format_replay_output(record: &Record) -> String {
    let mut rendered = String::new();
    if let Some(output) = &record.output {
        // Also sanitize existing records written before telemetry was filtered.
        rendered.push_str(&strip_cargo_status(output));
    }
    let note = if record.output_captured {
        ""
    } else {
        " (no output was recorded for it: the run wrote to a terminal, or was assembled from per-member verdicts)"
    };
    rendered.push_str(&format!(
        "soldr: {} skipped: inputs match a passing run (verdict {}){note}; SOLDR_VERDICTS=off forces a run\n",
        record.tool, record.key
    ));
    rendered
}

fn replay(record: &Record) {
    eprint!("{}", format_replay_output(record));
}

/// Path of the per-stage replay marker written when a `soldr ci-test` stage
/// replays a passing verdict without launching its underlying tool (soldr#5393).
pub(crate) fn ci_test_replay_marker_path(report_path: &Path, stage: &str) -> PathBuf {
    let mut path = report_path.as_os_str().to_os_string();
    path.push(".");
    path.push(stage);
    path.push(".verdict-replayed");
    PathBuf::from(path)
}

/// Returns `true` when `stage` recorded a verdict replay for `expected_tool`
/// under `report_path` (soldr#5393).
pub(crate) fn stage_replayed_verdict(report_path: &Path, stage: &str, expected_tool: &str) -> bool {
    let marker = ci_test_replay_marker_path(report_path, stage);
    std::fs::read_to_string(marker)
        .ok()
        .and_then(|contents| contents.lines().next().map(|line| line == expected_tool))
        .unwrap_or(false)
}

fn write_ci_test_replay_marker(report_path: &Path, stage: &str, tool: &str, key: &str) {
    let marker = ci_test_replay_marker_path(report_path, stage);
    if let Some(parent) = marker.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(error) = std::fs::write(&marker, format!("{tool}\n{key}\n")) {
        debug(|| {
            format!(
                "could not write ci-test replay marker {}: {error}",
                marker.display()
            )
        });
    }
}

fn record_ci_test_verdict_replay(tool: &str, key: &str) {
    let (Some(report_path), Some(stage)) = (
        crate::core::EnvKey::SoldrCiTestReportPath
            .get_os()
            .filter(|value| !value.is_empty()),
        crate::core::EnvKey::SoldrCiTestStage
            .get_os()
            .filter(|value| !value.is_empty()),
    ) else {
        return;
    };
    let Some(stage) = stage.to_str() else {
        return;
    };
    write_ci_test_replay_marker(Path::new(&report_path), stage, tool, key);
}

impl Armed {
    /// The argv the front door should run, when the gate narrowed it.
    pub(crate) fn args_override(&self) -> Option<&[String]> {
        self.args_override.as_deref()
    }

    /// Record the verdict if the check passed.
    pub(crate) fn finish(self, exit_code: i32) {
        crate::core::EnvKey::SoldrVerdictNested.remove_var();
        let output = take_output();
        if exit_code != 0 {
            return;
        }
        if self.derivation.tool == "dylint"
            && cwd()
                .as_deref()
                .and_then(|dir| crate::dylint_libraries::hollow_pass_reason(dir, output.as_deref()))
                .is_some()
        {
            eprintln!("soldr: refusing to record hollow dylint verdict (soldr#4175)");
            return;
        }
        let partial = self.args_override.is_some();
        // A narrowed run's output covers only the members it checked.
        self.record_all(if partial { None } else { output.as_deref() });
    }

    fn record_all(self, output: Option<&str>) {
        if self.mode != Mode::On {
            return;
        }
        let keys =
            std::iter::once(self.derivation.key.clone()).chain(self.crate_keys.iter().cloned());
        for (index, key) in keys.enumerate() {
            let record = self.record(key, if index == 0 { output } else { None });
            match self.store.put(&record) {
                Ok(()) => debug(|| format!("recorded {}", record.key)),
                Err(err) => debug(|| format!("could not record {}: {err}", record.key)),
            }
        }
        self.store.gc_if_over_limit(DEFAULT_MAX_RECORDS);
    }

    fn record(&self, key: String, output: Option<&str>) -> Record {
        let created = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        Record {
            v: SCHEMA,
            key,
            tool: self.derivation.tool.clone(),
            argv: self.derivation.normalized_args.clone(),
            cwd: self.derivation.cwd.clone(),
            toolchain: self.derivation.toolchain.clone(),
            soldr: env!("CARGO_PKG_VERSION").to_string(),
            exit: 0,
            created,
            output: None,
            output_captured: false,
            components: self.derivation.components.clone(),
        }
        .with_output(output)
    }
}
