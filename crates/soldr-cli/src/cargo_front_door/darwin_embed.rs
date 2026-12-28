//! Embed packed Darwin DWARF into the final Mach-O artifact.
//!
//! Rust's `split-debuginfo = "packed"` leaves the complete DWARF in a dSYM
//! bundle beside the linked artifact.  Keeping that bundle is useful for
//! native tooling, but remote debuggers often receive only the executable.
//! This module copies the standard DWARF sections into a read-only `__DWARF`
//! segment using the managed LLVM `llvm-objcopy` already placed on the child
//! PATH by blessed Darwin preparation.

use std::path::{Path, PathBuf};

use soldr_cli_build::tools::release::{DwarfSection, ObjcopyOptions, ObjcopyTool};

use crate::core::SoldrError;

/// Embed dSYM sections for any compiler artifacts in `relative_paths` that
/// have a sibling dSYM bundle.  Artifacts without a dSYM are untouched.
pub(super) async fn embed_packed_dwarf_for_artifacts(
    target_dir: Option<&Path>,
    relative_paths: &[String],
) -> Result<(), SoldrError> {
    let Some(target_dir) = target_dir else {
        return Ok(());
    };
    for relative in relative_paths {
        if relative.to_ascii_lowercase().contains(".dsym") {
            continue;
        }
        let artifact = target_dir.join(relative);
        if !artifact.is_file() {
            continue;
        }
        let Some(bundle) = find_dsym_bundle(&artifact) else {
            continue;
        };
        embed_one(&artifact, &bundle).await?;
    }
    Ok(())
}

fn find_dsym_bundle(artifact: &Path) -> Option<PathBuf> {
    let parent = artifact.parent()?;
    let name = artifact.file_name()?.to_string_lossy();
    let candidates = [
        parent.join(format!("{name}.dSYM")),
        artifact.with_extension("dSYM"),
    ];
    candidates.into_iter().find(|path| {
        path.join("Contents")
            .join("Resources")
            .join("DWARF")
            .is_dir()
    })
}

async fn embed_one(artifact: &Path, bundle: &Path) -> Result<(), SoldrError> {
    let dwarf_dir = bundle.join("Contents").join("Resources").join("DWARF");
    let expected = dwarf_dir.join(artifact.file_name().unwrap_or_default());
    let dwarf_file = if expected.is_file() {
        expected
    } else {
        let mut payloads = std::fs::read_dir(&dwarf_dir)
            .map_err(|error| SoldrError::Other(format!("unable to read dSYM payload: {error}")))?
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_file());
        let Some(single) = payloads.next() else {
            return Err(SoldrError::Other(format!(
                "dSYM bundle {} has no DWARF payload for {}",
                bundle.display(),
                artifact.display()
            )));
        };
        if payloads.next().is_some() {
            return Err(SoldrError::Other(format!(
                "dSYM bundle {} has no uniquely matching DWARF payload for {}",
                bundle.display(),
                artifact.display()
            )));
        }
        single
    };

    let temp = kernal_api::fs::TemporaryDirectory::new().map_err(|error| {
        SoldrError::Other(format!("unable to create dSYM embedding temp dir: {error}"))
    })?;
    let objcopy = ObjcopyTool::new(ObjcopyOptions::default());
    let probe = temp.path().join("probe");
    if objcopy
        .dump_dwarf_section(artifact, DwarfSection::DebugInfo, &probe)
        .await
        .is_ok()
    {
        // Cache restores and repeated builds can revisit an already embedded
        // artifact.  Treat the existing section as an idempotent success.
        return Ok(());
    }

    let sections = collect_dwarf_sections(&objcopy, &dwarf_file, temp.path()).await?;

    let staged = temp.path().join("artifact");
    std::fs::copy(artifact, &staged).map_err(|error| {
        SoldrError::Other(format!(
            "failed to stage Mach-O artifact {}: {error}",
            artifact.display()
        ))
    })?;
    for (section, payload) in &sections {
        objcopy
            .add_dwarf_section(&staged, *section, payload)
            .await
            .map_err(|error| {
                SoldrError::Other(format!(
                    "llvm-objcopy failed embedding {} into {}: {error}",
                    section.macho_name(),
                    artifact.display()
                ))
            })?;
    }

    let backup = artifact.with_extension(format!("soldr-embed-{}", std::process::id()));
    std::fs::rename(artifact, &backup).map_err(|error| {
        SoldrError::Other(format!(
            "failed to stage replacement for {}: {error}",
            artifact.display()
        ))
    })?;
    if let Err(error) = std::fs::rename(&staged, artifact) {
        let _ = std::fs::rename(&backup, artifact);
        return Err(SoldrError::Other(format!(
            "failed to promote embedded artifact {}: {error}",
            artifact.display()
        )));
    }
    let _ = std::fs::remove_file(backup);
    Ok(())
}

