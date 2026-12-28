//! Structured Cargo lint invocation builder (forge-ci/soldr#5132).
//!
//! Replaces ad-hoc `Vec<String>` concatenation and in-place `--target`
//! rewriting in `lint_cmd.rs` so generated `cargo clippy` / `cargo dylint`
//! invocations cannot emit duplicate `--workspace`, `--all-targets`, `--lib`,
//! or `--target` flags and never panic on trailing `--target`.

use crate::cargo_metadata_soldr::DylintTarget;
use crate::core::TargetSpec;
use soldr_core::cargo_args::{
    insert_before_separator, strip_flag, CargoInvocation, CargoSubcommand, WholeTargetKind,
};

/// Which Cargo lint driver is being invoked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LintCargoTool {
    Clippy,
    Dylint,
}

/// Package selection for a lint invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PackageScope {
    Workspace { exclude: Vec<String> },
    Packages(Vec<String>),
}

/// Individual Cargo target-kind selector flag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TargetKindFlag {
    Lib,
    Bins,
    Tests,
    Benches,
    Examples,
    Bin(String),
    Test(String),
    Bench(String),
    Example(String),
}

impl TargetKindFlag {
    fn from_dylint_target(target: DylintTarget) -> Option<Self> {
        match target {
            DylintTarget::Lib => Some(Self::Lib),
            DylintTarget::Bins => Some(Self::Bins),
            DylintTarget::Tests => Some(Self::Tests),
            DylintTarget::Benches => Some(Self::Benches),
            DylintTarget::Examples => Some(Self::Examples),
            DylintTarget::AllTargets => None,
        }
    }

    fn push_args(&self, out: &mut Vec<String>) {
        match self {
            Self::Lib => out.push("--lib".into()),
            Self::Bins => out.push("--bins".into()),
            Self::Tests => out.push("--tests".into()),
            Self::Benches => out.push("--benches".into()),
            Self::Examples => out.push("--examples".into()),
            Self::Bin(name) => out.extend(["--bin".into(), name.clone()]),
            Self::Test(name) => out.extend(["--test".into(), name.clone()]),
            Self::Bench(name) => out.extend(["--bench".into(), name.clone()]),
            Self::Example(name) => out.extend(["--example".into(), name.clone()]),
        }
    }
}

/// Target-kind breadth for a lint invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TargetKindScope {
    AllTargets,
    Explicit(Vec<TargetKindFlag>),
}

impl TargetKindScope {
    pub(crate) fn from_dylint_targets(targets: Option<&[DylintTarget]>) -> Self {
        match targets {
            Some(list) if !list.is_empty() && !list.contains(&DylintTarget::AllTargets) => {
                let mut flags = Vec::with_capacity(list.len());
                for &target in list {
                    if let Some(flag) = TargetKindFlag::from_dylint_target(target) {
                        push_unique(&mut flags, flag);
                    }
                }
                Self::Explicit(flags)
            }
            _ => Self::AllTargets,
        }
    }
}

/// Parse a validated non-flag target specification for `--target <triple>`.
pub(crate) fn parse_target_spec(raw: &str) -> Option<TargetSpec> {
    let trimmed = raw.trim();
    if trimmed.starts_with('-') {
        return None;
    }
    TargetSpec::parse(trimmed).ok()
}

/// Feature selection flags for a lint invocation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct FeatureSelection {
    pub(crate) all_features: bool,
    pub(crate) no_default_features: bool,
    pub(crate) features: Vec<String>,
}

/// Typed Cargo lint command whose `.to_cargo_args()` cannot emit duplicate
/// `--workspace`, `--all-targets`, `--lib`, or `--target` flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CargoLintInvocation {
    pub(crate) tool: LintCargoTool,
    pub(crate) package_scope: PackageScope,
    pub(crate) target_kinds: TargetKindScope,
    pub(crate) target: Option<TargetSpec>,
    pub(crate) features: FeatureSelection,
    pub(crate) extra_cargo_args: Vec<String>,
    pub(crate) tool_args: Vec<String>,
}

