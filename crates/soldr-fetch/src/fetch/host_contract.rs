//! The soldr <-> host contract: every rule a Forge host (gh-runner, the
//! soldrix image lanes) builds its shared layout on.
//!
//! gh-runner shares one read-only toolchain image, one repo-cache EROFS lower
//! and one compiler cache across runner slots. That only works while soldr
//! keeps resolving the same paths, reading the same environment and never
//! writing or hardlinking out of a read-only lower. On 2026-12-19 four soldr
//! changes broke that silently (soldr#5145 slot-scoped the host-ci root,
//! soldr#5193 hardlinked out of an overlay lower, soldr#5206 moved Dylint
//! drivers under a versioned root, a soldr bump changed the asset list).
//!
//! This module is the single typed statement of those rules:
//!
//! * [`HostContractRules::current`] builds the rules from the constants and
//!   types the implementation itself uses, so moving a path constant changes
//!   the contract;
//! * `contracts/soldr-host-contract.v1.json` is the checked-in copy, and a
//!   golden test fails when the two differ;
//! * [`RULES_FINGERPRINT`] pins the rules for [`HOST_CONTRACT_VERSION`]: a
//!   rule change that keeps the version fails a test, so a change is always a
//!   deliberate version bump that gh-runner must adopt before it can pin the
//!   new soldr;
//! * conformance tests (`host_contract_tests.rs`, and the hardlink test in
//!   soldr-cache) run the real resolvers against a simulated host layout and
//!   check that they behave as the rules say;
//! * `soldr host-contract` prints [`HostContractDump`], which gh-runner checks
//!   against its vendored copy before it pins or images a soldr.

use serde::{Deserialize, Serialize};

use crate::core::scope::{LOWER_TOOLCHAIN_STAMP, SCOPES_DIR_NAME};
use crate::core::EnvKey;
use crate::fetch::DylintDriverVersion;

/// `schema` of every contract document.
pub const HOST_CONTRACT_SCHEMA: &str = "soldr-host-contract";

/// The contract version this soldr implements. Bump it (and add
/// `contracts/soldr-host-contract.v<N>.json`) whenever a rule changes; never
/// change a rule under an existing version.
pub const HOST_CONTRACT_VERSION: u32 = 1;

/// sha256 of the compact JSON of [`HostContractRules::current`] for
/// [`HOST_CONTRACT_VERSION`]. A test recomputes it.
pub const RULES_FINGERPRINT: &str =
    "b0e5e1e3d75b9433d3b80f1b382804f9ae3502efbd059f7a073760f4673d6d7d";

/// Completion marker of a catalogue/release bundle directory
/// (`bin/<asset>-<version>/.complete`, `sdk/<target>/<asset>/<version>/.complete`).
pub const BUNDLE_STAMP: &str = ".complete";

/// Directory under a cache mount that holds soldr's per-target host-ci roots
/// (`.github/scripts/forge_mounts.py` `HOST_CI_DIR`).
pub const HOST_CI_DIR: &str = "soldr-host-ci";
/// Leaf of a host-ci root (`forge_mounts.py` `HOST_CI_LEAF`).
pub const HOST_CI_LEAF: &str = "host-ci";

/// soldr-daemon runtime state under a cache root; never sealed into a lower.
pub const DAEMON_RUNTIME_DIR: &str = "cache/soldr-daemon";

/// The checked-in document: `contracts/soldr-host-contract.v<N>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostContractFile {
    pub schema: String,
    pub contract_version: u32,
    pub rules: HostContractRules,
}

/// What `soldr host-contract` prints: the file plus this build's pins, which
/// change without a contract bump (gh-runner compares them to its own pins).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostContractDump {
    pub schema: String,
    pub contract_version: u32,
    pub rules_fingerprint: String,
    pub rules: HostContractRules,
    pub pins: HostContractPins,
}