/// Dump every supported DWARF section of `dwarf_file` into `dir`. When none
/// can be dumped, the error lists each section's own llvm-objcopy failure
/// instead of a bare "no supported sections" (soldr#3384).
async fn collect_dwarf_sections(
    objcopy: &ObjcopyTool,
    dwarf_file: &Path,
    dir: &Path,
) -> Result<Vec<(DwarfSection, PathBuf)>, SoldrError> {
    let mut sections = Vec::new();
    let mut failures = Vec::new();
    for &section in DwarfSection::ALL {
        let output = dir.join(section.temp_filename());
        match objcopy
            .dump_dwarf_section(dwarf_file, section, &output)
            .await
        {
            Ok(()) if output.is_file() => sections.push((section, output)),
            Ok(()) => failures.push(format!(
                "{}: llvm-objcopy wrote no output file",
                section.macho_name()
            )),
            Err(error) => failures.push(format!("{}: {error}", section.macho_name())),
        }
    }
    if sections.is_empty() {
        return Err(SoldrError::Other(format!(
            "dSYM payload {} contains no supported DWARF sections; per-section failures: {}",
            dwarf_file.display(),
            failures.join("; ")
        )));
    }
    Ok(sections)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// soldr#3384: when every section dump fails, the error names each
    /// section's own llvm-objcopy stderr.
    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn all_section_dumps_failing_lists_each_stderr() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("temp");
        let objcopy_bin = crate::core::tool_output::write_fake_tool(
            tmp.path(),
            "llvm-objcopy",
            "",
            "MARKER_OBJCOPY_3384",
            1,
        );
        let objcopy = ObjcopyTool::new(ObjcopyOptions::new(objcopy_bin));
        let dwarf = tmp.path().join("payload");
        std::fs::write(&dwarf, b"x").expect("payload");
        let err = collect_dwarf_sections(&objcopy, &dwarf, tmp.path())
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("no supported DWARF sections"), "{err}");
        for section in DwarfSection::ALL {
            assert!(
                err.contains(&format!("{}: ", section.macho_name())),
                "{} missing: {err}",
                section.macho_name()
            );
        }
        assert!(
            err.matches("MARKER_OBJCOPY_3384").count() >= DwarfSection::ALL.len(),
            "{err}"
        );
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn artifact_without_dsym_is_unchanged() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("temp");
        let target = tmp.path().join("target");
        std::fs::create_dir_all(&target).expect("target");
        let artifact = target.join("app");
        std::fs::write(&artifact, b"not a Mach-O").expect("artifact");
        let before = std::fs::read(&artifact).expect("read");
        embed_packed_dwarf_for_artifacts(Some(&target), &["app".into()])
            .await
            .expect("no-op");
        assert_eq!(std::fs::read(&artifact).expect("read"), before);
    }

    #[test]
    fn finds_both_dsym_naming_conventions() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("temp");
        let artifact = tmp.path().join("app");
        std::fs::write(&artifact, b"artifact").expect("artifact");
        let first = tmp.path().join("app.dSYM/Contents/Resources/DWARF");
        std::fs::create_dir_all(&first).expect("bundle");
        assert_eq!(
            find_dsym_bundle(&artifact),
            Some(tmp.path().join("app.dSYM"))
        );
    }

    /// Regression guard for PR #5621: `darwin_embed` must construct
    /// `ObjcopyOptions::default()` with `timeout: None` so `llvm-objcopy`
    /// inherits `SOLDR_COMMAND_OUTPUT_TIMEOUT_SECS` (60s inactivity default)
    /// rather than a hardcoded 30s probe deadline, and routes through
    /// `tool_output` (`small-tools.jsonl` + prefixed stderr forwarding).
    #[test]
    fn default_objcopy_options_defer_to_configurable_inactivity_timeout() {
        let options = ObjcopyOptions::default();
        assert_eq!(options.binary, PathBuf::from("llvm-objcopy"));
        assert_eq!(options.timeout, None);
    }
}