impl CargoLintInvocation {
    /// Build a structured lint invocation from raw user scope flags, a default
    /// target-kind scope (used only when `scope` specifies no target selector),
    /// an optional target override, and trailing tool args (for Clippy).
    pub(crate) fn from_scope(
        tool: LintCargoTool,
        scope: &[String],
        default_target_kinds: TargetKindScope,
        target_override: Option<TargetSpec>,
        tool_args: Vec<String>,
    ) -> Self {
        let mut synthetic = Vec::with_capacity(scope.len() + 1);
        synthetic.push("check".to_string());
        synthetic.extend(scope.iter().cloned());
        let parsed = CargoInvocation::parse(&synthetic);

        let mut packages = Vec::new();
        for pkg in &parsed.packages.packages {
            push_unique(&mut packages, pkg.clone());
        }
        let mut exclude = Vec::new();
        for pkg in &parsed.packages.excludes {
            push_unique(&mut exclude, pkg.clone());
        }
        let package_scope = if packages.is_empty() {
            PackageScope::Workspace { exclude }
        } else {
            PackageScope::Packages(packages)
        };

        let target_kinds = if parsed.target_kinds.all_targets() {
            TargetKindScope::AllTargets
        } else {
            let mut flags = Vec::new();
            for kind in &parsed.target_kinds.whole {
                match kind {
                    WholeTargetKind::Lib => push_unique(&mut flags, TargetKindFlag::Lib),
                    WholeTargetKind::Bins => push_unique(&mut flags, TargetKindFlag::Bins),
                    WholeTargetKind::Tests => push_unique(&mut flags, TargetKindFlag::Tests),
                    WholeTargetKind::Benches => push_unique(&mut flags, TargetKindFlag::Benches),
                    WholeTargetKind::Examples => push_unique(&mut flags, TargetKindFlag::Examples),
                    WholeTargetKind::AllTargets | WholeTargetKind::Doc => {}
                }
            }
            for name in &parsed.target_kinds.bin_names {
                push_unique(&mut flags, TargetKindFlag::Bin(name.clone()));
            }
            for name in &parsed.target_kinds.test_names {
                push_unique(&mut flags, TargetKindFlag::Test(name.clone()));
            }
            for name in &parsed.target_kinds.bench_names {
                push_unique(&mut flags, TargetKindFlag::Bench(name.clone()));
            }
            for name in &parsed.target_kinds.example_names {
                push_unique(&mut flags, TargetKindFlag::Example(name.clone()));
            }
            if flags.is_empty() {
                default_target_kinds
            } else {
                TargetKindScope::Explicit(flags)
            }
        };

        let parsed_target = parsed
            .targets
            .iter()
            .rev()
            .find(|spec| !spec.as_str().starts_with('-'))
            .cloned();
        let target = target_override.or(parsed_target);

        let mut feature_list = Vec::new();
        for feat in &parsed.features.features {
            push_unique(&mut feature_list, feat.clone());
        }
        let features = FeatureSelection {
            all_features: parsed.features.all_features,
            no_default_features: parsed.features.no_default_features,
            features: feature_list,
        };

        let pre_sep_len = parsed
            .passthrough_separator
            .map_or(scope.len(), |sep| sep.saturating_sub(1));
        let extra_cargo_args = extract_extra_cargo_args(&scope[..pre_sep_len]);

        Self {
            tool,
            package_scope,
            target_kinds,
            target,
            features,
            extra_cargo_args,
            tool_args,
        }
    }

    /// Return a copy of this invocation with its `--target` set to `target`.
    pub(crate) fn with_target(&self, target: TargetSpec) -> Self {
        let mut copy = self.clone();
        copy.target = Some(target);
        copy
    }

