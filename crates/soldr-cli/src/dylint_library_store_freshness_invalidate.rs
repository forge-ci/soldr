//! Target-directory artifact verification, digest marker IO, and stale-crate
//! invalidation helpers for [`super`] (soldr#5642, #5832).

use std::collections::BTreeSet;
use std::path::Path;

use crate::core::NormalizedPath;

use super::{
    is_real_dir, CargoProfileDir, LibraryCrateNames, LibrarySourceIdentity, ReconcileOutcome,
    StoreWriteProof, SOURCE_DIGEST_PREFIX,
};

pub(super) fn digest_marker_path(target_dir: &Path, pkg_name: &str) -> NormalizedPath {
    NormalizedPath::new(target_dir).join(format!("{SOURCE_DIGEST_PREFIX}{pkg_name}"))
}

pub(super) fn has_compiled_cdylib_artifact(
    target_dir: &Path,
    lib_name: &str,
    expected_profile: &CargoProfileDir,
    expected_suffix: Option<&str>,
) -> bool {
    let profile_dir = NormalizedPath::new(target_dir).join(expected_profile.as_str());
    if !is_real_dir(profile_dir.as_path()) {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(profile_dir.as_path()) else {
        return false;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !is_cdylib_artifact_file(&name, lib_name, expected_suffix) {
            continue;
        }
        let path = profile_dir.join(&name);
        if std::fs::symlink_metadata(path.as_path()).is_ok_and(|meta| {
            meta.is_file() && !crate::platform::fs::links::is_link_or_reparse(&meta)
        }) && crate::core::ValidatedDylintLibrary::validate(path.as_path()).is_ok()
        {
            return true;
        }
    }
    false
}

fn is_cdylib_artifact_file(file_name: &str, lib_name: &str, expected_suffix: Option<&str>) -> bool {
    let Some(ext) = Path::new(file_name)
        .extension()
        .and_then(|ext| ext.to_str())
    else {
        return false;
    };
    if !matches!(ext, "so" | "dylib" | "dll") {
        return false;
    }
    let stem = file_name.strip_prefix("lib").unwrap_or(file_name);
    let Some(rest) = stem.strip_prefix(lib_name) else {
        return false;
    };
    match expected_suffix {
        Some(suffix) => rest
            .strip_prefix(suffix)
            .is_some_and(|tail| tail == format!(".{ext}")),
        None => rest.starts_with('.') || rest.starts_with('@'),
    }
}

pub(super) fn invalidate_unknown_identity_target_dir(
    target_dir: &Path,
    fallback_names: Option<&LibraryCrateNames>,
    expected_profile: &CargoProfileDir,
    _write_proof: StoreWriteProof<'_>,
) {
    let target_norm = NormalizedPath::new(target_dir);
    if let Ok(entries) = std::fs::read_dir(target_dir) {
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            if file_name
                .to_str()
                .is_some_and(|name| name.starts_with(SOURCE_DIGEST_PREFIX))
            {
                let _ = std::fs::remove_file(target_norm.join(file_name).as_path());
            }
        }
    }
    if let Some(names) = fallback_names {
        invalidate_crate_in_target_dir(target_dir, names, expected_profile);
    }
}

pub(super) fn reconcile_target_dir(
    target_dir: &Path,
    identity: &LibrarySourceIdentity,
    expected_profile: &CargoProfileDir,
    expected_suffix: Option<&str>,
    _write_proof: StoreWriteProof<'_>,
) -> ReconcileOutcome {
    if !is_real_dir(target_dir) {
        return ReconcileOutcome::Skipped;
    }
    let marker_path = digest_marker_path(target_dir, &identity.root.pkg_name);
    if std::fs::read_to_string(marker_path.as_path())
        .ok()
        .is_some_and(|recorded| recorded.trim() == identity.digest)
        && has_compiled_cdylib_artifact(
            target_dir,
            &identity.root.lib_name,
            expected_profile,
            expected_suffix,
        )
    {
        return ReconcileOutcome::Fresh;
    }

    // Crash-safe ordering: drop any old marker and scrub stale crate outputs
    // before Cargo runs. The new digest marker is ONLY written post-build via
    // `PendingFreshnessStamp::commit_with_proof` after Cargo exits 0 and the
    // built `.so`/`.dylib`/`.dll` is verified on disk (`ADV5-05`).
    let _ = std::fs::remove_file(marker_path.as_path());

    for crate_names in std::iter::once(&identity.root).chain(identity.path_deps.iter()) {
        invalidate_crate_in_target_dir(target_dir, crate_names, expected_profile);
    }

    ReconcileOutcome::Invalidated
}

pub(super) fn write_digest_marker(
    target_dir: &Path,
    marker_path: &Path,
    digest: &str,
) -> std::io::Result<()> {
    let mut staged = kernal_api::fs::TemporaryFile::new_in(target_dir)?;
    std::io::Write::write_all(&mut staged, digest.as_bytes())?;
    staged.persist(marker_path)?;
    Ok(())
}

