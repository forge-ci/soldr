//! Every test runs in a private soldr state root (soldr#3516).
//!
//! soldr's tests start soldr brokers and daemons. Those resolve their state
//! from the process environment, not from anything a test is obliged to set:
//!
//! * the state root is `$SOLDR_CACHE_DIR`, else `$HOME/.soldr`
//!   (`soldr-core` `SoldrPaths::new`);
//! * the pinned-tool directory is `$HOME/.soldr/bin` even when
//!   `SOLDR_CACHE_DIR` moves the root (`SoldrPaths` `pinned_bin`, issue #426);
//! * the per-user broker is `$HOME/.soldr/broker/soldr-broker`, with its
//!   socket fallback and lease database under `$XDG_RUNTIME_DIR`
//!   (`soldr-cli` `broker_identity.rs` `ResolvedBrokerEndpoint::resolve`);
//! * a broker spawn forwards exactly `HOME`, `XDG_CONFIG_HOME`,
//!   `XDG_RUNTIME_DIR` and `TMPDIR` (`broker_spawn.rs`
//!   `HOME_IDENTITY_ENV_VARS`).
//!
//! A test that forgot to override one of them reached the developer's real
//! `~/.soldr` and broker; a leaked fixture daemon once claimed that root and
//! wedged every soldr build on the machine. Isolation was a per-test
//! convention, so it could not be relied on. This wrapper is the one place
//! every Unix test process passes through, so it overrides all of them,
//! unconditionally, before the test starts: no test can reach the caller's
//! soldr state unless it names that path explicitly. The caller's toolchain
//! homes stay reachable through `~/.cargo` / `~/.rustup` symlinks in the
//! private home, because they default from `HOME` and are not soldr state.
//! `PATH` entries inside the caller's soldr root (the front door's
//! `~/.soldr/<version>/shims`, its linker shims, the pinned `~/.soldr/bin`)
//! are dropped, and so is every variable naming a program there (`CC`,
//! `CARGO_TARGET_<triple>_LINKER`, ...): a test running one would re-enter
//! the caller's soldr and dial the caller's broker.

use soldr_core::core::CommandEnvExt as _;
use soldr_core::core::EnvKey;
use soldr_platform::process::test_child;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Exported to every isolated test: "this process runs in a wrapper-private
/// soldr root". `nextest_wrapper.sh` trusts an override of this wrapper only
/// under it (or `CI=true`), so a nested run cannot bypass the isolation.
#[cfg(test)]
pub(crate) const ISOLATED_ENV: &str = "SOLDR_TEST_ISOLATED";

