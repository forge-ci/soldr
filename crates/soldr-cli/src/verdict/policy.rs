//! Declarative verdict key policy (soldr#4952).
//!
//! One classification table drives both environment variables and argv flags
//! using a single vocabulary:
//!
//! - [`KeyClass::Semantic`]: hash the value verbatim (`RUSTFLAGS`, `--features`, `NEXTEST_PROFILE`).
//! - [`KeyClass::Path`]: normalize known roots (`<repo>`, `<soldr>`, `<cargo_home>`,
//!   `<rustup_home>`) before hashing so checkout and root paths never cause false misses.
//! - [`KeyClass::Ignore`]: scheduling or presentation noise (`*_JOBS`, thread counts,
//!   `--color`, `-v`, `--target-dir`, `--timings`).
//! - [`KeyClass::Unknown`]: matched a swept prefix (`CARGO_TARGET_*`, `NEXTEST_*`, …)
//!   without an explicit row; stays in the key *after* path normalization and is
//!   reported as "keyed but unclassified" in `explain` / `SOLDR_VERDICT_DEBUG`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use soldr_core::core::env::{EnvKey, EnvOwner, VerdictKeyClass};

use super::profiles::Profile;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyClass {
    Semantic,
    Path,
    Ignore,
    Unknown,
}

#[derive(Clone, Copy, Debug)]
struct EnvRule {
    pattern: &'static str,
    class: KeyClass,
}

#[derive(Clone, Copy, Debug)]
struct ArgRule {
    flag: &'static str,
    takes_value: bool,
    class: KeyClass,
}

