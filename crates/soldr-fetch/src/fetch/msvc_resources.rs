//! Immutable Clang resources for Linux-hosted MSVC (Refs #4167).
//!
//! Compose in a private staging tree, then rename under sdk/. Never overlay a
//! running LLVM installation: other slots may be using its Linux/Darwin files.
use crate::fetch::host_contract::BUNDLE_STAMP;
use kernal_api::archive::streaming;
use std::path::{Path, PathBuf};

use kernal_api::hash::Sha256Hasher;

use super::manifest_lookup::{self, ManifestEntry, ManifestIndex};
use crate::core::{SoldrError, SoldrPaths};

const FORMAT: &str = "msvc-resources-v1";
const BUILTINS: &str = "lib/windows/clang_rt.builtins-x86_64.lib";
/// The verified catalogue unit a published tree was composed from, so a
/// restored tree can be re-verified without the catalogue (soldr#4174).
const UNIT_RECORD: &str = "catalogue-unit";
/// Managed LLVM version-revision recorded alongside a composed resource tree so
/// a relocated read-only `SOLDR_TOOLCHAIN_LOWER` mount can verify compatibility
/// without hashing the staging directory's absolute path (soldr#5123).
const LLVM_VERSION_RECORD: &str = "llvm-version";

fn managed_llvm_version_tag() -> String {
    format!(
        "{}-{}",
        super::llvm::MANAGED_LLVM_VERSION,
        super::llvm::MANAGED_LLVM_REVISION
    )
}

fn select_unit(index: &ManifestIndex) -> Result<ManifestEntry, SoldrError> {
    let asset = format!(
        "compiler-rt/{}/windows-x64/bundle.tar.zst",
        super::MANAGED_LLVM_VERSION
    );
    index
        .lookup("zackees", "soldr-toolchain", "assets", &asset)
        .filter(|entry| entry.source_path.as_deref() == Some(asset.as_str()))
        .cloned()
        .ok_or_else(|| SoldrError::Catalogue {
            message: format!(
                "MSVC requires verified catalogue unit {asset}; missing or mismatched identity (Refs #4167)"
            ),
        })
}

/// The returned directory is passed explicitly to both clang driver modes.
/// ARM64 keeps the existing resources until a matching builtins unit is published.
pub async fn ensure(
    paths: &SoldrPaths,
    llvm_bin: &Path,
    target: &str,
) -> Result<PathBuf, SoldrError> {
    let major = super::MANAGED_LLVM_VERSION.split('.').next().unwrap();
    let resource = llvm_bin
        .join(format!("../lib/clang/{major}"))
        .canonicalize()?;
    if crate::core::TargetTriple::from_triple(target).ok()
        != Some(crate::core::TargetTriple::X86_64_PC_WINDOWS_MSVC)
    {
        return Ok(resource);
    }
    // soldr#4319 / soldr#5123: reuse a verified resource tree from
    // SOLDR_TOOLCHAIN_LOWER before consulting the catalogue.
    let parent = paths.root.join("sdk/windows-msvc/clang-resources");
    for lower_parent in super::toolchain_lower::root_candidates(paths, &parent) {
        if let Some(tree) = recorded_lower_tree(&lower_parent, &resource, "package/lib/clang/21") {
            return Ok(tree);
        }
    }
    super::toolchain_lower::record_lower_miss(
        paths,
        "msvc-resources",
        super::MANAGED_LLVM_VERSION,
        &parent,
    );
    let index = manifest_lookup::get_or_fetch().await;
    ensure_from_index(paths, &resource, &index).await
}

