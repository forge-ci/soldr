//! Typed representation of Rust compiler flag lists (`RUSTFLAGS`,
//! `CARGO_ENCODED_RUSTFLAGS`, `CARGO_TARGET_<TRIPLE>_RUSTFLAGS`).
//!
//! Cargo's whitespace-delimited `RUSTFLAGS` cannot losslessly represent
//! arguments containing spaces, and ad-hoc string concatenation or substring
//! deduplication silently corrupts repeated two-token flags (`--cfg a --cfg b`,
//! `-L /a -L /b`, `-l foo -l bar`, `-D warnings -D unused`) or short flags
//! whose spelling is a prefix of another flag (`-O` vs `-O2`).
//!
//! [`RustFlags`] keeps every flag as a structured [`RustFlagItem`] (either a
//! single token or a flag+value pair), supports lossless `\x1f` encoding and
//! decoding, provides flag-pair-aware merging, and centralizes semantic
//! queries (`crt_linkage`, `has_codegen_backend`, `strip_zthreads`).

/// Cargo's ASCII Unit Separator (`0x1f`) delimiter for
/// `CARGO_ENCODED_RUSTFLAGS`.
pub const ENCODED_RUSTFLAGS_SEP: char = '\u{1f}';

/// Which Windows C runtime linkage `RUSTFLAGS` requests via
/// `-C target-feature=±crt-static`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CrtLinkage {
    /// Import libraries (`ucrt.lib` / `vcruntime.lib`, clang-cl `/MD`).
    Dynamic,
    /// Static archives (`libucrt.lib` / `libvcruntime.lib`, `+crt-static`).
    Static,
}

/// One structured entry in a [`RustFlags`] list.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RustFlagItem {
    /// A standalone flag token (e.g. `-O`, `-O2`, `-Dwarnings`,
    /// `-Lnative=/path`, `-Zthreads=8`).
    Single(String),
    /// A two-token flag+value pair (e.g. `("-C", "link-arg=--sysroot=/sdk")`,
    /// `("--cfg", "foo")`, `("-L", "/path")`, `("-D", "warnings")`).
    Pair { flag: String, value: String },
}

impl RustFlagItem {
    /// Extract the codegen option payload if this item is `-C <v>`,
    /// `--codegen <v>`, `-C<v>`, or `--codegen=<v>`.
    #[must_use]
    pub fn codegen_option(&self) -> Option<&str> {
        match self {
            Self::Pair { flag, value } if matches!(flag.as_str(), "-C" | "--codegen") => {
                Some(value.as_str())
            }
            Self::Single(token) => token
                .strip_prefix("-C")
                .filter(|rest| !rest.is_empty())
                .or_else(|| token.strip_prefix("--codegen=")),
            Self::Pair { .. } => None,
        }
    }

    /// Extract the unstable `-Z` option payload if this item is `-Z <v>` or
    /// `-Z<v>`.
    #[must_use]
    pub fn unstable_option(&self) -> Option<&str> {
        match self {
            Self::Pair { flag, value } if flag == "-Z" => Some(value.as_str()),
            Self::Single(token) => token.strip_prefix("-Z").filter(|rest| !rest.is_empty()),
            Self::Pair { .. } => None,
        }
    }

    fn is_target_feature_codegen(&self) -> bool {
        self.codegen_option()
            .is_some_and(|opt| opt.starts_with("target-feature="))
    }
}

/// Result of attempting to strip `-Zthreads=<N>` from a [`RustFlags`] value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZthreadsStripResult {
    /// Flags remaining after removing any `-Zthreads=<N>` items.
    pub flags: RustFlags,
    /// The removed thread count value when at least one consistent
    /// `-Zthreads=<N>` flag was removed.
    pub removed_value: Option<String>,
    /// True when any other `-Z` flag, empty `-Zthreads=`, or conflicting
    /// `-Zthreads=<M>` value was present.
    pub has_other_z_flags: bool,
}

/// Structured, pair-preserving list of `rustc` flags.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RustFlags {
    items: Vec<RustFlagItem>,
}

impl RustFlags {
    /// Create an empty flag list.
    #[must_use]
    pub fn new() -> Self {
        Self { items: Vec::new() }
    }