/// Version facts that couple soldr to setup-soldr, gh-runner's
/// `soldr_override` and the Dylint driver a host may pre-stage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostContractPins {
    /// This soldr's version (`CARGO_PKG_VERSION`).
    pub soldr_version: String,
    /// The cargo-dylint version this soldr runs; its drivers live under
    /// `dylint.driver_root` with `{version}` set to this.
    pub dylint_version: String,
}

/// Every rule, grouped by the shared resource it governs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostContractRules {
    pub env: EnvRules,
    pub scope: ScopeRules,
    pub toolchain_lower: ToolchainLowerRules,
    pub shared_tools: SharedToolsRules,
    pub host_ci: HostCiRules,
    pub dylint: DylintRules,
    pub hardlink: HardlinkRules,
    pub runtime_paths: RuntimePathRules,
    pub assets: AssetRules,
}

/// Environment variables the host sets and soldr reads (or soldr hands on).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvRules {
    /// Read-only shared toolchain image root.
    pub toolchain_lower: String,
    /// Host-shared immutable `bin/` + `sdk/` root.
    pub shared_tools_dir: String,
    /// Values of `shared_tools_dir` that disable host sharing.
    pub shared_tools_off_values: Vec<String>,
    /// Writable soldr root.
    pub cache_dir: String,
    /// Scope id: moves every writable path under `<root>/scopes/<id>`.
    pub scope: String,
    /// Scope id handed to the compiler cache.
    pub zccache_scope: String,
    /// Compiler-cache directory; a caller-set value is used as-is.
    pub zccache_cache_dir: String,
    /// JSONL log soldr appends lower-miss records to.
    pub restore_log: String,
    /// Caller-chosen Dylint driver root; soldr never rewrites it.
    pub dylint_driver_path: String,
}

/// `SOLDR_SCOPE` layout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopeRules {
    /// `<root>/<scopes_dir>/<id>`.
    pub scoped_root: String,
    /// Characters kept in an id; every other character becomes `_`.
    pub id_charset: String,
}

/// The read-only toolchain lower (`SOLDR_TOOLCHAIN_LOWER`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolchainLowerRules {
    /// soldr never creates, writes, stamps or links anything in the lower.
    pub never_written: bool,
    /// Accepted rustup toolchain directories, relative to the lower.
    pub toolchain_dirs: Vec<String>,
    /// Stamp that makes a lower toolchain count as installed.
    pub toolchain_stamp: String,
    /// A component or target missing from a stamped lower toolchain is an
    /// error before any rustup call (never an install into the lower).
    pub missing_component_is_error: bool,
    /// Where a `bin/`-rooted bundle is looked up in the lower, in order.
    pub bin_candidates: Vec<String>,
    /// Where any other root-relative bundle (`sdk/...`) is looked up.
    pub root_candidates: Vec<String>,
    /// Completion marker inside a bundle directory.
    pub bundle_stamp: String,
    /// Fields of the JSONL record soldr appends to `env.restore_log` on a miss.
    pub miss_record_event: String,
    pub miss_record_fields: Vec<String>,
}

/// The host-shared tools root (`SOLDR_SHARED_TOOLS_DIR`, default `~/.soldr`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SharedToolsRules {
    /// Lookups after the lower, when the shared root differs from the root.
    pub bin_candidates: Vec<String>,
    pub root_candidates: Vec<String>,
    /// Scoped (`SOLDR_SCOPE`) and synthetic roots never consult it.
    pub scoped_roots_skip: bool,
}

/// Compiler-cache roots on a runner cache mount (setup-soldr `forge_env.py`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostCiRules {
    /// The path the repo-cache EROFS lower serves. Has no slot component.
    pub shared_lower_root: String,
    /// One runner slot's private root, for a mount slots share writably.
    pub slot_scoped_root: String,
    /// A writable overlay (private upper over the shared lower) uses
    /// `shared_lower_root`.
    pub private_overlay_uses: String,
    /// Any other mount uses `slot_scoped_root` (one root-owner.lock per slot).
    pub shared_writable_uses: String,
}

