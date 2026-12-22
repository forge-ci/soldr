//! A case-insensitive clang VFS overlay over the xwin SDK include trees
//! (soldr#3415).
//!
//! The xwin bundle stores headers under one casing (mostly lowercase:
//! `basetsd.h`), while Windows code includes them in whatever casing it was
//! written in (`BaseTsd.h`, `WINDOWS.H`). On a case-sensitive Linux filesystem
//! `#include <BaseTsd.h>` fails. Case-variant aliases (see
//! [`super::xwin_cache::ensure_xwin_case_aliases`]) cover the casings the SDK
//! itself and a documented list use, but cannot cover every spelling. A VFS
//! overlay with `case-sensitive: false` can: clang resolves any path under an
//! overlay root without regard to case, and paths it does not list fall through
//! to the real file system.
//!
//! The overlay is generated from the include trees, so it carries one entry per
//! header (about 7,500 for the current SDK, 840 KiB). Measured with clang-cl 21
//! on the real SDK it adds roughly 20-30 ms to each compile, because clang parses
//! it on every invocation; that is the price of resolving any spelling. It is
//! content-addressed by name, so the flag on the compiler command line (and
//! therefore any compile cache key) only changes when the header set does.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use kernal_api::hash::Sha256Hasher;

use crate::core::{BundleLocation, SoldrError};

const OVERLAY_FORMAT_VERSION: &str = "v1";

/// Every header under `include_roots`: directory -> [(file name, full path)].
type HeaderTree = BTreeMap<PathBuf, Vec<(String, PathBuf)>>;

fn collect_roots(include_roots: &[PathBuf]) -> Result<HeaderTree, SoldrError> {
    let mut directories = HeaderTree::new();
    for root in include_roots {
        collect(root, &mut directories)?;
    }
    for files in directories.values_mut() {
        files.sort();
    }
    Ok(directories)
}

/// The overlay's JSON text (JSON is valid YAML, which is what clang reads) for
/// `tree`, in a stable order. With `relative_to`, targets under that directory
/// are written relative to it and the overlay must live there
/// (`overlay-relative`); without it every target is absolute, so the overlay
/// can live anywhere.
fn overlay_text(tree: &HeaderTree, relative_to: Option<&Path>) -> Result<String, SoldrError> {
    let roots: Vec<serde_json::Value> = tree
        .iter()
        .map(|(directory, files)| {
            let contents: Vec<serde_json::Value> = files
                .iter()
                .map(|(name, path)| {
                    // Relative to the overlay file's directory (see
                    // `overlay-relative` below): roughly halves the file, and
                    // clang re-parses it on every compile.
                    let target = relative_to
                        .and_then(|base| path.strip_prefix(base).ok())
                        .unwrap_or(path);
                    serde_json::json!({
                        "name": name,
                        "type": "file",
                        "external-contents": target.to_string_lossy(),
                    })
                })
                .collect();
            serde_json::json!({
                "name": directory.to_string_lossy(),
                "type": "directory",
                "contents": contents,
            })
        })
        .collect();
    let document = serde_json::json!({
        "version": 0,
        "case-sensitive": false,
        "overlay-relative": relative_to.is_some(),
        "roots": roots,
    });
    serde_json::to_string(&document).map_err(|source| SoldrError::JsonSerialize {
        context: "SDK case overlay",
        source,
    })
}

fn collect(
    directory: &Path,
    out: &mut BTreeMap<PathBuf, Vec<(String, PathBuf)>>,
) -> Result<(), SoldrError> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        // A missing include tree (catalogue drift) is simply not overlaid.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(SoldrError::Archive(format!(
                "read SDK include dir {}: {error}",
                directory.display()
            )))
        }
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            collect(&path, out)?;
        } else if file_type.is_file() {
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue; // a non-UTF-8 name cannot appear in an #include
            };
            out.entry(directory.to_path_buf())
                .or_default()
                .push((name, path));
        }
    }
    Ok(())
}

/// Write (if absent) and return the case-insensitive overlay for
/// `include_roots`. `None` when there is nothing to overlay.
///
/// [`BundleLocation::ReadOnlyLower`] routes directly to the writable
/// `<cache>/xwin-case-overlay/` directory with absolute targets without EVER
/// attempting a write into the lower directory (soldr#4319, soldr#4886,
/// soldr#5135). [`BundleLocation::WritableManaged`] stores the compact
/// relative overlay beside the SDK (`<xwin_dir>/soldr-case-overlay-v1-<digest>.yaml`)
/// and falls back to the cache directory only on an unexpected write error.
pub fn ensure_case_overlay(
    xwin_location: &BundleLocation,
    include_roots: &[PathBuf],
) -> Result<Option<PathBuf>, SoldrError> {
    ensure_case_overlay_with_fallback(xwin_location, include_roots, || {
        crate::core::SoldrPaths::new()
            .ok()
            .map(|paths| paths.cache.join("xwin-case-overlay"))
    })
}

