//! Typed per-target environment plan with associative flag merging.
//!
//! Target preparation layers (`blessed_build`, `lzma_override`,
//! `openssl_override`, `target_lifecycle`, `clippy_batch`) each contribute
//! environment variables for a target. Previously those layers appended raw
//! `(String, String)` tuples into `Vec<(String, String)>`, so duplicate
//! `CARGO_TARGET_<TRIPLE>_RUSTFLAGS` entries shadowed each other and
//! `encoded_rustflags_for_prep` silently dropped `--sysroot` and `libuuid`
//! search paths when `lzma-sys` ran first.
//!
//! [`TargetEnvPlan`] keys every entry by typed [`EnvName`] (`EnvKey` or
//! `EnvFamily`-derived [`TargetEnvKey`]) and merges flag-bearing variables
//! (`CARGO_TARGET_*_RUSTFLAGS`, `RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`,
//! `CFLAGS_*`, `CXXFLAGS_*`, `CFLAGS`, `CXXFLAGS`) structurally via
//! [`RustFlags`] and [`CFlags`].

use super::env::EnvKey;
use super::env_family::{EnvFamily, EnvName, TargetEnvKey};
use super::rustflags::RustFlags;
use super::SoldrError;

/// One structured item in a C/C++ compiler flag list (`CFLAGS*`, `CXXFLAGS*`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CFlagItem {
    /// A single-token flag (e.g. `-O2`, `-O`, `/imsvc/sdk/include`,
    /// `-mmacosx-version-min=11.0`, `@/path/lld.cfg`).
    Single(String),
    /// A two-token flag+value pair (e.g. `("-isystem", "/sdk/include")`,
    /// `("-isysroot", "/sdk")`, `("-vfsoverlay", "/tmp/overlay.yaml")`).
    Pair { flag: String, value: String },
}

/// Structured, pair-preserving list of C/C++ compiler flags.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CFlags {
    items: Vec<CFlagItem>,
}

impl CFlags {
    /// Create an empty C/C++ flag list.
    #[must_use]
    pub fn new() -> Self {
        Self { items: Vec::new() }
    }

    /// True when no flags are present.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Number of structured flag items.
    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Slice of structured flag items.
    #[must_use]
    pub fn items(&self) -> &[CFlagItem] {
        &self.items
    }

    /// Parse whitespace-delimited C/C++ flags while keeping two-token flags
    /// (`-isystem`, `-isysroot`, `-I`, `-D`, `-vfsoverlay`, ...) paired and
    /// keeping unquoted space-bearing path continuations attached to their
    /// owning flag.
    #[must_use]
    pub fn from_whitespace(raw: &str) -> Self {
        let words: Vec<&str> = raw.split_ascii_whitespace().collect();
        let mut items = Vec::with_capacity(words.len());
        let mut idx = 0;
        while idx < words.len() {
            let word = words[idx];
            if is_two_token_c_flag(word) && idx + 1 < words.len() {
                let mut value = words[idx + 1].to_string();
                idx += 2;
                while idx < words.len() && !starts_c_flag(words[idx]) {
                    value.push(' ');
                    value.push_str(words[idx]);
                    idx += 1;
                }
                items.push(CFlagItem::Pair {
                    flag: word.to_string(),
                    value,
                });
            } else {
                let mut token = word.to_string();
                idx += 1;
                if attached_c_flag_accepts_space_continuation(&token) {
                    while idx < words.len() && !starts_c_flag(words[idx]) {
                        token.push(' ');
                        token.push_str(words[idx]);
                        idx += 1;
                    }
                }
                items.push(CFlagItem::Single(token));
            }
        }
        Self { items }
    }

    /// Append a single-token C/C++ flag.
    pub fn push_flag(&mut self, flag: impl Into<String>) -> &mut Self {
        let flag = flag.into();
        if !flag.is_empty() {
            self.items.push(CFlagItem::Single(flag));
        }
        self
    }

    /// Append a two-token C/C++ flag pair.
    pub fn push_pair(&mut self, flag: impl Into<String>, value: impl Into<String>) -> &mut Self {
        let flag = flag.into();
        let value = value.into();
        if !flag.is_empty() {
            self.items.push(CFlagItem::Pair { flag, value });
        }
        self
    }

