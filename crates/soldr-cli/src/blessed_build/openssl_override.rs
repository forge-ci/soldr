//! Target-scoped `openssl-sys` environment for the managed static OpenSSL
//! syslib (soldr#3246).
//!
//! `openssl-src` (the `vendored` feature) locates `nmake.exe` through the
//! Windows registry, so a `vendored` crate cannot build `*-pc-windows-msvc`
//! from a non-Windows host. soldr instead points `openssl-sys` at the
//! catalogue's static OpenSSL, using only hooks its build script already
//! reads. Verified against openssl-sys 0.9.117:
//!
//! * `build/main.rs:42-46` — `env(name)` reads `<PREFIX>_<name>` before
//!   `<name>`, where `PREFIX = TARGET.to_uppercase().replace('-', "_")`.
//!   Every key below uses that prefix, so the values reach only the target
//!   build and never a host build script, and no unscoped `OPENSSL_*` is set.
//! * `build/main.rs:48-58` — with `vendored`, `OPENSSL_NO_VENDOR` set to
//!   anything but `"0"` skips `openssl-src` and takes `find_normal`.
//! * `build/find_normal.rs:7-32` — `OPENSSL_DIR` supplies `lib/` (and
//!   `lib64/`) plus `include/`. pkg-config is only consulted when
//!   `OPENSSL_DIR` is unset, and `find_normal.rs:210-220` skips it
//!   entirely for `windows-msvc`, so `OPENSSL_DIR` is the lever there.
//! * `build/main.rs:504-510` — `OPENSSL_STATIC` other than `"0"` forces
//!   static linking; `main.rs:230-235` then links `libssl`/`libcrypto` on
//!   `windows-msvc`, the names the bundle ships.
//!
//! `PKG_CONFIG_PATH_<triple>` is also prepended off MSVC, like the other
//! syslibs, for C dependencies that find OpenSSL through pkg-config.
//!
//! Injecting `OPENSSL_NO_VENDOR` replaces a crate's own OpenSSL choice, so
//! it is gated the same way as the mimalloc and lzma overrides: only when
//! `openssl-sys` is the sole provider of `links = "openssl"` in the graph
//! (see [`super::links_provider`]).

use std::path::{Path, PathBuf};

use super::links_provider::{self, LinksProbeResult};
use super::BlessedPrep;
use crate::core::{SoldrPaths, TargetSpec};

/// The crate the managed OpenSSL environment is written for.
const OPENSSL_SYS_CRATE: &str = "openssl-sys";
const OPENSSL_LINKS: &str = "openssl";

/// `openssl-sys` inputs that mean the caller already chose an OpenSSL.
const CALLER_OWNED_SUFFIXES: [(crate::core::EnvFamily, crate::core::EnvKey); 4] = [
    (
        crate::core::EnvFamily::OpensslDir,
        crate::core::EnvKey::OpensslDir,
    ),
    (
        crate::core::EnvFamily::OpensslLibDir,
        crate::core::EnvKey::OpensslLibDir,
    ),
    (
        crate::core::EnvFamily::OpensslIncludeDir,
        crate::core::EnvKey::OpensslIncludeDir,
    ),
    (
        crate::core::EnvFamily::OpensslNoVendor,
        crate::core::EnvKey::OpensslNoVendor,
    ),
];

pub(super) async fn inject(
    paths: &SoldrPaths,
    target: &TargetSpec,
    prep: &mut BlessedPrep,
    feature_args: &[String],
) -> Result<(), crate::core::SoldrError> {
    let workspace_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let provider =
        links_provider::resolve(&workspace_root, OPENSSL_LINKS, Some(target), feature_args);
    inject_for_provider_in_workspace(paths, target, &workspace_root, &provider, prep).await
}

/// The syslib overrides that also apply to a native host build (no
/// `--target`, soldr#4348). Only OpenSSL for now: the host has no other
/// toolchain to fall back to on a lean host (NixOS, a Forge CI worker), and
/// `openssl-src` needs a perl/make/cc toolchain the host may not have.
pub(crate) async fn inject_native_host_overrides(
    paths: &SoldrPaths,
    prep: &mut BlessedPrep,
    feature_args: &[String],
) {
    if super::legacy_vendored_sys_opt_out() {
        return;
    }
    // Native invocations are the hot path (`soldr cargo run`'s warm
    // trampoline must not spawn cargo at all), so only pay for the
    // `cargo metadata` links probe when the lockfile can contain openssl-sys.
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    if !lockfile_mentions_openssl_sys(&cwd) {
        return;
    }
    // Resolved only past the lockfile check: probing `rustc -vV` costs a
    // spawn on every native invocation otherwise.
    let host_triple = crate::system_toolchain_pin::toolchain_host_triple()
        .unwrap_or_else(crate::pyo3_detect::host_triple);
    let Ok(host_spec) = TargetSpec::parse(host_triple) else {
        return;
    };
    let _ = inject(paths, &host_spec, prep, feature_args).await;
    keep_caller_pkg_config_path(prep, &host_spec, |name| name.var().ok());
}