async fn ensure_from_index(
    paths: &SoldrPaths,
    resource: &Path,
    index: &ManifestIndex,
) -> Result<PathBuf, SoldrError> {
    let parent = paths.root.join("sdk/windows-msvc/clang-resources");
    let relative = "package/lib/clang/21";
    // soldr#4174: with no catalogue at all (offline, air-gapped, restored
    // prepared state), reuse a tree an earlier online run verified. A
    // reachable catalogue keeps the strict #4167 identity check.
    let unit = match select_unit(index) {
        Ok(unit) => unit,
        Err(error) if index.entries.is_empty() => {
            return recorded_tree(&parent, resource, relative).ok_or(error);
        }
        Err(error) => return Err(error),
    };
    let record = unit_record(&unit.asset, &unit.sha256, unit.size_bytes);
    let identity = tree_identity(resource, &record);
    let _lock = super::syslib_common::acquire_install_lock(&parent, &identity)?;
    let mut _fallback_lock = None;
    let parent = parent.canonicalize()?;
    let root = parent.join(&identity);
    let mut publish_parent = parent.clone();
    if root.exists() {
        let Err(why) = validate(&root, relative, &identity) else {
            let _ = std::fs::write(parent.join(BUNDLE_STAMP), format!("{identity}\n"));
            return Ok(root.join(relative));
        };
        // soldr#5000: a published tree that lost files after its rename (cache
        // eviction, partial restore) is not a build failure. Move it aside and
        // recompose; if the location is read-only, build in a writable one.
        let aside = quarantine_path(&parent, &identity);
        match std::fs::rename(&root, &aside) {
            Ok(()) => eprintln!(
                "soldr: MSVC Clang resources failed validation ({why}); moved to {} and rebuilding",
                aside.display()
            ),
            Err(error) => {
                publish_parent = fallback_parent();
                eprintln!(
                    "soldr: MSVC Clang resources failed validation ({why}) and cannot be moved aside ({error}); rebuilding in {}",
                    publish_parent.display()
                );
                _fallback_lock = Some(super::syslib_common::acquire_install_lock(
                    &publish_parent,
                    &identity,
                )?);
                publish_parent = publish_parent.canonicalize()?;
                let fallback_root = publish_parent.join(&identity);
                if fallback_root.exists() {
                    if validate(&fallback_root, relative, &identity).is_ok() {
                        return Ok(fallback_root.join(relative));
                    }
                    let fallback_aside = quarantine_path(&publish_parent, &identity);
                    std::fs::rename(&fallback_root, &fallback_aside)?;
                }
            }
        }
    }
    let root = publish_parent.join(&identity);
    let staging = kernal_api::fs::TemporaryDirectory::in_directory(&publish_parent, ".staging-")?;
    copy_resources(resource, &staging.path().join(relative))?;
    // Keep the producer's license and manifest, and allow only its Windows
    // runtime subtree to join the composed resources. Headers remain LLVM's.
    let input = staging.path().join("compiler-rt-input");
    std::fs::create_dir_all(&input)?;
    super::extract_cache::catalogue(
        paths,
        &unit,
        "compiler-rt-tar-zst/1",
        super::extract_cache::tar_options(),
        &input,
        |archive, tree| {
            let decoder = streaming::ZstdDecoder::new(std::fs::File::open(archive)?)?;
            super::tar_extract::unpack_tar(&mut streaming::TarArchive::new(decoder), tree)
        },
    )
    .await?;
    let overlay = input.join(relative).join("lib/windows");
    copy_resources(&overlay, &staging.path().join(relative).join("lib/windows"))?;
    std::fs::write(staging.path().join(UNIT_RECORD), &record)?;
    std::fs::write(
        staging.path().join(LLVM_VERSION_RECORD),
        managed_llvm_version_tag(),
    )?;
    std::fs::write(staging.path().join(BUNDLE_STAMP), &identity)?;
    validate(staging.path(), relative, &identity)?;
    crate::platform::fs::permissions::restore_mode(staging.path(), Some(0o755))?;
    std::fs::rename(staging.path(), &root)?;
    if publish_parent == parent {
        let _ = std::fs::write(parent.join(BUNDLE_STAMP), format!("{identity}\n"));
    }
    eprintln!(
        "soldr: trust: verified {} sha256={}",
        unit.asset, unit.sha256
    );
    Ok(root.join(relative))
}

fn unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Choose a collision-free `<identity>.bad-<ts>` sibling path so repeated
/// quarantines within the same second never collide on rename.
fn quarantine_path(parent: &Path, identity: &str) -> PathBuf {
    let ts = unix_seconds();
    let candidate = parent.join(format!("{identity}.bad-{ts}"));
    if !candidate.exists() {
        return candidate;
    }
    for n in 1u64.. {
        let next = parent.join(format!("{identity}.bad-{ts}-{n}"));
        if !next.exists() {
            return next;
        }
    }
    unreachable!("u64 quarantine suffix space exhausted")
}

/// A writable place for a tree whose published location cannot be repaired.
fn fallback_parent() -> PathBuf {
    std::env::temp_dir().join("soldr-msvc-clang-resources")
}

/// Line-oriented so the identity below hashes exactly the pre-#4174 input.
fn unit_record(asset: &str, sha256: &str, size_bytes: u64) -> String {
    format!("{asset}\n{sha256}\n{size_bytes}")
}

