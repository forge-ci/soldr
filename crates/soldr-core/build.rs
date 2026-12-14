// Build scripts are allowed to panic on setup failure: cargo surfaces
// the panic message and fails the build cleanly.
#![allow(clippy::expect_used)]

#[allow(dead_code)] // Shared registry, only build inputs are used here.
#[path = "../soldr-platform/src/bootstrap_env.rs"]
mod bootstrap_env;
use bootstrap_env::EnvKey;

/// soldr#1597 Phase 2: `auto-release.yml` sets `SOLDR_RELEASE_CI=1` only
/// for the build step that produces published release artifacts. Turn
/// that into a compile-time `SOLDR_OFFICIAL_BUILD` env constant so the
/// official-vs-dev check (`build_provenance::is_official_build`) has
/// zero runtime cost and can't be toggled post-build by setting an env
/// var against an already-compiled dev binary.
fn main() {
    println!(
        "cargo:rerun-if-env-changed={}",
        EnvKey::SoldrReleaseCi.name()
    );
    let official = EnvKey::SoldrReleaseCi.var().as_deref() == Ok("1");
    if official {
        println!("cargo:rustc-env=SOLDR_OFFICIAL_BUILD=1");
    }
    println!(
        "cargo:rustc-env=SOLDR_DISPLAY_VERSION={}",
        display_version(official)
    );
}

/// The version soldr reports (`soldr --version`, `soldr version --json`).
/// `SOLDR_VERSION_SUFFIX` appends semver build metadata to the Cargo version,
/// so a locally patched build is distinguishable from the release it is based
/// on (`0.9.67+dell.0a6491f5abcd`) without editing Cargo.toml. Official
/// release builds refuse a suffix: a published binary always reports exactly
/// its release version.
fn display_version(official: bool) -> String {
    println!(
        "cargo:rerun-if-env-changed={}",
        EnvKey::SoldrVersionSuffix.name()
    );
    let base = EnvKey::CargoPkgVersion
        .var()
        .expect("cargo sets CARGO_PKG_VERSION");
    let suffix = EnvKey::SoldrVersionSuffix.var().unwrap_or_default();
    let suffix = suffix.trim();
    if suffix.is_empty() {
        return base;
    }
    assert!(
        !official,
        "SOLDR_VERSION_SUFFIX is for local/patched builds; official release builds (SOLDR_RELEASE_CI=1) report the plain Cargo version"
    );
    assert!(
        suffix
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')),
        "SOLDR_VERSION_SUFFIX must be semver build metadata (dot-separated [0-9A-Za-z-] identifiers), got {suffix:?}"
    );
    format!("{base}+{suffix}")
}