    /// True when no flags are present.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Number of structured flag items (a flag+value pair counts as one item).
    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Slice of structured flag items.
    #[must_use]
    pub fn items(&self) -> &[RustFlagItem] {
        &self.items
    }

    /// Build from an explicit argv token sequence, grouping known two-token
    /// `rustc` flags (`-C`, `--cfg`, `-L`, `-l`, `-D`, `-A`, `-W`, `-F`, `-Z`,
    /// ...) with their following value token.
    #[must_use]
    pub fn from_argv<I, S>(tokens: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let raw: Vec<String> = tokens
            .into_iter()
            .map(Into::into)
            .filter(|tok| !tok.is_empty())
            .collect();
        let mut items = Vec::with_capacity(raw.len());
        let mut idx = 0;
        while idx < raw.len() {
            if is_two_token_flag(&raw[idx]) && idx + 1 < raw.len() {
                items.push(RustFlagItem::Pair {
                    flag: raw[idx].clone(),
                    value: raw[idx + 1].clone(),
                });
                idx += 2;
            } else {
                items.push(RustFlagItem::Single(raw[idx].clone()));
                idx += 1;
            }
        }
        Self { items }
    }

    /// Parse a `CARGO_ENCODED_RUSTFLAGS` value separated by `\u{1f}`,
    /// preserving any spaces inside individual tokens losslessly.
    #[must_use]
    pub fn from_encoded_0x1f(raw: &str) -> Self {
        if raw.is_empty() {
            return Self::new();
        }
        Self::from_argv(
            raw.split(ENCODED_RUSTFLAGS_SEP)
                .filter(|tok| !tok.is_empty()),
        )
    }

    /// Parse a whitespace-delimited `RUSTFLAGS` or
    /// `CARGO_TARGET_<TRIPLE>_RUSTFLAGS` string.
    ///
    /// Preserves two-token flag pairs (`-C`, `--cfg`, `-L`, `-l`, `-D`, `-A`,
    /// `-W`, `-F`, `-Z`, ...) and keeps unquoted path continuations containing
    /// spaces attached to their owning flag value until the next `-`-prefixed
    /// flag token.
    #[must_use]
    pub fn from_whitespace(raw: &str) -> Self {
        let words: Vec<&str> = raw.split_ascii_whitespace().collect();
        let mut items = Vec::with_capacity(words.len());
        let mut idx = 0;
        while idx < words.len() {
            let word = words[idx];
            if is_two_token_flag(word) && idx + 1 < words.len() {
                let mut value = words[idx + 1].to_string();
                idx += 2;
                while idx < words.len() && !words[idx].starts_with('-') {
                    value.push(' ');
                    value.push_str(words[idx]);
                    idx += 1;
                }
                items.push(RustFlagItem::Pair {
                    flag: word.to_string(),
                    value,
                });
            } else {
                let mut token = word.to_string();
                idx += 1;
                if attached_flag_accepts_space_continuation(&token) {
                    while idx < words.len() && !words[idx].starts_with('-') {
                        token.push(' ');
                        token.push_str(words[idx]);
                        idx += 1;
                    }
                }
                items.push(RustFlagItem::Single(token));
            }
        }
        Self { items }
    }

    /// Append a single-token flag (empty strings are ignored).
    pub fn push_flag(&mut self, flag: impl Into<String>) -> &mut Self {
        let flag = flag.into();
        if !flag.is_empty() {
            self.items.push(RustFlagItem::Single(flag));
        }
        self
    }

    /// Append a two-token flag+value pair.
    pub fn push_pair(&mut self, flag: impl Into<String>, value: impl Into<String>) -> &mut Self {
        let flag = flag.into();
        let value = value.into();
        if !flag.is_empty() {
            self.items.push(RustFlagItem::Pair { flag, value });
        }
        self
    }

    /// Convenience helper for `-C <value>`.
    pub fn push_codegen(&mut self, value: impl Into<String>) -> &mut Self {
        self.push_pair("-C", value)
    }

    /// Convenience helper for `-C link-arg=<arg>`.
    pub fn push_link_arg(&mut self, arg: impl AsRef<str>) -> &mut Self {
        self.push_codegen(format!("link-arg={}", arg.as_ref()))
    }

