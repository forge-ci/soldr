//! Typed Cargo subcommand and profile enums for [`crate::cargo_args`].

use std::fmt;

/// Non-empty Cargo profile name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NonEmptyString(String);

impl NonEmptyString {
    pub fn new(value: impl Into<String>) -> Option<Self> {
        let value = value.into();
        (!value.is_empty()).then_some(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for NonEmptyString {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for NonEmptyString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Canonical Cargo build profile.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CargoProfile {
    Dev,
    Test,
    Release,
    Bench,
    Custom(NonEmptyString),
}

impl CargoProfile {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "" => None,
            "dev" => Some(Self::Dev),
            "test" => Some(Self::Test),
            "release" => Some(Self::Release),
            "bench" => Some(Self::Bench),
            other => NonEmptyString::new(other).map(Self::Custom),
        }
    }

    /// Cargo profile name as written in `[profile.<name>]`.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Dev => "dev",
            Self::Test => "test",
            Self::Release => "release",
            Self::Bench => "bench",
            Self::Custom(name) => name.as_str(),
        }
    }

    /// Directory name under `target/[<triple>/]`.
    pub fn target_dir_name(&self) -> &str {
        match self {
            Self::Dev | Self::Test => "debug",
            Self::Release | Self::Bench => "release",
            Self::Custom(name) => name.as_str(),
        }
    }

    /// Cook-index key: profiles sharing a target directory share a cooked tree.
    pub fn cook_index_name(&self) -> &str {
        match self {
            Self::Dev | Self::Test => "dev",
            Self::Release | Self::Bench => "release",
            Self::Custom(name) => name.as_str(),
        }
    }

    /// Segment used in `CARGO_PROFILE_<SEGMENT>_*` environment variables.
    pub fn env_segment(&self) -> String {
        self.as_str().to_ascii_uppercase().replace('-', "_")
    }
}

impl fmt::Display for CargoProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Built-in Cargo subcommand verbs (including standard short aliases).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BuiltinCargoVerb {
    Build,
    Check,
    Test,
    Bench,
    Doc,
    Run,
    Rustc,
    Clippy,
    Fix,
    Install,
    Miri,
    Package,
    Publish,
    Fmt,
    Clean,
    Metadata,
    Tree,
    Fetch,
    Update,
    Add,
    Remove,
    Config,
    GenerateLockfile,
    Help,
    Info,
    Init,
    LocateProject,
    Login,
    Logout,
    New,
    Owner,
    Pkgid,
    Report,
    Search,
    Uninstall,
    Vendor,
    VerifyProject,
    Version,
    Yank,
}

impl BuiltinCargoVerb {
    pub fn parse(token: &str) -> Option<Self> {
        match token {
            "b" | "build" => Some(Self::Build),
            "c" | "check" => Some(Self::Check),
            "t" | "test" => Some(Self::Test),
            "bench" => Some(Self::Bench),
            "d" | "doc" => Some(Self::Doc),
            "r" | "run" => Some(Self::Run),
            "rustc" => Some(Self::Rustc),
            "clippy" => Some(Self::Clippy),
            "fix" => Some(Self::Fix),
            "install" => Some(Self::Install),
            "miri" => Some(Self::Miri),
            "package" => Some(Self::Package),
            "publish" => Some(Self::Publish),
            "fmt" => Some(Self::Fmt),
            "clean" => Some(Self::Clean),
            "metadata" => Some(Self::Metadata),
            "tree" => Some(Self::Tree),
            "fetch" => Some(Self::Fetch),
            "update" => Some(Self::Update),
            "add" => Some(Self::Add),
            "remove" => Some(Self::Remove),
            "config" => Some(Self::Config),
            "generate-lockfile" => Some(Self::GenerateLockfile),
            "help" => Some(Self::Help),
            "info" => Some(Self::Info),
            "init" => Some(Self::Init),
            "locate-project" => Some(Self::LocateProject),
            "login" => Some(Self::Login),
            "logout" => Some(Self::Logout),
            "new" => Some(Self::New),
            "owner" => Some(Self::Owner),
            "pkgid" => Some(Self::Pkgid),
            "report" => Some(Self::Report),
            "search" => Some(Self::Search),
            "uninstall" => Some(Self::Uninstall),
            "vendor" => Some(Self::Vendor),
            "verify-project" => Some(Self::VerifyProject),
            "version" => Some(Self::Version),
            "yank" => Some(Self::Yank),
            _ => None,
        }
    }

