//! Linux-hosted Darwin Swift closure. Inputs and composed outputs are immutable,
//! content-addressed, locked across processes, and published by directory rename.

use kernal_api::archive::streaming;
use kernal_api::hash::Sha256Hasher;
use std::path::{Path, PathBuf};

use super::manifest_lookup::{self, ManifestEntry, ManifestIndex};
use crate::core::{SoldrError, SoldrPaths};

pub const LLVM_VERSION: &str = "21.1.5";
pub const SWIFT_VERSION: &str = "6.3.2";
pub const SDK_VERSION: &str = "26.5";
/// The default target.
pub const TARGET: &str = "aarch64-apple-darwin";
const HOST: &str = super::catalogue_linux_host::GNU_BUNDLE_HOST.host;
// Bump when the installed layout or generated CMake/JSON changes; roots are never rewritten.
const FORMAT: &str = "darwin-swift-v2";
const MACOS_FLOOR: &str = "11.0";

/// What differs between the two Darwin architectures.
#[derive(Debug, PartialEq, Eq)]
struct DarwinArch {
    target: &'static str,
    /// The spelling of Clang, `swiftc` and CMake.
    name: &'static str,
    runtime_unit: &'static str,
    /// The single-architecture SDK shape. x86_64 has none for SDK 26.5.
    thin_sdk: Option<&'static str>,
    /// The x86_64 compiler-rt unit holds the builtins only.
    sanitizers: bool,
    /// `ld64.lld` signs arm64 output by default, but no other architecture.
    codesign_flag: bool,
}

static ARCHES: [DarwinArch; 2] = [
    DarwinArch {
        target: TARGET,
        name: "arm64",
        runtime_unit: "darwin-arm64",
        thin_sdk: Some("darwin-aarch64"),
        sanitizers: true,
        codesign_flag: false,
    },
    DarwinArch {
        target: "x86_64-apple-darwin",
        name: "x86_64",
        runtime_unit: "darwin-x64",
        thin_sdk: None,
        sanitizers: false,
        codesign_flag: true,
    },
];

impl DarwinArch {
    fn macos_target(&self) -> String {
        format!("{}-apple-macosx{MACOS_FLOOR}", self.name)
    }

    fn c_link_args(&self) -> Vec<String> {
        let mut args = vec!["-fuse-ld=lld".to_string()];
        if self.codesign_flag {
            args.push("-Wl,-adhoc_codesign".into());
        }
        args
    }
}

fn supported_arch(host: &str, target: &str, sdk: &str) -> Result<&'static DarwinArch, SoldrError> {
    ARCHES
        .iter()
        .find(|arch| host == HOST && arch.target == target && sdk == SDK_VERSION)
        .ok_or_else(|| {
            let targets = ARCHES.iter().map(|arch| arch.target).collect::<Vec<_>>().join(" or ");
            SoldrError::UnsupportedPlatform(format!(
                "Darwin Swift requires host {HOST}, target {targets}, SDK {SDK_VERSION}; got {host}, {target}, {sdk}"
            ))
        })
}

fn llvm_major() -> &'static str {
    LLVM_VERSION.split('.').next().unwrap_or(LLVM_VERSION)
}

fn select_units(
    index: &ManifestIndex,
    host: &str,
    target: &str,
    sdk: &str,
    universal: bool,
) -> Result<Vec<ManifestEntry>, SoldrError> {
    let arch = supported_arch(host, target, sdk)?;
    let shape = arch
        .thin_sdk
        .filter(|_| !universal)
        .unwrap_or("darwin-universal2");
    [
        format!("llvm-tools/{LLVM_VERSION}/linux-x64-gnu/bundle.tar.zst"),
        format!("compiler-rt/{LLVM_VERSION}/{}/bundle.tar.zst", arch.runtime_unit),
        format!("swift/{SWIFT_VERSION}/linux-x64-gnu/bundle.tar.zst"),
        format!("apple-sdk/{sdk}/{shape}/sdk.tar.zst"),
    ].iter().map(|asset| {
        index.lookup("zackees", "soldr-toolchain", "assets", asset)
            .filter(|e| e.source_path.as_deref() == Some(asset.as_str()))
            .cloned().ok_or_else(|| SoldrError::Other(format!(
                "Darwin Swift requires verified catalogue unit {asset}; missing or mismatched identity (Refs #4165)"
            )))
    }).collect()
}