/// Dylint driver layout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DylintRules {
    /// soldr's own driver root, keyed by the cargo-dylint version.
    pub driver_root: String,
    /// cargo-dylint's layout below a root.
    pub driver: String,
}

/// When soldr may deduplicate by `link(2)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HardlinkRules {
    /// Every volume kind soldr distinguishes.
    pub volume_kinds: Vec<String>,
    /// The only kinds a toolchain may be hardlinked from. Linking from an
    /// overlay copies the lower file up into the (RAM) upper.
    pub link_from: Vec<String>,
}

/// Paths a host must never seal into an immutable lower
/// (`contracts/cache-runtime-paths.v1.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimePathRules {
    pub always_exclude_dirs: Vec<String>,
    pub transient_dir_names: Vec<String>,
    pub transient_component_substrings: Vec<String>,
    pub transient_suffixes: Vec<String>,
}

/// How a host builds the shared toolchain image from soldr's own list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssetRules {
    /// argv after the soldr binary.
    pub list_argv: Vec<String>,
    pub materialize_argv: Vec<String>,
    pub list_schema_version: u32,
    /// Fields of one listed asset.
    pub asset_fields: Vec<String>,
}

fn strings<const N: usize>(items: [&str; N]) -> Vec<String> {
    items.into_iter().map(str::to_owned).collect()
}

/// The wire name of a volume kind.
#[must_use]
pub fn volume_kind_name(kind: crate::platform::fs::volume::VolumeKind) -> &'static str {
    use crate::platform::fs::volume::VolumeKind;
    match kind {
        VolumeKind::Writable => "writable",
        VolumeKind::CopyOnWriteOverlay => "copy-on-write-overlay",
        VolumeKind::ReadOnly => "read-only",
    }
}