/// soldr#4407: pkg-config-rs reads the first of `PKG_CONFIG_PATH_<triple>`,
/// `PKG_CONFIG_PATH_<triple_with_underscores>`, `HOST_PKG_CONFIG_PATH` and
/// `PKG_CONFIG_PATH`, so a target-scoped value *shadows* the caller's search
/// path. For a native build the caller's path is the host's own (a Nix
/// dev-libraries store path holding `glib-2.0.pc`), so append it after the
/// managed dir: only `openssl.pc` resolves to soldr's copy. Cross targets
/// never get this -- a host search path there would leak host libraries.
/// `PKG_CONFIG_LIBDIR` is never touched.
fn keep_caller_pkg_config_path(
    prep: &mut BlessedPrep,
    host: &TargetSpec,
    lookup: impl Fn(&crate::core::EnvName) -> Option<String>,
) {
    use crate::core::{EnvFamily, EnvKey, EnvName};
    let host_triple = host.as_str();
    let scoped = EnvFamily::PkgConfigPath.target(host_triple);
    let Some(entry) = prep.env.iter_mut().find(|(name, _)| name == scoped.name()) else {
        return;
    };
    let caller = [
        EnvName::Target(scoped),
        EnvName::Target(EnvFamily::PkgConfigPath.target_underscored(host_triple)),
        EnvName::Key(EnvKey::HostPkgConfigPath),
        EnvName::Key(EnvKey::PkgConfigPath),
    ]
    .iter()
    .find_map(|name| lookup(name).filter(|value| !value.is_empty()));
    if let Some(caller) = caller {
        let sep = crate::platform::host::facts::path_list_separator();
        entry.1 = format!("{}{sep}{caller}", entry.1);
    }
}

/// Whether the nearest `Cargo.lock` at or above `start` lists `openssl-sys`.
/// Cargo locks every optional dependency regardless of features, so a
/// feature-gated openssl-sys is still found. No lockfile means no probe.
fn lockfile_mentions_openssl_sys(start: &std::path::Path) -> bool {
    start
        .ancestors()
        .map(|dir| dir.join("Cargo.lock"))
        .find(|lock| lock.is_file())
        .and_then(|lock| std::fs::read_to_string(lock).ok())
        .is_some_and(|text| text.contains("name = \"openssl-sys\""))
}

#[cfg(test)]
async fn inject_for_provider(
    paths: &SoldrPaths,
    target: &TargetSpec,
    provider: &LinksProbeResult,
    prep: &mut BlessedPrep,
) {
    let workspace_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let _ = inject_for_provider_in_workspace(paths, target, &workspace_root, provider, prep).await;
}

async fn inject_for_provider_in_workspace(
    paths: &SoldrPaths,
    target: &TargetSpec,
    workspace_root: &Path,
    provider: &LinksProbeResult,
    prep: &mut BlessedPrep,
) -> Result<(), crate::core::SoldrError> {
    if !classify_openssl_provider(target, workspace_root, provider)? {
        return Ok(());
    }
    if let Some(key) = caller_owned_openssl_key(target) {
        if !crate::core::quiet::diagnostics_suppressed() {
            eprintln!(
                "soldr build: not exporting the managed OpenSSL for {target}: \
                 `{key}` is already set"
            );
        }
        return Ok(());
    }
    match crate::fetch::openssl_sysroot::ensure_openssl_sysroot(paths, target.as_str()).await {
        Ok(sysroot) => add_openssl_env(prep, target, &sysroot),
        Err(error) => super::log_sys_unavailable("openssl", target, &error),
    }
    Ok(())
}

