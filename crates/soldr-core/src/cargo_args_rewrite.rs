//! Typed Cargo invocation domain models and span-indexed argument rewriting.
//!
//! All rewrite and splice helpers operate strictly on the Cargo-owned prefix
//! ahead of `CargoInvocation::passthrough_separator` (`--`) so forwarded
//! binary/test/clippy arguments after `--` can never be mutated or misread.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::ops::Range;

use crate::cargo_args::{CargoInvocation, CargoSubcommand};
use crate::cargo_args_types::NonEmptyString;
use crate::core::{TargetSpec, TargetTriple};

/// Half-open argv index span (`start..end`) occupied by one parsed flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ArgSpan {
    pub start: usize,
    pub end: usize,
}

impl ArgSpan {
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    pub const fn range(self) -> Range<usize> {
        self.start..self.end
    }
}

/// How a value-taking flag was spelled in argv.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FlagValueStyle {
    /// Separate value token (`--target <triple>`, `-p <pkg>`).
    Separate,
    /// Inline equals form (`--target=<triple>`, `--package=<pkg>`).
    InlineEquals,
    /// Attached short flag (`-p<pkg>`, `-F<feat>`).
    AttachedShort,
}

/// One parsed `--target` option with its exact argv span and spelling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetArg {
    pub span: ArgSpan,
    pub style: FlagValueStyle,
    pub raw: String,
    pub spec: Option<TargetSpec>,
}

/// Whole-kind target selectors accepted by Cargo before `--`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WholeTargetKind {
    Lib,
    Bins,
    Tests,
    Benches,
    Examples,
    AllTargets,
    Doc,
}

/// Parsed target-kind selectors (`--lib`, `--bins`, `--bin <name>`, etc.).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TargetKindSelection {
    pub whole: BTreeSet<WholeTargetKind>,
    pub bin_names: Vec<String>,
    pub test_names: Vec<String>,
    pub bench_names: Vec<String>,
    pub example_names: Vec<String>,
    /// True when any non-`--lib`, non-`--doc` target selector token appeared
    /// (including a dangling `--test`/`--bin`/`--bench`/`--example` with no value).
    pub has_non_lib_selector: bool,
}

impl TargetKindSelection {
    pub fn lib(&self) -> bool {
        self.whole.contains(&WholeTargetKind::Lib)
    }

    pub fn bins(&self) -> bool {
        self.whole.contains(&WholeTargetKind::Bins)
    }

    pub fn tests(&self) -> bool {
        self.whole.contains(&WholeTargetKind::Tests)
    }

    pub fn benches(&self) -> bool {
        self.whole.contains(&WholeTargetKind::Benches)
    }

    pub fn examples(&self) -> bool {
        self.whole.contains(&WholeTargetKind::Examples)
    }

    pub fn all_targets(&self) -> bool {
        self.whole.contains(&WholeTargetKind::AllTargets)
    }

    pub fn doc(&self) -> bool {
        self.whole.contains(&WholeTargetKind::Doc)
    }

    /// True when any target-kind selector (including `--doc`) was specified.
    pub fn has_any(&self) -> bool {
        !self.whole.is_empty() || self.has_non_lib_selector
    }

    /// True when any target-kind selector other than `--doc` was specified.
    pub fn has_non_doc_selector(&self) -> bool {
        self.whole.iter().any(|kind| *kind != WholeTargetKind::Doc) || self.has_non_lib_selector
    }

    /// True when a whole-kind dev target selector (`--all-targets`, `--tests`,
    /// `--benches`, `--examples`) is active.
    pub fn selects_dev_target_kinds(&self) -> bool {
        self.all_targets() || self.tests() || self.benches() || self.examples()
    }

    /// True when `--lib` was specified without any non-`--lib` target selector.
    pub fn is_lib_only(&self) -> bool {
        self.lib()
            && !self.bins()
            && !self.tests()
            && !self.benches()
            && !self.examples()
            && !self.all_targets()
            && !self.has_non_lib_selector
    }
}

