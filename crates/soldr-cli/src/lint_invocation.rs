//! Structured Cargo lint invocation builder (forge-ci/soldr#5132).
//!
//! Replaces ad-hoc `Vec<String>` concatenation and in-place `--target`
//! rewriting in `lint_cmd.rs` so generated `cargo clippy` / `cargo dylint`
//! invocations cannot emit duplicate `--workspace`, `--all-targets`, `--lib`,
//! or `--target` flags and never panic on trailing `--target`.

use crate::cargo_metadata_soldr::DylintTarget;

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

/// Validated non-empty target triple for `--target <triple>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TargetTripleSpec(String);

impl TargetTripleSpec {
    pub(crate) fn new(triple: impl Into<String>) -> Option<Self> {
        let raw = triple.into();
        let trimmed = raw.trim();
        (!trimmed.is_empty() && !trimmed.starts_with('-')).then(|| Self(trimmed.to_string()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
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
    pub(crate) target: Option<TargetTripleSpec>,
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
        target_override: Option<TargetTripleSpec>,
        tool_args: Vec<String>,
    ) -> Self {
        let mut parsed = ParsedScope::parse(scope);
        let package_scope = if parsed.packages.is_empty() {
            PackageScope::Workspace {
                exclude: parsed.exclude,
            }
        } else {
            PackageScope::Packages(parsed.packages)
        };
        let target_kinds = if parsed.all_targets {
            TargetKindScope::AllTargets
        } else if !parsed.target_flags.is_empty() {
            TargetKindScope::Explicit(parsed.target_flags)
        } else {
            default_target_kinds
        };
        let target = target_override.or_else(|| parsed.target.take());

        Self {
            tool,
            package_scope,
            target_kinds,
            target,
            features: parsed.features,
            extra_cargo_args: parsed.extra_cargo_args,
            tool_args,
        }
    }

    /// Return a copy of this invocation with its `--target` set to `target`.
    pub(crate) fn with_target(&self, target: TargetTripleSpec) -> Self {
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
pub(crate) fn with_rewritten_target(args: &[String], target: &TargetTripleSpec) -> Vec<String> {
    let is_dylint = soldr_core::cargo_args::first_cargo_subcommand(args) == Some("dylint");
    let mut out = Vec::with_capacity(args.len() + 2);
    let mut idx = 0;
    let mut in_dylint_cargo = false;
    let mut insert_pos = None;

    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--" {
            if is_dylint && !in_dylint_cargo {
                in_dylint_cargo = true;
                out.push(args[idx].clone());
                idx += 1;
                continue;
            }
            insert_pos = Some(out.len());
            out.extend_from_slice(&args[idx..]);
            break;
        }
        if arg == "--target" {
            if args
                .get(idx + 1)
                .is_some_and(|v| !v.is_empty() && !v.starts_with('-'))
            {
                idx += 2;
            } else {
                idx += 1;
            }
            continue;
        }
        if arg.starts_with("--target=") {
            idx += 1;
            continue;
        }
        out.push(args[idx].clone());
        idx += 1;
    }

    let pos = insert_pos.unwrap_or(out.len());
    out.splice(
        pos..pos,
        ["--target".to_string(), target.as_str().to_string()],
    );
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
                let cross = match TargetTripleSpec::new(target) {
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
            let cross = match TargetTripleSpec::new(target) {
                Some(spec) => dylint_inv.with_target(spec).to_cargo_args(),
                None => dylint_inv.to_cargo_args(),
            };
            out.push((format!("dylint --target {target}"), cross));
        }
    }
    Ok(out)
}

#[derive(Default)]
struct ParsedScope {
    packages: Vec<String>,
    exclude: Vec<String>,
    all_targets: bool,
    target_flags: Vec<TargetKindFlag>,
    target: Option<TargetTripleSpec>,
    features: FeatureSelection,
    extra_cargo_args: Vec<String>,
}

impl ParsedScope {
    fn parse(scope: &[String]) -> Self {
        let mut out = Self::default();
        let mut idx = 0;
        while idx < scope.len() {
            let arg = scope[idx].as_str();
            if arg == "--" {
                break;
            }
            if let Some(step) = out.consume_flag(scope, idx) {
                idx += step;
            } else {
                out.extra_cargo_args.push(scope[idx].clone());
                idx += 1;
            }
        }
        out
    }