/// What an outer `soldr cargo` front door exports to Cargo, which Nextest
/// hands on to every test: the outer build's route, session and wrapper
/// shim. Each names state in the *caller's* root (the shim lives under the
/// caller's `~/.soldr`, the route belongs to the caller's broker), so a test
/// inheriting them would dial the caller's daemon -- or, with its private
/// root, a route that does not exist there ("could not connect to the soldr
/// daemon (route ...)"). The runner cache opt-in would similarly let the
/// test's own daemon use the caller's mount instead of the private root, and
/// so would a caller's `ZCCACHE_CACHE_DIR`, which Soldr honours on every host
/// (soldr#5171).
/// A runner's extraction cache override likewise bypasses the private root.
/// An outer `soldr --no-cache` exports `SOLDR_CACHE_ENABLED=0` for its own
/// re-entries (soldr#4447); a test's nested soldr must not inherit it, or
/// every cache-path assertion silently sees the cache disabled.
/// The outer CLI may also have delegated to a newer installed Soldr.
/// Inheriting its marker would skip delegation and exempt unrelated test
/// invocations from reentrancy checks.
/// A runner's read-only toolchain lower (`SOLDR_TOOLCHAIN_LOWER`, with its
/// `_STRICT` switch) is the same kind of outer state: a test that builds its
/// own private toolchain root must not have lookups served from, or installs
/// refused by, the runner's image.
/// An outer `SOLDR_ARTIFACT_LEASE_DIR` would make every test write the
/// caller's lease books instead of the ones under its private `HOME`.
/// Likewise a runner's per-job Cargo mirror (`FORGE_CARGO_MIRROR_CONFIG`)
/// would inject `--config <path>` into test-spawned `soldr cargo` argv.
/// The outer `soldr cargo nextest` / `soldr ci-test` driver also stamps
/// `IN_SOLDR_PID` and `IN_SOLDR_ROLE` on its own environment. A test binary
/// models a fresh user session, not an unsanctioned re-entry beneath the outer
/// test driver: inheriting those markers causes tests invoking `$CARGO` (the CI
/// Cargo guard's `soldr cargo` shim) or `soldr` directly to fail under
/// `SOLDR_REENTRANCY_GUARD=strict`, while scrubbing them keeps
/// `SOLDR_REENTRANCY_GUARD` live for any real re-entry inside a test.
const OUTER_SESSION_ENVS: [EnvKey; 18] = [
    EnvKey::ForgeCargoMirrorConfig,
    EnvKey::ForgeNodeCache,
    EnvKey::InSoldrPid,
    EnvKey::InSoldrRole,
    EnvKey::SoldrArtifactLeaseDir,
    EnvKey::SoldrBrokerService,
    EnvKey::SoldrBrokerWantedVersion,
    EnvKey::SoldrBuildSessionId,
    EnvKey::SoldrCacheEnabled,
    EnvKey::SoldrEffectiveRustcWrapper,
    EnvKey::SoldrEffectiveRustcWrapperOrigin,
    EnvKey::SoldrExtractCacheDir,
    EnvKey::SoldrGlobalDelegating,
    EnvKey::SoldrSharedToolsDir,
    EnvKey::SoldrToolchainLower,
    EnvKey::SoldrToolchainLowerStrict,
    EnvKey::RustcWrapper,
    EnvKey::ZccacheCacheDir,
];

/// The caller's soldr state roots, as the code under test would resolve them
/// from the wrapper's own environment: `$SOLDR_CACHE_DIR` and `$HOME/.soldr`
/// (the pinned-tool and shim directories stay under `$HOME/.soldr` even when
/// `SOLDR_CACHE_DIR` moves the root).
fn caller_soldr_roots() -> Vec<PathBuf> {
    let non_empty = |name: EnvKey| name.get_os().filter(|value| !value.is_empty());
    let mut roots: Vec<PathBuf> = non_empty(EnvKey::SoldrCacheDir)
        .map(PathBuf::from)
        .into_iter()
        .collect();
    if let Some(home) = non_empty(EnvKey::Home) {
        roots.push(PathBuf::from(home).join(".soldr"));
    }
    roots
}

/// Pre-canonicalized caller soldr state roots computed once per wrapper
/// invocation (soldr#5689).
struct CallerRoots {
    all: Vec<PathBuf>,
}

impl CallerRoots {
    fn from_raw(roots: Vec<PathBuf>) -> Self {
        let mut all = Vec::with_capacity(roots.len() * 2);
        for root in roots {
            if !all.contains(&root) {
                all.push(root.clone());
            }
            if let Ok(canonical) = std::fs::canonicalize(&root) {
                if !all.contains(&canonical) {
                    all.push(canonical);
                }
            }
        }
        Self { all }
    }

    fn is_empty(&self) -> bool {
        self.all.is_empty()
    }

    fn contains_raw(&self, candidate: &Path) -> bool {
        self.all.iter().any(|root| candidate.starts_with(root))
    }

    /// Is `path` inside one of the caller's roots? Judged both as written and
    /// canonicalized on each side, so a symlinked (or, on Windows,
    /// `\\?\`-prefixed) spelling of either is judged by what it resolves to.
    fn contains(&self, path: &Path) -> bool {
        self.contains_raw(path)
            || std::fs::canonicalize(path).is_ok_and(|resolved| self.contains_raw(&resolved))
    }
}

