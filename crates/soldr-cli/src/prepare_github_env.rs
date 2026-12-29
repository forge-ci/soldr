//! GitHub Actions environment-file export for `soldr prepare`.

use std::path::Path;

use crate::core::{SoldrError, TargetSpec, TargetTriple};

fn parse_base_spec(raw: &str) -> (Option<TargetTriple>, TargetSpec) {
    let trimmed = raw.trim();
    if let Ok(triple) = TargetTriple::parse_ignoring_glibc_floor(trimmed) {
        return (Some(triple), TargetSpec::Known(triple));
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Ok(triple) = TargetTriple::parse_ignoring_glibc_floor(&lower) {
        return (Some(triple), TargetSpec::Known(triple));
    }
    (None, TargetSpec::from_stored(trimmed))
}

/// Whether `soldr prepare` / `soldr env` is exporting for the host itself
/// ([`Self::Native`]) or for a cross target ([`Self::Cross`]).
///
/// Global host-wide environment variables (`CC`, `CXX`, `AR`, `RANLIB`, and
/// `CARGO_ENCODED_RUSTFLAGS`) can ONLY be emitted for [`Self::Native`].
/// Cross-target exports keep flags target-scoped (`CARGO_TARGET_<TRIPLE>_*`)
/// so host-only build scripts and proc-macro probes never inherit foreign
/// target flags (soldr#4597, soldr#5133).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TargetScope {
    Native(TargetSpec),
    Cross {
        host: TargetSpec,
        target: TargetSpec,
    },
}

impl TargetScope {
    pub(crate) fn resolve(host: &str, target: &str) -> Self {
        let (host_triple, host_spec) = parse_base_spec(host);
        let (target_triple, target_spec) = parse_base_spec(target);
        let is_native = match (host_triple, target_triple) {
            (Some(h), Some(t)) => h == t,
            _ => target.trim().eq_ignore_ascii_case(host.trim()),
        };
        if is_native {
            Self::Native(host_spec)
        } else {
            Self::Cross {
                host: host_spec,
                target: target_spec,
            }
        }
    }

    pub(crate) fn resolve_triple(host: TargetTriple, target: TargetTriple) -> Self {
        if host == target {
            Self::Native(TargetSpec::Known(host))
        } else {
            Self::Cross {
                host: TargetSpec::Known(host),
                target: TargetSpec::Known(target),
            }
        }
    }

    pub(crate) fn for_current_host(target: &str) -> Self {
        Self::resolve(crate::pyo3_detect::host_triple(), target)
    }

    pub(crate) fn for_current_host_triple(target: TargetTriple) -> Self {
        let host = crate::pyo3_detect::host_triple();
        match TargetTriple::from_triple(host) {
            Ok(host_triple) => Self::resolve_triple(host_triple, target),
            Err(_) => Self::resolve(host, target.as_str()),
        }
    }

    #[cfg(test)]
    pub(crate) fn native(triple: &str) -> Self {
        Self::Native(parse_base_spec(triple).1)
    }

    #[cfg(test)]
    pub(crate) fn cross(host: &str, target: &str) -> Self {
        Self::Cross {
            host: parse_base_spec(host).1,
            target: parse_base_spec(target).1,
        }
    }
}

pub(crate) fn append_env(path: Option<&Path>, key: &str, value: &str) -> Result<(), SoldrError> {
    if let Some(path) = path {
        use std::io::Write;

        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|error| SoldrError::Other(format!("open {}: {error}", path.display())))?;
        writeln!(file, "{key}={value}")
            .map_err(|error| SoldrError::Other(format!("write {}: {error}", path.display())))?;
    }
    Ok(())
}