fn ensure_case_overlay_with_fallback(
    xwin_location: &BundleLocation,
    include_roots: &[PathBuf],
    fallback_dir: impl FnOnce() -> Option<PathBuf>,
) -> Result<Option<PathBuf>, SoldrError> {
    let tree = collect_roots(include_roots)?;
    if tree.values().all(Vec::is_empty) {
        return Ok(None);
    }
    match xwin_location {
        BundleLocation::ReadOnlyLower(lower_dir) => {
            let Some(fallback_dir) = fallback_dir() else {
                return Err(SoldrError::InvalidConfiguration {
                    message: format!(
                        "cannot write SDK case overlay for read-only lower {} without a writable fallback directory",
                        lower_dir.as_path().display()
                    ),
                });
            };
            write_overlay(&fallback_dir, &overlay_text(&tree, None)?)
                .map(Some)
                .map_err(|error| {
                    SoldrError::Archive(format!(
                        "write SDK case overlay for read-only lower {} in {} ({error})",
                        lower_dir.as_path().display(),
                        fallback_dir.display()
                    ))
                })
        }
        BundleLocation::WritableManaged(xwin_dir) => {
            let beside = match write_overlay(xwin_dir, &overlay_text(&tree, Some(xwin_dir))?) {
                Ok(path) => return Ok(Some(path)),
                Err(error) => error,
            };
            let Some(fallback_dir) = fallback_dir() else {
                return Err(beside);
            };
            write_overlay(&fallback_dir, &overlay_text(&tree, None)?)
                .map(Some)
                .map_err(|error| {
                    SoldrError::Archive(format!(
                        "write SDK case overlay beside {} ({beside}) or in {} ({error})",
                        xwin_dir.display(),
                        fallback_dir.display()
                    ))
                })
        }
    }
}