    /// Render the canonical Cargo argv for this lint invocation.
    pub(crate) fn to_cargo_args(&self) -> Vec<String> {
        let mut args = match self.tool {
            LintCargoTool::Clippy => vec!["clippy".into()],
            LintCargoTool::Dylint => vec!["dylint".into(), "--all".into(), "--".into()],
        };
        match &self.package_scope {
            PackageScope::Workspace { exclude } => {
                args.push("--workspace".into());
                for pkg in exclude {
                    args.extend(["--exclude".into(), pkg.clone()]);
                }
            }
            PackageScope::Packages(packages) => {
                for pkg in packages {
                    args.extend(["--package".into(), pkg.clone()]);
                }
            }
        }
        match &self.target_kinds {
            TargetKindScope::AllTargets => args.push("--all-targets".into()),
            TargetKindScope::Explicit(flags) => {
                for flag in flags {
                    flag.push_args(&mut args);
                }
            }
        }
        if let Some(target) = &self.target {
            args.extend(["--target".into(), target.as_str().to_string()]);
        }
        if self.features.all_features {
            args.push("--all-features".into());
        }
        if self.features.no_default_features {
            args.push("--no-default-features".into());
        }
        for feature in &self.features.features {
            args.extend(["--features".into(), feature.clone()]);
        }
        args.extend(self.extra_cargo_args.iter().cloned());
        if !self.tool_args.is_empty() {
            args.push("--".into());
            args.extend(self.tool_args.iter().cloned());
        }
        args
    }
}

/// Rewrite or append `--target <triple>` on an already-rendered Cargo/Dylint
/// argv (e.g. from `canonical::scoped_args`), removing both `--target <val>`
/// and `--target=<val>` forms and safely handling a trailing dangling `--target`.
pub(crate) fn with_rewritten_target(args: &[String], target: &TargetSpec) -> Vec<String> {
    let parsed = CargoInvocation::parse(args);
    let is_dylint = matches!(parsed.subcommand, Some(CargoSubcommand::Dylint));
    let (prefix, cargo_slice, prepend_subcommand) = if is_dylint {
        match parsed.passthrough_separator {
            Some(sep) => (&args[..=sep], &args[sep + 1..], true),
            None => (&[][..], args, false),
        }
    } else {
        (&[][..], args, parsed.subcommand.is_none())
    };
    let cleaned = strip_target_flags_from_cargo_slice(cargo_slice, prepend_subcommand);
    let rewritten = insert_before_separator(&cleaned, &["--target".to_string(), target.triple()]);
    let mut out = Vec::with_capacity(prefix.len() + rewritten.len());
    out.extend_from_slice(prefix);
    out.extend(rewritten);
    out
}

/// Render the host and optional cross-target Dylint steps cleanly without
/// duplicating flags or risking OOB panics when rewriting `--target`.
pub(crate) fn build_dylint_steps(
    scope: &[String],
    compiler_scope: &[String],
    cross_targets: &[String],
    cross_dylint: bool,
    profile: Option<&crate::cargo_metadata_canonical::CanonicalProfile>,
    dylint_targets: Option<&[DylintTarget]>,
    has_selector: impl Fn(&[String]) -> bool,
) -> Result<Vec<(String, Vec<String>)>, crate::core::SoldrError> {
    let mut out = Vec::new();
    if let Some(profile) = profile {
        let mut dylint_scope = scope.to_vec();
        if !has_selector(&dylint_scope) {
            if let Some(targets) = dylint_targets {
                dylint_scope.extend(targets.iter().map(|target| target.cargo_flag().to_string()));
            }
        }
        let mut dylint = vec!["dylint".into(), "--all".into(), "--".into()];
        dylint.extend(
            crate::cargo_front_door::canonical::scoped_args(
                profile,
                crate::cargo_front_door::canonical::CompilingVerb::Check,
                &crate::core::TargetTriple::host()?.triple(),
                &dylint_scope,
            )
            .into_iter()
            .skip(1),
        );
        out.push(("dylint".to_string(), dylint.clone()));
        if cross_dylint {
            for target in cross_targets {
                let cross = match parse_target_spec(target) {
                    Some(spec) => with_rewritten_target(&dylint, &spec),
                    None => dylint.clone(),
                };
                out.push((format!("dylint --target {target}"), cross));
            }
        }
        return Ok(out);
    }

    let dylint_inv = CargoLintInvocation::from_scope(
        LintCargoTool::Dylint,
        compiler_scope,
        TargetKindScope::from_dylint_targets(dylint_targets),
        None,
        Vec::new(),
    );
    out.push(("dylint".to_string(), dylint_inv.to_cargo_args()));
    if cross_dylint {
        for target in cross_targets {
            let cross = match parse_target_spec(target) {
                Some(spec) => dylint_inv.with_target(spec).to_cargo_args(),
                None => dylint_inv.to_cargo_args(),
            };
            out.push((format!("dylint --target {target}"), cross));
        }
    }
    Ok(out)
}