    /// Merge `other` into `self` with exact item deduplication (never
    /// substring-based, so `-O` is never dropped when `-O2` is present).
    pub fn merge(&mut self, other: &CFlags) -> &mut Self {
        for item in &other.items {
            if !self.items.contains(item) {
                self.items.push(item.clone());
            }
        }
        self
    }

    /// Return a new [`CFlags`] produced by merging `other` onto `self`.
    #[must_use]
    pub fn merged(&self, other: &CFlags) -> Self {
        let mut out = self.clone();
        out.merge(other);
        out
    }

    /// Flatten into argv tokens.
    #[must_use]
    pub fn to_argv(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.items.len() * 2);
        for item in &self.items {
            match item {
                CFlagItem::Single(token) => out.push(token.clone()),
                CFlagItem::Pair { flag, value } => {
                    out.push(flag.clone());
                    out.push(value.clone());
                }
            }
        }
        out
    }

    /// Render as a whitespace-delimited `CFLAGS`/`CXXFLAGS` string.
    #[must_use]
    pub fn to_whitespace(&self) -> String {
        self.to_argv().join(" ")
    }
}

fn is_two_token_c_flag(token: &str) -> bool {
    matches!(
        token,
        "-isystem"
            | "-isysroot"
            | "-iquote"
            | "-idirafter"
            | "-I"
            | "-D"
            | "-U"
            | "-include"
            | "-vfsoverlay"
            | "-target"
            | "-arch"
            | "-framework"
            | "-F"
            | "-L"
            | "-l"
            | "-Xclang"
            | "-Xlinker"
            | "-mllvm"
            | "-B"
            | "-o"
            | "/imsvc"
            | "-imsvc"
    )
}

fn starts_c_flag(token: &str) -> bool {
    token.starts_with('-') || token.starts_with('/') || token.starts_with('@')
}

fn attached_c_flag_accepts_space_continuation(token: &str) -> bool {
    (token.starts_with('-') && token.contains('='))
        || (token.starts_with("/imsvc") && token.len() > "/imsvc".len())
        || (token.starts_with("/clang:") && token.contains('='))
        || (token.starts_with('@') && token.len() > 1)
}

/// Lossless Cargo delivery form for a target-scoped `RustFlags` entry
/// (`ADV-7-07`, forge-ci/soldr#5834).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CargoRustflagsDelivery {
    /// Every token is whitespace-free, so `CARGO_TARGET_<TRIPLE>_RUSTFLAGS`
    /// preserves argv boundaries losslessly without global leakage.
    TargetEnvVar {
        /// Target-scoped environment key (`CARGO_TARGET_<TRIPLE>_RUSTFLAGS`).
        key: TargetEnvKey,
        /// Lossless whitespace-joined flag string.
        value: String,
    },
    /// At least one token contains ASCII whitespace, which Cargo's
    /// whitespace-split `CARGO_TARGET_<TRIPLE>_RUSTFLAGS` would corrupt.
    SpaceBearing {
        /// Target-scoped environment key (`CARGO_TARGET_<TRIPLE>_RUSTFLAGS`).
        key: TargetEnvKey,
        /// Lossless `\x1f`-delimited `CARGO_ENCODED_RUSTFLAGS` value.
        encoded_0x1f: String,
        /// Exact argv tokens for `--config target.<triple>.rustflags=[...]`.
        argv: Vec<String>,
    },
}

/// Format an argv slice as a valid TOML array of basic strings
/// (e.g. `["-C", "link-arg=--sysroot=/my dir/sdk"]`).
#[must_use]
pub fn format_toml_string_array(tokens: &[String]) -> String {
    let mut out = String::from("[");
    for (idx, token) in tokens.iter().enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        out.push('"');
        for ch in token.chars() {
            match ch {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => {
                    use std::fmt::Write as _;
                    let _ = write!(out, "\\u{:04x}", c as u32);
                }
                c => out.push(c),
            }
        }
        out.push('"');
    }
    out.push(']');
    out
}

/// Value stored in a [`TargetEnvPlan`] slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvPlanValue {
    /// Non-flag scalar string (paths, tool names, booleans, path lists).
    Scalar(String),
    /// Structured Rust compiler flags (`RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`,
    /// `CARGO_TARGET_*_RUSTFLAGS`).
    RustFlags(RustFlags),
    /// Structured C/C++ compiler flags (`CFLAGS`, `CXXFLAGS`, `CFLAGS_*`,
    /// `CXXFLAGS_*`).
    CFlags(CFlags),
}