/// Write `text` to its content-addressed name in `dir` unless already there.
fn write_overlay(dir: &Path, text: &str) -> Result<PathBuf, SoldrError> {
    let digest = format!("{:x}", Sha256Hasher::digest(text.as_bytes()));
    let path = dir.join(format!(
        "soldr-case-overlay-{OVERLAY_FORMAT_VERSION}-{}.yaml",
        &digest[..20]
    ));
    if path.is_file() {
        return Ok(path);
    }
    std::fs::create_dir_all(dir)?;
    let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&temporary, text)?;
    if let Err(error) = std::fs::rename(&temporary, &path) {
        let _ = std::fs::remove_file(&temporary);
        // A concurrent writer of identical content is fine.
        if !path.is_file() {
            return Err(SoldrError::Io(error));
        }
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::ReadOnlyLowerDir;

    fn writable(path: &Path) -> BundleLocation {
        BundleLocation::WritableManaged(path.to_path_buf())
    }

    fn sdk() -> kernal_api::fs::TemporaryDirectory {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let shared = dir.path().join("sdk").join("include").join("shared");
        std::fs::create_dir_all(shared.join("sub")).unwrap();
        std::fs::write(shared.join("basetsd.h"), b"#pragma once\n").unwrap();
        std::fs::write(shared.join("sub").join("Nested.h"), b"#pragma once\n").unwrap();
        dir
    }

    fn roots(dir: &Path) -> Vec<PathBuf> {
        vec![
            dir.join("sdk").join("include").join("shared"),
            dir.join("sdk").join("include").join("missing"),
        ]
    }

    #[test]
    fn the_overlay_is_case_insensitive_and_lists_every_header() {
        let dir = sdk();
        let path = ensure_case_overlay(&writable(dir.path()), &roots(dir.path()))
            .unwrap()
            .expect("an overlay");
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(parsed["case-sensitive"], serde_json::Value::Bool(false));
        assert_eq!(parsed["version"], 0);
        assert_eq!(parsed["overlay-relative"], serde_json::Value::Bool(true));
        let listed: Vec<String> = parsed["roots"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|root| root["contents"].as_array().unwrap().iter())
            .map(|file| file["name"].as_str().unwrap().to_string())
            .collect();
        let targets: Vec<String> = parsed["roots"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|root| root["contents"].as_array().unwrap().iter())
            .map(|file| file["external-contents"].as_str().unwrap().to_string())
            .collect();
        assert!(
            targets
                .iter()
                .all(|target| !Path::new(target).is_absolute()),
            "targets under the SDK dir are relative to it: {targets:?}"
        );
        assert!(listed.contains(&"basetsd.h".to_string()), "{listed:?}");
        assert!(listed.contains(&"Nested.h".to_string()), "{listed:?}");
    }

    #[test]
    fn the_overlay_is_content_addressed_stable_and_not_rewritten() {
        let dir = sdk();
        let first = ensure_case_overlay(&writable(dir.path()), &roots(dir.path()))
            .unwrap()
            .unwrap();
        let modified = std::fs::metadata(&first).unwrap().modified().unwrap();
        let second = ensure_case_overlay(&writable(dir.path()), &roots(dir.path()))
            .unwrap()
            .unwrap();
        assert_eq!(first, second, "same headers, same file");
        assert_eq!(
            std::fs::metadata(&second).unwrap().modified().unwrap(),
            modified
        );

        let extra = dir
            .path()
            .join("sdk")
            .join("include")
            .join("shared")
            .join("New.h");
        std::fs::write(extra, b"#pragma once\n").unwrap();
        let third = ensure_case_overlay(&writable(dir.path()), &roots(dir.path()))
            .unwrap()
            .unwrap();
        assert_ne!(first, third, "a changed header set is a different overlay");
    }

    #[test]
    fn nothing_to_overlay_yields_none() {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let none =
            ensure_case_overlay(&writable(dir.path()), &[dir.path().join("absent")]).unwrap();
        assert!(none.is_none());
    }

    /// The targets an overlay file lists, as written.
    fn listed_targets(overlay: &Path) -> (serde_json::Value, Vec<String>) {
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(overlay).unwrap()).unwrap();
        let targets = parsed["roots"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|root| root["contents"].as_array().unwrap().iter())
            .map(|file| file["external-contents"].as_str().unwrap().to_string())
            .collect();
        (parsed, targets)
    }

    /// soldr#4886: an SDK dir that cannot be written (here a path under a
    /// regular file, which fails on every platform) puts the overlay in the
    /// fallback dir with absolute targets, so it resolves from there.
    #[test]
    fn an_unwritable_sdk_dir_writes_an_absolute_overlay_to_the_fallback() {
        let dir = sdk();
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"not a directory").unwrap();
        let unwritable = blocker.join("xwin");
        let fallback = dir.path().join("writable").join("xwin-case-overlay");
        let overlay =
            ensure_case_overlay_with_fallback(&writable(&unwritable), &roots(dir.path()), || {
                Some(fallback.clone())
            })
            .unwrap()
            .expect("an overlay");
        assert_eq!(overlay.parent(), Some(fallback.as_path()));
        let (parsed, targets) = listed_targets(&overlay);
        assert_eq!(parsed["overlay-relative"], serde_json::Value::Bool(false));
        assert!(!targets.is_empty());
        assert!(
            targets.iter().all(|target| Path::new(target).is_file()),
            "absolute targets resolve without the overlay's dir: {targets:?}"
        );
        let again =
            ensure_case_overlay_with_fallback(&writable(&unwritable), &roots(dir.path()), || {
                Some(fallback.clone())
            })
            .unwrap()
            .unwrap();
        assert_eq!(
            overlay, again,
            "the fallback overlay is content-addressed too"
        );
    }

    #[test]
    fn an_unwritable_sdk_dir_without_a_fallback_is_an_error_not_a_panic() {
        let dir = sdk();
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, b"not a directory").unwrap();
        assert!(ensure_case_overlay_with_fallback(
            &writable(&blocker.join("xwin")),
            &roots(dir.path()),
            || None
        )
        .is_err());
    }

    /// RED -> GREEN (soldr#5135): `BundleLocation::ReadOnlyLower` creates ZERO
    /// files inside even a writable tempdir (works identically as root and on
    /// Windows without relying on OS PermissionDenied).
    #[test]
    fn read_only_lower_bundle_location_never_writes_even_into_a_writable_tempdir() {
        let dir = sdk();
        let fallback = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let lower = BundleLocation::ReadOnlyLower(ReadOnlyLowerDir::new(dir.path().to_path_buf()));
        let overlay = ensure_case_overlay_with_fallback(&lower, &roots(dir.path()), || {
            Some(fallback.path().to_path_buf())
        })
        .unwrap()
        .expect("an overlay");
        assert_eq!(overlay.parent(), Some(fallback.path()));
        let (parsed, targets) = listed_targets(&overlay);
        assert_eq!(parsed["overlay-relative"], serde_json::Value::Bool(false));
        assert!(targets.iter().all(|target| Path::new(target).is_file()));

        let created_in_lower: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("soldr-case-overlay")
            })
            .collect();
        assert!(
            created_in_lower.is_empty(),
            "ReadOnlyLower must create zero files inside the lower dir: {created_in_lower:?}"
        );
    }

    /// soldr#4886 as seen on CI: the SDK bundle served in place from a
    /// read-only `SOLDR_TOOLCHAIN_LOWER`. Skips where read-only permission does
    /// not stop a write (Windows directories, root).
    #[test]
    fn a_read_only_sdk_dir_is_never_written_and_falls_back() {
        let dir = sdk();
        let fallback = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let set_read_only = |read_only: bool| {
            let mut permissions = std::fs::metadata(dir.path()).unwrap().permissions();
            permissions.set_readonly(read_only);
            std::fs::set_permissions(dir.path(), permissions).unwrap();
        };
        set_read_only(true);
        let probe = dir.path().join("probe");
        if std::fs::write(&probe, b"").is_ok() {
            let _ = std::fs::remove_file(&probe);
            set_read_only(false);
            return;
        }
        let result =
            ensure_case_overlay_with_fallback(&writable(dir.path()), &roots(dir.path()), || {
                Some(fallback.path().to_path_buf())
            });
        set_read_only(false);
        let overlay = result.unwrap().expect("an overlay");
        assert!(
            overlay.starts_with(fallback.path()),
            "{}",
            overlay.display()
        );
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("soldr-case-overlay")
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "nothing written beside a read-only SDK"
        );
    }

    /// A writable SDK dir keeps the compact relative overlay beside it, even
    /// with a fallback available.
    #[test]
    fn a_writable_sdk_dir_keeps_the_overlay_beside_it() {
        let dir = sdk();
        let fallback = dir.path().join("fallback");
        let overlay =
            ensure_case_overlay_with_fallback(&writable(dir.path()), &roots(dir.path()), || {
                Some(fallback.clone())
            })
            .unwrap()
            .unwrap();
        assert_eq!(overlay.parent(), Some(dir.path()));
        assert!(!fallback.exists());
    }

    /// Where a `clang-cl` can be found: `SOLDR_LLVM_DIR`, else the search path.
    fn find_clang_cl() -> Option<PathBuf> {
        let name = format!("clang-cl{}", std::env::consts::EXE_SUFFIX);
        let from_dir = soldr_core::core::EnvKey::SoldrLlvmDir
            .get_os()
            .map(|dir| PathBuf::from(dir).join(&name))
            .filter(|path| path.is_file());
        from_dir.or_else(|| {
            let search = soldr_core::core::EnvKey::Path.get_os()?;
            std::env::split_paths(&search)
                .map(|dir| dir.join(&name))
                .find(|path| path.is_file())
        })
    }

    /// The point of the overlay: a real `clang-cl` resolves a spelling that is
    /// not on disk. Skips where no `clang-cl` is available (the CI lane does
    /// not put one on the search path); a genuinely missing header must still
    /// fail either way.
    #[test]
    fn a_real_clang_cl_resolves_any_include_casing_through_the_generated_overlay() {
        let Some(clang_cl) = find_clang_cl() else {
            return;
        };
        let dir = sdk();
        let shared = dir.path().join("sdk").join("include").join("shared");
        let overlay = ensure_case_overlay(&writable(dir.path()), &roots(dir.path()))
            .unwrap()
            .unwrap();
        std::fs::write(dir.path().join("mixed.c"), "#include <BASETSD.h>\n").unwrap();
        std::fs::write(dir.path().join("absent.c"), "#include <Nope.h>\n").unwrap();
        let compile = |source: &str, with_overlay: bool| {
            let mut command = std::process::Command::new(&clang_cl);
            command
                .args(["--target=x86_64-pc-windows-msvc", "-fsyntax-only"])
                .arg(format!("/imsvc{}", shared.display()));
            if with_overlay {
                command.arg("-vfsoverlay").arg(&overlay);
            }
            command.arg(dir.path().join(source)).output().unwrap()
        };
        assert!(
            !compile("mixed.c", false).status.success(),
            "control: no overlay, no header"
        );
        assert!(
            compile("mixed.c", true).status.success(),
            "the overlay resolves BASETSD.h"
        );
        assert!(
            !compile("absent.c", true).status.success(),
            "a missing header still fails"
        );
    }
}