fn classify_openssl_provider(
    target: &TargetSpec,
    workspace_root: &Path,
    provider: &LinksProbeResult,
) -> Result<bool, crate::core::SoldrError> {
    if let LinksProbeResult::Failed(reason) = provider {
        // soldr#4610: a probe failure (timeout/spawn error) on *-windows-msvc
        // when Cargo.lock references openssl-sys must fail fast instead of
        // silently falling back to vendored `openssl-src`, which cannot
        // cross-compile for MSVC and wastes 10+ minutes before failing.
        if target
            .as_known()
            .is_some_and(|triple| triple.is_windows_msvc())
            && lockfile_mentions_openssl_sys(workspace_root)
            && caller_owned_openssl_key(target).is_none()
        {
            return Err(crate::core::SoldrError::Other(format!(
                "soldr build: could not determine which crate provides `links = \"openssl\"` \
                 for {target} ({reason}), while Cargo.lock references `openssl-sys`. \
                 Refusing to fall back silently to vendored `openssl-src`, which cannot build \
                 for `*-windows-msvc` (soldr#4610). Run `soldr cargo fetch --locked`, raise \
                 `SOLDR_COMMAND_OUTPUT_TIMEOUT_SECS`, or set target-scoped OpenSSL env vars."
            )));
        }
    }
    Ok(provider_is_openssl_sys(target, provider))
}

fn provider_is_openssl_sys(target: &TargetSpec, provider: &LinksProbeResult) -> bool {
    let reason = match provider {
        LinksProbeResult::Resolved(Some(name)) if name.as_str() == OPENSSL_SYS_CRATE => {
            return true
        }
        // Nothing links OpenSSL: skip silently and fetch nothing.
        LinksProbeResult::Resolved(None) => return false,
        LinksProbeResult::Resolved(Some(name)) => {
            format!("`links = \"openssl\"` is provided by `{name}`, not `{OPENSSL_SYS_CRATE}`")
        }
        LinksProbeResult::Ambiguous(names) => {
            format!(
                "multiple packages claim `links = \"openssl\"` ({})",
                names.join(", ")
            )
        }
        LinksProbeResult::Failed(reason) => {
            format!("could not determine which crate provides `links = \"openssl\"` ({reason})")
        }
    };
    if !crate::core::quiet::diagnostics_suppressed() {
        eprintln!("soldr build: not exporting the managed OpenSSL for {target}: {reason}");
    }
    false
}

/// The first `[<PREFIX>_]OPENSSL_{DIR,LIB_DIR,INCLUDE_DIR,NO_VENDOR}` the
/// caller set. An explicit choice wins over the managed syslib; a
/// target-scoped key soldr would write would otherwise shadow an unscoped
/// one the caller set.
fn caller_owned_openssl_key(target: &TargetSpec) -> Option<String> {
    use crate::core::EnvName;
    let target_triple = target.as_str();
    CALLER_OWNED_SUFFIXES
        .into_iter()
        .flat_map(|(family, key)| {
            [
                EnvName::Target(family.target(target_triple)),
                EnvName::Key(key),
            ]
        })
        .find(|key| key.get_os().is_some_and(|value| !value.is_empty()))
        .map(|key| key.name().to_owned())
}

/// The prefix `openssl-sys` puts in front of every env input for
/// `target_triple`: `TARGET.to_uppercase().replace('-', "_")`
/// (openssl-sys 0.9.117 `build/main.rs:43`).
pub(crate) fn openssl_env_prefix(target_triple: &str) -> String {
    let dir_key = crate::core::EnvFamily::OpensslDir.target(target_triple);
    dir_key
        .name()
        .strip_suffix("_OPENSSL_DIR")
        .unwrap_or_else(|| dir_key.name())
        .to_owned()
}