/// Machine-facing native/CMake paths. Argument vectors preserve paths with spaces.
#[derive(Debug, serde::Serialize)]
pub struct DarwinToolchain {
    pub schema_version: u32,
    pub target: String,
    pub llvm_version: String,
    pub swift_version: String,
    pub sdk_version: String,
    pub identity: String,
    pub root: PathBuf,
    pub clang: PathBuf,
    pub clangxx: PathBuf,
    pub linker: PathBuf,
    pub ar: PathBuf,
    pub ranlib: PathBuf,
    pub dsymutil: PathBuf,
    pub llvm_dsymutil: PathBuf,
    pub swiftc: PathBuf,
    pub sdk: PathBuf,
    pub clang_resource_dir: PathBuf,
    pub compiler_rt: PathBuf,
    pub swift_resource_dir: PathBuf,
    pub module_cache: PathBuf,
    pub cmake_toolchain_file: PathBuf,
    pub swift_compile_args: Vec<String>,
    pub swift_link_args: Vec<String>,
    pub c_compile_args: Vec<String>,
    pub c_link_args: Vec<String>,
    pub units: Vec<serde_json::Value>,
}

fn identity(arch: &DarwinArch, units: &[ManifestEntry]) -> String {
    let mut h = Sha256Hasher::new();
    h.update(format!("{FORMAT}\n{HOST}\n{}\n", arch.target).as_bytes());
    for unit in units {
        h.update(format!("{} {} {}\n", unit.asset, unit.sha256, unit.size_bytes).as_bytes());
    }
    h.finalize().to_hex()
}

fn swift_common_args(arch: &DarwinArch, sdk: &Path, resources: &Path) -> Vec<String> {
    vec![
        "-target".into(),
        arch.macos_target(),
        "-sdk".into(),
        sdk.display().to_string(),
        "-resource-dir".into(),
        resources.display().to_string(),
    ]
}

fn swift_compile_args(
    arch: &DarwinArch,
    sdk: &Path,
    resources: &Path,
    module_cache: &Path,
) -> Vec<String> {
    let string = |p: &Path| p.to_string_lossy().into_owned();
    let mut args = swift_common_args(arch, sdk, resources);
    args.extend([
        "-I".into(),
        string(&sdk.join("usr/lib/swift")),
        "-I".into(),
        string(&resources.join("shims")),
        "-Xcc".into(),
        "-resource-dir".into(),
        "-Xcc".into(),
        string(&resources.join("clang")),
        "-Xfrontend".into(),
        "-enable-cross-import-overlays".into(),
        "-module-cache-path".into(),
        string(module_cache),
        "-F".into(),
        string(&sdk.join("System/Library/Frameworks")),
    ]);
    args
}

fn swift_link_args(arch: &DarwinArch, sdk: &Path, resources: &Path, tools: &Path) -> Vec<String> {
    let mut args = swift_common_args(arch, sdk, resources);
    args.extend([
        "-tools-directory".into(),
        tools.display().to_string(),
        "-use-ld=lld".into(),
        "-L".into(),
        sdk.join("usr/lib/swift").display().to_string(),
        "-Xlinker".into(),
        "-adhoc_codesign".into(),
        // swiftc names the SDK only as `--sysroot`. Clang reads the SDK version
        // from `-isysroot` alone; without it the image records the deployment
        // target as its SDK (soldr#5156).
        "-Xclang-linker".into(),
        "-isysroot".into(),
        "-Xclang-linker".into(),
        sdk.display().to_string(),
    ]);
    args
}