/// Package and workspace selectors parsed before `--`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageSelection {
    pub workspace: bool,
    pub packages: Vec<String>,
    pub excludes: Vec<String>,
    pub has_package_flag: bool,
    pub has_exclude_flag: bool,
}

impl PackageSelection {
    /// True when any `-p`/`--package`/`--exclude` flag appeared before `--`.
    pub fn has_narrowing_flag(&self) -> bool {
        self.has_package_flag
            || self.has_exclude_flag
            || !self.packages.is_empty()
            || !self.excludes.is_empty()
    }

    /// True when `--workspace`/`--all` is set with no package/exclude narrowing.
    pub fn selects_workspace_only(&self) -> bool {
        self.workspace && !self.has_narrowing_flag()
    }
}

/// Feature selection flags parsed before `--`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CargoFeatureFlags {
    pub all_features: bool,
    pub no_default_features: bool,
    /// Raw `--features` / `-F` values in argv order.
    pub features: Vec<String>,
}

impl CargoFeatureFlags {
    /// Individual feature tokens split on commas and ASCII whitespace.
    pub fn split_feature_names(&self) -> Vec<String> {
        let mut out = Vec::new();
        for raw in &self.features {
            out.extend(
                raw.split(|c: char| c == ',' || c.is_whitespace())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            );
        }
        out
    }

    /// True when `--all-features`, `--features`, or `-F` appeared.
    pub fn has_explicit_features(&self) -> bool {
        self.all_features || !self.features.is_empty()
    }
}

/// Network and lockfile constraint flags parsed before `--`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CargoOfflineFlags {
    pub offline: bool,
    pub locked: bool,
    pub frozen: bool,
}

/// Typed Cargo `--message-format` value.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CargoMessageFormat {
    Human,
    Short,
    Json,
    JsonRenderDiagnostics,
    JsonDiagnosticShort,
    JsonDiagnosticRenderedAnsi,
    Other(NonEmptyString),
}

impl CargoMessageFormat {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "" => None,
            "human" => Some(Self::Human),
            "short" => Some(Self::Short),
            "json" => Some(Self::Json),
            "json-render-diagnostics" => Some(Self::JsonRenderDiagnostics),
            "json-diagnostic-short" => Some(Self::JsonDiagnosticShort),
            "json-diagnostic-rendered-ansi" => Some(Self::JsonDiagnosticRenderedAnsi),
            other => NonEmptyString::new(other).map(Self::Other),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Human => "human",
            Self::Short => "short",
            Self::Json => "json",
            Self::JsonRenderDiagnostics => "json-render-diagnostics",
            Self::JsonDiagnosticShort => "json-diagnostic-short",
            Self::JsonDiagnosticRenderedAnsi => "json-diagnostic-rendered-ansi",
            Self::Other(raw) => raw.as_str(),
        }
    }

    pub fn is_json(&self) -> bool {
        match self {
            Self::Json
            | Self::JsonRenderDiagnostics
            | Self::JsonDiagnosticShort
            | Self::JsonDiagnosticRenderedAnsi => true,
            Self::Human | Self::Short => false,
            Self::Other(raw) => raw.as_str().starts_with("json"),
        }
    }
}

/// Typed Cargo `--color` choice.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CargoColorChoice {
    Auto,
    Always,
    Never,
    Other(NonEmptyString),
}

impl CargoColorChoice {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "" => None,
            "auto" => Some(Self::Auto),
            "always" => Some(Self::Always),
            "never" => Some(Self::Never),
            other => NonEmptyString::new(other).map(Self::Other),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Auto => "auto",
            Self::Always => "always",
            Self::Never => "never",
            Self::Other(raw) => raw.as_str(),
        }
    }
}