impl EnvPlanValue {
    /// Render this value as an environment variable string for `key`.
    #[must_use]
    pub fn render_for(&self, key: &EnvName) -> String {
        match self {
            Self::Scalar(value) => value.clone(),
            Self::RustFlags(flags) => {
                if matches!(key, EnvName::Key(EnvKey::CargoEncodedRustflags)) {
                    flags.to_encoded_0x1f()
                } else {
                    flags.to_whitespace_lossy()
                }
            }
            Self::CFlags(flags) => flags.to_whitespace(),
        }
    }
}

/// Which merge semantics govern a given [`EnvName`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyKind {
    Scalar,
    RustFlagsWhitespace,
    RustFlagsEncoded,
    CFlags,
}

fn classify_key(key: &EnvName) -> KeyKind {
    match key {
        EnvName::Key(EnvKey::CargoEncodedRustflags) => KeyKind::RustFlagsEncoded,
        EnvName::Key(EnvKey::Rustflags) => KeyKind::RustFlagsWhitespace,
        EnvName::Key(EnvKey::Cflags | EnvKey::Cxxflags) => KeyKind::CFlags,
        EnvName::Target(target) => match target.family() {
            EnvFamily::CargoTargetRustflags => KeyKind::RustFlagsWhitespace,
            EnvFamily::Cflags | EnvFamily::Cxxflags => KeyKind::CFlags,
            EnvFamily::Ar
            | EnvFamily::BindgenExtraClangArgs
            | EnvFamily::CargoBinExe
            | EnvFamily::SoldrRealTool
            | EnvFamily::CargoProfileCodegenUnits
            | EnvFamily::Cc
            | EnvFamily::CmakeSysroot
            | EnvFamily::PkgConfigLibdir
            | EnvFamily::CmakeToolchainFile
            | EnvFamily::Cxx
            | EnvFamily::Cxxstdlib
            | EnvFamily::Dlltool
            | EnvFamily::Ld
            | EnvFamily::OpensslDir
            | EnvFamily::OpensslIncludeDir
            | EnvFamily::OpensslLibDir
            | EnvFamily::OpensslNoVendor
            | EnvFamily::OpensslStatic
            | EnvFamily::PkgConfigAllowCross
            | EnvFamily::PkgConfigPath
            | EnvFamily::Ranlib
            | EnvFamily::Windres
            | EnvFamily::CargoTargetLinker
            | EnvFamily::CargoTargetRunner
            | EnvFamily::LinuxBundleScoped => KeyKind::Scalar,
        },
        EnvName::Key(_) => KeyKind::Scalar,
    }
}

/// Return the global flag key that folds into a target-scoped flag key, if
/// any (`CARGO_TARGET_*_RUSTFLAGS` -> `RUSTFLAGS`, `CFLAGS_*` -> `CFLAGS`,
/// `CXXFLAGS_*` -> `CXXFLAGS`).
#[must_use]
pub fn flag_global_key(key: &EnvName) -> Option<EnvKey> {
    match key {
        EnvName::Target(target) => match target.family() {
            EnvFamily::CargoTargetRustflags => Some(EnvKey::Rustflags),
            EnvFamily::Cflags => Some(EnvKey::Cflags),
            EnvFamily::Cxxflags => Some(EnvKey::Cxxflags),
            EnvFamily::Ar
            | EnvFamily::BindgenExtraClangArgs
            | EnvFamily::CargoBinExe
            | EnvFamily::SoldrRealTool
            | EnvFamily::CargoProfileCodegenUnits
            | EnvFamily::Cc
            | EnvFamily::CmakeSysroot
            | EnvFamily::PkgConfigLibdir
            | EnvFamily::CmakeToolchainFile
            | EnvFamily::Cxx
            | EnvFamily::Cxxstdlib
            | EnvFamily::Dlltool
            | EnvFamily::Ld
            | EnvFamily::OpensslDir
            | EnvFamily::OpensslIncludeDir
            | EnvFamily::OpensslLibDir
            | EnvFamily::OpensslNoVendor
            | EnvFamily::OpensslStatic
            | EnvFamily::PkgConfigAllowCross
            | EnvFamily::PkgConfigPath
            | EnvFamily::Ranlib
            | EnvFamily::Windres
            | EnvFamily::CargoTargetLinker
            | EnvFamily::CargoTargetRunner
            | EnvFamily::LinuxBundleScoped => None,
        },
        EnvName::Key(_) => None,
    }
}