impl DarwinToolchain {
    fn at(arch: &DarwinArch, root: PathBuf, identity: String, units: &[ManifestEntry]) -> Self {
        let llvm = root.join("llvm/package");
        let sdk = root.join("apple/package/sdk");
        let resources = root.join("swift-resources");
        let clang_resources = llvm.join(format!("lib/clang/{}", llvm_major()));
        let module_cache = root.join("module-cache");
        let string = |p: &Path| p.to_string_lossy().into_owned();
        let swift_compile_args = swift_compile_args(arch, &sdk, &resources, &module_cache);
        let swift_link_args = swift_link_args(arch, &sdk, &resources, &llvm.join("bin"));
        let units = units.iter().map(|e| serde_json::json!({"asset": e.asset, "sha256": e.sha256, "size_bytes": e.size_bytes})).collect();
        Self {
            schema_version: 1,
            target: arch.target.into(),
            llvm_version: LLVM_VERSION.into(),
            swift_version: SWIFT_VERSION.into(),
            sdk_version: SDK_VERSION.into(),
            identity,
            clang: llvm.join("bin/clang"),
            clangxx: llvm.join("bin/clang++"),
            ar: llvm.join("bin/llvm-ar"),
            ranlib: llvm.join("bin/llvm-ranlib"),
            linker: llvm.join("bin/ld64.lld"),
            dsymutil: llvm.join("bin/dsymutil"),
            llvm_dsymutil: llvm.join("bin/llvm-dsymutil"),
            swiftc: root.join("swift/package/bin/swiftc"),
            compiler_rt: clang_resources.join("lib/darwin"),
            c_compile_args: vec![
                format!("--target={}", arch.macos_target()),
                "-isysroot".into(),
                string(&sdk),
                "-resource-dir".into(),
                string(&clang_resources),
            ],
            sdk,
            clang_resource_dir: clang_resources,
            swift_resource_dir: resources,
            cmake_toolchain_file: root.join("darwin.cmake"),
            module_cache,
            root,
            swift_compile_args,
            swift_link_args,
            c_link_args: arch.c_link_args(),
            units,
        }
    }
}

fn closure_parent(paths: &SoldrPaths, arch: &DarwinArch, sdk: &str) -> PathBuf {
    paths
        .root
        .join("sdk/darwin")
        .join(arch.target)
        .join(format!(
            "llvm-{LLVM_VERSION}-swift-{SWIFT_VERSION}-sdk-{sdk}"
        ))
}

/// Provision only catalogue-verified inputs; never consult SDKROOT or host Xcode.
pub async fn ensure_darwin_toolchain(
    paths: &SoldrPaths,
    target: &str,
    sdk: &str,
    universal: bool,
) -> Result<DarwinToolchain, SoldrError> {
    let requirement = super::catalogue_linux_host::GNU_BUNDLE_HOST;
    if !super::catalogue_linux_host::current_host_fitness(requirement).is_runnable() {
        return Err(SoldrError::UnsupportedPlatform(
            "Darwin Swift requires Linux x64 with glibc".into(),
        ));
    }
    let host = HOST;
    // Reject unsupported requests before fetching the catalogue.
    let arch = supported_arch(host, target, sdk)?;
    // soldr#4319: serve a stamped Darwin toolchain from SOLDR_TOOLCHAIN_LOWER
    // before fetching the catalogue.
    let parent = closure_parent(paths, arch, sdk);
    for lower_parent in super::toolchain_lower::root_candidates(paths, &parent) {
        if let Ok(entries) = std::fs::read_dir(&lower_parent) {
            for entry in entries.flatten() {
                let root = entry.path();
                if let Ok(stamped) = std::fs::read_to_string(root.join(".complete")) {
                    let id = stamped.trim().to_string();
                    if !id.is_empty()
                        && root.file_name().and_then(|n| n.to_str()) == Some(id.as_str())
                        && validate_layout(arch, &root, sdk).is_ok()
                    {
                        let root = root.canonicalize().unwrap_or(root);
                        return Ok(DarwinToolchain::at(arch, root, id, &[]));
                    }
                }
            }
        }
    }
    let index = manifest_lookup::get_or_fetch().await;
    ensure_from_index(paths, &index, host, target, sdk, universal).await
}