fn add_openssl_env(prep: &mut BlessedPrep, target: &TargetSpec, sysroot: &Path) {
    use crate::core::{EnvFamily, TargetEnvPlan};
    let target_triple = target.as_str();
    let mut plan = TargetEnvPlan::new();
    plan.set_target(
        EnvFamily::OpensslDir,
        target_triple,
        sysroot.to_string_lossy().into_owned(),
    )
    .set_target(EnvFamily::OpensslNoVendor, target_triple, "1")
    .set_target(EnvFamily::OpensslStatic, target_triple, "1");
    prep.merge_env_plan(&plan);
    // openssl-sys never runs pkg-config for windows-msvc, and the MSVC
    // bundle's `.lib` archives are not pkg-config consumers either.
    if !target
        .as_known()
        .is_some_and(|triple| triple.is_windows_msvc())
    {
        super::prepend_pkg_config_path_for_target(prep, target, sysroot);
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn native_pkg_config_path_prepends_managed_dir_to_callers_path() {
        let mut prep = BlessedPrep::default();
        let var = "PKG_CONFIG_PATH_x86_64-unknown-linux-gnu";
        let host = TargetSpec::Known(crate::core::TargetTriple::X86_64_UNKNOWN_LINUX_GNU);
        prep.env
            .push((var.to_string(), "/managed/lib/pkgconfig".to_string()));
        keep_caller_pkg_config_path(&mut prep, &host, |name| {
            (name.name() == "PKG_CONFIG_PATH").then(|| {
                format!(
                    "/a{}/b",
                    crate::platform::host::facts::path_list_separator()
                )
            })
        });
        let value = &prep
            .env
            .iter()
            .find(|(n, _)| n == var)
            .expect("scoped var")
            .1;
        assert_eq!(
            value,
            &format!(
                "/managed/lib/pkgconfig{0}/a{0}/b",
                crate::platform::host::facts::path_list_separator()
            )
        );
        assert!(prep.env.iter().all(|(n, _)| n != "PKG_CONFIG_LIBDIR"));
    }

    #[test]
    fn native_pkg_config_path_with_no_caller_path_is_only_the_managed_dir() {
        let mut prep = BlessedPrep::default();
        let var = "PKG_CONFIG_PATH_x86_64-unknown-linux-gnu";
        let host = TargetSpec::Known(crate::core::TargetTriple::X86_64_UNKNOWN_LINUX_GNU);
        prep.env
            .push((var.to_string(), "/managed/lib/pkgconfig".to_string()));
        keep_caller_pkg_config_path(&mut prep, &host, |_| None);
        let value = &prep
            .env
            .iter()
            .find(|(n, _)| n == var)
            .expect("scoped var")
            .1;
        assert_eq!(value, "/managed/lib/pkgconfig");
        assert!(prep.env.iter().all(|(n, _)| n != "PKG_CONFIG_LIBDIR"));
    }

    #[test]
    fn native_pkg_config_path_honours_a_callers_scoped_value_first() {
        let mut prep = BlessedPrep::default();
        let var = "PKG_CONFIG_PATH_x86_64-unknown-linux-gnu";
        let host = TargetSpec::Known(crate::core::TargetTriple::X86_64_UNKNOWN_LINUX_GNU);
        prep.env
            .push((var.to_string(), "/managed/lib/pkgconfig".to_string()));
        keep_caller_pkg_config_path(&mut prep, &host, |name| match name.name() {
            "PKG_CONFIG_PATH_x86_64_unknown_linux_gnu" => Some("/scoped".to_string()),
            "PKG_CONFIG_PATH" => Some("/a".to_string()),
            _ => None,
        });
        let value = &prep
            .env
            .iter()
            .find(|(n, _)| n == var)
            .expect("scoped var")
            .1;
        assert_eq!(
            value,
            &format!(
                "/managed/lib/pkgconfig{}/scoped",
                crate::platform::host::facts::path_list_separator()
            )
        );
    }

    use super::*;
    use crate::fetch::openssl_sysroot::{
        catalogue_slug_for, MANAGED_OPENSSL_VERSION, OPENSSL_TARGETS,
    };
    use crate::{CwdGuard, EnvVarGuard, TEST_PROCESS_ENV_LOCK};

    const MSVC: &str = "x86_64-pc-windows-msvc";
    const OPENSSL_SYS_GRAPH: &str = r#"{"name":"openssl","links":null},
        {"name":"openssl-sys","links":"openssl"}"#;

    fn metadata(packages: &str) -> Vec<u8> {
        format!("{{\"packages\":[{packages}]}}").into_bytes()
    }

    /// Seed a completed bundle so `ensure_openssl_sysroot` needs no network.
    fn seed_bundle(paths: &SoldrPaths, slug: &str) -> PathBuf {
        let install_root = paths
            .bin
            .join("syslib")
            .join("openssl")
            .join(MANAGED_OPENSSL_VERSION)
            .join(slug);
        let package = install_root.join("package");
        std::fs::create_dir_all(package.join("lib").join("pkgconfig")).expect("seed lib");
        std::fs::create_dir_all(package.join("include").join("openssl")).expect("seed include");
        std::fs::write(install_root.join(".complete"), "test bundle").expect("seed stamp");
        package
    }

    #[must_use]
    fn clear_openssl_inputs(prefixed: [&'static str; 4]) -> Vec<EnvVarGuard> {
        prefixed
            .into_iter()
            .chain(CALLER_OWNED_SUFFIXES.map(|(_, key)| key.name()))
            .map(|name| {
                EnvVarGuard::remove(crate::core::EnvName::parse(name).expect("openssl-sys input"))
            })
            .collect()
    }

    const MSVC_INPUTS: [&str; 4] = [
        "X86_64_PC_WINDOWS_MSVC_OPENSSL_DIR",
        "X86_64_PC_WINDOWS_MSVC_OPENSSL_LIB_DIR",
        "X86_64_PC_WINDOWS_MSVC_OPENSSL_INCLUDE_DIR",
        "X86_64_PC_WINDOWS_MSVC_OPENSSL_NO_VENDOR",
    ];

    #[test]
    fn env_names_match_openssl_sys_for_every_managed_shape() {
        // Literal expectations rather than a re-derivation of the prefix.
        let expected = [
            ("x86_64-pc-windows-msvc", "X86_64_PC_WINDOWS_MSVC", false),
            ("aarch64-pc-windows-msvc", "AARCH64_PC_WINDOWS_MSVC", false),
            ("x86_64-pc-windows-gnu", "X86_64_PC_WINDOWS_GNU", true),
            ("x86_64-apple-darwin", "X86_64_APPLE_DARWIN", true),
            ("aarch64-apple-darwin", "AARCH64_APPLE_DARWIN", true),
            ("x86_64-unknown-linux-gnu", "X86_64_UNKNOWN_LINUX_GNU", true),
            (
                "aarch64-unknown-linux-gnu",
                "AARCH64_UNKNOWN_LINUX_GNU",
                true,
            ),
            (
                "x86_64-unknown-linux-musl",
                "X86_64_UNKNOWN_LINUX_MUSL",
                true,
            ),
            (
                "aarch64-unknown-linux-musl",
                "AARCH64_UNKNOWN_LINUX_MUSL",
                true,
            ),
        ];
        assert_eq!(expected.len(), OPENSSL_TARGETS.len());
        let sysroot = Path::new("/soldr/syslib/openssl/package");
        for (triple, prefix, pkg_config) in expected {
            assert!(catalogue_slug_for(triple).is_some(), "{triple} is managed");
            assert_eq!(openssl_env_prefix(triple), prefix);

            let mut prep = BlessedPrep::default();
            let spec = TargetSpec::parse(triple).expect("canonical target");
            add_openssl_env(&mut prep, &spec, sysroot);
            let mut want = vec![
                (
                    format!("{prefix}_OPENSSL_DIR"),
                    sysroot.to_string_lossy().into_owned(),
                ),
                (format!("{prefix}_OPENSSL_NO_VENDOR"), "1".to_string()),
                (format!("{prefix}_OPENSSL_STATIC"), "1".to_string()),
            ];
            if pkg_config {
                want.push((
                    format!("PKG_CONFIG_PATH_{triple}"),
                    sysroot
                        .join("lib")
                        .join("pkgconfig")
                        .to_string_lossy()
                        .into_owned(),
                ));
            }
            assert_eq!(prep.env, want, "{triple}");
            assert!(
                !prep.env.iter().any(|(key, _)| key.starts_with("OPENSSL_")),
                "{triple}: unscoped OPENSSL_* would leak into host build scripts"
            );
        }
    }

    #[test]
    fn injects_only_when_openssl_sys_provides_links_openssl() {
        let _lock = TEST_PROCESS_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _no_network = EnvVarGuard::set(crate::core::EnvKey::SoldrTestNoNetwork, "1");
        let _inputs = clear_openssl_inputs(MSVC_INPUTS);
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
        let paths = SoldrPaths::with_root(tmp.path().to_path_buf());
        let package = seed_bundle(&paths, "windows-x64");
        let runtime = kernal_api::rt::tokio::runtime::Runtime::new().expect("runtime");

        let cases = [
            ("openssl-sys provides it", OPENSSL_SYS_GRAPH, true),
            ("nothing links openssl", r#"{"name":"serde"}"#, false),
            (
                "a fork claims links = openssl",
                r#"{"name":"openssl-sys-fork","links":"openssl"}"#,
                false,
            ),
            (
                "boringssl uses its own links name",
                r#"{"name":"boring-sys","links":"boringssl"}"#,
                false,
            ),
            (
                "two claimants are ambiguous",
                r#"{"name":"openssl-sys","links":"openssl"},
                   {"name":"other-ssl-sys","links":"openssl"}"#,
                false,
            ),
        ];
        let msvc_spec = TargetSpec::parse(MSVC).expect("msvc spec");
        for (label, packages, expected) in cases {
            let provider =
                links_provider::provider_from_metadata_json(&metadata(packages), OPENSSL_LINKS);
            let mut prep = BlessedPrep::default();
            runtime.block_on(inject_for_provider(
                &paths, &msvc_spec, &provider, &mut prep,
            ));
            if expected {
                assert_eq!(
                    prep.env,
                    vec![
                        (
                            "X86_64_PC_WINDOWS_MSVC_OPENSSL_DIR".to_string(),
                            package.to_string_lossy().into_owned()
                        ),
                        (
                            "X86_64_PC_WINDOWS_MSVC_OPENSSL_NO_VENDOR".to_string(),
                            "1".to_string()
                        ),
                        (
                            "X86_64_PC_WINDOWS_MSVC_OPENSSL_STATIC".to_string(),
                            "1".to_string()
                        ),
                    ],
                    "{label}"
                );
            } else {
                assert!(prep.env.is_empty(), "{label}: {:?}", prep.env);
            }
        }

        let unresolved = links_provider::provider_from_metadata_json(b"not json", OPENSSL_LINKS);
        let mut prep = BlessedPrep::default();
        runtime.block_on(inject_for_provider(
            &paths,
            &msvc_spec,
            &unresolved,
            &mut prep,
        ));
        assert!(prep.env.is_empty(), "an unresolvable graph must not inject");
    }

    #[test]
    fn msvc_unknown_provider_with_openssl_sys_lockfile_fails_fast() {
        let _lock = TEST_PROCESS_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _inputs = clear_openssl_inputs(MSVC_INPUTS);
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
        std::fs::write(
            tmp.path().join("Cargo.lock"),
            "[[package]]\nname = \"openssl-sys\"\nversion = \"0.9.117\"\n",
        )
        .expect("write Cargo.lock");

        let probe_err = LinksProbeResult::Failed(
            "cargo metadata links produced no output for 60 seconds".to_string(),
        );
        let msvc_spec = TargetSpec::parse(MSVC).expect("msvc spec");
        let decision = classify_openssl_provider(&msvc_spec, tmp.path(), &probe_err);
        assert!(
            decision.is_err(),
            "soldr#4610: probe failure on *-windows-msvc with openssl-sys in Cargo.lock must fail fast"
        );
    }

    #[test]
    fn unavailable_sysroot_logs_and_continues() {
        let _lock = TEST_PROCESS_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _no_network = EnvVarGuard::set(crate::core::EnvKey::SoldrTestNoNetwork, "1");
        let _inputs = clear_openssl_inputs([
            "AARCH64_PC_WINDOWS_MSVC_OPENSSL_DIR",
            "AARCH64_PC_WINDOWS_MSVC_OPENSSL_LIB_DIR",
            "AARCH64_PC_WINDOWS_MSVC_OPENSSL_INCLUDE_DIR",
            "AARCH64_PC_WINDOWS_MSVC_OPENSSL_NO_VENDOR",
        ]);
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
        let paths = SoldrPaths::with_root(tmp.path().to_path_buf());
        let provider = LinksProbeResult::Resolved(Some(
            crate::core::NonEmptyString::new(OPENSSL_SYS_CRATE).unwrap(),
        ));
        let runtime = kernal_api::rt::tokio::runtime::Runtime::new().expect("runtime");

        // Not seeded, and the network is refused: the fetch fails.
        let mut prep = BlessedPrep::default();
        let arm64_msvc = TargetSpec::parse("aarch64-pc-windows-msvc").unwrap();
        runtime.block_on(inject_for_provider(
            &paths,
            &arm64_msvc,
            &provider,
            &mut prep,
        ));
        assert!(prep.env.is_empty(), "{:?}", prep.env);

        // Not a managed shape at all.
        let wasm = TargetSpec::parse("wasm32-unknown-unknown").unwrap();
        runtime.block_on(inject_for_provider(&paths, &wasm, &provider, &mut prep));
        assert!(prep.env.is_empty(), "{:?}", prep.env);
    }

    #[test]
    fn a_caller_chosen_openssl_wins() {
        let _lock = TEST_PROCESS_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _no_network = EnvVarGuard::set(crate::core::EnvKey::SoldrTestNoNetwork, "1");
        let _inputs = clear_openssl_inputs(MSVC_INPUTS);
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
        let paths = SoldrPaths::with_root(tmp.path().to_path_buf());
        seed_bundle(&paths, "windows-x64");
        let provider = LinksProbeResult::Resolved(Some(
            crate::core::NonEmptyString::new(OPENSSL_SYS_CRATE).unwrap(),
        ));
        let runtime = kernal_api::rt::tokio::runtime::Runtime::new().expect("runtime");

        let msvc_spec = TargetSpec::parse(MSVC).expect("msvc spec");
        for key in ["OPENSSL_DIR", "X86_64_PC_WINDOWS_MSVC_OPENSSL_NO_VENDOR"] {
            let _caller = EnvVarGuard::set(
                crate::core::EnvName::parse(key).expect("openssl-sys input"),
                "/opt/caller-openssl",
            );
            let mut prep = BlessedPrep::default();
            runtime.block_on(inject_for_provider(
                &paths, &msvc_spec, &provider, &mut prep,
            ));
            assert!(prep.env.is_empty(), "{key} must suppress: {:?}", prep.env);
        }
    }

    #[test]
    fn prepare_exports_managed_openssl_unless_legacy_vendored_sys_opt_out() {
        let _lock = TEST_PROCESS_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let triple = "x86_64-unknown-linux-gnu";
        let _no_network = EnvVarGuard::set(crate::core::EnvKey::SoldrTestNoNetwork, "1");
        let _cmake = EnvVarGuard::set(crate::core::EnvKey::SoldrUseSystemCmake, "1");
        let _inputs = clear_openssl_inputs([
            "X86_64_UNKNOWN_LINUX_GNU_OPENSSL_DIR",
            "X86_64_UNKNOWN_LINUX_GNU_OPENSSL_LIB_DIR",
            "X86_64_UNKNOWN_LINUX_GNU_OPENSSL_INCLUDE_DIR",
            "X86_64_UNKNOWN_LINUX_GNU_OPENSSL_NO_VENDOR",
        ]);
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let _cwd = CwdGuard::enter(&workspace);
        // Fake `cargo metadata` for the graph `prepare` resolves from cwd.
        links_provider::prime_metadata_for_test(
            &std::env::current_dir().expect("cwd"),
            triple,
            &metadata(OPENSSL_SYS_GRAPH),
        );
        let paths = SoldrPaths::with_root(tmp.path().join("soldr"));
        let package = seed_bundle(&paths, "linux-x64-gnu");
        let runtime = kernal_api::rt::tokio::runtime::Runtime::new().expect("runtime");

        let prep = {
            let _opt_out = EnvVarGuard::remove(crate::core::EnvKey::SoldrUseLegacyVendoredSys);
            runtime
                .block_on(super::super::prepare(&paths, triple, &[]))
                .expect("prepare")
        };
        let value = |key: &str| {
            prep.env
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.clone())
        };
        assert_eq!(
            value("X86_64_UNKNOWN_LINUX_GNU_OPENSSL_DIR").as_deref(),
            Some(&*package.to_string_lossy())
        );
        assert_eq!(
            value("X86_64_UNKNOWN_LINUX_GNU_OPENSSL_NO_VENDOR").as_deref(),
            Some("1")
        );
        assert_eq!(
            value("X86_64_UNKNOWN_LINUX_GNU_OPENSSL_STATIC").as_deref(),
            Some("1")
        );
        let pkg_config = value("PKG_CONFIG_PATH_x86_64-unknown-linux-gnu").expect("pkg-config");
        assert!(
            pkg_config.contains(&*package.join("lib").join("pkgconfig").to_string_lossy()),
            "{pkg_config}"
        );

        let opted_out = {
            let _opt_out = EnvVarGuard::set(crate::core::EnvKey::SoldrUseLegacyVendoredSys, "1");
            runtime
                .block_on(super::super::prepare(&paths, triple, &[]))
                .expect("prepare")
        };
        assert!(
            !opted_out.env.iter().any(|(key, _)| key.contains("OPENSSL")),
            "SOLDR_USE_LEGACY_VENDORED_SYS must disable the managed OpenSSL: {:?}",
            opted_out.env
        );
    }
}