/// Exact pre-`--` argv spans and presence flags recorded during parsing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InvocationSpans {
    /// Pre-`--` `--target` options in argv order.
    pub target_args: Vec<TargetArg>,
    /// Pre-`--` `--config` flag spans in argv order.
    pub config_flags: Vec<ArgSpan>,
    /// Pre-`--` `--workspace` / `--all` flag spans in argv order.
    pub workspace_flags: Vec<ArgSpan>,
    /// True when any `--target` / `--target=` token appeared before `--`.
    pub explicit_target_flag_present: bool,
    /// True when any `--target-dir` flag appeared (including dylint cargo slice).
    pub target_dir_flag_present: bool,
    /// True when any `-C` flag appeared before `--`.
    pub change_dir_flag_present: bool,
}

/// Miscellaneous boolean flags parsed outside the core structs to stay
/// concise and avoid flat flag soup.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InvocationFlags {
    pub fix: bool,
    pub nextest_skips_execution: bool,
}

/// Rewrite every pre-`--` `--target` value in `args` via `transform`,
/// preserving `--target=<val>` vs `--target <val>` spelling.
///
/// Borrows `args` without allocating when no target value changes.
/// Never crosses `--`.
pub fn rewrite_targets<'a>(
    args: &'a [String],
    mut transform: impl FnMut(&str) -> Option<String>,
) -> Cow<'a, [String]> {
    let parsed = CargoInvocation::parse(args);
    let mut replacements: Vec<(usize, String)> = Vec::new();
    for target in &parsed.spans.target_args {
        if let Some(updated) = transform(&target.raw) {
            if updated != target.raw {
                match target.style {
                    FlagValueStyle::InlineEquals => {
                        replacements.push((target.span.start, format!("--target={updated}")));
                    }
                    FlagValueStyle::Separate => {
                        if target.span.start + 1 < target.span.end {
                            replacements.push((target.span.start + 1, updated));
                        }
                    }
                    FlagValueStyle::AttachedShort => {}
                }
            }
        }
    }
    if replacements.is_empty() {
        return Cow::Borrowed(args);
    }
    let mut out = args.to_vec();
    for (idx, value) in replacements {
        out[idx] = value;
    }
    Cow::Owned(out)
}

/// In-place counterpart of [`rewrite_targets`]. Returns `true` if any token changed.
pub fn rewrite_targets_in_place(
    args: &mut [String],
    mut transform: impl FnMut(&str) -> Option<String>,
) -> bool {
    let parsed = CargoInvocation::parse(args);
    let mut changed = false;
    for target in &parsed.spans.target_args {
        if let Some(updated) = transform(&target.raw) {
            if updated != target.raw {
                match target.style {
                    FlagValueStyle::InlineEquals => {
                        args[target.span.start] = format!("--target={updated}");
                        changed = true;
                    }
                    FlagValueStyle::Separate => {
                        if target.span.start + 1 < target.span.end {
                            args[target.span.start + 1] = updated;
                            changed = true;
                        }
                    }
                    FlagValueStyle::AttachedShort => {}
                }
            }
        }
    }
    changed
}

/// Strip `.major.minor[.patch]` glibc floor suffixes from pre-`--` `--target`
/// arguments, borrowing when nothing needs stripping. Never crosses `--`.
pub fn strip_glibc_floors(args: &[String]) -> Cow<'_, [String]> {
    rewrite_targets(args, glibc_floor_base)
}

/// In-place counterpart of [`strip_glibc_floors`]. Returns `true` if any token changed.
pub fn strip_glibc_floors_in_place(args: &mut [String]) -> bool {
    rewrite_targets_in_place(args, glibc_floor_base)
}

fn glibc_floor_base(raw: &str) -> Option<String> {
    let (triple, floor) = TargetTriple::parse_with_optional_glibc_floor(raw).ok()?;
    floor.map(|_| triple.as_str().to_owned())
}