/// Ordered declarative env-var classification table (first match wins).
/// Exact rules and specific suffix patterns precede broad prefix sweeps.
const ENV_POLICY: &[EnvRule] = &[
    // Scheduling / output / target-dir noise (Ignore)
    EnvRule {
        pattern: "CARGO_TARGET_DIR",
        class: KeyClass::Ignore,
    },
    EnvRule {
        pattern: "CARGO_BUILD_JOBS",
        class: KeyClass::Ignore,
    },
    EnvRule {
        pattern: "CARGO_BUILD_TARGET_DIR",
        class: KeyClass::Ignore,
    },
    EnvRule {
        pattern: "CARGO_BUILD_INCREMENTAL",
        class: KeyClass::Ignore,
    },
    EnvRule {
        pattern: "CARGO_TERM_*",
        class: KeyClass::Ignore,
    },
    EnvRule {
        pattern: "NEXTEST_TEST_THREADS",
        class: KeyClass::Ignore,
    },
    EnvRule {
        pattern: "NEXTEST_STATUS_LEVEL",
        class: KeyClass::Ignore,
    },
    EnvRule {
        pattern: "NEXTEST_FINAL_STATUS_LEVEL",
        class: KeyClass::Ignore,
    },
    EnvRule {
        pattern: "NEXTEST_HIDE_PROGRESS_BAR",
        class: KeyClass::Ignore,
    },
    EnvRule {
        pattern: "NEXTEST_NO_CAPTURE",
        class: KeyClass::Ignore,
    },
    // Path-bearing inputs (normalized before hashing)
    EnvRule {
        pattern: "CARGO_TARGET_*_RUNNER",
        class: KeyClass::Path,
    },
    EnvRule {
        pattern: "CARGO_TARGET_*_LINKER",
        class: KeyClass::Path,
    },
    EnvRule {
        pattern: "CLIPPY_CONF_DIR",
        class: KeyClass::Path,
    },
    EnvRule {
        pattern: "CMAKE_SYSROOT",
        class: KeyClass::Path,
    },
    EnvRule {
        pattern: "CMAKE_C_COMPILER",
        class: KeyClass::Path,
    },
    EnvRule {
        pattern: "CMAKE_CXX_COMPILER",
        class: KeyClass::Path,
    },
    EnvRule {
        pattern: "CMAKE_LINKER",
        class: KeyClass::Path,
    },
    EnvRule {
        pattern: "CMAKE_AR",
        class: KeyClass::Path,
    },
    EnvRule {
        pattern: "CMAKE_RANLIB",
        class: KeyClass::Path,
    },
    // pkg-config path/sysroot selection decides build-script probes (soldr#5656)
    EnvRule {
        pattern: "PKG_CONFIG",
        class: KeyClass::Path,
    },
    EnvRule {
        pattern: "PKG_CONFIG_PATH",
        class: KeyClass::Path,
    },
    EnvRule {
        pattern: "PKG_CONFIG_PATH_*",
        class: KeyClass::Path,
    },
    EnvRule {
        pattern: "PKG_CONFIG_LIBDIR",
        class: KeyClass::Path,
    },
    EnvRule {
        pattern: "PKG_CONFIG_LIBDIR_*",
        class: KeyClass::Path,
    },
    EnvRule {
        pattern: "PKG_CONFIG_SYSROOT_DIR",
        class: KeyClass::Path,
    },
    EnvRule {
        pattern: "PKG_CONFIG_SYSROOT_DIR_*",
        class: KeyClass::Path,
    },
    EnvRule {
        pattern: "HOST_PKG_CONFIG_*",
        class: KeyClass::Path,
    },
    EnvRule {
        pattern: "PKG_CONFIG_*",
        class: KeyClass::Semantic,
    },
    // Semantic inputs (hashed verbatim)
    EnvRule {
        pattern: "RUSTFLAGS",
        class: KeyClass::Semantic,
    },
    EnvRule {
        pattern: "CARGO_ENCODED_RUSTFLAGS",
        class: KeyClass::Semantic,
    },
    EnvRule {
        pattern: "RUSTDOCFLAGS",
        class: KeyClass::Semantic,
    },
    EnvRule {
        pattern: "CARGO_ENCODED_RUSTDOCFLAGS",
        class: KeyClass::Semantic,
    },
    EnvRule {
        pattern: "RUSTUP_TOOLCHAIN",
        class: KeyClass::Semantic,
    },
    EnvRule {
        pattern: "RUSTC_BOOTSTRAP",
        class: KeyClass::Semantic,
    },
    EnvRule {
        pattern: "CARGO_BUILD_TARGET",
        class: KeyClass::Semantic,
    },
    EnvRule {
        pattern: "CARGO_BUILD_RUSTFLAGS",
        class: KeyClass::Semantic,
    },
    EnvRule {
        pattern: "CARGO_BUILD_RUSTDOCFLAGS",
        class: KeyClass::Semantic,
    },
    EnvRule {
        pattern: "CARGO_TARGET_*_RUSTFLAGS",
        class: KeyClass::Semantic,
    },
    EnvRule {
        pattern: "CARGO_PROFILE_*",
        class: KeyClass::Semantic,
    },
    EnvRule {
        pattern: "CARGO_UNSTABLE_*",
        class: KeyClass::Semantic,
    },
    EnvRule {
        pattern: "SOLDR_GNU_LINUX_*",
        class: KeyClass::Semantic,
    },
    EnvRule {
        pattern: "SOLDR_MUSL_LINUX_*",
        class: KeyClass::Semantic,
    },
    EnvRule {
        pattern: "NEXTEST_PROFILE",
        class: KeyClass::Semantic,
    },
    EnvRule {
        pattern: "NEXTEST_RETRIES",
        class: KeyClass::Semantic,
    },
    EnvRule {
        pattern: "NEXTEST_RUN_IGNORED",
        class: KeyClass::Semantic,
    },
    // Broad prefix sweeps: anything not classified above lands as `Unknown`
    // (path-normalized, kept in key, and reported visibly).
    EnvRule {
        pattern: "CARGO_BUILD_*",
        class: KeyClass::Unknown,
    },
    EnvRule {
        pattern: "CARGO_TARGET_*",
        class: KeyClass::Unknown,
    },
    EnvRule {
        pattern: "CMAKE_*",
        class: KeyClass::Unknown,
    },
];

