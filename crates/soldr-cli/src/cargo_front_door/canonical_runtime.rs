//! Profile enforcement before verdict replay, tool bootstrap or compilation.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use soldr_platform::sync::Mutex;

use crate::cargo_metadata_canonical::{
    profile_from, CanonicalEnforce, CanonicalPackages, CanonicalProfile, CanonicalUnify,
};
use crate::core::{read_rust_toolchain_manifest_from_ancestors, SoldrError, TargetTriple};

use super::canonical::{self, CompilingVerb, Drift, Selection};

pub(super) struct CanonicalRun {
    pub args: Vec<String>,
    pub unify: bool,
    pub refused: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CanonicalPolicy {
    /// Enforce `[workspace.metadata.soldr.cargo].enforce` and `SOLDR_CANONICAL`.
    Enforce,
    /// Managed `soldr lint` in-process probe: skip `#4195` drift diagnostics
    /// and refusal (matching `SOLDR_CANONICAL=off` on the child) while still
    /// resolving `-Zfeature-unification` (`soldr#5798`).
    SilenceManaged,
}

pub(super) fn prepare(args: &[String], cache_enabled: bool) -> Result<CanonicalRun, SoldrError> {
    prepare_in(
        args,
        &std::env::current_dir()?,
        cache_enabled,
        CanonicalPolicy::Enforce,
    )
}

/// Resolve the canonical cargo argv for an in-process verdict probe (`soldr#5559`).
///
/// Called by `WaveVerdictProber::probe_replay` on `soldr lint`'s managed Cargo
/// steps, which execute with `SOLDR_CANONICAL=off` (`soldr#5798`). Uses
/// [`CanonicalPolicy::SilenceManaged`] so in-process probing never emits
/// self-inflicted `#4195` diagnostics while preserving `-Zfeature-unification`
/// parity with the child front door.
pub(crate) fn verdict_args_for(
    args: &[String],
    cwd: &Path,
    cache_enabled: bool,
) -> Option<Vec<String>> {
    let run = prepare_in(args, cwd, cache_enabled, CanonicalPolicy::SilenceManaged).ok()?;
    (!run.refused).then_some(run.args)
}

fn prepare_in(
    args: &[String],
    cwd: &Path,
    cache_enabled: bool,
    policy: CanonicalPolicy,
) -> Result<CanonicalRun, SoldrError> {
    let mut run = CanonicalRun {
        args: args.to_vec(),
        unify: false,
        refused: false,
    };
    // Leave the misplaced private flag to the front door's existing diagnostic.
    if super::cargo_args_use_reserved_no_cache(args) {
        return Ok(run);
    }
    let (stripped, explicit_toolchain) = super::subcommand::strip_cargo_toolchain_directive(args);
    let Some(verb) = CompilingVerb::from_args(&stripped) else {
        return Ok(run);
    };
    let start = invocation_directory(&stripped, cwd);
    let Some((mut profile, manifest)) = profile_from(&start)? else {
        return Ok(run);
    };
    let channel = build_channel(explicit_toolchain.as_deref(), cwd)?;
    run.unify = unifies(profile.unify, channel.as_deref());
    // The comparator sees the effective mode, never an unresolved Auto.
    profile.unify = if run.unify {
        CanonicalUnify::Workspace
    } else {
        CanonicalUnify::Off
    };
    // Uncached investigations and managed `soldr lint` verdict probes bypass
    // diagnostics, while the resolver mode remains uniform across the repo's
    // compiling invocations (design section 4.5, soldr#5798).
    let enforce = if policy == CanonicalPolicy::SilenceManaged
        || !cache_enabled
        || crate::core::EnvKey::RustcWrapper
            .get_os()
            .is_some_and(|s| s.is_empty())
    {
        CanonicalEnforce::Off
    } else {
        enforcement(
            profile.enforce,
            crate::core::EnvKey::SoldrCanonical.var().ok().as_deref(),
        )?
    };
    if enforce != CanonicalEnforce::Off {
        let members = members(&manifest, explicit_toolchain.as_deref(), &stripped)?;
        let selection = Selection::from_args(verb, &stripped, &members);
        let drift = selection.drift(&profile);
        if !drift.is_empty() {
            run.refused = enforce == CanonicalEnforce::Refuse;
            let host = TargetTriple::host()?.triple();
            let message = diagnostic(&profile, &selection, verb, &drift, &host, run.refused);
            if run.refused {
                eprintln!(
                    "{}",
                    crate::color_choice::paint_stderr(&message, "\x1b[31m")
                );
            } else {
                eprintln!("{message}");
            }
        }
    }
    if run.unify && !run.refused {
        let index = super::first_cargo_subcommand_index(&run.args).unwrap_or(0);
        run.args.insert(index, "-Zfeature-unification".into());
    }
    Ok(run)
}

fn enforcement(
    profile: CanonicalEnforce,
    value: Option<&str>,
) -> Result<CanonicalEnforce, SoldrError> {
    match value {
        None => Ok(profile),
        Some("off") => Ok(CanonicalEnforce::Off),
        Some("warn") => Ok(CanonicalEnforce::Warn),
        Some("refuse") => Ok(CanonicalEnforce::Refuse),
        Some(value) => Err(SoldrError::Other(format!(
            "SOLDR_CANONICAL: unknown value {value:?}; expected off, warn, refuse"
        ))),
    }
}

fn invocation_directory(args: &[String], cwd: &Path) -> PathBuf {
    let mut iter = args.iter().take_while(|arg| arg.as_str() != "--");
    while let Some(arg) = iter.next() {
        let value = if arg == "--manifest-path" {
            iter.next().map(String::as_str)
        } else {
            arg.strip_prefix("--manifest-path=")
        };
        if let Some(value) = value {
            let path = cwd.join(value);
            return path.parent().unwrap_or(Path::new(".")).to_path_buf();
        }
    }
    cwd.to_path_buf()
}

pub(crate) fn build_channel(
    explicit: Option<&str>,
    cwd: &Path,
) -> Result<Option<String>, SoldrError> {
    if let Some(channel) = explicit {
        return Ok(Some(channel.to_owned()));
    }
    if let Some(channel) = crate::core::toolchain_homes::ToolchainEnv::from_process()
        .rustup_toolchain
        .and_then(|value| value.into_string().ok())
    {
        if !channel.is_empty() {
            return Ok(Some(channel));
        }
    }
    Ok(read_rust_toolchain_manifest_from_ancestors(cwd)?.channel)
}

pub(crate) fn unifies(unify: CanonicalUnify, channel: Option<&str>) -> bool {
    match unify {
        CanonicalUnify::Workspace => true,
        CanonicalUnify::Off => false,
        CanonicalUnify::Auto => channel.is_some_and(|channel| channel.contains("nightly")),
    }
}

type MemberCache = BTreeMap<(PathBuf, PathBuf, Option<String>, Vec<String>), Vec<String>>;

fn members(
    manifest: &Path,
    channel: Option<&str>,
    args: &[String],
) -> Result<Vec<String>, SoldrError> {
    static CACHE: OnceLock<Mutex<MemberCache>> = OnceLock::new();
    let cargo = crate::resolve_toolchain_binary_for_channel("cargo", channel)?;
    let globals = metadata_globals(args);
    let key = (
        manifest.to_path_buf(),
        cargo.clone(),
        channel.map(str::to_owned),
        globals.clone(),
    );
    let cache = CACHE.get_or_init(|| Mutex::new(BTreeMap::new()));
    // `soldr_platform::sync::Mutex` is watchdog-bounded (soldr#3836): release
    // the lock before spawning `cargo metadata` so a slow probe never trips
    // the 15s lock-hold watchdog or blocks concurrent callers.
    if let Some(members) = cache.lock().get(&key).cloned() {
        return Ok(members);
    }
    let (request, overlay) = build_canonical_metadata_probe(&cargo, manifest, channel, &globals);
    let timeout = crate::core::command_output_timeout();
    let client =
        crate::core::tools::cargo::Cargo::with_options(crate::core::tools::cargo::CargoOptions {
            executable: crate::core::tools::cargo::CargoExecutable::Path(&cargo),
            env_kind: crate::core::tools::cargo::CargoEnvKind::Probe {
                scrub_rustflags: true,
            },
            env_overlay: Some(&overlay),
            deadline: crate::core::tools::cargo::CargoDeadline::Custom(timeout),
            ..crate::core::tools::cargo::CargoOptions::default()
        });
    #[derive(serde::Deserialize)]
    struct Metadata {
        packages: Vec<Package>,
    }
    #[derive(serde::Deserialize)]
    struct Package {
        name: String,
    }
    let metadata: Metadata = crate::cli_runtime::drive_sync_tool(
        client.metadata_json(request),
        timeout.saturating_add(std::time::Duration::from_secs(5)),
    )
    .map_err(|err| SoldrError::CommandWait {
        context: "canonical cargo workspace metadata".to_owned(),
        source: std::io::Error::other(err.to_string()),
    })?
    .map_err(|err| match err {
        crate::core::tools::cargo::CargoToolError::Run(run_err) => run_err,
        crate::core::tools::cargo::CargoToolError::Exit { stderr, .. } => {
            SoldrError::Other(format!("canonical cargo metadata failed: {stderr}"))
        }
        crate::core::tools::cargo::CargoToolError::MalformedMetadata(e) => {
            SoldrError::Other(format!("canonical cargo metadata: {e}"))
        }
        crate::core::tools::cargo::CargoToolError::InvalidOutput(reason) => {
            SoldrError::CommandFailed {
                message: format!("canonical cargo metadata: {reason}"),
            }
        }
    })?;
    let members = crate::cargo_metadata_canonical::sorted(
        metadata.packages.into_iter().map(|p| p.name).collect(),
    );
    cache.lock().insert(key, members.clone());
    Ok(members)
}

fn build_canonical_metadata_probe(
    cargo: &Path,
    manifest: &Path,
    channel: Option<&str>,
    globals: &[String],
) -> (
    crate::core::tools::cargo::MetadataRequest,
    crate::core::tools::ToolEnvOverlay,
) {
    let mut offline = false;
    let mut locked = false;
    let mut frozen = false;
    let mut config_overrides = Vec::new();
    let mut iter = globals.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--offline" => offline = true,
            "--locked" => locked = true,
            "--frozen" => frozen = true,
            "--config" => {
                if let Some(value) = iter.next() {
                    if let Ok(parsed) = crate::core::tools::cargo::CargoConfigOverride::parse(value)
                    {
                        config_overrides.push(parsed);
                    }
                }
            }
            _ => {
                if let Some(value) = arg.strip_prefix("--config=") {
                    if let Ok(parsed) = crate::core::tools::cargo::CargoConfigOverride::parse(value)
                    {
                        config_overrides.push(parsed);
                    }
                }
            }
        }
    }
    let offline_policy = if frozen {
        crate::core::tools::cargo::OfflinePolicy::Frozen
    } else if offline && locked {
        crate::core::tools::cargo::OfflinePolicy::OfflineLocked
    } else if offline {
        crate::core::tools::cargo::OfflinePolicy::Offline
    } else if locked {
        crate::core::tools::cargo::OfflinePolicy::Locked
    } else {
        crate::core::tools::cargo::OfflinePolicy::Online
    };
    let request = crate::core::tools::cargo::MetadataRequest {
        no_deps: true,
        offline: offline_policy,
        manifest_path: Some(crate::core::NormalizedPath::new(manifest)),
        config_overrides,
        ..crate::core::tools::cargo::MetadataRequest::default()
    };
    let mut overlay = crate::binaries::resolved_toolchain_home_env(cargo, None);
    crate::toolchain_dir_name::carry_toolchain_into_env(
        &mut overlay,
        manifest.parent().unwrap_or(Path::new(".")),
    );
    if let Some(channel) = channel {
        overlay.set_key(crate::core::EnvKey::RustupToolchain, channel);
    }
    (request, overlay)
}