    /// Merge `other` (higher precedence / appended later) into `self` with
    /// flag-pair-aware deduplication.
    ///
    /// Exact duplicate items are skipped so merging is idempotent, while
    /// repeated two-token flags with distinct values (`--cfg a --cfg b`,
    /// `-L /a -L /b`, `-l foo -l bar`, `-D warnings -D unused`, `-A ...`,
    /// `-W ...`, `-C ...`) and distinct short flags (`-O` vs `-O2`) are
    /// always preserved intact.
    pub fn merge(&mut self, other: &RustFlags) -> &mut Self {
        for item in &other.items {
            if let Some(pos) = self.items.iter().rposition(|existing| existing == item) {
                // If an intervening `target-feature=` item toggled the same
                // setting after `pos`, keep `other`'s later override so
                // rustc's last-wins semantics remain exact.
                let overridden_later = item.is_target_feature_codegen()
                    && self.items[pos + 1..]
                        .iter()
                        .any(RustFlagItem::is_target_feature_codegen);
                if overridden_later {
                    self.items.push(item.clone());
                }
            } else {
                self.items.push(item.clone());
            }
        }
        self
    }

    /// Return a new [`RustFlags`] produced by merging `other` onto `self`.
    #[must_use]
    pub fn merged(&self, other: &RustFlags) -> Self {
        let mut out = self.clone();
        out.merge(other);
        out
    }

    /// Flatten into the exact argv sequence `rustc` receives.
    #[must_use]
    pub fn to_argv(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.items.len() * 2);
        for item in &self.items {
            match item {
                RustFlagItem::Single(token) => out.push(token.clone()),
                RustFlagItem::Pair { flag, value } => {
                    out.push(flag.clone());
                    out.push(value.clone());
                }
            }
        }
        out
    }

    /// Serialize into Cargo's lossless `\u{1f}`-delimited
    /// `CARGO_ENCODED_RUSTFLAGS` format.
    #[must_use]
    pub fn to_encoded_0x1f(&self) -> String {
        let sep = ENCODED_RUSTFLAGS_SEP.to_string();
        self.to_argv().join(&sep)
    }

    /// Serialize into whitespace-delimited `RUSTFLAGS` format if and only if
    /// no token contains ASCII whitespace (which Cargo would split).
    #[must_use]
    pub fn to_whitespace_lossless(&self) -> Option<String> {
        let argv = self.to_argv();
        if argv
            .iter()
            .any(|tok| tok.bytes().any(|b| b.is_ascii_whitespace()))
        {
            return None;
        }
        Some(argv.join(" "))
    }

    /// Serialize into whitespace-delimited text for surfaces that require a
    /// `CARGO_TARGET_<TRIPLE>_RUSTFLAGS` string alongside lossless
    /// `CARGO_ENCODED_RUSTFLAGS`.
    #[must_use]
    pub fn to_whitespace_lossy(&self) -> String {
        self.to_argv().join(" ")
    }

    /// Determine the requested Windows CRT linkage from `-C target-feature`
    /// items. Returns `None` when `crt-static` is never mentioned; when
    /// mentioned multiple times, the last mention wins (matching `rustc`).
    #[must_use]
    pub fn crt_linkage(&self) -> Option<CrtLinkage> {
        let mut linkage = None;
        for item in &self.items {
            let Some(codegen) = item.codegen_option() else {
                continue;
            };
            let Some(features) = codegen.strip_prefix("target-feature=") else {
                continue;
            };
            for feature in features.split(',') {
                match feature.trim() {
                    "+crt-static" => linkage = Some(CrtLinkage::Static),
                    "-crt-static" => linkage = Some(CrtLinkage::Dynamic),
                    _ => {}
                }
            }
        }
        linkage
    }

    /// True when any item selects an explicit `rustc` codegen backend
    /// (`-Z codegen-backend=...`, `-Zcodegen-backend=...`,
    /// `-C codegen-backend=...`, or `--codegen=codegen-backend=...`).
    #[must_use]
    pub fn has_codegen_backend(&self) -> bool {
        self.items.iter().any(|item| {
            item.unstable_option()
                .or_else(|| item.codegen_option())
                .is_some_and(|opt| opt.starts_with("codegen-backend="))
        })
    }

    /// True when any item specifies `-Zthreads=...` or `-Z threads=...`.
    #[must_use]
    pub fn mentions_zthreads(&self) -> bool {
        self.items.iter().any(|item| {
            item.unstable_option()
                .is_some_and(|opt| opt.starts_with("threads="))
        })
    }

    /// Strip `-Zthreads=<N>` items while flagging any other `-Z` option, empty
    /// `-Zthreads=`, or conflicting `-Zthreads=<M>` value.
    #[must_use]
    pub fn strip_zthreads(&self) -> ZthreadsStripResult {
        let mut kept = Vec::with_capacity(self.items.len());
        let mut removed_value: Option<String> = None;
        let mut has_other_z_flags = false;

        for item in &self.items {
            if let Some(opt) = item.unstable_option() {
                if let Some(candidate) = opt.strip_prefix("threads=") {
                    if candidate.is_empty()
                        || removed_value
                            .as_deref()
                            .is_some_and(|existing| existing != candidate)
                    {
                        has_other_z_flags = true;
                        kept.push(item.clone());
                    } else {
                        removed_value = Some(candidate.to_string());
                    }
                } else {
                    has_other_z_flags = true;
                    kept.push(item.clone());
                }
            } else {
                kept.push(item.clone());
            }
        }

        ZthreadsStripResult {
            flags: Self { items: kept },
            removed_value,
            has_other_z_flags,
        }
    }
}