/// Strip every occurrence of `flag` (plus its value when `takes_value` is true,
/// including `flag=<value>`) strictly before `--`. Never crosses `--`.
///
/// Returns `(rewritten_args, stripped_any)`.
pub fn strip_flag(args: &[String], flag: &str, takes_value: bool) -> (Vec<String>, bool) {
    let parsed = CargoInvocation::parse(args);
    let limit = parsed.passthrough_separator.unwrap_or(args.len());
    let mut out = Vec::with_capacity(args.len());
    let mut stripped = false;
    let mut idx = 0;

    while idx < limit {
        let arg = args[idx].as_str();
        if arg == flag {
            stripped = true;
            if takes_value && idx + 1 < limit {
                idx += 2;
            } else {
                idx += 1;
            }
            continue;
        }
        if takes_value
            && arg
                .strip_prefix(flag)
                .is_some_and(|rest| rest.starts_with('='))
        {
            stripped = true;
            idx += 1;
            continue;
        }
        out.push(args[idx].clone());
        idx += 1;
    }

    out.extend_from_slice(&args[limit..]);
    (out, stripped)
}

/// Insert `extra` strictly before `--` (or at the end when no `--` is present).
pub fn insert_before_separator(args: &[String], extra: &[String]) -> Vec<String> {
    if extra.is_empty() {
        return args.to_vec();
    }
    let parsed = CargoInvocation::parse(args);
    let pos = parsed.passthrough_separator.unwrap_or(args.len());
    let mut out = Vec::with_capacity(args.len() + extra.len());
    out.extend_from_slice(&args[..pos]);
    out.extend_from_slice(extra);
    out.extend_from_slice(&args[pos..]);
    out
}

/// Partition `args` into `(non_config_args, config_args)`, preserving order
/// and never crossing `--`.
pub fn extract_config_args(args: &[String]) -> (Vec<String>, Vec<String>) {
    let parsed = CargoInvocation::parse(args);
    if parsed.spans.config_flags.is_empty() {
        return (args.to_vec(), Vec::new());
    }
    let mut rest = Vec::with_capacity(args.len());
    let mut configs = Vec::new();
    let mut cursor = 0;
    for span in &parsed.spans.config_flags {
        rest.extend_from_slice(&args[cursor..span.start]);
        configs.extend_from_slice(&args[span.range()]);
        cursor = span.end;
    }
    rest.extend_from_slice(&args[cursor..]);
    (rest, configs)
}

/// Insert Cargo global options (`--config`, etc.) at the legally valid
/// position around Cargo and `cargo-nextest` subcommands.
///
/// - For `cargo nextest <run|list|archive>`, inserts immediately after the
///   inner nextest verb so nextest's top-level parser does not reject
///   `--config` (soldr#2037, soldr#2493).
/// - For ordinary Cargo subcommands carrying post-subcommand `--config`,
///   consolidates all `--config` flags after the subcommand so Clap's
///   `global = true` parser does not silently drop pre-subcommand `--config`
///   values (soldr#5688).
/// - Otherwise inserts ahead of the subcommand (never past `--`).
pub fn insert_global_args(args: &[String], global_args: &[String]) -> Vec<String> {
    if global_args.is_empty() {
        return args.to_vec();
    }
    let parsed = CargoInvocation::parse(args);
    if let (Some(CargoSubcommand::Nextest(verb)), Some(verb_idx)) =
        (&parsed.subcommand, parsed.subverb_index)
    {
        if verb.accepts_cargo_config() {
            let mut out = args.to_vec();
            let insert_at = verb_idx + 1;
            out.splice(insert_at..insert_at, global_args.iter().cloned());
            return out;
        }
    }

    if let Some(sub_idx) = parsed.subcommand_index {
        let is_wrapper_sub = matches!(
            parsed.subcommand,
            Some(CargoSubcommand::Nextest(_) | CargoSubcommand::Dylint)
        );
        let injecting_config = CargoInvocation::parse(global_args).has_config_before_separator();
        let has_post_sub_config = parsed
            .spans
            .config_flags
            .iter()
            .any(|span| span.start > sub_idx);
        if !is_wrapper_sub && injecting_config && has_post_sub_config {
            let (leading_non_config, leading_configs) = extract_config_args(&args[..sub_idx]);
            let mut out = Vec::with_capacity(args.len() + global_args.len());
            out.extend(leading_non_config);
            out.push(args[sub_idx].clone());
            out.extend_from_slice(global_args);
            out.extend(leading_configs);
            out.extend_from_slice(&args[sub_idx + 1..]);
            return out;
        }
    }

    let mut out = args.to_vec();
    let insert_at = parsed
        .subcommand_index
        .or(parsed.passthrough_separator)
        .unwrap_or(0);
    out.splice(insert_at..insert_at, global_args.iter().cloned());
    out
}

