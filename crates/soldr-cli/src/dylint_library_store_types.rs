//! Strong-type path, channel, ABI, target, and idle-lock witnesses for the
//! shared Dylint library store (`ST-13`, `ST-19`, `ADV5-06`, `ADV5-07`).

use std::path::Path;

use kernal_api::hash::Sha256Hasher;

use super::normalize_store_channel;

/// Validated single-path-segment store key component (`ADV5-07`).
///
/// Forbids empty strings, `.`, `..`, NUL, and path separators so an explicit
/// absolute toolchain (`+/opt/my-nightly`) or malformed triple can never
/// escape `store_root` via `Path::join`.
pub(super) fn normalize_store_channel_segment(channel: &str, triple: &str) -> String {
    let normalized = normalize_store_channel(channel, triple);
    if is_safe_store_segment(normalized) {
        normalized.to_owned()
    } else {
        let digest = Sha256Hasher::digest(channel.as_bytes()).to_hex();
        format!("path-{}", &digest[..12])
    }
}

pub(super) fn normalize_store_triple_segment(triple: &str) -> String {
    if is_safe_store_segment(triple) {
        triple.to_owned()
    } else {
        let digest = Sha256Hasher::digest(triple.as_bytes()).to_hex();
        format!("triple-{}", &digest[..12])
    }
}

pub(super) fn is_safe_store_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && !segment.contains(['/', '\\', '\0'])
        && !segment.contains("..")
}

/// Compiler ABI identity folded into closure store keys and source-freshness
/// digests so updating a floating toolchain (`nightly`, `beta`, `stable`, or a
/// local path toolchain) never reuses ABI-incompatible `.so` artifacts
/// (`ADV5-06`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CompilerAbiIdentity {
    pub(super) channel_segment: String,
    pub(super) release: Option<String>,
    pub(super) commit: Option<String>,
}

impl CompilerAbiIdentity {
    pub(super) fn resolve(channel: &str, triple: &str) -> Self {
        let channel_segment = normalize_store_channel_segment(channel, triple);
        let (release, commit) = observed_abi_from_env(channel).unwrap_or_else(|| {
            if !crate::dylint_libraries::is_dated_nightly(normalize_store_channel(channel, triple))
            {
                observe_installed_floating_compiler(channel, triple)
                    .map(|(r, c)| (Some(r), Some(c)))
                    .unwrap_or((None, None))
            } else {
                (None, None)
            }
        });
        Self {
            channel_segment,
            release,
            commit,
        }
    }

    pub(super) fn from_active_env() -> Option<Self> {
        let channel = crate::core::EnvKey::SoldrDylintToolchain
            .var()
            .ok()
            .filter(|v| !v.trim().is_empty())?;
        let host = crate::pyo3_detect::host_triple();
        Some(Self::resolve(&channel, host))
    }
}

/// Fast local ABI probe for floating or explicit-path toolchains (`ADV5-06`).
/// Checks for an existing `bin/rustc` on disk directly (avoiding slow `rustup`
/// invocations when the floating channel is not installed locally).
fn observe_installed_floating_compiler(channel: &str, triple: &str) -> Option<(String, String)> {
    let rustc_name = crate::platform::executable::name::native("rustc");
    let direct_path = Path::new(channel);
    let candidate = if direct_path.is_absolute() {
        let bin = direct_path.join("bin").join(&rustc_name);
        bin.is_file().then_some(bin)
    } else if let Ok(home) = crate::dylint_rustup_home::dylint_rustup_home() {
        let toolchains = home.join("toolchains");
        [
            toolchains.join(channel).join("bin").join(&rustc_name),
            toolchains
                .join(format!("{channel}-{triple}"))
                .join("bin")
                .join(&rustc_name),
        ]
        .into_iter()
        .find(|p| p.is_file())
    } else {
        None
    }?;
    let timeout = crate::core::command_output_timeout();
    let client =
        crate::core::tools::rustc::Rustc::with_options(crate::core::tools::rustc::RustcOptions {
            executable: crate::core::tools::rustc::RustcExecutable::Path(&candidate),
            deadline: crate::core::tools::rustc::RustcDeadline::Custom(timeout),
            ..crate::core::tools::rustc::RustcOptions::default()
        });
    let info = crate::cli_runtime::drive_sync_tool(
        client.verbose_version(),
        timeout.saturating_add(std::time::Duration::from_secs(5)),
    )
    .ok()?
    .ok()?;
    let release = info.release?;
    let commit = info.commit_hash?;
    Some((release, commit))
}

