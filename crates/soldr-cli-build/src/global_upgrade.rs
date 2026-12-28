//! Optional project policy for preferring a newer globally-installed soldr.
//!
//! A checkout can opt in with `prefer_newer_global = true` under
//! `[workspace.metadata.soldr]` (or `[package.metadata.soldr]`). When a
//! locally-built soldr starts in that project, this module finds the first
//! different `soldr` executable on PATH and delegates only if its SemVer is
//! strictly newer. The guard environment variable applies to both the probe
//! and hand-off so PATH arrangements can never recurse indefinitely.

use std::path::{Path, PathBuf};

use semver::Version;

/// Opt out of the delegation probe without claiming to be a delegated child.
///
/// soldr#2785: the integration harness needs the probe off — it costs a
/// process spawn per invocation and stages a broker into the fixture's home.
/// Setting `SOLDR_GLOBAL_DELEGATING` (the marker soldr sets on the delegate
/// child, `EnvKey::SoldrGlobalDelegating`) would do that, but it means a second
/// thing: `reentrancy_guard` lists it in `SANCTIONED_EDGE_ENV_VARS`, so every
/// fixture would also be exempted from re-entrancy enforcement. That guard is
/// the whole point of soldr#2566, and blanket-exempting the suite from it to
/// save a process spawn is not a trade worth making.
///
/// This carries the first meaning only.
pub const GLOBAL_DELEGATION_DISABLE_ENV_VAR: &str = "SOLDR_NO_GLOBAL_DELEGATION";

/// Pure decision for [`GLOBAL_DELEGATION_DISABLE_ENV_VAR`] (soldr#3609):
/// only a truthy spelling opts out, so `=0`/`=false` keep delegation on.
fn delegation_opted_out(value: Option<&str>) -> bool {
    value.is_some_and(crate::core::flag_value)
}

/// Whether a global soldr outranks the running one. SemVer 2.0 §10: build
/// metadata never affects precedence, so `0.9.68+dell.x` is *equal* to `0.9.68`
/// and must not delegate (soldr#4923: the derived `Ord` includes metadata and
/// handed a release build to an older-commit patched build). An explicitly
/// installed override is the global soldr on PATH, so it needs no ordering
/// rule: it is simply the soldr that runs.
fn global_is_newer(global: &Version, current: &Version) -> bool {
    global.cmp_precedence(current) == std::cmp::Ordering::Greater
}

/// Check whether this invocation should probe a globally-installed `soldr`
/// binary for delegation. Purely synchronous and side-effect-free so normal
/// startup pays zero async runtime cost when delegation is not opted in.
pub fn find_delegation_candidate(raw_args: &[String]) -> Option<PathBuf> {
    if is_delegation_exempt(raw_args)
        || soldr_core::core::EnvKey::SoldrGlobalDelegating
            .get_os()
            .is_some()
        || delegation_opted_out(
            soldr_core::core::EnvKey::SoldrNoGlobalDelegation
                .var()
                .ok()
                .as_deref(),
        )
        || !crate::cargo_metadata_soldr::prefer_newer_global_from_cwd()
    {
        return None;
    }

    let current = std::env::current_exe().ok()?;
    find_global_soldr(&current)
}

/// Probe `global` asynchronously and hand off when it is strictly newer than
/// this image. Returns `Some(exit_code)` only when delegation occurred (or
/// exec failed).
pub async fn probe_and_delegate(global: &Path, raw_args: &[String]) -> Option<i32> {
    let global_version = probe_version(global).await?;
    let current_version = Version::parse(crate::core::version()).ok()?;

    if !global_is_newer(&global_version, &current_version) {
        return None;
    }

    eprintln!(
        "soldr: delegating to newer global soldr v{global_version} at {} (current v{current_version})",
        global.display()
    );
    Some(delegate(global, &raw_args[1..]))
}