/// Ensure `--message-format=<format>` is present strictly before `--`.
///
/// If the caller already specified `--message-format` before `--`, leaves
/// `args` unchanged so caller intent is never overwritten.
pub fn with_message_format(args: &[String], format: &CargoMessageFormat) -> Vec<String> {
    let parsed = CargoInvocation::parse(args);
    if parsed.message_format.is_some() {
        return args.to_vec();
    }
    insert_before_separator(args, &[format!("--message-format={}", format.as_str())])
}

/// Replace pre-`--` `--workspace`/`--all` flags with `-p <name>` for each
/// package in `packages`, never touching tokens at or after `--`.
pub fn replace_workspace_with_packages(args: &[String], packages: &[String]) -> Vec<String> {
    let parsed = CargoInvocation::parse(args);
    if parsed.spans.workspace_flags.is_empty() {
        return args.to_vec();
    }
    let mut out = Vec::with_capacity(args.len() + packages.len() * 2);
    let mut cursor = 0;
    let mut inserted = false;
    for span in &parsed.spans.workspace_flags {
        out.extend_from_slice(&args[cursor..span.start]);
        if !inserted {
            for name in packages {
                out.push("-p".to_owned());
                out.push(name.clone());
            }
            inserted = true;
        }
        cursor = span.end;
    }
    out.extend_from_slice(&args[cursor..]);
    out
}

/// Strip canonical selection flags from `args` (strictly before `--`) whenever
/// `scope` overrides that axis, then splice `scope_args` before `--`.
pub fn apply_canonical_scope(args: &[String], scope_args: &[String]) -> Vec<String> {
    let scope = CargoInvocation::parse(scope_args);
    let replace_packages = scope.packages.workspace || scope.packages.has_package_flag;
    let replace_exclude = replace_packages || scope.packages.has_exclude_flag;
    let replace_features = scope.features.has_explicit_features();
    let replace_defaults = scope.features.no_default_features;
    let replace_target = scope.has_explicit_target_flag();
    let replace_breadth = scope.target_kinds.has_non_doc_selector();

    let mut out = args.to_vec();
    if replace_packages {
        out = strip_flag(&out, "-p", true).0;
        out = strip_flag(&out, "--package", true).0;
        out = strip_flag(&out, "--workspace", false).0;
        out = strip_flag(&out, "--all", false).0;
    }
    if replace_exclude {
        out = strip_flag(&out, "--exclude", true).0;
    }
    if replace_features {
        out = strip_flag(&out, "--features", true).0;
        out = strip_flag(&out, "-F", true).0;
        out = strip_flag(&out, "--all-features", false).0;
    }
    if replace_defaults {
        out = strip_flag(&out, "--no-default-features", false).0;
    }
    if replace_target {
        out = strip_flag(&out, "--target", true).0;
    }
    if replace_breadth {
        for flag in ["--all-targets", "--lib", "--bins"] {
            out = strip_flag(&out, flag, false).0;
        }
    }
    insert_before_separator(&out, scope_args)
}