    pub fn canonical_name(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Check => "check",
            Self::Test => "test",
            Self::Bench => "bench",
            Self::Doc => "doc",
            Self::Run => "run",
            Self::Rustc => "rustc",
            Self::Clippy => "clippy",
            Self::Fix => "fix",
            Self::Install => "install",
            Self::Miri => "miri",
            Self::Package => "package",
            Self::Publish => "publish",
            Self::Fmt => "fmt",
            Self::Clean => "clean",
            Self::Metadata => "metadata",
            Self::Tree => "tree",
            Self::Fetch => "fetch",
            Self::Update => "update",
            Self::Add => "add",
            Self::Remove => "remove",
            Self::Config => "config",
            Self::GenerateLockfile => "generate-lockfile",
            Self::Help => "help",
            Self::Info => "info",
            Self::Init => "init",
            Self::LocateProject => "locate-project",
            Self::Login => "login",
            Self::Logout => "logout",
            Self::New => "new",
            Self::Owner => "owner",
            Self::Pkgid => "pkgid",
            Self::Report => "report",
            Self::Search => "search",
            Self::Uninstall => "uninstall",
            Self::Vendor => "vendor",
            Self::VerifyProject => "verify-project",
            Self::Version => "version",
            Self::Yank => "yank",
        }
    }

    pub fn engages_build_hooks(self) -> bool {
        matches!(
            self,
            Self::Build
                | Self::Check
                | Self::Test
                | Self::Bench
                | Self::Doc
                | Self::Run
                | Self::Rustc
                | Self::Clippy
                | Self::Fix
                | Self::Install
        )
    }

    pub fn may_compile_unmediated(self) -> bool {
        self.engages_build_hooks() || matches!(self, Self::Miri | Self::Package | Self::Publish)
    }

    pub fn is_metadata_only(self) -> bool {
        matches!(
            self,
            Self::Metadata
                | Self::Pkgid
                | Self::LocateProject
                | Self::VerifyProject
                | Self::Tree
                | Self::Version
                | Self::Help
                | Self::Config
                | Self::Info
                | Self::Search
        )
    }

    pub fn builds_pyo3(self) -> bool {
        matches!(
            self,
            Self::Build
                | Self::Check
                | Self::Test
                | Self::Bench
                | Self::Doc
                | Self::Run
                | Self::Rustc
                | Self::Clippy
                | Self::Fix
        )
    }

    pub fn default_profile(self) -> Option<CargoProfile> {
        match self {
            Self::Build
            | Self::Check
            | Self::Doc
            | Self::Run
            | Self::Rustc
            | Self::Clippy
            | Self::Fix => Some(CargoProfile::Dev),
            Self::Test => Some(CargoProfile::Test),
            Self::Bench => Some(CargoProfile::Bench),
            Self::Install => Some(CargoProfile::Release),
            Self::Miri
            | Self::Package
            | Self::Publish
            | Self::Fmt
            | Self::Clean
            | Self::Metadata
            | Self::Tree
            | Self::Fetch
            | Self::Update
            | Self::Add
            | Self::Remove
            | Self::Config
            | Self::GenerateLockfile
            | Self::Help
            | Self::Info
            | Self::Init
            | Self::LocateProject
            | Self::Login
            | Self::Logout
            | Self::New
            | Self::Owner
            | Self::Pkgid
            | Self::Report
            | Self::Search
            | Self::Uninstall
            | Self::Vendor
            | Self::VerifyProject
            | Self::Version
            | Self::Yank => None,
        }
    }
}

/// Inner verb of `cargo nextest <verb>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NextestVerb {
    Run,
    Archive,
    List,
    ShowConfig,
    SelfCmd,
    Other(String),
    None,
}

impl NextestVerb {
    pub fn parse(token: &str) -> Self {
        match token {
            "run" | "r" => Self::Run,
            "archive" => Self::Archive,
            "list" => Self::List,
            "show-config" => Self::ShowConfig,
            "self" => Self::SelfCmd,
            other => Self::Other(other.to_string()),
        }
    }

    pub fn accepts_cargo_config(&self) -> bool {
        matches!(self, Self::Run | Self::List | Self::Archive)
    }
}

/// Phase of `cargo chef <phase>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ChefPhase {
    Prepare,
    Cook,
    Recipe,
    Other(String),
    None,
}

impl ChefPhase {
    pub fn parse(token: &str) -> Self {
        match token {
            "prepare" => Self::Prepare,
            "cook" => Self::Cook,
            "recipe" => Self::Recipe,
            other => Self::Other(other.to_string()),
        }
    }
}

/// Known `cargo-<sub>` ecosystem tools outside the first-class variants above.
const KNOWN_CARGO_TOOLS: &[(&str, bool)] = &[
    ("deny", false),
    ("audit", false),
    ("llvm-cov", true),
    ("udeps", true),
    ("semver-checks", true),
    ("expand", true),
    ("zigbuild", true),
    ("xwin", true),
    ("binstall", true),
    ("machete", false),
];

fn lookup_known_tool(token: &str) -> Option<&'static str> {
    KNOWN_CARGO_TOOLS
        .iter()
        .find_map(|&(name, _)| (name == token).then_some(name))
}

fn known_tool_wraps_inner_build(tool: &str) -> bool {
    KNOWN_CARGO_TOOLS
        .iter()
        .find_map(|&(name, wraps)| (name == tool).then_some(wraps))
        .unwrap_or(false)
}