async fn ensure_from_index(
    paths: &SoldrPaths,
    index: &ManifestIndex,
    host: &str,
    target: &str,
    sdk: &str,
    universal: bool,
) -> Result<DarwinToolchain, SoldrError> {
    let arch = supported_arch(host, target, sdk)?;
    let units = select_units(index, host, target, sdk, universal)?;
    let identity = identity(arch, &units);
    let parent = closure_parent(paths, arch, sdk);
    let _lock = super::syslib_common::acquire_install_lock(&parent, &identity)?;
    // Consumers run from other working directories; always export absolute paths.
    let parent = parent.canonicalize()?;
    let root = parent.join(&identity);
    let result = DarwinToolchain::at(arch, root.clone(), identity.clone(), &units);
    if root.exists() {
        if std::fs::read_to_string(root.join(".complete"))
            .ok()
            .as_deref()
            != Some(&identity)
        {
            return Err(SoldrError::Other(format!(
                "incomplete Darwin toolchain {}; move it aside and retry",
                root.display()
            )));
        }
        validate_layout(arch, &root, sdk)?;
        return Ok(result);
    }
    let staging = kernal_api::fs::TemporaryDirectory::in_directory(&parent, ".staging-")?;
    for (unit, dest) in units.iter().zip(["llvm", "runtime", "swift", "apple"]) {
        let dir = staging.path().join(dest);
        std::fs::create_dir_all(&dir)?;
        let options = super::extract_cache::tar_options();
        super::extract_cache::catalogue(
            paths,
            unit,
            "darwin-unit-tar-zst/1",
            options,
            &dir,
            |archive, tree| extract_unit(archive, tree, false),
        )
        .await?;
        if dest == "runtime" {
            // Only Clang resources join the LLVM tree. The filtered result
            // has its own cache identity.
            let options = format!("resources-only/{options}");
            super::extract_cache::catalogue(
                paths,
                unit,
                "darwin-unit-tar-zst/1",
                &options,
                &staging.path().join("llvm"),
                |archive, tree| extract_unit(archive, tree, true),
            )
            .await?;
        }
    }
    compose_resources(staging.path())?;
    validate_layout(arch, staging.path(), sdk)?;
    std::fs::write(staging.path().join(".complete"), &identity)?;
    std::fs::write(
        staging.path().join("darwin.cmake"),
        cmake_file(arch, &result),
    )?;
    std::fs::write(
        staging.path().join("toolchain.json"),
        serde_json::to_vec_pretty(&result)
            .map_err(|e| SoldrError::Other(format!("Darwin toolchain JSON: {e}")))?,
    )?;
    // The locked content identity is never replaced: six runner slots can keep
    // using an older closure while a new catalogue identity is being prepared.
    // tempfile starts owner-only; published tools must be traversable by
    // readers of the shared setup-soldr root.
    crate::platform::fs::permissions::restore_mode(staging.path(), Some(0o755))?;
    std::fs::rename(staging.path(), &root)?;
    Ok(result)
}

pub(super) fn extract_unit(
    archive: &Path,
    dest: &Path,
    resources_only: bool,
) -> Result<(), SoldrError> {
    let decoder = streaming::ZstdDecoder::new(std::fs::File::open(archive)?)?;
    let clang_prefix = format!("package/lib/clang/{}", llvm_major());
    super::tar_extract::unpack_tar_filtered(
        &mut streaming::TarArchive::new(decoder),
        dest,
        |path| {
            // GNU tar producer bundles preserve a leading `./` component.
            let path = path.strip_prefix(".").unwrap_or(path);
            Ok(resources_only && !path.starts_with(&clang_prefix))
        },
    )
}

fn compose_resources(root: &Path) -> Result<(), SoldrError> {
    let resources = root.join("swift-resources");
    std::fs::create_dir_all(&resources)?;
    for name in ["macosx", "shims", "apinotes", "swiftToCxx"] {
        crate::platform::fs::links::create(
            &format!("../apple/package/swift-resource-dir/{name}"),
            &resources.join(name),
            true,
        )?;
    }
    for name in ["host", "clang"] {
        crate::platform::fs::links::create(
            &format!("../swift/package/lib/swift/{name}"),
            &resources.join(name),
            true,
        )?;
    }
    Ok(())
}

fn validate_layout(arch: &DarwinArch, root: &Path, sdk_version: &str) -> Result<(), SoldrError> {
    let major = llvm_major();
    let mut required_files = vec![
        "llvm/package/bin/clang".to_string(),
        "llvm/package/bin/clang++".to_string(),
        "llvm/package/bin/llvm-ar".to_string(),
        "llvm/package/bin/llvm-ranlib".to_string(),
        "llvm/package/bin/ld64.lld".to_string(),
        "llvm/package/bin/dsymutil".to_string(),
        "llvm/package/bin/llvm-dsymutil".to_string(),
        "swift/package/bin/swiftc".to_string(),
        format!("llvm/package/lib/clang/{major}/lib/darwin/libclang_rt.osx.a"),
        "apple/package/sdk/usr/include/stdio.h".to_string(),
    ];
    if arch.sanitizers {
        required_files.push(format!(
            "llvm/package/lib/clang/{major}/include/sanitizer/asan_interface.h"
        ));
        required_files.extend(["asan", "ubsan", "tsan", "lsan"].map(|name| {
            format!(
                "llvm/package/lib/clang/{major}/lib/darwin/libclang_rt.{name}_osx_dynamic.dylib"
            )
        }));
    }
    for file in required_files {
        if !root.join(&file).is_file() {
            return Err(SoldrError::Other(format!(
                "Darwin toolchain missing {file}"
            )));
        }
    }
    for dir in ["macosx", "shims", "apinotes", "swiftToCxx", "host", "clang"] {
        if !root.join("swift-resources").join(dir).is_dir() {
            return Err(SoldrError::Other(format!(
                "Darwin Swift resource missing {dir}"
            )));
        }
    }
    let settings: serde_json::Value = serde_json::from_slice(&std::fs::read(
        root.join("apple/package/sdk/SDKSettings.json"),
    )?)
    .map_err(|e| SoldrError::Other(format!("Apple SDKSettings.json: {e}")))?;
    if settings["Version"].as_str() != Some(sdk_version) {
        return Err(SoldrError::Other(format!(
            "Apple SDK version mismatch: requested {sdk_version}, SDKSettings.json reports {}",
            settings["Version"]
        )));
    }
    Ok(())
}