/// The complete prepared environment as ordered `(key, value)` pairs —
/// the ONE computation both `soldr env` and `soldr prepare --github-env`
/// project (soldr#2304). Before this, `soldr env` had a second, divergent
/// env (a hardcoded linker guess that contradicted the blessed prep) and
/// the GitHub path was the only complete one.
///
/// Side effect, deliberately kept: resolved env vars and the merged PATH
/// are `set_var` into this process as they are computed, because
/// `encoded_rustflags_for_prep` merges from the process environment and
/// callers (prepare, build) rely on the applied state. Both surfaces are
/// short-lived CLI verbs, so the mutation is process-local by design.
const HOST_GLOBAL_EXPORT_KEYS: &[&str] = &["CARGO_ENCODED_RUSTFLAGS", "CC", "CXX", "AR", "RANLIB"];

pub(crate) fn exported_env_pairs(
    prep: &crate::blessed_build::BlessedPrep,
    scope: &TargetScope,
) -> Result<Vec<(String, String)>, SoldrError> {
    let cwd = std::env::current_dir().ok();
    exported_env_pairs_in(prep, scope, cwd.as_deref())
}

pub(crate) fn exported_env_pairs_in(
    prep: &crate::blessed_build::BlessedPrep,
    scope: &TargetScope,
    workspace_dir: Option<&Path>,
) -> Result<Vec<(String, String)>, SoldrError> {
    let mut pairs = crate::target_lifecycle::resolved_env_for_workspace(prep, workspace_dir);
    // Cross-target exports must stay strictly target-scoped: Cargo also builds
    // host-only build scripts and proc-macros, so global CC/CXX/AR/RANLIB and
    // global CARGO_ENCODED_RUSTFLAGS may ONLY be emitted for Native targets
    // (soldr#4597, soldr#5133). Strip any host-global key defensively before
    // applying to process env so a future prep producer cannot leak them.
    if matches!(scope, TargetScope::Cross { .. }) {
        pairs.retain(|(key, _)| !HOST_GLOBAL_EXPORT_KEYS.contains(&key.as_str()));
    }
    // Compute encoded rustflags BEFORE `apply_plan_env` mutates process env,
    // using the exact same workspace `.cargo/config.toml` + ambient pipeline
    // (`ADV-7-09`) so `soldr prepare --github-env` matches `soldr cargo build`.
    let native_encoded = match scope {
        TargetScope::Native(_) => {
            crate::target_lifecycle::encoded_rustflags_for_prep_in(prep, workspace_dir)
        }
        TargetScope::Cross { .. } => None,
    };
    crate::target_lifecycle::apply_plan_env(&pairs)?;
    match scope {
        TargetScope::Native(_) => {
            for (source, alias) in [
                ("CMAKE_C_COMPILER", "CC"),
                ("CMAKE_CXX_COMPILER", "CXX"),
                ("CMAKE_AR", "AR"),
                ("CMAKE_RANLIB", "RANLIB"),
            ] {
                if let Some((_, value)) = prep.env.iter().find(|(key, _)| key == source) {
                    pairs.push((alias.to_string(), value.clone()));
                }
            }
            if let Some(encoded) = native_encoded {
                pairs.push(("CARGO_ENCODED_RUSTFLAGS".to_string(), encoded));
            }
        }
        TargetScope::Cross { .. } => {}
    }
    let mut path_dirs = prep.path_prefix();
    if !path_dirs.is_empty() {
        if let Some(current) = crate::core::EnvKey::Path.get_os() {
            path_dirs.extend(std::env::split_paths(&current));
        }
        let path_value = std::env::join_paths(path_dirs)
            .map(|path| path.to_string_lossy().into_owned())
            .map_err(|error| {
                SoldrError::Other(format!("failed to build prepared PATH: {error}"))
            })?;
        crate::core::EnvKey::Path.set_var(&path_value);
        pairs.push(("PATH".to_string(), path_value));
    }
    Ok(pairs)
}

