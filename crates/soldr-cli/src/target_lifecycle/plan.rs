//! Machine-readable target capability plan (`soldr target plan`, `soldr prepare --plan`).

use std::collections::BTreeSet;

use serde::Serialize;

use crate::core::{Env, EnvFamily, EnvKey, Os, SoldrError, TargetTriple};
use crate::prepare_cmd::classify_target;

pub(crate) const TARGET_PLAN_SCHEMA_VERSION: u64 = 1;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct TargetPlan {
    pub(crate) schema_version: u64,
    pub(crate) canonical: bool,
    pub(crate) canonical_target: String,
    pub(crate) canonical_alias: Option<String>,
    pub(crate) toolchain: ToolchainPlan,
    pub(crate) platform: PlatformPlan,
    pub(crate) environment: EnvironmentPlan,
    pub(crate) cache_identity: String,
    pub(crate) supported_operations: Vec<&'static str>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct ToolchainPlan {
    pub(crate) family: &'static str,
    pub(crate) c_compiler: &'static str,
    pub(crate) cxx_compiler: &'static str,
    pub(crate) linker: &'static str,
    pub(crate) archiver: &'static str,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum PlatformPlanKind {
    WindowsSdk,
    AppleSdk,
    GnuLinuxSysroot,
    MuslLinuxSysroot,
    MingwSysroot,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct PlatformPlan {
    pub(crate) kind: PlatformPlanKind,
    pub(crate) provider: &'static str,
    pub(crate) identity: String,
    pub(crate) root_env: Option<&'static str>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub(crate) struct EnvironmentPlan {
    pub(crate) keys: Vec<String>,
    pub(crate) path_prepend: bool,
}

pub(crate) fn plan(target: &str) -> Result<TargetPlan, SoldrError> {
    plan_for_host(target, crate::pyo3_detect::host_triple())
}

#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
pub(super) fn plan_for_host(target: &str, _host: &str) -> Result<TargetPlan, SoldrError> {
    let attrs = classify_target(target)?;
    let triple = attrs.target;
    let canonical = crate::core::CANONICAL_TARGET_TRIPLES.contains(&triple);
    let canonical_alias =
        crate::target_alias::CANONICAL_ALIASES
            .iter()
            .find_map(|(alias, candidate)| {
                (*candidate == triple.as_str()).then(|| (*alias).to_string())
            });

    let (toolchain, platform, keys): (ToolchainPlan, PlatformPlan, Vec<String>) =
        match (triple.os, triple.env) {
            (Os::Windows, Env::Msvc) => (
                ToolchainPlan {
                    family: "windows-msvc",
                    c_compiler: "clang-cl",
                    cxx_compiler: "clang-cl",
                    linker: "lld-link",
                    archiver: "llvm-lib",
                },
                PlatformPlan {
                    kind: PlatformPlanKind::WindowsSdk,
                    provider: "soldr-toolchain",
                    identity: format!("windows-msvc/{target}"),
                    root_env: Some(EnvKey::XwinCacheDir.name()),
                },
                vec![
                    EnvFamily::Ar.target_underscored(target).name().to_owned(),
                    EnvFamily::Cc.target_underscored(target).name().to_owned(),
                    EnvFamily::Cxxflags
                        .target_underscored(target)
                        .name()
                        .to_owned(),
                    EnvFamily::Cxx.target_underscored(target).name().to_owned(),
                    EnvFamily::CargoTargetLinker
                        .target(target)
                        .name()
                        .to_owned(),
                    EnvFamily::CargoTargetRustflags
                        .target(target)
                        .name()
                        .to_owned(),
                    EnvFamily::Cflags
                        .target_underscored(target)
                        .name()
                        .to_owned(),
                    EnvKey::XwinCacheDir.name().to_owned(),
                ],
            ),
            (Os::MacOs, Env::None) => (
                ToolchainPlan {
                    family: "apple-darwin",
                    c_compiler: "clang",
                    cxx_compiler: "clang++",
                    linker: "clang",
                    archiver: "llvm-ar",
                },
                PlatformPlan {
                    kind: PlatformPlanKind::AppleSdk,
                    provider: "soldr-toolchain",
                    identity: format!("apple-darwin/{target}"),
                    root_env: Some(EnvKey::Sdkroot.name()),
                },
                vec![
                    EnvFamily::Ar.target_underscored(target).name().to_owned(),
                    EnvFamily::Cc.target_underscored(target).name().to_owned(),
                    EnvFamily::Cxxflags
                        .target_underscored(target)
                        .name()
                        .to_owned(),
                    EnvFamily::Cxx.target_underscored(target).name().to_owned(),
                    EnvFamily::CargoTargetLinker
                        .target(target)
                        .name()
                        .to_owned(),
                    EnvFamily::CargoTargetRustflags
                        .target(target)
                        .name()
                        .to_owned(),
                    EnvFamily::Cflags
                        .target_underscored(target)
                        .name()
                        .to_owned(),
                    EnvKey::Sdkroot.name().to_owned(),
                ],
            ),
            (Os::Linux, Env::Gnu) => (
                ToolchainPlan {
                    family: "linux-gnu",
                    c_compiler: "managed gcc",
                    cxx_compiler: "managed g++",
                    linker: "managed gcc",
                    archiver: "managed ar",
                },
                PlatformPlan {
                    kind: PlatformPlanKind::GnuLinuxSysroot,
                    provider: "soldr-toolchain",
                    identity: format!(
                        "gnu-linux-toolchain/{}/{target}",
                        crate::fetch::gnu_linux_toolchain::GNU_LINUX_TOOLCHAIN_VERSION
                    ),
                    root_env: Some(EnvKey::SoldrGnuLinuxToolchainRoot.name()),
                },
                {
                    let mut keys = crate::fetch::gnu_linux_toolchain::env_keys_for_target(target);
                    keys.push(
                        EnvFamily::CargoTargetRustflags
                            .target(target)
                            .name()
                            .to_owned(),
                    );
                    keys
                },
            ),
            (Os::Linux, Env::Musl) => (
                ToolchainPlan {
                    family: "linux-musl",
                    c_compiler: "managed gcc",
                    cxx_compiler: "managed g++",
                    linker: "managed gcc",
                    archiver: "managed ar",
                },
                PlatformPlan {
                    kind: PlatformPlanKind::MuslLinuxSysroot,
                    provider: "soldr-toolchain",
                    identity: format!(
                        "musl-linux-toolchain/{}/{target}",
                        crate::fetch::musl_linux_toolchain::MUSL_LINUX_TOOLCHAIN_VERSION
                    ),
                    root_env: Some(EnvKey::SoldrMuslLinuxToolchainRoot.name()),
                },
                {
                    let mut keys = crate::fetch::musl_linux_toolchain::env_keys_for_target(target);
                    keys.push(
                        EnvFamily::CargoTargetRustflags
                            .target(target)
                            .name()
                            .to_owned(),
                    );
                    keys
                },
            ),
            (Os::Windows, Env::Gnu) => (
                ToolchainPlan {
                    family: "windows-gnu",
                    c_compiler: "gcc",
                    cxx_compiler: "g++",
                    linker: "gcc",
                    archiver: "ar",
                },
                PlatformPlan {
                    kind: PlatformPlanKind::MingwSysroot,
                    provider: "soldr-toolchain",
                    identity: format!("windows-gnu/{target}"),
                    root_env: Some("MINGW_W64_GCC_ROOT"),
                },
                Vec::new(),
            ),
            _ => {
                return Err(SoldrError::UnsupportedPlatform(format!(
                    "no blessed target plan for `{target}`"
                )))
            }
        };

    let keys = keys
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    Ok(TargetPlan {
        schema_version: TARGET_PLAN_SCHEMA_VERSION,
        canonical,
        canonical_target: target.to_string(),
        canonical_alias,
        cache_identity: platform.identity.clone(),
        toolchain,
        platform,
        environment: EnvironmentPlan {
            path_prepend: true,
            keys,
        },
        supported_operations: if canonical && triple == TargetTriple::X86_64_PC_WINDOWS_GNU {
            // The canonical GNU target has compiler, linker, sysroot, and
            // native replay coverage. It deliberately has no GNU-compatible
            // Python sysroot, so PEP 517 surfaces must not be advertised.
            vec![
                "prepare",
                "build",
                "clippy",
                "test-no-run",
                "nextest-archive",
            ]
        } else if canonical {
            vec![
                "prepare",
                "build",
                "clippy",
                "test-no-run",
                "nextest-archive",
                "pep517-wheel",
                "pep517-sdist",
            ]
        } else {
            Vec::new()
        },
    })
}