/// Declarative argv flag policy (replaces separate `WITH_VALUE`/`FLAGS` lists).
const ARG_POLICY: &[ArgRule] = &[
    ArgRule {
        flag: "--color",
        takes_value: true,
        class: KeyClass::Ignore,
    },
    ArgRule {
        flag: "-j",
        takes_value: true,
        class: KeyClass::Ignore,
    },
    ArgRule {
        flag: "--jobs",
        takes_value: true,
        class: KeyClass::Ignore,
    },
    ArgRule {
        flag: "--target-dir",
        takes_value: true,
        class: KeyClass::Ignore,
    },
    ArgRule {
        flag: "--test-threads",
        takes_value: true,
        class: KeyClass::Ignore,
    },
    ArgRule {
        flag: "-q",
        takes_value: false,
        class: KeyClass::Ignore,
    },
    ArgRule {
        flag: "--quiet",
        takes_value: false,
        class: KeyClass::Ignore,
    },
    ArgRule {
        flag: "-v",
        takes_value: false,
        class: KeyClass::Ignore,
    },
    ArgRule {
        flag: "-vv",
        takes_value: false,
        class: KeyClass::Ignore,
    },
    ArgRule {
        flag: "--verbose",
        takes_value: false,
        class: KeyClass::Ignore,
    },
    ArgRule {
        flag: "--timings",
        takes_value: false,
        class: KeyClass::Ignore,
    },
];

/// Known machine/checkout roots replaced by portable tokens when normalizing
/// [`KeyClass::Path`] and [`KeyClass::Unknown`] values.
#[derive(Clone, Debug, Default)]
pub struct PathRoots {
    pub repo_root: Option<PathBuf>,
    pub soldr_root: Option<PathBuf>,
    pub cargo_home: Option<PathBuf>,
    pub rustup_home: Option<PathBuf>,
}

impl PathRoots {
    pub fn discover(repo_root: &Path) -> Self {
        let soldr_root = crate::core::SoldrPaths::new().ok().map(|p| p.root);
        let homes = crate::core::toolchain_homes::ToolchainEnv::from_process();
        Self {
            repo_root: Some(repo_root.to_path_buf()),
            soldr_root,
            cargo_home: homes.cargo_home.map(PathBuf::from),
            rustup_home: homes.rustup_home.map(PathBuf::from),
        }
    }
}

pub fn pattern_matches(pattern: &str, name: &str) -> bool {
    if let Some((prefix, suffix)) = pattern.split_once('*') {
        name.len() >= prefix.len() + suffix.len()
            && name.starts_with(prefix)
            && name.ends_with(suffix)
    } else {
        name == pattern
    }
}

/// Classify `name` under the unified policy table and `profile`.
/// Returns `None` when `name` is not selected by any rule or profile pattern.
pub fn classify_env(name: &str, profile: &Profile) -> Option<KeyClass> {
    if profile.env_exclude.iter().any(|excluded| excluded == name) {
        return Some(KeyClass::Ignore);
    }
    for rule in ENV_POLICY {
        if pattern_matches(rule.pattern, name) {
            if rule.class == KeyClass::Unknown {
                if let Some(key) = EnvKey::from_name(name) {
                    if key.meta().owner == EnvOwner::Owned {
                        return Some(from_env_key_class(key.verdict_class()));
                    }
                }
            }
            return Some(rule.class);
        }
    }
    let profile_match = profile
        .env
        .iter()
        .find(|pattern| pattern_matches(pattern, name));
    let pattern = profile_match?;
    if let Some(key) = EnvKey::from_name(name) {
        if key.meta().owner == EnvOwner::Owned {
            return Some(from_env_key_class(key.verdict_class()));
        }
    }
    if pattern.contains('*') {
        Some(KeyClass::Unknown)
    } else {
        Some(KeyClass::Semantic)
    }
}

fn from_env_key_class(class: VerdictKeyClass) -> KeyClass {
    match class {
        VerdictKeyClass::Semantic => KeyClass::Semantic,
        VerdictKeyClass::Path => KeyClass::Path,
        VerdictKeyClass::Ignore => KeyClass::Ignore,
    }
}