/// Typed classification of a Cargo subcommand.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CargoSubcommand {
    Builtin(BuiltinCargoVerb),
    Nextest(NextestVerb),
    Chef(ChefPhase),
    Dylint,
    Watch { inner: Vec<CargoSubcommand> },
    KnownTool(&'static str),
    Unknown(String),
}

impl CargoSubcommand {
    /// Classify a standalone subcommand token without trailing argv context.
    pub fn from_token(token: &str) -> Self {
        match token {
            "nextest" => Self::Nextest(NextestVerb::None),
            "chef" => Self::Chef(ChefPhase::None),
            "dylint" => Self::Dylint,
            "watch" => Self::Watch { inner: Vec::new() },
            other => {
                if let Some(verb) = BuiltinCargoVerb::parse(other) {
                    Self::Builtin(verb)
                } else if let Some(tool) = lookup_known_tool(other) {
                    Self::KnownTool(tool)
                } else {
                    Self::Unknown(other.to_string())
                }
            }
        }
    }

    /// True when the invocation should engage build-side hooks (cook hydrate,
    /// profile-debug defaults, startup disk warnings, target registry memo).
    pub fn engages_build_hooks(&self) -> bool {
        match self {
            Self::Builtin(verb) => verb.engages_build_hooks(),
            Self::Nextest(_) | Self::Chef(_) | Self::Dylint => true,
            Self::Watch { inner } => inner.iter().any(Self::engages_build_hooks),
            Self::KnownTool(tool) => known_tool_wraps_inner_build(tool),
            Self::Unknown(_) => false,
        }
    }

    /// True when an unmediated Cargo invocation may write compiler outputs.
    /// Unknown third-party plugins conservatively default to `true`.
    pub fn may_compile_unmediated(&self) -> bool {
        match self {
            Self::Builtin(verb) => verb.may_compile_unmediated(),
            Self::Nextest(_) | Self::Chef(_) | Self::Dylint | Self::Watch { .. } => true,
            Self::KnownTool(tool) => known_tool_wraps_inner_build(tool),
            Self::Unknown(_) => true,
        }
    }

    /// True when the command only inspects metadata/config and never compiles.
    pub fn is_metadata_only(&self) -> bool {
        match self {
            Self::Builtin(verb) => verb.is_metadata_only(),
            Self::Chef(ChefPhase::Prepare | ChefPhase::Recipe)
            | Self::Nextest(NextestVerb::ShowConfig) => true,
            Self::Nextest(_)
            | Self::Chef(_)
            | Self::Dylint
            | Self::Watch { .. }
            | Self::KnownTool(_)
            | Self::Unknown(_) => false,
        }
    }

    /// True when the subcommand builds through a target-aware PyO3 plan.
    pub fn builds_pyo3(&self) -> bool {
        matches!(self, Self::Builtin(verb) if verb.builds_pyo3())
    }

    /// Default Cargo profile for compiling subcommands when no explicit
    /// profile flag is passed.
    pub fn default_profile(&self) -> Option<CargoProfile> {
        match self {
            Self::Builtin(verb) => verb.default_profile(),
            Self::Nextest(verb) if verb.accepts_cargo_config() => Some(CargoProfile::Test),
            Self::Chef(ChefPhase::Cook) => Some(CargoProfile::Dev),
            Self::Nextest(_)
            | Self::Chef(_)
            | Self::Dylint
            | Self::Watch { .. }
            | Self::KnownTool(_)
            | Self::Unknown(_) => None,
        }
    }

    /// True when this subcommand compiles with a Cargo profile and accepts
    /// explicit `--release`/`-r`/`--profile`/`--cargo-profile` overrides.
    pub fn compiles_with_profile(&self) -> bool {
        self.default_profile().is_some()
            || matches!(self, Self::Dylint)
            || matches!(self, Self::KnownTool(tool) if known_tool_wraps_inner_build(tool))
    }

    /// True when the rustfmt zccache shim should be applied.
    pub fn should_apply_rustfmt_shim(&self) -> bool {
        match self {
            Self::Builtin(BuiltinCargoVerb::Fmt) => true,
            Self::Watch { inner } => inner
                .iter()
                .any(|sub| matches!(sub, Self::Builtin(BuiltinCargoVerb::Fmt))),
            Self::Builtin(_)
            | Self::Nextest(_)
            | Self::Chef(_)
            | Self::Dylint
            | Self::KnownTool(_)
            | Self::Unknown(_) => false,
        }
    }

    /// Canonical subcommand name (e.g. `"build"`, `"nextest"`, `"dylint"`).
    pub fn canonical_name(&self) -> &str {
        match self {
            Self::Builtin(verb) => verb.canonical_name(),
            Self::Nextest(_) => "nextest",
            Self::Chef(_) => "chef",
            Self::Dylint => "dylint",
            Self::Watch { .. } => "watch",
            Self::KnownTool(name) => name,
            Self::Unknown(name) => name.as_str(),
        }
    }
}