fn invalidate_crate_in_target_dir(
    target_dir: &Path,
    crate_names: &LibraryCrateNames,
    expected_profile: &CargoProfileDir,
) {
    let target_norm = NormalizedPath::new(target_dir);
    let dir_variants = crate_names.dir_variants();
    let mut profiles = BTreeSet::new();
    profiles.insert("release".to_owned());
    profiles.insert("debug".to_owned());
    profiles.insert(expected_profile.as_str().to_owned());
    for profile in profiles {
        let profile_dir = target_norm.join(&profile);
        if !is_real_dir(profile_dir.as_path()) {
            continue;
        }
        invalidate_build_dir_layout(profile_dir.as_path(), &dir_variants, &crate_names.lib_name);
        invalidate_legacy_fingerprint_layout(profile_dir.as_path(), &dir_variants);
        invalidate_profile_outputs(profile_dir.as_path(), &crate_names.lib_name);
        invalidate_deps_outputs(profile_dir.as_path(), &crate_names.lib_name);
    }
}

/// Cargo build-dir layout (`<profile>/build/<pkg>/<hash>/{fingerprint,out}`).
fn invalidate_build_dir_layout(profile_dir: &Path, dir_variants: &[String], lib_name: &str) {
    let build_root = NormalizedPath::new(profile_dir).join("build");
    if !is_real_dir(build_root.as_path()) {
        return;
    }
    for variant in dir_variants {
        let pkg_dir = build_root.join(variant);
        if !is_real_dir(pkg_dir.as_path()) {
            continue;
        }
        let Ok(units) = std::fs::read_dir(pkg_dir.as_path()) else {
            continue;
        };
        for unit in units.flatten() {
            let unit_path = pkg_dir.join(unit.file_name());
            if !is_real_dir(unit_path.as_path()) {
                continue;
            }
            let fp_dir = unit_path.join("fingerprint");
            if is_real_dir(fp_dir.as_path()) {
                remove_all_non_dir_entries(fp_dir.as_path());
            }
            let out_dir = unit_path.join("out");
            if is_real_dir(out_dir.as_path()) {
                remove_matching_non_dir_entries(out_dir.as_path(), |name| {
                    is_crate_output_file(name, lib_name) || is_crate_dep_output_file(name, lib_name)
                });
            }
        }
    }
}

/// Legacy Cargo layout (`<profile>/.fingerprint/<pkg>-<hash>/*`).
fn invalidate_legacy_fingerprint_layout(profile_dir: &Path, dir_variants: &[String]) {
    let fp_root = NormalizedPath::new(profile_dir).join(".fingerprint");
    if !is_real_dir(fp_root.as_path()) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(fp_root.as_path()) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let matches = dir_variants.iter().any(|variant| {
            name.strip_prefix(variant.as_str())
                .and_then(|rest| rest.strip_prefix('-'))
                .is_some_and(|suffix| {
                    !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_hexdigit())
                })
        });
        if !matches {
            continue;
        }
        let entry_path = fp_root.join(&name);
        if is_real_dir(entry_path.as_path()) {
            remove_all_non_dir_entries(entry_path.as_path());
        }
    }
}

fn invalidate_profile_outputs(profile_dir: &Path, lib_name: &str) {
    remove_matching_non_dir_entries(profile_dir, |name| is_crate_output_file(name, lib_name));
}

fn invalidate_deps_outputs(profile_dir: &Path, lib_name: &str) {
    let deps_dir = NormalizedPath::new(profile_dir).join("deps");
    if !is_real_dir(deps_dir.as_path()) {
        return;
    }
    remove_matching_non_dir_entries(deps_dir.as_path(), |name| {
        is_crate_output_file(name, lib_name) || is_crate_dep_output_file(name, lib_name)
    });
}

fn remove_all_non_dir_entries(dir: &Path) {
    remove_matching_non_dir_entries(dir, |_| true);
}

fn remove_matching_non_dir_entries(dir: &Path, predicate: impl Fn(&str) -> bool) {
    let dir_norm = NormalizedPath::new(dir);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !predicate(&name) {
            continue;
        }
        let path = dir_norm.join(&name);
        let Ok(meta) = std::fs::symlink_metadata(path.as_path()) else {
            continue;
        };
        if crate::platform::fs::links::is_link_or_reparse(&meta) {
            let _ = crate::platform::fs::links::remove(path.as_path());
        } else if meta.is_file() {
            let _ = std::fs::remove_file(path.as_path());
        }
    }
}

fn is_compiled_artifact_ext(file_name: &str) -> bool {
    matches!(
        Path::new(file_name)
            .extension()
            .and_then(|ext| ext.to_str()),
        Some("so" | "dylib" | "dll" | "lib" | "a" | "pdb" | "d" | "rlib" | "rmeta" | "exp")
    )
}

fn is_crate_output_file(file_name: &str, lib_name: &str) -> bool {
    if !is_compiled_artifact_ext(file_name) {
        return false;
    }
    let stem = file_name.strip_prefix("lib").unwrap_or(file_name);
    stem.strip_prefix(lib_name)
        .is_some_and(|rest| rest.starts_with('.') || rest.starts_with('@'))
}

fn is_crate_dep_output_file(file_name: &str, lib_name: &str) -> bool {
    if !is_compiled_artifact_ext(file_name) {
        return false;
    }
    let stem = file_name.strip_prefix("lib").unwrap_or(file_name);
    stem.strip_prefix(lib_name)
        .and_then(|rest| rest.strip_prefix('-'))
        .is_some_and(|rest| {
            rest.split_once('.').is_some_and(|(hash, _)| {
                !hash.is_empty() && hash.bytes().all(|b| b.is_ascii_hexdigit())
            })
        })
}
