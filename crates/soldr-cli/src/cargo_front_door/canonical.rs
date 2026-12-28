//! Syntactic Cargo selection comparison. No resolution or subprocesses.
use crate::cargo_metadata_canonical::{
    sorted, CanonicalFeatures, CanonicalPackages, CanonicalProfile, CanonicalTarget, CanonicalUnify,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompilingVerb {
    Check,
    Clippy,
    Test,
    Build,
    NextestRun,
    NextestArchive,
}

impl CompilingVerb {
    pub(crate) fn from_args(args: &[String]) -> Option<Self> {
        use soldr_core::cargo_args::{
            BuiltinCargoVerb, CargoInvocation, CargoSubcommand, NextestVerb,
        };
        match CargoInvocation::parse(args).subcommand? {
            CargoSubcommand::Builtin(BuiltinCargoVerb::Check) => Some(Self::Check),
            CargoSubcommand::Builtin(BuiltinCargoVerb::Clippy) => Some(Self::Clippy),
            CargoSubcommand::Builtin(BuiltinCargoVerb::Test) => Some(Self::Test),
            CargoSubcommand::Builtin(BuiltinCargoVerb::Build) => Some(Self::Build),
            CargoSubcommand::Nextest(NextestVerb::Run) => Some(Self::NextestRun),
            CargoSubcommand::Nextest(NextestVerb::Archive) => Some(Self::NextestArchive),
            CargoSubcommand::Builtin(_)
            | CargoSubcommand::Nextest(_)
            | CargoSubcommand::Chef(_)
            | CargoSubcommand::Dylint
            | CargoSubcommand::Watch { .. }
            | CargoSubcommand::KnownTool(_)
            | CargoSubcommand::Unknown(_) => None,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::Clippy => "clippy",
            Self::Test => "test",
            Self::Build => "build",
            Self::NextestRun => "nextest run",
            Self::NextestArchive => "nextest archive",
        }
    }

    /// Verbs that compile test binaries. `nextest archive` builds every test
    /// binary the archive ships, so it belongs here with the two runners.
    pub(crate) fn tests(self) -> bool {
        matches!(self, Self::Test | Self::NextestRun | Self::NextestArchive)
    }
}

#[derive(Debug, Clone)]
#[expect(clippy::struct_excessive_bools, reason = "baseline, soldr#5136")]
pub(crate) struct Selection {
    pub features: CanonicalFeatures,
    pub default_features: bool,
    pub packages: CanonicalPackages,
    pub exclude: Vec<String>,
    pub dev_targets: bool,
    pub target_explicit: bool,
    pub clippy_args: Vec<String>,
    verb: CompilingVerb,
    doc_tests: bool,
    members: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Drift {
    pub field: &'static str,
    pub found: String,
    pub canonical: String,
}

impl Selection {
    pub(crate) fn from_args(verb: CompilingVerb, args: &[String], members: &[String]) -> Self {
        Self::parse(
            verb,
            args,
            members,
            crate::core::EnvKey::CargoBuildTarget.get_os().is_some(),
        )
    }

    fn parse(verb: CompilingVerb, args: &[String], members: &[String], build_target: bool) -> Self {
        let parsed = soldr_core::cargo_args::CargoInvocation::parse(args);
        let members = sorted(members.to_vec());
        let features = if parsed.features.all_features {
            CanonicalFeatures::All
        } else {
            CanonicalFeatures::Explicit(sorted(parsed.features.split_feature_names()))
        };
        let explicit_packages = sorted(parsed.packages.packages.clone());
        let packages = if !explicit_packages.is_empty() {
            if explicit_packages == members {
                CanonicalPackages::Workspace
            } else {
                CanonicalPackages::Explicit(explicit_packages)
            }
        } else if parsed.packages.workspace || members.len() == 1 {
            CanonicalPackages::Workspace
        } else {
            CanonicalPackages::Explicit(Vec::new())
        };
        let doc_tests = verb == CompilingVerb::Test && parsed.target_kinds.doc();
        let target_selector = parsed.target_kinds.has_non_doc_selector() || doc_tests;
        // Breadth, not dev-dependency activation: a test verb with no target
        // selector builds every test target, exactly like `--all-targets`
        // does for the other verbs. (Dev-dependencies are on for *any* test
        // verb, so they cannot distinguish these two shapes -- but they are
        // the reason the difference costs a rebuild.)
        let dev_targets =
            parsed.target_kinds.selects_dev_target_kinds() || (verb.tests() && !target_selector);
        let clippy_args = if verb == CompilingVerb::Clippy {
            parsed.passthrough_args(args).to_vec()
        } else {
            Vec::new()
        };
        let target_explicit = build_target || parsed.has_explicit_target_flag();
        Self {
            features,
            default_features: !parsed.features.no_default_features,
            packages,
            exclude: sorted(parsed.packages.excludes),
            dev_targets,
            target_explicit,
            clippy_args,
            verb,
            doc_tests,
            members,
        }
    }

    pub(crate) fn drift(&self, profile: &CanonicalProfile) -> Vec<Drift> {
        let drift = self.compare(profile);
        if drift.is_empty() {
            return drift;
        }
        for alternate in &profile.alternates {
            let mut candidate = profile.clone();
            if let Some(features) = &alternate.features {
                candidate.features = features.clone();
            }
            if let Some(default_features) = alternate.default_features {
                candidate.default_features = default_features;
            }
            if let Some(packages) = &alternate.packages {
                candidate.packages = packages.clone();
                if matches!(packages, CanonicalPackages::Explicit(_)) {
                    candidate.exclude.clear();
                }
            }
            if let Some(exclude) = &alternate.exclude {
                candidate.exclude = sorted(exclude.clone());
            }
            if let Some(dev_targets) = alternate.dev_targets {
                candidate.dev_targets = dev_targets;
            }
            if let Some(args) = &alternate.clippy_args {
                candidate.clippy_args = args.clone();
            }
            if self.compare(&candidate).is_empty() {
                return Vec::new();
            }
        }
        drift
    }

    fn compare(&self, profile: &CanonicalProfile) -> Vec<Drift> {
        let mut drift = Vec::new();
        if profile.unify != CanonicalUnify::Workspace
            && self.package_set(&self.packages, &self.exclude)
                != self.package_set(&profile.packages, &profile.exclude)
        {
            drift.push(Drift {
                field: "packages",
                found: package_flags(&self.packages, &self.exclude),
                canonical: package_flags(&profile.packages, &profile.exclude),
            });
        }
        // Keep the diagnostic order stable: packages, features, defaults, dev targets, target, Clippy.
        let mut compare = |field, found: String, canonical: String| {
            if found != canonical {
                drift.push(Drift {
                    field,
                    found,
                    canonical,
                });
            }
        };
        compare(
            "features",
            feature_description(&self.features),
            feature_description(&profile.features),
        );
        compare(
            "default-features",
            self.default_features.to_string(),
            profile.default_features.to_string(),
        );
        // Doctests form their own rustdoc family and Cargo forbids combining
        // --doc with target-kind flags. Keep the remaining axes canonical.
        if !self.doc_tests {
            compare(
                "dev-targets",
                self.dev_targets.to_string(),
                profile.dev_targets.to_string(),
            );
        }
        compare(
            "target",
            target_description(self.target_explicit).into(),
            target_description(profile.target == CanonicalTarget::ExplicitHost).into(),
        );
        if self.verb == CompilingVerb::Clippy {
            compare(
                "clippy args",
                self.clippy_args.join(" "),
                profile.clippy_args.join(" "),
            );
        }
        drift
    }

    fn package_set(&self, packages: &CanonicalPackages, exclude: &[String]) -> Vec<String> {
        let selected = match packages {
            CanonicalPackages::Workspace => &self.members,
            CanonicalPackages::Explicit(packages) => packages,
        };
        sorted(
            selected
                .iter()
                .filter(|name| !exclude.contains(name))
                .cloned()
                .collect(),
        )
    }
}

fn target_description(explicit: bool) -> &'static str {
    if explicit {
        "explicit-host"
    } else {
        "implicit"
    }
}

fn feature_description(features: &CanonicalFeatures) -> String {
    match features {
        CanonicalFeatures::All => "all".into(),
        CanonicalFeatures::Explicit(features) if features.is_empty() => "none".into(),
        CanonicalFeatures::Explicit(features) => sorted(features.clone()).join(","),
    }
}

pub(super) fn package_flags(packages: &CanonicalPackages, exclude: &[String]) -> String {
    let mut flags = match packages {
        CanonicalPackages::Workspace => vec!["--workspace".into()],
        CanonicalPackages::Explicit(packages) if packages.is_empty() => {
            vec!["default packages".into()]
        }
        CanonicalPackages::Explicit(packages) => sorted(packages.clone())
            .iter()
            .map(|p| format!("-p {p}"))
            .collect(),
    };
    flags.extend(exclude.iter().map(|p| format!("--exclude {p}")));
    flags.join(" ")
}

/// Cargo argv shared by entrypoints and the diagnostic renderer. Keep values
/// intact: a Clippy argument can contain whitespace.
pub(crate) fn args(profile: &CanonicalProfile, verb: CompilingVerb, host: &str) -> Vec<String> {
    let mut parts: Vec<String> = verb.name().split_whitespace().map(str::to_owned).collect();
    match &profile.packages {
        CanonicalPackages::Workspace => parts.push("--workspace".into()),
        CanonicalPackages::Explicit(packages) => {
            for package in sorted(packages.clone()) {
                parts.extend(["-p".into(), package]);
            }
        }
    }
    for package in &profile.exclude {
        parts.extend(["--exclude".into(), package.clone()]);
    }
    match &profile.features {
        CanonicalFeatures::All => parts.push("--all-features".into()),
        CanonicalFeatures::Explicit(features) if !features.is_empty() => {
            parts.extend(["--features".into(), features.join(",")]);
        }
        CanonicalFeatures::Explicit(_) => {}
    }
    if !profile.default_features {
        parts.push("--no-default-features".into());
    }
    if profile.dev_targets {
        parts.push("--all-targets".into());
    } else if verb.tests() {
        parts.extend(["--lib".into(), "--bins".into()]);
    }
    if profile.target == CanonicalTarget::ExplicitHost {
        parts.extend(["--target".into(), host.into()]);
    }
    if verb == CompilingVerb::Clippy && !profile.clippy_args.is_empty() {
        parts.push("--".into());
        parts.extend(profile.clippy_args.clone());
    }
    parts
}

/// Explicit caller scope remains visible to normal front-door enforcement.
pub(crate) fn scoped_args(
    profile: &CanonicalProfile,
    verb: CompilingVerb,
    host: &str,
    scope: &[String],
) -> Vec<String> {
    let base = args(profile, verb, host);
    soldr_core::cargo_args::apply_canonical_scope(&base, scope)
}

pub(crate) fn command(profile: &CanonicalProfile, verb: CompilingVerb, host: &str) -> String {
    let mut parts: Vec<String> = vec!["soldr".into(), "cargo".into()];
    parts.extend(args(profile, verb, host).iter().map(|arg| {
        if arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-/.,:=+".contains(c))
            && !arg.is_empty()
        {
            arg.clone()
        } else {
            crate::linker_shim::shell_single_quote(arg)
        }
    }));
    parts.join(" ")
}

#[cfg(test)]
#[path = "canonical_tests.rs"]
mod tests;