fn metadata_globals(args: &[String]) -> Vec<String> {
    let mut globals = Vec::new();
    let mut iter = args.iter().take_while(|s| s.as_str() != "--");
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--locked" | "--offline" | "--frozen" => globals.push(arg.clone()),
            "--config" => {
                globals.push(arg.clone());
                if let Some(value) = iter.next() {
                    globals.push(value.clone());
                }
            }
            _ if arg.starts_with("--config=") => globals.push(arg.clone()),
            _ => {}
        }
    }
    globals
}

fn diagnostic(
    profile: &CanonicalProfile,
    selection: &Selection,
    verb: CompilingVerb,
    drift: &[Drift],
    host: &str,
    refused: bool,
) -> String {
    let header = if refused {
        "error: off-profile cargo invocation refused"
    } else {
        "warning: off-profile cargo invocation"
    };
    let differs = drift
        .iter()
        .map(|d| format!("{} ({} vs {})", d.field, d.found, d.canonical))
        .collect::<Vec<_>>()
        .join(", ");
    let canonical = canonical::command(profile, verb, host);
    let suggestion = match (&selection.packages, verb.tests()) {
        (CanonicalPackages::Explicit(packages), true) if packages.len() == 1 => format!(
            "{} -E 'package({})'",
            canonical::command(profile, CompilingVerb::NextestRun, host),
            packages[0]
        ),
        _ => "keep the canonical selection and filter what runs".into(),
    };
    let mut message = format!(
        concat!(
            "soldr: {} (soldr#4195)\n",
            "  this run resolves dependency features differently from the repo's canonical\n",
            "  profile ([workspace.metadata.soldr.cargo] in Cargo.toml), so dependency\n",
            "  crates built by the canonical lint/test runs will NOT be reused.\n",
            "    differs in: {}\n",
            "  canonical:  {}\n",
            "  to narrow what runs without changing what compiles, keep the canonical\n",
            "  selection and filter tests instead:\n",
            "              {}\n",
            "  silence: SOLDR_CANONICAL=off, or declare this selection under\n",
            "           [workspace.metadata.soldr.cargo.alternates.<name>]"
        ),
        header, differs, canonical, suggestion
    );
    if drift.iter().any(|d| d.field == "clippy args") {
        message.push_str("\n  move lint levels to [workspace.lints.clippy] in Cargo.toml");
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_unification_only_auto_enables_on_nightly() {
        for channel in [None, Some("stable"), Some("1.98.1"), Some("beta")] {
            assert!(!unifies(CanonicalUnify::Auto, channel));
            assert!(!unifies(CanonicalUnify::Off, channel));
            assert!(unifies(CanonicalUnify::Workspace, channel));
        }
        assert!(unifies(CanonicalUnify::Auto, Some("nightly-2026-08-15")));
    }

    #[test]
    fn canonical_environment_override_is_strict() {
        assert_eq!(
            enforcement(CanonicalEnforce::Refuse, Some("off")).unwrap(),
            CanonicalEnforce::Off
        );
        assert_eq!(
            enforcement(CanonicalEnforce::Off, Some("warn")).unwrap(),
            CanonicalEnforce::Warn
        );
        assert_eq!(
            enforcement(CanonicalEnforce::Warn, Some("refuse")).unwrap(),
            CanonicalEnforce::Refuse
        );
        assert!(enforcement(CanonicalEnforce::Warn, Some("typo"))
            .unwrap_err()
            .to_string()
            .contains("off, warn, refuse"));
    }

    #[test]
    fn canonical_metadata_probe_renders_no_deps_manifest_and_channel() {
        let (request, overlay) = build_canonical_metadata_probe(
            Path::new("/usr/bin/cargo"),
            Path::new("/tmp/Cargo.toml"),
            Some("1.100.1"),
            &["--offline".to_string(), "--locked".to_string()],
        );
        let args: Vec<String> = crate::core::tools::cargo::Cargo::ambient()
            .rendered_args(crate::core::tools::cargo::CargoRequest::Metadata(request))
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "metadata",
                "--no-deps",
                "--format-version",
                "1",
                "--offline",
                "--locked",
                "--manifest-path",
                "/tmp/Cargo.toml",
            ]
        );
        assert_eq!(
            overlay.explicit(crate::core::EnvKey::RustupToolchain),
            Some(Some(std::ffi::OsStr::new("1.100.1")))
        );
    }

    #[test]
    fn verdict_args_for_silences_managed_lint_drift_and_keeps_feature_unification() {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[workspace]\nmembers = []\n\
             [workspace.metadata.soldr.cargo]\n\
             enforce = \"refuse\"\n\
             packages = \"workspace\"\n\
             dev-targets = true\n\
             target = \"explicit-host\"\n\
             unify = \"workspace\"\n",
        )
        .unwrap();
        let orthogonal_args: Vec<String> = [
            "clippy",
            "-p",
            "soldr-platform",
            "--lib",
            "--target",
            "aarch64-unknown-linux-gnu",
            "--",
            "-D",
            "warnings",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let resolved = verdict_args_for(&orthogonal_args, dir.path(), true)
            .expect("managed lint verdict probe must not refuse orthogonal scope");
        assert_eq!(
            resolved.first().map(String::as_str),
            Some("-Zfeature-unification"),
            "managed lint verdict probe must preserve -Zfeature-unification parity: {resolved:?}"
        );
        assert_eq!(&resolved[1..], orthogonal_args.as_slice());

        let implicit_host_args: Vec<String> = [
            "clippy",
            "--workspace",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let resolved_host = verdict_args_for(&implicit_host_args, dir.path(), true)
            .expect("managed lint verdict probe must not refuse implicit host clippy");
        assert_eq!(
            resolved_host.first().map(String::as_str),
            Some("-Zfeature-unification"),
            "{resolved_host:?}"
        );
    }
}

