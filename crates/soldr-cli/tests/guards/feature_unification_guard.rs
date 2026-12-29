//! Guard against `[dev-dependencies]` feature-unification splits between
//! `soldr cargo build -p soldr-cli --bin soldr` and workspace test/lint builds
//! (`soldr#5472`).
//!
//! If any workspace member's `[dev-dependencies]` turns on an extra Cargo
//! feature on a shared dependency (such as `kernal-api`, `soldr-cache`, or
//! `soldr-daemon`), Cargo computes a different `-C metadata=` hash for test
//! compilation than for the CLI binary build and recompiles the whole
//! dependency chain from scratch.

use soldr_cli::core::{CommandEnvExt as _, EnvKey};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use crate::common;

/// Critical packages that must never diverge in resolved feature sets between
/// the CLI binary build and workspace test compilation.
const GUARDED_PACKAGES: &[&str] = &[
    "kernal-api",
    "soldr-core",
    "soldr-fetch",
    "soldr-cache",
    "soldr-daemon",
    "soldr-cli",
    "tokio",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BuildScope {
    CliBinary,
    WorkspaceTests,
    HeadlessCliBinary,
    HeadlessWorkspaceTests,
}

impl BuildScope {
    fn cargo_tree_args(self) -> &'static [&'static str] {
        match self {
            Self::CliBinary => &[
                "tree",
                "--color",
                "never",
                "--locked",
                "--offline",
                "-p",
                "soldr-cli",
                "--edges",
                "normal,build",
                "--prefix",
                "none",
                "-f",
                "{p}\t{f}",
            ],
            Self::WorkspaceTests => &[
                "tree",
                "--color",
                "never",
                "--locked",
                "--offline",
                "--workspace",
                "--edges",
                "normal,build,dev",
                "--prefix",
                "none",
                "-f",
                "{p}\t{f}",
            ],
            Self::HeadlessCliBinary => &[
                "tree",
                "--color",
                "never",
                "--locked",
                "--offline",
                "-p",
                "soldr-cli",
                "--no-default-features",
                "--edges",
                "normal,build",
                "--prefix",
                "none",
                "-f",
                "{p}\t{f}",
            ],
            Self::HeadlessWorkspaceTests => &[
                "tree",
                "--color",
                "never",
                "--locked",
                "--offline",
                "--workspace",
                "--no-default-features",
                "--exclude",
                "soldr-ui",
                "--edges",
                "normal,build,dev",
                "--prefix",
                "none",
                "-f",
                "{p}\t{f}",
            ],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PackageFeatureDivergence {
    package: String,
    cli_binary_features: Vec<Vec<String>>,
    workspace_tests_features: Vec<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedFeatureGraph {
    /// Package identifier (`<name> v<version> ...`) -> distinct resolved feature sets.
    /// A package can legitimately appear with two distinct feature sets when it
    /// is compiled for both target (`normal`) and host (`build-dependencies`).
    packages: BTreeMap<String, BTreeSet<Vec<String>>>,
}

impl ResolvedFeatureGraph {
    fn parse_cargo_tree_stdout(stdout: &str) -> Self {
        let mut packages: BTreeMap<String, BTreeSet<Vec<String>>> = BTreeMap::new();
        for line in stdout.lines() {
            let Some((raw_pkg, raw_features)) = line.split_once('\t') else {
                continue;
            };
            let pkg = raw_pkg.trim();
            if pkg.is_empty() {
                continue;
            }
            let cleaned = raw_features
                .trim()
                .strip_suffix(" (*)")
                .unwrap_or(raw_features.trim())
                .trim();
            let cleaned = if cleaned == "(*)" { "" } else { cleaned };
            let mut features: Vec<String> = cleaned
                .split(',')
                .map(str::trim)
                .filter(|feature| !feature.is_empty())
                .map(str::to_owned)
                .collect();
            features.sort();
            features.dedup();
            packages.entry(pkg.to_owned()).or_default().insert(features);
        }
        Self { packages }
    }

    fn contains_package_named(&self, name: &str) -> bool {
        let prefix = format!("{name} v");
        self.packages.keys().any(|pkg| pkg.starts_with(&prefix))
    }
}

fn find_feature_divergences(
    cli_binary: &ResolvedFeatureGraph,
    workspace_tests: &ResolvedFeatureGraph,
) -> Vec<PackageFeatureDivergence> {
    let mut divergences = Vec::new();
    for (package, binary_sets) in &cli_binary.packages {
        let Some(test_sets) = workspace_tests.packages.get(package) else {
            continue;
        };
        if binary_sets != test_sets {
            divergences.push(PackageFeatureDivergence {
                package: package.clone(),
                cli_binary_features: binary_sets.iter().cloned().collect(),
                workspace_tests_features: test_sets.iter().cloned().collect(),
            });
        }
    }
    divergences
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DevDependencyFeatureLeak {
    manifest: String,
    dependency: String,
    extra_features: Vec<String>,
}

fn collect_table_features(
    manifest: &toml::Value,
    section: &str,
) -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let Some(table) = manifest.get(section).and_then(toml::Value::as_table) else {
        return out;
    };
    for (dep, spec) in table {
        let entry = out.entry(dep.clone()).or_default();
        if let Some(features) = spec.get("features").and_then(toml::Value::as_array) {
            for feature in features.iter().filter_map(toml::Value::as_str) {
                entry.insert(feature.to_owned());
            }
        }
    }
    out
}

/// Static check over workspace manifests: any feature requested in
/// `[dev-dependencies]` on a workspace crate (`soldr-*`) or `kernal-api` must
/// already be enabled by some workspace crate's normal `[dependencies]`.
fn find_dev_dep_feature_leaks(
    manifests: &[(String, toml::Value)],
) -> Vec<DevDependencyFeatureLeak> {
    let mut normal_features: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (_, doc) in manifests {
        for (dep, features) in collect_table_features(doc, "dependencies") {
            normal_features.entry(dep).or_default().extend(features);
        }
    }

    let mut leaks = Vec::new();
    for (label, doc) in manifests {
        for (dep, dev_features) in collect_table_features(doc, "dev-dependencies") {
            if !dep.starts_with("soldr-") && dep != "kernal-api" {
                continue;
            }
            let allowed = normal_features.get(&dep);
            let extra: Vec<String> = dev_features
                .into_iter()
                .filter(|feature| !allowed.is_some_and(|set| set.contains(feature)))
                .collect();
            if !extra.is_empty() {
                leaks.push(DevDependencyFeatureLeak {
                    manifest: label.clone(),
                    dependency: dep,
                    extra_features: extra,
                });
            }
        }
    }
    leaks
}

fn load_member_manifests(root: &Path) -> Vec<(String, toml::Value)> {
    let crates_dir = root.join("crates");
    let mut manifests = Vec::new();
    let mut entries: Vec<_> = fs::read_dir(&crates_dir)
        .expect("read crates/")
        .flatten()
        .collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let manifest_path = entry.path().join("Cargo.toml");
        if !manifest_path.is_file() {
            continue;
        }
        let body = fs::read_to_string(&manifest_path).expect("read member Cargo.toml");
        let doc: toml::Value = toml::from_str(&body).expect("parse member Cargo.toml");
        let label = format!("crates/{}/Cargo.toml", entry.file_name().to_string_lossy());
        manifests.push((label, doc));
    }
    manifests
}

fn resolve_graph(root: &Path, scope: BuildScope) -> ResolvedFeatureGraph {
    // Use the resolved real cargo binary with scrubbed outer Soldr env so
    // running inside `soldr ci-test` never trips `SOLDR_TEST_FORBID_TOOLCHAIN_INSTALL`
    // against the root `rust-toolchain.toml` or spawns an unguarded broker.
    let mut command = std::process::Command::new(common::rustup_which("cargo"));
    common::scrub_outer_soldr_env(&mut command);
    let output = command
        .current_dir(root)
        .env_key(EnvKey::CargoTermColor, "never")
        .args(scope.cargo_tree_args())
        .output()
        .expect("run cargo tree");
    assert!(
        output.status.success(),
        "cargo tree ({scope:?}) failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    ResolvedFeatureGraph::parse_cargo_tree_stdout(&String::from_utf8_lossy(&output.stdout))
}

#[test]
fn feature_divergence_checker_flags_synthetic_splits() {
    let binary = ResolvedFeatureGraph::parse_cargo_tree_stdout(
        "kernal-api v0.1.48\tfs,rt\nsoldr-daemon v0.9.70\t\n",
    );
    let tests = ResolvedFeatureGraph::parse_cargo_tree_stdout(
        "kernal-api v0.1.48\tfs,http-test-root,rt,rt-test-util (*)\nsoldr-daemon v0.9.70\ttest-support\n",
    );
    let divergences = find_feature_divergences(&binary, &tests);
    assert_eq!(divergences.len(), 2);
    assert_eq!(divergences[0].package, "kernal-api v0.1.48");
    assert_eq!(divergences[1].package, "soldr-daemon v0.9.70");

    let manifests = vec![
        (
            "crates/soldr-cli/Cargo.toml".into(),
            toml::from_str(
                "[dependencies]\nkernal-api = { workspace = true, features = ['rt'] }\n\
                 [dev-dependencies]\nkernal-api = { workspace = true, features = ['rt-test-util'] }\n\
                 soldr-daemon = { path = '../soldr-daemon', features = ['test-support'] }\n",
            )
            .unwrap(),
        ),
    ];
    let leaks = find_dev_dep_feature_leaks(&manifests);
    assert_eq!(leaks.len(), 2);
}

#[test]
fn dev_dependencies_do_not_enable_unmatched_features_on_shared_crates() {
    let root = common::workspace_root();
    let manifests = load_member_manifests(&root);
    let leaks = find_dev_dep_feature_leaks(&manifests);
    assert!(
        leaks.is_empty(),
        "soldr#5472: [dev-dependencies] must not enable extra features on workspace crates or \
         kernal-api that are absent from normal [dependencies]: {leaks:#?}"
    );
}

#[test]
fn workspace_declares_canonical_cargo_profile() {
    let root = common::workspace_root();
    let parsed = soldr_cli_build::cargo_metadata_canonical::profile_from(&root)
        .expect("root [workspace.metadata.soldr.cargo] must parse cleanly");
    assert!(
        parsed.is_some(),
        "soldr#5472: root Cargo.toml must declare [workspace.metadata.soldr.cargo]"
    );
}

#[test]
fn cli_binary_and_workspace_tests_resolve_identical_feature_sets() {
    let root = common::workspace_root();
    let cli_binary = resolve_graph(&root, BuildScope::CliBinary);
    let workspace_tests = resolve_graph(&root, BuildScope::WorkspaceTests);

    for pkg in GUARDED_PACKAGES {
        assert!(
            cli_binary.contains_package_named(pkg),
            "expected {pkg} in CliBinary feature graph"
        );
        assert!(
            workspace_tests.contains_package_named(pkg),
            "expected {pkg} in WorkspaceTests feature graph"
        );
    }

    let divergences = find_feature_divergences(&cli_binary, &workspace_tests);
    assert!(
        divergences.is_empty(),
        "soldr#5472: resolved Cargo feature sets diverged between `build -p soldr-cli` and \
         `--workspace` test builds ({} diverging package(s)):\n{divergences:#?}",
        divergences.len()
    );
}

#[test]
fn headless_cli_binary_and_workspace_tests_resolve_identical_feature_sets() {
    let root = common::workspace_root();
    let cli_binary = resolve_graph(&root, BuildScope::HeadlessCliBinary);
    let workspace_tests = resolve_graph(&root, BuildScope::HeadlessWorkspaceTests);

    assert!(
        !cli_binary.contains_package_named("soldr-ui"),
        "soldr#5748: headless CliBinary (`--no-default-features`) must not pull in `soldr-ui`"
    );
    assert!(
        !workspace_tests.contains_package_named("soldr-ui"),
        "soldr#5748: headless WorkspaceTests (`--no-default-features --exclude soldr-ui`) \
         must not pull in `soldr-ui`"
    );

    for pkg in GUARDED_PACKAGES {
        assert!(
            cli_binary.contains_package_named(pkg),
            "expected {pkg} in HeadlessCliBinary feature graph"
        );
        assert!(
            workspace_tests.contains_package_named(pkg),
            "expected {pkg} in HeadlessWorkspaceTests feature graph"
        );
    }

    let divergences = find_feature_divergences(&cli_binary, &workspace_tests);
    assert!(
        divergences.is_empty(),
        "soldr#5748: resolved headless Cargo feature sets diverged between \
         `build -p soldr-cli --no-default-features` and \
         `--workspace --no-default-features --exclude soldr-ui` ({} diverging package(s)):\n{divergences:#?}",
        divergences.len()
    );
}