fn tree_identity(resource: &Path, record: &str) -> String {
    Sha256Hasher::digest(format!("{FORMAT}\n{}\n{record}", resource.display())).to_hex()
}

/// A published tree for this LLVM resource dir whose recorded unit is the
/// expected asset and hashes to the tree's own name. The tree's content was
/// verified against that unit's sha256 when it was published.
fn recorded_tree(parent: &Path, resource: &Path, relative: &str) -> Option<PathBuf> {
    let asset = format!(
        "compiler-rt/{}/windows-x64/bundle.tar.zst",
        super::MANAGED_LLVM_VERSION
    );
    // Canonicalize like the online path does, so a reused tree resolves to
    // the same path it was verified at (on Windows the `\\?\` verbatim form).
    let parent = parent.canonicalize().ok()?;
    for entry in std::fs::read_dir(&parent).ok()?.flatten() {
        let root = entry.path();
        let Ok(record) = std::fs::read_to_string(root.join(UNIT_RECORD)) else {
            continue;
        };
        let identity = tree_identity(resource, &record);
        if record.lines().next() == Some(asset.as_str())
            && entry.file_name().to_str() == Some(identity.as_str())
            && validate(&root, relative, &identity).is_ok()
        {
            eprintln!(
                "soldr: trust: reused {asset} verified at publish (catalogue unreachable; soldr#4174)"
            );
            return Some(root.join(relative));
        }
    }
    None
}

/// Lookup for a read-only `SOLDR_TOOLCHAIN_LOWER` / shared-tools parent.
///
/// Prefers an exact [`recorded_tree`] match, then falls back to a relocated
/// lower tree whose recorded `catalogue-unit`, `llvm-version`, `.complete`
/// identity, headers, and COFF builtins all validate (soldr#5123).
fn recorded_lower_tree(parent: &Path, resource: &Path, relative: &str) -> Option<PathBuf> {
    if let Some(exact) = recorded_tree(parent, resource, relative) {
        return Some(exact);
    }
    let asset = format!(
        "compiler-rt/{}/windows-x64/bundle.tar.zst",
        super::MANAGED_LLVM_VERSION
    );
    let want_llvm = managed_llvm_version_tag();
    let parent = parent.canonicalize().ok()?;
    for entry in std::fs::read_dir(&parent).ok()?.flatten() {
        let root = entry.path();
        let Some(entry_name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        let Ok(record) = std::fs::read_to_string(root.join(UNIT_RECORD)) else {
            continue;
        };
        let Ok(llvm_ver) = std::fs::read_to_string(root.join(LLVM_VERSION_RECORD)) else {
            continue;
        };
        if record.lines().next() == Some(asset.as_str())
            && llvm_ver.trim() == want_llvm
            && validate(&root, relative, &entry_name).is_ok()
        {
            return Some(root.join(relative));
        }
    }
    None
}

/// Names the first failing check, so a damaged tree is diagnosable.
fn validate(root: &Path, relative: &str, identity: &str) -> Result<(), SoldrError> {
    let resource = root.join(relative);
    let failed = if std::fs::read_to_string(root.join(BUNDLE_STAMP))
        .ok()
        .as_deref()
        != Some(identity)
    {
        Some(".complete is missing or has a different identity".to_string())
    } else if !resource.join("include/intrin.h").is_file() {
        Some(format!(
            "{} is not a file",
            resource.join("include/intrin.h").display()
        ))
    } else if std::fs::metadata(resource.join(BUILTINS)).map_or(true, |m| m.len() == 0) {
        Some(format!(
            "{} is missing or empty",
            resource.join(BUILTINS).display()
        ))
    } else {
        None
    };
    match failed {
        Some(check) => Err(SoldrError::ToolchainInstall {
            message: format!(
                "incomplete MSVC Clang resources {}: {check}; move it aside and retry",
                root.display()
            ),
        }),
        None => Ok(()),
    }
}

fn copy_resources(source: &Path, dest: &Path) -> Result<(), SoldrError> {
    std::fs::create_dir_all(dest)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let from = entry.path();
        let to = dest.join(entry.file_name());
        // Materialize links too: an absolute link in the input must never let
        // the overlay write back into the shared original resource directory.
        if from.is_dir() {
            copy_resources(&from, &to)?;
        } else {
            std::fs::copy(from, to)?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "msvc_resources_tests.rs"]
mod tests;