/// Replace any known machine/checkout root prefixes inside `value` with
/// portable tokens so absolute runner/linker/checkout paths stay invariant
/// across worktrees and hosts (soldr#4952).
pub fn normalize_path_value(value: &str, roots: &PathRoots) -> String {
    let mut normalized = value.replace('\\', "/");
    let mut replacements: Vec<(String, &'static str)> = Vec::new();
    for (root, token) in [
        (roots.repo_root.as_deref(), "<repo>"),
        (roots.soldr_root.as_deref(), "<soldr>"),
        (roots.cargo_home.as_deref(), "<cargo_home>"),
        (roots.rustup_home.as_deref(), "<rustup_home>"),
    ] {
        if let Some(path) = root {
            let raw = path.to_string_lossy().replace('\\', "/");
            let trimmed = raw.trim_end_matches('/').to_string();
            if !trimmed.is_empty() {
                replacements.push((trimmed.clone(), token));
            }
            if let Ok(canon) = path.canonicalize() {
                let canon_s = canon
                    .to_string_lossy()
                    .replace('\\', "/")
                    .trim_end_matches('/')
                    .to_string();
                if !canon_s.is_empty() && canon_s != trimmed {
                    replacements.push((canon_s, token));
                }
            }
        }
    }
    // Longest prefix first so a nested root wins over a parent directory.
    replacements.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
    for (prefix, token) in replacements {
        if normalized.contains(&prefix) {
            normalized = normalized.replace(&prefix, token);
        }
    }
    normalized
}

/// Selected environment variables plus any keys matched only by a swept prefix
/// (`KeyClass::Unknown`) so callers can surface them visibly.
pub struct SelectedEnv {
    pub values: BTreeMap<String, String>,
    pub unclassified: Vec<String>,
}

pub fn select_env(profile: &Profile, all: Vec<(String, String)>, roots: &PathRoots) -> SelectedEnv {
    let mut values = BTreeMap::new();
    let mut unclassified = Vec::new();
    for (name, value) in all {
        let Some(class) = classify_env(&name, profile) else {
            continue;
        };
        match class {
            KeyClass::Ignore => {}
            KeyClass::Semantic => {
                values.insert(name, value);
            }
            KeyClass::Path => {
                values.insert(name, normalize_path_value(&value, roots));
            }
            KeyClass::Unknown => {
                unclassified.push(name.clone());
                values.insert(name, normalize_path_value(&value, roots));
            }
        }
    }
    unclassified.sort();
    unclassified.dedup();
    SelectedEnv {
        values,
        unclassified,
    }
}

/// Normalize cargo argv using [`ARG_POLICY`]. Everything after `--` is kept
/// verbatim as tool arguments.
pub fn normalize_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            out.push(arg.clone());
            out.extend(iter.cloned());
            break;
        }
        let mut ignored = false;
        for rule in ARG_POLICY {
            if rule.class != KeyClass::Ignore {
                continue;
            }
            if rule.takes_value {
                if arg == rule.flag {
                    iter.next();
                    ignored = true;
                    break;
                }
                if arg
                    .strip_prefix(rule.flag)
                    .is_some_and(|rest| rest.starts_with('='))
                {
                    ignored = true;
                    break;
                }
            } else if arg == rule.flag
                || (rule.flag == "--timings" && arg.starts_with("--timings="))
            {
                ignored = true;
                break;
            }
        }
        let short_jobs =
            arg.len() > 2 && arg.starts_with("-j") && arg[2..].bytes().all(|b| b.is_ascii_digit());
        if ignored || short_jobs {
            continue;
        }
        out.push(arg.clone());
    }
    out
}