fn strip_target_flags_from_cargo_slice(
    cargo_slice: &[String],
    prepend_subcommand: bool,
) -> Vec<String> {
    let (parsed, offset) = if prepend_subcommand {
        let mut synth = Vec::with_capacity(cargo_slice.len() + 1);
        synth.push("check".to_string());
        synth.extend(cargo_slice.iter().cloned());
        (CargoInvocation::parse(&synth), 1usize)
    } else {
        (CargoInvocation::parse(cargo_slice), 0usize)
    };
    let limit = parsed
        .passthrough_separator
        .map_or(cargo_slice.len(), |sep| sep.saturating_sub(offset));
    let mut drop_mask = vec![false; cargo_slice.len()];
    for targ in &parsed.spans.target_args {
        let start = targ.span.start.saturating_sub(offset);
        let end = targ.span.end.saturating_sub(offset).min(limit);
        for slot in &mut drop_mask[start..end] {
            *slot = true;
        }
    }
    // Also drop dangling `--target` or empty `--target=` strictly before `--`.
    for (idx, arg) in cargo_slice[..limit].iter().enumerate() {
        if !drop_mask[idx] && (arg == "--target" || arg == "--target=") {
            drop_mask[idx] = true;
        }
    }
    cargo_slice
        .iter()
        .enumerate()
        .filter(|&(idx, _)| !drop_mask[idx])
        .map(|(_, arg)| arg.clone())
        .collect()
}

fn extract_extra_cargo_args(pre_sep_scope: &[String]) -> Vec<String> {
    let mut out = strip_target_flags_from_cargo_slice(pre_sep_scope, true);
    for flag in [
        "--workspace",
        "--all",
        "--all-targets",
        "--lib",
        "--bins",
        "--tests",
        "--benches",
        "--examples",
        "--all-features",
        "--no-default-features",
    ] {
        out = strip_flag(&out, flag, false).0;
    }
    for flag in [
        "--bin",
        "--test",
        "--bench",
        "--example",
        "--exclude",
        "--package",
        "-p",
        "--features",
        "-F",
    ] {
        out = strip_flag(&out, flag, true).0;
    }
    // After stripping `-p`/`-F` (separate and `=` forms) and `--package`/`--features`,
    // any remaining token starting with `-p` or `-F` is an attached short form (`-p<pkg>`, `-F<feat>`).
    out.retain(|arg| !arg.starts_with("-p") && !arg.starts_with("-F"));
    out
}