fn observed_abi_from_env(channel: &str) -> Option<(Option<String>, Option<String>)> {
    let active_matches = crate::core::EnvKey::SoldrDylintToolchain
        .var()
        .ok()
        .is_some_and(|active| {
            crate::dylint_libraries::canonical_channel(&active)
                == crate::dylint_libraries::canonical_channel(channel)
        });
    if active_matches {
        let release = crate::core::EnvKey::SoldrDylintRustcRelease
            .var()
            .ok()
            .filter(|v| !v.trim().is_empty());
        let commit = crate::core::EnvKey::SoldrDylintRustcCommitHash
            .var()
            .ok()
            .filter(|v| !v.trim().is_empty());
        if release.is_some() || commit.is_some() {
            return Some((release, commit));
        }
    }
    let configured_matches = crate::core::EnvKey::SoldrDylintConfiguredToolchain
        .var()
        .ok()
        .is_some_and(|configured| {
            crate::dylint_libraries::canonical_channel(&configured)
                == crate::dylint_libraries::canonical_channel(channel)
        });
    if configured_matches {
        let release = crate::core::EnvKey::SoldrDylintConfiguredRustcRelease
            .var()
            .ok()
            .filter(|v| !v.trim().is_empty());
        let commit = crate::core::EnvKey::SoldrDylintConfiguredRustcCommitHash
            .var()
            .ok()
            .filter(|v| !v.trim().is_empty());
        if release.is_some() || commit.is_some() {
            return Some((release, commit));
        }
    }
    None
}

/// Validated Cargo target output directory segment derived from a target triple
/// or custom target JSON path (`ADV5-07`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CargoTargetOutputName {
    Triple(String),
    CustomJsonStem(String),
}

impl CargoTargetOutputName {
    pub(super) fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let path = Path::new(trimmed);
        if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            let stem = path.file_stem()?.to_str()?;
            if is_safe_store_segment(stem) {
                return Some(Self::CustomJsonStem(stem.to_owned()));
            }
            return None;
        }
        if let Ok(spec) = crate::core::TargetSpec::parse(trimmed) {
            let triple = spec.triple();
            if is_safe_store_segment(&triple) {
                return Some(Self::Triple(triple));
            }
        }
        None
    }

    pub(super) fn dir_segment(&self) -> &str {
        match self {
            Self::Triple(triple) | Self::CustomJsonStem(triple) => triple.as_str(),
        }
    }
}

impl PartialEq<&str> for CargoTargetOutputName {
    fn eq(&self, other: &&str) -> bool {
        self.dir_segment() == *other
    }
}

/// Typed path role for a worktree Cargo `target/` directory (`ST-19`).
#[derive(Clone, Copy)]
pub(super) struct WorktreeTargetDir<'a>(&'a Path);

impl<'a> WorktreeTargetDir<'a> {
    pub(super) fn new(path: &'a Path) -> Self {
        Self(path)
    }

    pub(super) fn as_path(self) -> &'a Path {
        self.0
    }
}

/// Typed path role for a keyed shared Dylint closure store directory (`ST-19`).
#[derive(Clone, Copy)]
pub(super) struct DylintStoreEntryDir<'a>(&'a Path);

impl<'a> DylintStoreEntryDir<'a> {
    pub(super) fn new(path: &'a Path) -> Self {
        Self(path)
    }

    pub(super) fn as_path(self) -> &'a Path {
        self.0
    }
}

/// Live proof that every Cargo lock sentinel under `dir` is held exclusively
/// by this process (`ST-13`), preventing the TOCTOU bug where `CargoLockGuard`
/// was dropped immediately after `matches!(cargo_lock::probe(..), Ok(Idle(_)))`.
#[must_use]
pub(super) struct LockedIdleDir<'a> {
    _dir: &'a Path,
    _guard: crate::cache_lib::cargo_lock::CargoLockGuard,
}

impl<'a> LockedIdleDir<'a> {
    pub(super) fn try_acquire(dir: &'a Path) -> Option<Self> {
        match crate::cache_lib::cargo_lock::probe(dir) {
            Ok(crate::cache_lib::cargo_lock::CargoLockProbe::Idle(guard)) => Some(Self {
                _dir: dir,
                _guard: guard,
            }),
            Ok(crate::cache_lib::cargo_lock::CargoLockProbe::Active(_)) | Err(_) => None,
        }
    }
}