/// True when `key` is `RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`, or
/// `CARGO_TARGET_<TRIPLE>_RUSTFLAGS`.
#[must_use]
pub fn is_rustflags_key(key: &EnvName) -> bool {
    matches!(
        classify_key(key),
        KeyKind::RustFlagsWhitespace | KeyKind::RustFlagsEncoded
    )
}

/// True when `key` is `CARGO_TARGET_<TRIPLE>_RUSTFLAGS`.
#[must_use]
pub fn is_target_rustflags_key(key: &EnvName) -> bool {
    matches!(
        key,
        EnvName::Target(target) if target.family() == EnvFamily::CargoTargetRustflags
    )
}

/// Ordered, typed environment plan with associative flag-merge semantics.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TargetEnvPlan {
    entries: Vec<(EnvName, EnvPlanValue)>,
}

impl TargetEnvPlan {
    /// Create an empty plan.
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// True when the plan holds no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Number of unique environment entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Iterate over `(EnvName, EnvPlanValue)` entries in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = (&EnvName, &EnvPlanValue)> {
        self.entries.iter().map(|(k, v)| (k, v))
    }

    /// Set or associatively merge a string value for `key`.
    ///
    /// Flag-bearing keys (`CARGO_TARGET_*_RUSTFLAGS`, `RUSTFLAGS`,
    /// `CARGO_ENCODED_RUSTFLAGS`, `CFLAGS*`, `CXXFLAGS*`) merge structurally
    /// with any existing value for the same key instead of shadowing it.
    pub fn set(&mut self, key: impl Into<EnvName>, value: impl Into<String>) -> &mut Self {
        let key = key.into();
        let raw = value.into();
        match classify_key(&key) {
            KeyKind::RustFlagsEncoded => {
                let parsed = RustFlags::from_encoded_0x1f(&raw);
                self.merge_rustflags(key, &parsed)
            }
            KeyKind::RustFlagsWhitespace => {
                let parsed = RustFlags::from_whitespace(&raw);
                self.merge_rustflags(key, &parsed)
            }
            KeyKind::CFlags => {
                let parsed = CFlags::from_whitespace(&raw);
                self.merge_cflags(key, &parsed)
            }
            KeyKind::Scalar => {
                if let Some((_, existing)) = self.entries.iter_mut().find(|(k, _)| k == &key) {
                    *existing = EnvPlanValue::Scalar(raw);
                } else {
                    self.entries.push((key, EnvPlanValue::Scalar(raw)));
                }
                self
            }
        }
    }

    /// Set or merge a fixed [`EnvKey`].
    pub fn set_key(&mut self, key: EnvKey, value: impl Into<String>) -> &mut Self {
        self.set(EnvName::Key(key), value)
    }

    /// Set or merge a target-scoped [`EnvFamily`] entry in the family's
    /// canonical target spelling ([`EnvFamily::target`]).
    pub fn set_target(
        &mut self,
        family: EnvFamily,
        target: &str,
        value: impl Into<String>,
    ) -> &mut Self {
        self.set(EnvName::Target(family.target(target)), value)
    }

    /// Set or merge a target-scoped [`EnvFamily`] entry in cc-rs's underscored
    /// spelling ([`EnvFamily::target_underscored`]).
    pub fn set_target_underscored(
        &mut self,
        family: EnvFamily,
        target: &str,
        value: impl Into<String>,
    ) -> &mut Self {
        self.set(EnvName::Target(family.target_underscored(target)), value)
    }

    /// Merge structured [`RustFlags`] into `key` associatively.
    pub fn merge_rustflags(&mut self, key: impl Into<EnvName>, flags: &RustFlags) -> &mut Self {
        let key = key.into();
        if let Some((_, existing)) = self.entries.iter_mut().find(|(k, _)| k == &key) {
            match existing {
                EnvPlanValue::RustFlags(current) => {
                    current.merge(flags);
                }
                EnvPlanValue::Scalar(raw) => {
                    let mut current = if matches!(key, EnvName::Key(EnvKey::CargoEncodedRustflags))
                    {
                        RustFlags::from_encoded_0x1f(raw)
                    } else {
                        RustFlags::from_whitespace(raw)
                    };
                    current.merge(flags);
                    *existing = EnvPlanValue::RustFlags(current);
                }
                EnvPlanValue::CFlags(cflags) => {
                    let mut current = RustFlags::from_whitespace(&cflags.to_whitespace());
                    current.merge(flags);
                    *existing = EnvPlanValue::RustFlags(current);
                }
            }
        } else {
            self.entries
                .push((key, EnvPlanValue::RustFlags(flags.clone())));
        }
        self
    }

    /// Merge structured [`RustFlags`] into `CARGO_TARGET_<TRIPLE>_RUSTFLAGS`.
    pub fn merge_target_rustflags(&mut self, target: &str, flags: &RustFlags) -> &mut Self {
        let key = EnvFamily::CargoTargetRustflags.target(target);
        self.merge_rustflags(key, flags)
    }

    /// Merge structured [`CFlags`] into `key` associatively.
    pub fn merge_cflags(&mut self, key: impl Into<EnvName>, flags: &CFlags) -> &mut Self {
        let key = key.into();
        if let Some((_, existing)) = self.entries.iter_mut().find(|(k, _)| k == &key) {
            match existing {
                EnvPlanValue::CFlags(current) => {
                    current.merge(flags);
                }
                EnvPlanValue::Scalar(raw) => {
                    let mut current = CFlags::from_whitespace(raw);
                    current.merge(flags);
                    *existing = EnvPlanValue::CFlags(current);
                }
                EnvPlanValue::RustFlags(rflags) => {
                    let mut current = CFlags::from_whitespace(&rflags.to_whitespace_lossy());
                    current.merge(flags);
                    *existing = EnvPlanValue::CFlags(current);
                }
            }
        } else {
            self.entries
                .push((key, EnvPlanValue::CFlags(flags.clone())));
        }
        self
    }

    /// Prepend a path entry to a path-list key (such as
    /// `PKG_CONFIG_PATH_<triple>`) using `sep`.
    pub fn prepend_path_list(
        &mut self,
        key: impl Into<EnvName>,
        entry: &str,
        sep: &str,
    ) -> &mut Self {
        let key = key.into();
        if let Some((_, existing)) = self.entries.iter_mut().find(|(k, _)| k == &key) {
            let current = existing.render_for(&key);
            *existing = EnvPlanValue::Scalar(format!("{entry}{sep}{current}"));
        } else {
            self.entries
                .push((key, EnvPlanValue::Scalar(entry.to_owned())));
        }
        self
    }

    /// Associatively merge a single typed `(key, value)` entry into `self`
    /// without round-tripping structured flags through whitespace rendering
    /// (`ADV-7-07`).
    pub fn merge_entry(&mut self, key: EnvName, value: &EnvPlanValue) -> &mut Self {
        match value {
            EnvPlanValue::RustFlags(flags) => self.merge_rustflags(key, flags),
            EnvPlanValue::CFlags(flags) => self.merge_cflags(key, flags),
            EnvPlanValue::Scalar(scalar) => self.set(key, scalar.clone()),
        }
    }

    /// Associatively merge all entries from `other` into `self`.
    pub fn merge_plan(&mut self, other: &TargetEnvPlan) -> &mut Self {
        for (key, value) in &other.entries {
            self.merge_entry(key.clone(), value);
        }
        self
    }

    /// Parse raw `(key, value)` pairs into a strictly validated
    /// [`TargetEnvPlan`], merging duplicate flag-bearing keys associatively.
    pub fn from_raw_entries<'a, I>(entries: I) -> Result<Self, SoldrError>
    where
        I: IntoIterator<Item = &'a (String, String)>,
    {
        let mut plan = Self::new();
        for (name, value) in entries {
            let key = EnvName::from_plan(name)?;
            plan.set(key, value.clone());
        }
        Ok(plan)
    }

    /// Parse raw `(key, value)` pairs, coalescing registered keys into a
    /// [`TargetEnvPlan`] while returning any unregistered pairs intact so
    /// downstream validation (`apply_plan_env`) can reject them atomically.
    #[must_use]
    pub fn from_raw_entries_lossy(entries: &[(String, String)]) -> (Self, Vec<(String, String)>) {
        let mut plan = Self::new();
        let mut unknown = Vec::new();
        for (name, value) in entries {
            if let Some(key) = EnvName::parse(name) {
                plan.set(key, value.clone());
            } else {
                unknown.push((name.clone(), value.clone()));
            }
        }
        (plan, unknown)
    }

    /// Look up the typed value for `key`.
    #[must_use]
    pub fn get(&self, key: &EnvName) -> Option<&EnvPlanValue> {
        self.entries
            .iter()
            .find(|(candidate, _)| candidate == key)
            .map(|(_, value)| value)
    }

    /// Look up the structured [`RustFlags`] for `key`, if present.
    #[must_use]
    pub fn get_rustflags(&self, key: &EnvName) -> Option<&RustFlags> {
        match self.get(key)? {
            EnvPlanValue::RustFlags(flags) => Some(flags),
            EnvPlanValue::Scalar(_) | EnvPlanValue::CFlags(_) => None,
        }
    }

    /// Return the coalesced `CARGO_TARGET_<TRIPLE>_RUSTFLAGS` entry, if any.
    #[must_use]
    pub fn target_rustflags_entry(&self) -> Option<(&TargetEnvKey, &RustFlags)> {
        self.entries
            .iter()
            .find_map(|(key, value)| match (key, value) {
                (EnvName::Target(target), EnvPlanValue::RustFlags(flags))
                    if target.family() == EnvFamily::CargoTargetRustflags =>
                {
                    Some((target, flags))
                }
                _ => None,
            })
    }

    /// Return lossless delivery plans for every `CARGO_TARGET_<TRIPLE>_RUSTFLAGS`
    /// entry in this plan (`ADV-7-07`).
    #[must_use]
    pub fn target_rustflags_deliveries(&self) -> Vec<CargoRustflagsDelivery> {
        self.entries
            .iter()
            .filter_map(|(key, value)| match (key, value) {
                (EnvName::Target(target), EnvPlanValue::RustFlags(flags))
                    if target.family() == EnvFamily::CargoTargetRustflags =>
                {
                    if let Some(ws) = flags.to_whitespace_lossless() {
                        Some(CargoRustflagsDelivery::TargetEnvVar {
                            key: target.clone(),
                            value: ws,
                        })
                    } else {
                        Some(CargoRustflagsDelivery::SpaceBearing {
                            key: target.clone(),
                            encoded_0x1f: flags.to_encoded_0x1f(),
                            argv: flags.to_argv(),
                        })
                    }
                }
                _ => None,
            })
            .collect()
    }

    /// Authoritative merge pipeline for target-scoped Rust flags + ambient env
    /// (`ADV-7-09`), shared by both [`Self::resolve_with_ambient`] and
    /// [`Self::encoded_rustflags_with_ambient`] so build/prepare/env never
    /// disagree on flag ordering or precedence:
    ///
    /// 1. `required` (plan's coalesced target flags, including `.cargo/config.toml`)
    /// 2. ambient `CARGO_TARGET_<TRIPLE>_RUSTFLAGS`
    /// 3. ambient `CARGO_ENCODED_RUSTFLAGS` (lossless `\u{1f}`)
    /// 4. ambient `RUSTFLAGS`
    fn merge_target_rustflags_pipeline<F>(
        required: &RustFlags,
        target_key: &EnvName,
        get_env: &F,
    ) -> RustFlags
    where
        F: Fn(&EnvName) -> Option<String>,
    {
        let mut merged = required.clone();
        if let Some(existing) = get_env(target_key) {
            merged.merge(&RustFlags::from_whitespace(&existing));
        }
        if let Some(encoded) =
            get_env(&EnvName::Key(EnvKey::CargoEncodedRustflags)).filter(|v| !v.is_empty())
        {
            merged.merge(&RustFlags::from_encoded_0x1f(&encoded));
        }
        if let Some(global) = get_env(&EnvName::Key(EnvKey::Rustflags)) {
            merged.merge(&RustFlags::from_whitespace(&global));
        }
        merged
    }

    /// Fold ambient environment variables into target-scoped flag keys using
    /// `get_env` (pure, process-env independent).
    #[must_use]
    pub fn resolve_with_ambient<F>(&self, get_env: F) -> Self
    where
        F: Fn(&EnvName) -> Option<String>,
    {
        let mut resolved = Self::new();
        for (key, value) in &self.entries {
            match (flag_global_key(key), value) {
                (Some(EnvKey::Rustflags), EnvPlanValue::RustFlags(required)) => {
                    let merged = Self::merge_target_rustflags_pipeline(required, key, &get_env);
                    resolved.merge_rustflags(key.clone(), &merged);
                }
                (Some(global_key), EnvPlanValue::CFlags(required)) => {
                    let mut merged = required.clone();
                    if let Some(existing) = get_env(key) {
                        merged.merge(&CFlags::from_whitespace(&existing));
                    }
                    if let Some(global) = get_env(&EnvName::Key(global_key)) {
                        merged.merge(&CFlags::from_whitespace(&global));
                    }
                    resolved.merge_cflags(key.clone(), &merged);
                }
                _ => {
                    resolved.entries.push((key.clone(), value.clone()));
                }
            }
        }
        resolved
    }

    /// Compute Cargo's highest-precedence `CARGO_ENCODED_RUSTFLAGS` value
    /// from the coalesced target rustflags in this plan plus ambient env,
    /// using the exact same merge order as [`Self::resolve_with_ambient`]
    /// (`ADV-7-09`).
    #[must_use]
    pub fn encoded_rustflags_with_ambient<F>(&self, get_env: F) -> Option<String>
    where
        F: Fn(&EnvName) -> Option<String>,
    {
        let (target_key, required) = self.target_rustflags_entry()?;
        let key = EnvName::Target(target_key.clone());
        let merged = Self::merge_target_rustflags_pipeline(required, &key, &get_env);
        Some(merged.to_encoded_0x1f())
    }

    /// Render the plan back into ordered `(key, value)` pairs.
    #[must_use]
    pub fn to_pairs(&self) -> Vec<(String, String)> {
        self.entries
            .iter()
            .map(|(key, value)| (key.name().to_owned(), value.render_for(key)))
            .collect()
    }

    /// Apply every entry in this plan to the current process environment.
    pub fn apply_to_process(&self) {
        for (key, value) in &self.entries {
            key.set_var(value.render_for(key));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_target_rustflags_merge_associatively_without_shadowing() {
        let mut plan = TargetEnvPlan::new();
        plan.set_target(
            EnvFamily::CargoTargetRustflags,
            "x86_64-unknown-linux-gnu",
            "-Lnative=/catalogue/lzma/lib",
        );
        plan.set_target(
            EnvFamily::CargoTargetRustflags,
            "x86_64-unknown-linux-gnu",
            "-C link-arg=--sysroot=/catalogue/sysroot -C link-arg=-L/catalogue/uuid/lib",
        );
        plan.set_target(
            EnvFamily::CargoTargetRustflags,
            "x86_64-unknown-linux-gnu",
            "-C link-self-contained=no",
        );

        assert_eq!(plan.len(), 1);
        let encoded = plan
            .encoded_rustflags_with_ambient(|_| None)
            .expect("target rustflags present");
        let parsed = RustFlags::from_encoded_0x1f(&encoded);
        assert_eq!(
            parsed.to_argv(),
            vec![
                "-Lnative=/catalogue/lzma/lib",
                "-C",
                "link-arg=--sysroot=/catalogue/sysroot",
                "-C",
                "link-arg=-L/catalogue/uuid/lib",
                "-C",
                "link-self-contained=no",
            ]
        );
    }

    #[test]
    fn cflags_merge_preserves_short_flag_and_repeated_pairs() {
        let mut plan = TargetEnvPlan::new();
        plan.set_target_underscored(
            EnvFamily::Cflags,
            "x86_64-unknown-linux-gnu",
            "-O2 -isystem /a/include",
        );
        plan.set_target_underscored(
            EnvFamily::Cflags,
            "x86_64-unknown-linux-gnu",
            "-O -isystem /b/include",
        );
        let pairs = plan.to_pairs();
        assert_eq!(
            pairs,
            vec![(
                "CFLAGS_x86_64_unknown_linux_gnu".to_string(),
                "-O2 -isystem /a/include -O -isystem /b/include".to_string()
            )]
        );
    }

    #[test]
    fn resolve_with_ambient_preserves_encoded_spaces_and_merges_cflags() {
        let mut plan = TargetEnvPlan::new();
        plan.set_target(
            EnvFamily::CargoTargetRustflags,
            "x86_64-pc-windows-msvc",
            "-C linker-flavor=lld-link",
        );
        plan.set_target_underscored(EnvFamily::Cflags, "x86_64-pc-windows-msvc", "-O2");

        let resolved = plan.resolve_with_ambient(|name| {
            if *name == EnvName::Key(EnvKey::CargoEncodedRustflags) {
                Some("-C\u{1f}link-arg=/LIBPATH:/my sdk/lib".to_string())
            } else if *name == EnvName::Key(EnvKey::Cflags) {
                Some("-O".to_string())
            } else {
                None
            }
        });

        let rflags = resolved
            .get_rustflags(&EnvName::Target(
                EnvFamily::CargoTargetRustflags.target("x86_64-pc-windows-msvc"),
            ))
            .expect("resolved rustflags");
        assert_eq!(
            rflags.to_argv(),
            vec![
                "-C",
                "linker-flavor=lld-link",
                "-C",
                "link-arg=/LIBPATH:/my sdk/lib",
            ]
        );

        let cflags = resolved
            .get(&EnvName::Target(
                EnvFamily::Cflags.target_underscored("x86_64-pc-windows-msvc"),
            ))
            .expect("resolved cflags");
        assert_eq!(cflags.render_for(&EnvName::Key(EnvKey::Cflags)), "-O2 -O");
    }

    #[test]
    fn adv_7_09_resolve_and_encoded_rustflags_agree_on_merge_order() {
        let mut plan = TargetEnvPlan::new();
        plan.set_target(
            EnvFamily::CargoTargetRustflags,
            "x86_64-unknown-linux-gnu",
            "-C opt-level=2",
        );
        let env = |name: &EnvName| match name {
            EnvName::Key(EnvKey::CargoEncodedRustflags) => {
                Some("-C\u{1f}opt-level=0\u{1f}--cfg\u{1f}foo=\"a b\"".to_string())
            }
            EnvName::Key(EnvKey::Rustflags) => Some("-Dwarnings".to_string()),
            EnvName::Key(_) | EnvName::Target(_) => None,
        };
        let resolved = plan.resolve_with_ambient(env);
        let key =
            EnvName::Target(EnvFamily::CargoTargetRustflags.target("x86_64-unknown-linux-gnu"));
        let resolved_argv = resolved
            .get_rustflags(&key)
            .expect("resolved target rustflags")
            .to_argv();
        let encoded = plan
            .encoded_rustflags_with_ambient(env)
            .expect("encoded rustflags");
        let encoded_argv = RustFlags::from_encoded_0x1f(&encoded).to_argv();
        assert_eq!(
            resolved_argv, encoded_argv,
            "ADV-7-09: resolve_with_ambient and encoded_rustflags_with_ambient must produce identical flag order"
        );
        assert_eq!(
            resolved_argv,
            vec![
                "-C",
                "opt-level=2",
                "-C",
                "opt-level=0",
                "--cfg",
                "foo=\"a b\"",
                "-Dwarnings"
            ]
        );
    }

    #[test]
    fn adv_7_07_target_rustflags_delivery_detects_space_bearing_tokens() {
        let mut plan = TargetEnvPlan::new();
        let mut flags = RustFlags::new();
        flags.push_pair("--remap-path-prefix", "/my wt=/src");
        plan.merge_target_rustflags("x86_64-unknown-linux-gnu", &flags);
        let deliveries = plan.target_rustflags_deliveries();
        assert_eq!(deliveries.len(), 1);
        match &deliveries[0] {
            CargoRustflagsDelivery::SpaceBearing {
                encoded_0x1f, argv, ..
            } => {
                assert_eq!(encoded_0x1f, "--remap-path-prefix\u{1f}/my wt=/src");
                assert_eq!(argv, &vec!["--remap-path-prefix", "/my wt=/src"]);
                assert_eq!(
                    format_toml_string_array(argv),
                    "[\"--remap-path-prefix\", \"/my wt=/src\"]"
                );
            }
            other => panic!("expected SpaceBearing delivery, got {other:?}"),
        }
    }
}