impl HostContractRules {
    /// The rules this build implements.
    #[must_use]
    pub fn current() -> Self {
        use crate::platform::fs::volume::VolumeKind;
        Self {
            env: EnvRules {
                toolchain_lower: EnvKey::SoldrToolchainLower.name().to_owned(),
                shared_tools_dir: EnvKey::SoldrSharedToolsDir.name().to_owned(),
                shared_tools_off_values: strings(["off", "0"]),
                cache_dir: EnvKey::SoldrCacheDir.name().to_owned(),
                scope: EnvKey::SoldrScope.name().to_owned(),
                zccache_scope: EnvKey::ZccacheScope.name().to_owned(),
                zccache_cache_dir: EnvKey::ZccacheCacheDir.name().to_owned(),
                restore_log: EnvKey::ForgeNodeCacheRestoreLog.name().to_owned(),
                dylint_driver_path: EnvKey::DylintDriverPath.name().to_owned(),
            },
            scope: ScopeRules {
                scoped_root: format!("{{root}}/{SCOPES_DIR_NAME}/{{id}}"),
                id_charset: "[A-Za-z0-9._-]".to_owned(),
            },
            toolchain_lower: ToolchainLowerRules {
                never_written: true,
                toolchain_dirs: strings(["toolchains/{channel}", "toolchains/{channel}-{host}"]),
                toolchain_stamp: LOWER_TOOLCHAIN_STAMP.to_owned(),
                missing_component_is_error: true,
                bin_candidates: strings(["{lower}/{rel_from_bin}", "{lower}/bin/{rel_from_bin}"]),
                root_candidates: strings(["{lower}/{rel_from_root}"]),
                bundle_stamp: BUNDLE_STAMP.to_owned(),
                miss_record_event: "toolchain_lower_miss".to_owned(),
                miss_record_fields: strings(["event", "asset", "version", "rel_path"]),
            },
            shared_tools: SharedToolsRules {
                bin_candidates: strings(["{shared}/bin/{rel_from_bin}"]),
                root_candidates: strings(["{shared}/{rel_from_root}"]),
                scoped_roots_skip: true,
            },
            host_ci: HostCiRules {
                shared_lower_root: format!("{{mount}}/{HOST_CI_DIR}/{{target}}/{HOST_CI_LEAF}"),
                slot_scoped_root: format!(
                    "{{mount}}/{HOST_CI_DIR}/{{target}}/{{slot}}/{HOST_CI_LEAF}"
                ),
                private_overlay_uses: "shared_lower_root".to_owned(),
                shared_writable_uses: "slot_scoped_root".to_owned(),
            },
            dylint: DylintRules {
                driver_root: "{soldr_root}/dylint/drivers/v{version}".to_owned(),
                driver: "{driver_root}/{toolchain}/dylint-driver".to_owned(),
            },
            hardlink: HardlinkRules {
                volume_kinds: [
                    VolumeKind::Writable,
                    VolumeKind::CopyOnWriteOverlay,
                    VolumeKind::ReadOnly,
                ]
                .into_iter()
                .map(|kind| volume_kind_name(kind).to_owned())
                .collect(),
                link_from: vec![volume_kind_name(VolumeKind::Writable).to_owned()],
            },
            runtime_paths: RuntimePathRules {
                always_exclude_dirs: strings([DAEMON_RUNTIME_DIR]),
                transient_dir_names: strings(["staging"]),
                transient_component_substrings: strings([".tmp-"]),
                transient_suffixes: strings([".sock", ".socket", ".pid", ".lock", ".tmp"]),
            },
            assets: AssetRules {
                list_argv: strings(["toolchain", "assets", "--json"]),
                materialize_argv: strings([
                    "toolchain",
                    "materialize",
                    "--root",
                    "{root}",
                    "--assets",
                    "{assets_file}",
                    "--json",
                ]),
                list_schema_version: 1,
                asset_fields: strings([
                    "asset",
                    "version",
                    "target",
                    "install_rel_path",
                    "stamp",
                    "url",
                    "sha256",
                ]),
            },
        }
    }

    /// sha256 of the compact JSON form.
    ///
    /// # Panics
    /// Never: the rules are plain strings, numbers and booleans.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        let compact = serde_json::to_string(self).expect("contract rules serialize");
        crate::fetch::sha256_of(compact.as_bytes())
    }
}

impl HostContractFile {
    /// The document `contracts/soldr-host-contract.v<N>.json` must hold.
    #[must_use]
    pub fn current() -> Self {
        Self {
            schema: HOST_CONTRACT_SCHEMA.to_owned(),
            contract_version: HOST_CONTRACT_VERSION,
            rules: HostContractRules::current(),
        }
    }

    /// Pretty JSON with a trailing newline: the checked-in bytes.
    ///
    /// # Panics
    /// Never: see [`HostContractRules::fingerprint`].
    #[must_use]
    pub fn to_file_text(&self) -> String {
        let mut text = serde_json::to_string_pretty(self).expect("contract file serializes");
        text.push('\n');
        text
    }
}

impl HostContractDump {
    /// What `soldr host-contract` prints.
    ///
    /// # Errors
    /// When this build's cargo-dylint registry pin is missing or malformed.
    pub fn current() -> Result<Self, crate::core::SoldrError> {
        let rules = HostContractRules::current();
        Ok(Self {
            schema: HOST_CONTRACT_SCHEMA.to_owned(),
            contract_version: HOST_CONTRACT_VERSION,
            rules_fingerprint: rules.fingerprint(),
            rules,
            pins: HostContractPins {
                soldr_version: env!("CARGO_PKG_VERSION").to_owned(),
                dylint_version: DylintDriverVersion::pinned()?.to_string(),
            },
        })
    }
}

#[cfg(test)]
#[path = "host_contract_tests.rs"]
mod tests;