/// Hand this invocation to a newer globally-installed soldr when the current
/// project opted in. Returns `Some(exit_code)` only when delegation occurred
/// (or the exec failed); callers should continue their normal dispatch on
/// `None`.
pub async fn maybe_delegate(raw_args: &[String]) -> Option<i32> {
    let global = find_delegation_candidate(raw_args)?;
    probe_and_delegate(&global, raw_args).await
}

/// Invocation shapes the delegation policy must leave alone. The probe is not
/// free of side effects: `probe_version` runs `<global soldr> --version` with
/// this process's environment, and a released soldr's front door stages a
/// broker image under the inherited HOME and spawns `broker serve` before it
/// prints its version. That side effect is what made the target-run
/// broker-absent tests find "a broker" running in their isolated homes
/// (#2521 D) — the probe child had just created it.
///
/// * `broker` family — lifecycle commands operate on the invoked image's own
///   endpoint identity; delegating (or even probing) here either swaps which
///   identity is inspected/retired or manufactures the very broker a status
///   probe is asking about. `broker serve` additionally must never re-enter
///   soldr before the bind (the front door already selected this exact image).
/// * flag-shaped first argument (`--version`, `--help`, `-V`) — prints and
///   exits; there is no build for a newer global soldr to own.
fn is_delegation_exempt(raw_args: &[String]) -> bool {
    match raw_args.get(1).map(String::as_str) {
        None => true,
        Some("broker") => true,
        Some(first) => first.starts_with('-'),
    }
}

fn find_global_soldr(current: &Path) -> Option<PathBuf> {
    let current = std::fs::canonicalize(current).ok()?;
    let path = soldr_core::core::EnvKey::Path.get_os()?;
    for directory in std::env::split_paths(&path) {
        let Some(candidate) = executable_in_dir(&directory, "soldr") else {
            continue;
        };
        if std::fs::canonicalize(&candidate).ok().as_ref() != Some(&current) {
            return Some(candidate);
        }
    }
    None
}