/// `path_dirs` without the entries that lie inside any of `roots`.
fn strip_entries_under_roots(
    path_dirs: &[PathBuf],
    roots: &CallerRoots,
) -> Result<OsString, std::env::JoinPathsError> {
    std::env::join_paths(
        path_dirs
            .iter()
            .filter(|entry| entry.as_os_str().is_empty() || !roots.contains(entry)),
    )
}

#[cfg(test)]
fn strip_entries_under(
    path: &OsStr,
    roots: &[PathBuf],
) -> Result<OsString, std::env::JoinPathsError> {
    let caller_roots = CallerRoots::from_raw(roots.to_vec());
    let path_dirs: Vec<PathBuf> = std::env::split_paths(path).collect();
    strip_entries_under_roots(&path_dirs, &caller_roots)
}

fn is_tool_override_key(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CC" | "CXX"
            | "AR"
            | "LD"
            | "LINKER"
            | "RANLIB"
            | "NM"
            | "STRIP"
            | "OBJCOPY"
            | "DLLTOOL"
            | "WINDRES"
            | "RUSTC"
            | "CARGO"
    ) || upper.starts_with("CC_")
        || upper.starts_with("CXX_")
        || upper.starts_with("AR_")
        || upper.starts_with("HOST_CC")
        || upper.starts_with("HOST_CXX")
        || upper.starts_with("HOST_AR")
        || upper.starts_with("TARGET_CC")
        || upper.starts_with("TARGET_CXX")
        || upper.starts_with("TARGET_AR")
        || upper.starts_with("RUSTC_")
        || upper.ends_with("_LINKER")
        || upper.ends_with("_CC")
        || upper.ends_with("_CXX")
        || upper.ends_with("_AR")
}

fn value_has_path_separator(value: &OsStr) -> bool {
    value
        .as_encoded_bytes()
        .iter()
        .any(|&byte| byte == b'/' || byte == b'\\')
}

/// Only inspect env vars whose value carries a path separator or whose key
/// names a tool/linker override; skip plain metadata like `GITHUB_*` and
/// `CARGO_PKG_*` (soldr#5689).
fn should_inspect_env(name: &OsStr, value: &OsStr) -> bool {
    // Explicit toolchain homes are directories, never executable overrides.
    // apply() skips creating private-home links for these inherited homes.
    if EnvKey::Path.matches(name)
        || EnvKey::CargoHome.matches(name)
        || EnvKey::RustupHome.matches(name)
    {
        return false;
    }
    if value_has_path_separator(value) {
        return true;
    }
    name.to_str().is_some_and(is_tool_override_key)
}

/// Does the variable value `value` name a program inside `roots`? Its first
/// whitespace-separated word is the program (`CC` may read
/// `<shim> <real compiler>`): an absolute path is judged directly, a bare
/// name by where `path_dirs` resolves it -- `clang-<digest>` is a linker
/// shim the outer front door put on PATH.
fn names_program_under_roots(value: &OsStr, path_dirs: &[PathBuf], roots: &CallerRoots) -> bool {
    let Some(program) = value
        .to_str()
        .and_then(|text| text.split_whitespace().next())
    else {
        return false;
    };
    let program = Path::new(program);
    if program.is_absolute() {
        return roots.contains(program);
    }
    if program.components().count() != 1 {
        return false;
    }
    path_dirs
        .iter()
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
        .is_some_and(|found| roots.contains(&found))
}

#[cfg(test)]
fn names_program_under(value: &OsStr, path: &OsStr, roots: &[PathBuf]) -> bool {
    let caller_roots = CallerRoots::from_raw(roots.to_vec());
    let path_dirs: Vec<PathBuf> = std::env::split_paths(path).collect();
    names_program_under_roots(value, &path_dirs, &caller_roots)
}