/// Known `rustc` options that consume the immediately following argv token as
/// their value.
fn is_two_token_flag(token: &str) -> bool {
    matches!(
        token,
        "-C" | "--codegen"
            | "--cfg"
            | "--check-cfg"
            | "-L"
            | "-l"
            | "-D"
            | "--deny"
            | "-W"
            | "--warn"
            | "-A"
            | "--allow"
            | "-F"
            | "--forbid"
            | "--cap-lints"
            | "--extern"
            | "--crate-type"
            | "--crate-name"
            | "--edition"
            | "--emit"
            | "--target"
            | "--sysroot"
            | "--remap-path-prefix"
            | "--out-dir"
            | "-o"
            | "-Z"
            | "--error-format"
            | "--json"
            | "--color"
            | "--print"
    )
}

/// Single-token flags whose attached payload may carry a filesystem path
/// containing spaces (e.g. `-Lnative=/my sdk/lib`, `--sysroot=/my sdk`).
fn attached_flag_accepts_space_continuation(token: &str) -> bool {
    token.starts_with('-')
        && (token.contains('=')
            || (token.starts_with("-L") && token.len() > 2)
            || (token.starts_with("-C") && token.len() > 2))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_encoded_0x1f_with_spaces_and_repeated_pairs() {
        let mut flags = RustFlags::new();
        flags
            .push_pair("-C", "link-arg=/LIBPATH:/soldr sdk/lib")
            .push_pair("--cfg", "a")
            .push_pair("--cfg", "b")
            .push_pair("-L", "/path a")
            .push_pair("-L", "/path b")
            .push_pair("-l", "foo")
            .push_pair("-l", "bar")
            .push_pair("-D", "warnings")
            .push_pair("-D", "unused")
            .push_pair("-A", "dead_code")
            .push_pair("-W", "clippy::all");

        let encoded = flags.to_encoded_0x1f();
        assert_eq!(RustFlags::from_encoded_0x1f(&encoded), flags);
        assert!(
            flags.to_whitespace_lossless().is_none(),
            "space-bearing paths cannot be serialized losslessly as whitespace"
        );
    }

    #[test]
    fn to_whitespace_lossless_succeeds_without_spaces() {
        let mut flags = RustFlags::new();
        flags.push_codegen("opt-level=2").push_flag("-Dwarnings");
        assert_eq!(
            flags.to_whitespace_lossless().as_deref(),
            Some("-C opt-level=2 -Dwarnings")
        );
    }

    #[test]
    fn merge_never_drops_repeated_two_token_flags_or_short_prefixes() {
        let base = RustFlags::from_whitespace(
            "-O2 --cfg a -L /a -l foo -D warnings -A dead_code -W unused",
        );
        let extra = RustFlags::from_whitespace(
            "-O --cfg b -L /b -l bar -D unused -A clippy::all -W rust_2018_idioms",
        );
        let merged = base.merged(&extra);
        assert_eq!(
            merged.to_argv(),
            vec![
                "-O2",
                "--cfg",
                "a",
                "-L",
                "/a",
                "-l",
                "foo",
                "-D",
                "warnings",
                "-A",
                "dead_code",
                "-W",
                "unused",
                "-O",
                "--cfg",
                "b",
                "-L",
                "/b",
                "-l",
                "bar",
                "-D",
                "unused",
                "-A",
                "clippy::all",
                "-W",
                "rust_2018_idioms",
            ]
        );
    }

    #[test]
    fn from_whitespace_separates_lnative_from_preceding_c_flag_and_keeps_spaces() {
        let parsed = RustFlags::from_whitespace(
            "-C link-arg=--sysroot=/cat dir/sysroot -Lnative=/lzma sysroot/lib -C link-self-contained=no",
        );
        assert_eq!(
            parsed.to_argv(),
            vec![
                "-C",
                "link-arg=--sysroot=/cat dir/sysroot",
                "-Lnative=/lzma sysroot/lib",
                "-C",
                "link-self-contained=no",
            ]
        );
    }

    #[test]
    fn crt_linkage_respects_last_mention_and_ignores_unrelated_paths() {
        assert_eq!(
            RustFlags::from_whitespace("-C opt-level=3").crt_linkage(),
            None
        );
        assert_eq!(
            RustFlags::from_whitespace("-C link-arg=/path/+crt-static/lib").crt_linkage(),
            None
        );
        assert_eq!(
            RustFlags::from_whitespace("-C target-feature=+crt-static").crt_linkage(),
            Some(CrtLinkage::Static)
        );
        assert_eq!(
            RustFlags::from_whitespace("-C target-feature=+crt-static,-crt-static").crt_linkage(),
            Some(CrtLinkage::Dynamic)
        );
        assert_eq!(
            RustFlags::from_whitespace("-Ctarget-feature=-crt-static,+crt-static").crt_linkage(),
            Some(CrtLinkage::Static)
        );

        let a = RustFlags::from_whitespace("-C target-feature=+crt-static");
        let b = RustFlags::from_whitespace("-C target-feature=-crt-static");
        let c = RustFlags::from_whitespace("-C target-feature=+crt-static");
        let merged = a.merged(&b).merged(&c);
        assert_eq!(merged.crt_linkage(), Some(CrtLinkage::Static));
    }

    #[test]
    fn has_codegen_backend_detects_z_and_c_forms() {
        assert!(!RustFlags::from_whitespace("-C opt-level=2").has_codegen_backend());
        assert!(RustFlags::from_whitespace("-Z codegen-backend=cranelift").has_codegen_backend());
        assert!(RustFlags::from_whitespace("-Zcodegen-backend=cranelift").has_codegen_backend());
        assert!(RustFlags::from_whitespace("-C codegen-backend=llvm").has_codegen_backend());
        assert!(RustFlags::from_whitespace("--codegen=codegen-backend=llvm").has_codegen_backend());
    }

    #[test]
    fn strip_zthreads_handles_attached_and_paired_and_rejects_other_z_flags() {
        let flags = RustFlags::from_encoded_0x1f("-C\u{1f}opt-level=2\u{1f}-Zthreads=4");
        assert!(flags.mentions_zthreads());
        let stripped = flags.strip_zthreads();
        assert_eq!(stripped.removed_value.as_deref(), Some("4"));
        assert!(!stripped.has_other_z_flags);
        assert_eq!(stripped.flags.to_encoded_0x1f(), "-C\u{1f}opt-level=2");

        let paired = RustFlags::from_whitespace("-C debuginfo=1 -Z threads=8");
        assert!(paired.mentions_zthreads());
        let stripped_paired = paired.strip_zthreads();
        assert_eq!(stripped_paired.removed_value.as_deref(), Some("8"));
        assert!(!stripped_paired.has_other_z_flags);
        assert_eq!(
            stripped_paired.flags.to_whitespace_lossless().as_deref(),
            Some("-C debuginfo=1")
        );

        let mixed = RustFlags::from_whitespace("-Zthreads=8 -Zshare-generics=y");
        let stripped_mixed = mixed.strip_zthreads();
        assert!(stripped_mixed.has_other_z_flags);
    }
}