/// Return sorted component labels that differ between a prior record and the
/// current derivation so gate misses explain themselves (soldr#4952).
pub fn diff_components(
    prior: &BTreeMap<String, String>,
    current: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut changed = Vec::new();
    for (k, v) in current {
        match prior.get(k) {
            Some(prev) if prev == v => {}
            Some(_) => changed.push(format!("{k} changed")),
            None => changed.push(format!("{k} added")),
        }
    }
    for k in prior.keys() {
        if !current.contains_key(k) {
            changed.push(format!("{k} removed"));
        }
    }
    changed.sort();
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// soldr#5656: verdict keys must track `PKG_CONFIG`, `PKG_CONFIG_*`,
    /// `HOST_PKG_CONFIG_*`, and `SOLDR_*_SYSROOT` so changing pkg-config or
    /// sysroot environment invalidates stale stage verdicts.
    #[test]
    fn verdict_env_tracks_pkg_config_and_soldr_sysroot_vars() {
        let profiles = super::super::profiles::builtin();
        let clippy = profiles.iter().find(|p| p.name == "clippy").unwrap();
        let roots = PathRoots::default();
        let base = select_env(clippy, Vec::new(), &roots).values;
        for (name, val) in [
            ("PKG_CONFIG", "/usr/bin/pkg-config"),
            ("PKG_CONFIG_LIBDIR", "/conda/lib/pkgconfig"),
            ("PKG_CONFIG_PATH_x86_64-unknown-linux-gnu", "/sysroot/pc"),
            ("PKG_CONFIG_SYSROOT_DIR", "/sysroot"),
            ("PKG_CONFIG_ALLOW_CROSS", "1"),
            ("HOST_PKG_CONFIG_PATH", "/host/pc"),
            ("SOLDR_GNU_LINUX_SYSROOT", "system"),
            ("SOLDR_MUSL_LINUX_SYSROOT", "vendored"),
        ] {
            let with_var =
                select_env(clippy, vec![(name.to_string(), val.to_string())], &roots).values;
            assert_ne!(
                base, with_var,
                "soldr#5656: verdict env must include {name}"
            );
        }
    }

    #[test]
    fn pkg_config_env_changes_invalidate_verdict_key() {
        let clippy = crate::verdict::profiles::builtin()
            .into_iter()
            .find(|p| p.name == "clippy")
            .unwrap();
        assert_eq!(
            classify_env("PKG_CONFIG_LIBDIR", &clippy),
            Some(KeyClass::Path)
        );
        assert_eq!(
            classify_env("PKG_CONFIG_PATH_x86_64-unknown-linux-gnu", &clippy),
            Some(KeyClass::Path)
        );
        assert_eq!(
            classify_env("PKG_CONFIG_ALLOW_CROSS_x86_64-unknown-linux-gnu", &clippy),
            Some(KeyClass::Semantic)
        );

        let roots = PathRoots {
            soldr_root: Some(PathBuf::from("/home/alice/.soldr")),
            ..PathRoots::default()
        };
        let a = select_env(
            &clippy,
            vec![(
                "PKG_CONFIG_LIBDIR".to_string(),
                "/home/alice/.soldr/bin/syslib/alsa/lib/pkgconfig".to_string(),
            )],
            &roots,
        );
        let b = select_env(
            &clippy,
            vec![(
                "PKG_CONFIG_LIBDIR".to_string(),
                "/usr/lib/x86_64-linux-gnu/pkgconfig".to_string(),
            )],
            &roots,
        );
        assert_eq!(
            a.values.get("PKG_CONFIG_LIBDIR").map(String::as_str),
            Some("<soldr>/bin/syslib/alsa/lib/pkgconfig")
        );
        assert_ne!(a.values, b.values);
    }

    /// A combined pass reads Clippy's configuration and takes its warning
    /// policy from the environment, so both belong to a Dylint verdict.
    #[test]
    fn dylint_verdicts_depend_on_clippy_configuration_and_lint_flags() {
        let dylint = crate::verdict::profiles::builtin()
            .into_iter()
            .find(|p| p.name == "dylint")
            .unwrap();
        assert_eq!(
            classify_env("DYLINT_RUSTFLAGS", &dylint),
            Some(KeyClass::Semantic)
        );
        assert_eq!(
            classify_env("CLIPPY_CONF_DIR", &dylint),
            Some(KeyClass::Path)
        );
        assert!(dylint.inputs.contains(&"**/clippy.toml".to_string()));
    }
}