fn executable_in_dir(directory: &Path, name: &str) -> Option<PathBuf> {
    let candidate = directory.join(name);
    if candidate.is_file() {
        return Some(candidate);
    }

    // Windows: also try the PATHEXT suffixes (no-op list on other hosts).
    for extension in crate::platform::executable::search::candidate_extensions() {
        let candidate = directory.join(format!("{name}{extension}"));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
fn probe_version_command(binary: &Path) -> std::process::Command {
    crate::tools::soldr::SoldrTool::new(
        crate::tools::soldr::SoldrOptions::new(binary)
            .with_timeout(crate::tools::TimeoutProfile::Probe),
    )
    .plan_command(crate::tools::soldr::SoldrRequest::VersionProbe)
}

async fn probe_version(binary: &Path) -> Option<Version> {
    crate::tools::soldr::SoldrTool::new(
        crate::tools::soldr::SoldrOptions::new(binary)
            .with_timeout(crate::tools::TimeoutProfile::Probe),
    )
    .probe_version()
    .await
    .ok()
}

#[cfg(test)]
fn parse_soldr_version(output: &str) -> Option<Version> {
    crate::tools::soldr::parse_soldr_version(output)
}

fn delegate(binary: &Path, args: &[String]) -> i32 {
    let mut command =
        crate::tools::soldr::SoldrTool::new(crate::tools::soldr::SoldrOptions::new(binary))
            .plan_command(crate::tools::soldr::SoldrRequest::GlobalDelegate {
                forwarded_args: args,
            });

    // Unix execs (replacing this image); Windows spawns and waits. Only
    // the failure path returns here on Unix.
    match crate::platform::process::spawn::exec_or_status(&mut command) {
        Ok(status) => status.code().unwrap_or(1),
        Err(error) => {
            eprintln!(
                "soldr: failed to exec newer global soldr at {}: {error}",
                binary.display()
            );
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delegation_opt_out_only_honours_truthy_values() {
        assert!(!delegation_opted_out(None));
        for off in ["0", "false", "no", "off", "", "maybe"] {
            assert!(!delegation_opted_out(Some(off)), "{off:?} must not opt out");
        }
        for on in ["1", "true", "YES", "on"] {
            assert!(delegation_opted_out(Some(on)), "{on:?} must opt out");
        }
    }

    #[test]
    fn parses_plain_and_v_prefixed_versions() {
        assert_eq!(
            parse_soldr_version("soldr 0.8.19\n"),
            Some(Version::parse("0.8.19").expect("valid semver"))
        );
        assert_eq!(
            parse_soldr_version("soldr v1.0.0-beta.1\n"),
            Some(Version::parse("1.0.0-beta.1").expect("valid semver"))
        );
    }

    #[test]
    fn rejects_non_soldr_or_invalid_output() {
        assert_eq!(parse_soldr_version("cargo 1.2.3\n"), None);
        assert_eq!(parse_soldr_version("soldr latest\n"), None);
    }

    #[test]
    fn broker_family_and_flag_invocations_are_delegation_exempt() {
        for verb in ["serve", "status", "stop", "routes", "remove"] {
            assert!(
                is_delegation_exempt(&["soldr".into(), "broker".into(), verb.into()]),
                "broker {verb} must not probe or delegate"
            );
        }
        for flag in ["--version", "-V", "--help"] {
            assert!(
                is_delegation_exempt(&["soldr".into(), flag.into()]),
                "{flag} must not probe or delegate"
            );
        }
        assert!(is_delegation_exempt(&["soldr".into()]));
        // Ordinary commands still delegate in an opted-in checkout.
        for verb in ["version", "status", "cargo"] {
            assert!(
                !is_delegation_exempt(&["soldr".into(), verb.into()]),
                "{verb} must remain delegable"
            );
        }
    }

    fn v(text: &str) -> Version {
        Version::parse(text).expect("valid semver")
    }

    #[test]
    fn build_metadata_never_makes_a_global_newer() {
        // soldr#4923: the Dell patched override at the same version.
        assert!(!global_is_newer(
            &v("0.9.68+dell.f1417c90fc14"),
            &v("0.9.68")
        ));
        assert!(!global_is_newer(
            &v("0.9.68"),
            &v("0.9.68+dell.f1417c90fc14")
        ));
        assert!(!global_is_newer(&v("0.9.68+dell.a"), &v("0.9.68+dell.b")));
        assert!(!global_is_newer(&v("0.9.68+dell.b"), &v("0.9.68+dell.a")));
        assert!(!global_is_newer(&v("0.9.68"), &v("0.9.68")));
    }

    #[test]
    fn precedence_still_orders_releases_and_prereleases() {
        assert!(global_is_newer(&v("0.9.69"), &v("0.9.68+dell.x")));
        assert!(global_is_newer(&v("0.9.69+dell.x"), &v("0.9.68")));
        assert!(!global_is_newer(&v("0.9.67+dell.x"), &v("0.9.68")));
        // A prerelease is older than its release, newer than the previous one.
        assert!(!global_is_newer(&v("0.9.68-rc.1"), &v("0.9.68")));
        assert!(global_is_newer(&v("0.9.68"), &v("0.9.68-rc.1")));
        assert!(global_is_newer(&v("0.9.68-rc.1"), &v("0.9.67")));
    }

    #[test]
    fn probe_version_command_scrubs_porcelain_and_rustc_wrapper_mirror() {
        let cmd = probe_version_command(Path::new("/usr/local/bin/soldr"));
        let envs: std::collections::HashMap<_, _> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_owned(), v.map(ToOwned::to_owned)))
            .collect();
        for key in [
            "SOLDR_PORCELAIN",
            "RUSTC_WRAPPER",
            "SOLDR_EFFECTIVE_RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
        ] {
            assert_eq!(envs.get(std::ffi::OsStr::new(key)), Some(&None));
        }
        assert_eq!(
            envs.get(std::ffi::OsStr::new("SOLDR_EFFECTIVE_RUSTC_WRAPPER_ORIGIN")),
            Some(&Some(std::ffi::OsString::from("disabled")))
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("SOLDR_GLOBAL_DELEGATING")),
            Some(&Some(std::ffi::OsString::from("1")))
        );
    }
}