/// The variables a test's soldr state is resolved from, and where each one
/// points inside the private root.
fn identity(root: &Path) -> [(EnvKey, PathBuf); 7] {
    let home = root.join("h");
    [
        (EnvKey::SoldrCacheDir, home.join(".soldr")),
        (EnvKey::XdgConfigHome, home.join(".config")),
        (EnvKey::XdgCacheHome, home.join(".cache")),
        (EnvKey::XdgDataHome, home.join(".local").join("share")),
        (EnvKey::XdgStateHome, home.join(".local").join("state")),
        (EnvKey::XdgRuntimeDir, root.join("r")),
        (EnvKey::Home, home),
    ]
}

/// Point every soldr state input of `command` inside `root`, which the
/// caller has already created (mode 0700). Fails when the layout cannot be
/// created: a test never runs against the caller's state instead.
pub(crate) fn apply(command: &mut Command, root: &Path) -> std::io::Result<()> {
    if !root.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("isolation root does not exist: {}", root.display()),
        ));
    }
    let home = root.join("h");
    std::fs::create_dir_all(&home)?;
    // The toolchain homes default from HOME and are not soldr state. Resolve
    // them from the caller's environment before moving HOME, and reach them
    // through symlinks in the private home rather than by exporting
    // CARGO_HOME / RUSTUP_HOME: an explicit variable is itself an input the
    // code under test resolves differently from an unset one. A caller that
    // set them explicitly keeps them, unchanged, by inheritance.
    for (name, resolved, leaf) in [
        (
            EnvKey::CargoHome,
            soldr_core::core::resolve_cargo_home(),
            ".cargo",
        ),
        (
            EnvKey::RustupHome,
            soldr_core::core::resolve_rustup_home(),
            ".rustup",
        ),
    ] {
        if name.get_os().is_some_and(|value| !value.is_empty()) {
            continue;
        }
        if let Some(target) = resolved.filter(|path| path.is_dir()) {
            test_child::link_dir(&target, &home.join(leaf))?;
        }
    }
    for name in OUTER_SESSION_ENVS {
        command.env_remove_key(name);
    }
    // Anything else the outer front door exported that names a program in
    // the caller's root -- `CC`/`CXX` (its native-compiler shim),
    // `CARGO_TARGET_<triple>_LINKER` (a `clang-<digest>` linker shim found
    // through PATH) -- would run the caller's soldr. Drop the variable; a
    // user's own setting, which names nothing in a soldr root, is kept.
    let roots = CallerRoots::from_raw(caller_soldr_roots());
    let path = EnvKey::Path.get_os().unwrap_or_default();
    if !roots.is_empty() {
        let path_dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
        soldr_core::core::env::remove_inherited_where(command, |name, value| {
            should_inspect_env(name, value) && names_program_under_roots(value, &path_dirs, &roots)
        });
        let stripped = strip_entries_under_roots(&path_dirs, &roots)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
        command.env_key(EnvKey::Path, stripped);
    } else {
        command.env_key(EnvKey::Path, path);
    }
    // The broker's runtime directory must be owner-only, like a real one.
    test_child::create_private_dir(&root.join("r"))?;
    for (name, path) in identity(root) {
        std::fs::create_dir_all(&path)?;
        command.env_key(name, path);
    }
    command.env_key(EnvKey::SoldrTestIsolated, "1");
    // A test's `soldr` is the build under test. A runner's globally installed
    // soldr on PATH (a patched `+dell.<sha>` build of an older commit) compares
    // as "newer" by semver build metadata and would take over the invocation,
    // so `soldr version`, `env list`, nested-Cargo guards and the rest would
    // exercise the wrong binary. The disable switch is not the delegation
    // marker, so the re-entrancy guard still applies; `cli_global_upgrade`
    // removes it to test delegation itself.
    command.env_key(EnvKey::SoldrNoGlobalDelegation, "1");
    Ok(())
}

#[cfg(test)]
#[path = "isolate_tests.rs"]
mod tests;