/// Write the exported pairs to the GitHub env file (when given) and
/// return them. Returning the same list the file received is the
/// soldr#2304 guardrail: `soldr env` and this writer cannot drift
/// because there is exactly one computation.
pub(crate) fn apply_blessed_prep_env(
    github_env_path: Option<&Path>,
    prep: &crate::blessed_build::BlessedPrep,
    scope: &TargetScope,
) -> Result<Vec<(String, String)>, SoldrError> {
    let pairs = exported_env_pairs(prep, scope)?;
    for (key, value) in &pairs {
        append_env(github_env_path, key, value)?;
    }
    if !prep.cargo_args.is_empty() {
        eprintln!(
            "soldr prepare: note: target uses Cargo --config syslib overrides; \
             `soldr build` applies those automatically"
        );
    }
    Ok(pairs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TEST_PROCESS_ENV_LOCK as ENV_LOCK;

    /// soldr#2304 guardrail: the GitHub env file receives exactly the
    /// pairs `exported_env_pairs` computes — `soldr env` projects the
    /// same function, so the two surfaces cannot drift.
    #[test]
    fn github_env_file_matches_exported_pairs_exactly() {
        let _lock = ENV_LOCK.lock();
        let saved_path = crate::core::EnvKey::Path.get_os();
        let _compiler = crate::EnvVarGuard::remove(crate::core::EnvKey::CmakeCCompiler);
        let _cc = crate::EnvVarGuard::remove(
            crate::core::EnvFamily::Cc.target_underscored("x86_64-unknown-linux-gnu"),
        );

        let prep = crate::blessed_build::BlessedPrep {
            env: vec![
                (
                    "CMAKE_C_COMPILER".to_string(),
                    "/toolchain/bin/cc".to_string(),
                ),
                (
                    "CC_x86_64_unknown_linux_gnu".to_string(),
                    "/toolchain/bin/cc".to_string(),
                ),
            ],
            path_dirs: vec![std::path::PathBuf::from("/toolchain/bin")],
            ..Default::default()
        };

        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let file = tmp.path().join("github.env");
        let pairs = apply_blessed_prep_env(
            Some(&file),
            &prep,
            &TargetScope::for_current_host("made-up-cross-triple"),
        )
        .expect("apply");
        let written = std::fs::read_to_string(&file).expect("read env file");
        let expected: String = pairs
            .iter()
            .map(|(key, value)| format!("{key}={value}\n"))
            .collect();
        assert_eq!(written, expected);

        // Cross triple: no host-only aliases; PATH merged last.
        assert!(!pairs.iter().any(|(key, _)| key == "CC"));
        let (last_key, last_value) = pairs.last().expect("has PATH");
        assert_eq!(last_key, "PATH");
        assert!(last_value.contains("toolchain"));

        // Host triple: the conventional aliases appear for external tools.
        match &saved_path {
            Some(value) => crate::core::EnvKey::Path.set_var(value),
            None => crate::core::EnvKey::Path.remove_var(),
        }
        let host_pairs = exported_env_pairs(
            &prep,
            &TargetScope::for_current_host(crate::pyo3_detect::host_triple()),
        )
        .expect("pairs");
        assert!(host_pairs
            .iter()
            .any(|(key, value)| key == "CC" && value == "/toolchain/bin/cc"));

        match saved_path {
            Some(value) => crate::core::EnvKey::Path.set_var(value),
            None => crate::core::EnvKey::Path.remove_var(),
        }
    }

    #[test]
    fn cross_target_never_exports_global_encoded_rustflags_or_host_aliases() {
        let _lock = ENV_LOCK.lock();
        let target_env =
            crate::core::EnvFamily::CargoTargetRustflags.target("x86_64-pc-windows-msvc");
        let _target = crate::EnvVarGuard::remove(&target_env);
        let _global = crate::EnvVarGuard::remove(crate::core::EnvKey::Rustflags);
        let _encoded = crate::EnvVarGuard::remove(crate::core::EnvKey::CargoEncodedRustflags);

        let prep = crate::blessed_build::BlessedPrep {
            env: vec![
                (
                    "CMAKE_C_COMPILER".to_string(),
                    "/toolchain/bin/clang".to_string(),
                ),
                (
                    "CARGO_ENCODED_RUSTFLAGS".to_string(),
                    "-C\u{1f}link-arg=/BAD".to_string(),
                ),
                ("CC".to_string(), "/toolchain/bin/clang".to_string()),
                (
                    target_env.name().to_string(),
                    "-C link-arg=/LIBPATH:/soldr/sdk".to_string(),
                ),
            ],
            ..Default::default()
        };

        let pairs = exported_env_pairs(
            &prep,
            &TargetScope::cross("x86_64-unknown-linux-gnu", "x86_64-pc-windows-msvc"),
        )
        .expect("pairs");
        assert!(
            !pairs
                .iter()
                .any(|(key, _)| key == "CARGO_ENCODED_RUSTFLAGS"),
            "cross-target export must never emit global CARGO_ENCODED_RUSTFLAGS: {pairs:?}"
        );
        for forbidden in ["CC", "CXX", "AR", "RANLIB"] {
            assert!(
                !pairs.iter().any(|(key, _)| key == forbidden),
                "cross-target export must never emit global {forbidden}: {pairs:?}"
            );
        }
    }

    #[test]
    fn glibc_floored_host_triple_resolves_as_native_scope() {
        let scope =
            TargetScope::resolve("x86_64-unknown-linux-gnu", "x86_64-unknown-linux-gnu.2.17");
        assert!(
            matches!(scope, TargetScope::Native(_)),
            "glibc-floored native target must resolve as Native, got {scope:?}"
        );

        let cross =
            TargetScope::resolve("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu.2.17");
        assert!(
            matches!(cross, TargetScope::Cross { .. }),
            "different arch with glibc floor must resolve as Cross, got {cross:?}"
        );
    }

    #[test]
    fn adv_7_09_exported_env_pairs_merges_workspace_cargo_config_rustflags() {
        let _lock = ENV_LOCK.lock();
        let target_env =
            crate::core::EnvFamily::CargoTargetRustflags.target("x86_64-unknown-linux-gnu");
        let _g_target = crate::EnvVarGuard::remove(&target_env);
        let _g_global = crate::EnvVarGuard::remove(crate::core::EnvKey::Rustflags);
        let _g_encoded = crate::EnvVarGuard::remove(crate::core::EnvKey::CargoEncodedRustflags);

        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
        std::fs::create_dir_all(tmp.path().join(".cargo")).expect("mkdir .cargo");
        std::fs::write(
            tmp.path().join(".cargo/config.toml"),
            "[build]\nrustflags = [\"--cfg\", \"tokio_unstable\"]\n",
        )
        .expect("write config.toml");

        let prep = crate::blessed_build::BlessedPrep {
            env: vec![(
                target_env.name().to_string(),
                "-C link-arg=--sysroot=/catalogue/sysroot".to_string(),
            )],
            ..Default::default()
        };
        let pairs = exported_env_pairs_in(
            &prep,
            &TargetScope::native("x86_64-unknown-linux-gnu"),
            Some(tmp.path()),
        )
        .expect("exported pairs");
        let target_val = pairs
            .iter()
            .find(|(k, _)| k == target_env.name())
            .map(|(_, v)| v.as_str())
            .expect("target rustflags exported");
        assert!(
            target_val.contains("--cfg tokio_unstable"),
            "ADV-7-09: workspace .cargo/config.toml rustflags missing from target key: {target_val}"
        );
        let encoded_val = pairs
            .iter()
            .find(|(k, _)| k == "CARGO_ENCODED_RUSTFLAGS")
            .map(|(_, v)| v.as_str())
            .expect("native encoded rustflags exported");
        let tokens: Vec<_> = encoded_val.split('\u{1f}').collect();
        assert!(
            tokens.windows(2).any(|p| p == ["--cfg", "tokio_unstable"]),
            "ADV-7-09: workspace .cargo/config.toml rustflags missing from encoded flags: {tokens:?}"
        );
    }
}