fn push_unique<T: PartialEq>(list: &mut Vec<T>, item: T) {
    if !list.contains(&item) {
        list.push(item);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn invocation_builder_prevents_duplicate_flags_and_handles_targets() {
        let inv = CargoLintInvocation::from_scope(
            LintCargoTool::Clippy,
            &s(&[
                "--workspace",
                "--lib",
                "--lib",
                "--all-features",
                "--all-features",
                "--target=old-target",
            ]),
            TargetKindScope::AllTargets,
            parse_target_spec("x86_64-pc-windows-msvc"),
            s(&["-D", "warnings"]),
        );
        assert_eq!(
            inv.to_cargo_args(),
            s(&[
                "clippy",
                "--workspace",
                "--lib",
                "--target",
                "x86_64-pc-windows-msvc",
                "--all-features",
                "--",
                "-D",
                "warnings",
            ])
        );

        let keep_prior_target = CargoLintInvocation::from_scope(
            LintCargoTool::Clippy,
            &s(&["--target", "aarch64-apple-darwin", "--target="]),
            TargetKindScope::AllTargets,
            None,
            s(&["-D", "warnings"]),
        );
        assert_eq!(
            keep_prior_target.target.as_ref().map(TargetSpec::as_str),
            Some("aarch64-apple-darwin")
        );
    }

    #[test]
    fn with_rewritten_target_handles_equals_and_trailing_dangling_target() {
        let target = parse_target_spec("x86_64-pc-windows-msvc").expect("target");
        assert_eq!(
            with_rewritten_target(
                &s(&[
                    "dylint",
                    "--all",
                    "--",
                    "--workspace",
                    "--target=old-target"
                ]),
                &target
            ),
            s(&[
                "dylint",
                "--all",
                "--",
                "--workspace",
                "--target",
                "x86_64-pc-windows-msvc"
            ])
        );
        assert_eq!(
            with_rewritten_target(
                &s(&["dylint", "--all", "--", "--workspace", "--target"]),
                &target
            ),
            s(&[
                "dylint",
                "--all",
                "--",
                "--workspace",
                "--target",
                "x86_64-pc-windows-msvc"
            ])
        );
        assert_eq!(
            with_rewritten_target(
                &s(&[
                    "clippy",
                    "--workspace",
                    "--target=old",
                    "--",
                    "-D",
                    "warnings"
                ]),
                &target
            ),
            s(&[
                "clippy",
                "--workspace",
                "--target",
                "x86_64-pc-windows-msvc",
                "--",
                "-D",
                "warnings"
            ])
        );
        // Dangling `--target` before another flag must not swallow that flag,
        // and `--target` after `--` must remain untouched.
        assert_eq!(
            with_rewritten_target(
                &s(&[
                    "clippy",
                    "--workspace",
                    "--target",
                    "--lib",
                    "--",
                    "--target=kept"
                ]),
                &target
            ),
            s(&[
                "clippy",
                "--workspace",
                "--lib",
                "--target",
                "x86_64-pc-windows-msvc",
                "--",
                "--target=kept"
            ])
        );
    }

    #[test]
    fn from_scope_handles_attached_short_flags_double_dash_and_target_spec_validation() {
        // Attached `-p<pkg>` / `-F<feat>`, `--` barrier, and invalid target with
        // internal whitespace (rejected by canonical `TargetSpec::parse`).
        let inv = CargoLintInvocation::from_scope(
            LintCargoTool::Clippy,
            &s(&[
                "-psoldr-cli",
                "-Fserde",
                "--target",
                "aarch64-apple-darwin",
                "--target=bad target",
                "--locked",
                "--",
                "-pspoof",
                "-Fspoof",
                "--target=x86_64-unknown-linux-musl",
            ]),
            TargetKindScope::AllTargets,
            None,
            s(&["-D", "warnings"]),
        );
        assert_eq!(inv.package_scope, PackageScope::Packages(s(&["soldr-cli"])));
        assert_eq!(inv.features.features, s(&["serde"]));
        assert_eq!(
            inv.target.as_ref().map(|t| t.as_str()),
            Some("aarch64-apple-darwin")
        );
        assert_eq!(inv.extra_cargo_args, s(&["--locked"]));
    }
}