    fn consume_flag(&mut self, scope: &[String], idx: usize) -> Option<usize> {
        let arg = scope[idx].as_str();
        match arg {
            "--workspace" | "--all" => Some(1),
            "--all-targets" => {
                self.all_targets = true;
                Some(1)
            }
            "--lib" => {
                push_unique(&mut self.target_flags, TargetKindFlag::Lib);
                Some(1)
            }
            "--bins" => {
                push_unique(&mut self.target_flags, TargetKindFlag::Bins);
                Some(1)
            }
            "--tests" => {
                push_unique(&mut self.target_flags, TargetKindFlag::Tests);
                Some(1)
            }
            "--benches" => {
                push_unique(&mut self.target_flags, TargetKindFlag::Benches);
                Some(1)
            }
            "--examples" => {
                push_unique(&mut self.target_flags, TargetKindFlag::Examples);
                Some(1)
            }
            "--all-features" => {
                self.features.all_features = true;
                Some(1)
            }
            "--no-default-features" => {
                self.features.no_default_features = true;
                Some(1)
            }
            _ => self.consume_value_flag(scope, idx),
        }
    }

    fn consume_value_flag(&mut self, scope: &[String], idx: usize) -> Option<usize> {
        if let Some(step) = self.consume_package_or_target_flag(scope, idx) {
            return Some(step);
        }
        if let Some((val, step)) = take_opt_value(scope, idx, "--bin") {
            push_unique(&mut self.target_flags, TargetKindFlag::Bin(val));
            return Some(step);
        }
        if let Some((val, step)) = take_opt_value(scope, idx, "--test") {
            push_unique(&mut self.target_flags, TargetKindFlag::Test(val));
            return Some(step);
        }
        if let Some((val, step)) = take_opt_value(scope, idx, "--bench") {
            push_unique(&mut self.target_flags, TargetKindFlag::Bench(val));
            return Some(step);
        }
        if let Some((val, step)) = take_opt_value(scope, idx, "--example") {
            push_unique(&mut self.target_flags, TargetKindFlag::Example(val));
            return Some(step);
        }
        if let Some((val, step)) = take_opt_value(scope, idx, "--features")
            .or_else(|| take_opt_value(scope, idx, "-F"))
            .or_else(|| {
                scope[idx]
                    .strip_prefix("-F")
                    .filter(|rest| !rest.is_empty())
                    .map(|rest| (rest.to_string(), 1))
            })
        {
            push_unique(&mut self.features.features, val);
            return Some(step);
        }
        None
    }

    fn consume_package_or_target_flag(&mut self, scope: &[String], idx: usize) -> Option<usize> {
        let arg = scope[idx].as_str();
        if let Some((val, step)) = take_opt_value(scope, idx, "--package")
            .or_else(|| take_opt_value(scope, idx, "-p"))
            .or_else(|| {
                arg.strip_prefix("-p")
                    .filter(|rest| !rest.is_empty())
                    .map(|rest| (rest.to_string(), 1))
            })
        {
            push_unique(&mut self.packages, val);
            return Some(step);
        }
        if let Some((val, step)) = take_opt_value(scope, idx, "--exclude") {
            push_unique(&mut self.exclude, val);
            return Some(step);
        }
        if arg == "--target" {
            if let Some(val) = scope
                .get(idx + 1)
                .filter(|v| !v.is_empty() && !v.starts_with('-'))
            {
                if let Some(spec) = TargetTripleSpec::new(val) {
                    self.target = Some(spec);
                }
                return Some(2);
            }
            return Some(1);
        }
        if let Some(val) = arg.strip_prefix("--target=") {
            if let Some(spec) = TargetTripleSpec::new(val) {
                self.target = Some(spec);
            }
            return Some(1);
        }
        None
    }
}

fn take_opt_value(scope: &[String], idx: usize, flag: &str) -> Option<(String, usize)> {
    let arg = scope[idx].as_str();
    if arg == flag {
        let val = scope.get(idx + 1).filter(|v| *v != "--")?;
        return Some((val.clone(), 2));
    }
    let val = arg.strip_prefix(flag)?.strip_prefix('=')?;
    Some((val.to_string(), 1))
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
            TargetTripleSpec::new("x86_64-pc-windows-msvc"),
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
            keep_prior_target
                .target
                .as_ref()
                .map(TargetTripleSpec::as_str),
            Some("aarch64-apple-darwin")
        );
    }

    #[test]
    fn with_rewritten_target_handles_equals_and_trailing_dangling_target() {
        let target = TargetTripleSpec::new("x86_64-pc-windows-msvc").expect("target");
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
    }
}