#[cfg(test)]
#[test]
fn canonical_diagnostic_preserves_the_design_text_and_indentation() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace.metadata.soldr.cargo]\nfeatures = 'all'\nunify = 'off'",
    )
    .unwrap();
    let (profile, _) = profile_from(dir.path()).unwrap().unwrap();
    let args = ["test", "-p", "a", "--target=host"].map(str::to_owned);
    let selection = Selection::from_args(CompilingVerb::Test, &args, &["a".into(), "b".into()]);
    let drift = selection.drift(&profile);
    let expected = concat!(
        "soldr: warning: off-profile cargo invocation (soldr#4195)\n",
        "  this run resolves dependency features differently from the repo's canonical\n",
        "  profile ([workspace.metadata.soldr.cargo] in Cargo.toml), so dependency\n",
        "  crates built by the canonical lint/test runs will NOT be reused.\n",
        "    differs in: packages (-p a vs --workspace), features (none vs all)\n",
        "  canonical:  soldr cargo test --workspace --all-features --all-targets --target host\n",
        "  to narrow what runs without changing what compiles, keep the canonical\n",
        "  selection and filter tests instead:\n",
        "              soldr cargo nextest run --workspace --all-features --all-targets --target host -E 'package(a)'\n",
        "  silence: SOLDR_CANONICAL=off, or declare this selection under\n",
        "           [workspace.metadata.soldr.cargo.alternates.<name>]"
    );
    assert_eq!(
        diagnostic(
            &profile,
            &selection,
            CompilingVerb::Test,
            &drift,
            "host",
            false
        ),
        expected
    );
    assert_eq!(
        diagnostic(
            &profile,
            &selection,
            CompilingVerb::Test,
            &drift,
            "host",
            true
        ),
        expected.replacen(
            "warning: off-profile cargo invocation",
            "error: off-profile cargo invocation refused",
            1
        )
    );
    let args = [
        "clippy",
        "--workspace",
        "--all-features",
        "--all-targets",
        "--target=host",
        "--",
        "-A",
        "clippy::all",
    ]
    .map(str::to_owned);
    let selection = Selection::from_args(CompilingVerb::Clippy, &args, &["a".into(), "b".into()]);
    let message = diagnostic(
        &profile,
        &selection,
        CompilingVerb::Clippy,
        &selection.drift(&profile),
        "host",
        false,
    );
    assert!(message.contains("clippy args (-A clippy::all vs -D warnings)"));
    assert!(message.ends_with("move lint levels to [workspace.lints.clippy] in Cargo.toml"));
}