fn cmake_file(arch: &DarwinArch, tool: &DarwinToolchain) -> String {
    // Quote once for the compiler's command line and once for CMake's string
    // parser. JSON callers can instead pass the argument arrays directly.
    fn quote(value: &str) -> String {
        format!(
            "\"{}\"",
            value
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('$', "\\$")
        )
    }
    fn flags(args: &[String]) -> String {
        args.iter().map(|a| quote(a)).collect::<Vec<_>>().join(" ")
    }
    let mut swift = tool
        .swift_compile_args
        .iter()
        .skip(2)
        .cloned()
        .collect::<Vec<_>>();
    swift.extend(tool.swift_link_args.iter().skip(6).cloned());
    let mut text = String::from(
        "# Generated by soldr toolchain darwin (Refs #4165).\ninclude_guard(GLOBAL)\n",
    );
    for (key, value) in [
        ("CMAKE_SYSTEM_NAME", "Darwin".into()),
        ("CMAKE_SYSTEM_PROCESSOR", arch.name.into()),
        (
            "CMAKE_C_COMPILER_TARGET",
            format!("{}-apple-darwin", arch.name),
        ),
        (
            "CMAKE_CXX_COMPILER_TARGET",
            format!("{}-apple-darwin", arch.name),
        ),
        ("CMAKE_OSX_ARCHITECTURES", arch.name.into()),
        ("CMAKE_OSX_DEPLOYMENT_TARGET", MACOS_FLOOR.into()),
        ("CMAKE_OSX_SYSROOT", tool.sdk.to_string_lossy().into_owned()),
        (
            "CMAKE_C_COMPILER",
            tool.clang.to_string_lossy().into_owned(),
        ),
        (
            "CMAKE_CXX_COMPILER",
            tool.clangxx.to_string_lossy().into_owned(),
        ),
        (
            "CMAKE_Swift_COMPILER",
            tool.swiftc.to_string_lossy().into_owned(),
        ),
        ("CMAKE_AR", tool.ar.to_string_lossy().into_owned()),
        ("CMAKE_RANLIB", tool.ranlib.to_string_lossy().into_owned()),
        ("CMAKE_LINKER", tool.linker.to_string_lossy().into_owned()),
        (
            "CMAKE_DSYMUTIL",
            tool.dsymutil.to_string_lossy().into_owned(),
        ),
        (
            "CMAKE_C_FLAGS_INIT",
            flags(
                &tool
                    .c_compile_args
                    .iter()
                    .skip(1)
                    .cloned()
                    .collect::<Vec<_>>(),
            ),
        ),
        (
            "CMAKE_CXX_FLAGS_INIT",
            flags(
                &tool
                    .c_compile_args
                    .iter()
                    .skip(1)
                    .cloned()
                    .collect::<Vec<_>>(),
            ),
        ),
        ("CMAKE_Swift_FLAGS_INIT", flags(&swift)),
    ] {
        if key == "CMAKE_OSX_DEPLOYMENT_TARGET" {
            text.push_str(&format!(
                "set({key} {} CACHE STRING \"Minimum macOS version\")\n",
                quote(&value)
            ));
        } else {
            text.push_str(&format!("set({key} {})\n", quote(&value)));
        }
    }
    text.push_str(&format!(
        "set(CMAKE_Swift_COMPILER_TARGET \"{}-apple-macosx${{CMAKE_OSX_DEPLOYMENT_TARGET}}\")\n",
        arch.name
    ));
    for option in &tool.c_link_args {
        text.push_str(&format!(
            "add_link_options(\"$<$<LINK_LANGUAGE:C,CXX>:{option}>\")\n"
        ));
    }
    text
}

#[cfg(test)]
#[path = "darwin_toolchain_tests.rs"]
mod tests;
